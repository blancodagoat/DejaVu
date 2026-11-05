//! Media Foundation probes and synthetic fixtures. Run with
//! `cargo test -p dejavu-win --test media -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::frame_ticks;
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{audio_duration_100ns, has_decoder, measure_audio_level, probe_video};
use dejavu_win::testutil::{FixtureSpec, write_fixture};
use windows::Win32::Media::MediaFoundation::MFVideoFormat_H264;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dejavu-media-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn spec(fragmented: bool, audio: bool) -> FixtureSpec {
    FixtureSpec {
        width: 320,
        height: 240,
        frames: 30,
        fps: 30,
        luma: 200,
        fragmented,
        audio,
    }
}

fn fixture(name: &str, s: &FixtureSpec) -> PathBuf {
    let p = tmp(name);
    write_fixture(&p, s).unwrap();
    p
}

fn check_probe(p: &Path) {
    assert_eq!(probe_video(p, 10).unwrap().frames, 10);
    let full = probe_video(p, 1000).unwrap();
    assert_eq!(full.frames, 30);
    assert!((185.0..=215.0).contains(&full.luma), "luma {}", full.luma);
    let want = 29 * frame_ticks(30);
    assert!(
        (full.duration_100ns - want).abs() <= frame_ticks(30),
        "duration {}",
        full.duration_100ns
    );
}

#[test]
#[ignore = "media"]
fn probe_counts_and_luma() {
    let _g = ComGuard::mta();
    check_probe(&fixture("plain.mp4", &spec(false, false)));
}

#[test]
#[ignore = "media"]
fn probe_missing_file_errors() {
    let _g = ComGuard::mta();
    assert!(probe_video(Path::new("nope.mp4"), 1).is_err());
}

#[test]
#[ignore = "media"]
fn probe_fragmented_fixture() {
    let _g = ComGuard::mta();
    check_probe(&fixture("frag.mp4", &spec(true, false)));
}

#[test]
#[ignore = "media"]
fn h264_decoder_present() {
    let _g = ComGuard::mta();
    assert!(has_decoder(&MFVideoFormat_H264));
}

#[test]
#[ignore = "media"]
fn tone_measures_loud() {
    let _g = ComGuard::mta();
    let p = fixture("tone.mp4", &spec(false, true));
    let level = measure_audio_level(&p).unwrap();
    assert!(level > 0.01, "level {level}");
}

#[test]
#[ignore = "media"]
fn audio_duration_matches() {
    let _g = ComGuard::mta();
    let p = fixture("tone-dur.mp4", &spec(false, true));
    let d = audio_duration_100ns(&p).unwrap();
    assert!((d - 10_000_000).abs() <= 1_000_000, "audio duration {d}");
}
