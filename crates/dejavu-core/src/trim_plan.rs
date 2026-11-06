//! Planning for a pass-through trim: which compressed samples of a clip go into the new
//! file and at what time. The writer (`dejavu_win::remux::trim`) reads samples in
//! decode order and asks [`VideoCutter`] and [`AudioGate`] what to write.
//!
//! Times are 100 ns ticks in the source's timeline. Nothing here re-encodes: the output
//! starts at a keyframe and ends at the first frame at or past the out point that no
//! kept frame still needs.

use std::collections::VecDeque;

/// How many consecutive samples at or past the out point end the video. B-frames that
/// display before the out point arrive within this many samples of the frame they
/// reference.
pub const REORDER_WINDOW: usize = 16;

/// The shortest trim the UI and the writer accept: 1 s.
pub const MIN_TRIM_100NS: i64 = 10_000_000;

/// How much audio waits for the video start before the oldest is dropped: 4 s. Anything
/// older than that lies before any start the reader can reach.
pub const AUDIO_HOLD_100NS: i64 = 40_000_000;

/// Decides, sample by sample in decode order, which video samples a trim writes.
///
/// Before the start it drops everything until a key at or after `start_key` minus half a
/// frame: the UI's keys come from the MP4 index and the reader's times from Media
/// Foundation, and the two can disagree by a few ticks. After the start, samples before
/// `out` are written; samples at or past `out` are held, because a B-frame that still
/// displays before `out` may reference them, and dropped at [`finish`](Self::finish)
/// when nothing needs them.
#[derive(Debug, Clone)]
pub struct VideoCutter {
    start_key: i64,
    out: i64,
    tolerance: i64,
    start: Option<i64>,
    held: Vec<u64>,
    past_out: usize,
    done: bool,
}

impl VideoCutter {
    pub fn new(start_key_100ns: i64, out_100ns: i64, frame_100ns: i64) -> VideoCutter {
        VideoCutter {
            start_key: start_key_100ns,
            out: out_100ns,
            tolerance: frame_100ns.max(0) / 2,
            start: None,
            held: Vec::new(),
            past_out: 0,
            done: false,
        }
    }

    /// The ids of the samples to write now, in order.
    pub fn push(&mut self, id: u64, pts: i64, key: bool) -> Vec<u64> {
        if self.done {
            return Vec::new();
        }
        let start = match self.start {
            Some(s) => s,
            // The reader may land on an earlier key than asked for; everything up to the
            // wanted key is dropped.
            None if key && pts >= self.start_key.saturating_sub(self.tolerance) => {
                self.start = Some(pts);
                pts
            }
            None => return Vec::new(),
        };
        if pts >= self.out {
            if key {
                // Nothing after a key references a frame before it.
                self.done = true;
                return Vec::new();
            }
            self.held.push(id);
            self.past_out += 1;
            if self.past_out >= REORDER_WINDOW {
                self.done = true;
            }
            return Vec::new();
        }
        self.past_out = 0;
        if pts < start {
            // A leading frame of an open GOP: it references the GOP before the start,
            // which the trim does not hold, so it could never decode.
            return Vec::new();
        }
        let mut now = std::mem::take(&mut self.held);
        now.push(id);
        now
    }

    /// The ids still to write at the end of the input. Held samples past the out point
    /// that no kept frame needed are dropped here.
    pub fn finish(&mut self) -> Vec<u64> {
        self.held.clear();
        self.done = true;
        Vec::new()
    }

    /// True once no later sample can be written.
    pub fn done(&self) -> bool {
        self.done
    }

    /// The pts of the key the output starts at, once reached.
    pub fn start(&self) -> Option<i64> {
        self.start
    }

    /// The ids held past the out point, waiting to see whether a B-frame needs them.
    /// The writer keeps those samples alive and releases every other one.
    pub fn held(&self) -> &[u64] {
        &self.held
    }
}

/// Audio a trim keeps once the start is known: `start <= pts < out`.
pub fn keep_audio(pts: i64, start: i64, out: i64) -> bool {
    start <= pts && pts < out
}

/// Holds audio until the video start is known, then writes only what falls inside the
/// trim, retimed against the actual start. No audio is retimed against a guessed start,
/// so nothing piles up at t = 0.
#[derive(Debug, Clone)]
pub struct AudioGate {
    out: i64,
    queue: VecDeque<(u64, i64)>,
    done: bool,
}

impl AudioGate {
    pub fn new(out_100ns: i64) -> AudioGate {
        AudioGate {
            out: out_100ns,
            queue: VecDeque::new(),
            done: false,
        }
    }

