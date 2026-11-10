//! HDR decision rules and constants (stage 4, HDR lane).

/// A display's colour state as the capture policy reads it: whether HDR is on (never
/// Auto Color Management's WCG mode) and its SDR white level in nits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdvancedColor {
    pub hdr_on: bool,
    pub sdr_white_nits: f32,
}
