//! The VMAF ADM feature (additive detail metric, `adm2`): how much of the reference's detail
//! the distorted plane keeps, over four scales of a db2 wavelet.
//!
//! Ported from libvmaf v3.0.0:
//! - `libvmaf/src/feature/adm.c` `compute_adm`: the scale loop, `numden_limit`, `num / den`.
//! - `libvmaf/src/feature/adm_tools.c`: `dwt2_src_indices_filt_s` and `adm_dwt2_s` (db2 DWT,
//!   vertical pass then horizontal, its own symmetric border rule), `adm_decouple_s` (with
//!   `ADM_OPT_AVOID_ATAN` and the enhancement gain limit), `adm_csf_s`, `adm_csf_den_scale_s`,
//!   `adm_cm_s` and the `ADM_CM_THRESH_S_*` macros of `adm_tools.h` (contrast masking), and
//!   `DIVS` with `ADM_OPT_RECIP_DIVISION` on SSE2 (`rcp_s`: `rcpss` plus one Newton step).
//! - `libvmaf/src/feature/adm_tools.h` `dwt_quant_step`, `dwt_7_9_YCbCr_threshold[0]` and
//!   `dwt_7_9_basis_function_amplitudes` (the Watson 1997 CSF).
//! - `libvmaf/src/feature/adm_options.h` and `float_adm.c`: the defaults, `ADM_BORDER_FACTOR`
//!   0.1, `adm_enhn_gain_limit` 100, `adm_norm_view_dist` 3.0, `adm_ref_display_height` 1080,
//!   and the -128 offset of `picture_copy`.
//!
//! Per-pixel math is `f32` in libvmaf's order. `rcpss` is an approximation whose low bits differ
//! between CPU vendors; the port uses the same instruction, so on one PC it agrees with libvmaf
//! built for that PC.

use super::Plane;

/// `dwt2_db2_coeffs_lo_s` / `_hi_s`, verbatim.
#[allow(clippy::excessive_precision)]
const DB2_LO: [f32; 4] = [
    0.482962913144690,
    0.836516303737469,
    0.224143868041857,
    -0.129409522550921,
];
#[allow(clippy::excessive_precision)]
const DB2_HI: [f32; 4] = [
    -0.129409522550921,
    -0.224143868041857,
    0.836516303737469,
    -0.482962913144690,
];

const BORDER_FACTOR: f64 = 0.1;
const ENHN_GAIN_LIMIT: f64 = 100.0;
const NORM_VIEW_DIST: f64 = 3.0;
const REF_DISPLAY_HEIGHT: i32 = 1080;
#[allow(clippy::excessive_precision)]
const FLOAT_ONE_BY_30: f32 = 0.0333333351;
#[allow(clippy::excessive_precision)]
const FLOAT_ONE_BY_15: f32 = 0.0666666701;

/// Smallest side the port scores. Scale 3 works on a sixteenth of each side and the border
/// rules read index 1, so smaller planes would read outside libvmaf's buffers too.
const MIN_SIDE: u32 = 32;

