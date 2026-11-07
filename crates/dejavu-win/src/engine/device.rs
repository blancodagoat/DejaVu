//! The D3D11 device shared by capture and encode (`CaptureEngine.cs` ctor steps 1-6).

use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    ID3D11Device, ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::core::{Interface, Result};

use crate::dll::{create_direct3d11_device_from_dxgi, d3d11_create_device_on, warp_adapter};
use crate::mf::{ensure_started, hr_text};

pub struct GpuDevice {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub manager: IMFDXGIDeviceManager,
    pub winrt: IDirect3DDevice,
}

impl GpuDevice {
    /// A hardware device on the default adapter, multithread-protected because frame
    /// callbacks and the encoder share the immediate context from different threads.
    pub fn create() -> std::result::Result<GpuDevice, String> {
        Self::create_on(
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        )
    }

    /// The same device on the WARP software adapter, which has no video hardware: WARP
    /// refuses `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` (0x887A0004, measured on Windows 11
    /// 26200), so this device has no `ID3D11VideoDevice`.
    pub fn create_warp() -> std::result::Result<GpuDevice, String> {
        let adapter = warp_adapter().map_err(hr_text)?;
        Self::create_on(Some(&adapter), D3D11_CREATE_DEVICE_BGRA_SUPPORT)
    }

    /// The device decode work runs on: the default adapter, or WARP while the
    /// `DEJAVU_TEST_NO_HW_AV1` hook simulates a PC without hardware AV1.
    pub fn create_for_decode() -> std::result::Result<GpuDevice, String> {
        if crate::mf::simulate_no_hw_av1() {
            Self::create_warp()
        } else {
            Self::create()
        }
    }

    fn create_on(
        adapter: Option<&IDXGIAdapter>,
        flags: D3D11_CREATE_DEVICE_FLAG,
    ) -> std::result::Result<GpuDevice, String> {
        let run = || -> Result<GpuDevice> {
            ensure_started()?;
            let (device, context) = d3d11_create_device_on(adapter, flags)?;
            let mt: ID3D10Multithread = context.cast()?;
            let _ = unsafe { mt.SetMultithreadProtected(true) };

            let (mut token, mut manager) = (0u32, None);
            unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
            let manager = manager.ok_or(E_POINTER)?;
            unsafe { manager.ResetDevice(&device, token)? };

            let dxgi: IDXGIDevice = device.cast()?;
            let winrt: IDirect3DDevice = create_direct3d11_device_from_dxgi(&dxgi)?.cast()?;
            Ok(GpuDevice {
                device,
                context,
                manager,
                winrt,
            })
        };
        run().map_err(hr_text)
    }
}
