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

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use dejavu_core::capture_math::{Codec, HDR_POISON_TAG, HDR10_SELF_TEST_TIMEOUT, SelfTestAnswer};
use dejavu_core::remux_plan::{RunSplit, runs_text};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{self, CaptureEngine, CaptureFormat, EngineOptions, RotateError, Target};
use dejavu_win::mf;
use dejavu_win::native::primary_monitor;
use dejavu_win::testutil::{FixtureCodec, FixtureExtras, FixtureSpec, write_fixture_ex};
use windows::Win32::Media::MediaFoundation::{MFVideoFormat_ARGB32, MFVideoFormat_P010};

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-hdr", test)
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

/// A white, topmost, never-activated popup at a known physical-pixel rectangle of the
/// primary display, so a live capture has a region of known content.
struct WhitePatch(
    Arc<std::sync::atomic::AtomicBool>,
    Option<std::thread::JoinHandle<()>>,
);

/// Where `WhitePatch` sits (x, y, size) and the interior crop the checks read.
const PATCH: (i32, i32, i32) = (640, 120, 320);
const PATCH_CROP: (i32, i32, i32) = (700, 180, 200);

unsafe extern "system" fn patch_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    w: windows::Win32::Foundation::WPARAM,
    l: LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, w, l) }
}

impl WhitePatch {
    fn show() -> WhitePatch {
        use windows::Win32::Graphics::Gdi::{GetStockObject, HBRUSH, WHITE_BRUSH};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::w;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || unsafe {
            // Physical pixels whatever the display scale, so the crop is exact.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let module = GetModuleHandleW(None).unwrap();
            let class = WNDCLASSW {
                lpfnWndProc: Some(patch_proc),
                hInstance: module.into(),
                hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
                lpszClassName: w!("DejaVuHdrWhitePatch"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let (x, y, size) = PATCH;
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("DejaVuHdrWhitePatch"),
                w!("dejavu hdr white patch"),
                WS_POPUP,
                x,
                y,
                size,
                size,
                None,
                None,
                Some(module.into()),
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = tx.send(());
            while !flag.load(Ordering::SeqCst) {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = DestroyWindow(hwnd);
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Composed before the capture starts.
        std::thread::sleep(Duration::from_millis(300));
        WhitePatch(stop, Some(t))
    }
}

impl Drop for WhitePatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

/// Mean Y, U and V (in the stream's own bit depth) of the first `frames` decoded frames,
/// optionally of a crop `(x, y, size)`, by ffmpeg's signalstats. `None` without ffmpeg.
fn yuv_means(path: &Path, crop: Option<(i32, i32, i32)>, frames: u32) -> Option<(f64, f64, f64)> {
    let filter = match crop {
        Some((x, y, s)) => format!("crop={s}:{s}:{x}:{y},signalstats,metadata=print:file=-"),
        None => "signalstats,metadata=print:file=-".to_owned(),
    };
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            &frames.to_string(),
            "-vf",
            &filter,
            "-f",
            "null",
            "-",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        panic!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mean = |key: &str| {
        let prefix = format!("lavfi.signalstats.{key}=");
        let v: Vec<f64> = text
            .lines()
            .filter_map(|l| l.strip_prefix(prefix.as_str()))
            .filter_map(|v| v.trim().parse().ok())
            .collect();
        assert!(!v.is_empty(), "no {key} in ffmpeg output: {text}");
        v.iter().sum::<f64>() / v.len() as f64
    };
    Some((mean("YAVG"), mean("UAVG"), mean("VAVG")))
}

/// SMPTE ST 2084 of `nits`, as a 10-bit limited-range luma code (white has no chroma).
fn pq_code(nits: f64) -> f64 {
    let (m1, m2) = (0.159_301_757_812_5, 78.843_75);
    let (c1, c2, c3) = (0.835_937_5, 18.851_562_5, 18.687_5);
    let y = (nits / 10_000.0).powf(m1);
    let e = ((c1 + c2 * y) / (1.0 + c3 * y)).powf(m2);
    64.0 + 876.0 * e
}

/// Every hook off and every gate fresh, so tests never see each other's state.
fn fresh() {
    engine::reset_av1_gate();
    engine::reset_hdr_gate();
    engine::force_av1_failure(None);
    engine::force_dup1_failure(false);
    engine::allow_fp16_duplication(false);
    engine::force_convert_failure(false);
    engine::force_hdr10_open_failure(false);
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
    let _activity = Activity::start();
    let _patch = WhitePatch::show();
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
    // Content, not just tags: a converter that wrote black or tinted P010 passed the
    // checks above. The desktop around the patch is whatever it is, so only the patch
    // (SDR white, scRGB 1.0 = 80 nits on an SDR display) has an expected code.
    match yuv_means(&p, None, 30) {
        Some((y, _, _)) => {
            println!("whole frame: Y {y:.1}");
            assert!(
                y > 64.0,
                "the frame decodes above limited-range black: Y {y:.1}"
            );
        }
        None => println!("SKIP: ffmpeg absent; the decoded PQ content was not checked"),
    }
    if let Some((y, u, v)) = yuv_means(&p, Some(PATCH_CROP), 30) {
        let want = pq_code(80.0);
        println!("white patch: Y {y:.1} U {u:.1} V {v:.1} (PQ 80 nits = {want:.1})");
        assert!(
            (y - want).abs() <= 12.0,
            "white patch luma {y:.1}, want {want:.1}"
        );
        assert!(
            (u - 512.0).abs() <= 4.0 && (v - 512.0).abs() <= 4.0,
            "white patch chroma {u:.1} {v:.1}"
        );
    }
}

/// The screenshot of an HDR10 recording: the P010 staging copy maps and reads, the
/// size is the capture size, and the SDR white patch comes back as sRGB white (PQ
/// mapped back with the same SDR white). Counted, not located, so scaling never
/// moves the check.
#[test]
#[ignore = "desktop"]
fn enc_hdr10_screenshot_is_sdr() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the HDR10 screenshot was not exercised");
        return;
    }
    let d = dir("hdr10-shot");
    let _activity = Activity::start();
    let _patch = WhitePatch::show();
    let (e, errors) = build(
        CaptureFormat::Hdr10 {
            sdr_white_nits: white(),
        },
        false,
    );
    assert_eq!(e.debug_input_subtype(), MFVideoFormat_P010);
    e.start(&d.join("vid_shot.mp4")).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let before = e.frames_in_segment();
    let shooter = e.snapshotter();
    let mut took = Vec::new();
    let mut img = None;
    for _ in 0..5 {
        let t = Instant::now();
        img = Some(shooter.take().expect("an HDR10 screenshot"));
        took.push(t.elapsed());
        std::thread::sleep(Duration::from_millis(100));
    }
    let after = e.frames_in_segment();
    e.stop();
    drop(e);
    let img = img.unwrap();
    println!(
        "HDR10 screenshot {}x{}, takes {took:?}, frames {before} -> {after}",
        img.width, img.height
    );
    assert_eq!(img.pixels.len(), (img.width * img.height * 4) as usize);
    assert!(img.width >= 640 && img.height >= 480, "the capture size");
    assert!(
        img.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
        "opaque"
    );
    let white_px = img
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3].iter().all(|&c| c >= 245))
        .count();
    let crop = (PATCH_CROP.2 * PATCH_CROP.2) as usize;
    assert!(
        white_px >= crop * 8 / 10,
        "the SDR white patch: {white_px} near-white pixels, want {}+",
        crop * 8 / 10
    );
    // Five screenshots in 0.5 s cost the recording no more than a few frames.
    assert!(
        after > before + 15,
        "frames kept arriving: {before} -> {after}"
    );
    let errs = errors.lock().unwrap().clone();
    assert!(errs.is_empty(), "{errs:?}");
}

