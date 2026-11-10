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
