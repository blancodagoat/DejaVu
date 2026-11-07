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
    /// Off by default: the exe never takes the foreground (`DEJAVU_TEST_NOACTIVATE=1`).
    activate: bool,
}

impl TestHome {
    /// With a pre-written config: the exe never sees a first run.
    fn new(test: &str) -> TestHome {
        TestHome::with_config(test, serde_json::json!({}))
    }

    /// `new` with `patch`'s keys written over the test config.
    fn with_config(test: &str, patch: serde_json::Value) -> TestHome {
        let home = TestHome::bare(test);
        let mut config = serde_json::json!({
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
        if let (Some(c), Some(p)) = (config.as_object_mut(), patch.as_object()) {
            for (k, v) in p {
                c.insert(k.clone(), v.clone());
            }
        }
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
            activate: false,
        }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_DejaVu"));
        c.env("DEJAVU_DATA_DIR", &self.data)
            .env("DEJAVU_BUFFER_DIR", &self.buffer)
            // Balloons carry NIIF_NOSOUND: no Windows notification sound from any test.
            .env("DEJAVU_TEST_QUIET", "1")
            .creation_flags(CREATE_NO_WINDOW);
        if !self.activate {
            c.env("DEJAVU_TEST_NOACTIVATE", "1");
        }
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
///
/// With `playing`, the window opens on a clip (`DEJAVU_TEST_OPEN`) that plays muted
/// while the trim hook writes its trim, instead of opening on Home by a second launch.
fn end_session_case(test: &str, shell_too: bool, playing: bool) {
    let mut home = TestHome::new(test);
    let app = if playing {
        let clip = player_fixture(&home);
        let open = clip.to_string_lossy().to_string();
        let Some(pid) = start(
            &mut home,
            &[
                ("DEJAVU_TEST_OPEN", open.as_str()),
                ("DEJAVU_TEST_TRIM", "1"),
            ],
        ) else {
            return;
        };
        let app = wait_app_window(pid, secs(5)).unwrap_or_else(|| {
            panic!(
                "no window:
{}",
                home.log()
            )
        });
        assert!(
            wait_visible_rect(&home, None, secs(5)).is_some(),
            "the clip never showed:
{}",
            home.log()
        );
        assert!(
            home.wait_log("test: trimming the open clip", secs(10)),
            "the trim never started:
{}",
            home.log()
        );
        (pid, app)
    } else {
        let Some(pid) = start(&mut home, &[]) else {
            return;
        };
        assert!(home.second_launch().success());
        let app = wait_app_window(pid, secs(3)).expect("the window");
        std::thread::sleep(secs(5));
        (pid, app)
    };
    let (pid, app) = app;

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
    end_session_case("endsession", true, false);
}

#[test]
#[ignore = "desktop"]
fn end_session_on_the_slint_window_alone_still_saves() {
    end_session_case("endsession-alone", false, false);
}

/// Plan stage 2 Task 22: the Task 1 end-session case with a clip playing and a trim
/// writing.
#[test]
#[ignore = "desktop"]
fn end_session_with_player_playing() {
    end_session_case("endsession-playing", true, true);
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

/// A window that fails after startup (here its first show) is noticed live: the
/// recorder keeps going, and the next second launch takes the no-window path (the
/// "already running" balloon), as the tray's menu shape does on its next open. The
/// menu itself is not popped up: it would take focus. Shows two balloons (the third
/// launch's and the save's).
#[test]
#[ignore = "desktop"]
fn window_failure_after_startup_is_noticed() {
    let mut home = TestHome::new("fail-window");
    let Some(pid) = start(&mut home, &[("DEJAVU_TEST_FAIL_WINDOW", "1")]) else {
        return;
    };
    // The second launch asks for the window; its first show fails.
    assert!(home.second_launch().success());
    assert!(
        home.wait_log("window failed:", secs(5)),
        "no \"window failed:\" within 5 s:\n{}",
        home.log()
    );
    assert!(
        windows_of(pid)
            .iter()
            .all(|w| !(w.visible && w.title == "DejaVu")),
        "a window showed: {:?}",
        windows_of(pid)
    );
    // The third launch sees the failure.
    assert!(home.second_launch().success());
    assert!(
        home.wait_log("window unavailable", secs(3)),
        "the third launch did not take the no-window path:\n{}",
        home.log()
    );
    // Still recording: a save still writes a clip.
    std::thread::sleep(secs(2));
    let hotkey = hotkey_window(pid).expect("the hotkey window");
    unsafe { PostMessageW(Some(hotkey), WM_HOTKEY, WPARAM(1), LPARAM(0)) }.unwrap();
    assert!(
        home.wait_log("saved ", secs(15)),
        "no clip within 15 s after the window failed:\n{}",
        home.log()
    );
    let clips = home.clips();
    assert_eq!(clips.len(), 1, "{clips:?}");
    assert!(decodes(&clips[0]) > 0);
    assert!(
        home.children[0].try_wait().unwrap().is_none(),
        "the process ended"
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

// ---------------------------------------------------------------------------------
// Plan stage 2 Task 18: the player in the real window
// ---------------------------------------------------------------------------------

/// A 1280x720, 60 fps, 6 s clip with no audio in the test's save root, named like a
/// save so the library groups it.
fn player_fixture(home: &TestHome) -> PathBuf {
    use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};
    let _com = dejavu_win::com::ComGuard::mta();
    let path = home.clips.join("testgame_2026-11-06_120000.mp4");
    let spec = FixtureSpec {
        width: 1280,
        height: 720,
        frames: 360,
        fps: 60,
        luma: 120,
        fragmented: false,
        audio: false,
    };
    let extras = FixtureExtras {
        gop: Some(60),
        luma_ramp: true,
        ..FixtureExtras::default()
    };
    write_fixture_ex(&path, &spec, &extras).expect("player fixture");
    path
}

/// The video surface: the `DejaVu.Video` child of the app window.
fn video_child(app: isize) -> Option<HWND> {
    unsafe { FindWindowExW(Some(HWND(app as *mut _)), None, w!("DejaVu.Video"), None).ok() }
}

/// The last `test: video rect x,y wxh visible|hidden` line of the log.
fn last_rect(log: &str) -> Option<((i32, i32, i32, i32), bool)> {
    let line = log
        .lines()
        .rev()
        .find(|l| l.contains("test: video rect "))?;
    let rest = line.split("test: video rect ").nth(1)?;
    let mut parts = rest.split_whitespace();
    let (x, y) = parts.next()?.split_once(',')?;
    let (w, h) = parts.next()?.split_once('x')?;
    let visible = parts.next()? == "visible";
    Some((
        (
            x.parse().ok()?,
            y.parse().ok()?,
            w.parse().ok()?,
            h.parse().ok()?,
        ),
        visible,
    ))
}

/// Waits for a visible placement whose size differs from `not` (any, when `None`).
fn wait_visible_rect(
    home: &TestHome,
    not: Option<(i32, i32, i32, i32)>,
    timeout: Duration,
) -> Option<(i32, i32, i32, i32)> {
    let end = Instant::now() + timeout;
    loop {
        if let Some((r, true)) = last_rect(&home.log())
            && Some(r) != not
        {
            return Some(r);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The child's rect relative to the parent's client origin.
fn child_client_rect(app: isize, child: HWND) -> (i32, i32, i32, i32) {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut r = RECT::default();
    let mut origin = POINT::default();
    unsafe {
        GetWindowRect(child, &mut r).unwrap();
        let _ = ClientToScreen(HWND(app as *mut _), &mut origin);
    }
    (
        r.left - origin.x,
        r.top - origin.y,
        r.right - r.left,
        r.bottom - r.top,
    )
}

fn near(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    (a.0 - b.0).abs() <= 1
        && (a.1 - b.1).abs() <= 1
        && (a.2 - b.2).abs() <= 1
        && (a.3 - b.3).abs() <= 1
}

/// Delete on the open clip releases the engine's handle first, so the recycle succeeds.
/// One small fixture lands in the Recycle Bin of the drive holding %TEMP%.
#[test]
#[ignore = "desktop"]
fn delete_the_playing_clip() {
    let mut home = TestHome::new("player-delete");
    let clip = player_fixture(&home);
    let open = clip.to_string_lossy().to_string();
    let Some(pid) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_OPEN", open.as_str()),
            ("DEJAVU_TEST_DELETE_AFTER_MS", "2000"),
        ],
    ) else {
        return;
    };
    let _ = wait_app_window(pid, secs(5));
    let name = clip.file_name().unwrap().to_string_lossy().to_string();
    let end = Instant::now() + secs(10);
    while (clip.exists()
        || !home
            .log()
            .contains(&format!("deleted to the Recycle Bin: {name}")))
        && Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = home.log();
    assert!(log.contains("test: deleting the open clip"), "{log}");
    assert!(!clip.exists(), "the clip is still in the root:\n{log}");
    assert!(
        log.contains(&format!("deleted to the Recycle Bin: {name}")),
        "{log}"
    );
    assert!(!log.contains("recycle failed"), "{log}");
    assert!(!log.contains("delete failed"), "{log}");
    assert!(!log.contains("deleted permanently"), "{log}");
    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running after quit"
    );
    home.assert_run_value_unchanged();
}

/// The surface covers the well, follows a resize, hides when the player is left, and
/// lets clicks through to the Slint window.
#[test]
#[ignore = "desktop"]
fn surface_tracks_layout() {
    use windows::Win32::UI::WindowsAndMessaging::{
        HTTRANSPARENT, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos, WM_NCHITTEST,
    };
    let mut home = TestHome::new("player-layout");
    let clip = player_fixture(&home);
    let open = clip.to_string_lossy().to_string();
    let Some(pid) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_OPEN", open.as_str()),
            ("DEJAVU_TEST_LEAVE_AFTER_MS", "6000"),
        ],
    ) else {
        return;
    };
    let app = wait_app_window(pid, secs(5))
        .unwrap_or_else(|| panic!("no window:\n{}", home.log()))
        .hwnd;
    let first = wait_visible_rect(&home, None, secs(5))
        .unwrap_or_else(|| panic!("no visible video rect:\n{}", home.log()));
    let child = video_child(app).expect("the DejaVu.Video child");
    std::thread::sleep(Duration::from_millis(300));
    assert!(unsafe { IsWindowVisible(child) }.as_bool(), "surface shown");
    let got = child_client_rect(app, child);
    assert!(near(got, first), "child {got:?}, well {first:?}");
    // Clicks on the video reach the Slint window under it.
    let hit = send_point(child.0 as isize, WM_NCHITTEST, 0, 0).map(|v| v as i32);
    assert_eq!(hit, Some(HTTRANSPARENT), "HTTRANSPARENT");

    unsafe {
        SetWindowPos(
            HWND(app as *mut _),
            None,
            0,
            0,
            1400,
            900,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap();
    }
    let second = wait_visible_rect(&home, Some(first), secs(3))
        .unwrap_or_else(|| panic!("the surface did not follow the resize:\n{}", home.log()));
    std::thread::sleep(Duration::from_millis(300));
    let got = child_client_rect(app, child);
    assert!(
        near(got, second),
        "after resize: child {got:?}, well {second:?}"
    );
    assert!(
        second.2 > first.2 && second.3 > first.3,
        "{first:?} -> {second:?}"
    );

    // The leave hook fires 6 s after the open: the surface hides.
    let end = Instant::now() + secs(8);
    while unsafe { IsWindowVisible(child) }.as_bool() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        home.log().contains("test: leaving the player"),
        "{}",
        home.log()
    );
    assert!(
        !unsafe { IsWindowVisible(child) }.as_bool(),
        "hidden after leaving"
    );

    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running after quit"
    );
    home.assert_run_value_unchanged();
}

/// Reads the window's screen rect back (`player-live.png`) to show the video sits in
/// the well with no gap. The window comes on-screen without activation for about a
/// second, then goes back off-screen.
#[test]
#[ignore = "desktop"]
fn player_live_capture() {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    };
    let mut home = TestHome::new("player-capture");
    let clip = player_fixture(&home);
    let open = clip.to_string_lossy().to_string();
    let Some(pid) = start(&mut home, &[("DEJAVU_TEST_OPEN", open.as_str())]) else {
        return;
    };
    let app = wait_app_window(pid, secs(5))
        .unwrap_or_else(|| panic!("no window:\n{}", home.log()))
        .hwnd;
    let well = wait_visible_rect(&home, None, secs(5))
        .unwrap_or_else(|| panic!("no visible video rect:\n{}", home.log()));
    let h = HWND(app as *mut _);
    let mut before = RECT::default();
    unsafe {
        GetWindowRect(h, &mut before).unwrap();
        SetWindowPos(
            h,
            None,
            40,
            40,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap();
    }
    std::thread::sleep(Duration::from_millis(900));
    let (client, _) = client_screen_rect(app);
    let (w, hgt) = (client.right - client.left, client.bottom - client.top);
    let mut bgra = vec![0u8; (w * hgt * 4) as usize];
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, hgt);
        let old = SelectObject(mem, bmp.into());
        let _ = BitBlt(
            mem,
            0,
            0,
            w,
            hgt,
            Some(screen),
            client.left,
            client.top,
            SRCCOPY,
        );
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -hgt,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        GetDIBits(
            mem,
            bmp,
            0,
            hgt as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        let _ = SetWindowPos(
            h,
            None,
            before.left,
            before.top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    for p in bgra.chunks_mut(4) {
        p.swap(0, 2);
        p[3] = 255;
    }
    let img = dejavu_win::imaging::Rgba {
        width: w as u32,
        height: hgt as u32,
        pixels: bgra,
    };
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    {
        let _com = dejavu_win::com::ComGuard::mta();
        let png = dejavu_win::imaging::encode_png(&img).unwrap();
        std::fs::write(dir.join("player-live.png"), png).unwrap();
    }
    // The fixture's frames are mid grey with a luma ramp: inside the well, never the
    // well color; just outside its left edge, the stage's bg.
    let at = |x: i32, y: i32| {
        let i = ((y * w + x) * 4) as usize;
        [img.pixels[i], img.pixels[i + 1], img.pixels[i + 2]]
    };
    let (x, y, ww, wh) = well;
    let center = at(x + ww / 2, y + wh / 2);
    assert_ne!(center, [0x0c, 0x0b, 0x0a], "video drawn in the well");
    assert_ne!(center, [0x12, 0x10, 0x0e], "video drawn in the well");
    assert_eq!(
        at(x - 3, y + wh / 2),
        [0x12, 0x10, 0x0e],
        "stage bg left of the well"
    );
    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running after quit"
    );
    home.assert_run_value_unchanged();
}

// ---------------------------------------------------------------------------------
// Stage 2 acceptance (plan Task 22): the second launch, exit and shutdown with the
// player busy, idle cost, and the soak.

/// The child's process handle (std keeps it open with full access).
fn process(child: &Child) -> windows::Win32::Foundation::HANDLE {
    use std::os::windows::io::AsRawHandle;
    windows::Win32::Foundation::HANDLE(child.as_raw_handle())
}

/// User plus kernel CPU time the process has used so far.
fn cpu_time(child: &Child) -> Duration {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        GetProcessTimes(
            process(child),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
        .expect("GetProcessTimes");
    }
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

/// Private bytes (the commit charge) of the process.
fn private_bytes(child: &Child) -> u64 {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    let mut c = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    unsafe {
        GetProcessMemoryInfo(
            process(child),
            (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            c.cb,
        )
        .expect("GetProcessMemoryInfo");
    }
    c.PrivateUsage as u64
}

fn handle_count(child: &Child) -> u32 {
    use windows::Win32::System::Threading::GetProcessHandleCount;
    let mut n = 0;
    unsafe { GetProcessHandleCount(process(child), &mut n) }.expect("GetProcessHandleCount");
    n
}

/// The last `test: frames <n>` the frame counter logged (0 before the first).
fn last_frames(log: &str) -> u64 {
    log.lines()
        .rev()
        .find_map(|l| l.split("test: frames ").nth(1))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0)
}

/// Lines of a finished hotkey save (`saved <name> (<n> MB)`), not the emergency save's.
fn saved_lines(log: &str) -> usize {
    log.lines()
        .filter(|l| l.contains("saved ") && l.ends_with(" MB)") && !l.contains("emergency"))
        .count()
}

fn trim_clips(home: &TestHome) -> Vec<PathBuf> {
    home.clips()
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("_trim"))
        .collect()
}

fn quit_and_wait(home: &mut TestHome) {
    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running 10 s after the quit event:\n{}",
        home.log()
    );
}

/// A second launch shows the window and brings it to the foreground, titled DejaVu.
/// The one test that takes the foreground: it quits as soon as the check is done.
#[test]
#[ignore = "desktop"]
fn second_launch_opens_the_window() {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let mut home = TestHome::new("second-launch");
    home.activate = true;
    let Some(pid) = start(&mut home, &[]) else {
        return;
    };
    assert!(home.second_launch().success());
    let app = wait_app_window(pid, secs(3));
    let end = Instant::now() + secs(3);
    let mut foreground = false;
    while let Some(w) = &app {
        foreground = unsafe { GetForegroundWindow() }.0 as isize == w.hwnd;
        if foreground || Instant::now() > end {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Give the foreground back before any assert can fail.
    let quit = set_named_event(w!("Local\\DejaVu.Quit"));
    let log = home.log();
    let app = app.unwrap_or_else(|| panic!("no window after a second launch:\n{log}"));
    assert_eq!(app.title, "DejaVu");
    assert!(
        foreground,
        "the window is not the foreground window: {app:?}"
    );
    assert!(quit);
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running 10 s after the quit event"
    );
    home.assert_run_value_unchanged();
}

/// Quit while a clip plays (muted) and its trim writes: the exit stays within 10 s and
/// still writes the emergency clip.
#[test]
#[ignore = "desktop"]
fn exit_with_player_playing_and_trim_running() {
    let mut home = TestHome::new("exit-playing");
    let clip = player_fixture(&home);
    let open = clip.to_string_lossy().to_string();
    let Some(pid) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_OPEN", open.as_str()),
            ("DEJAVU_TEST_TRIM", "1"),
        ],
    ) else {
        return;
    };
    assert!(
        wait_app_window(pid, secs(5)).is_some(),
        "no window:\n{}",
        home.log()
    );
    assert!(
        wait_visible_rect(&home, None, secs(5)).is_some(),
        "the clip never showed:\n{}",
        home.log()
    );
    assert!(
        home.wait_log("test: trimming the open clip", secs(10)),
        "the trim never started:\n{}",
        home.log()
    );
    let trim_done_first = !trim_clips(&home).is_empty();
    let asked = Instant::now();
    assert!(set_named_event(w!("Local\\DejaVu.Quit")));
    let status = home.wait_exit(secs(10));
    let took = asked.elapsed();
    let log = home.log();
    assert!(
        status.is_some(),
        "still running 10 s after the quit:\n{log}"
    );
    println!(
        "exit took {took:?}; the trim file {} before the quit",
        if trim_done_first {
            "existed"
        } else {
            "did not exist yet"
        }
    );
    assert!(log.contains("exiting"), "{log}");
    assert!(log.contains("emergency save: saved"), "{log}");
    let clips = home.emergency_clips();
    assert_eq!(clips.len(), 1, "{clips:?}\n{log}");
    assert!(decodes(&clips[0]) > 0);
    assert!(!log.contains("panicked"), "{log}");
    home.assert_run_value_unchanged();
}

