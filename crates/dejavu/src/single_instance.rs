//! Port of SingleInstance.cs. Two instances would both try to own the same global
//! hotkeys and one would silently lose, breaking capture with no visible cause. The
//! second launch instead pokes the first and exits.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM,
    WPARAM,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, PostMessageW};
use windows::core::HSTRING;

use crate::hotkeys::{WM_APP_QUIT, WM_APP_SHOW_SETTINGS};

/// `Local\DejaVu.<base>`, as 1.4 names it. Test hooks only (debug, or `--features
/// test-hooks`): `DEJAVU_TEST_INSTANCE=<id>` appends `.<id>` to the mutex and both events, so
/// the exe tests run side by side. A shipped build never reads the variable.
fn object_name(base: &str) -> HSTRING {
    let instance = crate::ui::test_hooks_enabled()
        .then(|| std::env::var("DEJAVU_TEST_INSTANCE").ok())
        .flatten();
    HSTRING::from(dejavu_core::shell::named_object(base, instance.as_deref()))
}

/// The first instance's ownership of `Local\DejaVu.SingleInstance`. The mutex is never
/// released explicitly: process exit releases it.
pub struct Instance {
    _mutex: isize,
}

/// `Some` when this is the first instance.
pub fn acquire() -> Option<Instance> {
    // Built first and dropped last: freeing the string must not touch the last error.
    let name = object_name("SingleInstance");
    let handle = unsafe { CreateMutexW(None, true, &name) };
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

impl Instance {
    /// Starts listening for later launches and the named quit event. A signal is
    /// forwarded by posting to `target_hwnd` (the hotkey window): show-settings as
    /// `WM_APP+17`, quit as `WM_APP+18`.
    pub fn listen(&self, target_hwnd: isize) {
        // Auto-reset: one Set wakes the watcher once.
        let events = unsafe {
            (
                CreateEventW(None, false, false, &object_name("ShowSettings")),
                // A named quit event so an outside manager (the Triumvirate suite) can ask
                // for a clean exit instead of killing the process into its crash-recovery
                // path.
                CreateEventW(None, false, false, &object_name("Quit")),
            )
        };
        let (signal, quit) = match events {
            (Ok(s), Ok(q)) => (s.0 as isize, q.0 as isize),
            (s, q) => {
                // 1.4 threw here and never started; a running buffer without the signals
                // is the better half of that.
                let e = s.err().or(q.err()).map(|e| e.message()).unwrap_or_default();
                dejavu_core::log::write(&format!("single-instance events unavailable: {e}"));
                return;
            }
        };
        // The handles live as long as the process; they are never closed.
        let spawned = std::thread::Builder::new()
            .name("DejaVu single-instance watcher".into())
            .spawn(move || {
                dejavu_core::panic::contained("DejaVu single-instance watcher", || {
                    watch(signal, quit, target_hwnd)
                });
            });
        if let Err(e) = spawned {
            dejavu_core::log::write(&format!("single-instance watcher failed: {e}"));
        }
    }
}

fn watch(signal: isize, quit: isize, target: isize) {
    let handles = [HANDLE(signal as *mut _), HANDLE(quit as *mut _)];
    loop {
        let which = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        let msg = match which.0 {
            0 => WM_APP_SHOW_SETTINGS,
            1 => WM_APP_QUIT,
            // WAIT_FAILED: the handles are gone; nothing more will arrive.
            _ => return,
        };
        // A target that no longer exists (shutting down) drops the signal.
        unsafe {
            let _ = PostMessageW(Some(HWND(target as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Wakes the running instance, which opens its window. Best-effort: a missing event
/// just means no-op.
pub fn signal_existing() {
    unsafe {
        // The launch the user just made may take the foreground; this lets the running
        // instance take it instead, so its window comes forward rather than flashing.
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if let Ok(h) = OpenEventW(
            EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            false,
            &object_name("ShowSettings"),
        ) {
            let _ = SetEvent(h);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the variable the names are 1.4's, byte for byte, in every build.
    #[test]
    fn object_names_without_an_instance_are_1_4_s() {
        if std::env::var_os("DEJAVU_TEST_INSTANCE").is_some() {
            println!("SKIP: DEJAVU_TEST_INSTANCE is set");
            return;
        }
        assert_eq!(
            object_name("SingleInstance").to_string(),
            "Local\\DejaVu.SingleInstance"
        );
        assert_eq!(
            object_name("ShowSettings").to_string(),
            "Local\\DejaVu.ShowSettings"
        );
        assert_eq!(object_name("Quit").to_string(), "Local\\DejaVu.Quit");
    }
}
