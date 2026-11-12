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
    let dir = dejavu_core::testdir::remove_at_exit(
        std::env::temp_dir().join(format!("dejavu-audio-{}", std::process::id())),
    );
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
        route: None,
        route_label: String::new(),
        lost_roots: Vec::new(),
        live: Default::default(),
        apps: Vec::new(),
        game_roots: Vec::new(),
        game_key: None,
        no_slot: Vec::new(),
        devices: Vec::new(),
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
    // Line 1 holds the titles; the route line follows (spike S2).
    assert_eq!(sidecar.lines().next(), Some("Mix,Game"), "{sidecar}");
    assert!(
        dejavu_core::tracks::parse_sidecar(&sidecar).is_some_and(|s| s.route.is_some()),
        "{sidecar}"
    );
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
/// before the onset. `planned`: the endpoint route as the buffer plans it (`mix_pid`
/// 0), whose Game track is measured against track 1; else the plan's own fields (the
/// stamp rule). The onsets' difference in ms, or `None` (SKIP) when the tone does not
/// stand out in the mix.
fn alignment_ms(
    name: &str,
    mix_pid: u32,
    running: bool,
    mover: Option<u32>,
    planned: bool,
) -> Option<i64> {
    let child = if running {
        child_tone_lead(TONE_HZ, 3000, 1000)
    } else {
        child_tone_after(TONE_HZ, 2000, false, 1000)
    }
    .expect("child tone");
    let mover = mover.map(|wait| child_silent_stream(300, wait).expect("silent stream child"));
    let mut p = plan(&[Track::mix(), Track::game()], mix_pid, false, child.pid, 0);
    if planned {
        p.route = Some(TrackOne::Endpoint);
        p.game_roots = vec![child.pid];
    }
    let r = record(name, &p, 4000);
    drop(child);
    drop(mover);
    // 1 ms windows: the bar is 3 ms, and 2 ms windows read a 14 ms offset as 16.
    const W: usize = 1;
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

/// The Game track against track 1 on the endpoint route, as the buffer plans it: the
/// track is measured against track 1's capture, so a tone inside a running stream lands
/// within the owner's 3 ms bar. A tone that opens its stream is held to
/// `PLANNED_NEW_STREAM_MS`: when its first stretch is not measured in time it is written
/// at the provisional lag (owner decision 2026-11-12).
#[test]
#[ignore = "desktop"]
fn audio_tracks_stay_aligned() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP alignment: no default render device");
        return;
    }
    // Both cases run before either is judged, so one failing never hides the other.
    let running = alignment_ms("aligned.mp4", 0, true, None, true);
    let new_stream = alignment_ms("aligned_new_stream.mp4", 0, false, None, true);
    let mut fails = Vec::new();
    for (what, diff, bar) in [
        ("running stream", running, SUM_BAR_MS),
        ("new stream", new_stream, PLANNED_NEW_STREAM_MS),
    ] {
        if let Some(diff) = diff
            && diff > bar
        {
            fails.push(format!("{what}: onsets differ by {diff} ms (bar {bar} ms)"));
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("; "));
}

/// The Game track's bound for a tone that opens its stream on a planned route. With
/// every unmeasured stretch written at the measured default (`set_member_provisional`),
/// 11 runs on the second PC (2026-11-12) read 4 to 6 ms, so 6 ms; a running stream read
/// 0 ms in all 11. Before, when only a member's newest stretch got a value, 20 runs read
/// 0 ms in 15 and 4 to 9 ms in 5.
/// The owner's bar for a provisional stretch is 20 ms (2026-11-12: under the 20 to 45 ms
/// people notice), so the bound is 19 ms, leaving margin over what was read.
const PLANNED_NEW_STREAM_MS: i64 = 19;

/// `audio_tracks_stay_aligned` on the stamp rule alone (no planned route): the mix and
/// the game track hear the child from two different captures, a whole-endpoint mix,
/// whose packets are stamped earlier than the game's process-loopback ones. The rule
/// is a fixed 38 ms against a lag of 24 to 38 ms (spike A7), so these bounds are loose;
/// the buffer always plans a route, so this path is not what ships.
#[test]
#[ignore = "desktop"]
fn audio_tracks_stay_aligned_stamp_rule() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP alignment: no default render device");
        return;
    }
    let running = alignment_ms("aligned_rule.mp4", 0, true, None, false);
    let new_stream = alignment_ms("aligned_rule_new_stream.mp4", 0, false, None, false);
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

/// The bound when the tone opens its own stream against an endpoint mix, on the stamp
/// rule: the process-loopback device places a new stream's first packets only to about
/// one packet. 10 runs on the second PC (2026-11-12) read 3 to 16 ms (six of them 14 to
/// 16 ms), so 16 ms.
/// The owner's bar for a provisional stretch is 20 ms (2026-11-12: under the 20 to 45 ms
/// people notice), so the bound is 19 ms, leaving margin over what was read.
const NEW_STREAM_MS: i64 = 19;

/// The same against a process-loopback mix, whose stamps agree with the track's: 10 runs
/// on the second PC (2026-11-12) read 1 to 3 ms. This mix does not ship (it is the
/// monitor-mode reference), so 5 ms leaves two packet-phase ms over what was read.
const VAD_NEW_STREAM_MS: i64 = 5;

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
    let running = alignment_ms("aligned_vad.mp4", idle.pid, true, None, false);
    let new_stream = alignment_ms("aligned_vad_new_stream.mp4", idle.pid, false, None, false);
    let mut fails = Vec::new();
    if let Some(diff) = running
        && diff > 10
    {
        fails.push(format!("process-loopback mix: onsets differ by {diff} ms"));
    }
    if let Some(diff) = new_stream
        && diff > VAD_NEW_STREAM_MS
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
    let diff = alignment_ms("aligned_move.mp4", idle.pid, true, Some(800), false);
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

/// A Mix-alone segment whose track 1 is a process-loopback capture writes its route in
/// a sidecar of one title (spike S2: the save moves its audio by the route's lag), the
/// exclude route as `exclude`, the include of one app as `app-only`. The file keeps
/// one stream.
#[test]
#[ignore = "desktop"]
fn audio_process_loopback_mix_alone_writes_its_route() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP route sidecar: no default render device");
        return;
    }
    for (name, include, want) in [
        ("exclude", false, dejavu_core::tracks::RouteKind::Exclude),
        ("include", true, dejavu_core::tracks::RouteKind::AppOnly),
    ] {
        let path = tmp(&format!("route_sidecar_{name}.mp4"));
        let capture = AudioLoopback::try_start(&path, std::process::id(), include, true, false)
            .expect("capture");
        let route = capture.route().to_string();
        assert_eq!(titles(&capture.tracks()), ["Mix"]);
        std::thread::sleep(Duration::from_millis(500));
        drop(capture);
        let side = dejavu_core::naming::tracks_sidecar(&path);
        let text = std::fs::read_to_string(&side).unwrap_or_default();
        println!("route sidecar {name}: {route}: {text:?}");
        let parsed = dejavu_core::tracks::parse_sidecar(&text).expect("a sidecar that parses");
        assert_eq!(parsed.route, Some(want), "{name}: {route}");
        assert_eq!(parsed.tracks.len(), 1);
        assert_eq!(dejavu_win::mf::audio_stream_count(&path).unwrap(), 1);
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&path);
    }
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

/// `record` for a sum segment; prints the members' lags (ms) and whether track 1 was
/// held, both read just before the segment ends.
fn record_sum(name: &str, plan: &AudioPlan, ms: u64) -> Recorded {
    record_sum_lags(name, plan, ms).0
}

/// `record_sum`, and every lag each member showed while the segment ran, in ms, read
/// every 50 ms (a change only; with the time in ms it was first seen). `sum_lags` is the
/// newest stretch's lag, and a stream that ends leaves a last stretch with none, so the
/// value at the segment's end does not say whether a member was measured.
fn record_sum_lags(name: &str, plan: &AudioPlan, ms: u64) -> (Recorded, Vec<Vec<(u64, f64)>>) {
    let path = tmp(name);
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, plan).expect("capture starts");
    let route = capture.route().to_string();
    let tracks = capture.tracks();
    let began = std::time::Instant::now();
    let mut seen: Vec<Vec<(u64, f64)>> = Vec::new();
    let lags = loop {
        let at = began.elapsed().as_millis() as u64;
        let lags = capture
            .sum_lags()
            .iter()
            .map(|l| l.map(|f| f / 48.0))
            .collect::<Vec<Option<f64>>>();
        seen.resize(seen.len().max(lags.len()), Vec::new());
        for (m, l) in lags.iter().enumerate() {
            if let Some(l) = *l
                && seen[m].last().is_none_or(|(_, last)| *last != l)
            {
                seen[m].push((at, l));
            }
        }
        if at >= ms {
            break lags;
        }
        std::thread::sleep(Duration::from_millis(50.min(ms - at)));
    };
    println!(
        "{name}: member lags {lags:.2?} ms, seen (at ms, lag ms) {seen:.2?}, held {}, wants a new segment {}",
        capture.track_one_held(),
        capture.wants_new_segment()
    );
    drop(capture);
    (
        Recorded {
            path,
            route,
            tracks,
        },
        seen,
    )
}

/// The include-against-endpoint lags measured on the two PCs run from 21.6 to 33.7 ms
/// (spike S1, design section 7); a "measured" lag outside this is a wrong place.
const SUM_LAG_BAND_MS: std::ops::RangeInclusive<f64> = 19.0..=37.0;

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
fn audio_sum_quiet_member_is_heard_from_the_segment_start() {
    // Owner decision 2026-11-12: sound is never dropped to keep the 3 ms bar. A quiet
    // member under a louder one scores low against the reference and may not be
    // measured for a while; it is written at the provisional lag meanwhile, so track 1
    // holds it from the segment's first window on.
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum quiet member: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    let quiet = dejavu_win::testutil::child_tone_marked(660.0, 9000, true).expect("quiet member");
    let loud = dejavu_win::testutil::child_tone_marked(1000.0, 9000, false).expect("loud member");
    // Both play before the segment starts.
    std::thread::sleep(Duration::from_millis(600));
    let p = sum_plan(&[Track::mix(), Track::game()], vec![quiet.pid, loud.pid]);
    let (r, lags) = record_sum_lags("sum_quiet_member.mp4", &p, 4000);
    drop(quiet);
    drop(loud);
    // The quiet tone's marker also matches the louder tone's marker, wherever that one
    // sits: a lag taken there (12.35 ms, measured once) is a wrong place.
    assert!(
        lags[0].iter().all(|(_, l)| SUM_LAG_BAND_MS.contains(l)),
        "the quiet member was measured at {:.2?} ms",
        lags[0]
    );
    let windows = |stream: usize| {
        dejavu_win::mf::stream_tone_windows(&r.path, stream, 660.0, 250).expect("tone windows")
    };
    let (s, e) = (windows(0), windows(1));
    let _ = std::fs::remove_file(&r.path);
    println!(
        "sum quiet member: 660 Hz in track 1 {s:.5?}, on the endpoint {e:.5?}; {}",
        r.route
    );
    assert!(r.route.contains("sum of 2 app captures"), "{}", r.route);
    let n = s.len().min(e.len());
    assert!(n >= 12, "track 1 ran 4 s");
    if e[..n - 1].iter().any(|v| *v < DUAL_MEASURABLE / 4.0) {
        println!("SKIP sum quiet member: the quiet tone is not measurable on the default device");
        return;
    }
    // Every window but the last (the members stop while the tail is written).
    for k in 0..n - 1 {
        assert!(
            s[k] > e[k] / 2.0,
            "the quiet member is missing from track 1 in window {k} ({} ms)",
            k * 250
        );
    }
}

