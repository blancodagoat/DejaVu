//! The Discord export. CPU and GPU heavy: take the GPU lock and run with
//! `cargo test -p dejavu-win --test export --release --locked -- --ignored --test-threads=1`.
//! Fixtures carry quiet tones that are only written and read, never played.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dejavu_core::mp4::{self, Detail, TrackTable};
use dejavu_core::size_policy::{EXPORT_TARGET_BYTES, encode_threads};
use dejavu_win::com::ComGuard;
use dejavu_win::export::{self, ExportRefusal, ExportResult};
use dejavu_win::mf::{measure_tone_level_track, probe_video};
use dejavu_win::testutil::{
    FixtureExtras, FixtureSpec, fixture_track_hz, write_detail_fixture, write_fixture_ex,
};
use dejavu_win::transcode::Control;

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-export-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn threads() -> u32 {
    encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32))
}

/// A save-named clip in `d`.
fn clip(d: &Path) -> PathBuf {
    d.join("game_2026-11-06_110000.mp4")
}

/// `plan`, `run` into the parent's part file, then `place`, as the app does.
fn export_and_place(src: &Path) -> (ExportResult, PathBuf) {
    let (_out, part) = export::paths_for(src);
    let r = export::run(src, &part, threads(), &Control::default(), &mut |_, _| {}).unwrap();
    assert_eq!(r.out, part);
    let placed = export::place(src, &part).unwrap();
    assert!(!part.exists());
    (r, placed)
}

fn audio_of(t: &[TrackTable]) -> Vec<&TrackTable> {
    t.iter().filter(|t| &t.handler == b"soun").collect()
}

/// The top-level box kinds in order.
fn top_boxes(p: &Path) -> Vec<String> {
    let mut b = Vec::new();
    File::open(p).unwrap().read_to_end(&mut b).unwrap();
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 8 <= b.len() {
        let size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as u64;
        out.push(String::from_utf8_lossy(&b[at + 4..at + 8]).into_owned());
        let size = if size == 1 {
            u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap())
        } else {
            size
        };
        if size < 8 {
            break;
        }
        at += size as usize;
    }
    out
}

fn kbps_of(t: &TrackTable) -> f64 {
    let bytes: u64 = t.samples.iter().map(|s| s.size as u64).sum();
    let ticks: u64 = t.samples.iter().map(|s| s.duration as u64).sum();
    bytes as f64 * 8.0 * t.timescale as f64 / ticks.max(1) as f64 / 1000.0
}

fn check_fits(src: &Path, out: &Path, r: &ExportResult) {
    let len = std::fs::metadata(out).unwrap().len();
    assert!(len <= EXPORT_TARGET_BYTES, "{len} bytes");
    assert_eq!(len, r.bytes);
    let boxes = top_boxes(out);
    let moov = boxes.iter().position(|b| b == "moov").expect("moov");
    let mdat = boxes.iter().position(|b| b == "mdat").expect("mdat");
    assert!(moov < mdat, "{boxes:?}");
    let info = mp4::read_info_path(out, Detail::Summary).unwrap();
    let src_info = mp4::read_info_path(src, Detail::Summary).unwrap();
    assert_eq!(info.audio_tracks, src_info.audio_tracks);
    assert_eq!(&info.codec, b"av01");
    let probe = probe_video(out, u32::MAX).unwrap();
    assert_eq!(probe.frames, info.frames, "MF decodes every frame");
    assert!(
        (probe.duration_100ns - src_info.duration_100ns).abs() < 10_000_000,
        "decoded to {} of {}",
        probe.duration_100ns,
        src_info.duration_100ns
    );
}

