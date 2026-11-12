//! Probe modes for the stage 4 spikes and fixtures.
//!
//! `tracksspike <dir>`: spike A (several audio tracks in one MP4 through Media
//! Foundation). Writes its files into `<dir>` and prints one `Qn:` line per measured
//! answer. Every tone is written to a file, never played.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use dejavu_core::mp4;
use dejavu_core::mp4_tracks::{self, TrackPatch};
use dejavu_win::{mf, remux, testutil};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{HSTRING, Result};

const RATE: u32 = 48_000;
const EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
const ERROR: u32 = MF_SOURCE_READERF_ERROR.0 as u32;
const ALL: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const ANY: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;

/// Handles this module's probe commands.
pub fn run(args: &[String]) -> ExitCode {
    match (args.first().map(String::as_str), args.get(1)) {
        (Some("tracksspike"), Some(flag)) if flag == "--read" => {
            for f in &args[2..] {
                read_report(Path::new(f));
            }
            ExitCode::SUCCESS
        }
        (Some("tracksspike"), Some(dir)) => {
            let dir = PathBuf::from(dir);
            if let Err(e) = std::fs::create_dir_all(&dir) {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
            spike(&dir);
            ExitCode::SUCCESS
        }
        (Some("tone"), Some(hz)) => tone(hz, args.get(2), &args[3.min(args.len())..]),
        (Some("idle"), Some(ms)) => idle(ms),
        _ => {
            eprintln!(
                "usage: tracksspike <dir> | tone <hz> <ms> [dual] [long] [marked] [device <id>] [move <id> <ms>] [wait <ms>] [lead <ms>] | idle <ms>"
            );
            ExitCode::from(2)
        }
    }
}

/// `tone <hz> <ms> [dual] [long] [marked] [device <id>] [move <id> <ms>] [wait <ms>] [lead <ms>]`: plays a sine at `TONE_PEAK`
/// (`TONE_PEAK_DUAL` with `dual`) for `ms` (at most 3000, or 60 000 with `long`), printing `playing` first.
/// Plain, it plays through `PlaySoundW`. With `marked` the sine carries the marker of
/// `testutil::tone_sample` under the same peak, so a capture of it can be placed
/// against another one while it plays steadily; it renders through WASAPI then.
/// With `device` (an endpoint ID, or `default`)
/// it renders through WASAPI shared mode on that output; with `move` it moves to the
/// second output after that many ms, in one process, so a capture of this pid sees one
/// app change devices mid-segment. With `wait` it prints `playing` at once and starts
/// the sound that many ms later (at most 3000), so a capture can be running first. With
/// `lead` the stream starts at once and renders that many ms (at most 3000) of silence
/// before the sine, so the onset falls inside a running stream. `ms` counts from the
/// stream's start.
fn tone(hz: &str, ms: Option<&String>, rest: &[String]) -> ExitCode {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_SYNC};
    use windows::core::PCWSTR;
    let (Ok(hz), Some(Ok(ms))) = (hz.parse::<f64>(), ms.map(|m| m.parse::<u32>())) else {
        eprintln!("tone needs <hz> <ms>");
        return ExitCode::from(2);
    };
    let mut long = false;
    let mut dual = false;
    let mut marked = false;
    let mut device: Option<Option<String>> = None;
    let mut moved: Option<(String, u32)> = None;
    let mut wait = None;
    let mut lead = 0u64;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "dual" => dual = true,
            "long" => long = true,
            "marked" => marked = true,
            "device" if i + 1 < rest.len() => {
                i += 1;
                device = Some((rest[i] != "default").then(|| rest[i].clone()));
            }
            "move" if i + 2 < rest.len() => {
                let Ok(at) = rest[i + 2].parse::<u32>() else {
                    eprintln!("move needs <id> <ms>");
                    return ExitCode::from(2);
                };
                moved = Some((rest[i + 1].clone(), at));
                i += 2;
            }
            "wait" if i + 1 < rest.len() => {
                i += 1;
                let Ok(w) = rest[i].parse::<u64>() else {
                    eprintln!("wait needs <ms>");
                    return ExitCode::from(2);
                };
                wait = Some(w.min(3000));
            }
            "lead" if i + 1 < rest.len() => {
                i += 1;
                let Ok(l) = rest[i].parse::<u64>() else {
                    eprintln!("lead needs <ms>");
                    return ExitCode::from(2);
                };
                lead = l.min(3000);
            }
            other => {
                eprintln!("unknown tone option {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }
    let ms = ms.min(if long { 60_000 } else { 3000 });
    let peak = if dual {
        testutil::TONE_PEAK_DUAL
    } else {
        testutil::TONE_PEAK
    };
    if device.is_none() && moved.is_none() && wait.is_none() && lead == 0 && !marked {
        let wav = testutil::sine_wav(hz, peak, ms).into_boxed_slice();
        println!("playing");
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(wav.as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_SYNC,
            );
        }
        return ExitCode::SUCCESS;
    }
    let total = std::time::Duration::from_millis(ms as u64);
    let mut legs = Vec::new();
    match &moved {
        Some((to, at)) => {
            let at = std::time::Duration::from_millis((*at).min(ms) as u64);
            legs.push(testutil::SineLeg {
                device: device.flatten(),
                until: Some(at),
            });
            legs.push(testutil::SineLeg {
                device: Some(to.clone()),
                until: Some(total),
            });
        }
        None => legs.push(testutil::SineLeg {
            device: device.flatten(),
            until: Some(total),
        }),
    }
    let _com = dejavu_win::com::ComGuard::mta();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let say = || {
        use std::io::Write;
        println!("playing");
        let _ = std::io::stdout().flush();
    };
    if let Some(w) = wait {
        say();
        std::thread::sleep(std::time::Duration::from_millis(w));
    }
    let lead = std::time::Duration::from_millis(lead);
    let r = testutil::render_tone_legs(&legs, hz, peak, marked, lead, &stop, &mut || {
        if wait.is_none() {
            say();
        }
    });
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tone: {e}");
            ExitCode::from(1)
        }
    }
}

