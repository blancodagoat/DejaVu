//! Stage 4b per-app audio suite. Plain tests run by default; the gated ones are named
//! `audio_*`, `desk_*` or `dev_*` (the default endpoints) for their nextest group and run with
//! `cargo test -p dejavu-win --test apps --locked -- --ignored --test-threads=1`.

#[test]
fn apps_suite_links() {
    // Reaching this body proves the target builds and links.
    let linked = std::mem::size_of::<u8>() == 1;
    assert!(linked);
}

// ---- Spike S0: which audio track default players play (P1a) ----

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dejavu_core::mp4_tracks::read_audio_tracks;
use dejavu_core::tracks::TrackKind;
use dejavu_win::audio::AudioLoopback;
use dejavu_win::mf::measure_tone_level_track;
use dejavu_win::native::process_rows;
use dejavu_win::testutil::{
    FixtureExtras, FixtureSpec, TONE_PEAK, fixture_track_hz, write_fixture_ex,
};

/// A tone this loud (amplitude 0..1; `TONE_PEAK` is about 0.01 at full player volume, a
/// player at a low app volume reads a fraction of it) counts as heard.
const HEARD: f64 = 0.0004;
/// Fixture length: long enough that a slow player start still has sound left.
const FIXTURE_SECS: u32 = 40;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dejavu-apps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// The Mix (440 Hz) plus three tracks (660, 880, 1100 Hz), with a Mix copy last when
/// `mix_copy`. Quiet, so nothing is loud while the player runs.
fn s0_fixture(path: &Path, mix_copy: bool) -> Result<(), String> {
    let spec = FixtureSpec {
        width: 320,
        height: 240,
        frames: 10 * FIXTURE_SECS,
        fps: 10,
        luma: 100,
        fragmented: false,
        audio: true,
    };
    let mut titles: Vec<String> = ["Mix", "Game", "Discord", "Microphone"]
        .iter()
        .map(|t| t.to_string())
        .collect();
    if mix_copy {
        titles.push("Mix (copy)".into());
    }
    let extras = FixtureExtras {
        audio_tracks: 4,
        mix_copy_last: mix_copy,
        tone_peak: Some(TONE_PEAK),
        track_titles: titles,
        ..FixtureExtras::default()
    };
    write_fixture_ex(path, &spec, &extras)
}

fn session_is_active() -> bool {
    let out = std::process::Command::new("query").arg("session").output();
    out.map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .any(|l| l.starts_with('>') && l.contains("Active"))
    })
    .unwrap_or(false)
}

/// Process ids named `name` (no .exe, case-insensitive).
fn pids_named(name: &str) -> Vec<u32> {
    process_rows()
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, _, n)| n.eq_ignore_ascii_case(name))
        .map(|(p, _, _)| p)
        .collect()
}

/// The pid whose parent is not another process of the same name: the root of the
/// player's tree.
fn tree_root(name: &str) -> Option<u32> {
    let rows = process_rows()?;
    rows.iter()
        .filter(|(_, _, n)| n.eq_ignore_ascii_case(name))
        .find(|(_, parent, _)| {
            !rows
                .iter()
                .any(|(p, _, n)| p == parent && n.eq_ignore_ascii_case(name))
        })
        .map(|(p, _, _)| *p)
}

/// Closes every process named `name` that was not running before the test started.
struct Closer {
    name: &'static str,
    before: Vec<u32>,
}

impl Drop for Closer {
    fn drop(&mut self) {
        for pid in pids_named(self.name) {
            if !self.before.contains(&pid) {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .output();
            }
        }
    }
}

/// Include-captures the tree rooted at `pid` for `listen` and returns the level of each
/// of the four fixture tones (index = fixture track).
fn heard_levels(pid: u32, listen: Duration) -> Option<[f64; 4]> {
    let path = scratch("s0_cap.mp4");
    let _ = std::fs::remove_file(&path);
    let capture = AudioLoopback::try_start(&path, pid, true, true, false)?;
    std::thread::sleep(listen);
    drop(capture);
    let mut levels = [0.0; 4];
    let overall = dejavu_win::mf::measure_audio_level(&path).unwrap_or(-1.0);
    println!("S0   overall level in the window: {overall:.4}");
    for (i, l) in levels.iter_mut().enumerate() {
        *l = measure_tone_level_track(&path, fixture_track_hz(i as u32), 0).unwrap_or(0.0);
    }
    let _ = std::fs::remove_file(&path);
    Some(levels)
}