/// With the window hidden, the whole process (the recorder included) averages under
/// 1 % of one core over 30 s.
#[test]
#[ignore = "desktop"]
fn idle_cpu_with_the_window_hidden() {
    let mut home = TestHome::new("idle-cpu");
    let Some(_pid) = start(&mut home, &[]) else {
        return;
    };
    // Past the start's own work (first segments, the library's first scan).
    std::thread::sleep(secs(10));
    let child = &home.children[0];
    let (cpu0, t0) = (cpu_time(child), Instant::now());
    std::thread::sleep(secs(30));
    let (cpu1, wall) = (cpu_time(child), t0.elapsed());
    let percent = (cpu1 - cpu0).as_secs_f64() / wall.as_secs_f64() * 100.0;
    println!(
        "idle CPU, window hidden: {percent:.2} % of one core ({:?} over {wall:?})",
        cpu1 - cpu0
    );
    quit_and_wait(&mut home);
    assert!(percent < 1.0, "{percent:.2} % of one core");
    home.assert_run_value_unchanged();
}

/// Idle on Home, the Slint thread draws nothing. The title bar's fill counts up once a
/// second until the buffer is full, so the count starts once a 1-minute buffer is full.
#[test]
#[ignore = "desktop"]
fn idle_home_does_not_redraw() {
    let mut home = TestHome::with_config("idle-home", serde_json::json!({ "bufferMinutes": 1 }));
    let Some(pid) = start(&mut home, &[("DEJAVU_TEST_OPEN", "home")]) else {
        return;
    };
    assert!(
        wait_app_window(pid, secs(5)).is_some(),
        "no window:\n{}",
        home.log()
    );
    // The buffer fills (60 s) and the last tick's frame is drawn.
    std::thread::sleep(secs(70));
    let log = home.log();
    assert!(!log.contains("test: frames not counted"), "{log}");
    let before = last_frames(&log);
    assert!(before > 0, "no frame counted:\n{log}");
    std::thread::sleep(secs(10));
    let after = last_frames(&home.log());
    println!(
        "idle on Home: {} frames in 10 s ({before} before)",
        after - before
    );
    quit_and_wait(&mut home);
    assert_eq!(after, before, "the idle Home window redrew");
    home.assert_run_value_unchanged();
}

