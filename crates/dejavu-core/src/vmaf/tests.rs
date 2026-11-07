//! Synthetic-plane tests for the VMAF port. The per-feature checks below pin VIF, motion and ADM
//! to numbers libvmaf printed; the whole-clip cross-check against libvmaf is the gated
//! `dejavu-win` test `vmaf::matches_libvmaf`.

use super::adm::adm2;
use super::model::{FeatureName, Features, Model};
use super::motion::{Motion, motion2};
use super::vif::vif_scales;
use super::{Plane, Scorer, mean};

/// Deterministic textured luma, integer only so the same plane can be rebuilt outside Rust:
/// a 16 px checkerboard, a 4 px checkerboard and a diagonal ramp. `shift` moves it left by
/// that many pixels.
fn texture(w: u32, h: u32, shift: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let xs = x + shift;
            let big = ((xs / 16 + y / 16) % 2) * 24;
            let small = ((xs / 4 + y / 4) % 2) * 12;
            let ramp = (xs * 7 + y * 13) % 25;
            v.push((100 + big + small + ramp) as u8);
        }
    }
    v
}

/// Integer noise in [-16, 16], rebuildable outside Rust.
fn integer_noise(src: &[u8], w: u32) -> Vec<u8> {
    src.iter()
        .enumerate()
        .map(|(i, &p)| {
            let (x, y) = (i as u32 % w, i as u32 / w);
            let hsh =
                (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503).wrapping_add(0x9e37)) >> 16;
            (p as i32 + (hsh % 33) as i32 - 16).clamp(0, 255) as u8
        })
        .collect()
}

/// Gaussian noise with a fixed seed (xorshift64 + Box-Muller).
fn gaussian_noise(src: &[u8], sigma: f64, seed: u64) -> Vec<u8> {
    let mut s = seed;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        ((s >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    };
    src.iter()
        .map(|&p| {
            let (u1, u2) = (next(), next());
            let n = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos() * sigma;
            (p as f64 + n).round().clamp(0.0, 255.0) as u8
        })
        .collect()
}

fn plane(data: &[u8], w: u32, h: u32) -> Plane<'_> {
    Plane {
        data,
        width: w,
        height: h,
        stride: w,
    }
}

#[test]
fn vmaf_vif_identical_planes_score_one() {
    let (w, h) = (256, 192);
    let a = texture(w, h, 0);
    let s = vif_scales(&plane(&a, w, h), &plane(&a, w, h));
    for (i, v) in s.iter().enumerate() {
        assert!((v - 1.0).abs() < 1e-6, "scale {i}: {v}");
    }
}

/// The plan asked for every scale in (0.2, 0.95). libvmaf itself scores this pair's scale 3 at
/// 0.964 (see the cross-check below): after three blur-and-halve steps i.i.d. noise is mostly
/// gone, and `sigma_nsq = 2` dominates what is left. So the upper bound is 0.97 here.
#[test]
fn vmaf_vif_noise_lowers_every_scale_and_scale0_most() {
    let (w, h) = (256, 192);
    let a = texture(w, h, 0);
    let b = gaussian_noise(&a, 8.0, 0x5eed);
    let s = vif_scales(&plane(&a, w, h), &plane(&b, w, h));
    for (i, v) in s.iter().enumerate() {
        assert!(*v > 0.2 && *v < 0.97, "scale {i}: {v} ({s:?})");
    }
    assert!(s[0] < s[1] && s[0] < s[2] && s[0] < s[3], "{s:?}");
}

#[test]
fn vmaf_vif_honours_the_stride() {
    let (w, h) = (128, 96);
    let a = texture(w, h, 0);
    let b = integer_noise(&a, w);
    let pad = |src: &[u8]| -> Vec<u8> {
        src.chunks(w as usize)
            .flat_map(|r| r.iter().copied().chain([7u8; 13]))
            .collect()
    };
    let (pa, pb) = (pad(&a), pad(&b));
    let dense = vif_scales(&plane(&a, w, h), &plane(&b, w, h));
    let strided = vif_scales(
        &Plane {
            data: &pa,
            width: w,
            height: h,
            stride: w + 13,
        },
        &Plane {
            data: &pb,
            width: w,
            height: h,
            stride: w + 13,
        },
    );
    assert_eq!(dense, strided);
}

