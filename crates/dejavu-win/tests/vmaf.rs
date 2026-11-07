//! The VMAF port against libvmaf itself, on encodes made here with ffmpeg. Run with
//! `cargo test -p dejavu-win --test vmaf --profile test-release --locked -- --ignored --test-threads=1`
//! (take the shared GPU lock first: it encodes and scores 1080p video).
//!
//! The port's per-frame scores come from `dejavu-probe vmaf`; libvmaf's from ffmpeg's `libvmaf`
//! filter with the default model (integer features) plus the float features the port mirrors.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use dejavu_core::size_policy::VMAF_PORT_MARGIN;

/// Spike media, used when present (they decide the bar on real game footage).
const SPIKE_DIR: &str = r"D:\Temp\dejavu-s3-vmaf\src";
const FRAMES: u32 = 120;

/// One frame as a log of named numbers.
type Metrics = BTreeMap<String, f64>;

fn ffmpeg(dir: &Path, args: &[&str]) {
    let out = Command::new("ffmpeg")
        .current_dir(dir)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .expect("run ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn ffmpeg_has(list: &str, name: &str) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", list])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(name))
        .unwrap_or(false)
}

/// libvmaf's per-frame metrics, in frame order. ffmpeg runs in `dir` with a relative log path,
/// because a drive letter's colon would end the filter option.
fn libvmaf(dir: &Path, reference: &str, dist: &str) -> Vec<Metrics> {
    let log = format!("{dist}.json");
    let graph = format!(
        "[0][1]libvmaf=log_fmt=json:log_path={log}:n_threads=8:\
         feature='name=float_adm|name=float_vif|name=float_motion'"
    );
    ffmpeg(
        dir,
        &[
            "-i", dist, "-i", reference, "-lavfi", &graph, "-f", "null", "-",
        ],
    );
    let text = std::fs::read_to_string(dir.join(&log)).unwrap();
    parse_libvmaf_log(&text)
}

/// A minimal reader for libvmaf's json log: every `"frameNum": n` and the flat
/// `"metrics": { "name": value, ... }` object after it.
fn parse_libvmaf_log(text: &str) -> Vec<Metrics> {
    let mut frames: Vec<(u64, Metrics)> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("\"frameNum\":") {
        rest = &rest[at + 11..];
        let num: u64 = rest
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let open = rest.find("\"metrics\":").unwrap();
        let body = &rest[open..];
        let body = &body[body.find('{').unwrap() + 1..body.find('}').unwrap()];
        let mut m = Metrics::new();
        for pair in body.split(',') {
            if let Some((k, v)) = pair.split_once(':') {
                m.insert(
                    k.trim().trim_matches('"').to_string(),
                    v.trim().parse().unwrap(),
                );
            }
        }
        frames.push((num, m));
    }
    frames.sort_by_key(|f| f.0);
    frames.into_iter().map(|f| f.1).collect()
}

/// The port's per-frame metrics, under libvmaf's float feature names.
fn port(dir: &Path, reference: &str, dist: &str) -> (Vec<Metrics>, f64) {
    let out = Command::new(env!("CARGO_BIN_EXE_dejavu-probe"))
        .current_dir(dir)
        .args(["vmaf", reference, dist])
        .output()
        .expect("run dejavu-probe");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "probe: {text} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut frames = Vec::new();
    let mut ms = 0.0;
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        match t.as_slice() {
            [
                "frame",
                _,
                "vmaf",
                v,
                "adm2",
                a,
                "motion2",
                m,
                "vif",
                v0,
                v1,
                v2,
                v3,
            ] => {
                let mut x = Metrics::new();
                for (k, s) in [
                    ("vmaf", v),
                    ("adm2", a),
                    ("motion2", m),
                    ("vif_scale0", v0),
                    ("vif_scale1", v1),
                    ("vif_scale2", v2),
                    ("vif_scale3", v3),
                ] {
                    x.insert(k.to_string(), s.parse().unwrap());
                }
                frames.push(x);
            }
            ["ms_per_frame", v] => ms = v.parse().unwrap(),
            _ => {}
        }
    }
    (frames, ms)
}

struct Row {
    input: String,
    ours: f64,
    theirs: f64,
    max_frame: f64,
    features: Vec<(&'static str, f64)>,
    ms: f64,
}

fn compare(dir: &Path, input: &str, reference: &str, dist: &str) -> Row {
    let theirs = libvmaf(dir, reference, dist);
    let (ours, ms) = port(dir, reference, dist);
    assert_eq!(ours.len(), theirs.len(), "{input}: frame counts differ");
    assert!(!ours.is_empty(), "{input}: no frames");
    let n = ours.len() as f64;
    let mean = |v: &[Metrics], k: &str| v.iter().map(|m| m[k]).sum::<f64>() / n;
    let max_frame = ours
        .iter()
        .zip(&theirs)
        .map(|(a, b)| (a["vmaf"] - b["vmaf"]).abs())
        .fold(0.0, f64::max);
    let features = [
        "adm2",
        "motion2",
        "vif_scale0",
        "vif_scale1",
        "vif_scale2",
        "vif_scale3",
    ]
    .into_iter()
    .map(|k| {
        let d = ours
            .iter()
            .zip(&theirs)
            .map(|(a, b)| (a[k] - b[k]).abs())
            .sum::<f64>()
            / n;
        (k, d)
    })
    .collect();
    Row {
        input: input.to_string(),
        ours: mean(&ours, "vmaf"),
        theirs: mean(&theirs, "vmaf"),
        max_frame,
        features,
        ms,
    }
}

fn find_spike(prefix: &str) -> Option<PathBuf> {
    for dir in [SPIKE_DIR, r"D:\Temp\dejavu-s3-vmaf\out"] {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(prefix) {
                return Some(e.path());
            }
        }
    }
    None
}

