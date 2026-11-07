//! When a background job may run: the idle gate fed once a second by the Windows
//! sensors (`dejavu-win` `idle_sense`). Pure logic, unit-tested.
//!
//! Pausing is immediate (a game, a fullscreen app, battery power or a busy PC), starting
//! is slow (a minute of quiet, half a minute after a pause), and between the start and
//! pause thresholds a running job keeps running.

use std::collections::{HashSet, VecDeque};

/// Clear ticks before the first run.
pub const START_HOLD_S: u32 = 60;
/// Clear ticks before a run resumes after a pause.
pub const RESUME_HOLD_S: u32 = 30;
/// Other CPU load (percent) the `START_AVG_S` average must stay under to start.
pub const CPU_START: f32 = 20.0;
/// Other CPU load (percent) whose `PAUSE_AVG_S` average pauses at once.
pub const CPU_PAUSE: f32 = 40.0;
/// Other GPU 3D load (percent) the `START_AVG_S` average must stay under to start.
pub const GPU_START: f32 = 15.0;
/// Other GPU 3D load (percent) whose `PAUSE_AVG_S` average pauses at once.
pub const GPU_PAUSE: f32 = 30.0;
/// Window, in ticks (seconds), of the start averages.
pub const START_AVG_S: usize = 30;
/// Window, in ticks (seconds), of the pause averages.
pub const PAUSE_AVG_S: usize = 5;
/// The foreground process's own 3D engine use (percent, over `PAUSE_AVG_S`) from which
/// an app that names no clip yet counts as a game.
pub const GAME_GPU: f32 = 5.0;

/// Pause reason: a game or a fullscreen app is in the foreground.
pub const REASON_GAME: &str = "game or fullscreen app";
/// Pause reason: the PC runs on battery.
pub const REASON_BATTERY: &str = "on battery";
/// Pause reason: other work loads the CPU or the GPU.
pub const REASON_BUSY: &str = "PC busy";

/// A paused shrink worker still holds its memory (SVT-AV1 about 4.4 GB at 1080p). When
/// less physical memory than this is available, a pause cancels the job instead of
/// suspending it; the original is untouched and the job runs again later.
pub const PAUSE_MIN_AVAIL_BYTES: u64 = 4 << 30;
/// ...or this share of the PC's RAM, when that is more.
pub const PAUSE_MIN_AVAIL_PERCENT: u64 = 25;

/// True when `avail` bytes of `total` physical memory are too few to keep a paused
/// worker: under `max(PAUSE_MIN_AVAIL_BYTES, PAUSE_MIN_AVAIL_PERCENT % of total)`.
pub fn too_little_memory_to_pause(avail: u64, total: u64) -> bool {
    let share = (u128::from(total) * u128::from(PAUSE_MIN_AVAIL_PERCENT) / 100) as u64;
    avail < PAUSE_MIN_AVAIL_BYTES.max(share)
}

/// One reading of the sensors. Loads are percent (0..100) of work that is not ours;
/// `None` means the sensor is unavailable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    pub fullscreen: bool,
    pub game_foreground: bool,
    pub on_battery: bool,
    pub cpu_other: Option<f32>,
    pub gpu_other: Option<f32>,
}

/// What a background job may do this tick. `Pause` carries one of the `REASON_*` texts.
#[derive(Debug, Clone, PartialEq)]
pub enum Gate {
    Run,
    Wait,
    Pause(&'static str),
}

/// The user-facing text for a pause reason: a `REASON_*` text, or its short key
/// (`game`, `fullscreen`, `battery`, `busy`). Anything else reads as `PC busy`.
pub fn reason_text(r: &str) -> &'static str {
    match r {
        REASON_GAME | "game" | "fullscreen" => REASON_GAME,
        REASON_BATTERY | "battery" => REASON_BATTERY,
        _ => REASON_BUSY,
    }
}

/// True when the foreground app is a game: it names a game (not the shell, not DejaVu,
/// not unknown) and it either already names clips (`known_games`) or draws on the GPU
/// itself (`fg_gpu_avg ≥ GAME_GPU`).
pub fn is_game_foreground(
    app_name: &str,
    known_games: &HashSet<String>,
    fg_gpu_avg: Option<f32>,
) -> bool {
    crate::exit::names_the_game(app_name)
        && (known_games.contains(app_name) || fg_gpu_avg.is_some_and(|g| g >= GAME_GPU))
}

/// Feed one [`Sample`] a second with [`IdleGate::tick`].
#[derive(Debug, Clone, Default)]
pub struct IdleGate {
    cpu: VecDeque<Option<f32>>,
    gpu: VecDeque<Option<f32>>,
    clear: u32,
    running: bool,
    has_run: bool,
    /// `(start, resume)` holds in ticks; `None` is `(START_HOLD_S, RESUME_HOLD_S)`.
    holds: Option<(u32, u32)>,
}

