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

/// The first top-level boxes of `p`.
fn top_boxes(p: &Path) -> Vec<[u8; 4]> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).unwrap();
    let end = f.metadata().unwrap().len();
    let mut out = Vec::new();
    let mut at = 0u64;
    while at + 8 <= end && out.len() < 4 {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(at)).unwrap();
        f.read_exact(&mut h[..8]).unwrap();
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        if size == 1 {
            f.read_exact(&mut h[8..]).unwrap();
            size = u64::from_be_bytes(h[8..].try_into().unwrap());
        }
        out.push(h[4..8].try_into().unwrap());
        if size < 8 {
            break;
        }
        at += size;
    }
    out
}

#[test]
#[ignore = "media"]
fn trim_of_shrunk_keeps_a_marker() {
    use dejavu_core::mp4::{read_marker_path, read_tracks_path};
    use dejavu_core::size_policy::{
        Candidate, Caps, Decision, Skip, SourceCodec, decide, encode_threads,
    };
    use dejavu_win::mf::measure_tone_level_track;
    use dejavu_win::testutil::fixture_track_hz;
    use dejavu_win::transcode::{Control, shrink_encode};

    let _g = ComGuard::mta();
    let d = dir("shrunk");
    let src = d.join("game_2026-11-06_120000.mp4");
    let spec = FixtureSpec {
        width: 1280,
        height: 720,
        frames: 180,
        fps: 30,
        luma: 120,
        fragmented: false,
        audio: true,
    };
    let extras = FixtureExtras {
        gop: Some(30),
        luma_ramp: true,
        audio_tracks: 2,
        ..FixtureExtras::default()
    };
    write_fixture_ex(&src, &spec, &extras).unwrap();
    let shrunk = d.join("game_2026-11-06_120000.shrink.mp4.part.mp4");
    let threads =
        encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32));
    shrink_encode(
        &src,
        &shrunk,
        32,
        threads,
        u64::MAX,
        &Control::default(),
        &mut |_, _| {},
    )
    .unwrap();
    // The shrunk file stands in for the clip it replaced.
    let clip = d.join("shrunk.mp4");
    std::fs::rename(&shrunk, &clip).unwrap();
    let source_marker = read_marker_path(&clip).expect("shrunk clip has a marker");
    let before = std::fs::read(&clip).unwrap();

    let dst = d.join("game_2026-11-06_120000_trim.mp4");
    // As the UI does: the start snaps to the key at or before 1 s.
    let keys = read_info_path(&clip, Detail::Keyframes)
        .unwrap()
        .keyframes_100ns;
    let start = snap_before(&keys, SEC);
    let t = trim(&clip, start, 4 * SEC, &dst).unwrap();
    assert!(
        (t.start_100ns - start).abs() <= SEC / 60,
        "start {} for key {start}",
        t.start_100ns
    );
    assert_eq!(std::fs::read(&clip).unwrap(), before, "the source changed");
    assert!(no_part_files(&d));

    assert_eq!(&top_boxes(&dst)[..2], &[*b"ftyp", *b"moov"]);
    let info = read_info_path(&dst, Detail::Keyframes).unwrap();
    assert_eq!(&info.codec, b"av01");
    let want = (4 * SEC - t.start_100ns) as f64 / SEC as f64;
    let got = info.duration_100ns as f64 / SEC as f64;
    assert!((got - want).abs() < 0.1, "duration {got} s, want {want} s");
    let probe = probe_video(&dst, 10_000).unwrap();
    assert_eq!(probe.frames, info.frames, "decodes end to end");
    assert!(probe.frames >= 89, "{} frames", probe.frames);

    let tracks = read_tracks_path(&dst).unwrap();
    let src_tracks = read_tracks_path(&clip).unwrap();
    let audio: Vec<_> = tracks.iter().filter(|t| &t.handler == b"soun").collect();
    let src_audio: Vec<_> = src_tracks
        .iter()
        .filter(|t| &t.handler == b"soun")
        .collect();
    assert_eq!(audio.len(), 2);
    for (n, (o, s)) in audio.iter().zip(&src_audio).enumerate() {
        assert_eq!(o.name, s.name, "track {n} handler");
        assert_eq!(o.tkhd_flags, s.tkhd_flags, "track {n} flags");
        assert_eq!(o.alternate_group, s.alternate_group, "track {n} group");
        assert_eq!(o.asc, s.asc, "track {n} asc");
    }
    for n in 0..2u32 {
        let own = measure_tone_level_track(&dst, fixture_track_hz(n), n).unwrap();
        let other = measure_tone_level_track(&dst, fixture_track_hz(1 - n), n).unwrap();
        assert!(
            own > 0.05 && own > other * 5.0,
            "track {n}: {own} vs {other}"
        );
    }
    let audio_len = audio_duration_100ns(&dst).unwrap();
    assert!(
        (audio_len - info.duration_100ns).abs() < SEC / 10,
        "audio {audio_len} vs video {}",
        info.duration_100ns
    );

    let marker = read_marker_path(&dst).expect("the trim carries a marker");
    assert!(marker.contains(r#""derived":true"#), "{marker}");
    assert!(marker.contains(&source_marker), "{marker}");
    // With no shrink.json at all, the file alone keeps it from a second generation.
    let c = Candidate {
        file_name: "game_2026-11-06_120000_trim.mp4".into(),
        age_secs: 3600,
        duration_100ns: info.duration_100ns,
        codec: SourceCodec::from_fourcc(info.codec),
        bit_depth: 8,
        fragmented: false,
        marked: !marker.contains(r#""derived":true"#),
        derived: marker.contains(r#""derived":true"#),
        attempts: 0,
        cloud_only: false,
        before_backfill: false,
    };
    let caps = Caps {
        hw_av1_decode: true,
        av1_decode_any: true,
    };
    assert_eq!(decide(&c, &caps), Decision::Skip(Skip::DerivedFromShrunk));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn trim_of_unmarked_is_unchanged() {
    let _g = ComGuard::mta();
    let d = dir("unmarked");
    let src = fixture(&d, "src.mp4");
    assert!(dejavu_core::mp4::read_marker_path(&src).is_none());
    let dst = d.join("out.mp4");
    trim(&src, 3 * SEC, 6 * SEC, &dst).unwrap();
    let info = read_info_path(&dst, Detail::Summary).unwrap();
    assert_eq!(&info.codec, b"avc1", "went through the MF path");
    assert!(dejavu_core::mp4::read_marker_path(&dst).is_none());
    assert_eq!(info.audio_tracks, 1);
    // Apart from the patch that names it, a one-track trim is the stage 2 file.
    assert_eq!(
        dejavu_core::mp4_tracks::read_track_names(&dst).unwrap(),
        [Some("Mix".to_string())]
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// The 10 s fixture with `extras`' audio tracks (each `fixture_track_hz(n)`, the Mix
/// copy repeating track 1's tone), patched with names and flags like a saved clip.
fn tracks_fixture(d: &Path, name: &str, extras: FixtureExtras) -> PathBuf {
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
        ..extras
    };
    write_fixture_ex(&p, &spec, &extras).unwrap();
    p
}

/// Trims `src` from the key at or before 4 s to 7 s into `dst` and checks every audio
/// track: within 50 ms of the video, its first pts within one AAC frame of 0, and
/// holding `tones[k]` louder than any other fixture tone.
fn trim_and_check_tracks(src: &Path, dst: &Path, tones: &[f64]) {
    use dejavu_win::mf::{
        audio_duration_100ns_track, audio_sample_times_track, measure_tone_level_track,
    };
    let keys = read_info_path(src, Detail::Keyframes)
        .unwrap()
        .keyframes_100ns;
    let start = snap_before(&keys, 4 * SEC);
    trim(src, start, 7 * SEC, dst).unwrap();
    let info = read_info_path(dst, Detail::Summary).unwrap();
    assert_eq!(info.audio_tracks as usize, tones.len(), "audio streams");
    let all: Vec<f64> = {
        let mut t = tones.to_vec();
        t.sort_by(f64::total_cmp);
        t.dedup();
        t
    };
    for (k, &hz) in tones.iter().enumerate() {
        let n = k as u32;
        let len = audio_duration_100ns_track(dst, n).unwrap();
        assert!(
            (len - info.duration_100ns).abs() <= 500_000,
            "track {k}: audio {len} vs video {}",
            info.duration_100ns
        );
        let times = audio_sample_times_track(dst, n).unwrap();
        let first = *times.iter().min().unwrap();
        assert!(first.abs() <= 213_334, "track {k}: first audio pts {first}");
        let own = measure_tone_level_track(dst, hz, n).unwrap();
        for &other in all.iter().filter(|o| **o != hz) {
            let level = measure_tone_level_track(dst, other, n).unwrap();
            assert!(
                own > 0.05 && own > level * 5.0,
                "track {k}: {hz} Hz at {own}, {other} Hz at {level}"
            );
        }
    }
}

#[test]
#[ignore = "media"]
fn media_trim_keeps_every_track() {
    use dejavu_core::mp4::read_tracks_path;
    use dejavu_core::mp4_tracks::read_audio_tracks;
    use dejavu_core::tracks::TrackKind;
    use dejavu_win::testutil::fixture_track_hz;

    let _g = ComGuard::mta();
    let d = dir("every-track");

    // Mix 440, Game 660, Microphone 880.
    let titles = ["Mix", "Game", "Microphone"];
    let src = tracks_fixture(
        &d,
        "src3.mp4",
        FixtureExtras {
            track_titles: titles.iter().map(|t| t.to_string()).collect(),
            ..FixtureExtras::default()
        },
    );
    let dst = d.join("out3.mp4");
    trim_and_check_tracks(&src, &dst, &[440.0, 660.0, 880.0]);
    let got: Vec<String> = read_audio_tracks(&dst)
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(got, titles);
    let flags: Vec<u32> = read_tracks_path(&dst)
        .unwrap()
        .iter()
        .filter(|t| &t.handler == b"soun")
        .map(|t| t.tkhd_flags)
        .collect();
    assert_eq!(flags, [3, 2, 2], "track 1 alone is enabled");

    // Mix, two more tracks and a Mix copy last: four named streams, the copy still last
    // with flags 2 and the Mix's tone.
    let src = tracks_fixture(
        &d,
        "src4.mp4",
        FixtureExtras {
            audio_tracks: 3,
            mix_copy_last: true,
            ..FixtureExtras::default()
        },
    );
    let dst = d.join("out4.mp4");
    trim_and_check_tracks(
        &src,
        &dst,
        &[
            fixture_track_hz(0),
            fixture_track_hz(1),
            fixture_track_hz(2),
            fixture_track_hz(0),
        ],
    );
    let tracks = read_audio_tracks(&dst).unwrap();
    let got: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(got, ["Mix", "Track 2", "Track 3", "Mix (copy)"]);
    assert_eq!(tracks[3].kind, TrackKind::MixCopy);
    let flags: Vec<u32> = read_tracks_path(&dst)
        .unwrap()
        .iter()
        .filter(|t| &t.handler == b"soun")
        .map(|t| t.tkhd_flags)
        .collect();
    assert_eq!(flags, [3, 2, 2, 2]);
    assert!(no_part_files(&d));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn media_trim_keeps_the_colour_box() {
    use dejavu_core::mp4::read_tracks_path;
    use dejavu_core::mp4_tracks::{HDR10, TrackPatch, patch_file};

    let _g = ComGuard::mta();
    let d = dir("colour");
    let colour = |p: &Path| {
        read_tracks_path(p)
            .unwrap()
            .iter()
            .find(|t| &t.handler == b"vide")
            .unwrap()
            .colour
    };
    let plain = fixture(&d, "sdr.mp4");
    let src_colour = colour(&plain);
    let dst = d.join("sdr_trim.mp4");
    trim(&plain, 3 * SEC, 6 * SEC, &dst).unwrap();
    assert_eq!(colour(&dst), src_colour, "an SDR source keeps what it had");

    let tagged = fixture(&d, "hdr.mp4");
    patch_file(
        &tagged,
        &TrackPatch {
            colr: Some(HDR10),
            ..TrackPatch::default()
        },
    )
    .unwrap();
    let dst = d.join("hdr_trim.mp4");
    trim(&tagged, 3 * SEC, 6 * SEC, &dst).unwrap();
    assert_eq!(colour(&dst), Some(HDR10));
    assert!(no_part_files(&d));
    let _ = std::fs::remove_dir_all(&d);
}
