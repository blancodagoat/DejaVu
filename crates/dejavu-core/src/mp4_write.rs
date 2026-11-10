//! The moov-first MP4 writer Stage 3 uses for shrink and for trims of shrunk clips: one AV1
//! video track and any number of AAC tracks copied through, in source order.
//!
//! The layout is fixed: `ftyp`, `moov`, then `mdat`, so a player or a browser starts at
//! once. Two ways to get there:
//! - `MdatMode::Temp` streams the media to `<part>.mdat.tmp` and assembles the
//!   part file at `finish`.
//! - `MdatMode::Reserved` (shrink) reserves room for `moov` after `ftyp` and writes the
//!   media in place, so peak disk use is the output size, not twice it. A `moov` larger
//!   than the reserve is an error, never a fallback copy.
//!
//! Every chunk offset is a `co64`; every video sample goes through
//! `av1_obu::strip_for_mp4` as the ISO BMFF AV1 binding requires.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::av1_obu;
pub use crate::mp4::{Colour, Edit};

/// `mvhd` timescale.
pub const MOVIE_TIMESCALE: u32 = 1000;
/// A 64-bit `mdat` header: size 1, type, largesize.
const MDAT_HEADER: u64 = 16;
/// The `hdlr` name of the video track.
const VIDEO_HANDLER: &str = "VideoHandler";

#[derive(Debug, Clone, PartialEq)]
pub struct VideoTrack {
    pub width: u32,
    pub height: u32,
    /// 90 000 for Stage 3 output.
    pub timescale: u32,
    /// The `av1C` body, from `av1c_from_sequence_header`.
    pub av1c: Vec<u8>,
    pub colour: Option<Colour>,
    /// Copied from the source's `elst` when it has one.
    pub edits: Vec<Edit>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrack {
    /// The sample rate.
    pub timescale: u32,
    pub channels: u16,
    /// The AudioSpecificConfig.
    pub asc: Vec<u8>,
    pub avg_bitrate: u32,
    pub max_bitrate: u32,
    /// The `hdlr` name, kept from the source.
    pub handler: String,
    pub edits: Vec<Edit>,
    /// The source's `tkhd` flags and `alternate_group`, kept by a shrink. `None` gives
    /// flags 3 to the first audio track and 2 (in the movie, not enabled) to the rest, all in group 1.
    pub tkhd: Option<(u32, u16)>,
}

/// One sample as written: `offset` counts from the start of the `mdat` body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub dts: i64,
    pub duration: u32,
    pub key: bool,
    pub offset: u64,
    pub size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdatMode {
    /// Media to `<part>.mdat.tmp`, assembled at `finish`.
    Temp,
    /// `moov_bytes` reserved after `ftyp`, media written in place.
    Reserved { moov_bytes: u64 },
}

/// A safe size for `MdatMode::Reserved`: the fixed boxes, at most 24 bytes per sample
/// (stsz 4, co64 8, stts 8, stss 4), the marker, and 4 KiB of slack.
pub fn moov_upper_bound(video_samples: u64, audio_samples: &[u64], marker_len: usize) -> u64 {
    const FIXED: u64 = 1024;
    const PER_TRACK: u64 = 1024;
    let tracks = 1 + audio_samples.len() as u64;
    let samples = video_samples.saturating_add(audio_samples.iter().sum::<u64>());
    FIXED + PER_TRACK * tracks + samples.saturating_mul(24) + marker_len as u64 + 4096
}

/// The `av1C` body for the first sequence header OBU in `obus`: the 4-byte prefix built
/// from its fields, then that OBU as `configOBUs`.
pub fn av1c_from_sequence_header(obus: &[u8]) -> Option<Vec<u8>> {
    let (sh, obu) = av1_obu::find_sequence_header(obus)?;
    let bit = |b: bool, at: u8| (b as u8) << at;
    let mut v = vec![
        0x81, // marker 1, version 1
        (sh.seq_profile << 5) | (sh.seq_level_idx_0 & 0x1f),
        bit(sh.seq_tier_0, 7)
            | bit(sh.high_bitdepth, 6)
            | bit(sh.twelve_bit, 5)
            | bit(sh.mono_chrome, 4)
            | bit(sh.subsampling_x, 3)
            | bit(sh.subsampling_y, 2)
            | (sh.chroma_sample_position & 3),
        0, // no initial presentation delay
    ];
    v.extend_from_slice(obu);
    Some(v)
}

enum Kind {
    Video(VideoTrack),
    Audio(AudioTrack),
}

struct Track {
    kind: Kind,
    samples: Vec<Sample>,
}

pub struct Mp4Writer {
    part: PathBuf,
    mode: MdatMode,
    /// The temp mdat (`Temp`) or the part file (`Reserved`); `None` once finished.
    out: Option<BufWriter<File>>,
    tmp: Option<PathBuf>,
    tracks: Vec<Track>,
    media: u64,
    marker: Option<String>,
    offset_bias: u64,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

fn ftyp() -> Vec<u8> {
    let mut b = b"isom".to_vec();
    b.extend_from_slice(&512u32.to_be_bytes());
    for brand in [b"isom", b"iso6", b"av01", b"mp41"] {
        b.extend_from_slice(brand);
    }
    bx(b"ftyp", &b)
}

fn mdat_header(body: u64) -> [u8; 16] {
    let mut h = [0u8; 16];
    h[..4].copy_from_slice(&1u32.to_be_bytes());
    h[4..8].copy_from_slice(b"mdat");
    h[8..].copy_from_slice(&(MDAT_HEADER + body).to_be_bytes());
    h
}

/// The `.mdat.tmp` next to `part`.
fn tmp_path(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_owned();
    s.push(".mdat.tmp");
    PathBuf::from(s)
}

impl Mp4Writer {
    pub fn create(part: &Path, mode: MdatMode) -> io::Result<Mp4Writer> {
        let (out, tmp) = match mode {
            MdatMode::Temp => {
                let tmp = tmp_path(part);
                (BufWriter::new(File::create(&tmp)?), Some(tmp))
            }
            MdatMode::Reserved { moov_bytes } => {
                if (1..8).contains(&moov_bytes) || moov_bytes > u32::MAX as u64 {
                    return Err(invalid("moov reserve must be 0 or 8 bytes to 4 GiB"));
                }
                let mut f = BufWriter::new(File::create(part)?);
                f.write_all(&ftyp())?;
                if moov_bytes > 0 {
                    f.write_all(&(moov_bytes as u32).to_be_bytes())?;
                    f.write_all(b"free")?;
                    io::copy(&mut io::repeat(0).take(moov_bytes - 8), &mut f)?;
                }
                f.write_all(&mdat_header(0))?;
                (f, None)
            }
        };
        Ok(Mp4Writer {
            part: part.to_path_buf(),
            mode,
            out: Some(out),
            tmp,
            tracks: Vec::new(),
            media: 0,
            marker: None,
            offset_bias: 0,
        })
    }

