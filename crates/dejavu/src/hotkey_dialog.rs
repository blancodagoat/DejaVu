//! The one dialog in the app: click the field, press the new save-hotkey combination
//! (port of HotkeyDialog.cs, HotkeyBox.cs, `TrayContext.ShowHotkeyDialog` and the
//! palette and font parts of Theme.cs). A successful registration applies at once; a
//! refused key reverts on the spot. The screenshot hotkey (2.0) opens the same dialog.
//!
//! Everything here runs on the shell thread: both windows belong to it, and the state
//! below is thread-local.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::OnceLock;

use dejavu_core::hotkey::HotkeyBinding;
use dejavu_core::log;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    DeleteObject, DrawTextW, EndPaint, EnumFontFamiliesExW, FF_DONTCARE, FW_NORMAL, FillRect,
    FrameRect, GetDC, GetMonitorInfoW, HBRUSH, HDC, HGDIOBJ, InvalidateRect, LOGFONTW,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    VK_SNAPSHOT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DLGC_WANTALLKEYS, DefWindowProcW, DestroyIcon, DestroyWindow, GetClientRect,
    GetCursorPos, GetWindowRect, HICON, ICON_BIG, ICON_SMALL, IDC_HAND, IsWindow, LoadCursorW,
    RegisterClassExW, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetWindowPos, ShowWindow, WA_INACTIVE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CLOSE,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETDLGCODE, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_NCDESTROY, WM_PAINT, WM_SETFOCUS, WM_SETICON, WM_SYSCHAR, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_EX_CONTROLPARENT,
    WS_EX_DLGMODALFRAME, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::theme;
use crate::ui::{self, App};

/// Theme.cs, as `COLORREF` (0x00BBGGRR).
const fn rgb(hex: u32) -> COLORREF {
    COLORREF(((hex & 0xFF) << 16) | (hex & 0xFF00) | ((hex >> 16) & 0xFF))
}
const BACKGROUND: COLORREF = rgb(0x12100e);
const TEXT: COLORREF = rgb(0xf2ece2);
const ACCENT: COLORREF = rgb(0xe0913f);
const DIM: COLORREF = rgb(0x8b837a);
const FIELD: COLORREF = rgb(0x1c1916);
const FIELD_HOVER: COLORREF = rgb(0x26211b);
const BORDER: COLORREF = rgb(0x2a251f);

/// Client size and layout at 96 dpi (HotkeyDialog.cs).
const CLIENT: (i32, i32) = (320, 108);
const FIELD_RECT: (i32, i32, i32, i32) = (16, 16, 288, 32);
const HINT_RECT: (i32, i32, i32, i32) = (16, 58, 288, 40);
const HINT: &str = "Click the field, press the new combination. Esc cancels.";
const ARMED_TEXT: &str = "Press a key\u{2026}";
/// Font sizes in tenths of a point.
const FIELD_PT10: i32 = 95;
const HINT_PT10: i32 = 85;

const DIALOG_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_CLIPCHILDREN.0);
const DIALOG_EX_STYLE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_DLGMODALFRAME.0 | WS_EX_CONTROLPARENT.0);

/// What the dialog drives: the app's save hotkey (`ShowHotkeyDialog`'s two callbacks),
/// or its screenshot hotkey.
trait Host {
    /// `None`: the hotkey is off (the screenshot hotkey only).
    fn binding(&self) -> Option<HotkeyBinding>;
    fn title(&self) -> &'static str {
        "Save hotkey"
    }
    /// `RecordingChanged`: true releases both registrations, so either combination
    /// records (and the other hotkey's is refused) instead of firing; false registers
    /// them again.
    fn suspend(&self, armed: bool);
    /// `Recorded`: false when Windows refused the candidate, or it is the other
    /// hotkey's combination (the field reverts).
    fn rebind(&self, candidate: HotkeyBinding) -> bool;
}

