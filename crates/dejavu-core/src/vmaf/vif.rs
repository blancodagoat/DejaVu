//! The VMAF VIF feature (visual information fidelity) at four scales.
//!
//! Ported from libvmaf v3.0.0:
//! - `libvmaf/src/feature/vif.c` `compute_vif`: the scale loop, with `VIF_OPT_HANDLE_BORDERS`
//!   (borders kept), kernelscale 1.0 and the default enhancement gain limit 100.
//! - `libvmaf/src/feature/vif_tools.c`: `vif_filter1d_table_s[0]` (the kernelscale 1.0 rows of
//!   the `#if 1` table), `vif_filter1d_s` / `_sq_s` / `_xy_s` (vertical pass, then horizontal,
//!   mirrored borders), `vif_dec2_s`, `vif_statistic_s` (the `matching_matlab` branch) and
//!   `log2f_approx` (`VIF_OPT_FAST_LOG2`).
//! - `libvmaf/src/feature/float_vif.c` `extract`: the -128 offset and `scale_n = num_n / den_n`.

use super::{LANES, Plane, Separable, horizontal_into, mirror};

/// `vif_filter1d_table_s[vif_kernelscale_1]`, verbatim from `vif_tools.c`.
#[allow(clippy::excessive_precision)]
const FILTERS: [&[f32]; 4] = [
    &[
        0.00745626912,
        0.0142655009,
        0.0250313189,
        0.0402820669,
        0.0594526194,
        0.0804751068,
        0.0999041125,
        0.113746084,
        0.118773937,
        0.113746084,
        0.0999041125,
        0.0804751068,
        0.0594526194,
        0.0402820669,
        0.0250313189,
        0.0142655009,
        0.00745626912,
    ],
    &[
        0.0189780835,
        0.0558981746,
        0.120920904,
        0.192116052,
        0.224173605,
        0.192116052,
        0.120920904,
        0.0558981746,
        0.0189780835,
    ],
    &[
        0.054488685,
        0.244201347,
        0.402619958,
        0.244201347,
        0.054488685,
    ],
    &[0.166378498, 0.667243004, 0.166378498],
];

/// `DEFAULT_VIF_ENHN_GAIN_LIMIT` (`vif_options.h`).
const ENHN_GAIN_LIMIT: f32 = 100.0;

/// The four VIF scale scores (`VMAF_feature_vif_scale0_score` .. `scale3`) of a distorted
/// plane `d` against its reference `r`. Identical planes score 1.0 at every scale.
///
/// Returns `[0.0; 4]` when either plane is invalid, the sizes differ, or the plane is too small
/// to reach scale 3 (under 8 px on a side).
pub fn vif_scales(r: &Plane, d: &Plane) -> [f64; 4] {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `vif_scales_avx2`'s only requirement is AVX2, which the CPU reports above.
        return unsafe { vif_scales_avx2(r, d) };
    }
    vif_scales_portable(r, d)
}

/// The same code compiled with AVX2 enabled, so the filter and statistic loops run 8 lanes
/// wide. AVX2 does not include FMA, so every multiply and add rounds exactly as in the
/// portable build and the results are bit-identical (a unit test checks it).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn vif_scales_avx2(r: &Plane, d: &Plane) -> [f64; 4] {
    vif_scales_portable(r, d)
}

/// [`vif_scales`] without the CPU dispatch. Everything it calls is `#[inline(always)]` so the
/// AVX2 copy above is AVX2 all the way down.
#[inline(always)]
pub(crate) fn vif_scales_portable(r: &Plane, d: &Plane) -> [f64; 4] {
    if !r.is_valid() || !d.is_valid() || (r.width, r.height) != (d.width, d.height) {
        return [0.0; 4];
    }
    let (mut w, mut h) = (r.width as usize, r.height as usize);
    if w < 8 || h < 8 {
        return [0.0; 4];
    }
    let (mut rf, mut df) = (Vec::new(), Vec::new());
    r.load_f32(&mut rf);
    d.load_f32(&mut df);
    let mut wk = Work::new();
    let mut out = [0.0f64; 4];
    for (scale, f) in FILTERS.iter().enumerate() {
        if scale > 0 {
            rf = decimate(&rf, w, h, f, &mut wk.sep);
            df = decimate(&df, w, h, f, &mut wk.sep);
            w /= 2;
            h /= 2;
        }
        let (num, den) = statistic(&rf, &df, w, h, f, &mut wk);
        out[scale] = num / den;
    }
    out
}

struct Work {
    sep: Separable,
    /// Vertical-pass rows: mu1, mu2, ref², dis², ref·dis.
    v: [Vec<f32>; 5],
    /// The same after the horizontal pass.
    hz: [Vec<f32>; 5],
    pad: Vec<f32>,
    stat: Vec<f32>,
}

