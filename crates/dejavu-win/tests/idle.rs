//! Idle sensors on the real desktop. Gated: they need a desktop, and two of them take
//! the foreground for at most 2 s each.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use dejavu_core::idle::GAME_GPU;
use dejavu_win::idle_sense::{IdleSensors, fullscreen_now};
use dejavu_win::native;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, GetMonitorInfoW, GetStockObject, HBRUSH, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetWindowThreadProcessId, IsWindow, MSG, PM_REMOVE, PeekMessageW,
    PostMessageW, RegisterClassW, SW_SHOWNOACTIVATE, SetForegroundWindow, ShowWindow,
    TranslateMessage, WM_CLOSE, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

fn pump() {
    let mut msg = MSG::default();
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Takes the foreground for `h` (the one focus steal these tests allow) and returns the
/// window that had it, to give it back.
fn take_foreground(h: HWND) -> HWND {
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

fn give_back(prev: HWND) {
    if !prev.is_invalid() && unsafe { IsWindow(Some(prev)) }.as_bool() {
        take_foreground(prev);
    }
}

fn poll(limit: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let start = Instant::now();
    loop {
        pump();
        if f() {
            return Some(start.elapsed());
        }
        if start.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

unsafe extern "system" fn proc_(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
        pump();
    }
}

#[test]
#[ignore = "desktop"]
fn pauses_for_fullscreen() {
    let mon = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    assert!(unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool());
    let r = mi.rcMonitor;
    let instance = unsafe { GetModuleHandleW(None) }.unwrap();
    let class = WNDCLASSW {
        lpfnWndProc: Some(proc_),
        hInstance: instance.into(),
        lpszClassName: w!("DejaVuTest.Fullscreen"),
        hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
        ..Default::default()
    };
    unsafe { RegisterClassW(&class) };
    let h = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("DejaVuTest.Fullscreen"),
            w!("fullscreen"),
            WS_POPUP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .unwrap();
    let window = Window(h);
    unsafe {
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
    }
    let prev = take_foreground(h);
    let on = poll(Duration::from_secs(1), fullscreen_now);
    let had_foreground = unsafe { GetForegroundWindow() } == h;
    drop(window);
    give_back(prev);
    assert!(had_foreground, "the test window never got the foreground");
    let on = on.expect("fullscreen_now() stayed false for a window covering the monitor");
    println!("      fullscreen seen after {} ms", on.as_millis());
    let off = poll(Duration::from_secs(1), || !fullscreen_now());
    assert!(
        off.is_some(),
        "fullscreen_now() stayed true after the window closed"
    );
}

/// The `dejavu-probe spin3d` child: a windowed 3D app whose frames each carry a fixed
/// GPU cost.
struct Spin {
    child: Child,
    hwnd: HWND,
    /// The child's own frame count (`presents <n>`, about once a second), read on a
    /// thread. Printed with the PDH reading, so a low one tells a starved `spin3d` (few
    /// frames) from a misread one (frames at the usual rate).
    presents: Arc<AtomicU64>,
}

impl Spin {
    fn start() -> Spin {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dejavu-probe"))
            .arg("spin3d")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let hwnd = line
            .trim()
            .strip_prefix("hwnd ")
            .and_then(|n| n.parse::<isize>().ok());
        let Some(hwnd) = hwnd else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("spin3d printed {line:?}");
        };
        let presents = Arc::new(AtomicU64::new(0));
        let count = presents.clone();
        // Ends at the child's exit (end of file).
        std::thread::spawn(move || {
            for line in out.lines() {
                let Ok(line) = line else { break };
                if let Some(n) = line.strip_prefix("presents ").and_then(|n| n.parse().ok()) {
                    count.store(n, Ordering::Relaxed);
                }
            }
        });
        Spin {
            child,
            hwnd: HWND(hwnd as _),
            presents,
        }
    }

    /// Closes the window and asserts the child exits.
    fn close(mut self) {
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        let exited = poll(Duration::from_secs(5), || {
            matches!(self.child.try_wait(), Ok(Some(_)))
        });
        assert!(exited.is_some(), "spin3d did not exit after WM_CLOSE");
    }
}

impl Drop for Spin {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
#[ignore = "desktop"]
fn windowed_game_detected() {
    let spin = Spin::start();
    let pid = spin.child.id();
    let name = native::app_name(pid);
    let known = Arc::new(RwLock::new(HashSet::from([name.clone()])));
    let mut sensors = IdleSensors::new(Arc::new(Mutex::new(vec![std::process::id()])), known);

    // 1. A known game in the foreground (no more than 2 s of focus).
    let prev = take_foreground(spin.hwnd);
    let seen = poll(Duration::from_secs(1), || sensors.sample().game_foreground);
    give_back(prev);
    let seen =
        seen.unwrap_or_else(|| panic!("game_foreground stayed false for {name} in the foreground"));
    println!(
        "      {name} seen as a game in the foreground after {} ms",
        seen.as_millis()
    );

    // 2. Without focus: its own 3D use, from the same PDH data. Each spin3d frame is
    // GPU-bound work, so the reading does not follow CPU load from other work.
    // Readings are whole seconds, as the idle gate takes them; the first one would
    // otherwise cover only the few milliseconds since step 1.
    let mut best = None::<f32>;
    let start = Instant::now();
    let presents_before = spin.presents.load(Ordering::Relaxed);
    while start.elapsed() < Duration::from_secs(7) {
        std::thread::sleep(Duration::from_secs(1));
        pump();
        sensors.sample();
        match sensors.pid_gpu_avg(pid) {
            None => break,
            Some(v) => {
                best = Some(best.map_or(v, |b| b.max(v)));
                if v >= GAME_GPU {
                    break;
                }
            }
        }
    }
    let presents = spin.presents.load(Ordering::Relaxed) - presents_before;
    let secs = start.elapsed().as_secs_f32();
    match best {
        None => println!("      SKIP: PDH GPU load unavailable, pid_gpu_avg not exercised"),
        Some(v) => {
            println!(
                "      spin3d 3D use averaged {v:.1} % ({presents} frames presented in {secs:.1} s)"
            );
            assert!(
                v >= GAME_GPU,
                "spin3d's 3D use stayed at {v:.1} % ({presents} frames presented in {secs:.1} s)"
            );
        }
    }

    // 3. Close it; the child is gone.
    spin.close();
}

#[test]
#[ignore = "desktop"]
fn cpu_excludes_our_pids() {
    let none = || Arc::new(RwLock::new(HashSet::new()));
    let mut excluded = IdleSensors::new(Arc::new(Mutex::new(vec![std::process::id()])), none());
    let mut included = IdleSensors::new(Arc::new(Mutex::new(Vec::new())), none());
    excluded.sample();
    included.sample();
    std::thread::sleep(Duration::from_secs(1));
    let baseline = included.sample().cpu_other.unwrap();
    excluded.sample();

    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut x = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(200));
    excluded.sample();
    included.sample();
    let (mut ex, mut inc) = (0.0f32, 0.0f32);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(1));
        ex += excluded.sample().cpu_other.unwrap();
        inc += included.sample().cpu_other.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let (ex, inc) = (ex / 3.0, inc / 3.0);
    println!(
        "      baseline {baseline:.1} %, busy excluded {ex:.1} %, busy not excluded {inc:.1} %"
    );
    if baseline < 10.0 {
        assert!(ex < 15.0, "excluded load read {ex:.1} %");
        assert!(
            inc - ex > 15.0,
            "excluding our pid removed only {:.1} points",
            inc - ex
        );
    } else {
        println!(
            "      other load on the PC ({baseline:.1} %): excluded value printed, not asserted"
        );
    }
    assert!(inc > 20.0, "4 busy threads not excluded read {inc:.1} %");
}

#[test]
#[ignore = "desktop"]
fn sample_is_cheap() {
    let mut sensors = IdleSensors::new(
        Arc::new(Mutex::new(vec![std::process::id()])),
        Arc::new(RwLock::new(HashSet::new())),
    );
    sensors.sample();
    let start = Instant::now();
    for _ in 0..100 {
        std::hint::black_box(sensors.sample());
    }
    let avg = start.elapsed() / 100;
    println!("      sample() averages {} us", avg.as_micros());
    assert!(avg < Duration::from_millis(5), "sample() averages {avg:?}");
}
