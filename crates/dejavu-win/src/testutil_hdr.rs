//! HDR fixture writers for the gated tests (stage 4, HDR lane).

use std::path::Path;

use crate::testutil::FixtureSpec;

/// An HDR10 video file: `spec.frames` AV1 Main 10 PQ frames of 203-nit gray at
/// `spec.width` x `spec.height` (rounded down to even) and `spec.fps`, written through
/// the same converter and sink path the `Hdr10` engine uses, so the file is a fragmented
/// MP4 exactly like a buffer `vid_` segment whatever `spec.fragmented` says. Video only:
/// `spec.audio` and `spec.luma` are ignored. `Err("no AV1 10-bit encoder")` on a PC
/// without one, so callers print SKIP.
pub fn write_hdr_fixture(path: &Path, spec: &FixtureSpec) -> Result<(), String> {
    if !crate::engine::av1_10bit_available() {
        return Err("no AV1 10-bit encoder".into());
    }
    crate::engine::write_hdr10_frames(
        path,
        spec.width,
        spec.height,
        spec.fps,
        70,
        spec.frames,
        &|_| false,
    )
}
