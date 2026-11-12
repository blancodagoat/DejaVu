//! Stage 4b per-app audio suite. Plain tests run by default; the gated ones are named
//! `apps_*` (the `apps` nextest group) or `dev_*` (the default endpoints, the `audio`
//! group) and run with
//! `cargo test -p dejavu-win --test apps --locked -- --ignored --test-threads=1`.
//! Every tone here is `TONE_PEAK_DUAL` from a child process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dejavu_core::apps::SYSTEM_SOUNDS_KEY;
use dejavu_core::log;
use dejavu_win::sessions::{self, AppsSnapshot, SessionWatcher};
use dejavu_win::testutil::{ChildProc, child_blip, child_tone, child_tone_marked};

const HZ: f64 = 660.0;
const PROBE_KEY: &str = "dejavu-probe";

#[test]
fn apps_suite_links() {
    // Reaching this body proves the target builds and links.
    let linked = std::mem::size_of::<u8>() == 1;
    assert!(linked);
}

/// A fresh log file for this test process.
fn test_log(name: &str) -> PathBuf {
    let p = dejavu_core::testdir::remove_at_exit(
        std::env::temp_dir().join(format!("dejavu-apps-{}-{name}.log", std::process::id())),
    );
    let _ = std::fs::remove_file(&p);
    log::init(p.clone());
    p
}

/// Polls `f` every 5 ms until it is true or `limit` passes; the time it took.
fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let start = Instant::now();
    loop {
        if f() {
            return Some(start.elapsed());
        }
        if start.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn has_pid(s: &AppsSnapshot, pid: u32) -> bool {
    s.sessions.iter().any(|r| r.pid == pid)
}

fn active(s: &AppsSnapshot, pid: u32) -> Option<bool> {
    let rows: Vec<_> = s.sessions.iter().filter(|r| r.pid == pid).collect();
    (!rows.is_empty()).then(|| rows.iter().any(|r| r.active))
}

/// A started watcher that has published its first enumeration.
fn watcher() -> SessionWatcher {
    let w = SessionWatcher::start();
    let first = w.snapshot().taken;
    let ready = wait_for(Duration::from_secs(3), || w.snapshot().taken > first);
    assert!(ready.is_some(), "the watcher published no snapshot");
    w
}

#[test]
#[ignore = "desktop"]
fn apps_watcher_sees_new_session_within_1s() {
    let w = watcher();
    let changes = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&changes);
    w.on_change(Arc::new(move || {
        c.fetch_add(1, Ordering::SeqCst);
    }));
    let child = child_tone(HZ, 3000, true).expect("tone child");
    let seen = wait_for(Duration::from_secs(1), || has_pid(&w.snapshot(), child.pid));
    println!("new session seen after {seen:?}");
    assert!(seen.is_some(), "no session of the tone child within 1 s");
    let snap = w.snapshot();
    let row = snap.sessions.iter().find(|r| r.pid == child.pid).unwrap();
    assert_eq!(row.key, PROBE_KEY);
    assert!(!row.system_sounds);
    assert!(snap.titles.contains_key(PROBE_KEY), "{:?}", snap.titles);
    assert!(changes.load(Ordering::SeqCst) > 0, "on_change never ran");
    w.stop();
}

#[test]
#[ignore = "desktop"]
fn apps_watcher_sees_state_change_within_500ms() {
    let w = watcher();
    const ON: u64 = 800;
    const GAP: u64 = 1500;
    let child = child_blip(HZ, ON as u32, GAP as u32).expect("blip child");
    let t0 = Instant::now();
    let on = wait_for(Duration::from_millis(ON), || {
        active(&w.snapshot(), child.pid) == Some(true)
    });
    assert!(on.is_some(), "the session never showed active");
    // Silent from about t0 + ON: inactive by ON + 500 ms.
    let off = wait_for(
        (t0 + Duration::from_millis(ON + 500)).saturating_duration_since(Instant::now()),
        || active(&w.snapshot(), child.pid) == Some(false),
    );
    println!(
        "inactive at {:?} after the first stream started",
        t0.elapsed()
    );
    assert!(
        off.is_some(),
        "no inactive state within 500 ms of the silence"
    );
    // Plays again from about t0 + ON + GAP: active by then + 500 ms.
    let again = wait_for(
        (t0 + Duration::from_millis(ON + GAP + 500)).saturating_duration_since(Instant::now()),
        || {
            Instant::now() >= t0 + Duration::from_millis(ON + GAP - 200)
                && active(&w.snapshot(), child.pid) == Some(true)
        },
    );
    println!("active again at {:?}", t0.elapsed());
    assert!(
        again.is_some(),
        "no active state within 500 ms of playing again"
    );
    w.stop();
}