    /// Adds the video track; returns its track id for `write`.
    pub fn add_video(&mut self, t: VideoTrack) -> u32 {
        self.add(Kind::Video(t))
    }

    /// Adds an audio track; returns its track id for `write`. Tracks keep the order they
    /// were added in.
    pub fn add_audio(&mut self, t: AudioTrack) -> u32 {
        self.add(Kind::Audio(t))
    }

    fn add(&mut self, kind: Kind) -> u32 {
        self.tracks.push(Track {
            kind,
            samples: Vec::new(),
        });
        self.tracks.len() as u32
    }

    /// Appends one sample. `dts` is in the track timescale and must not go back; a video
    /// sample is stripped of temporal delimiters and padding first.
    pub fn write(
        &mut self,
        track: u32,
        dts: i64,
        duration: u32,
        key: bool,
        data: &[u8],
    ) -> io::Result<()> {
        let t = (track as usize)
            .checked_sub(1)
            .and_then(|i| self.tracks.get_mut(i))
            .ok_or_else(|| invalid("no such track"))?;
        if let Some(last) = t.samples.last() {
            let step = dts
                .checked_sub(last.dts)
                .ok_or_else(|| invalid("dts overflow"))?;
            if step < 0 {
                return Err(invalid("dts goes back"));
            }
            if step > u32::MAX as i64 {
                return Err(invalid("dts step too large"));
            }
        }
        let stripped;
        let data = match t.kind {
            Kind::Video(_) => {
                stripped = av1_obu::strip_for_mp4(data)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                &stripped[..]
            }
            Kind::Audio(_) => data,
        };
        let size = u32::try_from(data.len()).map_err(|_| invalid("sample too large"))?;
        let out = self
            .out
            .as_mut()
            .ok_or_else(|| invalid("writer finished"))?;
        out.write_all(data)?;
        t.samples.push(Sample {
            dts,
            duration,
            key,
            offset: self.media,
            size,
        });
        self.media += size as u64;
        Ok(())
    }

    /// The JSON payload of `moov/udta/dejv`.
    pub fn set_marker(&mut self, json: &str) {
        self.marker = Some(json.to_string());
    }

    /// Media bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.media
    }

    /// Test hook: adds `bias` to every chunk offset in `moov`, to exercise offsets past
    /// 4 GiB without writing them. The file it makes does not play.
    #[doc(hidden)]
    pub fn add_offset_bias(&mut self, bias: u64) {
        self.offset_bias = bias;
    }

    /// The file the media bytes go to (the temp mdat or the part file); `None` once
    /// finished. The shrink worker sets a low I/O priority hint on it.
    pub fn file(&self) -> Option<&File> {
        self.out.as_ref().map(BufWriter::get_ref)
    }

    /// Writes `moov` and closes the part file; returns its size in bytes.
    pub fn finish(mut self) -> io::Result<u64> {
        let r = self.finish_inner();
        if let Some(tmp) = self.tmp.take() {
            let _ = std::fs::remove_file(tmp);
        }
        r
    }

