//! MP4 box reader for the library, the player and trim: duration, frame size, frame
//! rate, codec, audio presence and, on request, the video track's keyframe times.
//!
//! Two depths. `Detail::Summary` (the library scan) walks `moov` with seeks and reads
//! only the small header boxes plus the 12-byte `stsz` header, so a cold scan of a
//! 25-minute clip with a several-MB `moov` costs a few KB of reads. `Detail::Keyframes`
//! (player and trim) reads `moov` into memory and also parses `stts`, `ctts`, `stss`
//! and `elst` to get the presentation time of every sync sample.
//!
//! Garbage never panics: every read is bounded by its enclosing box and every count is
//! capped by the size of the box that holds it.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub duration_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub fps_milli: u32,
    pub codec: [u8; 4],
    pub has_audio: bool,
    /// Presentation times of the video sync samples, ascending. Empty in `Summary`.
    pub keyframes_100ns: Vec<i64>,
    pub frames: u32,
    /// Luma bit depth from `avcC`, `hvcC` or `av1C`; 8 when unknown.
    pub bit_depth: u8,
    /// The number of `soun` tracks; `has_audio == (audio_tracks > 0)`.
    pub audio_tracks: u32,
    /// The `hdlr` name of each `soun` track, in track order; its length is `audio_tracks`.
    pub audio_names: Vec<String>,
    /// The video sample entry's `colr nclx`, if it has one.
    pub colour: Option<Colour>,
}

/// What the video sample entry says about the format of a file, read from the entry
/// alone so it works on fragmented segments too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFormat {
    pub codec: [u8; 4],
    pub bit_depth: u8,
    pub colour: Option<Colour>,
}

/// Whether a file is HDR. Our writer uses 10-bit only for HDR10; a PQ (16) or HLG (18)
/// transfer counts too.
pub fn is_hdr(f: &VideoFormat) -> bool {
    f.bit_depth >= 10 || f.colour.is_some_and(|c| matches!(c.transfer, 16 | 18))
}

/// One `elst` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edit {
    /// In the movie timescale.
    pub segment_duration: u64,
    /// In the track timescale; -1 is an empty edit.
    pub media_time: i64,
    /// `media_rate_integer`.
    pub rate: i16,
}

/// A `colr nclx` box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

/// One sample of a non-fragmented track, from its sample tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleRef {
    pub offset: u64,
    pub size: u32,
    /// Decode time in the track timescale, from 0.
    pub dts: i64,
    pub duration: u32,
    pub key: bool,
}

/// A track of a non-fragmented MP4 with everything a writer needs to copy it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackTable {
    pub track_id: u32,
    pub handler: [u8; 4],
    /// The `hdlr` name.
    pub name: String,
    pub timescale: u32,
    pub tkhd_flags: u32,
    pub alternate_group: u16,
    pub edits: Vec<Edit>,
    /// The whole first `stsd` entry, its box header included.
    pub sample_entry: Vec<u8>,
    /// The AudioSpecificConfig from `esds`.
    pub asc: Option<Vec<u8>>,
    /// The `av1C` body.
    pub av1c: Option<Vec<u8>>,
    pub colour: Option<Colour>,
    pub samples: Vec<SampleRef>,
    /// The `ctts` runs, `(sample_count, offset)` in the track timescale (v0 unsigned,
    /// v1 signed); empty without a `ctts`. A sample is presented at its `dts` plus its
    /// offset. Media Foundation in a process shown Windows 10 writes a track whose first
    /// sample is after 0 with one constant run (a 6.2 writer moved such a track to 0).
    pub ctts: Vec<(u32, i64)>,
}

impl TrackTable {
    /// The composition offset of the first sample (track timescale): 0 without `ctts`.
    pub fn first_composition(&self) -> i64 {
        self.ctts.iter().find(|r| r.0 > 0).map_or(0, |r| r.1)
    }
}

#[derive(Debug, PartialEq)]
pub enum Mp4Error {
    NotMp4,
    NoVideo,
    Fragmented,
    Truncated,
    Io(String),
}

impl std::fmt::Display for Mp4Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mp4Error::NotMp4 => f.write_str("not an MP4 file"),
            Mp4Error::NoVideo => f.write_str("no video track"),
            Mp4Error::Fragmented => f.write_str("fragmented MP4"),
            Mp4Error::Truncated => f.write_str("truncated MP4"),
            Mp4Error::Io(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for Mp4Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Summary,
    Keyframes,
}

/// 100 ns ticks per second.
const TICKS: i128 = 10_000_000;
/// Largest `moov` read into memory in `Keyframes` mode. A 25-minute 1440p120 clip has a
/// few MB; anything near this is not a DejaVu clip.
const MAX_MOOV: u64 = 256 << 20;
/// Most samples treated as keys when a track has no `stss` (about 38 hours at 120 fps).
const MAX_SAMPLES: u64 = 1 << 24;
/// Most edit-list entries read; real files have one or two.
const MAX_EDITS: u64 = 1024;
/// Bytes of `stsd` read for the summary: the full-box header, entry count and the first
/// entry with its codec configuration box (`avcC` with its parameter sets, `av1C`).
const STSD_BYTES: u64 = 4096;
/// Bytes of a visual sample entry's body before its child boxes.
const VISUAL_ENTRY: usize = 78;
/// Bytes of a version 0 audio sample entry's body before its child boxes.
const AUDIO_ENTRY: usize = 28;
/// Largest `dejv` marker read.
const MAX_MARKER: u64 = 64 << 10;
/// Bytes of an `hdlr` body read: version and flags, predefined, type, 12 reserved and a
/// track name of up to 128 bytes.
const HDLR_BYTES: u64 = 12 + 12 + 128;

type Res<T> = Result<T, Mp4Error>;

fn io_err(e: std::io::Error) -> Mp4Error {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        Mp4Error::Truncated
    } else {
        Mp4Error::Io(e.to_string())
    }
}

/// Reads `p` with `read_info`.
pub fn read_info_path(p: &Path, detail: Detail) -> Res<MediaInfo> {
    // std opens with read, write and delete sharing, so a scan never blocks the
    // user's Delete or a save in progress.
    let mut f = std::fs::File::open(p).map_err(|e| Mp4Error::Io(e.to_string()))?;
    read_info(&mut f, detail)
}

/// Parses an MP4. The first box must be `ftyp`, and a `moov` must follow; top-level
/// boxes are skipped by size (`mdat` is never read).
pub fn read_info<R: Read + Seek>(r: &mut R, detail: Detail) -> Res<MediaInfo> {
    summarize(&movie(r, detail, false)?, detail)
}

/// Reads `p` with `video_format`.
pub fn video_format_path(p: &Path) -> Res<Option<VideoFormat>> {
    let mut f = std::fs::File::open(p).map_err(|e| Mp4Error::Io(e.to_string()))?;
    video_format(&mut f)
}

/// The codec, bit depth and colour of the first video track's sample entry; `None` when
/// there is no video track. Unlike `read_info` this accepts fragmented files, because
/// the buffer's `vid_` segments carry the sample entry in their `moov`.
pub fn video_format<R: Read + Seek>(r: &mut R) -> Res<Option<VideoFormat>> {
    let m = movie(r, Detail::Summary, true)?;
    Ok(m.tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .map(|v| VideoFormat {
            codec: v.codec,
            bit_depth: if v.bit_depth == 0 { 8 } else { v.bit_depth },
            colour: v.colour,
        }))
}

/// The parsed `moov`, read whole into memory in `Keyframes` mode.
fn movie<R: Read + Seek>(r: &mut R, detail: Detail, allow_fragmented: bool) -> Res<Movie> {
    let len = r.seek(SeekFrom::End(0)).map_err(io_err)?;
    let mut pos = match header(r, 0, len) {
        Ok(Some(h)) if &h.kind == b"ftyp" => h.end,
        Err(Mp4Error::Io(e)) => return Err(Mp4Error::Io(e)),
        _ => return Err(Mp4Error::NotMp4),
    };
    let mut moov = None;
    while let Some(h) = header(r, pos, len)? {
        if &h.kind == b"moov" && moov.is_none() {
            moov = Some((h.body, h.end));
        }
        pos = h.end;
    }
    let Some((body, end)) = moov else {
        return Err(Mp4Error::NotMp4);
    };
    match detail {
        Detail::Summary => parse_moov(r, body, end, detail, allow_fragmented),
        Detail::Keyframes => {
            let n = end - body;
            if n > MAX_MOOV {
                return Err(Mp4Error::Io(format!("moov box of {n} bytes is too large")));
            }
            let mut buf = vec![0u8; n as usize];
            r.seek(SeekFrom::Start(body)).map_err(io_err)?;
            r.read_exact(&mut buf).map_err(io_err)?;
            parse_moov(&mut Cursor::new(buf), 0, n, detail, allow_fragmented)
        }
    }
}

/// The largest key at or before `t`; the first key if `t` precedes all keys; 0 if
/// there are none. `keys` is ascending.
pub fn snap_before(keys: &[i64], t: i64) -> i64 {
    match keys.partition_point(|&k| k <= t) {
        0 => keys.first().copied().unwrap_or(0),
        n => keys[n - 1],
    }
}

/// `"120 fps"`: the rate rounded to whole frames per second.
pub fn fps_label(fps_milli: u32) -> String {
    format!("{} fps", (fps_milli as u64 + 500) / 1000)
}

struct BoxHdr {
    kind: [u8; 4],
    /// Offset of the first body byte.
    body: u64,
    /// Offset one past the last byte.
    end: u64,
}

impl BoxHdr {
    fn len(&self) -> u64 {
        self.end - self.body
    }
}

/// The box at `pos`, which must end by `limit`. `None` when fewer than 8 bytes remain
/// (trailing padding). Size 1 means a 64-bit size follows; size 0 runs to `limit`.
fn header<R: Read + Seek>(r: &mut R, pos: u64, limit: u64) -> Res<Option<BoxHdr>> {
    if limit.saturating_sub(pos) < 8 {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(pos)).map_err(io_err)?;
    let mut h = [0u8; 8];
    r.read_exact(&mut h).map_err(io_err)?;
    let kind = [h[4], h[5], h[6], h[7]];
    let (size, hlen) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
        1 => {
            if limit - pos < 16 {
                return Err(Mp4Error::Truncated);
            }
            let mut l = [0u8; 8];
            r.read_exact(&mut l).map_err(io_err)?;
            (u64::from_be_bytes(l), 16)
        }
        0 => (limit - pos, 8),
        s => (s as u64, 8),
    };
    if size < hlen {
        return Err(Mp4Error::Truncated);
    }
    let end = pos.checked_add(size).ok_or(Mp4Error::Truncated)?;
    if end > limit {
        return Err(Mp4Error::Truncated);
    }
    Ok(Some(BoxHdr {
        kind,
        body: pos + hlen,
        end,
    }))
}

/// Calls `f` for each child box of the range `[start, end)`.
fn children<R: Read + Seek>(
    r: &mut R,
    start: u64,
    end: u64,
    mut f: impl FnMut(&mut R, BoxHdr) -> Res<()>,
) -> Res<()> {
    let mut pos = start;
    while let Some(h) = header(r, pos, end)? {
        pos = h.end;
        f(r, h)?;
    }
    Ok(())
}

/// Up to `max` bytes of a box body.
fn body<R: Read + Seek>(r: &mut R, h: &BoxHdr, max: u64) -> Res<Vec<u8>> {
    let n = h.len().min(max);
    let mut buf = vec![0u8; n as usize];
    r.seek(SeekFrom::Start(h.body)).map_err(io_err)?;
    r.read_exact(&mut buf).map_err(io_err)?;
    Ok(buf)
}