/// VMAF's `adm2` of a distorted plane `d` against its reference `r`, in [0, ~1]; identical
/// planes score 1.0.
///
/// Returns 0.0 when either plane is invalid, the sizes differ, or a side is under 32 px, so a
/// broken input fails a quality gate rather than passing it.
pub fn adm2(r: &Plane, d: &Plane) -> f64 {
    if !r.is_valid()
        || !d.is_valid()
        || (r.width, r.height) != (d.width, d.height)
        || r.width < MIN_SIDE
        || r.height < MIN_SIDE
    {
        return 0.0;
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    r.load_f32(&mut a);
    d.load_f32(&mut b);
    compute_adm(a, b, r.width as usize, r.height as usize)
}

/// The four subbands of one DWT level, dense, `w x h` each.
struct Bands {
    a: Vec<f32>,
    v: Vec<f32>,
    h: Vec<f32>,
    d: Vec<f32>,
}

/// The three detail bands in libvmaf's angle order (`band_h`, `band_v`, `band_d`).
struct Hvd {
    h: Vec<f32>,
    v: Vec<f32>,
    d: Vec<f32>,
}

impl Hvd {
    fn zeros(n: usize) -> Hvd {
        Hvd {
            h: vec![0.0; n],
            v: vec![0.0; n],
            d: vec![0.0; n],
        }
    }

    fn angles(&self) -> [&[f32]; 3] {
        [&self.h, &self.v, &self.d]
    }
}

/// `compute_adm`, with the planes already offset by -128.
fn compute_adm(mut r: Vec<f32>, mut d: Vec<f32>, mut w: usize, mut h: usize) -> f64 {
    let numden_limit = 1e-10 * (w * h) as f64 / (1920.0 * 1080.0);
    let (mut num, mut den) = (0.0f64, 0.0f64);
    for scale in 0..4 {
        let ref_dwt = dwt2(&r, w, h);
        let dis_dwt = dwt2(&d, w, h);
        w = w.div_ceil(2);
        h = h.div_ceil(2);
        let rfactor = rfactors(scale);
        let (dec_r, dec_a) = decouple(&ref_dwt, &dis_dwt, w, h);
        let den_scale = csf_den_scale(&ref_dwt, &rfactor, w, h);
        let (csf_a, csf_f) = csf(&dec_a, &rfactor, w, h);
        let num_scale = cm(&dec_r, &csf_f, &csf_a, &rfactor, w, h);
        num += num_scale as f64;
        den += den_scale as f64;
        r = ref_dwt.a;
        d = dis_dwt.a;
    }
    let num = if num < numden_limit { 0.0 } else { num };
    let den = if den < numden_limit { 0.0 } else { den };
    if den == 0.0 { 1.0 } else { num / den }
}

/// `dwt2_src_indices_filt_s` for one axis: the four source rows (or columns) of output `i`.
fn dwt_indices(n: usize) -> Vec<[usize; 4]> {
    let n = n as isize;
    let fold = |k: isize| if k >= n { 2 * n - k - 1 } else { k };
    (0..(n + 1) / 2)
        .map(|i| {
            let i0 = 2 * i - 1;
            let i0 = if i0 < 0 { -i0 } else { fold(i0) };
            [i0, fold(2 * i), fold(2 * i + 1), fold(2 * i + 2)].map(|k| k as usize)
        })
        .collect()
}

/// `Σ f[k] · s[k]` from 0 in ascending order, as `adm_dwt2_s` sums it.
#[inline(always)]
fn tap4(f: &[f32; 4], s: [f32; 4]) -> f32 {
    let mut acc = 0.0f32;
    acc += f[0] * s[0];
    acc += f[1] * s[1];
    acc += f[2] * s[2];
    acc += f[3] * s[3];
    acc
}

/// `adm_dwt2_s`: one db2 level of a dense `w x h` plane into four `ceil(w/2) x ceil(h/2)` bands.
fn dwt2(src: &[f32], w: usize, h: usize) -> Bands {
    let (w2, h2) = (w.div_ceil(2), h.div_ceil(2));
    let (iy, ix) = (dwt_indices(h), dwt_indices(w));
    let n = w2 * h2;
    let mut out = Bands {
        a: vec![0.0; n],
        v: vec![0.0; n],
        h: vec![0.0; n],
        d: vec![0.0; n],
    };
    let mut lo = vec![0.0f32; w];
    let mut hi = vec![0.0f32; w];
    for (i, rows) in iy.iter().enumerate() {
        let r = rows.map(|k| &src[k * w..k * w + w]);
        for j in 0..w {
            let s = [r[0][j], r[1][j], r[2][j], r[3][j]];
            lo[j] = tap4(&DB2_LO, s);
            hi[j] = tap4(&DB2_HI, s);
        }
        let o = i * w2;
        for (j, c) in ix.iter().enumerate() {
            let sl = c.map(|k| lo[k]);
            out.a[o + j] = tap4(&DB2_LO, sl);
            out.v[o + j] = tap4(&DB2_HI, sl);
            let sh = c.map(|k| hi[k]);
            out.h[o + j] = tap4(&DB2_LO, sh);
            out.d[o + j] = tap4(&DB2_HI, sh);
        }
    }
    out
}

/// `DIVS(n, d)` with `ADM_OPT_RECIP_DIVISION`: `n * rcp_s(d)` on x86-64 (always SSE2), where
/// `rcp_s` refines `rcpss` with one Newton step. Plain division elsewhere, as libvmaf.
#[inline(always)]
fn divs(n: f32, d: f32) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_mm_cvtss_f32, _mm_rcp_ss, _mm_set_ss};
        // SAFETY: SSE is part of the x86-64 baseline, and these intrinsics touch no memory.
        let xi = unsafe { _mm_cvtss_f32(_mm_rcp_ss(_mm_set_ss(d))) };
        n * (xi + xi * (1.0 - d * xi))
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        n / d
    }
}

