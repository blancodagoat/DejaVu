//! The native side of the client-area title bar.
//!
//! winit creates a normal captioned window; a subclass then drops the caption from the
//! non-client area, so Slint draws the title bar itself, and answers `WM_NCHITTEST`
//! from the bar's geometry. Windows still does the rest: drag, double-click to
//! maximize, Aero snap, the snap layouts flyout on the maximize button, the resize
//! borders and the system menu.
//!
//! Main thread only: the subclass runs on the window's thread. It never calls into
//! Slint directly (a hit test can arrive in the middle of a Slint call that pumps
//! messages); the hover and maximize changes go back through the event loop.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use dejavu_core::log;
use dejavu_win::com::lock;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent, VK_SPACE,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GWL_EXSTYLE, GWL_STYLE, GetClientRect, GetWindowLongPtrW, GetWindowRect,
    HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsWindowVisible, IsZoomed,
    MINMAXINFO, NCCALCSIZE_PARAMS, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED,
    SM_CXPADDEDBORDER, SM_CYFRAME, SW_MAXIMIZE, SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_MOUSEMOVE,
    WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
    WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_SHOWWINDOW, WM_SIZE, WM_SYSCHAR,
    WM_SYSKEYDOWN,
};

/// `SetWindowSubclass` id of the chrome.
const CHROME_ID: usize = 0x444A_5643; // "DJVC"
/// The top resize strip, physical px (plan Task 3).
const TOP_EDGE: i32 = 4;
/// Palette `border` and `bg` as COLORREF (0x00BBGGRR).
const BORDER: u32 = 0x001f_252a;
const CAPTION: u32 = 0x000e_1012;

/// A rect in logical px, window client coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LRect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> LRect {
        LRect { x, y, w, h }
    }

    fn contains(&self, x: f32, y: f32) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && x >= self.x
            && x < self.x + self.w
            && y >= self.y
            && y < self.y + self.h
    }
}

/// The title bar's hit-test geometry.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CaptionLayout {
    /// The whole bar: anything in it that is not a control drags the window.
    pub drag: LRect,
    pub min: LRect,
    pub max: LRect,
    pub close: LRect,
    /// The other interactive children (the back pill, the save control).
    pub controls: Vec<LRect>,
}

/// Shared by the Slint side, which writes the layout whenever it moves, and the
/// subclass, which reads it on every hit test. The lock is only ever held to copy.
#[derive(Debug, Default)]
pub struct CaptionRects {
    layout: Mutex<CaptionLayout>,
    /// The pointer is on the maximize button.
    hover: AtomicBool,
    /// A press on the maximize button waits for its release.
    max_pressed: AtomicBool,
    maximized: AtomicBool,
    /// The DPI the window had before the latest `WM_DPICHANGED`.
    dpi: AtomicU32,
}

impl CaptionRects {
    pub fn set(&self, layout: CaptionLayout) {
        *lock(&self.layout) = layout;
    }

    pub fn get(&self) -> CaptionLayout {
        lock(&self.layout).clone()
    }
}

/// What a point in the client area is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Client,
    Caption,
    MaxButton,
    Top,
    TopLeft,
    TopRight,
}

impl Hit {
    fn code(self) -> u32 {
        match self {
            Hit::Client => HTCLIENT,
            Hit::Caption => HTCAPTION,
            Hit::MaxButton => HTMAXBUTTON,
            Hit::Top => HTTOP,
            Hit::TopLeft => HTTOPLEFT,
            Hit::TopRight => HTTOPRIGHT,
        }
    }
}

/// Classifies a client point (`x`, `y` in physical px). The top `edge` px resize the
/// window unless it is maximized, with `corner` px at each end for the diagonals.
/// Inside the bar the controls are client area, the maximize button is the native
/// one, and the rest is caption.
pub fn hit_test(
    layout: &CaptionLayout,
    (x, y): (i32, i32),
    client_width: i32,
    scale: f32,
    maximized: bool,
    (edge, corner): (i32, i32),
) -> Hit {
    if !maximized && (0..edge).contains(&y) {
        return if x < corner {
            Hit::TopLeft
        } else if x >= client_width - corner {
            Hit::TopRight
        } else {
            Hit::Top
        };
    }
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let (lx, ly) = (x as f32 / scale, y as f32 / scale);
    if !layout.drag.contains(lx, ly) {
        return Hit::Client;
    }
    if layout.max.contains(lx, ly) {
        return Hit::MaxButton;
    }
    let control = [&layout.min, &layout.close]
        .into_iter()
        .chain(layout.controls.iter())
        .any(|r| r.contains(lx, ly));
    if control { Hit::Client } else { Hit::Caption }
}