#[test]
#[ignore = "desktop"]
fn apps_callbacks_never_activate() {
    sessions::record_threads_for_test(true);
    let w = watcher();
    let mut child = child_blip(HZ, 400, 400).expect("blip child");
    assert!(wait_for(Duration::from_secs(1), || has_pid(&w.snapshot(), child.pid)).is_some());
    child.wait_exit(Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(300));
    w.stop();
    sessions::record_threads_for_test(false);
    let callbacks = sessions::callback_threads_for_test();
    let activations = sessions::activation_threads_for_test();
    println!("callback threads {callbacks:?}, activation threads {activations:?}");
    assert!(!callbacks.is_empty(), "no callback ran");
    assert!(!activations.is_empty(), "no activation was recorded");
    for t in &callbacks {
        assert!(
            !activations.contains(t),
            "thread {t} ran a callback and an activation"
        );
    }
}

#[test]
#[ignore = "desktop"]
fn apps_callback_after_stop_is_harmless() {
    let log_path = test_log("late");
    let w = watcher();
    let late = w.late_callback_for_test();
    w.stop();
    // A callback that lands after stop: the send fails and is ignored.
    late.fire();
    sessions::panic_in_callback_for_test(true);
    // One that panics: contained, logged once.
    late.fire();
    // A real app session after stop: no registration is left to call back.
    let mut child = child_tone(HZ, 300, true).expect("tone child");
    child.wait_exit(Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(300));
    sessions::panic_in_callback_for_test(false);
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let lines = text
        .lines()
        .filter(|l| l.contains("session callback panicked"))
        .count();
    println!("log:\n{text}");
    assert_eq!(lines, 1, "one contained panic line");
    let _ = std::fs::remove_file(log_path);
}

#[test]
#[ignore = "desktop"]
fn apps_root_handle_closes_on_exit() {
    let w = watcher();
    let mut child = child_tone(HZ, 1200, true).expect("tone child");
    let pid = child.pid;
    assert!(wait_for(Duration::from_secs(1), || has_pid(&w.snapshot(), pid)).is_some());
    assert!(!w.root_exited(pid), "the root is running");
    assert!(
        child.wait_exit(Duration::from_secs(5)),
        "the child did not exit"
    );
    let closed = wait_for(Duration::from_secs(1), || w.root_exited(pid));
    println!("root_exited after {closed:?}");
    assert!(
        closed.is_some(),
        "root_exited stayed false 1 s after the exit"
    );
    // The dead root's rows leave the snapshot.
    let gone = wait_for(Duration::from_secs(2), || !has_pid(&w.snapshot(), pid));
    assert!(
        gone.is_some(),
        "the exited root's session stayed in the snapshot"
    );
    w.stop();
}

#[test]
#[ignore = "desktop"]
fn apps_no_single_process_is_flagged() {
    let w = watcher();
    std::thread::sleep(Duration::from_millis(500));
    let snap = w.snapshot();
    for r in snap.sessions.iter().filter(|r| r.system_sounds) {
        assert_eq!(r.key, SYSTEM_SOUNDS_KEY);
        assert!(
            !r.multi_process,
            "system sounds are not an app spanning processes"
        );
    }
    let multi: Vec<_> = snap.sessions.iter().filter(|r| r.multi_process).collect();
    if multi.is_empty() {
        println!("SKIP: no app session reports AUDCLNT_S_NO_SINGLE_PROCESS on this PC now");
    }
    for r in multi {
        println!("multi-process session: {r:?}");
        assert!(!r.system_sounds);
        assert!(!r.key.is_empty() && r.key != SYSTEM_SOUNDS_KEY);
        assert_ne!(r.pid, 0, "a spanning session gets its app's root");
    }
    w.stop();
}

/// The slowest of `n` `snapshot()` calls over `span`.
fn slowest_read(w: &SessionWatcher, span: Duration) -> Duration {
    let start = Instant::now();
    let mut worst = Duration::ZERO;
    while start.elapsed() < span {
        let t = Instant::now();
        let s = w.snapshot();
        worst = worst.max(t.elapsed());
        drop(s);
        std::thread::sleep(Duration::from_millis(1));
    }
    worst
}

#[test]
#[ignore = "desktop"]
fn apps_snapshot_is_lock_free() {
    let w = watcher();
    sessions::delay_worker_for_test(Duration::from_secs(4));
    // The tone's session posts a message; the worker sleeps 4 s on it.
    let _child = child_tone(HZ, 3000, true).expect("tone child");
    std::thread::sleep(Duration::from_millis(300));
    let held_at = w.snapshot().taken;
    let worst = slowest_read(&w, Duration::from_millis(2500));
    println!("slowest snapshot() while the worker is held: {worst:?}");
    assert!(worst < Duration::from_millis(1), "{worst:?}");
    // No publish ran in the window, so the worker really was held; then it catches up.
    assert_eq!(w.snapshot().taken, held_at, "the worker was not held");
    assert!(wait_for(Duration::from_secs(4), || w.snapshot().taken > held_at).is_some());
    w.stop();
}

