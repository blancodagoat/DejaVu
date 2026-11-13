//! Segment and clip names, window selection, count pruning, app-name sanitising and
//! crash-recovery ownership. Port of `ReplayBuffer.cs` and `SourceApp.Sanitise`.

use chrono::{NaiveDateTime, Timelike};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const UNKNOWN: &str = "unknown";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPaths {
    pub video: PathBuf,
    pub audio: PathBuf,
    pub segment: PathBuf,
}

#[derive(Debug, Default)]
pub struct RecoveryPlan {
    pub joins: Vec<SegmentPaths>,
    /// Lowercased full paths (C# `StringComparer.OrdinalIgnoreCase`).
    pub owned: HashSet<String>,
}

const SEGMENT_PREFIX: &str = "seg_";
/// C# `yyyyMMdd_HHmmssfff`.
const TIME_FORMAT: &str = "%Y%m%d_%H%M%S%3f";

fn segment_path(dir: &Path, stamp: &str) -> PathBuf {
    dir.join(format!("{SEGMENT_PREFIX}{stamp}.mp4"))
}

/// The video, audio and muxed paths of a new segment, one shared stamp.
pub fn segment_paths(dir: &Path, now: NaiveDateTime) -> SegmentPaths {
    let stamp = now.format(TIME_FORMAT).to_string();
    SegmentPaths {
        video: dir.join(format!("vid_{stamp}.mp4")),
        audio: dir.join(format!("aud_{stamp}.mp4")),
        segment: segment_path(dir, &stamp),
    }
}

/// The halves a `seg_<ts>.mp4` was joined from: `vid_<ts>.mp4`, `aud_<ts>.mp4` and
/// `aud_<ts>.tracks`. A join keeps them when its `seg_` lacks a role it could still get
/// (or a crash cut off their deletion), so a pruned segment takes them along. Empty for
/// anything that is not a `seg_` file.
pub fn segment_halves(segment: &Path) -> Vec<PathBuf> {
    if parse_segment_start(segment).is_none() || is_part_file(segment) {
        return Vec::new();
    }
    let (Some(dir), Some(stamp)) = (
        segment.parent(),
        segment
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(SEGMENT_PREFIX)),
    ) else {
        return Vec::new();
    };
    let audio = dir.join(format!("aud_{stamp}.mp4"));
    let sidecar = tracks_sidecar(&audio);
    vec![dir.join(format!("vid_{stamp}.mp4")), audio, sidecar]
}

/// `seg_` + exactly `yyyyMMdd_HHmmssfff` in the stem; any extension.
pub fn parse_segment_start(path: &Path) -> Option<NaiveDateTime> {
    let stem = path.file_stem()?.to_str()?;
    let stamp = stem.strip_prefix(SEGMENT_PREFIX)?;
    // chrono's numeric fields accept fewer digits and signs; TryParseExact does not.
    let b = stamp.as_bytes();
    let exact = b.len() == 18
        && b.iter().enumerate().all(|(i, c)| {
            if i == 8 {
                *c == b'_'
            } else {
                c.is_ascii_digit()
            }
        });
    if !exact {
        return None;
    }
    NaiveDateTime::parse_from_str(stamp, TIME_FORMAT).ok()
}

/// The segments overlapping [anchor − window, anchor], oldest first. A segment starting
/// at S covers up to S + segment_seconds, so anything starting after
/// anchor − window − segment_seconds can still hold wanted frames.
///
/// The cutoff anchors on min(now, newest segment): after a clock jump the wall clock and
/// the segment stamps live in different time domains, and the LOOSER cutoff keeps the
/// fresh footage from both. Backward jump (DST fall-back): pre-jump segments are
/// "future" but survive the wall-clock cutoff, and the post-jump ones survive it
/// trivially. Forward jump (first NTP sync): the newest-segment cutoff keeps everything
/// real. Normal operation: the two anchors are near-identical and nothing changes.
pub fn select_segments(
    segs: &[(PathBuf, NaiveDateTime)],
    now: NaiveDateTime,
    window_secs: i64,
    segment_seconds: i64,
) -> Vec<PathBuf> {
    let cutoff = window_cutoff(segs.iter().map(|s| s.1), now, window_secs, segment_seconds);
    let mut kept: Vec<_> = segs.iter().filter(|s| s.1 > cutoff).collect();
    kept.sort_by_key(|s| s.1);
    kept.into_iter().map(|s| s.0.clone()).collect()
}

/// `select_segments`' cutoff: a segment starting after it is part of a save made now.
/// Anchored on the newest start before `now`, or on `now` without one.
pub fn window_cutoff(
    starts: impl Iterator<Item = NaiveDateTime>,
    now: NaiveDateTime,
    window_secs: i64,
    segment_seconds: i64,
) -> NaiveDateTime {
    let anchor = starts.max().filter(|n| *n < now).unwrap_or(now);
    anchor - chrono::Duration::seconds(window_secs + segment_seconds)
}

/// How many segments `Prune` keeps: the buffer plus two.
pub fn prune_keep(buffer_minutes: u32, segment_seconds: u32) -> usize {
    (buffer_minutes * 60 / segment_seconds) as usize + 2
}

/// The span `Prune` keeps whatever the count says: what `select_segments` can reach
/// back from the newest segment (the buffer plus one segment).
pub fn prune_span_secs(buffer_minutes: u32, segment_seconds: u32) -> i64 {
    buffer_minutes as i64 * 60 + segment_seconds as i64
}

