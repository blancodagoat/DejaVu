//! The shell thread: a hidden top-level window, the tray icon, cross-thread posts, the
//! app wiring and the exit sequence (Program.cs `Main` after the handlers, TrayContext
//! and the SystemTheme plumbing).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use dejavu_core::apps::{AppState, DiscordState};
use dejavu_core::audio_devices::DeviceChoice;
use dejavu_core::config::{self, Config, GameProfileCfg, HdrPref, Quality};
use dejavu_core::exit::{ExitReason, names_the_game};
use dejavu_core::hotkey::HotkeyBinding;
use dejavu_core::log;
use dejavu_core::naming::UNKNOWN;
use dejavu_core::panic::payload_text;
use dejavu_core::text::fit_utf16;
use dejavu_core::ui::{
    BACKENDS, BalloonState, Click, INDICATOR_CHOICES, apply_indicator_choice, backend_label,
    display_label, indicator_choice, target_checked, tray_tip, window_label,
};
use dejavu_core::version;
use dejavu_win::buffer::{BufferStatus, ReplayBuffer, StartParams};
use dejavu_win::com::{ComGuard, lock, spawn_mta};
use dejavu_win::{native, paths, shellops};
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThreadId, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_NONE, NIIF_NOSOUND,
    NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFY_ICON_INFOTIP_FLAGS,
    NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CheckMenuItem, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DeleteMenu, DestroyMenu, DestroyWindow, DispatchMessageW, EnableMenuItem,
    GetCursorPos, GetMenuItemCount, GetMenuItemID, GetMessageW, HMENU, MB_ICONWARNING, MB_OK,
    MENUITEMINFOW, MF_BYCOMMAND, MF_BYPOSITION, MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MFT_RADIOCHECK, MFT_STRING, MIIM_FTYPE, MSG,
    MSGFLT_ALLOW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SPI_SETWORKAREA, SW_SHOWNORMAL, SetForegroundWindow,
    SetMenuDefaultItem, SetMenuItemInfoW, SetTimer, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DISPLAYCHANGE,
    WM_ENDSESSION, WM_INITMENUPOPUP, WM_LBUTTONDBLCLK, WM_MBUTTONDBLCLK, WM_NULL,
    WM_QUERYENDSESSION, WM_RBUTTONDBLCLK, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE,
    WM_THEMECHANGED, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCSTR, PCWSTR, Result, w};

use crate::hotkeys::{HotkeyThread, Press, Signal};
use crate::indicator::Indicator;
use crate::jobs::{self, JobService};
use crate::library::{self, Library, LibraryPaths, RootWatch};
use crate::single_instance::Instance;
use crate::update::Notifier;
use crate::window::{self, OpenTarget};
use crate::{autostart, chime, elevation, hotkey_dialog, issue, theme, update};

/// A queued `post`: runs `f` on the shell thread.
const WM_APP_POST: u32 = WM_APP + 30;
/// The tray icon's callback message.
const WM_APP_TRAY: u32 = WM_APP + 31;
/// Test hooks only: `wParam` is a tray menu id, run as a pick from the tray menu (what
/// `show_menu` does after `TrackPopupMenuEx`), so an exe test can choose tray Exit
/// without opening the menu. Ignored in shipped builds.
const WM_APP_TEST_MENU_PICK: u32 = WM_APP + 32;
const TRAY_ID: u32 = 1;
const ID_EXIT: u32 = 1;
const ID_SAVE: u32 = 2;
const ID_PAUSE: u32 = 3;
/// How long a screenshot pressed during a save waits for the engine to come back.
const SHOT_WAIT_FOR_SAVE: Duration = Duration::from_secs(5);
const WATCHDOG: Duration = Duration::from_secs(10);
/// The pulse that re-syncs the pause UI with the buffer's real state.
const PULSE_TIMER: usize = 1;
const PULSE_MS: u32 = 5000;
const BALLOON_MS: u32 = 4000;
/// 1.4's ReplayBuffer default segment length.
const SEGMENT_SECONDS: u32 = 60;
const STARTUP_RECOVERY: Duration = Duration::from_secs(30);

// The shell's NOTIFYICONDATAW limits, less the terminating NUL (deviation 6).
const TITLE_UNITS: usize = 63;
const TEXT_UNITS: usize = 255;
const TIP_UNITS: usize = 127;

type Job = Box<dyn FnOnce() + Send>;
/// A pending update balloon's click action.
type Update = Box<dyn FnOnce()>;

/// The shell window, 0 while none exists. Stored as `isize`: `HWND` is not `Send`.
static SHELL_HWND: AtomicIsize = AtomicIsize::new(0);
static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// The first instance's mutex ownership, kept for the life of the process.
static INSTANCE: OnceLock<Instance> = OnceLock::new();
/// A manual "Check for updates" is running; its menu item is disabled meanwhile.
static CHECKING: AtomicBool = AtomicBool::new(false);
/// The newest Start with Windows reading, for the window: its `seq` shifted left by two,
/// over 1 for off or 2 for on; 0 before the first reading.
static STARTUP_STATE: AtomicU64 = AtomicU64::new(0);
/// Why the message loop is ending; the first request wins. `None` when it ended with
/// nobody asking (a failed `GetMessage`), which saves nothing.
static EXIT_REASON: Mutex<Option<ExitReason>> = Mutex::new(None);
/// The exit sequence has run (or is running): the session end and the loop's end
/// both lead to it.
static TORN_DOWN: AtomicBool = AtomicBool::new(false);
/// The thread running the exit sequence, so a re-entered session end on that same
/// thread (a sent message during a wait inside it) never waits on itself.
static TEARDOWN_THREAD: AtomicU32 = AtomicU32::new(0);
/// The exit sequence has finished (after the emergency save).
static TEARDOWN_FINISHED: AtomicBool = AtomicBool::new(false);
/// `teardown_done`'s manual-reset event; 0 until first asked for, or if it failed.
static TEARDOWN_DONE: OnceLock<isize> = OnceLock::new();
/// Any-thread mirror of `LAST_GAME`'s name; empty when no game has been seen.
static LAST_GAME_KEY: Mutex<String> = Mutex::new(String::new());
/// The shutdown block reason Windows shows while an emergency save holds up a
/// shutdown, restart or sign-out.
const SAVING_REASON: PCWSTR = w!("Saving your replay");

thread_local! {
    // All shell-thread state: only the shell thread reads or writes these.
    /// The taskbar shade the tray icon was last drawn for.
    static LIGHT: Cell<bool> = const { Cell::new(true) };
    /// The tray tooltip currently shown.
    static TIP: Cell<&'static str> = const { Cell::new("DejaVu") };
    /// The buffer state the pause item was last synced to.
    static RUNNING: Cell<bool> = const { Cell::new(true) };
    static BALLOON: RefCell<BalloonState<Update>> = RefCell::new(BalloonState::default());
    static LAST_SAVED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// "Start with Windows" as last read off the UI thread. Unchecked until the first
    /// read lands, as 1.4's item was.
    static STARTUP_CHECKED: Cell<autostart::Shown> = Cell::new(autostart::Shown::default());
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// The corner indicator. Borrowed shared while in use: its calls can pump messages
    /// back into the shell's WndProc.
    static INDICATOR: RefCell<Option<Indicator>> = const { RefCell::new(None) };
    /// The last foreground app that names a game: `(pid seen last, name)`. The tray
    /// menu that holds Exit takes the foreground itself, so the emergency clip is
    /// named after what was in front before it.
    static LAST_GAME: RefCell<(u32, String)> = const { RefCell::new((0, String::new())) };
}

/// A balloon's icon (WinForms `ToolTipIcon`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    None,
    Info,
    Warning,
    Error,
}

/// Hands the single-instance ownership to the shell, which listens for its signals
/// once the hotkey window exists.
pub fn adopt_instance(instance: Instance) {
    let _ = INSTANCE.set(instance);
}

/// Builds the shell, runs its message loop, then the exit sequence. Callable on any
/// thread: that thread becomes the UI (STA) thread.
pub fn run_shell() -> i32 {
    // The UI thread's IFileOpenDialog and ShellExecuteW need an STA.
    let _com = ComGuard::sta();
    allow_dark_menus();

    let shell = match Shell::new() {
        Ok(s) => s,
        Err(e) => {
            log::write(&format!("shell window failed: {e}"));
            return 1;
        }
    };

    let app = App::new();
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    let _ = LINK.set(AppLink {
        settings: app.settings.clone(),
        buffer: app.buffer.clone(),
        fps_choices: app.fps_choices.clone(),
    });
    app.start(shell.hwnd());
    if test_panic_shell() {
        panic!("DEJAVU_TEST_PANIC_SHELL");
    }
    if test_panic_post() {
        post(|| panic!("DEJAVU_TEST_PANIC_POST"));
    }
    // No window at startup, except on the first run. The gate holds the open if the
    // Slint loop is not running yet.
    if app.first_run {
        window::request_open(OpenTarget::Home);
    } else if let Some(target) = window::test_open() {
        window::request_open(target);
    }

    let mut msg = MSG::default();
    // 0 is WM_QUIT, -1 an error: either ends the loop.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    drop(app);
    teardown(shell.hwnd());
    drop(shell);
    0
}

/// How a `teardown` call went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Teardown {
    /// This call did the work.
    Ran,
    /// Another call did it; this one waited for it to finish (bounded).
    Waited,
    /// Called again on the thread already running it (a message sent while the first
    /// call waits): it returned at once, and the first call finishes the work.
    Reentered,
}

/// The exit sequence, once per process: the end of the message loop, the shell
/// window's `WM_ENDSESSION` and the Slint windows' posted end session all lead here,
/// on the shell thread. Whichever comes first does the work; the others wait for it.
fn teardown(hwnd: HWND) -> Teardown {
    let me = unsafe { GetCurrentThreadId() };
    if TORN_DOWN.swap(true, Ordering::SeqCst) {
        if TEARDOWN_THREAD.load(Ordering::SeqCst) == me {
            return Teardown::Reentered;
        }
        wait_teardown_done(WATCHDOG);
        return Teardown::Waited;
    }
    TEARDOWN_THREAD.store(me, Ordering::SeqCst);
    // First, so the window does not sit live and clickable through an emergency save.
    // Fire and forget: the player and the Slint loop are never waited on.
    window::hide_for_exit();
    log::write("exiting");
    // A media worker dies at once (TerminateJobObject, at most 100 ms); its part file
    // is swept at the next start. Before the watchdog, so the save keeps its budget.
    if let Some(j) = jobs::global() {
        j.shutdown();
    }

    // Shutting down flushes the last segment through Media Foundation and the audio
    // device, and either can wedge on a dead device: the tray icon vanished and the
    // process lived on (1.4 issue #4). Teardown gets a bounded window, inside the 15 s
    // a --takeover relaunch waits, and then the process goes regardless. The
    // emergency save runs inside it too: the buffer's 8 s budget ends first.
    let _ = std::thread::Builder::new()
        .name("DejaVu shutdown watchdog".into())
        .spawn(|| {
            dejavu_core::panic::contained("DejaVu shutdown watchdog", || {
                std::thread::sleep(WATCHDOG);
                log::write("shutdown timed out; forcing exit");
                std::process::exit(1);
            });
        });

    // Tray first, so the icon is gone the moment the user clicked Exit; the save runs
    // on with no UI left. Then the update notifier, the buffer (saved first when the
    // exit is orderly), the hotkey thread, the indicator.
    notify(hwnd, NIM_DELETE);
    track_foreground();
    let reason = *lock(&EXIT_REASON);
    // try_borrow: a session end can arrive while a borrow is live (a menu or dialog
    // pumping messages), and a panic here would open an error dialog mid-shutdown.
    let app = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.take()));
    if let Some(app) = app {
        app.shutdown(reason, &last_game());
    }
    let indicator = INDICATOR.with(|i| i.try_borrow_mut().ok().and_then(|mut i| i.take()));
    drop(indicator);
    finish_teardown();
    Teardown::Ran
}

/// Marks the exit sequence done and wakes every waiter.
fn finish_teardown() {
    TEARDOWN_FINISHED.store(true, Ordering::SeqCst);
    let h = teardown_done();
    if !h.is_invalid() {
        unsafe {
            let _ = SetEvent(h);
        }
    }
}

/// A manual-reset event the shell thread sets when the exit sequence (and its
/// emergency save) is done. Invalid only if the event could not be created; waiters
/// then poll instead.
pub fn teardown_done() -> HANDLE {
    let h = *TEARDOWN_DONE.get_or_init(|| {
        unsafe { CreateEventW(None, true, false, None) }.map_or(0, |h| h.0 as isize)
    });
    HANDLE(h as *mut _)
}

/// Waits until the exit sequence is done or `timeout` passes; true when it is done.
/// Any thread.
pub fn wait_teardown_done(timeout: Duration) -> bool {
    let h = teardown_done();
    if TEARDOWN_FINISHED.load(Ordering::SeqCst) {
        return true;
    }
    if h.is_invalid() {
        let end = std::time::Instant::now() + timeout;
        while !TEARDOWN_FINISHED.load(Ordering::SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
    } else {
        unsafe { WaitForSingleObject(h, timeout.as_millis().min(u32::MAX as u128) as u32) };
    }
    TEARDOWN_FINISHED.load(Ordering::SeqCst)
}

/// A Slint window got `WM_ENDSESSION`: the shell starts the stage 1 end-session work on
/// its own thread. Windows may deliver the message to those windows before the shell's,
/// so the shell must not wait for its own copy.
pub fn post_end_session() {
    post(|| {
        if let Some(hwnd) = shell_hwnd() {
            end_session(hwnd);
        }
    });
}

/// Records why the loop is ending; an earlier reason is kept.
fn note_exit(reason: ExitReason) {
    let mut r = lock(&EXIT_REASON);
    if r.is_none() {
        *r = Some(reason);
    }
}

/// `WM_ENDSESSION`: Windows may end the process any time after this returns, so the
/// emergency save runs here, with a block reason up so a shutdown screen says why it
/// waits. The user can still choose to shut down anyway; the segments then stay for
/// startup recovery.
fn end_session(hwnd: HWND) {
    note_exit(ExitReason::EndSession);
    let blocked = unsafe { ShutdownBlockReasonCreate(hwnd, SAVING_REASON) }.is_ok();
    if teardown(hwnd) == Teardown::Reentered {
        // The exit sequence further up this thread's stack finishes the save; the
        // Slint windows' guards hold the session until it is done.
        return;
    }
    if blocked {
        unsafe {
            let _ = ShutdownBlockReasonDestroy(hwnd);
        }
    }
    std::process::exit(0);
}

/// Remembers the foreground app when it names a game. The name needs a process
/// snapshot, so it is resolved only when the foreground pid changes.
fn track_foreground() {
    let pid = native::foreground_pid();
    if pid == 0 || pid == std::process::id() {
        return;
    }
    LAST_GAME.with(|g| {
        let Ok(mut g) = g.try_borrow_mut() else {
            return;
        };
        if g.0 == pid {
            return;
        }
        g.0 = pid;
        let name = native::app_name(pid);
        if names_the_game(&name) {
            set_last_game_key(&name);
            g.1 = name;
        }
    });
}

fn set_last_game_key(name: &str) {
    let mut key = lock(&LAST_GAME_KEY);
    key.clear();
    key.push_str(name);
}

/// The last foreground app that names a game, from any thread; `None` before one was
/// seen. DejaVu's own windows never count.
pub fn last_game_key() -> Option<String> {
    let key = lock(&LAST_GAME_KEY);
    (!key.is_empty()).then(|| key.clone())
}

/// Where a save's name comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSource {
    /// The foreground app's pid (0: no foreground window, named `unknown`).
    Foreground(u32),
    /// DejaVu itself is in front (its window, its tray menu): the last real game.
    LastGame,
}

/// DejaVu is never the game: a save made with its own window in front is named after
/// the last game instead.
pub fn save_name_source(foreground_pid: u32, own_pid: u32) -> NameSource {
    if foreground_pid != 0 && foreground_pid == own_pid {
        NameSource::LastGame
    } else {
        NameSource::Foreground(foreground_pid)
    }
}

/// The emergency clip's base name.
fn last_game() -> String {
    LAST_GAME.with(|g| {
        let name = g.borrow().1.clone();
        if name.is_empty() {
            UNKNOWN.to_string()
        } else {
            name
        }
    })
}

