//! Stage 4 hdr suite. Gated tests run with
//! `cargo test -p dejavu-win --test hdr --locked -- --ignored --test-threads=1`.

use std::time::{Duration, Instant};

use dejavu_core::hdr_math::ColorMode;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

fn monitors() -> Vec<isize> {
    unsafe extern "system" fn each(
        m: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> windows::core::BOOL {
        let v = unsafe { &mut *(data.0 as *mut Vec<isize>) };
        v.push(m.0 as isize);
        true.into()
    }
    let mut v: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

#[test]
fn smoke_suite_links() {
    let _ = dejavu_win::paths::data_dir;
}

#[test]
fn unknown_monitor_is_sdr() {
    let c = dejavu_win::display::advanced_color(0x7fff_0001);
    assert_eq!(c, dejavu_core::hdr_math::AdvancedColor::SDR);
}

#[test]
#[ignore = "desktop"]
fn desk_advanced_color_is_fast_and_sane() {
    let ms = monitors();
    assert!(!ms.is_empty(), "no monitors");
    for m in ms {
        let t = Instant::now();
        let first = dejavu_win::display::advanced_color(m);
        let cold = t.elapsed();
        assert!(cold < Duration::from_millis(50), "first call took {cold:?}");
        let t = Instant::now();
        let second = dejavu_win::display::advanced_color(m);
        assert!(t.elapsed() < Duration::from_millis(5), "cache miss");
        assert_eq!(first, second);
        assert!(
            (80.0..=480.0).contains(&first.sdr_white_nits),
            "white {} nits",
            first.sdr_white_nits
        );
        let mode = dejavu_win::display::color_mode(m);
        assert_eq!(first.hdr_on, mode == ColorMode::Hdr);
        println!(
            "monitor {m:#x}: {mode:?} white {:.1} nits",
            first.sdr_white_nits
        );
    }
}

#[test]
#[ignore = "desktop"]
fn desk_wcg_display_is_not_hdr() {
    let mut saw = false;
    for m in monitors() {
        if dejavu_win::display::color_mode(m) == ColorMode::Wcg {
            saw = true;
            assert!(!dejavu_win::display::advanced_color(m).hdr_on);
        }
    }
    if !saw {
        println!(
            "SKIP: no display reports ColorMode::Wcg; the WCG-is-not-HDR path was not exercised"
        );
    }
}

#[test]
#[ignore = "desktop"]
fn desk_monitor_of_window_matches() {
    use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;
    let hwnd = unsafe { GetDesktopWindow() }.0 as isize;
    let m = dejavu_win::display::monitor_of_window(hwnd);
    assert_ne!(m, 0);
    assert!(monitors().contains(&m), "monitor {m:#x} not enumerated");
}

#[test]
#[ignore = "desktop"]
fn desk_av1_10bit_probe_is_cached() {
    let t = Instant::now();
    let a = dejavu_win::engine::av1_10bit_available();
    let first = t.elapsed();
    let t = Instant::now();
    let b = dejavu_win::engine::av1_10bit_available();
    assert_eq!(a, b);
    assert!(t.elapsed() < Duration::from_millis(5), "not cached");
    println!("av1_10bit_available = {a} (first call {first:?})");
    if a {
        assert!(dejavu_win::engine::av1_available());
    }
}

// ------------------------------------------------------------------ Task 23: capture

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use dejavu_core::capture_math::{Codec, HDR_POISON_TAG, HDR10_SELF_TEST_TIMEOUT, SelfTestAnswer};
use dejavu_core::remux_plan::{RunSplit, runs_text};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{self, CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::mf;
use dejavu_win::native::primary_monitor;
use dejavu_win::testutil::{FixtureCodec, FixtureExtras, FixtureSpec, write_fixture_ex};
use windows::Win32::Media::MediaFoundation::{MFVideoFormat_ARGB32, MFVideoFormat_P010};

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-hdr-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

type Errors = Arc<Mutex<Vec<String>>>;

/// WGC delivers frames only when the screen changes: a small topmost window that keeps
/// moving (never activated) gives a static test desktop something to compose. The
/// engine suite's helper.
struct Activity(
    Arc<std::sync::atomic::AtomicBool>,
    Option<std::thread::JoinHandle<()>>,
);

impl Activity {
    fn start() -> Activity {
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::w;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let t = std::thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("dejavu hdr activity"),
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
                std::thread::sleep(Duration::from_millis(10));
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

/// Every hook off and every gate fresh, so tests never see each other's state.
fn fresh() {
    engine::reset_av1_gate();
    engine::reset_hdr_gate();
    engine::force_av1_failure(None);
    engine::force_dup1_failure(false);
    engine::force_hdr10_write_failure(false);
    engine::force_hdr10_self_test_failure(false);
    engine::stall_hdr10_self_test(None);
    engine::sink::reset_colour_tags();
}

fn build(format: CaptureFormat, duplicate: bool) -> (CaptureEngine, Errors) {
    let errors: Errors = Arc::default();
    let sink = errors.clone();
    let e = CaptureEngine::new(
        Target::Monitor(primary_monitor()),
        EngineOptions {
            fps: 60,
            quality: 70,
            duplicate,
            format,
        },
        Arc::new(move |m: String| sink.lock().unwrap().push(m)),
    )
    .unwrap_or_else(|e| panic!("engine {format:?}: {e}"));
    (e, errors)
}

/// Records `secs` into `path`; returns the engine's frame count at the end.
fn record(e: &CaptureEngine, path: &Path, secs: f32) -> u32 {
    e.start(path).unwrap();
    std::thread::sleep(Duration::from_secs_f32(secs));
    let n = e.frames_in_segment();
    e.stop();
    n
}

fn white() -> f32 {
    dejavu_win::display::advanced_color(primary_monitor()).sdr_white_nits
}

#[test]
#[ignore = "desktop"]
fn cap_sdr_path_unchanged() {
    let _com = ComGuard::mta();
    fresh();
    let compiled = engine::shader_compiles();
    for duplicate in [false, true] {
        let (e, _) = build(CaptureFormat::Sdr, duplicate);
        assert_eq!(e.format(), CaptureFormat::Sdr);
        assert!(!e.debug_has_converter(), "no converter on Sdr");
        assert_eq!(e.debug_input_subtype(), MFVideoFormat_ARGB32);
        assert_eq!(e.using_duplication(), duplicate);
    }
    assert_eq!(
        engine::shader_compiles(),
        compiled,
        "Sdr never compiles the converter"
    );
}

/// Mean luma of `fa` and `fb` recorded at the same time from the primary display.
fn side_by_side(fa: CaptureFormat, fb: CaptureFormat, test: &str) -> (f64, f64) {
    let d = dir(test);
    let (a, _) = build(fa, false);
    let (b, _) = build(fb, false);
    let (pa, pb) = (d.join("a.mp4"), d.join("b.mp4"));
    a.start(&pa).unwrap();
    b.start(&pb).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    a.stop();
    b.stop();
    let la = mf::probe_video(&pa, 30).unwrap();
    let lb = mf::probe_video(&pb, 30).unwrap();
    assert!(
        la.frames > 0 && lb.frames > 0,
        "{} {}",
        la.frames,
        lb.frames
    );
    (la.luma, lb.luma)
}

#[test]
#[ignore = "desktop"]
fn cap_sdr_on_hdr_display_matches() {
    let _com = ComGuard::mta();
    fresh();
    if !dejavu_win::display::advanced_color(primary_monitor()).hdr_on {
        println!(
            "SKIP: the primary display is not in HDR; SdrFromHdrDisplay on HDR output was not verified"
        );
        return;
    }
    let (sdr, conv) = side_by_side(
        CaptureFormat::Sdr,
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: white(),
        },
        "sdr-on-hdr",
    );
    assert!((sdr - conv).abs() <= 3.0, "mean luma {sdr:.2} vs {conv:.2}");
}

#[test]
#[ignore = "desktop"]
fn cap_fp16_on_sdr_display_matches() {
    let _com = ComGuard::mta();
    fresh();
    if dejavu_win::display::advanced_color(primary_monitor()).hdr_on {
        println!(
            "SKIP: the primary display is in HDR; the SDR identity check needs an SDR display"
        );
        return;
    }
    let (sdr, conv) = side_by_side(
        CaptureFormat::Sdr,
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: white(),
        },
        "fp16-on-sdr",
    );
    println!("mean luma: stage 1 {sdr:.3}, FP16 + converter {conv:.3}");
    assert!((sdr - conv).abs() <= 1.0, "mean luma {sdr:.2} vs {conv:.2}");
}

/// ffprobe's colour line for the first video stream; `None` without ffprobe.
fn ffprobe(path: &Path) -> Option<String> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=color_transfer,color_primaries,pix_fmt",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
#[ignore = "desktop"]
fn enc_hdr10_writes_pq_av1() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the HDR10 writer was not exercised");
        return;
    }
    let d = dir("hdr10");
    let (e, errors) = build(
        CaptureFormat::Hdr10 {
            sdr_white_nits: white(),
        },
        false,
    );
    assert!(matches!(e.format(), CaptureFormat::Hdr10 { .. }));
    assert!(e.debug_has_converter());
    assert_eq!(e.debug_input_subtype(), MFVideoFormat_P010);
    assert_eq!(e.codec(), Codec::Av1);
    let p = d.join("vid_hdr10.mp4");
    let n = record(&e, &p, 3.0);
    drop(e);
    let errs = errors.lock().unwrap().clone();
    assert!(errs.is_empty(), "{errs:?}");
    assert!(n > 0, "no frames");
    let probe = mf::probe_video(&p, 10).unwrap();
    assert!(probe.frames > 0, "decodes: {} frames", probe.frames);
    let f = dejavu_core::mp4::video_format_path(&p).unwrap().unwrap();
    assert_eq!(&f.codec, b"av01");
    assert_eq!(f.bit_depth, 10);
    let c = f.colour.expect("colr box");
    assert_eq!((c.primaries, c.transfer, c.matrix), (9, 16, 9));
    assert!(
        engine::hdr_gate().verified(),
        "the stop decoded the first HDR segment"
    );
    match ffprobe(&p) {
        Some(o) => {
            println!("{o}");
            assert!(o.contains("bt2020"), "{o}");
            assert!(o.contains("smpte2084"), "{o}");
            assert!(o.contains("yuv420p10le"), "{o}");
        }
        None => println!("SKIP: ffprobe absent (MP4 sample entry and MF decode still checked)"),
    }
}

#[test]
#[ignore = "desktop"]
fn cap_duplication_fp16_without_manifest() {
    let _com = ComGuard::mta();
    fresh();
    let want = if engine::av1_10bit_available() {
        CaptureFormat::Hdr10 {
            sdr_white_nits: white(),
        }
    } else {
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: white(),
        }
    };
    let (e, errors) = build(want, true);
    assert!(e.using_duplication());
    assert_eq!(
        e.format(),
        want,
        "FP16 duplication runs in a binary with no manifest"
    );
    assert!(e.debug_has_converter());
    let d = dir("dup1");
    let n = record(&e, &d.join("dup1.mp4"), 1.5);
    drop(e);
    assert!(n > 0, "frames: {n}, errors {:?}", errors.lock().unwrap());
    assert!(mf::probe_video(&d.join("dup1.mp4"), 5).unwrap().frames > 0);
}

