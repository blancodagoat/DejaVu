//! The VMAF motion feature: the mean absolute difference between consecutive 5-tap-blurred
//! luma planes.
//!
//! Ported from libvmaf v3.0.0 `libvmaf/src/feature/float_motion.c` (`extract`, the frame
//! bookkeeping), `motion.c` (`vmaf_image_sad_c`, `compute_motion`), `motion_tools.h`
//! (`FILTER_5_s`) and `common/convolution.c` (`convolution_f32_c_s`: y pass, then x pass).

use super::{Plane, Separable};

/// `FILTER_5_s` from `motion_tools.h`, verbatim.
#[allow(clippy::excessive_precision)]
const FILTER_5: [f32; 5] = [
    0.054488685,
    0.244201342,
    0.402619947,
    0.244201342,
    0.054488685,
];

/// Motion state across a sequence of reference frames.
pub struct Motion {
    w: usize,
    h: usize,
    frame: Vec<f32>,
    prev: Vec<f32>,
    cur: Vec<f32>,
    has_prev: bool,
    sep: Separable,
}

impl Motion {
    pub fn new(w: u32, h: u32) -> Motion {
        let (w, h) = (w as usize, h as usize);
        Motion {
            w,
            h,
            frame: Vec::with_capacity(w * h),
            prev: vec![0.0; w * h],
            cur: vec![0.0; w * h],
            has_prev: false,
            sep: Separable::new(),
        }
    }

    /// The plane size this state was made for.
    pub fn size(&self) -> (u32, u32) {
        (self.w as u32, self.h as u32)
    }

    /// Adds the next reference frame. Returns `None` for the first frame and otherwise the
    /// `motion` score between the previous frame and this one, which libvmaf files under this
    /// frame's index (`VMAF_feature_motion_score`). VMAF's `motion2` for frame `n` is
    /// [`motion2`]`(motion[n], motion[n + 1])`, with `motion2[0] = 0` and the last frame's
    /// `motion2` equal to its own `motion` (`float_motion.c` `extract` and `flush`).
    ///
    /// An invalid plane, or one of a different size, restarts the sequence and returns `None`.
    pub fn push(&mut self, y: &Plane) -> Option<f64> {
        if !y.is_valid() {
            self.has_prev = false;
            return None;
        }
        let (w, h) = (y.width as usize, y.height as usize);
        if (w, h) != (self.w, self.h) {
            *self = Motion::new(y.width, y.height);
        }
        y.load_f32(&mut self.frame);
        let mut row = vec![0.0f32; w];
        for i in 0..h {
            self.sep.vertical(&FILTER_5, &self.frame, w, h, i);
            self.sep.horizontal(&FILTER_5, &mut row);
            self.cur[i * w..i * w + w].copy_from_slice(&row);
        }
        let score = self.has_prev.then(|| sad(&self.prev, &self.cur, w, h));
        std::mem::swap(&mut self.prev, &mut self.cur);
        self.has_prev = true;
        score
    }
}

/// `motion2 = min(motion[n], motion[n + 1])` (`float_motion.c` `extract`).
pub fn motion2(prev: f64, next: f64) -> f64 {
    prev.min(next)
}

/// `vmaf_image_sad_c`: an `f32` sum per row of `|a - b|`, then the mean. The frame total is
/// kept in `f64` (libvmaf: `float`).
fn sad(a: &[f32], b: &[f32], w: usize, h: usize) -> f64 {
    let mut total = 0.0f64;
    for i in 0..h {
        let (ra, rb) = (&a[i * w..i * w + w], &b[i * w..i * w + w]);
        let mut line = 0.0f32;
        for (&x, &y) in ra.iter().zip(rb) {
            line += (x - y).abs();
        }
        total += line as f64;
    }
    total / (w * h) as f64
}