#[test]
#[ignore = "desktop"]
fn apps_snapshot_read_waits_at_most_a_swap() {
    let w = watcher();
    sessions::hold_snapshot_write_for_test(Duration::from_secs(4));
    let _child = child_tone(HZ, 3000, true).expect("tone child");
    // The next publish (the tone's rebuild or a refresh, within 500 ms) is held.
    std::thread::sleep(Duration::from_millis(600));
    let held_at = w.snapshot().taken;
    let worst = slowest_read(&w, Duration::from_millis(2500));
    println!("slowest snapshot() while a publish is held: {worst:?}");
    assert!(worst < Duration::from_millis(1), "{worst:?}");
    assert_eq!(w.snapshot().taken, held_at, "no publish was held");
    assert!(wait_for(Duration::from_secs(4), || w.snapshot().taken > held_at).is_some());
    w.stop();
}

fn handles() -> u32 {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut n = 0;
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }.expect("handle count");
    n
}

fn threads() -> usize {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    let me = std::process::id();
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }.expect("snapshot");
    let mut e = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut n = 0;
    let mut ok = unsafe { Thread32First(snap, &mut e) }.is_ok();
    while ok {
        if e.th32OwnerProcessID == me {
            n += 1;
        }
        ok = unsafe { Thread32Next(snap, &mut e) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snap) };
    n
}

fn private_bytes() -> u64 {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            c.cb,
        )
    }
    .expect("memory info");
    c.PrivateUsage as u64
}

/// Plays `n` short tone children one after another, each waited out.
fn churn(n: usize) {
    for _ in 0..n {
        let mut c: ChildProc = child_tone(HZ, 60, true).expect("tone child");
        c.wait_exit(Duration::from_secs(3));
    }
}

fn within(start: f64, end: f64, pct: f64) -> bool {
    end <= start * (1.0 + pct / 100.0)
}

#[test]
#[ignore = "desktop"]
fn apps_watcher_no_growth_over_churn() {
    let w = watcher();
    churn(20);
    std::thread::sleep(Duration::from_secs(2));
    let (h0, t0, p0) = (handles(), threads(), private_bytes());
    let begun = Instant::now();
    churn(500);
    std::thread::sleep(Duration::from_secs(2));
    let (h1, t1, p1) = (handles(), threads(), private_bytes());
    let held = w
        .snapshot()
        .sessions
        .iter()
        .filter(|r| r.key == PROBE_KEY)
        .count();
    println!(
        "500 children in {:?}: handles {h0} -> {h1}, threads {t0} -> {t1}, private bytes {p0} -> {p1}, probe rows left {held}",
        begun.elapsed()
    );
    assert!(within(h0 as f64, h1 as f64, 5.0), "handles {h0} -> {h1}");
    assert!(within(t0 as f64, t1 as f64, 5.0), "threads {t0} -> {t1}");
    assert!(
        within(p0 as f64, p1 as f64, 5.0),
        "private bytes {p0} -> {p1}"
    );
    assert!(held <= 1, "rows of exited children stay: {held}");
    w.stop();
}

#[test]
#[ignore = "desktop"]
fn apps_endpoint_dropped_is_opened_again() {
    let w = watcher();
    let first = child_tone(HZ, 5000, true).expect("tone child");
    assert!(wait_for(Duration::from_secs(1), || has_pid(&w.snapshot(), first.pid)).is_some());
    let device = {
        let snap = w.snapshot();
        let row = snap.sessions.iter().find(|r| r.pid == first.pid).unwrap();
        row.device.clone()
    };
    let opened = sessions::endpoints_opened_for_test();
    // The endpoint leaves the active state (as its notification posts it) while its id
    // stays in the active list: the manager is released and opened again.
    w.endpoint_down_for_test(&device);
    let again = wait_for(Duration::from_secs(1), || {
        sessions::endpoints_opened_for_test() > opened
    });
    println!("endpoint opened again after {again:?}");
    assert!(again.is_some(), "the dropped endpoint was not opened again");
    // The new manager's one enumeration finds the session that was playing.
    let back = wait_for(Duration::from_secs(1), || has_pid(&w.snapshot(), first.pid));
    assert!(
        back.is_some(),
        "the playing session is missing after the reopen"
    );
    // Its notification works: a new app is seen.
    let second = child_tone(HZ, 1500, true).expect("tone child");
    let seen = wait_for(Duration::from_secs(1), || {
        has_pid(&w.snapshot(), second.pid)
    });
    println!("new session on the reopened endpoint seen after {seen:?}");
    assert!(seen.is_some(), "no new session on the reopened endpoint");
    assert_eq!(
        sessions::endpoints_opened_for_test(),
        opened + 1,
        "one reopen, no loop"
    );
    w.stop();
}

