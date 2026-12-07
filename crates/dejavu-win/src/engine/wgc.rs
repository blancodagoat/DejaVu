//! The Windows.Graphics.Capture frame source: capture item, free-threaded frame pool
//! and session. Port of `CaptureEngine.cs` ctor steps 7-9d and `OnFrameArrived`.

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface, Result, factory};

use super::Target;
use crate::com::ComGuard;
use crate::mf::hr_text;

/// The capture item from the classic interop factory: WinRT has no public
/// constructor from a raw HMONITOR/HWND.
pub(crate) fn create_item(target: &Target) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe {
        match *target {
            Target::Monitor(m) => interop.CreateForMonitor(HMONITOR(m as *mut _)),
            Target::Window(w) => interop.CreateForWindow(HWND(w as *mut _)),
        }
    }
}

/// One delivered frame: its content size, texture and 100 ns system-relative time.
pub(crate) struct Frame {
    pub width: i32,
    pub height: i32,
    pub texture: ID3D11Texture2D,
    pub time: i64,
}

pub(crate) struct Wgc {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    token: i64,
}

impl Wgc {
    /// Pool and session for `item`, FP16 frames when `fp16`. `on_frame` runs on the pool's thread for every
    /// frame (a frame that cannot be read arrives as `Err`); the pool is never
    /// recreated, so a size change is the handler's problem.
    pub(crate) fn new(
        device: &IDirect3DDevice,
        item: &GraphicsCaptureItem,
        size: SizeInt32,
        fp16: bool,
        on_frame: impl Fn(std::result::Result<Frame, String>) + Send + 'static,
    ) -> Result<Wgc> {
        // FP16 (scRGB) for the HDR formats, which the converter turns into the encoder's
        // input; B8G8R8A8 on the stage 1 path, copied as it is.
        let format = if fp16 {
            DirectXPixelFormat::R16G16B16A16Float
        } else {
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(device, format, 2, size)?;
        let session = pool.CreateCaptureSession(item)?;
        session.SetIsCursorCaptureEnabled(true)?;
        // Windows 11 (or Server 2022) only: below it the property does not exist and
        // Windows 10 shows the yellow capture border for as long as the buffer runs.
        // Desktop Duplication is the way out there.
        let _ = session.SetIsBorderRequired(false);
        // WGC delivers a frame at most once per MinUpdateInterval, on the next vblank after
        // it. Left at the default on a 144 Hz display it delivered every third vblank, a
        // steady 48 fps (measured 2026-12-07, RTX 5070 Ti, Windows 11 26200), below the
        // 60 the pacer asks for. Every vblank, and the pacer picks 60 from them. The
        // property is newer than WGC itself: where it is missing nothing changes.
        let before = session.MinUpdateInterval().map(|d| d.Duration).ok();
        let set = session
            .SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000 })
            .is_ok();
        log_min_update_interval(before, set);

        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                // The pool's own thread; COM callbacks join the MTA themselves.
                let _com = ComGuard::mta();
                dejavu_core::panic::contained("frame arrived", || {
                    let Some(pool) = pool.as_ref() else { return };
                    let Ok(frame) = pool.TryGetNextFrame() else {
                        return;
                    };
                    let read = || -> Result<Frame> {
                        let size = frame.ContentSize()?;
                        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                        Ok(Frame {
                            width: size.Width,
                            height: size.Height,
                            texture: unsafe { access.GetInterface()? },
                            time: frame.SystemRelativeTime()?.Duration,
                        })
                    };
                    on_frame(read().map_err(hr_text));
                    let _ = frame.Close();
                });
                Ok(())
            });
        let token = pool.FrameArrived(&handler)?;
        Ok(Wgc {
            pool,
            session,
            token,
        })
    }

    pub(crate) fn start(&self) -> Result<()> {
        self.session.StartCapture()
    }
}

impl Drop for Wgc {
    /// Frame delivery stops first: finalizing a writer another thread is still
    /// writing into deadlocks in Media Foundation. Errors are WinRT teardown after
    /// device loss.
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Logs the WGC delivery limit once per process: its default and whether 1 ms took.
fn log_min_update_interval(before: Option<i64>, set: bool) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOGGED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let before = before.map_or("unknown".to_owned(), |d| {
        format!("{:.2} ms", d as f64 / 10_000.0)
    });
    dejavu_core::log::write(&format!(
        "capture: WGC min update interval {before} by default, {}",
        if set { "set to 1 ms" } else { "not settable" }
    ));
}
