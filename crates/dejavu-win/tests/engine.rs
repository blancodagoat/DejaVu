//! WGC capture engine (port of the Tests.cs `engine` mode, minus duplication). Run with
//! `cargo test -p dejavu-win --test engine -- --ignored --test-threads=1`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dejavu_win::com::ComGuard;
use dejavu_win::engine::{self, CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::native::primary_monitor;
use dejavu_win::remux;
use dejavu_win::testutil;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WINDOW_EX_STYLE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-engine", test)
}

type Errors = Arc<Mutex<Vec<String>>>;

fn engine(fps: u32, quality: u32) -> Option<(CaptureEngine, Errors)> {
    let errors: Errors = Arc::default();
    let sink = errors.clone();
    let on_error = Arc::new(move |e: String| sink.lock().unwrap().push(e));
    match CaptureEngine::new(
        Target::Monitor(primary_monitor()),
        EngineOptions {
            fps,
            quality,
            duplicate: false,
            format: CaptureFormat::Sdr,
        },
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
        Activity::start_sized(64)
    }

    /// A moving window of `size` pixels a side.
    fn start_sized(size: i32) -> Activity {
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
                size,
                size,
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
    engine
        .start(&dir("frames").until_exit().join("a.mp4"))
        .unwrap();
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
        EngineOptions {
            fps: 30,
            quality: 60,
            duplicate: false,
            format: CaptureFormat::Sdr,
        },
        Arc::new(|_| {}),
    );
    let _ = unsafe { DestroyWindow(hwnd) };
    match r {
        Ok(_) => panic!("a minimized window built an engine"),
        Err(e) => assert!(e.contains("no visible size"), "{e}"),
    }
}

/// Every format builds (Task 23 replaced the stand-in that refused the HDR formats), says
/// what it built, and leaves no engine counted once dropped.
#[test]
#[ignore = "desktop"]
fn hdr_formats_build_and_release() {
    let _com = ComGuard::mta();
    let before = engine::live_engines();
    for format in [
        CaptureFormat::Hdr10 {
            sdr_white_nits: 80.0,
        },
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: 80.0,
        },
    ] {
        let errors: Errors = Arc::default();
        let sink = errors.clone();
        let e = CaptureEngine::new(
            Target::Monitor(primary_monitor()),
            EngineOptions {
                fps: 30,
                quality: 60,
                duplicate: false,
                format,
            },
            Arc::new(move |e: String| sink.lock().unwrap().push(e)),
        )
        .unwrap_or_else(|e| panic!("{format:?}: {e}"));
        let built = e.format();
        let hdr10_possible = engine::av1_10bit_available() && !engine::hdr_rejected();
        match format {
            CaptureFormat::Hdr10 { .. } if !hdr10_possible => {
                assert_eq!(built, engine::sdr_format_for(80.0))
            }
            _ => assert_eq!(built, format),
        }
        drop(e);
        assert!(
            errors.lock().unwrap().is_empty(),
            "no engine reported anything"
        );
        assert_eq!(
            engine::live_engines(),
            before,
            "{format:?} left an engine counted"
        );
    }
}

#[test]
#[ignore = "desktop"]
fn sdr_engine_reports_its_format() {
    let _com = ComGuard::mta();
    let Some((engine, _)) = engine(30, 60) else {
        return;
    };
    assert_eq!(engine.format(), CaptureFormat::Sdr);
}