/// A quiet member's sound is where the endpoint has it while a louder member plays:
/// within the owner's 3 ms once the member is measured, and within the provisional
/// lag's reach (`SUM_PROVISIONAL_MS`) while it is not. The quiet member is the probe's
/// `apps member 1` (a sweep 1.75 s in, then a 100 ms 660 Hz burst at 3.7 s); the
/// louder one a steady marked 1 kHz tone at twice its peak. The burst's start is read
/// by `tone_onset_ms`, which the louder tone does not move (proved on known offsets in
/// `mf::tests::tone_onset_reads_a_known_offset_under_a_louder_tone`).
#[test]
#[ignore = "desktop"]
fn audio_sum_quiet_member_onset_matches_the_endpoint() {
    /// The provisional lag is at most 6.1 ms from a true one (27.65 ms against 21.6 to
    /// 33.7 ms), plus the reading's 1 ms.
    const SUM_PROVISIONAL_MS: f64 = 7.5;
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum quiet onset: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    let loud = dejavu_win::testutil::child_tone_marked(1000.0, 9000, false).expect("loud member");
    // The louder tone plays before the segment starts.
    std::thread::sleep(Duration::from_millis(600));
    let quiet = child_member(1).expect("quiet member");
    let p = sum_plan(&[Track::mix(), Track::game()], vec![quiet.pid, loud.pid]);
    let (r, lags) = record_sum_lags("sum_quiet_onset.mp4", &p, 6200);
    drop(quiet);
    drop(loud);
    assert!(r.route.contains("sum of 2 app captures"), "{}", r.route);
    let onset = |stream: usize| {
        dejavu_win::mf::stream_tone_onset_ms(&r.path, stream, 660.0).expect("tone onset")
    };
    let (sum, endpoint) = (onset(0), onset(1));
    println!(
        "sum quiet onset: 660 Hz (start ms, top level) in track 1 {sum:.5?}, on the endpoint {endpoint:.5?}; lags {lags:.2?} ms; {}",
        r.route
    );
    let Some((e_ms, e_top)) = endpoint.filter(|(_, top)| *top >= DUAL_MEASURABLE / 4.0) else {
        println!("SKIP sum quiet onset: the burst is not measurable on the default device");
        return;
    };
    let (s_ms, s_top) = sum.expect("the quiet member's burst in track 1");
    assert!(
        s_top > e_top / 2.0,
        "the quiet member's burst is missing from track 1"
    );
    let off = s_ms - e_ms;
    assert!(
        lags[0].iter().all(|(_, l)| SUM_LAG_BAND_MS.contains(l)),
        "the quiet member was measured at {:.2?} ms",
        lags[0]
    );
    match lags[0].last() {
        Some((_, l)) => {
            println!("sum quiet onset: measured at {l:.2} ms, the burst is {off:.2} ms off");
            assert!(
                off.abs() <= SUM_BAR_MS as f64,
                "a measured quiet member's burst is {off:.2} ms off the endpoint capture"
            );
        }
        None => {
            println!(
                "NOT MEASURED sum quiet onset: the quiet member stayed on the provisional lag, the burst is {off:.2} ms off; the 3 ms bar was not exercised"
            );
            assert!(
                off.abs() <= SUM_PROVISIONAL_MS,
                "a provisional quiet member's burst is {off:.2} ms off the endpoint capture"
            );
        }
    }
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
    const CAP_LINE: &str = "activations timed out; no new app capture starts this session";
    let cap_lines = log_count(CAP_LINE);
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
    let sum_state = sum_capture
        .as_ref()
        .map(|c| (c.route().to_string(), c.track_one_held()));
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
    let (sum_route, sum_held) = sum_state.expect("the sum segment starts at the cap");
    println!("activation cap, sum: {sum_route}");
    assert!(sum_route.contains("failed closed"), "{sum_route}");
    assert!(sum_held, "a sum without a member is reported as held");
    assert_eq!(
        log_count(CAP_LINE),
        cap_lines + 1,
        "the cap is logged once, however many activations it refuses"
    );
}

// Stage 4b, P7: a sum member split around a kept-out child, a Discord client refused
// by the join, and the fail-closed route. The apps kept out are copies of the probe
// under another process name (`testutil::child_named`), so they are matched by name as
// the real ones are. The plans come from `audio_route::plan_track_one` over this PC's
// real process list.

use dejavu_core::apps::{self, AppState};
use dejavu_core::audio_route::{self, RoutePlan, SessionRow, Snapshot};
use dejavu_win::testutil::{ChildProc, child_named, child_tree};

/// A real Discord client name: the copy of the probe run under it is a Discord client
/// to every name check (`config::is_discord_name`), with no key listed anywhere.
const DISCORD_STAND_IN: &str = "DiscordPTB";

/// One log file for the whole test binary: the logger is process-global.
fn log_file() -> &'static std::path::Path {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let p = dejavu_core::testdir::remove_at_exit(
            std::env::temp_dir().join(format!("dejavu-audio-log-{}.txt", std::process::id())),
        );
        let _ = std::fs::remove_file(&p);
        dejavu_core::log::init(p.clone());
        p
    })
}

/// How many log lines hold `needle`.
fn log_count(needle: &str) -> usize {
    std::fs::read_to_string(log_file())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(needle))
        .count()
}

/// Until dropped, a join takes DejaVu for somebody else: the stand-ins and members
/// are children of the test process, and DejaVu's own tree never joins.
struct JoinAsStranger;

impl JoinAsStranger {
    fn on() -> JoinAsStranger {
        dejavu_win::audio::join_self_pid_for_test(0);
        JoinAsStranger
    }
}

impl Drop for JoinAsStranger {
    fn drop(&mut self) {
        dejavu_win::audio::join_self_pid_for_test(u32::MAX);
    }
}

/// Track 1's route as the buffer plans it, over the real process list: the apps in
/// `off` are Off, everything else is as a fresh install has it. `sum_allowed` false is
/// what the caller passes when the sum cannot start (the activation cap). Also the keys
/// kept out, for `LiveApps`.
fn planned(
    off: &[&str],
    sessions: &[SessionRow],
    self_pid: u32,
    sum_allowed: bool,
) -> (RoutePlan, Vec<String>) {
    let c = dejavu_core::config::Config::defaults(std::env::temp_dir());
    let mut map = apps::initial(&c);
    for key in off {
        assert!(apps::set_state(&mut map, key, AppState::Off, true), "{key}");
    }
    let rows = dejavu_win::native::process_rows().expect("the process list");
    let snap = Snapshot {
        rows: &rows,
        sessions,
        self_pid,
    };
    let plan = audio_route::plan_track_one(&map, &c, &snap, true, None, None, sum_allowed);
    (plan, audio_route::kept_out_keys(&map, &c, None))
}

/// The capture plan for a planned route.
fn routed(tracks: &[Track], p: &RoutePlan, k_keys: Vec<String>) -> AudioPlan {
    let mut a = plan(tracks, 0, false, 0, 0);
    a.route = Some(p.track_one.clone());
    a.route_label = p.label.clone();
    a.lost_roots = p.lost_roots.clone();
    let live = Arc::new(LiveApps::default());
    *live.k_keys.write().unwrap() = k_keys;
    a.live = live;
    a
}

/// The names of the two stand-in apps of a fail-closed test; the first sorts first, so
/// it is the tree the route excludes.
fn stand_ins() -> (String, String) {
    let me = std::process::id();
    (
        format!("dejavu-standin-a-{me}"),
        format!("dejavu-standin-b-{me}"),
    )
}

/// The fail-closed plan for two running stand-ins that are Off while the sum cannot
/// start: the exclude route on the first, held while the second runs. Another app kept
/// out on this PC (a real Discord client) changes that plan: its tree is the one
/// excluded and both stand-ins are held. With `alone` the test needs the hold to end
/// with the second stand-in, so that plan is `None` (after a SKIP line); without it any
/// fail-closed plan that holds for the second stand-in will do.
fn fail_closed_plan(
    what: &str,
    first: &ChildProc,
    second: &ChildProc,
    alone: bool,
) -> Option<AudioPlan> {
    let (a_key, b_key) = stand_ins();
    let (p, keys) = planned(&[&a_key, &b_key], &[], std::process::id(), false);
    let want = TrackOne::FailClosed {
        root: first.pid,
        held_roots: vec![second.pid],
        held: vec![b_key],
    };
    let holds = matches!(
        &p.track_one,
        TrackOne::FailClosed { held_roots, .. } if held_roots.contains(&second.pid)
    );
    if p.track_one != want && (alone || !holds) {
        println!(
            "SKIP {what}: another app is kept out on this PC (a Discord client?), the route is {:?}",
            p.track_one
        );
        return None;
    }
    if p.track_one != want {
        println!(
            "{what}: another app is kept out on this PC too: {}",
            p.label
        );
    }
    Some(routed(&[Track::mix()], &p, keys))
}

/// The level of `hz` in each half second of a file's first audio stream.
fn half_seconds(path: &std::path::Path, hz: f64) -> Vec<f64> {
    dejavu_win::mf::stream_tone_windows(path, 0, hz, 500).expect("tone windows")
}

fn top(v: &[f64]) -> f64 {
    v.iter().copied().fold(0.0, f64::max)
}

fn low(v: &[f64]) -> f64 {
    v.iter().copied().fold(f64::MAX, f64::min)
}

/// `testutil::child_tree` itself (silent): the children are the parent's, under their
/// own names, and end with it.
#[test]
#[ignore = "desktop"]
fn audio_child_tree_ends_with_its_parent() {
    let name = format!("dejavu-standin-tree-{}", std::process::id());
    let (app, pids) = child_tree(&[
        (Some(name.as_str()), &["idle", "30000"]),
        (None, &["idle", "30000"]),
    ])
    .expect("an app with two children");
    let rows = dejavu_win::native::process_rows().expect("the process list");
    let row = |pid: u32| rows.iter().find(|r| r.0 == pid).cloned().expect("a child");
    assert_eq!(row(pids[0]).1, app.pid);
    assert_eq!(row(pids[1]).1, app.pid);
    assert_eq!(apps::app_key(&row(pids[0]).2), apps::app_key(&name));
    assert_eq!(
        apps::app_key(&row(pids[1]).2).as_deref(),
        Some("dejavu-probe")
    );
    drop(app);
    let clock = std::time::Instant::now();
    let left = loop {
        let rows = dejavu_win::native::process_rows().expect("the process list");
        let left: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|p| rows.iter().any(|r| r.0 == *p))
            .collect();
        if left.is_empty() || clock.elapsed() > Duration::from_secs(3) {
            break left;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(left.is_empty(), "children outlived their parent: {left:?}");
}

/// An app whose tree holds a Discord client is split: its clean child is the member,
/// the client under it is not heard, and the app itself is logged as lost.
#[test]
#[ignore = "desktop"]
fn audio_sum_split_member_keeps_k_child_out() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum split: no default render device");
        return;
    }
    const LOST_LINE: &str = "dejavu-probe runs an app kept out of track 1";
    let lost_lines = log_count(LOST_LINE);
    let _tee = ReferenceTee::on();
    // The app: a probe parent with a stand-in Discord child (880 Hz from 2.5 s after its
    // start, for 3 s) and a clean child (a member's sweep, then its 1 kHz tone).
    let (app, pids) = child_tree(&[
        (
            Some(DISCORD_STAND_IN),
            &["tone", "880", "3000", "dual", "wait", "2500"],
        ),
        (None, &["apps", "member", "0"]),
    ])
    .expect("an app with a Discord child and a clean child");
    let (discord, clean) = (pids[0], pids[1]);
    // The clean child's session is the app's (same key, the parent on top). DejaVu is
    // somebody else here: the test process is the app's parent.
    let session = SessionRow {
        pid: clean,
        key: "dejavu-probe".into(),
        active: true,
        system_sounds: false,
        multi_process: false,
        device: String::new(),
        on_default: true,
    };
    let (p, keys) = planned(&[], &[session], 0, true);
    println!(
        "sum split: app {}, Discord child {discord}, clean child {clean}; {}; lost {:?}",
        app.pid, p.label, p.lost_roots
    );
    assert_eq!(
        p.track_one,
        TrackOne::Sum {
            members: vec![clean]
        },
        "the app is split into its clean child"
    );
    assert_eq!(p.lost_roots, ["dejavu-probe"]);
    let before = member_activations();
    let a = routed(&[Track::mix(), Track::game()], &p, keys);
    let r = record_sum("sum_split.mp4", &a, 6000);
    drop(app);
    assert_eq!(member_activations(), before + 1, "one include capture");
    assert!(r.route.contains("sum of 1 app"), "{}", r.route);
    assert_eq!(
        log_count(LOST_LINE),
        lost_lines + 1,
        "the split app is logged as lost, once"
    );
    let (s880, e880) = (tone_top(&r, 0, 880.0), tone_top(&r, 1, 880.0));
    let (s1k, e1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!(
        "sum split: 880 Hz {s880:.6} in track 1, {e880:.6} on the endpoint; 1 kHz {s1k:.5} and {e1k:.5}"
    );
    if e880 < DUAL_MEASURABLE / 4.0 || e1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP sum split: the tones are not measurable on the default device");
        return;
    }
    assert!(
        s880 < e880 / 10.0,
        "the Discord child is in track 1 (20 dB)"
    );
    assert!(s1k > e1k / 2.0, "the clean child is missing from track 1");
}