/// Mean of the `Some` readings among the last `n`; `None` when there are none.
fn mean_last(history: &VecDeque<Option<f32>>, n: usize) -> Option<f32> {
    let (sum, count) = history
        .iter()
        .rev()
        .take(n)
        .flatten()
        .fold((0.0f32, 0u32), |(s, c), v| (s + v, c + 1));
    (count > 0).then(|| sum / count as f32)
}

/// A load check passes when the current reading is unavailable or the average is under
/// `limit`.
fn under(history: &VecDeque<Option<f32>>, n: usize, limit: f32) -> bool {
    history.back().copied().flatten().is_none() || mean_last(history, n).is_none_or(|m| m < limit)
}

fn over(history: &VecDeque<Option<f32>>, n: usize, limit: f32) -> bool {
    history.back().copied().flatten().is_some() && mean_last(history, n).is_some_and(|m| m > limit)
}

fn push(history: &mut VecDeque<Option<f32>>, v: Option<f32>) {
    if history.len() == START_AVG_S {
        history.pop_front();
    }
    history.push_back(v.map(|v| v.clamp(0.0, 100.0)));
}

impl IdleGate {
    pub fn new() -> IdleGate {
        IdleGate::default()
    }

    /// A gate with other start and resume holds (in ticks, at least 1 each). Only the
    /// test hooks' `DEJAVU_TEST_IDLE_HOLD_S` uses it; the product always runs [`new`].
    ///
    /// [`new`]: IdleGate::new
    pub fn with_holds(start: u32, resume: u32) -> IdleGate {
        IdleGate {
            holds: Some((start.max(1), resume.max(1))),
            ..IdleGate::default()
        }
    }

