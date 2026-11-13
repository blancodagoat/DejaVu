//! The global save and screenshot hotkeys and the single-instance signals (port of
//! HotkeyWindow.cs; the screenshot hotkey is new in 2.0).
//!
//! Deviation 1: the window lives on its own thread, `DejaVu hotkeys`, so a busy shell
//! thread (an open tray menu, a modal folder picker, a settings restart) can never delay
//! a save. Nothing on this thread blocks: `on_press` must hand its work to another
//! thread at once, and must not log or take process snapshots before it does.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use dejavu_core::hotkey::HotkeyBinding;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SendMessageW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_HOTKEY, WNDCLASSEXW,
};
use windows::core::w;

/// Posted by the single-instance watcher: a second launch wants the settings.
pub const WM_APP_SHOW_SETTINGS: u32 = WM_APP + 17;
/// Posted by the single-instance watcher: the named quit event was set.
pub const WM_APP_QUIT: u32 = WM_APP + 18;
/// `register` from another thread: wParam = fsModifiers, lParam = virtual key.
const WM_APP_REGISTER: u32 = WM_APP + 20;
const WM_APP_UNREGISTER: u32 = WM_APP + 21;
const WM_APP_SHUTDOWN: u32 = WM_APP + 22;
/// `register_screenshot` from another thread: wParam = fsModifiers, lParam = virtual key.
const WM_APP_REGISTER_SHOT: u32 = WM_APP + 23;
const WM_APP_UNREGISTER_SHOT: u32 = WM_APP + 24;

/// 1.4's `HotkeyId.Save`.
const SAVE_ID: i32 = 1;
/// The screenshot hotkey (2.0).
const SHOT_ID: i32 = 2;
const JOIN_WAIT: Duration = Duration::from_secs(2);

/// Which hotkey was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Save,
    Screenshot,
}

impl Press {
    /// `WM_HOTKEY`'s wParam is the id the key was registered under. Anything but the
    /// screenshot id is a save, as every press was in 1.x.
    fn from_id(id: usize) -> Press {
        if id == SHOT_ID as usize {
            Press::Screenshot
        } else {
            Press::Save
        }
    }
}

/// What a later launch or an outside manager asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    ShowSettings,
    Quit,
}

struct Handlers {
    on_press: Box<dyn Fn(Press) + Send>,
    on_signal: Box<dyn Fn(Signal) + Send>,
}

thread_local! {
    /// The callbacks, owned by the hotkey thread for the life of its window.
    static HANDLERS: RefCell<Option<Handlers>> = const { RefCell::new(None) };
}