/// The AVX2 build of VIF (picked at run time) must give the same bits as the portable one.
#[test]
fn vmaf_vif_cpu_paths_agree_bit_for_bit() {
    let (w, h) = (203, 117); // odd sizes exercise the scalar tails of the 8-lane loops
    let a = texture(w, h, 5);
    let b = gaussian_noise(&a, 8.0, 7);
    let (pa, pb) = (plane(&a, w, h), plane(&b, w, h));
    assert_eq!(
        vif_scales(&pa, &pb),
        super::vif::vif_scales_portable(&pa, &pb)
    );
}

#[test]
fn vmaf_vif_rejects_bad_input_with_zeros() {
    let a = texture(64, 64, 0);
    let b = texture(64, 48, 0);
    // Different sizes, a buffer too short for its claimed size, and a degenerate plane all score
    // 0: the safe direction for a quality gate.
    assert_eq!(vif_scales(&plane(&a, 64, 64), &plane(&b, 64, 48)), [0.0; 4]);
    assert_eq!(vif_scales(&plane(&a, 64, 80), &plane(&a, 64, 80)), [0.0; 4]);
    assert_eq!(vif_scales(&plane(&a, 0, 0), &plane(&a, 0, 0)), [0.0; 4]);
}

#[test]
fn vmaf_motion_of_a_constant_sequence_is_zero() {
    let (w, h) = (128, 96);
    let a = texture(w, h, 0);
    let mut m = Motion::new(w, h);
    assert_eq!(m.push(&plane(&a, w, h)), None);
    for _ in 0..3 {
        assert_eq!(m.push(&plane(&a, w, h)), Some(0.0));
    }
}

#[test]
fn vmaf_motion_of_a_shifted_texture_is_positive() {
    let (w, h) = (128, 96);
    let a = texture(w, h, 0);
    let b = texture(w, h, 1);
    let mut m = Motion::new(w, h);
    assert_eq!(m.push(&plane(&a, w, h)), None);
    let s = m.push(&plane(&b, w, h)).expect("second frame scores");
    assert!(s > 0.0, "{s}");
}

#[test]
fn vmaf_motion_restarts_on_a_size_change() {
    let a = texture(64, 64, 0);
    let b = texture(32, 32, 0);
    let mut m = Motion::new(64, 64);
    assert_eq!(m.push(&plane(&a, 64, 64)), None);
    assert_eq!(m.push(&plane(&b, 32, 32)), None);
    assert_eq!(m.push(&plane(&b, 32, 32)), Some(0.0));
}

#[test]
fn vmaf_motion2_is_the_min() {
    assert_eq!(motion2(3.0, 2.0), 2.0);
    assert_eq!(motion2(1.5, 4.0), 1.5);
}

#[test]
fn vmaf_model_v061_has_six_features_in_libvmaf_order() {
    let m = Model::v061();
    assert_eq!(
        m.features(),
        &[
            FeatureName::Adm2,
            FeatureName::Motion2,
            FeatureName::VifScale(0),
            FeatureName::VifScale(1),
            FeatureName::VifScale(2),
            FeatureName::VifScale(3),
        ]
    );
    assert_eq!(m.support_vectors(), 211);
}

#[test]
fn vmaf_model_predicts_near_100_for_pristine_features() {
    let p = Model::v061().predict(&Features {
        adm2: 1.0,
        motion2: 0.0,
        vif: [1.0; 4],
    });
    assert!((97.0..=100.0).contains(&p), "{p}");
}

#[test]
fn vmaf_model_clips_garbage_to_0_100() {
    let m = Model::v061();
    let low = m.predict(&Features {
        adm2: -5.0,
        motion2: 0.0,
        vif: [1.0; 4],
    });
    assert!((0.0..=100.0).contains(&low), "{low}");
    let high = m.predict(&Features {
        adm2: 50.0,
        motion2: 500.0,
        vif: [50.0; 4],
    });
    assert!((0.0..=100.0).contains(&high), "{high}");
    let nan = m.predict(&Features {
        adm2: f64::NAN,
        motion2: 0.0,
        vif: [1.0; 4],
    });
    assert!((0.0..=100.0).contains(&nan), "{nan}");
}

