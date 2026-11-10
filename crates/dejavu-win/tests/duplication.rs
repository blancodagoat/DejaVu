//! Desktop Duplication source through the capture engine (port of the Tests.cs
//! `engine` mode's duplication sub-test). Run with
//! `cargo test -p dejavu-win --test duplication -- --ignored --test-threads=1`.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::mf;
use dejavu_win::native::primary_monitor;

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-dup-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

type Errors = Arc<Mutex<Vec<String>>>;

/// A duplication engine on the primary display, or `None` (printed SKIP) when the
/// display cannot be duplicated: a second GPU driving it is a legitimate refusal.
fn engine(fps: u32, quality: u32) -> Option<(CaptureEngine, Errors)> {
    let errors: Errors = Arc::default();
    let sink = errors.clone();
    let on_error = Arc::new(move |e: String| sink.lock().unwrap().push(e));
    match CaptureEngine::new(
        Target::Monitor(primary_monitor()),
        EngineOptions {
            fps,
            quality,
            duplicate: true,
            format: CaptureFormat::Sdr,
        },
        on_error,
    ) {
        Ok(e) => Some((e, errors)),
        Err(e) => {
            println!("SKIP: duplication unavailable ({e})");
            None
        }
    }
}

#[test]
#[ignore = "desktop"]
fn duplication_records_desktop() {
    let _com = ComGuard::mta();
    let Some((engine, errors)) = engine(60, 70) else {
        return;
    };
    assert!(engine.using_duplication(), "duplication is the live source");
    let d = dir("records");
    let (p1, p2) = (d.join("dup1.mp4"), d.join("dup2.mp4"));

    engine.start(&p1).unwrap();
    thread::sleep(Duration::from_secs(3));
    let live = engine.frames_in_segment();
    // The seam matters more here than on the WGC path: the pump blocks on the writer
    // lock the finalize holds, and it must not hold the staging texture's DC then.
    let (tx, rx) = mpsc::channel();
    engine
        .rotate(
            &p2,
            Box::new(move |frames| {
                let _ = tx.send(frames);
            }),
        )
        .unwrap();
    thread::sleep(Duration::from_secs(1));
    engine.stop();
    let rotated = rx.recv_timeout(Duration::from_secs(5)).unwrap_or(0);
    drop(engine);

    assert!(
        errors.lock().unwrap().is_empty(),
        "duplication reported errors: {:?}",
        errors.lock().unwrap()
    );
    assert!(live > 30, "duplication delivered frames: got {live}");
    assert!(rotated > 30, "duplication survived a rotate: got {rotated}");
    let probe = mf::probe_video(&p1, 30).unwrap();
    assert!(
        probe.frames > 0,
        "duplication segment decodes: {} frames",
        probe.frames
    );
    // CopyResource no-ops on a texture mismatch and encodes untouched allocator
    // memory, which decodes as a valid, entirely black clip.
    assert!(
        probe.luma > 1.0,
        "duplication captured the desktop, not black: luma {:.1}",
        probe.luma
    );
    println!(
        "duplication: {} KB, {} frames, luma {:.1}",
        std::fs::metadata(&p1).map(|m| m.len()).unwrap_or(0) / 1024,
        probe.frames,
        probe.luma
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn static_desktop_still_sends() {
    // AcquireNextFrame times out on a desktop that never changes; the pump re-sends
    // the last frame so the segment never looks dead to the buffer.
    let _com = ComGuard::mta();
    let Some((engine, errors)) = engine(30, 60) else {
        return;
    };
    let d = dir("static");
    engine.start(&d.join("a.mp4")).unwrap();
    thread::sleep(Duration::from_secs(2));
    let frames = engine.frames_in_segment();
    engine.stop();
    drop(engine);
    println!("static desktop: {frames} frames in 2 s at 30 fps");
    assert!(
        frames >= 45,
        "static desktop sent {frames} frames; errors {:?}",
        errors.lock().unwrap()
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn dropped_engines_release_duplication() {
    // A live duplication is a limited system resource: an engine that leaked one per
    // restart would soon leave DuplicateOutput refusing every new engine.
    let _com = ComGuard::mta();
    let d = dir("drop");
    for i in 0..6 {
        let Some((engine, _)) = engine(30, 60) else {
            assert!(i == 0, "engine {i} could not duplicate after {i} drops");
            return;
        };
        engine.start(&d.join(format!("{i}.mp4"))).unwrap();
        thread::sleep(Duration::from_millis(300));
        drop(engine);
    }
    let _ = std::fs::remove_dir_all(&d);
}
