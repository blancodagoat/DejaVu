//! Pass-through trim against Media Foundation. Run with
//! `cargo test -p dejavu-win --test trim --locked -- --ignored --test-threads=1`.
//!
//! The fixture carries an AAC tone so the audio path is exercised; it is written to the
//! file and never played.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::frame_ticks;
use dejavu_core::mp4::{Detail, read_info_path, snap_before};
use dejavu_core::naming::is_part_file;
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{audio_duration_100ns, audio_sample_times, probe_video};
use dejavu_win::remux::trim;
use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};

const SEC: i64 = 10_000_000;
const FRAMES: u32 = 300;

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-trim-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 1280x720, 30 fps, 300 frames, a key every 30 frames, a luma ramp and AAC audio.
fn fixture(d: &Path, name: &str) -> PathBuf {
    let p = d.join(name);
    let spec = FixtureSpec {
        width: 1280,
        height: 720,
        frames: FRAMES,
        fps: 30,
        luma: 120,
        fragmented: false,
        audio: true,
    };
    let extras = FixtureExtras {
        gop: Some(30),
        luma_ramp: true,
        ..FixtureExtras::default()
    };
    write_fixture_ex(&p, &spec, &extras).unwrap();
    p
}

/// The ramp's luma for source frame `i`.
fn ramp(i: i64) -> f64 {
    (16 + i * 200 / FRAMES as i64) as f64
}

fn first_luma(p: &Path) -> f64 {
    probe_video(p, 1).unwrap().luma
}

/// No part file anywhere in `d`.
fn no_part_files(d: &Path) -> bool {
    std::fs::read_dir(d)
        .unwrap()
        .all(|e| !is_part_file(&e.unwrap().path()))
}

