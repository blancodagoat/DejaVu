//! Low I/O and memory priority for the shrink worker, without background mode.
//!
//! `PROCESS_MODE_BACKGROUND_BEGIN` would lower CPU, I/O and memory priority in one call,
//! but it also caps the working set at about 32 MB. SVT-AV1 holds about 4.4 GB, so the
//! worker page-faulted about 2 million times a second and a shrink ran at about 109 x real
//! time instead of 9.4 x. The shrink worker therefore keeps `IDLE_PRIORITY_CLASS` for CPU
//! and lowers the other two with documented calls:
//! - memory: `SetProcessInformation(ProcessMemoryPriority, MEMORY_PRIORITY_LOW)`;
//! - I/O: `SetFileInformationByHandle(FileIoPriorityHintInfo, IoPriorityHintLow)` on the
//!   handles the worker opens itself (the part file it writes and the files verify and the
//!   audio copy read). Media Foundation's source reader opens its own handles, which keep
//!   normal I/O priority.
//! - GPU: `IDXGIDevice::SetGPUThreadPriority(-7)` on the D3D11 device the worker decodes
//!   with (both encode passes and verify), so the game and the recorder's NVENC win
//!   when they compete for the GPU.

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Storage::FileSystem::{
    FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow,
    SetFileInformationByHandle,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, ProcessMemoryPriority,
    SetProcessInformation,
};
use windows::core::Interface;

/// Set once by the shrink worker; read by every place that opens a file for the job.
static LOW: AtomicBool = AtomicBool::new(false);

/// Lowers this process's memory priority and turns on the low I/O hint for every file the
/// job opens from now on. Called by the shrink worker.
pub fn lower_for_shrink() -> Result<(), String> {
    LOW.store(true, Ordering::SeqCst);
    let info = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: MEMORY_PRIORITY_LOW,
    };
    // SAFETY: the pseudo handle of this process is always valid; the buffer is the class's
    // own struct with its own size.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessMemoryPriority,
            &info as *const _ as *const _,
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        )
    }
    .map_err(|e| format!("memory priority: {e}"))
}

/// Applies the low I/O hint to `f` when `lower_for_shrink` has run. Best effort: a file
/// system that refuses the hint keeps normal priority.
pub fn hint(f: &File) {
    if LOW.load(Ordering::SeqCst) {
        let _ = set_low(f);
    }
}

/// The lowest GPU thread priority `IDXGIDevice::SetGPUThreadPriority` accepts.
pub const GPU_PRIORITY_LOW: i32 = -7;

/// Lowers `device`'s GPU priority when `lower_for_shrink` has run. Best effort.
pub fn hint_gpu(device: &ID3D11Device) {
    if LOW.load(Ordering::SeqCst) {
        let _ = set_gpu_low(device);
    }
}

/// `IDXGIDevice::SetGPUThreadPriority(GPU_PRIORITY_LOW)` on `device`.
pub fn set_gpu_low(device: &ID3D11Device) -> Result<(), String> {
    let dxgi: IDXGIDevice = device.cast().map_err(|e| format!("GPU priority: {e}"))?;
    // SAFETY: a live COM interface; the value is inside the documented -7..=7 range.
    unsafe { dxgi.SetGPUThreadPriority(GPU_PRIORITY_LOW) }.map_err(|e| format!("GPU priority: {e}"))
}

/// `IDXGIDevice::GetGPUThreadPriority` of `device`, for tests.
#[doc(hidden)]
pub fn gpu_priority(device: &ID3D11Device) -> Option<i32> {
    let dxgi: IDXGIDevice = device.cast().ok()?;
    // SAFETY: a live COM interface.
    unsafe { dxgi.GetGPUThreadPriority() }.ok()
}

/// Sets the low I/O priority hint on `f`.
pub fn set_low(f: &File) -> Result<(), String> {
    // The kernel checks this buffer for 8-byte alignment and answers ERROR_NOACCESS
    // otherwise; the struct itself only needs 4.
    #[repr(C, align(8))]
    struct Aligned(FILE_IO_PRIORITY_HINT_INFO);
    let info = Aligned(FILE_IO_PRIORITY_HINT_INFO {
        PriorityHint: IoPriorityHintLow,
    });
    // SAFETY: `f` owns a live file handle for the call; the buffer is the class's own
    // struct (at offset 0 of the aligned wrapper) with its own size.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(f.as_raw_handle()),
            FileIoPriorityHintInfo,
            &info.0 as *const _ as *const _,
            size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
        )
    }
    .map_err(|e| format!("I/O priority hint: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_hint_is_accepted_on_a_read_and_a_write_handle() {
        let p = std::env::temp_dir().join(format!("dejavu-iohint-{}.bin", std::process::id()));
        let w = File::create(&p).unwrap();
        set_low(&w).unwrap();
        drop(w);
        let r = File::open(&p).unwrap();
        set_low(&r).unwrap();
        drop(r);
        let _ = std::fs::remove_file(&p);
    }
}
