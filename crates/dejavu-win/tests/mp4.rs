//! The core MP4 reader against Media Foundation, which is the arbiter. Run with
//! `cargo test -p dejavu-win --test mp4 --locked -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::frame_ticks;
use dejavu_core::mp4::{Detail, Mp4Error, read_info_path};
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{probe_video, scan_keyframes};
use dejavu_win::remux::concat;
use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-mp4-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn spec(frames: u32, fragmented: bool) -> FixtureSpec {
    FixtureSpec {
        width: 1280,
        height: 720,
        frames,
        fps: 30,
        luma: 120,
        fragmented,
        audio: false,
    }
}

fn gop30() -> FixtureExtras {
    FixtureExtras {
        gop: Some(30),
        ..FixtureExtras::default()
    }
}

fn fixture(d: &Path, name: &str, s: &FixtureSpec) -> PathBuf {
    let p = d.join(name);
    write_fixture_ex(&p, s, &gop30()).unwrap();
    p
}

fn assert_close(what: &str, got: &[i64], want: &[i64], tol: i64) {
    assert_eq!(got.len(), want.len(), "{what}: {got:?} vs {want:?}");
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() <= tol, "{what}: {got:?} vs {want:?}");
    }
}

#[test]
#[ignore = "media"]
fn fixture_matches_media_foundation() {
    let _g = ComGuard::mta();
    let d = dir("fixture");
    let p = fixture(&d, "gop30.mp4", &spec(150, false));
    let ft = frame_ticks(30);

    let info = read_info_path(&p, Detail::Keyframes).unwrap();
    assert_eq!(info.frames, 150);
    assert_eq!((info.width, info.height), (1280, 720));
    assert_eq!(&info.codec, b"avc1");
    let want: Vec<i64> = (0..5).map(|s| s * 10_000_000).collect();
    assert_close("keys", &info.keyframes_100ns, &want, ft);

    // probe_video's duration is the last frame's start; the track runs one frame on.
    let probe = probe_video(&p, 1000).unwrap();
    let end = probe.duration_100ns + ft;
    assert!(
        (info.duration_100ns - end).abs() <= ft,
        "duration {} vs probe end {end}",
        info.duration_100ns
    );

    let (scan_end, scan_keys) = scan_keyframes(&p).unwrap();
    assert_close("scan keys", &scan_keys, &info.keyframes_100ns, 10);
    assert!((scan_end - info.duration_100ns).abs() <= ft, "{scan_end}");

    let summary = read_info_path(&p, Detail::Summary).unwrap();
    assert!(summary.keyframes_100ns.is_empty());
    assert_eq!(summary.duration_100ns, info.duration_100ns);
    assert_eq!(summary.fps_milli, info.fps_milli);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn concat_output_matches() {
    let _g = ComGuard::mta();
    let d = dir("concat");
    let a = fixture(&d, "a.mp4", &spec(60, true));
    let b = fixture(&d, "b.mp4", &spec(60, true));
    let clip = d.join("clip.mp4");
    concat(&[a, b], &clip).unwrap();
    let ft = frame_ticks(30);

    let info = read_info_path(&clip, Detail::Keyframes).unwrap();
    assert_eq!(info.frames, 120);
    let (scan_end, scan_keys) = scan_keyframes(&clip).unwrap();
    assert!(scan_keys.len() >= 2, "{scan_keys:?}");
    assert_close("keys", &info.keyframes_100ns, &scan_keys, 10_000);
    assert!(
        (info.duration_100ns - scan_end).abs() <= ft,
        "duration {} vs scan end {scan_end}",
        info.duration_100ns
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn engine_segment_is_fragmented() {
    let _g = ComGuard::mta();
    let d = dir("fragmented");
    let seg = fixture(&d, "seg.mp4", &spec(90, true));
    for detail in [Detail::Summary, Detail::Keyframes] {
        assert_eq!(read_info_path(&seg, detail), Err(Mp4Error::Fragmented));
    }
    let (end, keys) = scan_keyframes(&seg).unwrap();
    let ft = frame_ticks(30);
    let want: Vec<i64> = (0..3).map(|s| s * 10_000_000).collect();
    assert_close("scan keys", &keys, &want, ft);
    assert!((end - 90 * ft).abs() <= ft, "{end}");
    let _ = std::fs::remove_dir_all(&d);
}
