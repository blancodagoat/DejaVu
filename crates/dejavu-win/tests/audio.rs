//! Live WASAPI capture: process-tree exclusion and include mode, mic-only timeline,
//! route reporting. Port of the `audio` mode (Tests.cs:549-637). Needs an unmuted
//! default output device. Run with
//! `cargo test -p dejavu-win --test audio -- --ignored --test-threads=1`.

use std::path::PathBuf;
use std::time::Duration;

use dejavu_win::audio::{AudioLoopback, dump_audio_sessions};
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{audio_duration_100ns, measure_audio_level};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FLAGS, SND_LOOP, SND_MEMORY};
use windows::core::PCWSTR;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dejavu-audio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// 2 s of a 440 Hz tone, 44100 Hz mono 16-bit, amplitude 12000 (as `WriteToneWav`).
fn tone_wav() -> Vec<u8> {
    const RATE: u32 = 44100;
    let samples: Vec<i16> = (0..RATE * 2)
        .map(|i| {
            ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / RATE as f64).sin() * 12000.0) as i16
        })
        .collect();
    let data_len = samples.len() as u32 * 2;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

/// Plays the tone on a loop from this process until dropped.
struct Tone(#[allow(dead_code)] Box<[u8]>);

impl Tone {
    fn play() -> Tone {
        let wav = tone_wav().into_boxed_slice();
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(wav.as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_LOOP | SND_ASYNC,
            );
        }
        Tone(wav)
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        // A null sound stops playback before the memory it plays from is freed.
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0));
        }
    }
}

/// Level of 2.5 s of capture and the route it took; `None` when capture could not
/// start.
fn capture(pid: u32, include: bool) -> Option<(f64, String)> {
    let path = tmp(&format!("cap_{pid}_{include}.mp4"));
    let capture = AudioLoopback::try_start(&path, pid, include, true, false)?;
    let route = capture.route().to_string();
    std::thread::sleep(Duration::from_millis(2500));
    drop(capture);
    let level = measure_audio_level(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    Some((level, route))
}

fn capture_level(pid: u32, include: bool) -> f64 {
    capture(pid, include).map_or(-1.0, |c| c.0)
}

fn has_default_render() -> bool {
    dump_audio_sessions()
        .lines()
        .any(|l| l.starts_with("DEFAULT "))
}

#[test]
#[ignore = "desktop"]
fn exclusion_and_include() {
    let _com = ComGuard::mta();
    // Exclusion removes OUR audio from the mix but rightly keeps everything else, so
    // the ambient level is measured first and every assertion is relative to it.
    let ambient = capture_level(0, false);
    let tone_player = Tone::play();
    let heard = capture_level(0, false);
    let tone = heard - ambient;
    if tone < 0.002 {
        println!(
            "SKIP audio: tone not measurable over ambient (ambient {ambient:.4}, with tone {heard:.4}): muted or loud system."
        );
        return;
    }
    let own = std::process::id();
    // Include runs first: an exclude-mode capture gives this process a session of its
    // own on whatever device the virtual loopback device feeds (measured with Sonar:
    // a non-default endpoint), and include mode would then follow that session there.
    // The captured game never runs a capture itself, so this is a test-only order.
    let (included, include_route) = capture(own, true).expect("include capture starts");
    let excluded = capture_level(own, false);
    drop(tone_player);
    println!(
        "audio levels: ambient {ambient:.4}, +tone {heard:.4}, excluded {excluded:.4}, included {included:.4} ({include_route})"
    );
    assert!(
        excluded >= 0.0 && excluded < ambient + tone / 10.0,
        "exclusion strips our tone from the mix: ambient {ambient:.5}, with tone {heard:.5}, excluded {excluded:.5}"
    );
    // Include mode is the inverse: our tree IS the mix, so the tone must survive. A
    // wrong mode flag captures everything but us and lands near silence here.
    assert!(
        included > tone / 10.0,
        "include mode hears the captured app's tone: tone {tone:.5}, included {included:.5}"
    );
    // The tone's live session sits on the default device, so include mode takes the
    // process-loopback path, not the routed-device one.
    assert_eq!(
        include_route,
        format!("app-only via process loopback (pid {own})")
    );
}

#[test]
#[ignore = "desktop"]
fn mic_only_writes_timeline() {
    let _com = ComGuard::mta();
    let path = tmp("mic_only.mp4");
    let Some(capture) = AudioLoopback::try_start(&path, 0, false, false, true) else {
        println!("SKIP mic: no microphone, or microphone access denied");
        return;
    };
    assert_eq!(capture.route(), "microphone only");
    std::thread::sleep(Duration::from_secs(2));
    drop(capture);
    // Synthesized silence carries the mic even when it delivers nothing.
    let duration = audio_duration_100ns(&path).unwrap();
    assert!(duration >= 15_000_000, "mic-only duration {duration}");
    let _ = std::fs::remove_file(&path);
}

#[test]
#[ignore = "desktop"]
fn route_is_reported() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP route: no default render device");
        return;
    }
    let path = tmp("route.mp4");
    let capture = AudioLoopback::try_start(&path, 0, false, true, false)
        .expect("capture starts on the default device");
    assert_eq!(capture.route(), "full system mix (default device)");
    drop(capture);
    let _ = std::fs::remove_file(&path);
}

#[test]
#[ignore = "desktop"]
fn system_timeline_stays_continuous() {
    // Loopback delivers no packets while nothing renders; synthesized silence must
    // keep the AAC timeline at wall-clock length.
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP timeline: no default render device");
        return;
    }
    let path = tmp("timeline.mp4");
    let capture = AudioLoopback::try_start(&path, 0, false, true, false).expect("capture starts");
    std::thread::sleep(Duration::from_secs(2));
    drop(capture);
    let duration = audio_duration_100ns(&path).unwrap();
    assert!(
        (15_000_000..=25_000_000).contains(&duration),
        "system duration {duration}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
#[ignore = "desktop"]
fn dump_lists_default_device() {
    let _com = ComGuard::mta();
    let dump = dump_audio_sessions();
    println!("{dump}");
    assert!(!dump.starts_with("audio session dump failed"), "{dump}");
    if !has_default_render() {
        println!("SKIP dump: no default render device");
        return;
    }
    // Our own pid has no session until it plays or captures, so only the shape is
    // checked: marker, a 12-char id tail, then the pid list.
    for line in dump.lines() {
        assert!(
            line.starts_with("DEFAULT ") || line.starts_with("        "),
            "{line}"
        );
        assert_eq!(line.find(": "), Some(20), "{line}");
    }
}
