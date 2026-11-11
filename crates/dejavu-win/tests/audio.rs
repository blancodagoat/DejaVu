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

// ---- several tracks in one file (stage 4, Task 13) ----

use dejavu_core::tracks::{Track, TrackKind, TrackSet};
use dejavu_win::audio::{AudioPlan, activations, restamps};
use dejavu_win::mf::{measure_tone_level_stream, stream_peaks};
use dejavu_win::testutil::{
    child_idle, child_silent_stream, child_tone, child_tone_after, child_tone_lead, child_tone_on,
};

/// The second tone the tests play beside our 440 Hz one, from a child process.
const CHILD_HZ: f64 = 660.0;
/// A dual tone (`TONE_PEAK_DUAL`) reads about half the single one; under this it is not
/// measurable (a muted device or a chain that drops it).
const DUAL_MEASURABLE: f64 = 0.0003;

fn set(tracks: &[Track]) -> TrackSet {
    let mut s = TrackSet::default();
    for t in tracks {
        s.insert(t.clone());
    }
    s
}

fn plan(tracks: &[Track], mix_pid: u32, mix_include: bool, game: u32, discord: u32) -> AudioPlan {
    AudioPlan {
        tracks: set(tracks),
        mix_pid,
        mix_include,
        game_pid: game,
        discord_pid: discord,
        system: true,
        mic: false,
        extras: Extras::default(),
        discord_names: Vec::new(),
        discord_baseline: Vec::new(),
        route: None,
        route_label: String::new(),
        live: Default::default(),
    }
}

struct Recorded {
    path: PathBuf,
    route: String,
    tracks: TrackSet,
}

impl Drop for Recorded {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(dejavu_core::naming::tracks_sidecar(&self.path));
    }
}

/// Records `plan` for `ms` into a fresh file.
fn record(name: &str, plan: &AudioPlan, ms: u64) -> Recorded {
    let path = tmp(name);
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, plan).expect("capture starts");
    let route = capture.route().to_string();
    let tracks = capture.tracks();
    std::thread::sleep(Duration::from_millis(ms));
    drop(capture);
    Recorded {
        path,
        route,
        tracks,
    }
}

fn titles(s: &TrackSet) -> Vec<String> {
    s.iter().map(|t| t.title.clone()).collect()
}

fn level(r: &Recorded, stream: usize, hz: f64) -> f64 {
    measure_tone_level_stream(&r.path, stream, hz).unwrap()
}

/// Peak per `window_ms` of stream `k` (trak order).
fn peaks(r: &Recorded, stream: usize, window_ms: i64) -> Vec<f64> {
    stream_peaks(&r.path, stream, window_ms * 10_000).unwrap()
}

/// Stream `k`'s length in ms, to 1 ms.
fn stream_ms(r: &Recorded, stream: usize) -> i64 {
    peaks(r, stream, 1).len() as i64
}

#[test]
#[ignore = "desktop"]
fn audio_game_track_is_the_app() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP game track: no default render device");
        return;
    }
    let child = child_tone(CHILD_HZ, 3000, true).expect("child tone");
    let _ours = Tone::play_dual();
    std::thread::sleep(Duration::from_millis(200));
    let before = activations(TrackKind::Game);
    let p = plan(&[Track::mix(), Track::game()], 0, false, child.pid, 0);
    let r = record("game_track.mp4", &p, 1500);
    drop(child);
    assert_eq!(activations(TrackKind::Game), before + 1);
    assert_eq!(titles(&r.tracks), ["Mix", "Game"]);
    assert!(
        r.route
            .ends_with(&format!("; tracks Mix, Game (pid {})", p.game_pid)),
        "{}",
        r.route
    );
    let sidecar = std::fs::read_to_string(dejavu_core::naming::tracks_sidecar(&r.path)).unwrap();
    assert_eq!(sidecar, "Mix,Game");
    assert_eq!(dejavu_win::mf::audio_stream_count(&r.path).unwrap(), 2);
    let (m440, m660) = (level(&r, 0, TONE_HZ), level(&r, 0, CHILD_HZ));
    let (g440, g660) = (level(&r, 1, TONE_HZ), level(&r, 1, CHILD_HZ));
    println!("game track: mix 440 {m440:.5} 660 {m660:.5}; game 440 {g440:.5} 660 {g660:.5}");
    if m440 < DUAL_MEASURABLE || m660 < DUAL_MEASURABLE {
        println!("SKIP game track: tones not measurable in the mix (muted or loud system)");
        return;
    }
    assert!(g660 > m660 / 2.0, "the game track holds the app's tone");
    assert!(
        g440 < m440 / 10.0,
        "the game track holds nothing else (20 dB)"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_discord_track_is_separate() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP Discord track: no default render device");
        return;
    }
    // The child stands in for Discord: excluded from the mix, recorded on its own.
    let child = child_tone(CHILD_HZ, 3000, true).expect("child tone");
    let _ours = Tone::play_dual();
    std::thread::sleep(Duration::from_millis(200));
    let before = activations(TrackKind::Discord);
    let p = plan(
        &[Track::mix(), Track::game(), Track::discord()],
        child.pid,
        false,
        0,
        child.pid,
    );
    let r = record("discord_track.mp4", &p, 1500);
    drop(child);
    assert_eq!(activations(TrackKind::Discord), before + 1);
    assert_eq!(titles(&r.tracks), ["Mix", "Game", "Discord"]);
    let (m440, m660) = (level(&r, 0, TONE_HZ), level(&r, 0, CHILD_HZ));
    let (d440, d660) = (level(&r, 2, TONE_HZ), level(&r, 2, CHILD_HZ));
    let game_peak = peaks(&r, 1, 100).into_iter().fold(0.0, f64::max);
    println!(
        "Discord track: mix 440 {m440:.5} 660 {m660:.5}; Discord 440 {d440:.5} 660 {d660:.5}; game peak {game_peak:.5}; {}",
        r.route
    );
    if m440 < DUAL_MEASURABLE {
        println!("SKIP Discord track: our tone not measurable in the mix");
        return;
    }
    assert!(d660 > DUAL_MEASURABLE, "the Discord track holds its tone");
    assert!(m660 < d660 / 10.0, "Discord stays out of the mix (20 dB)");
    assert!(
        d440 < m440 / 10.0,
        "the Discord track holds nothing else (20 dB)"
    );
    assert!(game_peak < 0.001, "a Game track with no pid is silence");
}