#[test]
#[ignore = "media"]
fn trim_snaps_to_the_previous_key() {
    let _g = ComGuard::mta();
    let d = dir("snap");
    let src = fixture(&d, "src.mp4");
    let ft = frame_ticks(30);
    let keys = read_info_path(&src, Detail::Keyframes)
        .unwrap()
        .keyframes_100ns;
    let start = snap_before(&keys, 44 * SEC / 10);
    assert!(
        (start - 4 * SEC).abs() <= ft,
        "snapped to {start}: {keys:?}"
    );

    let dst = d.join("out.mp4");
    let t = trim(&src, start, 7 * SEC, &dst).unwrap();
    assert_eq!(t.path, dst);
    assert!((t.start_100ns - start).abs() <= ft / 2, "{}", t.start_100ns);

    let info = read_info_path(&dst, Detail::Keyframes).unwrap();
    assert!(info.frames.abs_diff(90) <= 1, "frames {}", info.frames);
    assert_eq!(
        info.keyframes_100ns.first(),
        Some(&0),
        "{:?}",
        info.keyframes_100ns
    );
    assert!(
        (info.duration_100ns - 3 * SEC).abs() <= ft,
        "{}",
        info.duration_100ns
    );
    let luma = first_luma(&dst);
    assert!(
        (luma - ramp(120)).abs() <= 2.0,
        "first luma {luma} vs {}",
        ramp(120)
    );
    let audio = audio_duration_100ns(&dst).unwrap();
    assert!(
        (audio - info.duration_100ns).abs() <= 500_000,
        "audio {audio} vs video {}",
        info.duration_100ns
    );
    assert!(no_part_files(&d));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn original_is_untouched() {
    let _g = ComGuard::mta();
    let d = dir("untouched");
    let src = fixture(&d, "src.mp4");
    let before = std::fs::read(&src).unwrap();
    let modified = std::fs::metadata(&src).unwrap().modified().unwrap();

    trim(&src, 2 * SEC, 5 * SEC, &d.join("out.mp4")).unwrap();

    assert_eq!(std::fs::read(&src).unwrap(), before);
    assert_eq!(
        std::fs::metadata(&src).unwrap().modified().unwrap(),
        modified
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn failure_leaves_nothing() {
    let _g = ComGuard::mta();
    let d = dir("failure");
    let src = fixture(&d, "src.mp4");

    let missing = d.join("no such dir").join("out.mp4");
    assert!(trim(&src, 2 * SEC, 5 * SEC, &missing).is_err());
    assert!(!missing.exists());
    assert!(!d.join("no such dir").exists());

    let short = d.join("short.mp4");
    assert_eq!(
        trim(&src, 2 * SEC, 2 * SEC + SEC / 2, &short)
            .err()
            .as_deref(),
        Some("A trim must be at least 1 second long.")
    );
    assert!(!short.exists());

    // An existing destination is never written over.
    let taken = d.join("taken.mp4");
    std::fs::write(&taken, b"keep me").unwrap();
    assert!(trim(&src, 2 * SEC, 5 * SEC, &taken).is_err());
    assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");

    // Not an MP4: the reader fails, nothing is left.
    let junk = d.join("junk.mp4");
    std::fs::write(&junk, b"not an mp4".repeat(100)).unwrap();
    let out = d.join("junk_trim.mp4");
    assert!(trim(&junk, 0, 2 * SEC, &out).is_err());
    assert!(!out.exists());

    assert!(no_part_files(&d));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn non_ascii_and_spaces() {
    let _g = ComGuard::mta();
    let d = dir("names").join("trim Ω é");
    std::fs::create_dir_all(&d).unwrap();
    let src = fixture(&d, "clip é.mp4");
    let dst = d.join("clip é_trim.mp4");
    let t = trim(&src, 3 * SEC, 6 * SEC, &dst).unwrap();
    assert_eq!(t.path, dst);
    assert!(read_info_path(&dst, Detail::Keyframes).unwrap().frames > 0);
    assert!(no_part_files(&d));
    let _ = std::fs::remove_dir_all(d.parent().unwrap());
}

#[test]
#[ignore = "media"]
fn trim_starts_at_every_key_the_ui_shows() {
    let _g = ComGuard::mta();
    let d = dir("every-key");
    let src = fixture(&d, "src.mp4");
    let ft = frame_ticks(30);
    let keys = read_info_path(&src, Detail::Keyframes)
        .unwrap()
        .keyframes_100ns;
    assert!(keys.len() >= 9, "{keys:?}");
    for &k in &keys[..keys.len() - 1] {
        let dst = d.join("out.mp4");
        let t = trim(&src, k, k + 2 * SEC, &dst).unwrap_or_else(|e| panic!("key {k}: {e}"));
        assert!(
            (t.start_100ns - k).abs() <= ft / 2,
            "key {k}: start {}",
            t.start_100ns
        );
        let info = read_info_path(&dst, Detail::Keyframes).unwrap();
        let first = *info.keyframes_100ns.first().unwrap();
        assert!(
            (first + t.start_100ns - k).abs() <= ft,
            "key {k}: first pts {first}"
        );
        let frame = (k as f64 * 30.0 / SEC as f64).round() as i64;
        let luma = first_luma(&dst);
        assert!(
            (luma - ramp(frame)).abs() <= 2.0,
            "key {k}: luma {luma} vs frame {frame}'s {}",
            ramp(frame)
        );
        std::fs::remove_file(&dst).unwrap();
    }
    assert!(no_part_files(&d));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn audio_starts_with_the_video() {
    let _g = ComGuard::mta();
    let d = dir("audio");
    let src = fixture(&d, "src.mp4");
    let keys = read_info_path(&src, Detail::Keyframes)
        .unwrap()
        .keyframes_100ns;
    let start = snap_before(&keys, 4 * SEC);
    let dst = d.join("out.mp4");
    trim(&src, start, start + 3 * SEC, &dst).unwrap();

    let times = audio_sample_times(&dst).unwrap();
    assert!(!times.is_empty());
    // One AAC frame at 48 kHz is 1024 samples, about 21 ms.
    let first = *times.iter().min().unwrap();
    assert!(first.abs() <= 213_334, "first audio pts {first}");
    assert!(
        times.iter().filter(|t| **t == 0).count() <= 1,
        "{:?}",
        &times[..8.min(times.len())]
    );
    let _ = std::fs::remove_dir_all(&d);
}
