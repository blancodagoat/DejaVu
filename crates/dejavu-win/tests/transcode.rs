//! The SVT-AV1 shrink encode. CPU heavy: take the GPU lock and run with
//! `cargo test -p dejavu-win --test transcode --profile test-release --locked -- --ignored --test-threads=1`.

use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dejavu_core::mp4::{self, Detail, Edit, TrackTable};
use dejavu_core::mp4_tracks::{TrackPatch, patch_file};
use dejavu_core::mp4_write::{AudioTrack, MdatMode, Mp4Writer, VideoTrack};
use dejavu_core::size_policy::{SourceCodec, encode_threads, marker_json};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::av1_available;
use dejavu_win::mf::{audio_sample_times, measure_tone_level_track, probe_video};
use dejavu_win::testutil::{
    FixtureCodec, fixture_track_hz, write_detail_fixture, write_detail_fixture_as,
};
use dejavu_win::transcode::{Control, EncodeStats, shrink_encode};
use dejavu_win::verify::check_shrink;

const FRAME_60: i64 = 166_667;
/// One AAC frame at 48 kHz, in 100 ns.
const AAC_FRAME: i64 = 1024 * 10_000_000 / 48_000;

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-transcode-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn threads() -> u32 {
    encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32))
}

fn tmp_of(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_owned();
    s.push(".mdat.tmp");
    PathBuf::from(s)
}

fn shrink(src: &Path, part: &Path, crf: u8) -> EncodeStats {
    shrink_encode(
        src,
        part,
        crf,
        threads(),
        u64::MAX,
        &Control::default(),
        &mut |_, _| {},
    )
    .unwrap()
}

fn tracks(p: &Path) -> Vec<TrackTable> {
    mp4::read_tracks_path(p).unwrap()
}

fn audio_of(t: &[TrackTable]) -> Vec<&TrackTable> {
    t.iter().filter(|t| &t.handler == b"soun").collect()
}

/// Hash of a track's `(dts, duration, bytes)` units, read from `file`.
fn unit_hash(file: &Path, t: &TrackTable) -> u64 {
    let mut f = File::open(file).unwrap();
    let mut h = DefaultHasher::new();
    let mut buf = Vec::new();
    for s in &t.samples {
        buf.resize(s.size as usize, 0);
        f.seek(SeekFrom::Start(s.offset)).unwrap();
        f.read_exact(&mut buf).unwrap();
        (s.dts, s.duration, &buf).hash(&mut h);
    }
    h.finish()
}

/// Where a track's media starts on the movie timeline, in seconds: leading empty edits
/// minus the first media edit's start.
fn start_secs(t: &TrackTable, movie_ts: u32) -> f64 {
    let mut at = 0.0;
    for e in &t.edits {
        if e.media_time == -1 {
            at += e.segment_duration as f64 / movie_ts as f64;
        } else {
            return at - e.media_time as f64 / t.timescale as f64;
        }
    }
    at
}

fn top_level(p: &Path) -> Vec<[u8; 4]> {
    let mut f = File::open(p).unwrap();
    let end = f.metadata().unwrap().len();
    let mut out = Vec::new();
    let mut at = 0u64;
    while at + 8 <= end {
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

fn ffprobe(p: &Path) -> Option<String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,color_primaries,color_transfer,color_space",
            "-of",
            "compact",
        ])
        .arg(p)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn clean(part: &Path) {
    assert!(!part.exists(), "part file left: {}", part.display());
    assert!(!tmp_of(part).exists(), "temp mdat left");
}

