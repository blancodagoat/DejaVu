//! The DejaVu window: Slint on the main thread.
//!
//! The shell thread starts before the Slint loop does, so opens that arrive early wait
//! in a readiness gate instead of being lost. Nothing here may hold up the recorder: a
//! window that never starts, fails or hangs leaves the hotkey, the save and the exit
//! exactly as they were.

pub(crate) mod apps;
mod chrome;
#[cfg(test)]
mod demo;
mod glprobe;
mod home;
mod images;
mod placement;
mod player;
mod settings;
mod status;
#[cfg(test)]
mod testkit;
mod trim;
mod viewer;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dejavu_core::job_proto::{JobState, jobs_text};
use dejavu_core::log;
use dejavu_core::panic::payload_text;
use dejavu_win::com::{ComGuard, lock};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetParent, IsZoomed, SW_MAXIMIZE, SW_RESTORE, ShowWindow, WM_ENDSESSION,
    WM_NCDESTROY, WM_QUERYENDSESSION,
};

use chrome::{CaptionLayout, CaptionRects, LRect};
use windows::core::BOOL;

slint::include_modules!();

/// How long a Slint window's `WM_ENDSESSION` holds the session for the shell's
/// emergency save: the shutdown watchdog's bound.
const END_SESSION_WAIT: Duration = Duration::from_secs(10);
/// `SetWindowSubclass` id of the end-session guard.
const GUARD_ID: usize = 0x444A_5645; // "DJVE"

/// What an open shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Home,
    Clip(PathBuf),
    Settings,
    /// Settings, scrolled to the Audio section (the tray's App audio `More...`).
    SettingsAudio,
}

/// Where the Slint loop is in its life.
#[derive(Debug)]
enum Phase {
    /// The loop has not run yet; at most one open waits (the latest wins).
    Starting {
        queue: Vec<OpenTarget>,
    },
    Running,
    /// No backend could be selected: the loop never runs.
    Unavailable,
}

/// The readiness gate plus the session-long failure flag.
#[derive(Debug)]
struct Gate {
    phase: Phase,
    /// The window failed after startup (creation, show, a panic, the loop ending). Never
    /// cleared: the tray's full menu comes back instead.
    failed: bool,
}

impl Gate {
    const fn new() -> Gate {
        Gate {
            phase: Phase::Starting { queue: Vec::new() },
            failed: false,
        }
    }

    /// Queues `target` while starting; returns it for dispatch while running.
    fn route(&mut self, target: OpenTarget) -> Option<OpenTarget> {
        match &mut self.phase {
            Phase::Starting { queue } => {
                queue.clear();
                queue.push(target);
                None
            }
            Phase::Running if !self.failed => Some(target),
            _ => None,
        }
    }

    /// The loop runs: the queued open, if any, is handed back once.
    fn run(&mut self) -> Option<OpenTarget> {
        match std::mem::replace(&mut self.phase, Phase::Running) {
            Phase::Starting { mut queue } => queue.pop(),
            other => {
                self.phase = other;
                None
            }
        }
    }

    /// No backend: drops the queue. Returns how many opens were dropped.
    fn give_up(&mut self) -> usize {
        match std::mem::replace(&mut self.phase, Phase::Unavailable) {
            Phase::Starting { queue } => queue.len(),
            _ => 0,
        }
    }

    fn available(&self) -> bool {
        matches!(self.phase, Phase::Running) && !self.failed
    }

    /// No open will ever show a window this session.
    fn dead(&self) -> bool {
        matches!(self.phase, Phase::Unavailable) || self.failed
    }

    #[cfg(test)]
    fn queue(&self) -> &[OpenTarget] {
        match &self.phase {
            Phase::Starting { queue } => queue,
            _ => &[],
        }
    }
}

/// Never held across a Slint or window call: any thread may take it, briefly.
static GATE: Mutex<Gate> = Mutex::new(Gate::new());
/// "window unavailable: event loop not running" is logged once.
static LOOP_GONE_LOGGED: AtomicBool = AtomicBool::new(false);
/// The title bar's live status, started with the window and active only while it shows.
static FEED: OnceLock<status::StatusFeed> = OnceLock::new();

thread_local! {
    // Main thread only.
    /// The window, created on the first open and kept for the life of the process.
    static WINDOW: RefCell<Option<AppWindow>> = const { RefCell::new(None) };
    /// The test stall hook has fired.
    static STALLED: Cell<bool> = const { Cell::new(false) };
    /// The title bar geometry the chrome's hit test reads.
    static CAPTION: RefCell<Option<Arc<CaptionRects>>> = const { RefCell::new(None) };
    /// The HWND the chrome is installed on, 0 before the first show.
    static CHROME_HWND: Cell<isize> = const { Cell::new(0) };
    /// The library home, made with the window.
    static HOME: RefCell<Option<home::HomeView>> = const { RefCell::new(None) };
    /// The player view, made with the window.
    static PLAYER: RefCell<Option<player::PlayerController>> = const { RefCell::new(None) };
    /// The screenshot viewer, made with the window.
    static VIEWER: RefCell<Option<viewer::ViewerController>> = const { RefCell::new(None) };
    /// The settings page, made with the window.
    static SETTINGS: RefCell<Option<settings::SettingsView>> = const { RefCell::new(None) };
    /// The library's latest snapshot, for opening a clip by path.
    static LAST_SNAP: RefCell<Option<Arc<crate::library::Snapshot>>> = const { RefCell::new(None) };
    /// A clip key asked for before the snapshot that lists it arrived.
    static PENDING_CLIP: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The soak's re-open timers (`DEJAVU_TEST_OPEN_EVERY_S`), kept for the session.
    static TEST_TIMERS: RefCell<Vec<slint::Timer>> = const { RefCell::new(Vec::new()) };
    /// The job updates on their way to the views, at most four a second per clip.
    static JOB_FEED: RefCell<status::Coalesce<JobUpdate>> =
        RefCell::new(status::Coalesce::new(status::JOB_GAP));
    /// Fires when the next held job update falls due.
    static JOB_FLUSH: slint::Timer = slint::Timer::default();
    /// Every clip's shown job state (never `Queued`), so views made later start current.
    static JOB_STATES: RefCell<HashMap<String, JobState>> = RefCell::new(HashMap::new());
    /// The jobs link was clicked: the settings page opens at the shrink row.
    static SCROLL_TO_SHRINK: Cell<bool> = const { Cell::new(false) };
    static SCROLL_TO_AUDIO: Cell<bool> = const { Cell::new(false) };
}

