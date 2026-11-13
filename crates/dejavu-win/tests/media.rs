//! Media Foundation probes and synthetic fixtures. Run with
//! `cargo test -p dejavu-win --test media -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::frame_ticks;
use dejavu_core::mp4::{Detail, read_info_path};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::av1_available;
use dejavu_win::mf::simulate_no_hw_av1;
use dejavu_win::mf::{
    audio_duration_100ns, has_decoder, measure_audio_level, measure_tone_level,
    measure_tone_level_track, probe_video,
};
use dejavu_win::testutil::{
    FixtureCodec, FixtureExtras, FixtureSpec, rerun_without_hw_av1, write_detail_fixture,
    write_detail_fixture_as, write_fixture, write_fixture_ex,
};
use windows::Win32::Media::MediaFoundation::MFVideoFormat_H264;

fn tmp(name: &str) -> PathBuf {
    let dir = dejavu_core::testdir::remove_at_exit(
        std::env::temp_dir().join(format!("dejavu-media-{}", std::process::id())),
    );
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

/// The test binary's manifest (build.rs) makes Media Foundation stamp what it writes
/// 10.0, as in DejaVu.exe's segments, whose reader timing differs (see
/// `reader_mistime_fixture` in tests/remux.rs).
#[test]
#[ignore = "media"]
fn fixture_is_stamped_windows_10_like_the_app() {
    let _g = ComGuard::mta();
    let p = fixture("stamp.mp4", &spec(true, false));
    let v = dejavu_win::testutil::mf_writer_version(&p).expect("MF writer uuid box");
    assert!(v.starts_with("10.0."), "writer stamp {v}");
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

/// The fixture sizes `fixture_gop_lands` checks: the plan's 1280x720 at 60 fps, and
/// 640x360 at 30 fps, the only one of the two where the in-box H.264 encoder ignores a
/// GOP set through `ICodecAPI` alone (keys every 2 s), so the only one that catches a
/// fixture writer that stops passing it through `SetInputMediaType`.
const GOP_CASES: [(u32, u32, u32); 2] = [(1280, 720, 60), (640, 360, 30)];

/// Keyframe times of a constant-luma 6 s fixture written with a GOP of one second.
fn gop_fixture_keys(
    name: &str,
    codec: FixtureCodec,
    (width, height, fps): (u32, u32, u32),
) -> Result<Vec<i64>, String> {
    let p = tmp(name);
    let s = FixtureSpec {
        width,
        height,
        frames: 6 * fps,
        fps,
        luma: 100,
        fragmented: false,
        audio: false,
    };
    let extras = FixtureExtras {
        gop: Some(fps),
        codec,
        ..FixtureExtras::default()
    };
    write_fixture_ex(&p, &s, &extras)?;
    let info = read_info_path(&p, Detail::Keyframes).map_err(|e| format!("{e:?}"))?;
    Ok(info.keyframes_100ns)
}

/// Keys at 0, 1, 2, 3, 4 and 5 s, each within one frame.
fn assert_keys_every_second(keys: &[i64], fps: u32) {
    let frame = frame_ticks(fps);
    assert_eq!(keys.len(), 6, "{fps} fps keys {keys:?}");
    for (i, k) in keys.iter().enumerate() {
        let want = i as i64 * 10_000_000;
        assert!(
            (k - want).abs() <= frame,
            "{fps} fps key {i} at {k}, want {want}: {keys:?}"
        );
    }
}

#[test]
#[ignore = "media"]
fn fixture_gop_lands() {
    let _g = ComGuard::mta();
    for case in GOP_CASES {
        let name = format!("gop-h264-{}.mp4", case.0);
        let keys = gop_fixture_keys(&name, FixtureCodec::H264, case).unwrap();
        assert_keys_every_second(&keys, case.2);
    }
    if !av1_available() {
        println!("SKIP: AV1 half, no hardware AV1 encoder and decoder");
        return;
    }
    for case in GOP_CASES {
        let name = format!("gop-av1-{}.mp4", case.0);
        let keys = gop_fixture_keys(&name, FixtureCodec::Av1, case).unwrap();
        assert_keys_every_second(&keys, case.2);
    }
}

#[test]
#[ignore = "media"]
fn fixture_av1_refused_without_av1() {
    // This PC may have AV1: the body runs in a child that simulates a PC without it
    // (the AV1 encoder is looked for on the WARP adapter, which has none).
    if !simulate_no_hw_av1() {
        if !cfg!(any(debug_assertions, feature = "test-hooks")) {
            println!("SKIP: a release build without --features test-hooks has no hook");
            return;
        }
        rerun_without_hw_av1("fixture_av1_refused_without_av1", &[]);
        return;
    }
    let _g = ComGuard::mta();
    assert!(!av1_available(), "the WARP adapter offered an AV1 encoder");
    let r = gop_fixture_keys("no-av1.mp4", FixtureCodec::Av1, GOP_CASES[0]);
    assert_eq!(r, Err("no AV1 encoder".to_string()));
    let detail = tmp("no-av1-detail.mp4");
    let r = write_detail_fixture_as(&detail, 320, 240, 30, 1, 0, FixtureCodec::Av1);
    assert_eq!(r, Err("no AV1 encoder".to_string()));
    // The H.264 half still works on that PC, and the default detail fixture falls back.
    let keys = gop_fixture_keys("no-av1-h264.mp4", FixtureCodec::H264, GOP_CASES[0]).unwrap();
    assert_keys_every_second(&keys, GOP_CASES[0].2);
    write_detail_fixture(&detail, 320, 240, 30, 1, 0).unwrap();
    let info = read_info_path(&detail, Detail::Summary).unwrap();
    assert_eq!(
        &info.codec, b"avc1",
        "the default detail fixture is not H.264"
    );
    println!("ran: refusal path under the no-AV1 hook");
}

/// `soun` handler boxes in the file: one per audio track.
fn sound_tracks(p: &Path) -> usize {
    let bytes = std::fs::read(p).unwrap();
    bytes
        .windows(16)
        .filter(|w| &w[..4] == b"hdlr" && &w[12..16] == b"soun")
        .count()
}

#[test]
#[ignore = "media"]
fn fixture_two_audio_tracks() {
    let _g = ComGuard::mta();
    let p = tmp("two-tracks.mp4");
    let s = FixtureSpec {
        width: 320,
        height: 240,
        frames: 60,
        fps: 30,
        luma: 100,
        fragmented: false,
        audio: true,
    };
    let extras = FixtureExtras {
        audio_tracks: 2,
        ..FixtureExtras::default()
    };
    write_fixture_ex(&p, &s, &extras).unwrap();
    assert_eq!(sound_tracks(&p), 2);
    // The sine's amplitude is 8000 of 32768 (0.24); AAC keeps it close.
    let level = |hz, track| measure_tone_level_track(&p, hz, track).unwrap();
    let (a440, a660) = (level(440.0, 0), level(660.0, 1));
    assert!(a440 > 0.15, "440 Hz on track 0: {a440}");
    assert!(a660 > 0.15, "660 Hz on track 1: {a660}");
    // Each track carries only its own tone.
    assert!(level(660.0, 0) < 0.02, "660 Hz leaked into track 0");
    assert!(level(440.0, 1) < 0.02, "440 Hz leaked into track 1");
    // Track 0 is what `measure_tone_level` reads.
    assert_eq!(measure_tone_level(&p, 440.0).unwrap(), a440);
    assert!(measure_tone_level_track(&p, 440.0, 2).is_err());
    // A one-track fixture keeps its single `soun` track.
    let one = tmp("one-track.mp4");
    write_fixture(&one, &s).unwrap();
    assert_eq!(sound_tracks(&one), 1);
}