/// Big-endian reads from a box body; running off the end is `Truncated`.
struct Bytes<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Bytes<'a> {
    fn new(b: &'a [u8]) -> Self {
        Bytes { b, at: 0 }
    }
    fn take<const N: usize>(&mut self) -> Res<[u8; N]> {
        let end = self.at.checked_add(N).ok_or(Mp4Error::Truncated)?;
        let s = self.b.get(self.at..end).ok_or(Mp4Error::Truncated)?;
        self.at = end;
        Ok(s.try_into().expect("slice of N bytes"))
    }
    fn skip(&mut self, n: usize) -> Res<()> {
        let end = self.at.checked_add(n).ok_or(Mp4Error::Truncated)?;
        if end > self.b.len() {
            return Err(Mp4Error::Truncated);
        }
        self.at = end;
        Ok(())
    }
    fn u8(&mut self) -> Res<u8> {
        Ok(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Res<u16> {
        Ok(u16::from_be_bytes(self.take()?))
    }
    fn u32(&mut self) -> Res<u32> {
        Ok(u32::from_be_bytes(self.take()?))
    }
    fn u64(&mut self) -> Res<u64> {
        Ok(u64::from_be_bytes(self.take()?))
    }
    /// Entries left, each `size` bytes.
    fn room(&self, size: usize) -> u64 {
        ((self.b.len() - self.at) / size) as u64
    }
}

/// Reads a full box's version byte and skips its flags.
fn version(b: &mut Bytes) -> Res<u8> {
    let v = b.u8()?;
    b.skip(3)?;
    Ok(v)
}

/// `(timescale, duration)` of an `mvhd` or `mdhd`: both share this layout.
fn time_header(b: &[u8]) -> Res<(u32, u64)> {
    let mut b = Bytes::new(b);
    if version(&mut b)? == 1 {
        b.skip(16)?;
        Ok((b.u32()?, b.u64()?))
    } else {
        b.skip(8)?;
        Ok((b.u32()?, b.u32()? as u64))
    }
}

#[derive(Default)]
struct Track {
    handler: [u8; 4],
    timescale: u32,
    duration: u64,
    codec: [u8; 4],
    width: u32,
    height: u32,
    tkhd_width: u32,
    tkhd_height: u32,
    samples: u32,
    /// `(sample_count, sample_delta)`.
    stts: Vec<(u32, u32)>,
    /// `(sample_count, composition_offset)`.
    ctts: Vec<(u32, i64)>,
    /// 1-based sync sample numbers; `None` means every sample is a sync sample.
    stss: Option<Vec<u32>>,
    edits: Vec<Edit>,
    /// 0 until a codec configuration box gives it.
    bit_depth: u8,
    /// The `hdlr` name.
    name: String,
    colour: Option<Colour>,
}

#[derive(Default)]
struct Movie {
    timescale: u32,
    duration: u64,
    tracks: Vec<Track>,
}

fn parse_moov<R: Read + Seek>(
    r: &mut R,
    start: u64,
    end: u64,
    detail: Detail,
    allow_fragmented: bool,
) -> Res<Movie> {
    let mut m = Movie::default();
    children(r, start, end, |r, h| {
        match &h.kind {
            b"mvex" if !allow_fragmented => return Err(Mp4Error::Fragmented),
            b"mvhd" => (m.timescale, m.duration) = time_header(&body(r, &h, 32)?)?,
            b"trak" => {
                let mut t = Track::default();
                parse_trak(r, &h, detail, &mut t)?;
                m.tracks.push(t);
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(m)
}

fn parse_trak<R: Read + Seek>(r: &mut R, trak: &BoxHdr, detail: Detail, t: &mut Track) -> Res<()> {
    children(r, trak.body, trak.end, |r, h| {
        match &h.kind {
            b"tkhd" => parse_tkhd(&body(r, &h, 96)?, t)?,
            b"edts" => children(r, h.body, h.end, |r, e| {
                if &e.kind == b"elst" {
                    parse_elst(&body(r, &e, 8 + MAX_EDITS * 20)?, t)?;
                }
                Ok(())
            })?,
            b"mdia" => parse_mdia(r, &h, detail, t)?,
            _ => {}
        }
        Ok(())
    })
}

fn parse_mdia<R: Read + Seek>(r: &mut R, mdia: &BoxHdr, detail: Detail, t: &mut Track) -> Res<()> {
    children(r, mdia.body, mdia.end, |r, h| {
        match &h.kind {
            b"mdhd" => (t.timescale, t.duration) = time_header(&body(r, &h, 32)?)?,
            b"hdlr" => {
                let b = body(r, &h, HDLR_BYTES)?;
                let mut b = Bytes::new(&b);
                b.skip(8)?;
                t.handler = b.take()?;
                t.name = hdlr_name(&b.b[b.at..]);
            }
            b"minf" => children(r, h.body, h.end, |r, s| {
                if &s.kind == b"stbl" {
                    parse_stbl(r, &s, detail, t)?;
                }
                Ok(())
            })?,
            _ => {}
        }
        Ok(())
    })
}

fn parse_stbl<R: Read + Seek>(r: &mut R, stbl: &BoxHdr, detail: Detail, t: &mut Track) -> Res<()> {
    // The sample tables are only worth reading for the video track. hdlr precedes minf
    // in every real file; if it did not, the tables are read anyway.
    let tables = detail == Detail::Keyframes && matches!(&t.handler, b"vide" | [0, 0, 0, 0]);
    children(r, stbl.body, stbl.end, |r, h| {
        match &h.kind {
            b"stsd" => parse_stsd(&body(r, &h, STSD_BYTES)?, t)?,
            b"stsz" => {
                let b = body(r, &h, 12)?;
                let mut b = Bytes::new(&b);
                b.skip(8)?;
                t.samples = b.u32()?;
            }
            b"stts" if tables => {
                let b = body(r, &h, u64::MAX)?;
                let mut b = Bytes::new(&b);
                version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(8));
                t.stts = (0..n)
                    .map(|_| Ok((b.u32()?, b.u32()?)))
                    .collect::<Res<_>>()?;
            }
            b"ctts" if tables => {
                let b = body(r, &h, u64::MAX)?;
                let mut b = Bytes::new(&b);
                let v = version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(8));
                t.ctts = (0..n)
                    .map(|_| {
                        let count = b.u32()?;
                        let raw = b.u32()?;
                        // v0 offsets are unsigned, v1 signed.
                        let off = if v == 0 {
                            raw as i64
                        } else {
                            raw as i32 as i64
                        };
                        Ok((count, off))
                    })
                    .collect::<Res<_>>()?;
            }
            b"stss" if tables => {
                let b = body(r, &h, u64::MAX)?;
                let mut b = Bytes::new(&b);
                version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(4));
                t.stss = Some((0..n).map(|_| b.u32()).collect::<Res<_>>()?);
            }
            _ => {}
        }
        Ok(())
    })
}

/// The name in an `hdlr` body after the handler type: 12 reserved bytes, then a
/// NUL-terminated string.
fn hdlr_name(after_type: &[u8]) -> String {
    let name = after_type.get(12..).unwrap_or(&[]);
    let name = name.split(|&c| c == 0).next().unwrap_or(&[]);
    String::from_utf8_lossy(name).into_owned()
}

/// A `colr nclx` body.
fn nclx(c: &[u8]) -> Option<Colour> {
    if c.len() >= 11 && &c[..4] == b"nclx" {
        Some(Colour {
            primaries: u16::from_be_bytes([c[4], c[5]]),
            transfer: u16::from_be_bytes([c[6], c[7]]),
            matrix: u16::from_be_bytes([c[8], c[9]]),
            full_range: c[10] & 0x80 != 0,
        })
    } else {
        None
    }
}

fn parse_tkhd(b: &[u8], t: &mut Track) -> Res<()> {
    let mut b = Bytes::new(b);
    let skip = if version(&mut b)? == 1 { 84 } else { 72 };
    b.skip(skip)?;
    // 16.16 fixed point.
    t.tkhd_width = b.u32()? >> 16;
    t.tkhd_height = b.u32()? >> 16;
    Ok(())
}

fn parse_stsd(b: &[u8], t: &mut Track) -> Res<()> {
    let mut b = Bytes::new(b);
    version(&mut b)?;
    if b.u32()? == 0 {
        return Ok(());
    }
    let size = b.u32()? as usize;
    t.codec = b.take()?;
    // The entry body, cut to what was read.
    let entry = &b.b[b.at..b.b.len().min(b.at + size.saturating_sub(8))];
    // A visual sample entry: 6 reserved, data reference index, 16 pre-defined/reserved.
    if entry.len() >= 28 {
        t.width = u16::from_be_bytes([entry[24], entry[25]]) as u32;
        t.height = u16::from_be_bytes([entry[26], entry[27]]) as u32;
    }
    if let Some(kids) = entry.get(VISUAL_ENTRY..) {
        t.bit_depth = config_bit_depth(kids);
        t.colour = boxes(kids).find_map(|(k, c)| if &k == b"colr" { nclx(c) } else { None });
    }
    Ok(())
}

/// The luma bit depth from the codec configuration box among a visual sample entry's
/// children; 0 when there is none.
fn config_bit_depth(kids: &[u8]) -> u8 {
    for (kind, b) in boxes(kids) {
        match &kind {
            b"av1C" if b.len() >= 3 => {
                return match (b[2] & 0x40 != 0, b[2] & 0x20 != 0) {
                    (true, true) => 12,
                    (true, false) => 10,
                    _ => 8,
                };
            }
            b"hvcC" if b.len() >= 18 => return (b[17] & 7) + 8,
            b"avcC" if b.len() >= 6 => return avcc_bit_depth(b),
            _ => {}
        }
    }
    0
}

/// `avcC`: the high profiles' extension carries `bit_depth_luma_minus8` after the
/// parameter sets; without it the profile decides.
fn avcc_bit_depth(b: &[u8]) -> u8 {
    let profile = b[1];
    // Skips `n` length-prefixed parameter sets starting at `at`.
    let sets = |mut at: usize, n: u8| -> Option<usize> {
        for _ in 0..n {
            let len = u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]) as usize;
            at = at.checked_add(2 + len)?;
        }
        Some(at)
    };
    let ext = || -> Option<u8> {
        let at = sets(6, b[5] & 0x1f)?;
        let at = sets(at + 1, *b.get(at)?)?;
        // chroma_format, then bit_depth_luma_minus8.
        Some((b.get(at + 1)? & 7) + 8)
    };
    match profile {
        100 | 110 | 122 | 144 | 244 => ext().unwrap_or(if profile == 100 { 8 } else { 10 }),
        _ => 8,
    }
}

fn parse_elst(b: &[u8], t: &mut Track) -> Res<()> {
    t.edits = elst_entries(b)?;
    Ok(())
}

fn elst_entries(b: &[u8]) -> Res<Vec<Edit>> {
    let mut b = Bytes::new(b);
    let v = version(&mut b)?;
    let size = if v == 1 { 20 } else { 12 };
    let n = (b.u32()? as u64).min(b.room(size)).min(MAX_EDITS);
    (0..n)
        .map(|_| {
            let (segment_duration, media_time) = if v == 1 {
                (b.u64()?, b.u64()? as i64)
            } else {
                (b.u32()? as u64, b.u32()? as i32 as i64)
            };
            let rate = b.u16()? as i16;
            b.skip(2)?; // media_rate_fraction
            Ok(Edit {
                segment_duration,
                media_time,
                rate,
            })
        })
        .collect()
}

/// `v` in `scale` units as 100 ns, rounded to nearest.
fn to_100ns(v: i128, scale: u32) -> i64 {
    let s = scale as i128;
    let n = v * TICKS;
    let q = if n >= 0 {
        (n + s / 2) / s
    } else {
        (n - s / 2) / s
    };
    q.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

fn summarize(m: &Movie, detail: Detail) -> Res<MediaInfo> {
    let v = m
        .tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .ok_or(Mp4Error::NoVideo)?;
    if v.timescale == 0 {
        return Err(Mp4Error::NoVideo);
    }
    let duration_100ns = if v.duration > 0 {
        to_100ns(v.duration as i128, v.timescale)
    } else if m.timescale > 0 {
        to_100ns(m.duration as i128, m.timescale)
    } else {
        0
    };
    let fps_milli = if duration_100ns > 0 {
        let n = v.samples as i128 * 1000 * TICKS;
        let d = duration_100ns as i128;
        ((n + d / 2) / d).min(u32::MAX as i128) as u32
    } else {
        0
    };
    let (width, height) = if v.width > 0 && v.height > 0 {
        (v.width, v.height)
    } else {
        (v.tkhd_width, v.tkhd_height)
    };
    let audio_names: Vec<String> = m
        .tracks
        .iter()
        .filter(|t| &t.handler == b"soun")
        .map(|t| t.name.clone())
        .collect();
    let audio_tracks = audio_names.len() as u32;
    Ok(MediaInfo {
        duration_100ns,
        width,
        height,
        fps_milli,
        codec: v.codec,
        has_audio: audio_tracks > 0,
        keyframes_100ns: match detail {
            Detail::Summary => Vec::new(),
            Detail::Keyframes => keyframes(v, m.timescale),
        },
        frames: v.samples,
        bit_depth: if v.bit_depth == 0 { 8 } else { v.bit_depth },
        audio_tracks,
        audio_names,
        colour: v.colour,
    })
}

/// Presentation times of the sync samples:
/// `pts = dts + ctts - elst_media_time + empty_edit_offset`, in 100 ns, ascending.
fn keyframes(t: &Track, movie_scale: u32) -> Vec<i64> {
    let total: u64 = t.stts.iter().map(|&(c, _)| c as u64).sum();
    let mut keys: Vec<u64> = match &t.stss {
        Some(s) => {
            let mut k: Vec<u64> = s
                .iter()
                .filter(|&&n| n >= 1 && (n as u64) <= total)
                .map(|&n| n as u64 - 1)
                .collect();
            k.sort_unstable();
            k.dedup();
            k
        }
        None => (0..total.min(t.samples as u64).min(MAX_SAMPLES)).collect(),
    };
    keys.truncate(MAX_SAMPLES as usize);
    let mut out = presentation_times(t, movie_scale, keys);
    out.sort_unstable();
    out.dedup();
    out
}

/// `pts = dts + ctts - elst_media_time + empty_edit_offset` of the samples `keys`
/// (0-based, ascending), in 100 ns, in the order given.
fn presentation_times(t: &Track, movie_scale: u32, keys: Vec<u64>) -> Vec<i64> {
    // Empty edits before the first media edit delay the track; the media edit's
    // media_time removes the composition (B-frame) delay.
    let (mut empty, mut media_time) = (0i128, 0i128);
    for e in &t.edits {
        if e.media_time >= 0 {
            media_time = e.media_time as i128;
            break;
        }
        empty += e.segment_duration as i128;
    }
    let empty_media = if movie_scale > 0 {
        empty * t.timescale as i128 / movie_scale as i128
    } else {
        0
    };
    let shift = empty_media - media_time;

    // Two cursors over the run-length tables; keys are ascending.
    let (mut si, mut s_first, mut s_dts) = (0usize, 0u64, 0i128);
    let (mut ci, mut c_first) = (0usize, 0u64);
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        while si < t.stts.len() && k >= s_first + t.stts[si].0 as u64 {
            let (c, d) = t.stts[si];
            s_first += c as u64;
            s_dts += c as i128 * d as i128;
            si += 1;
        }
        let Some(&(_, delta)) = t.stts.get(si) else {
            break;
        };
        let dts = s_dts + (k - s_first) as i128 * delta as i128;
        while ci < t.ctts.len() && k >= c_first + t.ctts[ci].0 as u64 {
            c_first += t.ctts[ci].0 as u64;
            ci += 1;
        }
        let ct = t.ctts.get(ci).map_or(0, |&(_, o)| o as i128);
        out.push(to_100ns(dts + ct + shift, t.timescale));
    }
    out
}