    /// One audio sample in decode order. Returns `(id, new time)` for each sample to
    /// write now. Before `start` is known the sample waits (at most
    /// [`AUDIO_HOLD_100NS`] of audio; older ones are dropped).
    pub fn push(&mut self, id: u64, pts: i64, start: Option<i64>) -> Vec<(u64, i64)> {
        match start {
            None => {
                self.queue.push_back((id, pts));
                while let Some(&(_, oldest)) = self.queue.front() {
                    if pts.saturating_sub(oldest) > AUDIO_HOLD_100NS {
                        self.queue.pop_front();
                    } else {
                        break;
                    }
                }
                Vec::new()
            }
            Some(s) => {
                let mut now = self.release(s);
                if pts >= self.out {
                    self.done = true;
                } else if keep_audio(pts, s, self.out) {
                    now.push((id, pts - s));
                }
                now
            }
        }
    }

    /// The held samples that fall inside the trim, retimed against `start`. Called as
    /// soon as the video start is known.
    pub fn release(&mut self, start: i64) -> Vec<(u64, i64)> {
        let out = self.out;
        let mut now = Vec::new();
        for (id, pts) in self.queue.drain(..) {
            if pts >= out {
                self.done = true;
            } else if keep_audio(pts, start, out) {
                now.push((id, pts - start));
            }
        }
        now
    }

    /// The ids waiting for the start. The writer keeps those samples alive and releases
    /// every other one.
    pub fn held(&self) -> impl Iterator<Item = u64> + '_ {
        self.queue.iter().map(|q| q.0)
    }

    /// True once a sample at or past the out point has been seen after the start.
    pub fn done(&self) -> bool {
        self.done
    }
}