#[test]
#[ignore = "desktop"]
fn apps_watcher_stops_within_2s() {
    let log_path = test_log("stop");
    let w = watcher();
    let child = child_tone(HZ, 3000, true).expect("tone child");
    assert!(wait_for(Duration::from_secs(1), || has_pid(&w.snapshot(), child.pid)).is_some());
    let t = Instant::now();
    w.stop();
    let took = t.elapsed();
    println!("stop took {took:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(!text.contains("did not stop"), "{text}");
    let _ = std::fs::remove_file(log_path);
}

// ---- Spike S0: which audio track default players play (P1a) ----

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
    let dir = dejavu_core::testdir::remove_at_exit(
        std::env::temp_dir().join(format!("dejavu-apps-{}", std::process::id())),
    );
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

// ---- Spike S3: many include captures at once (P1d) ----

/// Seconds each `includes` leg is held. The gated pass holds each for 30 s, so the whole
/// test stays near five minutes; the plan's bar is 10 minutes per count, which is
/// `DEJAVU_S3_SECS=600` (about 45 minutes in all).
fn s3_secs() -> String {
    std::env::var("DEJAVU_S3_SECS").unwrap_or_else(|_| "30".into())
}

/// Spike S3 (plan P1d, there named `apps_s3_concurrent_includes`): 1, 4, 8 and 16 include
/// captures of quiet child apps, each held for `DEJAVU_S3_SECS` seconds (default 30) with
/// 8 activated in parallel, then 2,000 open-and-close rounds of 8. Bars: no activation
/// failure, 8 active within 5 s, every capture hears its app's burst right after it
/// opened and again after the hold, the probe's CPU at most 3 % of a core at 8, no growth
/// in handles, threads or heap bytes. The CPU reading is the probe's own share on the
/// PC it runs on; it does not settle the plan's bar, which is for a 4500U core. Every
/// burst is `TONE_PEAK_DUAL`, one at a time, asked for by the probe once the captures
/// are open. The rotation (2,000 rounds of 8) is judged by the least-squares slope of the
/// bytes in busy heap blocks, under `S3_SLOPE_BAR` (16) bytes per activation: the buffer's
/// path reads -0.5 to 3.7, a deliberate 64 byte leak per activation 64 to 66 (spike doc
/// C.5). Private bytes climb early and level off, as a raw loop with no DejaVu code does,
/// so they only have a 4 MB cap; handles and threads keep 5 % plus their slack. Named
/// `dev_*`: it plays on the default endpoint (nextest `audio` group).
#[test]
#[ignore = "desktop"]
fn dev_s3_concurrent_includes() {
    if !session_is_active() {
        println!("SKIP dev_s3_concurrent_includes: no active desktop session");
        return;
    }
    let secs = s3_secs();
    let mut failures = Vec::new();
    for n in [1, 4, 8, 16] {
        let (text, status) = probe_apps(&["includes", &n.to_string()[..], "secs", &secs]);
        let verdict = text
            .lines()
            .find(|l| l.starts_with(&format!("S3 verdict n={n} ")));
        match verdict {
            Some(v) if v.contains("pass true") => {}
            Some(v) => failures.push(v.to_string()),
            None => failures.push(format!("n={n}: no verdict (exit {status:?})")),
        }
    }
    let (text, status) = probe_apps(&["rotate", "8", "count", "2000"]);
    match text.lines().find(|l| l.starts_with("S3 rotate verdict ")) {
        Some(v) if v.contains("pass true") => {}
        Some(v) => failures.push(v.to_string()),
        None => failures.push(format!("rotate: no verdict (exit {status:?})")),
    }
    assert!(failures.is_empty(), "S3 bars failed: {failures:#?}");
}

// ---- Spike S8: an app on its own Sonar endpoint (P1e) ----

/// Spike S8 (plan P1e, there named `apps_s8_include_on_routed_endpoint`): a child renders
/// on SteelSeries Sonar's Chat endpoint by id (not the default device) and is captured by
/// include; its onset, with the lag measured on its sweep taken off, is read against the
/// loopback of the Chat endpoint (what an endpoint track 1 would hold of it) over 10
/// clean runs. Bars: the app is heard every run, and every onset is within S4's 15 ms.
/// The 10 ms and 5 ms counts and whether the default endpoint also holds the sound are
/// printed. Prints `SKIP` without a Chat endpoint, and then did not exercise its path.
/// Named `dev_*`: it plays on a render endpoint (nextest `audio` group).
#[test]
#[ignore = "desktop"]
fn dev_s8_include_on_routed_endpoint() {
    if !session_is_active() {
        println!("SKIP dev_s8_include_on_routed_endpoint: no active desktop session");
        return;
    }
    let (text, status) = probe_apps(&["routed", "runs", "10"]);
    let verdict = text.lines().find(|l| l.starts_with("S8 verdict "));
    match verdict {
        Some(v) if v.starts_with("S8 verdict SKIP") => {
            println!("SKIP dev_s8_include_on_routed_endpoint: {v}");
        }
        Some(v) => assert!(
            v.contains("pass true"),
            "S8 bars failed: {v} (exit {status:?})"
        ),
        None => panic!("S8: no verdict (exit {status:?})"),
    }
}

// ---- Stage 4 gate spikes (P13): S2, S5, S6, S10 ----
//
// Named `dev_s<n>_*`, not the plan's `apps_s<n>_*`: each plays on the default endpoint,
// and nextest puts this suite's `dev_*` tests in the `audio` group, so they never run
// beside another test that plays or captures there. S4 and S11 are in `tests/audio.rs`
// and S9 in `tests/buffer.rs` (named `apps_s<n>_*`; those suites are grouped whole).

use dejavu_win::audio::{RawCapture, RawPacket};
use dejavu_win::com::ComGuard;

/// The Goertzel window of `left_tone`: 100 ms.
const TONE_WINDOW: usize = 4800;

/// The loudest 100 ms window's amplitude of `hz` (sample units) in the left channel of
/// `packets`, by Goertzel. A system sound is short and the rest of the capture quiet.
/// A capture shorter than one window reads 0: it holds nothing that can be measured.
fn left_tone(packets: &[RawPacket], hz: f64) -> f64 {
    let mut left: Vec<i16> = Vec::new();
    for p in packets {
        match &p.data {
            Some(d) => left.extend(d.iter().step_by(2).copied()),
            None => left.extend(std::iter::repeat_n(0, p.frames as usize)),
        }
    }
    let k = std::f64::consts::TAU * hz / 48_000.0;
    let coef = 2.0 * k.cos();
    left.as_chunks::<TONE_WINDOW>()
        .0
        .iter()
        .map(|c| {
            let (mut s1, mut s2) = (0.0f64, 0.0f64);
            for v in c {
                let s = *v as f64 + coef * s1 - s2;
                s2 = s1;
                s1 = s;
            }
            2.0 * (s1 * s1 + s2 * s2 - coef * s1 * s2).max(0.0).sqrt() / c.len() as f64
        })
        .fold(0.0, f64::max)
}

fn peak_of(packets: &[RawPacket]) -> i16 {
    packets
        .iter()
        .filter_map(|p| p.data.as_ref())
        .flat_map(|d| d.iter().map(|s| s.saturating_abs()))
        .max()
        .unwrap_or(0)
}

// ---- Spike S2: the step between routes inside one clip ----

/// The S2 bar (design section 5): the step at a route change is under this, else remux
/// applies a per-kind offset.
const S2_BAR_MS: f64 = 15.0;

/// Pulls `<key> [lo,hi]` out of an S1 verdict line.
fn verdict_range(line: &str, key: &str) -> Option<(f64, f64)> {
    let rest = line.split(&format!("{key} [")).nth(1)?;
    let inner = rest.split(']').next()?;
    let (lo, hi) = inner.split_once(',')?;
    Some((lo.parse().ok()?, hi.parse().ok()?))
}

/// Spike S2 (design section 5): the step a clip takes where track 1 changes route,
/// endpoint to exclude to sum, same onset. Each route's onset is read against the
/// endpoint capture's by the S1 tool (`dejavu-probe apps sum 2 runs 5`): the endpoint
/// route is the reference (position 0), the sum is calibrated to it, and the exclude
/// route is whatever `exclude_vs_endpoint_ms` prints. In a clip each route's segment is
/// then moved by the save as its sidecar's route says (`route_audio_shift_100ns`, the
/// remedy of the plan's Q9): the exclude route earlier by 27.65 ms, the sum and the
/// endpoint not at all. The steps are the differences of the moved positions at their
/// extremes, and the test fails when one is over 15 ms (owner's bar: under 20 ms). That
/// the save applies exactly that move to a segment of each route is checked on files by
/// `media_save_moves_a_process_loopback_segment` and
/// `media_concat_keeps_moved_segments_in_order` (`tests/remux.rs`); the raw steps are
/// printed too. Named `dev_*`: it plays on the default endpoint.
#[test]
#[ignore = "desktop"]
fn dev_s2_route_step_inside_one_clip() {
    if !session_is_active() {
        println!("SKIP dev_s2_route_step_inside_one_clip: no active desktop session");
        return;
    }
    let (text, status) = probe_apps(&["sum", "2", "runs", "5"]);
    let Some(v) = text.lines().find(|l| l.starts_with("S1 verdict n=2 ")) else {
        panic!("S2: no S1 verdict (exit {status:?})");
    };
    let Some((ex_lo, ex_hi)) = verdict_range(v, "exclude_vs_endpoint_ms") else {
        panic!("S2: the exclude route was not measured: {v}");
    };
    let (sum_lo, sum_hi) = verdict_range(v, "range_ms").unwrap_or((0.0, 0.0));
    let raw_exclude = ex_lo.abs().max(ex_hi.abs());
    // The save's move per route, in ms (100 ns / 10 000).
    use dejavu_core::remux_plan::route_audio_shift_100ns;
    use dejavu_core::tracks::RouteKind;
    let moved = |r: RouteKind| route_audio_shift_100ns(Some(r), None) as f64 / 10_000.0;
    let (ex_lo, ex_hi) = (
        ex_lo + moved(RouteKind::Exclude),
        ex_hi + moved(RouteKind::Exclude),
    );
    let (sum_lo, sum_hi) = (
        sum_lo + moved(RouteKind::Sum),
        sum_hi + moved(RouteKind::Sum),
    );
    assert_eq!(
        moved(RouteKind::Endpoint),
        0.0,
        "the endpoint route is the reference"
    );
    let endpoint_to_exclude = ex_lo.abs().max(ex_hi.abs());
    let endpoint_to_sum = sum_lo.abs().max(sum_hi.abs());
    let exclude_to_sum = (ex_lo - sum_hi).abs().max((ex_hi - sum_lo).abs());
    println!(
        "S2 steps ms after the save's move: endpoint to exclude {endpoint_to_exclude:.1} (exclude {ex_lo:+.1}..{ex_hi:+.1}, \
         {raw_exclude:.1} before the move), endpoint to sum {endpoint_to_sum:.1} (sum {sum_lo:+.2}..{sum_hi:+.2}), \
         exclude to sum {exclude_to_sum:.1}, bar {S2_BAR_MS}"
    );
    assert!(
        endpoint_to_sum <= S2_BAR_MS,
        "S2: the sum is {endpoint_to_sum:.1} ms from the endpoint route"
    );
    assert!(
        endpoint_to_exclude <= S2_BAR_MS && exclude_to_sum <= S2_BAR_MS,
        "S2: a clip that changes route steps by up to {:.1} ms at the exclude boundary after the save's move (bar {S2_BAR_MS} ms)",
        endpoint_to_exclude.max(exclude_to_sum)
    );
}

// ---- Spike S5: the Windows sounds session ----

/// A 1 s mono 48 kHz 1 kHz sine at `TONE_PEAK` amplitude, as a WAV file.
fn write_quiet_wav(path: &Path) {
    let n = 48_000usize;
    let mut data = Vec::with_capacity(n * 2);
    for i in 0..n {
        let s = (dejavu_win::testutil::TONE_PEAK
            * (std::f64::consts::TAU * 1000.0 * i as f64 / 48_000.0).sin()) as i16;
        data.extend_from_slice(&s.to_le_bytes());
    }
    let mut w = Vec::new();
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&48_000u32.to_le_bytes());
    w.extend_from_slice(&96_000u32.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(data.len() as u32).to_le_bytes());
    w.extend_from_slice(&data);
    std::fs::write(path, w).unwrap();
}

