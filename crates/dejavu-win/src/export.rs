//! The Discord export: one clip re-encoded to a copy that fits `EXPORT_TARGET_BYTES`,
//! with every audio track kept (re-encoded to AAC at export rates, in source order and
//! with the source's handler names).
//!
//! The source is only ever opened read-only. `run` writes the part file the parent
//! named (`<stem>_discord.mp4.part.mp4`); the parent renames it into place with `place`,
//! which never replaces a file. Any error deletes the part (and its temp `mdat`).
//! Runs on the caller's thread, which must be in the MTA.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dejavu_core::mp4::{self, Detail, Mp4Error, TrackTable};
use dejavu_core::mp4_write::{AudioTrack, MdatMode, Mp4Writer, VideoTrack, av1c_from_sequence_header};
use dejavu_core::naming::{PART_SUFFIX, discord_clip_path};
use dejavu_core::size_policy::{
    Budget, EXPORT_AUDIO_EXTRA_BPS, EXPORT_AUDIO_MIX_BPS, EXPORT_MAX_ATTEMPTS, EXPORT_TARGET_BYTES,
    Rung, SHRINK_KEYFRAME_SECONDS, export_budget, max_fit_seconds, next_kbps, pick_rung,
    vmaf_windows,
};
use dejavu_core::vmaf;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
use windows::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
use windows::core::HSTRING;

use crate::aac::{AAC_FRAME_SAMPLES, AacEncoder, PcmReader};
use crate::com::lock;
use crate::frames::{FrameSource, FrameSpec};
use crate::svt::{BT709_LIMITED, Packet, Rc, SvtEncoder, SvtParams};
use crate::transcode::{Control, mdat_tmp, to_video_ticks};
use crate::verify::{Align, score_windows_with};

/// What a too-big export ends with after `EXPORT_MAX_ATTEMPTS`.
pub const TOO_BIG: &str = "Couldn't get the clip under 10 MB. Trim it shorter and try again.";
/// The free space the export's volume needs before it starts.
pub const EXPORT_FREE_BYTES: u64 = EXPORT_TARGET_BYTES * 2 + (64 << 20);

