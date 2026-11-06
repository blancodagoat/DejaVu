//! A Rust port of VMAF v0.6.1 (luma only, 8-bit), the quality gate for shrink.
//!
//! Ported from libvmaf at the pinned tag **v3.0.0** (github.com/Netflix/vmaf), the float feature
//! extractors (`float_vif`, `float_motion`, `float_adm`) and the nu-SVR predictor. [`Scorer`]
//! puts them together into libvmaf's per-frame score and [`mean`] pools a clip.
//! libvmaf and `vmaf_v0.6.1.json` are licensed BSD-2-Clause-Patent, and so is this port; the
//! notice and the model's SHA-256 are in `THIRD-PARTY-NOTICES.md`.
//!
//! Precision follows libvmaf: every per-pixel step is `f32` where libvmaf uses `float`, in the
//! same order of operations, so the filtered planes match its scalar path bit for bit. Only the
//! frame-level sums (a row total added to the frame total) are kept in `f64`, which is a little
//! more accurate than libvmaf's `float` frame accumulator; the difference is far below the
//! 6 decimals libvmaf prints.
//!
//! Bad input (a plane whose buffer is too short, a zero size, two planes of different sizes)
//! never panics: VIF scores zeros and motion restarts, which fails a quality gate rather than
//! passing it.

pub mod adm;
pub mod model;
pub mod motion;
pub mod vif;

use model::{Features, Model};
use motion::{Motion, motion2};

#[cfg(test)]
mod tests;

/// One frame's VMAF v0.6.1 features and score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scored {
    pub features: Features,
    pub vmaf: f64,
}

/// A frame whose features are known except `motion2`, which needs the next frame.
struct Pending {
    adm2: f64,
    vif: [f64; 4],
    /// libvmaf's `motion` of this frame (0 for the first one).
    motion: f64,
}

/// libvmaf's per-frame VMAF over a sequence of (reference, distorted) luma pairs, with the
/// v0.6.1 model and the default options. Motion is computed on the reference, as libvmaf does.
pub struct Scorer {
    motion: Motion,
    pending: Option<Pending>,
}

impl Scorer {
    pub fn new(w: u32, h: u32) -> Scorer {
        Scorer {
            motion: Motion::new(w, h),
            pending: None,
        }
    }

    /// Adds frame `n` and returns the VMAF of frame `n - 1` (`None` for the first frame):
    /// `motion2[n - 1] = min(motion[n - 1], motion[n])`, with `motion[0] = 0`.
    pub fn push(&mut self, r: &Plane, d: &Plane) -> Option<f64> {
        self.push_scored(r, d).map(|s| s.vmaf)
    }

    /// Scores the last frame with libvmaf's flush rule (`motion2 = motion` of that frame; 0 for
    /// a one-frame sequence) and resets the scorer for a new sequence.
    pub fn finish(&mut self) -> Option<f64> {
        self.finish_scored().map(|s| s.vmaf)
    }

    /// [`Scorer::push`] with the features.
    pub fn push_scored(&mut self, r: &Plane, d: &Plane) -> Option<Scored> {
        let motion = self.motion.push(r).unwrap_or(0.0);
        let next = Pending {
            adm2: adm::adm2(r, d),
            vif: vif::vif_scales(r, d),
            motion,
        };
        self.pending
            .replace(next)
            .map(|p| score(&p, motion2(p.motion, motion)))
    }

    /// [`Scorer::finish`] with the features.
    pub fn finish_scored(&mut self) -> Option<Scored> {
        let last = self.pending.take().map(|p| score(&p, p.motion));
        let (w, h) = self.motion.size();
        self.motion = Motion::new(w, h);
        last
    }
}

fn score(p: &Pending, motion2: f64) -> Scored {
    let features = Features {
        adm2: p.adm2,
        motion2,
        vif: p.vif,
    };
    Scored {
        features,
        vmaf: Model::v061().predict(&features),
    }
}

/// The arithmetic mean of per-frame scores (libvmaf's default pooling). An empty clip scores 0,
/// which fails any quality gate.
pub fn mean(scores: &[f64]) -> f64 {
    if scores.is_empty() {
        return 0.0;
    }
    scores.iter().sum::<f64>() / scores.len() as f64
}

/// An 8-bit luma plane. `stride` is in bytes (≥ `width`); row `y` starts at `y * stride`.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

