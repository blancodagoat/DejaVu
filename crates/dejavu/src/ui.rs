//! The shell thread: a hidden top-level window, the tray icon, cross-thread posts, the
//! app wiring and the exit sequence (Program.cs `Main` after the handlers, TrayContext
//! and the SystemTheme plumbing).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard};
use std::time::Duration;

use dejavu_core::config::{self, Config};
use dejavu_core::log;
use dejavu_core::panic::payload_text;
use dejavu_core::text::fit_utf16;
use dejavu_core::ui::{BalloonState, Click, tray_tip};
use dejavu_win::buffer::ReplayBuffer;
use dejavu_win::com::{ComGuard, lock, spawn_mta};
use dejavu_win::{native, paths};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_NONE, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFY_ICON_INFOTIP_FLAGS,
    NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, MB_ICONWARNING, MB_OK,
    MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SW_SHOWNORMAL, SetForegroundWindow,
    SetMenuDefaultItem, SetTimer, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
    TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_LBUTTONDBLCLK, WM_MBUTTONDBLCLK,
    WM_NULL, WM_RBUTTONDBLCLK, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCSTR, PCWSTR, Result, w};

use crate::hotkeys::{HotkeyThread, Signal};
use crate::single_instance::Instance;
use crate::{chime, theme};

/// A queued `post`: runs `f` on the shell thread.
const WM_APP_POST: u32 = WM_APP + 30;
/// The tray icon's callback message.
const WM_APP_TRAY: u32 = WM_APP + 31;
const TRAY_ID: u32 = 1;
const ID_EXIT: i32 = 1;
const ID_SAVE: i32 = 2;
const ID_PAUSE: i32 = 3;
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
/// A pending update balloon's click action (Task 26 sets it).
type Update = Box<dyn FnOnce()>;

/// The shell window, 0 while none exists. Stored as `isize`: `HWND` is not `Send`.
static SHELL_HWND: AtomicIsize = AtomicIsize::new(0);
static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// The first instance's mutex ownership, kept for the life of the process.
static INSTANCE: OnceLock<Instance> = OnceLock::new();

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
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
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
    app.start(shell.hwnd());

    let mut msg = MSG::default();
    // 0 is WM_QUIT, -1 an error: either ends the loop.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    log::write("exiting");

    // Shutting down flushes the last segment through Media Foundation and the audio
    // device, and either can wedge on a dead device: the tray icon vanished and the
    // process lived on (1.4 issue #4). Teardown gets a bounded window, inside the 15 s
    // a --takeover relaunch waits, and then the process goes regardless.
    let _ = std::thread::Builder::new()
        .name("DejaVu shutdown watchdog".into())
        .spawn(|| {
            dejavu_core::panic::contained("DejaVu shutdown watchdog", || {
                std::thread::sleep(WATCHDOG);
                log::write("shutdown timed out; forcing exit");
                std::process::exit(1);
            });
        });

    // Tray first, so the icon is gone the moment the user clicked Exit, then the
    // buffer (Task 26 inserts the notifier before it), then the hotkey thread.
    shell.remove_tray();
    APP.with(|a| a.borrow_mut().take());
    app.shutdown();
    drop(shell);
    0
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

/// Ends the shell's message loop, from any thread. A `PostQuitMessage` on the caller's
/// thread would only end that thread's loop.
pub fn exit() {
    post(|| unsafe { PostQuitMessage(0) });
}

/// Shows a balloon. Callable from any thread: the balloon state belongs to the shell
/// thread, so this goes through `post`.
pub fn balloon(title: &str, text: &str, icon: Icon) {
    let (title, text) = (title.to_owned(), text.to_owned());
    post(move || show_balloon(&title, &text, icon));
}

/// A failure balloon whose click opens a prefilled GitHub issue in the browser: the
/// user reviews and submits it there, or closes the tab; the app sends nothing.
pub fn failure_balloon(title: &str, text: &str, icon: Icon) {
    let (title, text) = (title.to_owned(), text.to_owned());
    post(move || show_failure_balloon(&title, &text, icon));
}

