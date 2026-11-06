//! Verify before replace: a shrunk clip may replace its original only after this passes.
//!
//! In order, cheapest first: the size saving, the container (with the shrink marker),
//! a decode of the **whole** output frame by frame against the source's frame times,
//! every audio track (order, handler names, `tkhd` flags, `alternate_group`, a hash of
//! every sample's timing and bytes, and the start relative to the video), and last the
//! VMAF windows against frames decoded from the source.
//!
//! Every loop calls `ctl.checkpoint()` between frames, so a pause holds and a cancel
//! stops. Nothing here panics into the caller: an error or a panic is a failed verdict
//! with its reason. Runs on the caller's thread, which must be in the MTA.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use dejavu_core::mp4::{self, Detail, TrackTable};
use dejavu_core::size_policy::{VMAF_PORT_MARGIN, Window, passes, vmaf_windows, worthwhile};
use dejavu_core::vmaf::{self, Plane, Scorer};

use crate::frames::{Frame, FrameSource, FrameSpec};
use crate::transcode::{Control, movie_timescale};

const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// One AAC frame: an audio track may start this many samples off and still pass.
const AUDIO_FRAME_SAMPLES: i64 = 1024;
const TICKS: i64 = 10_000_000;

/// The outcome of `check_shrink`. `ok` only when every requirement held; otherwise
/// `reason` says which failed first. The numbers are filled as far as the checks got.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Verdict {
    pub ok: bool,
    pub reason: Option<String>,
    /// Frames decoded from the output.
    pub frames: u32,
    /// The output's duration from its container.
    pub duration_100ns: i64,
    pub audio_tracks: u32,
    /// The mean VMAF of each scored window, in window order.
    pub vmaf_windows: Vec<f64>,
    /// The mean of `vmaf_windows`, 0 when none were scored.
    pub vmaf_mean: f64,
    pub out_bytes: u64,
    pub src_bytes: u64,
}

/// How distorted frames are paired with reference frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    /// Frame `i` with frame `i`: a shrink keeps every frame.
    Index,
    /// Each distorted frame with the reference frame nearest its pts: an export may drop
    /// frames.
    NearestPts,
}

/// Checks that `out`, a shrink of `src`, may replace it. `progress(done, total)` counts
/// the frames of the full decode plus the scored frames, at most 4 times a second (and
/// once as scoring starts).
pub fn check_shrink(
    src: &Path,
    out: &Path,
    ctl: &Control,
    progress: &mut dyn FnMut(u32, u32),
) -> Verdict {
    let mut v = Verdict::default();
    let r = dejavu_core::panic::contained("verify", || run(src, out, ctl, progress, &mut v))
        .unwrap_or_else(|| Err("verify panicked".into()));
    match r {
        Ok(()) => {
            v.ok = true;
            v.reason = None;
        }
        Err(e) => {
            v.ok = false;
            v.reason = Some(e);
        }
    }
    v
}

/// The mean VMAF of each window of `distorted` against `reference`. Window frames
/// count the distorted source's frames; each window is scored with one frame of
/// context on either side for motion, so `first` must be at least 1 and the frame after
/// the window must exist. Both sources must emit frames of the same size.
pub fn score_windows(
    reference: &mut FrameSource,
    distorted: &mut FrameSource,
    windows: &[Window],
    align: Align,
    ctl: &Control,
) -> Result<Vec<f64>, String> {
    score_windows_with(reference, distorted, windows, align, ctl, &mut || {})
}

fn plane(f: &Frame) -> Plane<'_> {
    Plane {
        data: &f.y,
        width: f.width,
        height: f.height,
        stride: f.width,
    }
}

/// The reference frame nearest each distorted pts, decoding forward. Targets are
/// expected to rise; one that goes back restarts the reference from frame 0.
struct Nearest {
    cur: Option<Frame>,
    ahead: Option<Frame>,
    last_target: i64,
}

impl Nearest {
    fn new() -> Nearest {
        Nearest {
            cur: None,
            ahead: None,
            last_target: i64::MIN,
        }
    }