#[test]
#[ignore = "media"]
fn matches_libvmaf() {
    if !ffmpeg_has("-filters", "libvmaf") {
        println!("SKIP: ffmpeg with libvmaf not on PATH");
        return;
    }
    if !ffmpeg_has("-encoders", "libsvtav1") {
        println!("SKIP: ffmpeg with libsvtav1 not on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("dejavu-vmaf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let frames = FRAMES.to_string();
    let mut rows = Vec::new();

    for scene in ["testsrc2", "mandelbrot"] {
        let reference = format!("{scene}_ref.y4m");
        let src = format!("{scene}=size=1920x1080:rate=60");
        ffmpeg(
            &dir,
            &[
                "-f",
                "lavfi",
                "-i",
                &src,
                "-frames:v",
                &frames,
                "-pix_fmt",
                "yuv420p",
                &reference,
            ],
        );
        for crf in [20, 35, 50] {
            let enc = format!("{scene}_crf{crf}.mkv");
            let dist = format!("{scene}_crf{crf}.y4m");
            let crf_s = crf.to_string();
            ffmpeg(
                &dir,
                &[
                    "-i",
                    &reference,
                    "-c:v",
                    "libsvtav1",
                    "-preset",
                    "8",
                    "-crf",
                    &crf_s,
                    &enc,
                ],
            );
            ffmpeg(&dir, &["-i", &enc, "-pix_fmt", "yuv420p", &dist]);
            rows.push(compare(
                &dir,
                &format!("{scene} crf {crf}"),
                &reference,
                &dist,
            ));
            let _ = std::fs::remove_file(dir.join(&dist));
        }
        let _ = std::fs::remove_file(dir.join(&reference));
    }

    let hud = Path::new(SPIKE_DIR).join("c_hud_ref.mkv");
    if hud.exists() {
        let hud_s = hud.to_string_lossy().to_string();
        ffmpeg(
            &dir,
            &[
                "-i",
                &hud_s,
                "-frames:v",
                &frames,
                "-pix_fmt",
                "yuv420p",
                "hud_ref.y4m",
            ],
        );
        for crf in [20, 35, 50] {
            let enc = format!("hud_crf{crf}.mkv");
            let dist = format!("hud_crf{crf}.y4m");
            let crf_s = crf.to_string();
            ffmpeg(
                &dir,
                &[
                    "-i",
                    "hud_ref.y4m",
                    "-c:v",
                    "libsvtav1",
                    "-preset",
                    "8",
                    "-crf",
                    &crf_s,
                    &enc,
                ],
            );
            ffmpeg(&dir, &["-i", &enc, "-pix_fmt", "yuv420p", &dist]);
            rows.push(compare(
                &dir,
                &format!("c_hud crf {crf}"),
                "hud_ref.y4m",
                &dist,
            ));
            let _ = std::fs::remove_file(dir.join(&dist));
        }
        match find_spike("shr_svt_p4_crf32") {
            Some(p) => {
                let p_s = p.to_string_lossy().to_string();
                ffmpeg(
                    &dir,
                    &[
                        "-i",
                        &p_s,
                        "-frames:v",
                        &frames,
                        "-pix_fmt",
                        "yuv420p",
                        "hud_p4.y4m",
                    ],
                );
                rows.push(compare(
                    &dir,
                    "c_hud shr_svt_p4_crf32",
                    "hud_ref.y4m",
                    "hud_p4.y4m",
                ));
            }
            None => println!("skipped: shr_svt_p4_crf32 encode not found"),
        }
    } else {
        println!(
            "skipped: {} not found (and with it the shr_svt_p4_crf32 encode)",
            hud.display()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);

    println!(
        "{:<26} {:>10} {:>10} {:>8} {:>12}  feature mean |d| (adm2 motion2 vif0..3)  ms/frame",
        "input", "port", "libvmaf", "d mean", "max frame d"
    );
    let mut worst_clip: f64 = 0.0;
    let mut failures = Vec::new();
    for r in &rows {
        let d = r.ours - r.theirs;
        worst_clip = worst_clip.max(d.abs());
        let feats: Vec<String> = r.features.iter().map(|(_, v)| format!("{v:.6}")).collect();
        println!(
            "{:<26} {:>10.4} {:>10.4} {:>+8.4} {:>12.4}  {}  {:.1}",
            r.input,
            r.ours,
            r.theirs,
            d,
            r.max_frame,
            feats.join(" "),
            r.ms
        );
        for (k, v) in &r.features {
            if *v > 0.005 {
                failures.push(format!("{}: {k} mean |d| {v:.6} > 0.005", r.input));
            }
        }
        if r.max_frame > 0.5 {
            failures.push(format!(
                "{}: max per-frame |d| {:.4} > 0.5",
                r.input, r.max_frame
            ));
        }
        if d.abs() > VMAF_PORT_MARGIN {
            failures.push(format!(
                "{}: clip |d| {:.4} > VMAF_PORT_MARGIN {VMAF_PORT_MARGIN}",
                r.input,
                d.abs()
            ));
        }
    }
    println!("worst per-clip |d|: {worst_clip:.4} (VMAF_PORT_MARGIN {VMAF_PORT_MARGIN})");
    assert!(failures.is_empty(), "{failures:#?}");
}
