//! The shrink encode: decode a clip's video, re-encode it with SVT-AV1 and write a
//! moov-first MP4 next to it, with every audio track copied byte for byte from the
//! source's sample tables.
//!
//! The source is only ever opened read-only. Any error deletes the part file (and a temp
//! `mdat`, though the shrink reserves `moov` and writes none). Replacing the original is
//! not done here: `verify` and `swap::replace_verified` own that.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dejavu_core::mp4::{self, Detail, Edit, Mp4Error, TrackTable};
use dejavu_core::mp4_write::{
    AudioTrack, MOVIE_TIMESCALE, MdatMode, Mp4Writer, VideoTrack, av1c_from_sequence_header,
    moov_upper_bound,
};
use dejavu_core::size_policy::{
    SHRINK_KEYFRAME_SECONDS, SHRINK_PRESET, SizeSoFar, SourceCodec, marker_json, projected_too_big,
};

use crate::frames::{FrameSource, FrameSpec};
use crate::svt::{BT709_LIMITED, Packet, Rc, SvtEncoder, SvtParams};

/// The output video timescale.
const VIDEO_TIMESCALE: u32 = 90_000;
/// Audio is written once its dts is at most this far past the last written video dts.
const INTERLEAVE_SECS: f64 = 0.5;
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const DISK_CHECK_EVERY: Duration = Duration::from_secs(5);
const PAUSE_STEP: Duration = Duration::from_millis(200);

/// How a long job is stopped, paused or kept off a full disk.
#[derive(Debug, Clone, Default)]
pub struct Control {
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    /// The free space `part`'s volume must keep; 0 is no disk guard.
    pub min_free_bytes: u64,
}