#[test]
#[ignore = "media"]
fn fits_30s_60s_120s() {
    let _com = ComGuard::mta();
    for secs in [30u32, 60, 120] {
        let d = dir(&format!("fits{secs}"));
        let src = clip(&d);
        write_detail_fixture(&src, 1920, 1080, 60, secs, 1).unwrap();
        let before = std::fs::read(&src).unwrap();
        let (r, out) = export_and_place(&src);
        assert_eq!(out, d.join("game_2026-11-06_110000_discord.mp4"));
        check_fits(&src, &out, &r);
        let tone = measure_tone_level_track(&out, 440.0, 0).unwrap();
        assert!(tone > 0.002, "tone level {tone}");
        println!(
            "{secs} s: {} bytes, {}x{}@{} preset {}, {} attempt(s), VMAF {:?}",
            r.bytes, r.rung.width, r.rung.height, r.rung.fps, r.rung.preset, r.attempts, r.vmaf_mean
        );
        assert_eq!(std::fs::read(&src).unwrap(), before, "source untouched");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
#[ignore = "media"]
fn two_tracks_kept() {
    let _com = ComGuard::mta();
    let d = dir("two");
    let src = clip(&d);
    write_detail_fixture(&src, 1280, 720, 60, 10, 2).unwrap();
    let (r, out) = export_and_place(&src);
    check_fits(&src, &out, &r);
    let st = mp4::read_tracks_path(&src).unwrap();
    let ot = mp4::read_tracks_path(&out).unwrap();
    let (sa, oa) = (audio_of(&st), audio_of(&ot));
    assert_eq!(oa.len(), 2);
    for (want, t) in [128.0, 96.0].iter().zip(&oa) {
        let k = kbps_of(t);
        assert!((k - want).abs() <= want * 0.1, "{k} kbps, want {want}");
    }
    for (s, o) in sa.iter().zip(&oa) {
        assert_eq!(o.name, s.name, "handler name");
        assert_eq!(
            (o.tkhd_flags, o.alternate_group),
            (s.tkhd_flags, s.alternate_group)
        );
    }
    for track in 0..2 {
        let hz = fixture_track_hz(track);
        let other = fixture_track_hz(1 - track);
        let on = measure_tone_level_track(&out, hz, track).unwrap();
        let off = measure_tone_level_track(&out, other, track).unwrap();
        println!("track {track}: {hz} Hz at {on}, {other} Hz at {off}");
        assert!(on > 0.002 && on > off * 4.0, "track {track} order");
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn too_long_is_refused() {
    let _com = ComGuard::mta();
    let d = dir("long");
    let src = clip(&d);
    let spec = FixtureSpec {
        width: 320,
        height: 240,
        frames: 300 * 30,
        fps: 30,
        luma: 100,
        fragmented: false,
        audio: true,
    };
    write_fixture_ex(&src, &spec, &FixtureExtras::default()).unwrap();
    match export::plan(&src) {
        Err(ExportRefusal::TooLong { max_secs }) => {
            println!("max {max_secs} s");
            assert!((220..=250).contains(&max_secs), "{max_secs}");
        }
        other => panic!("{other:?}"),
    }
    let (_out, part) = export::paths_for(&src);
    let e = export::run(&src, &part, 1, &Control::default(), &mut |_, _| {}).unwrap_err();
    assert!(e.contains("too long"), "{e}");
    assert!(!part.exists());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn never_overwrites() {
    let _com = ComGuard::mta();
    let d = dir("names");
    let src = clip(&d);
    write_detail_fixture(&src, 1280, 720, 30, 4, 1).unwrap();
    let first = d.join("game_2026-11-06_110000_discord.mp4");
    std::fs::write(&first, b"an earlier export").unwrap();
    let (_, out) = export_and_place(&src);
    assert_eq!(out, d.join("game_2026-11-06_110000_discord_2.mp4"));
    assert_eq!(std::fs::read(&first).unwrap(), b"an earlier export");
    let _ = std::fs::remove_dir_all(&d);
}

static ATTEMPTS: Mutex<Vec<(u32, u32, u64)>> = Mutex::new(Vec::new());

fn overshoot_first(attempt: u32, kbps: u32, bytes: u64) -> u64 {
    ATTEMPTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((attempt, kbps, bytes));
    if attempt == 1 { 11_300_000 } else { bytes }
}

#[test]
#[ignore = "media"]
fn overshoot_retries() {
    let _com = ComGuard::mta();
    let d = dir("retry");
    let src = clip(&d);
    write_detail_fixture(&src, 1280, 720, 60, 6, 1).unwrap();
    export::set_size_hook(Some(overshoot_first));
    let (_out, part) = export::paths_for(&src);
    let r = export::run(&src, &part, threads(), &Control::default(), &mut |_, _| {});
    export::set_size_hook(None);
    let r = r.unwrap();
    let seen = ATTEMPTS.lock().unwrap().clone();
    println!("{seen:?}");
    assert_eq!(r.attempts, 2);
    assert_eq!(seen.len(), 2);
    assert!(seen[1].1 < seen[0].1, "the second attempt is not lower: {seen:?}");
    assert!(r.bytes <= EXPORT_TARGET_BYTES);
    let _ = std::fs::remove_dir_all(&d);
}
