//! Pure tray/UI decisions: the SystemTheme.cs registry rule, TrayContext's balloon-click
//! bookkeeping and tooltip.

/// A registry value as the theme read sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegVal {
    Dword(u32),
    /// Present with a type other than REG_DWORD.
    Other,
}

/// `SystemUsesLightTheme` to "the taskbar is light". Absent, the wrong type, or a read
/// error (`None`) means the default light theme.
pub fn light_from_reg(v: Option<RegVal>) -> bool {
    !matches!(v, Some(RegVal::Dword(0)))
}

/// What a balloon click should do (TrayContext's BalloonTipClicked).
#[derive(Debug, PartialEq, Eq)]
pub enum Click<U> {
    /// Run the pending update action.
    Update(U),
    /// Open a prefilled issue for the failure with this title.
    Report(String),
    /// Select the last saved clip in Explorer.
    Reveal,
}

/// The actions the most recent balloon's click carries. Any newer balloon supersedes a
/// pending report or update, so a click on "Replay saved" can never open an issue page
/// or a release page.
#[derive(Debug)]
pub struct BalloonState<U> {
    pub report: Option<String>,
    pub update: Option<U>,
}

impl<U> Default for BalloonState<U> {
    fn default() -> Self {
        BalloonState {
            report: None,
            update: None,
        }
    }
}

impl<U> BalloonState<U> {
    /// A plain balloon was shown.
    pub fn show(&mut self) {
        self.report = None;
        self.update = None;
    }

    /// A failure balloon titled `title` was shown: its click reports it.
    pub fn failure(&mut self, title: &str) {
        self.show();
        self.report = Some(title.to_string());
    }

    /// The balloon just shown announces an update: its click runs `u`.
    pub fn set_update(&mut self, u: U) {
        self.update = Some(u);
    }

    /// Takes the winning action: update, then report, then reveal.
    pub fn click(&mut self) -> Click<U> {
        if let Some(u) = self.update.take() {
            Click::Update(u)
        } else if let Some(t) = self.report.take() {
            Click::Report(t)
        } else {
            Click::Reveal
        }
    }
}

/// The tray tooltip for the buffer state.
pub fn tray_tip(running: bool) -> &'static str {
    if running {
        "DejaVu"
    } else {
        "DejaVu \u{2014} paused"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_rule() {
        assert!(light_from_reg(None));
        assert!(!light_from_reg(Some(RegVal::Dword(0))));
        assert!(light_from_reg(Some(RegVal::Dword(5))));
        assert!(light_from_reg(Some(RegVal::Other)));
    }

    #[test]
    fn balloon_click_priority() {
        let mut b = BalloonState::<u8>::default();
        b.failure("Save failed");
        assert!(matches!(b.click(), Click::Report(t) if t == "Save failed"));
        assert!(matches!(b.click(), Click::Reveal));
        // Any newer balloon clears both.
        b.set_update(7);
        b.failure("x");
        b.show();
        assert!(matches!(b.click(), Click::Reveal));
        // failure() = show() then set report, so the update is gone.
        b.set_update(7);
        b.failure("x");
        assert!(matches!(b.click(), Click::Report(_)));
        // Priority update > report.
        b.failure("x");
        b.set_update(7);
        assert!(matches!(b.click(), Click::Update(7)));
        // Click takes only the winning action.
        assert!(matches!(b.click(), Click::Report(_)));
        assert!(matches!(b.click(), Click::Reveal));
    }

    #[test]
    fn tips() {
        assert_eq!(tray_tip(true), "DejaVu");
        assert_eq!(tray_tip(false), "DejaVu \u{2014} paused");
    }
}