/// Reads `p` with `read_frame_times`.
pub fn read_frame_times_path(p: &Path) -> Res<Vec<i64>> {
    let mut f = std::fs::File::open(p).map_err(|e| Mp4Error::Io(e.to_string()))?;
    read_frame_times(&mut f)
}

/// The presentation time of every video sample (as for the keyframes), ascending, in
/// 100 ns: the times a decoder emits the frames at, in order. What verify compares a
/// shrunk clip's decoded frames against without decoding the source.
pub fn read_frame_times<R: Read + Seek>(r: &mut R) -> Res<Vec<i64>> {
    let m = movie(r, Detail::Keyframes, false)?;
    let v = m
        .tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .filter(|t| t.timescale > 0)
        .ok_or(Mp4Error::NoVideo)?;
    let total: u64 = v.stts.iter().map(|&(c, _)| c as u64).sum();
    let n = total.min(v.samples as u64).min(MAX_SAMPLES);
    let mut out = presentation_times(v, m.timescale, (0..n).collect());
    out.sort_unstable();
    Ok(out)
}

/// The video sync samples of a fragmented MP4 (an engine segment), read from its
/// `moof` boxes: the truth Media Foundation's fragmented source gets wrong. It flags
/// the first sample of the second fragment as a clean point whatever its `trun` flags
/// say, and a save copied that onto the clip's `stss` as a false key.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FragmentKeys {
    /// Presentation times of the sync samples, ascending.
    pub keys_100ns: Vec<i64>,
    /// End of the last sample read (pts + duration, the latest). Samples past it (a
    /// fragment cut off by a crash) are not covered.
    pub end_100ns: i64,
    pub samples: u32,
    /// Every video sample in decode (`trun`) order, with the times ffprobe reports.
    /// Media Foundation's reader mis-times a fragment whose key is not its first
    /// sample (it starts the fragment at the key's `tfra` time), so a copy takes the
    /// `n`-th sample's time and key flag from here.
    pub frames: Vec<FragmentFrame>,
}

/// One video sample of a fragmented MP4, from its `trun`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FragmentFrame {
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub key: bool,
    /// Bytes of the sample (`trun` size, else the `tfhd` or `trex` default): what ties a
    /// sample Media Foundation reads to its `trun` entry, as its time cannot.
    pub size: u32,
    /// Which `moof` holds it, counted from 0.
    pub fragment: u32,
}

/// How far a sample time read through Media Foundation may sit from the time computed
/// here and still be the same sample: well under a frame at any rate DejaVu records.
pub const KEY_MATCH_100NS: i64 = 10_000;

impl FragmentKeys {
    /// Whether the sample at `pts_100ns`, which Media Foundation reported as a clean
    /// point or not (`reported`), is a key. The fragments decide where they reach;
    /// past their end (a cut-off fragment) the report stands.
    pub fn is_key(&self, pts_100ns: i64, reported: bool) -> bool {
        if pts_100ns >= self.end_100ns {
            return reported;
        }
        let i = self
            .keys_100ns
            .partition_point(|&k| k < pts_100ns - KEY_MATCH_100NS);
        self.keys_100ns
            .get(i)
            .is_some_and(|&k| (k - pts_100ns).abs() <= KEY_MATCH_100NS)
    }
}

/// How far a Media Foundation sample time may sit from the `trun` time of the same
/// sample before the two are taken to be different samples (the reader skipped or
/// added one): well past the ~300 ms the reader's fragment error reaches.
pub const FRAME_MATCH_100NS: i64 = 10_000_000;

/// Bytes Media Foundation's reader may put in front of a video sample it flags as a
/// clean point: H.264 gets its SPS and PPS (35 bytes measured on a 1280x720 segment),
/// AV1 its sequence header (14 bytes measured). Room for HDR VUI and more.
pub const CLEAN_POINT_HEADER_MAX: u32 = 4096;

/// Whether a sample of `read` bytes the reader flagged `clean_point` is the `trun`
/// sample of `want` bytes: the same size, or a clean point a header longer.
pub fn same_sample(read: u32, clean_point: bool, want: u32) -> bool {
    read == want || (clean_point && read > want && read - want <= CLEAN_POINT_HEADER_MAX)
}

/// Why a `FrameMap` stopped trusting the `trun` boxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parted {
    /// The reader's time was over `FRAME_MATCH_100NS` from the sample's `trun` time.
    Time,
    /// The reader's sample is not the size of the `trun` sample at its index: the
    /// reader skipped or added one, and every later index would take its
    /// neighbour's time and key flag.
    Size { read: u32, want: u32 },
}

/// Hands each video sample read through Media Foundation from a fragmented file the
/// time, duration and key flag of the sample at the same index in its `trun` boxes.
/// The `trun` times sit on the reader's timeline through the offset of the first
/// sample. Each sample must match its `trun` entry by size (`same_sample`) and lie
/// within `FRAME_MATCH_100NS` of its time; the first that does not, and every sample
/// after it in the file, gets `None` (today's path: the reader's time,
/// `FragmentKeys::is_key`), as does a sample past the parsed ones.
#[derive(Debug, Clone)]
pub struct FrameMap<'a> {
    frames: &'a [FragmentFrame],
    read: usize,
    offset: Option<i64>,
    /// The index where the reader and the `trun` boxes parted, and why.
    parted: Option<(usize, Parted)>,
}

impl<'a> FrameMap<'a> {
    pub fn new(frames: &'a [FragmentFrame]) -> Self {
        FrameMap {
            frames,
            read: 0,
            offset: None,
            parted: None,
        }
    }

    /// The true time of the next video sample, which the reader timed `reader_100ns`
    /// and handed over as `size` bytes, flagged `clean_point` or not.
    pub fn next(
        &mut self,
        reader_100ns: i64,
        size: u32,
        clean_point: bool,
    ) -> Option<FragmentFrame> {
        let n = self.read;
        self.read += 1;
        if self.parted.is_some() {
            return None;
        }
        let f = *self.frames.get(n)?;
        if !same_sample(size, clean_point, f.size) {
            self.parted = Some((
                n,
                Parted::Size {
                    read: size,
                    want: f.size,
                },
            ));
            return None;
        }
        let offset = *self.offset.get_or_insert(reader_100ns - f.pts_100ns);
        let pts = f.pts_100ns + offset;
        if (reader_100ns - pts).abs() > FRAME_MATCH_100NS {
            self.parted = Some((n, Parted::Time));
            return None;
        }
        Some(FragmentFrame {
            pts_100ns: pts,
            ..f
        })
    }

    /// Video samples read so far.
    pub fn read(&self) -> usize {
        self.read
    }

    /// Why the copy did not take every sample from the `trun` boxes, for the log;
    /// `None` when the reader read exactly the parsed samples and they all matched.
    pub fn mismatch(&self) -> Option<String> {
        let parsed = self.frames.len();
        let read = self.read;
        match self.parted {
            Some((n, Parted::Time)) => Some(format!(
                "reader time of video sample {n} is over a second from its fragment time;                  reader times from there on ({read} read, {parsed} in the fragments)"
            )),
            Some((n, Parted::Size { read: got, want })) => Some(format!(
                "video sample {n} reads {got} bytes, {want} in its fragment;                  reader times from there on ({read} read, {parsed} in the fragments)"
            )),
            None if read != parsed => Some(format!(
                "{read} video samples read, {parsed} in the fragments"
            )),
            None => None,
        }
    }
}

/// Keeps every sample time written to one output stream after the one before: the
/// MP4 sink writer silently drops a sample whose time does not move forward (its
/// `WriteSample` still returns OK), so a time that would not is moved to one
/// `step_100ns` past the previous, and counted.
#[derive(Debug, Clone, Default)]
pub struct Forward {
    last: Option<i64>,
    step: i64,
    /// Samples moved forward.
    pub nudged: u64,
    /// Samples passed.
    pub written: u64,
}

impl Forward {
    pub fn new(step_100ns: i64) -> Self {
        Forward {
            step: step_100ns.max(1),
            ..Forward::default()
        }
    }

    /// The time to write a sample timed `t` at.
    pub fn time(&mut self, t: i64) -> i64 {
        let t = match self.last {
            Some(last) if t < last + self.step => {
                self.nudged += 1;
                last + self.step
            }
            _ => t,
        };
        self.last = Some(t);
        self.written += 1;
        t
    }

    /// Passes `t` unchanged, for a stream whose order is its own (composition offsets
    /// reorder it); a time that does not move forward is still counted in `nudged`, so
    /// the log shows what the writer may have dropped.
    pub fn pass(&mut self, t: i64) -> i64 {
        if self.last.is_some_and(|last| t < last + self.step) {
            self.nudged += 1;
        }
        self.last = Some(self.last.map_or(t, |last| last.max(t)));
        self.written += 1;
        t
    }
}

/// Largest `moof` read into memory; MF writes about one per third of a second.
const MAX_MOOF: u64 = 64 << 20;
/// `sample_is_non_sync_sample` in the sample flags.
const NON_SYNC: u32 = 0x1_0000;

#[derive(Debug, Clone, Copy, Default)]
struct Trex {
    duration: u32,
    size: u32,
    flags: u32,
}

/// Reads `p` with `fragment_keys`.
pub fn fragment_keys_path(p: &Path) -> Res<FragmentKeys> {
    let mut f = std::fs::File::open(p).map_err(|e| Mp4Error::Io(e.to_string()))?;
    fragment_keys(&mut f)
}

/// The video track's sync samples from every `moof` up to the first damaged box. `Err`
/// when the file is not a fragmented MP4 with a video track.
pub fn fragment_keys<R: Read + Seek>(r: &mut R) -> Res<FragmentKeys> {
    let len = r.seek(SeekFrom::End(0)).map_err(io_err)?;
    let mut pos = match header(r, 0, len) {
        Ok(Some(h)) if &h.kind == b"ftyp" => h.end,
        Err(Mp4Error::Io(e)) => return Err(Mp4Error::Io(e)),
        _ => return Err(Mp4Error::NotMp4),
    };
    // (track id, timescale, trex defaults) of the video track, from moov.
    let mut video: Option<(u32, u32, Trex)> = None;
    let mut out = FragmentKeys::default();
    // Decode time where the next fragment starts without a tfdt, in media units.
    let mut next_dts = 0i128;
    // Fragments read so far.
    let mut moofs = 0u32;
    // A truncated tail (a crash mid-fragment) ends the walk, keeping what came before.
    while let Ok(Some(h)) = header(r, pos, len) {
        pos = h.end;
        match &h.kind {
            b"moov" if video.is_none() => {
                if h.len() > MAX_MOOV {
                    return Err(Mp4Error::Io("moov box is too large".into()));
                }
                video = Some(fragment_video_track(&body(r, &h, MAX_MOOV)?)?);
            }
            b"moof" => {
                let Some((id, scale, trex)) = video else {
                    return Err(Mp4Error::NotMp4);
                };
                if h.len() > MAX_MOOF {
                    break;
                }
                let Ok(b) = body(r, &h, MAX_MOOF) else { break };
                if parse_moof(&b, id, scale, trex, moofs, &mut next_dts, &mut out).is_err() {
                    break;
                }
                moofs += 1;
            }
            _ => {}
        }
    }
    if video.is_none() {
        return Err(Mp4Error::NotMp4);
    }
    out.keys_100ns.sort_unstable();
    out.keys_100ns.dedup();
    Ok(out)
}

/// The child boxes of an in-memory body, `(kind, body)`, up to the first one that
/// does not fit.
fn boxes(b: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let h = b.get(at..at.checked_add(8)?)?;
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let kind = [h[4], h[5], h[6], h[7]];
        let (start, end) = match size {
            0 => (at + 8, b.len()),
            1 => {
                let l = b.get(at + 8..at.checked_add(16)?)?;
                let n = u64::from_be_bytes(l.try_into().ok()?);
                (at + 16, at.checked_add(usize::try_from(n).ok()?)?)
            }
            n => (at + 8, at.checked_add(n)?),
        };
        if end > b.len() || end < start {
            return None;
        }
        at = end;
        Some((kind, &b[start..end]))
    })
}