/// `idle <ms>`: no sound; prints `ready` and stays alive for `ms` (at most 60 000).
fn idle(ms: &str) -> ExitCode {
    let Ok(ms) = ms.parse::<u64>() else {
        eprintln!("idle needs <ms>");
        return ExitCode::from(2);
    };
    println!("ready");
    std::thread::sleep(std::time::Duration::from_millis(ms.min(60_000)));
    ExitCode::SUCCESS
}

/// `tracksspike --read <file>...`: what the MF source reader makes of a file: its
/// audio streams, the tone each holds and which ones it selects by default.
fn read_report(path: &Path) {
    let name = path.display();
    match reader_order(path) {
        Ok(o) => println!("read {name}: {} audio streams, tones {o:?}", o.len()),
        Err(e) => println!("read {name}: FAILED {e}"),
    }
    let selected = unsafe {
        MFCreateSourceReaderFromURL(&HSTRING::from(path), None).map(|r| {
            (0u32..)
                .map_while(|i| r.GetNativeMediaType(i, 0).ok().map(|t| (i, t)))
                .map(|(i, t)| {
                    let kind = match major(&t) {
                        GuidMajor::Video => "video",
                        GuidMajor::Audio => "audio",
                        GuidMajor::Other => "other",
                    };
                    (i, kind, r.GetStreamSelection(i).map(|b| b.as_bool()).ok())
                })
                .collect::<Vec<_>>()
        })
    };
    println!("read {name}: default selection (index, kind, selected) {selected:?}");
}

fn spike(dir: &Path) {
    let ffprobe = tool_on_path("ffprobe");
    let ffmpeg = tool_on_path("ffmpeg");
    println!("tools: ffprobe {ffprobe}, ffmpeg {ffmpeg}");
    q1_q3(dir, ffprobe);
    q3_native_name(dir);
    q4(dir, ffprobe);
    q5(dir, ffmpeg);
    q6(dir, ffmpeg);
    q7_q8(dir, ffprobe);
}

fn tool_on_path(name: &str) -> bool {
    Command::new(name).arg("-version").output().is_ok()
}

fn spec(frames: u32, fps: u32, w: u32, h: u32) -> testutil::FixtureSpec {
    testutil::FixtureSpec {
        width: w,
        height: h,
        frames,
        fps,
        luma: 100,
        fragmented: false,
        audio: true,
    }
}

fn fixture(
    path: &Path,
    frames: u32,
    fps: u32,
    tracks: u32,
    fragmented: bool,
) -> std::result::Result<(), String> {
    let mut s = spec(frames, fps, 320, 240);
    s.fragmented = fragmented;
    let extras = testutil::FixtureExtras {
        audio_tracks: tracks,
        ..Default::default()
    };
    testutil::write_fixture_ex(path, &s, &extras)
}

// ---------------------------------------------------------------- Q1, Q2, Q3, D-A6