#[test]
#[ignore = "desktop"]
fn drop_releases_session() {
    let _com = ComGuard::mta();
    let Some((engine, _)) = engine(30, 60) else {
        return;
    };
    engine
        .start(&dir("drop").until_exit().join("a.mp4"))
        .unwrap();
    thread::sleep(Duration::from_millis(500));
    let weak = engine.inner_weak();
    drop(engine);
    let t = Instant::now();
    while weak.upgrade().is_some() {
        assert!(t.elapsed() < Duration::from_secs(1), "engine state leaked");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Clears the AV1 verdict, the forced failure and the colour-tag refusal, also when a
/// test fails: all three are process-global.
struct Av1Reset;

impl Drop for Av1Reset {
    fn drop(&mut self) {
        dejavu_win::engine::force_av1_failure(None);
        dejavu_win::engine::hang_next_av1_write(None);
        dejavu_win::engine::reset_av1_gate();
        dejavu_win::engine::sink::reset_colour_tags();
    }
}

/// #9, #10: an AV1 writer that takes a few frames and then fails with the header error
/// is a codec rejection, not an engine error: the callback fires once, nothing reaches
/// `on_error`, and after at most two engines (the first may be dropping its colour tags)
/// AV1 is out and the next engine is H.264.
#[test]
#[ignore = "desktop"]
fn header_error_after_a_few_frames_rejects_av1_without_an_error() {
    let _com = ComGuard::mta();
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let _reset = Av1Reset;
    dejavu_win::engine::reset_av1_gate();
    dejavu_win::engine::sink::reset_colour_tags();
    dejavu_win::engine::force_av1_failure(Some(dejavu_win::engine::Av1Fail::Write));
    let _activity = Activity::start();
    let d = dir("av1-reject");
    for round in 0..2 {
        if dejavu_win::engine::av1_rejected() {
            break;
        }
        let Some((engine, errors)) = engine(60, 70) else {
            return;
        };
        assert_eq!(engine.codec(), dejavu_core::capture_math::Codec::Av1);
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = calls.clone();
        engine.on_codec_rejected(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        engine.start(&d.join(format!("r{round}.mp4"))).unwrap();
        thread::sleep(Duration::from_secs(2));
        let frames = engine.frames_in_segment();
        drop(engine);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "round {round}: one callback"
        );
        assert!(
            errors.lock().unwrap().is_empty(),
            "round {round}: no engine error: {:?}",
            errors.lock().unwrap()
        );
        assert!(
            frames >= 3,
            "round {round}: frames were accepted first ({frames})"
        );
    }
    assert!(
        dejavu_win::engine::av1_rejected(),
        "AV1 is out after two rounds"
    );
    let Some((engine, errors)) = engine(60, 70) else {
        return;
    };
    assert_eq!(engine.codec(), dejavu_core::capture_math::Codec::H264);
    let out = d.join("h264.mp4");
    engine.start(&out).unwrap();
    thread::sleep(Duration::from_secs(2));
    engine.stop();
    drop(engine);
    assert!(
        errors.lock().unwrap().is_empty(),
        "{:?}",
        errors.lock().unwrap()
    );
    assert!(dejavu_win::mf::probe_video(&out, 10).unwrap().frames > 0);
}

/// An AV1 writer that stalls inside a write (the #5 class, forced: one write holds the
/// writer lock for 5 s) before the first verified AV1 segment rules AV1 out at the
/// rotation that times out on it. 1.5 had this guard in its self-test timeout; here a
/// self-test with no answer keeps AV1, so without it every rebuilt engine would be AV1
/// and wedge again. The rotate says so instead of reporting an engine error, so the
/// owner rebuilds silently, and the next engine is H.264.
#[test]
#[ignore = "desktop"]
fn an_av1_writer_that_hangs_rules_av1_out_at_the_rotate() {
    let _com = ComGuard::mta();
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let _reset = Av1Reset;
    dejavu_win::engine::reset_av1_gate();
    let _activity = Activity::start();
    let d = dir("av1-hang");
    let Some((eng, errors)) = engine(60, 70) else {
        return;
    };
    assert_eq!(eng.codec(), dejavu_core::capture_math::Codec::Av1);
    let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let seen = calls.clone();
    eng.on_codec_rejected(Arc::new(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    }));
    dejavu_win::engine::hang_next_av1_write(Some(Duration::from_secs(5)));
    eng.start(&d.join("a.mp4")).unwrap();
    thread::sleep(Duration::from_millis(1000));
    let started = Instant::now();
    let rotated = eng.rotate(&d.join("b.mp4"), Box::new(|_| {}));
    let took = started.elapsed();
    println!(
        "rotate against a hung AV1 writer: {rotated:?} in {} ms",
        took.as_millis()
    );
    assert!(
        matches!(
            rotated,
            Err(dejavu_win::engine::RotateError::CodecRejected(_))
        ),
        "{rotated:?}"
    );
    assert!(
        took < Duration::from_millis(4500),
        "bounded by the rotate wait"
    );
    assert!(dejavu_win::engine::av1_rejected(), "the hang ruled AV1 out");
    // Returns once the forced hang ends.
    drop(eng);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the rotate's caller rebuilds; the callback does not fire as well"
    );
    assert!(
        errors.lock().unwrap().is_empty(),
        "no engine error: {:?}",
        errors.lock().unwrap()
    );
    let Some((next, _)) = engine(60, 70) else {
        return;
    };
    assert_eq!(next.codec(), dejavu_core::capture_math::Codec::H264);
}