/// A process named like a Discord client asks to join the sum, silent and then while
/// it plays: never activated, never a member, never heard, with no key listed for it.
/// An ordinary app posted on the same channel joins and is heard.
#[test]
#[ignore = "desktop"]
fn audio_mid_segment_join_refuses_discord() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP join refusal: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    let live = Arc::new(LiveApps::default());
    let mut p = sum_plan(&[Track::mix(), Track::game()], Vec::new());
    p.live = Arc::clone(&live);
    let path = tmp("sum_join_discord.mp4");
    let _ = std::fs::remove_file(&path);
    let before = member_activations();
    let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture starts");
    let join = live
        .join_tx
        .lock()
        .unwrap()
        .clone()
        .expect("the sum segment takes joins");
    // Without this the stand-in would be refused as a child of DejaVu's own process,
    // and its name would never be looked at.
    let _stranger = JoinAsStranger::on();
    // The member's sweep (1.5 s) and the start of its 1 kHz tone (3.6 s) are the sounds
    // it is measured on, so nothing else plays then: under the stand-in's 660 Hz at the
    // same level the match scores near the bar (0.69 measured, 0.5 needed), and a join
    // that missed the sweep was then never written. The stand-in starts 1.1 s after the
    // member, is silent for 3 s, then plays 660 Hz for 3 s (from about 4.1 s on the
    // member's clock).
    let member = child_member(0).expect("member child");
    join.send(member.pid).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let discord = child_named(
        DISCORD_STAND_IN,
        &["tone", "660", "3000", "dual", "wait", "3000"],
    )
    .expect("stand-in Discord");
    join.send(discord.pid).unwrap();
    std::thread::sleep(Duration::from_millis(3700));
    // Again while it plays, as the session watcher would post it.
    join.send(discord.pid).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let members = live.members.read().unwrap().clone();
    let wants = capture.wants_new_segment();
    let held = capture.track_one_held();
    drop(capture);
    let member_pid = member.pid;
    drop(member);
    drop(discord);
    let r = Recorded {
        path,
        route: String::new(),
        tracks: TrackSet::default(),
    };
    assert_eq!(
        member_activations(),
        before + 1,
        "only the ordinary app was activated"
    );
    assert_eq!(members, [member_pid], "the Discord client became a member");
    assert!(!wants && !held, "a refused join changes nothing else");
    let (s660, e660) = (tone_top(&r, 0, 660.0), tone_top(&r, 1, 660.0));
    let (s1k, e1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!(
        "join refusal: 660 Hz {s660:.6} in track 1, {e660:.6} on the endpoint; 1 kHz {s1k:.5} and {e1k:.5}"
    );
    // Both tones are played at `TONE_PEAK_DUAL`, so a quiet endpoint here is a failure,
    // never a pass that checked nothing.
    assert!(
        e660 >= DUAL_MEASURABLE / 4.0 && e1k >= DUAL_MEASURABLE / 4.0,
        "the tones are not on the default device: 660 Hz {e660:.6}, 1 kHz {e1k:.6}"
    );
    assert!(
        s660 < e660 / 10.0,
        "the Discord client is heard in track 1 (20 dB)"
    );
    assert!(s1k > e1k / 2.0, "the joined app is not heard in track 1");
}

/// The fail-closed route: track 1's system part is closed while the second kept-out
/// app runs, that app's own sound never reaches track 1 (its last second and a half
/// before it exits included), and the system part is back once it is gone.
#[test]
#[ignore = "desktop"]
fn audio_fail_closed_mutes_while_second_k_runs() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP fail closed: no default render device");
        return;
    }
    const HELD_LINE: &str = "this route cannot leave it out";
    let held_lines = log_count(HELD_LINE);
    let (a_key, b_key) = stand_ins();
    let first = child_named(&a_key, &["idle", "20000"]).expect("first stand-in");
    // The second one plays 660 Hz from 1 s after its start for 3 s, then exits.
    let mut second = child_named(&b_key, &["tone", "660", "3000", "dual", "wait", "1000"])
        .expect("second stand-in");
    let Some(p) = fail_closed_plan("fail closed", &first, &second, true) else {
        return;
    };
    let (guarded_path, reference_path) = (tmp("fail_closed.mp4"), tmp("fail_closed_ref.mp4"));
    let _ = std::fs::remove_file(&guarded_path);
    let _ = std::fs::remove_file(&reference_path);
    let guarded = AudioLoopback::try_start_plan(&guarded_path, &p).expect("guarded capture");
    let reference =
        AudioLoopback::try_start(&reference_path, 0, false, true, false).expect("reference");
    let route = guarded.route().to_string();
    // Our 440 Hz from 0.5 to 3.3 s, while the second app runs.
    std::thread::sleep(Duration::from_millis(500));
    let ours = Tone::play_dual();
    std::thread::sleep(Duration::from_millis(1500));
    let (held, wants) = (guarded.track_one_held(), guarded.wants_new_segment());
    std::thread::sleep(Duration::from_millis(1300));
    drop(ours);
    // The second app's tone ends near 3.8 s and the app with it; the guard sees that
    // within a second. Our 440 Hz again from 6.0 to 8.2 s.
    std::thread::sleep(Duration::from_millis(2700));
    let gone = !second.alive();
    let ours = Tone::play_dual();
    std::thread::sleep(Duration::from_millis(2200));
    let (held_after, wants_after) = (guarded.track_one_held(), guarded.wants_new_segment());
    drop(ours);
    std::thread::sleep(Duration::from_millis(500));
    drop(guarded);
    drop(reference);
    drop(second);
    drop(first);
    let (g440, r440) = (
        half_seconds(&guarded_path, TONE_HZ),
        half_seconds(&reference_path, TONE_HZ),
    );
    let (g660, r660) = (
        half_seconds(&guarded_path, CHILD_HZ),
        half_seconds(&reference_path, CHILD_HZ),
    );
    let _ = std::fs::remove_file(&guarded_path);
    let _ = std::fs::remove_file(&reference_path);
    println!("fail closed: {route}");
    println!("fail closed: 440 Hz guarded {g440:.5?}, unguarded {r440:.5?}");
    println!("fail closed: 660 Hz guarded {g660:.5?}, unguarded {r660:.5?}");
    assert!(route.contains("held while"), "{route}");
    assert!(
        held,
        "track 1 is reported as held while the second app runs"
    );
    assert!(!wants, "a held track 1 asks for no new segment");
    assert!(gone, "the second stand-in ended with its tone");
    assert!(!held_after, "the hold ends with the second app");
    assert!(!wants_after, "the end of a hold asks for no new segment");
    assert_eq!(
        log_count(HELD_LINE),
        held_lines + 1,
        "the hold is logged once"
    );
    assert!(
        g440.len() >= 16 && r440.len() >= 16,
        "both captures ran 8 s"
    );
    // Windows 2 to 4 are 1.0 to 2.5 s (our tone, the second app running); windows 13
    // and 14 are 6.5 to 7.5 s (our tone again, the second app gone for 2.5 s).
    let (while_ref, after_ref) = (low(&r440[2..=4]), low(&r440[13..=14]));
    let heard = top(&r660);
    if while_ref < DUAL_MEASURABLE || after_ref < DUAL_MEASURABLE || heard < DUAL_MEASURABLE {
        println!("SKIP fail closed: the tones are not measurable unguarded");
        return;
    }
    assert!(
        top(&g440[2..=4]) < while_ref / 10.0,
        "system audio in track 1 while the second app runs"
    );
    assert!(
        top(&g660) < heard / 10.0,
        "the second app's own sound reached track 1"
    );
    assert!(
        low(&g440[13..=14]) > after_ref / 2.0,
        "the system audio is not back once the second app is gone"
    );
}

/// A kept-out app the route cannot separate holds track 1; it never asks for a new
/// segment, so the buffer's timer loop (polled here as it polls, every 250 ms, with its
/// 5 s gap between early rotations) rotates early at most once in 30 s. Silent.
#[test]
#[ignore = "desktop"]
fn audio_fail_closed_never_rotates() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP fail closed rotation: no default render device");
        return;
    }
    let (a_key, b_key) = stand_ins();
    let first = child_named(&a_key, &["idle", "45000"]).expect("first stand-in");
    let second = child_named(&b_key, &["idle", "45000"]).expect("second stand-in");
    let span = Duration::from_secs(30);
    let clock = std::time::Instant::now();
    let mut last_early: Option<std::time::Instant> = None;
    let (mut rotations, mut segments, mut polls, mut held_polls) = (0, 0, 0, 0);
    while clock.elapsed() < span {
        // Every segment is planned afresh, as the buffer plans it.
        let Some(p) = fail_closed_plan("fail closed rotation", &first, &second, false) else {
            return;
        };
        let path = tmp(&format!("fail_closed_rotation_{segments}.mp4"));
        let _ = std::fs::remove_file(&path);
        let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture starts");
        segments += 1;
        while clock.elapsed() < span {
            std::thread::sleep(Duration::from_millis(250));
            polls += 1;
            held_polls += capture.track_one_held() as u32;
            let gap_over = last_early.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            if capture.wants_new_segment() && gap_over {
                rotations += 1;
                last_early = Some(std::time::Instant::now());
                break;
            }
        }
        drop(capture);
        let _ = std::fs::remove_file(&path);
    }
    drop(second);
    drop(first);
    println!(
        "fail closed rotation: {rotations} early rotation(s), {segments} segment(s), held in {held_polls} of {polls} polls"
    );
    assert!(rotations <= 1, "{rotations} early rotations in 30 s");
    assert!(
        held_polls * 10 >= polls * 9,
        "track 1 was held in {held_polls} of {polls} polls"
    );
}

/// The measurement the session-activity refinement would need: a second kept-out app
/// that is running but silent starts a 660 Hz sound mid-segment. Under the strict rule
/// (held while it runs, playing or not) none of that onset is in track 1, 10 runs.
#[test]
#[ignore = "desktop"]
fn audio_fail_closed_second_client_onset_not_in_track1() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP onset: no default render device");
        return;
    }
    let (a_key, b_key) = stand_ins();
    let mut measured = 0;
    for run in 0..10 {
        let first = child_named(&a_key, &["idle", "15000"]).expect("first stand-in");
        // Silent for 1.5 s, then 660 Hz.
        let second =
            child_named(&b_key, &["tone", "660", "3000", "wait", "1500"]).expect("second stand-in");
        let Some(p) = fail_closed_plan("onset", &first, &second, false) else {
            return;
        };
        let (guarded_path, reference_path) = (tmp("onset.mp4"), tmp("onset_ref.mp4"));
        let _ = std::fs::remove_file(&guarded_path);
        let _ = std::fs::remove_file(&reference_path);
        let guarded = AudioLoopback::try_start_plan(&guarded_path, &p).expect("guarded capture");
        let reference =
            AudioLoopback::try_start(&reference_path, 0, false, true, false).expect("reference");
        std::thread::sleep(Duration::from_millis(3500));
        let (held, wants) = (guarded.track_one_held(), guarded.wants_new_segment());
        drop(guarded);
        drop(reference);
        drop(second);
        drop(first);
        let (g660, r660) = (
            top(&half_seconds(&guarded_path, CHILD_HZ)),
            top(&half_seconds(&reference_path, CHILD_HZ)),
        );
        let peak = top(&stream_peaks(&guarded_path, 0, 100 * 10_000).expect("peaks"));
        let _ = std::fs::remove_file(&guarded_path);
        let _ = std::fs::remove_file(&reference_path);
        println!(
            "onset run {run}: 660 Hz {g660:.6} in track 1, {r660:.6} unguarded; track 1 peak {peak:.6}"
        );
        assert!(held, "run {run}: track 1 is not held");
        assert!(!wants, "run {run}: a held track 1 asked for a new segment");
        if r660 < 0.0005 {
            println!("SKIP onset run {run}: the onset is not measurable unguarded");
            continue;
        }
        measured += 1;
        assert!(
            g660 < r660 / 10.0,
            "run {run}: the second client's onset is in track 1"
        );
        // No microphone in this plan: a held track 1 is silence altogether.
        assert!(peak < 0.001, "run {run}: track 1 peaks at {peak}");
    }
    if measured < 10 {
        println!("SKIP onset: only {measured} of 10 runs were measurable");
    }
}

// ---- stage 4b P8: Own app tracks, live mutes, the slot cap, the Mix copy ----

use dejavu_core::tracks::{AppTrackWant, MAX_AUDIO_TRACKS, plan_slots};
use dejavu_win::audio::MIX_COPY_LAST;

/// The process name of a stand-in app set to Own, unique to this run.
fn own_name(what: &str) -> String {
    format!("dejavu-own-{what}-{}", std::process::id())
}

/// The key of a stand-in's process name.
fn key_of(name: &str) -> String {
    apps::app_key(name).expect("a key")
}

/// Track 1's route over the real process list with nothing set Off (a Discord client
/// running on this PC is kept out, as the buffer keeps it out). DejaVu is somebody
/// else here: the stand-ins are children of the test process.
fn own_route() -> (RoutePlan, Vec<String>) {
    planned(&[], &[], 0, true)
}

/// An Own entry for `roots`, each split as the buffer splits it
/// (`audio_route::own_capture_roots` against the route's K).
fn own_entry(
    t: Track,
    roots: &[u32],
    keys: &[String],
    p: &RoutePlan,
) -> (Track, Vec<u32>, Vec<String>) {
    let rows = dejavu_win::native::process_rows().expect("the process list");
    let mut out = Vec::new();
    for r in roots {
        out.extend(audio_route::own_capture_roots(*r, &p.k, &rows, 0).0);
    }
    (t, out, keys.to_vec())
}