#[test]
#[ignore = "desktop"]
fn cap_duplication_fp16_falls_back() {
    let _com = ComGuard::mta();
    fresh();
    engine::force_dup1_failure(true);
    let (e, _) = build(
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: 80.0,
        },
        true,
    );
    engine::force_dup1_failure(false);
    assert!(e.using_duplication());
    assert_eq!(e.format(), CaptureFormat::Sdr);
    assert!(!e.debug_has_converter());
    assert_eq!(e.debug_input_subtype(), MFVideoFormat_ARGB32);
    let d = dir("dup1-fallback");
    assert!(record(&e, &d.join("a.mp4"), 1.0) > 0);
}

#[test]
#[ignore = "desktop"]
fn cap_shader_compiles_once() {
    let _com = ComGuard::mta();
    fresh();
    let d = dir("compile-once");
    for i in 0..2 {
        let (e, _) = build(
            CaptureFormat::SdrFromHdrDisplay {
                sdr_white_nits: 80.0,
            },
            false,
        );
        assert!(e.debug_has_converter());
        assert!(record(&e, &d.join(format!("{i}.mp4")), 0.5) > 0);
    }
    assert_eq!(engine::shader_compiles(), 1);
}

#[test]
#[ignore = "desktop"]
fn enc_hdr10_failure_keeps_av1() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the HDR failure path was not exercised");
        return;
    }
    engine::force_hdr10_write_failure(true);
    let _activity = Activity::start();
    let d = dir("hdr10-fail");
    let (e, errors) = build(
        CaptureFormat::Hdr10 {
            sdr_white_nits: 80.0,
        },
        false,
    );
    e.start(&d.join("a.mp4")).unwrap();
    let t = Instant::now();
    while errors.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(e);
    engine::force_hdr10_write_failure(false);
    let errs = errors.lock().unwrap().clone();
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(errs[0].starts_with(HDR_POISON_TAG), "{errs:?}");
    assert!(engine::hdr_rejected());
    assert!(engine::av1_gate().allows(true));
    assert!(!engine::av1_gate().rejected());
    let (sdr, _) = build(CaptureFormat::Sdr, false);
    assert_eq!(sdr.codec(), Codec::Av1, "8-bit AV1 survives an HDR failure");
    // A poisoned HDR never builds again this session.
    let (again, _) = build(
        CaptureFormat::Hdr10 {
            sdr_white_nits: 80.0,
        },
        false,
    );
    assert_eq!(again.format(), CaptureFormat::Sdr);
}