/// Everything but the `keep` newest segments and the ones that start within
/// `span_secs` of the newest one, newest first.
///
/// The count alone assumes full-length segments. A segment that was rotated early (the
/// mix guard, Task 14) is shorter, and a run of them would otherwise shrink the buffer
/// to `keep` short segments. The span is measured from the newest stamp, never from
/// the wall clock, and only ever keeps more than the count: a clock jump still cannot
/// age the buffer out. With steady segments it keeps nothing the count does not.
pub fn prune_victims(
    segs: &[(PathBuf, NaiveDateTime)],
    keep: usize,
    span_secs: i64,
) -> Vec<PathBuf> {
    let mut sorted: Vec<_> = segs.iter().collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.1));
    let Some(newest) = sorted.first().map(|s| s.1) else {
        return Vec::new();
    };
    let cutoff = newest - chrono::Duration::seconds(span_secs);
    sorted
        .into_iter()
        .skip(keep)
        .filter(|s| s.1 <= cutoff)
        .map(|s| s.0.clone())
        .collect()
}

/// Timestamped clip path that never overwrites: DST fall-back replays the same
/// wall-clock second, and the old name collided and clobbered the earlier clip.
pub fn unique_clip_path(
    root: &Path,
    base: &str,
    now: NaiveDateTime,
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    tagged_clip_path(root, base, "", now, exists)
}

/// The tag an emergency save's name carries.
pub const EMERGENCY_TAG: &str = "emergency";

/// `<base>_<stamp>_emergency.mp4`, with the same collision rule as every clip
/// (`_emergency_2.mp4`, ...).
pub fn emergency_clip_path(
    root: &Path,
    base: &str,
    now: NaiveDateTime,
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    tagged_clip_path(root, base, &format!("_{EMERGENCY_TAG}"), now, exists)
}

/// The clips of a save that split into `runs` format runs, oldest first. One run keeps
/// [`unique_clip_path`]'s name; more are `<name>_1.mp4` .. `<name>_N.mp4`, where
/// `<name>` is the first collision-free single-clip name whose numbered names are all
/// free too, so no clip of an earlier save is ever written over.
pub fn unique_clip_paths(
    root: &Path,
    base: &str,
    now: NaiveDateTime,
    runs: usize,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    tagged_clip_paths(root, base, "", now, runs, exists)
}

/// [`unique_clip_paths`] for an emergency save: `<base>_<stamp>_emergency_1.mp4`, ...
pub fn emergency_clip_paths(
    root: &Path,
    base: &str,
    now: NaiveDateTime,
    runs: usize,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    tagged_clip_paths(root, base, &format!("_{EMERGENCY_TAG}"), now, runs, exists)
}

fn tagged_clip_path(
    root: &Path,
    base: &str,
    tag: &str,
    now: NaiveDateTime,
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    tagged_clip_paths(root, base, tag, now, 1, exists).remove(0)
}

fn tagged_clip_paths(
    root: &Path,
    base: &str,
    tag: &str,
    now: NaiveDateTime,
    runs: usize,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    if runs == 0 {
        return Vec::new();
    }
    let stamp = now.format("%Y-%m-%d_%H%M%S");
    let mut stem = format!("{base}_{stamp}{tag}");
    let mut n = 2;
    loop {
        let single = root.join(format!("{stem}.mp4"));
        let paths = if runs == 1 {
            vec![single.clone()]
        } else {
            (1..=runs)
                .map(|i| root.join(format!("{stem}_{i}.mp4")))
                .collect()
        };
        if !exists(&single) && !paths.iter().any(|p| exists(p)) {
            return paths;
        }
        stem = format!("{base}_{stamp}{tag}_{n}");
        n += 1;
    }
}

/// Where a trim of `original` goes: `<stem>_trim.mp4` next to it, then
/// `<stem>_trim_2.mp4`, and so on. A trim never overwrites anything, the original
/// least of all.
pub fn trim_clip_path(original: &Path, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let dir = original.parent().unwrap_or(Path::new(""));
    let stem = original
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut path = dir.join(format!("{stem}_trim.mp4"));
    let mut n = 2;
    while exists(&path) || path == original {
        path = dir.join(format!("{stem}_trim_{n}.mp4"));
        n += 1;
    }
    path
}

/// What the remuxer appends to a clip name while it writes; the file is renamed to the
/// clip only once the write finished.
pub const PART_SUFFIX: &str = ".part.mp4";

/// A clip still being written, or one a killed process left half-written:
/// `<clip>.mp4.part.mp4`. Never a clip, and safe to delete at startup.
pub fn is_part_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.to_ascii_lowercase().ends_with(".mp4.part.mp4")
}

/// A finished clip in the save folder: an `.mp4` that is not a part file.
pub fn is_clip(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.to_ascii_lowercase().ends_with(".mp4") && !is_part_file(path)
}

/// `<stem><tag>.mp4` next to `original`, then `<stem><tag>_2.mp4`, and so on; never
/// `original` itself.
fn numbered(original: &Path, tag: &str, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let dir = original.parent().unwrap_or(Path::new(""));
    let stem = original
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut path = dir.join(format!("{stem}{tag}.mp4"));
    let mut n = 2;
    while exists(&path) || path == original {
        path = dir.join(format!("{stem}{tag}_{n}.mp4"));
        n += 1;
    }
    path
}

