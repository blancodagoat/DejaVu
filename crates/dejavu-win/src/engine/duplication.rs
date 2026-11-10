//! A frame source that duplicates a display output instead of going through
//! Windows.Graphics.Capture. Port of `DesktopDuplication.cs`.
//!
//! WGC paints the yellow "something is recording your screen" border, and the property
//! that turns it off (`IsBorderRequired`) does not exist below Windows 11, so on
//! Windows 10 the border is permanent (#6). Desktop Duplication predates that indicator
//! and draws nothing.
//!
//! Displays only: DXGI duplicates outputs, not windows, so window capture stays on WGC.
//! The duplicated desktop arrives without a cursor, which is drawn back on with GDI
//! rather than decoded from DXGI's pointer shapes.
//!
//! One extra full-frame GPU copy per frame versus WGC, because the cursor needs a
//! GDI-compatible surface to be drawn into.
//!
//! `Rotation` in the output description is ignored, as it was in 1.4: a portrait-rotated
//! display records with the desktop image's own orientation (sideways). Kept for parity
//! and flagged in the handoff.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use dejavu_core::capture_math::{cursor_draw_pos, dup_wait_ms, qpc_to_ticks};
use dejavu_core::log;
use windows::Win32::Foundation::{E_POINTER, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIDevice,
    IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource, IDXGISurface1,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, HMONITOR};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON,
    ICONINFO,
};
use windows::core::{IUnknown, Interface, Result};

use super::device::GpuDevice;
use crate::com::{MtaSend, lock, spawn_mta};
use crate::mf::hr_text;

/// How long `Drop` waits for the pump before abandoning it.
const PUMP_JOIN: Duration = Duration::from_secs(2);
/// Sleep between attempts to re-open a lost duplication.
const RECOVER_RETRY: Duration = Duration::from_millis(200);

/// Test hook: every FP16 duplication attempt fails as if `DuplicateOutput1` refused it.
static FAIL_DUP1: AtomicBool = AtomicBool::new(false);

/// Makes `DuplicateOutput1` fail (true) or behave (false). Only tests call it.
pub(crate) fn force_dup1_failure(on: bool) {
    FAIL_DUP1.store(on, Ordering::SeqCst);
}

type OnFrame = Box<dyn FnMut(&ID3D11Texture2D, i64) + Send>;
type OnFailed = Box<dyn Fn(String) + Send>;

/// Everything the pump touches. Owned by `Duplication` until `start`, then by the pump
/// thread, which releases it only once it has stopped using it.
struct State {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    staging: ID3D11Texture2D,
    duplication: Option<IDXGIOutputDuplication>,
    width: u32,
    height: u32,
    // Left/top of the duplicated output in virtual-desktop coordinates, which turns a
    // screen-space cursor position into a texture-space one.
    origin: (i32, i32),
    // Hotspots come from GetIconInfo, which allocates two bitmaps per call; at 60 fps
    // that is a leak with a schedule. The cursor handle only changes with the shape.
    hotspot_for: isize,
    hotspot: (i32, i32),
    cursor_warned: bool,
    /// FP16 (scRGB) desktop through `DuplicateOutput1`; the staging texture is FP16 too.
    fp16: bool,
}

pub(crate) struct Duplication {
    state: std::sync::Mutex<Option<MtaSend<State>>>,
    stopping: Arc<AtomicBool>,
    // Signalled (by disconnect) when the pump thread has exited.
    exited: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
    fps: u32,
    width: u32,
    height: u32,
    fp16: bool,
}

impl Duplication {
    /// The output whose HMONITOR is `monitor`, on the engine device's own adapter, with
    /// its staging texture and an open duplication. Every failure is a user-facing
    /// message.
    ///
    /// `fp16` asks for an FP16 desktop (`DuplicateOutput1`); when that fails the source is
    /// the stage 1 B8G8R8A8 one, logged once, and `fp16()` says so.
    pub(crate) fn new(
        gpu: &GpuDevice,
        monitor: isize,
        fps: u32,
        fp16: bool,
    ) -> std::result::Result<Duplication, String> {
        let output = find_output(&gpu.device, monitor)?;
        let rect = describe(&output).map_err(hr_text)?;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width < 2 || height < 2 {
            return Err("The display reports no usable size.".into());
        }
        let fp16_dup = if fp16 {
            match duplicate(&output, &gpu.device, true) {
                Ok(d) => Some(d),
                Err(e) => {
                    static LOGGED: AtomicBool = AtomicBool::new(false);
                    if !LOGGED.swap(true, Ordering::SeqCst) {
                        log::write(&format!(
                            "hdr: desktop duplication cannot capture FP16 here; recording SDR ({e})"
                        ));
                    }
                    None
                }
            }
        } else {
            None
        };
        let fp16 = fp16_dup.is_some();
        let staging = create_staging(&gpu.device, width, height, fp16)?;
        let duplication = match fp16_dup {
            Some(d) => d,
            None => duplicate(&output, &gpu.device, false)?,
        };
        Ok(Duplication {
            state: std::sync::Mutex::new(Some(MtaSend(State {
                device: gpu.device.clone(),
                context: gpu.context.clone(),
                output,
                staging,
                duplication: Some(duplication),
                width,
                height,
                origin: (rect.left, rect.top),
                hotspot_for: 0,
                hotspot: (0, 0),
                cursor_warned: false,
                fp16,
            }))),
            stopping: Arc::new(AtomicBool::new(false)),
            exited: std::sync::Mutex::new(None),
            fps,
            width,
            height,
            fp16,
        })
    }

