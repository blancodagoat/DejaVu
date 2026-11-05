//! The shell thread: a hidden top-level window, the tray icon, cross-thread posts and
//! the exit sequence (Program.cs `Main` after the handlers, plus the TrayContext and
//! SystemTheme plumbing).

use std::any::Any;
use std::cell::Cell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::time::Duration;

use dejavu_core::log;
use dejavu_win::com::{ComGuard, lock};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFY_ICON_MESSAGE,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, MB_ICONWARNING, MB_OK,
    MF_STRING, MSG, MSGFLT_ALLOW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
    TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE,
    WM_SYSCOLORCHANGE, WM_THEMECHANGED, WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCSTR, Result, w};

use crate::theme;

/// A queued `post`: runs `f` on the shell thread.
const WM_APP_POST: u32 = WM_APP + 30;
/// The tray icon's callback message.
const WM_APP_TRAY: u32 = WM_APP + 31;
const TRAY_ID: u32 = 1;
const ID_EXIT: i32 = 1;
const WATCHDOG: Duration = Duration::from_secs(10);

type Job = Box<dyn FnOnce() + Send>;

/// The shell window, 0 while none exists. Stored as `isize`: `HWND` is not `Send`.
static SHELL_HWND: AtomicIsize = AtomicIsize::new(0);
static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// The taskbar shade the tray icon was last drawn for (shell thread only).
    static LIGHT: Cell<bool> = const { Cell::new(true) };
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
#[allow(dead_code)] // The tray menu's Exit quits in place; the quit event (Task 16) calls this.
pub fn exit() {
    post(|| unsafe { PostQuitMessage(0) });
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
            // Legacy (version 0) callback: the mouse message is the whole lParam.
            if lparam.0 as u32 == WM_RBUTTONUP {
                show_menu(hwnd);
            }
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
    let text = HSTRING::from(dejavu_core::panic::payload_text(payload));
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
    for (dst, src) in data.szTip.iter_mut().zip("DejaVu".encode_utf16()) {
        *dst = src;
    }
    unsafe { Shell_NotifyIconW(message, &data) }.as_bool()
}

/// The right-click menu: only Exit for now.
fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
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
        if cmd.0 == ID_EXIT {
            PostQuitMessage(0);
        }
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
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex as StdMutex};

    /// One test at a time owns the process-wide shell statics.
    static SERIAL: StdMutex<()> = StdMutex::new(());

    #[test]
    fn post_before_the_shell_is_dropped() {
        let _serial = lock(&SERIAL);
        post(|| panic!("must never run"));
        assert!(lock(&QUEUE).is_empty());
    }

    #[test]
    #[ignore = "desktop"]
    fn posts_run_in_order_on_the_shell_thread_and_exit_ends_the_loop() {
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