/// Runs `f` on the shell thread. Dropped when no shell window exists (yet).
pub fn post(f: impl FnOnce() + Send + 'static) {
    // A dropped job is dropped after the lock is released: its destructor may post.
    let mut f = Some(f);
    let hwnd = {
        let mut queue = lock(&QUEUE);
        let hwnd = SHELL_HWND.load(Ordering::SeqCst);
        if hwnd != 0 {
            queue.extend(f.take().map(|f| Box::new(f) as Job));
        }
        hwnd
    };
    if hwnd == 0 {
        return;
    }
    // A failed post (full queue) leaves the job queued for the next drain.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            WM_APP_POST,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// The hidden shell window, if it exists. Windows it owns get no taskbar button.
pub(crate) fn shell_hwnd() -> Option<HWND> {
    let hwnd = SHELL_HWND.load(Ordering::SeqCst);
    (hwnd != 0).then_some(HWND(hwnd as *mut _))
}

/// Ends the shell's message loop, from any thread, for `reason`. A `PostQuitMessage`
/// on the caller's thread would only end that thread's loop.
pub fn exit(reason: ExitReason) {
    note_exit(reason);
    post(|| unsafe { PostQuitMessage(0) });
}

/// Shows a balloon. Callable from any thread: the balloon state belongs to the shell
/// thread, so this goes through `post`.
pub fn balloon(title: &str, text: &str, icon: Icon) {
    let (title, text) = (title.to_owned(), text.to_owned());
    post(move || show_balloon(&title, &text, icon));
}

/// A failure balloon whose click copies a report to the clipboard and opens the DejaVu
/// Discord: the user pastes it in #support, or doesn't; the app sends nothing.
pub fn failure_balloon(title: &str, text: &str, icon: Icon) {
    let (title, text) = (title.to_owned(), text.to_owned());
    post(move || show_failure_balloon(&title, &text, icon));
}

/// The recorder and its controls (TrayContext's state). Cheap to clone; every clone
/// shares the same buffer, config and hotkey thread.
#[derive(Clone)]
pub struct App {
    settings: Settings,
    /// `build_fps_choices(max_display_refresh())`, computed once at startup as 1.4's
    /// static `FpsChoices` was.
    fps_choices: Arc<Vec<u32>>,
    buffer: ReplayBuffer,
    saving: Arc<AtomicBool>,
    /// A screenshot is being taken; a press meanwhile is ignored.
    shooting: Arc<AtomicBool>,
    hotkeys: Arc<Mutex<Option<HotkeyThread>>>,
    /// The opt-in background update check; dropped (stopped, not joined) at exit.
    notifier: Arc<Mutex<Option<Notifier>>>,
    /// No config.json existed at launch: autostart is switched on.
    first_run: bool,
}

/// Clears `saving` however the save thread ends, including a panic or a failed spawn.
struct SavingReset(Arc<AtomicBool>);

impl Drop for SavingReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl App {
    /// Loads the config and creates the buffer (TrayContext ctor, first steps).
    fn new() -> App {
        let path = paths::config_path();
        let root = paths::default_save_root();
        // An existing file that could not be read leaves defaults in memory, untrusted.
        let (config, trusted, first_run) = match config::try_load(&path, &expand_env, &root) {
            Ok((config, first_run)) => (config, true, first_run),
            Err(e) => {
                log::write(&format!("config.json unreadable: {e}"));
                // The file exists, so this is not a first run.
                (Config::defaults(root), false, false)
            }
        };
        let settings = Settings::new(config, path, trusted);
        let buffer = ReplayBuffer::new(
            settings.config.clone(),
            paths::buffer_dir(),
            SEGMENT_SECONDS,
            Arc::new(|msg: String| failure_balloon("Recording failed", &msg, Icon::Error)),
        );
        // The profile switch log names the game as the library does.
        buffer.set_game_namer(Some(Arc::new(|key: &str| {
            library::global().map_or_else(
                || dejavu_core::known_games::display_name(key),
                |lib| lib.game_name_for_key(key),
            )
        })));
        App {
            settings,
            fps_choices: Arc::new(config::build_fps_choices(native::max_display_refresh())),
            buffer,
            saving: Arc::new(AtomicBool::new(false)),
            shooting: Arc::new(AtomicBool::new(false)),
            hotkeys: Arc::new(Mutex::new(None)),
            notifier: Arc::new(Mutex::new(None)),
            first_run,
        }
    }

    fn cfg(&self) -> RwLockReadGuard<'_, Config> {
        self.settings.read()
    }

    /// What the App audio submenu and the Audio page are built from: the watcher's
    /// snapshot and the app map, both copies behind leaf locks. Never enumerates.
    fn apps_input(&self, with_status: bool) -> window::apps::AppsInput {
        apps_input(&self.buffer, with_status)
    }

    /// The live save-hotkey registration.
    fn keys(&self) -> AppKeys<'_> {
        AppKeys(&self.hotkeys)
    }

    /// The rebind dialog's apply step (`ShowHotkeyDialog`'s first callback).
    pub(crate) fn rebind(&self, candidate: HotkeyBinding) -> bool {
        rebind(&self.settings, &self.keys(), candidate)
    }

    /// The rebind dialog's armed state: while armed the global registration is
    /// released, so the current hotkey records instead of firing a save over the dialog.
    pub(crate) fn suspend_hotkey(&self, armed: bool) {
        let keys = self.keys();
        if armed {
            keys.unregister();
        } else {
            keys.register(self.cfg().save_hotkey);
        }
    }

    /// The binding the dialog opens with.
    pub(crate) fn save_hotkey(&self) -> HotkeyBinding {
        self.cfg().save_hotkey
    }

    /// The screenshot hotkey; `None` is off.
    pub(crate) fn screenshot_hotkey(&self) -> Option<HotkeyBinding> {
        self.cfg().screenshot_hotkey
    }

    /// `suspend_hotkey` for the screenshot hotkey's dialog.
    pub(crate) fn suspend_screenshot_hotkey(&self, armed: bool) {
        let keys = self.keys();
        if armed {
            keys.register_shot(None);
        } else {
            keys.register_shot(self.cfg().screenshot_hotkey);
        }
    }

    /// Sets the screenshot hotkey (`None` turns it off): registered first, saved only
    /// when Windows took it. `Err` says why it was refused.
    pub(crate) fn rebind_screenshot(
        &self,
        candidate: Option<HotkeyBinding>,
    ) -> std::result::Result<(), String> {
        rebind_shot(&self.settings, &self.keys(), candidate)
    }

    /// A Choice or Toggle pick (1.4 order: set, restart where marked, then save). The
    /// restart is synchronous and bounded by two engine ops.
    fn apply_setting(&self, cmd: &Command) {
        if setting_or_app_audio(&self.settings, &self.keys(), &self.buffer, cmd) {
            self.buffer.restart();
        }
    }

    /// `ChangeSaveFolder`: the picker opens on the current root if it exists; OK with a
    /// non-blank path saves it. The library follows through the settings hook.
    fn change_save_folder(&self, owner: HWND) {
        let root = self.cfg().save_root.clone();
        if let Some(picked) = pick_folder(owner, &root) {
            apply_save_folder(&self.settings, &self.keys(), picked);
        }
    }

    /// The rest of the TrayContext ctor: hotkeys, signals, recovery, the pulse.
    fn start(&self, shell: HWND) {
        let binding = self.cfg().save_hotkey;
        let me = self.clone();
        let (hotkeys, hotkey_ok) = HotkeyThread::spawn(
            binding,
            Box::new(move |press| match press {
                Press::Save => me.request_save(),
                Press::Screenshot => me.request_screenshot(),
            }),
            Box::new(|signal| match signal {
                // A second launch opens the window (queued while the loop starts).
                // Without a window this session, 1.4's balloon is all there is.
                Signal::ShowSettings if window::unavailable() => {
                    log::write("second launch: window unavailable, tray balloon instead");
                    balloon(
                        "DejaVu is already running",
                        "Right-click the tray icon.",
                        Icon::Info,
                    )
                }
                Signal::ShowSettings => window::request_open(OpenTarget::Home),
                // Posted to the shell: a PostQuitMessage here would only end the
                // hotkey thread's loop.
                Signal::Quit => exit(ExitReason::QuitEvent),
            }),
        );
        if let Some(instance) = INSTANCE.get() {
            instance.listen(hotkeys.hwnd());
        }
        let shot = self.cfg().screenshot_hotkey;
        let shot_ok = shot.is_none_or(|b| hotkeys.register_screenshot(Some(b)));
        *lock(&self.hotkeys) = Some(hotkeys);

        // The config lock is released before any window call.
        let (show, use_icon, target) = {
            let c = self.cfg();
            (
                c.show_indicator,
                c.indicator_style == "icon",
                indicator_target(&c.capture_target),
            )
        };
        let indicator = Indicator::new();
        indicator.set_use_icon(use_icon);
        indicator.set_target_device(target);
        if show {
            indicator.show();
        }
        INDICATOR.with(|i| *i.borrow_mut() = Some(indicator));

        // A replay tool that is not running records nothing, so starting with Windows
        // is the default; the tray toggle still turns it off for good. Later launches
        // re-point the entry at wherever the exe lives now, so a moved or re-downloaded
        // exe does not silently break autostart. Off the UI thread (1.4 ran it there):
        // schtasks can take up to 10 s.
        let first_run = self.first_run;
        spawn_mta("DejaVu autostart", move || {
            if test_no_autostart() {
                return;
            }
            if first_run {
                autostart::try_set(true);
            } else {
                autostart::repair();
            }
        });

        self.spawn_startup();

        // Before the library, so its first scan's offer finds the service. Its thread
        // recovers interrupted replaces before it takes any offer.
        let settings = self.settings.clone();
        jobs::install(JobService::start(
            paths::exe_path(),
            paths::prefs_path(),
            paths::shrink_state_path(),
            Arc::new(move || settings.read().save_root.clone()),
        ));

        // After the startup worker: the library's first scan reads the disk too, and
        // recovery comes first.
        let settings = self.settings.clone();
        library::install(Library::start(
            LibraryPaths::live(),
            Arc::new(move || settings.read().save_root.clone()),
        ));
        // Change replays folder, from the tray or the window: the library lists the
        // new folder.
        let settings = self.settings.clone();
        let watch = RootWatch::new(
            settings.read().save_root.clone(),
            Box::new(|| {
                if let Some(lib) = library::global() {
                    lib.rescan();
                }
            }),
        );
        settings_changed_hook(Arc::new(move || {
            let root = settings.read().save_root.clone();
            watch.check(&root);
        }));

        // Off by default and read live, so "the app never phones home" stays literally
        // true until the user flips the tray toggle.
        let settings = self.settings.clone();
        *lock(&self.notifier) = Some(Notifier::start(
            Arc::new(move || settings.read().update_notify),
            Arc::new(|version, url| post(move || announce_update(version, &url))),
        ));

        // The corner dot and the tooltip poll the real state so they can never assert
        // "recording" over a buffer that gave up, or "paused" over one that
        // auto-recovered.
        unsafe {
            SetTimer(Some(shell), PULSE_TIMER, PULSE_MS, None);
        }

        if !hotkey_ok {
            // Only the balloon said so before, and balloons are exactly what Focus
            // Assist eats: "the hotkey does nothing" arrived as a bug report with a
            // clean log.
            log::write(&format!(
                "hotkey {binding} could not be registered; another app holds it"
            ));
            balloon(
                "Hotkey unavailable",
                &format!(
                    "{binding} is taken by another app. Edit {} to rebind.",
                    paths::config_path().display()
                ),
                Icon::Warning,
            );
        }
        if let (false, Some(b)) = (shot_ok, shot) {
            log::write(&format!(
                "screenshot hotkey {b} could not be registered; another app holds it"
            ));
            balloon(
                "Screenshot hotkey unavailable",
                &format!("{b} is taken by another app. Change it in Settings."),
                Icon::Warning,
            );
        }
    }

    /// Recovery first, off the UI thread: stitching a crashed session's segments can
    /// take a moment and buffering must not restart on top of them. Time-bounded, so a
    /// hung recovery never leaves the app sitting dead in the tray, and guarded, so a
    /// failure there never skips `start` (a healthy-looking tray icon recording
    /// nothing, forever).
    fn spawn_startup(&self) {
        let buffer = self.buffer.clone();
        spawn_mta("DejaVu startup", move || {
            let recovery = catch_unwind(AssertUnwindSafe(|| {
                buffer.recover_with_timeout(STARTUP_RECOVERY)
            }));
            let (recovered, timed_out) = match recovery {
                Ok(r) => r,
                Err(payload) => {
                    let msg = payload_text(&*payload).to_string();
                    log::write(&format!("startup recovery failed: {msg}"));
                    failure_balloon("Recovery failed", &msg, Icon::Warning);
                    (None, false)
                }
            };

            buffer.start();
            post(sync_pause_ui);
            if let Some(saved) = recovered {
                // A split recovery says how many clips and why; a click selects the
                // newest.
                let (title, text) = if saved.runs.len() == 1 {
                    (
                        "Replay recovered",
                        format!("Saved what the last session buffered: {}", saved.text()),
                    )
                } else {
                    ("Replays recovered", saved.text())
                };
                let newest = saved.newest().map(Path::to_path_buf);
                post(move || {
                    LAST_SAVED.with(|l| *l.borrow_mut() = newest);
                    show_balloon(title, &text, Icon::Info);
                });
                // Like a save: the library lists the clip now, not at its next scan (an
                // open Clips page showed it only after a rescan). Without a library yet,
                // its first scan finds the file.
                let clips: Vec<PathBuf> =
                    saved.clips().into_iter().map(Path::to_path_buf).collect();
                if let (Some(lib), Some(first)) = (library::global(), clips.first()) {
                    let key = first
                        .file_name()
                        .map(|n| dejavu_core::library::parse_clip_name(&n.to_string_lossy()).game)
                        .unwrap_or_default();
                    lib.note_saved(clips, key, None);
                }
            } else if timed_out {
                failure_balloon(
                    "Recovery skipped",
                    "Last session's buffer could not be read; its files were parked in the buffer-quarantine folder.",
                    Icon::Warning,
                );
            }
        });
    }

    /// Saves the buffered replay on a worker. Callable from any thread; a press while a
    /// save runs is ignored (as in 1.5), and logged from a worker. Nothing here blocks,
    /// logs or snapshots processes on this thread: this runs on the hotkey thread.
    pub fn request_save(&self) {
        if self
            .saving
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            spawn_mta("DejaVu save ignored", || {
                log::write("save: a press while a save is writing was ignored");
            });
            return;
        }
        let reset = SavingReset(self.saving.clone());
        // Captured before anything else: once saving starts the foreground app is the
        // only trace of what the clip is about. Only the pid here; the name needs a
        // process snapshot, which the worker takes.
        // DejaVu's own window in front (a title-bar save, Alt+F10 while browsing) names
        // the clip after the last game instead.
        let source = save_name_source(native::foreground_pid(), std::process::id());
        let app = self.clone();
        spawn_mta("DejaVu save", move || {
            let _reset = reset;
            // The gap between the press and this line is a stalled hotkey thread, the
            // gap between this line and "saved" the honest wall clock a user feels.
            log::write("save requested");
            let name = match source {
                NameSource::Foreground(pid) => native::app_name(pid),
                NameSource::LastGame => last_game_key().unwrap_or_else(|| UNKNOWN.to_string()),
            };
            let result = catch_unwind(AssertUnwindSafe(|| app.buffer.save(&name)))
                .unwrap_or_else(|payload| Err(payload_text(&*payload).to_string()));
            match result {
                Ok(saved) => {
                    for path in saved.clips() {
                        let mb =
                            std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) / 1024 / 1024;
                        log::write(&format!("saved {} ({mb} MB)", file_name(path)));
                    }
                    // The chime before the balloon: it is the one signal a fullscreen
                    // game does not suppress.
                    if app.cfg().save_sound {
                        chime::success();
                    }
                    // A split save says how many clips and why; a click selects the
                    // newest, as for one clip.
                    let (title, text) = if saved.runs.len() == 1 {
                        ("Replay saved", saved.text())
                    } else {
                        ("Replays saved", saved.text())
                    };
                    let newest = saved.newest().map(Path::to_path_buf);
                    post(move || {
                        LAST_SAVED.with(|l| *l.borrow_mut() = newest);
                        show_balloon(title, &text, Icon::None);
                    });
                    // Only now, with the clip written and the balloon posted, is the
                    // game's process opened for its exe path; a game that exited in
                    // between, or one whose anti-cheat denies the query, gives `None`.
                    let exe = match source {
                        NameSource::Foreground(pid) => native::process_image_path(pid),
                        NameSource::LastGame => None,
                    };
                    if let Some(lib) = library::global() {
                        let clips = saved.clips().into_iter().map(Path::to_path_buf).collect();
                        lib.note_saved(clips, name, exe);
                    }
                }
                Err(msg) => {
                    log::write(&format!("save failed: {msg}"));
                    if app.cfg().save_sound {
                        chime::failure();
                    }
                    failure_balloon("Save failed", &msg, Icon::Error);
                }
            }
        });
    }

    /// Saves the newest recorded frame as a PNG in the clips folder, on a worker.
    /// Callable from any thread; a press while one is being taken is ignored. As in
    /// `request_save`, nothing here blocks, logs or snapshots processes before the
    /// worker exists. Without a recorded frame (paused, given up) it logs and does
    /// nothing; a press during a save waits on the worker for the engine to return.
    pub fn request_screenshot(&self) {
        if self
            .shooting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let reset = SavingReset(self.shooting.clone());
        let source = save_name_source(native::foreground_pid(), std::process::id());
        let app = self.clone();
        spawn_mta("DejaVu screenshot", move || {
            let _reset = reset;
            log::write("screenshot requested");
            let started = Instant::now();
            let frame = loop {
                match app.buffer.snapshot() {
                    Ok(f) => break Ok(f),
                    Err(e)
                        if app.buffer.saves_in_flight() > 0
                            && started.elapsed() < SHOT_WAIT_FOR_SAVE =>
                    {
                        let _ = e;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => break Err(e),
                }
            };
            let frame = match frame {
                Ok(f) => f,
                Err(e) => {
                    log::write(&format!("screenshot: no frame ({e})"));
                    return;
                }
            };
            let name = match source {
                NameSource::Foreground(pid) => native::app_name(pid),
                NameSource::LastGame => last_game_key().unwrap_or_else(|| UNKNOWN.to_string()),
            };
            let root = app.cfg().save_root.clone();
            let result = catch_unwind(AssertUnwindSafe(|| write_screenshot(&frame, &root, &name)))
                .unwrap_or_else(|payload| Err(payload_text(&*payload).to_string()));
            match result {
                Ok(path) => {
                    log::write(&format!(
                        "saved screenshot {} ({}x{}, {} ms)",
                        file_name(&path),
                        frame.width,
                        frame.height,
                        started.elapsed().as_millis()
                    ));
                    if app.cfg().save_sound {
                        chime::success();
                    }
                    // The library lists it now and marks it "New"; only a channel send.
                    if let Some(lib) = library::global() {
                        lib.note_screenshot(path.clone());
                    }
                    let text = file_name(&path);
                    post(move || {
                        LAST_SAVED.with(|l| *l.borrow_mut() = Some(path));
                        show_balloon("Screenshot saved", &text, Icon::None);
                    });
                }
                Err(msg) => {
                    log::write(&format!("screenshot failed: {msg}"));
                    if app.cfg().save_sound {
                        chime::failure();
                    }
                    failure_balloon("Screenshot failed", &msg, Icon::Error);
                }
            }
        });
    }

    /// Exit teardown after the tray is gone: the buffer, saved as `<game>_..._emergency`
    /// when the exit is orderly and something is buffered, then the hotkey thread.
    fn shutdown(&self, reason: Option<ExitReason>, game: &str) {
        let notifier = lock(&self.notifier).take();
        drop(notifier);
        self.buffer.shutdown_saving(reason, game);
        let hotkeys = lock(&self.hotkeys).take();
        if let Some(h) = hotkeys {
            h.shutdown();
        }
    }
}

/// The `DEJAVU_TEST_*` env hooks are read only in a debug build or one built with the
/// `test-hooks` feature (`--profile test-release --features test-hooks` for release exe tests); a
/// shipped release build has none.
pub fn test_hooks_enabled() -> bool {
    cfg!(any(debug_assertions, feature = "test-hooks"))
}

/// `DEJAVU_TEST_NO_AUTOSTART=1` or any `DEJAVU_TEST_INSTANCE` (test hooks only): an exe test
/// must never write HKCU Run with the test exe's path, neither the first run's enable nor a
/// later launch's repair (which re-points an existing value at the running exe).
fn test_no_autostart() -> bool {
    test_hooks_enabled()
        && (std::env::var_os("DEJAVU_TEST_NO_AUTOSTART").is_some_and(|v| v == "1")
            || std::env::var_os("DEJAVU_TEST_INSTANCE").is_some())
}

/// `DEJAVU_TEST_PANIC_SHELL=1` (test hooks only): the shell thread panics right after
/// `App::start`, outside the WndProc wrapper, so the exe test can check the process ends.
fn test_panic_shell() -> bool {
    test_hooks_enabled() && std::env::var_os("DEJAVU_TEST_PANIC_SHELL").is_some_and(|v| v == "1")
}

/// `DEJAVU_TEST_PANIC_POST=1` (test hooks only): a posted job panics, so the exe test
/// can check a panic `drain` catches still reaches the log through the hook.
fn test_panic_post() -> bool {
    test_hooks_enabled() && std::env::var_os("DEJAVU_TEST_PANIC_POST").is_some_and(|v| v == "1")
}

/// `DEJAVU_TEST_NO_ERROR_DIALOG=1` (test hooks only): `report` logs the message it
/// would show instead of opening a modal box that takes the foreground.
fn test_no_error_dialog() -> bool {
    test_hooks_enabled()
        && std::env::var_os("DEJAVU_TEST_NO_ERROR_DIALOG").is_some_and(|v| v == "1")
}

/// `DEJAVU_TEST_QUIET=1` (test hooks only): balloons carry `NIIF_NOSOUND`, so the exe
/// tests never play the Windows notification sound. Release balloons match 1.4.
fn test_quiet() -> bool {
    test_hooks_enabled() && std::env::var_os("DEJAVU_TEST_QUIET").is_some_and(|v| v == "1")
}

static LINK: OnceLock<AppLink> = OnceLock::new();

/// The window's one door to the shell. Any thread; nothing here blocks for more than a
/// read lock on the config.
#[derive(Clone)]
pub(crate) struct AppLink {
    settings: Settings,
    buffer: ReplayBuffer,
    fps_choices: Arc<Vec<u32>>,
}

impl AppLink {
    /// The live config, copied.
    pub(crate) fn config(&self) -> Config {
        self.settings.read().clone()
    }

    /// The frame-rate choices the tray offers, from the fastest display at startup.
    pub(crate) fn fps_choices(&self) -> Vec<u32> {
        self.fps_choices.as_ref().clone()
    }

    /// The buffer's lock-free snapshot: atomics, a directory listing and the config
    /// read lock. Never waits behind an engine op.
    pub(crate) fn status(&self) -> BufferStatus {
        self.buffer.status()
    }

    /// What the running recording was started with (the profile's fps and quality while
    /// one is in force). Never takes the engine lock.
    pub(crate) fn active(&self) -> StartParams {
        self.buffer.active()
    }

    /// The title bar's save: the hotkey's save, run from the shell thread. With the
    /// window in front the clip is named after the last game (`save_name_source`).
    pub(crate) fn request_save(&self) {
        post(|| {
            if let Some(app) = app() {
                app.request_save();
            }
        });
    }

    /// Whether DejaVu runs elevated (read once per process).
    pub(crate) fn elevated(&self) -> bool {
        elevation::is_elevated()
    }

    /// The window the buffer records, 0 while it records a display.
    pub(crate) fn window_target(&self) -> isize {
        self.buffer.window_target()
    }

    /// True while a manual update check runs.
    pub(crate) fn checking_updates(&self) -> bool {
        CHECKING.load(Ordering::SeqCst)
    }

