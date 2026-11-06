//! The Settings page: every 1.4 tray setting, through the tray's own commands.
//!
//! Slint thread only. Nothing here decides a setting: a pick is previewed with the
//! tray's `ui::apply` so the control moves at once, then the very `Command` the tray
//! menu sends goes to the shell thread (`AppLink::run`), which restarts, saves, re-reads
//! an untrusted config and moves the indicator exactly as the menu does. When the shell
//! is done its settings hook fires and the page re-reads the live config.
//!
//! Work that can take a while never runs here: the capture list (displays and up to
//! 12 windows) is read on a worker when the page opens, and Start with Windows is read
//! by the shell's worker (schtasks can take 10 s); until it is known the row says
//! "Checking…".

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use dejavu_core::config::{self, Config, Quality};
use dejavu_core::ui::{
    BACKENDS, INDICATOR_CHOICES, display_label, indicator_choice, target_checked, window_label,
};
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use super::{
    AppWindow, AudioSettings, CaptureOption, GameSetting, RecordingSettings, SavingSettings,
    SettingsVm, StartupSettings,
};
use crate::autostart::Reading;
use crate::library::GameRow;
use crate::ui::{Command, QUALITIES, Toggle, quality_label};

/// The replays folder is cut in the middle past this many characters.
const FOLDER_CHARS: usize = 56;

/// What the page needs from the rest of the app (the shell, the library, the issue
/// report), or a fake in tests.
pub trait Host {
    fn config(&self) -> Config;
    fn fps_choices(&self) -> Vec<u32>;
    fn elevated(&self) -> bool;
    fn window_target(&self) -> isize;
    fn checking_updates(&self) -> bool;
    fn startup(&self) -> Option<Reading>;
    /// Asks for a fresh Start with Windows reading; it arrives through the hook.
    fn refresh_startup(&self);
    /// Starts reading the displays and windows; the answer comes to `capture_listed`.
    fn list_capture(&self);
    /// One tray command on the shell thread, owned by the window.
    fn run(&self, cmd: Command);
    fn rename_game(&self, key: String, name: Option<String>);
    fn report_problem(&self);
    /// A game icon already decoded for the rail.
    fn icon(&self, path: &Path) -> Option<Image>;
}

/// The live host: `AppLink`, the library and the issue report.
struct Live {
    ui: slint::Weak<AppWindow>,
}

impl Live {
    fn owner(&self) -> Option<isize> {
        self.ui
            .upgrade()
            .as_ref()
            .and_then(super::hwnd_of)
            .map(|h| h.0 as isize)
    }
}

impl Host for Live {
    fn config(&self) -> Config {
        crate::ui::link()
            .map(|l| l.config())
            .unwrap_or_else(|| Config::defaults(dejavu_win::paths::default_save_root()))
    }

    fn fps_choices(&self) -> Vec<u32> {
        crate::ui::link()
            .map(|l| l.fps_choices())
            .unwrap_or_else(|| config::build_fps_choices(60))
    }

    fn elevated(&self) -> bool {
        crate::ui::link().is_some_and(|l| l.elevated())
    }

    fn window_target(&self) -> isize {
        crate::ui::link().map_or(0, |l| l.window_target())
    }

    fn checking_updates(&self) -> bool {
        crate::ui::link().is_some_and(|l| l.checking_updates())
    }

    fn startup(&self) -> Option<Reading> {
        crate::ui::link().and_then(|l| l.starts_with_windows())
    }

    fn refresh_startup(&self) {
        if let Some(l) = crate::ui::link() {
            l.refresh_startup();
        }
    }

    fn list_capture(&self) {
        dejavu_win::com::spawn_mta("DejaVu settings capture", || {
            // No display list is not fatal (auto still works), and the window list is a
            // convenience: a failure in either leaves the rest.
            let displays =
                std::panic::catch_unwind(dejavu_win::native::list_displays).unwrap_or_default();
            let windows = std::panic::catch_unwind(|| {
                dejavu_win::native::list_windows(crate::ui::CAPTURE_WINDOWS)
            })
            .unwrap_or_default();
            let _ = slint::invoke_from_event_loop(move || {
                super::with_settings(|s| s.capture_listed(displays, windows));
            });
        });
    }

    fn run(&self, cmd: Command) {
        if let Some(l) = crate::ui::link() {
            l.run(cmd, self.owner());
        }
    }