#[test]
#[ignore = "desktop"]
fn audio_mic_track_matches_the_mix_side() {
    let _com = ComGuard::mta();
    let mut p = plan(&[Track::mix(), Track::mic()], 0, false, 0, 0);
    p.mic = true;
    let r = record("mic_track.mp4", &p, 2000);
    if !r.route.contains("+ microphone") {
        println!(
            "SKIP mic track: no microphone, or access denied ({})",
            r.route
        );
        return;
    }
    assert_eq!(titles(&r.tracks), ["Mix", "Microphone"]);
    assert!(r.route.ends_with("; tracks Mix, Microphone"), "{}", r.route);
    let (mix, mic) = (stream_ms(&r, 0), stream_ms(&r, 1));
    println!("mic track: mix {mix} ms, mic {mic} ms");
    assert!(mix >= 1500, "mix {mix} ms");
    assert!((mix - mic).abs() <= 50, "mix {mix} ms, mic {mic} ms");
}

#[test]
#[ignore = "desktop"]
fn audio_optional_failure_keeps_the_mix() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP optional failure: no default render device");
        return;
    }
    let mut gone = child_idle(1).expect("child");
    assert!(gone.wait_exit(Duration::from_secs(5)));
    let dead = gone.pid;
    drop(gone);
    let _ours = Tone::play();
    std::thread::sleep(Duration::from_millis(200));
    let p = plan(&[Track::mix(), Track::game()], 0, false, dead, 0);
    let r = record("optional_failure.mp4", &p, 1500);
    let m440 = level(&r, 0, TONE_HZ);
    let game_peak = peaks(&r, 1, 100).into_iter().fold(0.0, f64::max);
    let (mix, game) = (stream_ms(&r, 0), stream_ms(&r, 1));
    println!(
        "optional failure: mix 440 {m440:.5}, game peak {game_peak:.5}, mix {mix} ms, game {game} ms; {}",
        r.route
    );
    assert_eq!(titles(&r.tracks), ["Mix", "Game"]);
    assert!((mix - game).abs() <= 50, "mix {mix} ms, game {game} ms");
    assert!(
        game_peak < 0.001,
        "the Game track of an exited pid is silence"
    );
    if m440 < 0.0005 {
        println!("SKIP optional failure: our tone not measurable in the mix");
        return;
    }
    assert!(mix >= 1300, "the mix carries on: {mix} ms");
}

/// Index of the first window from `from` whose peak is over `threshold`.
fn onset(p: &[f64], from: usize, threshold: f64) -> Option<usize> {
    p.iter()
        .enumerate()
        .skip(from)
        .find(|(_, v)| **v > threshold)
        .map(|(i, _)| i)
}