#[test]
#[ignore = "desktop"]
fn enc_hdr_fixture_is_pq_gray() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the fixture's PQ content was not checked");
        return;
    }
    let d = dir("fixture-pq");
    let p = d.join("vid_gray.mp4");
    let spec = FixtureSpec {
        width: 640,
        height: 360,
        frames: 30,
        fps: 30,
        luma: 0,
        fragmented: true,
        audio: false,
    };
    dejavu_win::testutil_hdr::write_hdr_fixture(&p, &spec).unwrap();
    let Some((y, u, v)) = yuv_means(&p, None, 30) else {
        println!("SKIP: ffmpeg absent; the fixture's PQ content was not checked");
        return;
    };
    let want = pq_code(203.0);
    println!("fixture: Y {y:.1} U {u:.1} V {v:.1} (PQ 203 nits = {want:.1})");
    assert!(
        (want - 572.0).abs() < 1.5,
        "the reference itself: {want:.2}"
    );
    assert!((y - 572.0).abs() <= 4.0, "gray luma {y:.1}");
    assert!(
        (u - 512.0).abs() <= 4.0 && (v - 512.0).abs() <= 4.0,
        "gray chroma {u:.1} {v:.1}"
    );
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
    engine::allow_fp16_duplication(true);
    let (e, errors) = build(want, true);
    engine::allow_fp16_duplication(false);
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
    engine::allow_fp16_duplication(true);
    let (e, _) = build(
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: 80.0,
        },
        true,
    );
    engine::force_dup1_failure(false);
    engine::allow_fp16_duplication(false);
    assert!(e.using_duplication());
    assert_eq!(e.format(), CaptureFormat::Sdr);
    assert!(!e.debug_has_converter());
    assert_eq!(e.debug_input_subtype(), MFVideoFormat_ARGB32);
    let d = dir("dup1-fallback");
    assert!(record(&e, &d.join("a.mp4"), 1.0) > 0);
}