    fn finish_inner(&mut self) -> io::Result<u64> {
        let mut out = self.out.take().ok_or_else(|| invalid("writer finished"))?;
        out.flush()?;
        let ftyp = ftyp();
        match self.mode {
            MdatMode::Temp => {
                drop(out);
                let probe = self.moov(0);
                let base = (ftyp.len() + probe.len()) as u64 + MDAT_HEADER;
                let moov = self.moov(base);
                debug_assert_eq!(moov.len(), probe.len());
                let mut f = BufWriter::new(File::create(&self.part)?);
                f.write_all(&ftyp)?;
                f.write_all(&moov)?;
                f.write_all(&mdat_header(self.media))?;
                let tmp = self.tmp.as_ref().ok_or_else(|| invalid("no temp mdat"))?;
                let copied = io::copy(&mut File::open(tmp)?, &mut f)?;
                if copied != self.media {
                    return Err(io::Error::other("temp mdat changed size"));
                }
                let f = f.into_inner().map_err(|e| e.into_error())?;
                f.sync_all()?;
                Ok(base + self.media)
            }
            MdatMode::Reserved { moov_bytes } => {
                let base = ftyp.len() as u64 + moov_bytes + MDAT_HEADER;
                let moov = self.moov(base);
                let rest = moov_bytes
                    .checked_sub(moov.len() as u64)
                    .filter(|&r| r == 0 || r >= 8)
                    .ok_or_else(|| {
                        io::Error::other(format!(
                            "moov of {} bytes does not fit its {moov_bytes}-byte reserve",
                            moov.len()
                        ))
                    })?;
                let mut f = out.into_inner().map_err(|e| e.into_error())?;
                f.seek(SeekFrom::Start(ftyp.len() as u64))?;
                f.write_all(&moov)?;
                if rest > 0 {
                    f.write_all(&(rest as u32).to_be_bytes())?;
                    f.write_all(b"free")?;
                }
                f.seek(SeekFrom::Start(ftyp.len() as u64 + moov_bytes))?;
                f.write_all(&mdat_header(self.media))?;
                f.sync_all()?;
                Ok(base + self.media)
            }
        }
    }

