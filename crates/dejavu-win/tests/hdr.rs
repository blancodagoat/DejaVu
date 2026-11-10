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
