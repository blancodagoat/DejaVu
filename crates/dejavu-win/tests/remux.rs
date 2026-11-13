//! Pass-through concat and parallel mux. Run with
//! `cargo test -p dejavu-win --test remux -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::frame_ticks;
use dejavu_core::mp4_tracks::read_track_names;
use dejavu_core::naming::tracks_sidecar;
use dejavu_core::remux_plan::RunSplit;
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{
    audio_stream_count, measure_audio_level, measure_tone_level_stream, probe_video, stream_peaks,
    tone_onset_100ns,
};
use dejavu_win::remux::{CopyHook, concat, concat_runs, mux_parallel, set_copy_hook};
use dejavu_win::testutil::{
    FixtureCodec, FixtureExtras, FixtureSpec, check_save_frames, fixture_track_hz,
    reader_time_error, write_fixture, write_fixture_ex,
};

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-remux", test)
}

fn spec(width: u32, height: u32, audio: bool) -> FixtureSpec {
    FixtureSpec {
        width,
        height,
        frames: 30,
        fps: 30,
        luma: 200,
        fragmented: true,
        audio,
    }
}

fn fixture(d: &Path, name: &str, s: &FixtureSpec) -> PathBuf {
    let p = d.join(name);
    write_fixture(&p, s).unwrap();
    p
}

fn garbage(d: &Path) -> PathBuf {
    let p = d.join("garbage.mp4");
    std::fs::write(&p, b"this is not an mp4 file at all, just bytes".repeat(20)).unwrap();
    p
}

/// Top-level MP4 box types, in file order.
fn top_boxes(p: &Path) -> Vec<String> {
    let b = std::fs::read(p).unwrap();
    let (mut at, mut out) = (0usize, Vec::new());
    while at + 8 <= b.len() {
        let mut size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as u64;
        out.push(String::from_utf8_lossy(&b[at + 4..at + 8]).into_owned());
        if size == 1 {
            size = u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap());
        } else if size == 0 {
            size = (b.len() - at) as u64;
        }
        at += size.max(8) as usize;
    }
    out
}

fn frames(p: &Path) -> u32 {
    probe_video(p, 1000).unwrap().frames
}

#[test]
#[ignore = "media"]
fn concat_two_segments() {
    let _g = ComGuard::mta();
    let d = dir("two");
    let a = fixture(&d, "a.mp4", &spec(320, 240, false));
    let b = fixture(&d, "b.mp4", &spec(320, 240, false));
    let out = d.join("clip.mp4");
    concat(&[a, b], &out).unwrap();
    let p = probe_video(&out, 1000).unwrap();
    assert_eq!(p.frames, 60);
    let want = 59 * frame_ticks(30);
    assert!(
        (p.duration_100ns - want).abs() <= frame_ticks(30),
        "duration {}",
        p.duration_100ns
    );
    let parts = std::fs::read_dir(&d)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".part.mp4")
        })
        .count();
    assert_eq!(parts, 0);
    let boxes = top_boxes(&out);
    assert_eq!(
        boxes.iter().filter(|t| *t == "moov").count(),
        1,
        "{boxes:?}"
    );
    assert!(!boxes.iter().any(|t| t == "moof"), "{boxes:?}");
}

#[test]
#[ignore = "media"]
fn concat_drops_older_mismatch() {
    let _g = ComGuard::mta();
    let d = dir("mismatch");
    let log = d.join("log.txt");
    dejavu_core::log::init(log.clone());
    let a = fixture(&d, "a.mp4", &spec(320, 240, false));
    let b = fixture(&d, "b.mp4", &spec(640, 480, false));
    let out = d.join("clip.mp4");
    concat(&[a, b.clone()], &out).unwrap();
    assert_eq!(frames(&out), frames(&b));
    let tail = dejavu_core::log::tail_of(&log, 10_000);
    assert!(tail.contains("dropped 1 older segment(s)"), "{tail}");
}

/// Length as a player shows it: the last frame's time plus one frame.
fn length(p: &Path) -> i64 {
    probe_video(p, 1000).unwrap().duration_100ns + frame_ticks(30)
}

#[test]
#[ignore = "media"]
fn concat_runs_keeps_every_format() {
    // A-B-A: a fallback to another display and back. Every run is its own clip, oldest
    // first, and none of the footage is dropped.
    let _g = ComGuard::mta();
    let d = dir("runs");
    let a1 = fixture(&d, "a1.mp4", &spec(320, 240, true));
    let b = fixture(&d, "b.mp4", &spec(640, 480, false));
    let a2 = fixture(&d, "a2.mp4", &spec(320, 240, true));
    let a3 = fixture(&d, "a3.mp4", &spec(320, 240, false));
    let g = garbage(&d);
    let inputs = [a1.clone(), b.clone(), g, a2.clone(), a3.clone()];
    let saved = concat_runs(&inputs, &|n| {
        (1..=n).map(|i| d.join(format!("clip_{i}.mp4"))).collect()
    })
    .unwrap();
    assert_eq!(saved.split, Some(RunSplit::Size));
    let paths: Vec<_> = saved.runs.iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths,
        vec![
            d.join("clip_1.mp4"),
            d.join("clip_2.mp4"),
            d.join("clip_3.mp4")
        ]
    );
    let segments: Vec<_> = saved.runs.iter().map(|r| r.segments.clone()).collect();
    assert_eq!(segments, vec![vec![a1], vec![b], vec![a2, a3]]);
    assert!(saved.runs.iter().all(|r| r.error.is_none()), "{saved:?}");
    assert_eq!(saved.newest(), Some(d.join("clip_3.mp4").as_path()));
    assert_eq!(
        saved
            .runs
            .iter()
            .map(|r| frames(&r.path))
            .collect::<Vec<_>>(),
        vec![30, 30, 60]
    );
    let level = measure_audio_level(&saved.runs[0].path).unwrap();
    assert!(level > 0.005, "the first run keeps its audio: {level}");
    assert!(
        std::fs::read_dir(&d).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".part.mp4")),
        "no part file left"
    );
}