fn q1_q3(dir: &Path, ffprobe: bool) {
    for fragmented in [false, true] {
        let kind = if fragmented { "fragmented" } else { "plain" };
        let path = dir.join(format!("six_{kind}.mp4"));
        let _ = std::fs::remove_file(&path);
        let t = std::time::Instant::now();
        match fixture(&path, 60, 30, 6, fragmented) {
            Ok(()) => println!(
                "Q1: {kind}: 1 video + 6 AAC: AddStream x7, BeginWriting, Finalize OK in {} ms, {} bytes",
                t.elapsed().as_millis(),
                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
            ),
            Err(e) => {
                println!("Q1: {kind}: 1 video + 6 AAC FAILED: {e}");
                continue;
            }
        }
        match reader_order(&path) {
            Ok(order) => println!(
                "Q1/Q2: {kind}: reader lists {} audio streams; reader audio stream k (native index order) holds AddStream track {:?}",
                order.len(),
                order
            ),
            Err(e) => println!("Q1/Q2: {kind}: reader failed: {e}"),
        }
        match mp4::read_tracks_path(&path) {
            Ok(traks) => {
                for (i, t) in traks.iter().enumerate() {
                    println!(
                        "Q3: {kind}: trak {i}: id {} handler {:?} hdlr name {:?} tkhd flags {} alternate_group {}",
                        t.track_id,
                        String::from_utf8_lossy(&t.handler),
                        t.name,
                        t.tkhd_flags,
                        t.alternate_group
                    );
                }
            }
            Err(e) => println!("Q3: {kind}: read_tracks: {e:?}"),
        }
        if ffprobe {
            print_ffprobe(&format!("Q2/Q3: {kind} ffprobe"), &path);
        }
    }
    for n in [8u32, 12, 16] {
        let path = dir.join(format!("many_{n}.mp4"));
        let _ = std::fs::remove_file(&path);
        let r = fixture(&path, 30, 30, n, true).and_then(|()| reader_order(&path));
        match r {
            Ok(order) => {
                let mut seen: Vec<_> = order.iter().flatten().copied().collect();
                seen.sort_unstable();
                let ok = seen == (0..n).collect::<Vec<_>>();
                println!(
                    "D-A6: fragmented, {n} AAC streams: written; reader sees {} audio, every track's tone found once: {ok}, reader order {order:?}",
                    order.len()
                )
            }
            Err(e) => println!("D-A6: fragmented, {n} AAC streams: FAILED: {e}"),
        }
    }
}

/// For each audio stream the source reader lists (native index order, reversed so the
/// result is in `trak` order when MF lists streams in reverse), the fixture track whose
/// tone it carries. Printed raw: the index into the reader's own audio list.
fn reader_order(path: &Path) -> std::result::Result<Vec<Option<u32>>, String> {
    let indices = unsafe { audio_indices(path) }.map_err(|e| e.message())?;
    let mut out = Vec::new();
    for &i in &indices {
        let (rate, ch, chunks) = unsafe { decode(path, i) }.map_err(|e| e.message())?;
        let mono = mono(&chunks, ch);
        let best = (0..16u32)
            .map(|t| (t, goertzel(&mono, rate, testutil::fixture_track_hz(t))))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        out.push(best.filter(|b| b.1 > 0.05).map(|b| b.0));
    }
    // Reader native index order; the printed list says what each holds.
    Ok(out)
}

// ---------------------------------------------------------------- Q3 native name

fn q3_native_name(dir: &Path) {
    let path = dir.join("named_native.mp4");
    let _ = std::fs::remove_file(&path);
    let r = unsafe { write_named(&path) };
    match r
        .map_err(|e| e.message())
        .and_then(|()| mp4::read_tracks_path(&path).map_err(|e| format!("{e:?}")))
    {
        Ok(traks) => println!(
            "Q3: MF_SD_STREAM_NAME on the AddStream type: hdlr names {:?}",
            traks.iter().map(|t| t.name.clone()).collect::<Vec<_>>()
        ),
        Err(e) => println!("Q3: MF_SD_STREAM_NAME variant failed: {e}"),
    }
}

unsafe fn write_named(path: &Path) -> Result<()> {
    let attrs = mf::sink_writer_attrs(false, None, false);
    let w = unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)? };
    let mut streams = Vec::new();
    for name in ["Mix", "Game"] {
        let aac = mf::create_audio_type(&MFAudioFormat_AAC, RATE, 2, 16, 24_000, 0)?;
        unsafe {
            aac.SetString(&MF_SD_STREAM_NAME, &HSTRING::from(name))?;
            let s = w.AddStream(&aac)?;
            let pcm = mf::create_audio_type(&MFAudioFormat_PCM, RATE, 2, 16, RATE * 4, 4)?;
            pcm.SetString(&MF_SD_STREAM_NAME, &HSTRING::from(name))?;
            w.SetInputMediaType(s, &pcm, None)?;
            streams.push(s);
        }
    }
    unsafe { w.BeginWriting()? };
    for k in 0..10i64 {
        for &s in &streams {
            mf::write_pcm(&w, s, None, 19_200, k * 1_000_000, 1_000_000)?;
        }
    }
    unsafe { w.Finalize() }
}