impl Host for App {
    fn binding(&self) -> Option<HotkeyBinding> {
        Some(self.save_hotkey())
    }

    fn suspend(&self, armed: bool) {
        self.suspend_hotkey(armed);
        self.suspend_screenshot_hotkey(armed);
    }

    fn rebind(&self, candidate: HotkeyBinding) -> bool {
        App::rebind(self, candidate)
    }
}

/// The screenshot hotkey's side of the dialog.
struct Screenshot(App);

impl Host for Screenshot {
    fn binding(&self) -> Option<HotkeyBinding> {
        self.0.screenshot_hotkey()
    }

    fn title(&self) -> &'static str {
        "Screenshot hotkey"
    }

    fn suspend(&self, armed: bool) {
        self.0.suspend_screenshot_hotkey(armed);
        self.0.suspend_hotkey(armed);
    }

    fn rebind(&self, candidate: HotkeyBinding) -> bool {
        self.0.rebind_screenshot(Some(candidate)).is_ok()
    }
}

/// The open dialog. Handles are `isize`: `HWND`, `HFONT` and `HICON` are not `Send`.
struct Dialog {
    host: Rc<dyn Host>,
    hwnd: isize,
    field: isize,
    binding: Option<HotkeyBinding>,
    /// HotkeyBox `recording`.
    armed: bool,
    dpi: u32,
    field_font: isize,
    hint_font: isize,
    icon: isize,
}

thread_local! {
    static DIALOG: RefCell<Option<Dialog>> = const { RefCell::new(None) };
}

/// `ShowHotkeyDialog`: a singleton; a second open activates the one already showing.
/// With an `owner` window the dialog is owned by it and centered on it; without one it
/// is owned by the hidden shell window and centered on the screen under the cursor.
pub fn show_owned(app: &App, owner: Option<isize>) {
    show(Rc::new(app.clone()), owner);
}

/// `show_owned` for the screenshot hotkey.
pub fn show_screenshot_owned(app: &App, owner: Option<isize>) {
    show(Rc::new(Screenshot(app.clone())), owner);
}

fn show(host: Rc<dyn Host>, owner: Option<isize>) {
    let existing = DIALOG.with(|d| d.borrow().as_ref().map(|d| d.hwnd));
    if let Some(hwnd) = existing {
        let hwnd = HWND(hwnd as *mut _);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            return;
        }
        DIALOG.with(|d| d.borrow_mut().take());
    }
    let owner = owner
        .map(|h| HWND(h as *mut _))
        .filter(|&h| unsafe { IsWindow(Some(h)) }.as_bool());
    if let Err(e) = create(host, owner) {
        log::write(&format!("hotkey dialog failed: {e}"));
    }
}

/// The top-left that centers a `w`x`h` window on `over`, kept inside `work` (a dialog
/// over a window half off the screen still opens fully on it).
fn center_in(over: RECT, work: RECT, w: i32, h: i32) -> (i32, i32) {
    let x = over.left + (over.right - over.left - w) / 2;
    let y = over.top + (over.bottom - over.top - h) / 2;
    let x = x.min(work.right - w).max(work.left);
    let y = y.min(work.bottom - h).max(work.top);
    (x, y)
}