#[test]
#[ignore = "media"]
fn concat_runs_reports_a_failed_run_and_writes_the_rest() {
    let _g = ComGuard::mta();
    let d = dir("runs-fail");
    let a = fixture(&d, "a.mp4", &spec(320, 240, false));
    let b = fixture(&d, "b.mp4", &spec(640, 480, false));
    // The first run's clip cannot be created: its folder does not exist.
    let saved = concat_runs(&[a, b], &|n| {
        assert_eq!(n, 2);
        vec![d.join("missing").join("clip_1.mp4"), d.join("clip_2.mp4")]
    })
    .unwrap();
    assert!(saved.runs[0].error.is_some(), "{saved:?}");
    assert!(saved.runs[1].error.is_none(), "{saved:?}");
    assert_eq!(frames(&d.join("clip_2.mp4")), 30);
    assert_eq!(saved.clips(), vec![d.join("clip_2.mp4").as_path()]);
}

#[test]
#[ignore = "media"]
fn concat_runs_of_one_format_is_one_clip() {
    let _g = ComGuard::mta();
    let d = dir("runs-one");
    let a = fixture(&d, "a.mp4", &spec(320, 240, false));
    let b = fixture(&d, "b.mp4", &spec(320, 240, false));
    let saved = concat_runs(&[a.clone(), b.clone()], &|n| {
        assert_eq!(n, 1);
        vec![d.join("clip.mp4")]
    })
    .unwrap();
    assert_eq!(saved.split, None);
    assert_eq!(saved.runs.len(), 1);
    assert_eq!(saved.runs[0].segments, vec![a.clone(), b.clone()]);
    let (got, want) = (length(&d.join("clip.mp4")), length(&a) + length(&b));
    assert!(
        (got - want).abs() <= frame_ticks(30),
        "one clip holds both: {got} vs {want}"
    );
    assert_eq!(
        concat_runs(&[d.join("nope.mp4")], &|_| unreachable!()),
        Err("None of the buffered segments are readable.".to_string())
    );
}

#[test]
#[ignore = "media"]
fn concat_audio_appears_later() {
    let _g = ComGuard::mta();
    let d = dir("later");
    let a = fixture(&d, "a.mp4", &spec(320, 240, false));
    let b = fixture(&d, "b.mp4", &spec(320, 240, true));
    let out = d.join("clip.mp4");
    concat(&[a, b], &out).unwrap();
    let level = measure_audio_level(&out).unwrap();
    assert!(level > 0.005, "level {level}");
}

#[test]
#[ignore = "media"]
fn concat_skips_unreadable() {
    let _g = ComGuard::mta();
    let d = dir("skip");
    let g = garbage(&d);
    let b = fixture(&d, "b.mp4", &spec(320, 240, false));
    let out = d.join("clip.mp4");
    concat(&[g, b.clone()], &out).unwrap();
    assert_eq!(frames(&out), frames(&b));
}

#[test]
#[ignore = "media"]
fn concat_none_readable() {
    let _g = ComGuard::mta();
    let d = dir("none");
    let g = garbage(&d);
    let out = d.join("clip.mp4");
    assert_eq!(
        concat(&[g], &out),
        Err("None of the buffered segments are readable.".to_string())
    );
}

#[test]
#[ignore = "media"]
fn concat_nonascii_path() {
    let _g = ComGuard::mta();
    let d = dir("nonascii");
    let a = fixture(&d, "a.mp4", &spec(320, 240, false));
    let root = d.join("Vidéos Ω");
    std::fs::create_dir_all(&root).unwrap();
    let out = root.join("José clip.mp4");
    concat(&[a], &out).unwrap();
    assert_eq!(frames(&out), 30);
}

#[test]
#[ignore = "media"]
fn mux_parallel_joins() {
    let _g = ComGuard::mta();
    let d = dir("mux");
    let v = fixture(&d, "v.mp4", &spec(320, 240, false));
    let a = fixture(&d, "a.mp4", &spec(320, 240, true));
    let out = d.join("clip.mp4");
    mux_parallel(&v, &a, &out).unwrap();
    assert!(frames(&out) > 0);
    let level = measure_audio_level(&out).unwrap();
    assert!(level > 0.005, "level {level}");
}

#[test]
#[ignore = "media"]
fn mux_parallel_missing_audio() {
    let _g = ComGuard::mta();
    let d = dir("mux-missing");
    let v = fixture(&d, "v.mp4", &spec(320, 240, false));
    let out = d.join("clip.mp4");
    assert!(mux_parallel(&v, &v, &out).is_err());
}

