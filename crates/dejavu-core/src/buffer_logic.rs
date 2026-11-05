//! Capture failure / source-fallback state machine (port of `ReplayBuffer.cs`
//! `OnEngineError`, the give-up path, `OnSegmentFinalized` and `StartCore`).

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