const VIDEO_TIMESCALE: u32 = 90_000;
/// Audio is written once its dts is at most this far past the last written video dts.
const INTERLEAVE_SECS: f64 = 0.5;
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// `run`'s progress counts to this: encode up to `ENCODE_UNITS`, the VMAF label the rest.
pub const PROGRESS_UNITS: u32 = 1000;
const ENCODE_UNITS: u32 = 850;
const TICKS: i64 = 10_000_000;
/// How many taken names `place` steps past before it gives up.
const PLACE_TRIES: u32 = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct ExportResult {
    /// The file `run` wrote: the part, until the parent renames it.
    pub out: PathBuf,
    pub bytes: u64,
    pub rung: Rung,
    pub attempts: u32,
    /// The mean VMAF of the windows against the source; `None` when it could not be
    /// scored. It labels the file, it never blocks it.
    pub vmaf_mean: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportRefusal {
    /// Even the lowest rung can't fit; the clip must be trimmed to `max_secs`.
    TooLong { max_secs: u32 },
    Unreadable(String),
}

impl ExportRefusal {
    /// The user-facing text.
    pub fn text(&self) -> String {
        match self {
            ExportRefusal::TooLong { max_secs } => format!(
                "This clip is too long to fit in 10 MB. Trim it to {max_secs} seconds or less."
            ),
            ExportRefusal::Unreadable(e) => format!("Couldn't read the clip ({e})."),
        }
    }
}

type SizeHook = fn(attempt: u32, kbps: u32, bytes: u64) -> u64;
static SIZE_HOOK: Mutex<Option<SizeHook>> = Mutex::new(None);

/// Test hook: `f(attempt, kbps, bytes)` stands in for the size of each attempt's file in
/// the size check. Inert unless a test sets it; `None` clears it.
#[doc(hidden)]
pub fn set_size_hook(f: Option<SizeHook>) {
    *lock(&SIZE_HOOK) = f;
}

/// The rung and the byte budget for `src`, from its header alone.
pub fn plan(src: &Path) -> Result<(Rung, Budget), ExportRefusal> {
    let info = mp4::read_info_path(src, Detail::Summary).map_err(|e| {
        ExportRefusal::Unreadable(match e {
            Mp4Error::Fragmented => "fragmented source".into(),
            e => e.to_string(),
        })
    })?;
    if info.width == 0 || info.height == 0 || info.duration_100ns <= 0 {
        return Err(ExportRefusal::Unreadable("no video".into()));
    }
    let budget = export_budget(info.duration_100ns, info.audio_tracks, EXPORT_TARGET_BYTES);
    let fps = if info.fps_milli > 0 {
        info.fps_milli.div_ceil(1000).max(1)
    } else {
        60
    };
    match pick_rung((info.width, info.height, fps), budget.video_kbps) {
        Some(r) => Ok((r, budget)),
        None => Err(ExportRefusal::TooLong {
            max_secs: max_fit_seconds(info.audio_tracks),
        }),
    }
}

/// The part file for an export that will be named `out`: `<out name>.part.mp4`, which
/// the start-up sweep deletes.
pub fn part_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

/// The export's name next to `src` (`naming::discord_clip_path`) and its part file.
pub fn paths_for(src: &Path) -> (PathBuf, PathBuf) {
    let out = discord_clip_path(src, &|p| p.exists());
    let part = part_path(&out);
    (out, part)
}

/// Renames a finished `part` to the next free `_discord` name of `src` and returns it.
/// Never replaces a file: a name taken in the meantime moves on to the next.
pub fn place(src: &Path, part: &Path) -> Result<PathBuf, String> {
    let mut taken: Vec<PathBuf> = Vec::new();
    for _ in 0..PLACE_TRIES {
        let out = discord_clip_path(src, &|p| p.exists() || taken.iter().any(|t| t == p));
        // SAFETY: plain file call; no MOVEFILE_REPLACE_EXISTING, so it never replaces.
        let r = unsafe {
            MoveFileExW(
                &HSTRING::from(part.as_os_str()),
                &HSTRING::from(out.as_os_str()),
                MOVEFILE_WRITE_THROUGH,
            )
        };
        match r {
            Ok(()) => return Ok(out),
            Err(e)
                if e.code() == ERROR_ALREADY_EXISTS.to_hresult()
                    || e.code() == ERROR_FILE_EXISTS.to_hresult() =>
            {
                taken.push(out);
            }
            Err(e) => return Err(format!("rename the export: {}", e.message().trim())),
        }
    }
    Err("rename the export: every name is taken".into())
}

/// Exports `src` into `part` with `threads` encoder threads; see the module notes.
/// `progress(done, PROGRESS_UNITS)` runs at most 4 times a second and never goes back.
/// Only cancel stops it (`Err("cancelled")`): an export is never paused.
pub fn run(
    src: &Path,
    part: &Path,
    threads: u32,
    ctl: &Control,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<ExportResult, String> {
    let r = run_inner(src, part, threads, ctl, progress);
    if r.is_err() {
        remove_part(part);
    }
    r
}

fn remove_part(part: &Path) {
    let _ = std::fs::remove_file(part);
    let _ = std::fs::remove_file(mdat_tmp(part));
}

/// Progress that never goes back and is sent at most every 250 ms.
struct Meter<'a> {
    f: &'a mut dyn FnMut(u32, u32),
    shown: u32,
    last: Option<Instant>,
}

impl Meter<'_> {
    fn set(&mut self, units: u32, force: bool) {
        let units = units.min(PROGRESS_UNITS - 1).max(self.shown);
        if force || self.last.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            (self.f)(units, PROGRESS_UNITS);
            self.last = Some(Instant::now());
        }
        self.shown = units;
    }
}