impl Control {
    /// `Err("cancelled")` once cancelled; while paused, sleeps in 200 ms steps and
    /// re-checks cancel. Every long Stage 3 loop calls it between frames.
    pub fn checkpoint(&self) -> Result<(), String> {
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
            if !self.paused.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::sleep(PAUSE_STEP);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeStats {
    pub frames: u32,
    /// The part file's size.
    pub bytes: u64,
    pub encode_ms: u64,
}

/// Re-encodes `src` into `part` at `crf` with `threads` encoder threads. Stops with
/// `Err("too big: saves under 15%")` as soon as the media passes `max_bytes`, or earlier,
/// with `Err("too big: saves under 15% (projected at frame <out> of <total>, <n> decoded)")`,
/// once `size_policy::projected_too_big` says the rest of the clip will pass it (a clip
/// well over the bar stops after its first keyframe interval is out); with
/// `Err("low disk space")` when `ctl.min_free_bytes` is no longer free, and with
/// `Err("cancelled")` on cancel; every error deletes `part`. `progress(done, total)`
/// runs at most 4 times a second.
pub fn shrink_encode(
    src: &Path,
    part: &Path,
    crf: u8,
    threads: u32,
    max_bytes: u64,
    ctl: &Control,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<EncodeStats, String> {
    let r = encode(src, part, crf, threads, max_bytes, ctl, progress);
    if r.is_err() {
        let _ = std::fs::remove_file(part);
        let _ = std::fs::remove_file(mdat_tmp(part));
    }
    r
}

pub(crate) fn mdat_tmp(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_owned();
    s.push(".mdat.tmp");
    PathBuf::from(s)
}

pub(crate) fn mp4_err(e: Mp4Error) -> String {
    match e {
        Mp4Error::Fragmented => "fragmented source".into(),
        e => e.to_string(),
    }
}

/// The `mvhd` timescale, which the source's `elst` segment durations count in.
pub(crate) fn movie_timescale<R: Read + Seek>(r: &mut R) -> Result<u32, String> {
    let io = |e: std::io::Error| e.to_string();
    let end = r.seek(SeekFrom::End(0)).map_err(io)?;
    let header = |r: &mut R, at: u64| -> Result<(u64, [u8; 4], u64), String> {
        let mut h = [0u8; 16];
        r.seek(SeekFrom::Start(at)).map_err(io)?;
        r.read_exact(&mut h[..8]).map_err(io)?;
        let kind: [u8; 4] = h[4..8].try_into().unwrap_or_default();
        let (size, body) = match u32::from_be_bytes(h[..4].try_into().unwrap_or_default()) {
            1 => {
                r.read_exact(&mut h[8..]).map_err(io)?;
                (
                    u64::from_be_bytes(h[8..].try_into().unwrap_or_default()),
                    16,
                )
            }
            0 => (end - at, 8),
            s => (s as u64, 8),
        };
        if size < body {
            return Err("bad box size".into());
        }
        Ok((at + size, kind, at + body))
    };
    let mut at = 0;
    while at + 8 <= end {
        let (next, kind, body) = header(r, at)?;
        if &kind == b"moov" {
            let mut c = body;
            while c + 8 <= next {
                let (cn, ck, cb) = header(r, c)?;
                if &ck == b"mvhd" {
                    let mut v = [0u8; 1];
                    r.seek(SeekFrom::Start(cb)).map_err(io)?;
                    r.read_exact(&mut v).map_err(io)?;
                    let skip = if v[0] == 1 { 3 + 16 } else { 3 + 8 };
                    r.seek(SeekFrom::Current(skip)).map_err(io)?;
                    let mut ts = [0u8; 4];
                    r.read_exact(&mut ts).map_err(io)?;
                    return Ok(u32::from_be_bytes(ts));
                }
                c = cn;
            }
            break;
        }
        at = next;
    }
    Err("no mvhd".into())
}

fn rescale(v: u64, from: u32, to: u32) -> u64 {
    if from == 0 || from == to {
        return v;
    }
    ((v as u128 * to as u128 + from as u128 / 2) / from as u128) as u64
}

/// The `channelcount` of an `mp4a` sample entry (box header included).
pub(crate) fn channels(entry: &[u8]) -> u16 {
    entry
        .get(24..26)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .filter(|&c| c > 0)
        .unwrap_or(2)
}

/// `(max, avg)` bitrate from the `esds` DecoderConfigDescriptor of a sample entry.
pub(crate) fn esds_bitrates(entry: &[u8]) -> Option<(u32, u32)> {
    let at = entry.windows(4).position(|w| w == b"esds")? + 4 + 4;
    let b = entry.get(at..)?;
    let mut i = 0usize;
    while i < b.len() {
        let tag = b[i];
        i += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let c = *b.get(i)?;
            i += 1;
            len = (len << 7) | (c & 0x7f) as usize;
            if c & 0x80 == 0 {
                break;
            }
        }
        match tag {
            3 => {
                let flags = *b.get(i + 2)?;
                i += 3;
                if flags & 0x80 != 0 {
                    i += 2;
                }
                if flags & 0x40 != 0 {
                    i += 1 + *b.get(i)? as usize;
                }
                if flags & 0x20 != 0 {
                    i += 2;
                }
            }
            4 => {
                let d = b.get(i + 5..i + 13)?;
                let max = u32::from_be_bytes(d[..4].try_into().ok()?);
                let avg = u32::from_be_bytes(d[4..].try_into().ok()?);
                return Some((max, avg));
            }
            _ => i += len,
        }
    }
    None
}

/// The average bitrate of a track from its samples.
pub(crate) fn measured_bitrate(t: &TrackTable) -> u32 {
    let bytes: u64 = t.samples.iter().map(|s| s.size as u64).sum();
    let ticks: u64 = t.samples.iter().map(|s| s.duration as u64).sum();
    if ticks == 0 {
        return 0;
    }
    (bytes as u128 * 8 * t.timescale as u128 / ticks as u128).min(u32::MAX as u128) as u32
}

/// An audio track's edits with segment durations moved to the writer's movie timescale.
fn movie_edits(edits: &[Edit], movie_ts: u32) -> Vec<Edit> {
    edits
        .iter()
        .map(|e| Edit {
            segment_duration: rescale(e.segment_duration, movie_ts, MOVIE_TIMESCALE),
            ..*e
        })
        .collect()
}

/// One source audio track being copied.
struct AudioCopy {
    id: u32,
    table: TrackTable,
    next: usize,
}

impl AudioCopy {
    fn next_secs(&self) -> Option<f64> {
        let s = self.table.samples.get(self.next)?;
        Some(s.dts as f64 / self.table.timescale.max(1) as f64)
    }
}

struct Out {
    writer: Mp4Writer,
    video: u32,
    audio: Vec<AudioCopy>,
    src: File,
    buf: Vec<u8>,
    /// The packet waiting for the next one's pts, which gives its duration.
    held: Option<(i64, Packet)>,
    last_video_secs: f64,
    frames: u32,
    max_bytes: u64,
    last_frame_ticks: u32,
    /// Video bytes written.
    video_bytes: u64,
    /// Source audio bytes not written yet.
    audio_left: u64,
    /// `src_prefix[n]`: the source's video bytes in its first `n` samples.
    src_prefix: Vec<u64>,
    /// Frames out before the projection is trusted: one keyframe interval.
    min_frames: u32,
    total_frames: u32,
    /// Frames decoded and sent to the encoder, for the message.
    decoded: u32,
}

pub(crate) fn to_video_ticks(pts_100ns: i64) -> i64 {
    // Rounded: 166 666 (a 60 fps step in 100 ns) is 1500 ticks.
    let v = pts_100ns as i128 * VIDEO_TIMESCALE as i128;
    let q = (v + v.signum() * 5_000_000) / 10_000_000;
    q as i64
}

impl Out {
    /// Writes every audio sample, across tracks in dts order, whose dts is at most
    /// `limit` seconds.
    fn audio_until(&mut self, limit: f64) -> Result<(), String> {
        loop {
            let pick = self
                .audio
                .iter()
                .enumerate()
                .filter_map(|(i, a)| a.next_secs().map(|t| (i, t)))
                .filter(|&(_, t)| t <= limit)
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((i, _)) = pick else { return Ok(()) };
            let a = &mut self.audio[i];
            let s = a.table.samples[a.next];
            a.next += 1;
            self.buf.resize(s.size as usize, 0);
            self.src
                .seek(SeekFrom::Start(s.offset))
                .and_then(|_| self.src.read_exact(&mut self.buf))
                .map_err(|e| format!("read audio: {e}"))?;
            self.writer
                .write(a.id, s.dts, s.duration, s.key, &self.buf)
                .map_err(|e| format!("write audio: {e}"))?;
            self.audio_left = self.audio_left.saturating_sub(s.size as u64);
            self.check_size()?;
        }
    }

    fn check_size(&self) -> Result<(), String> {
        if self.writer.bytes_written() > self.max_bytes {
            return Err("too big: saves under 15%".into());
        }
        Ok(())
    }

    /// Stops a clip whose projected size is past the bar (`size_policy::projected_too_big`).
    fn check_projection(&self) -> Result<(), String> {
        let n = self.src_prefix.len() - 1;
        let done = self.src_prefix[(self.frames as usize).min(n)];
        let s = SizeSoFar {
            written: self.writer.bytes_written(),
            audio_left: self.audio_left,
            frames_out: self.frames,
            video_out: self.video_bytes,
            src_video_done: done,
            src_video_left: self.src_prefix[n] - done,
            frames_total: self.total_frames,
        };
        if projected_too_big(&s, self.min_frames, self.max_bytes) {
            return Err(format!(
                "too big: saves under 15% (projected at frame {} of {}, {} decoded)",
                self.frames, self.total_frames, self.decoded
            ));
        }
        Ok(())
    }

    /// Takes one encoder packet; the one before it is written now that its duration is
    /// known.
    fn packet(&mut self, p: Packet) -> Result<(), String> {
        let ticks = to_video_ticks(p.pts);
        if let Some((held_ticks, held)) = self.held.take() {
            let step = ticks - held_ticks;
            if step <= 0 || step > u32::MAX as i64 {
                return Err(format!("video pts goes back at frame {}", self.frames));
            }
            self.write_video(held_ticks, step as u32, &held)?;
        }
        self.held = Some((ticks, p));
        Ok(())
    }

    fn write_video(&mut self, ticks: i64, duration: u32, p: &Packet) -> Result<(), String> {
        self.writer
            .write(self.video, ticks, duration, p.key, &p.data)
            .map_err(|e| format!("write video: {e}"))?;
        self.frames += 1;
        self.video_bytes += p.data.len() as u64;
        self.last_video_secs = ticks as f64 / VIDEO_TIMESCALE as f64;
        self.check_size()?;
        self.check_projection()?;
        self.audio_until(self.last_video_secs + INTERLEAVE_SECS)
    }

    /// Writes the held packet with the source's last frame duration and every audio
    /// sample left.
    fn flush(&mut self) -> Result<(), String> {
        if let Some((ticks, held)) = self.held.take() {
            let d = self.last_frame_ticks.max(1);
            self.write_video(ticks, d, &held)?;
        }
        self.audio_until(f64::INFINITY)
    }
}

fn encode(
    src: &Path,
    part: &Path,
    crf: u8,
    threads: u32,
    max_bytes: u64,
    ctl: &Control,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<EncodeStats, String> {
    let started = Instant::now();
    let info = mp4::read_info_path(src, Detail::Keyframes).map_err(mp4_err)?;
    let tracks = mp4::read_tracks_path(src).map_err(mp4_err)?;
    let mut file = File::open(src).map_err(|e| format!("open source: {e}"))?;
    crate::io_priority::hint(&file);
    let src_bytes = file.metadata().map_err(|e| e.to_string())?.len();
    let movie_ts = movie_timescale(&mut file)?;
    let video = tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .ok_or("no video track")?;
    let audio: Vec<&TrackTable> = tracks.iter().filter(|t| &t.handler == b"soun").collect();
    let codec = SourceCodec::from_fourcc(info.codec);
    let marker = marker_json(codec, src_bytes, crf);

    let mut frames = FrameSource::open(src, FrameSpec::default())?;
    let (width, height) = frames.size();
    let fps_milli = if info.fps_milli > 0 {
        info.fps_milli
    } else {
        60_000
    };
    let keyint = ((SHRINK_KEYFRAME_SECONDS as u64 * fps_milli as u64 + 500) / 1000).max(1) as u32;
    let colour = video.colour.unwrap_or(BT709_LIMITED);
    let mut enc = SvtEncoder::new(&SvtParams {
        width,
        height,
        fps_num: fps_milli,
        fps_den: 1000,
        preset: SHRINK_PRESET,
        rc: Rc::Crf(crf),
        keyint_frames: keyint,
        threads,
        colour,
    })?;
    let av1c = av1c_from_sequence_header(enc.sequence_header())
        .ok_or("SVT-AV1 stream header has no sequence header")?;

    // A few spare entries in case the decoder emits more frames than the table holds.
    let video_samples = info.frames.max(video.samples.len() as u32) as u64 + 16;
    let audio_samples: Vec<u64> = audio.iter().map(|t| t.samples.len() as u64).collect();
    let moov_bytes = moov_upper_bound(video_samples, &audio_samples, marker.len());
    let mut writer = Mp4Writer::create(part, MdatMode::Reserved { moov_bytes })
        .map_err(|e| format!("create part: {e}"))?;
    if let Some(f) = writer.file() {
        crate::io_priority::hint(f);
    }
    let video_id = writer.add_video(VideoTrack {
        width,
        height,
        timescale: VIDEO_TIMESCALE,
        av1c,
        colour: Some(colour),
        // The decoded pts are presentation times, so the writer's own start-keeping
        // edit list reproduces the video's start.
        edits: Vec::new(),
    });
    let mut copies = Vec::new();
    for t in audio {
        let asc = t
            .asc
            .clone()
            .ok_or("audio track without an AudioSpecificConfig")?;
        let (max_bitrate, avg_bitrate) = esds_bitrates(&t.sample_entry)
            .filter(|&(_, avg)| avg > 0)
            .unwrap_or_else(|| {
                let b = measured_bitrate(t);
                (b, b)
            });
        let id = writer.add_audio(AudioTrack {
            timescale: t.timescale,
            channels: channels(&t.sample_entry),
            asc,
            avg_bitrate,
            max_bitrate,
            handler: t.name.clone(),
            edits: movie_edits(&t.edits, movie_ts),
            tkhd: Some((t.tkhd_flags, t.alternate_group)),
        });
        copies.push(AudioCopy {
            id,
            table: t.clone(),
            next: 0,
        });
    }
    let last_frame_ticks = video
        .samples
        .last()
        .map(|s| rescale(s.duration as u64, video.timescale, VIDEO_TIMESCALE) as u32)
        .filter(|&d| d > 0)
        .unwrap_or_else(|| (VIDEO_TIMESCALE as u64 * 1000 / fps_milli as u64) as u32);
    let mut src_prefix = Vec::with_capacity(video.samples.len() + 1);
    src_prefix.push(0u64);
    for s in &video.samples {
        src_prefix.push(src_prefix[src_prefix.len() - 1] + s.size as u64);
    }
    let audio_left = copies
        .iter()
        .flat_map(|c| c.table.samples.iter())
        .map(|s| s.size as u64)
        .sum();
    let mut out = Out {
        writer,
        video: video_id,
        audio: copies,
        src: file,
        buf: Vec::new(),
        held: None,
        last_video_secs: 0.0,
        frames: 0,
        max_bytes,
        last_frame_ticks,
        video_bytes: 0,
        audio_left,
        src_prefix,
        min_frames: keyint,
        total_frames: info.frames.max(video.samples.len() as u32),
        decoded: 0,
    };

    let total = info.frames;
    let mut fed = 0u32;
    let mut last_progress: Option<Instant> = None;
    let mut last_disk = Instant::now();
    let volume = part.parent().unwrap_or(Path::new("."));
    let disk_ok = |min: u64| -> Result<(), String> {
        if min == 0 {
            return Ok(());
        }
        match crate::buffer::free_space(volume) {
            Some((_, free)) if free < min => Err("low disk space".into()),
            _ => Ok(()),
        }
    };
    disk_ok(ctl.min_free_bytes)?;
    while let Some(f) = frames.next()? {
        ctl.checkpoint()?;
        fed += 1;
        out.decoded = fed;
        for p in enc.send(&f)? {
            out.packet(p)?;
        }
        if last_disk.elapsed() >= DISK_CHECK_EVERY {
            disk_ok(ctl.min_free_bytes)?;
            last_disk = Instant::now();
        }
        if last_progress.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            progress(fed, total.max(fed));
            last_progress = Some(Instant::now());
        }
    }
    drop(frames);
    ctl.checkpoint()?;
    for p in enc.finish()? {
        out.packet(p)?;
    }
    out.flush()?;
    if out.frames != fed {
        return Err(format!("{fed} frames in, {} packets out", out.frames));
    }
    let Out {
        mut writer, frames, ..
    } = out;
    writer.set_marker(&marker);
    let bytes = writer.finish().map_err(|e| format!("finish: {e}"))?;
    if last_progress.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
        progress(fed, total.max(fed));
    }
    Ok(EncodeStats {
        frames,
        bytes,
        encode_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_cancels_and_pauses() {
        let ctl = Control::default();
        assert_eq!(ctl.checkpoint(), Ok(()));
        ctl.paused.store(true, Ordering::SeqCst);
        let cancel = ctl.cancel.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::SeqCst);
        });
        let at = Instant::now();
        assert_eq!(ctl.checkpoint(), Err("cancelled".into()));
        assert!(at.elapsed() >= Duration::from_millis(250));
        t.join().unwrap();
    }

