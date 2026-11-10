//! Probe modes for the stage 4 HDR spike (Task 21): `hdrspike <dir>` measures display
//! state, FP16 capture, the converter, the FP16 gate and 10-bit AV1 on this PC and
//! prints `key: value` lines for the spike doc. It never changes display settings.
//! `hdrpattern` is Task 23's.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dejavu_win::dll;
use dejavu_win::engine::device::GpuDevice;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCOMPILE_OPTIMIZATION_LEVEL3;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Performance::*;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCSTR, s, w};

pub fn run(args: &[String]) -> ExitCode {
    match (args.first().map(String::as_str), args.get(1)) {
        (Some("hdrspike"), Some(dir)) => {
            let dir = PathBuf::from(dir);
            if let Err(e) = std::fs::create_dir_all(&dir) {
                eprintln!("cannot create {}: {e}", dir.display());
                return ExitCode::from(2);
            }
            spike(&dir);
            ExitCode::SUCCESS
        }
        (Some("hdrspike"), None) => {
            eprintln!("hdrspike needs an output folder");
            ExitCode::from(2)
        }
        _ => {
            eprintln!("unknown command");
            ExitCode::from(2)
        }
    }
}

fn spike(dir: &Path) {
    println!("== B1 display state");
    if let Err(e) = display_state() {
        println!("display: error {e}");
    }
    let gpu = match GpuDevice::create() {
        Ok(g) => g,
        Err(e) => {
            println!("gpu: error {e}");
            return;
        }
    };
    let monitors = monitors();
    println!("== B2 capture");
    let process_dpi = unsafe {
        GetAwarenessFromDpiAwarenessContext(GetDpiAwarenessContextForProcess(HANDLE::default()))
    };
    println!("probe process dpi awareness: {}", process_dpi.0);
    let mut display1 = None;
    for &(hmon, ref name) in &monitors {
        match capture_monitor(&gpu, hmon, name) {
            Ok(c) => {
                if display1.is_none() {
                    display1 = Some(c);
                }
            }
            Err(e) => println!("{name}: capture error {e}"),
        }
        duplication(&gpu, hmon, name);
    }
    println!("== B4 converter");
    let shaders = match Shaders::compile(&gpu) {
        Ok(s) => Some(s),
        Err(e) => {
            println!("converter: compile error {e}");
            None
        }
    };
    if let (Some(sh), Some(c)) = (&shaders, &display1) {
        if let Err(e) = converter(&gpu, sh, c) {
            println!("converter: error {e}");
        }
        video_processor(&gpu, c.width, c.height);
        println!("== B2 gate");
        if let Err(e) = gate(&gpu, sh, monitors[0].0) {
            println!("gate: error {e}");
        }
    }
    println!("== B3 encoder");
    if let Err(e) = encoder_types() {
        println!("encoder types: error {e}");
    }
    if let Some(sh) = &shaders {
        for fragmented in [false, true] {
            let name = if fragmented {
                "vid_hdr10.mp4"
            } else {
                "hdr10.mp4"
            };
            let path = dir.join(name);
            match write_hdr10(&gpu, sh, &path, fragmented) {
                Ok(n) => {
                    println!("{name}: wrote {n} frames");
                    report_file(&path);
                }
                Err(e) => println!("{name}: error {e}"),
            }
        }
    }
}

// ---------------------------------------------------------------- B1 display state

#[repr(C)]
struct ColorInfo {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    encoding: i32,
    bits: u32,
}