#[test]
#[ignore = "media"]
fn shrink_encode_round_trip() {
    let _com = ComGuard::mta();
    let d = dir("round");
    let src = d.join("src.mp4");
    write_detail_fixture(&src, 1280, 720, 60, 6, 1).unwrap();
    let part = d.join("src.shrink.mp4.part.mp4");
    let si = mp4::read_info_path(&src, Detail::Keyframes).unwrap();
    let src_bytes = std::fs::metadata(&src).unwrap().len();

    let mut peak = 0u64;
    let mut tmp_seen = false;
    let mut calls = Vec::new();
    let stats = shrink_encode(
        &src,
        &part,
        32,
        threads(),
        u64::MAX,
        &Control::default(),
        &mut |done, total| {
            peak = peak.max(std::fs::metadata(&part).map_or(0, |m| m.len()));
            tmp_seen |= tmp_of(&part).exists();
            calls.push((Instant::now(), done, total));
        },
    )
    .unwrap();
    let out_bytes = std::fs::metadata(&part).unwrap().len();
    println!(
        "src {} codec {:?}: {src_bytes} B -> {out_bytes} B ({:.1} %), {} frames in {} ms ({:.1} fps)",
        si.frames,
        std::str::from_utf8(&si.codec),
        out_bytes as f64 * 100.0 / src_bytes as f64,
        stats.frames,
        stats.encode_ms,
        stats.frames as f64 * 1000.0 / stats.encode_ms.max(1) as f64
    );
    assert_eq!(stats.bytes, out_bytes);
    assert_eq!(stats.frames, si.frames);
    for w in calls.windows(2) {
        assert!(
            w[1].0 - w[0].0 >= Duration::from_millis(240),
            "progress more than 4 times a second"
        );
    }
    assert!(!calls.is_empty());

    let oi = mp4::read_info_path(&part, Detail::Keyframes).unwrap();
    assert_eq!(&oi.codec, b"av01");
    assert_eq!(oi.frames, si.frames);
    assert!(
        (oi.duration_100ns - si.duration_100ns).abs() <= FRAME_60,
        "duration {} vs {}",
        oi.duration_100ns,
        si.duration_100ns
    );
    println!("keys {:?}", oi.keyframes_100ns);
    assert_eq!(oi.keyframes_100ns.len(), 3, "a key every 2 s over 6 s");
    assert_eq!(oi.keyframes_100ns[0], 0);
    for w in oi.keyframes_100ns.windows(2) {
        assert!(
            (w[1] - w[0] - 20_000_000).abs() <= FRAME_60,
            "key gap {}",
            w[1] - w[0]
        );
    }

    let (st, ot) = (tracks(&src), tracks(&part));
    let (sa, oa) = (audio_of(&st), audio_of(&ot));
    assert_eq!(oa.len(), 1);
    assert_eq!(unit_hash(&src, sa[0]), unit_hash(&part, oa[0]));
    let (s_first, o_first) = (
        audio_sample_times(&src).unwrap()[0],
        audio_sample_times(&part).unwrap()[0],
    );
    assert!(
        (s_first - o_first).abs() <= AAC_FRAME,
        "audio starts at {o_first}, was {s_first}"
    );

    let video = ot.iter().find(|t| &t.handler == b"vide").unwrap();
    let mut f = File::open(&part).unwrap();
    for (i, s) in video.samples.iter().enumerate() {
        let mut b = [0u8; 1];
        f.seek(SeekFrom::Start(s.offset)).unwrap();
        f.read_exact(&mut b).unwrap();
        assert_ne!(
            (b[0] >> 3) & 0x0f,
            2,
            "sample {i} starts with a temporal delimiter"
        );
    }

    // Interleave: in file order, a switch of track never jumps more than 0.6 s.
    let mut all: Vec<(u64, f64, u32)> = ot
        .iter()
        .flat_map(|t| {
            t.samples
                .iter()
                .map(move |s| (s.offset, s.dts as f64 / t.timescale as f64, t.track_id))
        })
        .collect();
    all.sort_by_key(|s| s.0);
    for w in all.windows(2) {
        if w[0].2 != w[1].2 {
            assert!((w[0].1 - w[1].1).abs() <= 0.6, "{:?} then {:?}", w[0], w[1]);
        }
    }

    assert!(
        !tmp_seen && !tmp_of(&part).exists(),
        "Reserved mode wrote a temp mdat"
    );
    assert!(peak <= out_bytes, "peak {peak} over final {out_bytes}");
    assert_eq!(
        mp4::read_marker_path(&part),
        Some(marker_json(
            SourceCodec::from_fourcc(si.codec),
            src_bytes,
            32
        ))
    );
    assert!(probe_video(&part, 1000).unwrap().frames > 0);
    let boxes = top_level(&part);
    let (moov, mdat) = (
        boxes.iter().position(|b| b == b"moov").unwrap(),
        boxes.iter().position(|b| b == b"mdat").unwrap(),
    );
    assert!(moov < mdat, "{boxes:?}");
    match ffprobe(&part) {
        Some(s) => {
            println!("ffprobe: {s}");
            assert!(s.contains("codec_name=av1"), "{s}");
            assert!(s.contains("color_primaries=bt709"), "{s}");
        }
        None => println!("SKIP ffprobe: not on PATH"),
    }
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn cancel_cleans_up() {
    let _com = ComGuard::mta();
    let d = dir("cancel");
    let src = d.join("src.mp4");
    write_detail_fixture(&src, 640, 360, 60, 4, 1).unwrap();
    let part = d.join("src.shrink.mp4.part.mp4");
    let ctl = Control::default();
    let cancel = ctl.cancel.clone();
    let r = shrink_encode(
        &src,
        &part,
        32,
        threads(),
        u64::MAX,
        &ctl,
        &mut |done, _| {
            if done >= 10 {
                cancel.store(true, Ordering::SeqCst);
            }
        },
    );
    // The first progress call comes at frame 1; the next one, 250 ms on, is past 10.
    assert_eq!(r, Err("cancelled".into()));
    clean(&part);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn pause_holds() {
    let _com = ComGuard::mta();
    let d = dir("pause");
    let src = d.join("src.mp4");
    write_detail_fixture(&src, 640, 360, 60, 4, 1).unwrap();
    let part = d.join("src.shrink.mp4.part.mp4");
    let ctl = Control::default();
    let paused = ctl.paused.clone();
    let window: Arc<Mutex<Option<(Instant, Instant)>>> = Arc::default();
    let mut calls = Vec::new();
    let mut resumer = None;
    let stats = shrink_encode(
        &src,
        &part,
        32,
        threads(),
        u64::MAX,
        &ctl,
        &mut |done, _| {
            let now = Instant::now();
            calls.push(now);
            if done > 0 && resumer.is_none() {
                paused.store(true, Ordering::SeqCst);
                let (paused, window) = (paused.clone(), window.clone());
                resumer = Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    *window.lock().unwrap() = Some((now, Instant::now()));
                    paused.store(false, Ordering::SeqCst);
                }));
            }
        },
    )
    .unwrap();
    resumer.unwrap().join().unwrap();
    let (from, to) = window.lock().unwrap().unwrap();
    for &c in &calls {
        assert!(c <= from || c >= to, "progress during the pause");
    }
    assert!(calls.iter().any(|&c| c >= to), "progress after the pause");
    let si = mp4::read_info_path(&src, Detail::Summary).unwrap();
    let oi = mp4::read_info_path(&part, Detail::Summary).unwrap();
    assert_eq!(stats.frames, si.frames);
    assert_eq!(oi.frames, si.frames);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn too_big_aborts_early() {
    let _com = ComGuard::mta();
    let d = dir("big");
    let src = d.join("src.mp4");
    // 20 s: longer than SVT-AV1's pipeline (about 300 frames) plus the first 2 s keyframe
    // interval the projection waits for, as real clips are.
    write_detail_fixture(&src, 1280, 720, 60, 20, 1).unwrap();
    let total = mp4::read_info_path(&src, Detail::Summary).unwrap().frames;
    let part = d.join("src.shrink.mp4.part.mp4");
    let src_bytes = std::fs::metadata(&src).unwrap().len();
    // This fixture shrinks to about a quarter at CRF 32, so a bar of a tenth is a clip
    // well over the bar: by design it stops once the first keyframe interval (120 frames)
    // is out, with the pipeline's frames decoded on top.
    let cpu = process_cpu_ms();
    let at = Instant::now();
    let r = shrink_encode(
        &src,
        &part,
        32,
        threads(),
        src_bytes / 10,
        &Control::default(),
        &mut |_, _| {},
    );
    let (cpu, wall) = (process_cpu_ms() - cpu, at.elapsed().as_millis());
    println!("{total} frames: {r:?} after {wall} ms wall, {cpu} ms CPU");
    let e = r.unwrap_err();
    assert!(e.starts_with("too big"), "{e}");
    // "... (projected at frame <out> of <total>, <decoded> decoded)"
    let nums: Vec<u32> = e
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|s| s.parse().ok())
        .collect();
    let [_, out, of, decoded] = nums[..] else {
        panic!("not a projection stop: {e}");
    };
    assert_eq!(of, total);
    assert!((120..=180).contains(&out), "stopped at frame {out} out");
    // The pipeline's depth on top of that, measured about 300: under half the clip.
    assert!(decoded * 2 < total, "decoded {decoded} of {total}");
    clean(&part);
    let _ = std::fs::remove_dir_all(d);
}

