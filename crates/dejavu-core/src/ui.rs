//! Pure tray/UI decisions: the SystemTheme.cs registry rule, TrayContext's balloon-click
//! bookkeeping and tooltip, and the tray menu's labels and checks.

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

/// The "Corner indicator" choices, in menu order.
pub const INDICATOR_CHOICES: [&str; 3] = ["Off", "Red dot", "App icon"];

/// The "Capture method" values, in menu order.
pub const BACKENDS: [&str; 2] = ["wgc", "duplication"];

/// The window-title cut in the capture submenu, in UTF-16 units.
const WINDOW_LABEL_UNITS: usize = 48;

/// The checked "Corner indicator" choice for the config.
pub fn indicator_choice(show: bool, style: &str) -> &'static str {
    if !show {
        "Off"
    } else if style == "icon" {
        "App icon"
    } else {
        "Red dot"
    }
}

/// Applies a "Corner indicator" pick. "Off" hides it and keeps the style, so turning it
/// back on restores the last look.
pub fn apply_indicator_choice(choice: &str, show: &mut bool, style: &mut String) {
    *show = choice != "Off";
    if *show {
        *style = if choice == "App icon" { "icon" } else { "dot" }.to_string();
    }
}

/// The "Capture method" label for a backend value.
pub fn backend_label(backend: &str) -> &'static str {
    if backend == "duplication" {
        "Desktop Duplication (no border)"
    } else {
        "Windows Graphics Capture"
    }
}

/// `&` is the menu mnemonic prefix; doubled it shows as itself (deviation 4).
fn escape_menu(s: &str) -> String {
    s.replace('&', "&&")
}

/// A window title as a capture-menu label: the first 48 UTF-16 units (never splitting
/// a surrogate pair), an ellipsis when it was longer, then escaped for the menu.
pub fn window_label(title: &str) -> String {
    let cut = crate::text::fit_utf16(title, WINDOW_LABEL_UNITS);
    let label = if cut.len() < title.len() {
        format!("{cut}\u{2026}")
    } else {
        cut
    };
    escape_menu(&label)
}

/// A display as a capture-menu label: `{friendly} ({device})`.
pub fn display_label(friendly: &str, device: &str) -> String {
    escape_menu(&format!("{friendly} ({device})"))
}

/// Whether a display item (or "auto") is checked: only while no window is pinned.
pub fn target_checked(on_displays: bool, current: &str, item: &str) -> bool {
    on_displays && current == item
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
    fn indicator_choices() {
        assert_eq!(indicator_choice(false, "icon"), "Off");
        assert_eq!(indicator_choice(true, "icon"), "App icon");
        assert_eq!(indicator_choice(true, "dot"), "Red dot");
        assert_eq!(indicator_choice(true, "anything"), "Red dot");
        let (mut show, mut style) = (true, String::from("icon"));
        apply_indicator_choice("Off", &mut show, &mut style);
        assert!(!show);
        assert_eq!(style, "icon");
        apply_indicator_choice("Red dot", &mut show, &mut style);
        assert!(show);
        assert_eq!(style, "dot");
        apply_indicator_choice("App icon", &mut show, &mut style);
        assert!(show);
        assert_eq!(style, "icon");
        assert_eq!(INDICATOR_CHOICES, ["Off", "Red dot", "App icon"]);
    }

    #[test]
    fn backend_labels() {
        assert_eq!(backend_label("wgc"), "Windows Graphics Capture");
        assert_eq!(
            backend_label("duplication"),
            "Desktop Duplication (no border)"
        );
        // Anything else reads as the default, as in 1.4.
        assert_eq!(backend_label("other"), "Windows Graphics Capture");
        assert_eq!(BACKENDS, ["wgc", "duplication"]);
    }

    #[test]
    fn window_labels() {
        assert_eq!(
            window_label(&"x".repeat(49)),
            format!("{}\u{2026}", "x".repeat(48))
        );
        assert_eq!(window_label("R&D"), "R&&D");
        assert_eq!(window_label(&"x".repeat(48)), "x".repeat(48));
        assert_eq!(window_label(""), "");
        // A pair straddling unit 48 is dropped whole, never split.
        let title = format!("{}\u{1F600}y", "x".repeat(47));
        assert_eq!(window_label(&title), format!("{}\u{2026}", "x".repeat(47)));
        // The cut counts the title's own units, then escapes.
        assert_eq!(
            window_label(&"&".repeat(49)),
            format!("{}\u{2026}", "&&".repeat(48))
        );
    }

    #[test]
    fn display_labels() {
        assert_eq!(
            display_label("Generic PnP Monitor", "\\\\.\\DISPLAY1"),
            "Generic PnP Monitor (\\\\.\\DISPLAY1)"
        );
        assert_eq!(display_label("AT&T", "D"), "AT&&T (D)");
    }

    #[test]
    fn target_checks() {
        assert!(target_checked(true, "auto", "auto"));
        assert!(!target_checked(false, "auto", "auto"));
        assert!(target_checked(true, "\\\\.\\DISPLAY2", "\\\\.\\DISPLAY2"));
        assert!(!target_checked(true, "auto", "\\\\.\\DISPLAY2"));
    }

    #[test]
    fn tips() {
        assert_eq!(tray_tip(true), "DejaVu");
        assert_eq!(tray_tip(false), "DejaVu \u{2014} paused");
    }
}
