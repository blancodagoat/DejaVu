//! Media Foundation process-wide startup.

use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::core::Result;

/// `MFStartup(MF_VERSION, MFSTARTUP_FULL)` once per process; never shut down.
/// A failure is returned and the next call retries, as 1.4's `EnsureStarted` did.
/// Two racing first calls may both start MF; MFStartup is reference counted, so that
/// is harmless.
pub fn ensure_started() -> Result<()> {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.get().is_none() {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        let _ = STARTED.set(());
    }
    Ok(())
}