// ---------------------------------------------------------------- Q4

fn q4(dir: &Path, ffprobe: bool) {
    let src = dir.join("six_plain.mp4");
    let path = dir.join("six_patched.mp4");
    if std::fs::copy(&src, &path).is_err() {
        println!("Q4: no six_plain.mp4 to patch");
        return;
    }
    let names = ["Mix", "Game", "Microphone", "Discord", "Chat", "Wave"];
    let patch = TrackPatch {
        names: names.iter().map(|n| Some(n.to_string())).collect(),
        group_audio: true,
        colr: None,
    };
    match mp4_tracks::patch_file(&path, &patch) {
        Ok(()) => println!("Q4: patch_file OK"),
        Err(e) => {
            println!("Q4: patch_file FAILED: {e}");
            return;
        }
    }
    match mp4::read_tracks_path(&path) {
        Ok(traks) => {
            for t in traks.iter().filter(|t| &t.handler == b"soun") {
                println!(
                    "Q4: patched trak id {} name {:?} flags {} group {}",
                    t.track_id, t.name, t.tkhd_flags, t.alternate_group
                );
            }
        }
        Err(e) => println!("Q4: read_tracks after patch: {e:?}"),
    }
    match reader_order(&path) {
        Ok(o) => println!(
            "Q4: MF reader after patch: {} audio streams, {:?}",
            o.len(),
            o
        ),
        Err(e) => println!("Q4: MF reader after patch FAILED: {e}"),
    }
    if ffprobe {
        print_ffprobe("Q4: ffprobe patched", &path);
    }
}

fn print_ffprobe(tag: &str, path: &Path) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=index,codec_type,codec_name,r_frame_rate,duration:stream_tags=handler_name:stream_disposition=default",
            "-of",
            "compact=p=0",
        ])
        .arg(path)
        .output();
    match out {
        Ok(o) => {
            for l in String::from_utf8_lossy(&o.stdout).lines() {
                println!("{tag}: {l}");
            }
            for l in String::from_utf8_lossy(&o.stderr).lines() {
                println!("{tag}: stderr: {l}");
            }
        }
        Err(e) => println!("{tag}: {e}"),
    }
}

// ---------------------------------------------------------------- Q5 gaps

/// File A (2 s, one audio track at 440 Hz) then file B (2 s, tracks 440 and 660 Hz)
/// into one clip declaring both of B's tracks; track 1 has nothing in A's 2 s. The
/// variants: write nothing there, send a stream tick at 0, or write silent filler.
fn q5(dir: &Path, ffmpeg: bool) {
    let a = dir.join("gap_a.mp4");
    let b = dir.join("gap_b.mp4");
    if let Err(e) = fixture(&a, 60, 30, 1, true).and_then(|()| fixture(&b, 60, 30, 2, true)) {
        println!("Q5: fixtures FAILED: {e}");
        return;
    }
    let payload = mf::silent_aac_payload().ok();
    for variant in ["nothing", "tick", "filler"] {
        let out = dir.join(format!("gap_{variant}.mp4"));
        let _ = std::fs::remove_file(&out);
        let r = unsafe { concat_gap(&a, &b, &out, variant, payload.as_deref()) };
        if let Err(e) = r {
            println!("Q5: {variant}: write FAILED: {}", e.message());
            continue;
        }
        let traks = mp4::read_tracks_path(&out).ok().unwrap_or_default();
        let soun: Vec<_> = traks.iter().filter(|t| &t.handler == b"soun").collect();
        let edits: Vec<_> = soun.iter().map(|t| t.edits.clone()).collect();
        let first: Vec<_> = soun
            .iter()
            .map(|t| t.samples.first().map(|s| s.dts))
            .collect();
        println!(
            "Q5: {variant}: audio traks {}, edit lists per trak {edits:?}, first sample dts per trak {first:?}",
            soun.len()
        );
        match unsafe { audio_indices(&out) } {
            Ok(idx) if idx.len() == 2 => {
                // The reader lists streams in reverse trak order: trak 1 is idx[0].
                for (label, i) in [("trak 1 (660 Hz)", idx[0]), ("trak 0 (440 Hz)", idx[1])] {
                    match unsafe { decode(&out, i) } {
                        Ok((rate, ch, chunks)) => {
                            let start = chunks.first().map(|c| c.0);
                            let end = chunks.last().map(|c| {
                                c.0 + c.1.len() as i64 / ch as i64 * 10_000_000 / rate as i64
                            });
                            println!(
                                "Q5: {variant}: MF reader {label}: first decoded time {start:?}, end {end:?}, tone onset {:?} (100 ns; expected 20000000 for trak 1)",
                                onset(&chunks, rate, ch)
                            );
                        }
                        Err(e) => println!("Q5: {variant}: decode {label} FAILED: {}", e.message()),
                    }
                }
            }
            Ok(idx) => println!("Q5: {variant}: reader sees {} audio streams", idx.len()),
            Err(e) => println!("Q5: {variant}: reader FAILED: {}", e.message()),
        }
        if ffmpeg {
            let (pcm, err) = ffmpeg_pcm(&out, 1);
            let on = pcm
                .chunks(480)
                .position(|w| w.iter().any(|v| v.unsigned_abs() > 2000))
                .map(|k| k as i64 * 100_000);
            println!(
                "Q5: {variant}: ffmpeg a:1 decoded {} ms, onset {on:?} (100 ns), errors {:?}",
                pcm.len() / 48,
                err.trim()
            );
        }
    }
}