/// The fixture track whose tone is loudest, when it is loud enough to count as heard.
fn heard_track(levels: &[f64; 4]) -> Option<usize> {
    let (i, v) = levels
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, v)| (i, *v))?;
    (v >= HEARD).then_some(i)
}

/// Opens `file` in `exe` and returns which fixture track the player's tree plays, with
/// the levels. `None` when the player never became audible.
fn play_and_listen(exe: &str, process: &'static str, file: &Path) -> Option<(usize, [f64; 4])> {
    let _closer = Closer {
        name: process,
        before: pids_named(process),
    };
    std::process::Command::new(exe).arg(file).spawn().ok()?;
    let start = Instant::now();
    let mut best = None;
    while start.elapsed() < Duration::from_secs(30) && best.is_none() {
        std::thread::sleep(Duration::from_secs(3));
        let Some(root) = tree_root(process) else {
            println!("S0 {process}: no process yet");
            if start.elapsed() > Duration::from_secs(9) {
                // A launcher that exits without leaving a player (the legacy stub).
                break;
            }
            continue;
        };
        let levels = heard_levels(root, Duration::from_secs(3));
        println!("S0 {process} root {root}: levels {levels:.4?}");
        if let Some(levels) = levels
            && let Some(track) = heard_track(&levels)
        {
            best = Some((track, levels));
        }
    }
    best
}

fn ffprobe_default_audio(path: &Path) -> Option<Vec<bool>> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream_disposition=default",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim() == "1")
            .collect()
    })
}

/// Whether a Store app is installed, by package name (`None`: could not ask).
fn store_app_installed(package: &str) -> Option<bool> {
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!("(Get-AppxPackage -Name {package} | Measure-Object).Count"),
        ])
        .output()
        .ok()?;
    let n: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(n > 0)
}

