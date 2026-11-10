//! Pass-through concat and parallel mux. Run with
//! `cargo test -p dejavu-win --test remux -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::frame_ticks;
use dejavu_core::remux_plan::RunSplit;
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{measure_audio_level, probe_video};
use dejavu_win::remux::{concat, concat_runs, mux_parallel};
use dejavu_win::testutil::{
    FixtureCodec, FixtureExtras, FixtureSpec, write_fixture, write_fixture_ex,
};

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-remux-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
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