unsafe fn concat_gap(
    a: &Path,
    b: &Path,
    out: &Path,
    variant: &str,
    payload: Option<&[u8]>,
) -> Result<()> {
    unsafe {
        let ra = MFCreateSourceReaderFromURL(&HSTRING::from(a), None)?;
        let rb = MFCreateSourceReaderFromURL(&HSTRING::from(b), None)?;
        let attrs = mf::sink_writer_attrs(false, None, false);
        let w = MFCreateSinkWriterFromURL(&HSTRING::from(out), None, &attrs)?;
        let types: Vec<(u32, IMFMediaType)> = (0u32..)
            .map_while(|i| rb.GetNativeMediaType(i, 0).ok().map(|t| (i, t)))
            .collect();
        let video = types
            .iter()
            .find(|(_, t)| t.GetMajorType().ok() == Some(MFMediaType_Video))
            .map(|(i, _)| *i)
            .ok_or(windows::core::Error::from(MF_E_INVALIDSTREAMNUMBER))?;
        let audio_b: Vec<u32> = types
            .iter()
            .filter(|(_, t)| t.GetMajorType().ok() == Some(MFMediaType_Audio))
            .map(|(i, _)| *i)
            .rev()
            .collect();
        let add = |t: &IMFMediaType| -> Result<u32> {
            let s = w.AddStream(t)?;
            w.SetInputMediaType(s, t, None)?;
            Ok(s)
        };
        let vo = add(&types[video as usize].1)?;
        let a0 = add(&types[audio_b[0] as usize].1)?;
        let a1 = add(&types[audio_b[1] as usize].1)?;
        w.BeginWriting()?;
        if variant == "tick" {
            w.SendStreamTick(a1, 0)?;
        }
        let a_types: Vec<(u32, GuidMajor)> = (0u32..)
            .map_while(|i| ra.GetNativeMediaType(i, 0).ok().map(|t| (i, major(&t))))
            .collect();
        let map_a: Vec<(u32, u32)> = a_types
            .iter()
            .filter_map(|&(i, m)| match m {
                GuidMajor::Video => Some((i, vo)),
                GuidMajor::Audio => Some((i, a0)),
                GuidMajor::Other => None,
            })
            .collect();
        copy(&ra, &w, &map_a, 0)?;
        if variant == "filler" {
            let p = payload.ok_or(windows::core::Error::from(MF_E_INVALIDREQUEST))?;
            let t = |k: i64| k * 1024 * 10_000_000 / RATE as i64;
            let mut k = 0;
            while t(k) < 20_000_000 {
                write_bytes(&w, a1, p, t(k), t(k + 1) - t(k))?;
                k += 1;
            }
        }
        let map_b = vec![(video, vo), (audio_b[0], a0), (audio_b[1], a1)];
        copy(&rb, &w, &map_b, 20_000_000)?;
        w.Finalize()
    }
}

#[derive(Clone, Copy)]
enum GuidMajor {
    Video,
    Audio,
    Other,
}

fn major(t: &IMFMediaType) -> GuidMajor {
    match unsafe { t.GetMajorType() } {
        Ok(g) if g == MFMediaType_Video => GuidMajor::Video,
        Ok(g) if g == MFMediaType_Audio => GuidMajor::Audio,
        _ => GuidMajor::Other,
    }
}

