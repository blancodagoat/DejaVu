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

/// The corner dot's diameter at 96 dpi (RecordingIndicator.Diameter).
pub const DOT_DIAMETER: i32 = 10;
/// The app icon's size at 96 dpi.
pub const INDICATOR_ICON: i32 = 16;
/// The gap to the work area's bottom-right corner at 96 dpi.
pub const INDICATOR_MARGIN: i32 = 12;
/// The dot while buffering, `RGB(220,60,60)`.
pub const DOT_BUFFERING: u32 = 0xDC3C3C;
/// The dot while paused, 1.4's `Theme.Dim` `#8b837a`.
pub const DOT_PAUSED: u32 = 0x8B837A;

/// A 96-dpi length at `dpi`, truncated as 1.4's `value * DeviceDpi / 96`.
pub fn scale(value: i32, dpi: u32) -> i32 {
    (value as i64 * dpi as i64 / 96) as i32
}

/// The indicator's top-left corner and side length for a work area `(l, t, r, b)`:
/// bottom-right, a margin in from the corner.
pub fn indicator_rect(work: (i32, i32, i32, i32), dpi: u32, use_icon: bool) -> (i32, i32, i32) {
    let size = scale(
        if use_icon {
            INDICATOR_ICON
        } else {
            DOT_DIAMETER
        },
        dpi,
    );
    let margin = scale(INDICATOR_MARGIN, dpi);
    (work.2 - size - margin, work.3 - size - margin, size)
}

/// A `size`×`size` premultiplied BGRA image (`0xAARRGGBB`, row-major, top-down) of an
/// antialiased disc in `rgb`. Its box is `dot` wide and centred, and the disc itself is
/// `dot - 1` across, as 1.4's `FillEllipse(o, o, dot - 1, dot - 1)` drew it.
pub fn dot_pixels(size: u32, dot: u32, rgb: u32) -> Vec<u32> {
    // 4×4 samples per pixel.
    const SUB: u32 = 4;
    let n = size as usize;
    let mut out = vec![0u32; n * n];
    if dot == 0 {
        return out;
    }
    let origin = (size.saturating_sub(dot) / 2) as f64;
    let centre = origin + dot as f64 / 2.0;
    let radius = (dot as f64 - 1.0) / 2.0;
    let r2 = radius * radius;
    for y in 0..size {
        for x in 0..size {
            let mut hits = 0;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let px = x as f64 + (sx as f64 + 0.5) / SUB as f64 - centre;
                    let py = y as f64 + (sy as f64 + 0.5) / SUB as f64 - centre;
                    if px * px + py * py <= r2 {
                        hits += 1;
                    }
                }
            }
            let a = (hits * 255 + SUB * SUB / 2) / (SUB * SUB);
            let premul = |c: u32| (c * a + 127) / 255;
            let (r, g, b) = ((rgb >> 16) & 0xFF, (rgb >> 8) & 0xFF, rgb & 0xFF);
            out[y as usize * n + x as usize] =
                (a << 24) | (premul(r) << 16) | (premul(g) << 8) | premul(b);
        }
    }
    out
}

/// Recovers premultiplied BGRA from one image drawn twice, over opaque black and over
/// opaque white: GDI's icon drawing blends correctly but leaves the alpha channel
/// undefined. Alpha is `255 - (white - black)` averaged over the channels, the colour is
/// the black draw, clamped to the alpha.
pub fn unblend(black: &[u32], white: &[u32]) -> Vec<u32> {
    black
        .iter()
        .zip(white)
        .map(|(&b, &w)| {
            let ch = |p: u32, s: u32| (p >> s) & 0xFF;
            let spread: u32 = [0, 8, 16]
                .iter()
                .map(|&s| ch(w, s).saturating_sub(ch(b, s)))
                .sum();
            let a = 255 - (spread + 1) / 3;
            let c = |s: u32| ch(b, s).min(a);
            (a << 24) | (c(16) << 16) | (c(8) << 8) | c(0)
        })
        .collect()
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
    fn indicator_layout() {
        assert_eq!(
            indicator_rect((0, 0, 1920, 1040), 96, false),
            (1920 - 10 - 12, 1040 - 10 - 12, 10)
        );
        assert_eq!(
            indicator_rect((0, 0, 1920, 1040), 144, true),
            (1920 - 24 - 18, 1040 - 24 - 18, 24)
        );
        assert_eq!(
            indicator_rect((1920, 0, 4480, 1400), 192, false),
            (4480 - 20 - 24, 1400 - 20 - 24, 20)
        );
        // Integer scaling truncates, as 1.4's `value * DeviceDpi / 96` did.
        assert_eq!(scale(10, 120), 12);
        assert_eq!(scale(16, 120), 20);
        assert_eq!(scale(12, 120), 15);
    }

    #[test]
    fn dot_pixels_are_a_centred_premultiplied_disc() {
        let px = dot_pixels(16, 10, 0xDC3C3C);
        assert_eq!(px.len(), 256);
        // Corners clear, centre opaque.
        assert_eq!(px[0] >> 24, 0);
        assert_eq!(px[8 * 16 + 8] >> 24, 255);
        assert_eq!(px[8 * 16 + 8], 0xFFDC3C3C);
        // Outside the centred 10 px box nothing is drawn.
        for y in 0..16 {
            for x in 0..16 {
                if !(3..13).contains(&x) || !(3..13).contains(&y) {
                    assert_eq!(px[y * 16 + x], 0, "({x},{y})");
                }
            }
        }
        // Premultiplied: no channel exceeds the alpha, and the disc is symmetric.
        for (i, &p) in px.iter().enumerate() {
            let a = p >> 24;
            for shift in [0, 8, 16] {
                assert!((p >> shift) & 0xFF <= a, "pixel {i}");
            }
            let (x, y) = (i % 16, i / 16);
            assert_eq!(p, px[y * 16 + (15 - x)]);
            assert_eq!(p, px[(15 - y) * 16 + x]);
        }
        // The edge is antialiased: some pixels are partly covered.
        assert!(px.iter().any(|p| (1..255).contains(&(p >> 24))));
        // The paused grey, as a full-size dot.
        let grey = dot_pixels(10, 10, 0x8B837A);
        assert_eq!(grey.len(), 100);
        assert_eq!(grey[5 * 10 + 5], 0xFF8B837A);
        assert_eq!(grey[0], 0);
        assert!(dot_pixels(0, 0, 0xDC3C3C).is_empty());
    }

    #[test]
    fn unblend_recovers_premultiplied_alpha() {
        // Opaque red, a transparent pixel, and 50% blue drawn over black and white.
        let black = [0x00FF0000, 0x00000000, 0x00000080];
        let white = [0x00FF0000, 0x00FFFFFF, 0x007F7FFF];
        assert_eq!(
            unblend(&black, &white),
            vec![0xFFFF0000, 0x00000000, 0x80000080]
        );
        // A colour above the recovered alpha is clamped to stay premultiplied.
        assert_eq!(unblend(&[0x00000090], &[0x00FFFFFF]), vec![0x30000030]);
    }

    #[test]
    fn tips() {
        assert_eq!(tray_tip(true), "DejaVu");
        assert_eq!(tray_tip(false), "DejaVu \u{2014} paused");
    }
}