/// One alignment run: the game track (an include capture of a child whose tone starts
/// about 1 s in) against the mix (`mix_pid` 0: the default endpoint whole; else an
/// exclude capture of `mix_pid`). `running`: the child's stream runs from the start and
/// the tone begins inside it (a game's sound); else the child opens its stream with
/// the tone. `mover`: a second child opens a silent stream that many ms after the
/// first child starts, and closes it 300 ms later, so the mix's stamps move shortly
/// before the onset. The onsets' difference in ms, or `None` (SKIP) when the tone does
/// not stand out in the mix.
fn alignment_ms(name: &str, mix_pid: u32, running: bool, mover: Option<u32>) -> Option<i64> {
    let child = if running {
        child_tone_lead(TONE_HZ, 3000, 1000)
    } else {
        child_tone_after(TONE_HZ, 2000, false, 1000)
    }
    .expect("child tone");
    let mover = mover.map(|wait| child_silent_stream(300, wait).expect("silent stream child"));
    let p = plan(&[Track::mix(), Track::game()], mix_pid, false, child.pid, 0);
    let r = record(name, &p, 4000);
    drop(child);
    drop(mover);
    const W: usize = 2;
    let game = peaks(&r, 1, W as i64);
    let mix = peaks(&r, 0, W as i64);
    let gmax = game.iter().copied().fold(0.0, f64::max);
    let Some(g) = onset(&game, 0, gmax / 2.0) else {
        panic!("no tone in the game track ({})", r.route);
    };
    // The mix carries everything else that plays too: measure its rise against what it
    // held just before the game track's onset.
    let lo = g.saturating_sub(300 / W);
    let base = mix[lo.min(mix.len())..g.saturating_sub(50 / W).min(mix.len())]
        .iter()
        .copied()
        .fold(0.0, f64::max);
    let mut after: Vec<f64> =
        mix[(g + 50 / W).min(mix.len())..(g + 300 / W).min(mix.len())].to_vec();
    after.sort_by(f64::total_cmp);
    let tone = after.get(after.len() / 2).copied().unwrap_or(0.0);
    println!(
        "alignment: game onset {} ms (peak {gmax:.5}); mix before {base:.5}, with tone {tone:.5}; {}",
        g * W,
        r.route
    );
    if tone < base * 2.0 || tone < 0.001 {
        println!("SKIP alignment ({name}): the tone does not stand out in the mix");
        return None;
    }
    let m = onset(&mix, g.saturating_sub(50 / W), (base + tone) / 2.0).expect("mix onset");
    println!("alignment: mix onset {} ms, game onset {} ms", m * W, g * W);
    Some((m as i64 - g as i64).abs() * W as i64)
}

#[test]
#[ignore = "desktop"]
fn audio_tracks_stay_aligned() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP alignment: no default render device");
        return;
    }
    // The mix and the game track both hear the child, from two different captures: a
    // whole-endpoint mix, whose packets are stamped earlier than the game's
    // process-loopback ones.
    // Both cases run before either is judged, so one failing never hides the other.
    let running = alignment_ms("aligned.mp4", 0, true, None);
    let new_stream = alignment_ms("aligned_new_stream.mp4", 0, false, None);
    let mut fails = Vec::new();
    if let Some(diff) = running
        && diff > ENDPOINT_MIX_MS
    {
        fails.push(format!("endpoint mix: onsets differ by {diff} ms"));
    }
    if let Some(diff) = new_stream
        && diff > NEW_STREAM_MS
    {
        fails.push(format!(
            "endpoint mix, new stream: onsets differ by {diff} ms"
        ));
    }
    assert!(fails.is_empty(), "{}", fails.join("; "));
}

/// The bound against an endpoint mix (no Discord client running), owner decision
/// 2026-11-11: the endpoint to process-loopback stamp lag inside a running stream
/// measures 24 to 38 ms against the fixed `VAD_STAMP_LAG_FRAMES` (38 ms), so the game
/// track can be up to 14 ms early (spike doc A7).
const ENDPOINT_MIX_MS: i64 = 15;

/// The bound when the tone opens its own stream: the process-loopback device places a
/// new stream's first packets only to about one packet (0 or 12 ms measured against a
/// process-loopback mix whose stamps agreed within 2 ms), so a stream start may be a
/// packet off; the save path's own bound for joined segments is 25 ms.
const NEW_STREAM_MS: i64 = 25;

/// `audio_tracks_stay_aligned` with a process-loopback mix (monitor mode while a
/// Discord client runs). That mix loses frames against its own stamps and its pacing
/// fills them with silence: the side tracks must follow both moves.
#[test]
#[ignore = "desktop"]
fn audio_tracks_stay_aligned_vad_mix() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP alignment: no default render device");
        return;
    }
    let idle = child_idle(12000).expect("child");
    let running = alignment_ms("aligned_vad.mp4", idle.pid, true, None);
    let new_stream = alignment_ms("aligned_vad_new_stream.mp4", idle.pid, false, None);
    let mut fails = Vec::new();
    if let Some(diff) = running
        && diff > 10
    {
        fails.push(format!("process-loopback mix: onsets differ by {diff} ms"));
    }
    if let Some(diff) = new_stream
        && diff > NEW_STREAM_MS
    {
        fails.push(format!(
            "process-loopback mix, new stream: onsets differ by {diff} ms"
        ));
    }
    assert!(fails.is_empty(), "{}", fails.join("; "));
}