#[test]
#[ignore = "media"]
fn hdr_change_splits_runs() {
    if !dejavu_win::engine::av1_available() {
        eprintln!(
            "SKIP hdr_change_splits_runs: no AV1 encoder, the av1C patch path was not exercised"
        );
        return;
    }
    let _g = ComGuard::mta();
    let d = dir("hdr");
    let extras = FixtureExtras {
        codec: FixtureCodec::Av1,
        ..Default::default()
    };
    let a = d.join("a.mp4");
    let b = d.join("b.mp4");
    write_fixture_ex(&a, &spec(320, 240, false), &extras).unwrap();
    write_fixture_ex(&b, &spec(320, 240, false), &extras).unwrap();
    // A synthetic 10-bit flag: av1C byte 2 holds high_bitdepth (0x40).
    let mut bytes = std::fs::read(&b).unwrap();
    let at = bytes
        .windows(4)
        .position(|w| w == b"av1C")
        .expect("av1C box");
    bytes[at + 4 + 2] |= 0x40;
    std::fs::write(&b, bytes).unwrap();
    let saved = concat_runs(&[a.clone(), b.clone()], &|n| {
        (1..=n).map(|i| d.join(format!("clip_{i}.mp4"))).collect()
    })
    .unwrap();
    assert_eq!(saved.runs.len(), 2);
    assert_eq!(saved.split, Some(RunSplit::Hdr));
}

// ---- Stage 4: several audio tracks (Task 11). Fixture track `n` carries
// `fixture_track_hz(n)`; streams are read in `trak` order.

/// A 2 s 320x240 segment with one AAC track per title, named like them (moov-first, so
/// the patch can name it, as a joined `seg_` is). No titles: video only.
fn named_segment(d: &Path, name: &str, titles: &[&str]) -> PathBuf {
    let p = d.join(name);
    let mut s = spec(320, 240, !titles.is_empty());
    s.frames = 60;
    s.fragmented = false;
    let extras = FixtureExtras {
        track_titles: titles.iter().map(|t| t.to_string()).collect(),
        ..Default::default()
    };
    write_fixture_ex(&p, &s, &extras).unwrap();
    p
}

fn audio_names(p: &Path) -> Vec<String> {
    read_track_names(p)
        .unwrap()
        .into_iter()
        .map(|n| n.unwrap_or_default())
        .collect()
}

/// 10 ms peak windows of audio stream `k` (`trak` order).
fn peaks(p: &Path, k: usize) -> Vec<f64> {
    stream_peaks(p, k, 100_000).unwrap()
}

/// Peak of `w` over `[from, to)` seconds.
fn peak_in(w: &[f64], from: f64, to: f64) -> f64 {
    let (a, b) = ((from * 100.0) as usize, (to * 100.0) as usize);
    w.iter()
        .skip(a)
        .take(b.saturating_sub(a))
        .fold(0.0f64, |m, v| m.max(*v))
}

/// A clip's length as a player shows it, in seconds.
fn video_secs(p: &Path) -> f64 {
    length(p) as f64 / 1e7
}

/// Every audio stream lasts the video's length, within 50 ms.
fn streams_span_the_video(p: &Path) {
    let v = video_secs(p);
    for k in 0..audio_stream_count(p).unwrap() {
        let a = peaks(p, k).len() as f64 / 100.0;
        assert!(
            (a - v).abs() <= 0.05,
            "stream {k}: {a:.3} s vs video {v:.3} s"
        );
    }
}

#[test]
#[ignore = "media"]
fn media_concat_keeps_every_track() {
    let _g = ComGuard::mta();
    let d = dir("keeps-tracks");
    let titles = ["Mix", "Game", "Microphone"];
    let segs: Vec<PathBuf> = (0..3)
        .map(|i| named_segment(&d, &format!("s{i}.mp4"), &titles))
        .collect();
    let out = d.join("clip.mp4");
    concat(&segs, &out).unwrap();
    assert_eq!(audio_stream_count(&out).unwrap(), 3);
    assert_eq!(audio_names(&out), titles);
    streams_span_the_video(&out);
    let game = measure_tone_level_stream(&out, 1, fixture_track_hz(1)).unwrap();
    let mix_in_game = measure_tone_level_stream(&out, 1, fixture_track_hz(0)).unwrap();
    let mic_in_game = measure_tone_level_stream(&out, 1, fixture_track_hz(2)).unwrap();
    println!("game stream: 660 Hz {game:.4}, 440 Hz {mix_in_game:.4}, 880 Hz {mic_in_game:.4}");
    assert!(game > 0.1 && mix_in_game < 0.02 && mic_in_game < 0.02);
}