unsafe fn copy(
    r: &IMFSourceReader,
    w: &IMFSinkWriter,
    map: &[(u32, u32)],
    offset: i64,
) -> Result<()> {
    unsafe {
        r.SetStreamSelection(ALL, false)?;
        for &(i, _) in map {
            r.SetStreamSelection(i, true)?;
        }
        let mut ended = 0;
        while ended < map.len() {
            let (mut idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
            let mut s = None;
            r.ReadSample(
                ANY,
                0,
                Some(&mut idx),
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut s),
            )?;
            if flags & ERROR != 0 {
                return Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_FAIL,
                ));
            }
            if flags & EOS != 0 {
                ended += 1;
            }
            if let (Some(s), Some(&(_, o))) = (s, map.iter().find(|m| m.0 == idx)) {
                s.SetSampleTime(ts + offset)?;
                w.WriteSample(o, &s)?;
            }
        }
        Ok(())
    }
}

unsafe fn write_bytes(
    w: &IMFSinkWriter,
    stream: u32,
    bytes: &[u8],
    time: i64,
    dur: i64,
) -> Result<()> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut dest = std::ptr::null_mut();
        buffer.Lock(&mut dest, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buffer)?;
        s.SetSampleTime(time)?;
        s.SetSampleDuration(dur)?;
        w.WriteSample(stream, &s)
    }
}

// ---------------------------------------------------------------- Q6 silent AAC

fn q6(dir: &Path, ffmpeg: bool) {
    let payload = match mf::silent_aac_payload() {
        Ok(p) => p,
        Err(e) => {
            println!("Q6: silent_aac_payload FAILED: {e}");
            return;
        }
    };
    let hex: String = payload.iter().map(|b| format!("{b:02x}")).collect();
    println!("Q6: silent payload {} bytes: {hex}", payload.len());
    let reference = dir.join("six_plain.mp4");
    let asc_fixture = mp4::read_tracks_path(&reference)
        .ok()
        .and_then(|t| t.into_iter().find(|t| &t.handler == b"soun"))
        .and_then(|t| t.asc);
    println!("Q6: fixture (sink writer, stage 1 format) esds ASC {asc_fixture:02x?}");
    match unsafe { encoder_asc() } {
        Ok(asc) => println!(
            "Q6: AAC encoder MFT output type ASC {asc:02x?}; identical to the fixture's: {}",
            Some(&asc) == asc_fixture.as_ref()
        ),
        Err(e) => println!("Q6: encoder ASC FAILED: {}", e.message()),
    }
    // A recorded buffer segment, read only, when one exists on this PC.
    if let Some(buf) =
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("DejaVu").join("buffer"))
        && let Ok(rd) = std::fs::read_dir(&buf)
    {
        let mut auds: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    (n.starts_with("aud_") || n.starts_with("seg_")) && n.ends_with(".mp4")
                })
            })
            .collect();
        auds.sort();
        match auds.first() {
            Some(p) => {
                let asc = mp4::read_tracks_path(p)
                    .ok()
                    .and_then(|t| t.into_iter().find(|t| &t.handler == b"soun"))
                    .and_then(|t| t.asc);
                println!(
                    "Q6: recorded segment {} ASC {asc:02x?}; identical to the fixture's: {}",
                    p.file_name()
                        .map(|n| n.to_string_lossy())
                        .unwrap_or_default(),
                    asc.is_some() && asc == asc_fixture
                );
            }
            None => println!("Q6: no recorded aud_/seg_ segment in the buffer folder to compare"),
        }
    }
    let silent = dir.join("silent_50.mp4");
    let _ = std::fs::remove_file(&silent);
    match unsafe { write_silent(&reference, &silent, &payload, 50) } {
        Ok(()) => println!("Q6: 50 filler frames written (passthrough, fixture's AAC type)"),
        Err(e) => {
            println!("Q6: write filler FAILED: {}", e.message());
            return;
        }
    }
    match mf::measure_audio_level(&silent) {
        Ok(l) => println!("Q6: MF decode mean level {l:e} (0 = digital silence)"),
        Err(e) => println!("Q6: MF decode FAILED: {e}"),
    }
    if let Ok(idx) = unsafe { audio_indices(&silent) }
        && let Some(&i) = idx.first()
        && let Ok((rate, ch, chunks)) = unsafe { decode(&silent, i) }
    {
        let peak = chunks
            .iter()
            .flat_map(|c| c.1.iter())
            .map(|v| v.unsigned_abs())
            .max();
        let n: usize = chunks.iter().map(|c| c.1.len()).sum();
        println!(
            "Q6: MF decode: {} ms at {rate} Hz x {ch}, peak sample {peak:?}",
            n as u64 / ch as u64 * 1000 / rate as u64
        );
    }
    if ffmpeg {
        let (pcm, err) = ffmpeg_pcm(&silent, 0);
        let peak = pcm.iter().map(|v| v.unsigned_abs()).max();
        println!(
            "Q6: ffmpeg decode: {} ms, peak sample {peak:?}, errors {:?}",
            pcm.len() / 48,
            err.trim()
        );
    }
}