    /// One call per second.
    pub fn tick(&mut self, s: &Sample) -> Gate {
        push(&mut self.cpu, s.cpu_other);
        push(&mut self.gpu, s.gpu_other);
        let reason = if s.fullscreen || s.game_foreground {
            Some(REASON_GAME)
        } else if s.on_battery {
            Some(REASON_BATTERY)
        } else if over(&self.cpu, PAUSE_AVG_S, CPU_PAUSE) || over(&self.gpu, PAUSE_AVG_S, GPU_PAUSE)
        {
            Some(REASON_BUSY)
        } else {
            None
        };
        if let Some(r) = reason {
            self.clear = 0;
            self.running = false;
            return Gate::Pause(r);
        }
        if self.running {
            return Gate::Run;
        }
        let quiet =
            under(&self.cpu, START_AVG_S, CPU_START) && under(&self.gpu, START_AVG_S, GPU_START);
        self.clear = if quiet { self.clear + 1 } else { 0 };
        // The shorter hold is for resuming a job: a pause before the first run (a
        // fullscreen blip at start-up) does not cut the start hold short.
        let (start, resume) = self.holds.unwrap_or((START_HOLD_S, RESUME_HOLD_S));
        let hold = if self.has_run { resume } else { start };
        if self.clear >= hold {
            self.running = true;
            self.has_run = true;
            Gate::Run
        } else {
            Gate::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_memory_floor_is_the_larger_of_4_gib_and_a_quarter() {
        const GIB: u64 = 1 << 30;
        // 32 GB: a quarter (8 GiB) is the floor.
        assert!(too_little_memory_to_pause(8 * GIB - 1, 32 * GIB));
        assert!(!too_little_memory_to_pause(8 * GIB, 32 * GIB));
        // 8 GB: 4 GiB beats a quarter (2 GiB).
        assert!(too_little_memory_to_pause(3 * GIB, 8 * GIB));
        assert!(!too_little_memory_to_pause(4 * GIB, 8 * GIB));
        assert!(too_little_memory_to_pause(0, 0));
    }

    fn clear() -> Sample {
        Sample {
            cpu_other: Some(5.0),
            gpu_other: Some(2.0),
            ..Sample::default()
        }
    }

    fn cpu(v: f32) -> Sample {
        Sample {
            cpu_other: Some(v),
            ..clear()
        }
    }

    fn run_in(gate: &mut IdleGate, s: &Sample, ticks: u32) {
        for i in 1..ticks {
            assert_eq!(gate.tick(s), Gate::Wait, "tick {i}");
        }
        assert_eq!(gate.tick(s), Gate::Run, "tick {ticks}");
    }

    #[test]
    fn runs_after_the_start_hold() {
        let mut g = IdleGate::new();
        run_in(&mut g, &clear(), START_HOLD_S);
        assert_eq!(g.tick(&clear()), Gate::Run);
    }

    #[test]
    fn other_holds_replace_both() {
        let mut g = IdleGate::with_holds(3, 2);
        run_in(&mut g, &clear(), 3);
        let fs = Sample {
            fullscreen: true,
            ..clear()
        };
        assert_eq!(g.tick(&fs), Gate::Pause(REASON_GAME));
        run_in(&mut g, &clear(), 2);
        // Zero is read as one tick: the gate never opens without a quiet tick.
        let mut g = IdleGate::with_holds(0, 0);
        assert_eq!(g.tick(&fs), Gate::Pause(REASON_GAME));
        run_in(&mut g, &clear(), 1);
    }

    #[test]
    fn fullscreen_pauses_at_once_and_resume_takes_the_shorter_hold() {
        let mut g = IdleGate::new();
        run_in(&mut g, &clear(), 60);
        let fs = Sample {
            fullscreen: true,
            ..clear()
        };
        assert_eq!(g.tick(&fs), Gate::Pause("game or fullscreen app"));
        run_in(&mut g, &clear(), 30);
    }

    #[test]
    fn a_game_in_the_foreground_pauses_at_once() {
        let mut g = IdleGate::new();
        run_in(&mut g, &clear(), 60);
        let game = Sample {
            game_foreground: true,
            ..clear()
        };
        assert_eq!(g.tick(&game), Gate::Pause("game or fullscreen app"));
    }

    #[test]
    fn busy_cpu_average_pauses_but_one_spike_does_not() {
        let mut g = IdleGate::new();
        run_in(&mut g, &cpu(10.0), 60);
        for v in [10.0, 10.0, 90.0, 10.0, 10.0] {
            assert_eq!(g.tick(&cpu(v)), Gate::Run, "spike window at {v}");
        }
        let mut g = IdleGate::new();
        run_in(&mut g, &cpu(10.0), 60);
        let mut last = Gate::Run;
        for _ in 0..PAUSE_AVG_S {
            last = g.tick(&cpu(41.0));
        }
        assert_eq!(last, Gate::Pause("PC busy"));
    }

    #[test]
    fn busy_gpu_average_pauses() {
        let mut g = IdleGate::new();
        run_in(&mut g, &clear(), 60);
        let mut last = Gate::Run;
        for _ in 0..PAUSE_AVG_S {
            last = g.tick(&Sample {
                gpu_other: Some(31.0),
                ..clear()
            });
        }
        assert_eq!(last, Gate::Pause("PC busy"));
    }

    #[test]
    fn load_between_start_and_pause_keeps_a_run_but_blocks_a_start() {
        let mut g = IdleGate::new();
        run_in(&mut g, &clear(), 60);
        for _ in 0..40 {
            assert_eq!(g.tick(&cpu(30.0)), Gate::Run);
        }
        let mut g = IdleGate::new();
        for _ in 0..120 {
            assert_eq!(g.tick(&cpu(30.0)), Gate::Wait);
        }
    }

    #[test]
    fn unavailable_loads_still_run_after_the_hold() {
        let mut g = IdleGate::new();
        run_in(&mut g, &Sample::default(), 60);
    }

    #[test]
    fn a_stale_busy_reading_does_not_block_once_the_sensor_is_gone() {
        let mut g = IdleGate::new();
        for _ in 0..5 {
            g.tick(&cpu(90.0));
        }
        run_in(&mut g, &Sample::default(), 60);
    }

    #[test]
    fn battery_pauses() {
        let mut g = IdleGate::new();
        run_in(&mut g, &clear(), 60);
        let bat = Sample {
            on_battery: true,
            ..clear()
        };
        assert_eq!(g.tick(&bat), Gate::Pause("on battery"));
        assert_eq!(g.tick(&bat), Gate::Pause("on battery"));
    }

    #[test]
    fn a_pause_before_the_first_run_keeps_the_start_hold() {
        let mut g = IdleGate::new();
        g.tick(&Sample {
            fullscreen: true,
            ..clear()
        });
        run_in(&mut g, &clear(), START_HOLD_S);
    }

    #[test]
    fn reasons_have_their_texts() {
        assert_eq!(reason_text(REASON_GAME), "game or fullscreen app");
        assert_eq!(reason_text("fullscreen"), "game or fullscreen app");
        assert_eq!(reason_text("battery"), "on battery");
        assert_eq!(reason_text(REASON_BATTERY), "on battery");
        assert_eq!(reason_text("busy"), "PC busy");
    }

    #[test]
    fn game_foreground_rule() {
        let none = HashSet::new();
        let known: HashSet<String> = ["eldenring".to_string()].into();
        assert!(!is_game_foreground("explorer", &none, Some(50.0)));
        assert!(!is_game_foreground("dejavu", &known, Some(50.0)));
        assert!(!is_game_foreground("unknown", &none, Some(50.0)));
        assert!(is_game_foreground("eldenring", &known, Some(0.0)));
        assert!(is_game_foreground("hades", &none, Some(12.0)));
        assert!(!is_game_foreground("chrome", &none, Some(1.0)));
        assert!(!is_game_foreground("chrome", &none, None));
    }
}