#[test]
fn vmaf_model_rejects_a_broken_json() {
    assert!(Model::parse("{}").is_err());
    assert!(Model::parse("not json").is_err());
}

/// The embedded model is libvmaf v3.0.0's `model/vmaf_v0.6.1.json` byte for byte (SHA-256 in
/// THIRD-PARTY-NOTICES.md). A cheap guard against an edit or a line-ending conversion.
#[test]
fn vmaf_model_json_is_the_pinned_file() {
    let raw = include_bytes!("vmaf_v0.6.1.json");
    assert_eq!(raw.len(), 19_101, "size changed");
    assert!(!raw.contains(&b'\r'), "line endings were converted");
}

/// libvmaf's own float_vif and float_motion on two fixed pairs, measured 2026-11-06 with
/// ffmpeg 8.0.1's `libvmaf` filter (libvmaf v3.x, `feature=name=float_vif|name=float_motion`,
/// `n_threads=1`, yuv420p with flat chroma, json log at 6 decimals) on this PC (AVX2 paths).
/// Pair A: `texture(640, 360, 0)` vs `integer_noise` of it; motion from that frame to
/// `texture(640, 360, 3)`. Pair B: `texture(256, 192, 0)` vs its sigma-8 gaussian noise
/// (seed 0x5eed). The port agreed to every printed decimal for VIF and to 2.3e-6 for motion.
#[test]
fn vmaf_features_match_libvmaf_on_fixed_pairs() {
    let close = |got: [f64; 4], want: [f64; 4], pair: &str| {
        for i in 0..4 {
            assert!(
                (got[i] - want[i]).abs() < 2e-5,
                "{pair} scale {i}: {} vs libvmaf {}",
                got[i],
                want[i]
            );
        }
    };
    let (w, h) = (640, 360);
    let r0 = texture(w, h, 0);
    let r1 = texture(w, h, 3);
    let d0 = integer_noise(&r0, w);
    close(
        vif_scales(&plane(&r0, w, h), &plane(&d0, w, h)),
        [0.25908, 0.568045, 0.665071, 0.745315],
        "A",
    );
    let mut m = Motion::new(w, h);
    m.push(&plane(&r0, w, h));
    let mo = m.push(&plane(&r1, w, h)).unwrap();
    assert!(
        (mo - 7.392619).abs() < 2e-5,
        "motion {mo} vs libvmaf 7.392619"
    );

    let (w, h) = (256, 192);
    let a = texture(w, h, 0);
    let b = gaussian_noise(&a, 8.0, 0x5eed);
    close(
        vif_scales(&plane(&a, w, h), &plane(&b, w, h)),
        [0.29515, 0.868457, 0.940191, 0.964329],
        "B",
    );
}

/// Speed target: VIF plus motion on a 1920x1080 pair, single-threaded, under 60 ms in release
/// (`cargo test --profile test-release -p dejavu-core vmaf_perf -- --ignored --nocapture`).
#[test]
#[ignore = "perf"]
fn vmaf_perf_1080p_vif_and_motion() {
    let (w, h) = (1920, 1080);
    let a = texture(w, h, 0);
    let b = integer_noise(&a, w);
    let mut m = Motion::new(w, h);
    m.push(&plane(&a, w, h));
    let mut best = std::time::Duration::MAX;
    for _ in 0..6 {
        let t = std::time::Instant::now();
        let s = vif_scales(&plane(&a, w, h), &plane(&b, w, h));
        let mo = m.push(&plane(&b, w, h));
        std::hint::black_box((s, mo));
        best = best.min(t.elapsed());
    }
    println!(
        "vif + motion 1080p: best {:.1} ms",
        best.as_secs_f64() * 1e3
    );
    if cfg!(debug_assertions) {
        println!("debug build: timing not asserted");
    } else {
        assert!(best.as_millis() < 60, "{best:?}");
    }
}