    #[test]
    fn video_ticks_round_to_frames() {
        assert_eq!(to_video_ticks(0), 0);
        assert_eq!(to_video_ticks(166_666), 1500);
        assert_eq!(to_video_ticks(333_333), 3000);
        assert_eq!(to_video_ticks(10_000_000), 90_000);
    }

    #[test]
    fn mvhd_timescale_v0_and_v1() {
        fn moov(version: u8, ts: u32) -> Vec<u8> {
            let mut mvhd = vec![version, 0, 0, 0];
            mvhd.extend(vec![0u8; if version == 1 { 16 } else { 8 }]);
            mvhd.extend(ts.to_be_bytes());
            mvhd.extend([0u8; 8]);
            let mut b = ((mvhd.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend(b"mvhd");
            b.extend(mvhd);
            let mut m = ((b.len() + 8) as u32).to_be_bytes().to_vec();
            m.extend(b"moov");
            m.extend(b);
            let mut f = 16u32.to_be_bytes().to_vec();
            f.extend(b"ftypisom\0\0\0\0");
            f.extend(m);
            f
        }
        for v in [0, 1] {
            let mut c = std::io::Cursor::new(moov(v, 48_000));
            assert_eq!(movie_timescale(&mut c), Ok(48_000));
        }
        assert!(movie_timescale(&mut std::io::Cursor::new(vec![0u8; 4])).is_err());
    }

    #[test]
    fn esds_bitrates_from_a_sample_entry() {
        // mp4a entry: header, 28 bytes of fields, then esds.
        let mut e = vec![0u8; 36];
        e[4..8].copy_from_slice(b"mp4a");
        e[24..26].copy_from_slice(&1u16.to_be_bytes());
        let mut esds = vec![0, 0, 0, 0];
        esds.extend([3, 25, 0, 1, 0]); // ES_Descriptor, ES_ID 1, no flags
        esds.extend([4, 17, 0x40, 0x15, 0, 0, 0]);
        esds.extend(192_000u32.to_be_bytes());
        esds.extend(160_000u32.to_be_bytes());
        esds.extend([5, 2, 0x12, 0x10]);
        e.extend(((esds.len() + 8) as u32).to_be_bytes());
        e.extend(b"esds");
        e.extend(esds);
        assert_eq!(esds_bitrates(&e), Some((192_000, 160_000)));
        assert_eq!(channels(&e), 1);
        assert_eq!(esds_bitrates(&e[..36]), None);
    }

    #[test]
    fn movie_edits_rescale_segments_only() {
        let e = [Edit {
            segment_duration: 9_600,
            media_time: -1,
            rate: 1,
        }];
        assert_eq!(
            movie_edits(&e, 48_000),
            [Edit {
                segment_duration: 200,
                media_time: -1,
                rate: 1,
            }]
        );
    }
}
