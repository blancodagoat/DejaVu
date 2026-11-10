//! HDR decision rules and constants (stage 4, HDR lane).

/// A display's colour state as the capture policy reads it: whether HDR is on (never
/// Auto Color Management's WCG mode) and its SDR white level in nits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdvancedColor {
    pub hdr_on: bool,
    pub sdr_white_nits: f32,
}

impl AdvancedColor {
    /// A display in SDR at the Windows default white level.
    pub const SDR: AdvancedColor = AdvancedColor {
        hdr_on: false,
        sdr_white_nits: 80.0,
    };
}

/// What a profile asks for. `IfGameHdr` needs the game to be in HDR as well as the
/// display; `IfDisplayHdr` (a profile set to On) needs only the display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrWant {
    Never,
    IfGameHdr,
    IfDisplayHdr,
}

/// A display's colour mode. WCG is Auto Color Management: advanced colour on, but not HDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Sdr,
    Wcg,
    Hdr,
}

/// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2.activeColorMode`.
pub fn mode_from_v2(active_color_mode: u32) -> ColorMode {
    match active_color_mode {
        1 => ColorMode::Wcg,
        2 => ColorMode::Hdr,
        _ => ColorMode::Sdr,
    }
}

/// The old `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` bitfield: `advancedColorEnabled` is
/// bit 1 and `wideColorEnforced` bit 2. Enabled and not enforced is HDR; enabled and
/// enforced is WCG.
pub fn mode_from_v1(value: u32) -> ColorMode {
    let enabled = value & 0x2 != 0;
    let enforced = value & 0x4 != 0;
    match (enabled, enforced) {
        (true, false) => ColorMode::Hdr,
        (true, true) => ColorMode::Wcg,
        _ => ColorMode::Sdr,
    }
}

/// Sample depth of the recorded video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Eight,
    Ten,
}

/// HDR10 static metadata defaults.
pub const MAX_FALL_NITS: u32 = 400;
pub const DEFAULT_MAX_CLL_NITS: u32 = 1000;

/// Whether the next engine records HDR: the display must be in HDR, 10-bit AV1 must
/// work and not have been rejected, and the profile's want must be met.
pub fn decide_hdr(
    want: HdrWant,
    display: AdvancedColor,
    game_hdr: bool,
    av1_10bit: bool,
    hdr_rejected: bool,
) -> bool {
    if !display.hdr_on || !av1_10bit || hdr_rejected {
        return false;
    }
    match want {
        HdrWant::Never => false,
        HdrWant::IfDisplayHdr => true,
        HdrWant::IfGameHdr => game_hdr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDR: AdvancedColor = AdvancedColor {
        hdr_on: true,
        sdr_white_nits: 203.0,
    };

    #[test]
    fn decide_hdr_truth_table() {
        use HdrWant::*;
        for want in [Never, IfGameHdr, IfDisplayHdr] {
            for display in [AdvancedColor::SDR, HDR] {
                for game in [false, true] {
                    for ten in [false, true] {
                        for rejected in [false, true] {
                            let expect = display.hdr_on
                                && ten
                                && !rejected
                                && match want {
                                    Never => false,
                                    IfDisplayHdr => true,
                                    IfGameHdr => game,
                                };
                            assert_eq!(
                                decide_hdr(want, display, game, ten, rejected),
                                expect,
                                "{want:?} {display:?} game={game} ten={ten} rej={rejected}"
                            );
                        }
                    }
                }
            }
        }
        assert!(decide_hdr(HdrWant::IfDisplayHdr, HDR, false, true, false));
        assert!(!decide_hdr(HdrWant::IfGameHdr, HDR, false, true, false));
        assert!(!decide_hdr(HdrWant::Never, HDR, true, true, false));
    }

    #[test]
    fn v1_modes() {
        assert_eq!(mode_from_v1(0x7), ColorMode::Wcg);
        assert_eq!(mode_from_v1(0x3), ColorMode::Hdr);
        assert_eq!(mode_from_v1(0x1), ColorMode::Sdr);
        assert_eq!(mode_from_v1(0), ColorMode::Sdr);
    }

    #[test]
    fn v2_modes() {
        assert_eq!(mode_from_v2(0), ColorMode::Sdr);
        assert_eq!(mode_from_v2(1), ColorMode::Wcg);
        assert_eq!(mode_from_v2(2), ColorMode::Hdr);
        assert_eq!(mode_from_v2(3), ColorMode::Sdr);
        assert_eq!(mode_from_v2(u32::MAX), ColorMode::Sdr);
    }

    #[test]
    fn sdr_const_is_not_hdr() {
        let sdr = std::hint::black_box(AdvancedColor::SDR);
        assert!(!sdr.hdr_on);
        assert_eq!(sdr.sdr_white_nits, 80.0);
    }
}