/// One update for the views: a clip's job state, or the service's whole for the title
/// bar (`queued`, the running job's state).
#[derive(Debug, Clone)]
enum JobUpdate {
    Clip(Option<JobState>),
    Overall(u32, Option<JobState>),
}

/// `JOB_FEED`'s key for the service's whole; clip keys are file names, never empty.
const OVERALL: &str = "";

/// True only while the loop runs and the window has not failed. Read live, every time.
pub fn available() -> bool {
    read_gate(Gate::available)
}

/// No open will show a window this session: no backend, or the window failed. Read
/// live, every time: the tray picks its menu shape from it on each open.
pub fn unavailable() -> bool {
    read_gate(Gate::dead)
}

#[cfg(not(test))]
fn read_gate(f: impl FnOnce(&Gate) -> bool) -> bool {
    f(&lock(&GATE))
}

#[cfg(test)]
thread_local! {
    /// A test's own gate, so a test can fail "the window" without touching the
    /// process-wide gate other tests read.
    static TEST_GATE: RefCell<Option<Gate>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn read_gate(f: impl Fn(&Gate) -> bool) -> bool {
    TEST_GATE
        .with(|g| g.borrow().as_ref().map(&f))
        .unwrap_or_else(|| f(&lock(&GATE)))
}

/// Tests: this thread reads its own gate from now on, starting (`running` false) or
/// with the loop running.
#[cfg(test)]
pub fn override_gate_for_test(running: bool) {
    let mut gate = Gate::new();
    if running {
        gate.run();
    }
    TEST_GATE.with(|g| *g.borrow_mut() = Some(gate));
}

/// Tests: the window fails after startup, as a failed show or an ended loop marks it.
#[cfg(test)]
pub fn mark_failed_for_test() {
    TEST_GATE.with(|g| {
        if let Some(gate) = g.borrow_mut().as_mut() {
            gate.failed = true;
        }
    });
}

#[cfg(test)]
pub fn clear_gate_override_for_test() {
    TEST_GATE.with(|g| *g.borrow_mut() = None);
}

/// Shows the window from any thread: creates it on first use, restores it if
/// minimized and brings it forward. Before the loop runs the open waits in the gate;
/// once the window is unavailable it does nothing. Never blocks.
pub fn request_open(target: OpenTarget) {
    // Out of the lock before the hop: `invoke_from_event_loop` takes Slint's own locks.
    let Some(target) = lock(&GATE).route(target) else {
        return;
    };
    if slint::invoke_from_event_loop(move || open_now(target)).is_err() {
        fail_quietly();
    }
}

/// The exit's first step: the window goes away at once instead of sitting live and
/// clickable through an emergency save. Fire and forget; nothing waits on the loop.
pub fn hide_for_exit() {
    if !available() {
        return;
    }
    let _ = slint::invoke_from_event_loop(|| {
        // The exit's hide is not the user's: the placement stays as last written.
        placement::freeze();
        let window = WINDOW.with(|w| w.borrow().as_ref().map(ComponentHandle::clone_strong));
        if let Some(w) = window {
            let _ = w.hide();
        }
        status_active(false);
    });
}

/// The loop is gone under a running process: later opens fall back to the tray.
fn fail_quietly() {
    lock(&GATE).failed = true;
    if !LOOP_GONE_LOGGED.swap(true, Ordering::SeqCst) {
        log::write("window unavailable: event loop not running");
    }
}

fn fail(message: &str) {
    lock(&GATE).failed = true;
    log::write(message);
}

/// The main thread's whole life after startup. The shell thread normally ends the
/// process first; if the loop cannot start or ends, the recorder keeps running and
/// this thread waits for the shell.
pub fn run_main(shell: JoinHandle<()>) -> ! {
    // Both the main thread and the shell thread are STA.
    let _com = ComGuard::sta();

    let reason = match select_backend() {
        Err(e) => {
            log::write(&format!("window unavailable: {e}"));
            let dropped = lock(&GATE).give_up();
            if dropped > 0 {
                log::write("window open dropped: no window this session");
            }
            None
        }
        Ok(()) => {
            // Runs as the loop's first callback: from here on, opens go straight in.
            let queued = slint::invoke_from_event_loop(loop_started);
            Some(match queued {
                Err(e) => format!("{e}"),
                Ok(()) => {
                    // Not `panic::contained`: the hook would skip the panic and log
                    // only its payload, with no location or backtrace.
                    let ran = catch_unwind(AssertUnwindSafe(slint::run_event_loop_until_quit));
                    match ran {
                        Ok(Ok(())) => "the loop returned".to_string(),
                        Ok(Err(e)) => format!("{e}"),
                        Err(payload) => format!("a panic: {}", payload_text(&*payload)),
                    }
                }
            })
        }
    };
    if let Some(reason) = reason {
        lock(&GATE).failed = true;
        log::write(&format!("window loop ended: {reason}"));
    }
    let _ = shell.join();
    std::process::exit(0)
}

/// winit with femtovg when OpenGL really works here, else the software renderer.
fn select_backend() -> Result<(), String> {
    let gl = match glprobe::probe() {
        Ok(()) => true,
        Err(e) => {
            log::write(&format!(
                "opengl probe failed: {e}; using the software renderer"
            ));
            false
        }
    };
    let pick = |renderer: &str| {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name(renderer.into())
            .select()
    };
    if gl {
        match pick("femtovg") {
            Ok(()) => return Ok(()),
            Err(e) => log::write(&format!(
                "femtovg unavailable: {e}; using the software renderer"
            )),
        }
    }
    pick("software").map_err(|e| e.to_string())
}

/// The loop's first callback.
fn loop_started() {
    let queued = lock(&GATE).run();
    // winit's hidden event-target window gets WM_ENDSESSION too.
    guard_thread_windows();
    start_jobs();
    if let Some(target) = queued {
        open_now(target);
    }
    start_test_reopen();
}

/// Main thread. A failure marks the window failed for the session; it never unwinds
/// into the loop.
fn open_now(target: OpenTarget) {
    if lock(&GATE).failed {
        return;
    }
    match catch_unwind(AssertUnwindSafe(|| show(target))) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => fail(&format!("window failed: {e}")),
        Err(payload) => fail(&format!("window failed: {}", payload_text(&*payload))),
    }
}

