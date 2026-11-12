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
use dejavu_win::testutil::{ChildProc, child_blip, child_tone};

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