    /// The newest Start with Windows reading, `None` before the first one arrived.
    /// Readings come in `seq` order, so one taken before a toggle is older than the
    /// toggle's own.
    pub(crate) fn starts_with_windows(&self) -> Option<autostart::Reading> {
        let v = STARTUP_STATE.load(Ordering::SeqCst);
        (v != 0).then_some(autostart::Reading {
            seq: v >> 2,
            enabled: v & 3 == 2,
        })
    }

    /// Reads Start with Windows again on a worker; the settings hooks run once it is in.
    pub(crate) fn refresh_startup(&self) {
        post(refresh_startup_check);
    }

    /// The last foreground app that named a game, `None` before one was seen.
    pub(crate) fn last_game_key(&self) -> Option<String> {
        last_game_key()
    }

    /// The background shrink service, once `App::start` has started it.
    #[allow(dead_code)] // The window reads it from Task 15 on.
    pub(crate) fn jobs(&self) -> Option<&'static JobService> {
        jobs::global()
    }

    /// What the Audio page shows: the watcher's snapshot, the app map, how `apps.json`
    /// was read and the fail-closed line. Copies only; never enumerates or waits.
    pub(crate) fn apps_input(&self) -> window::apps::AppsInput {
        apps_input(&self.buffer, true)
    }

    /// Runs `cmd` on the shell thread, as the tray menu would (`run_command`).
    pub(crate) fn run(&self, cmd: Command, owner: Option<isize>) {
        post(move || run_command(cmd, owner));
    }
}

fn apps_input(buffer: &ReplayBuffer, with_status: bool) -> window::apps::AppsInput {
    window::apps::AppsInput {
        snapshot: buffer.apps_snapshot(),
        map: buffer.app_map(),
        loaded: buffer.apps_loaded(),
        // A `try_lock` of the buffer's state: never waits behind an engine op.
        status: if with_status {
            buffer.track_one_status()
        } else {
            None
        },
        game: last_game_key(),
    }
}

/// The link, once the shell has built the app.
pub(crate) fn link() -> Option<AppLink> {
    LINK.get().cloned()
}

/// The shell thread's `App`, if it is built.
fn app() -> Option<App> {
    APP.with(|a| a.borrow().clone())
}

/// Runs `f` on the indicator, if it exists. Shell thread only.
fn with_indicator(f: impl FnOnce(&Indicator)) {
    INDICATOR.with(|i| {
        if let Some(i) = i.borrow().as_ref() {
            f(i)
        }
    });
}

/// The indicator's display for a `capture_target`: `auto` follows the primary.
fn indicator_target(capture_target: &str) -> Option<String> {
    (capture_target != "auto").then(|| capture_target.to_string())
}

/// The "Corner indicator" setting applied to the window (1.4's Choice handler).
fn apply_indicator(show: bool, style: &str) {
    with_indicator(|i| {
        i.set_use_icon(style == "icon");
        if show {
            i.show();
        } else {
            i.hide();
        }
    });
}

/// `%VAR%` expansion for hand-edited config paths (.NET `ExpandEnvironmentVariables`:
/// unknown variables stay as written).
fn expand_env(s: &str) -> String {
    let src = HSTRING::from(s);
    unsafe {
        let needed = ExpandEnvironmentStringsW(&src, None);
        if needed == 0 {
            return s.to_string();
        }
        let mut buf = vec![0u16; needed as usize];
        let written = ExpandEnvironmentStringsW(&src, Some(&mut buf));
        if written == 0 || written > needed {
            return s.to_string();
        }
        String::from_utf16_lossy(&buf[..written as usize - 1])
    }
}

