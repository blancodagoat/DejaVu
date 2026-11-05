//! Test helper for the gated integration tests: `dejavu-probe <command>`.

use std::process::ExitCode;

use dejavu_win::{dll, mf};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
};

fn main() -> ExitCode {
    dll::pin_system_dlls();
    match std::env::args().nth(1).as_deref() {
        Some("pin") => report(pin()),
        other => {
            eprintln!("unknown command: {other:?}");
            ExitCode::from(2)
        }
    }
}

/// Pin, start MF, create a hardware device (0x820) on the pinned System32 d3d11.
fn pin() -> windows::core::Result<()> {
    mf::ensure_started()?;
    dll::d3d11_create_device(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)?;
    Ok(())
}

fn report(r: windows::core::Result<()>) -> ExitCode {
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("0x{:08X} {}", e.code().0 as u32, e.message());
            ExitCode::FAILURE
        }
    }
}