/// CPU time of this process, user plus kernel, in ms.
fn process_cpu_ms() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the pseudo handle needs no closing and the out pointers are live locals.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }.unwrap();
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    (ft(k) + ft(u)) / 10_000
}

/// Copies `fixture` into `out` with the Task 6 writer, its audio starting `late_ms`
/// after the video. AV1 fixtures only.
fn delay_audio(fixture: &Path, out: &Path, late_ms: u64) {
    let t = tracks(fixture);
    let v = t.iter().find(|t| &t.handler == b"vide").unwrap();
    let a = audio_of(&t)[0];
    let info = mp4::read_info_path(fixture, Detail::Summary).unwrap();
    let mut w = Mp4Writer::create(out, MdatMode::Temp).unwrap();
    let vid = w.add_video(VideoTrack {
        width: info.width,
        height: info.height,
        timescale: v.timescale,
        av1c: v.av1c.clone().unwrap(),
        colour: v.colour,
        edits: Vec::new(),
    });
    let audio_ms =
        a.samples.iter().map(|s| s.duration as u64).sum::<u64>() * 1000 / a.timescale as u64;
    let aid = w.add_audio(AudioTrack {
        timescale: a.timescale,
        channels: 2,
        asc: a.asc.clone().unwrap(),
        avg_bitrate: 24_000 * 8,
        max_bitrate: 24_000 * 8,
        handler: a.name.clone(),
        edits: vec![
            Edit {
                segment_duration: late_ms,
                media_time: -1,
                rate: 1,
            },
            Edit {
                segment_duration: audio_ms,
                media_time: 0,
                rate: 1,
            },
        ],
        tkhd: None,
    });
    let mut f = File::open(fixture).unwrap();
    let mut read = |s: &mp4::SampleRef| {
        let mut b = vec![0u8; s.size as usize];
        f.seek(SeekFrom::Start(s.offset)).unwrap();
        f.read_exact(&mut b).unwrap();
        b
    };
    for s in &v.samples {
        let b = read(s);
        w.write(vid, s.dts, s.duration, s.key, &b).unwrap();
    }
    for s in &a.samples {
        let b = read(s);
        w.write(aid, s.dts, s.duration, s.key, &b).unwrap();
    }
    w.finish().unwrap();
}

