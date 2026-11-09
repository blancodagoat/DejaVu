//! Capture failure / source-fallback state machine (port of `ReplayBuffer.cs`
//! `OnEngineError`, the give-up path, `OnSegmentFinalized` and `StartCore`), and the
//! buffered length the window's title bar shows.

use chrono::NaiveDateTime;

use crate::naming::window_cutoff;

/// Seconds of footage a save made now would hold: from the oldest segment the save
/// would stitch (`select_segments`' cutoff) to `now`, capped at the window. 0 with no
/// segments, and never negative when the stamps are ahead of a clock that jumped back.
pub fn buffered_secs(
    starts: &[NaiveDateTime],
    now: NaiveDateTime,
    window_secs: u32,
    segment_seconds: u32,
) -> u32 {
    let cutoff = window_cutoff(
        starts.iter().copied(),
        now,
        window_secs as i64,
        segment_seconds as i64,
    );
    let Some(oldest) = starts.iter().copied().filter(|s| *s > cutoff).min() else {
        return 0;
    };
    let secs = (now - oldest).num_seconds().clamp(0, window_secs as i64);
    secs as u32
}

/// The window the title bar's fill counts up to: the whole buffer
/// (`buffer_minutes * 60`), or, under the test hooks' `DEJAVU_TEST_BUFFER_FILL_S`, a
/// shorter one (at least 1 s, at most the buffer) so a test of the full buffer's idle
/// title bar does not sit through a real minute. Saves and pruning never read it.
pub fn status_window_secs(buffer_minutes: u32, test_fill_s: Option<u32>) -> u32 {
    let real = buffer_minutes * 60;
    test_fill_s.map_or(real, |s| s.clamp(1, real.max(1)))
}

/// `DEJAVU_TEST_BUFFER_FILL_S`'s value: whole seconds, at least 1.
pub fn parse_test_fill(v: &str) -> Option<u32> {
    v.trim().parse::<u32>().ok().filter(|s| *s >= 1)
}

