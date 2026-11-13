//! The screenshot hotkey's pure parts: the file name, the binding rules and the pixel
//! conversion from the recorded frame (B8G8R8A8, or P010 BT.2020 PQ on an HDR10
//! recording) to opaque RGBA8.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::NaiveDateTime;

use crate::hotkey::HotkeyBinding;

/// `<base>_YYYY-MM-DD_HHMMSS.png` in `root`, named like a clip; a taken name gets `_2`,
/// `_3` and so on, so a screenshot never overwrites a file.
pub fn screenshot_path(
    root: &Path,
    base: &str,
    now: NaiveDateTime,
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    let stem = format!("{base}_{}", now.format("%Y-%m-%d_%H%M%S"));
    let mut path = root.join(format!("{stem}.png"));
    let mut n = 2;
    while exists(&path) {
        path = root.join(format!("{stem}_{n}.png"));
        n += 1;
    }
    path
}

/// A screenshot file in the save folder: a `.png` (any case).
pub fn is_screenshot(path: &Path) -> bool {
    path.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|x| x.eq_ignore_ascii_case("png"))
}

/// Why a screenshot binding is refused, or `None` when it can be used.
pub fn screenshot_conflict(save: HotkeyBinding, shot: HotkeyBinding) -> Option<String> {
    if !shot.is_valid() {
        return Some(format!("{shot} is not a hotkey."));
    }
    (shot == save).then(|| format!("{shot} is the save hotkey."))
}

/// Why a save binding is refused because the screenshot hotkey has it.
pub fn save_conflict(save: HotkeyBinding, shot: Option<HotkeyBinding>) -> Option<String> {
    (shot == Some(save)).then(|| format!("{save} is the screenshot hotkey."))
}

/// B8G8R8A8 rows (`pitch` bytes apart) to tight RGBA8 with alpha 255: a capture
/// texture's alpha is not a picture's.
pub fn bgra_to_rgba(src: &[u8], pitch: usize, width: u32, height: u32) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || pitch < w * 4 || src.len() < pitch * (h - 1) + w * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = &src[y * pitch..y * pitch + w * 4];
        for p in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
    }
    Some(out)
}

/// PQ (SMPTE ST 2084) code value in 0..=1 to nits.
pub fn pq_to_nits(e: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.6875;
    let p = e.clamp(0.0, 1.0).powf(1.0 / M2);
    let y = ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1);
    y * 10_000.0
}

/// Linear 0..=1 to the sRGB transfer, as the converter's `srgb`.
pub fn srgb_encode(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// BT.2020 to BT.709 primaries (the inverse of the converter's `to2020`).
const TO709: [[f32; 3]; 3] = [
    [1.660_491, -0.587_641, -0.072_850],
    [-0.124_550, 1.132_9, -0.008_349],
    [-0.018_151, -0.100_579, 1.118_73],
];

/// Steps of the PQ lookup over 0..=1.
const PQ_STEPS: usize = 4096;
/// Steps of the sRGB lookup over linear 0..=1.
const SRGB_STEPS: usize = 4096;

fn pq_table() -> &'static [f32] {
    static T: OnceLock<Vec<f32>> = OnceLock::new();
    T.get_or_init(|| {
        (0..=PQ_STEPS)
            .map(|i| pq_to_nits(i as f32 / PQ_STEPS as f32))
            .collect()
    })
}

fn srgb_table() -> &'static [u8] {
    static T: OnceLock<Vec<u8>> = OnceLock::new();
    T.get_or_init(|| {
        (0..=SRGB_STEPS)
            .map(|i| (srgb_encode(i as f32 / SRGB_STEPS as f32) * 255.0 + 0.5) as u8)
            .collect()
    })
}

/// One BT.2020 PQ limited-range 10-bit Y'CbCr sample to sRGB8, SDR white
/// (`sdr_white_nits`) at 1.0: the same picture the SDR recording of an HDR display
/// gets from the converter's `ps_bgra`.
pub fn pq_ycbcr_to_srgb(y10: u16, cb10: u16, cr10: u16, sdr_white_nits: f32) -> [u8; 3] {
    let white = if sdr_white_nits.is_finite() && sdr_white_nits >= 1.0 {
        sdr_white_nits
    } else {
        80.0
    };
    let y = (f32::from(y10) - 64.0) / 876.0;
    let cb = (f32::from(cb10) - 512.0) / 896.0;
    let cr = (f32::from(cr10) - 512.0) / 896.0;
    // BT.2020 non-constant luminance, as the converter encodes it.
    let r = y + 1.4746 * cr;
    let b = y + 1.8814 * cb;
    let g = (y - 0.2627 * r - 0.0593 * b) / 0.6780;
    let pq = pq_table();
    let nits = |e: f32| pq[((e.clamp(0.0, 1.0) * PQ_STEPS as f32) + 0.5) as usize];
    let lin = [nits(r), nits(g), nits(b)];
    let srgb = srgb_table();
    let mut out = [0u8; 3];
    for (o, row) in out.iter_mut().zip(TO709) {
        let v = (row[0] * lin[0] + row[1] * lin[1] + row[2] * lin[2]) / white;
        *o = srgb[((v.clamp(0.0, 1.0) * SRGB_STEPS as f32) + 0.5) as usize];
    }
    out
}

