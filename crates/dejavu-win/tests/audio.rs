//! Live WASAPI capture: process-tree exclusion and include mode, mic-only timeline,
//! route reporting. Port of the `audio` mode (Tests.cs:549-637). Needs an unmuted
//! default output device. Run with
//! `cargo test -p dejavu-win --test audio -- --ignored --test-threads=1`.

use std::path::PathBuf;
use std::time::Duration;

use dejavu_win::audio::{AudioLoopback, dump_audio_sessions};
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{audio_duration_100ns, measure_tone_level};
use dejavu_win::testutil::{TONE_HZ, Tone};

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dejavu-audio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// How long each capture listens; the tone plays through three of them.
const LISTEN: Duration = Duration::from_millis(1000);

/// Level of the test tone's frequency over `LISTEN` of capture, and the route it
/// took; `None` when capture could not start.
fn capture(pid: u32, include: bool) -> Option<(f64, String)> {
    let path = tmp(&format!("cap_{pid}_{include}.mp4"));
    let capture = AudioLoopback::try_start(&path, pid, include, true, false)?;
    let route = capture.route().to_string();
    std::thread::sleep(LISTEN);
    drop(capture);
    let level = measure_tone_level(&path, TONE_HZ).unwrap();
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
    // the ambient level is measured first and every assertion is relative to it. Every
    // level is the tone's own frequency band: at -40 dBFS the tone is far quieter than
    // a call or a video in the mix, but such sound is rarely a steady 440 Hz.
    let ambient = capture_level(0, false);
    let tone_player = Tone::play();
    let heard = capture_level(0, false);
    let tone = heard - ambient;
    // The tone peaks at 0.01 (-40 dBFS; ~0.002 measured through Sonar); a muted
    // device, or a chain that drops it, reads near 0 in the band.
    if tone < 0.0005 {
        println!(
            "SKIP audio: tone not measurable over ambient (ambient {ambient:.5}, with tone {heard:.5}): muted or loud system."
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
        "audio levels: ambient {ambient:.5}, +tone {heard:.5}, excluded {excluded:.5}, included {included:.5} ({include_route})"
    );
    assert!(
        excluded >= 0.0 && excluded < ambient + tone / 10.0,
        "exclusion strips our tone from the mix: ambient {ambient:.5}, with tone {heard:.5}, excluded {excluded:.5}"
    );
    // Include mode is the inverse: our tree IS the mix, so the tone must survive. A
    // wrong mode flag captures everything but us and lands near silence here.
    assert!(
        included > tone / 2.0,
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