fn create(host: Rc<dyn Host>, owner: Option<HWND>) -> windows::core::Result<()> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        register_classes(instance);

        // Over the owner window, else CenterScreen: the work area of the display under
        // the cursor. Either way at that display's DPI.
        let owner_rect = owner.and_then(|o| {
            let mut r = RECT::default();
            GetWindowRect(o, &mut r).is_ok().then_some(r)
        });
        let monitor = match (owner, owner_rect) {
            (Some(o), Some(_)) => MonitorFromWindow(o, MONITOR_DEFAULTTONEAREST),
            _ => {
                let mut cursor = POINT::default();
                let _ = GetCursorPos(&mut cursor);
                MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
            }
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut dpi, mut dpi_y) = (96, 96);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() || dpi == 0 {
            dpi = 96;
        }
        let (w, h) = window_size(dpi);
        let work = info.rcWork;
        let (x, y) = center_in(owner_rect.unwrap_or(work), work, w, h);

        // Owned by the window it opened from, else the hidden shell window: no taskbar
        // button either way (ShowInTaskbar = false).
        let hwnd = CreateWindowExW(
            DIALOG_EX_STYLE,
            w!("DejaVu.HotkeyDialog"),
            &HSTRING::from(host.title()),
            DIALOG_STYLE,
            x,
            y,
            w,
            h,
            owner.or_else(ui::shell_hwnd),
            None,
            Some(instance),
            None,
        )?;
        // Before it is first shown: the dialog never reaches a clip or a share (owner, 2026-11-11).
        crate::window::keep_out_of_clips(hwnd);
        dark_title_bar(hwnd);

        // The window may have landed at another DPI than the monitor reported.
        let actual = GetDpiForWindow(hwnd);
        if actual != 0 && actual != dpi {
            dpi = actual;
            let (w, h) = window_size(dpi);
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }

        let icon = theme::window_icon();
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(icon.0 as isize)),
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(icon.0 as isize)),
        );

        let (fx, fy, fw, fh) = scale_rect(FIELD_RECT, dpi);
        let field = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("DejaVu.HotkeyBox"),
            PCWSTR::null(),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0),
            fx,
            fy,
            fw,
            fh,
            Some(hwnd),
            None,
            Some(instance),
            None,
        ) {
            Ok(f) => f,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let _ = DestroyIcon(icon);
                return Err(e);
            }
        };

        DIALOG.with(|d| {
            *d.borrow_mut() = Some(Dialog {
                binding: host.binding(),
                host,
                hwnd: hwnd.0 as isize,
                field: field.0 as isize,
                armed: false,
                dpi,
                field_font: make_font(FIELD_PT10, dpi),
                hint_font: make_font(HINT_PT10, dpi),
                icon: icon.0 as isize,
            })
        });

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        // The first tab stop takes focus, as in WinForms: focused, not armed.
        let _ = SetFocus(Some(field));
        Ok(())
    }
}

fn register_classes(instance: HINSTANCE) {
    // Zero atoms on a second open (the classes exist) are fine: CreateWindowExW
    // reports any real failure.
    unsafe {
        let dialog = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dialog_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, windows::Win32::UI::WindowsAndMessaging::IDC_ARROW)
                .unwrap_or_default(),
            lpszClassName: w!("DejaVu.HotkeyDialog"),
            ..Default::default()
        };
        RegisterClassExW(&dialog);
        let field = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(field_proc),
            hInstance: instance,
            // Cursors.Hand.
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            lpszClassName: w!("DejaVu.HotkeyBox"),
            ..Default::default()
        };
        RegisterClassExW(&field);
    }
}

fn scale(v: i32, dpi: u32) -> i32 {
    (v as i64 * dpi as i64 / 96) as i32
}

fn scale_rect((x, y, w, h): (i32, i32, i32, i32), dpi: u32) -> (i32, i32, i32, i32) {
    (scale(x, dpi), scale(y, dpi), scale(w, dpi), scale(h, dpi))
}

/// The outer size for a 320x108 (at 96 dpi) client area.
fn window_size(dpi: u32) -> (i32, i32) {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: scale(CLIENT.0, dpi),
        bottom: scale(CLIENT.1, dpi),
    };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut r, DIALOG_STYLE, false, DIALOG_EX_STYLE, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// `Native.TryUseDarkTitleBar`: attribute 20 on current builds, 19 on older Windows 10.
fn dark_title_bar(hwnd: HWND) {
    let on: i32 = 1;
    let set = |attr: i32| unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(attr),
            (&on as *const i32).cast(),
            size_of::<i32>() as u32,
        )
    };
    if set(20).is_err() {
        let _ = set(19);
    }
}