    fn at(&mut self, src: &mut FrameSource, t: i64, ctl: &Control) -> Result<&Frame, String> {
        if t < self.last_target {
            src.seek_frame(0)?;
            self.cur = None;
            self.ahead = None;
        }
        self.last_target = t;
        if self.cur.is_none() {
            self.cur = Some(src.next()?.ok_or("reference has no frames")?);
        }
        loop {
            ctl.checkpoint()?;
            let next = match self.ahead.take() {
                Some(f) => Some(f),
                None => src.next()?,
            };
            let Some(next) = next else { break };
            let cur = self
                .cur
                .as_ref()
                .map_or(i64::MAX, |c| (c.pts_100ns - t).abs());
            if (next.pts_100ns - t).abs() <= cur {
                self.cur = Some(next);
            } else {
                self.ahead = Some(next);
                break;
            }
        }
        self.cur
            .as_ref()
            .ok_or_else(|| "reference has no frames".into())
    }
}

pub(crate) fn score_windows_with(
    reference: &mut FrameSource,
    distorted: &mut FrameSource,
    windows: &[Window],
    align: Align,
    ctl: &Control,
    scored: &mut dyn FnMut(),
) -> Result<Vec<f64>, String> {
    let mut nearest = Nearest::new();
    let mut out = Vec::with_capacity(windows.len());
    for w in windows {
        if w.first == 0 || w.len == 0 {
            return Err(format!("bad VMAF window {w:?}"));
        }
        let start = w.first - 1;
        distorted.seek_frame(start)?;
        if align == Align::Index {
            reference.seek_frame(start)?;
        }
        let mut scorer: Option<Scorer> = None;
        let mut scores = Vec::with_capacity(w.len as usize);
        for k in 0..w.len + 2 {
            ctl.checkpoint()?;
            let at = start + k;
            let d = distorted
                .next()?
                .ok_or_else(|| format!("distorted ends before frame {at}"))?;
            let held;
            let r: &Frame = match align {
                Align::Index => {
                    held = reference
                        .next()?
                        .ok_or_else(|| format!("reference ends before frame {at}"))?;
                    &held
                }
                Align::NearestPts => nearest.at(reference, d.pts_100ns, ctl)?,
            };
            if (r.width, r.height) != (d.width, d.height) {
                return Err(format!(
                    "frame sizes differ: {}x{} reference, {}x{} distorted",
                    r.width, r.height, d.width, d.height
                ));
            }
            let s = scorer
                .get_or_insert_with(|| Scorer::new(d.width, d.height))
                .push(&plane(r), &plane(&d));
            // The first push has no score and the second scores the context frame.
            if k >= 2 {
                scores.push(s.ok_or("VMAF gave no score")?);
                scored();
            }
        }
        out.push(vmaf::mean(&scores));
    }
    Ok(out)
}

/// FNV-1a 64 over every sample's `(dts, duration, bytes)` of `t`, read from `f`.
fn sample_hash(f: &mut File, t: &TrackTable) -> Result<u64, String> {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let mut buf = Vec::new();
    for s in &t.samples {
        buf.resize(s.size as usize, 0);
        f.seek(SeekFrom::Start(s.offset))
            .and_then(|_| f.read_exact(&mut buf))
            .map_err(|e| format!("read audio: {e}"))?;
        eat(&s.dts.to_le_bytes());
        eat(&s.duration.to_le_bytes());
        eat(&buf);
    }
    Ok(h)
}

/// Where a track's first sample is presented on the movie timeline, in 100 ns: its
/// first dts, plus leading empty edits, minus the first media edit's `media_time`.
fn track_start_100ns(t: &TrackTable, movie_ts: u32) -> i64 {
    let ts = t.timescale.max(1) as i128;
    let mut empty: i128 = 0;
    let mut media_time: i128 = 0;
    for e in &t.edits {
        if e.media_time >= 0 {
            media_time = e.media_time as i128;
            break;
        }
        empty += e.segment_duration as i128;
    }
    let first = t.samples.first().map_or(0, |s| s.dts) as i128;
    let empty = empty * TICKS as i128 / movie_ts.max(1) as i128;
    (empty + (first - media_time) * TICKS as i128 / ts) as i64
}

fn audio_of(tracks: &[TrackTable]) -> Vec<&TrackTable> {
    tracks.iter().filter(|t| &t.handler == b"soun").collect()
}

fn open(p: &Path) -> Result<File, String> {
    let f = File::open(p).map_err(|e| format!("open {}: {e}", p.display()))?;
    crate::io_priority::hint(&f);
    Ok(f)
}