/// `audio_tracks_stay_aligned_vad_mix` with the onset inside a stamp move: another app
/// opens a stream about 100 to 150 ms before the tone starts (and closes it after), so
/// the process-loopback mix's stamps move and its pacing fills right where the onset
/// lands; the track must stay within 10 ms. Measured 8 runs each on the second PC:
/// 0 to 6 ms with `restamp`, 0 to 8 ms with it off, 0 to 4 ms with its sign flipped.
/// So this bounds the case end to end but cannot tell how `restamp` behaves; the unit
/// tests in `audio.rs` (`restamp`, `ShiftCarry`) are what guard it.
#[test]
#[ignore = "desktop"]
fn audio_tracks_stay_aligned_through_a_stamp_move() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP alignment: no default render device");
        return;
    }
    let idle = child_idle(8000).expect("child");
    let before = restamps();
    let diff = alignment_ms("aligned_move.mp4", idle.pid, true, Some(800));
    let moved = restamps() - before;
    println!("alignment through a stamp move: {moved} moves followed");
    let Some(diff) = diff else {
        return;
    };
    if moved == 0 {
        println!("SKIP alignment through a stamp move: the mix's stamps never moved");
        return;
    }
    assert!(
        diff <= 10,
        "process-loopback mix, onset inside a stamp move: onsets differ by {diff} ms"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_routed_source_follows_device_move() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP device move: no default render device");
        return;
    }
    let Some(second) = second_output() else {
        println!("SKIP device move: only one output device");
        return;
    };
    // Tone on both sides of the move, in 100 ms windows of the stream's own clock: the
    // move is 1.5 s into the child, about 1.4 s into the capture.
    let both_sides = |r: &Recorded, stream: usize| -> (f64, f64) {
        let p = peaks(r, stream, 100);
        let max = |a: usize, b: usize| {
            p[a.min(p.len())..b.min(p.len())]
                .iter()
                .copied()
                .fold(0.0, f64::max)
        };
        (max(3, 11), max(18, 26))
    };
    // Run 1: the Game child.
    let child =
        child_tone_on(CHILD_HZ, 3000, false, None, Some((&second.id, 1500))).expect("child tone");
    let p = plan(&[Track::mix(), Track::game()], 0, false, child.pid, 0);
    let r = record("move_game.mp4", &p, 2800);
    drop(child);
    let (before, after) = both_sides(&r, 1);
    println!(
        "device move (game, to {}): before {before:.5}, after {after:.5}; {}",
        second.name, r.route
    );
    assert!(
        before > 0.001,
        "the game track holds the tone before the move"
    );
    assert!(
        after > 0.001,
        "the game track holds the tone after the move"
    );
    drop(r);

    // Run 2: the stand-in Discord child, excluded from the mix.
    let child =
        child_tone_on(CHILD_HZ, 3000, false, None, Some((&second.id, 1500))).expect("child tone");
    let p = plan(
        &[Track::mix(), Track::game(), Track::discord()],
        child.pid,
        false,
        0,
        child.pid,
    );
    let r = record("move_discord.mp4", &p, 2800);
    drop(child);
    let (before, after) = both_sides(&r, 2);
    let mix = level(&r, 0, CHILD_HZ);
    let discord = level(&r, 2, CHILD_HZ);
    println!(
        "device move (Discord, to {}): before {before:.5}, after {after:.5}; mix 660 {mix:.5}, Discord 660 {discord:.5}; {}",
        second.name, r.route
    );
    assert!(
        before > 0.001,
        "the Discord track holds the tone before the move"
    );
    assert!(
        after > 0.001,
        "the Discord track holds the tone after the move"
    );
    assert!(
        mix < discord / 10.0,
        "the mix never holds the stand-in Discord"
    );
}