impl Work {
    fn new() -> Work {
        Work {
            sep: Separable::new(),
            v: Default::default(),
            hz: Default::default(),
            pad: Vec::new(),
            stat: Vec::new(),
        }
    }
}

/// `compute_vif`'s step for scale > 0: filter with this scale's kernel, then `vif_dec2_s`
/// (every second sample of every second row, sizes rounded down). Only the even rows are
/// filtered; they are the ones `vif_dec2_s` keeps.
#[inline(always)]
fn decimate(src: &[f32], w: usize, h: usize, f: &[f32], sep: &mut Separable) -> Vec<f32> {
    let (nw, nh) = (w / 2, h / 2);
    let mut out = Vec::with_capacity(nw * nh);
    let mut row = vec![0.0f32; w];
    for i in 0..nh {
        sep.vertical(f, src, w, h, 2 * i);
        sep.horizontal(f, &mut row);
        out.extend(row.iter().step_by(2).take(nw));
    }
    out
}

/// The filtered moments of one scale and `vif_statistic_s` over them, a row at a time.
/// Returns the scale's `(num, den)`.
#[inline(always)]
fn statistic(r: &[f32], d: &[f32], w: usize, h: usize, f: &[f32], wk: &mut Work) -> (f64, f64) {
    let rad = f.len() / 2;
    for c in wk.v.iter_mut().chain(wk.hz.iter_mut()) {
        c.clear();
        c.resize(w, 0.0);
    }
    let (mut num, mut den) = (0.0f64, 0.0f64);
    for i in 0..h {
        {
            let [m1, m2, xx, yy, xy] = &mut wk.v;
            let (m1, m2, xx, yy, xy) = (
                &mut m1[..w],
                &mut m2[..w],
                &mut xx[..w],
                &mut yy[..w],
                &mut xy[..w],
            );
            let rows: Vec<(&[f32], &[f32])> = (0..f.len())
                .map(|k| {
                    let ii = mirror(i as isize - rad as isize + k as isize, h);
                    (&r[ii * w..ii * w + w], &d[ii * w..ii * w + w])
                })
                .collect();
            let mut j = 0;
            while j + LANES <= w {
                let mut acc = [[0.0f32; LANES]; 5];
                for (&(ra, da), &fk) in rows.iter().zip(f) {
                    let a: &[f32; LANES] = ra[j..j + LANES].try_into().unwrap();
                    let b: &[f32; LANES] = da[j..j + LANES].try_into().unwrap();
                    for l in 0..LANES {
                        let (a, b) = (a[l], b[l]);
                        acc[0][l] += fk * a;
                        acc[1][l] += fk * b;
                        acc[2][l] += fk * (a * a);
                        acc[3][l] += fk * (b * b);
                        acc[4][l] += fk * (a * b);
                    }
                }
                for (out, a) in [&mut *m1, &mut *m2, &mut *xx, &mut *yy, &mut *xy]
                    .into_iter()
                    .zip(&acc)
                {
                    out[j..j + LANES].copy_from_slice(a);
                }
                j += LANES;
            }
            for jj in j..w {
                let mut acc = [0.0f32; 5];
                for (&(ra, da), &fk) in rows.iter().zip(f) {
                    let (a, b) = (ra[jj], da[jj]);
                    acc[0] += fk * a;
                    acc[1] += fk * b;
                    acc[2] += fk * (a * a);
                    acc[3] += fk * (b * b);
                    acc[4] += fk * (a * b);
                }
                m1[jj] = acc[0];
                m2[jj] = acc[1];
                xx[jj] = acc[2];
                yy[jj] = acc[3];
                xy[jj] = acc[4];
            }
        }
        for c in 0..5 {
            horizontal_into(f, &wk.v[c], &mut wk.pad, &mut wk.hz[c][..w]);
        }
        let [m1, m2, xx, yy, xy] = &wk.hz;
        let (n, dd) = row_statistic(
            &m1[..w],
            &m2[..w],
            &xx[..w],
            &yy[..w],
            &xy[..w],
            &mut wk.stat,
        );
        num += n as f64;
        den += dd as f64;
    }
    (num, den)
}