#[test]
#[ignore = "media"]
fn late_audio_keeps_its_offset() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: the Task 6 writer takes AV1 and there is no AV1 encoder for the fixture");
        return;
    }
    let d = dir("late");
    let fixture = d.join("fixture.mp4");
    write_detail_fixture(&fixture, 640, 360, 60, 3, 1).unwrap();
    let src = d.join("late.mp4");
    delay_audio(&fixture, &src, 200);
    let part = d.join("late.shrink.mp4.part.mp4");
    shrink(&src, &part, 32);
    let (st, ot) = (tracks(&src), tracks(&part));
    // Both files come from the Task 6 writer, so both movie timescales are 1000.
    let (s, o) = (
        start_secs(audio_of(&st)[0], 1000),
        start_secs(audio_of(&ot)[0], 1000),
    );
    println!("audio starts at {s} s, now {o} s");
    assert!((s - 0.2).abs() < 0.002);
    assert!((o - s).abs() <= AAC_FRAME as f64 / 1e7, "{o} vs {s}");
    let (sm, om) = (
        audio_sample_times(&src).unwrap()[0],
        audio_sample_times(&part).unwrap()[0],
    );
    println!("MF audio starts at {sm}, now {om}");
    assert!((sm - om).abs() <= AAC_FRAME);
    assert_eq!(
        unit_hash(&src, audio_of(&st)[0]),
        unit_hash(&part, audio_of(&ot)[0])
    );
    let _ = std::fs::remove_dir_all(d);
}