#[test]
#[ignore = "media"]
fn media_mixed_layouts_fill_silence() {
    let _g = ComGuard::mta();
    let d = dir("mixed-layouts");
    let segs = [
        named_segment(&d, "s0.mp4", &["Mix"]),
        named_segment(&d, "s1.mp4", &["Mix", "Game", "Microphone"]),
        named_segment(&d, "s2.mp4", &[]),
        named_segment(&d, "s3.mp4", &["Mix", "Discord"]),
    ];
    let out = d.join("clip.mp4");
    concat(&segs, &out).unwrap();
    assert_eq!(audio_names(&out), ["Mix", "Game", "Microphone", "Discord"]);
    streams_span_the_video(&out);
    // Segment 4 starts where the first three end, seams included.
    let seam: f64 = segs[..3].iter().map(|s| video_secs(s)).sum();
    let onset = tone_onset_100ns(&out, 3, fixture_track_hz(1))
        .unwrap()
        .expect("the Discord tone") as f64
        / 1e7;
    println!("Discord onset {onset:.3} s, segment 4 starts at {seam:.3} s");
    assert!((onset - 6.0).abs() <= 0.025, "Discord onset {onset:.3} s");
    let game = peaks(&out, 1);
    let (before, during, after) = (
        peak_in(&game, 0.0, 1.9),
        peak_in(&game, 2.2, 3.8),
        peak_in(&game, 4.1, 8.0),
    );
    println!("game peaks: 0..2 s {before:.4}, 2..4 s {during:.4}, 4..8 s {after:.4}");
    assert!(
        before < 0.01 && after < 0.01,
        "the Game stream is silent outside 2..4 s"
    );
    assert!(during > 0.1, "the Game tone is kept");
}

#[test]
#[ignore = "media"]
fn media_device_tracks_by_title() {
    let _g = ComGuard::mta();
    let d = dir("device-tracks");
    let segs = [
        named_segment(&d, "s0.mp4", &["Mix", "Chat"]),
        named_segment(&d, "s1.mp4", &["Mix", "Chat", "Wave"]),
    ];
    let out = d.join("clip.mp4");
    concat(&segs, &out).unwrap();
    assert_eq!(audio_names(&out), ["Mix", "Chat", "Wave"]);
    streams_span_the_video(&out);
    let wave = peaks(&out, 2);
    let (first, second) = (peak_in(&wave, 0.0, 1.9), peak_in(&wave, 2.2, 3.8));
    println!("wave peaks: segment 1 {first:.4}, segment 2 {second:.4}");
    assert!(first < 0.01 && second > 0.1);
    let chat = measure_tone_level_stream(&out, 1, fixture_track_hz(1)).unwrap();
    assert!(
        chat > 0.1,
        "Chat holds its own tone in both segments: {chat}"
    );
}

#[test]
#[ignore = "media"]
fn media_mux_parallel_n_streams() {
    let _g = ComGuard::mta();
    let d = dir("mux-n");
    let v = fixture(&d, "vid_x.mp4", &spec(320, 240, false));
    let a = d.join("aud_x.mp4");
    let extras = FixtureExtras {
        audio_tracks: 3,
        ..Default::default()
    };
    write_fixture_ex(&a, &spec(320, 240, true), &extras).unwrap();
    std::fs::write(tracks_sidecar(&a), "Mix,Game,Discord").unwrap();
    let out = d.join("seg_x.mp4");
    mux_parallel(&v, &a, &out).unwrap();
    assert!(frames(&out) > 0);
    assert_eq!(audio_names(&out), ["Mix", "Game", "Discord"]);
    for k in 0..3 {
        let own = measure_tone_level_stream(&out, k, fixture_track_hz(k as u32)).unwrap();
        assert!(own > 0.1, "stream {k} keeps its own tone: {own}");
    }
    let part = format!("{}{}", out.display(), dejavu_core::naming::PART_SUFFIX);
    assert!(!Path::new(&part).exists(), "no part file left");
}

/// Joins a fresh `vid_` fixture with an `aud_` fixture of `tracks` audio streams and the
/// sidecar `sidecar` (none for `None`) through the buffer's join, as a segment's end
/// does, and returns the `seg_` file.
fn joined_segment(d: &Path, name: &str, tracks: u32, sidecar: Option<&str>) -> PathBuf {
    let v = fixture(d, &format!("vid_{name}.mp4"), &spec(320, 240, false));
    let a = d.join(format!("aud_{name}.mp4"));
    let extras = FixtureExtras {
        audio_tracks: tracks,
        ..Default::default()
    };
    write_fixture_ex(&a, &spec(320, 240, true), &extras).unwrap();
    if let Some(text) = sidecar {
        std::fs::write(tracks_sidecar(&a), text).unwrap();
    }
    let seg = d.join(format!("seg_{name}.mp4"));
    dejavu_win::buffer::join_segment(&v, &a, &seg);
    assert!(seg.is_file(), "{name}: joined");
    seg
}

fn audio_times(p: &Path, k: u32) -> Vec<i64> {
    dejavu_win::mf::audio_sample_times_track(p, k).unwrap()
}