/// Encodes `frame` and writes it as `<name>_<stamp>.png` in `root` through a part file,
/// so a half-written screenshot never sits under a real name.
fn write_screenshot(
    frame: &dejavu_win::imaging::Rgba,
    root: &Path,
    name: &str,
) -> std::result::Result<PathBuf, String> {
    let png = dejavu_win::imaging::encode_png(frame)?;
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let now = chrono::Local::now().naive_local();
    let path = dejavu_core::shot::screenshot_path(root, name, now, &|p| p.exists());
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let written = std::fs::write(&part, &png).and_then(|_| std::fs::rename(&part, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&part);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(path)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Owns the hidden top-level window `DejaVu.Shell` and the tray icon. Created before any
/// background work; dropping it removes the tray icon first, then the window.
pub struct Shell {
    hwnd: isize,
}

impl Shell {
    pub fn new() -> Result<Shell> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = w!("DejaVu.Shell");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                hIcon: theme::window_icon(),
                lpszClassName: class,
                ..Default::default()
            };
            // A zero atom when the class already exists (a second run_shell in one
            // process) is fine: CreateWindowExW reports any real failure.
            RegisterClassExW(&wc);

            // A hidden top-level window, not a message-only one: message-only windows
            // miss the WM_SETTINGCHANGE and TaskbarCreated broadcasts.
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("DejaVu"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )?;

            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            TASKBAR_CREATED.store(taskbar_created, Ordering::SeqCst);
            // An elevated process does not receive the broadcast from the unelevated
            // shell unless it is let through; unelevated, this is a no-op.
            let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, None);

            LIGHT.with(|l| l.set(theme::light_taskbar()));
            SHELL_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
            add_tray(hwnd);
            Ok(Shell {
                hwnd: hwnd.0 as isize,
            })
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let hwnd = self.hwnd();
        notify(hwnd, NIM_DELETE);
        // Jobs are dropped outside the queue lock: a job's destructor may post.
        let dropped = {
            let mut queue = lock(&QUEUE);
            SHELL_HWND.store(0, Ordering::SeqCst);
            std::mem::take(&mut *queue)
        };
        drop(dropped);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// The WndProc. No panic may unwind out of it: a caught panic shows 1.4's error dialog
/// (the panic hook has already logged it) and the app keeps running.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| handle(hwnd, msg, wparam, lparam))) {
        Ok(r) => r,
        Err(payload) => {
            report(&*payload);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_POST => {
            drain();
            LRESULT(0)
        }
        WM_APP_TRAY => {
            // Legacy (version 0) callback: the mouse or balloon message is the whole
            // lParam.
            match lparam.0 as u32 {
                WM_RBUTTONUP => show_menu(hwnd),
                WM_LBUTTONDBLCLK | WM_MBUTTONDBLCLK | WM_RBUTTONDBLCLK => open_window(hwnd),
                NIN_BALLOONUSERCLICK => balloon_clicked(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_INITMENUPOPUP => {
            init_popup(HMENU(wparam.0 as *mut _));
            LRESULT(0)
        }
        WM_APP_TEST_MENU_PICK if test_hooks_enabled() => {
            if let Some(app) = app()
                && let Some(cmd) = Command::from_id(wparam.0 as u32, &app.fps_choices)
            {
                log::write(&format!("test: tray menu pick {cmd:?}"));
                run_command(cmd, Some(hwnd.0 as isize));
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == PULSE_TIMER => {
            sync_pause_ui();
            track_foreground();
            LRESULT(0)
        }
        // Shutdown, restart and sign-out are allowed; the save happens at the end.
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                end_session(hwnd);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            // Docking, resolution changes and unplugs used to strand the dot off-screen,
            // and a stranded dot reads as "the app died".
            with_indicator(Indicator::relayout);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            if msg == WM_SETTINGCHANGE && wparam.0 as u32 == SPI_SETWORKAREA.0 {
                with_indicator(Indicator::relayout);
            }
            refresh_theme(hwnd);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // DefWindowProc would destroy the window under the running loop, leaving a
        // process with no shell. 1.4 had no top-level window to close either; exits go
        // through the menu or the quit event.
        WM_CLOSE => LRESULT(0),
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::SeqCst) => {
            // Explorer restarted and forgot every icon.
            add_tray(hwnd);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The window, or the replays folder (1.4's double-click) when there is no window this
/// session.
fn open_window(hwnd: HWND) {
    if window::unavailable() {
        open_save_folder(hwnd);
    } else {
        window::request_open(OpenTarget::Home);
    }
}

/// Runs every queued post. Each job is caught on its own so one bug does not strand
/// the jobs behind it, and the queue lock is never held while a job runs.
fn drain() {
    loop {
        let job = lock(&QUEUE).pop_front();
        let Some(job) = job else { break };
        if let Err(payload) = catch_unwind(AssertUnwindSafe(job)) {
            report(&*payload);
        }
    }
}

/// 1.4's ThreadException dialog: the message, the app name, a warning icon.
fn report(payload: &(dyn Any + Send)) {
    if test_no_error_dialog() {
        log::write(&format!(
            "error dialog (test, not shown): {}",
            payload_text(payload)
        ));
        return;
    }
    error_dialog(payload_text(payload));
}

fn error_dialog(message: &str) {
    let text = HSTRING::from(message);
    unsafe {
        MessageBoxW(None, &text, w!("DejaVu error"), MB_OK | MB_ICONWARNING);
    }
}

/// Re-reads the shell theme; the icon is replaced only when the shade flipped.
fn refresh_theme(hwnd: HWND) {
    let current = theme::light_taskbar();
    if LIGHT.with(|l| l.replace(current)) != current {
        notify(hwnd, NIM_MODIFY);
    }
}

fn add_tray(hwnd: HWND) {
    // A DPI change also broadcasts TaskbarCreated while the icon still exists.
    if !notify(hwnd, NIM_ADD) {
        notify(hwnd, NIM_MODIFY);
    }
}

/// Copies `s` into a fixed NUL-terminated UTF-16 field, cut to `units` without
/// splitting a surrogate pair.
fn fill(dst: &mut [u16], s: &str, units: usize) {
    for (d, u) in dst.iter_mut().zip(fit_utf16(s, units).encode_utf16()) {
        *d = u;
    }
}

/// `Shell_NotifyIconW` for icon 1 of this window: no GUID, legacy version.
fn notify(hwnd: HWND, message: NOTIFY_ICON_MESSAGE) -> bool {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: theme::tray_icon(LIGHT.with(Cell::get), RUNNING.with(Cell::get)),
        ..Default::default()
    };
    fill(&mut data.szTip, TIP.with(Cell::get), TIP_UNITS);
    unsafe { Shell_NotifyIconW(message, &data) }.as_bool()
}

/// A plain balloon: any newer balloon supersedes a pending report or update action,
/// so a click on "Replay saved" can never open an issue page or a release page.
fn show_balloon(title: &str, text: &str, icon: Icon) {
    BALLOON.with(|b| b.borrow_mut().show());
    show_info(title, text, icon);
}

fn show_failure_balloon(title: &str, text: &str, icon: Icon) {
    show_info(
        title,
        &format!("{text} Click to report this on Discord."),
        icon,
    );
    BALLOON.with(|b| b.borrow_mut().failure(title));
}

/// `NIF_INFO` on the tray icon, shown for 4 s.
fn show_info(title: &str, text: &str, icon: Icon) {
    let hwnd = SHELL_HWND.load(Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    let flags = info_flags(icon, test_quiet());
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(hwnd as *mut _),
        uID: TRAY_ID,
        uFlags: NIF_INFO,
        Anonymous: NOTIFYICONDATAW_0 {
            uTimeout: BALLOON_MS,
        },
        dwInfoFlags: flags,
        ..Default::default()
    };
    fill(&mut data.szInfoTitle, title, TITLE_UNITS);
    fill(&mut data.szInfo, text, TEXT_UNITS);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

/// The balloon's `dwInfoFlags`. `quiet` adds `NIIF_NOSOUND`, which stops Windows from
/// playing its notification sound for the toast the balloon becomes.
fn info_flags(icon: Icon, quiet: bool) -> NOTIFY_ICON_INFOTIP_FLAGS {
    let flags = match icon {
        Icon::None => NIIF_NONE,
        Icon::Info => NIIF_INFO,
        Icon::Warning => NIIF_WARNING,
        Icon::Error => NIIF_ERROR,
    };
    if quiet { flags | NIIF_NOSOUND } else { flags }
}

/// The report on the clipboard; false (logged) when it could not get there.
fn copy_report(report: &str) -> bool {
    match dejavu_win::shellops::copy_text_to_clipboard(report, SHELL_HWND.load(Ordering::SeqCst)) {
        Ok(()) => true,
        Err(e) => {
            log::write(&format!("issue report could not reach the clipboard: {e}"));
            false
        }
    }
}

/// Settings > About > Report on GitHub, built: the browser opens the pre-filled issue and
/// the report goes to the clipboard too, so a user without a GitHub account can click
/// the balloon and paste it in #support instead.
pub(crate) fn github_report_ready(url: &str, report: &str) {
    let copied = copy_report(report);
    shell_open(url);
    let lead = if copied {
        "Read it, add what happened, and post it. No GitHub account? Click here: the report is \
         on your clipboard for #support on the DejaVu Discord."
    } else {
        "Read it, add what happened, and post it. No GitHub account? Click here to ask in \
         #support on the DejaVu Discord."
    };
    show_balloon("Bug report opened on GitHub", lead, Icon::Info);
    // The clipboard may hold something else by the time of the click: copy it again.
    let report = report.to_owned();
    BALLOON.with(|b| {
        b.borrow_mut().set_update(Box::new(move || {
            copy_report(&report);
            shell_open(dejavu_core::issue::SUPPORT_INVITE)
        }))
    });
}

/// `NIN_BALLOONUSERCLICK`: update, then report, then reveal.
fn balloon_clicked() {
    // Taken before acting: the action may show a balloon of its own.
    let click = BALLOON.with(|b| b.borrow_mut().click());
    match click {
        Click::Update(update) => update(),
        Click::Report(title) => issue::open(&title),
        Click::Reveal => reveal_last_saved(),
    }
}

/// One update balloon, aimed at how this copy is actually managed (`AnnounceUpdate`): a
/// scoop install must update through scoop (a raw exe would orphan the package), and a
/// loose exe gets the download link. The
/// click action is set after the balloon, which clears any older one.
fn announce_update(version: (u32, u32, u32), url: &str) {
    let (a, b, c) = version;
    let action: Update = if dejavu_core::shell::scoop_active(&paths::exe_path()) {
        show_balloon(
            "Update available",
            &format!("DejaVu v{a}.{b}.{c} is out \u{2014} click to update and restart now."),
            Icon::Info,
        );
        Box::new(|| match update::run_scoop_update_and_relaunch() {
            Ok(()) => exit(ExitReason::Takeover),
            // 1.4's Process.Start threw into the ThreadException dialog and the app
            // stayed up: quitting with no relaunch coming would stop the recording.
            Err(e) => {
                log::write(&format!("unhandled: scoop update failed: {e}"));
                error_dialog(&e);
            }
        })
    } else {
        show_balloon(
            "Update available",
            &format!("DejaVu v{a}.{b}.{c} is out \u{2014} click to download."),
            Icon::Info,
        );
        let url = url.to_owned();
        Box::new(move || shell_open(&url))
    };
    BALLOON.with(|bs| bs.borrow_mut().set_update(action));
}

/// The report is built: copies it, opens the Discord invite and shows the follow-up
/// balloon. On the shell thread, which is STA and owns the clipboard window. A busy
/// clipboard still opens the invite. `show_balloon` just cleared both pending actions,
/// so the click action is set after it: a click reopens the invite instead of falling
/// through to the last saved clip (1.5's 983f9d3).
pub(crate) fn report_ready(report: &str) {
    let copied = copy_report(report);
    shell_open(dejavu_core::issue::SUPPORT_INVITE);
    let (title, lead) = if copied {
        ("Log copied", "Paste it in #support on the DejaVu Discord")
    } else {
        (
            "Report it on Discord",
            "Describe what happened in #support on the DejaVu Discord",
        )
    };
    show_balloon(
        title,
        &format!("{lead} (discord.gg/NHke2BwRA6). Click to open it again."),
        Icon::Info,
    );
    BALLOON.with(|b| {
        b.borrow_mut()
            .set_update(Box::new(|| shell_open(dejavu_core::issue::SUPPORT_INVITE)))
    });
}

/// Opens `target` (a URL) with its default handler.
pub(crate) fn shell_open(target: &str) {
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(target),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize <= 32 {
        // Without the query: a pre-filled issue URL would fill the log (and the next report).
        let shown = target.split_once('?').map_or(target, |(page, _)| page);
        log::write(&format!("could not open {shown}"));
    }
}

/// The manual "Check for updates": on a worker, with the item disabled until it ends.
fn check_for_updates() {
    if CHECKING.swap(true, Ordering::SeqCst) {
        return;
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            CHECKING.store(false, Ordering::SeqCst);
            // The window's button stops reading "Checking…".
            post(|| SETTINGS_HOOKS.fire());
        }
    }
    let done = Done;
    spawn_mta("DejaVu update check", move || {
        let _done = done;
        let result = update::find_newer();
        post(move || match result {
            Ok(Some((version, url))) => announce_update(version, &url),
            Ok(None) => show_balloon(
                "Up to date",
                &up_to_date_text(env!("CARGO_PKG_VERSION")),
                Icon::None,
            ),
            // Proxies, TLS inspection, rate limits and plain blocks all land here; the
            // actual reason beats a generic "try again later".
            Err(e) => show_balloon(
                "Update check failed",
                &format!("Couldn't reach {}: {e}", version::RELEASES_HOST),
                Icon::Warning,
            ),
        });
    });
}

/// Selects the last saved or recovered clip in Explorer.
fn reveal_last_saved() {
    let Some(path) = LAST_SAVED.with(|l| l.borrow().clone()) else {
        return;
    };
    if !path.is_file() {
        return;
    }
    // A screenshot opens in the default image viewer; a clip is shown in its folder.
    if dejavu_core::shot::is_screenshot(&path) {
        unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(path.as_os_str()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        return;
    }
    shellops::reveal(&path);
}

/// Opens the replays folder, creating it first.
fn open_save_folder(hwnd: HWND) {
    let Some(app) = app() else { return };
    let root = app.cfg().save_root.clone();
    if let Err(e) = std::fs::create_dir_all(&root) {
        log::write(&format!("replays folder unavailable: {e}"));
        return;
    }
    unsafe {
        ShellExecuteW(
            Some(hwnd),
            w!("open"),
            &HSTRING::from(root.as_os_str()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Re-syncs the pause item, the tray glyph, the indicator and the tooltip with the
/// buffer's real state.
fn sync_pause_ui() {
    let Some(app) = app() else { return };
    let running = app.buffer.running();
    let flipped = RUNNING.with(|r| r.replace(running)) != running;
    with_indicator(|i| {
        if i.buffering() != running {
            i.set_buffering(running);
        }
        i.reassert_topmost();
    });
    let tip = tray_tip(running);
    if TIP.with(|t| t.replace(tip)) != tip || flipped {
        let hwnd = SHELL_HWND.load(Ordering::SeqCst);
        if hwnd != 0 {
            notify(HWND(hwnd as *mut _), NIM_MODIFY);
        }
    }
}

/// On the shell thread, as 1.4 did; the hotkey lives on its own thread, so a slow
/// engine start here never delays a save.
fn toggle_pause() {
    let Some(app) = app() else { return };
    if app.buffer.running() {
        app.buffer.pause();
    } else {
        app.buffer.start();
    }
    sync_pause_ui();
}

// ---------------------------------------------------------------------------------
// The tray menu: TrayContext's BuildMenu, RebuildCaptureMenu, SetCaptureTarget,
// ChangeSaveFolder and the Choice/Toggle helpers.
// ---------------------------------------------------------------------------------

const ID_OPEN_FOLDER: u32 = 4;
const ID_CHANGE_FOLDER: u32 = 5;
const ID_CHANGE_HOTKEY: u32 = 6;
const ID_START_WITH_WINDOWS: u32 = 7;
const ID_RESTART_ADMIN: u32 = 8;
const ID_CHECK_UPDATES: u32 = 9;
const ID_OPEN_WINDOW: u32 = 11;
/// The App audio submenu's `More...`: the Audio page.
const ID_APPS_MORE: u32 = 12;
const ID_SCREENSHOT: u32 = 13;
const ID_CHANGE_SHOT_HOTKEY: u32 = 14;
const ID_SHOT_HOTKEY_OFF: u32 = 15;
const ID_REPORT_BUG: u32 = 16;
const ID_TOGGLE: u32 = 20;
const ID_BUFFER: u32 = 100;
const ID_QUALITY: u32 = 200;
const ID_FPS: u32 = 300;
const ID_BACKEND: u32 = 400;
const ID_INDICATOR: u32 = 500;
const ID_CAPTURE_AUTO: u32 = 999;
const ID_CAPTURE: u32 = 1000;
/// Room for every display plus the windows.
const CAPTURE_IDS: u32 = 4096;
/// The App audio submenu's picks, by index into the open menu's list.
const ID_APP: u32 = 6000;
/// Room for the tray's apps and the Discord control, each with up to three states.
const APP_IDS: u32 = 64;
/// 1.4 listed the first 12 windows.
pub(crate) const CAPTURE_WINDOWS: usize = 12;

/// The "Quality" choices, in menu order (`Enum.GetValues<Quality>()`).
pub(crate) const QUALITIES: [Quality; 3] = [Quality::Low, Quality::Medium, Quality::High];

pub(crate) fn quality_label(q: Quality) -> String {
    match q {
        Quality::Low => "Low".into(),
        Quality::Medium => "Medium".into(),
        Quality::High => "High".into(),
        Quality::Other(n) => n.to_string(),
    }
}

/// The on/off settings, each bound to one config value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Toggle {
    SystemAudio,
    Microphone,
    AppAudioOnly,
    SaveSound,
    UpdateNotify,
}

impl Toggle {
    pub(crate) const ALL: [Toggle; 5] = [
        Toggle::SystemAudio,
        Toggle::Microphone,
        Toggle::AppAudioOnly,
        Toggle::SaveSound,
        Toggle::UpdateNotify,
    ];

    fn label(self) -> &'static str {
        match self {
            Toggle::SystemAudio => "System audio",
            Toggle::Microphone => "Microphone",
            Toggle::AppAudioOnly => "Captured app audio only",
            Toggle::SaveSound => "Save sound",
            Toggle::UpdateNotify => "Notify about new versions",
        }
    }

    pub(crate) fn get(self, c: &Config) -> bool {
        match self {
            Toggle::SystemAudio => c.system_audio,
            Toggle::Microphone => c.microphone,
            Toggle::AppAudioOnly => c.app_audio_only,
            Toggle::SaveSound => c.save_sound,
            Toggle::UpdateNotify => c.update_notify,
        }
    }

    fn set(self, c: &mut Config, v: bool) {
        match self {
            Toggle::SystemAudio => c.system_audio = v,
            Toggle::Microphone => c.microphone = v,
            // Include-mode loopback for a window target: the clean answer to virtual
            // mixers re-rendering the mic into an exclude-mode mix.
            Toggle::AppAudioOnly => c.app_audio_only = v,
            Toggle::SaveSound => c.save_sound = v,
            Toggle::UpdateNotify => c.update_notify = v,
        }
    }

    /// Whether a change needs a fresh segment chain to take effect.
    fn restarts(self) -> bool {
        !matches!(self, Toggle::SaveSound | Toggle::UpdateNotify)
    }
}

/// One menu command; its id is what `TrackPopupMenuEx` returns.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Command {
    OpenWindow,
    Exit,
    Save,
    /// The screenshot hotkey's action, from the tray.
    Screenshot,
    /// Settings: the screenshot hotkey's dialog.
    ChangeScreenshotHotkey,
    /// Settings: turns the screenshot hotkey off.
    ScreenshotHotkeyOff,
    Pause,
    OpenFolder,
    ChangeFolder,
    ChangeHotkey,
    StartWithWindows,
    RestartAsAdmin,
    CheckUpdates,
    /// Beta builds' "Report a bug": the pre-filled GitHub issue (`issue::open_github`).
    ReportBug,
    Toggle(Toggle),
    BufferMinutes(u32),
    Quality(Quality),
    Fps(u32),
    Backend(&'static str),
    Indicator(&'static str),
    CaptureAuto,
    /// An index into the capture submenu's current entries.
    Capture(usize),
    /// Pins one display by its GDI device name; saved like the tray's display pick.
    /// Not a menu item (id 0): the tray's `Capture(i)` resolves to it.
    CaptureDisplay(String),
    /// Records one window until restart; never saved. Not a menu item (id 0).
    CaptureWindow(isize),
    /// One extra output device's choice by endpoint ID: off, in track 1
    /// (`extraAudioDevices`) or its own track (`extraAudioTracks`). Restarts the buffer.
    /// The settings page's only; not a menu item (id 0).
    DeviceChoice(String, DeviceChoice),
    /// The one Discord control (`Record Discord on its own track`): the buffer writes
    /// it to `apps.json`, never to `config.json`, and nothing restarts. Not a menu item
    /// (id 0): the tray's App audio picks resolve to it.
    Discord(DiscordState),
    /// One app's state by app key; `apps.json` only, no restart. Not a menu item (id 0).
    AppState(String, AppState),
    /// Pins or unpins one app; `apps.json` only, no restart. Not a menu item (id 0).
    AppPinned(String, bool),
    /// An index into the App audio submenu's current picks.
    AppPick(usize),
    /// The App audio submenu's `More...`: the window's Audio settings.
    AppAudioMore,
    /// Sets one game's profile (`id` is a game id as the Games rows hold it). `None`
    /// follows the global setting; never a copy of it. The policy thread picks the
    /// change up, so no restart. The settings page's only; not a menu item (id 0).
    SetProfile {
        id: String,
        fps: Option<u32>,
        quality: Option<Quality>,
        hdr: HdrPref,
    },
    /// Removes one game's profile. The settings page's only; not a menu item (id 0).
    ClearProfile(String),
}

fn position<T: PartialEq>(items: &[T], x: &T) -> Option<u32> {
    items.iter().position(|i| i == x).map(|i| i as u32)
}

impl Command {
    /// The menu id; 0 (no command) for a value outside its choices.
    fn id(&self, fps: &[u32]) -> u32 {
        let at = |base: u32, i: Option<u32>| i.map_or(0, |i| base + i);
        match self {
            Command::OpenWindow => ID_OPEN_WINDOW,
            Command::Exit => ID_EXIT,
            Command::Save => ID_SAVE,
            Command::Screenshot => ID_SCREENSHOT,
            Command::ChangeScreenshotHotkey => ID_CHANGE_SHOT_HOTKEY,
            Command::ScreenshotHotkeyOff => ID_SHOT_HOTKEY_OFF,
            Command::Pause => ID_PAUSE,
            Command::OpenFolder => ID_OPEN_FOLDER,
            Command::ReportBug => ID_REPORT_BUG,
            Command::ChangeFolder => ID_CHANGE_FOLDER,
            Command::ChangeHotkey => ID_CHANGE_HOTKEY,
            Command::StartWithWindows => ID_START_WITH_WINDOWS,
            Command::RestartAsAdmin => ID_RESTART_ADMIN,
            Command::CheckUpdates => ID_CHECK_UPDATES,
            Command::Toggle(t) => at(ID_TOGGLE, position(&Toggle::ALL, t)),
            Command::BufferMinutes(m) => at(ID_BUFFER, position(&config::BUFFER_CHOICES, m)),
            Command::Quality(q) => at(ID_QUALITY, position(&QUALITIES, q)),
            Command::Fps(f) => at(ID_FPS, position(fps, f)),
            Command::Backend(b) => at(ID_BACKEND, position(&BACKENDS, b)),
            Command::Indicator(s) => at(ID_INDICATOR, position(&INDICATOR_CHOICES, s)),
            Command::CaptureAuto => ID_CAPTURE_AUTO,
            Command::AppAudioMore => ID_APPS_MORE,
            Command::AppPick(i) => at(ID_APP, u32::try_from(*i).ok().filter(|&i| i < APP_IDS)),
            Command::Capture(i) => at(
                ID_CAPTURE,
                u32::try_from(*i).ok().filter(|&i| i < CAPTURE_IDS),
            ),
            Command::CaptureDisplay(_)
            | Command::CaptureWindow(_)
            | Command::DeviceChoice(..)
            | Command::Discord(_)
            | Command::AppState(..)
            | Command::AppPinned(..)
            | Command::SetProfile { .. }
            | Command::ClearProfile(_) => 0,
        }
    }

    fn from_id(id: u32, fps: &[u32]) -> Option<Command> {
        let pick = |base: u32, len: usize| {
            id.checked_sub(base)
                .map(|i| i as usize)
                .filter(|&i| i < len)
        };
        Some(match id {
            ID_OPEN_WINDOW => Command::OpenWindow,
            ID_EXIT => Command::Exit,
            ID_SAVE => Command::Save,
            ID_SCREENSHOT => Command::Screenshot,
            ID_CHANGE_SHOT_HOTKEY => Command::ChangeScreenshotHotkey,
            ID_SHOT_HOTKEY_OFF => Command::ScreenshotHotkeyOff,
            ID_PAUSE => Command::Pause,
            ID_OPEN_FOLDER => Command::OpenFolder,
            ID_REPORT_BUG => Command::ReportBug,
            ID_CHANGE_FOLDER => Command::ChangeFolder,
            ID_CHANGE_HOTKEY => Command::ChangeHotkey,
            ID_START_WITH_WINDOWS => Command::StartWithWindows,
            ID_RESTART_ADMIN => Command::RestartAsAdmin,
            ID_CHECK_UPDATES => Command::CheckUpdates,
            ID_CAPTURE_AUTO => Command::CaptureAuto,
            ID_APPS_MORE => Command::AppAudioMore,
            ID_APP..=u32::MAX => Command::AppPick(pick(ID_APP, APP_IDS as usize)?),
            ID_TOGGLE..ID_BUFFER => {
                Command::Toggle(Toggle::ALL[pick(ID_TOGGLE, Toggle::ALL.len())?])
            }
            ID_BUFFER..ID_QUALITY => Command::BufferMinutes(
                config::BUFFER_CHOICES[pick(ID_BUFFER, config::BUFFER_CHOICES.len())?],
            ),
            ID_QUALITY..ID_FPS => Command::Quality(QUALITIES[pick(ID_QUALITY, QUALITIES.len())?]),
            ID_FPS..ID_BACKEND => Command::Fps(fps[pick(ID_FPS, fps.len())?]),
            ID_BACKEND..ID_INDICATOR => {
                Command::Backend(BACKENDS[pick(ID_BACKEND, BACKENDS.len())?])
            }
            ID_INDICATOR..ID_CAPTURE_AUTO => {
                Command::Indicator(INDICATOR_CHOICES[pick(ID_INDICATOR, INDICATOR_CHOICES.len())?])
            }
            _ => Command::Capture(pick(ID_CAPTURE, CAPTURE_IDS as usize)?),
        })
    }
}

/// One top-level menu entry.
#[derive(Debug)]
enum Entry {
    Item(Command, String),
    Sep,
    /// A radio-checked submenu bound to one config value.
    Choice(String, Vec<(Command, String)>),
    /// The capture submenu, refilled on each open.
    Capture,
    /// The App audio submenu, built from the session watcher's snapshot.
    Apps,
}

/// Which tray menu a right-click builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuShape {
    /// Quick actions: the settings live in the window.
    Quick,
    /// Stage 1's full menu, for a session with no window (no backend, or the window
    /// failed), so the settings are never out of reach.
    Full,
}

impl MenuShape {
    /// The bold default item.
    fn default_id(self) -> u32 {
        match self {
            MenuShape::Quick => ID_OPEN_WINDOW,
            MenuShape::Full => ID_SAVE,
        }
    }
}

/// Read live on every open, never once at startup: a window that fails later brings
/// the full menu back on the next right-click. While the loop is still starting the
/// quick menu shows, since an open then is queued, not lost.
fn menu_shape() -> MenuShape {
    if window::unavailable() {
        MenuShape::Full
    } else {
        MenuShape::Quick
    }
}

fn pause_label(running: bool) -> &'static str {
    if running {
        "Pause buffering"
    } else {
        "Resume buffering"
    }
}

/// The tray's screenshot item, with its hotkey when one is set.
fn screenshot_label(c: &Config) -> String {
    match c.screenshot_hotkey {
        Some(b) => format!("Save screenshot\t{b}"),
        None => "Save screenshot".into(),
    }
}

/// The quick-actions tray menu. The ids of the items it dropped stay reserved: Settings
/// and the fallback menu still run those commands. A beta build adds "Report a bug".
fn menu_entries(c: &Config, running: bool, beta: bool) -> Vec<Entry> {
    let mut entries = vec![
        Entry::Item(Command::OpenWindow, "Open DejaVu".into()),
        Entry::Item(Command::Save, format!("Save now\t{}", c.save_hotkey)),
        Entry::Item(Command::Screenshot, screenshot_label(c)),
        Entry::Item(Command::Pause, pause_label(running).to_string()),
        Entry::Sep,
        Entry::Apps,
        Entry::Item(Command::OpenFolder, "Open clips folder".into()),
    ];
    if beta {
        entries.push(Entry::Item(Command::ReportBug, "Report a bug".into()));
    }
    entries.push(Entry::Item(Command::Exit, "Exit".into()));
    entries
}

fn tray_entries(
    shape: MenuShape,
    c: &Config,
    fps: &[u32],
    running: bool,
    elevated: bool,
) -> Vec<Entry> {
    match shape {
        MenuShape::Quick => menu_entries(
            c,
            running,
            dejavu_core::issue::is_beta(env!("CARGO_PKG_VERSION")),
        ),
        MenuShape::Full => full_menu_entries(c, fps, running, elevated),
    }
}

/// Stage 1's tray menu, in 1.4's `BuildMenu` order minus the dropped "Clip folder
/// cap". "Restart as administrator" is left out when `elevated`.
fn full_menu_entries(c: &Config, fps: &[u32], running: bool, elevated: bool) -> Vec<Entry> {
    let toggle = |t: Toggle| Entry::Item(Command::Toggle(t), t.label().to_string());
    let mut entries = vec![
        Entry::Item(Command::Save, format!("Save replay\t{}", c.save_hotkey)),
        Entry::Item(Command::Pause, pause_label(running).to_string()),
        Entry::Sep,
        Entry::Capture,
        Entry::Choice(
            "Buffer length".into(),
            config::BUFFER_CHOICES
                .iter()
                .map(|&m| (Command::BufferMinutes(m), format!("{m} minutes")))
                .collect(),
        ),
        Entry::Choice(
            "Quality".into(),
            QUALITIES
                .iter()
                .map(|&q| (Command::Quality(q), quality_label(q)))
                .collect(),
        ),
        Entry::Choice(
            "Frame rate".into(),
            fps.iter()
                .map(|&f| (Command::Fps(f), format!("{f} fps")))
                .collect(),
        ),
        // Windows 10 paints a yellow border around anything WGC records and offers no
        // API to turn it off (1.4 #6). Desktop Duplication predates that indicator, at
        // the cost of recording whole displays only; a window target keeps using WGC
        // whichever is selected here.
        Entry::Choice(
            "Capture method".into(),
            BACKENDS
                .iter()
                .map(|&b| (Command::Backend(b), backend_label(b).to_string()))
                .collect(),
        ),
        toggle(Toggle::SystemAudio),
        toggle(Toggle::Microphone),
        Entry::Apps,
        toggle(Toggle::AppAudioOnly),
        toggle(Toggle::SaveSound),
        Entry::Choice(
            "Corner indicator".into(),
            INDICATOR_CHOICES
                .iter()
                .map(|&s| (Command::Indicator(s), s.to_string()))
                .collect(),
        ),
        Entry::Item(Command::CheckUpdates, "Check for updates".into()),
        toggle(Toggle::UpdateNotify),
        Entry::Item(Command::StartWithWindows, "Start with Windows".into()),
        Entry::Item(Command::ChangeHotkey, "Change save hotkey\u{2026}".into()),
    ];
    // Hotkeys are not delivered while an elevated window has focus; running elevated
    // ourselves is the only bypass Windows allows.
    if !elevated {
        entries.push(Entry::Item(
            Command::RestartAsAdmin,
            "Restart as administrator".into(),
        ));
    }
    entries.extend([
        Entry::Sep,
        Entry::Item(Command::OpenFolder, "Open replays folder".into()),
        // Without this, a Controlled-Folder-Access-blocked Videos folder left users with
        // every save failing and hand-editing config.json as the only way out.
        Entry::Item(
            Command::ChangeFolder,
            "Change replays folder\u{2026}".into(),
        ),
        Entry::Item(Command::Exit, "Exit".into()),
    ]);
    entries
}

/// The check a setting item shows; `None` for an item that is not a setting.
fn setting_checked(cmd: &Command, c: &Config) -> Option<bool> {
    Some(match cmd {
        Command::Toggle(t) => t.get(c),
        Command::BufferMinutes(m) => c.buffer_minutes == *m,
        Command::Quality(q) => c.quality == *q,
        Command::Fps(f) => c.fps == *f,
        Command::Backend(b) => c.capture_backend == *b,
        Command::Indicator(s) => indicator_choice(c.show_indicator, &c.indicator_style) == *s,
        Command::DeviceChoice(id, to) => {
            dejavu_core::audio_devices::device_choice(
                &c.extra_audio_devices,
                &c.extra_audio_tracks,
                id,
            ) == *to
        }
        _ => return None,
    })
}

/// Applies a setting pick to the config; true when the buffer must restart for it. The
/// window previews a pick with it before the shell has run the command.
pub(crate) fn apply(cmd: &Command, c: &mut Config) -> bool {
    match cmd {
        Command::Toggle(t) => {
            let v = !t.get(c);
            t.set(c, v);
            t.restarts()
        }
        Command::BufferMinutes(m) => {
            c.buffer_minutes = *m;
            false
        }
        Command::Quality(q) => {
            c.quality = *q;
            true
        }
        Command::Fps(f) => {
            c.fps = *f;
            true
        }
        Command::Backend(b) => {
            c.capture_backend = b.to_string();
            true
        }
        Command::Indicator(s) => {
            apply_indicator_choice(s, &mut c.show_indicator, &mut c.indicator_style);
            false
        }
        // As 1.5's tray: saved, then the buffer restarts so the next segment opens it.
        // `Track` past the cap leaves both lists as they were.
        Command::DeviceChoice(id, to) => {
            let (mixed, tracks) = dejavu_core::audio_devices::set_device_choice(
                &c.extra_audio_devices,
                &c.extra_audio_tracks,
                id,
                *to,
            );
            let changed = mixed != c.extra_audio_devices || tracks != c.extra_audio_tracks;
            c.extra_audio_devices = mixed;
            c.extra_audio_tracks = tracks;
            changed
        }
        // App audio lives in apps.json, through the buffer: the config is not touched
        // and nothing restarts (`app_audio_change`).
        Command::Discord(_) | Command::AppState(..) | Command::AppPinned(..) => false,
        // No restart: the policy thread reads the config at its next poll and switches
        // the running recording itself (debounced).
        Command::SetProfile {
            id,
            fps,
            quality,
            hdr,
        } => {
            let slot = profile_slot(c, id);
            c.game_profiles.remove(&slot);
            c.game_profiles.insert(
                slot,
                GameProfileCfg {
                    fps: *fps,
                    quality: *quality,
                    hdr: *hdr,
                },
            );
            false
        }
        Command::ClearProfile(id) => {
            let slot = profile_slot(c, id);
            c.game_profiles.remove(&slot);
            false
        }
        _ => false,
    }
}

/// The `game_profiles` key a game's profile is kept under: the entry the policy finds
/// for the id (full id first, else the process name), else the normalised id. Setting
/// or clearing it there never leaves a second profile for the same game behind.
pub(crate) fn profile_slot(c: &Config, id: &str) -> String {
    let (key, exe) = match id.split_once('|') {
        Some((k, e)) => (k, Some(e)),
        None => (id, None),
    };
    dejavu_core::profiles::find_profile(c, key, exe)
        .map_or_else(|| config::profile_key(id), |(slot, _)| slot.to_owned())
}

/// One capture-submenu entry.
#[derive(Debug, Clone, PartialEq)]
enum CaptureEntry {
    Auto,
    /// GDI device name, label.
    Display(String, String),
    Sep,
    /// Window handle, label. A pick lasts for the session only: handles do not survive
    /// restarts.
    Window(isize, String),
}

/// The capture picker: auto (follow the active window's display), a pinned display, or
/// one window. `displays` are `(friendly, device)`.
fn capture_entries(
    displays: Vec<(String, String)>,
    windows: Vec<(isize, String)>,
) -> Vec<CaptureEntry> {
    let mut out = vec![CaptureEntry::Auto];
    out.extend(displays.into_iter().map(|(friendly, device)| {
        let label = display_label(&friendly, &device);
        CaptureEntry::Display(device, label)
    }));
    if !windows.is_empty() {
        out.push(CaptureEntry::Sep);
    }
    out.extend(
        windows
            .into_iter()
            .map(|(h, title)| CaptureEntry::Window(h, window_label(&title))),
    );
    out
}

fn capture_checked(e: &CaptureEntry, target: &str, window: isize) -> bool {
    let on_displays = window == 0;
    match e {
        CaptureEntry::Auto => target_checked(on_displays, target, "auto"),
        CaptureEntry::Display(device, _) => target_checked(on_displays, target, device),
        CaptureEntry::Window(h, _) => window == *h,
        CaptureEntry::Sep => false,
    }
}

/// The save hotkey's registration, as the settings code sees it (`HotkeyThread`, or a
/// fake in tests).
trait Registrar {
    /// Replaces the registration with `b`; false when Windows refused it.
    fn register(&self, b: HotkeyBinding) -> bool;
    fn unregister(&self);
    /// Replaces the screenshot hotkey's registration; `None` releases it.
    fn register_shot(&self, b: Option<HotkeyBinding>) -> bool;
}

/// The app's hotkey thread; before it exists nothing registers.
struct AppKeys<'a>(&'a Mutex<Option<HotkeyThread>>);

impl Registrar for AppKeys<'_> {
    fn register(&self, b: HotkeyBinding) -> bool {
        lock(self.0).as_ref().is_some_and(|h| h.register(b))
    }

    fn unregister(&self) {
        if let Some(h) = lock(self.0).as_ref() {
            h.unregister();
        }
    }

    fn register_shot(&self, b: Option<HotkeyBinding>) -> bool {
        lock(self.0)
            .as_ref()
            .is_some_and(|h| h.register_screenshot(b))
    }
}

/// Re-reads an untrusted config. When the user's file holds another hotkey than the
/// stand-in that was registered at startup, that one is registered now; if Windows
/// refuses it the old one stays, so the app is never left without a working hotkey.
fn reread(settings: &Settings, keys: &dyn Registrar) {
    let (before, shot_before) = {
        let c = settings.read();
        (c.save_hotkey, c.screenshot_hotkey)
    };
    if !settings.reconcile() {
        return;
    }
    let (now, shot_now) = {
        let c = settings.read();
        (c.save_hotkey, c.screenshot_hotkey)
    };
    let shot_changed = shot_now != shot_before;
    // Both share one window, so a file that swaps the two combinations only works
    // with the old screenshot hotkey released before the save hotkey moves.
    if shot_changed {
        keys.register_shot(None);
    }
    if now != before {
        keys.unregister();
        if !keys.register(now) {
            log::write(&format!(
                "hotkey {now} could not be registered; another app holds it"
            ));
            keys.register(before);
        }
    }
    if shot_changed && !keys.register_shot(shot_now) {
        log::write("the screenshot hotkey from config.json could not be registered");
        // The save hotkey may now hold the old combination: then screenshots go off.
        let kept = if keys.register_shot(shot_before) {
            shot_before
        } else {
            keys.register_shot(None);
            None
        };
        settings.update(|c| c.screenshot_hotkey = kept);
    }
}

/// A settings change: re-read first if untrusted, then `f` on the live config.
fn edit<R>(settings: &Settings, keys: &dyn Registrar, f: impl FnOnce(&mut Config) -> R) -> R {
    reread(settings, keys);
    settings.update(f)
}

/// Swap live (`ShowHotkeyDialog`): register the candidate; on refusal put the old one
/// back so the app is never left without a working hotkey. Saved only on success, and
/// never over a config that could not be read.
fn rebind(settings: &Settings, keys: &dyn Registrar, candidate: HotkeyBinding) -> bool {
    // Re-read first: the "old" binding below must be the one actually registered.
    reread(settings, keys);
    if let Some(why) =
        dejavu_core::shot::save_conflict(candidate, settings.read().screenshot_hotkey)
    {
        log::write(&format!("save hotkey not changed: {why}"));
        return false;
    }
    keys.unregister();
    if keys.register(candidate) {
        settings.update(|c| c.save_hotkey = candidate);
        settings.persist();
        return true;
    }
    keys.register(settings.read().save_hotkey);
    false
}

/// `rebind` for the screenshot hotkey; `None` turns it off. The save hotkey's
/// combination is refused before anything is touched; a combination Windows refuses
/// puts the old one back. Saved only on success, never over an unreadable config.
fn rebind_shot(
    settings: &Settings,
    keys: &dyn Registrar,
    candidate: Option<HotkeyBinding>,
) -> std::result::Result<(), String> {
    reread(settings, keys);
    let (save, old) = {
        let c = settings.read();
        (c.save_hotkey, c.screenshot_hotkey)
    };
    if let Some(why) = candidate.and_then(|b| dejavu_core::shot::screenshot_conflict(save, b)) {
        log::write(&format!("screenshot hotkey not changed: {why}"));
        return Err(why);
    }
    if !keys.register_shot(candidate) {
        keys.register_shot(old);
        let why = match candidate {
            Some(b) => format!("{b} is taken by another app."),
            None => "the hotkey thread is not running.".into(),
        };
        log::write(&format!("screenshot hotkey not changed: {why}"));
        return Err(why);
    }
    settings.update(|c| c.screenshot_hotkey = candidate);
    settings.persist();
    Ok(())
}

/// A Choice or Toggle pick on the settings: applied (after a re-read if untrusted) and
/// saved. True when the buffer must restart for it; the caller restarts.
fn setting_change(settings: &Settings, keys: &dyn Registrar, cmd: &Command) -> bool {
    let restart = edit(settings, keys, |c| apply(cmd, c));
    settings.persist();
    restart
}

/// What the App audio commands need from the buffer (`ReplayBuffer`, or a fake in
/// tests). Each call returns at once; the buffer writes `apps.json` on its own worker.
pub(crate) trait AppAudio {
    fn set_app_state(&self, key: &str, to: AppState) -> bool;
    fn set_discord(&self, to: DiscordState);
    fn set_app_pinned(&self, key: &str, pinned: bool);
}

impl AppAudio for ReplayBuffer {
    fn set_app_state(&self, key: &str, to: AppState) -> bool {
        ReplayBuffer::set_app_state(self, key, to)
    }
    fn set_discord(&self, to: DiscordState) {
        ReplayBuffer::set_discord(self, to)
    }
    fn set_app_pinned(&self, key: &str, pinned: bool) {
        ReplayBuffer::set_app_pinned(self, key, pinned)
    }
}

/// Hands an App audio command to the buffer. False for any other command, which is a
/// config setting.
fn app_audio_change(audio: &dyn AppAudio, cmd: &Command) -> bool {
    match cmd {
        Command::Discord(to) => audio.set_discord(*to),
        Command::AppState(key, to) => {
            audio.set_app_state(key, *to);
        }
        Command::AppPinned(key, pinned) => audio.set_app_pinned(key, *pinned),
        _ => return false,
    }
    true
}

/// A settings pick from the tray or the window: App audio goes to the buffer and never
/// touches `config.json`; anything else is `setting_change`. True when the buffer must
/// restart.
fn setting_or_app_audio(
    settings: &Settings,
    keys: &dyn Registrar,
    audio: &dyn AppAudio,
    cmd: &Command,
) -> bool {
    if app_audio_change(audio, cmd) {
        return false;
    }
    setting_change(settings, keys, cmd)
}

/// A folder the picker returned: a non-blank path is saved. True when it was.
fn apply_save_folder(settings: &Settings, keys: &dyn Registrar, picked: PathBuf) -> bool {
    if picked.as_os_str().to_string_lossy().trim().is_empty() {
        return false;
    }
    edit(settings, keys, |c| c.save_root = picked);
    settings.persist();
    true
}

/// What a capture pick drives: the buffer, or a fake in tests.
trait CaptureRecorder {
    fn window_target(&self) -> isize;
    fn set_window_target(&self, window: isize);
    fn restart(&self);
}

impl CaptureRecorder for ReplayBuffer {
    fn window_target(&self) -> isize {
        ReplayBuffer::window_target(self)
    }

    fn set_window_target(&self, window: isize) {
        ReplayBuffer::set_window_target(self, window);
    }

    fn restart(&self) {
        ReplayBuffer::restart(self);
    }
}

/// A capture pick (`SetCaptureTarget` for `auto` and displays): save, then leave a
/// pinned window or restart. Picking the current target again still restarts, as in
/// 1.4. A window pick is not saved: a handle means nothing after a restart. Other
/// commands are ignored.
fn capture_change(
    settings: &Settings,
    keys: &dyn Registrar,
    rec: &dyn CaptureRecorder,
    cmd: &Command,
) {
    let target = match cmd {
        Command::CaptureAuto => "auto".to_string(),
        Command::CaptureDisplay(device) => device.clone(),
        Command::CaptureWindow(h) => {
            rec.set_window_target(*h);
            return;
        }
        _ => return,
    };
    edit(settings, keys, |c| c.capture_target = target);
    settings.persist();
    if rec.window_target() != 0 {
        rec.set_window_target(0);
    } else {
        rec.restart();
    }
}

type Hook = Arc<dyn Fn() + Send + Sync>;

/// Callbacks run on the shell thread after every settings change.
struct Hooks(Mutex<Vec<Hook>>);

impl Hooks {
    const fn new() -> Hooks {
        Hooks(Mutex::new(Vec::new()))
    }

    fn add(&self, f: Hook) {
        lock(&self.0).push(f);
    }

    /// Runs every hook outside the lock, so a hook may register another.
    fn fire(&self) {
        let hooks = lock(&self.0).clone();
        for h in hooks {
            h();
        }
    }
}

static SETTINGS_HOOKS: Hooks = Hooks::new();

/// `f` runs on the shell thread after every `run_command`, after a Start with Windows
/// reading arrives and after an update check ends. The window re-reads
/// `AppLink::config()` from it; the library rescans when the save root moved.
pub(crate) fn settings_changed_hook(f: Arc<dyn Fn() + Send + Sync>) {
    SETTINGS_HOOKS.add(f);
}

/// The live config and where it is saved. Cheap to clone; clones share it.
///
/// Untrusted means the file existed but could not be read at startup, so memory holds
/// defaults, and saving them would overwrite the user's settings. The next change
/// re-reads the file first; while it stays unreadable, changes last for the session.
#[derive(Clone)]
struct Settings {
    config: Arc<RwLock<Config>>,
    path: PathBuf,
    trusted: Arc<AtomicBool>,
}

impl Settings {
    fn new(config: Config, path: PathBuf, trusted: bool) -> Settings {
        Settings {
            config: Arc::new(RwLock::new(config)),
            path,
            trusted: Arc::new(AtomicBool::new(trusted)),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Config> {
        self.config.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the in-memory config, after a re-read if it is untrusted. App code goes
    /// through `edit`, which also follows a re-read hotkey.
    fn update<R>(&self, f: impl FnOnce(&mut Config) -> R) -> R {
        self.reconcile();
        let mut c = self.config.write().unwrap_or_else(PoisonError::into_inner);
        f(&mut c)
    }

    /// `config.Save()`, but never with untrusted defaults.
    fn persist(&self) {
        if !self.trusted.load(Ordering::SeqCst) {
            log::write("config.json unreadable; setting kept for this session only");
            return;
        }
        let snapshot = self.read().clone();
        config::save(&snapshot, &self.path);
    }

    /// Replaces untrusted stand-ins with the user's file once it reads. True only when
    /// that happened now. A read that fails again keeps the stand-ins untrusted: one
    /// read decides, so a file that locks between a check and a load can never be
    /// mistaken for a good one.
    fn reconcile(&self) -> bool {
        if self.trusted.load(Ordering::SeqCst) {
            return false;
        }
        let Ok((fresh, _)) = config::try_load(&self.path, &expand_env, &paths::default_save_root())
        else {
            return false;
        };
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = fresh;
        self.trusted.store(true, Ordering::SeqCst);
        log::write("config.json re-read");
        true
    }
}

/// The popup menu being shown, and its capture submenu. Only the shell thread uses them.
struct OpenMenu {
    shape: MenuShape,
    root: isize,
    capture: isize,
    entries: Vec<CaptureEntry>,
}

thread_local! {
    static OPEN_MENU: RefCell<Option<OpenMenu>> = const { RefCell::new(None) };
    /// The capture entries of the menu last picked from: `Capture(i)` indexes them.
    static CAPTURE_PICKED: RefCell<Vec<CaptureEntry>> = const { RefCell::new(Vec::new()) };
    /// The App audio commands of the menu last picked from: `AppPick(i)` indexes them.
    static APP_PICKED: RefCell<Vec<Command>> = const { RefCell::new(Vec::new()) };
}

fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

/// Appends a command item; radio items draw a bullet when checked.
fn append_item(menu: HMENU, id: u32, label: &str, radio: bool) {
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, id as usize, &wide(label));
        if radio {
            let info = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE,
                fType: MFT_STRING | MFT_RADIOCHECK,
                ..Default::default()
            };
            let _ = SetMenuItemInfoW(menu, id, false, &info);
        }
    }
}

fn append_submenu(menu: HMENU, sub: HMENU, label: &str) {
    unsafe {
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &wide(label));
    }
}

/// Builds the popup; the capture submenu handle is invalid when the shape has none.
/// Checks are left to `WM_INITMENUPOPUP`.
fn build_menu(
    shape: MenuShape,
    c: &Config,
    fps: &[u32],
    running: bool,
    elevated: bool,
    apps: &[window::apps::TrayApp],
) -> Option<(HMENU, HMENU, Vec<Command>)> {
    let entries = tray_entries(shape, c, fps, running, elevated);
    let mut picks = Vec::new();
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let mut capture = HMENU::default();
        for e in entries {
            match e {
                Entry::Item(cmd, label) => append_item(menu, cmd.id(fps), &label, false),
                Entry::Sep => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                Entry::Choice(label, items) => {
                    let Ok(sub) = CreatePopupMenu() else { continue };
                    for (cmd, l) in items {
                        append_item(sub, cmd.id(fps), &l, true);
                    }
                    append_submenu(menu, sub, &label);
                }
                Entry::Capture => {
                    let Ok(sub) = CreatePopupMenu() else { continue };
                    capture = sub;
                    append_submenu(menu, sub, "Capture");
                }
                Entry::Apps => {
                    let Ok(sub) = CreatePopupMenu() else { continue };
                    append_apps(sub, apps, shape, &mut picks);
                    append_submenu(menu, sub, "App audio");
                }
            }
        }
        // The default item is drawn bold: the window, which a double-click also opens,
        // or Save replay, as in 1.4, when there is no window.
        let _ = SetMenuDefaultItem(menu, shape.default_id(), 0);
        Some((menu, capture, picks))
    }
}

/// Fills the App audio submenu: one submenu per app with its states as radio items
/// (checked here: the menu is built fresh on each open), a greyed note line, then
/// `More...` when the window is there to show the rest. `picks` collects the commands
/// in `AppPick` order.
fn append_apps(
    menu: HMENU,
    apps: &[window::apps::TrayApp],
    shape: MenuShape,
    picks: &mut Vec<Command>,
) {
    for app in apps {
        let Ok(sub) = (unsafe { CreatePopupMenu() }) else {
            continue;
        };
        for (cmd, label, checked) in &app.choices {
            let i = picks.len();
            let id = Command::AppPick(i).id(&[]);
            if id == 0 {
                break;
            }
            picks.push(cmd.clone());
            append_item(sub, id, label, true);
            if *checked {
                unsafe {
                    CheckMenuItem(sub, id, (MF_BYCOMMAND | MF_CHECKED).0);
                }
            }
        }
        if let Some(note) = &app.note {
            unsafe {
                let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, &wide(note));
            }
        }
        append_submenu(menu, sub, &menu_text(&app.label));
    }
    if shape == MenuShape::Quick {
        unsafe {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        append_item(menu, ID_APPS_MORE, "More\u{2026}", false);
    }
}

/// A title as a menu label: `&` would underline the next letter.
fn menu_text(s: &str) -> String {
    s.replace('&', "&&")
}

/// Refills the capture submenu: displays and windows come and go.
fn rebuild_capture(menu: HMENU) {
    unsafe {
        while GetMenuItemCount(Some(menu)) > 0 {
            if DeleteMenu(menu, 0, MF_BYPOSITION).is_err() {
                break;
            }
        }
    }
    // No display list is not fatal (auto still works), and the window list is a
    // convenience: a failure in either leaves the rest of the submenu.
    let displays = catch_unwind(native::list_displays).unwrap_or_default();
    let windows = catch_unwind(|| native::list_windows(CAPTURE_WINDOWS)).unwrap_or_default();
    let entries = capture_entries(displays, windows);
    for (i, e) in entries.iter().enumerate() {
        let id = Command::Capture(i).id(&[]);
        match e {
            CaptureEntry::Auto => append_item(
                menu,
                Command::CaptureAuto.id(&[]),
                "Auto (active display)",
                true,
            ),
            CaptureEntry::Display(_, label) => append_item(menu, id, label, true),
            CaptureEntry::Window(_, label) => append_item(menu, id, label, true),
            CaptureEntry::Sep => unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            },
        }
    }
    OPEN_MENU.with(|m| {
        if let Some(open) = m.borrow_mut().as_mut() {
            open.entries = entries;
        }
    });
}

/// `WM_INITMENUPOPUP`: refills the capture submenu, then recomputes every check in the
/// popup about to open. The quick menu has no checks.
fn init_popup(menu: HMENU) {
    let Some(app) = app() else { return };
    let (full, is_root, is_capture) = OPEN_MENU.with(|m| {
        m.borrow().as_ref().map_or((false, false, false), |o| {
            (
                o.shape == MenuShape::Full,
                o.root == menu.0 as isize,
                o.capture == menu.0 as isize,
            )
        })
    });
    if !full {
        return;
    }
    if is_capture {
        rebuild_capture(menu);
    }
    if is_root {
        refresh_startup_check();
        let state = if CHECKING.load(Ordering::SeqCst) {
            MF_GRAYED
        } else {
            MF_ENABLED
        };
        unsafe {
            let _ = EnableMenuItem(menu, ID_CHECK_UPDATES, MF_BYCOMMAND | state);
        }
    }
    let window = app.buffer.window_target();
    let c = app.settings.read().clone();
    let count = unsafe { GetMenuItemCount(Some(menu)) };
    for pos in 0..count.max(0) {
        let id = unsafe { GetMenuItemID(menu, pos) };
        let Some(cmd) = Command::from_id(id, &app.fps_choices) else {
            continue;
        };
        let checked = match &cmd {
            Command::CaptureAuto => Some(capture_checked(
                &CaptureEntry::Auto,
                &c.capture_target,
                window,
            )),
            Command::Capture(i) => OPEN_MENU.with(|m| {
                m.borrow()
                    .as_ref()
                    .and_then(|o| o.entries.get(*i))
                    .map(|e| capture_checked(e, &c.capture_target, window))
            }),
            Command::StartWithWindows => Some(STARTUP_CHECKED.with(Cell::get).enabled()),
            other => setting_checked(other, &c),
        };
        if let Some(on) = checked {
            let state = if on { MF_CHECKED } else { MF_UNCHECKED };
            unsafe {
                CheckMenuItem(menu, id, (MF_BYCOMMAND | state).0);
            }
        }
    }
}

/// Reads "Start with Windows" off the UI thread: with no Run value, the read asks
/// schtasks.exe and can wait 10 s, which used to freeze the menu on every open. The
/// answer is kept for the next open, and checks the item if a menu is still up.
fn refresh_startup_check() {
    spawn_mta("DejaVu autostart read", || {
        let r = autostart::read();
        post(move || set_startup_check(r));
    });
}

/// A click flips the setting on a worker, then re-reads what Windows now holds.
/// autostart runs toggles one at a time (1.4 let two quick clicks race), so the newest
/// reading is the state the clicks left behind.
fn toggle_startup() {
    spawn_mta("DejaVu autostart toggle", || {
        let r = autostart::toggle();
        post(move || set_startup_check(r));
    });
}

/// Shell thread: keeps `r` unless a newer reading already arrived, and checks the item
/// in the menu that is open now, if any (a closed menu's handle is destroyed and may be
/// reused, so only the open one is touched).
fn set_startup_check(r: autostart::Reading) {
    let (enabled, seq) = STARTUP_CHECKED.with(|s| {
        let mut shown = s.get();
        shown.apply(r);
        s.set(shown);
        (shown.enabled(), shown.seq())
    });
    STARTUP_STATE.store((seq << 2) | if enabled { 2 } else { 1 }, Ordering::SeqCst);
    SETTINGS_HOOKS.fire();
    let Some(root) = OPEN_MENU.with(|m| m.borrow().as_ref().map(|o| o.root)) else {
        return;
    };
    let state = if enabled { MF_CHECKED } else { MF_UNCHECKED };
    unsafe {
        CheckMenuItem(
            HMENU(root as *mut _),
            ID_START_WITH_WINDOWS,
            (MF_BYCOMMAND | state).0,
        );
    }
}

/// The right-click menu. Commands run after it closes, on the shell thread, as 1.4's
/// click handlers did; the hotkey lives on its own thread, so a restart here never
/// delays a save.
fn show_menu(hwnd: HWND) {
    let Some(app) = app() else { return };
    let shape = menu_shape();
    // From the watcher's snapshot, never by enumerating sessions here.
    let apps = {
        let input = app.apps_input(false);
        let c = app.cfg().clone();
        let sum = dejavu_core::audio_route::SUM_ROUTE_VERIFIED;
        window::apps::tray_apps(
            &window::apps::page(&input, &c, sum, &Default::default()),
            sum,
        )
    };
    let built = build_menu(
        shape,
        &app.cfg(),
        &app.fps_choices,
        RUNNING.with(Cell::get),
        elevation::is_elevated(),
        &apps,
    );
    let Some((menu, capture, picks)) = built else {
        return;
    };
    OPEN_MENU.with(|m| {
        *m.borrow_mut() = Some(OpenMenu {
            shape,
            root: menu.0 as isize,
            capture: capture.0 as isize,
            entries: Vec::new(),
        })
    });
    // Filled up front too, so the submenu arrow shows before the first open.
    if !capture.is_invalid() {
        rebuild_capture(capture);
    }
    let cmd = unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Without the foreground switch the menu does not close on an outside click;
        // the WM_NULL afterwards makes the next right-click open it again.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RIGHTBUTTON | TPM_RETURNCMD).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        // Destroys the submenus with it.
        let _ = DestroyMenu(menu);
        cmd.0 as u32
    };
    let open = OPEN_MENU.with(|m| m.borrow_mut().take());
    let Some(cmd) = Command::from_id(cmd, &app.fps_choices) else {
        return;
    };
    // The capture submenu's entries, for a `Capture(i)` pick.
    CAPTURE_PICKED.with(|c| *c.borrow_mut() = open.map(|o| o.entries).unwrap_or_default());
    // The App audio picks, for an `AppPick(i)` pick.
    APP_PICKED.with(|a| *a.borrow_mut() = picks);
    run_command(cmd, Some(hwnd.0 as isize));
}

/// One tray command, from the tray menu or the window (through `AppLink::run`). Shell
/// thread only. `owner` is the window a dialog opens over; `None` is the shell's own.
/// The settings hooks run afterwards.
pub(crate) fn run_command(cmd: Command, owner: Option<isize>) {
    dispatch(cmd, owner);
    SETTINGS_HOOKS.fire();
}

fn dispatch(cmd: Command, owner: Option<isize>) {
    let Some(app) = app() else { return };
    let shell = shell_hwnd();
    let hwnd = match owner {
        Some(h) if h != 0 => HWND(h as *mut _),
        _ => match shell {
            Some(h) => h,
            None => return,
        },
    };
    // A dialog owned by the hidden shell window centers on the screen instead.
    let dialog_owner = owner.filter(|&h| h != 0 && shell.is_none_or(|s| s.0 as isize != h));
    // The tray's capture submenu resolves to the same commands the window sends.
    let cmd = match cmd {
        Command::Capture(i) => match CAPTURE_PICKED.with(|c| c.borrow().get(i).cloned()) {
            Some(CaptureEntry::Display(device, _)) => Command::CaptureDisplay(device),
            Some(CaptureEntry::Window(h, _)) => Command::CaptureWindow(h),
            _ => return,
        },
        Command::AppPick(i) => match APP_PICKED.with(|a| a.borrow().get(i).cloned()) {
            Some(cmd) => cmd,
            None => return,
        },
        cmd => cmd,
    };
    match cmd {
        Command::OpenWindow => open_window(hwnd),
        Command::Save => app.request_save(),
        Command::Screenshot => app.request_screenshot(),
        Command::ChangeScreenshotHotkey => hotkey_dialog::show_screenshot_owned(&app, dialog_owner),
        Command::ScreenshotHotkeyOff => {
            let _ = app.rebind_screenshot(None);
        }
        Command::Pause => toggle_pause(),
        Command::Exit => {
            note_exit(ExitReason::TrayExit);
            unsafe { PostQuitMessage(0) }
        }
        Command::OpenFolder => open_save_folder(hwnd),
        Command::ChangeFolder => app.change_save_folder(hwnd),
        Command::ChangeHotkey => hotkey_dialog::show_owned(&app, dialog_owner),
        Command::StartWithWindows => toggle_startup(),
        Command::CheckUpdates => check_for_updates(),
        Command::ReportBug => issue::open_github(),
        Command::RestartAsAdmin => {
            // On success the new instance waits for this pid, so leave promptly.
            if elevation::try_restart_elevated() {
                exit(ExitReason::RestartAsAdmin);
            }
        }
        Command::CaptureAuto | Command::CaptureDisplay(_) => {
            capture_change(&app.settings, &app.keys(), &app.buffer, &cmd);
            // The indicator moves to the display being captured (`auto` keeps it on
            // the primary).
            let target = indicator_target(&app.cfg().capture_target);
            with_indicator(|i| i.set_target_device(target));
        }
        Command::CaptureWindow(h) => {
            capture_change(&app.settings, &app.keys(), &app.buffer, &cmd);
            // The dot belongs on the display being recorded: a game on the second
            // monitor left it on the primary, read as "no dot".
            with_indicator(|i| i.set_target_device(native::window_display_device(h)));
        }
        Command::Capture(_) | Command::AppPick(_) => {}
        Command::AppAudioMore => {
            if !window::unavailable() {
                window::request_open(OpenTarget::SettingsAudio);
            }
        }
        setting => {
            app.apply_setting(&setting);
            if matches!(setting, Command::Indicator(_)) {
                // Copied out: the config lock is released before any window call.
                let (show, style) = {
                    let c = app.cfg();
                    (c.show_indicator, c.indicator_style.clone())
                };
                apply_indicator(show, &style);
            }
        }
    }
}

/// `IFileOpenDialog` in folder mode, as .NET's FolderBrowserDialog drives it: `None` on
/// cancel or any failure.
fn pick_folder(owner: HWND, initial: &Path) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let _ = dialog.SetTitle(w!("Where saved replays go"));
        if initial.is_dir() {
            let item: Result<IShellItem> =
                SHCreateItemFromParsingName(&HSTRING::from(initial.as_os_str()), None);
            if let Ok(item) = item {
                let _ = dialog.SetFolder(&item);
            }
        }
        // Cancel is an error HRESULT (ERROR_CANCELLED).
        dialog.Show(Some(owner)).ok()?;
        let path = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        // From the raw units: a path is not always well-formed UTF-16.
        let picked = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0 as *const _));
        Some(picked)
    }
}