fn show(target: OpenTarget) -> Result<(), String> {
    let (window, created) = WINDOW.with(|w| -> Result<_, String> {
        let mut w = w.borrow_mut();
        if let Some(existing) = w.as_ref() {
            return Ok((existing.clone_strong(), false));
        }
        let made = AppWindow::new().map_err(|e| e.to_string())?;
        if !fluent_icons_installed() {
            made.global::<Theme>()
                .set_font_icon("Segoe MDL2 Assets".into());
        }
        count_frames_for_test(&made);
        // Close and Alt+F4 hide; recording never stops.
        made.window().on_close_requested(|| {
            home_hidden();
            status_active(false);
            slint::CloseRequestResponse::HideWindow
        });
        wire_title_bar(&made);
        PLAYER.with(|p| *p.borrow_mut() = Some(player::PlayerController::new(&made)));
        VIEWER.with(|v| *v.borrow_mut() = Some(viewer::ViewerController::new(&made)));
        start_home(&made);
        start_settings(&made);
        start_status();
        start_jobs();
        *w = Some(made.clone_strong());
        Ok((made, true))
    })?;
    let no_activate = test_no_activate();
    if created && no_activate {
        // Tests: shown, but far off-screen so the desktop never changes under the user.
        window
            .window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    } else if created {
        // Where it was last time, so the first frame already shows there; the chrome
        // then fits size and monitor exactly (`placement::apply`).
        if let Some((x, y)) = placement::first_position() {
            window
                .window()
                .set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    if fail_first_show_for_test() {
        return Err("test: the first show fails".into());
    }
    // Outside the borrow: show pumps messages.
    window.show().map_err(|e| e.to_string())?;
    if window.window().is_minimized() {
        window.window().set_minimized(false);
    }
    after_shown(window, no_activate, 0);
    status_active(true);
    with_player(|p| p.shown_changed(true));
    match target {
        OpenTarget::Clip(path) => open_clip(&path),
        OpenTarget::Settings => show_settings(),
        OpenTarget::SettingsAudio => show_settings_at_audio(),
        OpenTarget::Home => {}
    }
    // Clips added or removed in Explorer since the last look; cheap with a warm cache.
    if let Some(lib) = crate::library::global() {
        lib.rescan();
    }
    stall_for_test();
    Ok(())
}

/// Segoe Fluent Icons ships with Windows 11; Windows 10 has Segoe MDL2 Assets, which
/// holds the same caption and navigation code points.
fn fluent_icons_installed() -> bool {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(windir)
        .join("Fonts")
        .join("SegoeIcons.ttf")
        .is_file()
}

/// How long `after_shown` keeps looking for the native window.
const HWND_TRIES: u32 = 200;
const HWND_RETRY: Duration = Duration::from_millis(10);

/// winit creates the native window on a later turn of the loop, not inside `show`, so
/// the end-session guard and the foreground switch wait for its HWND (about 2 s at most).
fn after_shown(window: AppWindow, no_activate: bool, attempt: u32) {
    match hwnd_of(&window) {
        Some(hwnd) => {
            if CHROME_HWND.with(|c| c.replace(hwnd.0 as isize)) == 0 {
                keep_out_of_clips(hwnd);
                let rects = caption_rects();
                update_caption(&window);
                chrome::install(hwnd.0 as isize, rects);
                window.set_window_maximized(unsafe { IsZoomed(hwnd) }.as_bool());
                let saved = placement::load();
                if !no_activate {
                    placement::apply(hwnd, &saved);
                }
            }
            guard_end_session(hwnd);
            // The surface waits for a parent HWND; the layout may be settled already.
            with_player(player::PlayerController::refresh_layout);
            if !no_activate {
                bring_forward(hwnd);
            }
        }
        None if attempt < HWND_TRIES => {
            slint::Timer::single_shot(HWND_RETRY, move || {
                after_shown(window, no_activate, attempt + 1)
            });
        }
        None => log::write("window has no HWND; the end-session guard is missing"),
    }
}

/// The title bar's buttons and the geometry feed for the chrome's hit test.
fn wire_title_bar(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.on_minimize_clicked(move || {
        if let Some(ui) = weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });
    let weak = ui.as_weak();
    ui.on_maximize_clicked(move || {
        if let Some(hwnd) = weak.upgrade().as_ref().and_then(hwnd_of) {
            toggle_maximized(hwnd);
        }
    });
    let weak = ui.as_weak();
    ui.on_close_clicked(move || {
        if let Some(ui) = weak.upgrade() {
            hide_as_user(&ui);
        }
    });
    // Back, Esc and Alt+Left all end here (app.slint `leave-view`).
    ui.on_back_clicked(|| {
        with_player(player::PlayerController::leave);
        with_viewer(viewer::ViewerController::leave);
    });
    ui.on_save_clicked(|| {
        if let Some(link) = crate::ui::link() {
            link.request_save();
        }
    });
    ui.on_jobs_clicked(|| jobs_clicked(request_open));
    let weak = ui.as_weak();
    ui.on_caption_geom_changed(move || {
        if let Some(ui) = weak.upgrade() {
            update_caption(&ui);
        }
    });
}

/// The title bar's jobs link: Settings, opened at the shrink row. Navigation only.
fn jobs_clicked(open: impl Fn(OpenTarget)) {
    SCROLL_TO_SHRINK.with(|s| s.set(true));
    open(OpenTarget::Settings);
}

/// Main thread: the settings page scrolled so the shrink row shows.
fn scroll_to_shrink(ui: &AppWindow) {
    let max = (ui.get_settings_content_height() - ui.get_settings_visible_height()).max(0.0);
    let y = (ui.get_settings_shrink_y() - 24.0).clamp(0.0, max);
    ui.global::<SettingsVm>().set_viewport_y(-y);
}

/// `DEJAVU_TEST_TRACE_JOBS=1` (test hooks only): every change of a shown jobs text is
/// logged as `test: <what> job "<text>"` (`what` is `title` for the title bar,
/// `card <key>` for a card), so an exe test can follow what the window shows.
/// Main thread.
pub(crate) fn trace_job(what: &str, text: &str) {
    thread_local! {
        static ON: bool = crate::ui::test_hooks_enabled()
            && std::env::var_os("DEJAVU_TEST_TRACE_JOBS").is_some_and(|v| v == "1");
        static SHOWN: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    }
    if !ON.with(|on| *on) {
        return;
    }
    let changed = SHOWN.with(|m| {
        m.borrow_mut()
            .insert(what.to_owned(), text.to_owned())
            .as_deref()
            != Some(text)
    });
    if changed {
        log::write(&format!("test: {what} job \"{text}\""));
    }
}

/// The job service's events, once it runs. They arrive on the jobs thread and hop to
/// the loop; a loop that is gone drops them. Main thread; again once the window is made
/// (the service may start after the loop).
fn start_jobs() {
    if let Some(j) = crate::jobs::global() {
        j.set_listener(Some(Arc::new(|ev| {
            let _ = slint::invoke_from_event_loop(move || job_event(ev));
        })));
    }
}

/// Main thread: one job event, applied now or held until its clip's gap has passed.
fn job_event(ev: crate::jobs::JobEvent) {
    use crate::jobs::JobEvent;
    let (key, update) = match ev {
        JobEvent::Shrink { key, state } => (key, JobUpdate::Clip(state)),
        JobEvent::Overall { queued, state, .. } => {
            (OVERALL.to_owned(), JobUpdate::Overall(queued, state))
        }
        // The Settings stats line counts it.
        JobEvent::Replaced { .. } => {
            with_settings(settings::SettingsView::refresh);
            return;
        }
    };
    let ready = JOB_FEED.with(|f| f.borrow_mut().offer(&key, update, Instant::now()));
    if let Some(u) = ready {
        apply_job(&key, u);
    }
    arm_job_flush();
}

/// Main thread: the flush timer, set for the next held update unless it already runs.
fn arm_job_flush() {
    let Some(at) = JOB_FEED.with(|f| f.borrow().next_due()) else {
        return;
    };
    JOB_FLUSH.with(|t| {
        if !t.running() {
            let wait = at.saturating_duration_since(Instant::now());
            t.start(slint::TimerMode::SingleShot, wait, flush_jobs);
        }
    });
}

fn flush_jobs() {
    let due = JOB_FEED.with(|f| f.borrow_mut().due(Instant::now()));
    for (key, u) in due {
        apply_job(&key, u);
    }
    arm_job_flush();
}

/// Main thread: one update into the views and the title bar.
fn apply_job(key: &str, u: JobUpdate) {
    match u {
        JobUpdate::Clip(state) => {
            let shown = state.filter(|s| *s != JobState::Queued);
            JOB_STATES.with(|m| {
                let mut m = m.borrow_mut();
                match &shown {
                    Some(s) => m.insert(key.to_owned(), s.clone()),
                    None => m.remove(key),
                };
            });
            with_home(|h| h.set_job(key, shown.as_ref()));
            with_player(|p| p.set_job(key, shown.as_ref()));
        }
        JobUpdate::Overall(queued, state) => {
            let text = jobs_text(queued, state.as_ref());
            let running = matches!(state, Some(JobState::Running { .. }));
            status::set_jobs(text.clone(), running);
            if let Some(ui) = current_window() {
                status::apply_jobs(&ui, &text, running);
            }
        }
    }
}

/// Every clip's job state the views should show now.
fn job_states() -> Vec<(String, JobState)> {
    JOB_STATES.with(|m| {
        m.borrow()
            .iter()
            .map(|(k, s)| (k.clone(), s.clone()))
            .collect()
    })
}

/// The home view and the library's events. Events arrive on the library thread and hop
/// to the loop; a loop that is gone drops them.
fn start_home(ui: &AppWindow) {
    let mut view = home::HomeView::new(ui);
    let mut player_jobs = Vec::new();
    for (key, s) in job_states() {
        view.set_job(&key, Some(&s));
        player_jobs.push((key, s));
    }
    with_player(|p| {
        for (key, s) in &player_jobs {
            p.set_job(key, Some(s));
        }
    });
    HOME.with(|h| *h.borrow_mut() = Some(view));
    if let Some(lib) = crate::library::global() {
        lib.set_listener(Some(Arc::new(|ev| {
            let _ = slint::invoke_from_event_loop(move || library_event(ev));
        })));
    }
}

/// The settings page, and the shell's settings hook that keeps it current. The hook
/// runs on the shell thread and only hops to the loop.
fn start_settings(ui: &AppWindow) {
    let view = settings::SettingsView::new(ui);
    SETTINGS.with(|s| *s.borrow_mut() = Some(view));
    crate::ui::settings_changed_hook(Arc::new(|| {
        let _ = slint::invoke_from_event_loop(|| {
            if current_window().is_some_and(|w| w.get_view() == 2) {
                with_settings(settings::SettingsView::refresh);
            }
        });
    }));
}

/// Main thread. Skipped when the view is busy (a re-entrant call from inside it).
fn with_settings(f: impl FnOnce(&settings::SettingsView)) {
    SETTINGS.with(|s| {
        if let Ok(s) = s.try_borrow()
            && let Some(view) = s.as_ref()
        {
            f(view);
        }
    });
}

/// Main thread: the settings page replaces the main area; the rail stays. A clip that
/// was playing is let go first.
pub(crate) fn show_settings() {
    with_player(player::PlayerController::leave);
    with_viewer(viewer::ViewerController::leave);
    with_settings(settings::SettingsView::opened);
    let scroll = SCROLL_TO_SHRINK.with(|s| s.replace(false));
    let audio = SCROLL_TO_AUDIO.with(|s| s.replace(false));
    if let Some(ui) = current_window() {
        ui.set_view(2);
        if scroll {
            scroll_to_shrink(&ui);
        } else if audio {
            scroll_to_audio(&ui);
        }
    }
}

/// Main thread: the settings page, scrolled so the Audio section shows (the tray's App
/// audio `More...`). Navigation only.
pub(crate) fn show_settings_at_audio() {
    SCROLL_TO_AUDIO.with(|s| s.set(true));
    show_settings();
}

/// Main thread: the settings page scrolled so the Audio section's heading is on top.
fn scroll_to_audio(ui: &AppWindow) {
    let max = (ui.get_settings_content_height() - ui.get_settings_visible_height()).max(0.0);
    let y = (ui.get_settings_audio_y() - 8.0).clamp(0.0, max);
    ui.global::<SettingsVm>().set_viewport_y(-y);
}

/// Main thread: one library event for the home, the player and the settings page.
fn library_event(ev: crate::library::LibEvent) {
    if let crate::library::LibEvent::Snapshot(snap) = &ev {
        LAST_SNAP.with(|s| *s.borrow_mut() = Some(snap.clone()));
        with_settings(|s| s.set_games(&snap.games));
    }
    with_viewer(|v| v.on_lib_event(&ev));
    // The player lists, steps through and plays clips only.
    let clip_ev = match &ev {
        crate::library::LibEvent::Snapshot(snap) => {
            crate::library::LibEvent::Snapshot(clips_only(snap))
        }
        other => other.clone(),
    };
    with_player(|p| p.on_lib_event(&clip_ev));
    let is_snap = matches!(ev, crate::library::LibEvent::Snapshot(_));
    with_home(|h| h.on_event(ev));
    if is_snap && let Some(key) = PENDING_CLIP.with(|p| p.borrow_mut().take()) {
        open_key(&key);
    }
}

/// Main thread: opens the clip at `path` in the player, now or once the library lists it.
pub(crate) fn open_clip(path: &std::path::Path) {
    let Some(name) = path.file_name() else {
        return;
    };
    open_key(&dejavu_core::library_store::clip_key(
        &name.to_string_lossy(),
    ));
}

fn open_key(key: &str) {
    let snap = LAST_SNAP.with(|s| s.borrow().clone());
    let listed = snap.as_ref().and_then(|s| {
        s.clips
            .iter()
            .find(|c| dejavu_core::library_store::clip_key(&c.file_name) == key)
            .map(|c| c.shot)
    });
    match (snap, listed) {
        (Some(snap), Some(true)) => {
            with_player(player::PlayerController::leave);
            let mut scope = (dejavu_core::library::Filter::All, String::new());
            with_home(|h| scope = h.scope());
            with_viewer(|v| {
                v.set_scope(scope.0, scope.1);
                v.open(key, &snap);
            });
        }
        (Some(snap), Some(false)) => {
            with_viewer(viewer::ViewerController::leave);
            let clips = clips_only(&snap);
            with_player(|p| p.open(key, &clips));
            player::test_hooks::opened();
        }
        _ => PENDING_CLIP.with(|p| *p.borrow_mut() = Some(key.to_string())),
    }
}

/// `snap` without its screenshots: the same `Arc` when it has none.
fn clips_only(snap: &Arc<crate::library::Snapshot>) -> Arc<crate::library::Snapshot> {
    if !snap.clips.iter().any(|c| c.shot) {
        return snap.clone();
    }
    let mut s = crate::library::Snapshot::clone(snap);
    s.clips.retain(|c| !c.shot);
    Arc::new(s)
}

/// Main thread. Skipped when the view is busy (a re-entrant call from inside it).
fn with_viewer(f: impl FnOnce(&mut viewer::ViewerController)) {
    VIEWER.with(|v| {
        if let Ok(mut v) = v.try_borrow_mut()
            && let Some(view) = v.as_mut()
        {
            f(view);
        }
    });
}

/// Main thread. Skipped when the view is busy (a re-entrant call from inside it).
fn with_player(f: impl FnOnce(&mut player::PlayerController)) {
    PLAYER.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut()
            && let Some(view) = p.as_mut()
        {
            f(view);
        }
    });
}