    fn rename_game(&self, key: String, name: Option<String>) {
        if let Some(lib) = crate::library::global() {
            lib.rename_game(key, name);
        }
    }

    fn report_problem(&self) {
        crate::issue::open("Report from Settings");
    }

    fn icon(&self, path: &Path) -> Option<Image> {
        let mut out = None;
        super::with_home(|h| out = h.icon(path));
        out
    }
}

/// One line of the capture list and what picking it does.
#[derive(Debug, Clone, PartialEq)]
enum Line {
    Auto,
    /// GDI device name, label.
    Display(String, String),
    /// The "Windows" heading.
    Header,
    /// Window handle, label.
    Window(isize, String),
}

impl Line {
    fn label(&self) -> &str {
        match self {
            Line::Auto => "Auto (active display)",
            Line::Display(_, l) | Line::Window(_, l) => l,
            Line::Header => "Windows",
        }
    }

    fn command(&self) -> Option<Command> {
        match self {
            Line::Auto => Some(Command::CaptureAuto),
            Line::Display(d, _) => Some(Command::CaptureDisplay(d.clone())),
            Line::Window(h, _) => Some(Command::CaptureWindow(*h)),
            Line::Header => None,
        }
    }

    fn checked(&self, target: &str, window: isize) -> bool {
        let on_displays = window == 0;
        match self {
            Line::Auto => target_checked(on_displays, target, "auto"),
            Line::Display(d, _) => target_checked(on_displays, target, d),
            Line::Window(h, _) => window == *h,
            Line::Header => false,
        }
    }
}

/// The tray labels escape `&` for menus; the window shows the text as it is.
fn unmenu(s: String) -> String {
    s.replace("&&", "&")
}

/// The capture list: auto, each display, then the windows under their heading.
fn capture_lines(displays: &[(String, String)], windows: &[(isize, String)]) -> Vec<Line> {
    let mut out = vec![Line::Auto];
    out.extend(displays.iter().map(|(friendly, device)| {
        Line::Display(device.clone(), unmenu(display_label(friendly, device)))
    }));
    if !windows.is_empty() {
        out.push(Line::Header);
    }
    out.extend(
        windows
            .iter()
            .map(|(h, title)| Line::Window(*h, unmenu(window_label(title)))),
    );
    out
}

/// `path` cut in the middle with an ellipsis when it is longer than `max` characters:
/// the drive and the last folders both stay readable.
pub fn middle_ellipsis(path: &str, max: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max || max < 5 {
        return path.to_string();
    }
    let keep = max - 1;
    let head = keep * 2 / 5;
    let tail = keep - head;
    let mut s: String = chars[..head].iter().collect();
    s.push('\u{2026}');
    s.extend(&chars[chars.len() - tail..]);
    s
}

/// The command a segmented pick, a switch or a choice index stands for; `None` for an
/// index outside the choices.
pub fn pick_command(kind: Pick, i: i32, fps: &[u32]) -> Option<Command> {
    let i = usize::try_from(i).ok()?;
    Some(match kind {
        Pick::Buffer => Command::BufferMinutes(*config::BUFFER_CHOICES.get(i)?),
        Pick::Quality => Command::Quality(*QUALITIES.get(i)?),
        Pick::Fps => Command::Fps(*fps.get(i)?),
        Pick::Backend => Command::Backend(BACKENDS.get(i)?),
        Pick::Toggle => Command::Toggle(*Toggle::ALL.get(i)?),
        Pick::Indicator => Command::Indicator(INDICATOR_CHOICES.get(i)?),
    })
}

/// Which control a pick came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Buffer,
    Quality,
    Fps,
    Backend,
    Toggle,
    Indicator,
}

struct Inner {
    ui: slint::Weak<AppWindow>,
    host: Rc<dyn Host>,
    config: Config,
    fps: Vec<u32>,
    elevated: bool,
    window: isize,
    lines: Vec<Line>,
    displays: Vec<(String, String)>,
    windows_loading: bool,
    startup: Option<Reading>,
    /// After a click on Start with Windows: the switch shows `!on` until a reading
    /// newer than this `seq` arrives.
    startup_wait: Option<(u64, bool)>,
    checking: bool,
    games: Vec<GameRow>,
}

/// The settings page's Rust side; the window keeps one for its life.
pub struct SettingsView {
    inner: Rc<RefCell<Inner>>,
}