    /// Starts the pump. `on_frame` gets a B8G8R8A8 texture on the engine's device and
    /// the 100 ns tick it was captured at, valid only for the call. `on_failed` fires
    /// once when this source cannot go on (a mode change to a new size, or an error the
    /// pump cannot recover from); either means rebuild. A second call does nothing.
    pub(crate) fn start(&self, on_frame: OnFrame, on_failed: OnFailed) {
        let Some(state) = lock(&self.state).take() else {
            return;
        };
        let (tx, rx) = mpsc::channel::<()>();
        *lock(&self.exited) = Some(rx);
        let stopping = self.stopping.clone();
        let fps = self.fps;
        spawn_mta("DejaVu duplication", move || {
            let _exited = tx;
            let mut state = state;
            pump(&mut state.0, fps, &stopping, on_frame, on_failed);
        });
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    /// True when the frames are FP16 (scRGB), false on the stage 1 B8G8R8A8 path.
    pub(crate) fn fp16(&self) -> bool {
        self.fp16
    }
}

impl Drop for Duplication {
    /// Bounded like every other engine teardown: the pump sits in a DXGI wait at most
    /// one frame interval long, but it also blocks on the engine's writer lock, and a
    /// wedged encoder holds that forever. The pump owns the duplication, output and
    /// staging texture, so a pump that misses the deadline keeps them (an abandoned
    /// duplication leaks) rather than having them released under a copy in progress.
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(rx) = lock(&self.exited).take() {
            let _ = rx.recv_timeout(PUMP_JOIN);
        }
        // Not started: the state drops here, which releases everything.
    }
}

fn qpc() -> i64 {
    let mut v = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut v) };
    v
}

fn qpc_freq() -> i64 {
    let mut v = 0i64;
    let _ = unsafe { QueryPerformanceFrequency(&mut v) };
    v.max(1)
}

/// One acquire per frame interval. AcquireNextFrame returns the moment the desktop
/// changes, so waiting out the remainder of the interval paces the loop instead of
/// spinning at the refresh rate, and a desktop that never changes still yields frames
/// because the last one is kept and re-sent. A segment of no frames is how the buffer
/// decides the source is dead.
fn pump(
    s: &mut State,
    fps: u32,
    stopping: &AtomicBool,
    mut on_frame: OnFrame,
    on_failed: OnFailed,
) {
    let freq = qpc_freq();
    let interval = freq / i64::from(fps.max(1));
    let mut due = qpc();
    while !stopping.load(Ordering::SeqCst) {
        // Nothing may escape this thread: report it the way an engine error is reported
        // and let the buffer rebuild.
        let outcome = dejavu_core::panic::contained("duplication step", || {
            step(
                s,
                &mut due,
                interval,
                freq,
                stopping,
                &mut on_frame,
                &on_failed,
            )
        });
        let err = match outcome {
            Some(Ok(())) => continue,
            Some(Err(e)) => e,
            None => "the duplication pump panicked".to_owned(),
        };
        stopping.store(true, Ordering::SeqCst);
        log::write(&format!("duplication pump failed: {err}"));
        on_failed(format!("duplication: {err}"));
    }
}