#[test]
#[ignore = "media"]
fn multi_audio_tracks_survive() {
    let _com = ComGuard::mta();
    let d = dir("multi");
    let src = d.join("src.mp4");
    write_detail_fixture(&src, 640, 360, 30, 3, 3).unwrap();
    let part = d.join("src.shrink.mp4.part.mp4");
    shrink(&src, &part, 32);
    let (st, ot) = (tracks(&src), tracks(&part));
    let (sa, oa) = (audio_of(&st), audio_of(&ot));
    assert_eq!(oa.len(), 3);
    for (n, (s, o)) in sa.iter().zip(&oa).enumerate() {
        assert_eq!(s.name, o.name, "track {n} handler name");
        assert_eq!(s.tkhd_flags, o.tkhd_flags, "track {n} tkhd flags");
        assert_eq!(
            s.alternate_group, o.alternate_group,
            "track {n} alternate group"
        );
        assert_eq!(s.asc, o.asc, "track {n} AudioSpecificConfig");
        assert_eq!(unit_hash(&src, s), unit_hash(&part, o), "track {n} samples");
    }
    for n in 0..3u32 {
        let own = measure_tone_level_track(&part, fixture_track_hz(n), n).unwrap();
        let other = measure_tone_level_track(&part, fixture_track_hz((n + 1) % 3), n).unwrap();
        println!("track {n}: {own:.4} at its tone, {other:.4} at the next");
        assert!(own > 0.05 && own > other * 5.0, "track {n}");
    }
    let _ = std::fs::remove_dir_all(d);
}

/// Rewrites the flags and `alternate_group` of the last `tkhd` in the file in place.
fn set_last_tkhd(path: &Path, flags: u8, group: u16) {
    let mut b = std::fs::read(path).unwrap();
    let at = b
        .windows(4)
        .rposition(|w| w == b"tkhd")
        .expect("a tkhd box");
    let body = at + 4; // version and flags
    // Version and flags, the times, id, reserved and duration, 8 reserved, then layer.
    let off = if b[body] == 1 {
        4 + 32 + 8 + 2
    } else {
        4 + 20 + 8 + 2
    };
    b[body + 3] = flags;
    b[body + off..body + off + 2].copy_from_slice(&group.to_be_bytes());
    std::fs::write(path, b).unwrap();
}

/// A named 3-track AV1 clip shrinks with the same track count, order, names, flags
/// and group, and the verifier accepts it.
#[test]
#[ignore = "media"]
fn media_shrink_keeps_named_tracks() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1, so there is no AV1 fixture and nothing was exercised");
        return;
    }
    let d = dir("named");
    let src = d.join("src.mp4");
    write_detail_fixture_as(&src, 640, 360, 30, 3, 3, FixtureCodec::Av1).unwrap();
    let names = ["Mix", "Game", "Microphone"];
    let patch = TrackPatch {
        names: names.iter().map(|n| Some(n.to_string())).collect(),
        group_audio: true,
        colr: None,
    };
    patch_file(&src, &patch).unwrap();
    // The last track gets flags and a group the writer default never produces, so a
    // shrink that fell back to `tkhd: None` would fail the comparison below.
    set_last_tkhd(&src, 3, 2);
    let st = tracks(&src);
    assert_eq!(
        audio_of(&st)
            .iter()
            .map(|t| (t.name.as_str(), t.tkhd_flags, t.alternate_group))
            .collect::<Vec<_>>(),
        [("Mix", 3, 1), ("Game", 2, 1), ("Microphone", 3, 2)],
        "the fixture itself"
    );
    let part = d.join("src.shrink.mp4.part.mp4");
    shrink(&src, &part, 32);
    let ot = tracks(&part);
    let (sa, oa) = (audio_of(&st), audio_of(&ot));
    assert_eq!(oa.len(), 3);
    for (n, (s, o)) in sa.iter().zip(&oa).enumerate() {
        assert_eq!(s.name, o.name, "track {n} name");
        assert_eq!(s.tkhd_flags, o.tkhd_flags, "track {n} flags");
        assert_eq!(s.alternate_group, o.alternate_group, "track {n} group");
        assert_eq!(unit_hash(&src, s), unit_hash(&part, o), "track {n} samples");
    }
    let v = check_shrink(&src, &part, &Control::default(), &mut |_, _| {});
    println!("{v:?}");
    assert!(v.ok, "{:?}", v.reason);
    assert_eq!(v.audio_tracks, 3);
    let _ = std::fs::remove_dir_all(d);
}