/// Roughly how big a trim of `start..out` comes out: the file's size in proportion,
/// never more than the file. A duration of zero or less gives the whole file.
pub fn estimate_bytes(file_bytes: u64, duration: i64, start: i64, out: i64) -> u64 {
    if duration <= 0 {
        return file_bytes;
    }
    let span = out.saturating_sub(start).clamp(0, duration) as u128;
    (file_bytes as u128 * span / duration as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pushes `(pts, key)` with ids 0.. and returns the pts of everything written.
    fn run(c: &mut VideoCutter, samples: &[(i64, bool)]) -> Vec<i64> {
        let mut out = Vec::new();
        for (id, &(pts, key)) in samples.iter().enumerate() {
            out.extend(
                c.push(id as u64, pts, key)
                    .into_iter()
                    .map(|i| samples[i as usize].0),
            );
        }
        out.extend(c.finish().into_iter().map(|i| samples[i as usize].0));
        out
    }

    #[test]
    fn writes_from_the_key_to_the_out_point() {
        // I P P P | I P P P | I, one tick per frame.
        let s: Vec<(i64, bool)> = (0..9).map(|i| (i, i % 4 == 0)).collect();
        let mut c = VideoCutter::new(4, 7, 1);
        let mut written = Vec::new();
        for (id, &(pts, key)) in s.iter().enumerate() {
            written.extend(c.push(id as u64, pts, key));
            if pts == 7 {
                // Held: a B-frame might still need it.
                assert!(!c.done());
            }
        }
        assert_eq!(written, vec![4, 5, 6]);
        // The key at 8 ends the video.
        assert!(c.done());
        assert_eq!(c.start(), Some(4));
        assert!(c.finish().is_empty());
    }

    #[test]
    fn done_after_a_reorder_window_past_the_out_point() {
        let mut c = VideoCutter::new(0, 3, 1);
        assert_eq!(c.push(0, 0, true), vec![0]);
        for i in 1..3 {
            assert_eq!(c.push(i, i as i64, false), vec![i]);
        }
        for i in 0..REORDER_WINDOW as u64 {
            assert!(!c.done());
            assert!(c.push(3 + i, 3 + i as i64, false).is_empty());
        }
        assert!(c.done());
        assert!(c.push(100, 1, false).is_empty(), "nothing after done");
    }

    #[test]
    fn reader_landing_early_skips_to_the_wanted_key() {
        let s = [
            (0, true),
            (1, false),
            (2, false),
            (3, false),
            (4, true),
            (5, false),
        ];
        let mut c = VideoCutter::new(4, 100, 1);
        assert_eq!(run(&mut c, &s), vec![4, 5]);
        assert_eq!(c.start(), Some(4));
    }

    #[test]
    fn b_pyramid_keeps_the_reference_past_the_out_point() {
        // Decode order I0 P4 B2 B1 B3 P8 B6 B5 B7.
        let s = [
            (0, true),
            (4, false),
            (2, false),
            (1, false),
            (3, false),
            (8, false),
            (6, false),
            (5, false),
            (7, false),
        ];
        let mut c = VideoCutter::new(0, 4, 1);
        // P4 is written for B3; P8 and later are held, then dropped at finish.
        assert_eq!(run(&mut c, &s), vec![0, 4, 2, 1, 3]);
    }

    #[test]
    fn missing_start_key_starts_at_the_next_key() {
        let s: Vec<(i64, bool)> = (0..15).map(|i| (i, i % 10 == 0)).collect();
        let mut c = VideoCutter::new(5, 100, 1);
        assert_eq!(run(&mut c, &s), (10..15).collect::<Vec<_>>());
        assert_eq!(c.start(), Some(10));
    }

    #[test]
    fn clock_skew_within_half_a_frame_still_starts_at_the_key() {
        let frame = 166_667;
        let mut c = VideoCutter::new(10_000_000, 20_000_000, frame);
        assert_eq!(c.push(1, 9_999_995, true), vec![1]);
        assert_eq!(c.start(), Some(9_999_995));
        assert!(c.push(2, 10_166_662, true).len() == 1);
        assert_eq!(c.start(), Some(9_999_995));
    }

    #[test]
    fn a_key_a_whole_frame_early_is_not_the_start() {
        let frame = 166_667;
        let mut c = VideoCutter::new(10_000_000, 20_000_000, frame);
        assert!(c.push(1, 9_833_333, true).is_empty());
        assert_eq!(c.start(), None);
        assert!(c.push(2, 10_000_000 - 166_667 + 1, false).is_empty());
        assert_eq!(c.push(3, 10_166_662, true), vec![3]);
        assert_eq!(c.start(), Some(10_166_662));
    }

    #[test]
    fn open_gop_leading_frames_are_dropped() {
        // Decode order I8 B6 B7 P12: the B-frames reference the GOP before the start.
        let s = [(8, true), (6, false), (7, false), (12, false)];
        let mut c = VideoCutter::new(8, 20, 1);
        assert_eq!(run(&mut c, &s), vec![8, 12]);
    }

    #[test]
    fn a_start_key_past_the_out_point_writes_nothing() {
        let mut c = VideoCutter::new(10, 12, 1);
        assert!(c.push(0, 15, true).is_empty());
        assert_eq!(c.start(), Some(15));
        assert!(c.done());
    }

    #[test]
    fn audio_waits_for_the_start() {
        // Audio pts 0..=12 arrive before the video key at 10; start 10, out 20.
        let mut v = VideoCutter::new(10, 20, 1);
        let mut a = AudioGate::new(20);
        let mut written = Vec::new();
        for pts in 0..=12 {
            assert!(
                a.push(pts as u64, pts, v.start()).is_empty(),
                "none before start"
            );
        }
        assert_eq!(a.held().count(), 13);
        assert_eq!(v.push(100, 10, true), vec![100]);
        let s = v.start().unwrap();
        written.extend(a.release(s));
        written.extend(a.push(13, 13, v.start()));
        let times: Vec<i64> = written.iter().map(|w| w.1).collect();
        assert_eq!(times, vec![0, 1, 2, 3]);
        assert_eq!(written[0].0, 10);
        assert_eq!(
            times.iter().filter(|t| **t == 0).count(),
            1,
            "nothing piles at 0"
        );
        assert!(!a.done());
        assert!(a.push(14, 20, v.start()).is_empty());
        assert!(a.done());
    }

    #[test]
    fn audio_queue_is_bounded() {
        let mut a = AudioGate::new(i64::MAX);
        for i in 0..100 {
            a.push(i, i as i64 * 1_000_000, None);
        }
        // 4 s of audio at 0.1 s per sample: 41 samples (both ends included).
        assert_eq!(a.held().count(), 41);
        assert_eq!(a.held().next(), Some(59));
    }

    #[test]
    fn audio_window() {
        assert!(keep_audio(5, 5, 9));
        assert!(!keep_audio(9, 5, 9));
        assert!(!keep_audio(4, 5, 9));
    }

    #[test]
    fn size_estimate() {
        assert_eq!(estimate_bytes(100_000_000, 100, 25, 75), 50_000_000);
        assert_eq!(estimate_bytes(100, 0, 0, 10), 100);
        assert_eq!(estimate_bytes(100, 10, 0, 50), 100);
        assert_eq!(estimate_bytes(u64::MAX, i64::MAX, 0, i64::MAX), u64::MAX);
    }
}