fn run_inner(
    src: &Path,
    part: &Path,
    threads: u32,
    ctl: &Control,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<ExportResult, String> {
    let (rung, budget) = plan(src).map_err(|e| e.text())?;
    let info = mp4::read_info_path(src, Detail::Summary).map_err(|e| e.to_string())?;
    let tracks = mp4::read_tracks_path(src).map_err(|e| e.to_string())?;
    let audio_tables: Vec<&TrackTable> = tracks.iter().filter(|t| &t.handler == b"soun").collect();
    let mut meter = Meter {
        f: progress,
        shown: 0,
        last: None,
    };
    meter.set(0, true);
    // Encoded once: small at these rates, and every attempt reuses it.
    let audio = encode_audio(src, &audio_tables, ctl)?;
    let secs = info.duration_100ns as f64 / TICKS as f64;
    let expected = ((secs * rung.fps as f64).ceil() as u32)
        .min(info.frames.max(1))
        .max(1);

    let mut kbps = budget.video_kbps;
    for attempt in 1..=EXPORT_MAX_ATTEMPTS {
        let base = meter.shown;
        let frames = encode_video(src, part, &rung, kbps, threads, &audio, ctl, &mut |fed| {
            let span = ENCODE_UNITS.saturating_sub(base) as u64;
            let u = base as u64 + span * fed.min(expected) as u64 / expected as u64;
            meter.set(u as u32, false);
        })?;
        let bytes = std::fs::metadata(part)
            .map_err(|e| format!("read the export: {e}"))?
            .len();
        let hook = *lock(&SIZE_HOOK);
        let measured = hook.map_or(bytes, |f| f(attempt, kbps, bytes));
        if measured > EXPORT_TARGET_BYTES {
            remove_part(part);
            kbps = next_kbps(kbps, measured, EXPORT_TARGET_BYTES);
            continue;
        }
        meter.set(ENCODE_UNITS, true);
        let vmaf_mean = score(src, part, frames, ctl, &mut |done, total| {
            let u = ENCODE_UNITS + (PROGRESS_UNITS - ENCODE_UNITS) * done / total.max(1);
            meter.set(u, false);
        })?;
        meter.set(PROGRESS_UNITS - 1, true);
        return Ok(ExportResult {
            out: part.to_path_buf(),
            bytes,
            rung,
            attempts: attempt,
            vmaf_mean,
        });
    }
    Err(TOO_BIG.into())
}

/// One source audio track as AAC frames, ready to write.
struct EncodedAudio {
    track: AudioTrack,
    /// `(frame, dts)`, dts in the track timescale (the sample rate).
    frames: Vec<(Vec<u8>, i64)>,
}

fn encode_audio(
    src: &Path,
    tables: &[&TrackTable],
    ctl: &Control,
) -> Result<Vec<EncodedAudio>, String> {
    let mut out = Vec::with_capacity(tables.len());
    for (n, t) in tables.iter().enumerate() {
        let bps = if n == 0 {
            EXPORT_AUDIO_MIX_BPS
        } else {
            EXPORT_AUDIO_EXTRA_BPS
        };
        let mut reader = PcmReader::open(src, n as u32)?;
        let (rate, channels) = (reader.rate, reader.channels);
        let mut enc = AacEncoder::new(rate, channels, bps)?;
        let mut first: Option<i64> = None;
        let mut frames: Vec<Vec<u8>> = Vec::new();
        while let Some((pcm, time)) = reader.next()? {
            ctl.checkpoint()?;
            first.get_or_insert(time);
            frames.extend(enc.encode(&pcm, time)?.into_iter().map(|(b, _)| b));
        }
        frames.extend(enc.finish()?.into_iter().map(|(b, _)| b));
        let start = first.unwrap_or(0).max(0) as i128 * rate as i128 / TICKS as i128;
        let step = AAC_FRAME_SAMPLES as i64;
        out.push(EncodedAudio {
            track: AudioTrack {
                timescale: rate,
                channels: channels as u16,
                asc: enc.asc(),
                avg_bitrate: bps * 8,
                max_bitrate: bps * 8,
                handler: t.name.clone(),
                // The decoded times are presentation times; the writer keeps a late start.
                edits: Vec::new(),
                tkhd: Some((t.tkhd_flags, t.alternate_group)),
            },
            frames: frames
                .into_iter()
                .enumerate()
                .map(|(k, b)| (b, start as i64 + k as i64 * step))
                .collect(),
        });
    }
    Ok(out)
}

/// The writer side of one attempt: video packets as they come, audio interleaved.
struct Mux<'a> {
    writer: Mp4Writer,
    video: u32,
    audio: Vec<(u32, &'a EncodedAudio, usize)>,
    held: Option<(i64, Packet)>,
    frames: u32,
    last_frame_ticks: u32,
}

impl Mux<'_> {
    fn audio_until(&mut self, limit: f64) -> Result<(), String> {
        loop {
            let pick = self
                .audio
                .iter()
                .enumerate()
                .filter_map(|(i, (_, a, next))| {
                    a.frames
                        .get(*next)
                        .map(|f| (i, f.1 as f64 / a.track.timescale.max(1) as f64))
                })
                .filter(|&(_, t)| t <= limit)
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((i, _)) = pick else { return Ok(()) };
            let (id, a, next) = &mut self.audio[i];
            let (data, dts) = &a.frames[*next];
            *next += 1;
            self.writer
                .write(*id, *dts, AAC_FRAME_SAMPLES, true, data)
                .map_err(|e| format!("write audio: {e}"))?;
        }
    }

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
        self.audio_until(ticks as f64 / VIDEO_TIMESCALE as f64 + INTERLEAVE_SECS)
    }

    fn flush(&mut self) -> Result<(), String> {
        if let Some((ticks, held)) = self.held.take() {
            let d = self.last_frame_ticks.max(1);
            self.write_video(ticks, d, &held)?;
        }
        self.audio_until(f64::INFINITY)
    }
}