/// One pass of the loop; every early exit is a plain return.
fn step(
    s: &mut State,
    due: &mut i64,
    interval: i64,
    freq: i64,
    stopping: &AtomicBool,
    on_frame: &mut OnFrame,
    on_failed: &OnFailed,
) -> std::result::Result<(), String> {
    if s.duplication.is_none() {
        // Lost to a mode change, a full-screen transition, or the secure desktop (which
        // a non-elevated process may not duplicate).
        if !try_recover(s, stopping, on_failed) {
            thread::sleep(RECOVER_RETRY);
            return Ok(());
        }
        *due = qpc();
    }

    let wait = dup_wait_ms(*due, qpc(), freq);
    let dup = s.duplication.clone().expect("duplication present");
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource: Option<IDXGIResource> = None;
    match unsafe { dup.AcquireNextFrame(wait, &mut info, &mut resource) } {
        Ok(()) => {
            let copied = copy_desktop(s, resource.take());
            let _ = unsafe { dup.ReleaseFrame() };
            copied.map_err(hr_text)?;
        }
        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
        Err(_) => {
            s.duplication = None;
            return Ok(());
        }
    }

    // Woken early by a desktop change: take the next one too rather than encoding this
    // one ahead of schedule.
    if qpc() < *due {
        return Ok(());
    }

    draw_cursor(s);
    on_frame(&s.staging, qpc_to_ticks(qpc(), freq));
    // Catch-up capped at one interval, matching the engine's own pacing: a stall must
    // not turn into a burst.
    *due = (*due + interval).max(qpc() - interval);
    Ok(())
}

fn try_recover(s: &mut State, stopping: &AtomicBool, on_failed: &OnFailed) -> bool {
    let Ok(rect) = describe(&s.output) else {
        return false; // Still gone. The caller sleeps and asks again.
    };
    s.origin = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    if (w, h) != (s.width as i32, s.height as i32) {
        // The same report the WGC path makes for a resized target: the encoder, the
        // allocator and the sample type are all built around one size.
        stopping.store(true, Ordering::SeqCst);
        on_failed(format!("capture size changed to {w}x{h}"));
        return false;
    }
    match duplicate(&s.output, &s.device, s.fp16) {
        Ok(d) => {
            s.duplication = Some(d);
            true
        }
        Err(_) => false,
    }
}

fn copy_desktop(s: &State, resource: Option<IDXGIResource>) -> Result<()> {
    let resource = resource.ok_or(E_POINTER)?;
    let desktop: ID3D11Texture2D = resource.cast()?;
    unsafe { s.context.CopyResource(&s.staging, &desktop) };
    Ok(())
}

/// The duplicated desktop has no cursor. Drawn through the surface's GDI DC with the
/// live cursor handle; DrawIconEx already handles monochrome and masked shapes.
fn draw_cursor(s: &mut State) {
    if s.fp16 {
        // GDI cannot draw on an FP16 surface, so this source records no pointer. The
        // engine never builds it outside tests (`allow_fp16_duplication`) until the
        // pointer is drawn in the converter pass; WGC draws its own.
        if !s.cursor_warned {
            s.cursor_warned = true;
            log::write(
                "cursor overlay unavailable on an FP16 duplication; this display records without a pointer",
            );
        }
        return;
    }
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // flags is 0 for a hidden cursor and CURSOR_SUPPRESSED while the session is driven
    // by touch. Neither is painted, which is what WGC does too.
    if unsafe { GetCursorInfo(&mut info) }.is_err()
        || info.flags != CURSOR_SHOWING
        || info.hCursor.is_invalid()
    {
        return;
    }
    let pt = (info.ptScreenPos.x, info.ptScreenPos.y);
    let Some(at) = cursor_draw_pos(pt, s.origin, (s.width, s.height), (0, 0)) else {
        return; // On another display.
    };
    let handle = info.hCursor.0 as isize;
    if handle != s.hotspot_for {
        s.hotspot_for = handle;
        s.hotspot = hotspot(info.hCursor);
    }
    let Ok(surface) = s.staging.cast::<IDXGISurface1>() else {
        return;
    };
    // discard: false, the desktop just copied in is the thing being drawn on.
    let hdc = match unsafe { surface.GetDC(false) } {
        Ok(hdc) => hdc,
        Err(e) => {
            // Silence here is a cursor-less recording nobody can explain.
            if !s.cursor_warned {
                s.cursor_warned = true;
                log::write(&format!(
                    "cursor overlay unavailable (0x{:08X}); this display records without a pointer",
                    e.code().0 as u32
                ));
            }
            return;
        }
    };
    let _ = unsafe {
        DrawIconEx(
            hdc,
            at.0 - s.hotspot.0,
            at.1 - s.hotspot.1,
            HICON(info.hCursor.0),
            0,
            0,
            0,
            None,
            DI_NORMAL,
        )
    };
    // The surface stays unusable by D3D until the DC goes back, so before `on_frame`.
    let _ = unsafe { surface.ReleaseDC(None) };
}

fn hotspot(cursor: HCURSOR) -> (i32, i32) {
    let mut icon = ICONINFO::default();
    if unsafe { GetIconInfo(HICON(cursor.0), &mut icon) }.is_err() {
        return (0, 0);
    }
    // GetIconInfo hands over two bitmaps every call and they are the caller's to free.
    unsafe {
        let _ = DeleteObject(icon.hbmMask.into());
        let _ = DeleteObject(icon.hbmColor.into());
    }
    (icon.xHotspot as i32, icon.yHotspot as i32)
}

