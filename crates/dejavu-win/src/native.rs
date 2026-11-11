//! Process, foreground-app, display and window queries (`Native.cs`, `SourceApp.Resolve`,
//! `ReplayBuffer.ResolveAudioPid`/`FindExcludePid`). Window and monitor handles cross
//! this API as `isize`.

use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use dejavu_core::naming::{UNKNOWN, sanitise};
use dejavu_core::procs::pick_exclude_pid;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS,
    EnumDisplayDevicesW, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, Owned, PCWSTR, PWSTR};

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

fn strip_exe(name: String) -> String {
    match name.len().checked_sub(4) {
        Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".exe") => {
            name[..i].to_owned()
        }
        _ => name,
    }
}

/// `(pid, exe name without .exe)` from a Toolhelp snapshot. Needs no process handle,
/// so protected and anti-cheat games still resolve.
fn snapshot() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while ok {
        out.push((entry.th32ProcessID, strip_exe(wide(&entry.szExeFile))));
        ok = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snap) };
    out
}

/// Every running process as `(pid, parent pid, name without .exe)`, for
/// `procs::excluded_tree` and `procs::pid_tree`; `None` when the snapshot fails, so a
/// caller keeping Discord out can fail closed.
pub fn process_rows() -> Option<Vec<(u32, u32, String)>> {
    let mut rows = Vec::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return None;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while ok {
        rows.push((
            entry.th32ProcessID,
            entry.th32ParentProcessID,
            strip_exe(wide(&entry.szExeFile)),
        ));
        ok = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snap) };
    (!rows.is_empty()).then_some(rows)
}

fn start_time(pid: u32) -> Option<u64> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let (mut c, mut e, mut k, mut u) = Default::default();
    let r = unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) };
    let _ = unsafe { CloseHandle(h) };
    r.ok().map(|()| {
        let FILETIME {
            dwLowDateTime: lo,
            dwHighDateTime: hi,
        } = c;
        (hi as u64) << 32 | lo as u64
    })
}

/// Exe name without `.exe`; `None` if the pid is not running.
pub fn process_name(pid: u32) -> Option<String> {
    snapshot().into_iter().find(|p| p.0 == pid).map(|p| p.1)
}

/// The full path of the process's exe, or `None` when it cannot be read.
///
/// This is the one query that opens a handle to a game (names come from a Toolhelp
/// snapshot): `PROCESS_QUERY_LIMITED_INFORMATION` only, held for this call alone.
/// Anti-cheat drivers often deny or strip that right; any failure is `None`, with no
/// retry, and the caller falls back to the process-name key.
pub fn process_image_path(pid: u32) -> Option<PathBuf> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    // Closed on every path out of this function.
    let h = unsafe { Owned::new(h) };
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(*h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    }
    .ok()?;
    let len = (len as usize).min(buf.len());
    (len > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len])))
}

/// Every process as `(pid, name without .exe, creation FILETIME)`.
pub fn process_list() -> Vec<(u32, String, Option<u64>)> {
    snapshot()
        .into_iter()
        .map(|(pid, name)| (pid, name, start_time(pid)))
        .collect()
}

fn window_pid(h: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

/// Sanitised name of the foreground window's process; `unknown` on any failure.
/// Must run first in a hotkey handler, before any overlay takes the foreground.
pub fn foreground_app() -> String {
    app_name(foreground_pid())
}

/// The foreground window's pid, 0 when there is none. Cheap (no snapshot), so a hotkey
/// handler can capture it on its critical path and resolve the name with [`app_name`]
/// on a worker.
pub fn foreground_pid() -> u32 {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        return 0;
    }
    window_pid(h)
}

/// Sanitised process name of `pid` (a Toolhelp snapshot); `unknown` for 0 or a pid that
/// is no longer running.
pub fn app_name(pid: u32) -> String {
    match pid {
        0 => UNKNOWN.into(),
        pid => sanitise(process_name(pid).as_deref()),
    }
}

unsafe extern "system" fn visit_hwnd(h: HWND, l: LPARAM) -> BOOL {
    let visit = unsafe { &mut *(l.0 as *mut &mut dyn FnMut(HWND) -> bool) };
    visit(h).into()
}

/// Walks windows until `visit` returns false; children of `parent`, or top-level.
fn enum_windows(parent: Option<HWND>, mut visit: impl FnMut(HWND) -> bool) {
    let mut dyn_visit: &mut dyn FnMut(HWND) -> bool = &mut visit;
    let l = LPARAM(&mut dyn_visit as *mut _ as isize);
    unsafe {
        match parent {
            Some(p) => {
                let _ = EnumChildWindows(Some(p), Some(visit_hwnd), l);
            }
            None => {
                let _ = EnumWindows(Some(visit_hwnd), l);
            }
        }
    }
}

