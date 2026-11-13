//! The emergency save: an orderly exit with something buffered keeps it as a clip
//! instead of throwing it away. New in 2.0 (owner's decision, 2026-11-06); 1.4 cleared
//! the buffer on every clean exit.

/// Why the shell's message loop ended. Every variant is an orderly exit; a crash never
/// gets here (startup recovery covers it), and a setting change that restarts the
/// engine never ends the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// The tray menu's Exit.
    TrayExit,
    /// Windows shutdown, restart or sign-out (`WM_ENDSESSION`).
    EndSession,
    /// The named event `Local\DejaVu.Quit`.
    QuitEvent,
    /// A newer instance takes over (the scoop update relaunch).
    Takeover,
    /// "Restart as administrator".
    RestartAsAdmin,
}

impl ExitReason {
    /// The word the log line uses.
    pub fn label(self) -> &'static str {
        match self {
            ExitReason::TrayExit => "tray exit",
            ExitReason::EndSession => "windows session end",
            ExitReason::QuitEvent => "quit event",
            ExitReason::Takeover => "takeover",
            ExitReason::RestartAsAdmin => "restart as administrator",
        }
    }
}

/// Whether the exit saves the buffer. `reason` is `None` when the loop ended without
/// anyone asking it to (a failed `GetMessage`): not an orderly exit. Nothing buffered
/// means nothing to save. A save already in flight is the clip for what it picked;
/// since 2.0 it resumes recording before its remux, so `shutdown` waits for it and then
/// asks again, with `save_in_flight` false, for what was recorded after its pick.
pub fn emergency_save_wanted(
    reason: Option<ExitReason>,
    buffered: bool,
    save_in_flight: bool,
) -> bool {
    reason.is_some() && buffered && !save_in_flight
}

/// Whether a foreground app name may name an emergency clip. The tray menu that holds
/// Exit belongs to the taskbar (explorer) and takes the foreground for DejaVu itself,
/// so neither says what was being played.
pub fn names_the_game(app_name: &str) -> bool {
    !matches!(
        app_name,
        "" | crate::naming::UNKNOWN | "explorer" | "dejavu"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [ExitReason; 5] = [
        ExitReason::TrayExit,
        ExitReason::EndSession,
        ExitReason::QuitEvent,
        ExitReason::Takeover,
        ExitReason::RestartAsAdmin,
    ];

    #[test]
    fn every_orderly_exit_saves_a_non_empty_buffer() {
        for r in ALL {
            assert!(emergency_save_wanted(Some(r), true, false), "{r:?}");
        }
    }

    #[test]
    fn nothing_buffered_saves_nothing() {
        for r in ALL {
            assert!(!emergency_save_wanted(Some(r), false, false), "{r:?}");
        }
    }

    #[test]
    fn a_save_in_flight_is_the_clip() {
        for r in ALL {
            assert!(!emergency_save_wanted(Some(r), true, true), "{r:?}");
        }
    }

    #[test]
    fn a_loop_that_ended_on_its_own_is_not_orderly() {
        assert!(!emergency_save_wanted(None, true, false));
    }

    #[test]
    fn labels_are_distinct() {
        let labels: std::collections::HashSet<_> = ALL.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), ALL.len());
    }

    #[test]
    fn the_taskbar_and_dejavu_never_name_the_clip() {
        for n in ["explorer", "dejavu", "unknown", ""] {
            assert!(!names_the_game(n), "{n}");
        }
        for n in ["overwatch", "rocketleague", "élden-ring"] {
            assert!(names_the_game(n), "{n}");
        }
    }
}
