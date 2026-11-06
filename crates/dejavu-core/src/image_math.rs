//! Thumbnail math: where the poster and the hover-strip tiles are taken from, and the
//! NV12 to RGBA scale with letterbox that turns a decoded frame into a tile.

use crate::library::fit_rect;

/// Tiles in a hover strip.
pub const TILES: u32 = 12;
/// One strip tile, in pixels. The strip is `TILES * TILE.0` by `TILE.1` (3840x180).
pub const TILE: (u32, u32) = (320, 180);
/// The poster, in pixels.
pub const POSTER: (u32, u32) = (480, 270);

/// The centers of `tiles` equal slices of `duration_100ns`, ascending. A zero or
/// negative duration gives `tiles` zeros.
pub fn tile_times(duration_100ns: i64, tiles: u32) -> Vec<i64> {
    let d = duration_100ns.max(0) as i128;
    let n = tiles as i128;
    (0..n).map(|i| (d * (2 * i + 1) / (2 * n)) as i64).collect()
}

/// Where the poster is taken: a third of the way in (0 for a zero or negative duration).
pub fn poster_time(duration_100ns: i64) -> i64 {
    duration_100ns.max(0) / 3
}

/// Limited-range YCbCr to RGB coefficients: `(cr->r, cb->g, cr->g, cb->b)`.
const BT709: [f32; 4] = [1.792_741, 0.213_249, 0.532_909, 2.112_402];
const BT601: [f32; 4] = [1.596_027, 0.391_762, 0.812_968, 2.017_232];
const Y_SCALE: f32 = 255.0 / 219.0;

/// One limited-range YCbCr sample to RGB8 through the matrix `m`.
fn yuv_to_rgb(y: f32, u: f32, v: f32, m: &[f32; 4]) -> [u8; 3] {
    let y = (y - 16.0) * Y_SCALE;
    let (u, v) = (u - 128.0, v - 128.0);
    let c = |x: f32| x.round().clamp(0.0, 255.0) as u8;
    [c(y + m[0] * v), c(y - m[1] * u - m[2] * v), c(y + m[3] * u)]
}

/// Source coordinate of destination pixel `i` when `src` pixels are scaled onto `dst`,
/// pixel centers aligned, as `(index, weight of index + 1)`, clamped to the edge.
fn sample_pos(i: u32, dst: u32, src: u32) -> (usize, f32) {
    let x = ((i as f32 + 0.5) * src as f32 / dst as f32 - 0.5).max(0.0);
    let x0 = (x.floor() as u32).min(src - 1);
    let frac = if x0 + 1 >= src { 0.0 } else { x - x0 as f32 };
    (x0 as usize, frac)
}

/// Bilinear read of an interleaved plane: `stride` bytes per row, `step` bytes per pixel,
/// channel offset `ch`, `w` by `h` pixels.
#[allow(clippy::too_many_arguments)]
fn bilinear(
    plane: &[u8],
    stride: usize,
    step: usize,
    ch: usize,
    w: u32,
    (x0, fx): (usize, f32),
    (y0, fy): (usize, f32),
    h: u32,
) -> f32 {
    let x1 = (x0 + 1).min(w as usize - 1);
    let y1 = (y0 + 1).min(h as usize - 1);
    let at = |x: usize, y: usize| plane[y * stride + x * step + ch] as f32;
    let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * fx;
    let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * fx;
    top + (bottom - top) * fy
}