/// The S2 remedy (spike S2, owner Q9): a segment whose sidecar says track 1 was a
/// process-loopback capture (`route:exclude`, `route:app-only`) keeps that route next to
/// its `seg_` file through the join, and a save moves every audio stream of it earlier
/// by the known lag (27.65 ms) or the sidecar's measured one. The video, old segments
/// (no route line) and the endpoint and sum routes keep their times; the `seg_` file
/// itself is never moved (a file cannot hold the negative times).
#[test]
#[ignore = "media"]
fn media_save_moves_a_process_loopback_segment() {
    let _g = ComGuard::mta();
    let d = dir("save-route");
    let clip_of = |seg: &Path, name: &str| -> PathBuf {
        let out = d.join(format!("clip_{name}.mp4"));
        concat(&[seg.to_path_buf()], &out).unwrap();
        out
    };
    let base_seg = joined_segment(&d, "old", 3, Some("Mix,Game,Discord"));
    assert!(
        !tracks_sidecar(&base_seg).exists(),
        "a named old segment keeps no sidecar"
    );
    let base = clip_of(&base_seg, "old");
    let base_times: Vec<Vec<i64>> = (0..3).map(|k| audio_times(&base, k)).collect();
    assert!(base_times.iter().all(|t| t.len() > 10));
    let base_video = probe_video(&base, 1000).unwrap();
    let frame = base_times[0][1] - base_times[0][0];
    let cases: [(&str, &str, i64); 5] = [
        ("endpoint", "Mix,Game,Discord\nroute:endpoint", 0),
        ("sum", "Mix,Game,Discord\nroute:sum", 0),
        ("exclude", "Mix,Game,Discord\nroute:exclude", -276_500),
        ("apponly", "Mix,Game,Discord\nroute:app-only", -276_500),
        (
            "measured",
            "Mix,Game,Discord\nroute:exclude\nlag-us:31000",
            -310_000,
        ),
    ];
    for (name, text, shift) in cases {
        let seg = joined_segment(&d, name, 3, Some(text));
        assert_eq!(audio_names(&seg), ["Mix", "Game", "Discord"], "{name}");
        assert_eq!(
            tracks_sidecar(&seg).exists(),
            shift != 0,
            "{name}: the route stays next to the segment only when it moves it"
        );
        // The segment file holds the capture's times. Fixtures written apart differ by
        // a fraction of a sample in their AAC times (one sample, 20.8 us, in a 10.0
        // stamped process: the test manifest); 0.1 ms tells that from a 27.65 ms move.
        let (own, base) = (audio_times(&seg, 0), audio_times(&base_seg, 0));
        assert_eq!(own.len(), base.len(), "{name}: seg_ unmoved");
        for (o, b) in own.iter().zip(&base) {
            assert!((o - b).abs() <= 1_000, "{name}: seg_ unmoved: {o} for {b}");
        }
        let clip = clip_of(&seg, name);
        assert_eq!(audio_names(&clip), ["Mix", "Game", "Discord"], "{name}");
        for (k, want) in base_times.iter().enumerate() {
            let got = audio_times(&clip, k as u32);
            // Moved earlier, the frames before the clip's start are left out: the
            // first frame kept is the first one at or after 0.
            let kept: Vec<i64> = want.iter().map(|w| w + shift).filter(|t| *t >= 0).collect();
            assert_eq!(got.len(), kept.len(), "{name} stream {k}: {got:?}");
            // Fixtures written apart differ by a fraction of a sample in their AAC
            // times; 0.1 ms tells that from a 27.65 ms move.
            for (g, w) in got.iter().zip(&kept) {
                assert!((g - w).abs() <= 1_000, "{name} stream {k}: {g} for {w}");
            }
            if shift != 0 {
                assert!(got[0] < frame, "{name} stream {k}: starts within a frame");
            }
        }
        let video = probe_video(&clip, 1000).unwrap();
        assert_eq!(
            (video.frames, video.duration_100ns),
            (base_video.frames, base_video.duration_100ns),
            "{name}: the video keeps its times"
        );
    }
    // A Mix-alone segment carries its route in a sidecar of one title.
    let mix_seg = joined_segment(&d, "mix", 1, Some("Mix\nroute:exclude"));
    assert!(tracks_sidecar(&mix_seg).exists());
    let plain_seg = joined_segment(&d, "plain", 1, None);
    let (p, m) = (
        audio_times(&clip_of(&plain_seg, "plain"), 0),
        audio_times(&clip_of(&mix_seg, "mix"), 0),
    );
    let kept: Vec<i64> = p.iter().map(|t| t - 276_500).filter(|t| *t >= 0).collect();
    assert_eq!(m.len(), kept.len());
    assert!(m.iter().zip(&kept).all(|(m, k)| (m - k).abs() <= 1_000));
}

/// A clip that steps from an endpoint segment to a moved exclude segment, to another
/// one and back to the endpoint: audio times only go forward, the second exclude
/// segment follows the first with no hole and no overlap, at an endpoint-to-exclude
/// step at most half a frame lies over the endpoint's last sound and no hole opens, and
/// every video frame is kept.
#[test]
#[ignore = "media"]
fn media_concat_keeps_moved_segments_in_order() {
    let _g = ComGuard::mta();
    let d = dir("concat-route");
    let e1 = joined_segment(&d, "e1", 1, None);
    let x1 = joined_segment(&d, "x1", 1, Some("Mix\nroute:exclude"));
    let x2 = joined_segment(&d, "x2", 1, Some("Mix\nroute:exclude"));
    let e2 = joined_segment(&d, "e2", 1, Some("Mix\nroute:endpoint"));
    let one = audio_times(&e1, 0);
    let frame = one[1] - one[0];
    let clip = d.join("clip.mp4");
    concat(&[e1.clone(), x1.clone(), x2.clone(), e2.clone()], &clip).unwrap();
    assert_eq!(frames(&clip), 120);
    let t = audio_times(&clip, 0);
    println!(
        "S2 concat: {} frames of 4 x {}; frame {frame}",
        t.len(),
        one.len()
    );
    assert!(t[0] >= 0);
    assert!(
        t.windows(2).all(|w| w[1] > w[0]),
        "audio times only go forward"
    );
    for w in t.windows(2) {
        let step = w[1] - w[0];
        // A hole at the exclude-to-endpoint step is the 27.65 ms the exclude capture
        // never held; everywhere else the frames follow on.
        assert!(
            step <= frame + 1_000 || (step - frame - 276_500).abs() <= 1_000,
            "step {step} at {}",
            w[1]
        );
        assert!(
            step >= frame / 2 - 1_000,
            "more than half a frame over at {}",
            w[1]
        );
    }
    // At most two frames of the first exclude segment lie wholly over the endpoint
    // one's last sound; none of the second.
    assert!(
        t.len() >= 4 * one.len() - 2,
        "{} of {}",
        t.len(),
        4 * one.len()
    );
    // Starting on a moved segment: what falls before the clip is left out.
    let clip2 = d.join("clip2.mp4");
    concat(&[x1, e2], &clip2).unwrap();
    let t2 = audio_times(&clip2, 0);
    assert!(
        t2[0] >= 0 && t2[0] < frame,
        "clip starts within a frame: {}",
        t2[0]
    );
    assert_eq!(frames(&clip2), 60);
}