/// One attempt at `kbps`; returns the frames written. `fed(n)` after every frame.
#[allow(clippy::too_many_arguments, reason = "one attempt's whole setup")]
fn encode_video(
    src: &Path,
    part: &Path,
    rung: &Rung,
    kbps: u32,
    threads: u32,
    audio: &[EncodedAudio],
    ctl: &Control,
    fed_cb: &mut dyn FnMut(u32),
) -> Result<u32, String> {
    let mut frames = FrameSource::open(
        src,
        FrameSpec {
            scale_to: Some((rung.width, rung.height)),
            max_fps: Some(rung.fps),
        },
    )?;
    let (width, height) = frames.size();
    let fps = rung.fps.max(1);
    let mut enc = SvtEncoder::new(&SvtParams {
        width,
        height,
        fps_num: fps,
        fps_den: 1,
        preset: rung.preset,
        rc: Rc::Vbr { kbps: kbps.max(1) },
        keyint_frames: SHRINK_KEYFRAME_SECONDS * fps,
        threads,
        colour: BT709_LIMITED,
    })?;
    let av1c = av1c_from_sequence_header(enc.sequence_header())
        .ok_or("SVT-AV1 stream header has no sequence header")?;
    let mut writer =
        Mp4Writer::create(part, MdatMode::Temp).map_err(|e| format!("create part: {e}"))?;
    let video = writer.add_video(VideoTrack {
        width,
        height,
        timescale: VIDEO_TIMESCALE,
        av1c,
        colour: Some(BT709_LIMITED),
        edits: Vec::new(),
    });
    let audio = audio
        .iter()
        .map(|a| (writer.add_audio(a.track.clone()), a, 0usize))
        .collect();
    let mut mux = Mux {
        writer,
        video,
        audio,
        held: None,
        frames: 0,
        last_frame_ticks: VIDEO_TIMESCALE / fps,
    };
    let mut fed = 0u32;
    while let Some(f) = frames.next()? {
        ctl.checkpoint()?;
        for p in enc.send(&f)? {
            mux.packet(p)?;
        }
        fed += 1;
        fed_cb(fed);
    }
    drop(frames);
    ctl.checkpoint()?;
    for p in enc.finish()? {
        mux.packet(p)?;
    }
    mux.flush()?;
    if mux.frames != fed {
        return Err(format!("{fed} frames in, {} packets out", mux.frames));
    }
    let written = mux.frames;
    mux.writer.finish().map_err(|e| format!("finish: {e}"))?;
    Ok(written)
}