/// Installs the chrome on the window: the subclass, the DWM frame and attributes,
/// and a frame recalculation so the caption goes at once. Call once per window.
pub fn install(hwnd: isize, caption: Arc<CaptionRects>) {
    let h = HWND(hwnd as *mut _);
    unsafe {
        caption.dpi.store(GetDpiForWindow(h), Ordering::SeqCst);
        caption
            .maximized
            .store(IsZoomed(h).as_bool(), Ordering::SeqCst);
    }
    let data = Arc::into_raw(caption) as usize;
    if !unsafe { SetWindowSubclass(h, Some(chrome_proc), CHROME_ID, data) }.as_bool() {
        // SAFETY: the subclass did not take the reference.
        drop(unsafe { Arc::from_raw(data as *const CaptionRects) });
        log::write("window chrome failed: the native caption stays");
        return;
    }
    dwm_attributes(h);
    unsafe {
        let _ = SetWindowPos(
            h,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED
                | SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOZORDER
                | SWP_NOOWNERZORDER
                | SWP_NOACTIVATE,
        );
    }
}

/// Dark mode, the border and caption colors, and a 1px frame into the client area so
/// the DWM keeps the shadow and the Windows 11 rounded corners. All fail-soft: older
/// builds lack some attributes and simply keep their defaults.
fn dwm_attributes(h: HWND) {
    let dark: i32 = 1;
    let border = COLORREF(BORDER);
    let caption = COLORREF(CAPTION);
    unsafe {
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_BORDER_COLOR,
            (&raw const border).cast(),
            size_of::<COLORREF>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_CAPTION_COLOR,
            (&raw const caption).cast(),
            size_of::<COLORREF>() as u32,
        );
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(h, &margins);
    }
}

fn dpi_of(h: HWND) -> u32 {
    match unsafe { GetDpiForWindow(h) } {
        0 => 96,
        d => d,
    }
}

/// The sizing frame plus the padded border: what a maximized window hangs off-screen.
fn frame_thickness(dpi: u32) -> i32 {
    unsafe {
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// How much taller than ours a standard frame's top is: what winit adds for the
/// caption when it turns a client size into a window size.
fn caption_extra(h: HWND, dpi: u32) -> i32 {
    let mut r = RECT::default();
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(h, GWL_STYLE) as u32);
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(h, GWL_EXSTYLE) as u32);
        if AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi).is_err() {
            return 0;
        }
    }
    -r.top
}

fn client_size(h: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    let _ = unsafe { GetClientRect(h, &mut r) };
    (r.right - r.left, r.bottom - r.top)
}

fn point_of(lparam: LPARAM) -> POINT {
    POINT {
        x: i32::from(lparam.0 as u32 as u16 as i16),
        y: i32::from((lparam.0 as u32 >> 16) as u16 as i16),
    }
}

fn set_hover(caption: &CaptionRects, on: bool) {
    if caption.hover.swap(on, Ordering::SeqCst) != on {
        super::caption_hover_changed(on);
    }
}