/// A 3x3 box blur (integer, edges clamped): a mild, detail-losing distortion.
fn box_blur(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as i64, h as i64);
    let at = |x: i64, y: i64| src[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize] as u32;
    let mut out = Vec::with_capacity(src.len());
    for y in 0..h {
        for x in 0..w {
            let mut s = 0;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    s += at(x + dx, y + dy);
                }
            }
            out.push(((s + 4) / 9) as u8);
        }
    }
    out
}

#[test]
fn vmaf_adm_identical_planes_score_one() {
    let (w, h) = (256, 192);
    let a = texture(w, h, 0);
    let s = adm2(&plane(&a, w, h), &plane(&a, w, h));
    assert!((s - 1.0).abs() < 1e-6, "{s}");
}

#[test]
fn vmaf_adm_noise_lowers_the_score() {
    let (w, h) = (256, 192);
    let a = texture(w, h, 0);
    let b = gaussian_noise(&a, 8.0, 0x5eed);
    let s = adm2(&plane(&a, w, h), &plane(&b, w, h));
    assert!(s > 0.5 && s < 0.99, "{s}");
}

#[test]
fn vmaf_adm_honours_the_stride_and_rejects_bad_input() {
    let (w, h) = (128, 96);
    let a = texture(w, h, 0);
    let b = integer_noise(&a, w);
    let pad = |src: &[u8]| -> Vec<u8> {
        src.chunks(w as usize)
            .flat_map(|r| r.iter().copied().chain([7u8; 5]))
            .collect()
    };
    let (pa, pb) = (pad(&a), pad(&b));
    let strided = |data| Plane {
        data,
        width: w,
        height: h,
        stride: w + 5,
    };
    let dense = adm2(&plane(&a, w, h), &plane(&b, w, h));
    assert_eq!(dense, adm2(&strided(&pa), &strided(&pb)));
    assert_eq!(adm2(&plane(&a[..100], w, h), &plane(&b, w, h)), 0.0);
    assert_eq!(adm2(&plane(&a, w, h), &plane(&b, w, h - 1)), 0.0);
    let tiny = texture(16, 16, 0);
    assert_eq!(adm2(&plane(&tiny, 16, 16), &plane(&tiny, 16, 16)), 0.0);
}

/// Odd sizes exercise the DWT's border fold and the uneven halving at every scale.
#[test]
fn vmaf_adm_handles_odd_sizes() {
    let (w, h) = (101, 67);
    let a = texture(w, h, 0);
    let b = integer_noise(&a, w);
    assert!((adm2(&plane(&a, w, h), &plane(&a, w, h)) - 1.0).abs() < 1e-6);
    let s = adm2(&plane(&a, w, h), &plane(&b, w, h));
    assert!(s.is_finite() && s > 0.0 && s < 1.0, "{s}");
}

#[test]
fn vmaf_scorer_scores_every_frame_of_an_identical_sequence() {
    let (w, h) = (256, 192);
    let frames: Vec<Vec<u8>> = (0..5).map(|k| texture(w, h, k)).collect();
    let mut s = Scorer::new(w, h);
    let mut scores = Vec::new();
    for f in &frames {
        scores.extend(s.push(&plane(f, w, h), &plane(f, w, h)));
    }
    assert_eq!(scores.len(), 4, "push scores the previous frame");
    scores.extend(s.finish());
    assert_eq!(scores.len(), 5);
    for (i, v) in scores.iter().enumerate() {
        assert!(*v >= 97.0, "frame {i}: {v}");
    }
    assert!(s.finish().is_none(), "finish resets");
}

