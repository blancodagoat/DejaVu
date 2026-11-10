//! Verify before replace. CPU and GPU heavy: take the GPU lock and run with
//! `cargo test -p dejavu-win --test verify --profile test-release --locked -- --ignored --test-threads=1`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dejavu_core::mp4::{self, Detail, Edit, TrackTable};
use dejavu_core::mp4_tracks::{TrackPatch, patch_file};
use dejavu_core::mp4_write::{AudioTrack, MdatMode, Mp4Writer, VideoTrack};
use dejavu_core::size_policy::encode_threads;
use dejavu_win::com::ComGuard;
use dejavu_win::testutil::{FixtureCodec, write_detail_fixture, write_detail_fixture_as};
use dejavu_win::transcode::{Control, shrink_encode};
use dejavu_win::verify::{Verdict, check_shrink};

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-verify-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn shrink(src: &Path, out: &Path, crf: u8) {
    let threads =
        encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32));
    shrink_encode(
        src,
        out,
        crf,
        threads,
        u64::MAX,
        &Control::default(),
        &mut |_, _| {},
    )
    .unwrap();
}

fn verify(src: &Path, out: &Path) -> Verdict {
    let v = check_shrink(src, out, &Control::default(), &mut |_, _| {});
    println!("{}: {v:?}", out.file_name().unwrap().to_string_lossy());
    v
}

/// A source and its CRF 32 shrink.
fn good_pair(d: &Path, audio_tracks: u32) -> (PathBuf, PathBuf) {
    let src = d.join(format!("src{audio_tracks}.mp4"));
    write_detail_fixture(&src, 1280, 720, 60, 6, audio_tracks).unwrap();
    let out = d.join(format!("good{audio_tracks}.mp4"));
    shrink(&src, &out, 32);
    (src, out)
}

/// What `rebuild` changes while copying a file's packets with the Task 6 writer.
#[derive(Default)]
struct Damage {
    drop_last_frame: bool,
    drop_audio: bool,
    /// Added to every audio sample's dts (the track's edits are dropped, so the writer
    /// derives its own from the first dts).
    audio_dts_shift_ms: u64,
    /// An empty edit in front of each audio track's edits.
    audio_delay_edit_ms: u64,
    /// Added to every audio sample after the first.
    audio_gap_ms: u64,
    swap_audio: bool,
    /// Index of an audio track to leave out.
    drop_track: Option<usize>,
    /// Index and new `hdlr` name of a renamed audio track.
    rename_track: Option<(usize, String)>,
    no_marker: bool,
}

fn rebuild(good: &Path, out: &Path, d: &Damage) {
    let t = mp4::read_tracks_path(good).unwrap();
    let info = mp4::read_info_path(good, Detail::Summary).unwrap();
    let v = t.iter().find(|t| &t.handler == b"vide").unwrap();
    let mut audio: Vec<&TrackTable> = t.iter().filter(|t| &t.handler == b"soun").collect();
    if d.drop_audio {
        audio.clear();
    }
    if let Some(i) = d.drop_track {
        audio.remove(i);
    }
    if d.swap_audio {
        audio.reverse();
    }
    let mut w = Mp4Writer::create(out, MdatMode::Temp).unwrap();
    let vid = w.add_video(VideoTrack {
        width: info.width,
        height: info.height,
        timescale: v.timescale,
        av1c: v.av1c.clone().unwrap(),
        colour: v.colour,
        edits: v.edits.clone(),
    });
    let mut ids = Vec::new();
    for (i, a) in audio.iter().enumerate() {
        let media_ms =
            a.samples.iter().map(|s| s.duration as u64).sum::<u64>() * 1000 / a.timescale as u64;
        let mut edits = if d.audio_dts_shift_ms > 0 {
            Vec::new()
        } else {
            a.edits.clone()
        };
        if d.audio_delay_edit_ms > 0 {
            if edits.is_empty() {
                edits.push(Edit {
                    segment_duration: media_ms,
                    media_time: 0,
                    rate: 1,
                });
            }
            edits.insert(
                0,
                Edit {
                    segment_duration: d.audio_delay_edit_ms,
                    media_time: -1,
                    rate: 1,
                },
            );
        }
        ids.push(w.add_audio(AudioTrack {
            timescale: a.timescale,
            channels: 2,
            asc: a.asc.clone().unwrap(),
            avg_bitrate: 192_000,
            max_bitrate: 192_000,
            handler: match &d.rename_track {
                Some((r, n)) if *r == i => n.clone(),
                _ => a.name.clone(),
            },
            edits,
            tkhd: Some((a.tkhd_flags, a.alternate_group)),
        }));
    }
    let mut f = File::open(good).unwrap();
    let mut read = |s: &mp4::SampleRef| {
        let mut b = vec![0u8; s.size as usize];
        f.seek(SeekFrom::Start(s.offset)).unwrap();
        f.read_exact(&mut b).unwrap();
        b
    };
    let keep = v.samples.len() - d.drop_last_frame as usize;
    for s in &v.samples[..keep] {
        let b = read(s);
        w.write(vid, s.dts, s.duration, s.key, &b).unwrap();
    }
    for (a, &id) in audio.iter().zip(&ids) {
        let ms = |v: u64| (v * a.timescale as u64 / 1000) as i64;
        for (i, s) in a.samples.iter().enumerate() {
            let b = read(s);
            let mut dts = s.dts + ms(d.audio_dts_shift_ms);
            if i > 0 {
                dts += ms(d.audio_gap_ms);
            }
            w.write(id, dts, s.duration, s.key, &b).unwrap();
        }
    }
    if !d.no_marker {
        w.set_marker(&mp4::read_marker_path(good).unwrap());
    }
    w.finish().unwrap();
}

