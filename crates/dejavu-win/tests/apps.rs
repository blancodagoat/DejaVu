//! Stage 4b per-app audio suite. Plain tests run by default; the gated ones are named
//! `apps_*` (the `apps` nextest group) or `dev_*` (the `audio` group) and run with
//! `cargo test -p dejavu-win --test apps --locked -- --ignored --test-threads=1`.
//! Every tone here is `TONE_PEAK_DUAL` from a child process.

use std::path::PathBuf;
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
    let p = std::env::temp_dir().join(format!("dejavu-apps-{}-{name}.log", std::process::id()));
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
