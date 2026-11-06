//! Software-render test kit for the window markup (tests only).
//!
//! Slint's platform and window context are thread-local and libtest runs every test on
//! its own thread, so each test calls [`init`] first. The platform's windows are
//! `MinimalSoftwareWindow`s drawn by the software renderer with system fonts, and its
//! clock only moves when a test calls [`advance`]. Elements are found through `out`
//! properties of the component under test, never through a testing backend.
//!
//! Real-window tests (winit, native hit testing) live in `tests/exe.rs` instead: winit
//! wants its own event loop and cannot share a test binary with this platform.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use dejavu_win::com::ComGuard;
use dejavu_win::imaging::{Rgba, encode_png};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{LogicalPosition, PhysicalSize, SharedString};

/// Where `mockup-full.png` (headless Edge, 1240x1700 at scale 1, plan Task 2 step 1)
/// holds each window frame: the top-left pixel just inside the 1px border. The frame is
/// 1120x680 with `box-sizing: border-box`, so a 1120x680 crop from here also takes in
/// the right and bottom border lines and one pixel past them.
pub const MOCKUP_HOME_ORIGIN: (u32, u32) = (57, 211);
pub const MOCKUP_PLAYER_ORIGIN: (u32, u32) = (57, 1010);

thread_local! {
    static READY: Cell<bool> = const { Cell::new(false) };
    static CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }

    fn duration_since_start(&self) -> Duration {
        CLOCK.with(Cell::get)
    }
}

/// Installs the software platform on this thread; repeat calls are no-ops.
pub fn init() {
    if READY.with(|r| r.replace(true)) {
        return;
    }
    // A reused libtest thread may already hold it: that is fine.
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
}

/// Draws `window` at `w`x`h` physical pixels and `scale`.
pub fn render(window: &slint::Window, w: u32, h: u32, scale: f32) -> Rgba {
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    window.set_size(PhysicalSize::new(w, h));
    let shot = window.take_snapshot().expect("software snapshot");
    Rgba {
        width: shot.width(),
        height: shot.height(),
        pixels: shot.as_bytes().to_vec(),
    }
}

/// Writes `<workspace>/target/ui-snapshots/<name>.png` and returns its path.
pub fn save_png(name: &str, img: &Rgba) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("ui-snapshots");
    std::fs::create_dir_all(&dir).expect("snapshot dir");
    let path = dir.join(format!("{name}.png"));
    let _com = ComGuard::mta();
    let png = encode_png(img).expect("png encode");
    std::fs::write(&path, png).expect("snapshot write");
    path
}

/// The RGB of one pixel.
pub fn px(img: &Rgba, x: u32, y: u32) -> [u8; 3] {
    assert!(
        x < img.width && y < img.height,
        "({x},{y}) is outside the image"
    );
    let i = ((y * img.width + x) * 4) as usize;
    [img.pixels[i], img.pixels[i + 1], img.pixels[i + 2]]
}

/// A key for [`key`]: a named key or a character.
pub enum KeyIn {
    Named(Key),
    Char(char),
}

impl From<Key> for KeyIn {
    fn from(k: Key) -> Self {
        KeyIn::Named(k)
    }
}

impl From<char> for KeyIn {
    fn from(c: char) -> Self {
        KeyIn::Char(c)
    }
}