/// The decouple and CSF region: the 10 % border cut, widened by the filter taps and clamped.
/// Returns `(top, bottom, left, right)`.
fn tap_region(w: usize, h: usize) -> (usize, usize, usize, usize) {
    let (wi, hi) = (w as i64, h as i64);
    let left = (w as f64 * BORDER_FACTOR - 0.5 - 1.0) as i64;
    let top = (h as f64 * BORDER_FACTOR - 0.5 - 1.0) as i64;
    let right = wi - left + 2;
    let bottom = hi - top + 2;
    (
        top.max(0) as usize,
        bottom.min(hi) as usize,
        left.max(0) as usize,
        right.min(wi) as usize,
    )
}

/// The scoring region of `adm_csf_den_scale_s` and `adm_cm_s`: `(top, bottom, left, right)`,
/// not clamped (libvmaf compares them against the frame edges).
fn score_region(w: usize, h: usize) -> (i64, i64, i64, i64) {
    let left = (w as f64 * BORDER_FACTOR - 0.5) as i64;
    let top = (h as f64 * BORDER_FACTOR - 0.5) as i64;
    (top, h as i64 - top, left, w as i64 - left)
}

/// `adm_decouple_s`: split the distorted detail into the part explained by the reference
/// (restored, `r`) and the additive impairment (`a`).
fn decouple(rf: &Bands, ds: &Bands, w: usize, h: usize) -> (Hvd, Hvd) {
    let cos_1deg_sq = ((1.0f64 * std::f64::consts::PI / 180.0).cos()
        * (1.0f64 * std::f64::consts::PI / 180.0).cos()) as f32;
    let eps = 1e-30f32;
    let (top, bottom, left, right) = tap_region(w, h);
    let mut r = Hvd::zeros(w * h);
    let mut a = Hvd::zeros(w * h);
    // `k < 0 ? 0 : (k > 1 ? 1 : k)`; NaN passes through, as in C.
    let clamp01 = |k: f32| k.clamp(0.0, 1.0);
    // `if (angle_flag && (rst > 0.0)) rst = MIN(rst * limit, t)`, and MAX for rst < 0, in double.
    let enhance = |rst: f32, t: f32, flag: bool| -> f32 {
        if flag && (rst as f64) > 0.0 {
            (rst as f64 * ENHN_GAIN_LIMIT).min(t as f64) as f32
        } else if flag && (rst as f64) < 0.0 {
            (rst as f64 * ENHN_GAIN_LIMIT).max(t as f64) as f32
        } else {
            rst
        }
    };
    for i in top..bottom {
        for j in left..right {
            let p = i * w + j;
            let (oh, ov, od) = (rf.h[p], rf.v[p], rf.d[p]);
            let (th, tv, td) = (ds.h[p], ds.v[p], ds.d[p]);
            let kh = clamp01(divs(th, oh + eps));
            let kv = clamp01(divs(tv, ov + eps));
            let kd = clamp01(divs(td, od + eps));
            let (rh, rv, rd) = (kh * oh, kv * ov, kd * od);
            let ot_dp = oh * th + ov * tv;
            let o_mag_sq = oh * oh + ov * ov;
            let t_mag_sq = th * th + tv * tv;
            let flag = ot_dp >= 0.0 && ot_dp * ot_dp >= cos_1deg_sq * o_mag_sq * t_mag_sq;
            let rh = enhance(rh, th, flag);
            let rv = enhance(rv, tv, flag);
            let rd = enhance(rd, td, flag);
            r.h[p] = rh;
            r.v[p] = rv;
            r.d[p] = rd;
            a.h[p] = th - rh;
            a.v[p] = tv - rv;
            a.d[p] = td - rd;
        }
    }
    (r, a)
}