/// Requirement 4: every audio track, in order, unchanged and starting where it did
/// relative to the video.
fn check_audio(
    src: &Path,
    out: &Path,
    st: &[TrackTable],
    ot: &[TrackTable],
    video_start: (i64, i64),
) -> Result<(), String> {
    let (sa, oa) = (audio_of(st), audio_of(ot));
    if sa.len() != oa.len() {
        return Err(format!(
            "audio tracks: {} instead of {}",
            oa.len(),
            sa.len()
        ));
    }
    if sa.is_empty() {
        return Ok(());
    }
    let (mut sf, mut of) = (open(src)?, open(out)?);
    let sm = movie_timescale(&mut sf)?;
    let om = movie_timescale(&mut of)?;
    let sh = sa
        .iter()
        .map(|t| sample_hash(&mut sf, t))
        .collect::<Result<Vec<_>, _>>()?;
    let oh = oa
        .iter()
        .map(|t| sample_hash(&mut of, t))
        .collect::<Result<Vec<_>, _>>()?;
    for (n, (s, o)) in sa.iter().zip(&oa).enumerate() {
        let no = n + 1;
        if oh[n] != sh[n] {
            if let Some(m) = sh.iter().position(|&h| h == oh[n]) {
                return Err(format!(
                    "track order: audio track {no} is the source's track {}",
                    m + 1
                ));
            }
            if o.samples.len() != s.samples.len() {
                return Err(format!(
                    "audio timing: track {no} has {} samples instead of {}",
                    o.samples.len(),
                    s.samples.len()
                ));
            }
            return Err(format!(
                "audio timing: track {no} samples or their times differ"
            ));
        }
        if (o.name.as_str(), o.tkhd_flags, o.alternate_group)
            != (s.name.as_str(), s.tkhd_flags, s.alternate_group)
        {
            return Err(format!(
                "track order: audio track {no} is {:?} flags {} group {}, was {:?} flags {} group {}",
                o.name, o.tkhd_flags, o.alternate_group, s.name, s.tkhd_flags, s.alternate_group
            ));
        }
        let s_rel = track_start_100ns(s, sm) - video_start.0;
        let o_rel = track_start_100ns(o, om) - video_start.1;
        let tol = AUDIO_FRAME_SAMPLES * TICKS / s.timescale.max(1) as i64;
        if (o_rel - s_rel).abs() > tol {
            return Err(format!(
                "audio start offset: track {no} starts {:.1} ms off",
                (o_rel - s_rel) as f64 / 10_000.0
            ));
        }
    }
    Ok(())
}

fn run(
    src: &Path,
    out: &Path,
    ctl: &Control,
    progress: &mut dyn FnMut(u32, u32),
    v: &mut Verdict,
) -> Result<(), String> {
    // 1. Size.
    let len = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| m.len())
            .map_err(|e| format!("open {}: {e}", p.display()))
    };
    v.src_bytes = len(src)?;
    v.out_bytes = len(out)?;
    if !worthwhile(v.src_bytes, v.out_bytes) {
        let p = (1.0 - v.out_bytes as f64 / v.src_bytes.max(1) as f64) * 100.0;
        return Err(format!("saves only {p:.0}%"));
    }

    // 2. Container.
    let container = |e: mp4::Mp4Error| format!("container: {e}");
    let source = |e: mp4::Mp4Error| format!("source: {e}");
    let oi = mp4::read_info_path(out, Detail::Keyframes).map_err(container)?;
    let ot = mp4::read_tracks_path(out).map_err(container)?;
    let out_times = mp4::read_frame_times_path(out).map_err(container)?;
    if mp4::read_marker_path(out).is_none() {
        return Err("container: no shrink marker".into());
    }
    v.duration_100ns = oi.duration_100ns;
    v.audio_tracks = oi.audio_tracks;
    let si = mp4::read_info_path(src, Detail::Keyframes).map_err(source)?;
    let st = mp4::read_tracks_path(src).map_err(source)?;
    let src_times = mp4::read_frame_times_path(src).map_err(source)?;
    let src_frames = src_times.len() as u32;
    if src_frames == 0 {
        return Err("source: no frames".into());
    }
    let frame = (si.duration_100ns / src_frames as i64).max(1);

    let windows = vmaf_windows(src_frames, si.duration_100ns);
    let total = src_frames + windows.iter().map(|w| w.len).sum::<u32>();
    let mut done = 0u32;
    let mut last: Option<Instant> = None;
    let mut tick = |done: u32, force: bool| {
        if force || last.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            progress(done, total.max(done));
            last = Some(Instant::now());
        }
    };

    // 3. The whole output decodes, frame for frame at the source's times.
    let decode = |e: String| format!("decode: {e}");
    let mut dist = FrameSource::open(out, FrameSpec::default()).map_err(decode)?;
    let mut n = 0u32;
    loop {
        ctl.checkpoint()?;
        let Some(f) = dist.next().map_err(decode)? else {
            break;
        };
        if let Some(&t) = src_times.get(n as usize)
            && (f.pts_100ns - t).abs() * 2 > frame
        {
            return Err(format!(
                "frame {n} at {:.2} ms instead of {:.2} ms",
                f.pts_100ns as f64 / 10_000.0,
                t as f64 / 10_000.0
            ));
        }
        n += 1;
        v.frames = n;
        done += 1;
        tick(done, false);
    }
    if n != src_frames {
        return Err(format!("frame count {n} instead of {src_frames}"));
    }
    if (oi.duration_100ns - si.duration_100ns).abs() > frame {
        return Err(format!(
            "duration {:.1} ms instead of {:.1} ms",
            oi.duration_100ns as f64 / 10_000.0,
            si.duration_100ns as f64 / 10_000.0
        ));
    }

    // 4. Audio.
    let starts = (src_times[0], out_times.first().copied().unwrap_or(0));
    check_audio(src, out, &st, &ot, starts)?;

    // 5. Quality.
    tick(done, true);
    let mut reference = FrameSource::open(src, FrameSpec::default()).map_err(source_s)?;
    let scores = score_windows_with(
        &mut reference,
        &mut dist,
        &windows,
        Align::Index,
        ctl,
        &mut || {
            done += 1;
            tick(done, false);
        },
    )?;
    v.vmaf_mean = vmaf::mean(&scores);
    v.vmaf_windows = scores;
    if !passes(&v.vmaf_windows, VMAF_PORT_MARGIN) {
        let min = v.vmaf_windows.iter().copied().fold(f64::INFINITY, f64::min);
        return Err(if min.is_finite() {
            format!("quality {min:.2} below 95")
        } else {
            "quality: nothing to score".into()
        });
    }
    tick(done, true);
    Ok(())
}