unsafe extern "system" fn chrome_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(chrome_proc), CHROME_ID);
            // SAFETY: `install` leaked exactly this reference for the subclass.
            drop(Arc::from_raw(data as *const CaptionRects));
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
    }
    // SAFETY: valid until WM_NCDESTROY, above.
    let caption = unsafe { &*(data as *const CaptionRects) };
    // No panic may unwind into the system's dispatch.
    match catch_unwind(AssertUnwindSafe(|| unsafe {
        handle(hwnd, msg, wparam, lparam, caption)
    })) {
        Ok(Some(r)) => r,
        Ok(None) | Err(_) => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

/// `None` passes the message on unchanged.
unsafe fn handle(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    caption: &CaptionRects,
) -> Option<LRESULT> {
    let next = || unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    match msg {
        WM_NCCALCSIZE => {
            // The first rect is the proposed window rect on the way in and the client
            // rect on the way out, for either wParam. Keep the default left, right and
            // bottom borders; give the caption's height back to the client.
            let rect: *mut RECT = if wparam.0 != 0 {
                unsafe { &raw mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0] }
            } else {
                lparam.0 as *mut RECT
            };
            let top = unsafe { (*rect).top };
            let r = next();
            unsafe {
                (*rect).top = top;
                // Maximized, the window hangs past the monitor by the frame on every
                // side: inset the top too, or the bar is cut off.
                if IsZoomed(hwnd).as_bool() {
                    (*rect).top += frame_thickness(dpi_of(hwnd));
                }
            }
            Some(if wparam.0 != 0 { LRESULT(0) } else { r })
        }
        WM_NCHITTEST => {
            let r = next();
            // The side and bottom borders stay Windows' own.
            if r.0 as u32 != HTCLIENT {
                return Some(r);
            }
            let mut pt = point_of(lparam);
            unsafe {
                let _ = ScreenToClient(hwnd, &mut pt);
            }
            let dpi = dpi_of(hwnd);
            let (width, _) = client_size(hwnd);
            let hit = hit_test(
                &caption.get(),
                (pt.x, pt.y),
                width,
                dpi as f32 / 96.0,
                unsafe { IsZoomed(hwnd) }.as_bool(),
                (TOP_EDGE, frame_thickness(dpi)),
            );
            Some(LRESULT(hit.code() as isize))
        }
        WM_NCMOUSEMOVE => {
            let on = wparam.0 as u32 == HTMAXBUTTON;
            if on {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    let _ = TrackMouseEvent(&mut track);
                }
            }
            set_hover(caption, on);
            None
        }
        WM_NCMOUSELEAVE | WM_MOUSEMOVE => {
            set_hover(caption, false);
            None
        }
        // The default press on HTMAXBUTTON would track and paint a classic button.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wparam.0 as u32 == HTMAXBUTTON => {
            caption.max_pressed.store(true, Ordering::SeqCst);
            Some(LRESULT(0))
        }
        WM_NCLBUTTONUP if wparam.0 as u32 == HTMAXBUTTON => {
            if caption.max_pressed.swap(false, Ordering::SeqCst) {
                let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
                unsafe {
                    let _ = ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
                }
            }
            Some(LRESULT(0))
        }
        WM_NCLBUTTONUP => {
            caption.max_pressed.store(false, Ordering::SeqCst);
            None
        }
        // winit takes the WM_SYSCHAR that follows Alt+Space for its own key events, so
        // the system menu never opens. Both halves go straight to the default.
        WM_SYSKEYDOWN if wparam.0 == usize::from(VK_SPACE.0) => {
            Some(unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
        }
        WM_SYSCHAR if wparam.0 == usize::from(b' ') => {
            Some(unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
        }
        WM_SIZE => {
            let r = next();
            let kind = wparam.0 as u32;
            // The status feed sleeps while minimized; a hidden window gets no WM_SIZE
            // from ShowWindow(SW_HIDE), and WM_SHOWWINDOW below turns it off.
            if kind == SIZE_MINIMIZED {
                super::shown_changed(false);
            } else if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                super::shown_changed(true);
            }
            if kind == SIZE_MAXIMIZED || kind == SIZE_RESTORED {
                let max = kind == SIZE_MAXIMIZED;
                if caption.maximized.swap(max, Ordering::SeqCst) != max {
                    super::maximized_changed(max);
                    super::placement::changed(hwnd);
                }
            }
            Some(r)
        }
        WM_EXITSIZEMOVE => {
            let r = next();
            super::placement::changed(hwnd);
            Some(r)
        }
        WM_SHOWWINDOW if wparam.0 == 0 => {
            super::shown_changed(false);
            super::placement::hidden(hwnd);
            None
        }
        WM_GETMINMAXINFO => {
            let r = next();
            // winit sized the minimum for a standard caption, which is now client area.
            let extra = caption_extra(hwnd, dpi_of(hwnd));
            let mmi = lparam.0 as *mut MINMAXINFO;
            if extra > 0 && !mmi.is_null() {
                unsafe {
                    let min = &mut (*mmi).ptMinTrackSize.y;
                    if *min > 2 * extra {
                        *min -= extra;
                    }
                }
            }
            Some(r)
        }
        WM_DPICHANGED => {
            // winit keeps the logical client size, but works out the window size for a
            // standard caption, so every monitor change would grow the client by the
            // caption height. Put the client back to the size winit meant.
            let new_dpi = u32::from(wparam.0 as u16);
            let old_dpi = caption.dpi.swap(new_dpi, Ordering::SeqCst);
            let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
            let before = client_size(hwnd);
            let r = next();
            if !zoomed && old_dpi != 0 && new_dpi != 0 && old_dpi != new_dpi {
                let scale = |v: i32| {
                    (f64::from(v) * f64::from(new_dpi) / f64::from(old_dpi)).round() as i32
                };
                let want = (scale(before.0), scale(before.1));
                let have = client_size(hwnd);
                if want != have {
                    let mut w = RECT::default();
                    unsafe {
                        let _ = GetWindowRect(hwnd, &mut w);
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            0,
                            0,
                            w.right - w.left + want.0 - have.0,
                            w.bottom - w.top + want.1 - have.1,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            super::dpi_changed();
            Some(r)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 1120 px bar from the mockup: back pill, save control and three 46 px buttons.
    fn bar() -> CaptionLayout {
        CaptionLayout {
            drag: LRect::new(0.0, 0.0, 1120.0, 40.0),
            min: LRect::new(982.0, 0.0, 46.0, 40.0),
            max: LRect::new(1028.0, 0.0, 46.0, 40.0),
            close: LRect::new(1074.0, 0.0, 46.0, 40.0),
            controls: vec![
                LRect::new(104.0, 0.0, 70.0, 40.0),
                LRect::new(860.0, 0.0, 116.0, 40.0),
            ],
        }
    }

    fn at(x: f32, y: f32, scale: f32, maximized: bool) -> Hit {
        let p = ((x * scale) as i32, (y * scale) as i32);
        hit_test(&bar(), p, (1120.0 * scale) as i32, scale, maximized, (4, 8))
    }

    #[test]
    fn the_bar_drags_except_on_its_controls() {
        assert_eq!(at(500.0, 20.0, 1.0, false), Hit::Caption, "drag area");
        assert_eq!(at(60.0, 20.0, 1.0, false), Hit::Caption, "wordmark");
        assert_eq!(at(1050.0, 20.0, 1.0, false), Hit::MaxButton);
        assert_eq!(at(1000.0, 20.0, 1.0, false), Hit::Client, "minimize");
        assert_eq!(at(1100.0, 20.0, 1.0, false), Hit::Client, "close");
        assert_eq!(at(120.0, 20.0, 1.0, false), Hit::Client, "back pill");
        assert_eq!(at(900.0, 20.0, 1.0, false), Hit::Client, "save control");
        assert_eq!(at(500.0, 40.0, 1.0, false), Hit::Client, "below the bar");
        assert_eq!(at(500.0, 300.0, 1.0, false), Hit::Client, "content");
    }

    #[test]
    fn the_top_edge_resizes_unless_maximized() {
        assert_eq!(
            hit_test(&bar(), (500, 0), 1120, 1.0, false, (4, 8)),
            Hit::Top
        );
        assert_eq!(
            hit_test(&bar(), (500, 3), 1120, 1.0, false, (4, 8)),
            Hit::Top
        );
        assert_eq!(
            hit_test(&bar(), (500, 4), 1120, 1.0, false, (4, 8)),
            Hit::Caption
        );
        assert_eq!(
            hit_test(&bar(), (2, 1), 1120, 1.0, false, (4, 8)),
            Hit::TopLeft
        );
        assert_eq!(
            hit_test(&bar(), (1115, 1), 1120, 1.0, false, (4, 8)),
            Hit::TopRight
        );
        // Over the caption buttons too, as in Windows.
        assert_eq!(
            hit_test(&bar(), (1050, 1), 1120, 1.0, false, (4, 8)),
            Hit::Top
        );
        assert_eq!(
            hit_test(&bar(), (500, 1), 1120, 1.0, true, (4, 8)),
            Hit::Caption
        );
        assert_eq!(
            hit_test(&bar(), (1050, 1), 1120, 1.0, true, (4, 8)),
            Hit::MaxButton
        );
    }

    #[test]
    fn logical_rects_scale_with_the_dpi() {
        for scale in [1.25, 1.5, 2.0] {
            assert_eq!(at(1050.0, 20.0, scale, false), Hit::MaxButton, "{scale}");
            assert_eq!(at(900.0, 20.0, scale, false), Hit::Client, "{scale}");
            assert_eq!(at(500.0, 20.0, scale, false), Hit::Caption, "{scale}");
            assert_eq!(at(500.0, 41.0, scale, false), Hit::Client, "{scale}");
        }
        // At 2x, physical x 2100 is logical 1050: the maximize button.
        assert_eq!(
            hit_test(&bar(), (2100, 40), 2240, 2.0, false, (4, 8)),
            Hit::MaxButton
        );
    }

    #[test]
    fn an_absent_control_is_drag_area() {
        let mut l = bar();
        l.controls[0].w = 0.0;
        assert_eq!(
            hit_test(&l, (120, 20), 1120, 1.0, false, (4, 8)),
            Hit::Caption
        );
        // Before the first layout arrives, the whole window is client area.
        let empty = CaptionLayout::default();
        assert_eq!(
            hit_test(&empty, (500, 20), 1120, 1.0, false, (4, 8)),
            Hit::Client
        );
    }

    #[test]
    fn hit_codes_are_the_win32_ones() {
        assert_eq!(Hit::Caption.code(), 2);
        assert_eq!(Hit::Client.code(), 1);
        assert_eq!(Hit::MaxButton.code(), 9);
        assert_eq!(Hit::Top.code(), 12);
        assert_eq!(Hit::TopLeft.code(), 13);
        assert_eq!(Hit::TopRight.code(), 14);
    }
}

/// The real `AppWindow` markup through the software renderer: the geometry it hands
/// the hit test matches what it draws.
#[cfg(test)]
mod app_tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use slint::ComponentHandle;

    use super::super::testkit::{advance, init, px, render, save_png};
    use super::super::{AppWindow, caption_layout};
    use super::*;

    const BG: [u8; 3] = [0x12, 0x10, 0x0e];
    const HOVER: [u8; 3] = [0x26, 0x21, 0x1b];
    const BORDER: [u8; 3] = [0x2a, 0x25, 0x1f];

    fn hit(layout: &CaptionLayout, x: f32, y: f32, width: f32) -> Hit {
        hit_test(
            layout,
            (x as i32, y as i32),
            width as i32,
            1.0,
            false,
            (4, 8),
        )
    }

    #[test]
    fn caption_geom_matches_the_drawn_bar() {
        init();
        let ui = AppWindow::new().unwrap();
        let img = render(ui.window(), 1120, 680, 1.0);
        save_png("app-chrome", &img);
        let g = ui.get_caption_geom();
        assert_eq!((g.width, g.height), (1120.0, 40.0));
        assert_eq!(g.button_width, 46.0);
        assert_eq!(
            (g.min_x, g.max_x, g.close_x),
            (1120.0 - 138.0, 1120.0 - 92.0, 1120.0 - 46.0)
        );
        assert!(g.save_width > 40.0, "{g:?}");
        assert!(g.save_x + g.save_width <= g.min_x, "{g:?}");
        assert_eq!(g.back_width, 0.0, "no back pill on home");
        // The bar's bottom border, then the content's bg.
        assert_eq!(px(&img, 500, 39), BORDER);
        assert_eq!(px(&img, 500, 41), BG);

        let l = caption_layout(&g);
        let mid = |x: f32, w: f32| x + w / 2.0;
        assert_eq!(hit(&l, 500.0, 20.0, 1120.0), Hit::Caption, "drag area");
        // The status (rec dot and text) sits right after the wordmark: drag area too.
        assert_eq!(hit(&l, 110.0, 20.0, 1120.0), Hit::Caption, "status");
        assert_eq!(
            hit(&l, mid(g.save_x, g.save_width), 20.0, 1120.0),
            Hit::Client
        );
        assert_eq!(hit(&l, mid(g.max_x, 46.0), 20.0, 1120.0), Hit::MaxButton);
        assert_eq!(hit(&l, mid(g.close_x, 46.0), 20.0, 1120.0), Hit::Client);
        assert_eq!(hit(&l, mid(g.min_x, 46.0), 20.0, 1120.0), Hit::Client);
        assert_eq!(hit(&l, 500.0, 60.0, 1120.0), Hit::Client, "content");
    }

    #[test]
    fn the_back_pill_reports_its_width() {
        init();
        let ui = AppWindow::new().unwrap();
        ui.set_show_back(true);
        ui.set_crumb("Elden Ring".into());
        let img = render(ui.window(), 1120, 680, 1.0);
        save_png("app-chrome-back", &img);
        advance(16);
        let g = ui.get_caption_geom();
        assert!(g.back_width > 40.0, "{g:?}");
        assert!(g.back_x > 80.0 && g.back_x < 120.0, "{g:?}");
        let l = caption_layout(&g);
        assert_eq!(
            hit(&l, g.back_x + g.back_width / 2.0, 20.0, 1120.0),
            Hit::Client,
            "back pill"
        );
        // The crumb after it is not a control.
        assert_eq!(
            hit(&l, g.back_x + g.back_width + 20.0, 20.0, 1120.0),
            Hit::Caption,
            "crumb"
        );
        // Drawn where reported: the pill's field fill.
        let field = [0x1c, 0x19, 0x16];
        assert_eq!(px(&img, (g.back_x + g.back_width / 2.0) as u32, 12), field);
    }

    #[test]
    fn a_resize_moves_the_buttons_and_tells_rust() {
        init();
        let ui = AppWindow::new().unwrap();
        let seen = Rc::new(Cell::new(0u32));
        let count = seen.clone();
        ui.on_caption_geom_changed(move || count.set(count.get() + 1));
        render(ui.window(), 1120, 680, 1.0);
        let _ = ui.get_caption_geom();
        render(ui.window(), 1400, 680, 1.0);
        advance(16);
        let g = ui.get_caption_geom();
        assert_eq!(g.close_x, 1400.0 - 46.0);
        assert!(seen.get() > 0, "caption-geom-changed never fired");
    }

    #[test]
    fn native_hover_lights_the_maximize_button() {
        init();
        let ui = AppWindow::new().unwrap();
        let off = render(ui.window(), 1120, 680, 1.0);
        let g = ui.get_caption_geom();
        let (mx, cx) = ((g.max_x + 4.0) as u32, (g.close_x + 4.0) as u32);
        assert_eq!(px(&off, mx, 6), BG);
        ui.set_caption_hover(true);
        // The fill animates from the first frame after the change.
        render(ui.window(), 1120, 680, 1.0);
        advance(500);
        let on = render(ui.window(), 1120, 680, 1.0);
        save_png("app-chrome-maxhover", &on);
        assert_eq!(px(&on, mx, 6), HOVER, "maximize lit");
        assert_eq!(px(&on, cx, 6), BG, "close stays dark");
    }

    #[test]
    fn the_maximized_glyph_follows_the_window() {
        init();
        let ui = AppWindow::new().unwrap();
        let restore = render(ui.window(), 1120, 680, 1.0);
        ui.set_window_maximized(true);
        let maxed = render(ui.window(), 1120, 680, 1.0);
        let g = ui.get_caption_geom();
        let (x0, x1) = (g.max_x as u32, (g.max_x + 46.0) as u32);
        let differs = (x0..x1).any(|x| (10..30).any(|y| px(&restore, x, y) != px(&maxed, x, y)));
        assert!(differs, "maximize and restore glyphs look the same");
    }
}