#[test]
#[ignore = "media"]
fn media_single_track_unchanged() {
    let _g = ComGuard::mta();
    let d = dir("single-track");
    let a = fixture(&d, "a.mp4", &spec(320, 240, true));
    let b = fixture(&d, "b.mp4", &spec(320, 240, true));
    let out = d.join("clip.mp4");
    concat(&[a, b], &out).unwrap();
    assert_eq!(audio_stream_count(&out).unwrap(), 1);
    assert_eq!(audio_names(&out), ["Mix"]);
    assert_eq!(frames(&out), 60);
    let p = probe_video(&out, 1000).unwrap();
    let want = 59 * frame_ticks(30);
    assert!(
        (p.duration_100ns - want).abs() <= frame_ticks(30),
        "duration {}",
        p.duration_100ns
    );
    assert!(measure_audio_level(&out).unwrap() > 0.005);
}

#[test]
#[ignore = "media"]
fn media_clips_mark_one_default_group() {
    let _g = ComGuard::mta();
    let d = dir("default-group");
    let titles = ["Mix", "Game", "Discord"];
    let segs = [
        named_segment(&d, "s0.mp4", &titles),
        named_segment(&d, "s1.mp4", &titles),
    ];
    let out = d.join("clip.mp4");
    concat(&segs, &out).unwrap();
    let flags: Vec<_> = dejavu_core::mp4::read_tracks_path(&out)
        .unwrap()
        .into_iter()
        .filter(|t| &t.handler == b"soun")
        .map(|t| (t.tkhd_flags, t.alternate_group))
        .collect();
    assert_eq!(flags, [(3, 1), (2, 1), (2, 1)]);
    let probe = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream_disposition=default",
            "-of",
            "csv=p=0",
        ])
        .arg(&out)
        .output();
    let Ok(probe) = probe else {
        println!("SKIP: ffprobe not on PATH (flags and group checked from the file only)");
        return;
    };
    assert!(probe.status.success(), "ffprobe failed");
    let defaults: Vec<String> = String::from_utf8_lossy(&probe.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        defaults,
        ["1", "0", "0"],
        "only the first audio stream is default"
    );
}

/// A busy segment for the frame-loss tests: `seconds` of the moving detail pattern at
/// 60 fps, fragmented as the engine writes segments, timed as a capture is (jitter, a
/// missing frame now and then, from 5 s), a 1 s GOP plus forced keys, so keys sit
/// inside fragments. `None` without an AV1 encoder.
fn busy_segment(
    d: &Path,
    name: &str,
    codec: FixtureCodec,
    seconds: u32,
    audio: bool,
) -> Option<PathBuf> {
    let p = d.join(name);
    let s = FixtureSpec {
        width: 1280,
        height: 720,
        frames: 60 * seconds,
        fps: 60,
        luma: 0,
        fragmented: true,
        audio,
    };
    let extras = FixtureExtras {
        gop: Some(60),
        codec,
        detail: true,
        force_keys: (0..seconds).map(|s| s * 60 + 23).collect(),
        capture_timing: true,
        start_100ns: 50_000_000,
        ..Default::default()
    };
    match write_fixture_ex(&p, &s, &extras) {
        Ok(()) => Some(p),
        Err(e) if e == "no AV1 encoder" => None,
        Err(e) => panic!("{name}: {e}"),
    }
}

fn check(label: &str, inputs: &[PathBuf], clip: &Path, decoder: &str) {
    match check_save_frames(inputs, clip, decoder) {
        Ok(s) => println!("{label}: {s}"),
        Err(e) => panic!("{label}: {e}"),
    }
}

