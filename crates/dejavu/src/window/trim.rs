//! The trim selection behind the player's trim bar (plan stage 2 Task 19), and the
//! keyframe reader that feeds it.
//!
//! Times are 100 ns ticks in the clip's timeline. The new file starts at the keyframe
//! at or before the chosen in-point (`snapped_in`), because a trim never re-encodes;
//! the bar draws its left edge and the readout shows that snapped time, so what the UI
//! shows is what the file gets.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use dejavu_core::library as lib;
use dejavu_core::mp4::{self, Detail, Mp4Error};
use dejavu_core::trim_plan::{MIN_TRIM_100NS, estimate_bytes};
use dejavu_win::com::spawn_mta;

/// One second in 100 ns: the smallest gap between in and out, and a handle's key step.
pub const SEC: i64 = 10_000_000;

/// The selection on one clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimState {
    /// Presentation times of the video keyframes, ascending.
    pub keys: Vec<i64>,
    pub duration: i64,
    /// The in-point the user chose (the file starts at `snapped_in`).
    pub in_: i64,
    pub out: i64,
}

impl TrimState {
    /// The whole clip selected.
    pub fn new(keys: Vec<i64>, duration: i64) -> TrimState {
        let duration = duration.max(0);
        TrimState {
            keys,
            duration,
            in_: 0,
            out: duration,
        }
    }

    /// Where the new file starts: the keyframe at or before the in-point.
    pub fn snapped_in(&self) -> i64 {
        mp4::snap_before(&self.keys, self.in_)
    }

    /// Moves the in-point, kept at least 1 s before the out-point.
    pub fn set_in(&mut self, t: i64) {
        let top = (self.out - SEC).max(0);
        self.in_ = t.clamp(0, top);
    }

    /// Moves the out-point, kept at least 1 s after the in-point.
    pub fn set_out(&mut self, t: i64) {
        let low = (self.in_ + SEC).min(self.duration);
        self.out = t.clamp(low, self.duration);
    }

    /// The whole clip is selected: a trim would copy it unchanged.
    pub fn is_full(&self) -> bool {
        self.snapped_in() <= mp4::snap_before(&self.keys, 0) && self.out >= self.duration
    }

    /// A trim of this selection can be written.
    pub fn can_save(&self) -> bool {
        !self.keys.is_empty()
            && self.duration > 0
            && !self.is_full()
            && self.out - self.snapped_in() >= MIN_TRIM_100NS
    }

    /// The Save trim button: `Save trim · 1:04`, or `Save trim` when it can't save.
    pub fn label(&self) -> String {
        if self.can_save() {
            format!(
                "Save trim · {}",
                lib::fmt_duration(self.out - self.snapped_in())
            )
        } else {
            "Save trim".to_string()
        }
    }

    /// The readout's size: `about 37 MB`, or `under 1 MB`.
    pub fn size_text(&self, file_bytes: u64) -> String {
        let bytes = estimate_bytes(file_bytes, self.duration, self.snapped_in(), self.out);
        if bytes < 1024 * 1024 {
            "under 1 MB".to_string()
        } else {
            format!("about {}", lib::fmt_size(bytes))
        }
    }

    /// The snapped start lies more than one frame before the chosen in-point.
    pub fn starts_early(&self, frame_100ns: i64) -> bool {
        self.in_ - self.snapped_in() > frame_100ns.max(0)
    }
}

/// One frame of a `fps_milli` clip in 100 ns; 1/60 s when the rate is unknown.
pub fn frame_100ns(fps_milli: u32) -> i64 {
    if fps_milli == 0 {
        166_667
    } else {
        10_000_000_000 / i64::from(fps_milli)
    }
}

/// The clip's duration and keyframe times. A fragmented MP4 (a 1.4 engine segment
/// shape) has no index to read, so Media Foundation scans its samples instead.
pub type Keys = Result<(i64, Vec<i64>), String>;