/// The pid whose process tree renders the window's audio. UWP windows belong to
/// ApplicationFrameHost; the real app owns a child window.
pub fn resolve_audio_pid(window: isize) -> u32 {
    let h = hwnd(window);
    let host = window_pid(h);
    let mut pid = host;
    if process_name(host).as_deref() == Some("ApplicationFrameHost") {
        enum_windows(Some(h), |child| match window_pid(child) {
            0 => true,
            p if p == host => true,
            p => {
                pid = p;
                false
            }
        });
    }
    pid
}

/// Oldest process of the first configured name that is running; 0 if none.
///
/// 1.x's single exclude pid. No 2.0 route calls it: track 1 leaves out a set of trees
/// planned by `audio_route::plan_track_one`, and one pid picked here would ignore the
/// sum route and every second client. It stays only for its parity test in
/// `tests/native.rs` and goes with that test.
#[doc(hidden)]
pub fn find_exclude_pid(names: &[String]) -> u32 {
    pick_exclude_pid(names, &process_list())
}

pub fn primary_monitor() -> isize {
    unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) }.0 as isize
}

fn monitor_device(m: HMONITOR) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(m, &mut info as *mut _ as *mut MONITORINFO) }
        .as_bool()
        .then(|| wide(&info.szDevice))
}

unsafe extern "system" fn visit_monitor(m: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
    let visit = unsafe { &mut *(l.0 as *mut &mut dyn FnMut(HMONITOR) -> bool) };
    visit(m).into()
}

/// The HMONITOR currently backing a GDI device name (`\\.\DISPLAY1`), or 0 if unplugged.
pub fn monitor_from_device_name(device: &str) -> isize {
    let mut found = 0;
    let mut visit = |m: HMONITOR| match monitor_device(m) {
        Some(d) if d.to_lowercase() == device.to_lowercase() => {
            found = m.0 as isize;
            false
        }
        _ => true,
    };
    let mut dyn_visit: &mut dyn FnMut(HMONITOR) -> bool = &mut visit;
    let l = LPARAM(&mut dyn_visit as *mut _ as isize);
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(visit_monitor), l) };
    found
}

/// GDI device name of the monitor hosting a window; `None` for no window.
pub fn window_display_device(window: isize) -> Option<String> {
    if window == 0 {
        return None;
    }
    let m = unsafe { MonitorFromWindow(hwnd(window), MONITOR_DEFAULTTONEAREST) };
    if m.is_invalid() {
        return None;
    }
    monitor_device(m)
}

pub fn foreground_display_device() -> Option<String> {
    window_display_device(unsafe { GetForegroundWindow() }.0 as isize)
}

fn display_device(parent: Option<&[u16]>, i: u32) -> Option<DISPLAY_DEVICEW> {
    let mut d = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    let name = parent.map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr()));
    unsafe { EnumDisplayDevicesW(name, i, &mut d, 0) }
        .as_bool()
        .then_some(d)
}

/// Attached displays as `(friendly monitor name, GDI device name)`.
pub fn list_displays() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for i in 0.. {
        let Some(adapter) = display_device(None, i) else {
            break;
        };
        if adapter.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == Default::default() {
            continue;
        }
        let friendly = display_device(Some(&adapter.DeviceName), 0)
            .map_or_else(|| wide(&adapter.DeviceString), |m| wide(&m.DeviceString));
        out.push((friendly, wide(&adapter.DeviceName)));
    }
    out
}

/// Visible, titled, non-minimised top-level windows for the capture picker, first `max`.
/// DejaVu's own windows are left out: DejaVu is never the game, so neither the capture
/// picker nor app audio (which resolves its pid from the picked window) can pick it.
pub fn list_windows(max: usize) -> Vec<(isize, String)> {
    let mut out = Vec::new();
    let mut buf = [0u16; 256];
    let own = std::process::id();
    enum_windows(None, |h| {
        if out.len() >= max {
            return false;
        }
        if unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() } && window_pid(h) != own
        {
            let n = unsafe { GetWindowTextW(h, &mut buf) };
            if n > 0 {
                out.push((h.0 as isize, String::from_utf16_lossy(&buf[..n as usize])));
            }
        }
        true
    });
    out
}

pub fn is_window(window: isize) -> bool {
    unsafe { IsWindow(Some(hwnd(window))) }.as_bool()
}

/// The highest refresh rate any display is currently running at, never below 60.
pub fn max_display_refresh() -> u32 {
    let mut max = 60;
    for i in 0.. {
        let Some(device) = display_device(None, i) else {
            break;
        };
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(device.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
        };
        if ok.as_bool() && mode.dmDisplayFrequency > max {
            max = mode.dmDisplayFrequency;
        }
    }
    max
}