/// A game routed to its own endpoint is recorded from the whole endpoint: a Discord
/// there (here a stand-in, kept out by name) must not reach the Game track, with
/// `discordTrack` off. A first run without the keep-out shows the stand-in would be
/// heard there; a third run has it join mid-segment.
#[test]
#[ignore = "desktop"]
fn audio_routed_game_keeps_discord_out() {
    let _com = ComGuard::mta();
    let Some(second) = second_output() else {
        println!("SKIP routed game: only one output device");
        return;
    };
    let game_and_discord = |name: &str, keep_out: &[&str], discord_after: Option<u64>| {
        let game = child_tone_on(CHILD_HZ, 4000, false, Some(&second.id), None).expect("game");
        // The routed rule needs the game's session on the second device first.
        std::thread::sleep(Duration::from_millis(300));
        let mut stand_in = None;
        if discord_after.is_none() {
            stand_in =
                Some(child_tone_on(TONE_HZ, 3000, false, Some(&second.id), None).expect("d"));
            std::thread::sleep(Duration::from_millis(300));
        }
        let mut p = plan(&[Track::mix(), Track::game()], 0, false, game.pid, 0);
        p.extras.keep_out = keep_out.iter().map(|s| s.to_string()).collect();
        let path = tmp(name);
        let _ = std::fs::remove_file(&path);
        let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture");
        let route = capture.route().to_string();
        let tracks = capture.tracks();
        if let Some(ms) = discord_after {
            std::thread::sleep(Duration::from_millis(ms));
            stand_in =
                Some(child_tone_on(TONE_HZ, 3000, false, Some(&second.id), None).expect("d"));
        }
        let rest = discord_after.map_or(2500, |ms| 3500 - ms);
        std::thread::sleep(Duration::from_millis(rest));
        drop(capture);
        drop(stand_in);
        drop(game);
        Recorded {
            path,
            route,
            tracks,
        }
    };

    // Control: nothing kept out by that name (the real Discord names), so the Game
    // track records the endpoint whole, the stand-in included.
    let r = game_and_discord("routed_control.mp4", &["NoSuchDiscord"], None);
    let (g660, g440) = (level(&r, 1, CHILD_HZ), level(&r, 1, TONE_HZ));
    println!(
        "routed game control: game 660 {g660:.5} 440 {g440:.5}; {}",
        r.route
    );
    if g660 < 0.001 || g440 < 0.001 {
        println!("SKIP routed game: the game is not recorded from its endpoint here");
        return;
    }
    drop(r);

    // The stand-in plays there from the start: the Game track is kept out, silent.
    let r = game_and_discord("routed_kept_out.mp4", &["dejavu-probe"], None);
    let peak = peaks(&r, 1, 100).into_iter().fold(0.0, f64::max);
    println!("routed game kept out: game peak {peak:.5}; {}", r.route);
    assert_eq!(titles(&r.tracks), ["Mix", "Game"]);
    assert!(
        r.route.ends_with("; tracks Mix, Game (kept out)"),
        "{}",
        r.route
    );
    assert!(peak < 0.001, "the Game track lacks the stand-in");
    drop(r);

    // The stand-in joins 1 s in: the Game track holds the game before, and nothing once
    // the next guard tick saw it (the second before that tick can carry it, as for the
    // extras).
    let r = game_and_discord("routed_joins.mp4", &["dejavu-probe"], Some(1000));
    let p = peaks(&r, 1, 100);
    let max = |a: usize, b: usize| {
        p[a.min(p.len())..b.min(p.len())]
            .iter()
            .copied()
            .fold(0.0, f64::max)
    };
    let (before, after) = (max(2, 9), max(28, 34));
    println!(
        "routed game, Discord joins: before {before:.5}, after {after:.5}; {}",
        r.route
    );
    assert!(
        before > 0.001,
        "the Game track holds the game before Discord joins"
    );
    assert!(
        after < 0.001,
        "the Game track is silent once Discord plays there"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_mix_only_writes_no_sidecar() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sidecar: no default render device");
        return;
    }
    let path = tmp("mix_only_sidecar.mp4");
    let capture = AudioLoopback::try_start(&path, 0, false, true, false).expect("capture");
    assert_eq!(titles(&capture.tracks()), ["Mix"]);
    std::thread::sleep(Duration::from_millis(500));
    drop(capture);
    assert!(!dejavu_core::naming::tracks_sidecar(&path).exists());
    assert_eq!(dejavu_win::mf::audio_stream_count(&path).unwrap(), 1);
    let _ = std::fs::remove_file(&path);
}

// ---- the mix guard (stage 4, Task 14) ----

/// A capture whose mix guard cannot read the process list keeps the system audio out
/// of track 1 until a check works again, and asks for no new segment.
#[test]
#[ignore = "desktop"]
fn audio_guard_fails_closed_while_it_cannot_check() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP guard blind: no default render device");
        return;
    }
    let (guarded_path, reference_path) = (tmp("guard_blind.mp4"), tmp("guard_blind_ref.mp4"));
    let mut p = plan(&[Track::mix()], 0, false, 0, 0);
    // No such process: every check that runs is clear.
    p.discord_names = vec!["dejavu-no-such-client".into()];
    // The checks at about 0, 1, 2 and 3 s cannot run; the one at about 4 s can. What
    // was captured up to about 2.5 s is then written without its system part, the
    // rest with it.
    dejavu_win::audio::blind_guard_checks_for_test(4);
    let guarded = AudioLoopback::try_start_plan(&guarded_path, &p).expect("guarded capture");
    let reference =
        AudioLoopback::try_start(&reference_path, 0, false, true, false).expect("reference");
    std::thread::sleep(Duration::from_millis(1000));
    let ours = Tone::play();
    std::thread::sleep(Duration::from_millis(3000));
    drop(ours);
    std::thread::sleep(Duration::from_millis(600));
    let wants = guarded.wants_new_segment();
    drop(guarded);
    drop(reference);
    dejavu_win::audio::blind_guard_checks_for_test(0);
    let windows = |path: &PathBuf| {
        dejavu_win::mf::stream_tone_windows(path, 0, TONE_HZ, 500).expect("tone windows")
    };
    let (g, r) = (windows(&guarded_path), windows(&reference_path));
    let _ = std::fs::remove_file(&guarded_path);
    let _ = std::fs::remove_file(&reference_path);
    println!("guard blind: guarded {g:.5?}, unguarded {r:.5?}");
    assert!(!wants, "a check that cannot run asks for no new segment");
    assert!(g.len() >= 8 && r.len() >= 8, "both captures ran 4 s");
    // Windows 2 and 3 are 1.0 to 2.0 s (the tone, inside the blind span); window 6 is
    // 3.0 to 3.5 s (the tone, after the check that ran).
    let (blind_ref, clear_ref) = (r[2].min(r[3]), r[6]);
    if blind_ref < 0.0005 || clear_ref < 0.0005 {
        println!("SKIP guard blind: our tone is not measurable unguarded");
        return;
    }
    assert!(
        g[2].max(g[3]) < blind_ref / 10.0,
        "no system audio in track 1 while the guard cannot check"
    );
    assert!(
        g[6] > clear_ref / 2.0,
        "the system audio is back once a check ran"
    );
}