#[test]
fn vmaf_scorer_motion2_follows_libvmaf() {
    let (w, h) = (128, 96);
    let frames: Vec<Vec<u8>> = [0, 1, 4, 4].iter().map(|&k| texture(w, h, k)).collect();
    let mut m = Motion::new(w, h);
    let motion: Vec<f64> = frames
        .iter()
        .map(|f| m.push(&plane(f, w, h)).unwrap_or(0.0))
        .collect();
    let mut s = Scorer::new(w, h);
    let mut got = Vec::new();
    for f in &frames {
        got.extend(s.push_scored(&plane(f, w, h), &plane(f, w, h)));
    }
    got.extend(s.finish_scored());
    let m2: Vec<f64> = got.iter().map(|x| x.features.motion2).collect();
    assert_eq!(
        m2,
        vec![
            0.0,
            motion2(motion[1], motion[2]),
            motion2(motion[2], motion[3]),
            motion[3]
        ]
    );
    let mut one = Scorer::new(w, h);
    assert!(
        one.push(&plane(&frames[0], w, h), &plane(&frames[0], w, h))
            .is_none()
    );
    assert_eq!(one.finish_scored().unwrap().features.motion2, 0.0);
}

#[test]
fn vmaf_scorer_rates_a_blurred_copy_lower() {
    let (w, h) = (256, 192);
    let a = texture(w, h, 0);
    let b = box_blur(&a, w, h);
    let score = |d: &[u8]| {
        let mut s = Scorer::new(w, h);
        s.push(&plane(&a, w, h), &plane(d, w, h));
        s.finish().unwrap()
    };
    let (same, blurred) = (score(&a), score(&b));
    assert!(blurred < same - 1.0, "blurred {blurred} vs original {same}");
}

#[test]
fn vmaf_mean_pools_and_an_empty_clip_scores_zero() {
    assert_eq!(mean(&[90.0, 96.0, 99.0]), 95.0);
    assert_eq!(mean(&[]), 0.0);
}

/// libvmaf's own float_adm on fixed pairs, measured 2026-11-06 with ffmpeg 8.0.1's `libvmaf`
/// filter (`feature=name=float_adm`, `n_threads=1`, yuv420p with flat chroma, json log at
/// 6 decimals) on this PC. Pair A as in `vmaf_features_match_libvmaf_on_fixed_pairs`; pair C is
/// `texture(640, 360, 0)` against its `box_blur`.
#[test]
fn vmaf_adm_matches_libvmaf_on_fixed_pairs() {
    let (w, h) = (640, 360);
    let r = texture(w, h, 0);
    for (name, d, want) in [
        ("A", integer_noise(&r, w), ADM_A),
        ("C", box_blur(&r, w, h), ADM_C),
    ] {
        let got = adm2(&plane(&r, w, h), &plane(&d, w, h));
        assert!((got - want).abs() < 2e-5, "{name}: {got} vs libvmaf {want}");
    }
}

const ADM_A: f64 = 0.824558;
const ADM_C: f64 = 0.886564;

/// Speed target: the whole per-frame score (VIF, ADM, motion, model) on a 1920x1080 pair,
/// single-threaded, under 120 ms in release
/// (`cargo test --profile test-release -p dejavu-core vmaf_perf -- --ignored --nocapture`).
#[test]
#[ignore = "perf"]
fn vmaf_perf_1080p_scorer() {
    let (w, h) = (1920, 1080);
    let a = texture(w, h, 0);
    let b = integer_noise(&a, w);
    let mut adm_best = std::time::Duration::MAX;
    for _ in 0..4 {
        let t = std::time::Instant::now();
        std::hint::black_box(adm2(&plane(&a, w, h), &plane(&b, w, h)));
        adm_best = adm_best.min(t.elapsed());
    }
    let mut s = Scorer::new(w, h);
    s.push(&plane(&a, w, h), &plane(&b, w, h));
    let mut best = std::time::Duration::MAX;
    for _ in 0..6 {
        let t = std::time::Instant::now();
        std::hint::black_box(s.push(&plane(&a, w, h), &plane(&b, w, h)));
        best = best.min(t.elapsed());
    }
    println!(
        "adm 1080p: best {:.1} ms; whole score 1080p: best {:.1} ms",
        adm_best.as_secs_f64() * 1e3,
        best.as_secs_f64() * 1e3
    );
    if cfg!(debug_assertions) {
        println!("debug build: timing not asserted");
    } else {
        assert!(best.as_millis() < 120, "{best:?}");
    }
}