/// Frame loss in saves (release blocker): busy fragmented segments with keys inside
/// fragments, saved video only, with their own audio, and through the vid_/aud_ join,
/// keep every video sample and key of their fragments, each as long as it was, and
/// decode without one error in a strict software decoder (libdav1d for AV1, which
/// failed every frame up to the next key on the lost ones; ffmpeg's h264 for H.264).
#[test]
#[ignore = "media"]
fn media_save_keeps_every_frame_of_busy_segments() {
    let _g = ComGuard::mta();
    let d = dir("frames");
    let mut ran = 0;
    for (codec, tag, decoder) in [
        (FixtureCodec::H264, "h264", "h264"),
        (FixtureCodec::Av1, "av1", "libdav1d"),
    ] {
        let Some(a) = busy_segment(&d, &format!("{tag}_a.mp4"), codec, 12, false) else {
            println!("SKIP: {tag}: no AV1 encoder");
            continue;
        };
        ran += 1;
        let b = busy_segment(&d, &format!("{tag}_b.mp4"), codec, 12, false).unwrap();
        let (off, back) = reader_time_error(&a);
        println!("{tag}: the reader mis-times {off} samples, {back} go backwards");

        let inputs = vec![a.clone(), b.clone()];
        let clip = d.join(format!("{tag}_video.mp4"));
        concat(&inputs, &clip).unwrap();
        check(&format!("{tag} video only"), &inputs, &clip, decoder);

        // With the segment's own audio (one file).
        let sa = busy_segment(&d, &format!("{tag}_sa.mp4"), codec, 12, true).unwrap();
        let sb = busy_segment(&d, &format!("{tag}_sb.mp4"), codec, 12, true).unwrap();
        let inputs = vec![sa, sb];
        let clip = d.join(format!("{tag}_audio.mp4"));
        concat(&inputs, &clip).unwrap();
        check(&format!("{tag} with audio"), &inputs, &clip, decoder);
        assert!(measure_audio_level(&clip).unwrap() > 0.005, "{tag}: sound");

        // Through the join: a vid_ file and an aud_ file make the seg_ the save reads.
        let mut joined = Vec::new();
        for (v, n) in [(&a, "ja"), (&b, "jb")] {
            let aud = d.join(format!("aud_{tag}_{n}.mp4"));
            let s = FixtureSpec {
                frames: 30 * 12,
                ..spec(320, 240, true)
            };
            write_fixture(&aud, &s).unwrap();
            let seg = d.join(format!("seg_{tag}_{n}.mp4"));
            // The join consumes its inputs; `v` stays to compare against.
            let vid = d.join(format!("vid_{tag}_{n}.mp4"));
            std::fs::copy(v, &vid).unwrap();
            dejavu_win::buffer::join_segment(&vid, &aud, &seg);
            assert!(seg.is_file(), "{tag}: joined");
            check(
                &format!("{tag} join {n}"),
                std::slice::from_ref(v),
                &seg,
                decoder,
            );
            joined.push(seg);
        }
        let clip = d.join(format!("{tag}_joined.mp4"));
        concat(&joined, &clip).unwrap();
        check(&format!("{tag} joined"), &[a, b], &clip, decoder);
        assert!(
            measure_audio_level(&clip).unwrap() > 0.005,
            "{tag}: joined sound"
        );
    }
    assert!(ran > 0);
}

/// Sets this thread's copy hook, and puts the default back when dropped (also when the
/// test panics).
struct Hooked;

impl Hooked {
    fn set(hook: CopyHook) -> Hooked {
        set_copy_hook(hook);
        Hooked
    }
}

impl Drop for Hooked {
    fn drop(&mut self) {
        set_copy_hook(CopyHook::default());
    }
}

/// Joins the vid_ file `v` with a short aud_ fixture into `seg_<tag>_<n>.mp4`; `None`
/// when the join kept the halves (the joined file did not decode).
fn join_with_audio(d: &Path, v: &Path, tag: &str, n: &str) -> Option<PathBuf> {
    let aud = d.join(format!("aud_{tag}_{n}.mp4"));
    let s = FixtureSpec {
        frames: 30 * 12,
        ..spec(320, 240, true)
    };
    write_fixture(&aud, &s).unwrap();
    let seg = d.join(format!("seg_{tag}_{n}.mp4"));
    // The join consumes its inputs; `v` stays to compare against.
    let vid = d.join(format!("vid_{tag}_{n}.mp4"));
    std::fs::copy(v, &vid).unwrap();
    dejavu_win::buffer::join_segment(&vid, &aud, &seg);
    seg.is_file().then_some(seg)
}