/// The hotkey thread and its message-only window `DejaVu.HotkeyWindow`.
pub struct HotkeyThread {
    /// 0 when the window could not be created. `isize`: `HWND` is not `Send`.
    hwnd: isize,
    done: Option<mpsc::Receiver<()>>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyThread {
    /// Starts the thread and registers `b`. The bool is whether the registration
    /// succeeded (false for an invalid binding or one another app holds).
    pub fn spawn(
        b: HotkeyBinding,
        on_press: Box<dyn Fn(Press) + Send>,
        on_signal: Box<dyn Fn(Signal) + Send>,
    ) -> (HotkeyThread, bool) {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<(isize, bool)>(1);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handlers = Handlers {
            on_press,
            on_signal,
        };
        let spawned = std::thread::Builder::new()
            .name("DejaVu hotkeys".into())
            .spawn(move || {
                dejavu_core::panic::contained("DejaVu hotkeys", || run(b, handlers, ready_tx));
                let _ = done_tx.send(());
            });
        let Ok(join) = spawned else {
            return (
                HotkeyThread {
                    hwnd: 0,
                    done: None,
                    join: None,
                },
                false,
            );
        };
        // A thread that died before reporting (window creation panicked) has no window.
        let (hwnd, ok) = ready_rx.recv().unwrap_or((0, false));
        (
            HotkeyThread {
                hwnd,
                done: Some(done_rx),
                join: Some(join),
            },
            ok,
        )
    }

    /// The message-only window, as `isize` (0 if it was never created).
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// Replaces the registration with `b`. Blocks until the hotkey thread answered.
    pub fn register(&self, b: HotkeyBinding) -> bool {
        if !b.is_valid() || self.hwnd == 0 {
            return false;
        }
        let r = unsafe {
            SendMessageW(
                HWND(self.hwnd as *mut _),
                WM_APP_REGISTER,
                Some(WPARAM(b.modifiers() as usize)),
                Some(LPARAM(b.key as isize)),
            )
        };
        r.0 != 0
    }

    /// Replaces the screenshot hotkey's registration with `b`; `None` only releases it.
    /// Blocks until the hotkey thread answered; false when Windows refused `b`.
    pub fn register_screenshot(&self, b: Option<HotkeyBinding>) -> bool {
        if self.hwnd == 0 {
            return false;
        }
        let hwnd = HWND(self.hwnd as *mut _);
        let Some(b) = b else {
            unsafe {
                SendMessageW(hwnd, WM_APP_UNREGISTER_SHOT, None, None);
            }
            return true;
        };
        if !b.is_valid() {
            return false;
        }
        let r = unsafe {
            SendMessageW(
                hwnd,
                WM_APP_REGISTER_SHOT,
                Some(WPARAM(b.modifiers() as usize)),
                Some(LPARAM(b.key as isize)),
            )
        };
        r.0 != 0
    }

    /// Releases the registration. Blocks until the hotkey thread answered.
    pub fn unregister(&self) {
        if self.hwnd == 0 {
            return;
        }
        unsafe {
            SendMessageW(HWND(self.hwnd as *mut _), WM_APP_UNREGISTER, None, None);
        }
    }

    /// Asks the thread to unregister, destroy its own window and end its loop, then
    /// waits up to 2 s for it. A window is never destroyed from another thread.
    pub fn shutdown(mut self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_APP_SHUTDOWN,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let (Some(done), Some(join)) = (self.done.take(), self.join.take())
            && done.recv_timeout(JOIN_WAIT).is_ok()
        {
            let _ = join.join();
        }
    }
}

fn run(b: HotkeyBinding, handlers: Handlers, ready: mpsc::SyncSender<(isize, bool)>) {
    let Some(hwnd) = create_window() else {
        let _ = ready.send((0, false));
        return;
    };
    HANDLERS.with(|h| *h.borrow_mut() = Some(handlers));
    let ok = b.is_valid() && register_now(hwnd, SAVE_ID, b.modifiers(), b.key);
    let _ = ready.send((hwnd.0 as isize, ok));

    let mut msg = MSG::default();
    // 0 is WM_QUIT, -1 an error: either ends the loop.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            DispatchMessageW(&msg);
        }
    }
    HANDLERS.with(|h| h.borrow_mut().take());
}

fn create_window() -> Option<HWND> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None).ok()?.0);
        let class = w!("DejaVu.HotkeyWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        };
        // A zero atom when the class already exists (a later thread in one process) is
        // fine: CreateWindowExW reports any real failure.
        RegisterClassExW(&wc);
        // Message-only windows still receive posted messages, which is all
        // RegisterHotKey and the single-instance signal need.
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("DejaVu.HotkeyWindow"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
        .ok()
    }
}

fn register_now(hwnd: HWND, id: i32, modifiers: u32, vk: u32) -> bool {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), id);
        RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(modifiers), vk).is_ok()
    }
}

/// No panic may unwind out of the WndProc. There is no dialog here: a modal loop on
/// this thread would stall the hotkey, and the panic hook has already logged it.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| handle(hwnd, msg, wparam, lparam)))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

