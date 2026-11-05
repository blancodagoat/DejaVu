//! Port of RecordingIndicator.cs: the tiny always-on-top mark in the corner that says
//! the buffer is rolling, red while buffering and grey while paused. Click-through,
//! never activated, and excluded from screen capture so it does not appear in saved
//! replays. Drawn with per-pixel alpha (deviation 7: no colour key, no fringe).

use std::cell::{Cell, RefCell};
use std::os::windows::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use dejavu_core::log;
use dejavu_core::ui::{
    DOT_BUFFERING, DOT_DIAMETER, DOT_PAUSED, dot_pixels, indicator_rect, scale, unblend,
};
use dejavu_win::paths;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, MAX_PATH, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GdiFlush, GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, SelectObject,
    SetStretchBltMode,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::ExtractAssociatedIconW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyWindow, DrawIconEx,
    GWLP_USERDATA, GetWindowLongPtrW, HICON, HWND_TOPMOST, IsWindowVisible, RegisterClassExW,
    SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowDisplayAffinity,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WM_DPICHANGED, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

/// The work area used when no monitor can be read.
const FALLBACK_WORK: (i32, i32, i32, i32) = (0, 0, 800, 600);

/// The indicator window and its state. Lives on the shell thread; dropping it destroys
/// the window and the icon.
pub struct Indicator {
    /// Boxed so the window's `GWLP_USERDATA` pointer stays put.
    state: Box<State>,
}

struct State {
    hwnd: Cell<isize>,
    buffering: Cell<bool>,
    use_icon: Cell<bool>,
    /// The exe's associated icon, 0 until extracted.
    icon: Cell<isize>,
    /// GDI device name of the display being captured; `None` follows the primary.
    target: RefCell<Option<String>>,
}

impl Indicator {
    /// Creates the hidden indicator window. Buffering starts true (1.4 parity: red before
    /// the buffer starts). A window that cannot be created leaves an indicator that does
    /// nothing.
    pub fn new() -> Indicator {
        let state = Box::new(State {
            hwnd: Cell::new(0),
            buffering: Cell::new(true),
            use_icon: Cell::new(false),
            icon: Cell::new(0),
            target: RefCell::new(None),
        });
        match create_window() {
            Ok(hwnd) => unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*state as *const State as isize);
                // Best effort: before Windows 10 2004 the mark simply shows in recordings.
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                state.hwnd.set(hwnd.0 as isize);
            },
            Err(e) => log::write(&format!("indicator window failed: {e}")),
        }
        state.relayout();
        Indicator { state }
    }

    /// Moves the indicator to the display with this GDI device name; `None` follows the
    /// primary.
    pub fn set_target_device(&self, device: Option<String>) {
        *self.state.target.borrow_mut() = device;
        self.state.relayout();
    }

    pub fn buffering(&self) -> bool {
        self.state.buffering.get()
    }

    pub fn set_buffering(&self, buffering: bool) {
        self.state.buffering.set(buffering);
        self.state.relayout();
    }

    /// Draw the app icon instead of the red dot while buffering. Paused always shows the
    /// dot. Without an icon to extract, icon mode stays off; a later call tries again.
    pub fn set_use_icon(&self, use_icon: bool) {
        let s = &self.state;
        if use_icon && s.icon.get() == 0 {
            s.icon.set(extract_icon());
        }
        s.use_icon.set(use_icon && s.icon.get() != 0);
        s.relayout();
    }

    /// Shows it without activating. Lays out first: a hidden window can miss a DPI change.
    pub fn show(&self) {
        self.state.relayout();
        if let Some(hwnd) = self.state.hwnd() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    pub fn hide(&self) {
        if let Some(hwnd) = self.state.hwnd() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    /// Fullscreen games reassert their own topmost above the mark; this nudges it back
    /// up the band. Cheap enough for the 5 s pulse.
    pub fn reassert_topmost(&self) {
        if let Some(hwnd) = self.state.hwnd() {
            unsafe {
                if IsWindowVisible(hwnd).as_bool() {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }

    /// Re-reads the target's work area and DPI and redraws: display, work-area and DPI
    /// changes all come through here.
    pub fn relayout(&self) {
        self.state.relayout();
    }

    #[cfg(test)]
    fn hwnd(&self) -> Option<HWND> {
        self.state.hwnd()
    }

    #[cfg(test)]
    fn uses_icon(&self) -> bool {
        self.state.use_icon.get()
    }
}

impl Drop for Indicator {
    fn drop(&mut self) {
        let s = &self.state;
        if let Some(hwnd) = s.hwnd() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
            }
            s.hwnd.set(0);
        }
        let icon = s.icon.replace(0);
        if icon != 0 {
            unsafe {
                let _ = DestroyIcon(HICON(icon as *mut _));
            }
        }
    }
}

impl State {
    fn hwnd(&self) -> Option<HWND> {
        let h = self.hwnd.get();
        (h != 0).then_some(HWND(h as *mut _))
    }

    /// Places and paints in one `UpdateLayeredWindow`. No borrow is held across it: a
    /// move to a monitor with another DPI sends `WM_DPICHANGED`, which lays out again.
    fn relayout(&self) {
        let Some(hwnd) = self.hwnd() else { return };
        let target = self.target.borrow().clone();
        let (work, dpi) = target_area(target.as_deref(), hwnd);
        let use_icon = self.use_icon.get();
        let (x, y, size) = indicator_rect(work, dpi, use_icon);
        if size <= 0 {
            return;
        }
        let buffering = self.buffering.get();
        let icon = self.icon.get();
        let pixels = (use_icon && buffering && icon != 0)
            .then(|| icon_pixels(HICON(icon as *mut _), size))
            .flatten()
            .unwrap_or_else(|| {
                let colour = if buffering { DOT_BUFFERING } else { DOT_PAUSED };
                dot_pixels(size as u32, scale(DOT_DIAMETER, dpi) as u32, colour)
            });
        present(hwnd, (x, y), size, &pixels);
    }
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = w!("DejaVu.Indicator");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        };
        // A zero atom when the class already exists is fine: CreateWindowExW reports any
        // real failure.
        RegisterClassExW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST,
            class,
            // Untitled like 1.4's Form: native::list_windows skips untitled windows, so
            // the mark never shows up in Capture > Windows.
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

/// No panic may unwind out of a WndProc; a caught one is already logged by the hook.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DPICHANGED {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // Set while the owning Indicator is alive; cleared before the window goes.
            let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const State;
            if let Some(state) = unsafe { state.as_ref() } {
                state.relayout();
            }
        }));
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The work area and DPI of the monitor whose device name is `target` (case-sensitive,
/// as 1.4's `Screen.DeviceName ==`), else the primary's; with neither, 800×600 at the
/// window's DPI. `rcWork` already excludes the taskbar.
fn target_area(target: Option<&str>, hwnd: HWND) -> ((i32, i32, i32, i32), u32) {
    let monitor = target
        .and_then(find_monitor)
        .unwrap_or_else(|| unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) });
    let work = monitor_info(monitor).map(|(_, work)| work);
    let mut dpi = (0u32, 0u32);
    let monitor_dpi = work.is_some()
        && unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi.0, &mut dpi.1) }.is_ok()
        && dpi.0 != 0;
    let dpi = if monitor_dpi {
        dpi.0
    } else {
        match unsafe { GetDpiForWindow(hwnd) } {
            0 => 96,
            d => d,
        }
    };
    (work.unwrap_or(FALLBACK_WORK), dpi)
}

