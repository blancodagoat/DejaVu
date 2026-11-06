//! Remembered window placement (`window.json`): read at the first open, written at the
//! end of every move or resize and on hide.
//!
//! Main thread only. Writes are debounced to one per 500 ms and go through a temp file
//! and a rename. Nothing is written at exit: the shell thread ends the process without
//! waiting for Slint, so the last move or hide is what is kept.

use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dejavu_core::log;
use dejavu_core::placement::{self, DEFAULT_SIZE, Placement};
use dejavu_win::paths;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromRect,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowPlacement, GetWindowRect, IsIconic, IsZoomed, MONITORINFOF_PRIMARY,
    SW_MAXIMIZE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    ShowWindow, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
};
use windows::core::BOOL;

/// The smallest client size, logical px (app.slint's min-width and min-height).
const MIN_CLIENT: (u32, u32) = (960, 600);
/// At most one write per this long.
const DEBOUNCE: Duration = Duration::from_millis(500);

/// Set by the exit: the hide that follows writes nothing.
static FROZEN: AtomicBool = AtomicBool::new(false);

/// The process is exiting: no more writes.
pub fn freeze() {
    FROZEN.store(true, Ordering::SeqCst);
}

struct State {
    /// What the file held at the first open, then what was last written. Volume and
    /// mute come from the player (`set_audio`).
    current: Placement,
    last_write: Option<Instant>,
    pending: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    /// A volume or mute write is scheduled.
    static AUDIO_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Reads `window.json` once; a missing or bad file is the default placement.
pub fn load() -> Placement {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(state) = s.as_ref() {
            return state.current.clone();
        }
        let current = std::fs::read_to_string(paths::window_state_path())
            .ok()
            .and_then(|text| placement::parse(&text))
            .unwrap_or_default();
        *s = Some(State {
            current: current.clone(),
            last_write: None,
            pending: false,
        });
        current
    })
}

/// Where the window should first appear, before it has an HWND to size: the saved
/// position, fitted to today's monitors. `None` without a saved position.
pub fn first_position() -> Option<(i32, i32)> {
    let saved = load();
    if !saved.has_position() {
        return None;
    }
    let fitted = placement::clamp(saved, &work_areas(), (0, 0));
    fitted.has_position().then_some((fitted.x, fitted.y))
}

/// Monitor work areas, `(left, top, right, bottom)`, the primary first.
pub fn work_areas() -> Vec<(i32, i32, i32, i32)> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
        let out = unsafe { &mut *(l.0 as *mut Vec<(bool, RECT)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
            out.push((info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcWork));
        }
        BOOL(1)
    }
    let mut found: Vec<(bool, RECT)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut found as isize));
    }
    // Stable: the primary moves to the front, the rest keep their order.
    found.sort_by_key(|(primary, _)| !primary);
    found
        .into_iter()
        .map(|(_, r)| (r.left, r.top, r.right, r.bottom))
        .collect()
}

/// The window frame outside the client, physical px: (width, height) to add to a
/// client size to get the window size.
fn frame_extra(h: HWND) -> (i32, i32) {
    let mut w = RECT::default();
    let mut c = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut w);
        let _ = GetClientRect(h, &mut c);
    }
    (
        (w.right - w.left) - (c.right - c.left),
        (w.bottom - w.top) - (c.bottom - c.top),
    )
}

fn scale_of(h: HWND) -> f64 {
    match unsafe { GetDpiForWindow(h) } {
        0 => 1.0,
        d => f64::from(d) / 96.0,
    }
}

/// A logical client size as a physical window size for `h`.
fn outer_size(h: HWND, (w, hgt): (u32, u32)) -> (u32, u32) {
    let s = scale_of(h);
    let (ex, ey) = frame_extra(h);
    (
        ((f64::from(w) * s).round() as i32 + ex).max(1) as u32,
        ((f64::from(hgt) * s).round() as i32 + ey).max(1) as u32,
    )
}

/// Puts the window where `window.json` says, fitted to today's monitors. Call after
/// the chrome is installed (the frame then has its final shape) and before the window
/// is brought forward.
pub fn apply(h: HWND, saved: &Placement) {
    let mut p = saved.clone();
    if !p.has_position() {
        // No saved rect: the default client size, centered on the primary work area.
        (p.w, p.h) = outer_size(h, DEFAULT_SIZE);
    }
    let fitted = placement::clamp(p, &work_areas(), outer_size(h, MIN_CLIENT));
    if !fitted.has_position() {
        return; // No monitors at all: leave the window where winit put it.
    }
    unsafe {
        // Move first: a monitor with another DPI rescales the window on arrival, and
        // the exact size goes on afterwards.
        let _ = SetWindowPos(
            h,
            None,
            fitted.x,
            fitted.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
        );
        let _ = SetWindowPos(
            h,
            None,
            fitted.x,
            fitted.y,
            fitted.w as i32,
            fitted.h as i32,
            SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
        );
        if fitted.maximized {
            let _ = ShowWindow(h, SW_MAXIMIZE);
        }
    }
}