/// Where a shrink of `clip` writes: `<stem>.shrink.mp4.part.mp4`, a part file the
/// start-up sweep deletes.
pub fn shrink_part_path(clip: &Path) -> PathBuf {
    let stem = clip
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    clip.with_file_name(format!("{stem}.shrink.mp4{PART_SUFFIX}"))
}

const BACKUP_SUFFIX: &str = ".dejavu-backup";
const BROKEN_SUFFIX: &str = ".dejavu-broken";

fn with_suffix(clip: &Path, suffix: &str) -> PathBuf {
    let mut s = clip.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn name_ends_with(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(suffix))
}

/// The original's name while a verified shrink replaces it: `<file name>.dejavu-backup`.
pub fn backup_path(clip: &Path) -> PathBuf {
    with_suffix(clip, BACKUP_SUFFIX)
}

/// A backup left by an interrupted replace. A broken file never matches.
pub fn is_backup(path: &Path) -> bool {
    name_ends_with(path, BACKUP_SUFFIX)
}

/// Where recovery sets aside a file it cannot trust:
/// `<file name>.broken-<stamp>.dejavu-broken`, never taken for a backup or a clip.
pub fn broken_path(clip: &Path, stamp: &str) -> PathBuf {
    with_suffix(clip, &format!(".broken-{stamp}{BROKEN_SUFFIX}"))
}

/// When a broken file was set aside: the local time in its `broken_path` name, written
/// `%Y%m%d_%H%M%S%3f` (or without the milliseconds). `None` for any other name.
pub fn broken_stamp(path: &Path) -> Option<NaiveDateTime> {
    let n = path.file_name()?.to_str()?.to_ascii_lowercase();
    let rest = n.strip_suffix(BROKEN_SUFFIX)?;
    let stamp = &rest[rest.rfind(".broken-")? + ".broken-".len()..];
    if !stamp.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
        return None;
    }
    let (date_time, ms) = match stamp.len() {
        15 => (stamp, 0),
        18 => (&stamp[..15], stamp[15..].parse::<u32>().ok()?),
        _ => return None,
    };
    let t = NaiveDateTime::parse_from_str(date_time, "%Y%m%d_%H%M%S").ok()?;
    t.with_nanosecond(ms * 1_000_000)
}

/// Where an original is kept beside its shrink: `<stem>.original.mp4`, then
/// `<stem>.original_2.mp4`. Its name has no clip stamp, so it is never shrunk.
pub fn original_path(clip: &Path, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    numbered(clip, ".original", exists)
}

/// The writer's temp media file, `<part>.mdat.tmp`.
pub fn is_mdat_tmp(path: &Path) -> bool {
    name_ends_with(path, ".mdat.tmp")
}

/// Lowercase, no path, no .exe, filename-safe.
pub fn sanitise(name: Option<&str>) -> String {
    let Some(value) = name.map(str::trim).filter(|v| !v.is_empty()) else {
        return UNKNOWN.into();
    };
    // A caller-supplied path may carry separators the invalid-char pass below would
    // otherwise turn into dashes.
    let value = value.rsplit(['\\', '/']).next().unwrap_or(value);
    let value = match value
        .len()
        .checked_sub(4)
        .and_then(|i| value.get(i..).map(|ext| (i, ext)))
    {
        Some((i, ext)) if ext.eq_ignore_ascii_case(".exe") => &value[..i],
        _ => value,
    };
    let mut out = String::with_capacity(value.len());
    for c in value.to_lowercase().chars() {
        let bad = matches!(
            c,
            ' ' | '.' | '\0'..='\x1f' | '"' | '<' | '>' | '|' | ':' | '*' | '?' | '\\' | '/'
        );
        let mapped = if bad { '-' } else { c };
        if mapped == '-' && out.ends_with('-') {
            continue;
        }
        out.push(mapped);
    }
    let result = out.trim_matches('-');
    if result.is_empty() {
        UNKNOWN.into()
    } else {
        result.into()
    }
}

/// The key `RecoveryPlan.owned` stores a path under (C# `StringComparer.OrdinalIgnoreCase`).
/// Every lookup into `owned` must go through this same fold.
pub fn owned_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// The joins and the owned set of `RecoverCrashedSession`. Only segments that existed
/// at entry or were just joined from entry-time halves are ours to stitch and delete:
/// never anything a live session wrote.
pub fn recovery_plan(snapshot: &[PathBuf], buffer_dir: &Path) -> RecoveryPlan {
    let mut plan = RecoveryPlan::default();
    for file in snapshot {
        let Some(name) = file.file_name().map(|n| n.to_string_lossy()) else {
            continue;
        };
        if name.starts_with(SEGMENT_PREFIX) {
            plan.owned.insert(owned_key(file));
            plan.owned.insert(owned_key(&tracks_sidecar(file)));
        } else if name.starts_with("vid_") {
            let stem = file
                .file_stem()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            let stamp = stem.get("vid_".len()..).unwrap_or_default();
            let join = SegmentPaths {
                video: file.clone(),
                audio: buffer_dir.join(format!("aud_{stamp}.mp4")),
                segment: segment_path(buffer_dir, stamp),
            };
            plan.owned.insert(owned_key(&join.segment));
            plan.owned.insert(owned_key(&tracks_sidecar(&join.audio)));
            plan.owned.insert(owned_key(&tracks_sidecar(&join.segment)));
            plan.joins.push(join);
        }
    }
    plan
}