fn source_s(e: String) -> String {
    format!("source: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_core::mp4::{Edit, SampleRef};

    fn track(timescale: u32, edits: Vec<Edit>) -> TrackTable {
        TrackTable {
            handler: *b"soun",
            timescale,
            edits,
            samples: vec![SampleRef {
                offset: 0,
                size: 1,
                dts: 0,
                duration: 1024,
                key: true,
            }],
            ..TrackTable::default()
        }
    }

    #[test]
    fn track_start_counts_empty_edits_and_media_time() {
        assert_eq!(track_start_100ns(&track(48_000, Vec::new()), 1000), 0);
        let late = vec![
            Edit {
                segment_duration: 100,
                media_time: -1,
                rate: 1,
            },
            Edit {
                segment_duration: 1000,
                media_time: 0,
                rate: 1,
            },
        ];
        assert_eq!(track_start_100ns(&track(48_000, late), 1000), 1_000_000);
        let primed = vec![Edit {
            segment_duration: 1000,
            media_time: 1024,
            rate: 1,
        }];
        assert_eq!(
            track_start_100ns(&track(48_000, primed), 1000),
            -1024 * 10_000_000 / 48_000
        );
        // An empty edit in a 90 kHz movie timescale.
        let wide = vec![Edit {
            segment_duration: 9000,
            media_time: -1,
            rate: 1,
        }];
        assert_eq!(track_start_100ns(&track(48_000, wide), 90_000), 1_000_000);
    }

    #[test]
    fn failed_size_check_is_a_verdict_not_a_panic() {
        let d = std::env::temp_dir().join(format!("dejavu-verify-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (src, out) = (d.join("src.mp4"), d.join("out.mp4"));
        std::fs::write(&src, vec![0u8; 1000]).unwrap();
        std::fs::write(&out, vec![0u8; 900]).unwrap();
        let v = check_shrink(&src, &out, &Control::default(), &mut |_, _| {});
        assert!(!v.ok);
        assert_eq!(v.reason.as_deref(), Some("saves only 10%"));
        assert_eq!((v.src_bytes, v.out_bytes), (1000, 900));
        std::fs::write(&out, vec![0u8; 100]).unwrap();
        let v = check_shrink(&src, &out, &Control::default(), &mut |_, _| {});
        assert!(!v.ok);
        assert!(v.reason.unwrap().starts_with("container:"));
        let v = check_shrink(
            &src,
            &d.join("missing.mp4"),
            &Control::default(),
            &mut |_, _| {},
        );
        assert!(!v.ok && v.reason.unwrap().starts_with("open "));
        let _ = std::fs::remove_dir_all(d);
    }
}
