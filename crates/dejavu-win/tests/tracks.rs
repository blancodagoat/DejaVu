//! Stage 4 tracks suite. Gated tests run with
//! `cargo test -p dejavu-win --test tracks --locked -- --ignored --test-threads=1`.
//!
//! The `media_` tests keep spike A's answers (docs/superpowers/specs/
//! 2026-11-06-dejavu-2-stage4-spikes.md, section A) as regression tests. Every tone is
//! written to a file, never played.

use std::path::{Path, PathBuf};
use std::process::Command;

use dejavu_core::mp4;
use dejavu_core::mp4_tracks::{self, TrackPatch};
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{self, measure_audio_level, measure_tone_level_track, probe_video};
use dejavu_win::remux::concat;
use dejavu_win::testutil::{
    FixtureCodec, FixtureExtras, FixtureSpec, fixture_track_hz, write_fixture_ex,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::HSTRING;

#[test]
fn smoke_suite_links() {
    let _ = dejavu_win::paths::data_dir;
}

#[test]
#[ignore = "gated: listed so the suite has a nextest entry"]
fn smoke_gated_suite_links() {
    let _ = dejavu_win::paths::data_dir;
}

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-tracks-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn spec(frames: u32, fps: u32, w: u32, h: u32, fragmented: bool) -> FixtureSpec {
    FixtureSpec {
        width: w,
        height: h,
        frames,
        fps,
        luma: 100,
        fragmented,
        audio: true,
    }
}

/// A 2 s 320x240 H.264 fixture with `tracks` AAC tracks, track `n` at
/// `fixture_track_hz(n)`.
fn tracks_fixture(path: &Path, tracks: u32, fragmented: bool) {
    let extras = FixtureExtras {
        audio_tracks: tracks,
        ..Default::default()
    };
    write_fixture_ex(path, &spec(60, 30, 320, 240, fragmented), &extras).unwrap();
}

/// The MF source reader's audio stream count.
fn reader_audio_streams(path: &Path) -> usize {
    mf::ensure_started().unwrap();
    let r = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }.unwrap();
    (0u32..)
        .map_while(|i| unsafe { r.GetNativeMediaType(i, 0) }.ok())
        .filter(|t| unsafe { t.GetMajorType() }.ok() == Some(MFMediaType_Audio))
        .count()
}

/// True when the `track`-th audio track (in `trak` order, as `measure_tone_level_track`
/// maps it) carries its own tone and none of the others'.
fn holds_own_tone(path: &Path, track: u32, tracks: u32) -> bool {
    let own = measure_tone_level_track(path, fixture_track_hz(track), track).unwrap();
    let others = (0..tracks)
        .filter(|&t| t != track)
        .map(|t| measure_tone_level_track(path, fixture_track_hz(t), track).unwrap())
        .fold(0.0f64, f64::max);
    println!("track {track}: own tone {own:.4}, loudest other {others:.4}");
    own > 0.1 && others < 0.02
}

