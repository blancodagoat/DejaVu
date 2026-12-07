//! Whole-exe tests: the debug `DejaVu.exe` against temp data dirs. All gated:
//! `cargo test -p dejavu --test exe --locked -- --ignored --test-threads=1`.
//!
//! Every test uses `TestHome`: a pre-written config (no first run; and a test instance never
//! writes HKCU Run, neither the first run's enable nor the repair of a later launch;
//! no save chime, mic, system audio, indicator or update check), its own data and
//! buffer dirs, the Run value checked before and after, and the child killed on drop.
//! A real DejaVu (1.4's mutex) makes every test SKIP.
//!
//! Side by side: each test's exe gets its own instance (`DEJAVU_TEST_INSTANCE`: its own
//! single-instance mutex, show-settings and quit events) and its own save hotkey, and the
//! tests that need neither the visible desktop, the foreground nor the tray run on a Win32
//! desktop of their own (`own_desktop`). `.config/nextest.toml` lists which run where.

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
use windows::core::{BOOL, HSTRING, w};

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

/// The Run value as this test process first saw it, read once: a test that fails before
/// its own check must not hand a changed value to the next test as its "before".
fn run_value_at_start() -> Option<String> {
    static AT_START: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    AT_START.get_or_init(run_value).clone()
}

/// A real DejaVu (1.4 or a dev build without a test instance) holds
/// `Local\DejaVu.SingleInstance`.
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

fn set_named_event(name: &HSTRING) -> bool {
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
    /// `DEJAVU_TEST_INSTANCE`: the suffix of this home's mutex and events.
    instance: String,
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
            "saveHotkey": test_hotkey(test),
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
            // Off: every exe would fight over the default Alt+F11 side by side.
            "screenshotHotkey": "None",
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
            run_before: run_value_at_start(),
            instance: format!("exe-{}-{test}", std::process::id()),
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
            .env("DEJAVU_TEST_INSTANCE", &self.instance)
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

    /// Sets this home's quit event (`Local\DejaVu.Quit.<instance>`), as an outside manager
    /// sets 1.4's.
    fn quit(&self) -> bool {
        set_named_event(&HSTRING::from(format!(
            "Local\\DejaVu.Quit.{}",
            self.instance
        )))
    }

    /// The Run value is what it was when this test process started.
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
        // `DEJAVU_TEST_KEEP_HOME=1` keeps the folder for a look afterwards.
        if std::env::var_os("DEJAVU_TEST_KEEP_HOME").is_none_or(|v| v != "1") {
            let _ = std::fs::remove_dir_all(&self.root);
        }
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

/// Every `TestHome` name (a trailing `-<n>` dropped), in a fixed order: the index picks the
/// home's save hotkey.
const HOMES: [&str; 31] = [
    "caught-panic",
    "chrome",
    "endsession",
    "endsession-alone",
    "endsession-playing",
    "exit-playing",
    "exit-shrink",
    "exit-worker",
    "fail-window",
    "first-run",
    "idle-cpu",
    "idle-home",
    "no-hw-av1",
    "player-capture",
    "player-delete",
    "player-layout",
    "quit",
    "second-launch",
    "shell-panic",
    "shrink-delete",
    "shrink-game",
    "shrink-idle",
    "shrink-open",
    "shrink-tray-exit",
    "soak",
    "stall",
    "affinity-wgc",
    "affinity-wgc-control",
    "affinity-dup",
    "affinity-dup-control",
    "screenshot",
];

/// A save hotkey of the home's own, so tests side by side never fight over one (the loser
/// would log "could not be registered" and show a balloon). The tests press it by posting
/// WM_HOTKEY to the hotkey window, so which key it is never matters: F13-F24 with three
/// modifiers, which no game or overlay uses.
fn test_hotkey(test: &str) -> String {
    const MODS: [&str; 4] = ["Ctrl+Alt+Shift", "Ctrl+Shift", "Ctrl+Alt", "Alt+Shift"];
    let base = match test.rsplit_once('-') {
        Some((head, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => test,
    };
    let slot = HOMES
        .iter()
        .position(|h| *h == base)
        .unwrap_or_else(|| panic!("add {base:?} to HOMES"));
    format!("{}+F{}", MODS[slot / 12], 13 + slot % 12)
}

#[test]
fn test_hotkeys_differ() {
    let keys: std::collections::HashSet<String> = HOMES.iter().map(|h| test_hotkey(h)).collect();
    assert_eq!(keys.len(), HOMES.len());
    for k in &keys {
        // An unparsable key would fall back to the default for every home.
        let b = dejavu_core::hotkey::HotkeyBinding::parse(k).unwrap_or_else(|| panic!("{k}"));
        assert_ne!(b, dejavu_core::hotkey::HotkeyBinding::DEFAULT_SAVE);
    }
    assert_eq!(test_hotkey("exit-shrink-2"), test_hotkey("exit-shrink"));
    assert_eq!(test_hotkey("caught-panic"), "Ctrl+Alt+Shift+F13");
    assert_eq!(test_hotkey("stall"), "Ctrl+Alt+F14");
}

/// Set in the child `own_desktop` starts: the desktop the test runs on.
const DESKTOP_VAR: &str = "DEJAVU_EXE_TEST_DESKTOP";

/// Runs the calling test (`name`: its function name) again, in a child test process on a
/// Win32 desktop of its own (`CreateDesktopW`, `STARTUPINFOW.lpDesktop`). The exe the child
/// starts inherits that desktop, so its windows, focus and z-order never meet another test's
/// or the owner's. True in the parent: the child ran, its output is printed and its result
/// asserted, so the test is done. False in the child, which goes on with the test.
///
/// Only for tests that need none of the visible desktop (screen capture of the window), the
/// foreground, the tray icon (only the default desktop has a taskbar) and the real idle
/// gate (off the input desktop `SHQueryUserNotificationState` reads QUNS_BUSY, so a shrink
/// under `DEJAVU_TEST_IDLE=quiet` waits forever).
/// `DEJAVU_TEST_SHARED_DESKTOP=1` runs them on the caller's desktop instead.
fn own_desktop(name: &str) -> bool {
    if std::env::var_os(DESKTOP_VAR).is_some()
        || std::env::var_os("DEJAVU_TEST_SHARED_DESKTOP").is_some_and(|v| v == "1")
    {
        return false;
    }
    let desktop = format!("dejavu-test-{}-{name}", std::process::id());
    let (code, out) = run_on_desktop(&desktop, name);
    print!("{out}");
    assert_eq!(code, 0, "{name} failed on desktop {desktop}");
    assert!(
        out.contains("test result: ok. 1 passed"),
        "{name} did not run in the child:\n{out}"
    );
    true
}

/// The child of `own_desktop`: this test binary, filtered to `name`, on a new desktop, in a
/// kill-on-close job (a parent that dies takes the child and its exe along). Its stdout
/// and stderr go to a file, read back when it exits. `(exit code, output)`.
fn run_on_desktop(desktop: &str, name: &str) -> (u32, String) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{GENERIC_ALL, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS,
    };
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        GetExitCodeProcess, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW,
        WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    let out_path = std::env::temp_dir().join(format!("{desktop}.out"));
    // The longest isolated test takes about 3 min; past this the child is stuck.
    const LIMIT_MS: u32 = 15 * 60 * 1000;
    let exe = std::env::current_exe().expect("the test binary");
    let mut cmd: Vec<u16> = format!(
        "\"{}\" {name} --exact --include-ignored --nocapture --test-threads=1",
        exe.display()
    )
    .encode_utf16()
    .chain([0])
    .collect();
    // This process's environment plus the marker, sorted as CreateProcessW wants it.
    let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(k, _)| !k.eq_ignore_ascii_case(DESKTOP_VAR))
        .collect();
    vars.push((DESKTOP_VAR.into(), desktop.into()));
    vars.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
    let mut env: Vec<u16> = Vec::new();
    for (k, v) in &vars {
        env.extend(k.encode_wide());
        env.push(u16::from(b'='));
        env.extend(v.encode_wide());
        env.push(0);
    }
    env.push(0);
    let station = HSTRING::from(format!("WinSta0\\{desktop}"));

    let code = unsafe {
        let desk = CreateDesktopW(
            &HSTRING::from(desktop),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            GENERIC_ALL.0,
            None,
        )
        .expect("CreateDesktopW");
        let inherit = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let out = CreateFileW(
            &HSTRING::from(out_path.as_os_str()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&inherit as *const SECURITY_ATTRIBUTES),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .expect("the child's output file");
        let job = CreateJobObjectW(None, None).expect("CreateJobObjectW");
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const std::ffi::c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .expect("job limits");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(station.as_ptr() as *mut u16),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: HANDLE::default(),
            hStdOutput: out,
            hStdError: out,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        CreateProcessW(
            None,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(env.as_ptr() as *const std::ffi::c_void),
            None,
            &startup,
            &mut info,
        )
        .expect("CreateProcessW on the test desktop");
        let _ = CloseHandle(out);
        AssignProcessToJobObject(job, info.hProcess).expect("the child into the job");
        ResumeThread(info.hThread);
        let waited = WaitForSingleObject(info.hProcess, LIMIT_MS);
        let mut code = 1;
        if waited == WAIT_OBJECT_0 {
            let _ = GetExitCodeProcess(info.hProcess, &mut code);
        } else {
            let _ = TerminateJobObject(job, 1);
        }
        let _ = CloseHandle(info.hThread);
        let _ = CloseHandle(info.hProcess);
        // Kill-on-close: whatever the child left running ends here.
        let _ = CloseHandle(job);
        let _ = CloseDesktop(desk);
        if waited != WAIT_OBJECT_0 {
            let out = std::fs::read_to_string(&out_path).unwrap_or_default();
            let _ = std::fs::remove_file(&out_path);
            panic!("{name} still ran after {LIMIT_MS} ms on desktop {desktop}:\n{out}");
        }
        code
    };
    let out = std::fs::read(&out_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    (code, String::from_utf8_lossy(&out).into_owned())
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
    if own_desktop("first_run_opens_the_window_once") {
        return;
    }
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
    if own_desktop("quit_with_window_open_exits_and_saves") {
        return;
    }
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
    assert!(home.quit());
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
    if own_desktop("stalled_ui_never_delays_a_save") {
        return;
    }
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
    if own_desktop("end_session_on_the_slint_window_waits_for_the_save") {
        return;
    }
    end_session_case("endsession", true, false);
}

#[test]
#[ignore = "desktop"]
fn end_session_on_the_slint_window_alone_still_saves() {
    if own_desktop("end_session_on_the_slint_window_alone_still_saves") {
        return;
    }
    end_session_case("endsession-alone", false, false);
}

/// Plan stage 2 Task 22: the Task 1 end-session case with a clip playing and a trim
/// writing.
#[test]
#[ignore = "desktop"]
fn end_session_with_player_playing() {
    if own_desktop("end_session_with_player_playing") {
        return;
    }
    end_session_case("endsession-playing", true, true);
}

/// A panic on the shell thread outside the WndProc wrapper must end the process: a
/// process left in the Slint loop holds the single-instance mutex with no tray icon.
#[test]
#[ignore = "desktop"]
fn shell_thread_panic_ends_the_process() {
    if own_desktop("shell_thread_panic_ends_the_process") {
        return;
    }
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
    if own_desktop("window_failure_after_startup_is_noticed") {
        return;
    }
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
    if own_desktop("caught_shell_panic_is_logged") {
        return;
    }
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

    assert!(home.quit());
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
    if own_desktop("chrome_hit_test") {
        return;
    }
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

    assert!(home.quit());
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
/// The small fixture lands in the Recycle Bin of the drive holding %TEMP%; the test
/// removes that entry again when it ends.
#[test]
#[ignore = "desktop"]
fn delete_the_playing_clip() {
    if own_desktop("delete_the_playing_clip") {
        return;
    }
    let mut home = TestHome::new("player-delete");
    let clip = player_fixture(&home);
    let _bin = BinGuard(vec![clip.clone()]);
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
    assert!(home.quit());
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
    if own_desktop("surface_tracks_layout") {
        return;
    }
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

    assert!(home.quit());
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
        GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SetWindowPos,
    };
    let mut home = TestHome::new("player-capture");
    let clip = player_fixture(&home);
    let open = clip.to_string_lossy().to_string();
    let Some(pid) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_OPEN", open.as_str()),
            // The window is out of screen captures by design (owner answer C4); the
            // control pass makes it capturable so the pixels can be read back.
            ("DEJAVU_TEST_AFFINITY", "none"),
        ],
    ) else {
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
        // Topmost (not activated) so no other window can sit over the pixels read back.
        SetWindowPos(
            h,
            Some(HWND_TOPMOST),
            40,
            40,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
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
            Some(HWND_NOTOPMOST),
            before.left,
            before.top,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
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
    assert!(home.quit());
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

/// User plus kernel CPU time of the process's main thread (its first-created thread,
/// which runs the Slint loop) so far.
fn main_thread_cpu(pid: u32) -> Duration {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows::Win32::System::Threading::{
        GetThreadTimes, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
    };
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let mut best: Option<(u64, u64)> = None;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).expect("thread snapshot");
        let mut e = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(snap, &mut e).is_ok();
        while more {
            if e.th32OwnerProcessID == pid
                && let Ok(t) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, e.th32ThreadID)
            {
                let (mut created, mut exited, mut kernel, mut user) = Default::default();
                if GetThreadTimes(t, &mut created, &mut exited, &mut kernel, &mut user).is_ok() {
                    let used = ticks(kernel) + ticks(user);
                    if best.is_none_or(|(c, _)| ticks(created) < c) {
                        best = Some((ticks(created), used));
                    }
                }
                let _ = CloseHandle(t);
            }
            more = Thread32Next(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    Duration::from_nanos(best.expect("the process has a thread").1 * 100)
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
    assert!(home.quit());
    assert!(
        home.wait_exit(secs(10)).is_some(),
        "still running 10 s after the quit event:\n{}",
        home.log()
    );
}

/// Why this desktop's foreground window cannot be taken by the app under test (it belongs
/// to an elevated process, whose token a non-elevated test cannot even open), or None when
/// it can, or the foreground is the app's own.
fn foreground_out_of_reach(app_pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let fg = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid == 0 || pid == app_pid {
            return None;
        }
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return Some(format!("process {pid} cannot be opened, so it is elevated"));
        };
        let mut token = Default::default();
        let verdict = if OpenProcessToken(proc, TOKEN_QUERY, &mut token).is_err() {
            Some(format!(
                "process {pid} has a token this test cannot open, so it is elevated"
            ))
        } else {
            let mut e = TOKEN_ELEVATION::default();
            let mut n = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut e as *mut TOKEN_ELEVATION).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut n,
            );
            let _ = CloseHandle(token);
            (ok.is_ok() && e.TokenIsElevated != 0).then(|| format!("process {pid} is elevated"))
        };
        let _ = CloseHandle(proc);
        verdict
    }
}