/// Watson's DWT model parameters for luma (`dwt_7_9_YCbCr_threshold[0]`).
const WATSON_A: f32 = 0.495;
const WATSON_K: f32 = 0.466;
const WATSON_F0: f32 = 0.401;
const WATSON_G: [f32; 4] = [1.501, 1.0, 0.534, 1.0];
/// `dwt_7_9_basis_function_amplitudes`, the first four scales.
#[allow(clippy::excessive_precision)]
const BASIS_AMPLITUDES: [[f32; 4]; 4] = [
    [0.62171, 0.67234, 0.72709, 0.67234],
    [0.34537, 0.41317, 0.49428, 0.41317],
    [0.18004, 0.22727, 0.28688, 0.22727],
    [0.091401, 0.11792, 0.15214, 0.11792],
];

/// `dwt_quant_step` with the default viewing distance and display height, in libvmaf's mix of
/// `double` and `float`.
fn dwt_quant_step(lambda: usize, theta: usize) -> f32 {
    let r = (NORM_VIEW_DIST * REF_DISPLAY_HEIGHT as f64 * std::f64::consts::PI / 180.0) as f32;
    let temp = (2.0f64.powi(lambda as i32 + 1) * WATSON_F0 as f64 * WATSON_G[theta] as f64
        / r as f64)
        .log10() as f32;
    let kt = WATSON_K * temp * temp;
    (2.0 * WATSON_A as f64 * 10.0f64.powf(kt as f64) / BASIS_AMPLITUDES[lambda][theta] as f64)
        as f32
}

/// `rfactor` of `adm_csf_s` / `adm_cm_s`: `1 / Q` for the h and v bands (theta 1) and the
/// diagonal band (theta 2).
fn rfactors(scale: usize) -> [f32; 3] {
    let f1 = 1.0f32 / dwt_quant_step(scale, 1);
    let f2 = 1.0f32 / dwt_quant_step(scale, 2);
    [f1, f1, f2]
}

/// `powf(accum, 1/3) + powf(area / 32, 1/3)`, the per-band tail of `adm_sum_cube_s`.
fn cube_root_tail(accum: f32, area: i64) -> f32 {
    accum.powf(1.0f32 / 3.0f32) + (area as i32 as f32 / 32.0f32).powf(1.0f32 / 3.0f32)
}

/// `adm_csf_den_scale_s`: the reference's CSF-weighted detail energy (the denominator).
fn csf_den_scale(src: &Bands, rfactor: &[f32; 3], w: usize, h: usize) -> f32 {
    let (top, bottom, left, right) = score_region(w, h);
    let mut acc = [0.0f32; 3];
    for i in top..bottom {
        let o = i as usize * w;
        let mut inner = [0.0f32; 3];
        for j in left..right {
            let p = o + j as usize;
            for (k, band) in [&src.h, &src.v, &src.d].into_iter().enumerate() {
                let x = (rfactor[k] * band[p]).abs();
                inner[k] += x * x * x;
            }
        }
        for k in 0..3 {
            acc[k] += inner[k];
        }
    }
    let area = (bottom - top) * (right - left);
    cube_root_tail(acc[0], area) + cube_root_tail(acc[1], area) + cube_root_tail(acc[2], area)
}

