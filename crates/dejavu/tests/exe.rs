//! Whole-exe tests: the debug `DejaVu.exe` against temp data dirs. All gated:
//! `cargo test -p dejavu --test exe --locked -- --ignored --test-threads=1`.
//!
//! Every test uses `TestHome`: a pre-written config (no first run, so no HKCU Run write;
//! no save chime, mic, system audio, indicator or update check), its own data and
//! buffer dirs, the Run value checked before and after, and the child killed on drop.
//! The exe shares 1.4's single-instance mutex and named events, so every test SKIPs
//! while a real DejaVu runs.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
    HWND_MESSAGE, IsWindowVisible, PostMessageW, SMTO_NORMAL, SendMessageTimeoutW, WM_ENDSESSION,
    WM_HOTKEY, WM_QUERYENDSESSION,
};
use windows::core::{BOOL, w};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// HKCU Run `DejaVu`, `None` when absent.
fn run_value() -> Option<String> {
    windows_registry::CURRENT_USER
        .open(RUN_KEY)
        .ok()?
        .get_string("DejaVu")
        .ok()
}

/// A real DejaVu (1.4 or a dev build) holds `Local\DejaVu.SingleInstance`.
fn real_dejavu_running() -> bool {
    unsafe {
        match OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            w!("Local\\DejaVu.SingleInstance"),
        ) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

fn set_named_event(name: windows::core::PCWSTR) -> bool {
    unsafe {
        match OpenEventW(EVENT_MODIFY_STATE, false, name) {
            Ok(h) => {
                let ok = SetEvent(h).is_ok();
                let _ = CloseHandle(h);
                ok
            }
            Err(_) => false,
        }
    }
}

/// One test's temp home: data dir (config.json, window.json, log.txt), buffer, clips.
struct TestHome {
    root: PathBuf,
    data: PathBuf,
    buffer: PathBuf,
    clips: PathBuf,
    run_before: Option<String>,
    children: Vec<Child>,
}

impl TestHome {
    /// With a pre-written config: the exe never sees a first run.
    fn new(test: &str) -> TestHome {
        let home = TestHome::bare(test);
        let config = serde_json::json!({
            "bufferMinutes": 5,
            "quality": "High",
            "fps": 60,
            "saveHotkey": "Alt+F10",
            "saveRoot": home.clips.to_string_lossy(),
            "showIndicator": false,
            "indicatorStyle": "dot",
            "systemAudio": false,
            "microphone": false,
            "captureTarget": "auto",
            "captureBackend": "wgc",
            "audioExclude": ["Discord"],
            "appAudioOnly": true,
            "saveSound": false,
            "updateNotify": false,
        });
        std::fs::write(
            home.data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        home
    }

    /// No config.json: a first run. Only with `DEJAVU_TEST_NO_AUTOSTART=1`.
    fn first_run(test: &str) -> TestHome {
        TestHome::bare(test)
    }

    fn bare(test: &str) -> TestHome {
        let root = std::env::temp_dir().join(format!("dejavu-exe-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        let buffer = root.join("buffer");
        let clips = root.join("clips");
        for d in [&data, &buffer, &clips] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(data.join("window.json"), r#"{ "muted": true }"#).unwrap();
        TestHome {
            root,
            data,
            buffer,
            clips,
            run_before: run_value(),
            children: Vec::new(),
        }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_DejaVu"));
        c.env("DEJAVU_DATA_DIR", &self.data)
            .env("DEJAVU_BUFFER_DIR", &self.buffer)
            .env("DEJAVU_TEST_NOACTIVATE", "1")
            .creation_flags(CREATE_NO_WINDOW);
        c
    }

    /// Starts the exe; it is killed when the home is dropped.
    fn spawn(&mut self, env: &[(&str, &str)]) -> u32 {
        let mut c = self.command();
        for (k, v) in env {
            c.env(k, v);
        }
        let child = c.spawn().expect("spawn DejaVu.exe");
        let pid = child.id();
        self.children.push(child);
        pid
    }

    /// A second launch: it signals the first and leaves.
    fn second_launch(&self) -> ExitStatus {
        let mut child = self.command().spawn().expect("spawn the second DejaVu.exe");
        let end = Instant::now() + secs(2);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > end {
                let _ = child.kill();
                panic!("the second launch did not exit within 2 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.data.join("log.txt")).unwrap_or_default()
    }

    /// Polls the log for `needle`; true when it appeared within `timeout`.
    fn wait_log(&self, needle: &str, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            if self.log().contains(needle) {
                return true;
            }
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for the first child to exit.
    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let child = self.children.first_mut()?;
        let end = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() > end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn emergency_clips(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.clips)
            .map(|r| {
                r.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.to_string_lossy().ends_with("_emergency.mp4"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn clips(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.clips)
            .map(|r| {
                r.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().is_some_and(|x| x == "mp4"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The Run value is what it was before the test (absent on this PC).
    fn assert_run_value_unchanged(&self) {
        assert_eq!(run_value(), self.run_before, "HKCU Run DejaVu changed");
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        for child in &mut self.children {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A top-level window of the exe.
#[derive(Debug, Clone)]
struct Win {
    hwnd: isize,
    class: String,
    title: String,
    visible: bool,
}

fn window_text(h: HWND) -> (String, String) {
    let mut class = [0u16; 256];
    let mut title = [0u16; 256];
    unsafe {
        let n = GetClassNameW(h, &mut class) as usize;
        let t = GetWindowTextW(h, &mut title) as usize;
        (
            String::from_utf16_lossy(&class[..n]),
            String::from_utf16_lossy(&title[..t]),
        )
    }
}

fn windows_of(pid: u32) -> Vec<Win> {
    unsafe extern "system" fn visit(h: HWND, l: LPARAM) -> BOOL {
        let (pid, out) = unsafe { &mut *(l.0 as *mut (u32, Vec<Win>)) };
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut owner)) };
        if owner == *pid {
            let (class, title) = window_text(h);
            out.push(Win {
                hwnd: h.0 as isize,
                class,
                title,
                visible: unsafe { IsWindowVisible(h) }.as_bool(),
            });
        }
        BOOL(1)
    }
    let mut state = (pid, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut state as *mut _ as isize));
    }
    state.1
}

/// The Slint window: visible, titled "DejaVu", and not the shell's hidden window.
fn app_window(pid: u32) -> Option<Win> {
    windows_of(pid)
        .into_iter()
        .find(|w| w.visible && w.title == "DejaVu" && w.class != "DejaVu.Shell")
}

fn wait_app_window(pid: u32, timeout: Duration) -> Option<Win> {
    let end = Instant::now() + timeout;
    loop {
        if let Some(w) = app_window(pid) {
            return Some(w);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The hotkey thread's message-only window.
fn hotkey_window(pid: u32) -> Option<HWND> {
    let mut after: Option<HWND> = None;
    loop {
        let h =
            unsafe { FindWindowExW(Some(HWND_MESSAGE), after, w!("DejaVu.HotkeyWindow"), None) }
                .ok()?;
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut owner)) };
        if owner == pid {
            return Some(h);
        }
        after = Some(h);
    }
}

fn send(hwnd: isize, msg: u32, wparam: usize, timeout_ms: u32) -> Option<isize> {
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            HWND(hwnd as *mut _),
            msg,
            WPARAM(wparam),
            LPARAM(0),
            SMTO_NORMAL,
            timeout_ms,
            Some(&mut result as *mut usize),
        )
    };
    (ok.0 != 0).then_some(result as isize)
}

fn decodes(path: &Path) -> u64 {
    let _com = dejavu_win::com::ComGuard::mta();
    dejavu_win::mf::probe_video(path, 3).map_or(0, |p| p.frames as u64)
}

/// Common start: SKIP when a real DejaVu runs; start; wait for buffering.
fn start(home: &mut TestHome, env: &[(&str, &str)]) -> Option<u32> {
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return None;
    }
    let pid = home.spawn(env);
    if !home.wait_log("buffering started:", secs(20)) {
        panic!("no \"buffering started:\" within 20 s:\n{}", home.log());
    }
    Some(pid)
}

#[test]
#[ignore = "desktop"]
fn first_run_opens_the_window_once() {
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let mut home = TestHome::first_run("first-run");
    let pid = home.spawn(&[("DEJAVU_TEST_NO_AUTOSTART", "1")]);
    let window = wait_app_window(pid, secs(5));
    assert!(
        window.is_some(),
        "no DejaVu window within 5 s: {:?}\n{}",
        windows_of(pid),
        home.log()
    );
    // Exactly one window for the one early open.
    let shown: Vec<_> = windows_of(pid)
        .into_iter()
        .filter(|w| w.visible && w.title == "DejaVu")
        .collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    // Killed, not quit: the first run's default save root is the real Videos\DejaVu,
    // and a quit would write the emergency clip there.
    let child = home.children.first_mut().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        home.data.join("config.json").exists(),
        "first run wrote config.json"
    );
    home.assert_run_value_unchanged();
}

#[test]
#[ignore = "desktop"]
fn quit_with_window_open_exits_and_saves() {
    let mut home = TestHome::new("quit");
    let Some(pid) = start(&mut home, &[]) else {
        return;
    };
    assert!(home.second_launch().success());
    let window = wait_app_window(pid, secs(3));
    assert!(
        window.is_some(),
        "no window after a second launch:\n{}",
        home.log()
    );
    // A few seconds of footage for the emergency save.
    std::thread::sleep(secs(3));
    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    let status = home.wait_exit(secs(10));
    assert!(status.is_some(), "still running 10 s after the quit event");
    let log = home.log();
    assert!(log.contains("exiting"), "{log}");
    assert!(log.contains("emergency save: saved"), "{log}");
    let clips = home.emergency_clips();
    assert_eq!(clips.len(), 1, "{clips:?}\n{log}");
    assert!(decodes(&clips[0]) > 0);
    home.assert_run_value_unchanged();
}

#[test]
#[ignore = "desktop"]
fn stalled_ui_never_delays_a_save() {
    let mut home = TestHome::new("stall");
    let Some(pid) = start(&mut home, &[("DEJAVU_TEST_STALL_UI_MS", "5000")]) else {
        return;
    };
    // Five seconds of footage, then the window (whose open starts the stall).
    std::thread::sleep(secs(3));
    assert!(home.second_launch().success());
    assert!(
        home.wait_log("test: stalling the window", secs(5)),
        "the stall never started:\n{}",
        home.log()
    );
    let hotkey = hotkey_window(pid).expect("the hotkey window");
    let pressed = Instant::now();
    unsafe { PostMessageW(Some(hotkey), WM_HOTKEY, WPARAM(1), LPARAM(0)) }.unwrap();
    assert!(
        home.wait_log("save requested", secs(1)),
        "no \"save requested\" within 1 s:\n{}",
        home.log()
    );
    assert!(
        pressed.elapsed() < secs(1),
        "save requested after {:?}",
        pressed.elapsed()
    );
    assert!(
        home.wait_log("saved ", secs(15)),
        "no clip within 15 s:\n{}",
        home.log()
    );
    let clips = home.clips();
    assert_eq!(clips.len(), 1, "{clips:?}");
    assert!(decodes(&clips[0]) > 0);
    home.assert_run_value_unchanged();
}

/// WM_ENDSESSION reaches every top-level window. The Slint thread's windows must hold
/// the session until the shell has written the emergency clip.
fn end_session_case(test: &str, shell_too: bool) {
    let mut home = TestHome::new(test);
    let Some(pid) = start(&mut home, &[]) else {
        return;
    };
    assert!(home.second_launch().success());
    let app = wait_app_window(pid, secs(3)).expect("the window");
    std::thread::sleep(secs(5));

    let all = windows_of(pid);
    for w in &all {
        assert_eq!(
            send(w.hwnd, WM_QUERYENDSESSION, 0, 5000),
            Some(1),
            "WM_QUERYENDSESSION on {w:?}"
        );
    }
    let shell = all.iter().find(|w| w.class == "DejaVu.Shell").cloned();
    let event_target = all
        .iter()
        .find(|w| w.class == "Winit Thread Event Target")
        .cloned();

    // The Slint windows first, as Windows may order them.
    let mut slint = vec![app];
    if shell_too {
        slint.extend(event_target);
    }
    for w in &slint {
        let _ = send(w.hwnd, WM_ENDSESSION, 1, 15_000);
        let gone = home.children[0].try_wait().unwrap().is_some();
        let saved = home.log().contains("emergency save: saved");
        assert!(
            gone || saved,
            "WM_ENDSESSION on {w:?} returned before the emergency save:\n{}",
            home.log()
        );
    }
    if shell_too && let Some(shell) = shell {
        let _ = send(shell.hwnd, WM_ENDSESSION, 1, 15_000);
    }
    assert!(home.wait_exit(secs(10)).is_some(), "still running");
    let log = home.log();
    assert_eq!(log.matches("exiting").count(), 1, "one teardown:\n{log}");
    let clips = home.emergency_clips();
    assert_eq!(clips.len(), 1, "{clips:?}\n{log}");
    assert!(decodes(&clips[0]) > 0);
    home.assert_run_value_unchanged();
}

#[test]
#[ignore = "desktop"]
fn end_session_on_the_slint_window_waits_for_the_save() {
    end_session_case("endsession", true);
}

#[test]
#[ignore = "desktop"]
fn end_session_on_the_slint_window_alone_still_saves() {
    end_session_case("endsession-alone", false);
}

/// A panic on the shell thread outside the WndProc wrapper must end the process: a
/// process left in the Slint loop holds the single-instance mutex with no tray icon.
#[test]
#[ignore = "desktop"]
fn shell_thread_panic_ends_the_process() {
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let mut home = TestHome::new("shell-panic");
    home.spawn(&[("DEJAVU_TEST_PANIC_SHELL", "1")]);
    let status = home.wait_exit(secs(15));
    let log = home.log();
    let Some(status) = status else {
        panic!("still running after the shell panic:\n{log}");
    };
    assert_eq!(status.code(), Some(101), "{log}");
    assert!(
        log.contains("DejaVu shell panicked: DEJAVU_TEST_PANIC_SHELL"),
        "{log}"
    );
    assert!(
        !real_dejavu_running(),
        "the single-instance mutex is still held"
    );
    home.assert_run_value_unchanged();
}

/// A panic the shell catches (here in a posted job) keeps the app running and still
/// reaches the log through the panic hook, with its location, before the dialog.
#[test]
#[ignore = "desktop"]
fn caught_shell_panic_is_logged() {
    let mut home = TestHome::new("caught-panic");
    let Some(_pid) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_PANIC_POST", "1"),
            ("DEJAVU_TEST_NO_ERROR_DIALOG", "1"),
        ],
    ) else {
        return;
    };
    assert!(
        home.wait_log(
            "error dialog (test, not shown): DEJAVU_TEST_PANIC_POST",
            secs(10)
        ),
        "the posted panic never reached report:\n{}",
        home.log()
    );
    let log = home.log();
    let hook = log
        .find("unhandled: ")
        .unwrap_or_else(|| panic!("no hook line for the caught panic:\n{log}"));
    let dialog = log.find("error dialog (test, not shown)").unwrap();
    assert!(hook < dialog, "the hook line must come first:\n{log}");
    assert!(
        log[hook..dialog].contains("DEJAVU_TEST_PANIC_POST"),
        "{log}"
    );
    assert!(log[hook..dialog].contains("ui.rs"), "no location:\n{log}");
    assert!(!log.contains("DejaVu shell panicked"), "{log}");

    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    let status = home.wait_exit(secs(10));
    assert!(status.is_some(), "still running 10 s after the quit event");
    home.assert_run_value_unchanged();
}

fn send_point(hwnd: isize, msg: u32, x: i32, y: i32) -> Option<isize> {
    let packed = ((y as u16 as u32) << 16) | (x as u16 as u32);
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            HWND(hwnd as *mut _),
            msg,
            WPARAM(0),
            LPARAM(packed as i32 as isize),
            SMTO_NORMAL,
            2000,
            Some(&mut result as *mut usize),
        )
    };
    (ok.0 != 0).then_some(result as isize)
}

/// The client area in screen coordinates and the window's scale.
fn client_screen_rect(hwnd: isize) -> (windows::Win32::Foundation::RECT, f32) {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let h = HWND(hwnd as *mut _);
    let mut r = RECT::default();
    let mut origin = POINT::default();
    unsafe {
        GetClientRect(h, &mut r).unwrap();
        let _ = ClientToScreen(h, &mut origin);
    }
    let dpi = unsafe { GetDpiForWindow(h) }.max(96);
    (
        RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + r.right,
            bottom: origin.y + r.bottom,
        },
        dpi as f32 / 96.0,
    )
}

/// Plan stage 2 Task 3: the client-area title bar answers the native hit test, a
/// maximized window fills the work area exactly, and a move lands in window.json.
#[test]
#[ignore = "desktop"]
fn chrome_hit_test() {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP, IsZoomed, SW_MAXIMIZE, SW_RESTORE, SWP_NOACTIVATE,
        SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WM_EXITSIZEMOVE, WM_NCHITTEST,
    };

    let mut home = TestHome::new("chrome");
    let Some(pid) = start(&mut home, &[("DEJAVU_TEST_OPEN", "home")]) else {
        return;
    };
    let app = wait_app_window(pid, secs(5))
        .unwrap_or_else(|| panic!("no window from DEJAVU_TEST_OPEN:\n{}", home.log()));
    let hwnd = app.hwnd;
    let h = HWND(hwnd as *mut _);

    // Logical point in the client -> screen point.
    let at = |lx: f32, ly: f32| {
        let (r, s) = client_screen_rect(hwnd);
        (r.left + (lx * s) as i32, r.top + (ly * s) as i32)
    };
    let width = || {
        let (r, s) = client_screen_rect(hwnd);
        (r.right - r.left) as f32 / s
    };
    let hit = |(x, y): (i32, i32)| send_point(hwnd, WM_NCHITTEST, x, y).map(|v| v as u32);

    // The chrome goes on after the first show: wait for the caption to answer.
    let end = Instant::now() + secs(3);
    while hit(at(500.0, 20.0)) != Some(HTCAPTION) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let w = width();
    assert_eq!(hit(at(500.0, 20.0)), Some(HTCAPTION), "drag area");
    // The status sits right after the wordmark; it drags too.
    assert_eq!(hit(at(115.0, 20.0)), Some(HTCAPTION), "status text");
    assert_eq!(hit(at(w - 69.0, 20.0)), Some(HTMAXBUTTON), "maximize");
    assert_eq!(hit(at(w - 23.0, 20.0)), Some(HTCLIENT), "close");
    // The save control ends 6 px before the 138 px of caption buttons.
    assert_eq!(
        hit(at(w - 138.0 - 6.0 - 15.0, 20.0)),
        Some(HTCLIENT),
        "save"
    );
    // The library (and its search field) is below the bar: plain client area.
    assert_eq!(hit(at(w - 120.0, 80.0)), Some(HTCLIENT), "below the bar");
    let (r, _) = client_screen_rect(hwnd);
    assert_eq!(hit((r.left + 500, r.top + 1)), Some(HTTOP), "top edge");

    // Maximized: the client is exactly the work area.
    unsafe {
        let _ = ShowWindow(h, SW_MAXIMIZE);
    }
    let end = Instant::now() + secs(3);
    while !unsafe { IsZoomed(h) }.as_bool() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let m = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        assert!(GetMonitorInfoW(m, &mut info).as_bool());
    }
    let (client, _) = client_screen_rect(hwnd);
    let work = info.rcWork;
    assert_eq!(
        (client.left, client.top, client.right, client.bottom),
        (work.left, work.top, work.right, work.bottom),
        "maximized client vs work area"
    );
    unsafe {
        let _ = ShowWindow(h, SW_RESTORE);
    }
    std::thread::sleep(Duration::from_millis(600));

    // A move, then the end of the move loop: window.json follows within 1 s.
    unsafe {
        SetWindowPos(
            h,
            None,
            -31000,
            -31500,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap();
    }
    let _ = send(hwnd, WM_EXITSIZEMOVE, 0, 2000);
    let path = home.data.join("window.json");
    let end = Instant::now() + secs(1);
    let (moved, last) = loop {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if let Some(p) = dejavu_core::placement::parse(&text)
            && (p.x, p.y) == (-31000, -31500)
        {
            break (true, text);
        }
        if Instant::now() > end {
            break (false, text);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(moved, "window.json after the move: {last}");
    let p = dejavu_core::placement::parse(&last).unwrap();
    assert!(p.muted, "the pre-written mute survives");
    assert!(!p.maximized);

    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running after quit"
    );
    home.assert_run_value_unchanged();
}