/// Step 3 measurement, not a check: shrinks every `rec_cur_av1_q85_*` clip (except the
/// 120 s mix) in `DEJAVU_SHRINK_MEASURE` at CRF 32 and 26 and prints sizes and speed.
#[test]
#[ignore = "media"]
fn measure_shrink() {
    let Some(dir_in) = std::env::var_os("DEJAVU_SHRINK_MEASURE") else {
        println!("SKIP: set DEJAVU_SHRINK_MEASURE to a folder of recordings");
        return;
    };
    let _com = ComGuard::mta();
    let out = dir("measure");
    let mut clips: Vec<PathBuf> = std::fs::read_dir(&dir_in)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            n.starts_with("rec_cur_av1_q85_") && !n.contains("mix") && n.ends_with(".mp4")
        })
        .collect();
    clips.sort();
    println!("threads {} (SVT level of parallelism)", threads());
    for seg in &clips {
        // The spike's recordings are engine segments; a save remuxes them first.
        let clip = &out.join("clip.mp4");
        dejavu_win::remux::concat(std::slice::from_ref(seg), clip).unwrap();
        let src_bytes = std::fs::metadata(clip).unwrap().len();
        let info = mp4::read_info_path(clip, Detail::Summary).unwrap();
        for crf in [32u8, 26] {
            let part = out.join(format!("crf{crf}.part.mp4"));
            let s = shrink(clip, &part, crf);
            println!(
                "MEASURE {} {}x{} {:.2} s crf {crf}: {src_bytes} -> {} B = {:.1} % of the source, {:.1} fps",
                seg.file_name().unwrap().to_string_lossy(),
                info.width,
                info.height,
                info.duration_100ns as f64 / 1e7,
                s.bytes,
                s.bytes as f64 * 100.0 / src_bytes as f64,
                s.frames as f64 * 1000.0 / s.encode_ms.max(1) as f64
            );
            let _ = std::fs::remove_file(&part);
        }
        let _ = std::fs::remove_file(clip);
    }
    let _ = std::fs::remove_dir_all(out);
}

/// WGC delivers frames only when the screen changes: a small topmost window that keeps
/// moving (never activated) gives the test desktop something to compose.
struct Activity(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);

impl Activity {
    fn start() -> Activity {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
            SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
        };
        use windows::core::w;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        // SAFETY: the window is created, moved and destroyed on this one thread.
        let t = std::thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("dejavu contention activity"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut i = 0;
            while !flag.load(Ordering::SeqCst) {
                i = (i + 4) % 400;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    i,
                    i,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            let _ = DestroyWindow(hwnd);
        });
        Activity(stop, Some(t))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

/// Encoded frames and seconds spent encoding.
type EncodeCount = Arc<Mutex<(u64, f64)>>;

/// Real shrink workers (`dejavu-probe worker`: idle priority, low memory and I/O priority)
/// on one source, one after another until finished. Counts encoded frames and encode time.
struct Shrinker {
    stop: Arc<AtomicBool>,
    stats: EncodeCount,
    thread: Option<std::thread::JoinHandle<Vec<u32>>>,
}

impl Shrinker {
    fn start(src: &Path, part: &Path) -> Shrinker {
        use dejavu_core::job_proto::{Event, Phase, Request};
        use dejavu_win::worker::WorkerHandle;
        let stop = Arc::new(AtomicBool::new(false));
        let stats: EncodeCount = Arc::default();
        let (flag, sink) = (stop.clone(), stats.clone());
        let (src, part) = (src.to_path_buf(), part.to_path_buf());
        let thread = std::thread::spawn(move || {
            let mut pids = Vec::new();
            while !flag.load(Ordering::SeqCst) {
                let (tx, rx) = std::sync::mpsc::channel();
                let req = Request::Shrink {
                    src: src.clone(),
                    part: part.clone(),
                    threads: threads(),
                    min_free_bytes: 0,
                };
                let w = WorkerHandle::spawn(
                    Path::new(env!("CARGO_BIN_EXE_dejavu-probe")),
                    &["worker"],
                    &req,
                    Box::new(move |e| {
                        let _ = tx.send((Instant::now(), e));
                    }),
                )
                .expect("spawn the worker");
                pids.push(w.pid());
                let mut last: Option<(Instant, u32)> = None;
                loop {
                    if flag.load(Ordering::SeqCst) {
                        w.kill();
                        break;
                    }
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok((t, Event::Progress { phase, done, .. })) => {
                            if phase != Phase::Encode {
                                last = None;
                                continue;
                            }
                            if let Some((t0, d0)) = last
                                && done >= d0
                            {
                                let mut s = sink.lock().unwrap();
                                s.0 += u64::from(done - d0);
                                s.1 += (t - t0).as_secs_f64();
                            }
                            last = Some((t, done));
                        }
                        Ok((_, e)) if e.is_final() => break,
                        Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(_) => break,
                    }
                }
                assert!(
                    w.wait(Duration::from_secs(5)).is_some(),
                    "the worker lingered"
                );
                let _ = std::fs::remove_file(&part);
                let _ = std::fs::remove_file(tmp_of(&part));
            }
            pids
        });
        Shrinker {
            stop,
            stats,
            thread: Some(thread),
        }
    }