/// `adm_csf_s`: the CSF-weighted impairment (`csf_a`) and its masking filter input
/// (`csf_f = |csf_a| / 30`), over the tap region.
fn csf(src: &Hvd, rfactor: &[f32; 3], w: usize, h: usize) -> (Hvd, Hvd) {
    let (top, bottom, left, right) = tap_region(w, h);
    let mut dst = Hvd::zeros(w * h);
    let mut flt = Hvd::zeros(w * h);
    let srcs = src.angles();
    let dsts = [&mut dst.h, &mut dst.v, &mut dst.d];
    let flts = [&mut flt.h, &mut flt.v, &mut flt.d];
    for (theta, (dp, fp)) in dsts.into_iter().zip(flts).enumerate() {
        let sp = srcs[theta];
        for i in top..bottom {
            for j in left..right {
                let p = i * w + j;
                let v = rfactor[theta] * sp[p];
                dp[p] = v;
                fp[p] = FLOAT_ONE_BY_30 * v.abs();
            }
        }
    }
    (dst, flt)
}

/// `adm_cm_s`: contrast masking of the restored detail, summed as cubes per band (the
/// numerator). The row and column sets, the neighbour rule at the edges (index 1 above or left
/// of the first, the edge itself below or right of the last) and the summation order follow
/// libvmaf's nine `ADM_CM_THRESH_S_*` cases.
fn cm(src: &Hvd, csf_f: &Hvd, csf_a: &Hvd, rfactor: &[f32; 3], w: usize, h: usize) -> f32 {
    let (top, bottom, left, right) = score_region(w, h);
    let (wi, hi) = (w as i64, h as i64);
    let set = |lo: i64, hi_: i64, n: i64| -> Vec<usize> {
        let mut v = Vec::new();
        if lo <= 0 {
            v.push(0);
        }
        v.extend((lo.max(1)..hi_.min(n - 1)).map(|k| k as usize));
        if hi_ > n - 1 {
            v.push((n - 1) as usize);
        }
        v
    };
    let rows = set(top, bottom, hi);
    let cols = set(left, right, wi);
    let angles = csf_a.angles();
    let flts = csf_f.angles();
    let bands = src.angles();
    let mut acc = [0.0f32; 3];
    for &i in &rows {
        let ym = if i == 0 { 1 } else { i - 1 };
        let yp = if i == h - 1 { h - 1 } else { i + 1 };
        let mut inner = [0.0f32; 3];
        for &j in &cols {
            let xm = if j == 0 { 1 } else { j - 1 };
            let xp = if j == w - 1 { w - 1 } else { j + 1 };
            let mut thr = 0.0f32;
            for theta in 0..3 {
                let f = flts[theta];
                let mut sum = 0.0f32;
                sum += f[ym * w + xm];
                sum += f[ym * w + j];
                sum += f[ym * w + xp];
                sum += f[i * w + xm];
                sum += FLOAT_ONE_BY_15 * angles[theta][i * w + j].abs();
                sum += f[i * w + xp];
                sum += f[yp * w + xm];
                sum += f[yp * w + j];
                sum += f[yp * w + xp];
                thr += sum;
            }
            for k in 0..3 {
                let x = (bands[k][i * w + j] * rfactor[k]).abs() - thr;
                let x = if x < 0.0 { 0.0 } else { x };
                inner[k] += x * x * x;
            }
        }
        for k in 0..3 {
            acc[k] += inner[k];
        }
    }
    let area = (bottom - top) * (right - left);
    cube_root_tail(acc[0], area) + cube_root_tail(acc[1], area) + cube_root_tail(acc[2], area)
}
