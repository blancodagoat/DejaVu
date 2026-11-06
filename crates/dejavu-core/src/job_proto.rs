//! The media worker protocol: one JSON object per line, requests on the worker's stdin
//! and events on its stdout. Also the job state the app shows, which is not on the wire.

use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// A line from the app to the worker. The first line is the job (`Shrink` or `Export`);
/// the rest are controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Request {
    /// The worker reads the source codec and size itself and builds the marker with
    /// `size_policy::marker_json`.
    Shrink {
        src: PathBuf,
        part: PathBuf,
        threads: u32,
        min_free_bytes: u64,
    },
    Export {
        src: PathBuf,
        part: PathBuf,
        threads: u32,
    },
    Pause,
    Resume,
    Cancel,
}

/// The numbers of a passing verify. `ok` and `reason` are not sent: only a passing
/// verdict becomes `Shrunk`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerdictWire {
    pub frames: u32,
    pub duration_100ns: i64,
    pub audio_tracks: u32,
    pub vmaf_windows: Vec<f64>,
    /// The smallest window mean.
    pub vmaf_min: f64,
    pub vmaf_mean: f64,
    pub out_bytes: u64,
    pub src_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Encode,
    Verify,
}

/// A line from the worker to the app. `Shrunk`, `Rejected`, `Exported` and `Failed` are
/// final: the worker exits after sending one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Event {
    Started {
        pid: u32,
        svt: String,
    },
    Progress {
        phase: Phase,
        done: u32,
        total: u32,
    },
    Log {
        msg: String,
    },
    Shrunk {
        verdict: VerdictWire,
        crf: u8,
    },
    Rejected {
        reason: String,
        crf_tried: Vec<u8>,
    },
    Exported {
        out: PathBuf,
        bytes: u64,
        width: u32,
        height: u32,
        fps: u32,
        vmaf_mean: Option<f64>,
        attempts: u32,
    },
    Failed {
        reason: String,
    },
}

impl Event {
    /// Whether the worker is done after this event.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            Event::Shrunk { .. }
                | Event::Rejected { .. }
                | Event::Exported { .. }
                | Event::Failed { .. }
        )
    }
}