impl SettingsView {
    pub fn new(window: &AppWindow) -> SettingsView {
        let host = Rc::new(Live {
            ui: window.as_weak(),
        });
        SettingsView::with_host(window, host)
    }

    pub fn with_host(window: &AppWindow, host: Rc<dyn Host>) -> SettingsView {
        let config = host.config();
        let inner = Rc::new(RefCell::new(Inner {
            ui: window.as_weak(),
            fps: host.fps_choices(),
            elevated: host.elevated(),
            window: host.window_target(),
            config,
            host,
            lines: vec![Line::Auto],
            displays: Vec::new(),
            windows_loading: false,
            startup: None,
            startup_wait: None,
            checking: false,
            games: Vec::new(),
        }));
        let view = SettingsView { inner };
        view.wire(&window.global::<SettingsVm>());
        window
            .global::<SettingsVm>()
            .set_version(env!("CARGO_PKG_VERSION").into());
        view.inner.borrow_mut().reread();
        view.render();
        view
    }

    fn wire(&self, vm: &SettingsVm<'_>) {
        let pick = |kind: Pick| {
            let w = Rc::downgrade(&self.inner);
            move |i: i32| {
                if let Some(inner) = w.upgrade() {
                    let cmd = {
                        let i_ = inner.borrow();
                        pick_command(kind, i, &i_.fps)
                    };
                    if let Some(cmd) = cmd {
                        run_previewed(&inner, cmd);
                    }
                }
            }
        };
        vm.on_pick_buffer(pick(Pick::Buffer));
        vm.on_pick_quality(pick(Pick::Quality));
        vm.on_pick_fps(pick(Pick::Fps));
        vm.on_pick_backend(pick(Pick::Backend));
        vm.on_toggle(pick(Pick::Toggle));
        vm.on_pick_indicator(pick(Pick::Indicator));

        let w = Rc::downgrade(&self.inner);
        vm.on_pick_capture(move |i| {
            let Some(inner) = w.upgrade() else { return };
            let line = usize::try_from(i)
                .ok()
                .and_then(|i| inner.borrow().lines.get(i).cloned());
            if let Some(cmd) = line.and_then(|l| l.command()) {
                run_previewed(&inner, cmd);
            }
        });

        let simple = |cmd: Command| {
            let w = Rc::downgrade(&self.inner);
            move || {
                if let Some(inner) = w.upgrade() {
                    run_previewed(&inner, cmd.clone());
                }
            }
        };
        vm.on_check_updates(simple(Command::CheckUpdates));
        vm.on_toggle_startup(simple(Command::StartWithWindows));
        vm.on_change_hotkey(simple(Command::ChangeHotkey));
        vm.on_restart_admin(simple(Command::RestartAsAdmin));
        vm.on_open_folder(simple(Command::OpenFolder));
        vm.on_change_folder(simple(Command::ChangeFolder));

        let w = Rc::downgrade(&self.inner);
        vm.on_rename_game(move |key, name| {
            if let Some(inner) = w.upgrade() {
                let name = name.trim().to_string();
                rename(&inner, key.to_string(), (!name.is_empty()).then_some(name));
            }
        });
        let w = Rc::downgrade(&self.inner);
        vm.on_reset_game(move |key| {
            if let Some(inner) = w.upgrade() {
                rename(&inner, key.to_string(), None);
            }
        });
        let w = Rc::downgrade(&self.inner);
        vm.on_report_problem(move || {
            let host = w.upgrade().map(|i| i.borrow().host.clone());
            if let Some(host) = host {
                host.report_problem();
            }
        });
    }

    /// The page is about to show: fresh values, and the slow reads start.
    pub fn opened(&self) {
        let host = {
            let mut i = self.inner.borrow_mut();
            i.reread();
            i.windows_loading = true;
            i.host.clone()
        };
        self.render();
        host.list_capture();
        host.refresh_startup();
    }

    /// From the shell's settings hook (through the loop): the live values again.
    pub fn refresh(&self) {
        self.inner.borrow_mut().reread();
        self.render();
    }

    /// The worker read the displays and windows.
    pub fn capture_listed(&self, displays: Vec<(String, String)>, windows: Vec<(isize, String)>) {
        {
            let mut i = self.inner.borrow_mut();
            i.lines = capture_lines(&displays, &windows);
            i.displays = displays;
            i.windows_loading = false;
        }
        self.render();
    }