// Stage 4b, P7: track 1 on the calibrated sum route. The members are the probe's S1
// children (`apps member <k>`: a sweep to measure the lag on, then a tone), the apps
// kept out are plain tone children, and the reference tee (tests only) puts the default
// device's capture beside track 1 in the same file, frame for frame.

use dejavu_core::audio_route::TrackOne;
use dejavu_win::audio::{LiveApps, member_activations, sum_reference_tee_for_test};
use dejavu_win::testutil::{child_idle_named, child_member};
use std::sync::Arc;

/// The owner's bar (2026-11-11): track 1 on the sum route within 3 ms of the endpoint
/// capture.
const SUM_BAR_MS: i64 = 3;

fn sum_plan(tracks: &[Track], members: Vec<u32>) -> AudioPlan {
    let mut p = plan(tracks, 0, false, 0, 0);
    p.route = Some(TrackOne::Sum { members });
    p
}

/// `record` for a sum segment, with the members' lags (ms) and whether track 1 was
/// held, both read just before the segment ends.
fn record_sum(name: &str, plan: &AudioPlan, ms: u64) -> Recorded {
    let path = tmp(name);
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, plan).expect("capture starts");
    let route = capture.route().to_string();
    let tracks = capture.tracks();
    std::thread::sleep(Duration::from_millis(ms));
    let lags: Vec<Option<f64>> = capture
        .sum_lags()
        .iter()
        .map(|l| l.map(|f| f / 48.0))
        .collect();
    println!(
        "{name}: member lags {lags:.2?} ms, held {}, wants a new segment {}",
        capture.track_one_held(),
        capture.wants_new_segment()
    );
    drop(capture);
    Recorded {
        path,
        route,
        tracks,
    }
}

/// Turns the reference tee off again when the test ends, also on a panic.
struct ReferenceTee;

impl ReferenceTee {
    fn on() -> ReferenceTee {
        sum_reference_tee_for_test(true);
        ReferenceTee
    }
}

impl Drop for ReferenceTee {
    fn drop(&mut self) {
        sum_reference_tee_for_test(false);
    }
}

/// The level of `hz` in the loudest half second of stream `k`: the test sounds are
/// short, so a level over the whole file would read near nothing.
fn tone_top(r: &Recorded, stream: usize, hz: f64) -> f64 {
    dejavu_win::mf::stream_tone_windows(&r.path, stream, hz, 500)
        .expect("tone windows")
        .into_iter()
        .fold(0.0, f64::max)
}

/// The first two rises of a stream's 1 ms peaks over half its top level, the second one
/// looked for from 1 s after the first (member 0: its sweep, then its tone 2.1 s later).
fn two_onsets(p: &[f64]) -> Option<(usize, usize)> {
    let top = p.iter().copied().fold(0.0, f64::max);
    let first = onset(p, 0, top / 2.0)?;
    let second = onset(p, first + 1000, top / 2.0)?;
    Some((first, second))
}

#[test]
#[ignore = "desktop"]
fn audio_sum_matches_the_endpoint_within_3_ms() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum timing: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    let member = child_member(0).expect("member child");
    let before = member_activations();
    let p = sum_plan(&[Track::mix(), Track::game()], vec![member.pid]);
    let r = record_sum("sum_timing.mp4", &p, 6200);
    drop(member);
    assert_eq!(member_activations(), before + 1, "one include capture");
    assert!(r.route.contains("sum of 1 app capture"), "{}", r.route);
    let (sum, endpoint) = (peaks(&r, 0, 1), peaks(&r, 1, 1));
    let top = endpoint.iter().copied().fold(0.0, f64::max);
    println!(
        "sum timing: endpoint top {top:.5}, sum top {:.5}; {}",
        sum.iter().copied().fold(0.0, f64::max),
        r.route
    );
    if top < DUAL_MEASURABLE {
        println!("SKIP sum timing: the member is not measurable on the default device");
        return;
    }
    let e = two_onsets(&endpoint).expect("sweep and tone in the endpoint capture");
    let s = two_onsets(&sum).expect("sweep and tone in track 1");
    println!(
        "sum timing: sweep at {} ms in track 1, {} ms on the endpoint; tone at {} and {} ms",
        s.0, e.0, s.1, e.1
    );
    assert!(
        (s.0 as i64 - e.0 as i64).abs() <= SUM_BAR_MS,
        "the sweep is {} ms off the endpoint capture",
        s.0 as i64 - e.0 as i64
    );
    assert!(
        (s.1 as i64 - e.1 as i64).abs() <= SUM_BAR_MS,
        "the tone is {} ms off the endpoint capture",
        s.1 as i64 - e.1 as i64
    );
    // The same sound at the same level (the tone, 1 kHz).
    let (s1k, e1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!("sum timing: 1 kHz {s1k:.5} in track 1, {e1k:.5} on the endpoint");
    assert!(s1k > e1k * 0.8 && s1k < e1k * 1.25, "the level differs");
}