/// The window's restored rect in screen coordinates and whether it is maximized.
fn read(h: HWND) -> Option<(RECT, bool)> {
    unsafe {
        let zoomed = IsZoomed(h).as_bool();
        if !zoomed && !IsIconic(h).as_bool() {
            let mut r = RECT::default();
            GetWindowRect(h, &mut r).ok()?;
            return Some((r, false));
        }
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        GetWindowPlacement(h, &mut wp).ok()?;
        let maximized = zoomed || (wp.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0;
        // rcNormalPosition is in workspace coordinates: relative to the work area of
        // the window's monitor, which differs from the screen when a taskbar sits on
        // the top or left edge.
        let mut r = wp.rcNormalPosition;
        let m = MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(m, &mut info).as_bool() {
            let dx = info.rcWork.left - info.rcMonitor.left;
            let dy = info.rcWork.top - info.rcMonitor.top;
            r.left += dx;
            r.right += dx;
            r.top += dy;
            r.bottom += dy;
        }
        Some((r, maximized))
    }
}

/// A move, a resize or a maximize/restore ended: write, at most once per 500 ms.
pub fn changed(hwnd: HWND) {
    let wait = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let state = s.as_mut()?;
        if state.pending {
            return None;
        }
        let since = state.last_write.map(|t| t.elapsed());
        match since {
            Some(d) if d < DEBOUNCE => {
                state.pending = true;
                Some(DEBOUNCE - d)
            }
            _ => Some(Duration::ZERO),
        }
    });
    let Some(wait) = wait else {
        return;
    };
    if wait.is_zero() {
        write_now(hwnd);
        return;
    }
    let raw = hwnd.0 as isize;
    slint::Timer::single_shot(wait, move || {
        STATE.with(|s| {
            if let Some(state) = s.borrow_mut().as_mut() {
                state.pending = false;
            }
        });
        write_now(HWND(raw as *mut _));
    });
}

/// The player's volume or mute changed: kept in `window.json`, written at most once
/// per 500 ms while a slider drags. The placement rides along unchanged.
pub fn set_audio(volume: f64, muted: bool) {
    let schedule = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let state = s.as_mut()?;
        state.current.volume = volume.clamp(0.0, 1.0);
        state.current.muted = muted;
        Some(!AUDIO_PENDING.with(|p| p.replace(true)))
    });
    if schedule == Some(true) {
        slint::Timer::single_shot(DEBOUNCE, || {
            AUDIO_PENDING.with(|p| p.set(false));
            if FROZEN.load(Ordering::SeqCst) {
                return;
            }
            let current = STATE.with(|s| s.borrow().as_ref().map(|st| st.current.clone()));
            if let Some(p) = current
                && let Err(e) = write_file(&paths::window_state_path(), &placement::to_json(&p))
            {
                log::write(&format!("window.json not written: {e}"));
            }
        });
    }
}

/// The window is being hidden: write now.
pub fn hidden(hwnd: HWND) {
    write_now(hwnd);
}

fn write_now(hwnd: HWND) {
    if FROZEN.load(Ordering::SeqCst) {
        return;
    }
    let Some((r, maximized)) = read(hwnd) else {
        return;
    };
    let next = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let state = s.as_mut()?;
        state.last_write = Some(Instant::now());
        state.current = Placement {
            x: r.left,
            y: r.top,
            w: (r.right - r.left).max(1) as u32,
            h: (r.bottom - r.top).max(1) as u32,
            maximized,
            ..state.current.clone()
        };
        Some(state.current.clone())
    });
    let Some(next) = next else {
        return;
    };
    if let Err(e) = write_file(&paths::window_state_path(), &placement::to_json(&next)) {
        log::write(&format!("window.json not written: {e}"));
    }
}

/// Temp file, then a rename over the old one.
fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_file_replaces_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("dejavu-placement-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("window.json");
        std::fs::write(&path, "old").unwrap();
        write_file(&path, "{ \"muted\": true }\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ \"muted\": true }\n"
        );
        assert!(!dir.join("window.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn work_areas_put_the_primary_first() {
        let areas = work_areas();
        if let Some(first) = areas.first() {
            // The primary monitor's origin is (0, 0); its work area holds that corner
            // unless a taskbar sits on the top or left edge.
            assert!(first.0 <= 200 && first.1 <= 200, "{areas:?}");
            assert!(first.2 > first.0 && first.3 > first.1, "{areas:?}");
        }
    }
}