/// Counters guarded by the buffer's gate in 1.4.
#[derive(Debug, Default)]
pub struct FailureState {
    pub consecutive_failures: u32,
    pub give_up_streak: u32,
    pub zero_frame_streak: u32,
    /// Sticky for the process lifetime (1.4 parity).
    pub source_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorAction {
    /// Raise `Failed` with the engine message (once, on the switch to fallback).
    pub report: bool,
    /// Third consecutive failure: stop and retry later.
    pub give_up: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyAction {
    /// Raise "Capture produced no frames; ..." (once, on the switch to fallback).
    pub report_fallback: bool,
    /// Second empty segment in a streak: rebuild the capture engine.
    pub rebuild: bool,
}

impl FailureState {
    /// `StartCore`: a fresh start forgets consecutive failures only.
    pub fn on_start(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn on_engine_error(&mut self) -> ErrorAction {
        self.consecutive_failures += 1;
        let give_up = self.consecutive_failures >= 3;
        let report = !self.source_fallback && !give_up;
        if report {
            self.source_fallback = true;
        }
        ErrorAction { report, give_up }
    }

    /// Returns true for the first give-up of a streak.
    pub fn on_give_up(&mut self) -> bool {
        self.give_up_streak += 1;
        self.consecutive_failures = 0;
        self.give_up_streak == 1
    }

    /// A segment with frames: every streak ends; fallback stays.
    pub fn on_good_segment(&mut self) {
        self.consecutive_failures = 0;
        self.give_up_streak = 0;
        self.zero_frame_streak = 0;
    }

    pub fn on_empty_segment(&mut self) -> EmptyAction {
        let report_fallback = !self.source_fallback;
        self.source_fallback = true;
        self.zero_frame_streak += 1;
        EmptyAction {
            report_fallback,
            rebuild: self.zero_frame_streak == 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, NaiveDate};

    fn t0() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 6)
            .unwrap()
            .and_hms_opt(20, 0, 0)
            .unwrap()
    }

    #[test]
    fn status_window_is_the_buffer_unless_a_test_asks() {
        assert_eq!(status_window_secs(1, None), 60);
        assert_eq!(status_window_secs(15, None), 900);
        assert_eq!(status_window_secs(1, Some(10)), 10);
        // Never past the real buffer, never zero.
        assert_eq!(status_window_secs(1, Some(600)), 60);
        assert_eq!(status_window_secs(1, Some(0)), 1);
    }

    #[test]
    fn test_fill_parses_whole_seconds_of_at_least_one() {
        assert_eq!(parse_test_fill("10"), Some(10));
        assert_eq!(parse_test_fill(" 3 "), Some(3));
        for bad in ["", "0", "-1", "1.5", "ten", "10s"] {
            assert_eq!(parse_test_fill(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn buffered_with_no_segments_is_zero() {
        assert_eq!(buffered_secs(&[], t0(), 900, 30), 0);
    }

    #[test]
    fn buffered_counts_from_the_oldest_segment() {
        let now = t0();
        assert_eq!(
            buffered_secs(&[now - Duration::seconds(30)], now, 900, 30),
            30
        );
    }

    #[test]
    fn buffered_is_capped_at_the_window() {
        let now = t0();
        // 20 minutes of 30 s segments, newest last.
        let starts: Vec<_> = (0..40)
            .map(|i| now - Duration::seconds(1200 - i * 30))
            .collect();
        assert_eq!(buffered_secs(&starts, now, 900, 30), 900);
    }

    #[test]
    fn buffered_ignores_segments_outside_the_save_window() {
        let now = t0();
        // A stale segment from long ago plus a fresh one: only the fresh one counts,
        // exactly as a save would stitch it.
        let starts = [now - Duration::seconds(5000), now - Duration::seconds(10)];
        assert_eq!(buffered_secs(&starts, now, 900, 30), 10);
    }

    #[test]
    fn buffered_never_goes_negative_after_a_clock_jump_back() {
        let now = t0();
        assert_eq!(
            buffered_secs(&[now + Duration::seconds(60)], now, 900, 30),
            0
        );
    }

    #[test]
    fn errors_report_once_then_give_up() {
        let mut s = FailureState::default();
        assert_eq!(
            s.on_engine_error(),
            ErrorAction {
                report: true,
                give_up: false
            }
        );
        assert_eq!(
            s.on_engine_error(),
            ErrorAction {
                report: false,
                give_up: false
            }
        );
        assert_eq!(
            s.on_engine_error(),
            ErrorAction {
                report: false,
                give_up: true
            }
        );
        assert!(s.on_give_up());
        assert_eq!(s.consecutive_failures, 0);
        assert_eq!(
            s.on_engine_error(),
            ErrorAction {
                report: false,
                give_up: false
            }
        );
        assert_eq!(
            s.on_engine_error(),
            ErrorAction {
                report: false,
                give_up: false
            }
        );
        assert_eq!(
            s.on_engine_error(),
            ErrorAction {
                report: false,
                give_up: true
            }
        );
        assert!(!s.on_give_up());
    }

    #[test]
    fn start_resets_consecutive_failures_only() {
        let mut s = FailureState::default();
        s.on_engine_error();
        s.on_engine_error();
        s.on_give_up();
        s.on_engine_error();
        s.on_empty_segment();
        s.on_start();
        assert_eq!(s.consecutive_failures, 0);
        assert_eq!(s.give_up_streak, 1);
        assert_eq!(s.zero_frame_streak, 1);
        assert!(s.source_fallback);
    }

    #[test]
    fn good_segment_resets_streaks_fallback_sticky() {
        let mut s = FailureState::default();
        s.on_engine_error();
        s.on_give_up();
        s.on_engine_error();
        s.on_empty_segment();
        s.on_good_segment();
        assert_eq!(
            (
                s.consecutive_failures,
                s.give_up_streak,
                s.zero_frame_streak
            ),
            (0, 0, 0)
        );
        assert!(s.source_fallback);
        assert!(s.on_give_up());
    }

    #[test]
    fn empty_segments_report_once_rebuild_on_second() {
        let mut s = FailureState::default();
        assert_eq!(
            s.on_empty_segment(),
            EmptyAction {
                report_fallback: true,
                rebuild: false
            }
        );
        assert_eq!(
            s.on_empty_segment(),
            EmptyAction {
                report_fallback: false,
                rebuild: true
            }
        );
        assert_eq!(
            s.on_empty_segment(),
            EmptyAction {
                report_fallback: false,
                rebuild: false
            }
        );
    }
}