/// Records `plan` for `ms`, calling `mid` once at `mid_ms`.
fn record_with(name: &str, plan: &AudioPlan, ms: u64, mid_ms: u64, mid: impl FnOnce()) -> Recorded {
    let path = tmp(name);
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, plan).expect("capture starts");
    let route = capture.route().to_string();
    let tracks = capture.tracks();
    std::thread::sleep(Duration::from_millis(mid_ms.min(ms)));
    mid();
    std::thread::sleep(Duration::from_millis(ms.saturating_sub(mid_ms)));
    drop(capture);
    Recorded {
        path,
        route,
        tracks,
    }
}

/// An Own app's track holds its sound (placed by a measured lag), and track 1 holds it
/// too.
#[test]
#[ignore = "desktop"]
fn audio_own_app_gets_its_track() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP own track: no default render device");
        return;
    }
    let name = own_name("app");
    let app = child_named(&name, &["apps", "member", "0"]).expect("the app");
    let (p, keys) = own_route();
    let mut a = routed(
        &[Track::mix(), Track::app(&key_of(&name), "probe")],
        &p,
        keys,
    );
    a.apps = vec![own_entry(
        Track::app(&key_of(&name), "probe"),
        &[app.pid],
        &[key_of(&name)],
        &p,
    )];
    let before = activations(TrackKind::App);
    let r = record_with("own_app.mp4", &a, 6500, 0, || {});
    drop(app);
    println!("own track: {}", r.route);
    assert_eq!(
        activations(TrackKind::App),
        before + 1,
        "one include capture"
    );
    assert_eq!(titles(&r.tracks), ["Mix", "probe"]);
    let sidecar = std::fs::read_to_string(dejavu_core::naming::tracks_sidecar(&r.path)).unwrap();
    assert!(sidecar.starts_with("Mix,probe"), "{sidecar}");
    let (m1k, o1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!("own track: 1 kHz {m1k:.5} in track 1, {o1k:.5} in its own track");
    if m1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP own track: the tone is not measurable in track 1");
        return;
    }
    assert!(o1k > m1k / 2.0, "the app's track holds its sound");
}

/// A Discord client set to Own: its own track holds it, track 1 never does.
#[test]
#[ignore = "desktop"]
fn audio_own_discord_is_its_track_only() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP Discord own: no default render device");
        return;
    }
    let discord = child_named(DISCORD_STAND_IN, &["apps", "member", "0"]).expect("stand-in");
    let (p, keys) = own_route();
    let mut a = routed(&[Track::mix(), Track::discord()], &p, keys);
    a.apps = vec![own_entry(
        Track::discord(),
        &[discord.pid],
        &[key_of(DISCORD_STAND_IN)],
        &p,
    )];
    let r = record_with("own_discord.mp4", &a, 6500, 0, || {});
    drop(discord);
    println!("Discord own: {}", r.route);
    let (m1k, d1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!("Discord own: 1 kHz {m1k:.6} in track 1, {d1k:.5} in the Discord track");
    if d1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP Discord own: the tone is not measurable in the Discord track");
        return;
    }
    assert!(m1k < d1k / 10.0, "Discord reached track 1 (20 dB)");
}

/// Two Discord clients set to Own share one `Discord` track that holds both.
#[test]
#[ignore = "desktop"]
fn audio_two_discord_clients_one_track() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP two clients: no default render device");
        return;
    }
    let first = child_named(DISCORD_STAND_IN, &["apps", "member", "0"]).expect("first");
    let second = child_named("DiscordCanary", &["apps", "member", "1"]).expect("second");
    let (p, keys) = own_route();
    let mut a = routed(&[Track::mix(), Track::discord()], &p, keys);
    a.apps = vec![own_entry(
        Track::discord(),
        &[first.pid, second.pid],
        &[key_of(DISCORD_STAND_IN), key_of("DiscordCanary")],
        &p,
    )];
    let r = record_with("own_two_discord.mp4", &a, 6500, 0, || {});
    drop(second);
    drop(first);
    println!("two clients: {}", r.route);
    assert_eq!(dejavu_win::mf::audio_stream_count(&r.path).unwrap(), 2);
    assert_eq!(titles(&r.tracks), ["Mix", "Discord"]);
    let (m1k, d1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    let (m660, d660) = (tone_top(&r, 0, 660.0), tone_top(&r, 1, 660.0));
    println!(
        "two clients: 1 kHz {m1k:.6} / {d1k:.5}, 660 Hz {m660:.6} / {d660:.5} (track 1 / Discord)"
    );
    if d1k < DUAL_MEASURABLE / 4.0 || d660 < DUAL_MEASURABLE / 4.0 {
        println!("SKIP two clients: the tones are not measurable in the Discord track");
        return;
    }
    assert!(
        m1k < d1k / 10.0 && m660 < d660 / 10.0,
        "a client reached track 1"
    );
}

/// An Own app whose tree holds a Discord client its plan did not see (the roots are
/// the app's own, unsplit): the guard's side check mutes the app's track while the
/// client runs, so the client's 880 Hz never reaches it.
#[test]
#[ignore = "desktop"]
fn audio_own_launcher_with_discord_child_stays_silent() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP launcher: no default render device");
        return;
    }
    let (app, pids) = child_tree(&[
        (
            Some(DISCORD_STAND_IN),
            &["tone", "880", "3000", "dual", "wait", "2000"],
        ),
        (None, &["apps", "member", "0"]),
    ])
    .expect("an app with a Discord child");
    let (p, keys) = own_route();
    let launcher = Track::app("dejavu-probe", "Launcher");
    let mut a = routed(&[Track::mix(), launcher.clone()], &p, keys);
    // As planned before the client started: the launcher whole.
    a.apps = vec![(launcher, vec![app.pid], vec!["dejavu-probe".into()])];
    let r = record_with("own_launcher.mp4", &a, 6500, 0, || {});
    drop(app);
    println!("launcher: children {pids:?}; {}", r.route);
    let o880 = tone_top(&r, 1, 880.0);
    println!("launcher: 880 Hz {o880:.6} in the launcher's track");
    assert!(
        o880 < DUAL_MEASURABLE / 10.0,
        "the Discord child reached the launcher's track"
    );
}

/// The Own app is turned Off 3 s in (`live.muted`): its track is silent from the next
/// tick, so the tone it starts at 3.6 s is not in it; track 1 still holds it (only the
/// mute is set here, not the keys kept out).
#[test]
#[ignore = "desktop"]
fn audio_off_toggle_silences_own_track() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP off toggle: no default render device");
        return;
    }
    let name = own_name("off");
    let app = child_named(&name, &["apps", "member", "0"]).expect("the app");
    let (p, keys) = own_route();
    let t = Track::app(&key_of(&name), "probe");
    let mut a = routed(&[Track::mix(), t.clone()], &p, keys);
    a.apps = vec![own_entry(t, &[app.pid], &[key_of(&name)], &p)];
    let live = Arc::clone(&a.live);
    let key = key_of(&name);
    let r = record_with("own_off.mp4", &a, 6500, 3000, || {
        live.muted.write().unwrap().insert(key);
    });
    drop(app);
    let (m1k, o1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!("off toggle: 1 kHz {m1k:.5} in track 1, {o1k:.6} in its own track");
    if m1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP off toggle: the tone is not measurable in track 1");
        return;
    }
    assert!(
        o1k < m1k / 10.0,
        "the muted track still holds the app (20 dB)"
    );
}

/// The Discord track's client is set from Own to Off 3 s in: the track is silent from
/// the next tick.
#[test]
#[ignore = "desktop"]
fn audio_discord_own_to_off_silences_its_track() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP Discord off: no default render device");
        return;
    }
    let discord = child_named(DISCORD_STAND_IN, &["apps", "member", "0"]).expect("stand-in");
    let (p, keys) = own_route();
    let mut a = routed(&[Track::mix(), Track::discord()], &p, keys);
    a.apps = vec![own_entry(
        Track::discord(),
        &[discord.pid],
        &[key_of(DISCORD_STAND_IN)],
        &p,
    )];
    let live = Arc::clone(&a.live);
    let r = record_with("own_discord_off.mp4", &a, 6500, 3000, || {
        live.muted.write().unwrap().insert(key_of(DISCORD_STAND_IN));
    });
    drop(discord);
    // The sweep (1.5 s) is before the mute, the tone (3.6 s) after it.
    let windows = dejavu_win::mf::stream_tone_windows(&r.path, 1, 1000.0, 500).expect("windows");
    println!("Discord off: 1 kHz per half second in the Discord track {windows:.6?}");
    assert!(
        windows.iter().skip(7).all(|w| *w < DUAL_MEASURABLE / 10.0),
        "the Discord track holds sound after it was turned Off"
    );
}

/// The captured game is set Off 3 s in: the Game track is silent from the next tick.
#[test]
#[ignore = "desktop"]
fn audio_game_off_silences_game_track() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP game off: no default render device");
        return;
    }
    let name = own_name("game");
    let game = child_named(&name, &["apps", "member", "0"]).expect("the game");
    let (p, keys) = own_route();
    let mut a = routed(&[Track::mix(), Track::game()], &p, keys);
    let rows = dejavu_win::native::process_rows().expect("the process list");
    a.game_roots = audio_route::own_capture_roots(game.pid, &p.k, &rows, 0).0;
    a.game_key = Some(key_of(&name));
    let live = Arc::clone(&a.live);
    let key = key_of(&name);
    let r = record_with("own_game_off.mp4", &a, 6500, 3000, || {
        live.muted.write().unwrap().insert(key);
    });
    drop(game);
    let (m1k, g1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!("game off: 1 kHz {m1k:.5} in track 1, {g1k:.6} in the Game track");
    if m1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP game off: the tone is not measurable in track 1");
        return;
    }
    assert!(
        g1k < m1k / 10.0,
        "the Game track holds the game after it was set Off"
    );
}

/// Seven apps want a track: the slots run out at six streams, every app without one is
/// logged once and stays in track 1 (the one that plays is heard there, in no other
/// stream).
#[test]
#[ignore = "desktop"]
fn audio_slot_cap_logs_no_slot() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP slot cap: no default render device");
        return;
    }
    let names: Vec<String> = (0..7).map(|i| own_name(&format!("slot{i}"))).collect();
    let mut children = Vec::new();
    for (i, n) in names.iter().enumerate() {
        // The last one is the least recently active, so it gets no slot; it plays.
        let args: &[&str] = if i == 6 {
            &["tone", "660", "3000", "dual", "wait", "1500"]
        } else {
            &["idle", "15000"]
        };
        children.push(child_named(n, args).expect("an app"));
    }
    let wants: Vec<AppTrackWant> = names
        .iter()
        .enumerate()
        .map(|(i, n)| AppTrackWant {
            key: key_of(n),
            title: format!("slot app {i}"),
            is_discord: false,
            pinned: false,
            last_active_ms: 100 - i as u64,
        })
        .collect();
    let mut base = TrackSet::default();
    base.insert(Track::mix());
    let slots = plan_slots(&base, &wants, &[], MIX_COPY_LAST);
    let (p, keys) = own_route();
    let tracks: Vec<Track> = slots.tracks.iter().cloned().collect();
    let mut a = routed(&tracks, &p, keys);
    for t in tracks.iter().filter(|t| t.kind == TrackKind::App) {
        let at = names
            .iter()
            .position(|n| Some(key_of(n)) == t.app)
            .expect("a slotted app");
        a.apps.push(own_entry(
            t.clone(),
            &[children[at].pid],
            &[key_of(&names[at])],
            &p,
        ));
    }
    a.no_slot = slots
        .no_slot
        .iter()
        .map(|k| {
            wants
                .iter()
                .find(|w| &w.key == k)
                .map(|w| w.title.clone())
                .unwrap()
        })
        .collect();
    let lines: Vec<usize> = a
        .no_slot
        .iter()
        .map(|t| log_count(&format!("audio: {t} has no free track")))
        .collect();
    let r = record_with("own_slot_cap.mp4", &a, 5000, 0, || {});
    drop(children);
    println!("slot cap: {}; no slot {:?}", r.route, a.no_slot);
    assert_eq!(
        dejavu_win::mf::audio_stream_count(&r.path).unwrap(),
        MAX_AUDIO_TRACKS
    );
    assert!(
        a.no_slot.contains(&"slot app 6".to_string()),
        "{:?}",
        a.no_slot
    );
    for (t, before) in a.no_slot.iter().zip(lines) {
        assert_eq!(
            log_count(&format!("audio: {t} has no free track")),
            before + 1,
            "{t} is logged once"
        );
    }
    let m660 = tone_top(&r, 0, 660.0);
    // The Mix copy (`MIX_COPY_LAST`) is fed track 1's frames: it holds the app as
    // track 1 does, and is not one of the other streams.
    let copy = tracks.iter().position(|t| t.kind == TrackKind::MixCopy);
    let others: Vec<f64> = (1..MAX_AUDIO_TRACKS)
        .filter(|k| Some(*k) != copy)
        .map(|k| tone_top(&r, k, 660.0))
        .collect();
    let copied = copy.map(|k| tone_top(&r, k, 660.0));
    println!(
        "slot cap: 660 Hz {m660:.5} in track 1, {copied:.5?} in the copy (stream {copy:?}), {others:.6?} elsewhere"
    );
    assert_eq!(copy.is_some(), MIX_COPY_LAST, "{tracks:?}");
    if m660 < DUAL_MEASURABLE / 4.0 {
        println!("SKIP slot cap: the tone is not measurable in track 1");
        return;
    }
    assert!(
        others.iter().all(|o| *o < m660 / 10.0),
        "the app without a slot is in another stream"
    );
    if let Some(c) = copied {
        assert!(
            (c - m660).abs() <= m660 / 5.0,
            "the Mix copy matches track 1: {c:.5} against {m660:.5}"
        );
    }
}