fn no_self_test_file_left() {
    let prefix = format!("dejavu_hdr10test_{}_", std::process::id());
    let left: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&prefix))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[test]
#[ignore = "desktop"]
fn enc_hdr10_self_test_passes_here() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the 10-bit self-test was not exercised");
        return;
    }
    let t = Instant::now();
    let a = engine::self_test_hdr10(2560, 1440, 60, 70, HDR10_SELF_TEST_TIMEOUT, || {
        panic!("no late reject on a pass")
    });
    println!("10-bit self-test: {a:?} in {:?}", t.elapsed());
    assert_eq!(a, SelfTestAnswer::Passed);
    assert!(!engine::hdr_rejected());
    std::thread::sleep(Duration::from_millis(200));
    no_self_test_file_left();
}

#[test]
#[ignore = "desktop"]
fn enc_hdr10_self_test_failure_poisons_hdr_only() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the 10-bit self-test failure was not exercised");
        return;
    }
    engine::force_hdr10_self_test_failure(true);
    let a = engine::self_test_hdr10(1280, 720, 60, 70, Duration::from_secs(5), || {});
    engine::force_hdr10_self_test_failure(false);
    assert_eq!(a, SelfTestAnswer::Failed);
    assert!(engine::hdr_rejected());
    assert!(engine::av1_gate().allows(true));
    assert!(!engine::av1_gate().rejected());
    assert!(
        engine::sink::colour_tags_on(),
        "the 8-bit colour tags are untouched"
    );
    let (sdr, _) = build(CaptureFormat::Sdr, false);
    assert_eq!(sdr.codec(), Codec::Av1);
    let d = dir("self-test-fail");
    sdr.start(&d.join("a.mp4")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    sdr.stop();
    let f = dejavu_core::mp4::video_format_path(&d.join("a.mp4"))
        .unwrap()
        .unwrap();
    assert_eq!(f.bit_depth, 8);
    assert_eq!(f.colour.map(|c| c.transfer), Some(1), "BT.709 tags kept");
    std::thread::sleep(Duration::from_millis(200));
    no_self_test_file_left();
}