fn handle(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let press = Press::from_id(wparam.0);
            with_handlers(|h| (h.on_press)(press));
            LRESULT(0)
        }
        WM_APP_SHOW_SETTINGS => {
            with_handlers(|h| (h.on_signal)(Signal::ShowSettings));
            LRESULT(0)
        }
        WM_APP_QUIT => {
            with_handlers(|h| (h.on_signal)(Signal::Quit));
            LRESULT(0)
        }
        WM_APP_REGISTER => {
            LRESULT(register_now(hwnd, SAVE_ID, wparam.0 as u32, lparam.0 as u32) as isize)
        }
        WM_APP_REGISTER_SHOT => {
            LRESULT(register_now(hwnd, SHOT_ID, wparam.0 as u32, lparam.0 as u32) as isize)
        }
        WM_APP_UNREGISTER_SHOT => {
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), SHOT_ID);
            }
            LRESULT(0)
        }
        WM_APP_UNREGISTER => {
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), SAVE_ID);
            }
            LRESULT(0)
        }
        WM_APP_SHUTDOWN => {
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), SAVE_ID);
                let _ = UnregisterHotKey(Some(hwnd), SHOT_ID);
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Runs a callback under `contained`: a bug in a handler logs and the hotkey lives on.
fn with_handlers(f: impl FnOnce(&Handlers)) {
    HANDLERS.with(|h| {
        // A shared borrow: a callback that re-enters this window (a same-thread
        // SendMessage) still finds the handlers. Only `run` borrows mutably.
        if let Ok(h) = h.try_borrow()
            && let Some(h) = h.as_ref()
        {
            dejavu_core::panic::contained("hotkey handler", || f(h));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// Unlikely to be held by anything else on a dev machine.
    const RARE: HotkeyBinding = HotkeyBinding {
        key: 0x87, // F24
        ctrl: true,
        alt: true,
        shift: true,
        win: false,
    };
    const RARE_SHOT: HotkeyBinding = HotkeyBinding {
        key: 0x86, // F23
        ..RARE
    };

    #[test]
    fn a_press_names_its_hotkey_by_id() {
        assert_eq!(Press::from_id(SAVE_ID as usize), Press::Save);
        assert_eq!(Press::from_id(SHOT_ID as usize), Press::Screenshot);
        // An id this window never registered is a save, as every press was in 1.x.
        assert_eq!(Press::from_id(0), Press::Save);
    }

    fn post(hwnd: isize, msg: u32, wparam: usize) {
        unsafe {
            PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(wparam), LPARAM(0)).unwrap();
        }
    }

    fn wait_for(events: &Mutex<Vec<String>>, n: usize) {
        let start = Instant::now();
        while events.lock().unwrap().len() < n && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn invalid_binding_is_refused() {
        let invalid = HotkeyBinding { key: 0x12, ..RARE }; // a bare modifier
        let (t, ok) = HotkeyThread::spawn(invalid, Box::new(|_| {}), Box::new(|_| {}));
        assert!(!ok);
        assert_ne!(t.hwnd(), 0);
        assert!(!t.register(invalid));
        assert!(!t.register_screenshot(Some(invalid)));
        assert!(t.register_screenshot(None), "turning it off always works");
        t.shutdown();
    }

    #[test]
    #[ignore = "desktop"]
    fn dispatches_presses_and_signals_and_shuts_down() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (e1, e2) = (events.clone(), events.clone());
        let (t, ok) = HotkeyThread::spawn(
            RARE,
            Box::new(move |press| {
                let on_hotkey_thread = std::thread::current().name() == Some("DejaVu hotkeys");
                e1.lock()
                    .unwrap()
                    .push(format!("{press:?} {on_hotkey_thread}"));
            }),
            Box::new(move |s| e2.lock().unwrap().push(format!("{s:?}"))),
        );
        if !ok {
            println!("SKIP: {RARE} is held by another app");
            t.shutdown();
            return;
        }
        let hwnd = t.hwnd();
        // WM_HOTKEY as the system would deliver it.
        post(hwnd, WM_HOTKEY, SAVE_ID as usize);
        post(hwnd, WM_HOTKEY, SHOT_ID as usize);
        post(hwnd, WM_APP_SHOW_SETTINGS, 0);
        post(hwnd, WM_APP_QUIT, 0);
        wait_for(&events, 4);
        assert_eq!(
            *events.lock().unwrap(),
            ["Save true", "Screenshot true", "ShowSettings", "Quit"]
        );

        // Cross-thread register/unregister go through the window and answer.
        assert!(t.register(RARE));
        t.unregister();
        assert!(t.register(RARE));
        // The screenshot hotkey is its own registration: the save's combination is
        // refused while the save holds it, and another one registers beside it.
        assert!(!t.register_screenshot(Some(RARE)));
        assert!(t.register_screenshot(Some(RARE_SHOT)));
        assert!(t.register(RARE), "the save hotkey kept its registration");

        let start = Instant::now();
        t.shutdown();
        assert!(start.elapsed() < JOIN_WAIT);
        assert!(
            !unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(hwnd as *mut _)))
            }
            .as_bool()
        );

        // The registration was released: a fresh thread can take it again.
        let (t2, ok2) = HotkeyThread::spawn(RARE, Box::new(|_| {}), Box::new(|_| {}));
        assert!(ok2);
        assert!(t2.register_screenshot(Some(RARE_SHOT)));
        t2.shutdown();
    }
}