    /// A new library snapshot: the Games rows follow it.
    pub fn set_games(&self, games: &[GameRow]) {
        self.inner.borrow_mut().games = games.to_vec();
        self.render();
    }

    fn render(&self) {
        let i = self.inner.borrow();
        i.render();
    }
}

/// Previews `cmd` on the page's copy of the config, shows it, then hands the command to
/// the shell. The borrow ends before the host is called.
fn run_previewed(inner: &Rc<RefCell<Inner>>, cmd: Command) {
    let host = {
        let mut i = inner.borrow_mut();
        i.preview(&cmd);
        i.render();
        i.host.clone()
    };
    host.run(cmd);
}

fn rename(inner: &Rc<RefCell<Inner>>, key: String, name: Option<String>) {
    let host = {
        let mut i = inner.borrow_mut();
        if let Some(g) = i.games.iter_mut().find(|g| g.key == key) {
            match &name {
                Some(n) => {
                    if g.renamed_from.is_none() {
                        g.renamed_from = Some(g.name.clone());
                    }
                    g.name = n.clone();
                }
                None => {
                    if let Some(d) = g.renamed_from.take() {
                        g.name = d;
                    }
                }
            }
        }
        i.render();
        i.host.clone()
    };
    host.rename_game(key, name);
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        v.into_iter().map(SharedString::from).collect::<Vec<_>>(),
    ))
}

impl Inner {
    /// The live values from the host.
    fn reread(&mut self) {
        self.config = self.host.config();
        self.window = self.host.window_target();
        self.checking = self.host.checking_updates();
        let reading = self.host.startup();
        if let Some(r) = reading {
            self.startup = Some(r);
            if self.startup_wait.is_some_and(|(seq, _)| r.seq > seq) {
                self.startup_wait = None;
            }
        }
    }

    /// What the page shows right after `cmd`, before the shell has run it: the tray's
    /// own `apply` for a setting, the target for a capture pick.
    fn preview(&mut self, cmd: &Command) {
        match cmd {
            Command::CaptureAuto => {
                self.config.capture_target = "auto".into();
                self.window = 0;
            }
            Command::CaptureDisplay(d) => {
                self.config.capture_target = d.clone();
                self.window = 0;
            }
            Command::CaptureWindow(h) => self.window = *h,
            Command::StartWithWindows => {
                let shown = self.startup_on();
                if let Some(on) = shown {
                    let seq = self.startup.map_or(0, |r| r.seq);
                    self.startup_wait = Some((seq, !on));
                }
            }
            Command::CheckUpdates => self.checking = true,
            cmd => {
                crate::ui::apply(cmd, &mut self.config);
            }
        }
    }

    /// The Start with Windows state shown: a pending click's, else the newest reading.
    fn startup_on(&self) -> Option<bool> {
        match self.startup_wait {
            Some((_, on)) => Some(on),
            None => self.startup.map(|r| r.enabled),
        }
    }