/// From the chrome: the DPI changed. The well's logical rect may not move, so the
/// surface is placed again at the new scale.
fn dpi_changed() {
    let _ = slint::invoke_from_event_loop(|| with_player(player::PlayerController::refresh_layout));
}

/// The status feed, once: its readings hop to the loop and land in the title bar. With
/// no shell link (it is set before the loop can open a window) the bar stays idle.
fn start_status() {
    let Some(link) = crate::ui::link() else {
        return;
    };
    let _ = FEED.get_or_init(|| {
        status::StatusFeed::start(link, |vm| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = current_window() {
                    status::apply(&ui, &status::with_current_jobs(vm));
                }
            });
        })
    });
}

/// The feed runs only while the window is visible and not minimized. Any thread.
fn status_active(on: bool) {
    if let Some(feed) = FEED.get() {
        feed.set_active(on);
    }
}

/// From the chrome: the window was minimized (`false`), or restored or maximized while
/// visible (`true`).
fn shown_changed(on: bool) {
    status_active(on);
    // Through the loop: the chrome may run inside a Slint call.
    let _ = slint::invoke_from_event_loop(move || with_player(|p| p.shown_changed(on)));
}

/// Main thread. Skipped when the view is busy (a re-entrant call from inside it).
fn with_home(f: impl FnOnce(&mut home::HomeView)) {
    HOME.with(|h| {
        if let Ok(mut h) = h.try_borrow_mut()
            && let Some(view) = h.as_mut()
        {
            f(view);
        }
    });
}

