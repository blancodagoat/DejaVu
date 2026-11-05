//! Port of SingleInstance.cs. Two instances would both try to own the same global
//! hotkeys and one would silently lose, breaking capture with no visible cause. The
//! second launch instead pokes the first and exits.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError,
};
use windows::Win32::System::Threading::{
    CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
};
use windows::core::w;

/// The first instance's ownership of `Local\DejaVu.SingleInstance`. The mutex is never
/// released explicitly: process exit releases it.
pub struct Instance {
    _mutex: isize,
}

/// `Some` when this is the first instance.
pub fn acquire() -> Option<Instance> {
    let handle = unsafe { CreateMutexW(None, true, w!("Local\\DejaVu.SingleInstance")) };
    match handle {
        // Read right after the call: nothing in between may touch the thread's last error.
        Ok(h) if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS => {
            unsafe {
                let _ = CloseHandle(h);
            }
            None
        }
        Ok(h) => Some(Instance {
            _mutex: h.0 as isize,
        }),
        // The running instance is elevated ("Restart as administrator") and this launch
        // is not: opening its mutex is denied by integrity levels. That IS "already
        // running".
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => None,
        // 1.4 crashed here before its handlers existed, so it never ran; not running
        // a second, mutex-less copy is the same outcome without the crash.
        Err(_) => None,
    }
}

/// Wakes the running instance. Best-effort: a missing event just means no-op.
pub fn signal_existing() {
    unsafe {
        if let Ok(h) = OpenEventW(
            EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            false,
            w!("Local\\DejaVu.ShowSettings"),
        ) {
            let _ = SetEvent(h);
            let _ = CloseHandle(h);
        }
    }
}