    /// The whole `moov` with chunk offsets counted from `base`, the file offset of the
    /// first media byte.
    fn moov(&self, base: u64) -> Vec<u8> {
        let base = base + self.offset_bias;
        let mut traks = Vec::new();
        let mut movie_duration = 0u64;
        let mut first_audio = true;
        for (i, t) in self.tracks.iter().enumerate() {
            let (b, d) = trak(t, i as u32 + 1, base, first_audio);
            if matches!(t.kind, Kind::Audio(_)) {
                first_audio = false;
            }
            movie_duration = movie_duration.max(d);
            traks.extend(b);
        }
        let mut m = mvhd(movie_duration, self.tracks.len() as u32 + 1);
        m.extend(traks);
        if let Some(json) = &self.marker {
            m.extend(bx(b"udta", &bx(b"dejv", json.as_bytes())));
        }
        bx(b"moov", &m)
    }
}

impl Drop for Mp4Writer {
    /// An abandoned `Temp` write leaves no temp mdat behind. A part file stays for the caller
    /// (or the start-up sweep) to delete.
    fn drop(&mut self) {
        self.out = None;
        if let Some(tmp) = self.tmp.take() {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version];
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    bx(kind, &b)
}

struct Buf(Vec<u8>);

impl Buf {
    fn new() -> Self {
        Buf(Vec::new())
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
    fn matrix(&mut self) -> &mut Self {
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(v);
        }
        self
    }
}

/// `v` in `from` units as `to` units, rounded to nearest.
fn rescale(v: u64, from: u32, to: u32) -> u64 {
    if from == 0 {
        return 0;
    }
    ((v as u128 * to as u128 + from as u128 / 2) / from as u128).min(u64::MAX as u128) as u64
}

/// `(version, body)` for an `mvhd`/`mdhd`-style time header: v1 only when needed.
fn time_fields(b: &mut Buf, timescale: u32, duration: u64) -> u8 {
    if duration > u32::MAX as u64 {
        b.u64(0).u64(0).u32(timescale).u64(duration);
        1
    } else {
        b.u32(0).u32(0).u32(timescale).u32(duration as u32);
        0
    }
}

fn mvhd(duration: u64, next_track: u32) -> Vec<u8> {
    let mut b = Buf::new();
    let v = time_fields(&mut b, MOVIE_TIMESCALE, duration);
    b.u32(0x0001_0000).u16(0x0100).zeros(10).matrix().zeros(24);
    b.u32(next_track);
    full(b"mvhd", v, 0, &b.0)
}

/// The media duration of a track: the span of its decode times plus the last duration.
fn media_duration(s: &[Sample]) -> u64 {
    match (s.first(), s.last()) {
        (Some(f), Some(l)) => (l.dts - f.dts) as u64 + l.duration as u64,
        _ => 0,
    }
}

/// The edit list a track gets: its copied edits, else one that keeps a non-zero start.
fn edits_for(given: &[Edit], s: &[Sample], timescale: u32) -> Vec<Edit> {
    if !given.is_empty() {
        return given.to_vec();
    }
    let first = s.first().map_or(0, |f| f.dts);
    let dur = media_duration(s);
    let movie = |v: u64| rescale(v, timescale, MOVIE_TIMESCALE);
    match first {
        0 => Vec::new(),
        f if f > 0 => vec![
            Edit {
                segment_duration: movie(f as u64),
                media_time: -1,
                rate: 1,
            },
            Edit {
                segment_duration: movie(dur),
                media_time: 0,
                rate: 1,
            },
        ],
        f => vec![Edit {
            segment_duration: movie(dur.saturating_sub(f.unsigned_abs())),
            media_time: f.unsigned_abs() as i64,
            rate: 1,
        }],
    }
}

fn elst(edits: &[Edit]) -> Vec<u8> {
    let wide = edits
        .iter()
        .any(|e| e.segment_duration > u32::MAX as u64 || i32::try_from(e.media_time).is_err());
    let mut b = Buf::new();
    b.u32(edits.len() as u32);
    for e in edits {
        if wide {
            b.u64(e.segment_duration).u64(e.media_time as u64);
        } else {
            b.u32(e.segment_duration as u32)
                .u32(e.media_time as i32 as u32);
        }
        b.u16(e.rate as u16).u16(0);
    }
    bx(b"edts", &full(b"elst", wide as u8, 0, &b.0))
}

/// One `trak` and its duration in the movie timescale.
fn trak(t: &Track, id: u32, base: u64, first_audio: bool) -> (Vec<u8>, u64) {
    let (timescale, given_edits) = match &t.kind {
        Kind::Video(v) => (v.timescale, &v.edits),
        Kind::Audio(a) => (a.timescale, &a.edits),
    };
    let edits = edits_for(given_edits, &t.samples, timescale);
    let media = media_duration(&t.samples);
    let duration = if edits.is_empty() {
        rescale(media, timescale, MOVIE_TIMESCALE)
    } else {
        edits.iter().map(|e| e.segment_duration).sum()
    };

    // tkhd: video and the first audio track enabled and in the movie; further audio
    // tracks are in the movie but not enabled, and all audio shares group 1.
    let (flags, group, volume, w, h) = match &t.kind {
        Kind::Video(v) => (3, 0, 0, v.width, v.height),
        Kind::Audio(a) => {
            let (flags, group) = a.tkhd.unwrap_or((if first_audio { 3 } else { 2 }, 1));
            (flags, group, 0x0100, 0, 0)
        }
    };
    let mut b = Buf::new();
    let v = if duration > u32::MAX as u64 {
        b.u64(0).u64(0).u32(id).u32(0).u64(duration);
        1
    } else {
        b.u32(0).u32(0).u32(id).u32(0).u32(duration as u32);
        0
    };
    b.zeros(8).u16(0).u16(group).u16(volume).u16(0).matrix();
    b.u32(w << 16).u32(h << 16);
    let mut trak = full(b"tkhd", v, flags, &b.0);
    if !edits.is_empty() {
        trak.extend(elst(&edits));
    }

    let mut b = Buf::new();
    let v = time_fields(&mut b, timescale, media);
    b.u16(0x55c4).u16(0); // "und"
    let mut mdia = full(b"mdhd", v, 0, &b.0);
    let (handler, name) = match &t.kind {
        Kind::Video(_) => (b"vide", VIDEO_HANDLER),
        Kind::Audio(a) => (b"soun", a.handler.as_str()),
    };
    let mut b = Buf::new();
    b.u32(0)
        .bytes(handler)
        .zeros(12)
        .bytes(name.as_bytes())
        .u8(0);
    mdia.extend(full(b"hdlr", 0, 0, &b.0));

    let mut minf = match &t.kind {
        Kind::Video(_) => full(b"vmhd", 0, 1, &[0; 8]),
        Kind::Audio(_) => full(b"smhd", 0, 0, &[0; 4]),
    };
    let mut dref = Buf::new();
    dref.u32(1).bytes(&full(b"url ", 0, 1, &[]));
    minf.extend(bx(b"dinf", &full(b"dref", 0, 0, &dref.0)));
    minf.extend(bx(b"stbl", &stbl(t, base)));
    mdia.extend(bx(b"minf", &minf));
    trak.extend(bx(b"mdia", &mdia));
    (bx(b"trak", &trak), duration)
}

fn stbl(t: &Track, base: u64) -> Vec<u8> {
    let s = &t.samples;
    let mut b = Buf::new();
    b.u32(1).bytes(&sample_entry(&t.kind));
    let mut out = full(b"stsd", 0, 0, &b.0);

    // stts: the step to the next sample's dts, the last sample's own duration.
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (i, x) in s.iter().enumerate() {
        let d = s.get(i + 1).map_or(x.duration, |n| (n.dts - x.dts) as u32);
        match runs.last_mut() {
            Some(r) if r.1 == d => r.0 += 1,
            _ => runs.push((1, d)),
        }
    }
    let mut b = Buf::new();
    b.u32(runs.len() as u32);
    for (c, d) in runs {
        b.u32(c).u32(d);
    }
    out.extend(full(b"stts", 0, 0, &b.0));

    if matches!(t.kind, Kind::Video(_)) && s.iter().any(|x| !x.key) {
        let keys: Vec<u32> = (1..=s.len() as u32)
            .filter(|&n| s[n as usize - 1].key)
            .collect();
        let mut b = Buf::new();
        b.u32(keys.len() as u32);
        for k in keys {
            b.u32(k);
        }
        out.extend(full(b"stss", 0, 0, &b.0));
    }

    // One chunk per sample.
    let mut b = Buf::new();
    if s.is_empty() {
        b.u32(0);
    } else {
        b.u32(1).u32(1).u32(1).u32(1);
    }
    out.extend(full(b"stsc", 0, 0, &b.0));

    let mut b = Buf::new();
    b.u32(0).u32(s.len() as u32);
    for x in s {
        b.u32(x.size);
    }
    out.extend(full(b"stsz", 0, 0, &b.0));

    let mut b = Buf::new();
    b.u32(s.len() as u32);
    for x in s {
        b.u64(base + x.offset);
    }
    out.extend(full(b"co64", 0, 0, &b.0));
    out
}

fn sample_entry(kind: &Kind) -> Vec<u8> {
    let mut b = Buf::new();
    b.zeros(6).u16(1); // reserved, data reference index
    match kind {
        Kind::Video(v) => {
            b.zeros(16).u16(v.width as u16).u16(v.height as u16);
            b.u32(0x0048_0000).u32(0x0048_0000).u32(0).u16(1);
            b.zeros(32).u16(0x0018).u16(0xffff);
            b.bytes(&bx(b"av1C", &v.av1c));
            if let Some(c) = v.colour {
                let mut n = Buf::new();
                n.bytes(b"nclx")
                    .u16(c.primaries)
                    .u16(c.transfer)
                    .u16(c.matrix);
                n.u8(if c.full_range { 0x80 } else { 0 });
                b.bytes(&bx(b"colr", &n.0));
            }
            b.bytes(&bx(b"pasp", &[0, 0, 0, 1, 0, 0, 0, 1]));
            bx(b"av01", &b.0)
        }
        Kind::Audio(a) => {
            let rate = if a.timescale <= 0xffff {
                a.timescale << 16
            } else {
                0
            };
            b.zeros(8).u16(a.channels).u16(16).u16(0).u16(0).u32(rate);
            b.bytes(&esds(a));
            bx(b"mp4a", &b.0)
        }
    }
}

/// An MPEG-4 descriptor with its expandable length.
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut len = body.len();
    let mut groups = vec![(len & 0x7f) as u8];
    len >>= 7;
    while len > 0 {
        groups.push((len & 0x7f) as u8 | 0x80);
        len >>= 7;
    }
    groups.reverse();
    let mut v = vec![tag];
    v.extend(groups);
    v.extend_from_slice(body);
    v
}

fn esds(a: &AudioTrack) -> Vec<u8> {
    let mut dcd = Buf::new();
    dcd.u8(0x40).u8(0x15).zeros(3); // AAC, audio stream, buffer size
    dcd.u32(a.max_bitrate).u32(a.avg_bitrate);
    dcd.bytes(&descriptor(5, &a.asc));
    let mut es = Buf::new();
    es.u16(0).u8(0); // ES_ID, flags
    es.bytes(&descriptor(4, &dcd.0));
    es.bytes(&descriptor(6, &[2]));
    full(b"esds", 0, 0, &descriptor(3, &es.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::{self, Detail, TrackTable};
    use std::io::Cursor;

    /// A temporal delimiter and SVT-AV1's 1080p 8-bit sequence header.
    const TD_SH: [u8; 15] = [
        0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x4a, 0xab, 0xbf, 0xc3, 0x71, 0x2b, 0xe4, 0x01,
    ];

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dejavu-mp4w-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn video() -> VideoTrack {
        VideoTrack {
            width: 1920,
            height: 1080,
            timescale: 90_000,
            av1c: av1c_from_sequence_header(&TD_SH).unwrap(),
            colour: Some(Colour {
                primaries: 1,
                transfer: 1,
                matrix: 1,
                full_range: false,
            }),
            edits: Vec::new(),
        }
    }

    fn audio(name: &str) -> AudioTrack {
        AudioTrack {
            timescale: 48_000,
            channels: 2,
            asc: vec![0x12, 0x10],
            avg_bitrate: 160_000,
            max_bitrate: 192_000,
            handler: name.into(),
            edits: Vec::new(),
            tkhd: None,
        }
    }

    /// An OBU_FRAME of `n` bytes of `fill`; the first frame carries a temporal
    /// delimiter (stripped) and the sequence header (kept).
    fn frame(i: usize) -> (Vec<u8>, Vec<u8>) {
        let n = 10 + i % 7;
        let mut obu = vec![0x32, n as u8];
        obu.extend(std::iter::repeat_n(i as u8, n));
        let mut packet = vec![0x12, 0x00];
        let mut kept = Vec::new();
        if i == 0 {
            packet.extend_from_slice(&TD_SH[2..]);
            kept.extend_from_slice(&TD_SH[2..]);
        }
        packet.extend_from_slice(&obu);
        kept.extend_from_slice(&obu);
        (packet, kept)
    }

    fn aac(track: usize, j: usize) -> Vec<u8> {
        vec![0xa0 | track as u8; 20 + j % 5]
    }

    /// What `write_sample_movie` wrote: per track, `(dts, duration, key, bytes)`.
    type Written = Vec<Vec<(i64, u32, bool, Vec<u8>)>>;

    /// 60 video samples of 1500 ticks at 90 kHz (key every 30) and two audio tracks of
    /// 47 AAC frames, interleaved in dts order as the shrink path writes them.
    fn write_sample_movie(w: &mut Mp4Writer, audio_start: i64) -> Written {
        let v = w.add_video(video());
        let a1 = w.add_audio(audio("Game"));
        let a2 = w.add_audio(audio("Mic"));
        let mut written: Written = vec![Vec::new(); 3];
        let (mut vi, mut ai) = (0usize, 0usize);
        while vi < 60 || ai < 47 {
            let vt = vi as f64 * 1500.0 / 90_000.0;
            let at = (audio_start + ai as i64 * 1024) as f64 / 48_000.0;
            if vi < 60 && (ai >= 47 || vt <= at) {
                let (p, kept) = frame(vi);
                let dts = vi as i64 * 1500;
                w.write(v, dts, 1500, vi % 30 == 0, &p).unwrap();
                written[0].push((dts, 1500, vi % 30 == 0, kept));
                vi += 1;
            } else {
                let dts = audio_start + ai as i64 * 1024;
                for (k, id) in [(1, a1), (2, a2)] {
                    let d = aac(k, ai);
                    w.write(id, dts, 1024, true, &d).unwrap();
                    written[k].push((dts, 1024, true, d));
                }
                ai += 1;
            }
        }
        w.set_marker(r#"{"v":1,"from":"av1","srcBytes":56839023,"crf":32}"#);
        written
    }

    fn top_level(f: &[u8]) -> Vec<[u8; 4]> {
        let mut out = Vec::new();
        let mut at = 0usize;
        while at + 8 <= f.len() {
            let size = u32::from_be_bytes(f[at..at + 4].try_into().unwrap()) as u64;
            out.push(f[at + 4..at + 8].try_into().unwrap());
            let size = if size == 1 {
                u64::from_be_bytes(f[at + 8..at + 16].try_into().unwrap())
            } else {
                size
            };
            at += size as usize;
        }
        out
    }

    fn moov_len(f: &[u8]) -> usize {
        let at = u32::from_be_bytes(f[..4].try_into().unwrap()) as usize;
        u32::from_be_bytes(f[at..at + 4].try_into().unwrap()) as usize
    }

    fn check_tables(f: &[u8], tables: &[TrackTable], written: &Written, bias: u64) {
        assert_eq!(tables.len(), 3);
        let handlers: Vec<_> = tables.iter().map(|t| t.handler).collect();
        assert_eq!(handlers, [*b"vide", *b"soun", *b"soun"]);
        let names: Vec<_> = tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, [VIDEO_HANDLER, "Game", "Mic"]);
        let flags: Vec<_> = tables.iter().map(|t| t.tkhd_flags).collect();
        assert_eq!(flags, [3, 3, 2]);
        let groups: Vec<_> = tables.iter().map(|t| t.alternate_group).collect();
        assert_eq!(groups, [0, 1, 1]);
        assert_eq!(tables[0].av1c, Some(video().av1c));
        assert_eq!(tables[0].colour, video().colour);
        assert_eq!(&tables[0].sample_entry[4..8], b"av01");
        assert_eq!(tables[0].timescale, 90_000);
        for t in &tables[1..] {
            assert_eq!(t.asc.as_deref(), Some(&[0x12, 0x10][..]));
            assert_eq!(&t.sample_entry[4..8], b"mp4a");
            assert_eq!(t.timescale, 48_000);
        }
        let mut last_offset = 0;
        for (t, w) in tables.iter().zip(written) {
            assert_eq!(t.samples.len(), w.len());
            let first = w[0].0;
            for (s, (dts, dur, key, bytes)) in t.samples.iter().zip(w) {
                assert_eq!((s.dts + first, s.duration, s.key), (*dts, *dur, *key));
                assert_eq!(s.size as usize, bytes.len());
                if bias == 0 {
                    let at = s.offset as usize;
                    assert_eq!(&f[at..at + bytes.len()], &bytes[..]);
                } else {
                    assert!(s.offset > bias);
                }
                last_offset = last_offset.max(s.offset);
            }
        }
        assert!(last_offset > 0);
    }

    #[test]
    fn temp_mode_writes_a_moov_first_file_that_reads_back() {
        let d = dir("temp");
        let part = d.join("a.mp4.part.mp4");
        let mut w = Mp4Writer::create(&part, MdatMode::Temp).unwrap();
        let written = write_sample_movie(&mut w, 0);
        assert!(tmp_path(&part).exists());
        let media: usize = written.iter().flatten().map(|s| s.3.len()).sum();
        assert_eq!(w.bytes_written(), media as u64);
        let n = w.finish().unwrap();
        assert!(!tmp_path(&part).exists());
        let f = std::fs::read(&part).unwrap();
        assert_eq!(n, f.len() as u64);

        assert_eq!(top_level(&f), [*b"ftyp", *b"moov", *b"mdat"]);
        assert_eq!(&f[8..12], b"isom");
        let i = mp4::read_info(&mut Cursor::new(&f), Detail::Keyframes).unwrap();
        assert_eq!(i.frames, 60);
        assert_eq!(i.duration_100ns, 10_000_000);
        assert_eq!(i.keyframes_100ns, vec![0, 5_000_000]);
        assert_eq!(i.codec, *b"av01");
        assert_eq!((i.width, i.height, i.fps_milli), (1920, 1080, 60_000));
        assert!(i.has_audio);
        assert_eq!(i.audio_tracks, 2);
        assert_eq!(i.bit_depth, 8);
        let sum = mp4::read_info(&mut Cursor::new(&f), Detail::Summary).unwrap();
        assert_eq!((sum.bit_depth, sum.audio_tracks), (8, 2));

        let tables = mp4::read_tracks(&mut Cursor::new(&f)).unwrap();
        check_tables(&f, &tables, &written, 0);
        // Samples sit in mdat in the order they were written: interleaved by time.
        let mut by_offset: Vec<(u64, f64)> = tables
            .iter()
            .flat_map(|t| {
                t.samples
                    .iter()
                    .map(move |s| (s.offset, s.dts as f64 / t.timescale as f64))
            })
            .collect();
        by_offset.sort_by_key(|x| x.0);
        let mut latest = 0f64;
        for (_, t) in by_offset {
            assert!(latest - t <= 0.5, "drift {latest} vs {t}");
            latest = latest.max(t);
        }

        assert_eq!(
            mp4::read_marker(&mut Cursor::new(&f)).as_deref(),
            Some(r#"{"v":1,"from":"av1","srcBytes":56839023,"crf":32}"#)
        );
        assert_eq!(
            mp4::read_marker_path(&part),
            mp4::read_marker(&mut Cursor::new(&f))
        );
        let at = ftyp().len();
        let moov = &f[at..at + moov_len(&f)];
        let has = |k: &[u8]| moov.windows(4).any(|w| w == k);
        assert!(has(b"co64") && !has(b"stco") && !has(b"ctts"));
        assert!(moov_len(&f) as u64 <= moov_upper_bound(60, &[47, 47], 60));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn offsets_past_4_gib_still_parse() {
        let d = dir("bias");
        let part = d.join("b.mp4.part.mp4");
        let mut w = Mp4Writer::create(&part, MdatMode::Temp).unwrap();
        let written = write_sample_movie(&mut w, 0);
        w.add_offset_bias(4 << 30);
        w.finish().unwrap();
        let f = std::fs::read(&part).unwrap();
        let tables = mp4::read_tracks_path(&part).unwrap();
        check_tables(&f, &tables, &written, 4 << 30);
        let plain = {
            let p2 = d.join("c.mp4.part.mp4");
            let mut w = Mp4Writer::create(&p2, MdatMode::Temp).unwrap();
            write_sample_movie(&mut w, 0);
            w.finish().unwrap();
            mp4::read_tracks_path(&p2).unwrap()
        };
        for (a, b) in tables.iter().zip(&plain) {
            for (x, y) in a.samples.iter().zip(&b.samples) {
                assert_eq!(x.offset, y.offset + (4 << 30));
            }
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn reserved_mode_matches_temp_mode_in_place() {
        let d = dir("reserved");
        let temp = d.join("t.mp4.part.mp4");
        let mut w = Mp4Writer::create(&temp, MdatMode::Temp).unwrap();
        write_sample_movie(&mut w, 0);
        w.finish().unwrap();
        let tf = std::fs::read(&temp).unwrap();
        let real = moov_len(&tf) as u64;

        let part = d.join("r.shrink.mp4.part.mp4");
        let bound = moov_upper_bound(60, &[47, 47], 60);
        assert!(bound >= real + 8);
        let mut w = Mp4Writer::create(&part, MdatMode::Reserved { moov_bytes: bound }).unwrap();
        let written = write_sample_movie(&mut w, 0);
        assert!(!tmp_path(&part).exists());
        let n = w.finish().unwrap();
        let f = std::fs::read(&part).unwrap();
        assert_eq!(n, f.len() as u64);
        assert_eq!(f.len() as u64, tf.len() as u64 + bound - real);
        assert_eq!(top_level(&f), [*b"ftyp", *b"moov", *b"free", *b"mdat"]);
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".mdat.tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let info = |b: &[u8]| mp4::read_info(&mut Cursor::new(b), Detail::Keyframes).unwrap();
        assert_eq!(info(&f), info(&tf));
        check_tables(
            &f,
            &mp4::read_tracks(&mut Cursor::new(&f)).unwrap(),
            &written,
            0,
        );
        assert!(mp4::read_marker(&mut Cursor::new(&f)).is_some());

        // An exact reserve needs no free box; one byte short is an error, not a copy.
        let exact = d.join("e.mp4.part.mp4");
        let mut w = Mp4Writer::create(&exact, MdatMode::Reserved { moov_bytes: real }).unwrap();
        write_sample_movie(&mut w, 0);
        w.finish().unwrap();
        let ef = std::fs::read(&exact).unwrap();
        assert_eq!(ef.len(), tf.len());
        assert_eq!(top_level(&ef), [*b"ftyp", *b"moov", *b"mdat"]);
        for short in [real - 1, real + 7] {
            let p = d.join(format!("s{short}.mp4.part.mp4"));
            let mut w = Mp4Writer::create(&p, MdatMode::Reserved { moov_bytes: short }).unwrap();
            write_sample_movie(&mut w, 0);
            assert!(w.finish().is_err(), "reserve {short} of {real}");
        }
        assert!(Mp4Writer::create(&d.join("x.mp4"), MdatMode::Reserved { moov_bytes: 4 }).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn late_audio_and_copied_edit_lists_survive() {
        let d = dir("edits");
        let part = d.join("e.mp4.part.mp4");
        let mut w = Mp4Writer::create(&part, MdatMode::Temp).unwrap();
        write_sample_movie(&mut w, 1024);
        w.finish().unwrap();
        let t = mp4::read_tracks_path(&part).unwrap();
        assert!(t[0].edits.is_empty());
        let late = vec![
            Edit {
                segment_duration: 21, // 1024 / 48 kHz in ms
                media_time: -1,
                rate: 1,
            },
            Edit {
                segment_duration: 1003, // 47 * 1024 / 48 kHz in ms
                media_time: 0,
                rate: 1,
            },
        ];
        assert_eq!(t[1].edits, late);
        assert_eq!(t[2].edits, late);

        // A source's two-entry elst is copied verbatim, whatever the first dts.
        let copied = vec![
            Edit {
                segment_duration: 500,
                media_time: -1,
                rate: 1,
            },
            Edit {
                segment_duration: 900,
                media_time: 2048,
                rate: 1,
            },
        ];
        let p2 = d.join("c.mp4.part.mp4");
        let mut w = Mp4Writer::create(&p2, MdatMode::Temp).unwrap();
        let v = w.add_video(VideoTrack {
            edits: copied.clone(),
            ..video()
        });
        let a = w.add_audio(AudioTrack {
            edits: copied.clone(),
            ..audio("Game")
        });
        for i in 0..4 {
            w.write(v, i * 1500, 1500, i == 0, &frame(i as usize).0)
                .unwrap();
            w.write(a, i * 1024, 1024, true, &aac(1, 0)).unwrap();
        }
        w.finish().unwrap();
        let t = mp4::read_tracks_path(&p2).unwrap();
        assert_eq!(t[0].edits, copied);
        assert_eq!(t[1].edits, copied);
        let i = mp4::read_info_path(&p2, Detail::Keyframes).unwrap();
        // 500 ms empty, then media from 2048 ticks: (45 000 - 2048) / 90 kHz.
        assert_eq!(i.keyframes_100ns, vec![4_772_444]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn kept_tkhd_flags_and_groups() {
        let d = dir("tkhd");
        let p = d.join("k.mp4.part.mp4");
        let mut w = Mp4Writer::create(&p, MdatMode::Temp).unwrap();
        let v = w.add_video(video());
        let a = w.add_audio(AudioTrack {
            tkhd: Some((1, 0)),
            ..audio("SoundHandler")
        });
        let b = w.add_audio(AudioTrack {
            tkhd: Some((7, 2)),
            ..audio("SoundHandler")
        });
        for i in 0..3 {
            w.write(v, i * 1500, 1500, i == 0, &frame(i as usize).0)
                .unwrap();
            w.write(a, i * 1024, 1024, true, &aac(1, 0)).unwrap();
            w.write(b, i * 1024, 1024, true, &aac(2, 0)).unwrap();
        }
        w.finish().unwrap();
        let t = mp4::read_tracks_path(&p).unwrap();
        let kept: Vec<_> = t
            .iter()
            .map(|t| (t.tkhd_flags, t.alternate_group))
            .collect();
        assert_eq!(kept, [(3, 0), (1, 0), (7, 2)]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn write_rejects_bad_input_without_panicking() {
        let d = dir("bad");
        let part = d.join("b.mp4.part.mp4");
        let mut w = Mp4Writer::create(&part, MdatMode::Temp).unwrap();
        let v = w.add_video(video());
        let a = w.add_audio(audio("Game"));
        let kind = |r: io::Result<()>| r.unwrap_err().kind();
        w.write(v, 3000, 1500, true, &frame(0).0).unwrap();
        assert_eq!(
            kind(w.write(v, 1500, 1500, false, &frame(1).0)),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(w.write(9, 0, 1, true, &[1])),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(w.write(0, 0, 1, true, &[1])),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(w.write(v, 4500, 1500, false, &[0x30, 1])),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            kind(w.write(v, i64::MAX, 1500, false, &frame(1).0)),
            io::ErrorKind::InvalidInput
        );
        // Equal dts is allowed (non-decreasing).
        w.write(a, 0, 1024, true, &[1, 2]).unwrap();
        w.write(a, 0, 1024, true, &[3]).unwrap();
        assert_eq!(
            kind(w.write(a, -1, 1024, true, &[1])),
            io::ErrorKind::InvalidInput
        );
        // Dropping an unfinished `Temp` write removes its temp mdat.
        assert!(tmp_path(&part).exists());
        drop(w);
        assert!(!tmp_path(&part).exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn written_files_survive_garbage() {
        let d = dir("garbage");
        let part = d.join("g.mp4.part.mp4");
        let mut w = Mp4Writer::create(&part, MdatMode::Temp).unwrap();
        write_sample_movie(&mut w, 1024);
        w.finish().unwrap();
        let f = std::fs::read(&part).unwrap();
        let moov_end = ftyp().len() + moov_len(&f);
        for n in (0..moov_end + 16).step_by(7) {
            let _ = mp4::read_tracks(&mut Cursor::new(&f[..n]));
            let _ = mp4::read_marker(&mut Cursor::new(&f[..n]));
        }
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..2_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut g = f[..moov_end].to_vec();
            let at = (x % g.len() as u64) as usize;
            g[at] ^= (x >> 32) as u8 | 1;
            let _ = mp4::read_tracks(&mut Cursor::new(&g));
            let _ = mp4::read_marker(&mut Cursor::new(&g));
            let _ = mp4::read_info(&mut Cursor::new(&g), Detail::Keyframes);
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn av1c_comes_from_the_sequence_header() {
        let c = av1c_from_sequence_header(&TD_SH).unwrap();
        assert_eq!(c[0] >> 7, 1, "marker");
        assert_eq!(c[0] & 0x7f, 1, "version");
        assert_eq!(c[1] >> 5, 0, "seq_profile");
        assert_eq!(c[1] & 0x1f, 9, "seq_level_idx_0");
        assert_eq!(c[2] & 0x40, 0, "high_bitdepth");
        assert_eq!(c[2], 0b0000_1100, "4:2:0, main tier, 8-bit");
        assert_eq!(c[3], 0);
        assert_eq!(&c[4..], &TD_SH[2..]);
        assert_eq!(av1c_from_sequence_header(&TD_SH[..2]), None);
        assert_eq!(av1c_from_sequence_header(&[]), None);
    }

    #[test]
    fn file_is_the_part_until_finished() {
        let d = dir("file");
        let part = d.join("a.mp4.part");
        let w = Mp4Writer::create(&part, MdatMode::Reserved { moov_bytes: 4096 }).unwrap();
        let f = w.file().expect("open writer has a file");
        assert!(f.metadata().unwrap().is_file());
        assert!(part.exists());
        let t = Mp4Writer::create(&d.join("b.mp4.part"), MdatMode::Temp).unwrap();
        assert!(t.file().is_some());
        drop((w, t));
        let _ = std::fs::remove_dir_all(&d);
    }
}