    fn render(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let vm = ui.global::<SettingsVm>();
        let c = &self.config;

        let capture: Vec<CaptureOption> = self
            .lines
            .iter()
            .map(|l| CaptureOption {
                label: ss(l.label()),
                header: *l == Line::Header,
                checked: l.checked(&c.capture_target, self.window),
            })
            .collect();
        let mut quality: Vec<String> = QUALITIES.iter().map(|&q| quality_label(q)).collect();
        let quality_selected = match QUALITIES.iter().position(|&q| q == c.quality) {
            Some(i) => i as i32,
            None => {
                let n = match c.quality {
                    Quality::Other(n) => n.to_string(),
                    q => quality_label(q),
                };
                quality.push(format!("Custom ({n})"));
                QUALITIES.len() as i32
            }
        };
        let position = |v: &[u32], x: u32| v.iter().position(|&y| y == x).map_or(-1, |i| i as i32);
        vm.set_recording(RecordingSettings {
            capture: ModelRc::new(VecModel::from(capture)),
            windows_loading: self.windows_loading,
            buffer: position(&config::BUFFER_CHOICES, c.buffer_minutes),
            quality: strings(quality),
            quality_selected,
            quality_pickable: QUALITIES.len() as i32,
            fps: strings(self.fps.iter().map(|f| f.to_string())),
            fps_selected: position(&self.fps, c.fps),
            backend: BACKENDS
                .iter()
                .position(|&b| b == c.capture_backend)
                .map_or(0, |i| i as i32),
        });
        vm.set_audio(AudioSettings {
            system_audio: Toggle::SystemAudio.get(c),
            microphone: Toggle::Microphone.get(c),
            keep_discord_out: Toggle::KeepDiscordOut.get(c),
            app_audio_only: Toggle::AppAudioOnly.get(c),
        });
        let folder = c.save_root.to_string_lossy().into_owned();
        let choice = indicator_choice(c.show_indicator, &c.indicator_style);
        vm.set_saving(SavingSettings {
            keys: strings(c.save_hotkey.to_string().split('+').map(str::to_owned)),
            save_sound: Toggle::SaveSound.get(c),
            indicator: INDICATOR_CHOICES
                .iter()
                .position(|&s| s == choice)
                .map_or(0, |i| i as i32),
            folder: ss(middle_ellipsis(&folder, FOLDER_CHARS)),
            folder_full: ss(&folder),
        });
        let on = self.startup_on();
        vm.set_startup(StartupSettings {
            known: on.is_some(),
            on: on.unwrap_or(false),
            notify: Toggle::UpdateNotify.get(c),
            checking: self.checking,
        });
        // Hotkeys are not delivered while an elevated window has focus; running elevated
        // ourselves is the only bypass Windows allows, and an elevated app needs no row.
        vm.set_admin_visible(!self.elevated);
        let games: Vec<GameSetting> = self
            .games
            .iter()
            .map(|g| {
                let icon = g.icon.as_deref().and_then(|p| self.host.icon(p));
                GameSetting {
                    key: ss(&g.key),
                    name: ss(&g.name),
                    detected: ss(g.renamed_from.as_deref().unwrap_or_default()),
                    renamed: g.renamed_from.is_some(),
                    has_icon: icon.is_some(),
                    icon: icon.unwrap_or_default(),
                }
            })
            .collect();
        vm.set_games(ModelRc::new(VecModel::from(games)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::testkit::{advance, init, key, px, render, save_png};
    use slint::platform::Key;
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;

    const BG: [u8; 3] = [0x12, 0x10, 0x0e];
    const BORDER: [u8; 3] = [0x2a, 0x25, 0x1f];
    const ACCENT: [u8; 3] = [0xe0, 0x91, 0x3f];

    #[derive(Default)]
    struct Fake {
        config: RefCell<Option<Config>>,
        elevated: bool,
        window: Cell<isize>,
        startup: Cell<Option<Reading>>,
        ran: RefCell<Vec<Command>>,
        renamed: RefCell<Vec<(String, Option<String>)>>,
        listed: Cell<u32>,
        startup_reads: Cell<u32>,
        reports: Cell<u32>,
    }

    impl Fake {
        fn cfg() -> Config {
            let mut c = Config::defaults(PathBuf::from(
                r"C:\Users\Player\Videos\DejaVu\a folder name long enough to be cut in the middle",
            ));
            c.capture_target = r"\\.\DISPLAY1".into();
            c
        }
    }

    impl Host for Fake {
        fn config(&self) -> Config {
            self.config.borrow().clone().unwrap_or_else(Fake::cfg)
        }
        fn fps_choices(&self) -> Vec<u32> {
            vec![30, 60, 90, 120, 144]
        }
        fn elevated(&self) -> bool {
            self.elevated
        }
        fn window_target(&self) -> isize {
            self.window.get()
        }
        fn checking_updates(&self) -> bool {
            false
        }
        fn startup(&self) -> Option<Reading> {
            self.startup.get()
        }
        fn refresh_startup(&self) {
            self.startup_reads.set(self.startup_reads.get() + 1);
        }
        fn list_capture(&self) {
            self.listed.set(self.listed.get() + 1);
        }
        fn run(&self, cmd: Command) {
            self.ran.borrow_mut().push(cmd);
        }
        fn rename_game(&self, key: String, name: Option<String>) {
            self.renamed.borrow_mut().push((key, name));
        }
        fn report_problem(&self) {
            self.reports.set(self.reports.get() + 1);
        }
        fn icon(&self, _: &Path) -> Option<Image> {
            None
        }
    }

    struct Rig {
        ui: AppWindow,
        view: SettingsView,
        host: Rc<Fake>,
    }

    fn games() -> Vec<GameRow> {
        vec![
            GameRow {
                key: "eldenring".into(),
                name: "Elden Ring".into(),
                count: 5,
                icon: None,
                renamed_from: Some("ELDEN RING".into()),
            },
            GameRow {
                key: "valorant".into(),
                name: "VALORANT".into(),
                count: 2,
                icon: None,
                renamed_from: None,
            },
        ]
    }

    fn rig_with(host: Fake) -> Rig {
        init();
        let ui = AppWindow::new().unwrap();
        ui.set_status_state(super::super::StatusState::Buffering);
        ui.set_status_text("Buffering".into());
        ui.set_status_detail("14:32 of 15:00".into());
        ui.set_save_label("Save last 15 min".into());
        ui.set_keys(strings(["Alt".to_string(), "F10".to_string()]));
        ui.show().unwrap();
        let host = Rc::new(host);
        let view = SettingsView::with_host(&ui, host.clone());
        view.opened();
        view.capture_listed(
            vec![
                ("DELL U2723QE".into(), r"\\.\DISPLAY1".into()),
                ("LG ULTRAGEAR".into(), r"\\.\DISPLAY2".into()),
            ],
            vec![
                (0x1234, "ELDEN RING\u{2122}".into()),
                (0x5678, "Discord".into()),
            ],
        );
        host.startup.set(Some(Reading {
            seq: 1,
            enabled: true,
        }));
        view.refresh();
        view.set_games(&games());
        ui.set_view(2);
        Rig { ui, view, host }
    }

    fn rig() -> Rig {
        rig_with(Fake::default())
    }

    fn shot(r: &Rig) -> dejavu_win::imaging::Rgba {
        let _ = render(r.ui.window(), 1120, 680, 1.0);
        advance(200);
        render(r.ui.window(), 1120, 680, 1.0)
    }

    #[test]
    fn middle_ellipsis_keeps_both_ends() {
        assert_eq!(middle_ellipsis(r"C:\V\DejaVu", 56), r"C:\V\DejaVu");
        let long = r"D:\Recordings\Games\Clips\2026\Some very long folder name\DejaVu";
        let cut = middle_ellipsis(long, 30);
        assert_eq!(cut.chars().count(), 30);
        assert!(
            cut.starts_with(r"D:\Recordin") && cut.ends_with(r"name\DejaVu"),
            "{cut}"
        );
        assert!(cut.contains('\u{2026}'));
    }

    #[test]
    fn picks_are_the_tray_commands() {
        let fps = [30, 60, 120];
        assert_eq!(
            pick_command(Pick::Buffer, 4, &fps),
            Some(Command::BufferMinutes(25))
        );
        assert_eq!(
            pick_command(Pick::Quality, 0, &fps),
            Some(Command::Quality(Quality::Low))
        );
        assert_eq!(
            pick_command(Pick::Quality, 3, &fps),
            None,
            "Custom is never picked"
        );
        assert_eq!(pick_command(Pick::Fps, 2, &fps), Some(Command::Fps(120)));
        assert_eq!(
            pick_command(Pick::Backend, 1, &fps),
            Some(Command::Backend("duplication"))
        );
        assert_eq!(
            pick_command(Pick::Toggle, 2, &fps),
            Some(Command::Toggle(Toggle::KeepDiscordOut))
        );
        assert_eq!(
            pick_command(Pick::Indicator, 2, &fps),
            Some(Command::Indicator("App icon"))
        );
        assert_eq!(pick_command(Pick::Buffer, -1, &fps), None);
    }

    #[test]
    fn capture_lines_label_and_check_like_the_tray() {
        let lines = capture_lines(
            &[("Q&A Monitor".into(), r"\\.\DISPLAY1".into())],
            &[(7, "Tom & Jerry".into())],
        );
        assert_eq!(
            lines.iter().map(Line::label).collect::<Vec<_>>(),
            [
                "Auto (active display)",
                r"Q&A Monitor (\\.\DISPLAY1)",
                "Windows",
                "Tom & Jerry"
            ]
        );
        assert!(lines[1].checked(r"\\.\DISPLAY1", 0));
        assert!(
            !lines[1].checked(r"\\.\DISPLAY1", 7),
            "a pinned window wins"
        );
        assert!(lines[3].checked("auto", 7));
        assert_eq!(lines[2].command(), None);
        assert_eq!(lines[3].command(), Some(Command::CaptureWindow(7)));
        assert!(capture_lines(&[], &[]).iter().all(|l| *l != Line::Header));
    }

    #[test]
    fn a_pick_shows_at_once_then_runs_the_tray_command() {
        let r = rig();
        let vm = r.ui.global::<SettingsVm>();
        assert_eq!(r.host.listed.get(), 1, "the capture list is read on open");
        assert_eq!(r.host.startup_reads.get(), 1);
        assert_eq!(vm.get_recording().quality_selected, 2, "High");
        vm.invoke_pick_quality(0);
        assert_eq!(
            vm.get_recording().quality_selected,
            0,
            "shown before the shell ran it"
        );
        vm.invoke_toggle(4);
        assert!(!vm.get_saving().save_sound);
        vm.invoke_pick_capture(4);
        let rec = vm.get_recording();
        let checked: Vec<bool> = (0..slint::Model::row_count(&rec.capture))
            .map(|i| slint::Model::row_data(&rec.capture, i).unwrap().checked)
            .collect();
        assert_eq!(checked, [false, false, false, false, true, false]);
        vm.invoke_pick_capture(3);
        assert_eq!(
            r.host.ran.borrow().as_slice(),
            [
                Command::Quality(Quality::Low),
                Command::Toggle(Toggle::SaveSound),
                Command::CaptureWindow(0x1234),
            ],
            "the heading line runs nothing"
        );
        // The shell's answer (through the hook) is the truth again.
        r.view.refresh();
        assert_eq!(vm.get_recording().quality_selected, 2);
    }

    #[test]
    fn start_with_windows_waits_for_a_newer_reading() {
        let r = rig();
        let vm = r.ui.global::<SettingsVm>();
        assert!(vm.get_startup().known && vm.get_startup().on);
        vm.invoke_toggle_startup();
        assert!(!vm.get_startup().on, "the click shows at once");
        // The hook right after the command still has the old reading: no flicker back.
        r.view.refresh();
        assert!(!vm.get_startup().on);
        r.host.startup.set(Some(Reading {
            seq: 2,
            enabled: false,
        }));
        r.view.refresh();
        assert!(!vm.get_startup().on);
        assert_eq!(r.host.ran.borrow().as_slice(), [Command::StartWithWindows]);
    }

    #[test]
    fn unknown_startup_reads_checking() {
        init();
        let ui = AppWindow::new().unwrap();
        let view = SettingsView::with_host(&ui, Rc::new(Fake::default()));
        view.opened();
        assert!(!ui.global::<SettingsVm>().get_startup().known);
    }

    #[test]
    fn custom_quality_is_shown_not_picked() {
        let host = Fake::default();
        let mut c = Fake::cfg();
        c.quality = Quality::Other(25);
        *host.config.borrow_mut() = Some(c);
        let r = rig_with(host);
        let rec = r.ui.global::<SettingsVm>().get_recording();
        assert_eq!(rec.quality_selected, 3);
        assert_eq!(
            slint::Model::row_data(&rec.quality, 3).unwrap().as_str(),
            "Custom (25)"
        );
        assert_eq!(rec.quality_pickable, 3);
    }

    #[test]
    fn games_rename_and_reset() {
        let r = rig();
        let vm = r.ui.global::<SettingsVm>();
        vm.invoke_rename_game("valorant".into(), "  Valorant  ".into());
        vm.invoke_reset_game("eldenring".into());
        vm.invoke_rename_game("valorant".into(), "   ".into());
        assert_eq!(
            r.host.renamed.borrow().as_slice(),
            [
                ("valorant".to_string(), Some("Valorant".to_string())),
                ("eldenring".to_string(), None),
                ("valorant".to_string(), None),
            ]
        );
        vm.invoke_report_problem();
        assert_eq!(r.host.reports.get(), 1);
    }

    #[test]
    fn settings_renders() {
        let r = rig();
        let img = shot(&r);
        save_png("settings", &img);
        // The rail stays, Settings current; the page sits on bg.
        for y in (60..660).step_by(20) {
            assert_eq!(px(&img, 199, y), BORDER, "rail border at y {y}");
        }
        assert_eq!(px(&img, 1000, 70), BG, "page bg");
        // Accent appears only on switches that are on (the one accent moment).
        let accent = (200..1120)
            .flat_map(|x| (40..680).map(move |y| (x, y)))
            .filter(|&(x, y)| px(&img, x, y) == ACCENT)
            .count();
        assert!(accent == 0 || accent > 20, "accent pixels {accent}");

        // The bottom: Games and About.
        let content = r.ui.get_settings_content_height();
        let visible = r.ui.get_settings_visible_height();
        assert!(content > visible, "the page scrolls: {content} > {visible}");
        // The middle: Audio, Saving, Startup and updates.
        r.ui.global::<SettingsVm>().set_viewport_y(-480.0);
        let middle = shot(&r);
        save_png("settings-middle", &middle);
        r.ui.global::<SettingsVm>()
            .set_viewport_y(-(content - visible));
        let bottom = shot(&r);
        save_png("settings-scrolled", &bottom);
        assert_eq!(px(&bottom, 1000, 70), BG);
    }

    #[test]
    fn hidden_admin_row_when_elevated() {
        let shown = rig();
        assert!(shown.ui.global::<SettingsVm>().get_admin_visible());
        let content_with = {
            let _ = shot(&shown);
            shown.ui.get_settings_content_height()
        };
        let r = rig_with(Fake {
            elevated: true,
            ..Fake::default()
        });
        assert!(!r.ui.global::<SettingsVm>().get_admin_visible());
        let _ = shot(&r);
        assert!(
            r.ui.get_settings_content_height() < content_with - 40.0,
            "the section and its row are gone"
        );
        // Tab never stops on the hidden button.
        let w = r.ui.window();
        let mut seen = Vec::new();
        for _ in 0..40 {
            key(w, Key::Tab);
            seen.push(r.ui.get_settings_focus_id());
        }
        assert!(!seen.contains(&18), "{seen:?}");
        assert!(seen.contains(&17) && seen.contains(&20), "{seen:?}");
    }

    #[test]
    fn keyboard_operates_every_control() {
        let r = rig();
        let _ = shot(&r);
        let w = r.ui.window();
        assert!(
            r.ui.get_settings_start_focused(),
            "the page takes focus on open"
        );
        // Tab order: every control in visual order, the games in between.
        let mut order = Vec::new();
        let mut games = Vec::new();
        for _ in 0..24 {
            key(w, Key::Tab);
            let id = r.ui.get_settings_focus_id();
            if id != 0 {
                if order.last() != Some(&id) {
                    order.push(id);
                }
            } else {
                games.push(r.ui.get_settings_game_focus().to_string());
            }
            if id == 20 {
                // The page scrolls the focused control into view.
                assert!(r.ui.global::<SettingsVm>().get_viewport_y() < -500.0);
                break;
            }
        }
        assert_eq!(
            order,
            (1..=18).chain([20]).collect::<Vec<_>>(),
            "games {games:?}"
        );
        assert_eq!(
            games,
            ["name eldenring", "reset eldenring", "name valorant"],
            "then the games"
        );

        // Back to the start; each kind of control answers its keys.
        let r = rig();
        let _ = shot(&r);
        let w = r.ui.window();
        let vm = r.ui.global::<SettingsVm>();
        key(w, Key::Tab);
        assert_eq!(r.ui.get_settings_focus_id(), 1);
        key(w, Key::DownArrow);
        key(w, Key::DownArrow);
        save_png("settings-focus", &shot(&r));
        key(w, Key::Space);
        key(w, Key::Tab);
        key(w, Key::RightArrow);
        key(w, Key::Tab);
        key(w, Key::LeftArrow);
        for _ in 0..3 {
            key(w, Key::Tab);
        }
        assert_eq!(r.ui.get_settings_focus_id(), 6);
        key(w, Key::Space);
        for _ in 0..4 {
            key(w, Key::Tab);
        }
        assert_eq!(r.ui.get_settings_focus_id(), 10);
        key(w, Key::Return);
        assert_eq!(
            r.host.ran.borrow().as_slice(),
            [
                Command::CaptureDisplay(r"\\.\DISPLAY2".into()),
                Command::BufferMinutes(10),
                Command::Quality(Quality::Medium),
                Command::Toggle(Toggle::SystemAudio),
                Command::ChangeHotkey,
            ]
        );
        assert!(!vm.get_audio().system_audio);
        // Esc leaves for the grid.
        key(w, Key::Escape);
        assert_eq!(r.ui.get_view(), 0);
    }
}