fn monitor_info(m: HMONITOR) -> Option<(String, (i32, i32, i32, i32))> {
    if m.is_invalid() {
        return None;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(m, &mut info as *mut _ as *mut MONITORINFO) }.as_bool() {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let device = String::from_utf16_lossy(&info.szDevice[..len]);
    let RECT {
        left,
        top,
        right,
        bottom,
    } = info.monitorInfo.rcWork;
    Some((device, (left, top, right, bottom)))
}

unsafe extern "system" fn visit(
    m: HMONITOR,
    _: HDC,
    _: *mut RECT,
    l: LPARAM,
) -> windows::core::BOOL {
    let monitors = unsafe { &mut *(l.0 as *mut Vec<HMONITOR>) };
    monitors.push(m);
    true.into()
}

fn find_monitor(device: &str) -> Option<HMONITOR> {
    let mut monitors: Vec<HMONITOR> = Vec::new();
    let l = LPARAM(&mut monitors as *mut _ as isize);
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(visit), l) };
    monitors
        .into_iter()
        .find(|&m| monitor_info(m).is_some_and(|(d, _)| d == device))
}

/// The exe's associated icon (`Icon.ExtractAssociatedIcon(exe)`), or 0.
fn extract_icon() -> isize {
    let path: Vec<u16> = paths::exe_path().as_os_str().encode_wide().collect();
    // ExtractAssociatedIconW reads and may rewrite a MAX_PATH buffer.
    if path.len() >= MAX_PATH as usize {
        return 0;
    }
    let mut buf = [0u16; MAX_PATH as usize];
    buf[..path.len()].copy_from_slice(&path);
    let mut index = 0u16;
    unsafe {
        // The binding types the buffer as 128 units; the call itself takes a MAX_PATH
        // buffer, which this is.
        let narrowed = &mut *(buf.as_mut_ptr() as *mut [u16; 128]);
        let icon = ExtractAssociatedIconW(None, narrowed, &mut index);
        icon.0 as isize
    }
}

/// A 32 bpp top-down DIB section selected into a memory DC.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    len: usize,
}