/// A second launch the user makes (Explorer, a shortcut) comes with the right to take the
/// foreground; one a background test process spawns does not, and Windows then refuses the
/// running instance's takeover whenever another app (a terminal) holds the foreground. A
/// synthetic Alt tap makes this process eligible, then it hands the right on to any process.
fn allow_foreground_takeover() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_MENU, keybd_event,
    };
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    unsafe {
        keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_KEYUP, 0);
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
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
    allow_foreground_takeover();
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
    // Judge who holds the foreground while the attempt is still current, then give it back
    // before any assert can fail.
    let out_of_reach = if foreground {
        None
    } else {
        foreground_out_of_reach(pid)
    };
    let quit = home.quit();
    let log = home.log();
    let app = app.unwrap_or_else(|| panic!("no window after a second launch:\n{log}"));
    assert_eq!(app.title, "DejaVu");
    if let Some(why) = out_of_reach {
        // Not a verdict on the product: Windows does not let a non-elevated process take
        // the foreground from this window, and the test cannot change who holds it.
        println!(
            "SKIP: the foreground was not takeable ({why}); the foreground path was not exercised"
        );
        assert!(quit);
        assert!(home.wait_exit(secs(10)).is_some());
        home.assert_run_value_unchanged();
        return;
    }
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
    if own_desktop("exit_with_player_playing_and_trim_running") {
        return;
    }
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
    assert!(home.quit());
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

/// With the window hidden, the main thread (the Slint loop) uses under 1 % of one core
/// over 30 s: a hidden window costs nothing. The whole process, recorder included, stays
/// under 5 %: the recorder encodes only frames that change, so its cost follows what
/// the desktop shows (0 % on a still desktop, about 3 % with a busy one in a debug
/// build), and 5 % still catches a spinning thread.
#[test]
#[ignore = "desktop"]
fn idle_cpu_with_the_window_hidden() {
    let mut home = TestHome::new("idle-cpu");
    let Some(pid) = start(&mut home, &[]) else {
        return;
    };
    // Past the start's own work (first segments, the library's first scan).
    std::thread::sleep(secs(10));
    let child = &home.children[0];
    let (cpu0, main0, t0) = (cpu_time(child), main_thread_cpu(pid), Instant::now());
    std::thread::sleep(secs(30));
    let (cpu1, main1, wall) = (cpu_time(child), main_thread_cpu(pid), t0.elapsed());
    let share = |d: Duration| d.as_secs_f64() / wall.as_secs_f64() * 100.0;
    let (percent, main_percent) = (share(cpu1 - cpu0), share(main1 - main0));
    println!(
        "idle CPU, window hidden: main thread {main_percent:.2} % of one core ({:?}), \
         process {percent:.2} % ({:?}) over {wall:?}",
        main1 - main0,
        cpu1 - cpu0
    );
    quit_and_wait(&mut home);
    // The main thread set up the Slint backend at startup: zero would mean the wrong thread.
    assert!(
        main1 > Duration::ZERO,
        "the main thread shows no CPU at all"
    );
    assert!(
        main_percent < 1.0,
        "main thread {main_percent:.2} % of one core"
    );
    assert!(percent < 5.0, "process {percent:.2} % of one core");
    home.assert_run_value_unchanged();
}