/// The track sidecar of a buffer file: `aud_<ts>.tracks` next to `aud_<ts>.mp4`, and
/// `seg_<ts>.tracks` next to a `seg_` whose names could not be patched in, or whose
/// route moves its audio at the save (a process-loopback track 1, spike S2).
pub fn tracks_sidecar(media: &Path) -> PathBuf {
    media.with_extension(TRACKS_EXT)
}

const TRACKS_EXT: &str = "tracks";
/// What a sidecar is written as before its rename.
pub const TRACKS_PART_SUFFIX: &str = ".tracks.part";

/// The `<ts>` of a buffer file name `vid_`/`aud_`/`seg_` + `<ts>` + `.ext...`.
fn buffer_stamp(name: &str) -> Option<&str> {
    let rest = ["vid_", "aud_", SEGMENT_PREFIX]
        .iter()
        .find_map(|p| name.strip_prefix(p))?;
    rest.split('.').next().filter(|s| !s.is_empty())
}

/// The track files in a startup `snapshot` of the buffer that nothing will read again:
/// a sidecar (`aud_`/`seg_` + `<ts>.tracks`) whose `aud_<ts>.mp4` and `seg_<ts>.mp4` are
/// both gone, every `.tracks.part` (a write cut off before its rename) and every stale
/// `seg_` part file (`seg_<ts>.mp4.part.mp4`, a join cut off before its rename).
pub fn stale_track_files(snapshot: &[PathBuf]) -> Vec<PathBuf> {
    let names: HashSet<String> = snapshot
        .iter()
        .filter_map(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_lowercase())
        .collect();
    snapshot
        .iter()
        .filter(|p| {
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
                return false;
            };
            if name.ends_with(TRACKS_PART_SUFFIX) {
                return buffer_stamp(&name).is_some();
            }
            if name.starts_with(SEGMENT_PREFIX) && is_part_file(p) {
                return true;
            }
            let Some(stamp) = name.strip_suffix(".tracks").and_then(buffer_stamp) else {
                return false;
            };
            if name.starts_with("vid_") {
                return false;
            }
            !names.contains(&format!("aud_{stamp}.mp4"))
                && !names.contains(&format!("{SEGMENT_PREFIX}{stamp}.mp4"))
        })
        .cloned()
        .collect()
}

/// System.IO handles long paths; the Media Foundation URL APIs do not, and fail with a
/// bare HRESULT after the folder was created just fine.
pub fn path_too_long(output: &Path) -> bool {
    crate::text::utf16_len(&output.to_string_lossy()) >= 248
}

/// The remux needs roughly the buffer's size again, plus 64 MB of headroom.
pub fn enough_space(available: u64, need: u64) -> bool {
    available >= need.saturating_add(64 << 20)
}

/// The slowest disk `recording_headroom` assumes the remux runs at.
const REMUX_SLOW_BYTES_PER_SEC: u64 = 10 << 20;
/// The shortest remux `recording_headroom` assumes.
const REMUX_MIN_SECS: u64 = 30;

/// What the engine writes while a save stitches `need` bytes of buffer spanning
/// `buffered_secs`: since 2.0 recording goes on during the remux, and the segments the
/// save pinned cannot be pruned to make room. The rate is the buffer's own; the remux
/// time a generous guess (a disk copying at only 10 MB/s, and never under 30 s).
pub fn recording_headroom(need: u64, buffered_secs: u64) -> u64 {
    let rate = need / buffered_secs.max(1);
    let remux_secs = (need / REMUX_SLOW_BYTES_PER_SEC).max(REMUX_MIN_SECS);
    rate.saturating_mul(remux_secs)
}

