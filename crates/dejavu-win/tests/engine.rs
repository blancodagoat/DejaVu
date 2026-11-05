//! WGC capture engine (port of the Tests.cs `engine` mode, minus duplication). Run with
//! `cargo test -p dejavu-win --test engine -- --ignored --test-threads=1`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, Target};
use dejavu_win::native::primary_monitor;
use dejavu_win::remux;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WINDOW_EX_STYLE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-engine-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

type Errors = Arc<Mutex<Vec<String>>>;

fn engine(fps: u32, quality: u32) -> Option<(CaptureEngine, Errors)> {
    let errors: Errors = Arc::default();
    let sink = errors.clone();
    let on_error = Arc::new(move |e: String| sink.lock().unwrap().push(e));
    match CaptureEngine::new(
        Target::Monitor(primary_monitor()),
        fps,
        quality,
        false,
        on_error,
    ) {
        Ok(e) => Some((e, errors)),
        Err(e) => {
            println!("SKIP: no capture engine ({e})");
            None
        }
    }
}

/// WGC delivers frames only when the screen changes. A small topmost window that
/// keeps moving gives a static test desktop something to compose, ~100 changes/s.
struct Activity(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl Activity {
    fn start() -> Activity {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let t = thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("dejavu engine activity"),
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
            .unwrap();
            let mut i = 0;
            while !flag.load(Ordering::SeqCst) {
                i = (i + 4) % 400;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    i,
                    i,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                thread::sleep(Duration::from_millis(10));
            }
            let _ = DestroyWindow(hwnd);
        });
        Activity(stop, Some(t))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

fn len(p: &PathBuf) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

#[test]
#[ignore = "desktop"]
fn desktop_delivers_frames() {
    let _com = ComGuard::mta();
    let Some((engine, errors)) = engine(30, 60) else {
        return;
    };
    engine.start(&dir("frames").join("a.mp4")).unwrap();
    thread::sleep(Duration::from_millis(2500));
    let frames = engine.frames_in_segment();
    engine.stop();
    assert!(frames > 0, "no frames; errors {:?}", errors.lock().unwrap());
}

#[test]
#[ignore = "desktop"]
fn rotate_finalizes_with_frames() {
    let _com = ComGuard::mta();
    let Some((engine, errors)) = engine(60, 70) else {
        return;
    };
    println!("engine codec: {:?}", engine.codec());
    let _activity = Activity::start();
    let d = dir("rotate");
    let (p1, p2, merged) = (d.join("eng1.mp4"), d.join("eng2.mp4"), d.join("merged.mp4"));

    engine.start(&p1).unwrap();
    thread::sleep(Duration::from_secs(3));
    let live = engine.frames_in_segment();
    let (tx, rx) = mpsc::channel();
    engine
        .rotate(
            &p2,
            Box::new(move |frames| {
                let _ = tx.send(frames);
            }),
        )
        .unwrap();
    thread::sleep(Duration::from_secs(3));
    engine.stop();
    let rotated = rx.recv_timeout(Duration::from_secs(5)).unwrap_or(0);
    drop(engine);

    assert!(
        errors.lock().unwrap().is_empty(),
        "engine reported errors: {:?}",
        errors.lock().unwrap()
    );
    assert!(live > 30, "frames flowed before rotate: got {live}");
    assert!(rotated > 30, "rotate finalized with frames: got {rotated}");
    assert!(len(&p1) > 8_000, "segment 1: {} bytes", len(&p1));
    assert!(len(&p2) > 8_000, "segment 2: {} bytes", len(&p2));
    remux::concat(&[p1, p2], &merged).unwrap();
    assert!(
        len(&merged) > 12_000,
        "engine segments remux through save path: {} bytes",
        len(&merged)
    );
}

#[test]
#[ignore = "desktop"]
fn minimized_window_errors() {
    // WGC reports a minimized window at its iconic caption size (231x40 here), so a
    // zero-size window stands in for "no visible size".
    let _com = ComGuard::mta();
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("dejavu engine test"),
            WS_POPUP | WS_VISIBLE,
            100,
            100,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
    .unwrap();
    let r = CaptureEngine::new(
        Target::Window(hwnd.0 as isize),
        30,
        60,
        false,
        Arc::new(|_| {}),
    );
    let _ = unsafe { DestroyWindow(hwnd) };
    match r {
        Ok(_) => panic!("a minimized window built an engine"),
        Err(e) => assert!(e.contains("no visible size"), "{e}"),
    }
}

#[test]
#[ignore = "desktop"]
fn drop_releases_session() {
    let _com = ComGuard::mta();
    let Some((engine, _)) = engine(30, 60) else {
        return;
    };
    engine.start(&dir("drop").join("a.mp4")).unwrap();
    thread::sleep(Duration::from_millis(500));
    let weak = engine.inner_weak();
    drop(engine);
    let t = Instant::now();
    while weak.upgrade().is_some() {
        assert!(t.elapsed() < Duration::from_secs(1), "engine state leaked");
        thread::sleep(Duration::from_millis(10));
    }
}