impl Plane<'_> {
    /// Non-zero size, `stride ≥ width`, and a buffer long enough for every row.
    pub fn is_valid(&self) -> bool {
        let (w, h, s) = (self.width as u64, self.height as u64, self.stride as u64);
        w > 0 && h > 0 && s >= w && (self.data.len() as u64) >= s * (h - 1) + w
    }

    /// Copies the plane into a dense `f32` buffer with libvmaf's `picture_copy` offset of -128
    /// (`libvmaf/src/feature/picture_copy.c`, 8 bpc branch). The caller checked `is_valid`.
    #[inline(always)]
    pub(crate) fn load_f32(&self, out: &mut Vec<f32>) {
        let (w, h, s) = (
            self.width as usize,
            self.height as usize,
            self.stride as usize,
        );
        out.clear();
        out.reserve(w * h);
        for y in 0..h {
            out.extend(
                self.data[y * s..y * s + w]
                    .iter()
                    .map(|&p| p as f32 - 128.0),
            );
        }
    }
}

/// libvmaf's border rule (`convolution_edge_s` in `common/convolution_internal.h`, and the
/// scalar `vif_filter1d_s` in `vif_tools.c`): mirror without repeating the edge sample, so
/// `-1 -> 1` and `n -> n - 2`. The clamp only matters for planes smaller than the filter
/// radius, where libvmaf would read out of bounds.
#[inline(always)]
pub(crate) fn mirror(i: isize, n: usize) -> usize {
    let n = n as isize;
    let m = if i < 0 {
        -i
    } else if i >= n {
        2 * n - i - 1
    } else {
        i
    };
    m.clamp(0, n - 1) as usize
}

/// One separable filter pass pair over a dense `w x h` `f32` plane, vertical first and then
/// horizontal, with mirrored borders: libvmaf's `convolution_f32_c_s` (motion) and
/// `vif_filter1d_s` (VIF), which compute the same sums in the same order (accumulator starts
/// at 0, taps added in ascending order). The work buffers are reused across calls.
pub(crate) struct Separable {
    col: Vec<f32>,
    pad: Vec<f32>,
}

impl Separable {
    pub(crate) fn new() -> Separable {
        Separable {
            col: Vec::new(),
            pad: Vec::new(),
        }
    }

    /// Vertical pass of `f` for output row `i` into `self.col` (length `w`).
    #[inline(always)]
    pub(crate) fn vertical(&mut self, f: &[f32], src: &[f32], w: usize, h: usize, i: usize) {
        let r = f.len() / 2;
        let rows: Vec<&[f32]> = (0..f.len())
            .map(|k| {
                let ii = mirror(i as isize - r as isize + k as isize, h);
                &src[ii * w..ii * w + w]
            })
            .collect();
        self.col.clear();
        self.col.resize(w, 0.0);
        let col = &mut self.col[..w];
        let mut j = 0;
        while j + LANES <= w {
            let mut acc = [0.0f32; LANES];
            for (row, &fk) in rows.iter().zip(f) {
                let x: &[f32; LANES] = row[j..j + LANES].try_into().unwrap();
                for l in 0..LANES {
                    acc[l] += fk * x[l];
                }
            }
            col[j..j + LANES].copy_from_slice(&acc);
            j += LANES;
        }
        for (jj, c) in col.iter_mut().enumerate().skip(j) {
            let mut acc = 0.0f32;
            for (row, &fk) in rows.iter().zip(f) {
                acc += fk * row[jj];
            }
            *c = acc;
        }
    }

    /// Horizontal pass of `f` over `self.col` into `dst` (length `w`).
    #[inline(always)]
    pub(crate) fn horizontal(&mut self, f: &[f32], dst: &mut [f32]) {
        let w = self.col.len();
        horizontal_into(f, &self.col, &mut self.pad, &mut dst[..w]);
    }
}

/// `dst[j] = Σ_k f[k] · src[mirror(j - r + k)]`, taps in ascending order, through a mirrored
/// copy of the row in `pad` so the inner loop is a straight run the compiler vectorises.
#[inline(always)]
pub(crate) fn horizontal_into(f: &[f32], src: &[f32], pad: &mut Vec<f32>, dst: &mut [f32]) {
    let w = src.len();
    let r = f.len() / 2;
    pad.clear();
    pad.extend((0..w + 2 * r).map(|p| src[mirror(p as isize - r as isize, w)]));
    let mut j = 0;
    while j + LANES <= w {
        let mut acc = [0.0f32; LANES];
        for (k, &fk) in f.iter().enumerate() {
            let x: &[f32; LANES] = pad[j + k..j + k + LANES].try_into().unwrap();
            for l in 0..LANES {
                acc[l] += fk * x[l];
            }
        }
        dst[j..j + LANES].copy_from_slice(&acc);
        j += LANES;
    }
    for (jj, d) in dst.iter_mut().enumerate().skip(j) {
        let mut acc = 0.0f32;
        for (k, &fk) in f.iter().enumerate() {
            acc += fk * pad[jj + k];
        }
        *d = acc;
    }
}

/// Columns per register block in the filter loops. Each output still sums its taps in
/// ascending order from 0, so the blocking changes speed only, never a bit of the result.
pub(crate) const LANES: usize = 8;