#[test]
#[ignore = "media"]
fn media_writer_accepts_six_audio_streams() {
    let _com = ComGuard::mta();
    let d = dir("six");
    for fragmented in [false, true] {
        let p = d.join(format!("six_{fragmented}.mp4"));
        tracks_fixture(&p, 6, fragmented);
        assert_eq!(reader_audio_streams(&p), 6, "fragmented {fragmented}");
        for t in 0..6 {
            assert!(
                holds_own_tone(&p, t, 6),
                "fragmented {fragmented}, track {t}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// The MF source reader lists audio streams in reverse `trak` order (spike A, Q2), and
/// `measure_tone_level_track` maps `trak` order onto it; named and grouped by the
/// Task 7 patch (flags 3, then 2: not enabled), every track is still listed and maps
/// to the `trak` of the same name. ffmpeg then checks the `trak` order on its own.
#[test]
#[ignore = "media"]
fn media_reader_order_matches_trak_order() {
    let _com = ComGuard::mta();
    let d = dir("order");
    let p = d.join("named.mp4");
    tracks_fixture(&p, 6, false);
    let names = ["Mix", "Game", "Microphone", "Discord", "Chat", "Wave"];
    mp4_tracks::patch_file(
        &p,
        &TrackPatch {
            names: names.iter().map(|n| Some(n.to_string())).collect(),
            group_audio: true,
            colr: None,
        },
    )
    .unwrap();
    let read = mp4_tracks::read_track_names(&p).unwrap();
    assert_eq!(
        read,
        names
            .iter()
            .map(|n| Some(n.to_string()))
            .collect::<Vec<_>>()
    );
    let flags: Vec<_> = mp4::read_tracks_path(&p)
        .unwrap()
        .into_iter()
        .filter(|t| &t.handler == b"soun")
        .map(|t| (t.tkhd_flags, t.alternate_group))
        .collect();
    assert_eq!(flags, [(3, 1), (2, 1), (2, 1), (2, 1), (2, 1), (2, 1)]);
    assert_eq!(reader_audio_streams(&p), 6);
    for t in 0..6 {
        assert!(holds_own_tone(&p, t, 6), "{}", names[t as usize]);
    }
    ffmpeg_trak_order(&p, &names);
    let _ = std::fs::remove_dir_all(&d);
}

/// The MF checks above cannot tell "the writer keeps `AddStream` order and the reader
/// reverses it" from "the writer reverses and the reader keeps `trak` order". ffmpeg
/// numbers audio streams in `trak` order on its own, so `0:a:k` must hold
/// `fixture_track_hz(k)` and carry `names[k]`: the stream written k-th sits in the k-th
/// `trak`, under the name patched onto it. `SKIP` without ffmpeg and ffprobe.
fn ffmpeg_trak_order(path: &Path, names: &[&str]) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream_tags=handler_name",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output();
    let Ok(probe) = probe else {
        println!("SKIP: ffprobe not on PATH (trak order checked by MF only)");
        return;
    };
    assert!(probe.status.success(), "ffprobe failed");
    let handlers: Vec<String> = String::from_utf8_lossy(&probe.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(handlers, names, "ffprobe handler_name in trak order");
    let tracks = names.len() as u32;
    for k in 0..tracks {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", &format!("0:a:{k}"), "-f", "s16le", "-ac", "1"])
            .args(["-ar", "48000", "-"])
            .output();
        let Ok(out) = out else {
            println!("SKIP: ffmpeg not on PATH (trak order checked by MF only)");
            return;
        };
        assert!(out.status.success(), "ffmpeg 0:a:{k}");
        let pcm: Vec<i16> = out
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        let level = |t: u32| mf::tone_amplitude(&pcm, 1, 48_000, fixture_track_hz(t));
        let own = level(k);
        let others = (0..tracks)
            .filter(|&t| t != k)
            .map(level)
            .fold(0.0f64, f64::max);
        println!("ffmpeg 0:a:{k}: own tone {own:.4}, loudest other {others:.4}");
        assert!(
            own > 0.1 && others < 0.02,
            "ffmpeg 0:a:{k} ({}) holds tone {} Hz",
            names[k as usize],
            fixture_track_hz(k)
        );
    }
}

/// Writes `n` copies of `payload` as an audio-only MP4 declared with `reference`'s
/// native AAC type, at `k x 1024 x 10^7 / 48000`.
fn write_filler(reference: &Path, out: &Path, payload: &[u8], n: i64) {
    unsafe {
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(reference), None).unwrap();
        let t = (0u32..)
            .map_while(|i| r.GetNativeMediaType(i, 0).ok())
            .find(|t| t.GetMajorType().ok() == Some(MFMediaType_Audio))
            .unwrap();
        let attrs = mf::sink_writer_attrs(false, None, false);
        let w = MFCreateSinkWriterFromURL(&HSTRING::from(out), None, &attrs).unwrap();
        let s = w.AddStream(&t).unwrap();
        w.SetInputMediaType(s, &t, None).unwrap();
        w.BeginWriting().unwrap();
        let at = |k: i64| k * 1024 * 10_000_000 / 48_000;
        for k in 0..n {
            let buffer = MFCreateMemoryBuffer(payload.len() as u32).unwrap();
            let mut dest = std::ptr::null_mut();
            buffer.Lock(&mut dest, None, None).unwrap();
            std::ptr::copy_nonoverlapping(payload.as_ptr(), dest, payload.len());
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(payload.len() as u32).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buffer).unwrap();
            sample.SetSampleTime(at(k)).unwrap();
            sample.SetSampleDuration(at(k + 1) - at(k)).unwrap();
            w.WriteSample(s, &sample).unwrap();
        }
        w.Finalize().unwrap();
    }
}

#[test]
#[ignore = "media"]
fn media_silent_payload_decodes_as_silence() {
    let _com = ComGuard::mta();
    let d = dir("silent");
    let payload = mf::silent_aac_payload().unwrap();
    assert!(!payload.is_empty());
    assert_eq!(mf::silent_aac_payload().unwrap(), payload, "deterministic");
    let reference = d.join("ref.mp4");
    tracks_fixture(&reference, 1, false);
    // The filler is declared with a recorded-format track's type: its ASC must be the
    // one the encoder gives that format.
    let asc = mp4::read_tracks_path(&reference)
        .unwrap()
        .into_iter()
        .find(|t| &t.handler == b"soun")
        .and_then(|t| t.asc);
    assert_eq!(asc.as_deref(), Some(&[0x11, 0x90][..]));
    let out = d.join("silent.mp4");
    write_filler(&reference, &out, &payload, 50);
    assert_eq!(measure_audio_level(&out).unwrap(), 0.0);
    let end = mf::audio_duration_100ns(&out).unwrap();
    assert!(
        (end - 50 * 1024 * 10_000_000 / 48_000).abs() < 1000,
        "end {end}"
    );
    match Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&out)
        .args(["-f", "s16le", "-ac", "1", "-"])
        .output()
    {
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(o.status.success() && err.trim().is_empty(), "ffmpeg: {err}");
            let peak = o
                .stdout
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c).unsigned_abs())
                .max();
            assert_eq!(peak, Some(0), "ffmpeg decodes digital silence");
        }
        Err(_) => println!("SKIP: ffmpeg not on PATH (the MF decode was checked)"),
    }
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn media_mixed_fps_concat_decodes() {
    let _com = ComGuard::mta();
    let d = dir("fps");
    for codec in [FixtureCodec::H264, FixtureCodec::Av1] {
        let make = |name: &str, fps: u32| {
            let p = d.join(format!("{name}_{codec:?}.mp4"));
            let extras = FixtureExtras {
                gop: Some(fps),
                codec,
                ..Default::default()
            };
            write_fixture_ex(&p, &spec(fps, fps, 640, 360, true), &extras).map(|()| p)
        };
        let (f60, f120) = match (make("f60", 60), make("f120", 120)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) if e == "no AV1 encoder" => {
                println!("SKIP: {codec:?}: no AV1 encoder on this PC");
                continue;
            }
            (Err(e), _) | (_, Err(e)) => panic!("{codec:?} fixture: {e}"),
        };
        let out = d.join(format!("mixed_{codec:?}.mp4"));
        concat(&[f60, f120], &out).unwrap();
        let times = mp4::read_frame_times_path(&out).unwrap();
        assert_eq!(times.len(), 180, "{codec:?}");
        assert!(
            times.windows(2).all(|w| w[1] > w[0]),
            "{codec:?} times increase"
        );
        // Each part keeps its own frame interval: 1/60 s, then 1/120 s.
        let near = |a: i64, b: i64| (a - b).abs() <= 1000;
        assert!(
            times[..60].windows(2).all(|w| near(w[1] - w[0], 166_667)),
            "{codec:?} 60 fps part"
        );
        assert!(
            times[60..].windows(2).all(|w| near(w[1] - w[0], 83_333)),
            "{codec:?} 120 fps part"
        );
        assert_eq!(probe_video(&out, 100_000).unwrap().frames, 180, "{codec:?}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

// ---------------------------------------------------------------- Task 10 helpers

#[test]
#[ignore = "media"]
fn media_fixture_has_named_tracks() {
    let _com = ComGuard::mta();
    let d = dir("named");
    let p = d.join("named.mp4");
    let titles = ["Mix", "Game", "Microphone"];
    let extras = FixtureExtras {
        track_titles: titles.iter().map(|t| t.to_string()).collect(),
        track_silent: vec![false, false, true],
        ..Default::default()
    };
    write_fixture_ex(&p, &spec(60, 30, 320, 240, false), &extras).unwrap();
    assert_eq!(mf::audio_stream_count(&p).unwrap(), 3);
    let read = mp4_tracks::read_track_names(&p).unwrap();
    assert_eq!(
        read,
        titles
            .iter()
            .map(|t| Some(t.to_string()))
            .collect::<Vec<_>>()
    );
    assert!(mf::measure_tone_level_stream(&p, 1, fixture_track_hz(1)).unwrap() > 0.1);
    assert!(mf::measure_tone_level_stream(&p, 1, fixture_track_hz(0)).unwrap() < 0.02);
    assert!(mf::measure_tone_level_stream(&p, 2, fixture_track_hz(2)).unwrap() < 0.005);
    // An unmarked tone is on from the first sample: the onset sits in the first windows.
    let onset = mf::tone_onset_100ns(&p, 1, fixture_track_hz(1))
        .unwrap()
        .expect("tone present");
    assert!(onset.abs() < 500_000, "onset {onset} (100 ns)");
    assert_eq!(
        mf::tone_onset_100ns(&p, 2, fixture_track_hz(2)).unwrap(),
        None
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn media_silent_payload_is_cached_and_silent() {
    let _com = ComGuard::mta();
    let a = mf::silent_aac_payload().unwrap();
    let b = mf::silent_aac_payload().unwrap();
    assert_eq!(a, b);
    assert!(!a.is_empty());
    // 50 filler frames through the writer, measured by the decoder.
    let d = dir("silent_cached");
    let p = d.join("silent.mp4");
    let extras = FixtureExtras {
        track_titles: vec!["Mix".into()],
        track_silent: vec![true],
        ..Default::default()
    };
    write_fixture_ex(&p, &spec(60, 30, 320, 240, false), &extras).unwrap();
    let level = measure_audio_level(&p).unwrap();
    assert!(level < 10f64.powf(-90.0 / 20.0), "level {level}");
    // The cached payload itself: 50 copies through the writer, decoded.
    let reference = d.join("ref.mp4");
    tracks_fixture(&reference, 1, false);
    let filler = d.join("filler.mp4");
    write_filler(&reference, &filler, &a, 50);
    let level = measure_audio_level(&filler).unwrap();
    assert!(level < 10f64.powf(-90.0 / 20.0), "filler level {level}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn audio_child_tone_is_its_own_process() {
    let start = std::time::Instant::now();
    let mut child = dejavu_win::testutil::child_tone(440.0, 800, false).unwrap();
    assert_ne!(child.pid, std::process::id());
    assert_eq!(
        dejavu_win::native::process_name(child.pid).as_deref(),
        Some("dejavu-probe")
    );
    assert!(child.wait_exit(std::time::Duration::from_millis(3500)));
    assert!(start.elapsed() < std::time::Duration::from_millis(3500));
}

#[test]
#[ignore = "desktop"]
fn audio_child_idle_lives_and_dies() {
    let mut child = dejavu_win::testutil::child_idle(60_000).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(10));
    assert!(child.alive());
    let pid = child.pid;
    let t = std::time::Instant::now();
    drop(child);
    while dejavu_win::native::process_name(pid).is_some() {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "child lingers"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