/// The title bar's close button: hidden, as the user hides it.
fn hide_as_user(ui: &AppWindow) {
    let _ = ui.hide();
    home_hidden();
    status_active(false);
}

/// The window was hidden by the user: "New" chips are spent.
fn home_hidden() {
    with_home(home::HomeView::window_hidden);
    // A hidden window plays nothing: the player lets the clip go and the next open
    // starts at home.
    with_player(player::PlayerController::window_hidden);
    with_viewer(viewer::ViewerController::window_hidden);
    if let Some(ui) = current_window()
        && ui.get_view() == 2
    {
        ui.invoke_go_home();
    }
}

fn toggle_maximized(hwnd: HWND) {
    unsafe {
        let zoomed = IsZoomed(hwnd).as_bool();
        let _ = ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
    }
}

fn caption_rects() -> Arc<CaptionRects> {
    CAPTION.with(|c| c.borrow_mut().get_or_insert_with(Arc::default).clone())
}

/// The bar's geometry as the hit test wants it.
fn caption_layout(g: &CaptionGeom) -> CaptionLayout {
    let full = |x: f32, w: f32| LRect::new(x, 0.0, w, g.height);
    CaptionLayout {
        drag: full(0.0, g.width),
        min: full(g.min_x, g.button_width),
        max: full(g.max_x, g.button_width),
        close: full(g.close_x, g.button_width),
        controls: vec![
            full(g.back_x, g.back_width),
            full(g.save_x, g.save_width),
            full(g.jobs_x, g.jobs_width),
        ],
    }
}