/// Scales an NV12 frame into a `dst` RGBA8 image (alpha 255), aspect-fit with
/// `library::fit_rect` and bilinear filtering, with the letterbox filled with `well`.
///
/// `src` holds `h` rows of `stride` bytes of Y, then, starting at `stride * h`, the
/// `ceil(h / 2)` rows of interleaved U and V at the same stride. The matrix is BT.709
/// (limited range) for `h >= 720` and BT.601 below, the usual HD/SD split. A frame that
/// is empty or whose buffer is too short for its size gives an all-`well` image.
pub fn nv12_to_rgba_fit(
    src: &[u8],
    w: u32,
    h: u32,
    stride: u32,
    dst: (u32, u32),
    well: [u8; 3],
) -> Vec<u8> {
    let (dw, dh) = (dst.0 as usize, dst.1 as usize);
    let mut out = Vec::with_capacity(dw * dh * 4);
    for _ in 0..dw * dh {
        out.extend_from_slice(&[well[0], well[1], well[2], 255]);
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let stride_u = stride as usize;
    let y_len = stride_u.checked_mul(h as usize);
    let need = y_len.and_then(|y| y.checked_add(stride_u.checked_mul(ch as usize)?));
    let fits = matches!(need, Some(n) if n <= src.len());
    if w == 0 || h == 0 || (stride as u64) < (cw as u64) * 2 || !fits {
        return out;
    }
    let (ys, uv) = src.split_at(stride_u * h as usize);
    let (ox, oy, fw, fh) = fit_rect((w, h), dst);
    if fw == 0 || fh == 0 {
        return out;
    }
    let m = if h >= 720 { &BT709 } else { &BT601 };
    // Chroma sits at half resolution; sample it on its own grid.
    let rows: Vec<_> = (0..fh)
        .map(|j| (sample_pos(j, fh, h), sample_pos(j, fh, ch)))
        .collect();
    let cols: Vec<_> = (0..fw)
        .map(|i| (sample_pos(i, fw, w), sample_pos(i, fw, cw)))
        .collect();
    for (j, &(ry, rc)) in rows.iter().enumerate() {
        let row = (oy as usize + j) * dw;
        for (i, &(cy, cc)) in cols.iter().enumerate() {
            let y = bilinear(ys, stride_u, 1, 0, w, cy, ry, h);
            let u = bilinear(uv, stride_u, 2, 0, cw, cc, rc, ch);
            let v = bilinear(uv, stride_u, 2, 1, cw, cc, rc, ch);
            let p = (row + ox as usize + i) * 4;
            out[p..p + 3].copy_from_slice(&yuv_to_rgb(y, u, v, m));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const WELL: [u8; 3] = [0x0c, 0x0b, 0x0a];

    /// A flat NV12 frame with `stride == w`.
    fn flat(w: u32, h: u32, y: u8, u: u8, v: u8) -> Vec<u8> {
        let mut f = vec![y; (w * h) as usize];
        for _ in 0..(w.div_ceil(2) * h.div_ceil(2)) {
            f.extend_from_slice(&[u, v]);
        }
        f.resize((w * h + w * h.div_ceil(2)) as usize, 128);
        f
    }

    fn pixel(img: &[u8], dw: u32, x: u32, y: u32) -> [u8; 4] {
        let p = ((y * dw + x) * 4) as usize;
        img[p..p + 4].try_into().unwrap()
    }

    #[test]
    fn tile_times_are_slice_centers() {
        assert_eq!(tile_times(12 * 10_000_000, 12)[0], 5_000_000);
        assert_eq!(tile_times(0, 12), vec![0; 12]);
        let t = tile_times(12 * 10_000_000, 12);
        assert_eq!(t.len(), 12);
        assert_eq!(t[11], 115_000_000);
        assert!(t.windows(2).all(|p| p[0] < p[1]));
        assert_eq!(tile_times(-5, 3), vec![0; 3]);
        assert!(tile_times(100, 0).is_empty());
        // No overflow on a huge duration.
        let big = tile_times(i64::MAX, 12);
        assert!(big.windows(2).all(|p| p[0] < p[1]) && big[11] < i64::MAX);
    }

    #[test]
    fn poster_is_a_third_in() {
        assert_eq!(poster_time(30 * 10_000_000), 10 * 10_000_000);
        assert_eq!(poster_time(0), 0);
        assert_eq!(poster_time(-9), 0);
        // Between tile 3 and tile 4 of the strip, as the strip test expects.
        let t = tile_times(10 * 10_000_000, TILES);
        let p = poster_time(10 * 10_000_000);
        assert!(t[3] < p && p < t[4]);
    }

    #[test]
    fn strip_and_poster_sizes() {
        assert_eq!((TILES * TILE.0, TILE.1), (3840, 180));
        assert_eq!(POSTER, (480, 270));
    }

    #[test]
    fn white_and_black_in_both_matrices() {
        // 4x2 is BT.601, 1280x720 is BT.709 (and letterboxed into 4x2).
        for (w, h) in [(4, 2), (1280, 720)] {
            let white = nv12_to_rgba_fit(&flat(w, h, 235, 128, 128), w, h, w, (4, 2), WELL);
            assert!(
                white.chunks(4).any(|p| p[..3] != WELL),
                "{w}x{h} drew nothing"
            );
            for p in white.chunks(4) {
                assert_eq!(p[3], 255);
                if p[..3] != WELL {
                    assert!(p[..3].iter().all(|&c| c >= 250), "{w}x{h}: {p:?}");
                }
            }
            let black = nv12_to_rgba_fit(&flat(w, h, 16, 128, 128), w, h, w, (4, 2), [99; 3]);
            assert!(black.chunks(4).any(|p| p[..3] != [99; 3]));
            for p in black.chunks(4) {
                assert!(p[..3] == [99; 3] || p[..3].iter().all(|&c| c <= 5), "{p:?}");
            }
        }
        // The 4x2 frame fills a 4x2 image: no letterbox at all.
        let white = nv12_to_rgba_fit(&flat(4, 2, 235, 128, 128), 4, 2, 4, (4, 2), WELL);
        assert!(white.chunks(4).all(|p| p[..3].iter().all(|&c| c >= 250)));
    }

    #[test]
    fn matrices_differ_for_color() {
        // BT.601 red: 709 decodes the same samples to a different color.
        let sd = nv12_to_rgba_fit(&flat(16, 9, 81, 90, 240), 16, 9, 16, (16, 9), WELL);
        let hd = nv12_to_rgba_fit(
            &flat(1280, 720, 81, 90, 240),
            1280,
            720,
            1280,
            (16, 9),
            WELL,
        );
        let (s, h) = (pixel(&sd, 16, 8, 4), pixel(&hd, 16, 8, 4));
        assert!(s[0] >= 250 && s[1] <= 5 && s[2] <= 5, "601 red {s:?}");
        assert!(h[0] >= 250 && h[1] > 20, "709 reads it as orange-red {h:?}");
    }

    #[test]
    fn landscape_has_no_letterbox() {
        let (w, h) = (1920, 1080);
        let img = nv12_to_rgba_fit(&flat(w, h, 126, 128, 128), w, h, w, TILE, WELL);
        assert_eq!(img.len(), (TILE.0 * TILE.1 * 4) as usize);
        assert!(img.chunks(4).all(|p| p[..3] != WELL && p[3] == 255));
    }

    #[test]
    fn portrait_gets_well_bars_left_and_right() {
        let (w, h) = (1080, 1920);
        let img = nv12_to_rgba_fit(&flat(w, h, 200, 128, 128), w, h, w, TILE, WELL);
        // fit_rect((1080, 1920), (320, 180)) == (110, 0, 100, 180).
        for y in [0, 90, 179] {
            assert_eq!(pixel(&img, 320, 0, y)[..3], WELL);
            assert_eq!(pixel(&img, 320, 109, y)[..3], WELL);
            assert_ne!(pixel(&img, 320, 110, y)[..3], WELL);
            assert_ne!(pixel(&img, 320, 209, y)[..3], WELL);
            assert_eq!(pixel(&img, 320, 210, y)[..3], WELL);
            assert_eq!(pixel(&img, 320, 319, y)[..3], WELL);
        }
    }

    #[test]
    fn stride_padding_is_skipped() {
        // 4x2 frame in rows of 8 bytes: the padding is garbage and must not show.
        let (w, h, stride) = (4u32, 2u32, 8u32);
        let mut f = vec![0u8; (stride * h + stride * h.div_ceil(2)) as usize];
        for r in 0..h as usize {
            f[r * 8..r * 8 + 4].fill(235);
            f[r * 8 + 4..r * 8 + 8].fill(16);
        }
        let uv = (stride * h) as usize;
        f[uv..uv + 4].fill(128);
        let img = nv12_to_rgba_fit(&f, w, h, stride, (4, 2), WELL);
        assert_eq!(img.len(), 4 * 2 * 4);
        assert!(img.chunks(4).all(|p| p[..3].iter().all(|&c| c >= 250)));
    }

    #[test]
    fn bilinear_blends_between_rows() {
        // A black row over a white row, scaled 2x2 to 4x4: the middle rows blend.
        let mut f = flat(2, 2, 16, 128, 128);
        f[2..4].fill(235);
        let img = nv12_to_rgba_fit(&f, 2, 2, 2, (4, 4), WELL);
        let r: Vec<u8> = (0..4).map(|y| pixel(&img, 4, 0, y)[0]).collect();
        assert!(r[0] <= 5 && r[3] >= 250, "{r:?}");
        assert!(r[0] < r[1] && r[1] < r[2] && r[2] < r[3], "{r:?}");
        // A fit that evens down to nothing draws only the well.
        let img = nv12_to_rgba_fit(&flat(2, 4, 235, 128, 128), 2, 4, 2, (1, 2), WELL);
        assert!(img.chunks(4).all(|p| p[..3] == WELL));
    }

    #[test]
    fn bad_input_gives_a_well_image() {
        let short = vec![128u8; 10];
        for (w, h, s) in [(4, 2, 4), (0, 2, 4), (4, 0, 4), (4, 2, 2), (4, 2, u32::MAX)] {
            let img = nv12_to_rgba_fit(&short, w, h, s, (3, 2), WELL);
            assert_eq!(img.len(), 3 * 2 * 4);
            assert!(img.chunks(4).all(|p| p == [12, 11, 10, 255]));
        }
        assert!(nv12_to_rgba_fit(&short, 4, 2, 4, (0, 0), WELL).is_empty());
        // Odd sizes read a full chroma row for the last line.
        let img = nv12_to_rgba_fit(&flat(4, 3, 235, 128, 128), 4, 3, 4, (4, 3), WELL);
        assert!(img.chunks(4).any(|p| p[..3] != WELL));
        // A stride narrower than a chroma row is not NV12.
        let img = nv12_to_rgba_fit(&flat(4, 2, 235, 128, 128), 3, 2, 3, (4, 2), WELL);
        assert!(img.chunks(4).all(|p| p[..3] == WELL));
    }
}