    fn fps(&self) -> f64 {
        let s = *self.stats.lock().unwrap();
        if s.1 > 0.0 { s.0 as f64 / s.1 } else { 0.0 }
    }

    fn reset(&self) {
        *self.stats.lock().unwrap() = (0, 0.0);
    }

    /// Kills the current worker and returns every worker's pid.
    fn finish(mut self) -> Vec<u32> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Shrinker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `frames_in_segment` after a 60 fps capture of the primary display for `d`.
fn capture_frames(out: &Path, d: Duration) -> u32 {
    use dejavu_win::engine::{CaptureEngine, CaptureFormat, EngineOptions, Target};
    let errors: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = errors.clone();
    let engine = CaptureEngine::new(
        Target::Monitor(dejavu_win::native::primary_monitor()),
        EngineOptions {
            fps: 60,
            quality: 85,
            duplicate: false,
            format: CaptureFormat::Sdr,
        },
        Arc::new(move |e| sink.lock().unwrap().push(e)),
    )
    .expect("a capture engine");
    engine.start(out).unwrap();
    std::thread::sleep(d);
    let n = engine.frames_in_segment();
    engine.stop();
    let errors = errors.lock().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    n
}

fn alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: the handle is closed before return.
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                running
            }
            Err(_) => false,
        }
    }
}

/// Review Focus 2: a 60 fps capture keeps >= 98 % of its frames while a shrink worker
/// re-encodes a 1080p60 clip, against a capture of the same length without one. Also
/// prints the worker's encode fps under capture against with no capture. That rate
/// counts frames fed to SVT-AV1, which first fills its pipeline (about 300 frames at
/// 1080p60, preset 4) far faster than it encodes; it is the encode rate only once the
/// pipeline is full (HANDOFF 3.10: the 8.2 fps once printed here was the fill). CPU and GPU
/// heavy: take the lock, and run in release:
/// `cargo test -p dejavu-win --test transcode --profile test-release --locked -- --ignored
/// --test-threads=1 capture_keeps_up_while_shrinking`.
#[test]
#[ignore = "desktop"]
fn capture_keeps_up_while_shrinking() {
    const CAPTURE: Duration = Duration::from_secs(60);
    const IDLE_SAMPLE: Duration = Duration::from_secs(20);
    let _com = ComGuard::mta();
    let d = dir("contention");
    let fixture = d.join("src.mp4");
    write_detail_fixture(&fixture, 1920, 1080, 60, 20, 1).expect("detail fixture");
    let part = d.join("src.part.mp4");

    // The worker on its own: its encode rate with no capture running.
    let shrinker = Shrinker::start(&fixture, &part);
    std::thread::sleep(Duration::from_secs(3));
    shrinker.reset();
    std::thread::sleep(IDLE_SAMPLE);
    let idle_fps = shrinker.fps();
    let mut pids = shrinker.finish();

    let activity = Activity::start();
    std::thread::sleep(Duration::from_millis(500));
    let base = capture_frames(&d.join("base.mp4"), CAPTURE);

    let shrinker = Shrinker::start(&fixture, &part);
    std::thread::sleep(Duration::from_secs(3));
    shrinker.reset();
    let with = capture_frames(&d.join("with.mp4"), CAPTURE);
    let busy_fps = shrinker.fps();
    pids.extend(shrinker.finish());
    drop(activity);

    let ratio = f64::from(with) / f64::from(base.max(1));
    println!(
        "CONTENTION capture {base} frames alone, {with} with a shrink running = {:.1} %; \
         worker encode {idle_fps:.1} fps without capture, {busy_fps:.1} fps under capture",
        ratio * 100.0
    );
    for pid in &pids {
        assert!(!alive(*pid), "worker {pid} outlived the test");
    }
    assert!(base > 0, "the baseline capture got no frames");
    assert!(
        idle_fps > 0.0 && busy_fps > 0.0,
        "the worker encoded nothing"
    );
    assert!(
        ratio >= 0.98,
        "the capture kept {:.1} % of its frames with a shrink running (bar 98 %)",
        ratio * 100.0
    );
    let _ = std::fs::remove_dir_all(&d);
}