/// Idle on Home, the Slint thread draws nothing. The title bar's fill counts up once a
/// second until the buffer is full, so the count starts once the fill has stopped: at
/// `FAST_FILL_S` (`DEJAVU_TEST_BUFFER_FILL_S`) instead of the 1-minute buffer's 60 s.
/// The real window (`bufferMinutes * 60`) is asserted by the app's
/// `app_link_reads_without_the_shell` and dejavu-core's
/// `status_window_is_the_buffer_unless_a_test_asks`.
#[test]
#[ignore = "desktop"]
fn idle_home_does_not_redraw() {
    const FAST_FILL_S: u64 = 10;
    if own_desktop("idle_home_does_not_redraw") {
        return;
    }
    let mut home = TestHome::with_config("idle-home", serde_json::json!({ "bufferMinutes": 1 }));
    let fill = FAST_FILL_S.to_string();
    let env = [
        ("DEJAVU_TEST_OPEN", "home"),
        ("DEJAVU_TEST_BUFFER_FILL_S", fill.as_str()),
    ];
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    assert!(
        wait_app_window(pid, secs(5)).is_some(),
        "no window:\n{}",
        home.log()
    );
    // The fill stops (FAST_FILL_S) and the last tick's frame is drawn.
    std::thread::sleep(secs(FAST_FILL_S + 10));
    let log = home.log();
    assert!(
        log.contains(&format!(
            "test hook: the title bar's fill stops at {FAST_FILL_S} s"
        )),
        "the fill hook is off:\n{log}"
    );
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
/// release: `cargo test -p dejavu --profile test-release --features test-hooks --test exe --locked
/// -- --ignored --test-threads=1 exit_kills_the_worker`.
#[test]
#[ignore = "desktop"]
fn exit_kills_the_worker() {
    if own_desktop("exit_kills_the_worker") {
        return;
    }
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
        if let Some(&w) = children_running(pid, "DejaVu.exe").first() {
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
/// --profile test-release --features test-hooks --test exe --locked -- --ignored --test-threads=1
/// exit_timing_with_jobs`.
#[test]
#[ignore = "desktop"]
fn exit_timing_with_jobs() {
    if own_desktop("exit_timing_with_jobs") {
        return;
    }
    use chrono::{Duration as Span, Local};
    use std::time::SystemTime;

    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    // One 20 s 1080p60 source, long enough that the shrink is still running at the quit.
    let fixture = dejavu_core::testdir::TestFile::new(
        std::env::temp_dir().join(format!("dejavu-exit-timing-{}.mp4", std::process::id())),
    );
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
            if let Some(&w) = children_running(pid, "DejaVu.exe").first() {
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
/// `cargo test -p dejavu --profile test-release --features test-hooks --test exe --locked -- --ignored
/// --test-threads=1 no_hw_av1_shrink_end_to_end`.
#[test]
#[ignore = "desktop"]
fn no_hw_av1_shrink_end_to_end() {
    if own_desktop("no_hw_av1_shrink_end_to_end") {
        return;
    }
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
        // 1080p: NVIDIA's AV1 MFT writes smaller AV1 that Media Foundation cannot read
        // back (`Av1Gate::try_claim_self_test`), so a smaller source would never decode.
        write_detail_fixture_as(&av1, 1920, 1080, 30, 10, 1, FixtureCodec::Av1).expect("AV1");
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

// ---------------------------------------------------------------------------------------
// Stage 3 manual checks, automated. Each drives the real exe with a temp
// config, mostly with the window open on Home or the player (`DEJAVU_TEST_TRACE_JOBS=1`
// logs every change of the title bar's and the cards' jobs text), and checks what the
// owner's checklist row says they should see. Release: `cargo build -p dejavu-win
// --profile test-release --bin dejavu-probe`, then `cargo test -p dejavu --profile test-release --features
// test-hooks --test exe --locked -- --ignored --test-threads=1 <name>`.
// ---------------------------------------------------------------------------------------

/// A detail-fixture clip in `home`'s save root, named and dated two hours ago (old
/// enough to shrink), with prefs that turn shrink on for clips saved since three hours
/// ago. AV1 where the PC has an AV1 encoder, else H.264. `marked` gates each audio
/// track's tone in 100 ms blocks so audio sync can be cross-correlated.
/// The idle gate's start hold, in seconds, for the shrink tests that do not test it
/// (`DEJAVU_TEST_IDLE_HOLD_S`); `shrink_on_idle_end_to_end` keeps the real one.
const FAST_START_HOLD_S: u32 = 2;

fn shrink_fixture(
    home: &TestHome,
    size: (u32, u32),
    fps: u32,
    seconds: u32,
    tracks: u32,
    marked: bool,
) -> (PathBuf, std::time::SystemTime) {
    use chrono::{Duration as Span, Local};
    use dejavu_win::testutil::{FixtureCodec, write_detail_fixture_marked};
    let stamp = Local::now() - Span::hours(2);
    let clip = home
        .clips
        .join(format!("testgame_{}.mp4", stamp.format("%Y-%m-%d_%H%M%S")));
    // AV1 only where the fixture encoder writes AV1 that reads back at this size
    // (NVIDIA's AV1 MFT does not below 1920x1088; the recorder uses NVENC there).
    let codec = if dejavu_win::testutil::av1_reads_back_at(size.0, size.1) {
        FixtureCodec::Av1
    } else {
        FixtureCodec::H264
    };
    {
        let _com = dejavu_win::com::ComGuard::mta();
        write_detail_fixture_marked(&clip, size.0, size.1, fps, seconds, tracks, codec, marked)
            .expect("detail fixture");
    }
    let mtime = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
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
    (clip, mtime)
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

/// The texts `what` (`title`, or `card <key>`) showed, in order, from the trace hook.
fn shown(log: &str, what: &str) -> Vec<String> {
    let tag = format!("test: {what} job \"");
    log.lines()
        .filter_map(|l| l.split_once(tag.as_str()).map(|(_, t)| t))
        .map(|t| t.strip_suffix('"').unwrap_or(t).to_owned())
        .collect()
}

/// The percents among `texts` that end in `N%`.
fn percents(texts: &[String]) -> Vec<u32> {
    texts
        .iter()
        .filter_map(|t| t.strip_suffix('%')?.rsplit(' ').next()?.parse().ok())
        .collect()
}

/// Polls `f` every 50 ms; the time it took when it held within `limit`.
fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let start = Instant::now();
    loop {
        if f() {
            return Some(start.elapsed());
        }
        if start.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The children of `pid` that run `exe` (a file name, matched without case).
fn children_running(pid: u32, exe: &str) -> Vec<u32> {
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
            let n = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..n]);
            if e.th32ParentProcessID == pid && name.eq_ignore_ascii_case(exe) {
                out.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// The app's media worker (a child `DejaVu.exe --media-worker`), once one runs.
fn wait_worker(home: &TestHome, pid: u32, limit: Duration) -> u32 {
    let mut worker = None;
    wait_for(limit, || {
        worker = children_running(pid, "DejaVu.exe").first().copied();
        worker.is_some()
    })
    .unwrap_or_else(|| panic!("no --media-worker within {limit:?}:\n{}", home.log()));
    worker.unwrap()
}

/// User plus kernel CPU time of `pid` so far; `None` once it is gone.
fn pid_cpu(pid: u32) -> Option<Duration> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    let ok =
        unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) }.is_ok();
    unsafe {
        let _ = CloseHandle(h);
    }
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    ok.then(|| Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

/// Shrink leftovers in `dir`: parts (`*.part.mp4`) and the writer's `*.mdat.tmp`.
fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    let n = n.to_lowercase();
                    n.ends_with(dejavu_core::naming::PART_SUFFIX) || n.ends_with(".mdat.tmp")
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The original path a Recycle Bin `$I` file records (formats 1 and 2).
fn bin_original(info: &[u8]) -> Option<String> {
    let version = u64::from_le_bytes(info.get(..8)?.try_into().ok()?);
    let units: Vec<u16> = match version {
        1 => info.get(24..24 + 520)?,
        2 => {
            let n = u32::from_le_bytes(info.get(24..28)?.try_into().ok()?) as usize;
            info.get(28..28 + n * 2)?
        }
        _ => return None,
    }
    .as_chunks::<2>()
    .0
    .iter()
    .map(|&c| u16::from_le_bytes(c))
    .collect();
    Some(
        String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_owned(),
    )
}

/// This user's Recycle Bin entries for `original` on its volume: (`$I` info, `$R` data).
fn bin_entries(original: &Path) -> Vec<(PathBuf, PathBuf)> {
    let want = original.to_string_lossy().to_lowercase();
    let root: String = want.chars().take(3).collect();
    let mut out = Vec::new();
    let Ok(sids) = std::fs::read_dir(Path::new(&root).join("$Recycle.Bin")) else {
        return out;
    };
    for sid in sids.flatten() {
        // The folders of other accounts refuse the listing.
        let Ok(files) = std::fs::read_dir(sid.path()) else {
            continue;
        };
        for f in files.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix("$I") else {
                continue;
            };
            let hit = std::fs::read(f.path())
                .ok()
                .and_then(|b| bin_original(&b))
                .is_some_and(|p| p.to_lowercase() == want);
            if hit {
                out.push((f.path(), f.path().with_file_name(format!("$R{rest}"))));
            }
        }
    }
    out
}

/// Takes `original`'s one Recycle Bin entry back out: its data moves to `to` and the
/// entry's info file is removed, so the bin is as it was before the test.
fn restore_from_bin(original: &Path, to: &Path) {
    let entries = bin_entries(original);
    assert_eq!(
        entries.len(),
        1,
        "{} is in the Recycle Bin {} times",
        original.display(),
        entries.len()
    );
    let (info, data) = &entries[0];
    std::fs::rename(data, to).expect("move the bin entry's data out");
    std::fs::remove_file(info).expect("remove the bin entry's info file");
    assert!(
        bin_entries(original).is_empty(),
        "the bin entry is still there"
    );
}

/// Removes any Recycle Bin entry a test made for these originals when it ends, passed
/// or not, so a failed run leaves the bin as it was.
struct BinGuard(Vec<PathBuf>);

impl Drop for BinGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            for (info, data) in bin_entries(p) {
                let _ = std::fs::remove_file(data);
                let _ = std::fs::remove_file(info);
            }
        }
    }
}

/// `dejavu-probe.exe`, built next to the test's `DejaVu.exe`.
fn probe_exe() -> PathBuf {
    let p = Path::new(env!("CARGO_BIN_EXE_DejaVu")).with_file_name("dejavu-probe.exe");
    assert!(
        p.exists(),
        "{} is missing: build it first (cargo build -p dejavu-win --bin dejavu-probe, \
         with --profile test-release for a release run)",
        p.display()
    );
    p
}

/// `dejavu-probe spin3d-fullscreen`: a 3D app in a borderless window over the primary
/// monitor, shown without activation. Its `presents` count is read on a thread.
struct FullscreenSpin {
    child: Child,
    hwnd: HWND,
    presents: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl FullscreenSpin {
    fn start() -> FullscreenSpin {
        use std::io::{BufRead, BufReader};
        let mut child = Command::new(probe_exe())
            .arg("spin3d-fullscreen")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn dejavu-probe spin3d-fullscreen");
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let Some(hwnd) = line
            .trim()
            .strip_prefix("hwnd ")
            .and_then(|n| n.parse::<isize>().ok())
        else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("spin3d-fullscreen printed {line:?}");
        };
        let presents = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let count = presents.clone();
        // Ends at the child's exit (end of file).
        std::thread::spawn(move || {
            for line in out.lines() {
                let Ok(line) = line else { break };
                if let Some(n) = line.strip_prefix("presents ").and_then(|n| n.parse().ok()) {
                    count.store(n, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        FullscreenSpin {
            child,
            hwnd: HWND(hwnd as _),
            presents,
        }
    }

    fn presents(&self) -> u64 {
        self.presents.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Closes the window and waits for the child to exit.
    fn close(mut self) {
        use windows::Win32::UI::WindowsAndMessaging::WM_CLOSE;
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        let gone = wait_for(secs(5), || matches!(self.child.try_wait(), Ok(Some(_))));
        assert!(
            gone.is_some(),
            "spin3d-fullscreen did not exit after WM_CLOSE"
        );
    }
}

impl Drop for FullscreenSpin {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Gives `h` the foreground, through the current foreground thread's input (a
/// background test process may not take it otherwise); returns the old foreground.
fn take_foreground(h: HWND) -> HWND {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, SetForegroundWindow,
    };
    let prev = unsafe { GetForegroundWindow() };
    let me = unsafe { GetCurrentThreadId() };
    let fg_thread = unsafe { GetWindowThreadProcessId(prev, None) };
    unsafe {
        let attached =
            fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool();
        let _ = BringWindowToTop(h);
        let _ = SetForegroundWindow(h);
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
    }
    prev
}

fn give_back_foreground(prev: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    if !prev.is_invalid() && unsafe { IsWindow(Some(prev)) }.as_bool() {
        take_foreground(prev);
    }
}

fn foreground_is(h: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    (unsafe { GetForegroundWindow() }) == h
}

/// The shell's hidden window (class `DejaVu.Shell`), which runs tray menu picks.
fn shell_window(pid: u32) -> HWND {
    let w = windows_of(pid)
        .into_iter()
        .find(|w| w.class == "DejaVu.Shell")
        .expect("the DejaVu.Shell window");
    HWND(w.hwnd as _)
}

/// The app's test-only message: `wParam` is a tray menu id, run as a tray menu pick.
const WM_APP_TEST_MENU_PICK: u32 = 0x8000 + 32;
/// The tray menu's Exit id (`ui.rs` `ID_EXIT`).
const TRAY_EXIT: usize = 1;

/// ffmpeg on PATH: the "another player" for the shrunk-against-original checks.
fn ffmpeg_on_path() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Runs `tool` (ffmpeg or ffprobe) quietly in `dir`; its stdout, or a panic with stderr.
fn run_tool(tool: &str, dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new(tool)
        .args(["-hide_banner", "-v", "error"])
        .args(args)
        .current_dir(dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap_or_else(|e| panic!("{tool}: {e}"));
    assert!(
        out.status.success(),
        "{tool} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Per-frame VMAF of `dist` against `reference`, from ffmpeg's own libvmaf (both
/// timelines start at 0).
fn libvmaf_frames(dist: &Path, reference: &Path, dir: &Path) -> Vec<f64> {
    let (d, r) = (dist.to_string_lossy(), reference.to_string_lossy());
    run_tool(
        "ffmpeg",
        dir,
        &[
            "-nostdin",
            "-i",
            &d,
            "-i",
            &r,
            "-lavfi",
            "[0:v]setpts=PTS-STARTPTS[d];[1:v]setpts=PTS-STARTPTS[r];\
             [d][r]libvmaf=log_fmt=json:log_path=vmaf.json:n_threads=8",
            "-f",
            "null",
            "-",
        ],
    );
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("vmaf.json")).unwrap()).unwrap();
    json["frames"]
        .as_array()
        .expect("libvmaf frames")
        .iter()
        .map(|f| f["metrics"]["vmaf"].as_f64().unwrap())
        .collect()
}

/// `(codec_type, start_time)` of every stream, from ffprobe.
fn stream_starts(path: &Path, dir: &Path) -> Vec<(String, f64)> {
    let out = run_tool(
        "ffprobe",
        dir,
        &[
            "-show_entries",
            "stream=codec_type,start_time",
            "-of",
            "csv=p=0",
            &path.to_string_lossy(),
        ],
    );
    String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let (kind, start) = l.trim().split_once(',')?;
            Some((kind.to_owned(), start.parse().ok()?))
        })
        .collect()
}

/// Audio track `track` as 48 kHz mono PCM on the file's own timeline (a late start is
/// padded with silence, so a shift shows as a lag).
fn track_pcm(path: &Path, track: u32, dir: &Path) -> Vec<f32> {
    let map = format!("0:a:{track}");
    let out = run_tool(
        "ffmpeg",
        dir,
        &[
            "-nostdin",
            "-i",
            &path.to_string_lossy(),
            "-map",
            &map,
            "-af",
            "aresample=async=1:first_pts=0",
            "-ac",
            "1",
            "-ar",
            "48000",
            "-f",
            "s16le",
            "-",
        ],
    );
    out.as_chunks::<2>()
        .0
        .iter()
        .map(|&c| f32::from(i16::from_le_bytes(c)))
        .collect()
}

/// Normalised cross-correlation of `a` and `b` with `b` shifted by `lag` samples.
fn ncc(a: &[f32], b: &[f32], lag: i64) -> f64 {
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for (i, &x) in a.iter().enumerate() {
        let j = i as i64 + lag;
        if j < 0 || j as usize >= b.len() {
            continue;
        }
        let y = b[j as usize];
        ab += f64::from(x) * f64::from(y);
        aa += f64::from(x) * f64::from(x);
        bb += f64::from(y) * f64::from(y);
    }
    if aa == 0.0 || bb == 0.0 {
        0.0
    } else {
        ab / (aa * bb).sqrt()
    }
}

/// The lag (in samples, `b` against `a`) that lines the two tracks up, within ±`max`,
/// and its correlation, plus the best correlation of the envelopes at least one gate
/// block (100 ms) away from it: how unique the match is. Coarse on mean-removed 1 ms
/// envelopes, then sample by sample around the coarse lag.
fn audio_lag(a: &[f32], b: &[f32], max: i64) -> (i64, f64, f64) {
    const BLOCK: usize = 48;
    let env = |x: &[f32]| -> Vec<f32> {
        let e: Vec<f32> = x
            .chunks(BLOCK)
            .map(|c| c.iter().map(|v| v.abs()).sum::<f32>() / c.len() as f32)
            .collect();
        let mean = e.iter().sum::<f32>() / e.len().max(1) as f32;
        e.into_iter().map(|v| v - mean).collect()
    };
    let (ea, eb) = (env(a), env(b));
    let m = max / BLOCK as i64;
    let scores: Vec<(i64, f64)> = (-m..=m).map(|l| (l, ncc(&ea, &eb, l))).collect();
    let &(coarse, _) = scores.iter().max_by(|x, y| x.1.total_cmp(&y.1)).unwrap();
    let gate_blocks = (dejavu_win::testutil::AUDIO_MARK_SAMPLES / BLOCK as u64) as i64;
    let runner_up = scores
        .iter()
        .filter(|(l, _)| (l - coarse).abs() >= gate_blocks)
        .map(|s| s.1)
        .fold(f64::MIN, f64::max);
    let centre = coarse * BLOCK as i64;
    let (lag, corr) = (centre - 2 * BLOCK as i64..=centre + 2 * BLOCK as i64)
        .map(|l| (l, ncc(a, b, l)))
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .unwrap();
    (lag, corr, runner_up)
}

/// The frame shown at `t` seconds after a seek, as 8-bit luma.
fn frame_at(path: &Path, t: f64, dir: &Path) -> Vec<u8> {
    let at = format!("{t:.4}");
    run_tool(
        "ffmpeg",
        dir,
        &[
            "-nostdin",
            "-ss",
            &at,
            "-i",
            &path.to_string_lossy(),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-",
        ],
    )
}

fn luma_psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len(), "frame sizes differ");
    let mse = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
        .sum::<f64>()
        / a.len() as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

/// Stage 3 check, row 5: the shrunk clip against its original, decoded by ffmpeg (not the
/// app's decoders). Picture: libvmaf on every frame, every `VMAF_WINDOW` window at or
/// over the app's bar less the port's margin. Audio: as many tracks, each starting at
/// the same offset from the video, and each track's PCM lined up with the original's
/// within 1 ms by cross-correlation (the fixture gates its tones in 100 ms blocks, so
/// the match is unique). Seeking: at four points the frame shown matches the original's
/// frame there better than either neighbouring frame.
fn compare_shrunk(shrunk: &Path, original: &Path, fps: u32, dir: &Path) {
    use dejavu_core::size_policy::{VMAF_BAR, VMAF_PORT_MARGIN, VMAF_WINDOW};
    std::fs::create_dir_all(dir).unwrap();
    // Picture.
    let frames = libvmaf_frames(shrunk, original, dir);
    let windows: Vec<f64> = frames
        .chunks(VMAF_WINDOW as usize)
        .map(|w| w.iter().sum::<f64>() / w.len() as f64)
        .collect();
    let min = windows.iter().copied().fold(f64::MAX, f64::min);
    let mean = frames.iter().sum::<f64>() / frames.len() as f64;
    println!(
        "libvmaf: {} frames, mean {mean:.2}, {} windows, lowest window {min:.2}",
        frames.len(),
        windows.len()
    );
    assert!(
        min >= VMAF_BAR - VMAF_PORT_MARGIN,
        "a VMAF window of the shrunk clip is {min:.2}: {windows:.2?}"
    );

    // Tracks and their start offsets.
    let (s, o) = (stream_starts(shrunk, dir), stream_starts(original, dir));
    println!("streams (type, start s): shrunk {s:?}, original {o:?}");
    let count = |v: &[(String, f64)], k: &str| v.iter().filter(|x| x.0 == k).count();
    assert_eq!(count(&s, "video"), 1);
    assert_eq!(
        count(&s, "audio"),
        count(&o, "audio"),
        "audio track count changed"
    );
    let offsets = |v: &[(String, f64)]| -> Vec<f64> {
        let video = v.iter().find(|x| x.0 == "video").unwrap().1;
        v.iter()
            .filter(|x| x.0 == "audio")
            .map(|x| x.1 - video)
            .collect()
    };
    for (a, b) in offsets(&s).iter().zip(offsets(&o)) {
        assert!(
            (a - b).abs() <= 0.001,
            "an audio track moved against the video: {a:.4} s vs {b:.4} s"
        );
    }

    // Each track's sound, lined up.
    for track in 0..count(&o, "audio") as u32 {
        let (a, b) = (
            track_pcm(original, track, dir),
            track_pcm(shrunk, track, dir),
        );
        let (lag, corr, runner_up) = audio_lag(&a, &b, 48_000);
        println!(
            "audio track {track}: lag {lag} samples ({:.2} ms), correlation {corr:.4}, \
             best envelope match 100 ms or more away {runner_up:.3}, {} vs {} samples",
            lag as f64 / 48.0,
            a.len(),
            b.len()
        );
        assert!(lag.abs() <= 48, "audio track {track} is {lag} samples off");
        assert!(
            corr >= 0.99,
            "audio track {track} correlates only {corr:.4}"
        );
        assert!(
            runner_up < 0.5,
            "the envelope match of track {track} is not unique ({runner_up:.3})"
        );
    }

    // Seeking.
    let ft = 1.0 / f64::from(fps);
    let dur = frames.len() as f64 * ft;
    for at in [0.25, 0.45, 0.7, 0.9] {
        // Mid-frame, so both files land on the same frame by rule, not by rounding.
        let t = ((dur * at / ft).floor() + 0.5) * ft;
        let want = frame_at(original, t, dir);
        let got = frame_at(shrunk, t, dir);
        let same = luma_psnr(&want, &got);
        let before = luma_psnr(&want, &frame_at(shrunk, t - ft, dir));
        let after = luma_psnr(&want, &frame_at(shrunk, t + ft, dir));
        println!(
            "seek to {t:.3} s: {same:.1} dB against the original's frame, \
             {before:.1} / {after:.1} dB a frame either side"
        );
        assert!(same >= 30.0, "the frame at {t:.3} s reads {same:.1} dB");
        assert!(
            same > before + 3.0 && same > after + 3.0,
            "the seek to {t:.3} s did not land on the original's frame"
        );
    }
}

/// Stage 3 checks, rows 1 and 5. Shrink on, a High-preset clip two hours old, the PC idle
/// (`DEJAVU_TEST_IDLE=quiet`: the load readings are off on this shared PC, the start hold
/// and the fullscreen checks are real) and the window open on Home. The card waits for
/// idle, then shows "Re-encoding N%" climbing, and the title bar "Re-encoding 1 clip ·
/// N%"; the job does not start before the 60 s hold. Afterwards the clip is smaller,
/// keeps its name, folder and date (its library place), and its card; the original is
/// in the real Recycle Bin as `<stem>.original.mp4` with the original bytes, and is
/// taken back out. Then row 5 compares the shrunk clip with that original.
#[test]
#[ignore = "desktop"]
fn shrink_on_idle_end_to_end() {
    // The real desktop: on another one Windows reports the session as busy
    // (`SHQueryUserNotificationState` = QUNS_BUSY), and the idle gate never opens.
    use dejavu_core::idle::START_HOLD_S;
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let mut home = TestHome::new("shrink-idle");
    let fps = 30;
    let (clip, mtime) = shrink_fixture(&home, (1280, 720), fps, 10, 2, true);
    let name = file_name(&clip);
    let card = format!("card {}", name.to_lowercase());
    let original = std::fs::read(&clip).unwrap();
    let stem = clip.file_stem().unwrap().to_string_lossy().into_owned();
    let in_bin = home.clips.join(format!("{stem}.original.mp4"));
    let _bin = BinGuard(vec![in_bin.clone()]);
    let env = [
        ("DEJAVU_TEST_IDLE", "quiet"),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_OPEN", "home"),
        ("DEJAVU_TEST_TRACE_JOBS", "1"),
    ];
    let began = Instant::now();
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    let _ = wait_app_window(pid, secs(10));
    let worker = wait_worker(&home, pid, secs(u64::from(START_HOLD_S) + 60));
    let held = began.elapsed();
    println!("the worker started {held:?} after the launch");
    assert!(
        held >= secs(u64::from(START_HOLD_S) - 1),
        "the shrink started after {held:?}, inside the {START_HOLD_S} s idle hold"
    );
    let done = format!("shrink: {name} ");
    assert!(
        home.wait_log(&done, secs(300)),
        "no shrink of {name} within 5 min:\n{}",
        home.log()
    );
    // The card's last change (back to its meta line) follows the swap.
    let cleared = wait_for(secs(5), || {
        shown(&home.log(), &card)
            .last()
            .is_some_and(String::is_empty)
            && shown(&home.log(), "title")
                .last()
                .is_some_and(String::is_empty)
    });
    let log = home.log();
    let (cards, titles) = (shown(&log, &card), shown(&log, "title"));
    println!("card: {cards:?}\ntitle: {titles:?}");
    println!(
        "{}",
        log.lines()
            .filter(|l| l.contains("shrink"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(cleared.is_some(), "the progress did not clear:\n{log}");
    assert!(!alive(worker), "the worker outlived its job");
    assert!(
        cards.iter().any(|t| t == "Waiting for the PC to be idle"),
        "the card never said it waits for idle: {cards:?}"
    );
    for (what, texts, prefix) in [
        ("card", &cards, "Re-encoding "),
        ("title bar", &titles, "Re-encoding 1 clip · "),
    ] {
        let pcts = percents(
            &texts
                .iter()
                .filter(|t| t.starts_with(prefix))
                .cloned()
                .collect::<Vec<_>>(),
        );
        assert!(
            pcts.len() >= 3,
            "the {what} showed too little progress: {texts:?}"
        );
        assert!(
            pcts.windows(2).all(|w| w[0] <= w[1]),
            "the {what}'s percent went back: {pcts:?}"
        );
        assert!(
            *pcts.last().unwrap() >= 85,
            "the {what} stopped at {pcts:?}"
        );
    }
    quit_and_wait(&mut home);
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();

    // Smaller, same name and folder, same date.
    let after = std::fs::metadata(&clip).unwrap();
    println!(
        "{} -> {} bytes ({:.0} % smaller)",
        original.len(),
        after.len(),
        (1.0 - after.len() as f64 / original.len() as f64) * 100.0
    );
    assert!(after.len() < original.len() as u64, "not smaller");
    let delta = after
        .modified()
        .unwrap()
        .duration_since(mtime)
        .unwrap_or_else(|e| e.duration());
    assert!(delta < secs(2), "the mtime moved by {delta:?}");
    // The quit's emergency clip aside, the clip is the only file.
    let others: Vec<PathBuf> = home
        .clips()
        .into_iter()
        .filter(|p| p != &clip && !p.to_string_lossy().ends_with("_emergency.mp4"))
        .collect();
    assert!(others.is_empty(), "the save root holds more: {others:?}");
    assert!(
        leftovers(&home.clips).is_empty(),
        "{:?}",
        leftovers(&home.clips)
    );
    assert!(decodes(&clip) > 0);

    // The original is in the real Recycle Bin under its backup name; take it back out.
    let restored = home.root.join("restored-original.mp4");
    restore_from_bin(&in_bin, &restored);
    assert_eq!(
        std::fs::read(&restored).unwrap(),
        original,
        "the bin held other bytes than the original"
    );

    // Row 5: the shrunk clip against the original it replaced.
    if ffmpeg_on_path() {
        compare_shrunk(&clip, &restored, fps, &home.root.join("compare"));
    } else {
        println!("SKIP row 5: no ffmpeg on PATH, the shrunk clip was not compared");
    }
}

/// Stage 3 check, row 2. A shrink runs (quiet idle hook, window on Home); a fullscreen 3D
/// app (`dejavu-probe spin3d-fullscreen`) takes the foreground: within 5 s the title bar
/// reads "Re-encoding paused (game running)" and the worker uses no CPU; a hotkey save
/// still lands; the app's frame rate is printed. After the app closes, the shrink
/// resumes once the 30 s resume hold has passed, and not before. The start hold is
/// `FAST_START_HOLD_S` (`DEJAVU_TEST_IDLE_HOLD_S`); the resume hold is the real one.
#[test]
#[ignore = "desktop"]
fn shrink_pauses_for_a_fullscreen_game() {
    use dejavu_core::idle::RESUME_HOLD_S;
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let _ = probe_exe();
    let mut home = TestHome::new("shrink-game");
    let (clip, _) = shrink_fixture(&home, (1280, 720), 60, 30, 1, false);
    let original = std::fs::read(&clip).unwrap();
    // The start hold is `shrink_on_idle_end_to_end`'s to test: a short one here, and the
    // real resume hold.
    let holds = format!("{FAST_START_HOLD_S},{RESUME_HOLD_S}");
    let env = [
        ("DEJAVU_TEST_IDLE", "quiet"),
        ("DEJAVU_TEST_IDLE_HOLD_S", holds.as_str()),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_OPEN", "home"),
        ("DEJAVU_TEST_TRACE_JOBS", "1"),
    ];
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    let hotkey = hotkey_window(pid).expect("the hotkey window");
    let worker = wait_worker(&home, pid, secs(u64::from(FAST_START_HOLD_S) + 60));
    let running = |log: &str| {
        shown(log, "title")
            .last()
            .is_some_and(|t| t.starts_with("Re-encoding 1 clip · ") && !t.ends_with(" 0%"))
    };
    assert!(
        wait_for(secs(120), || running(&home.log())).is_some(),
        "the title bar never showed the shrink running:\n{}",
        home.log()
    );

    // The game starts and takes the foreground.
    let spin = FullscreenSpin::start();
    let prev = take_foreground(spin.hwnd);
    let focused = wait_for(secs(2), || foreground_is(spin.hwnd)).is_some();
    let paused_text = "Re-encoding paused (game running)";
    let paused = wait_for(secs(10), || {
        shown(&home.log(), "title").last().map(String::as_str) == Some(paused_text)
    });
    let presents_at_pause = (Instant::now(), spin.presents());
    // A suspended worker uses no CPU.
    let cpu0 = pid_cpu(worker);
    std::thread::sleep(secs(2));
    let cpu1 = pid_cpu(worker);
    // A hotkey save while the game runs.
    let saves = saved_lines(&home.log());
    unsafe { PostMessageW(Some(hotkey), WM_HOTKEY, WPARAM(1), LPARAM(0)) }.unwrap();
    let saved = wait_for(secs(20), || saved_lines(&home.log()) > saves);
    let fps_paused = (spin.presents() - presents_at_pause.1) as f64
        / presents_at_pause.0.elapsed().as_secs_f64();
    give_back_foreground(prev);
    spin.close();
    let closed = Instant::now();
    println!(
        "foreground taken: {focused}; paused after {paused:?}; worker CPU {cpu0:?} -> {cpu1:?}; \
         save took {saved:?}; spin3d drew {fps_paused:.0} frames/s while paused"
    );
    assert!(focused, "spin3d-fullscreen did not get the foreground");
    let paused = paused.unwrap_or_else(|| panic!("no pause within 10 s:\n{}", home.log()));
    assert!(paused <= secs(5), "the pause took {paused:?}");
    assert!(
        home.log().contains("shrink paused: game or fullscreen app"),
        "{}",
        home.log()
    );
    let (Some(c0), Some(c1)) = (cpu0, cpu1) else {
        panic!("the worker ended while paused:\n{}", home.log());
    };
    assert!(
        c1 - c0 <= Duration::from_millis(50),
        "the paused worker used {:?} of CPU in 2 s",
        c1 - c0
    );
    assert!(
        saved.is_some(),
        "no hotkey save within 20 s with the game running:\n{}",
        home.log()
    );

    // 30 s after the game closes, the shrink resumes.
    let resumed = wait_for(secs(u64::from(RESUME_HOLD_S) + 30), || {
        home.log().contains("shrink resumed")
    })
    .map(|_| closed.elapsed());
    println!("resumed {resumed:?} after the game closed");
    let resumed = resumed.unwrap_or_else(|| panic!("no resume:\n{}", home.log()));
    assert!(
        resumed >= secs(u64::from(RESUME_HOLD_S) - 1),
        "resumed {resumed:?} after the game, inside the {RESUME_HOLD_S} s hold"
    );
    assert!(
        resumed <= secs(u64::from(RESUME_HOLD_S) + 10),
        "resumed only {resumed:?} after the game"
    );
    assert!(
        wait_for(secs(10), || running(&home.log())).is_some(),
        "the title bar did not show the shrink running again:\n{}",
        home.log()
    );
    assert!(alive(worker), "the resumed job is not the paused worker");
    quit_and_wait(&mut home);
    assert!(!alive(worker), "the worker outlived the app");
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    assert_eq!(std::fs::read(&clip).unwrap(), original, "the clip changed");
    home.assert_run_value_unchanged();
}

/// Stage 3 check, row 3. The clip plays in the player while its shrink runs and ends; it
/// is not replaced while open (the finished part waits); once the player is left
/// (`DEJAVU_TEST_LEAVE_WHEN`), the waiting swap is retried at once and replaces it with
/// no error.
#[test]
#[ignore = "desktop"]
fn open_clip_is_swapped_after_the_player_closes() {
    if own_desktop("open_clip_is_swapped_after_the_player_closes") {
        return;
    }
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let mut home = TestHome::new("shrink-open");
    let (clip, _) = shrink_fixture(&home, (1280, 720), 30, 10, 1, false);
    let name = file_name(&clip);
    let original = std::fs::read(&clip).unwrap();
    let part = dejavu_core::naming::shrink_part_path(&clip);
    let bin = home.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let flag = home.root.join("leave.flag");
    let (open, bin_text, flag_text) = (
        clip.to_string_lossy().into_owned(),
        bin.to_string_lossy().into_owned(),
        flag.to_string_lossy().into_owned(),
    );
    let env = [
        ("DEJAVU_TEST_IDLE", "always"),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_RECYCLE_DIR", bin_text.as_str()),
        ("DEJAVU_TEST_OPEN", open.as_str()),
        ("DEJAVU_TEST_LEAVE_WHEN", flag_text.as_str()),
    ];
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    let worker = wait_worker(&home, pid, secs(60));
    let ended = wait_for(secs(300), || !alive(worker));
    assert!(ended.is_some(), "the shrink did not end within 5 min");
    // Past the end of the encode, the clip is still the original and its part waits.
    std::thread::sleep(secs(5));
    let log = home.log();
    assert!(!log.contains("shrink: kept"), "{log}");
    assert!(
        !log.contains(&format!("shrink: {name} ")),
        "replaced while open:\n{log}"
    );
    assert!(part.exists(), "the finished part is not waiting:\n{log}");
    assert_eq!(
        std::fs::read(&clip).unwrap(),
        original,
        "the open clip changed"
    );

    std::fs::write(&flag, b"").unwrap();
    assert!(
        home.wait_log("test: leaving the player", secs(5)),
        "{}",
        home.log()
    );
    let left = Instant::now();
    // Leaving the player retries the waiting swap at once (`Msg::OpenClip`).
    let swapped = home.wait_log(&format!("shrink: {name} "), secs(90));
    let took = left.elapsed();
    println!("swapped {took:?} after the player was left");
    let log = home.log();
    assert!(swapped, "no swap within 90 s of closing:\n{log}");
    assert!(
        took <= secs(5),
        "the swap waited {took:?} after the player closed"
    );
    assert!(!log.contains("shrink: kept"), "{log}");
    quit_and_wait(&mut home);
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();
    assert!(
        std::fs::metadata(&clip).unwrap().len() < original.len() as u64,
        "not smaller"
    );
    assert!(!part.exists(), "the part is left over");
    let in_bin: Vec<_> = std::fs::read_dir(&bin).unwrap().flatten().collect();
    assert_eq!(in_bin.len(), 1, "{in_bin:?}");
    assert_eq!(std::fs::read(in_bin[0].path()).unwrap(), original);
}

/// Stage 3 check, row 4. The clip is deleted (the player's Delete, the same library delete
/// the card's menu runs) while its shrink runs: the delete lands at once, the worker
/// ends, the title bar's progress clears, and after the next start no `*.part.mp4` or
/// `*.mdat.tmp` is left in the save root. The deleted fixture is taken back out of the
/// real Recycle Bin.
#[test]
#[ignore = "desktop"]
fn delete_mid_shrink_leaves_nothing() {
    if own_desktop("delete_mid_shrink_leaves_nothing") {
        return;
    }
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let mut home = TestHome::new("shrink-delete");
    let (clip, _) = shrink_fixture(&home, (1280, 720), 60, 30, 1, false);
    let _bin = BinGuard(vec![clip.clone()]);
    let name = file_name(&clip);
    let flag = home.root.join("delete.flag");
    let (open, flag_text) = (
        clip.to_string_lossy().into_owned(),
        flag.to_string_lossy().into_owned(),
    );
    let env = [
        ("DEJAVU_TEST_IDLE", "always"),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_OPEN", open.as_str()),
        ("DEJAVU_TEST_DELETE_WHEN", flag_text.as_str()),
        ("DEJAVU_TEST_TRACE_JOBS", "1"),
    ];
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    let worker = wait_worker(&home, pid, secs(60));
    let shows = wait_for(secs(120), || {
        percents(&shown(&home.log(), "title"))
            .last()
            .is_some_and(|&p| p >= 1)
    });
    assert!(
        shows.is_some(),
        "the title bar showed no progress:\n{}",
        home.log()
    );
    let leftover_before = leftovers(&home.clips);
    std::fs::write(&flag, b"").unwrap();
    let asked = Instant::now();
    let deleted = home.wait_log(&format!("deleted to the Recycle Bin: {name}"), secs(10));
    let took = asked.elapsed();
    let worker_gone = wait_for(secs(3), || !alive(worker));
    let cleared = wait_for(secs(3), || {
        shown(&home.log(), "title")
            .last()
            .is_some_and(String::is_empty)
    });
    let leftover_now = leftovers(&home.clips);
    println!(
        "leftovers while running {leftover_before:?}; delete took {took:?}; worker gone \
         {worker_gone:?}; progress cleared {cleared:?}; leftovers after {leftover_now:?}"
    );
    let log = home.log();
    assert!(deleted, "the delete did not go through:\n{log}");
    assert!(took <= secs(3), "the delete took {took:?}");
    assert!(!clip.exists(), "the clip is still in the save root");
    assert!(worker_gone.is_some(), "the worker outlived the delete");
    assert!(cleared.is_some(), "the title bar's progress stayed:\n{log}");
    assert!(
        !log.contains("recycle failed") && !log.contains("delete failed"),
        "{log}"
    );
    quit_and_wait(&mut home);
    home.children.clear();

    // The next start leaves no shrink files behind.
    let Some(_) = start(
        &mut home,
        &[
            ("DEJAVU_TEST_IDLE", "always"),
            ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ],
    ) else {
        return;
    };
    std::thread::sleep(secs(5));
    let after_start = leftovers(&home.clips);
    quit_and_wait(&mut home);
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();
    restore_from_bin(&clip, &home.root.join("deleted-clip.mp4"));
    assert!(
        after_start.is_empty(),
        "left after the next start: {after_start:?}"
    );
}

/// Stage 3 check, row 6, through the tray: Exit picked from the tray menu (the test hook
/// runs the pick without opening the menu) while a shrink runs. The app is gone within
/// 2 s with its emergency save, no worker is left, the clip is untouched and not
/// counted as an attempt, and the next start shrinks it.
#[test]
#[ignore = "desktop"]
fn tray_exit_with_a_shrink_running() {
    if own_desktop("tray_exit_with_a_shrink_running") {
        return;
    }
    if real_dejavu_running() {
        println!("SKIP: a DejaVu is running (it owns the single-instance mutex)");
        return;
    }
    let mut home = TestHome::new("shrink-tray-exit");
    let (clip, _) = shrink_fixture(&home, (1280, 720), 60, 20, 1, false);
    let name = file_name(&clip);
    let original = std::fs::read(&clip).unwrap();
    let bin = home.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let bin_text = bin.to_string_lossy().into_owned();
    let env = [
        ("DEJAVU_TEST_IDLE", "always"),
        ("DEJAVU_TEST_NO_AUTOSTART", "1"),
        ("DEJAVU_TEST_RECYCLE_DIR", bin_text.as_str()),
    ];
    let Some(pid) = start(&mut home, &env) else {
        return;
    };
    let worker = wait_worker(&home, pid, secs(60));
    std::thread::sleep(secs(2));
    assert!(alive(worker), "the shrink ended before the exit");
    let shell = shell_window(pid);
    let asked = Instant::now();
    unsafe {
        PostMessageW(
            Some(shell),
            WM_APP_TEST_MENU_PICK,
            WPARAM(TRAY_EXIT),
            LPARAM(0),
        )
    }
    .unwrap();
    let exited = home.wait_exit(secs(10));
    let took = asked.elapsed();
    let gone = wait_for(secs(2), || !alive(worker));
    println!("tray Exit took {took:?} with a shrink running; worker gone {gone:?}");
    let log = home.log();
    assert!(
        exited.is_some(),
        "still running 10 s after tray Exit:\n{log}"
    );
    assert!(log.contains("test: tray menu pick Exit"), "{log}");
    assert!(took <= secs(2), "tray Exit took {took:?}");
    assert!(gone.is_some(), "the media worker outlived the app");
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    assert!(log.contains("emergency save: saved"), "{log}");
    assert!(
        !log.contains(&format!("shrink: kept {name}")),
        "the exit counted as an attempt:\n{log}"
    );
    assert_eq!(std::fs::read(&clip).unwrap(), original, "the clip changed");
    home.children.clear();

    // The next start redoes the job.
    let Some(_) = start(&mut home, &env) else {
        return;
    };
    assert!(
        home.wait_log(&format!("shrink: {name} "), secs(300)),
        "no shrink of {name} after the restart:\n{}",
        home.log()
    );
    quit_and_wait(&mut home);
    assert!(!real_dejavu_running(), "a DejaVu is still running");
    home.assert_run_value_unchanged();
    assert!(std::fs::metadata(&clip).unwrap().len() < original.len() as u64);
    let in_bin: Vec<_> = std::fs::read_dir(&bin).unwrap().flatten().collect();
    assert_eq!(in_bin.len(), 1, "{in_bin:?}");
    assert_eq!(std::fs::read(in_bin[0].path()).unwrap(), original);
}

// ---------------------------------------------------------------------------------
// Stage 4 (plan Task 27, owner answer C4): the window never shows up in a clip.

mod affinity {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::{COLORREF, LRESULT, RECT};
    use windows::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
        GetWindowDisplayAffinity, GetWindowRect, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW,
        RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowPos, ShowWindow, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

    unsafe extern "system" fn probe_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    /// The probe region on the primary display (physical pixels): x, y, width, height.
    pub const PROBE: (i32, i32, i32, i32) = (200, 200, 640, 400);
    const MAGENTA: [u8; 3] = [255, 0, 255];

    /// A window thread that makes its own windows with per-monitor DPI coordinates, so
    /// every rect here is in physical pixels like DejaVu's.
    fn window_thread(
        stop: Arc<AtomicBool>,
        make: impl FnOnce() -> HWND + Send + 'static,
        each: impl Fn(HWND, u32) + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hwnd = make();
            let mut i = 0;
            while !stop.load(Ordering::SeqCst) {
                i += 1;
                each(hwnd, i);
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = DestroyWindow(hwnd);
        })
    }

    /// The solid magenta probe window and a small moving one along the top edge (a
    /// capture only delivers frames while the screen changes), both closed on drop.
    pub struct Probes(Arc<AtomicBool>, Vec<std::thread::JoinHandle<()>>);

    impl Probes {
        pub fn show() -> Probes {
            let stop = Arc::new(AtomicBool::new(false));
            let (x, y, w, h) = PROBE;
            let probe = window_thread(
                stop.clone(),
                move || unsafe {
                    let class = w!("DejaVu.TestProbe");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(probe_proc),
                        lpszClassName: class,
                        hbrBackground: CreateSolidBrush(COLORREF(0x00FF_00FF)),
                        ..Default::default()
                    };
                    RegisterClassW(&wc);
                    let hwnd = CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        class,
                        w!("dejavu test probe"),
                        WS_POPUP,
                        x,
                        y,
                        w,
                        h,
                        None,
                        None,
                        None,
                        None,
                    )
                    .expect("the probe window");
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    hwnd
                },
                |_, _| {},
            );
            let activity = window_thread(
                stop.clone(),
                || unsafe {
                    CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        w!("STATIC"),
                        w!("dejavu test activity"),
                        WS_POPUP | WS_VISIBLE,
                        0,
                        0,
                        64,
                        64,
                        None,
                        None,
                        None,
                        None,
                    )
                    .expect("the activity window")
                },
                |hwnd, i| unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        ((i * 4) % 400) as i32,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                    );
                },
            );
            std::thread::sleep(Duration::from_millis(300));
            Probes(stop, vec![probe, activity])
        }
    }

    impl Drop for Probes {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            for t in self.1.drain(..) {
                let _ = t.join();
            }
        }
    }

    /// The frame's colour at screen pixel `(x, y)` as RGB (BT.709, limited range: the
    /// recorder's tags), the frame scaled to the screen.
    fn rgb_at(f: &dejavu_win::frames::Frame, screen: (i32, i32), x: i32, y: i32) -> [u8; 3] {
        let fx = (x as i64 * f.width as i64 / screen.0 as i64) as usize;
        let fy = (y as i64 * f.height as i64 / screen.1 as i64) as usize;
        let cw = (f.width as usize).div_ceil(2);
        let luma = f.y[fy * f.width as usize + fx] as f32;
        let ci = (fy / 2) * cw + fx / 2;
        let (u, v) = (f.u[ci] as f32 - 128.0, f.v[ci] as f32 - 128.0);
        let y = 1.164 * (luma - 16.0);
        let c = |v: f32| v.round().clamp(0.0, 255.0) as u8;
        [
            c(y + 1.793 * v),
            c(y - 0.213 * u - 0.533 * v),
            c(y + 2.112 * u),
        ]
    }

    /// The interior grid of the probe region, in screen pixels.
    fn grid() -> Vec<(i32, i32)> {
        let (x, y, w, h) = PROBE;
        let mut out = Vec::new();
        for gy in 1..6 {
            for gx in 1..8 {
                out.push((x + w * gx / 8, y + h * gy / 6));
            }
        }
        out
    }

    pub struct Passed {
        pub affinity: u32,
        /// Samples within 6 per channel of magenta.
        pub near: usize,
        /// Samples more than 40 from magenta in some channel.
        pub far: usize,
        pub total: usize,
        pub sample: [u8; 3],
    }

    fn measure(clip: &Path, screen: (i32, i32)) -> (usize, usize, usize, [u8; 3]) {
        let _com = dejavu_win::com::ComGuard::mta();
        let spec = dejavu_win::frames::FrameSpec {
            scale_to: None,
            max_fps: None,
        };
        let mut src = dejavu_win::frames::FrameSource::open(clip, spec).expect("decode the clip");
        let mut frames = Vec::new();
        while let Ok(Some(f)) = src.next() {
            frames.push(f);
        }
        assert!(frames.len() >= 5, "only {} decoded frames", frames.len());
        let (mut near, mut far, mut total) = (0, 0, 0);
        let mut sample = [0; 3];
        // The last frames: the window has been over the probe for seconds by then.
        for f in frames.iter().rev().take(5) {
            for (x, y) in grid() {
                let p = rgb_at(f, screen, x, y);
                sample = p;
                total += 1;
                let worst = (0..3)
                    .map(|i| (p[i] as i32 - MAGENTA[i] as i32).abs())
                    .max()
                    .unwrap();
                if worst <= 6 {
                    near += 1;
                }
                if worst > 40 {
                    far += 1;
                }
            }
        }
        (near, far, total, sample)
    }

    /// One pass: DejaVu (the `backend` setting, `affinity_env` for the test hook) opens
    /// over the probe, plays a muted clip, and a saved clip is read back.
    pub fn pass(name: &str, backend: &str, affinity_env: Option<&str>) -> Option<Passed> {
        let mut home =
            TestHome::with_config(name, serde_json::json!({ "captureBackend": backend }));
        let clip = player_fixture(&home);
        let open = clip.to_string_lossy().to_string();
        let mut env = vec![("DEJAVU_TEST_OPEN", open.as_str())];
        if let Some(a) = affinity_env {
            env.push(("DEJAVU_TEST_AFFINITY", a));
        }
        let probes = Probes::show();
        let pid = start(&mut home, &env)?;
        let app = wait_app_window(pid, secs(8))
            .unwrap_or_else(|| panic!("no window:\n{}", home.log()))
            .hwnd;
        let h = HWND(app as *mut _);
        let (x, y, w, hgt) = PROBE;
        let screen;
        let affinity;
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            screen = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            // Over the probe with a margin, above everything (topmost, never activated).
            SetWindowPos(
                h,
                Some(HWND_TOPMOST),
                x - 40,
                y - 40,
                w + 80,
                hgt + 80,
                SWP_NOACTIVATE,
            )
            .unwrap();
            let mut r = RECT::default();
            GetWindowRect(h, &mut r).unwrap();
            assert!(
                r.left <= x && r.top <= y && r.right >= x + w && r.bottom >= y + hgt,
                "the DejaVu window {r:?} does not cover the probe {PROBE:?}"
            );
            let mut a = 0u32;
            GetWindowDisplayAffinity(h, &mut a).unwrap();
            affinity = a;
        }
        // Playing for a while, then a save of the last seconds.
        std::thread::sleep(secs(4));
        let hotkey = hotkey_window(pid).expect("the hotkey window");
        unsafe { PostMessageW(Some(hotkey), WM_HOTKEY, WPARAM(1), LPARAM(0)) }.unwrap();
        assert!(
            home.wait_log("saved ", secs(20)),
            "no clip within 20 s:\n{}",
            home.log()
        );
        let saved: Vec<_> = home
            .clips()
            .into_iter()
            .filter(|p| !p.to_string_lossy().contains("testgame"))
            .collect();
        assert_eq!(saved.len(), 1, "{saved:?}");
        let (near, far, total, sample) = measure(&saved[0], screen);
        drop(probes);
        quit_and_wait(&mut home);
        home.assert_run_value_unchanged();
        Some(Passed {
            affinity,
            near,
            far,
            total,
            sample,
        })
    }
}

/// With the test hook `DEJAVU_TEST_AFFINITY=none` the window is capturable: the probe
/// region of the clip is not magenta (the control, so the real pass cannot pass vacuously).
/// Then with the real affinity the region is the probe's magenta.
fn window_is_not_in_clips_with(backend: &str, home: &str) {
    const WDA_NONE: u32 = 0;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;
    let Some(control) = affinity::pass(&format!("{home}-control"), backend, Some("none")) else {
        return;
    };
    assert_eq!(control.affinity, WDA_NONE, "the hook did not apply");
    assert!(
        control.far * 2 > control.total,
        "control ({backend}): the window should be in the clip; magenta in {} and far from it in {} of {} samples, last {:?}",
        control.near,
        control.far,
        control.total,
        control.sample
    );
    let Some(real) = affinity::pass(home, backend, None) else {
        return;
    };
    assert_eq!(real.affinity, WDA_EXCLUDEFROMCAPTURE);
    assert_eq!(
        real.near, real.total,
        "real ({backend}): the window is in the clip; magenta in {} of {} samples, last {:?}",
        real.near, real.total, real.sample
    );
    assert!(!real_dejavu_running(), "a DejaVu is still running");
}

#[test]
#[ignore = "desktop"]
fn window_is_not_in_clips() {
    window_is_not_in_clips_with("wgc", "affinity-wgc");
    window_is_not_in_clips_with("duplication", "affinity-dup");
}

/// The screenshot hotkey of the home that tests it: a slot no home's save hotkey uses.
const SHOT_HOTKEY: &str = "Alt+Shift+F24";

#[test]
fn the_screenshot_test_hotkey_is_nobody_s_save_hotkey() {
    assert!(HOMES.len() < 48, "slot 47 is free");
    assert!(HOMES.iter().all(|h| test_hotkey(h) != SHOT_HOTKEY));
    assert!(dejavu_core::hotkey::HotkeyBinding::parse(SHOT_HOTKEY).is_some());
}

/// The exe registers the screenshot hotkey from config.json, and a press saves a PNG of
/// the recorded frame into the clips folder, named like a clip.
#[test]
#[ignore = "desktop"]
fn screenshot_hotkey_registers_and_saves_a_png() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey,
    };
    if own_desktop("screenshot_hotkey_registers_and_saves_a_png") {
        return;
    }
    let mut home = TestHome::with_config(
        "screenshot",
        serde_json::json!({ "screenshotHotkey": SHOT_HOTKEY }),
    );
    let Some(pid) = start(&mut home, &[]) else {
        return;
    };
    // The exe holds the combination: registering it here is refused.
    let b = dejavu_core::hotkey::HotkeyBinding::parse(SHOT_HOTKEY).unwrap();
    let mine = unsafe { RegisterHotKey(None, 0x7ff0, HOT_KEY_MODIFIERS(b.modifiers()), b.key) };
    if mine.is_ok() {
        unsafe {
            let _ = UnregisterHotKey(None, 0x7ff0);
        }
    }
    assert!(
        mine.is_err(),
        "the exe does not hold {SHOT_HOTKEY}:\n{}",
        home.log()
    );
    assert!(
        !home.log().contains("could not be registered"),
        "{}",
        home.log()
    );

    std::thread::sleep(secs(2));
    let hotkey = hotkey_window(pid).expect("the hotkey window");
    let pressed = Instant::now();
    // WM_HOTKEY with the screenshot hotkey's id, as Windows delivers it.
    unsafe { PostMessageW(Some(hotkey), WM_HOTKEY, WPARAM(2), LPARAM(0)) }.unwrap();
    assert!(
        home.wait_log("screenshot requested", secs(1)),
        "no \"screenshot requested\" within 1 s:\n{}",
        home.log()
    );
    assert!(
        home.wait_log("saved screenshot ", secs(10)),
        "no screenshot within 10 s:\n{}",
        home.log()
    );
    let took = pressed.elapsed();
    let pngs: Vec<PathBuf> = std::fs::read_dir(&home.clips)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .collect();
    assert_eq!(pngs.len(), 1, "{pngs:?}\n{}", home.log());
    let name = pngs[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.contains(&format!("_{}-", chrono::Local::now().format("%Y"))),
        "named like a clip: {name}"
    );
    let _com = dejavu_win::com::ComGuard::mta();
    let img = dejavu_win::imaging::decode_file(&pngs[0]).expect("a PNG");
    assert!(img.width >= 2 && img.height >= 2);
    assert!(home.clips().is_empty(), "a screenshot is no clip");
    println!("screenshot {name} {}x{} in {took:?}", img.width, img.height);
    home.assert_run_value_unchanged();
}
