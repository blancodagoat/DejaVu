//! COM apartment guards, the MTA hand-off wrapper, MTA thread spawning and
//! poison-recovering locks.

use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{
    COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};

/// Holds a COM apartment for the current thread; drop calls `CoUninitialize`.
pub struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    pub fn mta() -> ComGuard {
        Self::init(COINIT_MULTITHREADED)
    }

    pub fn sta() -> ComGuard {
        Self::init(COINIT_APARTMENTTHREADED)
    }

    fn init(flags: COINIT) -> ComGuard {
        // S_OK and S_FALSE both need a matching CoUninitialize; a failure (wrong
        // apartment already set) does not.
        let hr = unsafe { CoInitializeEx(None, flags) };
        ComGuard {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

/// Carries a COM object between MTA threads.
pub struct MtaSend<T>(pub T);

// SAFETY: the objects wrapped here (sink writers, allocators, device managers, audio
// clients, WGC sessions) are created and used only on MTA threads, where COM objects
// are free-threaded by contract. Nothing else may be wrapped.
unsafe impl<T> Send for MtaSend<T> {}
unsafe impl<T> Sync for MtaSend<T> {}

/// A named thread that joins the MTA first, then runs `f` under `panic::contained`.
pub fn spawn_mta<F: FnOnce() + Send + 'static>(name: &str, f: F) -> JoinHandle<()> {
    let what = name.to_owned();
    thread::Builder::new()
        .name(what.clone())
        .spawn(move || {
            let _com = ComGuard::mta();
            dejavu_core::panic::contained(&what, f);
        })
        .expect("failed to spawn thread")
}

/// `m.lock()` that recovers a poisoned mutex.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `Monitor.TryEnter(wait)`: polls `try_lock` every 1 ms until `wait` elapses.
/// A poisoned mutex counts as acquired.
pub fn lock_for<T>(m: &Mutex<T>, wait: Duration) -> Option<MutexGuard<'_, T>> {
    let start = Instant::now();
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
        if start.elapsed() >= wait {
            return None;
        }
        thread::sleep(Duration::from_millis(1));
    }
}