/// Native popup menus follow the system dark mode (deviation 2): uxtheme ordinal 135
/// `SetPreferredAppMode(AllowDark)`, then 136 `FlushMenuThemes`. Both are undocumented,
/// so each is fail-soft.
fn allow_dark_menus() {
    unsafe {
        let Ok(uxtheme) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        else {
            return;
        };
        // MAKEINTRESOURCEA: an ordinal travels in the name pointer.
        if let Some(f) = GetProcAddress(uxtheme, PCSTR(135usize as *const u8)) {
            let set_preferred_app_mode = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(i32) -> i32,
            >(f);
            set_preferred_app_mode(1);
        }
        if let Some(f) = GetProcAddress(uxtheme, PCSTR(136usize as *const u8)) {
            let flush_menu_themes = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(),
            >(f);
            flush_menu_themes();
        }
    }
}

/// Body of the "Up to date" balloon for the running version.
fn up_to_date_text(version: &str) -> String {
    format!("You're on the newest release (v{version}).")
}

#[cfg(test)]
mod tests {
    #[test]
    fn up_to_date_text_names_the_final_version() {
        assert_eq!(
            super::up_to_date_text("2.0.0"),
            "You're on the newest release (v2.0.0)."
        );
    }

    use super::*;
    use std::sync::Mutex as StdMutex;
    use windows::Win32::UI::WindowsAndMessaging::{
        GET_MENU_DEFAULT_ITEM_FLAGS, GetMenuDefaultItem, GetMenuItemInfoW, GetSubMenu, MIIM_ID,
        MIIM_STRING,
    };

