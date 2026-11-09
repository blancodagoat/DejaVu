//! Live WASAPI capture: process-tree exclusion and include mode, mic-only timeline,
//! route reporting. Port of the `audio` mode (Tests.cs:549-637). Needs an unmuted
//! default output device. Run with
//! `cargo test -p dejavu-win --test audio -- --ignored --test-threads=1`.

use std::path::PathBuf;
use std::time::Duration;

use dejavu_core::audio_devices::OutputDevice;
use dejavu_win::audio::{AudioLoopback, Extras, dump_audio_sessions, output_devices};
use dejavu_win::com::ComGuard;
use dejavu_win::mf::{audio_duration_100ns, measure_tone_level};
use dejavu_win::testutil::{DeviceTone, TONE_HZ, Tone};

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

/// A non-default active output to play on: Sonar's Chat endpoint when present (this
/// PC), else any other output.
fn second_output() -> Option<OutputDevice> {
    let all = output_devices();
    let others: Vec<OutputDevice> = all.into_iter().filter(|d| !d.is_default).collect();
    others
        .iter()
        .find(|d| d.name.to_lowercase().contains("chat"))
        .or(others.first())
        .cloned()
}

/// Tone level in a 1 s capture of the default device with `extras` ticked, the route,
/// and the extras opened.
fn capture_with(name: &str, extras: &Extras) -> (f64, String, Vec<String>) {
    let path = tmp(name);
    let capture = AudioLoopback::try_start_with(&path, 0, false, true, false, extras)
        .expect("capture starts on the default device");
    let route = capture.route().to_string();
    let opened = capture.extra_names();
    std::thread::sleep(Duration::from_millis(1500));
    drop(capture);
    let level = measure_tone_level(&path, TONE_HZ).unwrap();
    let _ = std::fs::remove_file(&path);
    (level, route, opened)
}

#[test]
#[ignore = "desktop"]
fn extra_device_lands_in_the_clip_once() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP extras: no default render device");
        return;
    }
    let Some(chat) = second_output() else {
        println!("SKIP extras: only one output device");
        return;
    };
    let default_id = output_devices()
        .into_iter()
        .find(|d| d.is_default)
        .map(|d| d.id)
        .unwrap();
    let none = Extras::default();
    let ticked = Extras {
        devices: vec![chat.id.clone()],
        keep_out: vec![],
    };
    let ambient = capture_with("extra_ambient.mp4", &ticked).0;
    let Some(tone) = DeviceTone::play(&chat.id) else {
        println!("SKIP extras: cannot render on {}", chat.name);
        return;
    };
    std::thread::sleep(Duration::from_millis(300));
    let (without, route_without, _) = capture_with("extra_without.mp4", &none);
    let (with, route, opened) = capture_with("extra_with.mp4", &ticked);
    // Ticked twice (another spelling) and with the default ticked too: still one stream.
    let twice = Extras {
        devices: vec![chat.id.clone(), chat.id.to_uppercase(), default_id.clone()],
        keep_out: vec![],
    };
    let (doubled, _, opened_twice) = capture_with("extra_twice.mp4", &twice);
    // Our own process stands in for Discord: it now has a session on that device, so
    // keeping our exe name out keeps the whole device out.
    let own = std::env::current_exe()
        .unwrap()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let kept = Extras {
        devices: vec![chat.id.clone()],
        keep_out: vec![own],
    };
    let (kept_level, kept_route, opened_kept) = capture_with("extra_kept.mp4", &kept);
    drop(tone);
    println!(
        "extras on {}: ambient {ambient:.5}, unticked {without:.5}, ticked {with:.5}, twice {doubled:.5}, kept out {kept_level:.5}; route {route}",
        chat.name
    );
    assert_eq!(route_without, "full system mix (default device)");
    assert_eq!(opened, std::slice::from_ref(&chat.name), "{route}");
    assert!(route.ends_with(&format!(" + {}", chat.name)), "{route}");
    let heard = with - without;
    assert!(
        heard > 0.0005,
        "the tone on {} reaches the clip only when ticked: unticked {without:.5}, ticked {with:.5}",
        chat.name
    );
    assert_eq!(
        opened_twice,
        std::slice::from_ref(&chat.name),
        "never mixed twice"
    );
    // Mixed twice would read about double.
    assert!(
        doubled < with * 1.5 && doubled > with * 0.5,
        "twice {doubled:.5} vs once {with:.5}"
    );
    assert!(opened_kept.is_empty(), "kept out: {kept_route}");
    assert!(
        kept_level < without + heard / 4.0,
        "kept out level {kept_level:.5}"
    );
}

#[test]
#[ignore = "desktop"]
fn excluded_app_arriving_mid_segment_mutes_the_extra() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP keep-out recheck: no default render device");
        return;
    }
    let Some(chat) = second_output() else {
        println!("SKIP keep-out recheck: only one output device");
        return;
    };
    // Our own process stands in for Discord joining voice on that device after the
    // segment's plan found nothing of it there.
    let own = std::env::current_exe()
        .unwrap()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let extras = Extras {
        devices: vec![chat.id.clone()],
        keep_out: vec![own],
    };
    let path = tmp("extra_recheck.mp4");
    let capture = AudioLoopback::try_start_with(&path, 0, false, true, false, &extras)
        .expect("capture starts on the default device");
    if capture.extra_names().is_empty() {
        drop(capture);
        let _ = std::fs::remove_file(&path);
        println!(
            "SKIP keep-out recheck: this process already has a session on {}",
            chat.name
        );
        return;
    }
    assert!(capture.muted_extras().is_empty());
    let Some(tone) = DeviceTone::play(&chat.id) else {
        drop(capture);
        let _ = std::fs::remove_file(&path);
        println!("SKIP keep-out recheck: cannot render on {}", chat.name);
        return;
    };
    std::thread::sleep(Duration::from_millis(2500));
    let muted = capture.muted_extras();
    drop(tone);
    drop(capture);
    let _ = std::fs::remove_file(&path);
    assert_eq!(muted, std::slice::from_ref(&chat.name));
}