/// The quality label: VMAF over `vmaf_windows` of the export, each export frame upscaled
/// to the source size and paired with the source frame nearest its pts. `None` when it
/// can't be scored; only a cancel is an error.
fn score(
    src: &Path,
    part: &Path,
    frames: u32,
    ctl: &Control,
    tick: &mut dyn FnMut(u32, u32),
) -> Result<Option<f64>, String> {
    let r = (|| -> Result<Option<f64>, String> {
        let duration = mp4::read_info_path(part, Detail::Summary)
            .map_err(|e| e.to_string())?
            .duration_100ns;
        let windows = vmaf_windows(frames, duration);
        if windows.is_empty() {
            return Ok(None);
        }
        let total: u32 = windows.iter().map(|w| w.len).sum();
        let mut reference = FrameSource::open(src, FrameSpec::default())?;
        let (w, h) = reference.size();
        if w % 2 != 0 || h % 2 != 0 {
            return Ok(None);
        }
        let mut distorted = FrameSource::open(
            part,
            FrameSpec {
                scale_to: Some((w, h)),
                max_fps: None,
            },
        )?;
        let mut done = 0u32;
        let means = score_windows_with(
            &mut reference,
            &mut distorted,
            &windows,
            Align::NearestPts,
            ctl,
            &mut || {
                done += 1;
                tick(done, total);
            },
        )?;
        Ok((!means.is_empty()).then(|| vmaf::mean(&means)))
    })();
    match r {
        Err(e) if e == "cancelled" => Err(e),
        Err(_) => Ok(None),
        ok => ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_path_is_swept() {
        let p = part_path(Path::new(r"D:\c\elden_2026-11-05_224500_discord.mp4"));
        assert_eq!(
            p,
            PathBuf::from(r"D:\c\elden_2026-11-05_224500_discord.mp4.part.mp4")
        );
        assert!(dejavu_core::naming::is_part_file(&p));
    }

    #[test]
    fn refusal_text_names_the_limit() {
        let t = ExportRefusal::TooLong { max_secs: 236 }.text();
        assert!(t.contains("236 seconds"), "{t}");
        assert!(!t.contains('\u{2014}'));
    }

    #[test]
    fn place_never_replaces() {
        let d = std::env::temp_dir().join(format!("dejavu-export-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("game_2026-11-06_110000.mp4");
        std::fs::write(&src, b"src").unwrap();
        let first = d.join("game_2026-11-06_110000_discord.mp4");
        std::fs::write(&first, b"first").unwrap();
        let part = d.join("x.part.mp4");
        std::fs::write(&part, b"new").unwrap();
        let out = place(&src, &part).unwrap();
        assert_eq!(out, d.join("game_2026-11-06_110000_discord_2.mp4"));
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn plan_refuses_an_unreadable_file() {
        let d = std::env::temp_dir().join(format!("dejavu-export-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("junk.mp4");
        std::fs::write(&p, b"not an mp4").unwrap();
        assert!(matches!(plan(&p), Err(ExportRefusal::Unreadable(_))));
        let _ = std::fs::remove_dir_all(&d);
    }
}