/// The `AudioSpecificConfig` the AAC encoder MFT reports for the stage 1 format: the
/// output type's `MF_MT_USER_DATA` after its 12-byte `HEAACWAVEINFO` tail.
unsafe fn encoder_asc() -> Result<Vec<u8>> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    unsafe {
        mf::ensure_started()?;
        let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
        let pcm = mf::create_audio_type(&MFAudioFormat_PCM, RATE, 2, 16, RATE * 4, 4)?;
        let aac = mf::create_audio_type(&MFAudioFormat_AAC, RATE, 2, 16, 24_000, 0)?;
        mft.SetInputType(0, &pcm, 0)?;
        mft.SetOutputType(0, &aac, 0)?;
        let t = mft.GetOutputCurrentType(0)?;
        let n = t.GetBlobSize(&MF_MT_USER_DATA)?;
        let mut blob = vec![0u8; n as usize];
        t.GetBlob(&MF_MT_USER_DATA, &mut blob, None)?;
        Ok(blob.get(12..).unwrap_or_default().to_vec())
    }
}

/// An audio-only MP4 of `n` copies of `payload`, declared with `reference`'s native
/// AAC type, at `k x 1024 x 10^7 / 48000`.
unsafe fn write_silent(reference: &Path, out: &Path, payload: &[u8], n: i64) -> Result<()> {
    unsafe {
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(reference), None)?;
        let t = (0u32..)
            .map_while(|i| r.GetNativeMediaType(i, 0).ok())
            .find(|t| matches!(major(t), GuidMajor::Audio))
            .ok_or(windows::core::Error::from(MF_E_INVALIDSTREAMNUMBER))?;
        let attrs = mf::sink_writer_attrs(false, None, false);
        let w = MFCreateSinkWriterFromURL(&HSTRING::from(out), None, &attrs)?;
        let s = w.AddStream(&t)?;
        w.SetInputMediaType(s, &t, None)?;
        w.BeginWriting()?;
        let at = |k: i64| k * 1024 * 10_000_000 / RATE as i64;
        for k in 0..n {
            write_bytes(&w, s, payload, at(k), at(k + 1) - at(k))?;
        }
        w.Finalize()
    }
}

// ---------------------------------------------------------------- Q7, Q8

fn q7_q8(dir: &Path, ffprobe: bool) {
    for codec in [testutil::FixtureCodec::H264, testutil::FixtureCodec::Av1] {
        let name = format!("{codec:?}").to_lowercase();
        let f60 = dir.join(format!("fps60_{name}.mp4"));
        let f120 = dir.join(format!("fps120_{name}.mp4"));
        let out = dir.join(format!("fps_mixed_{name}.mp4"));
        let _ = std::fs::remove_file(&out);
        let make = |p: &Path, fps: u32| {
            let mut s = spec(fps, fps, 640, 360);
            s.fragmented = true;
            let extras = testutil::FixtureExtras {
                gop: Some(fps),
                codec,
                ..Default::default()
            };
            testutil::write_fixture_ex(p, &s, &extras)
        };
        if let Err(e) = make(&f60, 60).and_then(|()| make(&f120, 120)) {
            println!("Q7: {name}: fixtures FAILED: {e}");
            continue;
        }
        if let Err(e) = remux::concat(&[f60.clone(), f120.clone()], &out) {
            println!("Q7: {name}: concat FAILED: {e}");
            continue;
        }
        match mp4::read_frame_times_path(&out) {
            Ok(times) => {
                let deltas: Vec<i64> = times.windows(2).map(|w| w[1] - w[0]).collect();
                let first: Vec<i64> = deltas.iter().take(59).copied().collect();
                let second: Vec<i64> = deltas.iter().skip(60).copied().collect();
                let span = |v: &[i64]| (v.iter().min().copied(), v.iter().max().copied());
                println!(
                    "Q7: {name}: concat OK: {} frames (expected 180), increasing {}, 60 fps part deltas {:?}, seam delta {:?}, 120 fps part deltas {:?}, last time {:?}",
                    times.len(),
                    deltas.iter().all(|&d| d > 0),
                    span(&first),
                    deltas.get(59),
                    span(&second),
                    times.last()
                );
            }
            Err(e) => println!("Q7: {name}: read_frame_times: {e:?}"),
        }
        match mf::probe_video(&out, 100_000) {
            Ok(p) => println!(
                "Q7: {name}: MF decode {} frames, last time {}, luma {:.1}",
                p.frames, p.duration_100ns, p.luma
            ),
            Err(e) => println!("Q7: {name}: MF decode FAILED: {e}"),
        }
        if ffprobe {
            let o = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-count_frames",
                    "-show_entries",
                    "stream=nb_read_frames,r_frame_rate,avg_frame_rate",
                    "-of",
                    "compact=p=0",
                ])
                .arg(&out)
                .output();
            if let Ok(o) = o {
                println!(
                    "Q7: {name}: ffprobe {} {}",
                    String::from_utf8_lossy(&o.stdout).trim(),
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
        }
        println!(
            "Q8: {name}: concat output top-level boxes {:?}",
            top_boxes(&out)
        );
    }
}