/// The FP16 duplication source draws no pointer yet, and 1.x clips always had one: a
/// duplication engine asked for a non-`Sdr` format builds the stage 1 `Sdr` path.
#[test]
#[ignore = "desktop"]
fn cap_duplication_hdr_keeps_cursor() {
    let _com = ComGuard::mta();
    fresh();
    let compiled = engine::shader_compiles();
    for want in [
        CaptureFormat::Hdr10 {
            sdr_white_nits: white(),
        },
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: white(),
        },
    ] {
        let (e, _) = build(want, true);
        assert!(e.using_duplication());
        assert_eq!(e.format(), CaptureFormat::Sdr, "{want:?} on duplication");
        assert!(!e.debug_has_converter());
        assert_eq!(e.debug_input_subtype(), MFVideoFormat_ARGB32);
    }
    assert_eq!(
        engine::shader_compiles(),
        compiled,
        "the Sdr path compiles nothing"
    );
    // WGC keeps the asked format: its frames carry the pointer.
    let (w, _) = build(
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: white(),
        },
        false,
    );
    assert!(!w.using_duplication());
    assert!(w.debug_has_converter());
}

/// A converter failure on an 8-bit engine is an engine error, not an AV1 verdict.
#[test]
#[ignore = "desktop"]
fn cap_convert_failure_keeps_av1() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_available() {
        println!(
            "SKIP: no AV1 encoder; the 8-bit AV1 routing of a convert error was not exercised"
        );
        return;
    }
    let _activity = Activity::start();
    let (e, errors) = build(
        CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: white(),
        },
        false,
    );
    assert_eq!(e.codec(), Codec::Av1);
    assert!(
        !engine::av1_gate().verified(),
        "no verified AV1 segment yet"
    );
    engine::force_convert_failure(true);
    let d = dir("convert-fail");
    e.start(&d.join("a.mp4")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while errors.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    engine::force_convert_failure(false);
    drop(e);
    let errs = errors.lock().unwrap().clone();
    assert!(errs.iter().any(|m| m.starts_with("convert")), "{errs:?}");
    let g = engine::av1_gate();
    assert!(g.allows(true), "AV1 stays allowed");
    assert!(!g.rejected());
}

/// A 10-bit writer that refuses to open at a rotation goes to `HdrGate`, tagged, as in
/// `start`.
#[test]
#[ignore = "desktop"]
fn enc_hdr10_rotate_open_failure_poisons_hdr() {
    let _com = ComGuard::mta();
    fresh();
    if !engine::av1_10bit_available() {
        println!("SKIP: no AV1 10-bit encoder; the HDR10 rotation was not exercised");
        return;
    }
    let _activity = Activity::start();
    let (e, _) = build(
        CaptureFormat::Hdr10 {
            sdr_white_nits: white(),
        },
        false,
    );
    let d = dir("rotate-open");
    e.start(&d.join("a.mp4")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    engine::force_hdr10_open_failure(true);
    let r = e.rotate(&d.join("b.mp4"), Box::new(|_| {}));
    engine::force_hdr10_open_failure(false);
    match r {
        Err(RotateError::Failed(m)) => assert!(m.starts_with(HDR_POISON_TAG), "{m}"),
        Err(other) => panic!("{other}"),
        Ok(()) => panic!("the rotation opened a writer"),
    }
    assert!(engine::hdr_rejected());
    assert!(engine::av1_gate().allows(true));
    e.stop();
}

/// A degenerate size never reaches `HdrGate`: the 10-bit self-test is inconclusive.
#[test]
#[ignore = "desktop"]
fn enc_hdr10_self_test_tiny_size_is_inconclusive() {
    let _com = ComGuard::mta();
    fresh();
    for (w, h) in [(1, 720), (1280, 1), (0, 0)] {
        let a = engine::self_test_hdr10(w, h, 60, 70, HDR10_SELF_TEST_TIMEOUT, || {});
        assert_ne!(a, SelfTestAnswer::Failed, "{w}x{h}");
        assert!(!engine::hdr_rejected(), "{w}x{h}");
    }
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
    // 1080p: NVIDIA's AV1 MFT writes smaller AV1 that Media Foundation cannot read back
    // (`Av1Gate::try_claim_self_test`).
    let spec = |audio: bool| FixtureSpec {
        width: 1920,
        height: 1080,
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
    // Measured on this branch (no Task 11 patch): the saved HDR clip carries a colr box
    // in both cases, also when no input had one.
    assert!(
        has_colr(&saved.runs[1].path),
        "the HDR clip carries a colr box"
    );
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