/// Desktop rectangle of `output`. `Rotation` is deliberately not read (1.4 parity).
fn describe(output: &IDXGIOutput1) -> Result<RECT> {
    Ok(unsafe { output.GetDesc()? }.DesktopCoordinates)
}

fn duplicate(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
    fp16: bool,
) -> std::result::Result<IDXGIOutputDuplication, String> {
    if fp16 {
        return duplicate_fp16(output, device);
    }
    // 0x887A0022 (NOT_CURRENTLY_AVAILABLE) means the machine already has the maximum
    // number of duplications open; anything else is a driver saying no.
    unsafe { output.DuplicateOutput(device) }.map_err(|e| {
        format!(
            "This display cannot be duplicated (0x{:08X}) \u{2014} switch capture back to Windows Graphics Capture.",
            e.code().0 as u32
        )
    })
}

/// `DuplicateOutput1` with an FP16 desktop. It fails `DXGI_ERROR_UNSUPPORTED` in a
/// thread that is not per-monitor DPI aware v2 (a process without DejaVu's manifest, such
/// as every test binary), so the call runs under that thread context, restored after.
fn duplicate_fp16(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
) -> std::result::Result<IDXGIOutputDuplication, String> {
    if FAIL_DUP1.load(Ordering::SeqCst) {
        return Err("DuplicateOutput1 failed (test hook)".into());
    }
    let output5: IDXGIOutput5 = output
        .cast()
        .map_err(|e| format!("no IDXGIOutput5 (0x{:08X})", e.code().0 as u32))?;
    let device: IUnknown = device.cast().map_err(hr_text)?;
    let old = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let r = unsafe { output5.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT]) };
    if !old.is_invalid() {
        unsafe { SetThreadDpiAwarenessContext(old) };
    }
    r.map_err(|e| format!("DuplicateOutput1 failed (0x{:08X})", e.code().0 as u32))
}

/// The output whose HMONITOR matches the target, walked from the adapter the engine's
/// own device sits on: a duplication is only valid on its own adapter.
fn find_output(device: &ID3D11Device, monitor: isize) -> std::result::Result<IDXGIOutput1, String> {
    let run = || -> Result<Option<IDXGIOutput1>> {
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi.GetAdapter()? };
        for i in 0.. {
            let candidate = match unsafe { adapter.EnumOutputs(i) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e),
            };
            let desc = unsafe { candidate.GetDesc()? };
            if desc.Monitor == HMONITOR(monitor as *mut _) && desc.AttachedToDesktop.as_bool() {
                return Ok(Some(candidate.cast()?));
            }
        }
        Ok(None)
    };
    match run() {
        Ok(Some(o)) => Ok(o),
        // A monitor driven by a second GPU: duplication only works from the adapter
        // that drives it, and the engine's device is bound to the default one.
        Ok(None) => Err("That display is driven by a different GPU than the encoder \u{2014} switch capture back to Windows Graphics Capture.".into()),
        Err(e) => Err(hr_text(e)),
    }
}

fn create_staging(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    fp16: bool,
) -> std::result::Result<ID3D11Texture2D, String> {
    if fp16 {
        // The converter reads it; GDI never touches it (no cursor overlay on FP16).
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0x8, // SHADER_RESOURCE
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        return match unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
            Ok(()) => texture.ok_or_else(|| "no FP16 capture texture".to_owned()),
            Err(e) => Err(format!(
                "Could not allocate a {width}x{height} FP16 capture texture (0x{:08X}).",
                e.code().0 as u32
            )),
        };
    }
    // GDI_COMPATIBLE is what makes IDXGISurface1::GetDC legal, and it comes with
    // conditions: B8G8R8A8_UNORM, render-target bindable, one mip, one slice, no
    // multisampling. All of which the encoder's input format already is.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: 0x28, // RENDER_TARGET | SHADER_RESOURCE
        CPUAccessFlags: 0,
        MiscFlags: 0x200, // GDI_COMPATIBLE
    };
    let mut texture = None;
    let made = unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) };
    match (made, texture) {
        (Ok(()), Some(t)) => Ok(t),
        (r, _) => {
            // Named rather than left as a bare HRESULT: every failure here is the
            // GDI-compatible conditions above going unmet on some driver.
            let hr = r.err().map_or(0x80004003, |e| e.code().0 as u32);
            Err(format!(
                "Could not allocate a {width}x{height} GDI-compatible capture texture (0x{hr:08X})."
            ))
        }
    }
}
