//! The SVT-AV1 shrink encode. CPU heavy: take the GPU lock and run with
//! `cargo test -p dejavu-win --test transcode --release --locked -- --ignored --test-threads=1`.

use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dejavu_core::mp4::{self, Detail, Edit, TrackTable};
use dejavu_core::mp4_write::{AudioTrack, MdatMode, Mp4Writer, VideoTrack};
use dejavu_core::size_policy::{SourceCodec, encode_threads, marker_json};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::av1_available;
use dejavu_win::mf::{audio_sample_times, measure_tone_level_track, probe_video};
use dejavu_win::testutil::{fixture_track_hz, write_detail_fixture};
use dejavu_win::transcode::{Control, EncodeStats, shrink_encode};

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
    write_detail_fixture(&src, 1280, 720, 60, 4, 1).unwrap();
    let part = d.join("src.shrink.mp4.part.mp4");
    let src_bytes = std::fs::metadata(&src).unwrap().len();
    // 5 %, not the plan's 10 %: this fixture shrinks to about 26 % at CRF 32, so 10 % is
    // reached at 38 % of the output and, with the encoder's ~45 frames in flight, at
    // 57 % of the frames fed.
    let mut last = (0, 0);
    let r = shrink_encode(
        &src,
        &part,
        32,
        threads(),
        src_bytes / 20,
        &Control::default(),
        &mut |done, total| {
            last = (done, total);
        },
    );
    println!("stopped near frame {} of {}: {r:?}", last.0, last.1);
    let e = r.unwrap_err();
    assert!(e.starts_with("too big"), "{e}");
    assert!(last.0 * 2 < last.1, "stopped at {} of {}", last.0, last.1);
    clean(&part);
    let _ = std::fs::remove_dir_all(d);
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

/// Step 4: the two Discord playback samples in `D:\Temp\dejavu-s3-discord` (only with
/// `DEJAVU_DISCORD_SAMPLES=1`): a 30 s 1080p60 detail fixture through `SvtEncoder` at
/// VBR 1800 kbit/s muxed by `Mp4Writer` with its AAC track, and an ffmpeg control.
#[test]
#[ignore = "media"]
fn discord_samples() {
    use dejavu_core::mp4_write::av1c_from_sequence_header;
    use dejavu_win::frames::{FrameSource, FrameSpec};
    use dejavu_win::svt::{BT709_LIMITED, Rc, SvtEncoder, SvtParams};
    if std::env::var_os("DEJAVU_DISCORD_SAMPLES").is_none() {
        println!("SKIP: set DEJAVU_DISCORD_SAMPLES=1 to write the samples");
        return;
    }
    let _com = ComGuard::mta();
    let d = PathBuf::from(r"D:\Temp\dejavu-s3-discord");
    std::fs::create_dir_all(&d).unwrap();
    let src = d.join("source_detail_1080p60_30s.mp4");
    if !src.exists() {
        write_detail_fixture(&src, 1920, 1080, 60, 30, 1).unwrap();
    }
    let t = tracks(&src);
    let a = audio_of(&t)[0].clone();
    let rung = dejavu_core::size_policy::RUNGS[0];
    let mut frames = FrameSource::open(&src, FrameSpec::default()).unwrap();
    let (w, h) = frames.size();
    let mut enc = SvtEncoder::new(&SvtParams {
        width: w,
        height: h,
        fps_num: 60,
        fps_den: 1,
        preset: rung.preset,
        rc: Rc::Vbr { kbps: 1800 },
        keyint_frames: 120,
        threads: threads(),
        colour: BT709_LIMITED,
    })
    .unwrap();
    let out = d.join("dejavu_svt_vbr1800.mp4");
    let mut wr = Mp4Writer::create(&out, MdatMode::Temp).unwrap();
    let vid = wr.add_video(VideoTrack {
        width: w,
        height: h,
        timescale: 90_000,
        av1c: av1c_from_sequence_header(enc.sequence_header()).unwrap(),
        colour: Some(BT709_LIMITED),
        edits: Vec::new(),
    });
    let aid = wr.add_audio(AudioTrack {
        timescale: a.timescale,
        channels: 2,
        asc: a.asc.clone().unwrap(),
        avg_bitrate: 192_000,
        max_bitrate: 192_000,
        handler: a.name.clone(),
        edits: Vec::new(),
        tkhd: None,
    });
    let mut f = File::open(&src).unwrap();
    let mut next_audio = 0usize;
    let mut packets = Vec::new();
    while let Some(fr) = frames.next().unwrap() {
        packets.extend(enc.send(&fr).unwrap());
    }
    packets.extend(enc.finish().unwrap());
    for (i, p) in packets.iter().enumerate() {
        let ticks = (p.pts * 9 + 500) / 1000;
        wr.write(vid, ticks, 1500, p.key, &p.data).unwrap();
        let limit = (i as f64 + 1.0) / 60.0 + 0.5;
        while let Some(s) = a.samples.get(next_audio) {
            if s.dts as f64 / a.timescale as f64 > limit && i + 1 < packets.len() {
                break;
            }
            let mut b = vec![0u8; s.size as usize];
            f.seek(SeekFrom::Start(s.offset)).unwrap();
            f.read_exact(&mut b).unwrap();
            wr.write(aid, s.dts, s.duration, s.key, &b).unwrap();
            next_audio += 1;
        }
    }
    let bytes = wr.finish().unwrap();
    println!("SAMPLE {}: {bytes} B", out.display());
    let control = d.join("ffmpeg_libsvtav1_1800k.mp4");
    let st = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(&src)
        .args([
            "-c:v",
            "libsvtav1",
            "-b:v",
            "1800k",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
        ])
        .arg(&control)
        .status();
    match st {
        Ok(s) if s.success() => println!(
            "SAMPLE {}: {} B",
            control.display(),
            std::fs::metadata(&control).unwrap().len()
        ),
        other => println!("SKIP ffmpeg control: {other:?}"),
    }
}