fn fails_with(src: &Path, out: &Path, what: &str) {
    let v = verify(src, out);
    assert!(!v.ok, "{}: passed", out.display());
    let reason = v.reason.unwrap_or_default();
    assert!(
        reason.contains(what),
        "{}: reason {reason:?}, wanted {what:?}",
        out.display()
    );
}

#[test]
#[ignore = "media"]
fn good_shrink_passes() {
    let _com = ComGuard::mta();
    let d = dir("good");
    let (src, out) = good_pair(&d, 1);
    let mut calls = 0u32;
    let mut last = (0, 0);
    let v = check_shrink(&src, &out, &Control::default(), &mut |done, total| {
        calls += 1;
        last = (done, total);
    });
    println!("{v:?}, {calls} progress calls, last {last:?}");
    assert!(v.ok, "{:?}", v.reason);
    assert_eq!(v.reason, None);
    assert_eq!(v.frames, 360);
    assert_eq!(v.audio_tracks, 1);
    assert!(!v.vmaf_windows.is_empty());
    for &w in &v.vmaf_windows {
        assert!(w >= 95.1, "window {w}");
    }
    assert!(v.vmaf_mean >= 95.1);
    assert_eq!(v.src_bytes, std::fs::metadata(&src).unwrap().len());
    assert_eq!(v.out_bytes, std::fs::metadata(&out).unwrap().len());
    assert!(calls >= 2);
    assert_eq!(last.0, last.1, "progress ends at the total");
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn damaged_outputs_fail() {
    let _com = ComGuard::mta();
    let d = dir("damaged");
    let (src, good) = good_pair(&d, 1);
    assert!(verify(&src, &good).ok, "the undamaged copy must pass");

    // A rebuild with nothing changed passes too, so each case below fails for its damage.
    let same = d.join("same.mp4");
    rebuild(&good, &same, &Damage::default());
    assert!(verify(&src, &same).ok, "an unchanged rebuild must pass");

    let case = |name: &str, damage: Damage, what: &str| {
        let p = d.join(format!("{name}.mp4"));
        rebuild(&good, &p, &damage);
        fails_with(&src, &p, what);
    };
    // (a) one video frame dropped.
    case(
        "a_dropped_frame",
        Damage {
            drop_last_frame: true,
            ..Damage::default()
        },
        "frame count",
    );
    // (b) the audio track removed.
    case(
        "b_no_audio",
        Damage {
            drop_audio: true,
            ..Damage::default()
        },
        "audio tracks",
    );
    // (c) every audio sample's dts shifted by 100 ms. The sample tables count dts from
    // 0, so the writer stores the shift as an edit: the start check catches it.
    case(
        "c_shifted_audio",
        Damage {
            audio_dts_shift_ms: 100,
            ..Damage::default()
        },
        "audio start offset",
    );
    // (c2) an edit that delays the audio by 100 ms, samples untouched.
    case(
        "c2_audio_edit",
        Damage {
            audio_delay_edit_ms: 100,
            ..Damage::default()
        },
        "audio start offset",
    );
    // (c3) a 100 ms gap after the first audio sample: same bytes and count, other times.
    case(
        "c3_audio_gap",
        Damage {
            audio_gap_ms: 100,
            ..Damage::default()
        },
        "audio timing",
    );
    // (g) no marker.
    case(
        "g_no_marker",
        Damage {
            no_marker: true,
            ..Damage::default()
        },
        "container",
    );

    // (d) a CRF 55 re-encode.
    let crf55 = d.join("d_crf55.mp4");
    shrink(&src, &crf55, 55);
    fails_with(&src, &crf55, "quality");

    // (e) the last 30 % cut off.
    let cut = d.join("e_truncated.mp4");
    std::fs::copy(&good, &cut).unwrap();
    let len = std::fs::metadata(&cut).unwrap().len();
    File::options()
        .write(true)
        .open(&cut)
        .unwrap()
        .set_len(len * 7 / 10)
        .unwrap();
    let v = verify(&src, &cut);
    assert!(!v.ok);
    let r = v.reason.unwrap();
    assert!(
        r.starts_with("decode") || r.starts_with("container") || r.starts_with("frame"),
        "{r}"
    );

    // (f) larger than 85 % of the source: padded with a trailing `free` box.
    let big = d.join("f_too_big.mp4");
    std::fs::copy(&good, &big).unwrap();
    let src_len = std::fs::metadata(&src).unwrap().len();
    let pad = (src_len * 9 / 10).saturating_sub(std::fs::metadata(&big).unwrap().len()) as u32;
    assert!(pad > 8);
    let mut b = (pad).to_be_bytes().to_vec();
    b.extend_from_slice(b"free");
    b.resize(pad as usize, 0);
    File::options()
        .append(true)
        .open(&big)
        .unwrap()
        .write_all(&b)
        .unwrap();
    fails_with(&src, &big, "saves only");

    // (h) a two-track source whose output has its audio tracks swapped.
    let (src2, good2) = good_pair(&d, 2);
    assert!(verify(&src2, &good2).ok, "the two-track shrink must pass");
    let swapped = d.join("h_swapped.mp4");
    rebuild(
        &good2,
        &swapped,
        &Damage {
            swap_audio: true,
            ..Damage::default()
        },
    );
    fails_with(&src2, &swapped, "track order");
    let _ = std::fs::remove_dir_all(d);
}

/// A named 3-track source whose shrink passes, then the same output with one track
/// dropped, renamed, or two tracks swapped: each is refused.
fn named_pair(d: &Path) -> (PathBuf, PathBuf) {
    let src = d.join("named_src.mp4");
    write_detail_fixture(&src, 1280, 720, 60, 6, 3).unwrap();
    patch_file(
        &src,
        &TrackPatch {
            names: ["Mix", "Game", "Microphone"]
                .iter()
                .map(|n| Some(n.to_string()))
                .collect(),
            group_audio: true,
            colr: None,
        },
    )
    .unwrap();
    let out = d.join("named_good.mp4");
    shrink(&src, &out, 32);
    (src, out)
}

#[test]
#[ignore = "media"]
fn media_lost_track_is_refused() {
    let _com = ComGuard::mta();
    let d = dir("lost");
    let (src, good) = named_pair(&d);
    assert!(verify(&src, &good).ok, "the undamaged copy must pass");
    for i in 0..3 {
        let p = d.join(format!("lost{i}.mp4"));
        rebuild(
            &good,
            &p,
            &Damage {
                drop_track: Some(i),
                ..Damage::default()
            },
        );
        fails_with(&src, &p, "audio tracks");
    }
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn media_renamed_track_is_refused() {
    let _com = ComGuard::mta();
    let d = dir("renamed");
    let (src, good) = named_pair(&d);
    let p = d.join("renamed.mp4");
    rebuild(
        &good,
        &p,
        &Damage {
            rename_track: Some((1, "Discord".into())),
            ..Damage::default()
        },
    );
    fails_with(&src, &p, "track order");
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn media_reordered_tracks_are_refused() {
    let _com = ComGuard::mta();
    let d = dir("reordered");
    let (src, good) = named_pair(&d);
    let p = d.join("reordered.mp4");
    rebuild(
        &good,
        &p,
        &Damage {
            swap_audio: true,
            ..Damage::default()
        },
    );
    fails_with(&src, &p, "track order");
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn h264_source_scores() {
    let _com = ComGuard::mta();
    let d = dir("h264");
    let src = d.join("src.mp4");
    write_detail_fixture_as(&src, 1280, 720, 60, 6, 1, FixtureCodec::H264).unwrap();
    assert_eq!(
        &mp4::read_info_path(&src, Detail::Summary).unwrap().codec,
        b"avc1"
    );
    let out = d.join("out.mp4");
    shrink(&src, &out, 32);
    let v = verify(&src, &out);
    assert!(v.ok, "{:?}", v.reason);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn pause_holds_verify() {
    let _com = ComGuard::mta();
    let d = dir("pause");
    let (src, out) = good_pair(&d, 1);
    let plain = verify(&src, &out);
    assert!(plain.ok, "{:?}", plain.reason);
    let frames = plain.frames;

    let ctl = Control::default();
    let paused = ctl.paused.clone();
    let windows: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::default();
    let mut calls: Vec<Instant> = Vec::new();
    let mut resumers = Vec::new();
    let (mut in_decode, mut in_scoring) = (false, false);
    let v = check_shrink(&src, &out, &ctl, &mut |done, _| {
        let now = Instant::now();
        calls.push(now);
        let start = if !in_decode && done > 0 && done < frames {
            in_decode = true;
            true
        } else if !in_scoring && done >= frames {
            in_scoring = true;
            true
        } else {
            false
        };
        if start {
            paused.store(true, Ordering::SeqCst);
            let (paused, windows) = (paused.clone(), windows.clone());
            resumers.push(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                windows.lock().unwrap().push((now, Instant::now()));
                paused.store(false, Ordering::SeqCst);
            }));
        }
    });
    for r in resumers {
        r.join().unwrap();
    }
    let windows = windows.lock().unwrap().clone();
    assert!(in_decode && in_scoring, "paused in both phases");
    assert_eq!(windows.len(), 2);
    for &(from, to) in &windows {
        for &c in &calls {
            assert!(c <= from || c >= to, "progress during a pause");
        }
        assert!(calls.iter().any(|&c| c >= to), "progress after a pause");
    }
    assert_eq!(v, plain, "a paused run gives the same verdict");
    let _ = std::fs::remove_dir_all(d);
}