fn update_caption(ui: &AppWindow) {
    caption_rects().set(caption_layout(&ui.get_caption_geom()));
}

/// From the chrome: the pointer moved on or off the maximize button.
fn caption_hover_changed(on: bool) {
    // Through the loop: the chrome may run inside a Slint call.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = current_window() {
            ui.set_caption_hover(on);
        }
    });
}

/// From the chrome: the window was maximized or restored.
fn maximized_changed(maximized: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = current_window() {
            ui.set_window_maximized(maximized);
        }
    });
}

/// Main thread. The borrow ends before the caller touches the window.
fn current_window() -> Option<AppWindow> {
    WINDOW.with(|w| {
        w.try_borrow()
            .ok()
            .and_then(|w| w.as_ref().map(ComponentHandle::clone_strong))
    })
}

/// `DEJAVU_TEST_OPEN=home|<clip path>` (test hooks only): the exe tests open the
/// window at startup without a focus-taking second launch.
pub fn test_open() -> Option<OpenTarget> {
    if !crate::ui::test_hooks_enabled() {
        return None;
    }
    let v = std::env::var_os("DEJAVU_TEST_OPEN")?;
    if v.is_empty() {
        None
    } else if v == "home" {
        Some(OpenTarget::Home)
    } else {
        Some(OpenTarget::Clip(PathBuf::from(v)))
    }
}

/// A positive whole number of seconds, for `DEJAVU_TEST_OPEN_EVERY_S`.
fn every_secs(v: Option<&str>) -> Option<u64> {
    v?.trim().parse::<u64>().ok().filter(|n| *n > 0)
}