/// Reads `path`'s keyframes: the MP4 index, or the sample scan for a fragmented file.
pub fn read_keys(path: &Path) -> Keys {
    match mp4::read_info_path(path, Detail::Keyframes) {
        Ok(info) => Ok((info.duration_100ns, info.keyframes_100ns)),
        Err(Mp4Error::Fragmented) => dejavu_win::mf::scan_keyframes(path),
        Err(e) => Err(e.to_string()),
    }
}

/// The `DejaVu keyframes` MTA worker. Only the latest request is served: stepping
/// through the list quickly reads only the clip that stays open.
pub struct KeyReader {
    tx: Sender<PathBuf>,
}

impl KeyReader {
    /// Starts the worker; `done` runs on it with each answer.
    pub fn start(done: impl Fn(PathBuf, Keys) + Send + 'static) -> KeyReader {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        spawn_mta("DejaVu keyframes", move || {
            while let Ok(mut path) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    path = newer;
                }
                let keys = dejavu_core::panic::contained("keyframe read", || read_keys(&path))
                    .unwrap_or_else(|| Err("the keyframe read failed".into()));
                done(path, keys);
            }
        });
        KeyReader { tx }
    }

    pub fn request(&self, path: &Path) {
        let _ = self.tx.send(path.to_path_buf());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(n: i64) -> Vec<i64> {
        (0..n).map(|i| i * SEC).collect()
    }

    fn at(in_ms: i64, out_ms: i64) -> TrimState {
        TrimState {
            keys: grid(200),
            duration: 167 * SEC,
            in_: in_ms * 10_000,
            out: out_ms * 10_000,
        }
    }

    #[test]
    fn in_snaps_to_the_previous_key() {
        assert_eq!(at(4_400, 20_000).snapped_in(), 4 * SEC);
    }

    #[test]
    fn under_a_second_from_the_snapped_start_cannot_save() {
        let t = at(4_400, 4_900);
        assert!(!t.can_save(), "0.9 s from the snapped start");
        assert_eq!(t.label(), "Save trim");
    }

    #[test]
    fn the_full_selection_cannot_save() {
        let t = TrimState::new(grid(200), 167 * SEC);
        assert!(t.is_full());
        assert!(!t.can_save());
        assert_eq!(t.label(), "Save trim");
        // An in-point before the second key still starts at the first: still full.
        let mut t = t;
        t.set_in(SEC / 2);
        assert!(t.is_full());
    }

    #[test]
    fn label_counts_from_the_snapped_start() {
        let t = at(37_200, 101_000);
        assert!(t.can_save());
        assert_eq!(t.label(), "Save trim · 1:04");
        assert!(t.starts_early(frame_100ns(120_000)));
        assert!(!at(37_000, 101_000).starts_early(frame_100ns(120_000)));
    }

    #[test]
    fn in_and_out_keep_a_second_apart() {
        let mut t = TrimState::new(grid(200), 167 * SEC);
        t.set_out(20 * SEC);
        t.set_in(19_800 * 10_000);
        assert_eq!(t.in_, 19 * SEC, "in stays 1 s before out");
        t.set_out(0);
        assert_eq!(t.out, 20 * SEC, "out stays 1 s after in");
        t.set_out(500 * SEC);
        assert_eq!(t.out, 167 * SEC, "out stops at the end");
        t.set_in(-5);
        assert_eq!(t.in_, 0);
    }

    #[test]
    fn a_clip_without_keys_never_saves() {
        let mut t = TrimState::new(Vec::new(), 30 * SEC);
        t.set_in(10 * SEC);
        assert!(!t.can_save());
    }

    #[test]
    fn size_and_frame() {
        let t = at(37_000, 101_000);
        // 96 MiB over 167 s, 64 s of it.
        assert_eq!(t.size_text(96 * 1024 * 1024), "about 36 MB");
        assert_eq!(t.size_text(1000), "under 1 MB");
        assert_eq!(frame_100ns(30_000), 333_333);
        assert_eq!(frame_100ns(0), 166_667);
    }
}