/// Theme.cs `Family`: Segoe UI Variable ships with Windows 11 only, so Windows 10 falls
/// back to Segoe UI. Enumeration is best effort; the generic sans name always works.
fn font_family() -> &'static str {
    static FAMILY: OnceLock<&'static str> = OnceLock::new();
    FAMILY.get_or_init(|| {
        ["Segoe UI Variable Text", "Segoe UI", "Tahoma"]
            .into_iter()
            .find(|f| font_installed(f))
            .unwrap_or("Microsoft Sans Serif")
    })
}

fn font_installed(family: &str) -> bool {
    unsafe extern "system" fn found(
        _: *const LOGFONTW,
        _: *const TEXTMETRICW,
        _: u32,
        lparam: LPARAM,
    ) -> i32 {
        unsafe { *(lparam.0 as *mut bool) = true };
        0
    }
    let mut lf = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    let units: Vec<u16> = family.encode_utf16().collect();
    if units.len() >= lf.lfFaceName.len() {
        return false;
    }
    lf.lfFaceName[..units.len()].copy_from_slice(&units);
    let mut hit = false;
    unsafe {
        let dc = GetDC(None);
        if dc.is_invalid() {
            return false;
        }
        EnumFontFamiliesExW(
            dc,
            &lf,
            Some(found),
            LPARAM(&mut hit as *mut bool as isize),
            0,
        );
        ReleaseDC(None, dc);
    }
    hit
}

/// A point-sized font at `dpi` (GraphicsUnit.Point).
fn make_font(pt10: i32, dpi: u32) -> isize {
    let height = -((pt10 as i64 * dpi as i64 + 360) / 720) as i32;
    let face = HSTRING::from(font_family());
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            FF_DONTCARE.0 as u32,
            &face,
        )
    }
    .0 as isize
}

fn delete_object(h: isize) {
    if h != 0 {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(h as *mut _));
        }
    }
}

fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn frame(dc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush: HBRUSH = CreateSolidBrush(color);
        FrameRect(dc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn draw_text(dc: HDC, text: &str, rect: &mut RECT, font: isize, color: COLORREF, format: u32) {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font as *mut _));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            &mut units,
            rect,
            windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(format),
        );
        SelectObject(dc, old);
    }
}

/// No panic may unwind out of a WndProc.
unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        dialog_message(hwnd, msg, wparam, lparam)
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

unsafe extern "system" fn field_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        field_message(hwnd, msg, wparam, lparam)
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

/// Reads the dialog state without holding the borrow across a call out.
fn with<R>(f: impl FnOnce(&mut Dialog) -> R) -> Option<R> {
    DIALOG.with(|d| d.borrow_mut().as_mut().map(f))
}