/// The soak's trim period for a re-open every `n` s: one and a half re-opens (Home
/// every 2 min, the trim every 3 min), never as often as the re-open itself.
fn trim_period(n: u64) -> u64 {
    (n * 3 / 2).max(n + 1)
}

/// `DEJAVU_TEST_OPEN_EVERY_S=<n>` (test hooks only, the soak): every `n` s the window
/// is closed as the close button does it and opened on Home again (with
/// `DEJAVU_TEST_NOACTIVATE=1`, never taking the foreground). With `DEJAVU_TEST_TRIM=1`
/// and `DEJAVU_TEST_OPEN=<clip>`, that clip is also opened again every
/// `trim_period(n)` s, so the trim hook writes a new trim each time. Main thread.
fn start_test_reopen() {
    if !crate::ui::test_hooks_enabled() {
        return;
    }
    let Some(n) = every_secs(std::env::var("DEJAVU_TEST_OPEN_EVERY_S").ok().as_deref()) else {
        return;
    };
    let home = slint::Timer::default();
    home.start(slint::TimerMode::Repeated, Duration::from_secs(n), || {
        log::write("test: re-opening home");
        if let Some(ui) = current_window() {
            hide_as_user(&ui);
        }
        open_now(OpenTarget::Home);
    });
    let mut timers = vec![home];
    if player::test_hooks::trim_wanted()
        && let Some(OpenTarget::Clip(path)) = test_open()
    {
        let clip = slint::Timer::default();
        clip.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(trim_period(n)),
            move || {
                log::write("test: re-opening the clip");
                // A clip already open would not read its keyframes again.
                with_player(player::PlayerController::leave);
                open_now(OpenTarget::Clip(path.clone()));
            },
        );
        timers.push(clip);
    }
    TEST_TIMERS.with(|t| t.borrow_mut().extend(timers));
}

/// Frames the window has drawn, for the idle test (`DEJAVU_TEST_OPEN=home`).
static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `DEJAVU_TEST_OPEN=home` (test hooks only): counts `AfterRendering` and logs
/// `test: frames <n>` whenever the count changed, checked four times a second off the
/// Slint thread, so an idle window that never redraws logs nothing new.
fn count_frames_for_test(ui: &AppWindow) {
    if !crate::ui::test_hooks_enabled()
        || std::env::var_os("DEJAVU_TEST_OPEN").is_none_or(|v| v != "home")
    {
        return;
    }
    let set = ui.window().set_rendering_notifier(|state, _| {
        if matches!(state, slint::RenderingState::AfterRendering) {
            FRAMES.fetch_add(1, Ordering::Relaxed);
        }
    });
    if let Err(e) = set {
        log::write(&format!("test: frames not counted ({e})"));
        return;
    }
    let _ = std::thread::Builder::new()
        .name("DejaVu test frames".into())
        .spawn(|| {
            let mut last = 0;
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let n = FRAMES.load(Ordering::Relaxed);
                if n != last {
                    last = n;
                    log::write(&format!("test: frames {n}"));
                }
            }
        });
}