/// The same apps give the same titles and the same sidecar in two segments in a row.
/// Silent.
#[test]
#[ignore = "desktop"]
fn audio_titles_stable_across_segments() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP titles: no default render device");
        return;
    }
    let names = [own_name("title-a"), own_name("title-b")];
    let children: Vec<ChildProc> = names
        .iter()
        .map(|n| child_named(n, &["idle", "10000"]).expect("an app"))
        .collect();
    // One FileDescription for both: the clash rule gives the second its key.
    let wants: Vec<AppTrackWant> = names
        .iter()
        .map(|n| AppTrackWant {
            key: key_of(n),
            title: "Same App".into(),
            is_discord: false,
            pinned: false,
            last_active_ms: 1,
        })
        .collect();
    let mut seen = Vec::new();
    for segment in 0..2 {
        let mut base = TrackSet::default();
        base.insert(Track::mix());
        let slots = plan_slots(&base, &wants, &[], MIX_COPY_LAST);
        let (p, keys) = own_route();
        let tracks: Vec<Track> = slots.tracks.iter().cloned().collect();
        let mut a = routed(&tracks, &p, keys);
        for (n, c) in names.iter().zip(&children) {
            let t = tracks
                .iter()
                .find(|t| t.app.as_deref() == Some(key_of(n).as_str()))
                .expect("a track")
                .clone();
            a.apps.push(own_entry(t, &[c.pid], &[key_of(n)], &p));
        }
        let r = record_with(&format!("own_titles_{segment}.mp4"), &a, 1500, 0, || {});
        let sidecar =
            std::fs::read_to_string(dejavu_core::naming::tracks_sidecar(&r.path)).unwrap();
        seen.push((titles(&r.tracks), sidecar));
    }
    drop(children);
    println!("titles: {seen:?}");
    assert_eq!(seen[0], seen[1], "the titles moved between segments");
    assert_eq!(seen[0].0.len(), 4, "Mix, both apps and the copy");
    assert_ne!(seen[0].0[1], seen[0].0[2], "two apps under one title");
}

/// Pearson correlation of two series, over their common length.
fn correlation(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mean = |v: &[f64]| v.iter().sum::<f64>() / n as f64;
    let (ma, mb) = (mean(a), mean(b));
    let (mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        sab += (x - ma) * (y - mb);
        saa += (x - ma) * (x - ma);
        sbb += (y - mb) * (y - mb);
    }
    sab / (saa.sqrt() * sbb.sqrt()).max(f64::MIN_POSITIVE)
}

/// With D-P1 the Mix copy is the last stream, titled `Mix (copy)`, and decodes to the
/// Mix: their 1 ms peaks correlate above 0.99 (the same frames go through the same
/// encoder settings). Our 440 Hz on and off, so the series has a shape.
#[test]
#[ignore = "desktop"]
fn audio_mix_copy_is_last() {
    let _com = ComGuard::mta();
    const { assert!(MIX_COPY_LAST, "D-P1 is recorded as true") };
    if !has_default_render() {
        println!("SKIP mix copy: no default render device");
        return;
    }
    let name = own_name("copy");
    let app = child_named(&name, &["idle", "10000"]).expect("the app");
    let (p, keys) = own_route();
    let t = Track::app(&key_of(&name), "probe");
    let mut a = routed(&[Track::mix(), t.clone(), Track::mix_copy()], &p, keys);
    a.apps = vec![own_entry(t, &[app.pid], &[key_of(&name)], &p)];
    let path = tmp("own_mix_copy.mp4");
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, &a).expect("capture starts");
    let tracks = capture.tracks();
    for _ in 0..3 {
        let ours = Tone::play_dual();
        std::thread::sleep(Duration::from_millis(600));
        drop(ours);
        std::thread::sleep(Duration::from_millis(400));
    }
    drop(capture);
    drop(app);
    let r = Recorded {
        path,
        route: String::new(),
        tracks,
    };
    assert_eq!(titles(&r.tracks), ["Mix", "probe", "Mix (copy)"]);
    assert_eq!(dejavu_win::mf::audio_stream_count(&r.path).unwrap(), 3);
    let sidecar = std::fs::read_to_string(dejavu_core::naming::tracks_sidecar(&r.path)).unwrap();
    assert!(sidecar.starts_with("Mix,probe,Mix (copy)"), "{sidecar}");
    // A clip's tracks are named and grouped by the Task 7 patch: the Mix copy must come
    // out last with tkhd flags 2 (enabled, in the movie, not the group's default), the
    // Mix with 3, and be read back as the copy.
    let part = tmp("own_mix_copy_named.mp4");
    std::fs::copy(&r.path, &part).expect("a copy to name");
    let names: Vec<String> = r.tracks.iter().map(|t| t.title.clone()).collect();
    dejavu_win::remux::name_part(&part, &names, false).expect("the tracks are named");
    let soun: Vec<_> = dejavu_core::mp4::read_tracks_path(&part)
        .expect("the named copy reads")
        .into_iter()
        .filter(|t| &t.handler == b"soun")
        .collect();
    let flags: Vec<u32> = soun.iter().map(|t| t.tkhd_flags).collect();
    assert_eq!(flags, [3, 2, 2], "tkhd flags of Mix, probe and the copy");
    let read_back = dejavu_core::mp4_tracks::audio_tracks_flagged(
        &soun
            .iter()
            .map(|t| Some(t.name.clone()))
            .collect::<Vec<_>>(),
        Some(&flags),
    );
    assert_eq!(read_back.last().map(|t| t.kind), Some(TrackKind::MixCopy));
    let _ = std::fs::remove_file(&part);
    let (mix, copy) = (peaks(&r, 0, 1), peaks(&r, 2, 1));
    let c = correlation(&mix, &copy);
    println!(
        "mix copy: {} and {} ms, correlation {c:.5}",
        mix.len(),
        copy.len()
    );
    assert!(
        (mix.len() as i64 - copy.len() as i64).abs() <= 1,
        "the copy's length"
    );
    if top(&mix) < DUAL_MEASURABLE {
        println!("SKIP mix copy: our tone is not measurable in the Mix");
        return;
    }
    assert!(c > 0.99, "the copy is not the Mix: {c}");
}

// ---- Task 15': track 1 behind a virtual mixer ----

/// The non-default output whose name says Chat (SteelSeries Sonar's Chat endpoint).
fn chat_output() -> Option<OutputDevice> {
    output_devices()
        .into_iter()
        .find(|d| !d.is_default && d.name.to_lowercase().contains("chat"))
}

/// The plan for one running stand-in that is Off while the sum cannot start (the
/// activation cap): the exclude route on its tree. `None` (after a SKIP line) when
/// another app is kept out on this PC (a real Discord client), which makes the plan
/// fail closed instead.
fn exclude_plan(what: &str, child: &ChildProc, key: &str) -> Option<(AudioPlan, Vec<String>)> {
    std::thread::sleep(Duration::from_millis(400));
    let (p, keys) = planned(&[key], &[], std::process::id(), false);
    if p.track_one != (TrackOne::Exclude { root: child.pid }) {
        println!(
            "SKIP {what}: another app is kept out on this PC (a Discord client?), the route is {:?}",
            p.track_one
        );
        return None;
    }
    let names: Vec<String> = keys
        .iter()
        .filter(|k| {
            k.as_str() != audio_route::UNLISTED_OFF && k.as_str() != apps::SYSTEM_SOUNDS_KEY
        })
        .cloned()
        .collect();
    Some((routed(&[Track::mix()], &p, keys), names))
}

/// An app kept out of track 1 plays on Sonar's Chat endpoint, which Sonar's mixer
/// re-renders into the headset: the exclude route would hear that re-render, so the
/// segment records the default device (Sonar Gaming) whole. The stand-in's 660 Hz is
/// not in track 1 (20 dB under its level captured on its own device), our 440 Hz on the
/// default device is. Also prints what today's exclude route of the same tree hears
/// (Task 15 Step 1's measurement).
#[test]
#[ignore = "desktop"]
fn audio_sonar_chat_off_app_not_in_mix() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sonar chat: no default render device");
        return;
    }
    let Some(chat) = chat_output() else {
        println!("SKIP sonar chat: no Chat endpoint (no SteelSeries Sonar)");
        return;
    };
    let key = format!("dejavu-standin-chat-{}", std::process::id());
    let child = child_named(&key, &["tone", "660", "3000", "dual", "device", &chat.id])
        .expect("the stand-in plays on Chat");
    let Some((p, _)) = exclude_plan("sonar chat", &child, &key) else {
        return;
    };
    let (guarded_path, exclude_path, own_path) = (
        tmp("sonar_whole.mp4"),
        tmp("sonar_exclude.mp4"),
        tmp("sonar_own.mp4"),
    );
    for f in [&guarded_path, &exclude_path, &own_path] {
        let _ = std::fs::remove_file(f);
    }
    let guarded = AudioLoopback::try_start_plan(&guarded_path, &p).expect("guarded capture");
    let exclude = AudioLoopback::try_start(&exclude_path, child.pid, false, true, false)
        .expect("exclude capture");
    let own = AudioLoopback::try_start(&own_path, child.pid, true, true, false)
        .expect("the stand-in's own capture");
    let route = guarded.route().to_string();
    let ours = Tone::play_dual();
    std::thread::sleep(Duration::from_millis(2000));
    let (held, wants) = (guarded.track_one_held(), guarded.wants_new_segment());
    drop(ours);
    drop(guarded);
    drop(exclude);
    drop(own);
    drop(child);
    let level = |p: &PathBuf, hz: f64| measure_tone_level(p, hz).unwrap_or(0.0);
    let (g660, e660, o660) = (
        level(&guarded_path, CHILD_HZ),
        level(&exclude_path, CHILD_HZ),
        level(&own_path, CHILD_HZ),
    );
    let (g440, e440) = (level(&guarded_path, TONE_HZ), level(&exclude_path, TONE_HZ));
    for f in [&guarded_path, &exclude_path, &own_path] {
        let _ = std::fs::remove_file(f);
    }
    println!("sonar chat: {route}");
    println!(
        "sonar chat: whole-device checks blind for a stale snapshot: {}",
        dejavu_win::audio::whole_stale_blind_checks()
    );
    println!(
        "sonar chat: 660 Hz whole {g660:.5}, exclude {e660:.5}, own device {o660:.5}; 440 Hz whole {g440:.5}, exclude {e440:.5}"
    );
    assert!(route.contains("default device whole"), "{route}");
    assert!(route.contains(&chat.name), "{route}");
    assert!(
        !held && !wants,
        "nothing kept out is heard on the default device"
    );
    if o660 < DUAL_MEASURABLE || e440 < DUAL_MEASURABLE {
        println!("SKIP sonar chat: the tones are not measurable unguarded");
        return;
    }
    assert!(
        g660 < o660 / 10.0,
        "the app on Chat reached track 1: {g660:.5}"
    );
    assert!(
        g440 > e440 / 2.0,
        "our tone on the default device is missing: {g440:.5}"
    );
}

/// A third output a segment that keeps an app out may open: not the default, not Chat,
/// one the session watcher holds whole (a device with a session nobody owns is never
/// opened while an app is kept out) and with no virtual mixer on it (Sonar renders Chat
/// into the headset, so the headset carries the app kept out and is rightly left out).
fn clear_third_output(chat: &OutputDevice) -> Option<OutputDevice> {
    let watcher = dejavu_win::sessions::SessionWatcher::start();
    let snap = watcher.reader().first_snapshot(Duration::from_secs(2))?;
    let mixers: Vec<String> = audio_route::VIRTUAL_MIXERS
        .iter()
        .filter_map(|m| apps::app_key(m))
        .collect();
    output_devices().into_iter().find(|d| {
        !d.is_default
            && d.id != chat.id
            && snap.watched.iter().any(|w| w.eq_ignore_ascii_case(&d.id))
            && !snap
                .sessions
                .iter()
                .any(|s| s.device.eq_ignore_ascii_case(&d.id) && mixers.contains(&s.key))
    })
}