/// `enough_space` for a save that keeps recording while it stitches.
pub fn enough_space_recording(available: u64, need: u64, buffered_secs: u64) -> bool {
    enough_space(
        available,
        need.saturating_add(recording_headroom(need, buffered_secs)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, NaiveDate};

    #[test]
    fn a_recording_save_keeps_room_for_what_the_engine_writes_meanwhile() {
        const MB: u64 = 1 << 20;
        // 600 MB over 120 s is 5 MB/s; a 60 s remux at 10 MB/s writes 300 MB meanwhile.
        assert_eq!(recording_headroom(600 * MB, 120), 300 * MB);
        // A small buffer still keeps 30 s of its rate.
        assert_eq!(recording_headroom(20 * MB, 10), 60 * MB);
        assert_eq!(recording_headroom(0, 0), 0);
        assert!(enough_space(600 * MB + 64 * MB, 600 * MB));
        assert!(!enough_space_recording(600 * MB + 64 * MB, 600 * MB, 120));
        assert!(enough_space_recording(964 * MB, 600 * MB, 120));
        assert!(!enough_space_recording(963 * MB, 600 * MB, 120));
        assert!(enough_space_recording(u64::MAX, u64::MAX, 0));
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }
    /// A clip under `C:\V`, joined the way the code joins it, so the tests pass with
    /// either separator.
    fn v(name: &str) -> PathBuf {
        p(r"C:\V").join(name)
    }
    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32, ms: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_milli_opt(h, mi, s, ms)
            .unwrap()
    }
    fn now() -> NaiveDateTime {
        dt(2026, 8, 11, 10, 0, 0, 0)
    }
    fn segs(list: &[(&str, Duration)]) -> Vec<(PathBuf, NaiveDateTime)> {
        list.iter().map(|(n, d)| (p(n), now() + *d)).collect()
    }
    fn joined(v: Vec<PathBuf>) -> String {
        v.iter()
            .map(|x| x.to_string_lossy())
            .collect::<Vec<_>>()
            .join(",")
    }
    fn pick(list: &[(&str, Duration)]) -> String {
        joined(select_segments(&segs(list), now(), 300, 60))
    }

    #[test]
    fn segment_paths_share_one_stamp() {
        let b = Path::new(r"C:\b");
        let s = segment_paths(b, dt(2026, 8, 11, 14, 30, 52, 123));
        assert_eq!(s.video, b.join("vid_20260811_143052123.mp4"));
        assert_eq!(s.audio, b.join("aud_20260811_143052123.mp4"));
        assert_eq!(s.segment, b.join("seg_20260811_143052123.mp4"));
        assert_eq!(
            parse_segment_start(&s.segment),
            Some(dt(2026, 8, 11, 14, 30, 52, 123))
        );
    }

    #[test]
    fn segment_halves_share_the_stamp() {
        let b = Path::new(r"C:");
        assert_eq!(
            segment_halves(&b.join("seg_20260811_143052123.mp4")),
            [
                b.join("vid_20260811_143052123.mp4"),
                b.join("aud_20260811_143052123.mp4"),
                b.join("aud_20260811_143052123.tracks"),
            ]
        );
        assert!(segment_halves(&b.join("seg_20260811_143052123.mp4.part.mp4")).is_empty());
        assert!(segment_halves(&b.join("vid_20260811_143052123.mp4")).is_empty());
        assert!(segment_halves(&b.join("seg_.mp4")).is_empty());
    }

    #[test]
    fn segment_name_parses() {
        assert_eq!(
            parse_segment_start(&p("seg_20260811_143052123.mp4")),
            Some(dt(2026, 8, 11, 14, 30, 52, 123))
        );
        for bad in [
            "other_20260811_143052123.mp4",
            "SEG_20260811_143052123.mp4",
            "vid_20260811_143052123.mp4",
            "seg_2026.mp4",
            "seg_20260811_143052123.mp4.part",
            "seg_2026811_1430521234.mp4",
            "seg_20261311_143052123.mp4",
            "seg_+0260811_143052123.mp4",
        ] {
            assert_eq!(parse_segment_start(&p(bad)), None, "{bad}");
        }
        assert!(parse_segment_start(&p("seg_20260811_143052123.tmp")).is_some());
    }

    #[test]
    fn selection_window() {
        let m = Duration::minutes;
        let base = [
            ("a", m(-8)),
            ("b", m(-6)),
            ("p", Duration::seconds(-330)),
            ("c", m(-4)),
            ("d", m(-2)),
            ("e", m(0)),
        ];
        assert_eq!(pick(&base), "p,c,d,e");
        assert_eq!(pick(&[base[4], base[3], base[5]]), "c,d,e");
        assert_eq!(pick(&[]), "");
        // newest == now: anchor is now (b sits exactly on the cutoff and is dropped)
        assert_eq!(
            pick(&[("b", m(-6)), ("x", Duration::seconds(-359)), ("e", m(0))]),
            "x,e"
        );
        // newest in the past anchors the cutoff on it
        assert_eq!(pick(&[("y", m(-11)), ("z", m(-5))]), "z");
        assert_eq!(pick(&[("y", Duration::seconds(-659)), ("z", m(-5))]), "y,z");
    }

    #[test]
    fn selection_clock_jumps() {
        let m = Duration::minutes;
        assert_eq!(
            pick(&[("stale", m(-70)), ("f1", m(58)), ("f2", m(59)), ("g", m(0))]),
            "g,f1,f2"
        );
        assert_eq!(pick(&[("h1", m(-125)), ("h2", m(-122))]), "h1,h2");
    }

    #[test]
    fn pruning() {
        assert_eq!(prune_keep(5, 60), 7);
        assert_eq!(prune_keep(25, 60), 27);
        assert_eq!(prune_keep(5, 4), 77);
        let list: Vec<_> = (0..9i64)
            .rev()
            .map(|i| (p(&format!("s{i}")), now() + Duration::minutes(i)))
            .collect();
        let span = prune_span_secs(5, 60);
        assert_eq!(span, 360);
        assert_eq!(joined(prune_victims(&list, 7, span)), "s1,s0");
        assert!(prune_victims(&list, 9, span).is_empty());
    }

    #[test]
    fn pruning_keeps_the_window_through_short_segments() {
        // A 2 minute buffer of 60 s segments keeps 4. Twelve minutes of history where
        // the last three minutes rotated every 5 s (early rotations): by count alone
        // the buffer would shrink to 20 s.
        let keep = prune_keep(2, 60);
        let span = prune_span_secs(2, 60);
        assert_eq!((keep, span), (4, 180));
        let mut list = Vec::new();
        for i in 0..9i64 {
            list.push((p(&format!("long{i}")), now() + Duration::seconds(i * 60)));
        }
        for i in 0..36i64 {
            list.push((
                p(&format!("short{i}")),
                now() + Duration::seconds(540 + i * 5),
            ));
        }
        let victims = prune_victims(&list, keep, span);
        let newest = now() + Duration::seconds(540 + 35 * 5);
        let kept: Vec<_> = list.iter().filter(|s| !victims.contains(&s.0)).collect();
        // Everything a save made now could stitch is still there...
        let wanted = select_segments(&list, newest + Duration::seconds(1), 120, 60);
        assert!(wanted.len() > keep);
        assert!(wanted.iter().all(|w| kept.iter().any(|k| &k.0 == w)));
        // ...and nothing older is.
        assert_eq!(kept.len(), wanted.len());
        let oldest = kept.iter().map(|s| s.1).min().unwrap();
        assert!((newest - oldest).num_seconds() >= 120);
        assert!(victims.contains(&p("long0")));
    }

    #[test]
    fn pruning_by_span_never_ages_out_after_a_clock_jump() {
        // The newest stamp jumped an hour ahead: the count still keeps the newest 4.
        let keep = prune_keep(2, 60);
        let span = prune_span_secs(2, 60);
        let mut list: Vec<_> = (0..6i64)
            .map(|i| (p(&format!("s{i}")), now() + Duration::minutes(i)))
            .collect();
        list.push((p("jumped"), now() + Duration::minutes(65)));
        assert_eq!(joined(prune_victims(&list, keep, span)), "s2,s1,s0");
        // With steady segments the span keeps no more than the count does.
        let steady: Vec<_> = (0..9i64)
            .map(|i| (p(&format!("s{i}")), now() + Duration::minutes(i)))
            .collect();
        assert_eq!(prune_victims(&steady, keep, span).len(), 9 - keep);
    }

    #[test]
    fn clip_path_never_overwrites() {
        let t = dt(2026, 11, 5, 12, 0, 0, 0);
        let root = p(r"C:\V");
        assert_eq!(
            unique_clip_path(&root, "game", t, &|_| false),
            v("game_2026-11-05_120000.mp4")
        );
        let taken = [
            v("game_2026-11-05_120000.mp4"),
            v("game_2026-11-05_120000_2.mp4"),
        ];
        assert_eq!(
            unique_clip_path(&root, "game", t, &|x| taken.iter().any(|y| y == x)),
            v("game_2026-11-05_120000_3.mp4")
        );
    }

    #[test]
    fn emergency_clip_names_carry_the_tag_and_never_overwrite() {
        let t = dt(2026, 11, 6, 23, 4, 5, 0);
        let root = p(r"C:\V");
        assert_eq!(
            emergency_clip_path(&root, "game", t, &|_| false),
            v("game_2026-11-06_230405_emergency.mp4")
        );
        // A normal clip of the same second does not collide with it.
        let normal = v("game_2026-11-06_230405.mp4");
        assert_eq!(
            emergency_clip_path(&root, "game", t, &|x| x == normal),
            v("game_2026-11-06_230405_emergency.mp4")
        );
        let taken = [
            v("game_2026-11-06_230405_emergency.mp4"),
            v("game_2026-11-06_230405_emergency_2.mp4"),
        ];
        assert_eq!(
            emergency_clip_path(&root, "game", t, &|x| taken.iter().any(|y| y == x)),
            v("game_2026-11-06_230405_emergency_3.mp4")
        );
        // The base is the sanitised app name, as for every clip.
        assert_eq!(
            emergency_clip_path(&root, &sanitise(Some("Overwatch 2.exe")), t, &|_| false),
            v("overwatch-2_2026-11-06_230405_emergency.mp4")
        );
    }

    #[test]
    fn run_clips_are_numbered_oldest_first() {
        let t = dt(2026, 11, 6, 12, 0, 0, 0);
        let root = p(r"C:\V");
        // One run keeps today's name.
        assert_eq!(
            unique_clip_paths(&root, "game", t, 1, &|_| false),
            vec![v("game_2026-11-06_120000.mp4")]
        );
        assert_eq!(
            unique_clip_paths(&root, "game", t, 3, &|_| false),
            vec![
                v("game_2026-11-06_120000_1.mp4"),
                v("game_2026-11-06_120000_2.mp4"),
                v("game_2026-11-06_120000_3.mp4"),
            ]
        );
        assert_eq!(
            emergency_clip_paths(&root, "game", t, 2, &|_| false),
            vec![
                v("game_2026-11-06_120000_emergency_1.mp4"),
                v("game_2026-11-06_120000_emergency_2.mp4"),
            ]
        );
        assert_eq!(
            unique_clip_paths(&root, "recovered", t, 2, &|_| false),
            vec![
                v("recovered_2026-11-06_120000_1.mp4"),
                v("recovered_2026-11-06_120000_2.mp4"),
            ]
        );
        assert!(unique_clip_paths(&root, "game", t, 0, &|_| false).is_empty());
    }

    #[test]
    fn run_clips_never_overwrite() {
        let t = dt(2026, 11, 6, 12, 0, 0, 0);
        let root = p(r"C:\V");
        // The second save of a second already holds `_2`: a two-run save must not
        // write over it, so the whole set moves to the next free base.
        let taken = [
            v("game_2026-11-06_120000.mp4"),
            v("game_2026-11-06_120000_2.mp4"),
        ];
        let exists = |x: &Path| taken.iter().any(|y| y == x);
        assert_eq!(
            unique_clip_paths(&root, "game", t, 2, &exists),
            vec![
                v("game_2026-11-06_120000_3_1.mp4"),
                v("game_2026-11-06_120000_3_2.mp4"),
            ]
        );
        // A free base whose numbered names are taken is skipped too.
        let taken = [v("game_2026-11-06_120000_1.mp4")];
        let exists = |x: &Path| taken.iter().any(|y| y == x);
        assert_eq!(
            unique_clip_paths(&root, "game", t, 2, &exists),
            vec![
                v("game_2026-11-06_120000_2_1.mp4"),
                v("game_2026-11-06_120000_2_2.mp4"),
            ]
        );
        // The single-run name is still today's rule.
        assert_eq!(
            unique_clip_paths(&root, "game", t, 1, &exists),
            vec![unique_clip_path(&root, "game", t, &exists)]
        );
    }

    #[test]
    fn trim_names_never_overwrite() {
        let orig = p(r"D:\c\elden_2026-11-05_224500.mp4");
        let first = p(r"D:\c\elden_2026-11-05_224500_trim.mp4");
        assert_eq!(trim_clip_path(&orig, &|_| false), first);
        assert_eq!(
            trim_clip_path(&orig, &|x| x == first),
            p(r"D:\c\elden_2026-11-05_224500_trim_2.mp4")
        );
        let taken = [first.clone(), p(r"D:\c\elden_2026-11-05_224500_trim_2.mp4")];
        let t3 = trim_clip_path(&orig, &|x| taken.iter().any(|y| y == x));
        assert_eq!(t3, p(r"D:\c\elden_2026-11-05_224500_trim_3.mp4"));
        for t in [&first, &t3] {
            assert!(is_clip(t), "{}", t.display());
        }
        // A trim of a trim, an upper-case extension and a non-ASCII name.
        assert_eq!(
            trim_clip_path(&first, &|_| false),
            p(r"D:\c\elden_2026-11-05_224500_trim_trim.mp4")
        );
        assert_eq!(
            trim_clip_path(&p(r"D:\c\G.MP4"), &|_| false),
            p(r"D:\c\G_trim.mp4")
        );
        assert_eq!(
            trim_clip_path(&p(r"D:\trim Ω é\é.mp4"), &|_| false),
            p(r"D:\trim Ω é\é_trim.mp4")
        );
    }

    #[test]
    fn part_files_are_never_clips() {
        for part in [
            "game_2026-11-06_230405_emergency.mp4.part.mp4",
            "game_2026-11-06_230405.mp4.part.mp4",
            "GAME_2026-11-06_230405.MP4.PART.MP4",
        ] {
            assert!(is_part_file(&p(part)), "{part}");
            assert!(!is_clip(&p(part)), "{part}");
        }
        for clip in [
            "game_2026-11-06_230405_emergency.mp4",
            "recovered_2026-11-06_230405.mp4",
            "G.MP4",
        ] {
            assert!(!is_part_file(&p(clip)), "{clip}");
            assert!(is_clip(&p(clip)), "{clip}");
        }
        // Only the remuxer's own part names: a user's "x.part.mp4" is left alone.
        assert!(!is_part_file(&p("holiday.part.mp4")));
        assert!(is_clip(&p("holiday.part.mp4")));
        assert!(!is_clip(&p("notes.txt")));
    }

    #[test]
    fn sanitising() {
        for (input, want) in [
            ("Overwatch 2.exe", "overwatch-2"),
            (r"C:\Games\RocketLeague.exe", "rocketleague"),
            ("  ", UNKNOWN),
            ("a--b", "a-b"),
            ("--x--", "x"),
            ("...", UNKNOWN),
            ("FOO.EXE", "foo"),
            ("a.exe.exe", "a-exe"),
            ("C:/x/y.exe", "y"),
            ("a\tb", "a-b"),
            ("a:b*c", "a-b-c"),
            ("a\"<>|?b", "a-b"),
            ("ÉLDEN Ring", "élden-ring"),
            ("é.exe", "é"),
            ("x\\", UNKNOWN),
        ] {
            assert_eq!(sanitise(Some(input)), want, "{input:?}");
        }
        assert_eq!(sanitise(None), UNKNOWN);
    }

    #[test]
    fn recovery_ownership() {
        let dir = p(r"C:\Buf");
        let snap = [
            dir.join("vid_20260811_143052123.mp4"),
            dir.join("aud_20260811_143052123.mp4"),
            dir.join("SEG_X.mp4"),
            dir.join("seg_20260811_140000000.mp4"),
            dir.join("junk.txt"),
        ];
        let plan = recovery_plan(&snap, &dir);
        assert_eq!(
            plan.joins,
            [SegmentPaths {
                video: dir.join("vid_20260811_143052123.mp4"),
                audio: dir.join("aud_20260811_143052123.mp4"),
                segment: dir.join("seg_20260811_143052123.mp4"),
            }]
        );
        let want: HashSet<String> = [
            "seg_20260811_140000000.mp4",
            "seg_20260811_140000000.tracks",
            "seg_20260811_143052123.mp4",
            "seg_20260811_143052123.tracks",
            "aud_20260811_143052123.tracks",
        ]
        .map(|f| owned_key(&dir.join(f)))
        .into_iter()
        .collect();
        assert_eq!(plan.owned, want);
    }

    #[test]
    fn sidecars_belong_to_their_segment() {
        let dir = p(r"C:\Buf");
        assert_eq!(
            tracks_sidecar(&dir.join("aud_20260811_143052123.mp4")),
            dir.join("aud_20260811_143052123.tracks")
        );
        let snap = [
            dir.join("vid_20260811_143052123.mp4"),
            dir.join("aud_20260811_143052123.mp4"),
            dir.join("aud_20260811_143052123.tracks"),
            dir.join("seg_20260811_140000000.mp4"),
            dir.join("seg_20260811_140000000.tracks"),
        ];
        let plan = recovery_plan(&snap, &dir);
        for f in [
            "aud_20260811_143052123.tracks",
            "seg_20260811_143052123.tracks",
            "seg_20260811_140000000.tracks",
        ] {
            assert!(plan.owned.contains(&owned_key(&dir.join(f))), "{f}");
        }
    }

    #[test]
    fn stale_track_files_are_found() {
        let dir = p(r"C:\Buf");
        let snap: Vec<PathBuf> = [
            "aud_20260811_143052123.mp4",
            "aud_20260811_143052123.tracks",
            "seg_20260811_140000000.mp4",
            "seg_20260811_140000000.tracks",
            "aud_20260811_150000000.tracks",
            "seg_20260811_150100000.tracks",
            "seg_20260811_150200000.tracks.part",
            "aud_20260811_150300000.tracks.part",
            "seg_20260811_150400000.mp4.part.mp4",
            "vid_20260811_150500000.mp4",
            "junk.tracks",
        ]
        .iter()
        .map(|n| dir.join(n))
        .collect();
        let mut got: Vec<String> = stale_track_files(&snap)
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                "aud_20260811_150000000.tracks",
                "aud_20260811_150300000.tracks.part",
                "seg_20260811_150100000.tracks",
                "seg_20260811_150200000.tracks.part",
                "seg_20260811_150400000.mp4.part.mp4",
            ]
        );
        // An `aud_` sidecar stays while its joined `seg_` exists (crash after the rename).
        let joined = [
            dir.join("seg_20260811_143052123.mp4"),
            dir.join("aud_20260811_143052123.tracks"),
        ];
        assert!(stale_track_files(&joined).is_empty());
    }

    #[test]
    fn save_prechecks() {
        assert!(path_too_long(&p(&"a".repeat(248))));
        assert!(!path_too_long(&p(&"a".repeat(247))));
        assert!(path_too_long(&p(&"Ω".repeat(248))));
        assert!(!path_too_long(&p(&"😀".repeat(123))));
        assert!(path_too_long(&p(&"😀".repeat(124))));
        assert!(!enough_space(100 << 20, 40 << 20));
        assert!(enough_space(104 << 20, 40 << 20));
        assert!(!enough_space(u64::MAX - 1, u64::MAX));
    }

    #[test]
    fn stage3_names() {
        use crate::library::parse_clip_name;
        let part = shrink_part_path(&p(r"D:\c\a_2026-11-05_224500.mp4"));
        assert_eq!(part, p(r"D:\c\a_2026-11-05_224500.shrink.mp4.part.mp4"));
        assert!(is_part_file(&part));
        assert!(!is_clip(&part));

        let b = backup_path(&p(r"D:\c\a.mp4"));
        assert_eq!(b, p(r"D:\c\a.mp4.dejavu-backup"));
        assert!(!is_clip(&b));
        assert!(is_backup(&b));
        assert!(is_backup(&p(r"D:\c\A.MP4.DEJAVU-BACKUP")));
        let broken = broken_path(&p(r"D:\c\a.mp4"), "20261106_101500");
        assert_eq!(
            broken,
            p(r"D:\c\a.mp4.broken-20261106_101500.dejavu-broken")
        );
        assert!(!is_backup(&broken));
        assert_eq!(
            broken_stamp(&broken),
            NaiveDateTime::parse_from_str("20261106_101500", "%Y%m%d_%H%M%S").ok()
        );
        let ms = broken_path(&p(r"D:\c\a.mp4"), "20261106_101500123");
        assert_eq!(
            broken_stamp(&ms).map(|t| t.and_utc().timestamp_subsec_millis()),
            Some(123)
        );
        assert_eq!(
            broken_stamp(&p(r"D:\c\A.MP4.BROKEN-20261106_101500123.DEJAVU-BROKEN")),
            broken_stamp(&ms)
        );
        assert_eq!(broken_stamp(&p(r"D:\c\a.mp4.dejavu-broken")), None);
        assert_eq!(broken_stamp(&p(r"D:\c\a.mp4.broken-x.dejavu-broken")), None);
        assert_eq!(broken_stamp(&p(r"D:\c\a.mp4")), None);
        assert!(!is_clip(&broken));
        assert!(!is_backup(&p(r"D:\c\a.mp4")));

        let orig = p(r"D:\c\a_2026-11-05_224500.mp4");
        let o1 = original_path(&orig, &|_| false);
        assert_eq!(o1, p(r"D:\c\a_2026-11-05_224500.original.mp4"));
        assert_eq!(
            original_path(&orig, &|x| x == o1),
            p(r"D:\c\a_2026-11-05_224500.original_2.mp4")
        );
        assert!(
            parse_clip_name("a_2026-11-05_224500.original.mp4")
                .stamp
                .is_none()
        );
        assert!(
            parse_clip_name("a_2026-11-05_224500.original_2.mp4")
                .stamp
                .is_none()
        );
        assert!(is_clip(&o1));

        assert!(is_mdat_tmp(&p(r"D:\c\x.part.mp4.mdat.tmp")));
        assert!(!is_mdat_tmp(&p(r"D:\c\x.part.mp4")));
        assert!(!is_clip(&p(r"D:\c\x.part.mp4.mdat.tmp")));
    }
}
