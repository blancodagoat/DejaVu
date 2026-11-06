//! Does OpenGL really work here? femtovg creates its GL context only when a window is
//! first shown, so a backend selection that succeeds says nothing about OpenGL (RDP,
//! VMs, the Basic Display Adapter, some hybrid laptops). This makes a throwaway
//! context on a hidden 1x1 window and destroys it at once.
//!
//! `opengl32.dll` is delay-loaded (build.rs), so it resolves from System32 only, after
//! `pin_system_dlls`.

use std::ffi::CStr;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetDC, ReleaseDC};
use windows::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, GL_RENDERER, GL_VERSION, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW,
    PFD_MAIN_PLANE, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat,
    glGetString, wglCreateContext, wglDeleteContext, wglMakeCurrent,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW, WINDOW_EX_STYLE, WNDCLASSEXW,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_OVERLAPPED,
};
use windows::core::w;

unsafe extern "system" fn probe_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// `Ok` when a hardware OpenGL 2+ context can be made and made current.
pub fn probe() -> Result<(), String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.message())?;
        let class = w!("DejaVu.GlProbe");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(probe_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        // Zero when the class exists already; CreateWindowExW reports real failures.
        RegisterClassExW(&wc);
        // Never shown: WS_VISIBLE is absent.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WS_OVERLAPPED | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("probe window: {}", e.message()))?;
        let result = probe_window(hwnd);
        let _ = DestroyWindow(hwnd);
        result
    }
}

unsafe fn probe_window(hwnd: HWND) -> Result<(), String> {
    unsafe {
        let dc = GetDC(Some(hwnd));
        if dc.is_invalid() {
            return Err("no device context".into());
        }
        let result = probe_dc(dc);
        ReleaseDC(Some(hwnd), dc);
        result
    }
}

unsafe fn probe_dc(dc: windows::Win32::Graphics::Gdi::HDC) -> Result<(), String> {
    unsafe {
        let pfd = PIXELFORMATDESCRIPTOR {
            nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            cDepthBits: 24,
            cStencilBits: 8,
            iLayerType: PFD_MAIN_PLANE.0 as u8,
            ..Default::default()
        };
        let format = ChoosePixelFormat(dc, &pfd);
        if format == 0 {
            return Err("no pixel format".into());
        }
        SetPixelFormat(dc, format, &pfd).map_err(|e| format!("pixel format: {}", e.message()))?;
        let ctx = wglCreateContext(dc).map_err(|e| format!("wglCreateContext: {}", e.message()))?;
        let result = match wglMakeCurrent(dc, ctx) {
            Ok(()) => {
                let renderer = gl_string(GL_RENDERER);
                let version = gl_string(GL_VERSION);
                let _ = wglMakeCurrent(dc, Default::default());
                check(&renderer, &version)
            }
            Err(e) => Err(format!("wglMakeCurrent: {}", e.message())),
        };
        let _ = wglDeleteContext(ctx);
        result
    }
}

unsafe fn gl_string(name: u32) -> String {
    let p = unsafe { glGetString(name) };
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p as *const _) }
        .to_string_lossy()
        .into_owned()
}

/// Windows' own "GDI Generic" is software OpenGL 1.1, which femtovg cannot use.
fn check(renderer: &str, version: &str) -> Result<(), String> {
    if renderer.is_empty() || renderer.contains("GDI Generic") {
        return Err(format!("no hardware OpenGL ({renderer:?})"));
    }
    let major = version
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|m| m.parse::<u32>().ok())
        .unwrap_or(0);
    if major < 2 {
        return Err(format!("OpenGL {version:?} is too old"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn software_or_old_gl_fails_the_probe() {
        assert!(check("GDI Generic", "1.1.0").is_err());
        assert!(check("", "").is_err());
        assert!(check("Some GPU", "1.4").is_err());
        assert!(
            check(
                "NVIDIA GeForce RTX 4070 SUPER/PCIe/SSE2",
                "4.6.0 NVIDIA 580.00"
            )
            .is_ok()
        );
        assert!(check("AMD Radeon(TM) Graphics", "4.6.14800 Compatibility Profile").is_ok());
    }
}