/// One row of `vif_statistic_s`, `matching_matlab` branch. The per-pixel values are computed
/// branch-free (each C `if` becomes a select with the same result, and `MAX`/`MIN` keep the C
/// macros' `x > y ? x : y` form), so the loop vectorises; they are then summed in pixel order
/// into libvmaf's `float` row accumulators, which keeps the sums bit-identical.
#[inline(always)]
fn row_statistic(
    m1: &[f32],
    m2: &[f32],
    xx: &[f32],
    yy: &[f32],
    xy: &[f32],
    buf: &mut Vec<f32>,
) -> (f32, f32) {
    const SIGMA_NSQ: f32 = 2.0;
    const SIGMA_MAX_INV: f32 = (4.0 / (255.0 * 255.0)) as f32;
    const EPS: f32 = 1.0e-10;
    let w = m1.len();
    buf.clear();
    buf.resize(2 * w, 0.0);
    let (nums, dens) = buf.split_at_mut(w);
    let (m2, xx, yy, xy) = (&m2[..w], &xx[..w], &yy[..w], &xy[..w]);
    for j in 0..w {
        let (mu1, mu2) = (m1[j], m2[j]);
        let mu1_sq = mu1 * mu1;
        let mu2_sq = mu2 * mu2;
        let mu1_mu2 = mu1 * mu2;
        let sigma1_sq = xx[j] - mu1_sq;
        let sigma2_sq = yy[j] - mu2_sq;
        let sigma12 = xy[j] - mu1_mu2;

        let sigma1_sq = if sigma1_sq > 0.0 { sigma1_sq } else { 0.0 };
        let sigma2_sq = if sigma2_sq > 0.0 { sigma2_sq } else { 0.0 };
        let mut g = sigma12 / (sigma1_sq + EPS);
        let mut sv_sq = sigma2_sq - g * sigma12;
        let small1 = sigma1_sq < EPS;
        g = if small1 { 0.0 } else { g };
        sv_sq = if small1 { sigma2_sq } else { sv_sq };
        let sigma1_sq = if small1 { 0.0 } else { sigma1_sq };
        let small2 = sigma2_sq < EPS;
        g = if small2 { 0.0 } else { g };
        sv_sq = if small2 { 0.0 } else { sv_sq };
        let neg = g < 0.0;
        sv_sq = if neg { sigma2_sq } else { sv_sq };
        g = if neg { 0.0 } else { g };
        sv_sq = if sv_sq > EPS { sv_sq } else { EPS };
        g = if g < ENHN_GAIN_LIMIT {
            g
        } else {
            ENHN_GAIN_LIMIT
        };

        // Both arguments are ≥ 1 (a non-negative ratio plus 1), so `log2f_approx`'s zero and
        // negative cases can't occur and `log2_poly` is the whole function.
        let mut num_val = log2_poly(1.0 + (g * g * sigma1_sq) / (sv_sq + SIGMA_NSQ));
        let mut den_val = log2_poly(1.0 + sigma1_sq / SIGMA_NSQ);
        num_val = if sigma12 < 0.0 { 0.0 } else { num_val };
        let low = sigma1_sq < SIGMA_NSQ;
        num_val = if low {
            1.0 - sigma2_sq * SIGMA_MAX_INV
        } else {
            num_val
        };
        den_val = if low { 1.0 } else { den_val };
        nums[j] = num_val;
        dens[j] = den_val;
    }
    let (mut acc_num, mut acc_den) = (0.0f32, 0.0f32);
    for (&n, &d) in nums.iter().zip(dens.iter()) {
        acc_num += n;
        acc_den += d;
    }
    (acc_num, acc_den)
}

/// `log2f_approx` from `vif_tools.c` (`VIF_OPT_FAST_LOG2`): exponent plus a degree-8
/// polynomial in the mantissa, evaluated with Horner's rule in `float`.
#[cfg(test)]
fn log2f_approx(x: f32) -> f32 {
    if x == 0.0 {
        return f32::NEG_INFINITY;
    }
    if x < 0.0 {
        return f32::NAN;
    }
    log2_poly(x)
}

/// `log2f_approx` for a positive, finite `x`.
#[allow(clippy::excessive_precision)]
#[inline(always)]
fn log2_poly(x: f32) -> f32 {
    const POLY: [f32; 9] = [
        -0.012671635276421,
        0.064841182402670,
        -0.157048836463065,
        0.257167726303123,
        -0.353800560300520,
        0.480131410397451,
        -0.721314327952201,
        1.442694803896991,
        0.0,
    ];
    let u = x.to_bits();
    let exponent = (u & 0x7F80_0000) >> 23;
    let remain = f32::from_bits((u & 0x007F_FFFF) | 0x3F80_0000);
    let log_base = (exponent as i32 - 127) as f32;
    let t = remain - 1.0;
    let mut var = 0.0f32;
    for p in POLY {
        var = var * t + p;
    }
    log_base + var
}

#[cfg(test)]
mod log2_tests {
    use super::log2f_approx;

    #[test]
    fn vmaf_log2f_approx_is_close_to_log2_and_keeps_the_c_edge_cases() {
        for x in [1.0f32, 1.5, 2.0, 3.0, 10.0, 1234.5, 1e6] {
            assert!((log2f_approx(x) - x.log2()).abs() < 1e-4, "{x}");
        }
        assert_eq!(log2f_approx(1.0), 0.0);
        assert_eq!(log2f_approx(0.0), f32::NEG_INFINITY);
        assert!(log2f_approx(-1.0).is_nan());
    }
}