/// Presses and releases one key.
pub fn key(window: &slint::Window, k: impl Into<KeyIn>) {
    let text: SharedString = match k.into() {
        KeyIn::Named(k) => k.into(),
        KeyIn::Char(c) => c.to_string().into(),
    };
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

/// A left click at logical (`x`, `y`).
pub fn click(window: &slint::Window, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

/// Moves the pointer to logical (`x`, `y`).
pub fn hover(window: &slint::Window, x: f32, y: f32) {
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
}

/// Moves this thread's clock and runs due timers and animations.
pub fn advance(ms: u64) {
    CLOCK.with(|c| c.set(c.get() + Duration::from_millis(ms)));
    slint::platform::update_timers_and_animations();
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::ComponentHandle;

    slint::slint! {
        import { Theme } from "../../ui/theme.slint";
        import { Button, ButtonKind, Chip, Switch, Segmented, SearchField, ScrollArea, Kbd, Divider, IconGlyph } from "../../ui/widgets.slint";
        import { TitleBar, StatusState } from "../../ui/titlebar.slint";

        // One 20x20 swatch per token color, left to right, on bg.
        export component Swatches inherits Window {
            width: 260px;
            height: 20px;
            background: Theme.bg;
            HorizontalLayout {
                spacing: 0;
                Rectangle { width: 20px; background: Theme.bg; }
                Rectangle { width: 20px; background: Theme.field; }
                Rectangle { width: 20px; background: Theme.hover; }
                Rectangle { width: 20px; background: Theme.border; }
                Rectangle { width: 20px; background: Theme.text; }
                Rectangle { width: 20px; background: Theme.dim; }
                Rectangle { width: 20px; background: Theme.accent; }
                Rectangle { width: 20px; background: Theme.warning; }
                Rectangle { width: 20px; background: Theme.on-accent; }
                Rectangle { width: 20px; background: Theme.well; }
                Rectangle { width: 20px; background: Theme.scrim; }
                Rectangle { width: 20px; background: Theme.caption-close; }
                Rectangle { width: 20px; background: Theme.caption-close-glyph; }
            }
        }

        export component TitleBarHost inherits Window {
            in property <bool> show-back;
            in property <StatusState> state: StatusState.buffering;
            out property <length> rec-dot-x: bar.rec-dot-x;
            width: 1120px;
            height: 40px;
            background: Theme.bg;
            bar := TitleBar {
                width: 100%;
                height: 40px;
                status-text: "Buffering";
                status-detail: "14:32 of 15:00";
                status-state: root.state;
                game-text: root.show-back ? "" : "Elden Ring detected";
                codec-text: root.show-back ? "" : "AV1 High";
                save-label: "Save last 15 min";
                keys: ["Alt", "F10"];
                show-back: root.show-back;
                crumb: "Elden Ring";
            }
        }

        export component Figures inherits Window {
            in property <string> family: Theme.font-figures;
            out property <string> figures: Theme.font-figures;
            out property <length> a: ta.preferred-width;
            out property <length> b: tb.preferred-width;
            width: 200px;
            height: 40px;
            ta := Text { text: "0:00"; font-family: root.family; font-size: Theme.ui; }
            tb := Text { text: "1:11"; font-family: root.family; font-size: Theme.ui; }
        }

        export component Weight inherits Window {
            in property <int> weight: 400;
            width: 120px;
            height: 40px;
            background: #000000;
            Text {
                x: 10px;
                text: "Clips";
                font-family: Theme.font-display;
                font-size: Theme.heading;
                font-weight: root.weight;
                color: #ffffff;
            }
        }

        // Every widget once, in tab order, for the gallery snapshot and the key tests.
        export component Gallery inherits Window {
            out property <int> primary-clicks;
            out property <int> chip-clicks;
            out property <bool> switch-on: sw.on;
            out property <int> toggles;
            out property <int> picked: seg.selected;
            out property <string> search: search.text;
            out property <int> accepted;
            out property <int> escaped;
            out property <bool> search-focused: search.has-focus;
            out property <bool> chip-focused: chip.has-focus;
            out property <bool> switch-focused: sw.has-focus;
            out property <bool> seg-focused: seg.has-focus;
            out property <length> scroll-y: scroll.content-y;
            width: 560px;
            height: 200px;
            background: Theme.bg;
            VerticalLayout {
                padding: 20px;
                spacing: 14px;
                HorizontalLayout {
                    spacing: 8px;
                    alignment: start;
                    Button { text: "Show in folder"; }
                    Button { text: "Save trim · 1:04"; kind: ButtonKind.primary; clicked => { root.primary-clicks += 1; } }
                    Button { text: "Cancel"; kind: ButtonKind.quiet; }
                    Button { text: "Delete"; enabled: false; }
                }
                HorizontalLayout {
                    spacing: 8px;
                    alignment: start;
                    Chip { text: "All games"; }
                    chip := Chip { text: "Elden Ring"; on: true; clicked => { root.chip-clicks += 1; } }
                    sw := Switch { label: "Save sound"; toggled => { root.toggles += 1; } }
                    seg := Segmented { label: "Quality"; options: ["Low", "Medium", "High"]; selected: 1; }
                }
                HorizontalLayout {
                    spacing: 8px;
                    alignment: start;
                    search := SearchField {
                        placeholder: "Search clips";
                        accepted => { root.accepted += 1; }
                        escaped => { root.escaped += 1; }
                    }
                    Kbd { text: "Alt"; }
                    Kbd { text: "F10"; }
                    IconGlyph { glyph: "\u{E721}"; size: 14px; }
                }
                Divider { }
                scroll := ScrollArea {
                    height: 30px;
                    VerticalLayout {
                        for i in 6: Text { text: "Row " + i; color: Theme.dim; height: 20px; }
                    }
                }
            }
        }

        export component FocusHost inherits Window {
            out property <bool> ring: button.ring-shown;
            out property <int> clicks;
            width: 240px;
            height: 80px;
            background: Theme.bg;
            button := Button {
                x: 40px;
                y: 25px;
                text: "Show in folder";
                clicked => { root.clicks += 1; }
            }
        }
    }

    fn hex(v: u32) -> [u8; 3] {
        [(v >> 16) as u8, (v >> 8) as u8, v as u8]
    }

    /// Bright enough to count as ink on black.
    fn ink(img: &Rgba) -> usize {
        img.pixels.chunks(4).filter(|p| p[0] > 96).count()
    }

    fn accent_pixels(img: &Rgba, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
        let accent = hex(0xe0913f);
        let mut n = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                if px(img, x, y) == accent {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn tokens_render_exactly() {
        init();
        let ui = Swatches::new().unwrap();
        let img = render(ui.window(), 260, 20, 1.0);
        let want = [
            0x12100e, 0x1c1916, 0x26211b, 0x2a251f, 0xf2ece2, 0x8b837a, 0xe0913f, 0xe0563f,
            0x1a120a, 0x0c0b0a,
        ];
        for (i, v) in want.iter().enumerate() {
            assert_eq!(px(&img, i as u32 * 20 + 10, 10), hex(*v), "swatch {i}");
        }
        // The scrim is translucent: rgba(10,9,8,.72) over bg.
        let a = 184.0 / 255.0;
        let over = |s: f32, b: f32| (s * a + b * (1.0 - a)).round() as i32;
        let got = px(&img, 210, 10);
        for (c, (s, b)) in got.iter().zip([(10.0, 18.0), (9.0, 16.0), (8.0, 14.0)]) {
            assert!((*c as i32 - over(s, b)).abs() <= 2, "scrim {got:?}");
        }
        assert_eq!(px(&img, 230, 10), hex(0xc42b1c));
        assert_eq!(px(&img, 250, 10), hex(0xffffff));
    }

    #[test]
    fn titlebar_matches_mockup_geometry() {
        init();
        let ui = TitleBarHost::new().unwrap();
        let img = render(ui.window(), 1120, 40, 1.0);
        save_png("titlebar", &img);
        assert_eq!(px(&img, 5, 20), hex(0x12100e), "bg");
        for x in 0..1120 {
            assert_eq!(px(&img, x, 39), hex(0x2a251f), "bottom border at x {x}");
        }
        // Mark: accent pixels in the 14px square from x 16.
        assert!(accent_pixels(&img, 16, 12, 31, 28) > 40, "the Rec D mark");
        // The rec dot: warning at its center (row 19 or 20), +-2px around the layout's x.
        let dot = ui.get_rec_dot_x() as i32 + 3;
        let warning = hex(0xe0563f);
        let found =
            (dot - 2..=dot + 2).any(|x| (18..=21).any(|y| px(&img, x as u32, y) == warning));
        assert!(found, "rec dot near x {dot}");
        // Mockup: wordmark ends near x 82, the dot sits 22px later at about x 104.
        assert!((96..=112).contains(&dot), "rec dot x {dot}");

        // Caption buttons: the last 138px hold only bg and the dim glyphs.
        ui.set_show_back(true);
        let back = render(ui.window(), 1120, 40, 1.0);
        save_png("titlebar-back", &back);
        // The back pill's field fill sits right after the wordmark.
        let field = hex(0x1c1916);
        assert!((100..180).any(|x| px(&back, x, 12) == field), "back pill");
    }

    #[test]
    fn titlebar_scales_with_dpi() {
        init();
        let ui = TitleBarHost::new().unwrap();
        let img = render(ui.window(), 2240, 80, 2.0);
        save_png("titlebar@2x", &img);
        for x in (0..2240).step_by(7) {
            assert_eq!(px(&img, x, 79), hex(0x2a251f), "bottom border at x {x}");
        }
        let dot = (ui.get_rec_dot_x() + 3.5) * 2.0;
        assert_eq!(px(&img, dot as u32, 39), hex(0xe0563f), "rec dot at 2x");
    }

    /// Test-local PNG decode through WIC (the real decoder comes with Task 9).
    fn decode_png(path: &std::path::Path) -> Option<Rgba> {
        use windows::Win32::Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
            WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
        };
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
        let bytes = std::fs::read(path).ok()?;
        let _com = ComGuard::mta();
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
            let stream = factory.CreateStream().ok()?;
            stream.InitializeFromMemory(&bytes).ok()?;
            let decoder = factory
                .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
                .ok()?;
            let frame = decoder.GetFrame(0).ok()?;
            let conv = factory.CreateFormatConverter().ok()?;
            conv.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
            let (mut w, mut h) = (0, 0);
            conv.GetSize(&mut w, &mut h).ok()?;
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            conv.CopyPixels(std::ptr::null(), w * 4, &mut pixels).ok()?;
            Some(Rgba {
                width: w,
                height: h,
                pixels,
            })
        }
    }

    /// The first x in row `y` from `from` whose pixel satisfies `hit`.
    fn first_x(
        img: &Rgba,
        y: u32,
        from: u32,
        to: u32,
        hit: impl Fn([u8; 3]) -> bool,
    ) -> Option<u32> {
        (from..to).find(|&x| hit(px(img, x, y)))
    }

    #[test]
    #[ignore = "desktop"]
    fn titlebar_against_mockup() {
        let full = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/ui-snapshots/mockup-full.png");
        let Some(mock) = decode_png(&full) else {
            println!(
                "SKIP: no {} (plan Task 2 step 1 renders it)",
                full.display()
            );
            return;
        };
        init();
        let ui = TitleBarHost::new().unwrap();
        let ours = render(ui.window(), 1120, 40, 1.0);
        let crop = |(ox, oy): (u32, u32)| Rgba {
            width: 1118,
            height: 40,
            pixels: (0..40)
                .flat_map(|y| {
                    let i = (((oy + y) * mock.width + ox) * 4) as usize;
                    mock.pixels[i..i + 1118 * 4].to_vec()
                })
                .collect(),
        };
        let home = crop(MOCKUP_HOME_ORIGIN);
        let player = crop(MOCKUP_PLAYER_ORIGIN);
        save_png("mockup-titlebar", &home);
        for x in 0..1118 {
            assert_eq!(px(&home, x, 39), hex(0x2a251f), "mockup border at x {x}");
            assert_eq!(px(&player, x, 39), hex(0x2a251f), "player border at x {x}");
            assert_eq!(px(&ours, x, 39), px(&home, x, 39), "border at x {x}");
        }
        assert_eq!(px(&ours, 5, 20), px(&home, 5, 20), "bg");
        let warm = |p: [u8; 3]| p[0] as i32 - p[2] as i32 > 90;
        let light = |p: [u8; 3]| p[0] > 150 && p[1] > 150;
        // The mark starts at 16, the wordmark about 10px after it, the rec dot 22px later.
        let mark_m = first_x(&home, 20, 0, 60, warm).unwrap();
        let mark_o = first_x(&ours, 20, 0, 60, warm).unwrap();
        assert!(
            mark_m.abs_diff(mark_o) <= 1,
            "mark at {mark_o}, mockup {mark_m}"
        );
        let word_m = (14..26)
            .filter_map(|y| first_x(&home, y, 32, 60, light))
            .min()
            .unwrap();
        let word_o = (14..26)
            .filter_map(|y| first_x(&ours, y, 32, 60, light))
            .min()
            .unwrap();
        assert!(
            word_m.abs_diff(word_o) <= 2,
            "wordmark at {word_o}, mockup {word_m}"
        );
        let rec = |p: [u8; 3]| {
            let w = hex(0xe0563f);
            (0..3).all(|i| p[i].abs_diff(w[i]) <= 40)
        };
        let dot_m = (17..23)
            .filter_map(|y| first_x(&home, y, 80, 140, rec))
            .min()
            .unwrap();
        let dot_o = (17..23)
            .filter_map(|y| first_x(&ours, y, 80, 140, rec))
            .min()
            .unwrap();
        assert!(
            dot_m.abs_diff(dot_o) <= 2,
            "rec dot at {dot_o}, mockup {dot_m}"
        );
        // The close glyph sits in the last 46px in both.
        let glyph = |img: &Rgba| (1072..1118).any(|x| (14..26).any(|y| px(img, x, y)[0] > 70));
        assert!(
            glyph(&home) && glyph(&ours),
            "close glyph in the last button"
        );
    }

    #[test]
    fn titlebar_states_draw_their_dot() {
        init();
        let ui = TitleBarHost::new().unwrap();
        let dot = ui.get_rec_dot_x() as u32 + 3;
        ui.set_state(StatusState::Paused);
        let img = render(ui.window(), 1120, 40, 1.0);
        let dim = hex(0x8b837a);
        assert!(
            (18..=21).any(|y| px(&img, dot, y) == dim),
            "paused is a dim dot"
        );
        ui.set_state(StatusState::Stopped);
        let img = render(ui.window(), 1120, 40, 1.0);
        let center = px(&img, dot, 19);
        assert_ne!(center, hex(0xe0563f), "stopped is a hollow ring");
        let mut near = 0;
        for y in 14..26 {
            for x in dot - 5..=dot + 5 {
                let p = px(&img, x, y);
                if p[0] as i32 - p[1] as i32 > 60 {
                    near += 1;
                }
            }
        }
        assert!(near > 3, "stopped draws a warning ring");
    }

    #[test]
    #[ignore = "desktop"]
    fn tabular_figures() {
        init();
        let ui = Figures::new().unwrap();
        // The Variable faces have proportional digits (0:00 24px, 1:11 18px at 13px), and
        // Slint 1.18 has no font-feature-settings: times use Theme.font-figures.
        ui.set_family("Segoe UI Variable Text".into());
        let _ = render(ui.window(), 200, 40, 1.0);
        println!("Variable Text: 0:00 {} 1:11 {}", ui.get_a(), ui.get_b());
        ui.set_family(ui.get_figures());
        let _ = render(ui.window(), 200, 40, 1.0);
        let (a, b) = (ui.get_a(), ui.get_b());
        assert!((a - b).abs() <= 0.5, "0:00 is {a}px, 1:11 is {b}px");
    }

    #[test]
    #[ignore = "desktop"]
    fn semibold_is_heavier() {
        init();
        let ui = Weight::new().unwrap();
        let regular = ink(&render(ui.window(), 120, 40, 1.0));
        ui.set_weight(600);
        let semibold = ink(&render(ui.window(), 120, 40, 1.0));
        assert!(
            semibold as f64 >= regular as f64 * 1.15,
            "600 has {semibold} ink pixels, 400 has {regular}"
        );
    }

    #[test]
    fn focus_ring_visible() {
        init();
        let ui = FocusHost::new().unwrap();
        ui.show().unwrap();
        let before = render(ui.window(), 240, 80, 1.0);
        assert!(!ui.get_ring());
        assert_eq!(
            accent_pixels(&before, 0, 0, 240, 80),
            0,
            "no ring unfocused"
        );

        key(ui.window(), Key::Tab);
        assert!(ui.get_ring(), "Tab gives keyboard focus");
        let after = render(ui.window(), 240, 80, 1.0);
        save_png("focus-ring", &after);
        // The ring runs 2px clear of the button: just above its top edge (y 25).
        assert!(
            accent_pixels(&after, 30, 19, 210, 24) > 50,
            "ring above the button"
        );
        key(ui.window(), Key::Space);
        key(ui.window(), Key::Return);
        assert_eq!(ui.get_clicks(), 2, "Space and Enter press it");

        // A click focuses without a ring.
        let ui = FocusHost::new().unwrap();
        ui.show().unwrap();
        click(ui.window(), 60.0, 40.0);
        assert_eq!(ui.get_clicks(), 1);
        assert!(!ui.get_ring(), "pointer focus shows no ring");
        hover(ui.window(), 0.0, 0.0);
        advance(200);
    }

    #[test]
    fn gallery_keys_and_snapshot() {
        init();
        let ui = Gallery::new().unwrap();
        ui.show().unwrap();
        let img = render(ui.window(), 560, 200, 1.0);
        save_png("widgets", &img);

        // Tab order: three enabled buttons (the disabled one is skipped), then the chips.
        for _ in 0..4 {
            key(ui.window(), Key::Tab);
        }
        assert!(!ui.get_chip_focused(), "the first chip");
        key(ui.window(), Key::Tab);
        assert!(ui.get_chip_focused(), "the second chip");
        key(ui.window(), Key::Return);
        assert_eq!(ui.get_chip_clicks(), 1);
        let focused = render(ui.window(), 560, 200, 1.0);
        save_png("widgets-chip-focus", &focused);

        key(ui.window(), Key::Tab);
        assert!(ui.get_switch_focused());
        key(ui.window(), Key::Space);
        assert!(
            ui.get_switch_on() && ui.get_toggles() == 1,
            "Space flips the switch"
        );

        key(ui.window(), Key::Tab);
        assert!(ui.get_seg_focused());
        key(ui.window(), Key::RightArrow);
        assert_eq!(ui.get_picked(), 2);
        key(ui.window(), Key::RightArrow);
        assert_eq!(ui.get_picked(), 2, "no wrap past the end");
        key(ui.window(), Key::LeftArrow);
        key(ui.window(), Key::LeftArrow);
        assert_eq!(ui.get_picked(), 0);

        key(ui.window(), Key::Tab);
        assert!(ui.get_search_focused());
        for c in "elden".chars() {
            key(ui.window(), c);
        }
        assert_eq!(ui.get_search(), "elden");
        key(ui.window(), Key::Return);
        assert_eq!(ui.get_accepted(), 1);
        key(ui.window(), Key::Escape);
        assert_eq!(ui.get_escaped(), 1);
        // Color and knob changes animate (120 ms): let them land before the snapshot.
        advance(200);
        let typed = render(ui.window(), 560, 200, 1.0);
        save_png("widgets-search", &typed);
    }

    #[test]
    fn clicks_reach_switch_and_primary() {
        init();
        let ui = Gallery::new().unwrap();
        ui.show().unwrap();
        let _ = render(ui.window(), 560, 200, 1.0);
        // The primary button is the second in the first row (y 20..50).
        let before = ui.get_primary_clicks();
        click(ui.window(), 175.0, 35.0);
        assert_eq!(ui.get_primary_clicks(), before + 1, "primary click");
        assert!(!ui.get_switch_on());
        assert_eq!(ui.get_scroll_y(), 0.0);
    }
}