/// The whole-device segment opens a ticked third output and mixes it in once: our tone
/// there reads within 1.5 dB of the same tone through an endpoint capture with that
/// device ticked (mixed twice would read about +6 dB).
#[test]
#[ignore = "desktop"]
fn audio_whole_endpoint_mixes_ticked_extra_once() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP whole extra: no default render device");
        return;
    }
    let Some(chat) = chat_output() else {
        println!("SKIP whole extra: no Chat endpoint (no SteelSeries Sonar)");
        return;
    };
    let Some(third) = clear_third_output(&chat) else {
        println!(
            "SKIP whole extra: no third output device that the session watcher holds whole and no virtual mixer plays on"
        );
        return;
    };
    let key = format!("dejavu-standin-chat2-{}", std::process::id());
    let child = child_named(&key, &["tone", "660", "3000", "dual", "device", &chat.id])
        .expect("the stand-in plays on Chat");
    let Some((mut p, keep_out)) = exclude_plan("whole extra", &child, &key) else {
        return;
    };
    p.extras = Extras {
        devices: vec![third.id.clone()],
        keep_out,
    };
    let Some(tone) = DeviceTone::play(&third.id) else {
        println!("SKIP whole extra: cannot render on {}", third.name);
        return;
    };
    std::thread::sleep(Duration::from_millis(300));
    let (guarded_path, reference_path) = (tmp("whole_extra.mp4"), tmp("whole_extra_ref.mp4"));
    let _ = std::fs::remove_file(&guarded_path);
    let _ = std::fs::remove_file(&reference_path);
    let guarded = AudioLoopback::try_start_plan(&guarded_path, &p).expect("guarded capture");
    let route = guarded.route().to_string();
    let opened = guarded.extra_names();
    std::thread::sleep(Duration::from_millis(1500));
    drop(guarded);
    let ticked = Extras {
        devices: vec![third.id.clone()],
        keep_out: Vec::new(),
    };
    let (once, reference_route, _) = capture_with("whole_extra_ref.mp4", &ticked);
    drop(tone);
    drop(child);
    let level = measure_tone_level(&guarded_path, TONE_HZ).unwrap_or(0.0);
    let _ = std::fs::remove_file(&guarded_path);
    println!("whole extra: {route}; reference {reference_route}");
    println!(
        "whole extra: whole-device checks blind for a stale snapshot: {}",
        dejavu_win::audio::whole_stale_blind_checks()
    );
    println!(
        "whole extra: {} level {level:.5}, alone {once:.5}",
        third.name
    );
    assert!(route.contains("default device whole"), "{route}");
    assert_eq!(opened, std::slice::from_ref(&third.name), "{route}");
    if once < 0.0005 {
        println!(
            "SKIP whole extra: the tone on {} is not measurable",
            third.name
        );
        return;
    }
    let db = 20.0 * (level / once).log10();
    assert!(db.abs() <= 1.5, "mixed in {db:+.2} dB from once");
}

// ---- Task 16': output devices on their own track ----

/// A plan on `route` with `tracks` and one Device track for `device` after them, and
/// the apps in `k_keys` kept out of track 1.
fn device_plan(
    route: TrackOne,
    tracks: &[Track],
    device: &OutputDevice,
    k_keys: Vec<String>,
) -> (AudioPlan, Track) {
    let t = Track::device(&device.name);
    let mut all = tracks.to_vec();
    all.push(t.clone());
    let mut p = plan(&all, 0, false, 0, 0);
    p.route = Some(route);
    let live = Arc::new(LiveApps::default());
    *live.k_keys.write().unwrap() = k_keys;
    p.live = live;
    p.devices = vec![(t.clone(), device.id.clone())];
    (p, t)
}

/// The stream of `title` in a recording.
fn stream_titled(r: &Recorded, title: &str) -> usize {
    r.tracks
        .iter()
        .position(|t| t.title == title)
        .unwrap_or_else(|| panic!("no {title} stream: {}", r.route))
}

/// A tone on the second output is in that device's own track and not in track 1 on the
/// endpoint route.
#[test]
#[ignore = "desktop"]
fn audio_device_track_is_separate() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP device track: no default render device");
        return;
    }
    let Some(other) = second_output() else {
        println!("SKIP device track: one output device");
        return;
    };
    let (p, t) = device_plan(TrackOne::Endpoint, &[Track::mix()], &other, Vec::new());
    let Some(tone) = DeviceTone::play(&other.id) else {
        println!("SKIP device track: cannot render on {}", other.name);
        return;
    };
    std::thread::sleep(Duration::from_millis(300));
    let before = activations(TrackKind::Device);
    let r = record("device_track.mp4", &p, 2500);
    drop(tone);
    let k = stream_titled(&r, &t.title);
    let (mix, dev) = (level(&r, 0, TONE_HZ), level(&r, k, TONE_HZ));
    println!(
        "device track on {}: mix {mix:.5}, device {dev:.5}; {}",
        other.name, r.route
    );
    if r.route.contains("(kept out)") {
        println!(
            "SKIP device track: an app kept out (a Discord client?) plays on {}",
            other.name
        );
        return;
    }
    assert!(
        r.route.contains(&format!("{} (device)", t.title)),
        "{}",
        r.route
    );
    assert_eq!(activations(TrackKind::Device), before + 1, "one capture");
    assert!(
        dev > 0.0005,
        "the tone is not in the device track: {dev:.5}"
    );
    assert!(
        mix < dev / 10.0,
        "the device's tone reached track 1: {mix:.5}"
    );
    // The device track is as long as track 1.
    assert!((stream_ms(&r, 0) - stream_ms(&r, k)).abs() <= 50);
}

/// An app kept out of track 1 playing on the device keeps its track silent, whether it
/// plays there before the segment starts or starts there mid-segment.
#[test]
#[ignore = "desktop"]
fn audio_device_track_keeps_discord_out() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP device keep-out: no default render device");
        return;
    }
    let Some(other) = second_output() else {
        println!("SKIP device keep-out: one output device");
        return;
    };
    let key = format!("dejavu-standin-dev-{}", std::process::id());
    let args = ["tone", "660", "3000", "dual", "device", other.id.as_str()];
    // Before the segment: the track is never opened.
    let child = child_named(&key, &args).expect("the stand-in plays on the device");
    std::thread::sleep(Duration::from_millis(600));
    let (p, t) = device_plan(
        TrackOne::Endpoint,
        &[Track::mix()],
        &other,
        vec![key.clone()],
    );
    let early = record("device_keep_out.mp4", &p, 2000);
    drop(child);
    let k = stream_titled(&early, &t.title);
    let early_peak = peaks(&early, k, 10).into_iter().fold(0.0, f64::max);
    println!(
        "device keep-out, before: peak {early_peak:.5}; {}",
        early.route
    );
    assert!(
        early.route.contains(&format!("{} (kept out)", t.title)),
        "{}",
        early.route
    );
    assert!(early_peak < 0.001, "the stand-in reached the device track");
    // Mid-segment: left out from the first check on, and nothing it played is written.
    std::thread::sleep(Duration::from_millis(500));
    let (p, t) = device_plan(
        TrackOne::Endpoint,
        &[Track::mix()],
        &other,
        vec![key.clone()],
    );
    let mut late = None;
    let mid = record_with("device_keep_out_mid.mp4", &p, 4000, 1000, || {
        late = Some(child_named(&key, &args).expect("the stand-in plays on the device"));
    });
    drop(late);
    let k = stream_titled(&mid, &t.title);
    let c660 = level(&mid, k, CHILD_HZ);
    println!(
        "device keep-out, mid-segment: 660 Hz {c660:.5}; {}",
        mid.route
    );
    if !mid.route.contains(&format!("{} (device)", t.title)) {
        println!(
            "SKIP device keep-out mid-segment: the track did not open: {}",
            mid.route
        );
        return;
    }
    assert!(
        c660 < DUAL_MEASURABLE / 3.0,
        "the stand-in started mid-segment reached the device track: {c660:.5}"
    );
}

/// The Discord track records its client's routed device whole: that device's own track
/// is not opened, so one device is never two tracks.
#[test]
#[ignore = "desktop"]
fn audio_discord_routed_device_is_not_two_tracks() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP routed Discord device: no default render device");
        return;
    }
    let Some(other) = second_output() else {
        println!("SKIP routed Discord device: one output device");
        return;
    };
    let watcher = dejavu_win::sessions::SessionWatcher::start();
    let key = format!("dejavu-standin-rdev-{}", std::process::id());
    let child = child_named(&key, &["tone", "660", "3000", "dual", "device", &other.id])
        .expect("the stand-in plays on the device");
    std::thread::sleep(Duration::from_millis(600));
    let (mut p, t) = device_plan(
        TrackOne::Endpoint,
        &[Track::mix(), Track::discord()],
        &other,
        vec![key.clone()],
    );
    *p.live.sessions.write().unwrap() = Some(watcher.reader());
    p.apps = vec![(Track::discord(), vec![child.pid], vec![key.clone()])];
    let before = activations(TrackKind::Device);
    let r = record("device_discord_routed.mp4", &p, 2000);
    drop(child);
    drop(watcher);
    println!("routed Discord device: {}", r.route);
    assert_eq!(
        activations(TrackKind::Device),
        before,
        "the device track never opened"
    );
    assert!(
        r.route
            .contains(&format!("{} is the Discord track", t.title)),
        "{}",
        r.route
    );
    let (disc, dev) = (stream_titled(&r, "Discord"), stream_titled(&r, &t.title));
    let (d660, v660) = (level(&r, disc, CHILD_HZ), level(&r, dev, CHILD_HZ));
    println!("routed Discord device: Discord {d660:.5}, device {v660:.5}");
    assert!(
        v660 < DUAL_MEASURABLE / 3.0,
        "the device track holds the Discord stand-in"
    );
    if d660 < DUAL_MEASURABLE {
        println!(
            "NOTE routed Discord device: the stand-in is not measurable on the Discord track (its level there is not what this test checks)"
        );
    }
}

/// On the exclude route track 1 hears the device too, so the device track's lag is
/// measured against it: a tone that starts there mid-segment, inside a stream that is
/// already running, rises in both within the owner's 3 ms bar. A tone that opens its
/// stream is held to `DEVICE_NEW_STREAM_MS`: the device capture's stamps step every 40
/// to 60 ms for the first 400 ms or so of a stream, and no stretch of it matches track
/// 1 (scores 0.26 to 0.42 against the 0.5 bar, by stamp and by count alike), so the
/// onset stays at the provisional lag (owner decision 2026-11-12: written, never
/// dropped) until a later sound is measured.
/// The device track's bound for a tone that opens its stream, at the provisional lag:
/// 11 runs on the second PC (2026-11-12, every unmeasured stretch written) read 0 to
/// 11 ms off (11 ms in three, the device track late), so 11 ms. Before that change 10
/// runs read -2 ms in seven, 3, -10 and 11 ms; with the 38 ms stamp rule, 7 to 14 ms.
/// The owner's bar for a provisional stretch is 20 ms (2026-11-12: under the 20 to 45 ms
/// people notice), so the bound is 19 ms, leaving margin over what was read.
const DEVICE_NEW_STREAM_MS: i64 = 19;

#[test]
#[ignore = "desktop"]
fn audio_device_track_lag_within_3_ms() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP device lag: no default render device");
        return;
    }
    let Some(other) = second_output() else {
        println!("SKIP device lag: one output device");
        return;
    };
    for (what, lead_ms, bar) in [
        ("a tone inside a running stream", 800u32, SUM_BAR_MS),
        ("a tone that opens its stream", 0, DEVICE_NEW_STREAM_MS),
    ] {
        // An idle stand-in is the tree left out: nothing of it is heard anywhere.
        let key = format!("dejavu-standin-lag-{}", std::process::id());
        let idle = child_idle_named(&key, 8000).expect("idle stand-in");
        let (p, t) = device_plan(
            TrackOne::Exclude { root: idle.pid },
            &[Track::mix()],
            &other,
            vec![key.clone()],
        );
        let id = other.id.clone();
        let mut tone = None;
        let r = record_with("device_lag.mp4", &p, 5000, 1500, || {
            tone = Some(if lead_ms > 0 {
                dejavu_win::testutil::child_tone_on_lead(TONE_HZ, 2500, &id, lead_ms)
                    .expect("tone child")
            } else {
                child_tone_on(TONE_HZ, 2500, false, Some(&id), None).expect("tone child")
            });
        });
        drop(tone);
        drop(idle);
        println!("device lag, {what}: {}", r.route);
        let k = stream_titled(&r, &t.title);
        let (mix, dev) = (peaks(&r, 0, 1), peaks(&r, k, 1));
        let (mtop, dtop) = (
            mix.iter().copied().fold(0.0, f64::max),
            dev.iter().copied().fold(0.0, f64::max),
        );
        println!("device lag, {what}: top {mtop:.5} in track 1, {dtop:.5} on the device track");
        if !r.route.contains(&format!("{} (device)", t.title)) || dtop < DUAL_MEASURABLE {
            println!(
                "SKIP device lag, {what}: the device track holds no tone: {}",
                r.route
            );
            continue;
        }
        if mtop < DUAL_MEASURABLE {
            println!(
                "SKIP device lag, {what}: track 1 does not hear {} on this route",
                other.name
            );
            continue;
        }
        let d = onset(&dev, 0, dtop / 2.0).expect("onset on the device track");
        let m = onset(&mix, d.saturating_sub(100), mtop / 2.0).expect("onset in track 1");
        println!("device lag, {what}: onset {d} ms on the device track, {m} ms in track 1");
        // How each track rises, ms by ms from 15 ms before track 1's onset, in percent
        // of its top (a device that faded a new stream in would cross half late).
        let rise = |p: &[f64], top: f64| -> Vec<u32> {
            (m.saturating_sub(15)..m + 25)
                .map(|i| (100.0 * p.get(i).copied().unwrap_or(0.0) / top).round() as u32)
                .collect()
        };
        println!("device lag, {what}: track 1 rises {:?}", rise(&mix, mtop));
        println!(
            "device lag, {what}: the device track rises {:?}",
            rise(&dev, dtop)
        );
        assert!(
            (m as i64 - d as i64).abs() <= bar,
            "{what}: the device track is {} ms off track 1 (bar {bar} ms)",
            d as i64 - m as i64
        );
    }
}