#[test]
#[ignore = "desktop"]
fn enc_hdr10_self_test_late_failure_calls_back() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the late 10-bit failure was not exercised");
        return;
    }
    engine::force_hdr10_self_test_failure(true);
    engine::stall_hdr10_self_test(Some(HDR10_SELF_TEST_TIMEOUT + Duration::from_millis(300)));
    let calls = Arc::new(AtomicU32::new(0));
    let c = calls.clone();
    let t = Instant::now();
    let a = engine::self_test_hdr10(1280, 720, 60, 70, HDR10_SELF_TEST_TIMEOUT, move || {
        c.fetch_add(1, Ordering::SeqCst);
    });
    let took = t.elapsed();
    engine::stall_hdr10_self_test(None);
    assert_eq!(a, SelfTestAnswer::NoAnswer);
    assert!(
        took <= HDR10_SELF_TEST_TIMEOUT + Duration::from_millis(200),
        "{took:?}"
    );
    assert!(!engine::hdr_rejected(), "inconclusive leaves HDR allowed");
    let t = Instant::now();
    while calls.load(Ordering::SeqCst) == 0 && t.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    engine::force_hdr10_self_test_failure(false);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(engine::hdr_rejected());
    assert!(engine::av1_gate().allows(true));
}

// ------------------------------------------------------------------ HDR/SDR run split