/// Where a job stands, for the card, the player and the title bar.
#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Queued,
    Waiting(&'static str),
    Running { pct: u8 },
    Paused { pct: u8, reason: &'static str },
}

/// The `JobState::Waiting` reason while the idle gate holds the next job.
pub const WAIT_IDLE: &str = "idle";

/// One clip's job as its card and the player show it. A queued clip shows nothing: a
/// queue of hundreds must not dress every card.
pub fn job_text(s: &JobState) -> String {
    match s {
        JobState::Queued => String::new(),
        JobState::Running { pct } => format!("Re-encoding {pct}%"),
        JobState::Paused { .. } => "Re-encoding paused".to_owned(),
        JobState::Waiting(r) if *r == WAIT_IDLE => "Waiting for the PC to be idle".to_owned(),
        JobState::Waiting(r) => format!("Waiting: {r}"),
    }
}

/// The card's and the player's bar, 0..1, or -1 when the state has no percent.
pub fn job_fraction(s: &JobState) -> f32 {
    match s {
        JobState::Running { pct } | JobState::Paused { pct, .. } => f32::from(*pct) / 100.0,
        JobState::Queued | JobState::Waiting(_) => -1.0,
    }
}

/// The short words for a pause reason in the title bar's brackets.
pub fn pause_words(reason: &str) -> &str {
    match reason {
        crate::idle::REASON_GAME | "game" | "fullscreen" => "game running",
        _ => reason,
    }
}

/// The title bar's jobs text: `Re-encoding 2 clips · 42%` while one runs (it and the
/// ones queued behind it), `Re-encoding paused (game running)` while it is paused, and
/// nothing when no job runs.
pub fn jobs_text(queued: u32, state: Option<&JobState>) -> String {
    match state {
        Some(JobState::Running { pct }) => {
            let n = queued.saturating_add(1);
            let clips = if n == 1 { "clip" } else { "clips" };
            format!("Re-encoding {n} {clips} · {pct}%")
        }
        Some(JobState::Paused { reason, .. }) => {
            format!("Re-encoding paused ({})", pause_words(reason))
        }
        _ => String::new(),
    }
}

/// The share of encode in the overall percent; verify takes the rest.
const ENCODE_SHARE: u64 = 85;

/// The overall percent: encode counts as 0..85 and verify as 85..100, never 100 before
/// the final event.
pub fn percent(phase: Phase, done: u32, total: u32) -> u8 {
    let total = u64::from(total.max(1));
    let done = u64::from(done).min(total);
    let p = match phase {
        Phase::Encode => done * ENCODE_SHARE / total,
        Phase::Verify => ENCODE_SHARE + done * (100 - ENCODE_SHARE) / total,
    };
    p.min(99) as u8
}

/// One wire line, without the line break.
pub fn encode_line<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// One wire line back; `None` for anything that is not one.
pub fn decode_line<T: DeserializeOwned>(s: &str) -> Option<T> {
    serde_json::from_str(s.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: T) {
        let line = encode_line(&v);
        assert!(!line.contains('\n'), "{line}");
        assert_eq!(decode_line::<T>(&line), Some(v), "{line}");
    }

    #[test]
    fn requests_round_trip() {
        round(Request::Shrink {
            src: PathBuf::from(r"C:\Videos\DejaVu\Game_2026-11-06_120000.mp4"),
            part: PathBuf::from(r"C:\Videos\DejaVu\Game_2026-11-06_120000.mp4.part"),
            threads: 6,
            min_free_bytes: 12_345_678_901,
        });
        round(Request::Export {
            src: PathBuf::from("a.mp4"),
            part: PathBuf::from("a_discord.mp4.part"),
            threads: 4,
        });
        round(Request::Pause);
        round(Request::Resume);
        round(Request::Cancel);
    }

    #[test]
    fn events_round_trip() {
        round(Event::Started {
            pid: 4242,
            svt: "v4.0.0".into(),
        });
        round(Event::Progress {
            phase: Phase::Encode,
            done: 10,
            total: 360,
        });
        round(Event::Progress {
            phase: Phase::Verify,
            done: 1,
            total: 2,
        });
        round(Event::Log {
            msg: "crf 32 \"quoted\"\nline".into(),
        });
        round(Event::Shrunk {
            verdict: VerdictWire {
                frames: 360,
                duration_100ns: 60_000_000,
                audio_tracks: 2,
                vmaf_windows: vec![96.5, 97.25],
                vmaf_min: 96.5,
                vmaf_mean: 96.875,
                out_bytes: 1_000,
                src_bytes: 2_000,
            },
            crf: 32,
        });
        round(Event::Rejected {
            reason: "quality 93.10 below 95".into(),
            crf_tried: vec![32, 26],
        });
        round(Event::Exported {
            out: PathBuf::from("a_discord.mp4"),
            bytes: 9_600_000,
            width: 1280,
            height: 720,
            fps: 30,
            vmaf_mean: Some(81.5),
            attempts: 2,
        });
        round(Event::Exported {
            out: PathBuf::from("b_discord.mp4"),
            bytes: 1,
            width: 2,
            height: 3,
            fps: 4,
            vmaf_mean: None,
            attempts: 1,
        });
        round(Event::Failed {
            reason: "low disk space".into(),
        });
    }

    #[test]
    fn wire_names_are_camel_case() {
        let l = encode_line(&Request::Shrink {
            src: "s".into(),
            part: "p".into(),
            threads: 1,
            min_free_bytes: 2,
        });
        assert_eq!(
            l,
            r#"{"op":"shrink","src":"s","part":"p","threads":1,"minFreeBytes":2}"#
        );
        assert_eq!(encode_line(&Request::Pause), r#"{"op":"pause"}"#);
        let l = encode_line(&Event::Rejected {
            reason: "r".into(),
            crf_tried: vec![32],
        });
        assert_eq!(l, r#"{"ev":"rejected","reason":"r","crfTried":[32]}"#);
        let l = encode_line(&Event::Progress {
            phase: Phase::Verify,
            done: 1,
            total: 2,
        });
        assert_eq!(
            l,
            r#"{"ev":"progress","phase":"verify","done":1,"total":2}"#
        );
    }

    #[test]
    fn garbage_is_none() {
        assert_eq!(decode_line::<Request>(""), None);
        assert_eq!(decode_line::<Request>("not json"), None);
        assert_eq!(decode_line::<Request>(r#"{"op":"explode"}"#), None);
        assert_eq!(
            decode_line::<Event>(r#"{"ev":"progress","phase":"x"}"#),
            None
        );
        assert_eq!(decode_line::<Event>(r#"{"op":"pause"}"#), None);
        assert_eq!(decode_line::<Event>("worker panicked at src/x.rs"), None);
    }

    #[test]
    fn percent_splits_encode_and_verify() {
        assert_eq!(percent(Phase::Encode, 50, 100), 42);
        assert_eq!(percent(Phase::Verify, 100, 100), 99);
        assert_eq!(percent(Phase::Encode, 0, 100), 0);
        assert_eq!(percent(Phase::Encode, 100, 100), 85);
        assert_eq!(percent(Phase::Verify, 0, 100), 85);
        assert_eq!(percent(Phase::Verify, 50, 100), 92);
        // Never past 99, never a division by zero.
        assert_eq!(percent(Phase::Verify, 500, 100), 99);
        assert_eq!(percent(Phase::Encode, 5, 0), 85);
        assert_eq!(percent(Phase::Encode, 0, 0), 0);
    }

    #[test]
    fn final_events() {
        assert!(!Event::Log { msg: "x".into() }.is_final());
        assert!(
            !Event::Started {
                pid: 1,
                svt: String::new()
            }
            .is_final()
        );
        assert!(Event::Failed { reason: "x".into() }.is_final());
        assert!(
            Event::Rejected {
                reason: "x".into(),
                crf_tried: vec![]
            }
            .is_final()
        );
    }

    #[test]
    fn job_state_compares() {
        assert_eq!(JobState::Running { pct: 42 }, JobState::Running { pct: 42 });
        assert_ne!(
            JobState::Paused {
                pct: 1,
                reason: "a"
            },
            JobState::Waiting("a")
        );
        assert_ne!(JobState::Queued, JobState::Running { pct: 0 });
    }

    #[test]
    fn job_text_for_each_state() {
        assert_eq!(job_text(&JobState::Running { pct: 42 }), "Re-encoding 42%");
        assert_eq!(
            job_text(&JobState::Paused {
                pct: 42,
                reason: crate::idle::REASON_GAME
            }),
            "Re-encoding paused"
        );
        assert_eq!(
            job_text(&JobState::Waiting(WAIT_IDLE)),
            "Waiting for the PC to be idle"
        );
        assert_eq!(
            job_text(&JobState::Waiting("low disk space")),
            "Waiting: low disk space"
        );
        assert_eq!(job_text(&JobState::Queued), "");
    }

    #[test]
    fn job_fraction_only_with_a_percent() {
        assert_eq!(job_fraction(&JobState::Running { pct: 42 }), 0.42);
        assert_eq!(
            job_fraction(&JobState::Paused {
                pct: 7,
                reason: "exporting"
            }),
            0.07
        );
        assert_eq!(job_fraction(&JobState::Queued), -1.0);
        assert_eq!(job_fraction(&JobState::Waiting(WAIT_IDLE)), -1.0);
    }

    #[test]
    fn jobs_text_for_the_title_bar() {
        assert_eq!(
            jobs_text(1, Some(&JobState::Running { pct: 42 })),
            "Re-encoding 2 clips · 42%"
        );
        assert_eq!(
            jobs_text(0, Some(&JobState::Running { pct: 5 })),
            "Re-encoding 1 clip · 5%"
        );
        let paused = |reason| JobState::Paused { pct: 42, reason };
        assert_eq!(
            jobs_text(3, Some(&paused(crate::idle::REASON_GAME))),
            "Re-encoding paused (game running)"
        );
        assert_eq!(
            jobs_text(0, Some(&paused(crate::idle::REASON_BATTERY))),
            "Re-encoding paused (on battery)"
        );
        assert_eq!(
            jobs_text(0, Some(&paused("exporting"))),
            "Re-encoding paused (exporting)"
        );
        assert_eq!(jobs_text(9, None), "");
        assert_eq!(jobs_text(9, Some(&JobState::Waiting(WAIT_IDLE))), "");
    }
}