/// `SOAK_MINUTES` (default 10) of the exe with a save every 70 s (the hotkey's
/// WM_HOTKEY), the window closed and re-opened on Home every 2 min and a trim every
/// 3 min (`DEJAVU_TEST_OPEN_EVERY_S=120` with the trim hook), never taking the
/// foreground. Silent: `saveSound` is off. Shows one balloon per save.
/// `(early, late, growth)` of the per-minute handle floors: the lowest of minutes 2-4
/// against the lowest of the last three. Minute 1 is start-up. `None` under 6 minutes,
/// where the two windows would overlap.
fn handle_floor_growth(floors: &[u32]) -> Option<(u32, u32, i64)> {
    if floors.len() < 6 {
        return None;
    }
    let early = *floors[1..4].iter().min()?;
    let late = *floors[floors.len() - 3..].iter().min()?;
    Some((early, late, i64::from(late) - i64::from(early)))
}

#[test]
fn handle_floor_growth_compares_troughs() {
    assert_eq!(handle_floor_growth(&[900, 1143, 1150, 1145, 1300]), None);
    // A late sample on a peak is not growth; a rising floor is.
    let swings = [900, 1143, 1425, 1150, 1400, 1160, 1425, 1149];
    assert_eq!(handle_floor_growth(&swings), Some((1143, 1149, 6)));
    let leak = [900, 1100, 1150, 1200, 1300, 1400, 1500, 1600];
    assert_eq!(handle_floor_growth(&leak), Some((1100, 1400, 300)));
}