fn dialog_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => {
            let dc = HDC(wparam.0 as *mut _);
            let mut rect = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rect);
            }
            fill(dc, &rect, BACKGROUND);
            LRESULT(1)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(hwnd, &mut ps) };
            if let Some((dpi, font)) = with(|d| (d.dpi, d.hint_font)) {
                let (x, y, w, h) = scale_rect(HINT_RECT, dpi);
                let mut rect = RECT {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                };
                draw_text(
                    dc,
                    HINT,
                    &mut rect,
                    font,
                    DIM,
                    (DT_WORDBREAK | DT_NOPREFIX).0,
                );
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Focus goes back to the field when the dialog is reactivated.
            if (wparam.0 & 0xFFFF) as u32 != WA_INACTIVE
                && let Some(field) = with(|d| d.field)
            {
                unsafe {
                    let _ = SetFocus(Some(HWND(field as *mut _)));
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = unsafe { *(lparam.0 as *const RECT) };
            let swapped = with(|d| {
                let old = (d.field_font, d.hint_font);
                d.dpi = dpi;
                d.field_font = make_font(FIELD_PT10, dpi);
                d.hint_font = make_font(HINT_PT10, dpi);
                (old, d.field)
            });
            if let Some(((old_field, old_hint), field)) = swapped {
                delete_object(old_field);
                delete_object(old_hint);
                let (fx, fy, fw, fh) = scale_rect(FIELD_RECT, dpi);
                unsafe {
                    let _ = SetWindowPos(
                        HWND(field as *mut _),
                        None,
                        fx,
                        fy,
                        fw,
                        fh,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            cancel();
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // Before the field is destroyed: an armed field gives the hotkey back.
            cancel();
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let gone = DIALOG.with(|d| {
                let mut d = d.borrow_mut();
                if d.as_ref().is_some_and(|d| d.hwnd == hwnd.0 as isize) {
                    d.take()
                } else {
                    None
                }
            });
            if let Some(d) = gone {
                delete_object(d.field_font);
                delete_object(d.hint_font);
                unsafe {
                    let _ = DestroyIcon(HICON(d.icon as *mut _));
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn field_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let armed = with(|d| d.armed).unwrap_or(false);
    let vk = wparam.0 as u32;
    match msg {
        WM_LBUTTONDOWN => {
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
            arm();
            LRESULT(0)
        }
        WM_SETFOCUS => {
            invalidate(hwnd);
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            cancel();
            invalidate(hwnd);
            LRESULT(0)
        }
        // While armed the field swallows every key, including Tab and Alt combinations.
        WM_GETDLGCODE if armed => LRESULT(DLGC_WANTALLKEYS as isize),
        // Swallowed while armed, so Alt and F10 never enter menu mode.
        WM_KEYDOWN | WM_SYSKEYDOWN if armed => {
            if vk == VK_ESCAPE.0 as u32 {
                cancel();
            } else if !HotkeyBinding::is_modifier(vk) {
                commit(vk);
            }
            LRESULT(0)
        }
        // Print Screen never produces a key-down, so it is picked up on key-up.
        WM_KEYUP | WM_SYSKEYUP if armed && vk == VK_SNAPSHOT.0 as u32 => {
            commit(vk);
            LRESULT(0)
        }
        WM_SYSKEYUP | WM_SYSCHAR if armed => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_field(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            cancel();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn invalidate_field() {
    if let Some(field) = with(|d| d.field) {
        invalidate(HWND(field as *mut _));
    }
}

/// `BeginRecording`: the global registration is released while armed.
fn arm() {
    let Some(app) = with(|d| {
        (!d.armed).then(|| {
            d.armed = true;
            d.host.clone()
        })
    })
    .flatten() else {
        return;
    };
    app.suspend(true);
    invalidate_field();
}

/// `CancelRecording`: the current hotkey is registered again.
fn cancel() {
    let Some(app) = with(|d| {
        d.armed.then(|| {
            d.armed = false;
            d.host.clone()
        })
    })
    .flatten() else {
        return;
    };
    app.suspend(false);
    invalidate_field();
}

fn key_down(vk: u16) -> bool {
    (unsafe { GetKeyState(vk as i32) } as u16 & 0x8000) != 0
}

/// `Commit`: modifiers as held right now, disarm, put the old key back first so the
/// rebind starts from the normal registered state, then apply.
fn commit(vk: u32) {
    let candidate = HotkeyBinding {
        key: vk,
        ctrl: key_down(VK_CONTROL.0),
        alt: key_down(VK_MENU.0),
        shift: key_down(VK_SHIFT.0),
        win: key_down(VK_LWIN.0) || key_down(VK_RWIN.0),
    };
    let Some(app) = with(|d| {
        d.armed = false;
        d.host.clone()
    }) else {
        return;
    };
    app.suspend(false);
    if candidate.is_valid() && app.rebind(candidate) {
        with(|d| d.binding = Some(candidate));
    }
    invalidate_field();
}

/// The field's text when not armed.
fn shown(binding: Option<HotkeyBinding>) -> String {
    binding.map_or_else(|| "Off".into(), |b| b.to_string())
}

/// HotkeyBox `OnPaint`.
fn paint_field(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let dc = unsafe { BeginPaint(hwnd, &mut ps) };
    if let Some((armed, binding, font)) = with(|d| (d.armed, d.binding, d.field_font)) {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rect);
        }
        let focused = unsafe { GetFocus() } == hwnd;
        fill(dc, &rect, if armed { FIELD_HOVER } else { FIELD });
        frame(dc, &rect, if armed || focused { ACCENT } else { BORDER });
        let text = if armed {
            ARMED_TEXT.to_string()
        } else {
            shown(binding)
        };
        let mut inner = RECT {
            left: 9,
            top: 0,
            right: rect.right - 9,
            bottom: rect.bottom,
        };
        draw_text(
            dc,
            &text,
            &mut inner,
            font,
            if armed { ACCENT } else { TEXT },
            (DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX).0,
        );
    }
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_matches_theme_cs() {
        // COLORREF is 0x00BBGGRR.
        assert_eq!(BACKGROUND.0, 0x000e1012);
        assert_eq!(ACCENT.0, 0x003f91e0);
        assert_eq!(TEXT.0, 0x00e2ecf2);
    }

    #[test]
    fn centers_on_the_owner_and_stays_on_the_work_area() {
        let r = |l, t, r, b| RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        let work = r(0, 0, 1920, 1040);
        // A 1120x680 window at (400, 200): the 320x150 dialog sits in its middle.
        assert_eq!(
            center_in(r(400, 200, 1520, 880), work, 320, 150),
            (800, 465)
        );
        // No owner: the work area itself.
        assert_eq!(center_in(work, work, 320, 150), (800, 445));
        // An owner hanging off the left and bottom edges: pulled back inside.
        assert_eq!(
            center_in(r(-1000, 900, 120, 1580), work, 320, 150),
            (0, 890)
        );
        // A second monitor to the left (negative coordinates) keeps its own bounds.
        let left = r(-1920, 0, 0, 1040);
        assert_eq!(
            center_in(r(-1500, 100, -380, 780), left, 320, 150),
            (-1100, 365)
        );
    }

    #[test]
    fn layout_scales_with_dpi() {
        assert_eq!(scale_rect(FIELD_RECT, 96), (16, 16, 288, 32));
        assert_eq!(scale_rect(FIELD_RECT, 144), (24, 24, 432, 48));
        let (w96, h96) = window_size(96);
        let (w192, h192) = window_size(192);
        assert!(w96 > CLIENT.0 && h96 > CLIENT.1);
        assert!(w192 > 2 * CLIENT.0 && h192 > 2 * CLIENT.1);
    }

    /// Records the dialog's calls; refuses every rebind while `refuse` is set.
    #[derive(Default)]
    struct FakeHost {
        calls: RefCell<Vec<String>>,
        refuse: std::cell::Cell<bool>,
    }

    impl Host for FakeHost {
        fn binding(&self) -> Option<HotkeyBinding> {
            Some(HotkeyBinding::DEFAULT_SAVE)
        }
        fn suspend(&self, armed: bool) {
            self.calls.borrow_mut().push(format!("suspend {armed}"));
        }
        fn rebind(&self, candidate: HotkeyBinding) -> bool {
            self.calls.borrow_mut().push(format!("rebind {candidate}"));
            !self.refuse.get()
        }
    }

    fn send(hwnd: HWND, msg: u32, wparam: usize) -> isize {
        unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(0))) }.0
    }

    fn state() -> Option<(bool, String)> {
        with(|d| (d.armed, shown(d.binding)))
    }

    #[test]
    #[ignore = "desktop"]
    fn the_field_arms_cancels_and_commits_like_hotkey_box() {
        let host = Rc::new(FakeHost::default());
        create(host.clone(), None).unwrap();
        let (dialog, field) = with(|d| (HWND(d.hwnd as *mut _), HWND(d.field as *mut _))).unwrap();
        let calls = || std::mem::take(&mut *host.calls.borrow_mut());
        let alive = || unsafe { IsWindow(Some(dialog)) }.as_bool();
        assert_eq!(state(), Some((false, "Alt+F10".into())));
        assert_eq!(send(field, WM_GETDLGCODE, 0), 0);
        // Kept out of clips, like the main window and the indicator.
        let mut affinity = 0u32;
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowDisplayAffinity(dialog, &mut affinity)
        }
        .unwrap();
        assert_eq!(affinity, 0x11 /* WDA_EXCLUDEFROMCAPTURE */);

        // A click arms it and releases the hotkey.
        send(field, WM_LBUTTONDOWN, 0);
        assert_eq!(state(), Some((true, "Alt+F10".into())));
        assert_eq!(calls(), ["suspend true"]);
        assert_eq!(send(field, WM_GETDLGCODE, 0), DLGC_WANTALLKEYS as isize);
        // A second click while armed changes nothing.
        send(field, WM_LBUTTONDOWN, 0);
        assert!(calls().is_empty());

        // Modifiers keep waiting; Esc cancels and the dialog stays open.
        send(field, WM_KEYDOWN, VK_SHIFT.0 as usize);
        send(field, WM_SYSKEYDOWN, VK_MENU.0 as usize);
        assert!(state().unwrap().0);
        send(field, WM_KEYDOWN, VK_ESCAPE.0 as usize);
        assert_eq!(state(), Some((false, "Alt+F10".into())));
        assert_eq!(calls(), ["suspend false"]);
        assert!(alive());

        // A system key commits: the old key goes back first, then the rebind.
        send(field, WM_LBUTTONDOWN, 0);
        assert_eq!(send(field, WM_SYSKEYDOWN, 0x78 /* F9 */), 0);
        assert_eq!(state(), Some((false, "F9".into())));
        assert_eq!(calls(), ["suspend true", "suspend false", "rebind F9"]);

        // Print Screen is picked up on key-up.
        send(field, WM_LBUTTONDOWN, 0);
        send(field, WM_KEYUP, VK_SNAPSHOT.0 as usize);
        assert_eq!(state(), Some((false, "PrintScreen".into())));
        assert_eq!(
            calls(),
            ["suspend true", "suspend false", "rebind PrintScreen"]
        );

        // A refused key leaves the field on the old binding, with no message.
        host.refuse.set(true);
        send(field, WM_LBUTTONDOWN, 0);
        send(field, WM_KEYDOWN, b'G' as usize);
        assert_eq!(state(), Some((false, "PrintScreen".into())));
        assert_eq!(calls(), ["suspend true", "suspend false", "rebind G"]);
        assert!(alive());

        // Not armed: keys are not recorded.
        send(field, WM_KEYDOWN, b'H' as usize);
        assert!(calls().is_empty());

        // Closing while armed gives the hotkey back and frees the dialog.
        send(field, WM_LBUTTONDOWN, 0);
        send(dialog, WM_CLOSE, 0);
        assert_eq!(calls(), ["suspend true", "suspend false"]);
        assert!(!alive());
        assert!(state().is_none());
    }

    #[test]
    fn an_off_hotkey_shows_off() {
        assert_eq!(shown(None), "Off");
        assert_eq!(shown(Some(HotkeyBinding::DEFAULT_SCREENSHOT)), "Alt+F11");
    }

    #[test]
    fn a_font_family_resolves() {
        let f = font_family();
        assert!(
            [
                "Segoe UI Variable Text",
                "Segoe UI",
                "Tahoma",
                "Microsoft Sans Serif"
            ]
            .contains(&f),
            "{f}"
        );
        // Every Windows 10+ install has Segoe UI.
        assert!(font_installed("Segoe UI"));
        assert!(!font_installed("No Such Font DejaVu"));
    }
}