    /// One test at a time owns the process-wide shell statics.
    static SERIAL: StdMutex<()> = StdMutex::new(());

    /// Run in each build: `cargo test` (debug), `--profile test-release --features test-hooks`, and a
    /// plain `--release`, where a set `DEJAVU_TEST_QUIET=1` must change nothing.
    #[test]
    fn test_hooks_only_in_debug_or_with_the_feature() {
        let want = cfg!(debug_assertions) || cfg!(feature = "test-hooks");
        assert_eq!(test_hooks_enabled(), want);
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Quiet balloons are harmless to any other test that reads the flag meanwhile.
        unsafe { std::env::set_var("DEJAVU_TEST_QUIET", "1") };
        let quiet = test_quiet();
        unsafe { std::env::remove_var("DEJAVU_TEST_QUIET") };
        assert_eq!(quiet, want, "DEJAVU_TEST_QUIET=1 read with hooks {want}");
        assert!(!test_quiet());
    }

    #[test]
    fn quiet_balloons_add_nosound_and_loud_ones_match_1_4() {
        for (icon, base) in [
            (Icon::None, NIIF_NONE),
            (Icon::Info, NIIF_INFO),
            (Icon::Warning, NIIF_WARNING),
            (Icon::Error, NIIF_ERROR),
        ] {
            assert_eq!(info_flags(icon, false), base, "{icon:?} loud");
            assert_eq!(
                info_flags(icon, true),
                base | NIIF_NOSOUND,
                "{icon:?} quiet"
            );
        }
    }

    #[test]
    fn app_link_reads_without_the_shell() {
        let dir = dejavu_core::testdir::TestDir::adopt(
            std::env::temp_dir().join(format!("dejavu-link-{}", std::process::id())),
        );
        let mut config = Config::defaults(dir.join("clips"));
        config.buffer_minutes = 15;
        let settings = Settings::new(config, dir.join("config.json"), true);
        let buffer = ReplayBuffer::new(
            settings.config.clone(),
            dir.join("buffer"),
            SEGMENT_SECONDS,
            Arc::new(|_: String| {}),
        );
        let link = AppLink {
            settings,
            buffer,
            fps_choices: Arc::new(vec![30, 60, 120]),
        };
        assert_eq!(link.fps_choices(), [30, 60, 120]);
        assert_eq!(link.elevated(), elevation::is_elevated());
        assert_eq!(link.last_game_key(), last_game_key());
        let s = link.status();
        assert!(!s.running && !s.paused_by_user);
        assert_eq!((s.buffered_secs, s.window_secs, s.codec), (0, 900, None));
        // A config change shows in the next status.
        link.settings.update(|c| c.buffer_minutes = 5);
        assert_eq!(link.status().window_secs, 300);
        drop(link);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_before_the_shell_is_dropped() {
        let _serial = lock(&SERIAL);
        post(|| panic!("must never run"));
        assert!(lock(&QUEUE).is_empty());
    }

    #[test]
    fn expand_env_keeps_unknown_and_expands_known() {
        // SAFETY: test-only env change; no other test reads this variable.
        unsafe { std::env::set_var("DEJAVU_TEST_EXPAND", "C:\\Users\\Jos\u{e9}") };
        assert_eq!(
            expand_env("%DEJAVU_TEST_EXPAND%\\clips"),
            "C:\\Users\\Jos\u{e9}\\clips"
        );
        assert_eq!(
            expand_env("%DEJAVU_NO_SUCH_VAR%\\x"),
            "%DEJAVU_NO_SUCH_VAR%\\x"
        );
        assert_eq!(expand_env(""), "");
    }

    #[test]
    fn fill_cuts_on_a_utf16_boundary_and_keeps_the_nul() {
        let mut title = [0u16; 64];
        fill(&mut title, &"\u{1F600}".repeat(40), TITLE_UNITS);
        // 31 pairs fit in 63 units; the last unit stays the terminator.
        assert_eq!(title.iter().position(|&u| u == 0), Some(62));
        let mut text = [0u16; 256];
        fill(&mut text, &"x".repeat(1000), TEXT_UNITS);
        assert_eq!(text[254], b'x' as u16);
        assert_eq!(text[255], 0);
    }

    fn cfg() -> Config {
        Config::defaults(PathBuf::from(r"C:\V\DejaVu"))
    }

    const FPS: [u32; 4] = [30, 60, 90, 120];

    fn labels(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| match e {
                Entry::Item(_, l) => l.clone(),
                Entry::Sep => "-".into(),
                Entry::Choice(l, _) => format!("{l} >"),
                Entry::Capture => "Capture >".into(),
                Entry::Apps => "App audio >".into(),
            })
            .collect()
    }

    #[test]
    fn quick_menu_order_and_labels() {
        let c = cfg();
        let entries = menu_entries(&c, true, false);
        assert_eq!(
            labels(&entries),
            [
                "Open DejaVu",
                "Save now\tAlt+F10",
                "Save screenshot\tAlt+F11",
                "Pause buffering",
                "-",
                "App audio >",
                "Open clips folder",
                "Exit",
            ]
        );
        assert!(matches!(&entries[0], Entry::Item(Command::OpenWindow, _)));
        assert!(matches!(&entries[1], Entry::Item(Command::Save, _)));
        assert!(matches!(&entries[2], Entry::Item(Command::Screenshot, _)));
        assert!(matches!(&entries[3], Entry::Item(Command::Pause, _)));
        assert!(matches!(&entries[5], Entry::Apps));
        assert!(matches!(&entries[6], Entry::Item(Command::OpenFolder, _)));
        assert!(matches!(&entries[7], Entry::Item(Command::Exit, _)));
        assert_eq!(
            labels(&menu_entries(&c, false, false))[3],
            "Resume buffering"
        );
        let mut off = cfg();
        off.screenshot_hotkey = None;
        assert_eq!(
            labels(&menu_entries(&off, true, false))[2],
            "Save screenshot"
        );
        // A beta build: Report a bug just above Exit.
        let beta = menu_entries(&c, true, true);
        assert_eq!(labels(&beta)[7..], ["Report a bug", "Exit"]);
        assert!(matches!(&beta[7], Entry::Item(Command::ReportBug, _)));
        assert_eq!(
            Command::from_id(ID_REPORT_BUG, &[]),
            Some(Command::ReportBug)
        );
        for cmd in [
            Command::Screenshot,
            Command::ChangeScreenshotHotkey,
            Command::ScreenshotHotkeyOff,
        ] {
            assert_eq!(Command::from_id(cmd.id(&FPS), &FPS), Some(cmd));
        }
        // The hotkey shown is the configured one.
        let mut other = cfg();
        other.save_hotkey = HotkeyBinding::parse("Ctrl+Shift+S").unwrap();
        assert_eq!(
            labels(&menu_entries(&other, true, false))[1],
            "Save now\tCtrl+Shift+S"
        );
        assert_eq!(MenuShape::Quick.default_id(), ID_OPEN_WINDOW);
    }

    #[test]
    fn menu_shape_follows_availability_live() {
        let c = cfg();
        // This thread's own gate: the process-wide one is left alone.
        window::override_gate_for_test(false);
        // Still starting: an open would be queued, so the quick menu shows.
        assert_eq!(menu_shape(), MenuShape::Quick);
        window::override_gate_for_test(true);
        let first = tray_entries(menu_shape(), &c, &FPS, true, false);
        assert_eq!(
            labels(&first),
            labels(&menu_entries(
                &c,
                true,
                dejavu_core::issue::is_beta(env!("CARGO_PKG_VERSION"))
            ))
        );
        // The window fails after startup: the very next build is the full menu.
        window::mark_failed_for_test();
        assert_eq!(menu_shape(), MenuShape::Full);
        let next = tray_entries(menu_shape(), &c, &FPS, true, false);
        assert_eq!(
            labels(&next),
            labels(&full_menu_entries(&c, &FPS, true, false))
        );
        window::clear_gate_override_for_test();
    }