/// The recorder and its controls (TrayContext's state). Cheap to clone; every clone
/// shares the same buffer, config and hotkey thread.
#[derive(Clone)]
pub struct App {
    config: Arc<RwLock<Config>>,
    buffer: ReplayBuffer,
    saving: Arc<AtomicBool>,
    hotkeys: Arc<Mutex<Option<HotkeyThread>>>,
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
        let (config, _first_run) = config::load(
            &paths::config_path(),
            &expand_env,
            &paths::default_save_root(),
        );
        let config = Arc::new(RwLock::new(config));
        let buffer = ReplayBuffer::new(
            config.clone(),
            paths::buffer_dir(),
            SEGMENT_SECONDS,
            Arc::new(|msg: String| failure_balloon("Recording failed", &msg, Icon::Error)),
        );
        App {
            config,
            buffer,
            saving: Arc::new(AtomicBool::new(false)),
            hotkeys: Arc::new(Mutex::new(None)),
        }
    }

    fn cfg(&self) -> RwLockReadGuard<'_, Config> {
        self.config.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The rest of the TrayContext ctor: hotkeys, signals, recovery, the pulse.
    fn start(&self, shell: HWND) {
        let binding = self.cfg().save_hotkey;
        let me = self.clone();
        let (hotkeys, hotkey_ok) = HotkeyThread::spawn(
            binding,
            Box::new(move || me.request_save()),
            Box::new(|signal| match signal {
                Signal::ShowSettings => balloon(
                    "DejaVu is already running",
                    "Right-click the tray icon.",
                    Icon::Info,
                ),
                // Posted to the shell: a PostQuitMessage here would only end the
                // hotkey thread's loop.
                Signal::Quit => exit(),
            }),
        );
        if let Some(instance) = INSTANCE.get() {
            instance.listen(hotkeys.hwnd());
        }
        *lock(&self.hotkeys) = Some(hotkeys);

        self.spawn_startup();

        // The corner dot (Task 23) and the tooltip poll the real state so they can
        // never assert "recording" over a buffer that gave up, or "paused" over one
        // that auto-recovered.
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
            if let Some(path) = recovered {
                let file = file_name(&path);
                post(move || {
                    LAST_SAVED.with(|l| *l.borrow_mut() = Some(path));
                    show_balloon(
                        "Replay recovered",
                        &format!("Saved what the last session buffered: {file}"),
                        Icon::Info,
                    );
                });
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
    /// save runs is ignored. Nothing here blocks, logs or snapshots processes before
    /// the worker exists: this runs on the hotkey thread.
    pub fn request_save(&self) {
        if self
            .saving
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let reset = SavingReset(self.saving.clone());
        // Captured before anything else: once saving starts the foreground app is the
        // only trace of what the clip is about. Only the pid here; the name needs a
        // process snapshot, which the worker takes.
        let pid = native::foreground_pid();
        let app = self.clone();
        spawn_mta("DejaVu save", move || {
            let _reset = reset;
            // The gap between the press and this line is a stalled hotkey thread, the
            // gap between this line and "saved" the honest wall clock a user feels.
            log::write("save requested");
            let name = native::app_name(pid);
            let result = catch_unwind(AssertUnwindSafe(|| app.buffer.save(&name)))
                .unwrap_or_else(|payload| Err(payload_text(&*payload).to_string()));
            match result {
                Ok(path) => {
                    let mb = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) / 1024 / 1024;
                    let file = file_name(&path);
                    log::write(&format!("saved {file} ({mb} MB)"));
                    // The chime before the balloon: it is the one signal a fullscreen
                    // game does not suppress.
                    if app.cfg().save_sound {
                        chime::success();
                    }
                    post(move || {
                        LAST_SAVED.with(|l| *l.borrow_mut() = Some(path));
                        show_balloon("Replay saved", &file, Icon::None);
                    });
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

    /// Exit teardown after the tray is gone: the buffer, then the hotkey thread.
    fn shutdown(&self) {
        self.buffer.shutdown();
        let hotkeys = lock(&self.hotkeys).take();
        if let Some(h) = hotkeys {
            h.shutdown();
        }
    }
}

/// The shell thread's `App`, if it is built.
fn app() -> Option<App> {
    APP.with(|a| a.borrow().clone())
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

    /// Removes the tray icon now (the first exit step). Dropping repeats it harmlessly.
    pub fn remove_tray(&self) {
        notify(self.hwnd(), NIM_DELETE);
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
                WM_LBUTTONDBLCLK | WM_MBUTTONDBLCLK | WM_RBUTTONDBLCLK => open_save_folder(hwnd),
                NIN_BALLOONUSERCLICK => balloon_clicked(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == PULSE_TIMER => {
            sync_pause_ui();
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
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
    let text = HSTRING::from(payload_text(payload));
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
        hIcon: theme::tray_icon(LIGHT.with(Cell::get)),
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
        &format!("{text} Click to report this on GitHub."),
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
    let flags: NOTIFY_ICON_INFOTIP_FLAGS = match icon {
        Icon::None => NIIF_NONE,
        Icon::Info => NIIF_INFO,
        Icon::Warning => NIIF_WARNING,
        Icon::Error => NIIF_ERROR,
    };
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

/// `NIN_BALLOONUSERCLICK`: update, then report, then reveal.
fn balloon_clicked() {
    // Taken before acting: the action may show a balloon of its own.
    let click = BALLOON.with(|b| b.borrow_mut().click());
    match click {
        Click::Update(update) => update(),
        // Task 26 opens the prefilled issue here.
        Click::Report(title) => log::write(&format!("issue report requested: {title}")),
        Click::Reveal => reveal_last_saved(),
    }
}

/// Selects the last saved or recovered clip in Explorer.
fn reveal_last_saved() {
    let Some(path) = LAST_SAVED.with(|l| l.borrow().clone()) else {
        return;
    };
    if !path.is_file() {
        return;
    }
    // By full path: the exe may sit in a game folder, next to anything.
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        return;
    }
    let explorer = PathBuf::from(String::from_utf16_lossy(&buf[..n])).join("explorer.exe");
    // Verbatim, as 1.4 passed it: Rust's own argument quoting would wrap the whole
    // `/select,"…"` in a second pair of quotes, which explorer does not parse.
    let mut arg = OsString::from("/select,\"");
    arg.push(path.as_os_str());
    arg.push("\"");
    if let Err(e) = std::process::Command::new(explorer).raw_arg(&arg).spawn() {
        log::write(&format!("reveal failed: {e}"));
    }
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

/// Re-syncs the pause item and the tooltip with the buffer's real state. Task 23 adds
/// the indicator calls.
fn sync_pause_ui() {
    let Some(app) = app() else { return };
    let running = app.buffer.running();
    RUNNING.with(|r| r.set(running));
    let tip = tray_tip(running);
    if TIP.with(|t| t.replace(tip)) != tip {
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

/// The right-click menu for this stage: save, pause, exit (Task 21 builds the rest).
fn show_menu(hwnd: HWND) {
    let app = app();
    let hotkey = app
        .as_ref()
        .map(|a| a.cfg().save_hotkey.to_string())
        .unwrap_or_default();
    let save = HSTRING::from(format!("Save replay\t{hotkey}"));
    let pause = if RUNNING.with(Cell::get) {
        w!("Pause buffering")
    } else {
        w!("Resume buffering")
    };
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_SAVE as usize, &save);
        // The default item is drawn bold, as 1.4's was.
        let _ = SetMenuDefaultItem(menu, ID_SAVE as u32, 0);
        let _ = AppendMenuW(menu, MF_STRING, ID_PAUSE as usize, pause);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT as usize, w!("Exit"));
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
        let _ = DestroyMenu(menu);
        cmd.0
    };
    match cmd {
        ID_SAVE => {
            if let Some(app) = app {
                app.request_save();
            }
        }
        ID_PAUSE => toggle_pause(),
        ID_EXIT => unsafe { PostQuitMessage(0) },
        _ => {}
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// One test at a time owns the process-wide shell statics.
    static SERIAL: StdMutex<()> = StdMutex::new(());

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
                exit();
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
}