impl Canvas {
    fn new(size: i32) -> Option<Canvas> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap.into());
            Some(Canvas {
                dc,
                bitmap,
                old,
                bits: bits as *mut u32,
                len: (size * size) as usize,
            })
        }
    }

    fn pixels(&mut self) -> &mut [u32] {
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, self.len)
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// The icon drawn at `size` as premultiplied BGRA. `DrawIconEx` stretches it as 1.4's
/// `DrawIcon(icon, rect)` did; drawing over black and over white recovers its alpha.
fn icon_pixels(icon: HICON, size: i32) -> Option<Vec<u32>> {
    let mut canvas = Canvas::new(size)?;
    let mut draw = |fill: u32| -> Option<Vec<u32>> {
        canvas.pixels().fill(fill);
        unsafe {
            SetStretchBltMode(canvas.dc, HALFTONE);
            DrawIconEx(canvas.dc, 0, 0, icon, size, size, 0, None, DI_NORMAL).ok()?;
        }
        Some(canvas.pixels().to_vec())
    };
    let black = draw(0xFF00_0000)?;
    let white = draw(0xFFFF_FFFF)?;
    Some(unblend(&black, &white))
}

/// Positions, sizes and paints the layered window from premultiplied BGRA pixels.
fn present(hwnd: HWND, at: (i32, i32), size: i32, pixels: &[u32]) {
    let Some(mut canvas) = Canvas::new(size) else {
        return;
    };
    canvas.pixels().copy_from_slice(pixels);
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let dst = POINT { x: at.0, y: at.1 };
    let src = POINT::default();
    let extent = SIZE { cx: size, cy: size };
    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&dst),
            Some(&extent),
            Some(canvas.dc),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect,
        GetWindowTextLengthW,
    };

    fn rect(hwnd: HWND) -> RECT {
        let mut r = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut r) }.unwrap();
        r
    }

    #[test]
    #[ignore = "desktop"]
    fn creates_a_hidden_click_through_window_in_the_primary_corner() {
        let ind = Indicator::new();
        let hwnd = ind.hwnd().expect("indicator window");
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let want = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
            assert_eq!(ex & want.0, want.0);
            assert_eq!(ex & WS_EX_TOPMOST.0, WS_EX_TOPMOST.0);
            assert_eq!(
                GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_POPUP.0,
                WS_POPUP.0
            );
            assert!(!IsWindowVisible(hwnd).as_bool());
            let mut affinity = 0u32;
            GetWindowDisplayAffinity(hwnd, &mut affinity).unwrap();
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
        }
        assert!(ind.buffering());

        let (work, dpi) = target_area(None, hwnd);
        let (x, y, size) = indicator_rect(work, dpi, false);
        let r = rect(hwnd);
        assert_eq!(
            (r.left, r.top, r.right - r.left, r.bottom - r.top),
            (x, y, size, size)
        );

        // An unknown device follows the primary; device names match case-sensitively.
        ind.set_target_device(Some("\\\\.\\NOPE".into()));
        assert_eq!(rect(hwnd).left, x);
        if let Some((device, _)) =
            monitor_info(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) })
        {
            assert!(find_monitor(&device).is_some());
            assert!(find_monitor(&device.to_lowercase()).is_none());
        }

        // Icon mode grows the window to the icon size, then back.
        // A test exe has no icon of its own; the shell still associates the stock one.
        ind.set_use_icon(true);
        assert!(ind.uses_icon(), "no associated icon");
        {
            let (_, _, icon_size) = indicator_rect(work, dpi, true);
            assert_eq!(rect(hwnd).right - rect(hwnd).left, icon_size);
            let px = icon_pixels(HICON(ind.state.icon.get() as *mut _), icon_size).unwrap();
            assert!(px.iter().any(|p| p >> 24 != 0), "icon drew nothing");
            // The alpha came back: the icon is not a filled square.
            assert!(
                px.iter().any(|p| p >> 24 == 0),
                "icon lost its transparency"
            );
        }
        ind.set_buffering(false);
        assert!(!ind.buffering());
        ind.set_use_icon(false);
        assert_eq!(rect(hwnd).right - rect(hwnd).left, size);
        // Hidden: reasserting topmost does nothing and must not show it.
        ind.reassert_topmost();
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());

        // Untitled, as 1.4's Form was: shown and topmost, it must stay out of the
        // Capture > Windows list, which skips untitled windows.
        assert_eq!(unsafe { GetWindowTextLengthW(hwnd) }, 0);
        ind.show();
        assert!(unsafe { IsWindowVisible(hwnd) }.as_bool());
        assert!(
            !dejavu_win::native::list_windows(usize::MAX)
                .iter()
                .any(|&(h, _)| h == hwnd.0 as isize),
            "indicator listed as a capture window"
        );
        ind.hide();
        drop(ind);
        assert!(
            !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
        );
    }
}