/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2` (type 15), absent from the bindings.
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

fn paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, String> {
    let (mut np, mut nm) = (0u32, 0u32);
    let r = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) };
    if r != ERROR_SUCCESS {
        return Err(format!("GetDisplayConfigBufferSizes {}", r.0));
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
        return Err(format!("QueryDisplayConfig {}", r.0));
    }
    p.truncate(np as usize);
    Ok(p)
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

/// (type 15 result, value, mode), (type 9 result, value), white level nits.
fn color_of(luid: LUID, id: u32) -> ((i32, u32, i32), (i32, u32), f64) {
    let mut c2 = ColorInfo2 {
        header: header::<ColorInfo2>(15, luid, id),
        value: 0,
        encoding: 0,
        bits: 0,
        mode: -1,
    };
    let r2 = unsafe { DisplayConfigGetDeviceInfo(&mut c2.header) };
    let mut c1 = ColorInfo {
        header: header::<ColorInfo>(9, luid, id),
        value: 0,
        encoding: 0,
        bits: 0,
    };
    let r1 = unsafe { DisplayConfigGetDeviceInfo(&mut c1.header) };
    let mut wl = WhiteLevel {
        header: header::<WhiteLevel>(11, luid, id),
        level: 0,
    };
    let rw = unsafe { DisplayConfigGetDeviceInfo(&mut wl.header) };
    let nits = if rw == 0 {
        wl.level as f64 / 1000.0 * 80.0
    } else {
        -1.0
    };
    ((r2, c2.value, c2.mode), (r1, c1.value), nits)
}

fn monitors() -> Vec<(isize, String)> {
    unsafe extern "system" fn each(
        m: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> windows::core::BOOL {
        let v = unsafe { &mut *(data.0 as *mut Vec<isize>) };
        v.push(m.0 as isize);
        true.into()
    }
    let mut v: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    let mut out: Vec<(isize, String)> = v.into_iter().map(|m| (m, gdi_name(m))).collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn gdi_name(m: isize) -> String {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let _ = unsafe { GetMonitorInfoW(HMONITOR(m as *mut _), &mut mi.monitorInfo) };
    wide(&mi.szDevice)
}

/// D-B4's mapping: HMONITOR -> szDevice -> the active path with that GDI name -> target.
fn map_monitor(m: isize) -> Option<(LUID, u32)> {
    let name = gdi_name(m);
    paths()
        .ok()?
        .into_iter()
        .find(|p| source_name(p) == name)
        .map(|p| (p.targetInfo.adapterId, p.targetInfo.id))
}

fn display_state() -> Result<(), String> {
    for p in paths()? {
        let src = source_name(&p);
        let mut t = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: header::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(
                DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME.0,
                p.targetInfo.adapterId,
                p.targetInfo.id,
            ),
            ..Default::default()
        };
        unsafe { DisplayConfigGetDeviceInfo(&mut t.header) };
        let ((r2, v2, mode), (r1, v1), nits) = color_of(p.targetInfo.adapterId, p.targetInfo.id);
        println!(
            "{src} ({}): type15 rc={r2} value=0x{v2:x} hdrSupported={} hdrUserEnabled={} \
             activeColorMode={mode} (0 SDR, 1 WCG, 2 HDR); type9 rc={r1} value=0x{v1:x} \
             advancedColorEnabled={} wideColorEnforced={}; sdr white {nits:.1} nits",
            wide(&t.monitorFriendlyDeviceName),
            (v2 >> 4) & 1,
            (v2 >> 5) & 1,
            (v1 >> 1) & 1,
            (v1 >> 2) & 1,
        );
    }
    let factory = dll::create_dxgi_factory1().map_err(|e| e.to_string())?;
    let mut a = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(a) } {
        let mut o = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(o) } {
            if let Ok(o6) = output.cast::<IDXGIOutput6>()
                && let Ok(d) = unsafe { o6.GetDesc1() }
            {
                println!(
                    "dxgi {}: ColorSpace={} BitsPerColor={} Min={:.3} Max={:.1} MaxFullFrame={:.1} nits",
                    wide(&d.DeviceName),
                    d.ColorSpace.0,
                    d.BitsPerColor,
                    d.MinLuminance,
                    d.MaxLuminance,
                    d.MaxFullFrameLuminance
                );
            }
            o += 1;
        }
        a += 1;
    }
    for (m, name) in monitors() {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let _ =
            unsafe { EnumDisplaySettingsW(&HSTRING::from(&name), ENUM_CURRENT_SETTINGS, &mut dm) };
        println!(
            "{name}: {}x{} at {} Hz",
            dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency
        );
        let t0 = Instant::now();
        let n = 200;
        let mut found = None;
        for _ in 0..n {
            found = map_monitor(m).map(|(l, id)| color_of(l, id));
        }
        let per = t0.elapsed().as_secs_f64() * 1e6 / n as f64;
        match found {
            Some(((_, _, mode), _, nits)) => println!(
                "map {name}: HMONITOR -> target ok, mode {mode}, white {nits:.1}; \
                 mapping + 3 queries {per:.1} us per call"
            ),
            None => println!("map {name}: no path matched ({per:.1} us per call)"),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- B2 capture

struct SendTex(ID3D11Texture2D);
// SAFETY: the device is multithread-protected; the texture is only copied from.
unsafe impl Send for SendTex {}

pub struct Captured {
    pub width: u32,
    pub height: u32,
    /// The monitor's BGRA8 and FP16 captures, GPU copies.
    bgra: ID3D11Texture2D,
    fp16: ID3D11Texture2D,
    /// Top left of the gray patch, in captured pixels.
    patch: (u32, u32),
}

const PATCH: i32 = 160;
const PATCH_SRGB: u8 = 128;

unsafe extern "system" fn patch_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// A topmost no-activate popup of sRGB gray 128 in the centre of the monitor.
fn patch_window(hmon: isize) -> Result<(HWND, RECT), String> {
    unsafe {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(HMONITOR(hmon as *mut _), &mut mi);
        let r = mi.rcMonitor;
        let x = (r.left + r.right) / 2 - PATCH / 2;
        let y = (r.top + r.bottom) / 2 - PATCH / 2;
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let brush = CreateSolidBrush(COLORREF(
            PATCH_SRGB as u32 | (PATCH_SRGB as u32) << 8 | (PATCH_SRGB as u32) << 16,
        ));
        let class = WNDCLASSW {
            lpfnWndProc: Some(patch_proc),
            hInstance: instance.into(),
            hbrBackground: brush,
            lpszClassName: w!("DejaVuProbe.HdrPatch"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let h = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("DejaVuProbe.HdrPatch"),
            w!("hdr patch"),
            WS_POPUP,
            x,
            y,
            PATCH,
            PATCH,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        pump(Duration::from_millis(300));
        Ok((
            h,
            RECT {
                left: x - r.left,
                top: y - r.top,
                right: 0,
                bottom: 0,
            },
        ))
    }
}

fn pump(d: Duration) {
    let t = Instant::now();
    let mut msg = MSG::default();
    while t.elapsed() < d {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn item_for(hmon: isize) -> windows::core::Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForMonitor(HMONITOR(hmon as *mut _)) }
}

fn copy_of(
    gpu: &GpuDevice,
    src: &ID3D11Texture2D,
    staging: bool,
) -> Result<ID3D11Texture2D, String> {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { src.GetDesc(&mut d) };
    d.MiscFlags = 0;
    if staging {
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    } else {
        d.Usage = D3D11_USAGE_DEFAULT;
        d.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        d.CPUAccessFlags = 0;
    }
    let mut t = None;
    unsafe {
        gpu.device
            .CreateTexture2D(&d, None, Some(&mut t))
            .map_err(|e| e.to_string())?;
        let t = t.unwrap();
        gpu.context.CopyResource(&t, src);
        Ok(t)
    }
}

/// One WGC frame (after `frames` deliveries or 1.5 s) in `format`, as a GPU copy, plus
/// how many frames arrived in that time.
fn wgc_grab(
    gpu: &GpuDevice,
    hmon: isize,
    format: DirectXPixelFormat,
) -> Result<(ID3D11Texture2D, u32), String> {
    let item = item_for(hmon).map_err(|e| e.to_string())?;
    let size = item.Size().map_err(|e| e.to_string())?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, format, 2, size)
        .map_err(|e| format!("CreateFreeThreaded {e}"))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| e.to_string())?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    let latest: Arc<Mutex<Option<SendTex>>> = Arc::new(Mutex::new(None));
    let count = Arc::new(AtomicU32::new(0));
    let (l2, c2) = (latest.clone(), count.clone());
    let device = gpu.device.clone();
    let context = gpu.context.clone();
    let device = SendDev(device, context);
    let handler = windows::Foundation::TypedEventHandler::<
        Direct3D11CaptureFramePool,
        windows::core::IInspectable,
    >::new(move |pool, _| {
        let dev = &device;
        let Some(pool) = pool.as_ref() else {
            return Ok(());
        };
        if let Ok(frame) = pool.TryGetNextFrame() {
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut d) };
            d.MiscFlags = 0;
            d.Usage = D3D11_USAGE_DEFAULT;
            d.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
            d.CPUAccessFlags = 0;
            let mut t = None;
            unsafe {
                dev.0.CreateTexture2D(&d, None, Some(&mut t))?;
                let t = t.unwrap();
                dev.1.CopyResource(&t, &tex);
                *l2.lock().unwrap() = Some(SendTex(t));
            }
            c2.fetch_add(1, Ordering::SeqCst);
            let _ = frame.Close();
        }
        Ok(())
    });
    let token = pool.FrameArrived(&handler).map_err(|e| e.to_string())?;
    session.StartCapture().map_err(|e| e.to_string())?;
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1500) && count.load(Ordering::SeqCst) < 3 {
        pump(Duration::from_millis(20));
    }
    let _ = pool.RemoveFrameArrived(token);
    let _ = session.Close();
    let _ = pool.Close();
    let n = count.load(Ordering::SeqCst);
    let tex = latest.lock().unwrap().take().map(|t| t.0);
    tex.map(|t| (t, n))
        .ok_or_else(|| format!("no frame in 1.5 s (format {})", format.0))
}

struct SendDev(ID3D11Device, ID3D11DeviceContext);
// SAFETY: the context is multithread-protected (`GpuDevice::create`).
unsafe impl Send for SendDev {}
unsafe impl Sync for SendDev {}

fn read_rgba(gpu: &GpuDevice, tex: &ID3D11Texture2D) -> Result<(u32, u32, Vec<[f32; 4]>), String> {
    let st = copy_of(gpu, tex, true)?;
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { st.GetDesc(&mut d) };
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        gpu.context
            .Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| e.to_string())?;
    }
    let mut out = Vec::with_capacity((d.Width * d.Height) as usize);
    for y in 0..d.Height {
        let row = unsafe { (m.pData as *const u8).add((y * m.RowPitch) as usize) };
        for x in 0..d.Width {
            let px = match d.Format {
                DXGI_FORMAT_R16G16B16A16_FLOAT => {
                    let p = unsafe {
                        std::slice::from_raw_parts(row.add(x as usize * 8) as *const u16, 4)
                    };
                    [half(p[0]), half(p[1]), half(p[2]), half(p[3])]
                }
                _ => {
                    let p = unsafe { std::slice::from_raw_parts(row.add(x as usize * 4), 4) };
                    // B8G8R8A8: report as R, G, B, A in 0..=255.
                    [p[2] as f32, p[1] as f32, p[0] as f32, p[3] as f32]
                }
            };
            out.push(px);
        }
    }
    unsafe { gpu.context.Unmap(&st, 0) };
    Ok((d.Width, d.Height, out))
}

fn half(h: u16) -> f32 {
    let s = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((h >> 10) & 0x1f) as i32;
    let m = (h & 0x3ff) as f32;
    s * match e {
        0 => m / 1024.0 * 2f32.powi(-14),
        31 => f32::INFINITY,
        _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

fn to_half(f: f32) -> u16 {
    let b = f.to_bits();
    let s = ((b >> 16) & 0x8000) as u16;
    let e = ((b >> 23) & 0xff) as i32 - 127 + 15;
    let m = b & 0x7f_ffff;
    if e <= 0 {
        return s;
    }
    if e >= 31 {
        return s | 0x7c00;
    }
    s | ((e as u16) << 10) | ((m >> 13) as u16)
}

fn region_mean(px: &[[f32; 4]], w: u32, x0: u32, y0: u32, n: u32) -> [f32; 3] {
    let mut s = [0f64; 3];
    for y in y0..y0 + n {
        for x in x0..x0 + n {
            let p = px[(y * w + x) as usize];
            for c in 0..3 {
                s[c] += p[c] as f64;
            }
        }
    }
    let k = (n * n) as f64;
    [(s[0] / k) as f32, (s[1] / k) as f32, (s[2] / k) as f32]
}

fn capture_monitor(gpu: &GpuDevice, hmon: isize, name: &str) -> Result<Captured, String> {
    let (win, at) = patch_window(hmon)?;
    let r = (|| {
        let (bgra, nb) = wgc_grab(gpu, hmon, DirectXPixelFormat::B8G8R8A8UIntNormalized)?;
        let (fp16, nf) = wgc_grab(gpu, hmon, DirectXPixelFormat::R16G16B16A16Float)?;
        let (w, h, pb) = read_rgba(gpu, &bgra)?;
        let (_, _, pf) = read_rgba(gpu, &fp16)?;
        let mut fd = D3D11_TEXTURE2D_DESC::default();
        unsafe { fp16.GetDesc(&mut fd) };
        // DPI: captured pixels equal physical pixels, the patch window was placed in
        // physical coordinates only if the probe is DPI aware; sample its middle.
        let (px, py) = (at.left as u32 + 40, at.top as u32 + 40);
        let mb = region_mean(&pb, w, px, py, 80);
        let mf = region_mean(&pf, w, px, py, 80);
        let mut maxv = 0f32;
        for p in &pf {
            maxv = maxv.max(p[0]).max(p[1]).max(p[2]);
        }
        println!(
            "{name}: {w}x{h}; WGC B8G8R8A8 frames {nb}, R16G16B16A16Float frames {nf} (texture format {}); \
             patch sRGB {PATCH_SRGB} reads BGRA8 {:.2}/{:.2}/{:.2}, FP16 scRGB {:.4}/{:.4}/{:.4} \
             (expected 0.2159 = {:.2} nits); FP16 frame max {maxv:.4}",
            fd.Format.0,
            mb[0],
            mb[1],
            mb[2],
            mf[0],
            mf[1],
            mf[2],
            0.2159 * 80.0
        );
        Ok(Captured {
            width: w,
            height: h,
            bgra,
            fp16,
            patch: (px, py),
        })
    })();
    unsafe {
        let _ = DestroyWindow(win);
    }
    pump(Duration::from_millis(50));
    r
}

fn find_output(gpu: &GpuDevice, hmon: isize) -> Option<IDXGIOutput5> {
    let adapter = unsafe { gpu.device.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()? };
    let mut i = 0;
    while let Ok(o) = unsafe { adapter.EnumOutputs(i) } {
        if let Ok(d) = unsafe { o.GetDesc() }
            && d.Monitor.0 as isize == hmon
        {
            return o.cast().ok();
        }
        i += 1;
    }
    None
}

fn duplication(gpu: &GpuDevice, hmon: isize, name: &str) {
    let Some(out) = find_output(gpu, hmon) else {
        println!("{name}: duplication: output not on this adapter");
        return;
    };
    for (label, ctx) in [
        ("per-monitor v2", DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2),
        ("unaware", DPI_AWARENESS_CONTEXT_UNAWARE),
    ] {
        let old = unsafe { SetThreadDpiAwarenessContext(ctx) };
        let dev: IUnknown = gpu.device.cast().unwrap();
        let r = unsafe { out.DuplicateOutput1(&dev, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT]) };
        match r {
            Ok(dup) => {
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res = None;
                let got = unsafe { dup.AcquireNextFrame(500, &mut info, &mut res) };
                let fmt = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()).map(|t| {
                    let mut d = D3D11_TEXTURE2D_DESC::default();
                    unsafe { t.GetDesc(&mut d) };
                    d.Format.0
                });
                let dd = unsafe { dup.GetDesc() };
                println!(
                    "{name}: DuplicateOutput1 FP16 ({label}) ok, desc format {}, frame {:?} format {:?}",
                    dd.ModeDesc.Format.0,
                    got.as_ref().map_err(|e| format!("0x{:08x}", e.code().0)),
                    fmt
                );
                if got.is_ok() {
                    let _ = unsafe { dup.ReleaseFrame() };
                }
            }
            Err(e) => println!(
                "{name}: DuplicateOutput1 FP16 ({label}) failed 0x{:08x}",
                e.code().0
            ),
        }
        unsafe { SetThreadDpiAwarenessContext(old) };
    }
}

// ---------------------------------------------------------------- B4 converter

const HLSL: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer C : register(b0) { float sdr_scale; float white; float2 pad; };
RWByteAddressBuffer counter : register(u0);

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
float srgb(float c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}
// scRGB (linear BT.709, 1.0 = 80 nits) to sRGB, SDR white mapped to 1.0.
float4 ps_bgra(float4 pos : SV_Position) : SV_Target {
    float3 c = src.Load(int3(pos.xy, 0)).rgb * sdr_scale;
    return float4(srgb(c.r), srgb(c.g), srgb(c.b), 1);
}
static const float3x3 to2020 = {
    0.627404, 0.329283, 0.043313,
    0.069097, 0.919540, 0.011362,
    0.016391, 0.088013, 0.895595 };
float3 pq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1 + 18.6875 * p), 78.84375);
}
float3 rgbpq(int2 p) {
    float3 c = max(src.Load(int3(p, 0)).rgb, 0);
    return pq(mul(to2020, c) * 80.0);
}
float luma(float3 e) { return dot(e, float3(0.2627, 0.6780, 0.0593)); }
// P010 luma plane, 10-bit limited range in the high bits.
float ps_y(float4 pos : SV_Position) : SV_Target {
    return (64.0 + 876.0 * luma(rgbpq(int2(pos.xy)))) * 64.0 / 65535.0;
}
float2 ps_uv(float4 pos : SV_Position) : SV_Target {
    int2 b = int2(pos.xy) * 2;
    float3 e = (rgbpq(b) + rgbpq(b + int2(1, 0)) + rgbpq(b + int2(0, 1)) + rgbpq(b + int2(1, 1))) * 0.25;
    float y = luma(e);
    float cb = (e.b - y) / 1.8814;
    float cr = (e.r - y) / 1.4746;
    return float2(512.0 + 896.0 * cb, 512.0 + 896.0 * cr) * 64.0 / 65535.0;
}
groupshared uint hits;
// Pixels above 1.1 x SDR white on a 1/4-res grid.
[numthreads(16, 16, 1)]
void cs_lum(uint3 id : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    if (gi == 0) hits = 0;
    GroupMemoryBarrierWithGroupSync();
    uint w, h;
    src.GetDimensions(w, h);
    uint2 p = id.xy * 4;
    if (p.x < w && p.y < h) {
        float3 c = src.Load(int3(p, 0)).rgb;
        if (dot(c, float3(0.2126, 0.7152, 0.0722)) > 1.1 * white) InterlockedAdd(hits, 1);
    }
    GroupMemoryBarrierWithGroupSync();
    if (gi == 0 && hits > 0) counter.InterlockedAdd(0, hits);
}
"#;

pub struct Shaders {
    vs: ID3D11VertexShader,
    bgra: ID3D11PixelShader,
    y: ID3D11PixelShader,
    uv: ID3D11PixelShader,
    lum: ID3D11ComputeShader,
    cb: ID3D11Buffer,
}

type D3DCompileFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    PCSTR,
    *const c_void,
    *mut c_void,
    PCSTR,
    PCSTR,
    u32,
    u32,
    *mut Option<ID3DBlob>,
    *mut Option<ID3DBlob>,
) -> HRESULT;

impl Shaders {
    fn compile(gpu: &GpuDevice) -> Result<Shaders, String> {
        let t0 = Instant::now();
        let mut buf = [0u16; 260];
        let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        let path = format!(
            "{}\\d3dcompiler_47.dll",
            String::from_utf16_lossy(&buf[..n])
        );
        let module =
            unsafe { LoadLibraryExW(&HSTRING::from(&path), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|e| format!("load {path}: {e}"))?;
        let f = unsafe { GetProcAddress(module, s!("D3DCompile")) }.ok_or("no D3DCompile")?;
        let f: D3DCompileFn = unsafe { std::mem::transmute(f) };
        let load = t0.elapsed();
        let compile = |entry: PCSTR, target: PCSTR| -> Result<Vec<u8>, String> {
            let (mut blob, mut err) = (None, None);
            let hr = unsafe {
                f(
                    HLSL.as_ptr().cast(),
                    HLSL.len(),
                    PCSTR::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    entry,
                    target,
                    D3DCOMPILE_OPTIMIZATION_LEVEL3,
                    0,
                    &mut blob,
                    &mut err,
                )
            };
            if hr.is_err() {
                let msg = err
                    .map(|e| unsafe {
                        String::from_utf8_lossy(std::slice::from_raw_parts(
                            e.GetBufferPointer() as *const u8,
                            e.GetBufferSize(),
                        ))
                        .into_owned()
                    })
                    .unwrap_or_default();
                return Err(format!("compile 0x{:08x}: {msg}", hr.0));
            }
            let b = blob.ok_or("no blob")?;
            Ok(unsafe {
                std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
                    .to_vec()
            })
        };
        let vsb = compile(s!("vs"), s!("vs_5_0"))?;
        let bb = compile(s!("ps_bgra"), s!("ps_5_0"))?;
        let yb = compile(s!("ps_y"), s!("ps_5_0"))?;
        let uvb = compile(s!("ps_uv"), s!("ps_5_0"))?;
        let lb = compile(s!("cs_lum"), s!("cs_5_0"))?;
        let all = t0.elapsed();
        println!(
            "d3dcompiler_47 full-path load {:.1} ms; 5 shaders compiled in {:.1} ms",
            load.as_secs_f64() * 1e3,
            (all - load).as_secs_f64() * 1e3
        );
        let d = &gpu.device;
        let (mut vs, mut bgra, mut y, mut uv, mut lum, mut cb) =
            (None, None, None, None, None, None);
        unsafe {
            d.CreateVertexShader(&vsb, None, Some(&mut vs))
                .map_err(|e| e.to_string())?;
            d.CreatePixelShader(&bb, None, Some(&mut bgra))
                .map_err(|e| e.to_string())?;
            d.CreatePixelShader(&yb, None, Some(&mut y))
                .map_err(|e| e.to_string())?;
            d.CreatePixelShader(&uvb, None, Some(&mut uv))
                .map_err(|e| e.to_string())?;
            d.CreateComputeShader(&lb, None, Some(&mut lum))
                .map_err(|e| e.to_string())?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            d.CreateBuffer(&desc, None, Some(&mut cb))
                .map_err(|e| e.to_string())?;
        }
        Ok(Shaders {
            vs: vs.unwrap(),
            bgra: bgra.unwrap(),
            y: y.unwrap(),
            uv: uv.unwrap(),
            lum: lum.unwrap(),
            cb: cb.unwrap(),
        })
    }
}

/// Per-size resources for one conversion target set.
struct Conv {
    w: u32,
    h: u32,
    bgra: ID3D11Texture2D,
    bgra_rtv: ID3D11RenderTargetView,
    p010: Option<(
        ID3D11Texture2D,
        ID3D11RenderTargetView,
        ID3D11RenderTargetView,
    )>,
    counter: ID3D11Buffer,
    counter_uav: ID3D11UnorderedAccessView,
    staging: [ID3D11Buffer; 2],
    turn: usize,
}

fn tex(
    gpu: &GpuDevice,
    w: u32,
    h: u32,
    f: DXGI_FORMAT,
    bind: u32,
) -> Result<ID3D11Texture2D, String> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: f,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        ..Default::default()
    };
    let mut t = None;
    unsafe { gpu.device.CreateTexture2D(&d, None, Some(&mut t)) }
        .map_err(|e| format!("texture {}: {e}", f.0))?;
    Ok(t.unwrap())
}

fn rtv(
    gpu: &GpuDevice,
    t: &ID3D11Texture2D,
    f: DXGI_FORMAT,
) -> Result<ID3D11RenderTargetView, String> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: f,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    let mut v = None;
    unsafe {
        gpu.device
            .CreateRenderTargetView(t, Some(&desc), Some(&mut v))
    }
    .map_err(|e| format!("rtv {}: {e}", f.0))?;
    Ok(v.unwrap())
}

impl Conv {
    fn new(gpu: &GpuDevice, w: u32, h: u32, p010: bool) -> Result<Conv, String> {
        let rt = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let bgra = tex(gpu, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, rt)?;
        let bgra_rtv = rtv(gpu, &bgra, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let p010 = if p010 {
            let t = tex(
                gpu,
                w,
                h,
                DXGI_FORMAT_P010,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let y = rtv(gpu, &t, DXGI_FORMAT_R16_UNORM)?;
            let uv = rtv(gpu, &t, DXGI_FORMAT_R16G16_UNORM)?;
            Some((t, y, uv))
        } else {
            None
        };
        let mut counter = None;
        let mut uav = None;
        let mut st = [None, None];
        unsafe {
            let d = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
                ..Default::default()
            };
            gpu.device
                .CreateBuffer(&d, None, Some(&mut counter))
                .map_err(|e| e.to_string())?;
            let ud = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 4,
                        Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                    },
                },
            };
            gpu.device
                .CreateUnorderedAccessView(counter.as_ref().unwrap(), Some(&ud), Some(&mut uav))
                .map_err(|e| e.to_string())?;
            for s in &mut st {
                let d = D3D11_BUFFER_DESC {
                    ByteWidth: 16,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                };
                gpu.device
                    .CreateBuffer(&d, None, Some(s))
                    .map_err(|e| e.to_string())?;
            }
        }
        let [a, b] = st;
        Ok(Conv {
            w,
            h,
            bgra,
            bgra_rtv,
            p010,
            counter: counter.unwrap(),
            counter_uav: uav.unwrap(),
            staging: [a.unwrap(), b.unwrap()],
            turn: 0,
        })
    }
}

fn srv(gpu: &GpuDevice, t: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView, String> {
    let mut v = None;
    unsafe { gpu.device.CreateShaderResourceView(t, None, Some(&mut v)) }
        .map_err(|e| e.to_string())?;
    Ok(v.unwrap())
}

fn set_cb(gpu: &GpuDevice, sh: &Shaders, sdr_white: f32) {
    let data = [80.0 / sdr_white, sdr_white / 80.0, 0.0, 0.0];
    unsafe {
        gpu.context
            .UpdateSubresource(&sh.cb, 0, None, data.as_ptr().cast(), 0, 0)
    };
}

fn draw(
    gpu: &GpuDevice,
    sh: &Shaders,
    src: &ID3D11ShaderResourceView,
    ps: &ID3D11PixelShader,
    rt: &ID3D11RenderTargetView,
    w: u32,
    h: u32,
) {
    let c = &gpu.context;
    let vp = D3D11_VIEWPORT {
        Width: w as f32,
        Height: h as f32,
        MaxDepth: 1.0,
        ..Default::default()
    };
    unsafe {
        c.OMSetRenderTargets(Some(&[Some(rt.clone())]), None);
        c.RSSetViewports(Some(&[vp]));
        c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        c.IASetInputLayout(None);
        c.VSSetShader(&sh.vs, None);
        c.PSSetShader(ps, None);
        c.PSSetShaderResources(0, Some(&[Some(src.clone())]));
        c.PSSetConstantBuffers(0, Some(&[Some(sh.cb.clone())]));
        c.Draw(3, 0);
        c.PSSetShaderResources(0, Some(&[None]));
        c.OMSetRenderTargets(None, None);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Work {
    Copy,
    Bgra,
    P010,
    Lum,
}

/// Records `work` on `src` into `cv`. `copy_src` is the BGRA8 frame for `Copy`.
fn work(
    gpu: &GpuDevice,
    sh: &Shaders,
    cv: &mut Conv,
    src: &ID3D11ShaderResourceView,
    copy_src: Option<&ID3D11Texture2D>,
    w: Work,
) {
    let c = &gpu.context;
    match w {
        Work::Copy => unsafe { c.CopyResource(&cv.bgra, copy_src.unwrap()) },
        Work::Bgra => draw(gpu, sh, src, &sh.bgra, &cv.bgra_rtv, cv.w, cv.h),
        Work::P010 => {
            let (_, y, uv) = cv.p010.as_ref().unwrap();
            let (y, uv) = (y.clone(), uv.clone());
            draw(gpu, sh, src, &sh.y, &y, cv.w, cv.h);
            draw(gpu, sh, src, &sh.uv, &uv, cv.w / 2, cv.h / 2);
        }
        Work::Lum => unsafe {
            c.ClearUnorderedAccessViewUint(&cv.counter_uav, &[0; 4]);
            c.CSSetShader(&sh.lum, None);
            c.CSSetShaderResources(0, Some(&[Some(src.clone())]));
            c.CSSetConstantBuffers(0, Some(&[Some(sh.cb.clone())]));
            c.CSSetUnorderedAccessViews(0, 1, Some(&Some(cv.counter_uav.clone())), None);
            c.Dispatch((cv.w / 4).div_ceil(16), (cv.h / 4).div_ceil(16), 1);
            c.CSSetShaderResources(0, Some(&[None]));
            c.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            let s = &cv.staging[cv.turn];
            c.CopyResource(s, &cv.counter);
            cv.turn ^= 1;
        },
    }
}

/// The older staging buffer's count, without waiting (`None` while the GPU is busy).
fn lum_read(gpu: &GpuDevice, cv: &Conv) -> Option<u32> {
    lum_read_hr(gpu, cv).ok()
}

fn lum_read_hr(gpu: &GpuDevice, cv: &Conv) -> Result<u32, String> {
    let s = &cv.staging[cv.turn];
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        gpu.context
            .Map(
                s,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut m),
            )
            .map_err(|e| format!("0x{:08x}", e.code().0))?;
        let v = *(m.pData as *const u32);
        gpu.context.Unmap(s, 0);
        Ok(v)
    }
}

struct Timer {
    disjoint: ID3D11Query,
    a: ID3D11Query,
    b: ID3D11Query,
}

fn query(gpu: &GpuDevice, q: D3D11_QUERY) -> ID3D11Query {
    let mut out = None;
    let d = D3D11_QUERY_DESC {
        Query: q,
        MiscFlags: 0,
    };
    unsafe { gpu.device.CreateQuery(&d, Some(&mut out)).unwrap() };
    out.unwrap()
}

impl Timer {
    fn new(gpu: &GpuDevice) -> Timer {
        Timer {
            disjoint: query(gpu, D3D11_QUERY_TIMESTAMP_DISJOINT),
            a: query(gpu, D3D11_QUERY_TIMESTAMP),
            b: query(gpu, D3D11_QUERY_TIMESTAMP),
        }
    }
    fn begin(&self, gpu: &GpuDevice) {
        unsafe {
            gpu.context.Begin(&self.disjoint);
            gpu.context.End(&self.a);
        }
    }
    fn end(&self, gpu: &GpuDevice) {
        unsafe {
            gpu.context.End(&self.b);
            gpu.context.End(&self.disjoint);
        }
    }
    /// Milliseconds, or `None` while not ready (never waits).
    fn read(&self, gpu: &GpuDevice) -> Option<f64> {
        let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let (mut a, mut b) = (0u64, 0u64);
        unsafe {
            let c = &gpu.context;
            let f = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
            // S_FALSE (not ready) maps to Ok and leaves the data unwritten, so readiness
            // is "every value was written".
            let _ = c.GetData(
                &self.disjoint,
                Some(&mut dj as *mut _ as *mut c_void),
                std::mem::size_of_val(&dj) as u32,
                f,
            );
            let _ = c.GetData(&self.a, Some(&mut a as *mut _ as *mut c_void), 8, f);
            let _ = c.GetData(&self.b, Some(&mut b as *mut _ as *mut c_void), 8, f);
            if a == 0 || b == 0 {
                return None;
            }
        }
        if dj.Disjoint.as_bool() || dj.Frequency == 0 {
            return None;
        }
        Some((b.wrapping_sub(a)) as f64 * 1e3 / dj.Frequency as f64)
    }
    fn wait(&self, gpu: &GpuDevice) -> Option<f64> {
        unsafe { gpu.context.Flush() };
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(1) {
            if let Some(v) = self.read(gpu) {
                return Some(v);
            }
            std::thread::yield_now();
        }
        None
    }
}

fn converter(gpu: &GpuDevice, sh: &Shaders, c: &Captured) -> Result<(), String> {
    let sup = unsafe { gpu.device.CheckFormatSupport(DXGI_FORMAT_P010) }.unwrap_or(0);
    println!(
        "P010 CheckFormatSupport 0x{sup:x}: render target {}, texture2d {}",
        sup & D3D11_FORMAT_SUPPORT_RENDER_TARGET.0 as u32 != 0,
        sup & D3D11_FORMAT_SUPPORT_TEXTURE2D.0 as u32 != 0
    );
    let mut cv = Conv::new(gpu, c.width, c.height, true)?;
    let src = srv(gpu, &c.fp16)?;
    set_cb(gpu, sh, 80.0);
    // B5: identity error against the BGRA8 capture.
    work(gpu, sh, &mut cv, &src, None, Work::Bgra);
    let (w, _, conv) = read_rgba(gpu, &cv.bgra)?;
    let (_, _, cap) = read_rgba(gpu, &c.bgra)?;
    let (mut sum, mut max, mut n) = ([0f64; 3], [0f32; 3], 0usize);
    let mut over1 = 0usize;
    for (a, b) in conv.iter().zip(&cap) {
        for k in 0..3 {
            let d = (a[k] - b[k]).abs();
            sum[k] += d as f64;
            max[k] = max[k].max(d);
            if k == 0 && d > 1.0 {
                over1 += 1;
            }
        }
        n += 1;
    }
    let pc = region_mean(&conv, w, c.patch.0, c.patch.1, 80);
    println!(
        "B5 FP16->BGRA8 vs B8G8R8A8 capture, whole {}x{} frame: mean |diff| R/G/B {:.3}/{:.3}/{:.3}, \
         max {}/{}/{}, R pixels off by more than 1 code {:.4}%; patch after conversion {:.2}/{:.2}/{:.2}",
        c.width,
        c.height,
        sum[0] / n as f64,
        sum[1] / n as f64,
        sum[2] / n as f64,
        max[0],
        max[1],
        max[2],
        over1 as f64 * 100.0 / n as f64,
        pc[0],
        pc[1],
        pc[2]
    );
    // P010 of the patch.
    work(gpu, sh, &mut cv, &src, None, Work::P010);
    if let Some((p, _, _)) = &cv.p010 {
        let st = copy_of_p010(gpu, p)?;
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { gpu.context.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)) }
            .map_err(|e| e.to_string())?;
        let (x, y) = (c.patch.0 + 40, c.patch.1 + 40);
        let yv = unsafe {
            *((m.pData as *const u8).add((y * m.RowPitch + x * 2) as usize) as *const u16)
        } >> 6;
        let uvrow = c.height + y / 2;
        let uvp = unsafe {
            (m.pData as *const u8).add((uvrow * m.RowPitch + (x & !1) * 2) as usize) as *const u16
        };
        let (u, v) = unsafe { (*uvp >> 6, *uvp.add(1) >> 6) };
        unsafe { gpu.context.Unmap(&st, 0) };
        let pq = |n: f64| {
            let p = (n / 10000.0).powf(0.1593017578125);
            ((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p)).powf(78.84375)
        };
        let expect = 64.0 + 876.0 * pq(0.2158 * 80.0);
        println!("P010 of the patch: Y {yv} U {u} V {v} (expected Y {expect:.1}, U 512, V 512)");
    }
    // Costs at the capture size, waited one at a time.
    let mut bgra_src = copy_of(gpu, &c.bgra, false)?;
    if c.width != cv.w {
        bgra_src = cv.bgra.clone();
    }
    let t = Timer::new(gpu);
    for (label, wk) in [
        ("CopyResource BGRA8 (stage 1)", Work::Copy),
        ("FP16->BGRA8 shader", Work::Bgra),
        ("FP16->P010 PQ shader (2 passes)", Work::P010),
        ("luminance count (1/4 grid)", Work::Lum),
    ] {
        let mut v = Vec::new();
        for _ in 0..120 {
            t.begin(gpu);
            work(gpu, sh, &mut cv, &src, Some(&bgra_src), wk);
            t.end(gpu);
            if let Some(ms) = t.wait(gpu) {
                v.push(ms);
            }
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if v.is_empty() {
            println!("cost {label}: no timestamps");
        } else {
            println!(
                "cost {label} at {}x{}: median {:.3} ms, p95 {:.3} ms ({} samples)",
                cv.w,
                cv.h,
                v[v.len() / 2],
                v[v.len() * 95 / 100],
                v.len()
            );
        }
    }
    // The luminance stat read without a stall.
    work(gpu, sh, &mut cv, &src, None, Work::Lum);
    let ev = query(gpu, D3D11_QUERY_EVENT);
    unsafe { gpu.context.End(&ev) };
    work(gpu, sh, &mut cv, &src, None, Work::Lum);
    unsafe { gpu.context.Flush() };
    let t0 = Instant::now();
    let mut done = 0u32;
    while t0.elapsed() < Duration::from_millis(500) {
        let _ = unsafe {
            gpu.context.GetData(
                &ev,
                Some(&mut done as *mut _ as *mut c_void),
                4,
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
            )
        };
        if done != 0 {
            break;
        }
        std::thread::yield_now();
    }
    let ev_ms = t0.elapsed().as_secs_f64() * 1e3;
    let mut dnw = Err(String::new());
    while t0.elapsed() < Duration::from_millis(1000) {
        dnw = lum_read_hr(gpu, &cv);
        if dnw.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    println!(
        "B6 readback: event query signalled {} after {ev_ms:.2} ms; DO_NOT_WAIT map {} after {:.2} ms",
        done != 0,
        if dnw.is_ok() { "ok" } else { "still drawing" },
        t0.elapsed().as_secs_f64() * 1e3
    );
    std::thread::sleep(Duration::from_millis(30));
    let grid = (cv.w / 4) * (cv.h / 4);
    match lum_read_hr(gpu, &cv) {
        Ok(n) => println!(
            "B6 SDR desktop: {n} of {grid} grid pixels above 1.1 x SDR white (frac {:.5})",
            n as f64 / grid as f64
        ),
        Err(e) => println!("B6 luminance read: not ready after 30 ms ({e})"),
    }
    // A synthetic FP16 frame with a 4x SDR white patch: the probe's positive control.
    let synth = synthetic_fp16(gpu, cv.w, cv.h, 4.0, 0.25)?;
    let ssrv = srv(gpu, &synth)?;
    work(gpu, sh, &mut cv, &ssrv, None, Work::Lum);
    let ev = query(gpu, D3D11_QUERY_EVENT);
    unsafe { gpu.context.End(&ev) };
    work(gpu, sh, &mut cv, &ssrv, None, Work::Lum);
    unsafe { gpu.context.Flush() };
    let t0 = Instant::now();
    let mut done = 0u32;
    while done == 0 && t0.elapsed() < Duration::from_millis(500) {
        let _ = unsafe {
            gpu.context.GetData(
                &ev,
                Some(&mut done as *mut _ as *mut c_void),
                4,
                D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
            )
        };
    }
    match lum_read_hr(gpu, &cv) {
        Err(e) => println!("B6 synthetic read failed {e}"),
        Ok(n) => println!(
            "B6 synthetic FP16 frame, 1/16 of its area at 4x SDR white: frac {:.5} (expected 0.0625)",
            n as f64 / grid as f64
        ),
    }
    for (w, h) in [(2560u32, 1440u32), (3840, 2160)] {
        let mut cv = Conv::new(gpu, w, h, true)?;
        let synth = synthetic_fp16(gpu, w, h, 4.0, 0.25)?;
        let ssrv = srv(gpu, &synth)?;
        let t = Timer::new(gpu);
        for (label, wk) in [
            ("FP16->BGRA8", Work::Bgra),
            ("FP16->P010", Work::P010),
            ("luminance", Work::Lum),
        ] {
            let mut v = Vec::new();
            for _ in 0..120 {
                t.begin(gpu);
                work(gpu, sh, &mut cv, &ssrv, None, wk);
                t.end(gpu);
                if let Some(ms) = t.wait(gpu) {
                    v.push(ms);
                }
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if !v.is_empty() {
                println!(
                    "cost synthetic {label} at {w}x{h}: median {:.3} ms, p95 {:.3} ms",
                    v[v.len() / 2],
                    v[v.len() * 95 / 100]
                );
            }
        }
    }
    Ok(())
}

fn copy_of_p010(gpu: &GpuDevice, p: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { p.GetDesc(&mut d) };
    d.Usage = D3D11_USAGE_STAGING;
    d.BindFlags = 0;
    d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let mut t = None;
    unsafe {
        gpu.device
            .CreateTexture2D(&d, None, Some(&mut t))
            .map_err(|e| e.to_string())?;
        let t = t.unwrap();
        gpu.context.CopyResource(&t, p);
        Ok(t)
    }
}

/// FP16 frame of scRGB `base` gray with a centred patch of `patch_value` covering a
/// quarter of each side (1/16 of the area).
fn synthetic_fp16(
    gpu: &GpuDevice,
    w: u32,
    h: u32,
    patch_value: f32,
    base: f32,
) -> Result<ID3D11Texture2D, String> {
    let mut data = vec![0u16; (w * h * 4) as usize];
    let (pb, pp) = (to_half(base), to_half(patch_value));
    let one = to_half(1.0);
    for y in 0..h {
        for x in 0..w {
            let inside = x >= w * 3 / 8 && x < w * 5 / 8 && y >= h * 3 / 8 && y < h * 5 / 8;
            let v = if inside { pp } else { pb };
            let i = ((y * w + x) * 4) as usize;
            data[i] = v;
            data[i + 1] = v;
            data[i + 2] = v;
            data[i + 3] = one;
        }
    }
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr().cast(),
        SysMemPitch: w * 8,
        SysMemSlicePitch: 0,
    };
    let mut t = None;
    unsafe { gpu.device.CreateTexture2D(&d, Some(&init), Some(&mut t)) }
        .map_err(|e| e.to_string())?;
    Ok(t.unwrap())
}

fn video_processor(gpu: &GpuDevice, w: u32, h: u32) {
    let Ok(vd) = gpu.device.cast::<ID3D11VideoDevice>() else {
        println!("video processor: no ID3D11VideoDevice");
        return;
    };
    let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputWidth: w,
        InputHeight: h,
        OutputWidth: w,
        OutputHeight: h,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        ..Default::default()
    };
    match unsafe { vd.CreateVideoProcessorEnumerator(&desc) } {
        Ok(e) => {
            for (name, f) in [
                ("R16G16B16A16_FLOAT", DXGI_FORMAT_R16G16B16A16_FLOAT),
                ("P010", DXGI_FORMAT_P010),
                ("B8G8R8A8", DXGI_FORMAT_B8G8R8A8_UNORM),
            ] {
                let flags = unsafe { e.CheckVideoProcessorFormat(f) }.unwrap_or(0);
                println!(
                    "video processor {name}: input {}, output {}",
                    flags & 1 != 0,
                    flags & 2 != 0
                );
            }
        }
        Err(e) => println!("video processor enumerator: {e}"),
    }
}

// ---------------------------------------------------------------- B2 gate

fn gpu_3d_util() -> Option<(isize, PDH_HCOUNTER)> {
    let mut q = PDH_HQUERY::default();
    let mut c = PDH_HCOUNTER::default();
    unsafe {
        if PdhOpenQueryW(None, 0, &mut q) != 0 {
            return None;
        }
        if PdhAddEnglishCounterW(
            q,
            w!("\\GPU Engine(*engtype_3D)\\Utilization Percentage"),
            0,
            &mut c,
        ) != 0
        {
            return None;
        }
        PdhCollectQueryData(q);
    }
    Some((q.0 as isize, c))
}

fn util_read(q: isize, c: PDH_HCOUNTER) -> f64 {
    unsafe {
        PdhCollectQueryData(PDH_HQUERY(q as *mut _));
        let (mut size, mut n) = (0u32, 0u32);
        PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut n, None);
        let mut buf = vec![0u8; size as usize + 64];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut n, Some(items)) != 0 {
            return -1.0;
        }
        let mut sum = 0.0;
        for i in 0..n as usize {
            sum += (*items.add(i)).FmtValue.Anonymous.doubleValue;
        }
        sum
    }
}

struct GateState {
    conv: Conv,
    timers: Vec<Timer>,
    next: usize,
    ms: Vec<f64>,
    frames: u32,
    gaps: Vec<i64>,
    last: i64,
    srvs: Vec<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
}
struct SendGate(Mutex<GateState>, GpuRef);
struct GpuRef(*const GpuDevice, *const Shaders);
// SAFETY: the gate's frame handler only runs while `gate` holds both references alive,
// and the context is multithread-protected.
unsafe impl Send for SendGate {}
unsafe impl Sync for SendGate {}

/// Kills and reaps the spin3d child however `gate` ends, a panic included, so no probe
/// process is left behind.
struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn gate_state(st: &SendGate) -> std::sync::MutexGuard<'_, GateState> {
    st.0.lock().unwrap_or_else(|e| e.into_inner())
}

fn gate(gpu: &GpuDevice, sh: &Shaders, hmon: isize) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = ChildGuard(
        std::process::Command::new(&exe)
            .args(["spin3d", "64"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?,
    );
    let presents = Arc::new(AtomicU32::new(0));
    if let Some(out) = child.0.stdout.take() {
        let p = presents.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(n) = line.strip_prefix("presents ").and_then(|n| n.parse().ok()) {
                    p.store(n, Ordering::SeqCst);
                }
            }
        });
    }
    pump(Duration::from_millis(1500));
    let secs = 14u64;
    let r = (|| {
        for (label, fp16) in [
            ("stage 1 BGRA8 + CopyResource", false),
            ("FP16 + SdrFromHdrDisplay shader + luminance", true),
            ("stage 1 BGRA8 + CopyResource (again)", false),
        ] {
            let item = item_for(hmon).map_err(|e| e.to_string())?;
            let size = item.Size().map_err(|e| e.to_string())?;
            let fmt = if fp16 {
                DirectXPixelFormat::R16G16B16A16Float
            } else {
                DirectXPixelFormat::B8G8R8A8UIntNormalized
            };
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, fmt, 2, size)
                .map_err(|e| e.to_string())?;
            let session = pool
                .CreateCaptureSession(&item)
                .map_err(|e| e.to_string())?;
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            let st = Arc::new(SendGate(
                Mutex::new(GateState {
                    conv: Conv::new(gpu, size.Width as u32, size.Height as u32, false)?,
                    timers: (0..8).map(|_| Timer::new(gpu)).collect(),
                    next: 0,
                    ms: Vec::new(),
                    frames: 0,
                    gaps: Vec::new(),
                    last: 0,
                    srvs: Vec::new(),
                }),
                GpuRef(gpu, sh),
            ));
            set_cb(gpu, sh, 80.0);
            let s2 = st.clone();
            let handler = windows::Foundation::TypedEventHandler::<
                Direct3D11CaptureFramePool,
                windows::core::IInspectable,
            >::new(move |pool, _| {
                let Some(pool) = pool.as_ref() else {
                    return Ok(());
                };
                let Ok(frame) = pool.TryGetNextFrame() else {
                    return Ok(());
                };
                let gpu = unsafe { &*s2.1.0 };
                let sh = unsafe { &*s2.1.1 };
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let time = frame.SystemRelativeTime()?.Duration;
                let mut g = gate_state(&s2);
                // The view first, so a failure skips the frame before any timer starts.
                let view = if fp16 {
                    let raw = tex.as_raw();
                    match g.srvs.iter().position(|(t, _)| t.as_raw() == raw) {
                        Some(p) => Some(g.srvs[p].1.clone()),
                        None => {
                            let Ok(v) = srv(gpu, &tex) else {
                                drop(g);
                                let _ = frame.Close();
                                return Ok(());
                            };
                            g.srvs.push((tex.clone(), v.clone()));
                            Some(v)
                        }
                    }
                } else {
                    None
                };
                // Earlier timers first, without waiting.
                let n = g.timers.len();
                for k in 0..n {
                    if let Some(ms) = g.timers[k].read(gpu) {
                        g.ms.push(ms);
                    }
                }
                let i = g.next % n;
                g.next += 1;
                g.timers[i].begin(gpu);
                if let Some(view) = view {
                    let g = &mut *g;
                    work(gpu, sh, &mut g.conv, &view, None, Work::Bgra);
                    work(gpu, sh, &mut g.conv, &view, None, Work::Lum);
                    let _ = lum_read(gpu, &g.conv);
                } else {
                    unsafe { gpu.context.CopyResource(&g.conv.bgra, &tex) };
                }
                g.timers[i].end(gpu);
                g.frames += 1;
                if g.last != 0 {
                    let gap = time - g.last;
                    g.gaps.push(gap);
                }
                g.last = time;
                drop(g);
                let _ = frame.Close();
                Ok(())
            });
            let token = pool.FrameArrived(&handler).map_err(|e| e.to_string())?;
            let util = gpu_3d_util();
            session.StartCapture().map_err(|e| e.to_string())?;
            let t0 = Instant::now();
            let p0 = presents.load(Ordering::SeqCst);
            pump(Duration::from_secs(secs));
            let pn = presents.load(Ordering::SeqCst) - p0;
            let el = t0.elapsed().as_secs_f64();
            let u = util.map(|(q, c)| util_read(q, c)).unwrap_or(-1.0);
            let _ = pool.RemoveFrameArrived(token);
            let _ = session.Close();
            let _ = pool.Close();
            std::thread::sleep(Duration::from_millis(100));
            let g = gate_state(&st);
            let mut ms = g.ms.clone();
            ms.sort_by(f64::total_cmp);
            let (med, p95, mean) = if ms.is_empty() {
                (0.0, 0.0, 0.0)
            } else {
                (
                    ms[ms.len() / 2],
                    ms[ms.len() * 95 / 100],
                    ms.iter().sum::<f64>() / ms.len() as f64,
                )
            };
            let mut gaps = g.gaps.clone();
            gaps.sort();
            let medgap = gaps.get(gaps.len() / 2).copied().unwrap_or(0);
            let long = gaps.iter().filter(|&&x| x * 2 > medgap * 3).count();
            println!(
                "gate {label}: {}x{} for {el:.1} s: {} frames ({:.1} fps), median gap {:.2} ms,                  gaps over 1.5x median {long}; spin3d presents {pn};                  GPU time per frame mean {mean:.3} ms median {med:.3} p95 {p95:.3} ({} timed),                  3D engine utilization (all processes) {u:.1}%",
                size.Width,
                size.Height,
                g.frames,
                g.frames as f64 / el,
                medgap as f64 / 1e4,
                ms.len()
            );
        }
        Ok(())
    })();
    drop(child);
    r
}

// ---------------------------------------------------------------- B3 encoder

const AV1_MAIN_420_10: u32 = 2;

fn hw_av1() -> Result<IMFTransform, String> {
    unsafe {
        mf_start();
        let out = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_AV1,
        };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out),
            &mut acts,
            &mut n,
        )
        .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("no hardware AV1 encoder".into());
        }
        let list = std::slice::from_raw_parts(acts, n as usize);
        let act = list[0].clone().unwrap();
        let mut len = 0;
        let mut name = windows::core::PWSTR::null();
        let _ = act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len);
        if !name.is_null() {
            println!("AV1 encoder: {}", name.to_string().unwrap_or_default());
            CoTaskMemFree(Some(name.0 as _));
        }
        let t: IMFTransform = act.ActivateObject().map_err(|e| e.to_string())?;
        if let Ok(a) = t.GetAttributes() {
            let _ = a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        }
        // The array owns one reference per entry: release each, then the array.
        for i in 0..n as usize {
            drop(std::ptr::read(acts.add(i)));
        }
        CoTaskMemFree(Some(acts as _));
        Ok(t)
    }
}

use windows::Win32::System::Com::CoTaskMemFree;

fn mf_start() {
    let _ = dejavu_win::mf::ensure_started();
}

fn video_type(sub: &GUID, w: u32, h: u32, hdr: bool) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, sub)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (30u64 << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if hdr {
            t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0 as u32)?;
            t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0 as u32)?;
            t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            t.SetUINT32(&MF_MT_MAX_LUMINANCE_LEVEL, 1000)?;
            t.SetUINT32(&MF_MT_MAX_FRAME_AVERAGE_LUMINANCE_LEVEL, 400)?;
        }
        Ok(t)
    }
}

fn av1_out(w: u32, h: u32, hdr: bool, profile: Option<u32>) -> windows::core::Result<IMFMediaType> {
    let t = video_type(&MFVideoFormat_AV1, w, h, hdr)?;
    unsafe {
        t.SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)?;
        if let Some(p) = profile {
            t.SetUINT32(&MF_MT_VIDEO_PROFILE, p)?;
        }
    }
    Ok(t)
}

fn guid_name(g: &GUID) -> String {
    let known = [
        (MFVideoFormat_NV12, "NV12"),
        (MFVideoFormat_P010, "P010"),
        (MFVideoFormat_ARGB32, "ARGB32"),
        (MFVideoFormat_RGB32, "RGB32"),
        (MFVideoFormat_A2R10G10B10, "A2R10G10B10"),
        (MFVideoFormat_AYUV, "AYUV"),
        (MFVideoFormat_YUY2, "YUY2"),
        (MFVideoFormat_IYUV, "IYUV"),
        (MFVideoFormat_I420, "I420"),
        (MFVideoFormat_A16B16G16R16F, "A16B16G16R16F"),
        (MFVideoFormat_Y410, "Y410"),
    ];
    known
        .iter()
        .find(|(k, _)| k == g)
        .map(|(_, n)| n.to_string())
        .unwrap_or_else(|| format!("{g:?}"))
}

fn encoder_types() -> Result<(), String> {
    let (w, h) = (1280, 720);
    for (label, profile) in [
        ("Main 10 profile", Some(AV1_MAIN_420_10)),
        ("no profile", None),
    ] {
        let t = hw_av1()?;
        let out = av1_out(w, h, true, profile).map_err(|e| e.to_string())?;
        let r = unsafe { t.SetOutputType(0, &out, 0) };
        println!(
            "AV1 SetOutputType with HDR10 tags ({label}): {:?}",
            r.as_ref().map_err(|e| format!("0x{:08x}", e.code().0))
        );
        let mut subs = Vec::new();
        let mut i = 0;
        while let Ok(it) = unsafe { t.GetInputAvailableType(0, i) } {
            if let Ok(g) = unsafe { it.GetGUID(&MF_MT_SUBTYPE) } {
                subs.push(guid_name(&g));
            }
            i += 1;
        }
        println!("AV1 input types offered ({label}): {}", subs.join(", "));
        for (name, sub) in [
            ("P010", MFVideoFormat_P010),
            ("A2R10G10B10", MFVideoFormat_A2R10G10B10),
            ("NV12", MFVideoFormat_NV12),
            ("ARGB32", MFVideoFormat_ARGB32),
        ] {
            for hdr in [true, false] {
                let it = video_type(&sub, w, h, hdr).map_err(|e| e.to_string())?;
                let r = unsafe { t.SetInputType(0, &it, MFT_SET_TYPE_TEST_ONLY.0 as u32) };
                println!(
                    "AV1 ({label}) SetInputType {name} {}: {}",
                    if hdr { "with HDR10 tags" } else { "untagged" },
                    match r {
                        Ok(()) => "accepted".to_string(),
                        Err(e) => format!("refused 0x{:08x}", e.code().0),
                    }
                );
            }
        }
    }
    Ok(())
}

/// 3 s of 203-nit gray (scRGB 2.5375) with a 1000-nit centre patch, through the
/// converter into P010 GPU samples and the hardware AV1 encoder.
fn write_hdr10(
    gpu: &GpuDevice,
    sh: &Shaders,
    path: &Path,
    fragmented: bool,
) -> Result<u32, String> {
    let (w, h, frames) = (1280u32, 720u32, 90u32);
    let _ = std::fs::remove_file(path);
    let mut cv = Conv::new(gpu, w, h, true)?;
    let gray = synthetic_fp16(gpu, w, h, 12.5, 2.5375)?;
    let gsrv = srv(gpu, &gray)?;
    set_cb(gpu, sh, 80.0);
    unsafe {
        let attrs = dejavu_win::mf::sink_writer_attrs(fragmented, Some(&gpu.manager), true);
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)
            .map_err(|e| format!("writer {e}"))?;
        let out = av1_out(w, h, true, Some(AV1_MAIN_420_10)).map_err(|e| e.to_string())?;
        let stream = writer
            .AddStream(&out)
            .map_err(|e| format!("AddStream {e}"))?;
        let inp = video_type(&MFVideoFormat_P010, w, h, true).map_err(|e| e.to_string())?;
        writer
            .SetInputMediaType(stream, &inp, None)
            .map_err(|e| format!("SetInputMediaType 0x{:08x}", e.code().0))?;
        writer
            .BeginWriting()
            .map_err(|e| format!("BeginWriting {e}"))?;
        let dur = 10_000_000i64 / 30;
        for i in 0..frames {
            let t = tex(
                gpu,
                w,
                h,
                DXGI_FORMAT_P010,
                D3D11_BIND_RENDER_TARGET.0 as u32,
            )?;
            let y = rtv(gpu, &t, DXGI_FORMAT_R16_UNORM)?;
            let uv = rtv(gpu, &t, DXGI_FORMAT_R16G16_UNORM)?;
            cv.p010 = Some((t.clone(), y, uv));
            work(gpu, sh, &mut cv, &gsrv, None, Work::P010);
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &t, 0, false)
                .map_err(|e| e.to_string())?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                let len = b2.GetContiguousLength().unwrap_or(0);
                let _ = buf.SetCurrentLength(len);
            }
            let sample = MFCreateSample().map_err(|e| e.to_string())?;
            sample.AddBuffer(&buf).map_err(|e| e.to_string())?;
            sample
                .SetSampleTime(i as i64 * dur)
                .map_err(|e| e.to_string())?;
            sample.SetSampleDuration(dur).map_err(|e| e.to_string())?;
            writer
                .WriteSample(stream, &sample)
                .map_err(|e| format!("WriteSample {i}: 0x{:08x}", e.code().0))?;
        }
        writer
            .Finalize()
            .map_err(|e| format!("Finalize 0x{:08x}", e.code().0))?;
    }
    Ok(frames)
}

fn report_file(path: &Path) {
    match dejavu_core::mp4::video_format_path(path) {
        Ok(Some(v)) => println!(
            "{}: mp4::video_format codec {} bit depth {} colour {:?}",
            path.display(),
            String::from_utf8_lossy(&v.codec),
            v.bit_depth,
            v.colour
        ),
        Ok(None) => println!("{}: mp4::video_format: no video track", path.display()),
        Err(e) => println!("{}: mp4::video_format error {e:?}", path.display()),
    }
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,profile,pix_fmt,color_space,color_transfer,color_primaries,color_range,nb_read_frames",
            "-count_frames",
            "-of",
            "compact",
        ])
        .arg(path)
        .output();
    match out {
        Ok(o) => println!(
            "{}: ffprobe {}{}",
            path.display(),
            String::from_utf8_lossy(&o.stdout).trim(),
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => println!("ffprobe: {e}"),
    }
}