/// The video track of a fragmented `moov`: track id, media timescale and its `trex`.
fn fragment_video_track(moov: &[u8]) -> Res<(u32, u32, Trex)> {
    let mut tracks: Vec<(u32, u32, [u8; 4])> = Vec::new();
    let mut trex: Vec<(u32, Trex)> = Vec::new();
    for (kind, b) in boxes(moov) {
        match &kind {
            b"trak" => {
                let (mut id, mut scale, mut handler) = (0u32, 0u32, [0u8; 4]);
                for (k, t) in boxes(b) {
                    match &k {
                        b"tkhd" => {
                            let mut t = Bytes::new(t);
                            let skip = if version(&mut t)? == 1 { 16 } else { 8 };
                            t.skip(skip)?;
                            id = t.u32()?;
                        }
                        b"mdia" => {
                            for (k, m) in boxes(t) {
                                match &k {
                                    b"mdhd" => scale = time_header(m)?.0,
                                    b"hdlr" => {
                                        let mut m = Bytes::new(m);
                                        m.skip(8)?;
                                        handler = m.take()?;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                tracks.push((id, scale, handler));
            }
            b"mvex" => {
                for (k, t) in boxes(b) {
                    if &k == b"trex" {
                        let mut t = Bytes::new(t);
                        version(&mut t)?;
                        let id = t.u32()?;
                        t.skip(4)?; // sample description index
                        let duration = t.u32()?;
                        let size = t.u32()?;
                        let flags = t.u32()?;
                        trex.push((
                            id,
                            Trex {
                                duration,
                                size,
                                flags,
                            },
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    let (id, scale, _) = tracks
        .into_iter()
        .find(|t| &t.2 == b"vide" && t.1 > 0)
        .ok_or(Mp4Error::NoVideo)?;
    let defaults = trex
        .into_iter()
        .find(|t| t.0 == id)
        .map(|t| t.1)
        .ok_or(Mp4Error::NotMp4)?;
    Ok((id, scale, defaults))
}

/// Adds one `moof`'s video samples to `out`. All or nothing: a damaged fragment adds
/// no samples.
fn parse_moof(
    moof: &[u8],
    id: u32,
    scale: u32,
    trex: Trex,
    fragment: u32,
    next_dts: &mut i128,
    out: &mut FragmentKeys,
) -> Res<()> {
    let mut add = FragmentKeys::default();
    let mut dts_after = *next_dts;
    for (kind, traf) in boxes(moof) {
        if &kind != b"traf" {
            continue;
        }
        let (mut duration, mut flags, mut size) = (trex.duration, trex.flags, trex.size);
        let mut ours = false;
        let mut dts = dts_after;
        for (k, b) in boxes(traf) {
            match &k {
                b"tfhd" => {
                    let mut b = Bytes::new(b);
                    let f = b.u32()? & 0xff_ffff;
                    ours = b.u32()? == id;
                    if f & 0x01 != 0 {
                        b.skip(8)?; // base data offset
                    }
                    if f & 0x02 != 0 {
                        b.skip(4)?; // sample description index
                    }
                    if f & 0x08 != 0 {
                        duration = b.u32()?;
                    }
                    if f & 0x10 != 0 {
                        size = b.u32()?;
                    }
                    if f & 0x20 != 0 {
                        flags = b.u32()?;
                    }
                }
                b"tfdt" if ours => {
                    let mut b = Bytes::new(b);
                    dts = if version(&mut b)? == 1 {
                        b.u64()? as i128
                    } else {
                        b.u32()? as i128
                    };
                }
                b"trun" if ours => {
                    let mut b = Bytes::new(b);
                    let v = b.u8()?;
                    let f = u32::from_be_bytes([0, b.u8()?, b.u8()?, b.u8()?]);
                    let n = b.u32()?;
                    if f & 0x01 != 0 {
                        b.skip(4)?; // data offset
                    }
                    let first = if f & 0x04 != 0 { Some(b.u32()?) } else { None };
                    let entry = [0x100, 0x200, 0x400, 0x800]
                        .iter()
                        .filter(|&&bit| f & bit != 0)
                        .count()
                        * 4;
                    let n = if entry > 0 {
                        (n as u64).min(b.room(entry))
                    } else {
                        (n as u64).min(MAX_SAMPLES)
                    };
                    for i in 0..n {
                        let d = if f & 0x100 != 0 { b.u32()? } else { duration };
                        let bytes = if f & 0x200 != 0 { b.u32()? } else { size };
                        let sf = if f & 0x400 != 0 { b.u32()? } else { flags };
                        let sf = if i == 0 { first.unwrap_or(sf) } else { sf };
                        let cto = if f & 0x800 != 0 {
                            let raw = b.u32()?;
                            if v == 0 {
                                raw as i128
                            } else {
                                raw as i32 as i128
                            }
                        } else {
                            0
                        };
                        let pts = dts + cto;
                        let key = sf & NON_SYNC == 0;
                        if key {
                            add.keys_100ns.push(to_100ns(pts, scale));
                        }
                        add.frames.push(FragmentFrame {
                            pts_100ns: to_100ns(pts, scale),
                            duration_100ns: to_100ns(pts + d as i128, scale) - to_100ns(pts, scale),
                            key,
                            size: bytes,
                            fragment,
                        });
                        add.end_100ns = add.end_100ns.max(to_100ns(pts + d as i128, scale));
                        add.samples += 1;
                        dts += d as i128;
                    }
                }
                _ => {}
            }
        }
        if ours {
            dts_after = dts;
        }
    }
    *next_dts = dts_after;
    out.keys_100ns.extend(add.keys_100ns);
    out.frames.extend(add.frames);
    out.end_100ns = out.end_100ns.max(add.end_100ns);
    out.samples += add.samples;
    Ok(())
}

/// The body range of the top-level `moov`, after an `ftyp` first box.
fn find_moov<R: Read + Seek>(r: &mut R) -> Res<BoxHdr> {
    let len = r.seek(SeekFrom::End(0)).map_err(io_err)?;
    let mut pos = match header(r, 0, len) {
        Ok(Some(h)) if &h.kind == b"ftyp" => h.end,
        Err(Mp4Error::Io(e)) => return Err(Mp4Error::Io(e)),
        _ => return Err(Mp4Error::NotMp4),
    };
    while let Some(h) = header(r, pos, len)? {
        if &h.kind == b"moov" {
            return Ok(h);
        }
        pos = h.end;
    }
    Err(Mp4Error::NotMp4)
}

/// Reads `p` with `read_marker`.
pub fn read_marker_path(p: &Path) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    read_marker(&mut f)
}

/// The UTF-8 payload of `moov/udta/dejv`, the marker a shrink leaves. `None`
/// when the file has none or is not an MP4. Reads only box headers and the marker.
pub fn read_marker<R: Read + Seek>(r: &mut R) -> Option<String> {
    let moov = find_moov(r).ok()?;
    let find = |r: &mut R, start: u64, end: u64, kind: &[u8; 4]| -> Option<BoxHdr> {
        let mut pos = start;
        while let Some(h) = header(r, pos, end).ok()? {
            if &h.kind == kind {
                return Some(h);
            }
            pos = h.end;
        }
        None
    };
    let udta = find(r, moov.body, moov.end, b"udta")?;
    let dejv = find(r, udta.body, udta.end, b"dejv")?;
    if dejv.len() > MAX_MARKER {
        return None;
    }
    String::from_utf8(body(r, &dejv, MAX_MARKER).ok()?).ok()
}

/// Reads `p` with `read_tracks`.
pub fn read_tracks_path(p: &Path) -> Res<Vec<TrackTable>> {
    let mut f = std::fs::File::open(p).map_err(|e| Mp4Error::Io(e.to_string()))?;
    read_tracks(&mut f)
}

/// Every track of a non-fragmented MP4 in file order, with its sample table expanded:
/// what shrink, verify and the trim of a shrunk clip copy from. Reads `moov` only.
pub fn read_tracks<R: Read + Seek>(r: &mut R) -> Res<Vec<TrackTable>> {
    let moov = find_moov(r)?;
    if moov.len() > MAX_MOOV {
        return Err(Mp4Error::Io(format!(
            "moov box of {} bytes is too large",
            moov.len()
        )));
    }
    let buf = body(r, &moov, MAX_MOOV)?;
    if boxes(&buf).any(|(kind, _)| &kind == b"mvex") {
        return Err(Mp4Error::Fragmented);
    }
    let mut out = Vec::new();
    for (kind, b) in boxes(&buf) {
        if &kind == b"trak" {
            out.push(track_table(b)?);
        }
    }
    if out.is_empty() {
        return Err(Mp4Error::NoVideo);
    }
    Ok(out)
}

/// The raw sample tables of one `stbl`.
#[derive(Default)]
struct Tables {
    /// `(sample_size, count)`: a non-zero size applies to every sample.
    stsz: (u32, u32),
    sizes: Vec<u32>,
    chunks: Vec<u64>,
    /// `(first_chunk, samples_per_chunk)`.
    stsc: Vec<(u32, u32)>,
    stts: Vec<(u32, u32)>,
    stss: Option<Vec<u32>>,
    ctts: Option<Vec<(u32, i64)>>,
}

fn track_table(trak: &[u8]) -> Res<TrackTable> {
    let mut t = TrackTable::default();
    let mut tables = Tables::default();
    for (kind, b) in boxes(trak) {
        match &kind {
            b"tkhd" => {
                let mut b = Bytes::new(b);
                let v = b.u8()?;
                t.tkhd_flags = u32::from_be_bytes([0, b.u8()?, b.u8()?, b.u8()?]);
                b.skip(if v == 1 { 16 } else { 8 })?;
                t.track_id = b.u32()?;
                b.skip(4 + if v == 1 { 8 } else { 4 })?;
                b.skip(8 + 2)?; // reserved, layer
                t.alternate_group = b.u16()?;
            }
            b"edts" => {
                for (k, e) in boxes(b) {
                    if &k == b"elst" {
                        t.edits = elst_entries(e)?;
                    }
                }
            }
            b"mdia" => {
                for (k, m) in boxes(b) {
                    match &k {
                        b"mdhd" => t.timescale = time_header(m)?.0,
                        b"hdlr" => {
                            let mut h = Bytes::new(m);
                            h.skip(8)?;
                            t.handler = h.take()?;
                            let name = m.get(24..).unwrap_or(&[]);
                            let name = name.split(|&c| c == 0).next().unwrap_or(&[]);
                            t.name = String::from_utf8_lossy(name).into_owned();
                        }
                        b"minf" => {
                            for (k, s) in boxes(m) {
                                if &k == b"stbl" {
                                    stbl_tables(s, &mut t, &mut tables)?;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(runs) = tables.ctts.take() {
        // AV1 never reorders frames: a constant offset is a late start (see `ctts`),
        // and offsets that vary are refused.
        let mut offsets = runs.iter().filter(|r| r.0 > 0).map(|r| r.1);
        let first = offsets.next();
        let constant = offsets.all(|o| Some(o) == first);
        if !constant && t.sample_entry.get(4..8) == Some(b"av01") {
            return Err(Mp4Error::Io("ctts".into()));
        }
        t.ctts = runs;
    }
    t.samples = expand(&tables)?;
    Ok(t)
}

fn stbl_tables(stbl: &[u8], t: &mut TrackTable, x: &mut Tables) -> Res<()> {
    let runs = |b: &[u8]| -> Res<Vec<(u32, u32)>> {
        let mut b = Bytes::new(b);
        version(&mut b)?;
        let n = (b.u32()? as u64).min(b.room(8));
        (0..n).map(|_| Ok((b.u32()?, b.u32()?))).collect()
    };
    for (kind, b) in boxes(stbl) {
        match &kind {
            b"stsd" => sample_entry(b, t)?,
            b"stsz" => {
                let mut b = Bytes::new(b);
                version(&mut b)?;
                let (size, count) = (b.u32()?, b.u32()?);
                if (count as u64) > MAX_SAMPLES {
                    return Err(Mp4Error::Io("too many samples".into()));
                }
                x.stsz = (size, count);
                if size == 0 {
                    let n = (count as u64).min(b.room(4));
                    x.sizes = (0..n).map(|_| b.u32()).collect::<Res<_>>()?;
                }
            }
            b"stco" | b"co64" => {
                let wide = &kind == b"co64";
                let mut b = Bytes::new(b);
                version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(if wide { 8 } else { 4 }));
                x.chunks = (0..n)
                    .map(|_| Ok(if wide { b.u64()? } else { b.u32()? as u64 }))
                    .collect::<Res<_>>()?;
            }
            b"stsc" => {
                let mut b = Bytes::new(b);
                version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(12));
                x.stsc = (0..n)
                    .map(|_| {
                        let e = (b.u32()?, b.u32()?);
                        b.skip(4)?; // sample description index
                        Ok(e)
                    })
                    .collect::<Res<_>>()?;
            }
            b"stts" => x.stts = runs(b)?,
            b"ctts" => {
                let mut b = Bytes::new(b);
                let v = version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(8));
                x.ctts = Some(
                    (0..n)
                        .map(|_| {
                            let count = b.u32()?;
                            let raw = b.u32()?;
                            Ok((
                                count,
                                if v == 0 {
                                    raw as i64
                                } else {
                                    raw as i32 as i64
                                },
                            ))
                        })
                        .collect::<Res<_>>()?,
                );
            }
            b"stss" => {
                let mut b = Bytes::new(b);
                version(&mut b)?;
                let n = (b.u32()? as u64).min(b.room(4));
                x.stss = Some((0..n).map(|_| b.u32()).collect::<Res<_>>()?);
            }
            _ => {}
        }
    }
    Ok(())
}

/// The first `stsd` entry: its bytes and the configuration boxes the writer copies.
fn sample_entry(stsd: &[u8], t: &mut TrackTable) -> Res<()> {
    let mut b = Bytes::new(stsd);
    version(&mut b)?;
    if b.u32()? == 0 {
        return Ok(());
    }
    let Some((kind, entry)) = boxes(&stsd[8..]).next() else {
        return Err(Mp4Error::Truncated);
    };
    let end = entry.as_ptr() as usize - stsd.as_ptr() as usize + entry.len();
    t.sample_entry = stsd[8..end].to_vec();
    let kids_at = if &t.handler == b"soun" || &kind == b"mp4a" {
        // QuickTime sound entry versions 1 and 2 add 16 and 36 bytes.
        let v = entry
            .get(8..10)
            .map_or(0, |v| u16::from_be_bytes([v[0], v[1]]));
        AUDIO_ENTRY
            + match v {
                1 => 16,
                2 => 36,
                _ => 0,
            }
    } else {
        VISUAL_ENTRY
    };
    for (k, c) in boxes(entry.get(kids_at..).unwrap_or(&[])) {
        match &k {
            b"av1C" => t.av1c = Some(c.to_vec()),
            b"esds" => t.asc = esds_asc(c),
            b"colr" if nclx(c).is_some() => t.colour = nclx(c),
            _ => {}
        }
    }
    Ok(())
}

/// The DecoderSpecificInfo (the AudioSpecificConfig) inside an `esds` body.
fn esds_asc(b: &[u8]) -> Option<Vec<u8>> {
    let mut at = 4usize; // version and flags
    while at < b.len() {
        let tag = b[at];
        at += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let c = *b.get(at)?;
            at += 1;
            len = (len << 7) | (c & 0x7f) as usize;
            if c & 0x80 == 0 {
                break;
            }
        }
        match tag {
            // ES_Descriptor: its descriptors follow its own fields.
            3 => {
                let flags = *b.get(at + 2)?;
                at += 3;
                if flags & 0x80 != 0 {
                    at += 2;
                }
                if flags & 0x40 != 0 {
                    at += 1 + *b.get(at)? as usize;
                }
                if flags & 0x20 != 0 {
                    at += 2;
                }
            }
            // DecoderConfigDescriptor: 13 bytes of fields, then DecoderSpecificInfo.
            4 => at += 13,
            5 => return b.get(at..at.checked_add(len)?).map(<[u8]>::to_vec),
            _ => at = at.checked_add(len)?,
        }
    }
    None
}

/// Every sample of a track from its tables. `Truncated` when the tables disagree.
fn expand(x: &Tables) -> Res<Vec<SampleRef>> {
    let (fixed, count) = x.stsz;
    let count = count as usize;
    if fixed == 0 && x.sizes.len() < count {
        return Err(Mp4Error::Truncated);
    }
    let size = |i: usize| if fixed != 0 { fixed } else { x.sizes[i] };
    let mut out: Vec<SampleRef> = Vec::with_capacity(count);
    // Offsets: stsc runs over the chunk list.
    'runs: for (ri, &(first, per)) in x.stsc.iter().enumerate() {
        let last = x
            .stsc
            .get(ri + 1)
            .map_or(x.chunks.len() as u64, |n| (n.0 as u64).saturating_sub(1));
        let mut chunk = first as u64;
        while chunk >= 1 && chunk <= last {
            let Some(&base) = x.chunks.get(chunk as usize - 1) else {
                break 'runs;
            };
            let mut off = base;
            for _ in 0..per {
                if out.len() == count {
                    break 'runs;
                }
                let s = size(out.len());
                out.push(SampleRef {
                    offset: off,
                    size: s,
                    dts: 0,
                    duration: 0,
                    key: x.stss.is_none(),
                });
                off = off.saturating_add(s as u64);
            }
            chunk += 1;
        }
    }
    if out.len() < count {
        return Err(Mp4Error::Truncated);
    }
    // Times: stts runs.
    let mut i = 0usize;
    let mut dts = 0i64;
    for &(n, delta) in &x.stts {
        for _ in 0..n {
            let Some(s) = out.get_mut(i) else { break };
            s.dts = dts;
            s.duration = delta;
            dts = dts.saturating_add(delta as i64);
            i += 1;
        }
        if i == count {
            break;
        }
    }
    if i < count {
        return Err(Mp4Error::Truncated);
    }
    if let Some(keys) = &x.stss {
        for &k in keys {
            if let Some(s) = (k as usize).checked_sub(1).and_then(|k| out.get_mut(k)) {
                s.key = true;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn full(version: u8, rest: &[u8]) -> Vec<u8> {
        let mut v = vec![version, 0, 0, 0];
        v.extend_from_slice(rest);
        v
    }

    fn be32(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    /// A test movie: one video track (and optionally an audio track).
    struct Spec {
        movie_scale: u32,
        movie_duration: u32,
        scale: u32,
        /// `(count, delta)` runs.
        stts: Vec<(u32, u32)>,
        ctts: Option<(u8, Vec<(u32, i32)>)>,
        stss: Option<Vec<u32>>,
        /// `(segment_duration, media_time)`; v1 when `elst_v1`.
        edits: Vec<(u64, i64)>,
        elst_v1: bool,
        mdhd_duration: Option<u32>,
        audio: bool,
        mvex: bool,
        mdat: usize,
        /// Two chunks of three samples in the mdat (stsc and stco), the way an indexed
        /// H.264 clip stores them.
        chunked: bool,
        /// The video sample entry; `avc1(1920, 1080)` when `None`.
        entry: Option<Vec<u8>>,
        /// One extra named audio track per entry, before the video track.
        names: Vec<&'static str>,
    }

    impl Default for Spec {
        fn default() -> Self {
            Spec {
                movie_scale: 1000,
                movie_duration: 100,
                scale: 90_000,
                stts: vec![(6, 1500)],
                ctts: None,
                stss: Some(vec![1, 4]),
                edits: Vec::new(),
                elst_v1: false,
                mdhd_duration: None,
                audio: false,
                mvex: false,
                mdat: 64,
                chunked: false,
                entry: None,
                names: Vec::new(),
            }
        }
    }

    fn samples(s: &Spec) -> u32 {
        s.stts.iter().map(|r| r.0).sum()
    }

    fn mdhd(scale: u32, duration: u32) -> Vec<u8> {
        bx(b"mdhd", &full(0, &be32(&[0, 0, scale, duration, 0])))
    }

    fn hdlr(kind: &[u8; 4]) -> Vec<u8> {
        let mut b = full(0, &[0; 4]);
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0; 13]);
        bx(b"hdlr", &b)
    }

    fn tkhd(w: u32, h: u32) -> Vec<u8> {
        let mut b = full(0, &[0; 72]);
        b.extend(be32(&[w << 16, h << 16]));
        bx(b"tkhd", &b)
    }

    fn avc1(w: u16, h: u16) -> Vec<u8> {
        let mut e = vec![0u8; 24];
        e.extend_from_slice(&w.to_be_bytes());
        e.extend_from_slice(&h.to_be_bytes());
        e.extend_from_slice(&[0; 50]);
        bx(b"avc1", &e)
    }

    fn stsd(entry: &[u8]) -> Vec<u8> {
        let mut b = full(0, &be32(&[1]));
        b.extend_from_slice(entry);
        bx(b"stsd", &b)
    }

    fn stsz(n: u32) -> Vec<u8> {
        let mut b = full(0, &be32(&[0, n]));
        b.extend(be32(&vec![100; n as usize]));
        bx(b"stsz", &b)
    }

    fn video_trak(s: &Spec) -> Vec<u8> {
        let n = samples(s);
        let mut stbl = stsd(s.entry.as_deref().unwrap_or(&avc1(1920, 1080)));
        let mut stts = full(0, &be32(&[s.stts.len() as u32]));
        for &(c, d) in &s.stts {
            stts.extend(be32(&[c, d]));
        }
        stbl.extend(bx(b"stts", &stts));
        if let Some((v, runs)) = &s.ctts {
            let mut b = full(*v, &be32(&[runs.len() as u32]));
            for &(c, o) in runs {
                b.extend(be32(&[c, o as u32]));
            }
            stbl.extend(bx(b"ctts", &b));
        }
        if let Some(keys) = &s.stss {
            let mut b = full(0, &be32(&[keys.len() as u32]));
            b.extend(be32(keys));
            stbl.extend(bx(b"stss", &b));
        }
        stbl.extend(stsz(n));
        if s.chunked {
            // ftyp is 24 bytes and the mdat header 8: the media starts at 32.
            stbl.extend(bx(b"stsc", &full(0, &be32(&[1, 1, 3, 1]))));
            stbl.extend(bx(b"stco", &full(0, &be32(&[2, 32, 332]))));
        }
        let total: u32 = s.stts.iter().map(|&(c, d)| c * d).sum();
        let mut mdia = mdhd(s.scale, s.mdhd_duration.unwrap_or(total));
        mdia.extend(hdlr(b"vide"));
        mdia.extend(bx(b"minf", &bx(b"stbl", &stbl)));
        let mut trak = tkhd(1280, 720);
        if !s.edits.is_empty() {
            let v = s.elst_v1 as u8;
            let mut b = full(v, &be32(&[s.edits.len() as u32]));
            for &(seg, mt) in &s.edits {
                if s.elst_v1 {
                    b.extend_from_slice(&seg.to_be_bytes());
                    b.extend_from_slice(&mt.to_be_bytes());
                } else {
                    b.extend(be32(&[seg as u32, mt as i32 as u32]));
                }
                b.extend(be32(&[0x0001_0000]));
            }
            trak.extend(bx(b"edts", &bx(b"elst", &b)));
        }
        trak.extend(bx(b"mdia", &mdia));
        bx(b"trak", &trak)
    }

    fn hdlr_named(kind: &[u8; 4], name: &str) -> Vec<u8> {
        let mut b = full(0, &[0; 4]);
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0; 12]);
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        bx(b"hdlr", &b)
    }

    fn named_audio_trak(name: &str) -> Vec<u8> {
        let mut stbl = stsd(&bx(b"mp4a", &[0; 28]));
        stbl.extend(bx(b"stts", &full(0, &be32(&[1, 10, 1024]))));
        stbl.extend(stsz(10));
        let mut mdia = mdhd(48_000, 10_240);
        mdia.extend(hdlr_named(b"soun", name));
        mdia.extend(bx(b"minf", &bx(b"stbl", &stbl)));
        let mut trak = tkhd(0, 0);
        trak.extend(bx(b"mdia", &mdia));
        bx(b"trak", &trak)
    }

    fn audio_trak() -> Vec<u8> {
        let mut stbl = stsd(&bx(b"mp4a", &[0; 28]));
        stbl.extend(bx(b"stts", &full(0, &be32(&[1, 10, 1024]))));
        stbl.extend(stsz(10));
        let mut mdia = mdhd(48_000, 10_240);
        mdia.extend(hdlr(b"soun"));
        mdia.extend(bx(b"minf", &bx(b"stbl", &stbl)));
        let mut trak = tkhd(0, 0);
        trak.extend(bx(b"mdia", &mdia));
        bx(b"trak", &trak)
    }

    fn moov(s: &Spec) -> Vec<u8> {
        let mut mvhd = full(0, &be32(&[0, 0, s.movie_scale, s.movie_duration]));
        mvhd.extend_from_slice(&[0; 80]);
        let mut b = bx(b"mvhd", &mvhd);
        if s.audio {
            b.extend(audio_trak());
        }
        for n in &s.names {
            b.extend(named_audio_trak(n));
        }
        b.extend(video_trak(s));
        if s.mvex {
            b.extend(bx(b"mvex", &bx(b"trex", &[0; 24])));
        }
        bx(b"moov", &b)
    }

    fn file(s: &Spec) -> Vec<u8> {
        let mut f = bx(b"ftyp", b"isom\0\0\0\x01isomavc1");
        f.extend(bx(b"mdat", &vec![0xAB; s.mdat]));
        f.extend(moov(s));
        f
    }

    fn info(b: &[u8], d: Detail) -> Res<MediaInfo> {
        read_info(&mut Cursor::new(b), d)
    }

    fn keys(s: &Spec) -> Vec<i64> {
        info(&file(s), Detail::Keyframes).unwrap().keyframes_100ns
    }

    #[test]
    fn reads_the_basic_movie() {
        let i = info(&file(&Spec::default()), Detail::Keyframes).unwrap();
        assert_eq!(
            i,
            MediaInfo {
                duration_100ns: 1_000_000,
                width: 1920,
                height: 1080,
                fps_milli: 60_000,
                codec: *b"avc1",
                has_audio: false,
                keyframes_100ns: vec![0, 500_000],
                frames: 6,
                bit_depth: 8,
                audio_tracks: 0,
                audio_names: Vec::new(),
                colour: None,
            }
        );
    }

    #[test]
    fn ctts_shift_is_removed_by_the_edit_list() {
        let s = Spec {
            ctts: Some((0, vec![(1, 3000), (5, 0)])),
            edits: vec![(100, 3000)],
            ..Spec::default()
        };
        let k = keys(&s);
        assert_eq!(k[0], 0);
        // Sample 3: dts 4500 + 0 - 3000.
        assert_eq!(k, vec![0, 166_667]);
    }

    #[test]
    fn frame_times_cover_every_sample_in_presentation_order() {
        let s = Spec {
            ctts: Some((0, vec![(1, 3000), (2, 6000), (3, 0)])),
            edits: vec![(500, -1), (100, 3000)],
            ..Spec::default()
        };
        let t = read_frame_times(&mut Cursor::new(file(&s))).unwrap();
        // Presentation ticks 3000, 7500, 9000, 4500, 6000, 7500 less 3000, sorted, plus
        // the 0.5 s empty edit.
        assert_eq!(
            t,
            vec![
                5_000_000, 5_166_667, 5_333_333, 5_500_000, 5_500_000, 5_666_667
            ]
        );
        assert_eq!(
            read_frame_times(&mut Cursor::new(b"not an mp4".to_vec())),
            Err(Mp4Error::NotMp4)
        );
    }

    #[test]
    fn ctts_v1_is_signed() {
        let s = Spec {
            ctts: Some((1, vec![(1, 0), (2, -1500), (3, 1500)])),
            ..Spec::default()
        };
        // Sample 0: 0. Sample 3: dts 4500 + 1500 = 6000.
        assert_eq!(keys(&s), vec![0, 666_667]);
    }

    #[test]
    fn empty_edit_delays_the_keys() {
        let s = Spec {
            edits: vec![(500, -1), (100, 0)],
            ..Spec::default()
        };
        assert_eq!(keys(&s), vec![5_000_000, 5_500_000]);
        let v1 = Spec {
            edits: vec![(500, -1), (100, 0)],
            elst_v1: true,
            ..Spec::default()
        };
        assert_eq!(keys(&v1), vec![5_000_000, 5_500_000]);
    }

    #[test]
    fn no_stss_means_every_sample_is_a_key() {
        let s = Spec {
            stss: None,
            ..Spec::default()
        };
        assert_eq!(
            keys(&s),
            vec![0, 166_667, 333_333, 500_000, 666_667, 833_333]
        );
    }

    #[test]
    fn sound_track_sets_has_audio() {
        let s = Spec {
            audio: true,
            ..Spec::default()
        };
        let i = info(&file(&s), Detail::Keyframes).unwrap();
        assert!(i.has_audio);
        assert_eq!(i.codec, *b"avc1");
        assert_eq!(i.keyframes_100ns, vec![0, 500_000]);
    }

    #[test]
    fn duration_falls_back_to_mvhd() {
        let s = Spec {
            mdhd_duration: Some(0),
            movie_duration: 2000,
            ..Spec::default()
        };
        let i = info(&file(&s), Detail::Summary).unwrap();
        assert_eq!(i.duration_100ns, 20_000_000);
        assert_eq!(i.fps_milli, 3_000);
    }

    #[test]
    fn errors() {
        let frag = Spec {
            mvex: true,
            ..Spec::default()
        };
        for d in [Detail::Summary, Detail::Keyframes] {
            assert_eq!(info(&file(&frag), d), Err(Mp4Error::Fragmented));
            assert_eq!(info(b"not an mp4", d), Err(Mp4Error::NotMp4));
            assert_eq!(
                info(&b"this is not an mp4 file at all".repeat(20), d),
                Err(Mp4Error::NotMp4)
            );
            assert_eq!(info(b"", d), Err(Mp4Error::NotMp4));
            // ftyp and mdat but no moov.
            let mut no_moov = bx(b"ftyp", b"isom");
            no_moov.extend(bx(b"mdat", &[0; 32]));
            assert_eq!(info(&no_moov, d), Err(Mp4Error::NotMp4));
            // moov claims more bytes than the file has.
            let mut f = file(&Spec::default());
            let at = f.len() - moov(&Spec::default()).len();
            let size = u32::from_be_bytes(f[at..at + 4].try_into().unwrap());
            f[at..at + 4].copy_from_slice(&(size + 1).to_be_bytes());
            assert_eq!(info(&f, d), Err(Mp4Error::Truncated));
            // No video track.
            let mut audio_only = bx(b"ftyp", b"isom");
            let mut m = bx(b"mvhd", &full(0, &be32(&[0, 0, 1000, 100, 0])));
            m.extend(audio_trak());
            audio_only.extend(bx(b"moov", &m));
            assert_eq!(info(&audio_only, d), Err(Mp4Error::NoVideo));
        }
    }

    #[test]
    fn large_size_and_size_zero_boxes() {
        let s = Spec::default();
        let mut f = bx(b"ftyp", b"isom");
        // mdat with a 64-bit size.
        f.extend(1u32.to_be_bytes());
        f.extend_from_slice(b"mdat");
        f.extend((16u64 + 40).to_be_bytes());
        f.extend_from_slice(&[0; 40]);
        f.extend(moov(&s));
        // A last box of size 0 runs to the end of the file.
        f.extend(0u32.to_be_bytes());
        f.extend_from_slice(b"free");
        f.extend_from_slice(&[0; 100]);
        let i = info(&f, Detail::Keyframes).unwrap();
        assert_eq!(i.keyframes_100ns, vec![0, 500_000]);
        assert_eq!(i.frames, 6);
    }

    #[test]
    fn summary_equals_keyframes_except_the_keys() {
        for s in [
            Spec::default(),
            Spec {
                audio: true,
                edits: vec![(500, -1), (100, 0)],
                ctts: Some((0, vec![(6, 1500)])),
                ..Spec::default()
            },
        ] {
            let f = file(&s);
            let k = info(&f, Detail::Keyframes).unwrap();
            let sum = info(&f, Detail::Summary).unwrap();
            assert!(sum.keyframes_100ns.is_empty());
            assert!(!k.keyframes_100ns.is_empty());
            assert_eq!(
                MediaInfo {
                    keyframes_100ns: Vec::new(),
                    ..k
                },
                sum
            );
        }
    }

    /// Counts the bytes read through it.
    struct Counting<R> {
        inner: R,
        read: u64,
    }

    impl<R: Read> Read for Counting<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read += n as u64;
            Ok(n)
        }
    }

    impl<R: Seek> Seek for Counting<R> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn summary_skips_large_sample_tables() {
        // 200,000 samples with stts, ctts and stss entries each: 4 MB of tables.
        let n = 200_000u32;
        let s = Spec {
            stts: vec![(1, 1500); n as usize],
            ctts: Some((0, vec![(1, 0); n as usize])),
            stss: Some((1..=n).collect()),
            mdat: 1 << 20,
            ..Spec::default()
        };
        let f = file(&s);
        let tables = (n as usize) * 20;
        assert!(moov(&s).len() > tables, "{}", moov(&s).len());
        assert!(tables >= 4_000_000);

        let mut c = Counting {
            inner: Cursor::new(&f),
            read: 0,
        };
        let i = read_info(&mut c, Detail::Summary).unwrap();
        assert_eq!(i.frames, n);
        assert!(c.read < 64 * 1024, "summary read {} bytes", c.read);

        let mut c = Counting {
            inner: Cursor::new(&f),
            read: 0,
        };
        let k = read_info(&mut c, Detail::Keyframes).unwrap();
        assert_eq!(k.keyframes_100ns.len(), n as usize);
        // Keyframes reads moov but never the mdat.
        assert!(c.read < (f.len() - (1 << 20)) as u64, "{}", c.read);
    }

    #[test]
    fn garbage_never_panics() {
        let s = Spec {
            audio: true,
            ctts: Some((1, vec![(1, 3000), (5, 0)])),
            edits: vec![(500, -1), (100, 3000)],
            ..Spec::default()
        };
        let f = file(&s);
        for d in [Detail::Summary, Detail::Keyframes] {
            for n in 0..f.len() {
                let _ = info(&f[..n], d);
            }
            // xorshift with a fixed seed: 2,000 single-byte flips.
            let mut x = 0x2545_F491_4F6C_DD1Du64;
            let mut next = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            for _ in 0..2_000 {
                let mut g = f.clone();
                let at = (next() % g.len() as u64) as usize;
                g[at] ^= (next() % 255 + 1) as u8;
                let _ = info(&g, d);
            }
        }
    }

    /// A fragmented track header: `id` in tkhd v0 (after creation and modification).
    fn frag_trak(id: u32, handler: &[u8; 4], scale: u32) -> Vec<u8> {
        let mut t = full(0, &be32(&[0, 0, id]));
        t.extend_from_slice(&[0; 72 - 12]);
        t.extend(be32(&[0, 0]));
        let mut mdia = mdhd(scale, 0);
        mdia.extend(hdlr(handler));
        let mut b = bx(b"tkhd", &t);
        b.extend(bx(b"mdia", &mdia));
        bx(b"trak", &b)
    }

    /// One fragment of track `id`: tfdt `dts` and `(duration, sync)` per sample, with
    /// per-sample duration and flags in the trun (MF's layout).
    fn frag(id: u32, dts: Option<u32>, samples: &[(u32, bool)]) -> Vec<u8> {
        let mut traf = bx(b"tfhd", &full(0, &be32(&[id])));
        if let Some(d) = dts {
            traf.extend(bx(b"tfdt", &full(0, &be32(&[d]))));
        }
        // data offset, duration, size, flags.
        let mut trun = vec![0, 0, 0x07, 0x01];
        trun.extend(be32(&[samples.len() as u32, 0]));
        for &(d, sync) in samples {
            trun.extend(be32(&[d, 100, if sync { 0 } else { NON_SYNC }]));
        }
        traf.extend(bx(b"trun", &trun));
        bx(b"moof", &bx(b"traf", &traf))
    }

    /// ftyp + a moov with an audio track (id 1) and a video track (id 2), trex defaults
    /// of 1000 units and non-sync, at timescale 10 000.
    fn frag_file(moofs: &[Vec<u8>]) -> Vec<u8> {
        let mut m = bx(b"mvhd", &full(0, &be32(&[0, 0, 1000, 0, 0])));
        m.extend(frag_trak(1, b"soun", 48_000));
        m.extend(frag_trak(2, b"vide", 10_000));
        let mut mvex = bx(b"trex", &full(0, &be32(&[1, 1, 1024, 0, 0])));
        mvex.extend(bx(b"trex", &full(0, &be32(&[2, 1, 1000, 0, NON_SYNC]))));
        m.extend(bx(b"mvex", &mvex));
        let mut f = bx(b"ftyp", b"isom");
        f.extend(bx(b"moov", &m));
        for moof in moofs {
            f.extend(moof);
            f.extend(bx(b"mdat", &[0; 16]));
        }
        f
    }

    fn fkeys(b: &[u8]) -> Res<FragmentKeys> {
        fragment_keys(&mut Cursor::new(b))
    }

    #[test]
    fn fragment_keys_come_from_the_trun_flags() {
        // Fragments of 10 samples at 30 fps (333 units of 10 kHz): keys on samples 0
        // and 30 only, the shape of a segment. The first sample of the second fragment
        // is not a key, though Media Foundation says it is.
        let s = |i: u32| (333, i.is_multiple_of(30));
        let moofs: Vec<Vec<u8>> = (0..4)
            .map(|f| {
                let samples: Vec<_> = (f * 10..f * 10 + 10).map(s).collect();
                frag(2, Some(f * 3330), &samples)
            })
            .collect();
        let k = fkeys(&frag_file(&moofs)).unwrap();
        assert_eq!(k.keys_100ns, vec![0, 30 * 333_000]);
        assert_eq!(k.samples, 40);
        assert_eq!(k.end_100ns, 40 * 333_000);
    }

    #[test]
    fn fragment_keys_skip_other_tracks_and_use_defaults() {
        let mut f = frag_file(&[]);
        // An audio fragment (track 1, every sample a "sync" sample) is ignored.
        f.extend(frag(1, Some(0), &[(1024, true), (1024, true)]));
        // No tfdt, no per-sample duration or flags: trex defaults (1000, non-sync),
        // with first_sample_flags making sample 0 a key.
        let mut traf = bx(b"tfhd", &full(0, &be32(&[2])));
        let mut trun = vec![0, 0, 0x00, 0x05];
        trun.extend(be32(&[3, 0, 0]));
        traf.extend(bx(b"trun", &trun));
        f.extend(bx(b"moof", &bx(b"traf", &traf)));
        // A second fragment without tfdt continues where the first ended.
        f.extend(frag(2, None, &[(1000, true), (1000, false)]));
        let k = fkeys(&f).unwrap();
        assert_eq!(k.keys_100ns, vec![0, 3_000_000]);
        assert_eq!(k.samples, 5);
        assert_eq!(k.end_100ns, 5_000_000);
    }

    #[test]
    fn fragment_keys_keep_what_precedes_a_cut() {
        let a = frag(2, Some(0), &[(1000, true), (1000, false)]);
        let b = frag(2, Some(2000), &[(1000, true), (1000, false)]);
        let f = frag_file(&[a.clone(), b]);
        // Cut inside the second moof: only the first fragment counts.
        let cut = frag_file(&[a]).len() + 20;
        let k = fkeys(&f[..cut]).unwrap();
        assert_eq!(k.keys_100ns, vec![0]);
        assert_eq!(k.end_100ns, 2_000_000);
        // Every prefix and a few thousand flipped bytes never panic.
        for n in 0..f.len() {
            let _ = fkeys(&f[..n]);
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..2_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut g = f.clone();
            let at = (x % g.len() as u64) as usize;
            g[at] ^= (x >> 32) as u8 | 1;
            let _ = fkeys(&g);
        }
    }

    #[test]
    fn fragment_frames_keep_a_mid_fragment_key_in_place() {
        // 60 fps at timescale 10 000 is 166/167 units a frame; fragments of 20 samples
        // with keys at 0 and 30, so the second key sits mid-fragment (sample 10 of the
        // second fragment), where Media Foundation's reader mis-times the fragment.
        // No tfdt: each fragment continues where the last ended, as MF writes them.
        let d = |i: u32| if i % 3 == 2 { 166 } else { 167 };
        let moofs: Vec<Vec<u8>> = (0..3)
            .map(|f| {
                let samples: Vec<_> = (f * 20..f * 20 + 20)
                    .map(|i| (d(i), i.is_multiple_of(30)))
                    .collect();
                frag(2, None, &samples)
            })
            .collect();
        let k = fkeys(&frag_file(&moofs)).unwrap();
        assert_eq!(k.frames.len(), 60);
        assert_eq!(k.samples, 60);
        // The ffprobe times: pts = running dts (no composition offsets), in 100 ns.
        let mut dts = 0i64;
        for (i, f) in k.frames.iter().enumerate() {
            assert_eq!(f.pts_100ns, dts * 1000, "frame {i}");
            assert_eq!(f.duration_100ns, d(i as u32) as i64 * 1000, "frame {i}");
            assert_eq!(f.key, i % 30 == 0, "frame {i}");
            assert_eq!(f.size, 100, "frame {i}");
            assert_eq!(f.fragment, i as u32 / 20, "frame {i}");
            dts += d(i as u32) as i64;
        }
        // Never backwards, every step forward.
        assert!(k.frames.windows(2).all(|w| w[1].pts_100ns > w[0].pts_100ns));
        assert_eq!(k.keys_100ns, vec![0, k.frames[30].pts_100ns]);
        assert_eq!(k.end_100ns, dts * 1000);
    }

    #[test]
    fn fragment_frames_add_the_composition_offset() {
        // trun with duration, flags and a signed (v1) composition offset per sample.
        let mut f = frag_file(&[]);
        let mut traf = bx(b"tfhd", &full(0, &be32(&[2])));
        traf.extend(bx(b"tfdt", &full(0, &be32(&[5000]))));
        let mut trun = vec![1, 0, 0x0D, 0x00];
        trun.extend(be32(&[3]));
        for (cto, sync) in [(2000i32, true), (-1000, false), (0, false)] {
            trun.extend(be32(&[1000, if sync { 0 } else { NON_SYNC }, cto as u32]));
        }
        traf.extend(bx(b"trun", &trun));
        f.extend(bx(b"moof", &bx(b"traf", &traf)));
        let k = fkeys(&f).unwrap();
        let pts: Vec<i64> = k.frames.iter().map(|f| f.pts_100ns).collect();
        assert_eq!(pts, vec![7_000_000, 5_000_000, 7_000_000]);
        let keys: Vec<bool> = k.frames.iter().map(|f| f.key).collect();
        assert_eq!(keys, vec![true, false, false]);
    }

    #[test]
    fn fragment_frame_sizes_fall_back_to_the_tfhd_and_trex_defaults() {
        // trun with durations only: the first fragment's tfhd says 700 bytes a sample,
        // the second has no default, so the video trex's 900 holds.
        let mut m = bx(b"mvhd", &full(0, &be32(&[0, 0, 1000, 0, 0])));
        m.extend(frag_trak(2, b"vide", 10_000));
        m.extend(bx(
            b"mvex",
            &bx(b"trex", &full(0, &be32(&[2, 1, 1000, 900, 0]))),
        ));
        let mut f = bx(b"ftyp", b"isom");
        f.extend(bx(b"moov", &m));
        for tfhd_size in [Some(700u32), None] {
            let mut tfhd = vec![0, 0, 0, if tfhd_size.is_some() { 0x10 } else { 0 }];
            tfhd.extend(be32(&[2]));
            if let Some(n) = tfhd_size {
                tfhd.extend(be32(&[n]));
            }
            let mut traf = bx(b"tfhd", &tfhd);
            let mut trun = vec![0, 0, 0x01, 0x00];
            trun.extend(be32(&[2, 1000, 1000]));
            traf.extend(bx(b"trun", &trun));
            f.extend(bx(b"moof", &bx(b"traf", &traf)));
            f.extend(bx(b"mdat", &[0; 16]));
        }
        let k = fkeys(&f).unwrap();
        let got: Vec<(u32, u32)> = k.frames.iter().map(|f| (f.size, f.fragment)).collect();
        assert_eq!(got, vec![(700, 0), (700, 0), (900, 1), (900, 1)]);
    }

    #[test]
    fn fragment_frames_stop_at_a_cut() {
        let a = frag(2, Some(0), &[(1000, true), (1000, false)]);
        let b = frag(2, Some(2000), &[(1000, true), (1000, false)]);
        let f = frag_file(&[a.clone(), b]);
        let cut = frag_file(&[a]).len() + 20;
        let k = fkeys(&f[..cut]).unwrap();
        assert_eq!(k.frames.len(), 2);
        assert_eq!(k.frames.len() as u32, k.samples);
    }

    fn frames_at(times: &[i64], keys: &[usize]) -> Vec<FragmentFrame> {
        times
            .iter()
            .enumerate()
            .map(|(i, &t)| FragmentFrame {
                pts_100ns: t,
                duration_100ns: 166_667,
                key: keys.contains(&i),
                size: 1000 + i as u32,
                fragment: 0,
            })
            .collect()
    }

    /// `FrameMap::next` for a reader sample at `t` of the size of `frames[i]`, flagged
    /// as its `trun` flags it.
    fn next_at(
        m: &mut FrameMap,
        frames: &[FragmentFrame],
        i: usize,
        t: i64,
    ) -> Option<FragmentFrame> {
        let (size, key) = frames.get(i).map_or((1, false), |f| (f.size, f.key));
        m.next(t, size, key)
    }

    #[test]
    fn frame_map_replaces_the_reader_times_by_index() {
        // The reader's times run 40 ms ahead from the mid-fragment key at 3 and snap
        // back at 6: the shape that made the sink writer drop frames.
        let truth: Vec<i64> = (0..8).map(|i| i * 166_667).collect();
        let frames = frames_at(&truth, &[0, 3]);
        let reader: Vec<i64> = truth
            .iter()
            .enumerate()
            .map(|(i, &t)| if (3..6).contains(&i) { t + 400_000 } else { t })
            .collect();
        let mut m = FrameMap::new(&frames);
        let got: Vec<FragmentFrame> = reader
            .iter()
            .enumerate()
            .map(|(i, &t)| next_at(&mut m, &frames, i, t).unwrap())
            .collect();
        assert_eq!(got, frames);
        assert_eq!(m.mismatch(), None);
        // A reader timeline that starts later keeps its base.
        let mut m = FrameMap::new(&frames);
        assert_eq!(next_at(&mut m, &frames, 0, 5_000).unwrap().pts_100ns, 5_000);
        assert_eq!(
            next_at(&mut m, &frames, 1, 171_667).unwrap().pts_100ns,
            171_667
        );
    }

    #[test]
    fn frame_map_takes_a_clean_point_with_its_header_as_the_same_sample() {
        // The reader puts the SPS and PPS (H.264) or the sequence header (AV1) in front
        // of what it flags a clean point, its false one on a non-key included.
        let frames = frames_at(&[0, 166_667, 333_333], &[0]);
        let mut m = FrameMap::new(&frames);
        assert!(m.next(0, frames[0].size + 35, true).unwrap().key);
        let f = m.next(166_667, frames[1].size + 14, true).unwrap();
        assert!(
            !f.key,
            "the trun flag wins over the reader's false clean point"
        );
        assert!(m.next(333_333, frames[2].size, false).is_some());
        assert_eq!(m.mismatch(), None);
        // Not without the clean point flag, and not past the header room.
        let mut m = FrameMap::new(&frames);
        assert_eq!(m.next(0, frames[0].size + 35, false), None);
        let mut m = FrameMap::new(&frames);
        assert_eq!(
            m.next(0, frames[0].size + CLEAN_POINT_HEADER_MAX + 1, true),
            None
        );
        assert!(same_sample(10, false, 10) && !same_sample(9, true, 10));
    }

    #[test]
    fn frame_map_parts_where_the_reader_skips_a_sample() {
        // The reader leaves out sample 3 (the key). By index alone sample 4 would take
        // the key's time and flag, and the clip's stss would point at a P frame; the
        // size tells them apart, so from there on the reader's own times and flags
        // stand (FragmentKeys::is_key in the copy).
        let truth: Vec<i64> = (0..8).map(|i| i * 166_667).collect();
        let frames = frames_at(&truth, &[0, 3]);
        let mut m = FrameMap::new(&frames);
        for (i, &t) in truth.iter().enumerate().take(3) {
            assert!(next_at(&mut m, &frames, i, t).is_some());
        }
        assert_eq!(m.next(truth[4], frames[4].size, false), None);
        assert_eq!(
            m.next(truth[5], frames[5].size, false),
            None,
            "parted for good"
        );
        let why = m.mismatch().unwrap();
        assert!(
            why.contains("video sample 3 reads 1004 bytes, 1003"),
            "{why}"
        );
        // An added sample parts the same way.
        let mut m = FrameMap::new(&frames);
        assert!(next_at(&mut m, &frames, 0, 0).is_some());
        assert_eq!(m.next(83_000, 77, false), None);
        assert!(m.mismatch().unwrap().contains("sample 1 reads 77 bytes"));
    }

    #[test]
    fn frame_map_falls_back_past_the_fragments_and_when_they_part() {
        let frames = frames_at(&[0, 166_667], &[0]);
        let mut m = FrameMap::new(&frames);
        assert!(next_at(&mut m, &frames, 0, 0).is_some());
        assert!(next_at(&mut m, &frames, 1, 166_667).is_some());
        // A sample past the parsed fragments (a cut-off tail) keeps the reader's time.
        assert_eq!(next_at(&mut m, &frames, 2, 333_333), None);
        assert!(m.mismatch().unwrap().contains("3 video samples read, 2"));
        // Fewer read than parsed is reported too.
        let mut m = FrameMap::new(&frames);
        next_at(&mut m, &frames, 0, 0);
        assert!(m.mismatch().is_some());
        // A reader time over a second off: different samples, today's path from there.
        let frames = frames_at(&[0, 166_667, 333_333], &[0]);
        let mut m = FrameMap::new(&frames);
        next_at(&mut m, &frames, 0, 0);
        assert_eq!(
            next_at(&mut m, &frames, 1, 166_667 + FRAME_MATCH_100NS + 1),
            None
        );
        assert_eq!(next_at(&mut m, &frames, 2, 333_333), None);
        assert!(m.mismatch().unwrap().contains("time of video sample 1"));
    }

    #[test]
    fn forward_never_lets_a_time_stand_still_or_go_back() {
        let mut f = Forward::new(1);
        let got: Vec<i64> = [0, 10, 10, 5, 30].iter().map(|&t| f.time(t)).collect();
        assert_eq!(got, vec![0, 10, 11, 12, 30]);
        assert_eq!((f.nudged, f.written), (2, 5));
        // Pass keeps a reordered stream's times and only counts.
        let mut f = Forward::new(1);
        let got: Vec<i64> = [0, 20, 10, 30].iter().map(|&t| f.pass(t)).collect();
        assert_eq!(got, vec![0, 20, 10, 30]);
        assert_eq!((f.nudged, f.written), (1, 4));
    }

    #[test]
    fn fragment_keys_decide_what_they_cover() {
        let k = FragmentKeys {
            keys_100ns: vec![0, 10_000_000],
            end_100ns: 20_000_000,
            samples: 60,
            frames: Vec::new(),
        };
        // MF's false clean point at 0.333 s is dropped; a real key MF missed is kept.
        assert!(!k.is_key(3_333_000, true));
        assert!(k.is_key(10_000_000, false));
        // Times read through MF round differently; within the tolerance they match.
        assert!(k.is_key(9_999_666, true));
        assert!(k.is_key(KEY_MATCH_100NS, false));
        assert!(!k.is_key(KEY_MATCH_100NS + 1, true));
        // Past the parsed fragments the report stands.
        assert!(k.is_key(20_000_000, true));
        assert!(!k.is_key(25_000_000, false));
    }

    #[test]
    fn fragment_keys_need_a_fragmented_video_track() {
        assert_eq!(fkeys(b"not an mp4"), Err(Mp4Error::NotMp4));
        // A plain (indexed) file has no trex for its video track.
        assert_eq!(fkeys(&file(&Spec::default())), Err(Mp4Error::NotMp4));
        // A moof before any moov.
        let mut f = bx(b"ftyp", b"isom");
        f.extend(frag(2, Some(0), &[(1000, true)]));
        assert_eq!(fkeys(&f), Err(Mp4Error::NotMp4));
    }

    #[test]
    fn snap_and_label() {
        assert_eq!(snap_before(&[0, 500_000, 1_000_000], 700_000), 500_000);
        assert_eq!(snap_before(&[0, 500_000, 1_000_000], 500_000), 500_000);
        assert_eq!(snap_before(&[0, 500_000, 1_000_000], 2_000_000), 1_000_000);
        assert_eq!(snap_before(&[100], 50), 100);
        assert_eq!(snap_before(&[], 50), 0);
        assert_eq!(fps_label(59_940), "60 fps");
        assert_eq!(fps_label(120_000), "120 fps");
        assert_eq!(fps_label(29_970), "30 fps");
    }

    #[test]
    fn read_info_path_reports_a_missing_file() {
        let p = std::env::temp_dir().join("dejavu-mp4-no-such-file.mp4");
        assert!(matches!(
            read_info_path(&p, Detail::Summary),
            Err(Mp4Error::Io(_))
        ));
    }

    #[test]
    fn read_tracks_reads_an_indexed_h264_clip() {
        // The test movie's audio track has samples but no chunk table: its samples
        // cannot be placed, and a track that cannot be copied is an error.
        let s = Spec {
            audio: true,
            chunked: true,
            mdat: 600,
            ..Spec::default()
        };
        assert_eq!(
            read_tracks(&mut Cursor::new(&file(&s))),
            Err(Mp4Error::Truncated)
        );
        let i = info(&file(&s), Detail::Summary).unwrap();
        assert_eq!((i.audio_tracks, i.bit_depth), (1, 8));
        let s = Spec { audio: false, ..s };
        let f = file(&s);
        let t = read_tracks(&mut Cursor::new(&f)).unwrap();
        assert_eq!(t.len(), 1);
        let v = &t[0];
        assert_eq!(&v.handler, b"vide");
        assert_eq!(&v.sample_entry[4..8], b"avc1");
        assert_eq!(v.timescale, 90_000);
        let offsets: Vec<u64> = v.samples.iter().map(|x| x.offset).collect();
        assert_eq!(offsets, [32, 132, 232, 332, 432, 532]);
        for x in &v.samples {
            assert_eq!(x.size, 100);
            assert!(x.offset >= 32 && x.offset + x.size as u64 <= 32 + 600);
            assert_eq!(x.duration, 1500);
        }
        let dts: Vec<i64> = v.samples.iter().map(|x| x.dts).collect();
        assert_eq!(dts, [0, 1500, 3000, 4500, 6000, 7500]);
        let keys: Vec<bool> = v.samples.iter().map(|x| x.key).collect();
        assert_eq!(keys, [true, false, false, true, false, false]);
        // Fragmented files and garbage are errors.
        let frag = Spec {
            mvex: true,
            ..Spec::default()
        };
        assert_eq!(
            read_tracks(&mut Cursor::new(&file(&frag))),
            Err(Mp4Error::Fragmented)
        );
        assert_eq!(
            read_tracks(&mut Cursor::new(b"not an mp4")),
            Err(Mp4Error::NotMp4)
        );
        for n in 0..f.len() {
            let _ = read_tracks(&mut Cursor::new(&f[..n]));
            let _ = read_marker(&mut Cursor::new(&f[..n]));
        }
        assert_eq!(read_marker(&mut Cursor::new(&f)), None);
    }

    #[test]
    fn read_tracks_refuses_reordered_av1() {
        let mut e = vec![0u8; 24];
        e.extend(be32(&[(1920 << 16) | 1080]));
        e.extend_from_slice(&[0; 50]);
        let av1 = |ctts| Spec {
            chunked: true,
            mdat: 600,
            ctts: Some(ctts),
            entry: Some(bx(b"av01", &e)),
            ..Spec::default()
        };
        assert_eq!(
            read_tracks(&mut Cursor::new(&file(&av1((0, vec![(1, 3000), (5, 0)]))))),
            Err(Mp4Error::Io("ctts".into()))
        );
        // One constant offset is a late start, as Media Foundation writes it in a
        // process shown Windows 10: read, and carried in `ctts`.
        for ctts in [
            (0, vec![(6, 0)]),
            (0, vec![(6, 30_208)]),
            (1, vec![(2, 1500), (4, 1500)]),
        ] {
            let runs: Vec<(u32, i64)> = ctts.1.iter().map(|&(n, o)| (n, o as i64)).collect();
            let t = read_tracks(&mut Cursor::new(&file(&av1(ctts)))).unwrap();
            assert_eq!(t[0].samples.len(), 6);
            assert_eq!(t[0].first_composition(), runs[0].1);
            assert_eq!(t[0].ctts, runs);
        }
        // v1 offsets are signed.
        let t = read_tracks(&mut Cursor::new(&file(&av1((1, vec![(6, -1500)]))))).unwrap();
        assert_eq!(t[0].first_composition(), -1500);
        // H.264 with ctts reads; the composition offsets are not needed to copy.
        let h = Spec {
            chunked: true,
            mdat: 600,
            ctts: Some((0, vec![(6, 0)])),
            ..Spec::default()
        };
        assert_eq!(
            read_tracks(&mut Cursor::new(&file(&h))).unwrap()[0]
                .samples
                .len(),
            6
        );
    }

    /// A visual sample entry with `kids` after its 78 bytes of fields.
    fn visual(kind: &[u8; 4], kids: &[u8]) -> Vec<u8> {
        let mut e = vec![0u8; 24];
        e.extend(be32(&[(1920 << 16) | 1080]));
        e.extend_from_slice(&[0; 50]);
        e.extend_from_slice(kids);
        bx(kind, &e)
    }

    #[test]
    fn bit_depth_comes_from_the_codec_configuration() {
        let depth = |entry: Vec<u8>| {
            let s = Spec {
                entry: Some(entry),
                ..Spec::default()
            };
            let f = file(&s);
            let k = info(&f, Detail::Keyframes).unwrap().bit_depth;
            assert_eq!(info(&f, Detail::Summary).unwrap().bit_depth, k);
            k
        };
        // av1C byte 2: high_bitdepth 0x40, twelve_bit 0x20.
        assert_eq!(
            depth(visual(b"av01", &bx(b"av1C", &[0x81, 0x09, 0x0c, 0]))),
            8
        );
        assert_eq!(
            depth(visual(b"av01", &bx(b"av1C", &[0x81, 0x09, 0x4c, 0]))),
            10
        );
        assert_eq!(
            depth(visual(b"av01", &bx(b"av1C", &[0x81, 0x49, 0x6c, 0]))),
            12
        );
        // avcC: Main is 8-bit; High 10 says so in its extension.
        let sps = [0x67, 0x4d, 0x00, 0x28];
        let mut main = vec![1, 77, 0, 40, 0xff, 0xe1, 0, 4];
        main.extend_from_slice(&sps);
        main.extend_from_slice(&[1, 0, 2, 0x68, 0xee]);
        assert_eq!(depth(visual(b"avc1", &bx(b"avcC", &main))), 8);
        let mut high10 = vec![1, 110, 0, 40, 0xff, 0xe1, 0, 4];
        high10.extend_from_slice(&sps);
        high10.extend_from_slice(&[1, 0, 2, 0x68, 0xee, 0xfd, 0xfa, 0xfa, 0]);
        assert_eq!(depth(visual(b"avc1", &bx(b"avcC", &high10))), 10);
        // High 10 without the extension still reads as 10-bit.
        let mut bare = high10.clone();
        bare.truncate(bare.len() - 4);
        assert_eq!(depth(visual(b"avc1", &bx(b"avcC", &bare))), 10);
        // hvcC byte 17: bitDepthLumaMinus8.
        let mut hvcc = vec![0u8; 23];
        hvcc[17] = 0xf8 | 2;
        assert_eq!(depth(visual(b"hvc1", &bx(b"hvcC", &hvcc))), 10);
        // No configuration box: 8.
        assert_eq!(depth(visual(b"av01", &[])), 8);
    }

    fn colr(p: u16, t: u16, m: u16, full_range: bool) -> Vec<u8> {
        let mut b = b"nclx".to_vec();
        b.extend(p.to_be_bytes());
        b.extend(t.to_be_bytes());
        b.extend(m.to_be_bytes());
        b.push(if full_range { 0x80 } else { 0 });
        bx(b"colr", &b)
    }

    fn with_entry(entry: Vec<u8>) -> Spec {
        Spec {
            entry: Some(entry),
            ..Spec::default()
        }
    }

    #[test]
    fn audio_names_come_from_each_hdlr() {
        let s = Spec {
            names: vec!["Mix", "Game"],
            ..Spec::default()
        };
        for d in [Detail::Summary, Detail::Keyframes] {
            let i = info(&file(&s), d).unwrap();
            assert_eq!(i.audio_names, ["Mix", "Game"]);
            assert_eq!(i.audio_tracks, 2);
        }
        let mf = Spec {
            names: vec!["SoundHandler"],
            ..Spec::default()
        };
        assert_eq!(
            info(&file(&mf), Detail::Summary).unwrap().audio_names,
            ["SoundHandler"]
        );
        // The unnamed audio track of the older fixtures has an empty name.
        let plain = Spec {
            audio: true,
            ..Spec::default()
        };
        let i = info(&file(&plain), Detail::Summary).unwrap();
        assert_eq!(i.audio_names, [""]);
        let none = info(&file(&Spec::default()), Detail::Summary).unwrap();
        assert!(none.audio_names.is_empty());
        // A long name is cut at the read bound, not an error.
        let long: &'static str = Box::leak("x".repeat(300).into_boxed_str());
        let l = Spec {
            names: vec![long],
            ..Spec::default()
        };
        let i = info(&file(&l), Detail::Summary).unwrap();
        assert_eq!(i.audio_names, ["x".repeat(128)]);
    }

    #[test]
    fn colour_comes_from_the_video_entry() {
        let with = with_entry(visual(b"av01", &colr(9, 16, 9, false)));
        for d in [Detail::Summary, Detail::Keyframes] {
            let c = info(&file(&with), d).unwrap().colour.unwrap();
            assert_eq!(
                (c.primaries, c.transfer, c.matrix, c.full_range),
                (9, 16, 9, false)
            );
        }
        let full_range = with_entry(visual(b"av01", &colr(1, 1, 1, true)));
        assert!(
            info(&file(&full_range), Detail::Summary)
                .unwrap()
                .colour
                .unwrap()
                .full_range
        );
        let none = with_entry(visual(b"av01", &[]));
        assert_eq!(info(&file(&none), Detail::Summary).unwrap().colour, None);
    }

    fn format_of(b: &[u8]) -> Res<Option<VideoFormat>> {
        video_format(&mut Cursor::new(b))
    }

    #[test]
    fn video_format_reads_depth_and_hdr() {
        let ten = with_entry(visual(b"av01", &bx(b"av1C", &[0x81, 0x09, 0x4c, 0])));
        let f = format_of(&file(&ten)).unwrap().unwrap();
        assert_eq!((f.codec, f.bit_depth), (*b"av01", 10));
        assert!(is_hdr(&f));
        let eight = with_entry(visual(b"av01", &bx(b"av1C", &[0x81, 0x09, 0x0c, 0])));
        let f = format_of(&file(&eight)).unwrap().unwrap();
        assert_eq!(f.bit_depth, 8);
        assert!(!is_hdr(&f));
        // No configuration box reads as 8-bit.
        let bare = format_of(&file(&Spec::default())).unwrap().unwrap();
        assert_eq!(
            (bare.codec, bare.bit_depth, bare.colour),
            (*b"avc1", 8, None)
        );
        // A PQ or HLG transfer counts even at 8 bits; BT.709 does not.
        for (t, hdr) in [(16, true), (18, true), (1, false)] {
            let s = with_entry(visual(b"av01", &colr(9, t, 9, false)));
            assert_eq!(is_hdr(&format_of(&file(&s)).unwrap().unwrap()), hdr);
        }
    }

    #[test]
    fn video_format_accepts_fragmented_files() {
        for (entry, depth) in [
            (visual(b"av01", &bx(b"av1C", &[0x81, 0x09, 0x4c, 0])), 10),
            (visual(b"av01", &bx(b"av1C", &[0x81, 0x09, 0x0c, 0])), 8),
        ] {
            let s = Spec {
                mvex: true,
                entry: Some(entry),
                ..Spec::default()
            };
            let f = file(&s);
            assert_eq!(info(&f, Detail::Summary), Err(Mp4Error::Fragmented));
            let v = format_of(&f).unwrap().unwrap();
            assert_eq!(v.bit_depth, depth);
            assert_eq!(is_hdr(&v), depth == 10);
        }
    }

    #[test]
    fn video_format_without_video_or_with_garbage() {
        let mut audio_only = bx(b"ftyp", b"isom");
        let mut m = bx(b"mvhd", &full(0, &be32(&[0, 0, 1000, 100, 0])));
        m.extend(audio_trak());
        audio_only.extend(bx(b"moov", &m));
        assert_eq!(format_of(&audio_only), Ok(None));
        assert_eq!(format_of(b"not an mp4"), Err(Mp4Error::NotMp4));
        assert!(format_of(b"").is_err());
        let f = file(&Spec {
            mvex: true,
            names: vec!["Mix"],
            ..Spec::default()
        });
        for n in 0..f.len() {
            let _ = format_of(&f[..n]);
        }
    }

    #[test]
    fn summary_with_names_and_colour_stays_small() {
        let n = 50_000u32;
        let s = Spec {
            stts: vec![(1, 1500); n as usize],
            stss: Some((1..=n).collect()),
            names: vec!["Mix", "Game", "Microphone"],
            entry: Some(visual(
                b"av01",
                &[bx(b"av1C", &[0x81, 0x09, 0x4c, 0]), colr(9, 16, 9, false)].concat(),
            )),
            mdat: 1 << 20,
            ..Spec::default()
        };
        let f = file(&s);
        let mut c = Counting {
            inner: Cursor::new(&f),
            read: 0,
        };
        let i = read_info(&mut c, Detail::Summary).unwrap();
        assert_eq!(i.audio_names, ["Mix", "Game", "Microphone"]);
        assert!(i.colour.is_some());
        assert!(c.read < 64 * 1024, "summary read {} bytes", c.read);
    }
}
