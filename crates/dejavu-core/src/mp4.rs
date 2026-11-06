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
/// Bytes of `stsd` read: the full-box header, entry count, entry header and the visual
/// sample entry up to its height field.
const STSD_BYTES: u64 = 8 + 8 + 28;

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
        Detail::Summary => parse_moov(r, body, end, detail),
        Detail::Keyframes => {
            let n = end - body;
            if n > MAX_MOOV {
                return Err(Mp4Error::Io(format!("moov box of {n} bytes is too large")));
            }
            let mut buf = vec![0u8; n as usize];
            r.seek(SeekFrom::Start(body)).map_err(io_err)?;
            r.read_exact(&mut buf).map_err(io_err)?;
            parse_moov(&mut Cursor::new(buf), 0, n, detail)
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
    /// `(segment_duration in movie timescale, media_time in media timescale)`.
    edits: Vec<(u64, i64)>,
}

#[derive(Default)]
struct Movie {
    timescale: u32,
    duration: u64,
    tracks: Vec<Track>,
}

fn parse_moov<R: Read + Seek>(r: &mut R, start: u64, end: u64, detail: Detail) -> Res<MediaInfo> {
    let mut m = Movie::default();
    children(r, start, end, |r, h| {
        match &h.kind {
            b"mvex" => return Err(Mp4Error::Fragmented),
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
    summarize(&m, detail)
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
                let b = body(r, &h, 12)?;
                let mut b = Bytes::new(&b);
                b.skip(8)?;
                t.handler = b.take()?;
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
    b.skip(4)?; // entry size
    t.codec = b.take()?;
    // A visual sample entry: 6 reserved, data reference index, 16 pre-defined/reserved.
    if b.skip(24).is_ok()
        && let (Ok(w), Ok(h)) = (b.u16(), b.u16())
    {
        t.width = w as u32;
        t.height = h as u32;
    }
    Ok(())
}

fn parse_elst(b: &[u8], t: &mut Track) -> Res<()> {
    let mut b = Bytes::new(b);
    let v = version(&mut b)?;
    let size = if v == 1 { 20 } else { 12 };
    let n = (b.u32()? as u64).min(b.room(size)).min(MAX_EDITS);
    t.edits = (0..n)
        .map(|_| {
            let e = if v == 1 {
                (b.u64()?, b.u64()? as i64)
            } else {
                (b.u32()? as u64, b.u32()? as i32 as i64)
            };
            b.skip(4)?; // media rate
            Ok(e)
        })
        .collect::<Res<_>>()?;
    Ok(())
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
    Ok(MediaInfo {
        duration_100ns,
        width,
        height,
        fps_milli,
        codec: v.codec,
        has_audio: m.tracks.iter().any(|t| &t.handler == b"soun"),
        keyframes_100ns: match detail {
            Detail::Summary => Vec::new(),
            Detail::Keyframes => keyframes(v, m.timescale),
        },
        frames: v.samples,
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

    // Empty edits before the first media edit delay the track; the media edit's
    // media_time removes the composition (B-frame) delay.
    let (mut empty, mut media_time) = (0i128, 0i128);
    for &(seg, mt) in &t.edits {
        if mt >= 0 {
            media_time = mt as i128;
            break;
        }
        empty += seg as i128;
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
    out.sort_unstable();
    out.dedup();
    out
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
        let mut stbl = stsd(&avc1(1920, 1080));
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
}