/// Frame loss in saves (release blocker), with the reader error forced. The reader on
/// this PC times these fixtures right, so the copy hook mis-times them the way the
/// investigation saw (`CopyHook::mistime`: a fragment with a key inside it runs ahead
/// by the samples before that key, and the next steps back). With the guards off
/// (`unguarded`, the code before the fix) the real sink writer drops samples and the
/// frame check catches it, in the save and in the vid_/aud_ join; with them on, every
/// video sample and key of the fragments is kept and decodes clean. This proves the
/// fix against that error shape, not that the shape is what the original reader did.
#[test]
#[ignore = "media"]
fn media_save_keeps_every_frame_when_the_reader_mistimes_fragments() {
    let _g = ComGuard::mta();
    let d = dir("mistimed");
    let guarded = CopyHook {
        mistime: true,
        unguarded: false,
    };
    let unguarded = CopyHook {
        mistime: true,
        unguarded: true,
    };
    let mut ran = 0;
    for (codec, tag, decoder) in [
        (FixtureCodec::H264, "h264", "h264"),
        (FixtureCodec::Av1, "av1", "libdav1d"),
    ] {
        let Some(a) = busy_segment(&d, &format!("{tag}_a.mp4"), codec, 12, false) else {
            println!("SKIP: {tag}: no AV1 encoder");
            continue;
        };
        ran += 1;
        let b = busy_segment(&d, &format!("{tag}_b.mp4"), codec, 12, false).unwrap();
        // The fixture holds fragments the hook moves.
        let k = dejavu_core::mp4::fragment_keys_path(&a).unwrap();
        let moved = (0..=k.frames.last().map_or(0, |f| f.fragment))
            .filter(|&n| {
                let f: Vec<_> = k.frames.iter().filter(|f| f.fragment == n).collect();
                f.iter().position(|f| f.key).is_some_and(|p| p > 0)
            })
            .count();
        assert!(moved > 0, "{tag}: no fragment with a key inside it");
        let inputs = vec![a.clone(), b.clone()];

        // The save, before the fix: the sink writer drops what steps back.
        {
            let _h = Hooked::set(unguarded);
            let clip = d.join(format!("{tag}_unguarded.mp4"));
            concat(&inputs, &clip).unwrap();
            let e = check_save_frames(&inputs, &clip, decoder)
                .expect_err("the unguarded save must lose frames, or the test proves nothing");
            println!("{tag} save unguarded ({moved} moved fragments a file): {e}");
        }
        // The join, before the fix.
        {
            let _h = Hooked::set(unguarded);
            match join_with_audio(&d, &a, tag, "ua") {
                Some(seg) => {
                    let e = check_save_frames(std::slice::from_ref(&a), &seg, decoder)
                        .expect_err("the unguarded join must lose frames");
                    println!("{tag} join unguarded: {e}");
                }
                None => println!("{tag} join unguarded: the joined file did not decode"),
            }
        }

        // With the fix.
        let _h = Hooked::set(guarded);
        let clip = d.join(format!("{tag}_guarded.mp4"));
        concat(&inputs, &clip).unwrap();
        check(&format!("{tag} save guarded"), &inputs, &clip, decoder);
        let mut joined = Vec::new();
        for (v, n) in [(&a, "ga"), (&b, "gb")] {
            let seg = join_with_audio(&d, v, tag, n).expect("guarded join");
            check(
                &format!("{tag} join guarded {n}"),
                std::slice::from_ref(v),
                &seg,
                decoder,
            );
            joined.push(seg);
        }
        let clip = d.join(format!("{tag}_joined.mp4"));
        concat(&joined, &clip).unwrap();
        check(&format!("{tag} joined guarded"), &inputs, &clip, decoder);
        assert!(
            measure_audio_level(&clip).unwrap() > 0.005,
            "{tag}: joined sound"
        );
    }
    assert!(ran > 0);
}

/// A real capture segment that Media Foundation's reader mis-times: 28 fragments
/// (9 s, AV1, quality Low) cut from a `DejaVu.exe` segment of a full-screen moving test
/// pattern, with its `mfra` index rebuilt for the fragments kept. The reader starts
/// each fragment that holds a key at the key's `tfra` time, so a fragment whose key is
/// not its first sample runs ahead, and at fragment 25 the times step back by 268 ms.
/// It does so only for files whose Media Foundation writer box names Windows 10
/// (`10.0.x`), which `DejaVu.exe` writes thanks to its manifest; a binary without one
/// writes `6.2.9200` and reads right. The test binaries carry the same compatibility
/// section (build.rs), so their own segments are stamped 10.0 too. Before the fix the
/// save kept 414 of the 426 frames and libdav1d failed every frame up to the next key.
fn reader_mistime_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reader-mistime.mp4")
}

/// Frame loss in saves, on the segment that showed it: the save, and the vid_/aud_
/// join, keep every video sample and key of its fragments and libdav1d decodes them
/// without an error.
#[test]
#[ignore = "media"]
fn media_save_keeps_every_frame_of_the_mistimed_capture_segment() {
    let _g = ComGuard::mta();
    let d = dir("mistime");
    let seg = d.join("vid_mistime.mp4");
    std::fs::copy(reader_mistime_fixture(), &seg).unwrap();
    let (off, back) = reader_time_error(&seg);
    if back == 0 {
        println!(
            "NOTE: this Windows reads the fixture right ({off} samples off); the save is still checked"
        );
    } else {
        println!("the reader mis-times {off} samples, {back} go backwards");
    }

    let clip = d.join("clip.mp4");
    concat(std::slice::from_ref(&seg), &clip).unwrap();
    check("save", std::slice::from_ref(&seg), &clip, "libdav1d");

    // Through the join: the join reads the vid_ file with the same reader.
    let aud = d.join("aud_mistime.mp4");
    let s = FixtureSpec {
        frames: 30 * 9,
        ..spec(320, 240, true)
    };
    write_fixture(&aud, &s).unwrap();
    let vid = d.join("vid_join.mp4");
    std::fs::copy(&seg, &vid).unwrap();
    let joined = d.join("seg_mistime.mp4");
    dejavu_win::buffer::join_segment(&vid, &aud, &joined);
    assert!(joined.is_file(), "joined");
    check("join", std::slice::from_ref(&seg), &joined, "libdav1d");
    let clip = d.join("clip_joined.mp4");
    concat(std::slice::from_ref(&joined), &clip).unwrap();
    check("joined save", std::slice::from_ref(&seg), &clip, "libdav1d");
}