/// Renames every `colr` box to `free`, so nothing in the file names a transfer.
fn strip_colr(p: &Path) {
    let mut b = std::fs::read(p).unwrap();
    for i in 0..b.len().saturating_sub(3) {
        if &b[i..i + 4] == b"colr" {
            b[i..i + 4].copy_from_slice(b"free");
        }
    }
    std::fs::write(p, b).unwrap();
}

fn has_colr(p: &Path) -> bool {
    std::fs::read(p).unwrap().windows(4).any(|w| w == b"colr")
}

fn split_case(test: &str, colr: bool) {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the HDR/SDR split was not exercised");
        return;
    }
    let d = dir(test);
    let spec = |audio: bool| FixtureSpec {
        width: 1280,
        height: 720,
        frames: 60,
        fps: 30,
        luma: 120,
        fragmented: true,
        audio,
    };
    let extras = |codec: FixtureCodec| FixtureExtras {
        codec,
        ..Default::default()
    };
    // The buffer's pairs: a fragmented video-only vid_ and a fragmented aud_ beside it.
    let sdr_vid = d.join("vid_1.mp4");
    let hdr_vid = d.join("vid_2.mp4");
    write_fixture_ex(&sdr_vid, &spec(false), &extras(FixtureCodec::Av1)).unwrap();
    dejavu_win::testutil_hdr::write_hdr_fixture(&hdr_vid, &spec(false)).unwrap();
    assert!(has_colr(&hdr_vid), "MF writes the HDR10 colr itself");
    if !colr {
        strip_colr(&hdr_vid);
        strip_colr(&sdr_vid);
    }
    let mut segs = Vec::new();
    for (i, v) in [&sdr_vid, &hdr_vid].into_iter().enumerate() {
        let aud = d.join(format!("aud_{}.mp4", i + 1));
        write_fixture_ex(&aud, &spec(true), &extras(FixtureCodec::H264)).unwrap();
        let seg = d.join(format!("seg_{}.mp4", i + 1));
        dejavu_win::buffer::join_segment(v, &aud, &seg);
        assert!(seg.is_file(), "joined {}", seg.display());
        if !colr {
            strip_colr(&seg);
            assert!(!has_colr(&seg));
        }
        segs.push(seg);
    }
    let depth = |p: &Path| {
        dejavu_core::mp4::video_format_path(p)
            .unwrap()
            .unwrap()
            .bit_depth
    };
    assert_eq!(
        depth(&segs[1]),
        10,
        "the joined HDR segment keeps its bit depth"
    );
    let saved = dejavu_win::remux::concat_runs(&segs, &|n| {
        (1..=n).map(|i| d.join(format!("clip_{i}.mp4"))).collect()
    })
    .unwrap();
    assert_eq!(saved.split, Some(RunSplit::Hdr), "{saved:?}");
    assert_eq!(saved.runs.len(), 2);
    assert!(saved.runs.iter().all(|r| r.error.is_none()), "{saved:?}");
    assert!(runs_text(2, 2, saved.split).contains("the recording switched between HDR and SDR"));
    assert_eq!(depth(&saved.runs[0].path), 8);
    assert_eq!(depth(&saved.runs[1].path), 10);
    if has_colr(&saved.runs[1].path) {
        println!("HDR clip carries a colr box");
    } else {
        println!(
            "NOTE: the HDR clip has no colr box (the Task 11 colr patch is not on this branch)"
        );
    }
}

#[test]
#[ignore = "desktop"]
fn enc_hdr_change_splits() {
    split_case("split", true);
}

#[test]
#[ignore = "desktop"]
fn enc_hdr_change_splits_without_colr() {
    split_case("split-nocolr", false);
}