/// Spike S5 (design section 5), the part that can run unattended: a helper process
/// plays a quiet sound as a Windows system sound (`PlaySound` with `SND_SYSTEM`, from a
/// PowerShell child), and the session watcher, the endpoint capture, an include and an
/// exclude capture of the helper and an include capture of pid 0 (the pid the
/// system-sounds session reports) read it. Asserted: process loopback follows the
/// process that renders the sound, whatever session it is in (include of the helper
/// hears it, exclude of the helper drops it). Printed: whether the system-sounds
/// session went active with it, and what an include of pid 0 does.
///
/// S5's own question is NOT MEASURED here: whether a sound the shell plays itself can
/// be captured alone. This test triggers no shell sound (it would play at the system
/// volume, past the tone rules), so it says nothing about that, and Own stays off for
/// Windows sounds (P3). The owner row is in the stage 4 gate's manual checks. Prints
/// `SKIP` when the endpoint itself did not hear the helper. Named `dev_*`: it plays a
/// quiet sound on the default endpoint.
#[test]
#[ignore = "desktop"]
fn dev_s5_system_sounds_session() {
    if !session_is_active() {
        println!("SKIP dev_s5_system_sounds_session: no active desktop session");
        return;
    }
    let _com = ComGuard::mta();
    let wav = scratch("s5.wav");
    write_quiet_wav(&wav);
    let script = format!(
        "Add-Type -Name W -Namespace S5 -MemberDefinition '[DllImport(\"winmm.dll\", CharSet=CharSet.Unicode)] public static extern bool PlaySound(string s, IntPtr h, uint f);'; \
         Write-Output $PID; \
         for ($i = 0; $i -lt 6; $i++) {{ [void][S5.W]::PlaySound('{}', [IntPtr]::Zero, 0x220003); Start-Sleep -Milliseconds 300 }}",
        wav.display()
    );
    let w = watcher();
    let mut child = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("powershell starts");
    use std::io::BufRead;
    let mut line = String::new();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    reader.read_line(&mut line).ok();
    let Ok(pid) = line.trim().parse::<u32>() else {
        let _ = child.kill();
        let _ = child.wait();
        w.stop();
        println!("SKIP dev_s5_system_sounds_session: the helper did not report a pid");
        return;
    };
    let mut endpoint = RawCapture::endpoint().expect("endpoint capture");
    let mut include = RawCapture::process(pid, true);
    let mut exclude = RawCapture::process(pid, false);
    let mut zero = RawCapture::process(0, true);
    let (mut e, mut i, mut x, mut z) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut system_rows = 0usize;
    let mut system_active = false;
    let mut system_pids = std::collections::BTreeSet::new();
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(7) {
        let _ = endpoint.read(&mut e);
        if let Ok(c) = include.as_mut() {
            let _ = c.read(&mut i);
        }
        if let Ok(c) = exclude.as_mut() {
            let _ = c.read(&mut x);
        }
        if let Ok(c) = zero.as_mut() {
            let _ = c.read(&mut z);
        }
        let snap = w.snapshot();
        for r in snap.sessions.iter().filter(|r| r.system_sounds) {
            system_rows += 1;
            system_active |= r.active;
            system_pids.insert(r.pid);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    w.stop();
    let (le, li, lx, lz) = (
        left_tone(&e, 1000.0),
        left_tone(&i, 1000.0),
        left_tone(&x, 1000.0),
        left_tone(&z, 1000.0),
    );
    println!(
        "S5: helper pid {pid}; system-sounds rows {system_rows} (pids {system_pids:?}, active seen {system_active}); \
         1 kHz endpoint {le:.1}, include {li:.1} (opened: {}), exclude {lx:.1} (opened: {}), include of pid 0 {lz:.1} (opened: {}); peaks {} {} {} {}",
        include.is_ok(),
        exclude.is_ok(),
        zero.is_ok(),
        peak_of(&e),
        peak_of(&i),
        peak_of(&x),
        peak_of(&z)
    );
    if le < 20.0 {
        println!("SKIP dev_s5_system_sounds_session: the endpoint did not hear the sound");
        return;
    }
    println!(
        "S5 helper result: include of the playing process captures it {}; exclude of it drops it {}; the system-sounds session was active {system_active}",
        li > le / 2.0,
        lx < le / 2.0
    );
    println!(
        "S5 shell-played Windows sounds: NOT MEASURED (no shell sound is triggered here; owner row)"
    );
    assert!(
        include.is_ok() && exclude.is_ok(),
        "S5: a process capture of the helper did not open"
    );
    assert!(
        li > le / 2.0,
        "S5: include of the process that plays the system sound does not hear it: {li:.1} against {le:.1} on the endpoint"
    );
    assert!(
        lx < le / 2.0,
        "S5: exclude of the process that plays the system sound still holds it: {lx:.1} against {le:.1} on the endpoint"
    );
}

// ---- Spike S6: a capture on an exited pid ----

/// Spike S6 (design section 5), raw part: an include capture of a process that exits
/// while it is captured keeps answering `read` at once (an error or nothing, never a
/// hang), the first error comes within 1 s of the exit when there is one, and a capture
/// asked for on the already exited pid fails or answers within the activation wait.
/// The pump's own handling is covered elsewhere: a dead sum member by
/// `audio_sum_dead_member_does_not_shorten` (`tests/audio.rs`), a kept-out app that
/// starts under a new pid by `audio_discord_started_mid_segment_stays_out` and
/// `audio_silent_discord_started_after_snapshot_is_in_k` (`tests/buffer.rs`). The 2 s
/// bound on that guard hit has no test of its own.
#[test]
#[ignore = "desktop"]
fn dev_s6_capture_on_an_exited_pid() {
    if !session_is_active() {
        println!("SKIP dev_s6_capture_on_an_exited_pid: no active desktop session");
        return;
    }
    let _com = ComGuard::mta();
    let child = child_tone(HZ, 20_000, true).expect("tone child");
    let pid = child.pid;
    let mut cap = RawCapture::process(pid, true).expect("include capture opens");
    let mut out = Vec::new();
    std::thread::sleep(Duration::from_millis(600));
    let _ = cap.read(&mut out);
    assert!(
        peak_of(&out) > 0,
        "S6: the capture heard the child before it exited"
    );
    drop(child);
    let exited = Instant::now();
    let mut first_error = None;
    let mut slowest = Duration::ZERO;
    let mut reads = 0u32;
    while exited.elapsed() < Duration::from_secs(3) {
        let t = Instant::now();
        out.clear();
        let r = cap.read(&mut out);
        slowest = slowest.max(t.elapsed());
        reads += 1;
        if r.is_err() && first_error.is_none() {
            first_error = Some(exited.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("S6: {reads} reads after the exit; slowest {slowest:?}; first error {first_error:?}");
    drop(cap);
    let t = Instant::now();
    let late = RawCapture::process(pid, true);
    let took = t.elapsed();
    println!(
        "S6: a capture asked for on the exited pid: {} after {took:?}",
        if late.is_ok() { "opened" } else { "refused" }
    );
    assert!(
        slowest < Duration::from_millis(250),
        "S6: a read after the exit took {slowest:?}"
    );
    assert!(
        first_error.is_none_or(|e| e < Duration::from_secs(1)),
        "S6: the first read error came {first_error:?} after the exit"
    );
    assert!(
        took < Duration::from_secs(4),
        "S6: opening on a dead pid took {took:?}"
    );
}

// ---- Spike S10: include capture silence on build 26200 ----

/// How many reopen rounds S10 makes.
const S10_ROUNDS: usize = 20;
/// The design's bar: sound is heard this soon after a capture opens, else the watchdog
/// (the silent-capture reopen of design 2.13) has something to do.
const S10_HEARD_WITHIN: Duration = Duration::from_secs(3);

/// Spike S10 (design section 5): include capture of a playing child, opened and closed
/// 20 times in a row on this build of Windows (26200 is the build MeetCap #38 reports
/// zeros on). Each capture must hear its child within 3 s (the watchdog's window), so a
/// round that stays silent is the failure the watchdog exists for. The session meter is
/// not read: a child that plays a tone has a meter reading by construction. The product
/// has no silent-capture watchdog yet (design 2.13); this measures whether it is needed.
/// Named `dev_*`: it plays a quiet tone on the default endpoint.
#[test]
#[ignore = "desktop"]
fn dev_s10_include_capture_hears_a_playing_app() {
    if !session_is_active() {
        println!("SKIP dev_s10_include_capture_hears_a_playing_app: no active desktop session");
        return;
    }
    let _com = ComGuard::mta();
    let mut child = child_tone_marked(HZ, 60_000, true).expect("tone child");
    let mut silent = Vec::new();
    let mut times = Vec::new();
    for round in 0..S10_ROUNDS {
        let Ok(mut cap) = RawCapture::process(child.pid, true) else {
            silent.push(format!("round {round}: the capture did not open"));
            continue;
        };
        let began = Instant::now();
        let mut out = Vec::new();
        let mut heard = None;
        while began.elapsed() < S10_HEARD_WITHIN && heard.is_none() {
            out.clear();
            let _ = cap.read(&mut out);
            if peak_of(&out) > 20 {
                heard = Some(began.elapsed());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        match heard {
            Some(t) => times.push(t.as_secs_f64() * 1000.0),
            None => silent.push(format!(
                "round {round}: silent for {S10_HEARD_WITHIN:?} (child alive: {})",
                child.alive()
            )),
        }
        drop(cap);
        std::thread::sleep(Duration::from_millis(150));
    }
    times.sort_by(f64::total_cmp);
    println!(
        "S10: {} of {S10_ROUNDS} captures heard the app; time to first sound ms: min {:.0}, median {:.0}, max {:.0}; silent: {silent:?}",
        times.len(),
        times.first().copied().unwrap_or(0.0),
        times.get(times.len() / 2).copied().unwrap_or(0.0),
        times.last().copied().unwrap_or(0.0)
    );
    assert!(
        silent.is_empty(),
        "S10: include captures stayed silent while the app played: {silent:?}; the design 2.13 watchdog is needed"
    );
}