fn top_boxes(path: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return vec![];
    };
    let (mut at, mut out) = (0usize, Vec::new());
    while at + 8 <= bytes.len() {
        let mut size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as u64;
        let kind = String::from_utf8_lossy(&bytes[at + 4..at + 8]).to_string();
        if size == 1 && at + 16 <= bytes.len() {
            size = u64::from_be_bytes(bytes[at + 8..at + 16].try_into().unwrap_or_default());
        }
        out.push(kind);
        if size < 8 {
            break;
        }
        at += size as usize;
    }
    out
}

// ---------------------------------------------------------------- readers

/// The source reader's audio stream indices in native index order.
unsafe fn audio_indices(path: &Path) -> Result<Vec<u32>> {
    mf::ensure_started()?;
    unsafe {
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
        Ok((0u32..)
            .map_while(|i| r.GetNativeMediaType(i, 0).ok().map(|t| (i, t)))
            .filter(|(_, t)| matches!(major(t), GuidMajor::Audio))
            .map(|(i, _)| i)
            .collect())
    }
}

/// Decodes one reader stream to 16-bit PCM: `(rate, channels, [(sample time, pcm)])`.
#[allow(clippy::type_complexity)]
unsafe fn decode(path: &Path, index: u32) -> Result<(u32, u32, Vec<(i64, Vec<i16>)>)> {
    unsafe {
        let r = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
        r.SetStreamSelection(ALL, false)?;
        r.SetStreamSelection(index, true)?;
        let pcm = mf::create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        r.SetCurrentMediaType(index, None, &pcm)?;
        let t = r.GetCurrentMediaType(index)?;
        let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
        let ch = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1);
        let mut out = Vec::new();
        loop {
            let (mut idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
            let mut s: Option<IMFSample> = None;
            r.ReadSample(
                index,
                0,
                Some(&mut idx),
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut s),
            )?;
            if flags & ERROR != 0 {
                return Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_FAIL,
                ));
            }
            if let Some(s) = s {
                let b = s.ConvertToContiguousBuffer()?;
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                b.Lock(&mut p, None, Some(&mut len))?;
                let bytes = std::slice::from_raw_parts(p, len as usize);
                let v = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c))
                    .collect();
                b.Unlock()?;
                out.push((ts, v));
            }
            if flags & EOS != 0 {
                return Ok((rate, ch, out));
            }
        }
    }
}

fn mono(chunks: &[(i64, Vec<i16>)], ch: u32) -> Vec<f64> {
    chunks
        .iter()
        .flat_map(|c| c.1.chunks_exact(ch as usize))
        .map(|f| f.iter().map(|&v| v as f64).sum::<f64>() / ch as f64 / 32768.0)
        .collect()
}

/// Amplitude (0..1) of `hz` over the whole signal.
fn goertzel(x: &[f64], rate: u32, hz: f64) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let coeff = 2.0 * (std::f64::consts::TAU * hz / rate as f64).cos();
    let (mut s1, mut s2) = (0.0, 0.0);
    for &v in x {
        let s0 = v + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    2.0 * (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / x.len() as f64
}

/// The time (100 ns) of the first 10 ms window whose peak is over half the fixture
/// tone's (8000), from each decoded sample's own time.
fn onset(chunks: &[(i64, Vec<i16>)], rate: u32, ch: u32) -> Option<i64> {
    let win = (rate / 100 * ch) as usize;
    for (ts, pcm) in chunks {
        for (k, w) in pcm.chunks(win).enumerate() {
            if w.iter().any(|v| v.unsigned_abs() > 4000) {
                return Some(ts + k as i64 * 100_000);
            }
        }
    }
    None
}

/// `ffmpeg` decode of audio stream `k` (`0:a:k`) to 48 kHz mono s16: the samples and
/// whatever ffmpeg printed at `-v error`.
fn ffmpeg_pcm(path: &Path, k: u32) -> (Vec<i16>, String) {
    let o = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            &format!("0:a:{k}"),
            "-f",
            "s16le",
            "-ac",
            "1",
            "-ar",
            "48000",
            "-",
        ])
        .output();
    match o {
        Ok(o) => (
            o.stdout
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .collect(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        ),
        Err(e) => (vec![], e.to_string()),
    }
}