/// The window's HWND, once it has one (after the first show).
fn hwnd_of(window: &AppWindow) -> Option<HWND> {
    let handle = window.window().window_handle();
    let raw = handle.window_handle().ok()?.as_raw();
    match raw {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// What the window's display affinity is: `WDA_EXCLUDEFROMCAPTURE`, so neither the window
/// nor the player's child surface (part of the same top-level window) reaches a clip or a
/// screen share (owner answer C4). Only a test build reads `DEJAVU_TEST_AFFINITY=none`, which
/// leaves the window capturable so the exe test has a control pass.
fn display_affinity(test_hooks: bool, test_env: Option<&str>) -> u32 {
    const WDA_NONE: u32 = 0;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;
    if test_hooks && test_env == Some("none") {
        WDA_NONE
    } else {
        WDA_EXCLUDEFROMCAPTURE
    }
}

/// Sets the affinity as soon as the native window exists, before the chrome and the
/// foreground switch. A failure (Windows before 10 2004) is logged once; the window still works.
/// The hotkey dialog uses it too (the indicator sets its own in `indicator.rs`).
pub(crate) fn keep_out_of_clips(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WINDOW_DISPLAY_AFFINITY,
    };
    static LOGGED: AtomicBool = AtomicBool::new(false);
    let env = std::env::var("DEJAVU_TEST_AFFINITY").ok();
    let affinity = display_affinity(crate::ui::test_hooks_enabled(), env.as_deref());
    if let Err(e) = unsafe { SetWindowDisplayAffinity(hwnd, WINDOW_DISPLAY_AFFINITY(affinity)) }
        && !LOGGED.swap(true, Ordering::SeqCst)
    {
        log::write(&format!(
            "window: could not keep the window out of clips: {e}"
        ));
    }
}

fn bring_forward(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{BringWindowToTop, SetForegroundWindow};
    unsafe {
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Exe tests set `DEJAVU_TEST_NOACTIVATE=1` so the window never takes the foreground.
/// Test hooks only: a shipped release build has none.
fn test_no_activate() -> bool {
    crate::ui::test_hooks_enabled()
        && std::env::var_os("DEJAVU_TEST_NOACTIVATE").is_some_and(|v| v == "1")
}

/// `DEJAVU_TEST_FAIL_WINDOW=1` (test hooks only): the first `show` returns an error,
/// as a GL context failure at first show would, so the exe tests can prove the tray
/// notices a window that fails after startup. True once.
fn fail_first_show_for_test() -> bool {
    static FIRED: AtomicBool = AtomicBool::new(false);
    crate::ui::test_hooks_enabled()
        && std::env::var_os("DEJAVU_TEST_FAIL_WINDOW").is_some_and(|v| v == "1")
        && !FIRED.swap(true, Ordering::SeqCst)
}

/// `DEJAVU_TEST_STALL_UI_MS` (test hooks only): once the window is open, the Slint
/// thread is kept busy that long, to prove a hung window never delays a save.
fn stall_for_test() {
    if !crate::ui::test_hooks_enabled() || STALLED.with(|s| s.replace(true)) {
        return;
    }
    let Some(ms) = std::env::var("DEJAVU_TEST_STALL_UI_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let _ = slint::invoke_from_event_loop(move || {
        log::write(&format!("test: stalling the window for {ms} ms"));
        std::thread::sleep(Duration::from_millis(ms));
    });
}

/// Subclasses every top-level window the calling (main) thread owns.
fn guard_thread_windows() {
    unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> BOOL {
        if unsafe { GetParent(hwnd) }.is_err() {
            guard_end_session(hwnd);
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(each), LPARAM(0));
    }
}

/// Windows sends `WM_QUERYENDSESSION`/`WM_ENDSESSION` to every top-level window, so
/// the Slint thread's windows get them too, and their default handling returns at
/// once: the session could then end the process while the shell thread is still
/// writing the emergency clip. The guard answers yes to the query, and on the end
/// itself starts the shell's end-session work and holds the session until the
/// shell's teardown is done (bounded). It never calls into the recorder.
///
/// Main thread only (the window's own thread). Guarding a window twice is harmless.
pub fn guard_end_session(hwnd: HWND) {
    if !unsafe { SetWindowSubclass(hwnd, Some(end_session_proc), GUARD_ID, 0) }.as_bool() {
        log::write("end-session guard failed: a session end may not wait for the save");
    }
}

unsafe extern "system" fn end_session_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION if wparam.0 != 0 => {
            // Caught here: no panic may unwind into the system's dispatch.
            let _ = catch_unwind(|| {
                // Windows may reach this window before the shell's own, and waiting
                // alone could hold that message back: start the work there first.
                crate::ui::post_end_session();
                crate::ui::wait_teardown_done(END_SESSION_WAIT);
            });
            LRESULT(0)
        }
        WM_NCDESTROY => unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(end_session_proc), GUARD_ID);
            DefSubclassProc(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_opens_wait_and_the_latest_wins() {
        let mut gate = Gate::new();
        assert_eq!(gate.route(OpenTarget::Home), None);
        assert_eq!(gate.route(OpenTarget::Settings), None);
        assert_eq!(gate.queue(), [OpenTarget::Settings]);
        assert!(!gate.available() && !gate.dead());
    }

    #[test]
    fn running_drains_the_queue_once_then_dispatches() {
        let mut gate = Gate::new();
        gate.route(OpenTarget::Home);
        assert_eq!(gate.run(), Some(OpenTarget::Home));
        assert!(gate.queue().is_empty());
        assert_eq!(gate.run(), None, "drained once");
        assert!(gate.available());
        assert_eq!(
            gate.route(OpenTarget::Clip(PathBuf::from("a.mp4"))),
            Some(OpenTarget::Clip(PathBuf::from("a.mp4")))
        );
    }

    #[test]
    fn running_with_nothing_queued_opens_nothing() {
        let mut gate = Gate::new();
        assert_eq!(gate.run(), None);
        assert!(gate.available());
    }

    #[test]
    fn unavailable_drops_the_queue_and_ignores_later_opens() {
        let mut gate = Gate::new();
        gate.route(OpenTarget::Home);
        assert_eq!(gate.give_up(), 1);
        assert!(gate.queue().is_empty());
        assert_eq!(gate.route(OpenTarget::Home), None);
        assert_eq!(gate.run(), None, "no backend never turns into running");
        assert!(!gate.available() && gate.dead());
    }

    #[test]
    fn window_is_excluded_from_capture() {
        assert_eq!(display_affinity(false, None), 0x11);
        assert_eq!(display_affinity(true, None), 0x11);
        assert_eq!(display_affinity(true, Some("other")), 0x11);
    }

    #[test]
    fn only_a_test_build_can_lift_the_affinity() {
        assert_eq!(display_affinity(true, Some("none")), 0);
        assert_eq!(display_affinity(false, Some("none")), 0x11);
    }

    #[test]
    fn open_every_takes_whole_positive_seconds() {
        assert_eq!(every_secs(Some("120")), Some(120));
        assert_eq!(every_secs(Some(" 30 ")), Some(30));
        assert_eq!(every_secs(Some("0")), None);
        assert_eq!(every_secs(Some("-5")), None);
        assert_eq!(every_secs(Some("soon")), None);
        assert_eq!(every_secs(None), None);
    }

    #[test]
    fn the_soak_trims_every_one_and_a_half_reopens() {
        // DEJAVU_TEST_OPEN_EVERY_S=120: Home every 2 min, the trim every 3 min.
        assert_eq!(trim_period(120), 180);
        assert_eq!(trim_period(1), 2, "never faster than the re-open");
    }

    #[test]
    fn a_failed_window_stays_failed_for_the_session() {
        let mut gate = Gate::new();
        gate.run();
        gate.failed = true;
        assert!(!gate.available() && gate.dead());
        assert_eq!(gate.route(OpenTarget::Home), None);
    }
}
