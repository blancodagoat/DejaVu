//! System32 DLL pinning and the two d3d11 exports, resolved at run time so a
//! game-folder `d3d11.dll`/`dxgi.dll` shim (ReShade) never loads into the process.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, ID3D11Device, ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice, IDXGIFactory1, IDXGIFactory4};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, SetDefaultDllDirectories,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{GUID, HRESULT, HSTRING, IInspectable, Interface, PCSTR, Result, s};

/// Restricts DLL search to System32 process-wide, then loads d3d11 and dxgi by full
/// System32 path. The first half also covers d3d11's own dxgi import (issue #3).
pub fn pin_system_dlls() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    let _ = d3d11();
    let _ = load_system("dxgi.dll");
}

/// `D3D11CreateDevice` on the default adapter, hardware driver, default feature levels.
pub fn d3d11_create_device(
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    d3d11_create_device_on(None, flags)
}

/// `D3D11CreateDevice` on `adapter` (driver type unknown, as the API requires), or on
/// the default adapter with the hardware driver when `None`. Default feature levels.
pub fn d3d11_create_device_on(
    adapter: Option<&IDXGIAdapter>,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    type CreateDevice = unsafe extern "system" fn(
        adapter: *mut c_void,
        driver: i32,
        software: *mut c_void,
        flags: u32,
        levels: *const D3D_FEATURE_LEVEL,
        count: u32,
        sdk: u32,
        device: *mut Option<ID3D11Device>,
        level: *mut D3D_FEATURE_LEVEL,
        context: *mut Option<ID3D11DeviceContext>,
    ) -> HRESULT;
    let f: CreateDevice = unsafe { std::mem::transmute(export(s!("D3D11CreateDevice"))?) };
    let (mut device, mut context) = (None, None);
    unsafe {
        f(
            adapter.map_or(std::ptr::null_mut(), |a| a.as_raw()),
            match adapter {
                Some(_) => D3D_DRIVER_TYPE_UNKNOWN.0,
                None => D3D_DRIVER_TYPE_HARDWARE.0,
            },
            std::ptr::null_mut(),
            flags.0,
            std::ptr::null(),
            0,
            D3D11_SDK_VERSION,
            &mut device,
            std::ptr::null_mut(),
            &mut context,
        )
        .ok()?;
    }
    Ok((device.ok_or(E_POINTER)?, context.ok_or(E_POINTER)?))
}

/// `CreateDXGIFactory1` from the System32 dxgi module.
pub fn create_dxgi_factory1() -> Result<IDXGIFactory1> {
    type Create = unsafe extern "system" fn(riid: *const GUID, out: *mut *mut c_void) -> HRESULT;
    let module = load_system("dxgi.dll")?;
    let f = unsafe { GetProcAddress(module, s!("CreateDXGIFactory1")) }
        .ok_or_else(windows::core::Error::from_thread)?;
    let f: Create = unsafe { std::mem::transmute(f) };
    let mut raw = std::ptr::null_mut();
    unsafe { f(&IDXGIFactory1::IID, &mut raw).ok()? };
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    Ok(unsafe { IDXGIFactory1::from_raw(raw) })
}

/// The WARP software adapter (`IDXGIFactory4::EnumWarpAdapter`): a D3D11 rasterizer
/// on the CPU with no video decode or encode hardware behind it.
pub fn warp_adapter() -> Result<IDXGIAdapter> {
    let factory: IDXGIFactory4 = create_dxgi_factory1()?.cast()?;
    unsafe { factory.EnumWarpAdapter() }
}

/// `CreateDirect3D11DeviceFromDXGIDevice`: the WinRT `IDirect3DDevice` for WGC.
pub fn create_direct3d11_device_from_dxgi(dxgi: &IDXGIDevice) -> Result<IInspectable> {
    type FromDxgi =
        unsafe extern "system" fn(dxgi: *mut c_void, out: *mut Option<IInspectable>) -> HRESULT;
    let f: FromDxgi =
        unsafe { std::mem::transmute(export(s!("CreateDirect3D11DeviceFromDXGIDevice"))?) };
    let mut out = None;
    unsafe { f(dxgi.as_raw(), &mut out).ok()? };
    Ok(out.ok_or(E_POINTER)?)
}

/// The System32 d3d11 module, loaded once (as `isize`: HMODULE is not `Send`).
fn d3d11() -> Result<HMODULE> {
    static MODULE: OnceLock<std::result::Result<isize, HRESULT>> = OnceLock::new();
    let m = MODULE.get_or_init(|| {
        load_system("d3d11.dll")
            .map(|h| h.0 as isize)
            .map_err(|e| e.code())
    });
    m.map(|h| HMODULE(h as *mut c_void)).map_err(Into::into)
}

fn export(name: PCSTR) -> Result<unsafe extern "system" fn() -> isize> {
    let module = d3d11()?;
    unsafe { GetProcAddress(module, name) }.ok_or_else(windows::core::Error::from_thread)
}

/// Loads `name` by its full System32 path; the module stays loaded.
pub(crate) fn load_system(name: &str) -> Result<HMODULE> {
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return Err(windows::core::Error::from_thread());
    }
    let path = format!("{}\\{name}", String::from_utf16_lossy(&buf[..len]));
    unsafe { LoadLibraryExW(&HSTRING::from(path), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// `D3DCompile` from System32's `d3dcompiler_47.dll` (loaded by full path, never from
/// the search path): `source` compiled at `entry` for `target` (`ps_5_0`, ...). The
/// module stays loaded. Every failure, the compiler's own message included, is a string.
pub fn d3d_compile(
    source: &str,
    entry: &str,
    target: &str,
) -> std::result::Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCOMPILE_OPTIMIZATION_LEVEL3;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    type Compile = unsafe extern "system" fn(
        data: *const c_void,
        size: usize,
        name: PCSTR,
        defines: *const c_void,
        include: *mut c_void,
        entry: PCSTR,
        target: PCSTR,
        flags1: u32,
        flags2: u32,
        code: *mut Option<ID3DBlob>,
        errors: *mut Option<ID3DBlob>,
    ) -> HRESULT;
    static MODULE: OnceLock<std::result::Result<isize, String>> = OnceLock::new();
    let module = MODULE
        .get_or_init(|| {
            load_system("d3dcompiler_47.dll")
                .map(|h| h.0 as isize)
                .map_err(|e| format!("d3dcompiler_47.dll did not load: {e}"))
        })
        .clone()?;
    let f = unsafe { GetProcAddress(HMODULE(module as *mut c_void), s!("D3DCompile")) }
        .ok_or("d3dcompiler_47.dll has no D3DCompile")?;
    let f: Compile = unsafe { std::mem::transmute(f) };
    let entry_z = format!("{entry}\0");
    let target_z = format!("{target}\0");
    let blob_bytes = |b: &ID3DBlob| unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    };
    let (mut code, mut errors) = (None, None);
    let hr = unsafe {
        f(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            PCSTR(entry_z.as_ptr()),
            PCSTR(target_z.as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            &mut errors,
        )
    };
    if hr.is_err() {
        let msg = errors
            .as_ref()
            .map(|e| String::from_utf8_lossy(&blob_bytes(e)).trim().to_owned())
            .unwrap_or_default();
        return Err(format!(
            "shader {entry} did not compile (0x{:08X}): {msg}",
            hr.0 as u32
        ));
    }
    let code = code.ok_or_else(|| format!("shader {entry} compiled to nothing"))?;
    Ok(blob_bytes(&code))
}