/// A device ticked to be mixed in is never opened whole on the sum route: it would
/// carry the apps kept out of track 1 into it.
#[test]
#[ignore = "desktop"]
fn audio_sum_route_does_not_open_a_mixed_extra_whole() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum extra: no default render device");
        return;
    }
    let Some(other) = second_output() else {
        println!("SKIP sum extra: one output device");
        return;
    };
    let member = child_member(0).expect("member child");
    let mut p = sum_plan(&[Track::mix()], vec![member.pid]);
    p.extras = Extras {
        devices: vec![other.id.clone()],
        keep_out: Vec::new(),
    };
    let Some(tone) = DeviceTone::play(&other.id) else {
        println!("SKIP sum extra: cannot render on {}", other.name);
        return;
    };
    let path = tmp("sum_extra.mp4");
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, &p).expect("capture starts");
    let (route, opened) = (capture.route().to_string(), capture.extra_names());
    std::thread::sleep(Duration::from_millis(1500));
    drop(capture);
    drop(tone);
    drop(member);
    let heard = measure_tone_level(&path, TONE_HZ).unwrap_or(0.0);
    let _ = std::fs::remove_file(&path);
    println!("sum extra: {route}; {} in track 1 {heard:.5}", other.name);
    assert!(opened.is_empty(), "opened {opened:?}: {route}");
    assert!(!route.contains(&format!(" + {}", other.name)), "{route}");
    assert!(
        heard < 0.0005,
        "the ticked device reached the sum: {heard:.5}"
    );
}

// ---- Task 17': DejaVu's own player never reaches a track ----
//
// The player plays a fixture whose one audio track is 440 Hz at `TONE_PEAK` (the same
// level as every other test tone); this process is DejaVu for these tests.

use dejavu_win::player::{PLAYER_AUDIO_TAIL, Player, PlayerEvent, PlayerOptions};
use dejavu_win::testutil::{
    FixtureExtras, FixtureSpec, PlayerStage, TONE_PEAK, pump_messages, write_fixture_ex,
};

/// Gives `player::audible` back to the players when the test ends, also on a panic.
struct Forced;

impl Forced {
    fn set(on: Option<bool>) -> Forced {
        dejavu_win::player::force_audible_for_test(on);
        Forced
    }
}

impl Drop for Forced {
    fn drop(&mut self) {
        dejavu_win::player::force_audible_for_test(None);
    }
}

const STAGE: (u32, u32) = (320, 180);

/// A 4 s clip whose one audio track is `fixture_track_hz(0)` (440 Hz) at `TONE_PEAK`.
fn player_clip(name: &str) -> PathBuf {
    player_clip_at(name, TONE_PEAK)
}

/// `player_clip` with its tone at `peak`.
fn player_clip_at(name: &str, peak: f64) -> PathBuf {
    let p = tmp(name);
    let spec = FixtureSpec {
        width: STAGE.0,
        height: STAGE.1,
        frames: 240,
        fps: 60,
        luma: 120,
        fragmented: false,
        audio: true,
    };
    let extras = FixtureExtras {
        tone_peak: Some(peak),
        ..FixtureExtras::default()
    };
    write_fixture_ex(&p, &spec, &extras).expect("player fixture");
    p
}

/// Sleeps `ms`, dispatching this thread's window messages meanwhile.
fn wait_pumping(ms: u64) {
    let end = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        pump_messages();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A player on `stage` with `clip` loaded, unmuted at full volume; `None` when the
/// player or the clip does not open.
fn open_player(
    stage: &PlayerStage,
    clip: &std::path::Path,
) -> Option<(Player, std::sync::mpsc::Receiver<PlayerEvent>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let opts = PlayerOptions {
        muted: false,
        volume: 1.0,
    };
    let p = Player::spawn(
        stage.surface,
        STAGE,
        opts,
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .ok()?;
    p.open(clip);
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < end {
        pump_messages();
        match rx.try_recv() {
            Ok(PlayerEvent::Loaded { .. }) => return Some((p, rx)),
            Ok(PlayerEvent::Error(m)) => panic!("the player clip did not open: {m}"),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    None
}

/// Records `plan` for `ms` while the player plays `clip` from 300 ms in until 600 ms
/// before the end (the clip's 4 s at most). `during` runs right after play. Gives the
/// recording and the pause's time in ms from the capture's start.
fn record_with_player(
    name: &str,
    plan: &AudioPlan,
    clip: &std::path::Path,
    ms: u64,
    during: impl FnOnce(),
) -> Option<(Recorded, i64)> {
    let stage = PlayerStage::new(STAGE.0, STAGE.1).ok()?;
    let (player, rx) = open_player(&stage, clip)?;
    let path = tmp(name);
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, plan).expect("capture starts");
    let started = std::time::Instant::now();
    let (route, tracks) = (capture.route().to_string(), capture.tracks());
    wait_pumping(300);
    player.play();
    during();
    wait_pumping(ms.saturating_sub(900).min(3500));
    player.pause();
    let paused = started.elapsed().as_millis() as i64;
    wait_pumping((ms as i64 - paused).max(600) as u64);
    drop(capture);
    player.close();
    drop(player);
    drop(rx);
    drop(stage);
    println!("{name}: {route}");
    Some((
        Recorded {
            path,
            route,
            tracks,
        },
        paused,
    ))
}

#[test]
#[ignore = "desktop"]
fn audio_player_audio_never_in_the_mix() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP player audio: no default render device");
        return;
    }
    let clip = player_clip("player_tone.mp4");
    // The game plays through both recordings (the plain tone ends after 3 s), marked so
    // its track, which is written only at a measured lag, can place it.
    let child =
        dejavu_win::testutil::child_tone_marked(CHILD_HZ, 12_000, true).expect("child tone");
    let mut p = plan(&[Track::mix(), Track::game()], 0, false, 0, 0);
    p.route = Some(TrackOne::Endpoint);
    p.game_roots = vec![child.pid];
    // The same capture with the gate held off: what the player puts in track 1.
    let reference = {
        let _off = Forced::set(Some(false));
        record_with_player("player_ref.mp4", &p, &clip, 3000, || {})
    };
    let Some((reference, paused)) = reference else {
        println!("SKIP player audio: the player did not open");
        return;
    };
    let Some((gated, _)) = record_with_player("player_gated.mp4", &p, &clip, 3000, || {}) else {
        println!("SKIP player audio: the player did not open");
        return;
    };
    drop(child);
    let _ = std::fs::remove_file(&clip);
    let windows = |r: &Recorded, k: usize, hz: f64| {
        dejavu_win::mf::stream_tone_windows(&r.path, k, hz, 10).expect("tone windows")
    };
    let (open, shut) = (windows(&reference, 0, TONE_HZ), windows(&gated, 0, TONE_HZ));
    let top = open.iter().copied().fold(0.0, f64::max);
    let worst = shut.iter().copied().fold(0.0, f64::max);
    let at = shut.iter().position(|l| *l == worst).unwrap_or(0) * 10;
    // The player's real latency: where its tone ends in the ungated capture, after the
    // pause was asked.
    let end = open
        .iter()
        .rposition(|l| *l > top / 2.0)
        .map(|i| (i as i64 + 1) * 10);
    let latency = end.map(|e| e - paused);
    let game = tone_top(&gated, 1, CHILD_HZ);
    println!(
        "player audio: ungated top {top:.5}, gated worst {worst:.5} at {at} ms; game track 660 Hz {game:.5}; pause at {paused} ms, tone ends at {end:?} ms, latency {latency:?} ms"
    );
    if top < 0.0005 {
        println!("SKIP player audio: the player's tone is not measurable in track 1");
        return;
    }
    assert!(
        worst < top / 10.0,
        "the player is in track 1 at {at} ms ({worst:.5} against {top:.5}, 20 dB)"
    );
    assert!(game > DUAL_MEASURABLE, "the game is missing from its track");
    // While the player played, track 1 holds the Game track's frames: the child's tone
    // is there window for window, though the endpoint's own frames are not written.
    let child = |k: usize| {
        dejavu_win::mf::stream_tone_windows(&gated.path, k, CHILD_HZ, 100).expect("tone windows")
    };
    let (in_mix, in_game) = (child(0), child(1));
    let mut compared = 0;
    for i in 10..((paused - 300) / 100).max(10) as usize {
        let (Some(m), Some(g)) = (in_mix.get(i), in_game.get(i)) else {
            continue;
        };
        if *g < DUAL_MEASURABLE {
            continue;
        }
        compared += 1;
        assert!(
            *m > *g / 2.0,
            "track 1 lost the game at {} ms while the player played ({m:.5} against {g:.5} in the Game track)",
            i * 100
        );
    }
    println!("player audio: the game is in track 1 in {compared} windows of 100 ms");
    assert!(
        compared > 0,
        "the game's tone was not measurable in its track while the player played"
    );
    let latency = latency.expect("the tone ends in the ungated capture");
    assert!(
        2 * latency < PLAYER_AUDIO_TAIL.as_millis() as i64,
        "the tail ({} ms) is not twice the player's latency ({latency} ms)",
        PLAYER_AUDIO_TAIL.as_millis()
    );
}

#[test]
#[ignore = "desktop"]
fn audio_sum_route_never_includes_dejavu() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP sum player: no default render device");
        return;
    }
    let _tee = ReferenceTee::on();
    // Two sounds at once: each at `TONE_PEAK_DUAL` (the silence rule). A member is
    // placed against the default device, where the player is too, and a member under a
    // louder sound scores below `LAG_MIN_SCORE` (measured: the player at `TONE_PEAK`
    // left the member a fifth of the energy, score 0.45). Since 2026-11-12 such a member
    // is written at the provisional lag, never dropped; the player still never is.
    let clip = player_clip_at("player_sum.mp4", dejavu_win::testutil::TONE_PEAK_DUAL);
    let member = child_member(0).expect("member child");
    let live = Arc::new(LiveApps::default());
    let mut p = sum_plan(&[Track::mix(), Track::game()], vec![member.pid]);
    p.live = Arc::clone(&live);
    let before = member_activations();
    let joins = Arc::clone(&live);
    let recorded = record_with_player("sum_player.mp4", &p, &clip, 6200, move || {
        // This process (DejaVu) asks to join while its player plays: refused.
        let tx = joins.join_tx.lock().unwrap().clone();
        if let Some(tx) = tx {
            let _ = tx.send(std::process::id());
        }
    });
    drop(member);
    let _ = std::fs::remove_file(&clip);
    let Some((r, _)) = recorded else {
        println!("SKIP sum player: the player did not open");
        return;
    };
    assert!(
        !live.members.read().unwrap().contains(&std::process::id()),
        "DejaVu is a sum member"
    );
    assert_eq!(member_activations(), before + 1, "DejaVu was activated");
    let (s440, e440) = (tone_top(&r, 0, TONE_HZ), tone_top(&r, 1, TONE_HZ));
    let (s1k, e1k) = (tone_top(&r, 0, 1000.0), tone_top(&r, 1, 1000.0));
    println!(
        "sum player: 440 Hz {s440:.6} in track 1, {e440:.6} on the endpoint; 1 kHz {s1k:.5} and {e1k:.5}"
    );
    if e440 < 0.0005 || e1k < DUAL_MEASURABLE / 4.0 {
        println!("SKIP sum player: the tones are not measurable on the default device");
        return;
    }
    assert!(s440 < e440 / 10.0, "the player is in track 1 (20 dB)");
    assert!(s1k > e1k / 2.0, "the member is missing from track 1");
}

// ---- Stage 4 gate spikes (P13): S4 and S11 ----

/// The S4 bars (design section 5), in ms: an Own track against an endpoint, an exclude
/// and a sum track 1.
const S4_BARS_MS: [(&str, i64); 3] = [("endpoint", 15), ("exclude", 10), ("sum", 5)];
/// Runs per route (design section 5: 10 runs per app).
const S4_RUNS: usize = 10;
/// How many of a route's runs must be measured for the route to count as measured.
const S4_MEASURED_MIN: usize = 8;

