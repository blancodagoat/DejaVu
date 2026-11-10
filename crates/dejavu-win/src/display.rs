//! Display HDR state (stage 4, HDR lane). Read-only: nothing here changes a display
//! setting. `advanced_color` maps an `HMONITOR` to its active path and reads the
//! advanced colour state; a WCG display (Auto Color Management) is never HDR.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dejavu_core::hdr_math::{AdvancedColor, ColorMode, mode_from_v1, mode_from_v2};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LUID};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};

use crate::com::lock;

/// How long a monitor's colour state is reused before the display config is walked again.
pub const ADVANCED_COLOR_TTL: Duration = Duration::from_secs(2);

/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` (type 9).
#[repr(C)]
struct ColorInfo {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    encoding: i32,
    bits: u32,
}

/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2` (type 15), absent from the bindings.
/// `value` bit 4 is `highDynamicRangeSupported`, bit 5 `highDynamicRangeUserEnabled`.
#[repr(C)]
struct ColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    encoding: i32,
    bits: u32,
    mode: i32,
}

#[repr(C)]
struct WhiteLevel {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    level: u32,
}

fn header<T>(kind: i32, luid: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(kind),
        size: std::mem::size_of::<T>() as u32,
        adapterId: luid,
        id,
    }
}

fn wide(s: &[u16]) -> String {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..n])
}

fn paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    let (mut np, mut nm) = (0u32, 0u32);
    let r = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) };
    if r != ERROR_SUCCESS {
        return None;
    }
    let mut p = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
    let mut m = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
    let r = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            p.as_mut_ptr(),
            &mut nm,
            m.as_mut_ptr(),
            None,
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    p.truncate(np as usize);
    Some(p)
}

fn source_name(p: &DISPLAYCONFIG_PATH_INFO) -> String {
    let mut n = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME.0,
            p.sourceInfo.adapterId,
            p.sourceInfo.id,
        ),
        ..Default::default()
    };
    unsafe { DisplayConfigGetDeviceInfo(&mut n.header) };
    wide(&n.viewGdiDeviceName)
}

fn gdi_name(monitor: isize) -> Option<String> {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(HMONITOR(monitor as *mut _), &mut mi.monitorInfo) };
    ok.as_bool().then(|| wide(&mi.szDevice))
}

/// HMONITOR -> szDevice -> the active path with that GDI name -> its target.
fn target_of(monitor: isize) -> Option<(LUID, u32)> {
    let name = gdi_name(monitor)?;
    paths()?
        .into_iter()
        .find(|p| source_name(p) == name)
        .map(|p| (p.targetInfo.adapterId, p.targetInfo.id))
}

/// Reads a monitor's mode and SDR white level; any failure is SDR at 80 nits.
fn read(monitor: isize) -> (ColorMode, AdvancedColor) {
    let Some((luid, id)) = target_of(monitor) else {
        return (ColorMode::Sdr, AdvancedColor::SDR);
    };
    let mut c2 = ColorInfo2 {
        header: header::<ColorInfo2>(15, luid, id),
        value: 0,
        encoding: 0,
        bits: 0,
        mode: -1,
    };
    let r2 = unsafe { DisplayConfigGetDeviceInfo(&mut c2.header) };
    let mode = if r2 == 0 && c2.mode >= 0 {
        mode_from_v2(c2.mode as u32)
    } else {
        let mut c1 = ColorInfo {
            header: header::<ColorInfo>(9, luid, id),
            value: 0,
            encoding: 0,
            bits: 0,
        };
        let r1 = unsafe { DisplayConfigGetDeviceInfo(&mut c1.header) };
        if r1 == 0 {
            mode_from_v1(c1.value)
        } else {
            ColorMode::Sdr
        }
    };
    let mut wl = WhiteLevel {
        header: header::<WhiteLevel>(11, luid, id),
        level: 0,
    };
    let rw = unsafe { DisplayConfigGetDeviceInfo(&mut wl.header) };
    let nits = if rw == 0 && wl.level > 0 {
        wl.level as f32 / 1000.0 * 80.0
    } else {
        80.0
    };
    (
        mode,
        AdvancedColor {
            hdr_on: mode == ColorMode::Hdr,
            sdr_white_nits: nits,
        },
    )
}

type CacheEntry = (Instant, ColorMode, AdvancedColor);
static CACHE: Mutex<Option<HashMap<isize, CacheEntry>>> = Mutex::new(None);

fn cached(monitor: isize) -> (ColorMode, AdvancedColor) {
    let hit = lock(&CACHE).as_ref().and_then(|c| c.get(&monitor).copied());
    if let Some((at, m, c)) = hit
        && at.elapsed() < ADVANCED_COLOR_TTL
    {
        return (m, c);
    }
    // The display config walk runs outside the lock; two racing callers both walk once.
    let (m, c) = read(monitor);
    lock(&CACHE)
        .get_or_insert_with(HashMap::new)
        .insert(monitor, (Instant::now(), m, c));
    (m, c)
}

/// The display's advanced colour state: HDR only when its mode is `Hdr` (never WCG),
/// and its SDR white level. Any failure gives `AdvancedColor::SDR`. Cached per monitor
/// for `ADVANCED_COLOR_TTL`.
pub fn advanced_color(monitor: isize) -> AdvancedColor {
    cached(monitor).1
}

/// The monitor's colour mode, for tests and the log.
pub fn color_mode(monitor: isize) -> ColorMode {
    cached(monitor).0
}

/// The monitor a window is on (the nearest one when it is on none).
pub fn monitor_of_window(hwnd: isize) -> isize {
    unsafe { MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST) }.0 as isize
}