/// A mapped P010 frame (luma rows then half-size interleaved CbCr rows, each `pitch`
/// bytes apart, 10 bits in the high bits of each 16-bit word) to RGBA8.
pub fn p010_to_rgba(
    src: &[u8],
    pitch: usize,
    width: u32,
    height: u32,
    sdr_white_nits: f32,
) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    if w < 2 || h < 2 || w % 2 != 0 || h % 2 != 0 || pitch < w * 2 {
        return None;
    }
    let chroma_at = pitch * h;
    if src.len() < chroma_at + pitch * (h / 2 - 1) + w * 2 {
        return None;
    }
    let word = |at: usize| u16::from_le_bytes([src[at], src[at + 1]]) >> 6;
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let crow = chroma_at + (y / 2) * pitch;
        for x in 0..w {
            let luma = word(y * pitch + x * 2);
            let c = crow + (x / 2) * 4;
            let [r, g, b] = pq_ycbcr_to_srgb(luma, word(c), word(c + 2), sdr_white_nits);
            out.extend_from_slice(&[r, g, b, 255]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 13)
            .unwrap()
            .and_hms_milli_opt(1, 49, 7, 250)
            .unwrap()
    }

    #[test]
    fn named_like_a_clip_and_never_overwrites() {
        let root = Path::new(r"C:\V");
        let free = |_: &Path| false;
        assert_eq!(
            screenshot_path(root, "Valorant", at(), &free),
            root.join("Valorant_2026-11-13_014907.png")
        );
        let taken = [
            root.join("Valorant_2026-11-13_014907.png"),
            root.join("Valorant_2026-11-13_014907_2.png"),
        ];
        let exists = |p: &Path| taken.iter().any(|t| t == p);
        assert_eq!(
            screenshot_path(root, "Valorant", at(), &exists),
            root.join("Valorant_2026-11-13_014907_3.png")
        );
        // A clip of the same second is a different file.
        let clip = root.join("Valorant_2026-11-13_014907.mp4");
        let exists = |p: &Path| p == clip;
        assert_eq!(
            screenshot_path(root, "Valorant", at(), &exists),
            root.join("Valorant_2026-11-13_014907.png")
        );
        assert!(is_screenshot(Path::new(r"C:\V\a.PNG")));
        assert!(!is_screenshot(Path::new(r"C:\V\a.mp4")));
    }

    #[test]
    fn a_screenshot_binding_equal_to_the_save_hotkey_is_refused() {
        let save = HotkeyBinding::DEFAULT_SAVE;
        let shot = HotkeyBinding::DEFAULT_SCREENSHOT;
        assert_eq!(screenshot_conflict(save, shot), None);
        assert_eq!(
            screenshot_conflict(save, save).as_deref(),
            Some("Alt+F10 is the save hotkey.")
        );
        let bare = HotkeyBinding { key: 0x12, ..shot };
        assert!(screenshot_conflict(save, bare).is_some());
        assert_eq!(
            save_conflict(shot, Some(shot)).as_deref(),
            Some("Alt+F11 is the screenshot hotkey.")
        );
        assert_eq!(save_conflict(save, Some(shot)), None);
        assert_eq!(save_conflict(save, None), None);
        // Same key, other modifiers: no conflict.
        let ctrl = HotkeyBinding { ctrl: true, ..save };
        assert_eq!(screenshot_conflict(save, ctrl), None);
    }

    #[test]
    fn bgra_rows_become_opaque_rgba_without_padding() {
        // 2x2, pitch 12: 4 bytes of padding a row.
        let src = [
            1, 2, 3, 0, 4, 5, 6, 0, 99, 99, 99, 99, //
            7, 8, 9, 0, 10, 11, 12, 0, 99, 99, 99, 99,
        ];
        assert_eq!(
            bgra_to_rgba(&src, 12, 2, 2).unwrap(),
            [3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]
        );
        assert_eq!(bgra_to_rgba(&src[..19], 12, 2, 2), None);
        assert!(bgra_to_rgba(&src[..20], 12, 2, 2).is_some());
        assert_eq!(bgra_to_rgba(&src, 4, 2, 2), None);
    }

    /// The converter's forward math (`ps_y`/`ps_uv` for one flat colour) in floats.
    fn encode_pq(rgb709_nits: [f32; 3]) -> (u16, u16, u16) {
        const TO2020: [[f32; 3]; 3] = [
            [0.627_404, 0.329_283, 0.043_313],
            [0.069_097, 0.919_540, 0.011_362],
            [0.016_391, 0.088_013, 0.895_595],
        ];
        let pq = |n: f32| {
            let y = (n / 10_000.0).clamp(0.0, 1.0);
            let p = y.powf(0.159_301_76);
            ((0.835_937_5 + 18.851_563 * p) / (1.0 + 18.6875 * p)).powf(78.843_75)
        };
        let e: Vec<f32> = TO2020
            .iter()
            .map(|r| pq(r[0] * rgb709_nits[0] + r[1] * rgb709_nits[1] + r[2] * rgb709_nits[2]))
            .collect();
        let y = 0.2627 * e[0] + 0.6780 * e[1] + 0.0593 * e[2];
        let cb = (e[2] - y) / 1.8814;
        let cr = (e[0] - y) / 1.4746;
        let q = |v: f32| (v + 0.5) as u16;
        (
            q(64.0 + 876.0 * y),
            q(512.0 + 896.0 * cb),
            q(512.0 + 896.0 * cr),
        )
    }

    #[test]
    fn pq_round_trips_the_converter_encode() {
        for nits in [0.0f32, 1.0, 80.0, 203.0, 1000.0, 10_000.0] {
            let e = {
                let y = nits / 10_000.0;
                let p = y.powf(0.159_301_76);
                ((0.835_937_5 + 18.851_563 * p) / (1.0 + 18.6875 * p)).powf(78.843_75)
            };
            let back = pq_to_nits(e);
            assert!(
                (back - nits).abs() <= nits * 0.001 + 0.01,
                "{nits} -> {back}"
            );
        }
    }

    #[test]
    fn hdr10_frames_map_to_the_sdr_recording_colours() {
        let white = 200.0;
        // (BT.709 linear nits, the sRGB8 the SDR-from-HDR recording writes for it).
        let cases: [([f32; 3], [u8; 3]); 6] = [
            ([200.0, 200.0, 200.0], [255, 255, 255]),
            ([0.0, 0.0, 0.0], [0, 0, 0]),
            ([200.0, 0.0, 0.0], [255, 0, 0]),
            ([0.0, 200.0, 0.0], [0, 255, 0]),
            ([0.0, 0.0, 200.0], [0, 0, 255]),
            // Linear 0.2 of white: sRGB 0.4845 -> 124.
            ([40.0, 40.0, 40.0], [124, 124, 124]),
        ];
        for (nits, want) in cases {
            let (y, cb, cr) = encode_pq(nits);
            let got = pq_ycbcr_to_srgb(y, cb, cr, white);
            // 10-bit PQ steps are coarse near black: a saturated primary's zero
            // channels come back a few codes up.
            for (g, w) in got.iter().zip(want) {
                assert!(
                    (i32::from(*g) - i32::from(w)).abs() <= 12,
                    "{nits:?}: got {got:?}, want {want:?}"
                );
            }
        }
        // Brighter than SDR white clips, as in the SDR recording.
        let (y, cb, cr) = encode_pq([1000.0, 1000.0, 1000.0]);
        assert_eq!(pq_ycbcr_to_srgb(y, cb, cr, white), [255, 255, 255]);
    }

    #[test]
    fn p010_planes_convert_with_shared_chroma() {
        // 2x2 grey frame: luma 4 words, chroma 1 pair; pitch 8 (4 bytes padding).
        let (y, cb, cr) = encode_pq([40.0, 40.0, 40.0]);
        let w16 = |v: u16| (v << 6).to_le_bytes();
        let mut src = Vec::new();
        for _ in 0..2 {
            src.extend(w16(y));
            src.extend(w16(y));
            src.extend([0; 4]);
        }
        src.extend(w16(cb));
        src.extend(w16(cr));
        src.extend([0; 4]);
        let rgba = p010_to_rgba(&src, 8, 2, 2, 200.0).unwrap();
        assert_eq!(rgba.len(), 16);
        for p in rgba.chunks(4) {
            assert!((i32::from(p[0]) - 124).abs() <= 6, "{p:?}");
            assert_eq!(p[3], 255);
        }
        assert_eq!(p010_to_rgba(&src[..src.len() - 6], 8, 2, 2, 200.0), None);
        assert_eq!(p010_to_rgba(&src, 8, 3, 2, 200.0), None);
    }
}