#[test]
#[ignore = "desktop"]
fn soak() {
    const GB: u64 = 1024 * 1024 * 1024;
    let minutes: u64 = std::env::var("SOAK_MINUTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|m| *m > 0)
        .unwrap_or(10);
    let mut home = TestHome::new("soak");
    let clip = player_fixture(&home);
    let open = clip.to_string_lossy().to_string();
    let Some(pid) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_OPEN", open.as_str()),
            ("DEJAVU_TEST_TRIM", "1"),
            ("DEJAVU_TEST_OPEN_EVERY_S", "120"),
        ],
    ) else {
        return;
    };
    let hotkey = hotkey_window(pid).expect("the hotkey window");
    let begin = Instant::now();
    let total = secs(minutes * 60);
    let mut next_save = begin + secs(70);
    let mut next_sample = begin + secs(60);
    let mut saves = 0usize;
    // (minute, private bytes, handles)
    let mut samples: Vec<(u64, u64, u32)> = Vec::new();
    // The fewest handles seen in each minute. The count swings by a few hundred with
    // each save, trim and re-open (1143 to 1425 in one run), so one sample a minute
    // can land on a peak; the troughs show whether the floor rises.
    let mut floors: Vec<u32> = Vec::new();
    let mut floor = u32::MAX;
    let mut next_floor = begin + secs(60);
    let mut peak = 0u64;
    while begin.elapsed() < total {
        if home.children[0].try_wait().unwrap().is_some() {
            panic!("the exe ended during the soak:\n{}", home.log());
        }
        let now = Instant::now();
        if now >= next_save {
            unsafe { PostMessageW(Some(hotkey), WM_HOTKEY, WPARAM(1), LPARAM(0)) }.unwrap();
            saves += 1;
            next_save += secs(70);
        }
        let private = private_bytes(&home.children[0]);
        peak = peak.max(private);
        floor = floor.min(handle_count(&home.children[0]));
        if now >= next_floor {
            floors.push(floor);
            floor = u32::MAX;
            next_floor += secs(60);
        }
        if now >= next_sample {
            let minute = samples.len() as u64 + 1;
            let handles = handle_count(&home.children[0]);
            println!(
                "soak minute {minute}: {} MB private, {handles} handles",
                private / (1024 * 1024)
            );
            samples.push((minute, private, handles));
            next_sample += secs(60);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // The last save finishes.
    let end = Instant::now() + secs(20);
    while saved_lines(&home.log()) < saves && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(200));
    }
    quit_and_wait(&mut home);
    let log = home.log();
    let saved = saved_lines(&log);
    let trims = trim_clips(&home).len();
    let reopens = log.matches("test: re-opening home").count();
    println!(
        "soak {minutes} min: {saves} saves posted, {saved} saved (about {saved} balloons), \
         {trims} trims, {reopens} re-opens of Home, peak {} MB private",
        peak / (1024 * 1024)
    );
    assert!(!log.contains("panicked"), "{log}");
    assert_eq!(saved, saves, "every save logged saved:\n{log}");
    assert!(trims >= 1, "no trim was written:\n{log}");
    assert!(peak < 3 * GB / 2, "private bytes peaked at {peak}");
    println!("handle floor per minute: {floors:?}");
    match handle_floor_growth(&floors) {
        Some((early, late, growth)) => {
            println!("handle floor: {early} early, {late} late, growth {growth}");
            assert!(
                growth <= 200,
                "the handle floor grew by {growth}: {floors:?}"
            );
        }
        None => println!("SKIP handle growth: the soak was too short (needs 6 minutes)"),
    }
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();
}