/// The first finalized AV1 segment is decoded back once; a good one keeps AV1 on, and
/// a later non-header failure would be a device loss, not a rejection.
#[test]
#[ignore = "desktop"]
fn first_good_av1_segment_verifies_the_session() {
    let _com = ComGuard::mta();
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let _reset = Av1Reset;
    dejavu_win::engine::reset_av1_gate();
    let Some((engine, errors)) = engine(60, 70) else {
        return;
    };
    let _activity = Activity::start();
    let d = dir("av1-verify");
    engine.start(&d.join("a.mp4")).unwrap();
    thread::sleep(Duration::from_secs(2));
    let (tx, rx) = mpsc::channel();
    engine
        .rotate(
            &d.join("b.mp4"),
            Box::new(move |f| {
                let _ = tx.send(f);
            }),
        )
        .unwrap();
    let frames = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    engine.stop();
    drop(engine);
    assert!(frames > 0);
    let gate = dejavu_win::engine::av1_gate();
    assert!(gate.verified(), "the first AV1 segment read back");
    assert!(!gate.rejected());
    assert!(
        errors.lock().unwrap().is_empty(),
        "{:?}",
        errors.lock().unwrap()
    );
}

/// Frame loss in saves (release blocker): a long busy segment recorded at 60 fps (65 s,
/// longer than the 60 s segments the investigation lost 82 frames in) saves with every
/// video sample and key of its fragments, each as long as it was, and decodes without
/// an error in a strict software decoder (libdav1d for AV1, ffmpeg's h264 for H.264).
/// `DEJAVU_TEST_SEGMENT_SECONDS` sets the length.
#[test]
#[ignore = "desktop"]
fn a_long_busy_segment_saves_every_frame() {
    let _com = ComGuard::mta();
    let Some((engine, errors)) = engine(60, 70) else {
        return;
    };
    let codec = engine.codec();
    let _activity = Activity::start_sized(480);
    let d = dir("long");
    let seg = d.join("vid_long.mp4");
    let seconds = std::env::var("DEJAVU_TEST_SEGMENT_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(65);
    engine.start(&seg).unwrap();
    thread::sleep(Duration::from_secs(seconds));
    engine.stop();
    drop(engine);
    assert!(
        errors.lock().unwrap().is_empty(),
        "engine reported errors: {:?}",
        errors.lock().unwrap()
    );
    if let Ok(keep) = std::env::var("DEJAVU_TEST_KEEP_DIR") {
        let _ = std::fs::copy(&seg, PathBuf::from(keep).join("vid_long.mp4"));
    }
    let (off, back) = testutil::reader_time_error(&seg);
    println!("{codec:?}: the reader mis-times {off} samples, {back} go backwards");
    let decoder = match codec {
        dejavu_core::capture_math::Codec::Av1 => "libdav1d",
        dejavu_core::capture_math::Codec::H264 => "h264",
    };
    let clip = d.join("clip.mp4");
    remux::concat(std::slice::from_ref(&seg), &clip).unwrap();
    match testutil::check_save_frames(std::slice::from_ref(&seg), &clip, decoder) {
        Ok(s) => println!("{codec:?}: {s}"),
        Err(e) => panic!("{codec:?}: {e}"),
    }
}