#[test]
#[ignore = "desktop"]
fn audio_sum_keeps_an_app_out() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum keep-out: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    // The app kept out plays 880 Hz from before the segment to past the member's sweep.
    let kept_out = child_tone(880.0, 3000, true).expect("kept-out child");
    let member = child_member(0).expect("member child");
    let p = sum_plan(&[Track::mix(), Track::game()], vec![member.pid]);
    let r = record_sum("sum_keep_out.mp4", &p, 6200);
    drop(member);
    drop(kept_out);
    let (s880, e880) = (tone_top(&r, 0, 880.0), tone_top(&r, 1, 880.0));
    let (s1k, e1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!(
        "sum keep-out: 880 Hz {s880:.6} in track 1, {e880:.6} on the endpoint; 1 kHz {s1k:.5} and {e1k:.5}; {}",
        r.route
    );
    if e880 < DUAL_MEASURABLE / 4.0 || e1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP sum keep-out: the tones are not measurable on the default device");
        return;
    }
    assert!(s880 < e880 / 10.0, "the app kept out is in track 1 (20 dB)");
    assert!(s1k > e1k / 2.0, "the member is missing from track 1");
}

#[test]
#[ignore = "desktop"]
fn audio_sum_dead_member_does_not_shorten() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum dead member: no default render device");
        return;
    }
    // A member that never plays, and one that is gone before the segment starts.
    let quiet = child_idle(8000).expect("idle child");
    let gone = child_idle(8000).expect("idle child");
    let gone_pid = gone.pid;
    drop(gone);
    let p = sum_plan(&[Track::mix()], vec![quiet.pid, gone_pid]);
    let path = tmp("sum_dead_member.mp4");
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture starts");
    let clock = std::time::Instant::now();
    std::thread::sleep(Duration::from_millis(3000));
    let ran = clock.elapsed().as_millis() as i64;
    let held = capture.track_one_held();
    drop(capture);
    drop(quiet);
    let r = Recorded {
        path,
        route: String::new(),
        tracks: TrackSet::default(),
    };
    let ms = stream_ms(&r, 0);
    println!("sum dead member: track 1 is {ms} ms for {ran} ms of segment");
    assert!(!held, "a dead member is not a reason to hold track 1");
    assert!(
        (ms - ran).abs() <= 50,
        "track 1 is {ms} ms, the segment {ran} ms"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_sum_mid_segment_join_and_refusal() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum join: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    let stand_in = format!("dejavu-standin-{}", std::process::id());
    let kept_out = child_idle_named(&stand_in, 15_000).expect("kept-out stand-in");
    let live = Arc::new(LiveApps::default());
    *live.k_keys.write().unwrap() = vec![stand_in.clone()];
    let mut p = sum_plan(&[Track::mix(), Track::game()], Vec::new());
    p.live = Arc::clone(&live);
    let path = tmp("sum_join.mp4");
    let _ = std::fs::remove_file(&path);
    let before = member_activations();
    let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture starts");
    let join = live
        .join_tx
        .lock()
        .unwrap()
        .clone()
        .expect("the sum segment takes joins");
    std::thread::sleep(Duration::from_millis(500));
    // An app kept out asks to join: refused, never activated.
    join.send(kept_out.pid).unwrap();
    // So is this process (DejaVu's own tree), and a pid that does not exist.
    join.send(std::process::id()).unwrap();
    join.send(u32::MAX - 7).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        member_activations(),
        before,
        "an app kept out was activated"
    );
    assert!(live.members.read().unwrap().is_empty());
    // An ordinary app that starts playing mid-segment joins.
    // The member is this process's child, and DejaVu's own tree never joins: for the
    // join, DejaVu is somebody else.
    dejavu_win::audio::join_self_pid_for_test(0);
    let member = child_member(0).expect("member child");
    join.send(member.pid).unwrap();
    std::thread::sleep(Duration::from_millis(6000));
    dejavu_win::audio::join_self_pid_for_test(u32::MAX);
    let members = live.members.read().unwrap().clone();
    let wants = capture.wants_new_segment();
    let lags = capture.sum_lags();
    drop(capture);
    drop(member);
    drop(kept_out);
    let r = Recorded {
        path,
        route: String::new(),
        tracks: TrackSet::default(),
    };
    assert_eq!(
        member_activations(),
        before + 1,
        "the join is one activation"
    );
    assert_eq!(members.len(), 1, "the joined app is a member: {members:?}");
    assert!(!wants, "a join asks for no new segment");
    let (s1k, e1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!("sum join: lags {lags:?}; 1 kHz {s1k:.5} in track 1, {e1k:.5} on the endpoint");
    if e1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP sum join: the member is not measurable on the default device");
        return;
    }
    assert!(s1k > e1k / 2.0, "the joined app is not heard in track 1");
    let (sum, endpoint) = (peaks(&r, 0, 1), peaks(&r, 1, 1));
    let e = two_onsets(&endpoint).expect("sweep and tone in the endpoint capture");
    let s = two_onsets(&sum).expect("sweep and tone in track 1");
    println!("sum join: onsets {s:?} in track 1, {e:?} on the endpoint");
    assert!((s.0 as i64 - e.0 as i64).abs() <= SUM_BAR_MS);
    assert!((s.1 as i64 - e.1 as i64).abs() <= SUM_BAR_MS);
}