    #[test]
    fn fallback_menu_is_the_full_one_when_the_window_is_unavailable() {
        let c = cfg();
        let entries = full_menu_entries(&c, &FPS, true, false);
        assert_eq!(
            labels(&entries),
            [
                "Save replay\tAlt+F10",
                "Pause buffering",
                "-",
                "Capture >",
                "Buffer length >",
                "Quality >",
                "Frame rate >",
                "Capture method >",
                "System audio",
                "Microphone",
                "App audio >",
                "Captured app audio only",
                "Save sound",
                "Corner indicator >",
                "Check for updates",
                "Notify about new versions",
                "Start with Windows",
                "Change save hotkey\u{2026}",
                "Restart as administrator",
                "-",
                "Open replays folder",
                "Change replays folder\u{2026}",
                "Exit",
            ]
        );
        // Stage 1's menu exactly: no Open DejaVu, and Save replay is the bold default.
        assert_eq!(entries.len(), 23);
        assert!(matches!(&entries[0], Entry::Item(Command::Save, _)));
        assert!(
            !entries
                .iter()
                .any(|e| matches!(e, Entry::Item(Command::OpenWindow, _)))
        );
        assert_eq!(MenuShape::Full.default_id(), ID_SAVE);
        assert_eq!(
            labels(&full_menu_entries(&c, &FPS, false, false))[1],
            "Resume buffering"
        );
        // Elevated already: no restart item, everything else in place.
        let elevated = labels(&full_menu_entries(&c, &FPS, true, true));
        let mut expected = labels(&entries);
        expected.retain(|l| l != "Restart as administrator");
        assert_eq!(elevated, expected);
        let sub = |name: &str| -> Vec<String> {
            entries
                .iter()
                .find_map(|e| match e {
                    Entry::Choice(l, items) if l == name => {
                        Some(items.iter().map(|(_, l)| l.clone()).collect())
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(
            sub("Buffer length"),
            [
                "5 minutes",
                "10 minutes",
                "15 minutes",
                "20 minutes",
                "25 minutes"
            ]
        );
        assert_eq!(sub("Quality"), ["Low", "Medium", "High"]);
        assert_eq!(sub("Frame rate"), ["30 fps", "60 fps", "90 fps", "120 fps"]);
        assert_eq!(
            sub("Capture method"),
            [
                "Windows Graphics Capture",
                "Desktop Duplication (no border)"
            ]
        );
        assert_eq!(sub("Corner indicator"), ["Off", "Red dot", "App icon"]);
    }

    #[test]
    fn every_command_id_round_trips_and_ids_are_unique() {
        let c = cfg();
        let mut cmds = Vec::new();
        // The quick menu's commands are among these, plus Open DejaVu.
        for e in full_menu_entries(&c, &FPS, true, false)
            .into_iter()
            .chain([Entry::Item(Command::OpenWindow, String::new())])
        {
            match e {
                Entry::Item(cmd, _) => cmds.push(cmd),
                Entry::Choice(_, items) => cmds.extend(items.into_iter().map(|(c, _)| c)),
                _ => {}
            }
        }
        cmds.extend([
            Command::CaptureAuto,
            Command::Capture(0),
            Command::Capture(11),
            Command::AppAudioMore,
            Command::AppPick(0),
            Command::AppPick(APP_IDS as usize - 1),
        ]);
        let mut ids: Vec<u32> = cmds.iter().map(|c| c.id(&FPS)).collect();
        for (cmd, id) in cmds.iter().zip(&ids) {
            assert_eq!(Command::from_id(*id, &FPS).as_ref(), Some(cmd), "{id}");
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), cmds.len());
        assert_eq!(Command::from_id(0, &FPS), None);
        assert_eq!(Command::from_id(u32::MAX, &FPS), None);
        // An fps index past the choices is not a command.
        assert_eq!(Command::from_id(Command::Fps(30).id(&FPS) + 4, &FPS), None);
        // Nor is an App audio pick past the room.
        assert_eq!(Command::AppPick(APP_IDS as usize).id(&FPS), 0);
        assert_eq!(Command::from_id(ID_APP + APP_IDS, &FPS), None);
        // The App audio commands themselves are never menu ids.
        for c in [
            Command::Discord(DiscordState::Own),
            Command::AppState("spotify".into(), AppState::Off),
            Command::AppPinned("spotify".into(), true),
            Command::DeviceChoice("{d}".into(), DeviceChoice::Mix),
        ] {
            assert_eq!(c.id(&FPS), 0, "{c:?}");
        }
    }

    #[test]
    fn open_window_is_command_11() {
        assert_eq!(Command::OpenWindow.id(&FPS), 11);
        assert_eq!(Command::from_id(11, &FPS), Some(Command::OpenWindow));
    }

    #[test]
    fn our_own_foreground_window_never_names_the_clip() {
        assert_eq!(save_name_source(1234, 99), NameSource::Foreground(1234));
        assert_eq!(save_name_source(99, 99), NameSource::LastGame);
        // No foreground window: app_name(0) is "unknown", as in stage 1.
        assert_eq!(save_name_source(0, 99), NameSource::Foreground(0));
    }

    #[test]
    fn last_game_key_mirrors_the_tracked_game() {
        let _serial = lock(&SERIAL);
        set_last_game_key("");
        assert_eq!(last_game_key(), None);
        set_last_game_key("overwatch");
        assert_eq!(last_game_key().as_deref(), Some("overwatch"));
        set_last_game_key("");
    }

    #[test]
    fn settings_apply_with_the_1_4_restart_rules() {
        let mut c = cfg();
        // Restarting settings.
        assert!(apply(&Command::Quality(Quality::Low), &mut c));
        assert_eq!(c.quality, Quality::Low);
        assert!(apply(&Command::Fps(120), &mut c));
        assert_eq!(c.fps, 120);
        assert!(apply(&Command::Backend("duplication"), &mut c));
        assert_eq!(c.capture_backend, "duplication");
        for t in [
            Toggle::SystemAudio,
            Toggle::Microphone,
            Toggle::AppAudioOnly,
        ] {
            let before = t.get(&c);
            assert!(apply(&Command::Toggle(t), &mut c), "{t:?}");
            assert_eq!(t.get(&c), !before, "{t:?}");
        }
        // Not restarting.
        assert!(!apply(&Command::BufferMinutes(20), &mut c));
        assert_eq!(c.buffer_minutes, 20);
        for t in [Toggle::SaveSound, Toggle::UpdateNotify] {
            let before = t.get(&c);
            assert!(!apply(&Command::Toggle(t), &mut c), "{t:?}");
            assert_eq!(t.get(&c), !before, "{t:?}");
        }
        assert!(!apply(&Command::Indicator("Off"), &mut c));
        assert!(!c.show_indicator);
        assert_eq!(c.indicator_style, "dot");
        assert!(!apply(&Command::Indicator("App icon"), &mut c));
        assert!(c.show_indicator);
        assert_eq!(c.indicator_style, "icon");
    }

    #[test]
    fn keep_discord_out_is_gone() {
        // No toggle and no menu entry with the old label, in either menu.
        assert!(
            Toggle::ALL
                .iter()
                .all(|t| t.label() != "Keep Discord out of clips")
        );
        assert!(
            Toggle::ALL
                .iter()
                .all(|t| !format!("{t:?}").to_lowercase().contains("discord"))
        );
        let c = cfg();
        for entries in [
            menu_entries(&c, true, true),
            full_menu_entries(&c, &FPS, true, false),
        ] {
            assert!(
                labels(&entries)
                    .iter()
                    .all(|l| !l.to_lowercase().contains("discord")),
                "{:?}",
                labels(&entries)
            );
        }
        // Nothing in this crate writes audioExclude any more.
        let src = include_str!("ui.rs");
        let writes = ["audio_", "exclude ="].concat();
        assert!(!src.contains(&writes));
        let settings = include_str!("window/settings.rs");
        assert!(!settings.contains(&writes));
    }

    /// The App audio commands' recorder: what the buffer was asked to do.
    #[derive(Default)]
    struct FakeAudio {
        calls: StdMutex<Vec<String>>,
    }

    impl AppAudio for FakeAudio {
        fn set_app_state(&self, key: &str, to: AppState) -> bool {
            lock(&self.calls).push(format!("state {key} {to:?}"));
            true
        }
        fn set_discord(&self, to: DiscordState) {
            lock(&self.calls).push(format!("discord {to:?}"));
        }
        fn set_app_pinned(&self, key: &str, pinned: bool) {
            lock(&self.calls).push(format!("pin {key} {pinned}"));
        }
    }

    fn app_audio_commands() -> [Command; 4] {
        [
            Command::Discord(DiscordState::Own),
            Command::AppState("spotify".into(), AppState::Off),
            Command::AppState("chrome".into(), AppState::Own),
            Command::AppPinned("chrome".into(), true),
        ]
    }

    #[test]
    fn app_toggle_requests_no_restart() {
        let mut c = cfg();
        let before = c.clone();
        for cmd in app_audio_commands() {
            assert!(!apply(&cmd, &mut c), "{cmd:?}");
        }
        assert_eq!(c, before, "the config is not touched");
        let audio = FakeAudio::default();
        let path = temp_config("no-restart");
        let store = Settings::new(cfg(), path.clone(), true);
        let keys = FakeKeys::default();
        for cmd in app_audio_commands() {
            assert!(
                !setting_or_app_audio(&store, &keys, &audio, &cmd),
                "{cmd:?}"
            );
        }
        assert_eq!(
            *lock(&audio.calls),
            [
                "discord Own",
                "state spotify Off",
                "state chrome Own",
                "pin chrome true"
            ]
        );
        // A config setting still goes the config way.
        assert!(setting_or_app_audio(
            &store,
            &keys,
            &audio,
            &Command::Quality(Quality::Low)
        ));
        assert_eq!(lock(&audio.calls).len(), 4);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn toggles_never_touch_config_json() {
        let path = temp_config("app-audio");
        let mut user = cfg();
        user.audio_exclude.push("Spotify.exe".into());
        user.discord_track = false;
        config::save(&user, &path);
        let original = std::fs::read(&path).unwrap();
        // Untrusted too: a re-read would be the first step of a config write.
        for trusted in [true, false] {
            let store = Settings::new(user.clone(), path.clone(), trusted);
            let keys = FakeKeys::default();
            let audio = FakeAudio::default();
            for cmd in app_audio_commands() {
                setting_or_app_audio(&store, &keys, &audio, &cmd);
            }
            assert_eq!(std::fs::read(&path).unwrap(), original, "trusted {trusted}");
            assert_eq!(*store.read(), user);
            assert!(lock(&keys.calls).is_empty());
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn discord_control_writes_apps_json_only() {
        let path = temp_config("discord-apps");
        let dir = path.parent().unwrap().to_path_buf();
        let user = cfg();
        config::save(&user, &path);
        let original = std::fs::read(&path).unwrap();
        let store = Settings::new(user.clone(), path.clone(), true);
        let buffer = ReplayBuffer::new(
            store.config.clone(),
            dir.join("buffer"),
            SEGMENT_SECONDS,
            Arc::new(|_: String| {}),
        );
        // apps.json goes to the temp dir, never the live %APPDATA%\DejaVu.
        let apps_dir = dir.join("data");
        std::fs::create_dir_all(&apps_dir).unwrap();
        buffer.set_data_dir_for_test(apps_dir.clone());
        let keys = FakeKeys::default();
        assert!(!setting_or_app_audio(
            &store,
            &keys,
            &buffer,
            &Command::Discord(DiscordState::Own)
        ));
        assert_eq!(buffer.app_map().discord, DiscordState::Own);
        // The shutdown flushes the apps writer.
        buffer.shutdown();
        let written = std::fs::read_to_string(apps_dir.join(dejavu_core::apps::APPS_FILE)).unwrap();
        let map = dejavu_core::apps::parse(&written).unwrap();
        assert_eq!(map.discord, DiscordState::Own, "{written}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "discordTrack untouched"
        );
        assert!(!store.read().discord_track);
        drop(buffer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_choice_round_trips() {
        let mut c = cfg();
        let pick = |c: &mut Config, id: &str, to: DeviceChoice| {
            apply(&Command::DeviceChoice(id.into(), to), c)
        };
        assert!(pick(&mut c, "{chat}", DeviceChoice::Mix));
        assert_eq!(
            (c.extra_audio_devices.clone(), c.extra_audio_tracks.clone()),
            (vec!["{chat}".to_string()], vec![])
        );
        assert_eq!(
            setting_checked(
                &Command::DeviceChoice("{CHAT}".into(), DeviceChoice::Mix),
                &c
            ),
            Some(true)
        );
        assert!(pick(&mut c, "{CHAT}", DeviceChoice::Track));
        assert_eq!(
            (c.extra_audio_devices.clone(), c.extra_audio_tracks.clone()),
            (vec![], vec!["{CHAT}".to_string()])
        );
        assert!(pick(&mut c, "{media}", DeviceChoice::Track));
        // The cap: a third own track is refused and nothing restarts.
        assert!(!pick(&mut c, "{aux}", DeviceChoice::Track));
        assert_eq!(c.extra_audio_tracks, ["{CHAT}", "{media}"]);
        assert!(c.extra_audio_devices.is_empty());
        assert!(pick(&mut c, "{chat}", DeviceChoice::Off));
        assert_eq!(c.extra_audio_tracks, ["{media}"]);
        // The same choice again changes nothing and restarts nothing.
        assert!(!pick(&mut c, "{media}", DeviceChoice::Track));
        // Through JSON and back.
        let back = reparsed(&c);
        assert_eq!(back.extra_audio_tracks, ["{media}"]);
        assert!(back.extra_audio_devices.is_empty());
    }

    #[test]
    fn checks_follow_the_config() {
        let c = cfg();
        let checked = |cmd: Command| setting_checked(&cmd, &c);
        assert_eq!(checked(Command::Quality(Quality::High)), Some(true));
        assert_eq!(checked(Command::Quality(Quality::Low)), Some(false));
        assert_eq!(checked(Command::Fps(60)), Some(true));
        assert_eq!(checked(Command::Fps(30)), Some(false));
        assert_eq!(checked(Command::BufferMinutes(5)), Some(true));
        assert_eq!(checked(Command::Backend("wgc")), Some(true));
        assert_eq!(checked(Command::Indicator("Red dot")), Some(true));
        assert_eq!(checked(Command::Toggle(Toggle::SystemAudio)), Some(true));
        assert_eq!(checked(Command::Toggle(Toggle::Microphone)), Some(false));
        assert_eq!(checked(Command::Save), None);
        assert_eq!(checked(Command::CaptureAuto), None);
        // A hand-edited quality outside the choices checks nothing.
        let mut odd = cfg();
        odd.quality = Quality::Other(7);
        for q in QUALITIES {
            assert_eq!(setting_checked(&Command::Quality(q), &odd), Some(false));
        }
    }

    #[test]
    fn capture_entries_list_auto_displays_then_windows() {
        let displays = vec![
            (
                "Generic PnP Monitor".to_string(),
                "\\\\.\\DISPLAY1".to_string(),
            ),
            ("LG".to_string(), "\\\\.\\DISPLAY2".to_string()),
        ];
        let windows = vec![(42isize, "R&D notes".to_string())];
        let e = capture_entries(displays.clone(), windows.clone());
        assert_eq!(
            e,
            [
                CaptureEntry::Auto,
                CaptureEntry::Display(
                    "\\\\.\\DISPLAY1".into(),
                    "Generic PnP Monitor (\\\\.\\DISPLAY1)".into()
                ),
                CaptureEntry::Display("\\\\.\\DISPLAY2".into(), "LG (\\\\.\\DISPLAY2)".into()),
                CaptureEntry::Sep,
                CaptureEntry::Window(42, "R&&D notes".into()),
            ]
        );
        // No windows, no separator.
        assert_eq!(capture_entries(displays, Vec::new()).last(), e.get(2));
        // Checks: a pinned window unchecks every display item.
        assert!(capture_checked(&e[0], "auto", 0));
        assert!(!capture_checked(&e[0], "auto", 42));
        assert!(!capture_checked(&e[4], "auto", 0));
        assert!(capture_checked(&e[4], "auto", 42));
        assert!(capture_checked(&e[2], "\\\\.\\DISPLAY2", 0));
        assert!(!capture_checked(&e[1], "\\\\.\\DISPLAY2", 0));
    }

    /// A unique temp dir per test: settings tests never touch the real config.json.
    fn temp_config(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dejavu-t21-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let dir = dejavu_core::testdir::remove_at_exit(dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        assert_ne!(path, paths::config_path());
        path
    }

    #[test]
    fn a_trusted_config_is_saved() {
        let path = temp_config("trusted");
        let store = Settings::new(cfg(), path.clone(), true);
        store.update(|c| c.fps = 120);
        store.persist();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"fps\": 120") || text.contains("\"fps\":120"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_unreadable_config_is_never_overwritten_with_defaults() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = temp_config("locked");
        let mut user = cfg();
        user.fps = 144;
        user.buffer_minutes = 25;
        config::save(&user, &path);
        let original = std::fs::read(&path).unwrap();

        // Started while the file could not be read: defaults in memory.
        let store = Settings::new(cfg(), path.clone(), false);
        {
            // Share mode 0: every other open fails with a sharing violation.
            let _lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            assert!(std::fs::read(&path).is_err());
            store.update(|c| c.quality = Quality::Low);
            store.persist();
        }
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(store.read().quality, Quality::Low);

        // Readable again: the next change re-reads the user's file first, then saves.
        store.update(|c| c.quality = Quality::Medium);
        store.persist();
        let c = store.read().clone();
        assert_eq!(
            (c.fps, c.buffer_minutes, c.quality),
            (144, 25, Quality::Medium)
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("144") && saved.contains("Medium"), "{saved}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A hotkey registry that records calls and refuses the bindings in `taken`.
    #[derive(Default)]
    struct FakeKeys {
        taken: Vec<HotkeyBinding>,
        registered: StdMutex<Option<HotkeyBinding>>,
        shot: StdMutex<Option<HotkeyBinding>>,
        calls: StdMutex<Vec<String>>,
    }

    impl Registrar for FakeKeys {
        fn register(&self, b: HotkeyBinding) -> bool {
            lock(&self.calls).push(format!("register {b}"));
            // One window: Windows refuses a combination its other id already holds.
            let ok = !self.taken.contains(&b) && *lock(&self.shot) != Some(b);
            *lock(&self.registered) = ok.then_some(b);
            ok
        }
        fn unregister(&self) {
            lock(&self.calls).push("unregister".into());
            *lock(&self.registered) = None;
        }
        fn register_shot(&self, b: Option<HotkeyBinding>) -> bool {
            let shown = b.map_or_else(|| "off".to_string(), |b| b.to_string());
            lock(&self.calls).push(format!("shot {shown}"));
            let ok =
                b.is_none_or(|b| !self.taken.contains(&b) && *lock(&self.registered) != Some(b));
            *lock(&self.shot) = if ok { b } else { None };
            ok
        }
    }

    #[test]
    fn the_screenshot_hotkey_rebinds_refuses_and_turns_off() {
        let path = temp_config("rebind-shot");
        config::save(&cfg(), &path);
        let original = std::fs::read(&path).unwrap();
        let keys = FakeKeys {
            taken: vec![binding("Win+G")],
            ..Default::default()
        };
        let store = Settings::new(cfg(), path.clone(), true);

        // The save hotkey's combination: refused before anything is touched.
        let why = rebind_shot(&store, &keys, Some(HotkeyBinding::DEFAULT_SAVE)).unwrap_err();
        assert_eq!(why, "Alt+F10 is the save hotkey.");
        assert!(lock(&keys.calls).is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // Taken by another app: the old one goes back, nothing is saved.
        let why = rebind_shot(&store, &keys, Some(binding("Win+G"))).unwrap_err();
        assert_eq!(why, "Win+G is taken by another app.");
        assert_eq!(*lock(&keys.calls), ["shot Win+G", "shot Alt+F11"]);
        assert_eq!(*lock(&keys.shot), Some(HotkeyBinding::DEFAULT_SCREENSHOT));
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // A numpad key: registered and saved.
        lock(&keys.calls).clear();
        rebind_shot(&store, &keys, Some(binding("Ctrl+NumPad1"))).unwrap();
        assert_eq!(*lock(&keys.calls), ["shot Ctrl+NumPad1"]);
        assert_eq!(
            store.read().screenshot_hotkey,
            Some(binding("Ctrl+NumPad1"))
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("\"screenshotHotkey\": \"Ctrl+NumPad1\""),
            "{saved}"
        );

        // Off: released and saved as "None".
        rebind_shot(&store, &keys, None).unwrap();
        assert_eq!(*lock(&keys.shot), None);
        assert_eq!(store.read().screenshot_hotkey, None);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("\"screenshotHotkey\": \"None\""), "{saved}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_save_hotkey_never_takes_the_screenshot_hotkey() {
        let path = temp_config("rebind-save-vs-shot");
        config::save(&cfg(), &path);
        let original = std::fs::read(&path).unwrap();
        let keys = FakeKeys::default();
        let store = Settings::new(cfg(), path.clone(), true);
        assert!(!rebind(&store, &keys, HotkeyBinding::DEFAULT_SCREENSHOT));
        assert!(lock(&keys.calls).is_empty(), "nothing unregistered");
        assert_eq!(store.read().save_hotkey, HotkeyBinding::DEFAULT_SAVE);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // With screenshots off the combination is free.
        rebind_shot(&store, &keys, None).unwrap();
        assert!(rebind(&store, &keys, HotkeyBinding::DEFAULT_SCREENSHOT));
        assert_eq!(store.read().save_hotkey, HotkeyBinding::DEFAULT_SCREENSHOT);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_screenshot_is_written_named_like_a_clip() {
        let d = dejavu_core::testdir::TestDir::new("dejavu-ui", "screenshot-write");
        let root = d.join("clips");
        let frame = dejavu_win::imaging::Rgba {
            width: 3,
            height: 2,
            pixels: [10u8, 20, 30, 255].repeat(6),
        };
        let _com = ComGuard::mta();
        let a = write_screenshot(&frame, &root, "Valorant").unwrap();
        let b = write_screenshot(&frame, &root, "Valorant").unwrap();
        let name = file_name(&a);
        assert!(
            name.starts_with("Valorant_") && name.ends_with(".png"),
            "{name}"
        );
        assert_ne!(
            a, b,
            "a second screenshot in the same second never overwrites"
        );
        let back = dejavu_win::imaging::decode_file(&a).unwrap();
        assert_eq!(back, frame);
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty());
    }

    fn binding(text: &str) -> HotkeyBinding {
        HotkeyBinding::parse(text).unwrap()
    }

    /// Holds `path` open with share mode 0: every other open fails.
    fn lock_file(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[test]
    fn a_rebind_never_writes_defaults_over_an_unreadable_config() {
        let path = temp_config("rebind-locked");
        let mut user = cfg();
        user.fps = 144;
        user.buffer_minutes = 25;
        user.save_hotkey = binding("Ctrl+F9");
        config::save(&user, &path);
        let original = std::fs::read(&path).unwrap();
        let keys = FakeKeys::default();

        // Started while the file could not be read: defaults in memory.
        let store = Settings::new(cfg(), path.clone(), false);
        {
            let _lock = lock_file(&path);
            assert!(rebind(&store, &keys, binding("Ctrl+Shift+S")));
        }
        // Live for the session, but the user's file is untouched.
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(*lock(&keys.registered), Some(binding("Ctrl+Shift+S")));
        assert_eq!(store.read().save_hotkey, binding("Ctrl+Shift+S"));

        // Readable again: the rebind re-reads the user's file before it saves.
        assert!(rebind(&store, &keys, binding("Ctrl+F8")));
        let c = store.read().clone();
        assert_eq!(
            (c.fps, c.buffer_minutes, c.save_hotkey),
            (144, 25, binding("Ctrl+F8"))
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        let (on_disk, _) = config::parse(&saved, &|s| s.to_string(), Path::new(r"C:\V"));
        assert_eq!(
            (on_disk.fps, on_disk.buffer_minutes, on_disk.save_hotkey),
            (144, 25, binding("Ctrl+F8"))
        );
        assert_eq!(*lock(&keys.registered), Some(binding("Ctrl+F8")));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_refused_rebind_restores_the_old_key_and_saves_nothing() {
        let path = temp_config("rebind-refused");
        config::save(&cfg(), &path);
        let original = std::fs::read(&path).unwrap();
        let keys = FakeKeys {
            taken: vec![binding("Win+G")],
            ..Default::default()
        };
        let store = Settings::new(cfg(), path.clone(), true);
        assert!(!rebind(&store, &keys, binding("Win+G")));
        assert_eq!(
            *lock(&keys.calls),
            ["unregister", "register Win+G", "register Alt+F10"]
        );
        assert_eq!(*lock(&keys.registered), Some(HotkeyBinding::DEFAULT_SAVE));
        assert_eq!(store.read().save_hotkey, HotkeyBinding::DEFAULT_SAVE);
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // An accepted one saves.
        assert!(rebind(&store, &keys, binding("Ctrl+Shift+S")));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("Ctrl+Shift+S"), "{saved}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `run_command` sends every Choice and Toggle through `App::apply_setting`, which
    /// is `setting_change` plus the restart it asks for: the tray's own path.
    #[test]
    fn run_command_is_the_tray_path() {
        let path = temp_config("run-command");
        let mut user = cfg();
        user.save_sound = true;
        config::save(&user, &path);
        let keys = FakeKeys::default();
        let store = Settings::new(cfg(), path.clone(), true);

        let restart = setting_change(&store, &keys, &Command::Toggle(Toggle::SaveSound));
        assert!(!restart, "save sound needs no restart");
        let saved = std::fs::read_to_string(&path).unwrap();
        let (on_disk, _) = config::parse(&saved, &|s| s.to_string(), Path::new(r"C:\V"));
        assert!(!on_disk.save_sound, "{saved}");

        assert!(setting_change(
            &store,
            &keys,
            &Command::Quality(Quality::Low)
        ));
        let saved = std::fs::read_to_string(&path).unwrap();
        let (on_disk, _) = config::parse(&saved, &|s| s.to_string(), Path::new(r"C:\V"));
        assert_eq!(on_disk.quality, Quality::Low);
        // No hotkey traffic for a settings pick on a trusted config.
        assert!(lock(&keys.calls).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The library glue behind the settings hook rescans once for a folder change
    /// and never for any other setting.
    #[test]
    fn root_change_rescans() {
        let path = temp_config("root-change");
        let store = Settings::new(cfg(), path.clone(), true);
        let keys = FakeKeys::default();
        let rescans = Arc::new(AtomicU32::new(0));
        let hooks = Hooks::new();
        let watch = {
            let r = rescans.clone();
            RootWatch::new(
                store.read().save_root.clone(),
                Box::new(move || {
                    r.fetch_add(1, Ordering::SeqCst);
                }),
            )
        };
        let s = store.clone();
        hooks.add(Arc::new(move || watch.check(&s.read().save_root.clone())));

        // ChangeFolder's apply step, then the hook as `run_command` fires it.
        assert!(apply_save_folder(&store, &keys, PathBuf::from(r"E:\Clips")));
        hooks.fire();
        assert_eq!(rescans.load(Ordering::SeqCst), 1);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains(r"E:\\Clips"), "{saved}");
        // Same folder again (a picker OK on the current root): no rescan.
        assert!(apply_save_folder(&store, &keys, PathBuf::from(r"E:\Clips")));
        hooks.fire();
        // A blank pick saves nothing.
        assert!(!apply_save_folder(&store, &keys, PathBuf::from("  ")));
        hooks.fire();
        // A toggle: no rescan.
        setting_change(&store, &keys, &Command::Toggle(Toggle::SaveSound));
        hooks.fire();
        assert_eq!(rescans.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[derive(Default)]
    struct FakeRecorder {
        window: AtomicIsize,
        calls: StdMutex<Vec<String>>,
    }

    impl CaptureRecorder for FakeRecorder {
        fn window_target(&self) -> isize {
            self.window.load(Ordering::SeqCst)
        }
        fn set_window_target(&self, window: isize) {
            lock(&self.calls).push(format!("window {window}"));
            self.window.store(window, Ordering::SeqCst);
        }
        fn restart(&self) {
            lock(&self.calls).push("restart".into());
        }
    }

    #[test]
    fn capture_display_and_window_commands() {
        let path = temp_config("capture");
        let store = Settings::new(cfg(), path.clone(), true);
        let keys = FakeKeys::default();
        let rec = FakeRecorder::default();
        let on_disk = || {
            let saved = std::fs::read_to_string(&path).unwrap();
            config::parse(&saved, &|s| s.to_string(), Path::new(r"C:\V")).0
        };

        // A display is saved, and a running display capture restarts on it.
        capture_change(
            &store,
            &keys,
            &rec,
            &Command::CaptureDisplay(r"\\.\DISPLAY2".into()),
        );
        assert_eq!(store.read().capture_target, r"\\.\DISPLAY2");
        assert_eq!(on_disk().capture_target, r"\\.\DISPLAY2");
        assert_eq!(*lock(&rec.calls), ["restart"]);

        // A window is not saved; the buffer gets it as its window target.
        let before = std::fs::read(&path).unwrap();
        capture_change(&store, &keys, &rec, &Command::CaptureWindow(0x1234));
        assert_eq!(rec.window_target(), 0x1234);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a window pick is not persisted"
        );
        assert_eq!(store.read().capture_target, r"\\.\DISPLAY2");

        // Back to auto: saved, and the pinned window is let go instead of a restart.
        lock(&rec.calls).clear();
        capture_change(&store, &keys, &rec, &Command::CaptureAuto);
        assert_eq!(on_disk().capture_target, "auto");
        assert_eq!(*lock(&rec.calls), ["window 0"]);

        // Neither is a menu item; anything else is ignored.
        assert_eq!(Command::CaptureDisplay("x".into()).id(&FPS), 0);
        assert_eq!(Command::CaptureWindow(5).id(&FPS), 0);
        lock(&rec.calls).clear();
        capture_change(&store, &keys, &rec, &Command::Save);
        assert!(lock(&rec.calls).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_menu_change_after_a_reread_registers_the_files_hotkey() {
        let path = temp_config("reread-hotkey");
        let mut user = cfg();
        user.save_hotkey = binding("Ctrl+F9");
        user.fps = 144;
        config::save(&user, &path);
        let keys = FakeKeys::default();
        // Defaults in memory, and the default hotkey is what got registered.
        let store = Settings::new(cfg(), path.clone(), false);
        edit(&store, &keys, |c| c.quality = Quality::Low);
        assert_eq!(*lock(&keys.registered), Some(binding("Ctrl+F9")));
        let c = store.read().clone();
        assert_eq!((c.fps, c.quality), (144, Quality::Low));

        // Trusted from here on: no further re-read, no re-registration.
        lock(&keys.calls).clear();
        edit(&store, &keys, |c| c.fps = 30);
        assert!(lock(&keys.calls).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_reread_that_swaps_the_two_hotkeys_registers_both() {
        let d = dejavu_core::testdir::TestDir::new("dejavu-ui", "reread-swap");
        let path = d.join("config.json");
        let mut user = cfg();
        user.save_hotkey = binding("Ctrl+F9");
        user.screenshot_hotkey = Some(HotkeyBinding::DEFAULT_SAVE);
        config::save(&user, &path);
        // The defaults were registered at startup.
        let keys = FakeKeys {
            registered: StdMutex::new(Some(HotkeyBinding::DEFAULT_SAVE)),
            shot: StdMutex::new(Some(HotkeyBinding::DEFAULT_SCREENSHOT)),
            ..Default::default()
        };
        let store = Settings::new(cfg(), path.clone(), false);
        edit(&store, &keys, |c| c.quality = Quality::Low);
        assert_eq!(*lock(&keys.registered), Some(binding("Ctrl+F9")));
        assert_eq!(*lock(&keys.shot), Some(HotkeyBinding::DEFAULT_SAVE));
        let c = store.read().clone();
        assert_eq!(
            (c.save_hotkey, c.screenshot_hotkey),
            (binding("Ctrl+F9"), Some(HotkeyBinding::DEFAULT_SAVE))
        );
    }

    #[test]
    fn a_reread_that_hits_a_read_error_stays_untrusted() {
        let path = temp_config("reread-race");
        let mut user = cfg();
        user.fps = 144;
        config::save(&user, &path);
        let original = std::fs::read(&path).unwrap();
        let store = Settings::new(cfg(), path.clone(), false);
        {
            let _lock = lock_file(&path);
            assert!(!store.reconcile());
            store.update(|c| c.fps = 30);
            store.persist();
        }
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // The next change re-reads, so the session-only fps 30 gives way to the file.
        assert!(store.reconcile());
        assert_eq!(store.read().fps, 144);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn item(menu: HMENU, pos: u32) -> (u32, String, bool) {
        let mut text = [0u16; 128];
        let mut info = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_FTYPE | MIIM_ID | MIIM_STRING,
            dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
            cch: text.len() as u32,
            ..Default::default()
        };
        unsafe { GetMenuItemInfoW(menu, pos, true, &mut info) }.unwrap();
        let label = String::from_utf16_lossy(&text[..info.cch as usize]);
        (info.wID, label, (info.fType & MFT_RADIOCHECK).0 != 0)
    }

    #[test]
    #[ignore = "desktop"]
    fn builds_the_native_quick_menu() {
        // Two apps and the Discord control, as the snapshot would give them.
        let apps = vec![
            window::apps::TrayApp {
                label: "Spotify & Co".into(),
                choices: vec![
                    (
                        Command::AppState("spotify".into(), AppState::Off),
                        "Off".into(),
                        false,
                    ),
                    (
                        Command::AppState("spotify".into(), AppState::Mix),
                        "Mix".into(),
                        true,
                    ),
                    (
                        Command::AppState("spotify".into(), AppState::Own),
                        "Own track".into(),
                        false,
                    ),
                ],
                note: Some(window::apps::NO_SLOT.into()),
            },
            window::apps::TrayApp {
                label: "Discord".into(),
                choices: vec![
                    (Command::Discord(DiscordState::Off), "Off".into(), true),
                    (
                        Command::Discord(DiscordState::Own),
                        "Own track".into(),
                        false,
                    ),
                ],
                note: None,
            },
        ];
        let (menu, capture, picks) =
            build_menu(MenuShape::Quick, &cfg(), &FPS, true, false, &apps).unwrap();
        assert_eq!(picks.len(), 5);
        assert_eq!(picks[4], Command::Discord(DiscordState::Own));
        unsafe {
            assert!(capture.is_invalid());
            assert_eq!(GetMenuItemCount(Some(menu)), 8);
            // Open DejaVu is the bold default.
            assert_eq!(
                GetMenuDefaultItem(menu, 0, GET_MENU_DEFAULT_ITEM_FLAGS(0)),
                ID_OPEN_WINDOW
            );
            assert_eq!(item(menu, 0).1, "Open DejaVu");
            assert_eq!(item(menu, 1).1, "Save now\tAlt+F10");
            assert_eq!(
                item(menu, 2),
                (ID_SCREENSHOT, "Save screenshot	Alt+F11".to_string(), false)
            );
            assert_eq!(item(menu, 5).1, "App audio");
            assert_eq!(
                item(menu, 6),
                (ID_OPEN_FOLDER, "Open clips folder".to_string(), false)
            );
            assert_eq!(item(menu, 7), (ID_EXIT, "Exit".to_string(), false));
            // App audio is the one submenu: capture and every setting live in the window.
            for pos in [0, 1, 2, 3, 4, 6, 7] {
                assert!(GetSubMenu(menu, pos).is_invalid(), "{pos}");
            }
            let audio = GetSubMenu(menu, 5);
            // Two apps, a separator, More...
            assert_eq!(GetMenuItemCount(Some(audio)), 4);
            assert_eq!(item(audio, 0).1, "Spotify && Co");
            assert_eq!(
                item(audio, 3),
                (ID_APPS_MORE, "More\u{2026}".to_string(), false)
            );
            let spotify = GetSubMenu(audio, 0);
            assert_eq!(
                GetMenuItemCount(Some(spotify)),
                4,
                "three states and the note"
            );
            let (id, label, radio) = item(spotify, 1);
            assert_eq!((label.as_str(), radio), ("Mix", true));
            assert_eq!(Command::from_id(id, &FPS), Some(Command::AppPick(1)));
            assert_eq!(
                windows::Win32::UI::WindowsAndMessaging::GetMenuState(spotify, id, MF_BYCOMMAND)
                    & MF_CHECKED.0,
                MF_CHECKED.0
            );
            assert_eq!(item(spotify, 3).1, window::apps::NO_SLOT);
            let discord = GetSubMenu(audio, 1);
            assert_eq!(GetMenuItemCount(Some(discord)), 2, "Off and Own track only");
            let _ = DestroyMenu(menu);
        }
    }

    #[test]
    #[ignore = "desktop"]
    fn builds_the_native_menu_and_the_capture_submenu() {
        let (menu, capture, _) =
            build_menu(MenuShape::Full, &cfg(), &FPS, true, false, &[]).unwrap();
        unsafe {
            // One native item per entry; the entry list itself is pinned by the label test.
            let entries = full_menu_entries(&cfg(), &FPS, true, false).len() as i32;
            assert_eq!(entries, 23);
            assert_eq!(GetMenuItemCount(Some(menu)), entries);
            // The fallback is stage 1's menu: Save replay is the bold default again.
            assert_eq!(
                GetMenuDefaultItem(menu, 0, GET_MENU_DEFAULT_ITEM_FLAGS(0)),
                ID_SAVE
            );
            assert_eq!(item(menu, 0).1, "Save replay\tAlt+F10");
            assert_eq!(item(menu, 3).1, "Capture");
            assert_eq!(GetSubMenu(menu, 3), capture);
            // Choice submenus are radio items; toggles are plain checks.
            let quality = GetSubMenu(menu, 5);
            let (id, label, radio) = item(quality, 2);
            assert_eq!((label.as_str(), radio), ("High", true));
            assert_eq!(
                Command::from_id(id, &FPS),
                Some(Command::Quality(Quality::High))
            );
            let (id, label, radio) = item(menu, 8);
            assert_eq!((label.as_str(), radio), ("System audio", false));
            assert_eq!(
                Command::from_id(id, &FPS),
                Some(Command::Toggle(Toggle::SystemAudio))
            );

            rebuild_capture(capture);
            let displays = native::list_displays();
            let windows = native::list_windows(CAPTURE_WINDOWS);
            let expected = capture_entries(displays, windows);
            assert_eq!(GetMenuItemCount(Some(capture)) as usize, expected.len());
            let (id, label, radio) = item(capture, 0);
            assert_eq!(
                (id, label.as_str(), radio),
                (ID_CAPTURE_AUTO, "Auto (active display)", true)
            );
            // A second open replaces the items instead of appending.
            rebuild_capture(capture);
            assert!(GetMenuItemCount(Some(capture)) as usize <= expected.len() + 1);
            let _ = DestroyMenu(menu);
        }
    }

    #[test]
    #[ignore = "desktop"]
    fn posts_run_in_order_on_the_shell_thread_and_exit_ends_the_loop() {
        use std::sync::atomic::AtomicBool;
        let _serial = lock(&SERIAL);
        let ran = Arc::new(StdMutex::new(Vec::new()));
        let shell_thread = std::thread::spawn({
            let ran = ran.clone();
            move || {
                let shell = Shell::new().unwrap();
                let me = std::thread::current().id();
                for i in 0..3 {
                    let ran = ran.clone();
                    // Posted from another thread, as the workers will.
                    std::thread::spawn(move || {
                        // No assert inside the job: a caught panic would open the
                        // error dialog and hang the test.
                        post(move || lock(&ran).push((i, std::thread::current().id() == me)))
                    })
                    .join()
                    .unwrap();
                }
                exit(ExitReason::TrayExit);
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    unsafe { DispatchMessageW(&msg) };
                }
                drop(shell);
            }
        });
        shell_thread.join().unwrap();
        assert_eq!(*lock(&ran), vec![(0, true), (1, true), (2, true)]);
        // After teardown, posts are dropped again.
        let late = Arc::new(AtomicBool::new(false));
        let l = late.clone();
        post(move || l.store(true, Ordering::SeqCst));
        assert!(lock(&QUEUE).is_empty());
        assert!(!late.load(Ordering::SeqCst));
    }

    fn set_profile(id: &str, fps: Option<u32>, quality: Option<Quality>, hdr: HdrPref) -> Command {
        Command::SetProfile {
            id: id.into(),
            fps,
            quality,
            hdr,
        }
    }

    fn reparsed(c: &Config) -> Config {
        config::parse(&config::to_json(c), &|s| s.to_string(), Path::new(r"C:\V")).0
    }

    #[test]
    fn set_profile_round_trips() {
        let mut c = cfg();
        let cmd = set_profile("eldenring", Some(120), Some(Quality::Low), HdrPref::On);
        assert!(!apply(&cmd, &mut c), "a profile never restarts from the UI");
        let want = GameProfileCfg {
            fps: Some(120),
            quality: Some(Quality::Low),
            hdr: HdrPref::On,
        };
        assert_eq!(c.game_profiles["eldenring"], want);
        let back = reparsed(&c);
        assert_eq!(back.game_profiles["eldenring"], want);
        assert_eq!(back.game_profiles.len(), 1);
        // Setting it again replaces it, under one key, whatever the id's spelling.
        let again = set_profile("EldenRing.exe", None, None, HdrPref::Off);
        apply(&again, &mut c);
        assert_eq!(c.game_profiles.len(), 1, "{:?}", c.game_profiles);
    }

    /// `Global` is `None`, never a copy of the global value.
    #[test]
    fn global_writes_none() {
        let mut c = cfg();
        c.fps = 60;
        c.quality = Quality::High;
        apply(&set_profile("g", None, None, HdrPref::Off), &mut c);
        let p = &reparsed(&c).game_profiles["g"];
        assert_eq!((p.fps, p.quality), (None, None));
        // Changing the global setting later moves the game with it.
        c.fps = 120;
        let resolved =
            dejavu_core::profiles::resolve(&c, Some(("g", &c.game_profiles["g"])), false);
        assert_eq!(resolved.fps, 120);
    }

    #[test]
    fn profile_hdr_on_off_persists() {
        let mut c = cfg();
        for hdr in [HdrPref::On, HdrPref::Off] {
            apply(&set_profile("g", None, None, hdr), &mut c);
            assert_eq!(reparsed(&c).game_profiles["g"].hdr, hdr);
        }
    }

    #[test]
    fn clear_profile_removes_it() {
        let mut c = cfg();
        apply(
            &set_profile(r"a|c:\x.exe", Some(30), None, HdrPref::On),
            &mut c,
        );
        apply(&set_profile("b", Some(30), None, HdrPref::Off), &mut c);
        assert!(!apply(&Command::ClearProfile(r"a|C:\X.exe".into()), &mut c));
        assert_eq!(c.game_profiles.len(), 1);
        assert!(c.game_profiles.contains_key("b"));
        assert!(!reparsed(&c).game_profiles.contains_key(r"a|c:\x.exe"));
    }

    #[test]
    fn profile_commands_are_not_menu_items() {
        let fps = [30, 60];
        assert_eq!(set_profile("g", None, None, HdrPref::Off).id(&fps), 0);
        assert_eq!(Command::ClearProfile("g".into()).id(&fps), 0);
    }

    /// The profile switch log names the game as the library does.
    #[test]
    fn game_namer_names_the_game() {
        let dir = dejavu_core::testdir::TestDir::adopt(
            std::env::temp_dir().join(format!("dejavu-namer-{}", std::process::id())),
        );
        let settings = Settings::new(cfg(), dir.join("config.json"), true);
        let buffer = ReplayBuffer::new(
            settings.config.clone(),
            dir.join("buffer"),
            SEGMENT_SECONDS,
            Arc::new(|_: String| {}),
        );
        assert_eq!(buffer.game_label("eldenring"), "eldenring");
        buffer.set_game_namer(Some(Arc::new(|k: &str| format!("Name of {k}"))));
        assert_eq!(buffer.game_label("eldenring"), "Name of eldenring");
        buffer.set_game_namer(None);
        assert_eq!(buffer.game_label("x"), "x");
    }
}