/// The pids whose parent is `pid`.
fn children_of(pid: u32) -> Vec<u32> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            if e.th32ParentProcessID == pid {
                out.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// True while `pid` names a live process.
fn alive(pid: u32) -> bool {
    use windows::Win32::Foundation::WAIT_TIMEOUT;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                running
            }
            Err(_) => false,
        }
    }
}

/// Exit with a shrink running: the worker dies with the app, the clip is untouched, and
/// the next start shrinks it and moves the original to the test's bin stand-in. Run in
/// release: `cargo test -p dejavu --release --features test-hooks --test exe --locked
/// -- --ignored --test-threads=1 exit_kills_the_worker`.
#[test]
#[ignore = "desktop"]
fn exit_kills_the_worker() {
    use chrono::{Duration as Span, Local};
    use std::time::SystemTime;

    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder for the detail fixture's AV1 source");
        return;
    }
    let mut home = TestHome::new("exit-worker");
    let stamp = Local::now() - Span::hours(2);
    let clip = home
        .clips
        .join(format!("testgame_{}.mp4", stamp.format("%Y-%m-%d_%H%M%S")));
    {
        let _com = dejavu_win::com::ComGuard::mta();
        dejavu_win::testutil::write_detail_fixture(&clip, 1280, 720, 30, 10, 1)
            .expect("detail fixture");
    }
    let mtime = SystemTime::now() - Duration::from_secs(2 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let since = (Local::now() - Span::hours(3)).naive_local();
    std::fs::write(
        home.data.join("prefs.json"),
        format!(
            r#"{{"schema":1,"shrinkClips":true,"shrinkSince":"{}"}}"#,
            since.format("%Y-%m-%dT%H:%M:%S")
        ),
    )
    .unwrap();
    let bin = home.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let bin_text = bin.to_string_lossy().into_owned();
    let env = [
        ("DEJAVU_TEST_IDLE", "always"),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_RECYCLE_DIR", bin_text.as_str()),
    ];
    let original = std::fs::read(&clip).unwrap();

    // 1. A worker starts; the quit kills it within the watchdog.
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    let end = Instant::now() + secs(60);
    let worker = loop {
        if let Some(&w) = children_of(pid).first() {
            break w;
        }
        assert!(
            Instant::now() < end,
            "no --media-worker within 60 s:\n{}",
            home.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    std::thread::sleep(secs(2));
    let quit = Instant::now();
    quit_and_wait(&mut home);
    println!("exit took {:?} with a shrink running", quit.elapsed());
    let end = Instant::now() + secs(2);
    while alive(worker) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(worker), "the media worker outlived the app");
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    assert_eq!(std::fs::read(&clip).unwrap(), original, "the clip changed");
    let log = home.log();
    assert!(log.contains("emergency save: saved"), "{log}");
    let name = clip.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        !log.contains(&format!("shrink: kept {name}")),
        "the exit's kill counted as an attempt:
{log}"
    );
    home.children.clear();

    // 2. The next start shrinks it.
    let Some(_) = start(&mut home, &env) else {
        return;
    };
    let done = format!("shrink: {name} ");
    assert!(
        home.wait_log(&done, secs(300)),
        "no shrink of {name} within 5 min:\n{}",
        home.log()
    );
    let log = home.log();
    println!(
        "{}",
        log.lines()
            .filter(|l| l.contains("shrink"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let after = std::fs::metadata(&clip).unwrap();
    assert!(after.len() < original.len() as u64, "not smaller");
    let kept = after.modified().unwrap();
    let delta = kept.duration_since(mtime).unwrap_or_else(|e| e.duration());
    assert!(
        delta < Duration::from_secs(2),
        "the mtime moved by {delta:?}"
    );
    let marker = dejavu_core::mp4::read_marker_path(&clip).expect("the marker");
    assert!(marker.contains(r#""from":"av1""#), "{marker}");
    let in_bin: Vec<_> = std::fs::read_dir(&bin)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(in_bin.len(), 1, "{in_bin:?}");
    assert_eq!(
        std::fs::read(bin.join(&in_bin[0])).unwrap(),
        original,
        "the bin holds the original"
    );
    assert!(decodes(&clip) > 0);
    quit_and_wait(&mut home);
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();
}

/// Stage 3 acceptance: the quit event (what tray Exit does) with a shrink running, three
/// times. Every exit is inside the 10 s watchdog, the emergency clip is written and no
/// worker is left; prints each time and the max. Run in release: `cargo test -p dejavu
/// --release --features test-hooks --test exe --locked -- --ignored --test-threads=1
/// exit_timing_with_jobs`.
#[test]
#[ignore = "desktop"]
fn exit_timing_with_jobs() {
    use chrono::{Duration as Span, Local};
    use std::time::SystemTime;

    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    // One 20 s 1080p60 source, long enough that the shrink is still running at the quit.
    let fixture =
        std::env::temp_dir().join(format!("dejavu-exit-timing-{}.mp4", std::process::id()));
    {
        let _com = dejavu_win::com::ComGuard::mta();
        dejavu_win::testutil::write_detail_fixture(&fixture, 1920, 1080, 60, 20, 1)
            .expect("detail fixture");
    }
    let mut times: Vec<Duration> = Vec::new();
    for round in 0..3 {
        let mut home = TestHome::new(&format!("exit-shrink-{round}"));
        let stamp = Local::now() - Span::hours(2);
        let clip = home
            .clips
            .join(format!("testgame_{}.mp4", stamp.format("%Y-%m-%d_%H%M%S")));
        std::fs::copy(&fixture, &clip).unwrap();
        let bin = home.root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let bin_text = bin.to_string_lossy().into_owned();
        let mut env = vec![
            ("DEJAVU_TEST_NO_AUTOSTART", "1"),
            ("DEJAVU_TEST_RECYCLE_DIR", bin_text.as_str()),
        ];
        // Old enough to shrink, and the idle gate always open.
        let mtime = SystemTime::now() - Duration::from_secs(2 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&clip)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let since = (Local::now() - Span::hours(3)).naive_local();
        std::fs::write(
            home.data.join("prefs.json"),
            format!(
                r#"{{"schema":1,"shrinkClips":true,"shrinkSince":"{}"}}"#,
                since.format("%Y-%m-%dT%H:%M:%S")
            ),
        )
        .unwrap();
        env.push(("DEJAVU_TEST_IDLE", "always"));
        let original_len = std::fs::metadata(&clip).unwrap().len();
        let Some(pid) = start(&mut home, &env) else {
            return;
        };
        let end = Instant::now() + secs(60);
        let worker = loop {
            if let Some(&w) = children_of(pid).first() {
                break w;
            }
            assert!(
                Instant::now() < end,
                "no --media-worker for the shrink within 60 s:\n{}",
                home.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        std::thread::sleep(secs(2));
        assert!(
            alive(worker),
            "the shrink worker finished before the quit:\n{}",
            home.log()
        );
        let quit = Instant::now();
        quit_and_wait(&mut home);
        let took = quit.elapsed();
        println!("EXIT with a shrink running, round {round}: {took:?}");
        times.push(took);
        let end = Instant::now() + secs(2);
        while alive(worker) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(worker), "the shrink worker outlived the app");
        assert!(!real_dejavu_running(), "a DejaVu is still running");
        let log = home.log();
        assert!(log.contains("emergency save: saved"), "{log}");
        assert_eq!(
            std::fs::metadata(&clip).unwrap().len(),
            original_len,
            "the clip changed"
        );
        home.children.clear();
        home.assert_run_value_unchanged();
    }
    let _ = std::fs::remove_file(&fixture);
    let max = times.iter().copied().max().unwrap();
    println!("EXIT max with a shrink running: {max:?}");
    assert!(max < secs(10), "an exit with a shrink running took {max:?}");
}

/// A PC without hardware AV1 decode, simulated with `DEJAVU_TEST_NO_HW_AV1=1` (the AV1
/// probes run on the WARP adapter, which has no video hardware): the H.264 clip is left
/// alone and the log says why, the AV1 clip still shrinks to AV1 (its own codec), decoded
/// in software, and its original goes to the test's bin stand-in. Run in release:
/// `cargo test -p dejavu --release --features test-hooks --test exe --locked -- --ignored
/// --test-threads=1 no_hw_av1_shrink_end_to_end`.
#[test]
#[ignore = "desktop"]
fn no_hw_av1_shrink_end_to_end() {
    use chrono::{Duration as Span, Local};
    use dejavu_win::testutil::{FixtureCodec, write_detail_fixture_as};
    use std::time::SystemTime;

    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    // The AV1 source is made here, on this PC's real AV1 encoder, before the app starts.
    assert!(
        dejavu_win::engine::av1_available(),
        "the AV1 source clip needs a hardware AV1 encoder"
    );
    let mut home = TestHome::new("no-hw-av1");
    let stamp = Local::now() - Span::hours(2);
    let name_at = |m: i64| {
        format!(
            "testgame_{}.mp4",
            (stamp + Span::minutes(m)).format("%Y-%m-%d_%H%M%S")
        )
    };
    let (av1_name, h264_name) = (name_at(0), name_at(1));
    let (av1, h264) = (home.clips.join(&av1_name), home.clips.join(&h264_name));
    {
        let _com = dejavu_win::com::ComGuard::mta();
        write_detail_fixture_as(&av1, 1280, 720, 30, 10, 1, FixtureCodec::Av1).expect("AV1");
        write_detail_fixture_as(&h264, 1280, 720, 30, 10, 1, FixtureCodec::H264).expect("H.264");
    }
    let mtime = SystemTime::now() - Duration::from_secs(2 * 3600);
    for p in [&av1, &h264] {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }
    let since = (Local::now() - Span::hours(3)).naive_local();
    std::fs::write(
        home.data.join("prefs.json"),
        format!(
            r#"{{"schema":1,"shrinkClips":true,"shrinkSince":"{}"}}"#,
            since.format("%Y-%m-%dT%H:%M:%S")
        ),
    )
    .unwrap();
    let bin = home.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let bin_text = bin.to_string_lossy().into_owned();
    let env = [
        ("DEJAVU_TEST_NO_HW_AV1", "1"),
        ("DEJAVU_TEST_IDLE", "always"),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_RECYCLE_DIR", bin_text.as_str()),
    ];
    let (av1_bytes, h264_bytes) = (std::fs::read(&av1).unwrap(), std::fs::read(&h264).unwrap());

    let Some(_) = start(&mut home, &env) else {
        return;
    };
    let done = format!("shrink: {av1_name} ");
    let shrunk = home.wait_log(&done, secs(300));
    let log = home.log();
    println!(
        "{}",
        log.lines()
            .filter(|l| l.contains("shrink")
                || l.contains("AV1")
                || l.contains("frame source")
                || l.contains("buffering started"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(shrunk, "no shrink of {av1_name} within 5 min:\n{log}");
    assert!(
        log.contains("test hook: no hardware AV1"),
        "the hook was off:\n{log}"
    );
    assert!(log.contains("AV1 hardware decode: no"), "{log}");
    assert!(log.contains("AV1 decode: software only"), "{log}");
    // A PC without hardware AV1 records H.264.
    assert!(log.contains("buffering started: codec H264"), "{log}");
    assert!(
        log.contains(&format!(
            "shrink: skipped {h264_name}: this PC has no hardware AV1 decoder"
        )),
        "the H.264 skip is not in the log:\n{log}"
    );
    quit_and_wait(&mut home);
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();

    // The H.264 clip is untouched; the AV1 clip shrank and its original is in the bin.
    assert_eq!(
        std::fs::read(&h264).unwrap(),
        h264_bytes,
        "the H.264 clip changed"
    );
    let after = std::fs::metadata(&av1).unwrap();
    assert!(
        after.len() < av1_bytes.len() as u64,
        "the AV1 clip is not smaller"
    );
    let marker = dejavu_core::mp4::read_marker_path(&av1).expect("the marker");
    assert!(marker.contains(r#""from":"av1""#), "{marker}");
    let info = dejavu_core::mp4::read_info_path(&av1, dejavu_core::mp4::Detail::Summary).unwrap();
    assert_eq!(&info.codec, b"av01", "the shrink did not write AV1");
    let in_bin: Vec<_> = std::fs::read_dir(&bin)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(in_bin.len(), 1, "{in_bin:?}");
    assert_eq!(
        std::fs::read(bin.join(&in_bin[0])).unwrap(),
        av1_bytes,
        "the bin holds the AV1 original"
    );
    assert!(decodes(&av1) > 0);
}