/// Where the sound whose onset is at `at` in the app's own track starts in track 1
/// (1 ms peaks): the first window from 100 ms before `at` over half the level track 1
/// holds 20 to 80 ms after it. `None` when track 1 was already that loud in the 200 ms
/// before (another sound on the PC), so the onset cannot be told.
fn s4_onset_near(one: &[f64], at: usize) -> Option<usize> {
    let mut after: Vec<f64> = one.get(at + 20..at + 80)?.to_vec();
    after.sort_by(f64::total_cmp);
    let level = after[after.len() / 2];
    let from = at.checked_sub(100)?;
    let base = one[from.saturating_sub(200)..from]
        .iter()
        .copied()
        .fold(0.0, f64::max);
    if level <= 0.0 || base > level / 2.0 {
        return None;
    }
    onset(one, from, level / 2.0)
}

/// One S4 run on `route`: a stand-in app set to Own plays the member sounds inside its
/// running stream (a sweep 1.5 s in, a 1 kHz tone from 3.6 s), and track 1 records it
/// on that route. Track 1's onset minus the own track's, in ms, for the sweep (the
/// first sound the track's lag is measured on) and the tone. `None`: not measurable.
fn s4_run(route: &str, i: usize) -> Option<(i64, i64)> {
    let name = own_name(&format!("s4-{route}"));
    let app = child_named(&name, &["apps", "member", "0"]).expect("the app");
    let idle = (route == "exclude").then(|| child_idle(12_000).expect("idle child"));
    let (p, keys) = own_route();
    let key = key_of(&name);
    let mut a = routed(&[Track::mix(), Track::app(&key, "probe")], &p, keys);
    a.route = Some(match (route, &idle) {
        ("endpoint", _) => TrackOne::Endpoint,
        ("exclude", Some(idle)) => TrackOne::Exclude { root: idle.pid },
        _ => TrackOne::Sum {
            members: vec![app.pid],
        },
    });
    // No planned label: the capture names the route it really took.
    a.route_label = String::new();
    a.apps = vec![own_entry(
        Track::app(&key, "probe"),
        &[app.pid],
        std::slice::from_ref(&key),
        &p,
    )];
    // Recorded here, not by `record_with`, to read each own track's lag state before
    // the capture ends: measured (ms), or None for the unmeasured lag it was written at.
    let path = tmp(&format!("s4_{route}_{i}.mp4"));
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start_plan(&path, &a).expect("capture starts");
    let route_taken = capture.route().to_string();
    let tracks = capture.tracks();
    // Sampled every 50 ms; only changes are kept: (ms in, calibrates, lag ms or None).
    let began = std::time::Instant::now();
    let mut lag_state: Vec<(u128, bool, Vec<Option<f64>>)> = Vec::new();
    while began.elapsed() < Duration::from_millis(6200) {
        for (cal, l) in capture.own_lags() {
            let l: Vec<Option<f64>> = l
                .into_iter()
                .map(|f| f.map(|f| (f * 1000.0 / 48_000.0 * 10.0).round() / 10.0))
                .collect();
            if lag_state
                .last()
                .is_none_or(|(_, c, p)| (*c, p) != (cal, &l))
            {
                lag_state.push((began.elapsed().as_millis(), cal, l));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(capture);
    let r = Recorded {
        path,
        route: route_taken,
        tracks,
    };
    println!("S4 {route} run {i}: own track lag (calibrates, measured ms or None) {lag_state:?}");
    drop(app);
    drop(idle);
    let took = match route {
        "endpoint" => "full system mix",
        "exclude" => "system mix excluding pid",
        _ => "sum of 1 app capture",
    };
    assert!(
        r.route.contains(took),
        "S4 {route} run {i} recorded on another route: {}",
        r.route
    );
    let (one, own) = (peaks(&r, 0, 1), peaks(&r, 1, 1));
    let top = own.iter().copied().fold(0.0, f64::max);
    if top < DUAL_MEASURABLE {
        println!(
            "S4 {route} run {i}: NOT MEASURED, the own track holds no sound ({})",
            r.route
        );
        return None;
    }
    let Some((sweep, tone)) = two_onsets(&own) else {
        println!("S4 {route} run {i}: NOT MEASURED, no sweep and tone in the own track");
        return None;
    };
    let (Some(s1), Some(t1)) = (s4_onset_near(&one, sweep), s4_onset_near(&one, tone)) else {
        println!("S4 {route} run {i}: NOT MEASURED, track 1 is not quiet around the onsets");
        return None;
    };
    let d = (s1 as i64 - sweep as i64, t1 as i64 - tone as i64);
    println!(
        "S4 {route} run {i}: sweep {:+} ms, tone {:+} ms (track 1 minus own); {}",
        d.0, d.1, r.route
    );
    Some(d)
}

/// Spike S4 (design section 5; plan P13): an Own track against track 1 on each route,
/// 10 runs per route. Bars, on the tone (a sound inside a stream whose lag is measured):
/// within 15 ms of an endpoint track 1, 10 ms of an exclude track 1, 5 ms of a sum
/// track 1. The sweep is the first sound of the stream, written at the provisional lag
/// when its measurement is late, so it is held to the owner's provisional bar
/// (`PLANNED_NEW_STREAM_MS`). A route with fewer than 8 measured runs fails as not
/// measured. Every route runs before any is judged.
#[test]
#[ignore = "desktop"]
fn apps_s4_own_track_alignment_per_route() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP apps_s4_own_track_alignment_per_route: no default render device");
        return;
    }
    let mut fails = Vec::new();
    // DEJAVU_S4_ROUTE=endpoint and DEJAVU_S4_RUNS=60 repeat one route (the flake hunt).
    let only = std::env::var("DEJAVU_S4_ROUTE").ok();
    let n: usize = std::env::var("DEJAVU_S4_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(S4_RUNS);
    for (route, bar) in S4_BARS_MS {
        if only.as_deref().is_some_and(|o| o != route) {
            continue;
        }
        let runs: Vec<(i64, i64)> = (0..n).filter_map(|i| s4_run(route, i)).collect();
        let sweep = runs.iter().map(|d| d.0.abs()).max().unwrap_or(0);
        let tone = runs.iter().map(|d| d.1.abs()).max().unwrap_or(0);
        println!(
            "S4 verdict {route}: measured {}/{S4_RUNS}, tone worst {tone} ms (bar {bar}), sweep worst {sweep} ms (bar {PLANNED_NEW_STREAM_MS}), runs {runs:?}",
            runs.len()
        );
        if runs.len() < S4_MEASURED_MIN {
            fails.push(format!(
                "{route}: NOT MEASURED, {} of {S4_RUNS} runs",
                runs.len()
            ));
        }
        if tone > bar {
            fails.push(format!(
                "{route}: the tone is {tone} ms off track 1 (bar {bar} ms)"
            ));
        }
        if sweep > PLANNED_NEW_STREAM_MS {
            fails.push(format!(
                "{route}: the sweep is {sweep} ms off track 1 (bar {PLANNED_NEW_STREAM_MS} ms)"
            ));
        }
    }
    assert!(fails.is_empty(), "S4 bars failed: {fails:#?}");
}

/// The S4 onset reader on known input: a track 1 whose sound starts 7 ms after and
/// 4 ms before the own track's reads +7 and -4, and one that is already loud before
/// the onset reads nothing.
#[test]
fn s4_onset_reader_reads_a_known_shift() {
    let track = |onset: usize, before: f64| -> Vec<f64> {
        (0..3000)
            .map(|i| if i >= onset { 0.005 } else { before })
            .collect()
    };
    assert_eq!(s4_onset_near(&track(1507, 0.0), 1500), Some(1507));
    assert_eq!(s4_onset_near(&track(1496, 0.0), 1500), Some(1496));
    assert_eq!(s4_onset_near(&track(1500, 0.0001), 1500), Some(1500));
    assert_eq!(s4_onset_near(&track(1500, 0.004), 1500), None);
    // Too close to either end of the file to judge.
    assert_eq!(s4_onset_near(&track(50, 0.0), 50), None);
    assert_eq!(s4_onset_near(&track(2990, 0.0), 2990), None);
}

/// The S11 hole reader on known input: a 3 ms and a 2 ms hole in a steady tone are two
/// runs, the longest 3 ms; a steady tone has none.
#[test]
fn s11_hole_reader_finds_a_known_hole() {
    let mut p = vec![0.005; 10_000];
    assert_eq!(s11_holes(&p, 2000, 9000), (0, 0));
    p[4000..4003].fill(0.0);
    p[6000..6002].fill(0.0003);
    assert_eq!(s11_holes(&p, 2000, 9000), (3, 2));
    // A hole outside the judged range is not counted.
    p[100..200].fill(0.0);
    assert_eq!(s11_holes(&p, 2000, 9000), (3, 2));
    assert_eq!(s11_holes(&p, 2000, 20_000), (3, 2));
}

/// Seconds the S11 soak records. The gated pass holds 60 s; the design's bar is 30
/// minutes, which is `DEJAVU_S11_SECS=1800`.
fn s11_secs() -> u64 {
    std::env::var("DEJAVU_S11_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60)
}

/// One S11 segment: under the 60 s a tone child can play.
const S11_SEGMENT_MS: u64 = 55_000;

/// The longest run of 1 ms windows of `p[from..to]` under a tenth of the range's median
/// peak, and how many such runs there are. The marked tone never falls under a fifth
/// of its peak in a 1 ms window, so a low window is missing sound.
fn s11_holes(p: &[f64], from: usize, to: usize) -> (usize, usize) {
    let to = to.min(p.len());
    let range = &p[from.min(to)..to];
    let mut sorted = range.to_vec();
    sorted.sort_by(f64::total_cmp);
    let floor = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0) / 10.0;
    let (mut longest, mut runs, mut run) = (0, 0, 0);
    for v in range {
        if *v < floor {
            run += 1;
            longest = longest.max(run);
        } else {
            runs += usize::from(run > 0);
            run = 0;
        }
    }
    (longest, runs + usize::from(run > 0))
}

/// Spike S11 (design section 5; plan P13): the sum route with three apps over
/// `DEJAVU_S11_SECS` seconds (default 60; the bar's 30 minutes is 1800), in segments of
/// up to 55 s as the buffer rotates them. One member plays a marked 660 Hz tone the
/// whole segment, one plays the member sounds and then ends its stream (its device
/// runs dry), one never opens a stream. Bar: track 1 has no hole over 2 ms while the
/// first member plays (read as 1 ms peaks of the saved file: three low windows in a
/// row). The default output only; the HDMI monitor leg needs the owner to switch the
/// default device.
#[test]
#[ignore = "desktop"]
fn apps_s11_sum_soak_has_no_holes() {
    let _com = ComGuard::mta();
    if !has_default_render() {
        println!("SKIP apps_s11_sum_soak_has_no_holes: no default render device");
        return;
    }
    let total_ms = s11_secs() * 1000;
    let mut done = 0;
    let mut fails = Vec::new();
    let mut segment = 0;
    while done < total_ms {
        let ms = S11_SEGMENT_MS.min(total_ms - done).max(10_000);
        let steady =
            dejavu_win::testutil::child_tone_marked(CHILD_HZ, 60_000, true).expect("steady member");
        let ends = child_member(1).expect("member that ends its stream");
        let dry = child_idle(60_000).expect("member with no stream");
        let p = sum_plan(&[Track::mix()], vec![steady.pid, ends.pid, dry.pid]);
        let (r, lags) = record_sum_lags(&format!("s11_{segment}.mp4"), &p, ms);
        drop((steady, ends, dry));
        let one = peaks(&r, 0, 1);
        let top = one.iter().copied().fold(0.0, f64::max);
        if top < DUAL_MEASURABLE {
            println!("SKIP apps_s11_sum_soak_has_no_holes: the tone is not measurable in track 1");
            return;
        }
        // From 2 s in (the steady member is placed by then) to 1 s before the end.
        let (from, to) = (2000, one.len().saturating_sub(1000));
        let (longest, runs) = s11_holes(&one, from, to);
        println!(
            "S11 segment {segment}: {} ms recorded, {} ms judged, low runs {runs}, longest {longest} ms, steady member measured {} times; {}",
            one.len(),
            to.saturating_sub(from),
            lags.first().map_or(0, Vec::len),
            r.route
        );
        if to <= from + 5000 {
            fails.push(format!(
                "segment {segment}: NOT MEASURED, {} ms recorded",
                one.len()
            ));
        }
        if longest > 2 {
            fails.push(format!(
                "segment {segment}: a hole of {longest} ms in track 1 while a member played"
            ));
        }
        done += ms;
        segment += 1;
    }
    println!(
        "S11 verdict: {segment} segments, {} s, fails {fails:?}",
        done / 1000
    );
    assert!(fails.is_empty(), "S11 bars failed: {fails:#?}");
}
