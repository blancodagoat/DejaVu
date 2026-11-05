//! The capture engine: frames go straight from the GPU into a Media Foundation sink
//! writer with hardware transforms. Port of `CaptureEngine.cs`.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Media::MediaFoundation::MFVideoFormat_AV1;

use crate::mf;

pub mod device;
pub mod sink;

// The probe proves the machine has an AV1 encoder and decoder, not that the
// fragmented-MP4 sink can write what that encoder produces. Some stacks accept the
// sink writer, then fail every sample (#7). One failure poisons AV1 for the process.
static AV1_REJECTED: AtomicBool = AtomicBool::new(false);

/// Probed once: a hardware AV1 encoder AND an AV1 decoder. Saves are decode-verified,
/// and Win10 has no in-box AV1 decoder even on GPUs that encode it.
pub fn av1_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        mf::ensure_started().is_ok()
            && mf::has_hardware_encoder(&MFVideoFormat_AV1)
            && mf::has_decoder(&MFVideoFormat_AV1)
    })
}

/// True once AV1 has failed in this process; never reset.
pub fn av1_rejected() -> bool {
    AV1_REJECTED.load(Ordering::SeqCst)
}

pub(crate) fn reject_av1() {
    AV1_REJECTED.store(true, Ordering::SeqCst);
}