#[test]
#[ignore = "desktop"]
fn audio_sum_parallel_activation_within_budget() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum parallel: no default render device");
        return;
    }
    let children: Vec<_> = (0..8)
        .map(|_| child_idle(15_000).expect("idle child"))
        .collect();
    let pids: Vec<u32> = children.iter().map(|c| c.pid).collect();
    // One activation hangs for 4 s; the other seven do not wait for it.
    dejavu_win::audio::delay_member_activation_for_test(pids[3], 4000);
    let before = member_activations();
    let p = sum_plan(&[Track::mix()], pids.clone());
    let path = tmp("sum_parallel.mp4");
    let _ = std::fs::remove_file(&path);
    let clock = std::time::Instant::now();
    let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture starts");
    let took = clock.elapsed();
    let lags = capture.sum_lags();
    drop(capture);
    drop(children);
    let _ = std::fs::remove_file(&path);
    println!(
        "sum parallel: start took {took:?}, {} members opened",
        lags.len()
    );
    assert_eq!(member_activations(), before + 8);
    assert!(lags.len() >= 7, "a stuck activation cost the others");
    assert!(
        took <= dejavu_win::audio::TRACKS_START_BUDGET + Duration::from_millis(500),
        "start took {took:?}"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_activation_cap_fails_closed() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP activation cap: no default render device");
        return;
    }
    let child = child_idle(8000).expect("idle child");
    dejavu_win::audio::set_activation_leaks_for_test(dejavu_win::audio::MAX_LEAKED_ACTIVATIONS);
    let before = (activations(TrackKind::Mic), member_activations());
    // The exclude route, with the microphone and a Game track.
    let mut p = plan(
        &[Track::mix(), Track::game()],
        child.pid,
        false,
        child.pid,
        0,
    );
    p.mic = true;
    let path = tmp("cap_fail_closed.mp4");
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, &p);
    let state = capture
        .as_ref()
        .map(|c| (c.route().to_string(), c.track_one_held(), c.tracks()));
    std::thread::sleep(Duration::from_millis(1200));
    drop(capture);
    // The sum route at the cap: no member activates, the segment still records.
    let sum = sum_plan(&[Track::mix()], vec![child.pid]);
    let sum_path = tmp("cap_fail_closed_sum.mp4");
    let _ = std::fs::remove_file(&sum_path);
    let sum_capture = AudioLoopback::try_start_plan(&sum_path, &sum);
    let sum_lags = sum_capture.as_ref().map(|c| c.sum_lags());
    drop(sum_capture);
    dejavu_win::audio::set_activation_leaks_for_test(0);
    drop(child);
    let r = Recorded {
        path,
        route: String::new(),
        tracks: TrackSet::default(),
    };
    let _ = std::fs::remove_file(&sum_path);
    let (route, held, tracks) = state.expect("the capture starts at the cap");
    println!("activation cap: {route}");
    assert!(route.contains("failed closed"), "{route}");
    assert!(held, "track 1 is reported as held");
    assert_eq!(titles(&tracks), ["Mix", "Game"]);
    assert_eq!(
        activations(TrackKind::Mic),
        before.0 + 1,
        "the microphone opened"
    );
    assert_eq!(dejavu_win::mf::audio_stream_count(&r.path).unwrap(), 2);
    assert!(stream_ms(&r, 0) >= 1000, "track 1 has its timeline");
    assert_eq!(sum_lags, Some(Vec::new()), "no member at the cap");
    assert_eq!(
        member_activations(),
        before.1,
        "a member was activated at the cap"
    );
}