#[test]
#[ignore = "media"]
fn apps_s0_fixture_marks_the_copy() {
    let path = scratch("s0_layout.mp4");
    s0_fixture(&path, true).unwrap();
    let tracks = read_audio_tracks(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(tracks.len(), 5);
    assert_eq!(tracks[0].kind, TrackKind::Mix);
    assert_eq!(tracks[4].kind, TrackKind::MixCopy);
    for t in &tracks[1..4] {
        assert_ne!(t.kind, TrackKind::MixCopy);
    }
}

/// Named `dev_*`: the players sound on the default endpoint, so the test shares nextest's
/// `audio` group with the S1 tests, whose endpoint reference capture would hear it.
#[test]
#[ignore = "desktop"]
fn dev_s0_default_player_track() {
    if !session_is_active() {
        println!("SKIP dev_s0_default_player_track: no active desktop session");
        return;
    }
    let plain = scratch("s0_plain.mp4");
    let copy = scratch("s0_copy.mp4");
    s0_fixture(&plain, false).unwrap();
    s0_fixture(&copy, true).unwrap();

    // The ffprobe half: only the first audio stream is default, in both layouts.
    for (name, path) in [("plain", &plain), ("copy", &copy)] {
        match ffprobe_default_audio(path) {
            Some(flags) => {
                println!("S0 ffprobe {name}: default per audio stream {flags:?}");
                assert_eq!(flags.iter().filter(|d| **d).count(), 1, "{name}: {flags:?}");
                assert!(flags[0], "{name}: track 1 is the default");
            }
            None => println!("SKIP S0 ffprobe {name}: ffprobe is not on PATH"),
        }
    }

    // (label, launcher exe, process name): `explorer.exe <file>` opens the file in the
    // PC's default app, which is the Photos app here; the legacy Media Player launches
    // through its own exe.
    let players = [
        ("Photos (default app for .mp4)", "explorer.exe", "Photos"),
        (
            "Windows Media Player Legacy",
            r"C:\Program Files\Windows Media Player\wmplayer.exe",
            "wmplayer",
        ),
    ];
    let mut failures = Vec::new();
    let mut measured = 0;
    let mut attempted = 0;
    for (label, exe, process) in players {
        let installed = exe == "explorer.exe" || Path::new(exe).exists();
        if !installed || !pids_named(process).is_empty() {
            println!("SKIP S0 {label}: not installed or already running");
            continue;
        }
        for (layout, file) in [("plain", &plain), ("copy", &copy)] {
            attempted += 1;
            match play_and_listen(exe, process, file) {
                Some((track, levels)) => {
                    measured += 1;
                    println!(
                        "S0 {label} {layout}: plays fixture track {} ({} Hz), levels {levels:.4?}",
                        track + 1,
                        fixture_track_hz(track as u32)
                    );
                    if layout == "copy" && track != 0 {
                        failures.push(format!(
                            "{label} plays track {} for the Mix copy layout",
                            track + 1
                        ));
                    }
                }
                None => println!("S0 {label} {layout}: NOT MEASURED (never audible)"),
            }
        }
    }
    for (label, package) in [
        ("Windows Media Player (Store)", "Microsoft.ZuneMusic"),
        ("Films and TV", "Microsoft.ZuneVideo"),
    ] {
        match store_app_installed(package) {
            Some(true) => println!(
                "SKIP S0 {label}: installed, but launching a Store app with a file is not automated here"
            ),
            _ => println!("SKIP S0 {label}: not installed"),
        }
    }
    let _ = std::fs::remove_file(&plain);
    let _ = std::fs::remove_file(&copy);
    println!("S0 players measured (layout runs): {measured}");
    assert!(failures.is_empty(), "{failures:?}");
    // A run that launched players but heard none measured nothing; it must not pass.
    assert!(
        attempted == 0 || measured > 0,
        "S0: {attempted} runs, none audible: NOT MEASURED"
    );
}

// ---- Spike S1: the sum route against the endpoint mix (P1c) ----

/// Runs `dejavu-probe apps <args>` and returns what it printed.
fn probe_apps(args: &[&str]) -> (String, std::process::ExitStatus) {
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_dejavu-probe"))
        .arg("apps")
        .args(args)
        .output()
        .expect("probe runs");
    let text = String::from_utf8_lossy(&run.stdout).to_string();
    print!("{text}");
    (text, run.status)
}

/// The S1 measuring tools on a real capture with a known offset: `dejavu-probe apps
/// prove` plays one member, captures it by endpoint loopback and by include process
/// loopback, shifts the member's copy in software by 0.27, 5, 20 and -5 ms, and both tools
/// (the envelope onset and the lag measurement) must read every shift within 0.5 ms.
/// Named `dev_*`: it plays on the default endpoint (nextest `audio` group).
#[test]
#[ignore = "desktop"]
fn dev_s1_tools_read_known_shifts() {
    if !session_is_active() {
        println!("SKIP dev_s1_tools_read_known_shifts: no active desktop session");
        return;
    }
    let (text, status) = probe_apps(&["prove"]);
    let verdict = text.lines().find(|l| l.starts_with("S1 prove verdict "));
    assert!(
        verdict.is_some_and(|v| v.ends_with("pass true")),
        "S1 tools: {verdict:?} (exit {status:?})"
    );
}

/// Runs `dejavu-probe apps sum <n> runs 10` for 2, 4 and 8 members and holds each to the
/// S1 bars (owner, 2026-11-11): every onset of the calibrated sum within 3 ms of the
/// endpoint capture's, the sum's 1 kHz level within 1 dB of the endpoint's, and no hole
/// over 2 ms that the endpoint capture lacks. Effects and master volume are left as the
/// PC has them (owner rows); the probe prints the endpoint's effects state and judges the
/// level bar only with effects off. A run in which the audio engine glitched (endpoint
/// discontinuity or stamp step, or a process capture losing 20 ms or more) is printed as
/// DISTURBED, not judged, and measured again, at most 10 times per member count. Named
/// `dev_*`: it plays on the default endpoint (nextest `audio` group). It is also
/// load-sensitive and belongs in the run-alone override.
#[test]
#[ignore = "desktop"]
fn dev_s1_sum_matches_endpoint() {
    if !session_is_active() {
        println!("SKIP dev_s1_sum_matches_endpoint: no active desktop session");
        return;
    }
    let mut failures = Vec::new();
    for n in [2, 4, 8] {
        let (text, status) = probe_apps(&["sum", &n.to_string(), "runs", "10"]);
        let verdict = text
            .lines()
            .find(|l| l.starts_with(&format!("S1 verdict n={n} ")));
        match verdict {
            Some(v) if v.ends_with("pass true") => {}
            Some(v) => failures.push(v.to_string()),
            None => failures.push(format!("n={n}: no verdict (exit {status:?})")),
        }
    }
    assert!(failures.is_empty(), "S1 bars failed: {failures:#?}");
}
