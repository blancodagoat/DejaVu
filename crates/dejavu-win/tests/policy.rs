//! Stage 4 policy suite: serialized restarts, the policy's start parameters and the
//! foreground game pid. Plain tests run by default; the gated ones with
//! `cargo test -p dejavu-win --test policy --locked -- --ignored --test-threads=1`.
//! Gated tests are named `audio_*` for their nextest group.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use dejavu_core::config::{Config, GameProfileCfg, HdrPref, Quality};
use dejavu_core::hdr_math::AdvancedColor;
use dejavu_core::log;
use dejavu_core::profiles::{GAME_DWELL, MIN_SWITCH_GAP, POLICY_POLL, PROFILE_DWELL};
use dejavu_win::buffer::{RESTART_WORST_CASE, ReplayBuffer, SHUTDOWN_BUDGET, StartParams};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{self, CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::{native, policy};

use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

const PROBE: &str = env!("CARGO_BIN_EXE_dejavu-probe");

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// One log file for the whole test binary: the logger is process-global.
fn log_file() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let p = dejavu_core::testdir::remove_at_exit(
            std::env::temp_dir().join(format!("dejavu-policy-log-{}.txt", std::process::id())),
        );
        let _ = std::fs::remove_file(&p);
        log::init(p.clone());
        p
    })
}

fn log_text() -> String {
    std::fs::read_to_string(log_file()).unwrap_or_default()
}

/// The log written since `mark` (a length of `log_text()`).
fn log_since(mark: usize) -> String {
    log_text().get(mark..).unwrap_or_default().to_string()
}

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-policy", test)
}

/// A buffer over `<dir>/buffer` saving into `<dir>/clips`, 2 s segments, pinned to the
/// first display, with every flag a test config needs off the live config.
fn buffer(d: &Path) -> ReplayBuffer {
    buffer_with(d, |_| {})
}

/// `buffer` with `edit` applied to its config first.
fn buffer_with(d: &Path, edit: impl FnOnce(&mut Config)) -> ReplayBuffer {
    log_file();
    let mut config = Config::defaults(d.join("clips"));
    if let Some((_, device)) = native::list_displays().into_iter().next() {
        config.capture_target = device;
    }
    // No audio: the policy suite never opens a device.
    config.system_audio = false;
    config.microphone = false;
    edit(&mut config);
    ReplayBuffer::new(
        Arc::new(RwLock::new(config)),
        d.join("buffer"),
        2,
        Arc::new(|m: String| log::write(&format!("test: on_failed: {m}"))),
    )
}

fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < limit {
        if f() {
            return true;
        }
        thread::sleep(ms(20));
    }
    f()
}

/// SKIP unless the desktop delivers frames (locked or asleep screens do not).
fn desktop_ok() -> bool {
    log_file();
    let _com = ComGuard::mta();
    let engine = CaptureEngine::new(
        Target::Monitor(native::primary_monitor()),
        EngineOptions {
            fps: 30,
            quality: 60,
            duplicate: false,
            format: CaptureFormat::Sdr,
        },
        Arc::new(|_| {}),
    );
    match engine {
        Ok(e) => {
            let path = std::env::temp_dir()
                .join(format!("dejavu-policy-probe-{}.mp4", std::process::id()));
            let _activity = Activity::start();
            let ok = e.start(&path).is_ok() && {
                thread::sleep(ms(1500));
                e.frames_in_segment() > 0
            };
            drop(e);
            let _ = std::fs::remove_file(&path);
            if !ok {
                println!("SKIP: the desktop is not delivering frames");
            }
            ok
        }
        Err(e) => {
            println!("SKIP: no capture engine ({e})");
            false
        }
    }
}

/// A small topmost window that keeps moving, so 2 s segments never come out empty
/// (an empty segment streak rebuilds the engine, an extra restart).
struct Activity(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl Activity {
    fn start() -> Activity {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let t = thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("dejavu policy activity"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut i = 0;
            while !flag.load(Ordering::SeqCst) {
                i = (i + 4) % 400;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    i,
                    i,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                thread::sleep(ms(10));
            }
            let _ = DestroyWindow(hwnd);
        });
        Activity(stop, Some(t))
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

/// The most engines alive at once while it ran.
struct EngineWatch(Arc<AtomicBool>, Option<thread::JoinHandle<usize>>);

impl EngineWatch {
    fn start() -> EngineWatch {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let t = thread::spawn(move || {
            let mut most = 0;
            while !flag.load(Ordering::SeqCst) {
                most = most.max(engine::live_engines());
                thread::sleep(ms(2));
            }
            most
        });
        EngineWatch(stop, Some(t))
    }

    fn most(mut self) -> usize {
        self.0.store(true, Ordering::SeqCst);
        self.1.take().map_or(0, |t| t.join().unwrap())
    }
}

/// A silent child named `dejavu-probe`: the worker mode waits for a request on stdin.
struct Child0(Child);

impl Child0 {
    fn spawn() -> Child0 {
        let child = Command::new(PROBE)
            .arg("worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dejavu-probe");
        Child0(child)
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Child0 {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn started(text: &str) -> usize {
    text.matches("buffering started").count()
}

/// A started buffer with its engine up, or `None` (printed SKIP).
fn running_buffer(d: &Path) -> Option<ReplayBuffer> {
    let b = buffer(d);
    b.start();
    if !wait_until(secs(5), || b.running()) {
        println!("SKIP: the buffer did not start");
        b.shutdown();
        return None;
    }
    Some(b)
}

#[test]
fn restart_worst_case_is_two_engine_ops_and_the_self_test() {
    use dejavu_core::capture_math::AV1_SELF_TEST_WORST_CASE;
    use dejavu_win::buffer::ENGINE_OP_TIMEOUT;
    assert_eq!(
        RESTART_WORST_CASE,
        2 * ENGINE_OP_TIMEOUT + AV1_SELF_TEST_WORST_CASE
    );
}

#[test]
fn policy_restart_does_nothing_when_stopped_or_closed() {
    let d = dir("stopped");
    let b = buffer(&d);
    assert!(
        !b.policy_restart("stopped"),
        "a stopped buffer stays stopped"
    );
    assert!(!b.running());
    b.shutdown();
    assert!(
        !b.policy_restart("closed"),
        "nothing restarts after shutdown"
    );
    assert!(!b.running());
    assert!(!log_text().contains("policy: stopped"));
    assert!(!log_text().contains("policy: closed"));
}

#[test]
fn policy_restart_waits_for_engine_op() {
    let d = dir("waits");
    let b = buffer(&d);
    let held = b.hold_engine_op_for_test();
    assert_eq!(b.saves_in_flight(), 1, "the hold registers like a save");
    let me = b.clone();
    let t = thread::spawn(move || {
        let r = me.policy_restart("waits");
        (r, Instant::now())
    });
    thread::sleep(ms(600));
    assert!(
        !t.is_finished(),
        "policy_restart ran while engine_op was held"
    );
    let released = Instant::now();
    drop(held);
    let (r, done) = t.join().unwrap();
    assert!(done >= released);
    assert!(!r, "a stopped buffer is not restarted");
    assert_eq!(b.saves_in_flight(), 0);
    b.shutdown();
}

#[test]
fn shutdown_is_never_hostage_to_engine_op() {
    let d = dir("hostage");
    let b = buffer(&d);
    let mark = log_text().len();
    let held = b.hold_engine_op_for_test();
    let t = Instant::now();
    b.shutdown_within(ms(800));
    let took = t.elapsed();
    assert!(took < secs(3), "shutdown took {took:?}");
    let text = log_since(mark);
    assert!(
        text.contains("shutdown: a restart or save still holds the engine"),
        "{text}"
    );
    drop(held);
}

/// A restart holding `engine_op` whose stop is wedged too (the 1.4 issue #4 dead audio
/// device): shutdown keeps one engine op of its budget for its own stop, so the whole
/// exit stays inside the budget and clear of the 10 s watchdog.
#[test]
fn shutdown_with_a_wedged_restart_stays_in_budget() {
    let d = dir("wedged");
    let b = buffer(&d);
    let held = b.hold_engine_op_for_test();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let me = b.clone();
    let state = thread::spawn(move || {
        me.hold_state_for_test(SHUTDOWN_BUDGET + secs(3), move || held_tx.send(()).unwrap())
    });
    held_rx.recv().unwrap();
    let t = Instant::now();
    b.shutdown();
    let took = t.elapsed();
    assert!(took < SHUTDOWN_BUDGET + ms(700), "shutdown took {took:?}");
    drop(held);
    state.join().unwrap();
}

#[test]
fn start_params_default_to_the_global_config() {
    let d = dir("params");
    let b = buffer(&d);
    let c = Config::defaults(d.join("clips"));
    assert_eq!(
        b.active(),
        StartParams {
            fps: c.fps,
            quality: c.quality,
            format: CaptureFormat::Sdr,
            profile: None,
        }
    );
    b.shutdown();
}

#[test]
fn a_pinned_game_pid_stays() {
    let d = dir("pinned");
    let b = buffer(&d);
    b.set_foreground_source(Box::new(|| Some(4242)));
    b.set_game_pid_for_test(7);
    thread::sleep(secs(3));
    assert_eq!(b.game_pid(), 7, "the policy thread overwrote a pinned pid");
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_policy_restart_waits_for_save() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("restart-waits");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    let mark = log_text().len();
    let held = b.hold_engine_op_for_test();
    wish_a_change(&b);
    let me = b.clone();
    let t = thread::spawn(move || {
        let r = me.policy_restart("profile switch (test)");
        (r, Instant::now())
    });
    thread::sleep(secs(3));
    assert!(
        !t.is_finished(),
        "the restart ran while a save held engine_op"
    );
    assert_eq!(started(&log_since(mark)), 0, "nothing restarted yet");
    let released = Instant::now();
    drop(held);
    let (r, done) = t.join().unwrap();
    assert!(r, "the running buffer was restarted");
    assert!(done >= released, "returned before the save let go");
    let text = log_since(mark);
    assert_eq!(
        text.matches("policy: profile switch (test)").count(),
        1,
        "{text}"
    );
    assert_eq!(started(&text), 1, "exactly one restart: {text}");
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_save_requested_during_policy_restart() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("save-during");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    // Two segments on disk first, so the save has something to stitch.
    thread::sleep(secs(5));
    let mark = log_text().len();
    wish_a_change(&b);
    let me = b.clone();
    let restart = thread::spawn(move || {
        let r = me.policy_restart("save race (test)");
        (r, Instant::now())
    });
    // The restart takes engine_op first.
    assert!(wait_until(secs(2), || log_since(mark)
        .contains("policy: save race (test)")));
    let requested = Instant::now();
    let me = b.clone();
    let save = thread::spawn(move || {
        let _com = ComGuard::mta();
        (me.save("policytest"), Instant::now())
    });
    let (r, restart_done) = restart.join().unwrap();
    assert!(r);
    let (saved, save_done) = save.join().unwrap();
    let saved = saved.expect("the save after the restart");
    let clip = saved.newest().expect("a clip").to_path_buf();
    // The save's stop ran once the restart let go of engine_op: inside one restart.
    let text = log_since(mark);
    let policy_at = text.find("policy: save race (test)").unwrap();
    let restarted_at = text
        .find("buffering started")
        .expect("the restart started an engine");
    let stop_at = text
        .find("save: stopping the engine (policytest)")
        .expect("the save logged its stop");
    assert!(policy_at < restarted_at, "{text}");
    assert!(
        restarted_at < stop_at,
        "the save stopped the engine inside the restart: {text}"
    );
    // Since 2.0 the save resumes the engine before its remux: stop, resume, a fresh
    // engine, and only then the clip's timing line.
    let resume_at = stop_at
        + text[stop_at..]
            .find("save: resuming the engine (policytest)")
            .expect("the save resumed the engine");
    let resumed_at = resume_at
        + text[resume_at..]
            .find("buffering started")
            .expect("the resume started an engine");
    // This save's own timing line: the one that ends with its name.
    let (timing_at, timing) = text
        .match_indices('\n')
        .map(|(i, _)| i + 1)
        .chain(std::iter::once(0))
        .filter_map(|at| {
            let line = text[at..].lines().next()?;
            (line.contains(" segments, ") && line.ends_with("(policytest)")).then_some((at, line))
        })
        .min_by_key(|(at, _)| *at)
        .expect("the save's timing line");
    assert!(
        resumed_at < timing_at,
        "the engine restarted only after the remux: {text}"
    );
    assert!(timing.contains(", resume "), "{timing}");
    assert!(
        save_done.duration_since(requested) < RESTART_WORST_CASE + secs(6),
        "the save took {:?}",
        save_done.duration_since(requested)
    );
    assert!(
        save_done.duration_since(restart_done) < secs(6),
        "the clip came {:?} after the restart",
        save_done.duration_since(restart_done)
    );
    assert!(clip.is_file(), "{clip:?}");
    assert!(b.running(), "buffering resumed after the save");
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_restarts_are_serialized() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("serialized");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    let watch = EngineWatch::start();
    let mark = log_text().len();
    wish_a_change(&b);
    let me = b.clone();
    let policy = thread::spawn(move || me.policy_restart("serialized (test)"));
    assert!(wait_until(secs(2), || log_since(mark)
        .contains("policy: serialized (test)")));
    let others: Vec<_> = (0..2)
        .map(|_| {
            let me = b.clone();
            thread::spawn(move || me.restart())
        })
        .collect();
    let limit = Instant::now() + RESTART_WORST_CASE * 3;
    for t in others.iter() {
        while !t.is_finished() {
            assert!(Instant::now() < limit, "restarts deadlocked");
            thread::sleep(ms(20));
        }
    }
    for t in others {
        t.join().unwrap();
    }
    assert!(policy.join().unwrap());
    let most = watch.most();
    let text = log_since(mark);
    assert_eq!(started(&text), 3, "three restarts in sequence: {text}");
    assert!(most <= 1, "{most} engines were alive at once");
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_shutdown_waits_for_policy_restart() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("shutdown");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    thread::sleep(secs(3));
    let mark = log_text().len();
    wish_a_change(&b);
    let me = b.clone();
    let policy = thread::spawn(move || me.policy_restart("shutdown race (test)"));
    assert!(wait_until(secs(2), || log_since(mark)
        .contains("policy: shutdown race (test)")));
    let t = Instant::now();
    b.shutdown();
    let took = t.elapsed();
    assert!(took < SHUTDOWN_BUDGET + ms(500), "shutdown took {took:?}");
    let _ = policy.join().unwrap();
    assert!(!b.running());
    assert!(
        wait_until(secs(1), || engine::live_engines() == 0),
        "an engine outlived shutdown"
    );
    // Nothing starts later either.
    thread::sleep(secs(2));
    assert_eq!(
        engine::live_engines(),
        0,
        "an engine started after shutdown"
    );
    assert!(!b.running());
    let text = log_since(mark);
    assert!(!text.contains("policy restart is still running"), "{text}");
}

#[test]
#[ignore = "desktop"]
fn audio_game_pid_follows_foreground() {
    let d = dir("game-pid");
    let b = buffer(&d);
    let child = Child0::spawn();
    let fg = Arc::new(AtomicU32::new(child.pid()));
    let src = fg.clone();
    b.set_foreground_source(Box::new(move || Some(src.load(Ordering::SeqCst))));
    // The first poll can see the real foreground before the source is set; the game
    // focus dwell then decides.
    assert!(
        wait_until(GAME_DWELL + 2 * POLICY_POLL + secs(1), || b.game_pid()
            == child.pid()),
        "game_pid {} is not the child {}",
        b.game_pid(),
        child.pid()
    );
    // Our own window in front keeps the game.
    fg.store(std::process::id(), Ordering::SeqCst);
    thread::sleep(secs(5));
    assert_eq!(b.game_pid(), child.pid(), "DejaVu took the game's place");
    // No foreground at all keeps it too.
    fg.store(0, Ordering::SeqCst);
    thread::sleep(secs(3));
    assert_eq!(b.game_pid(), child.pid());
    b.shutdown();

    // A Discord client (a stand-in name) never becomes the game.
    let d = dir("game-pid-discord");
    let b = buffer(&d);
    b.set_discord_names_for_test(vec!["dejavu-probe".into()]);
    let pid = child.pid();
    b.set_foreground_source(Box::new(move || Some(pid)));
    thread::sleep(secs(5));
    assert_eq!(b.game_pid(), 0, "an excluded app became the game");
    b.shutdown();
}

/// A pause that lands while a restart is between its stop and its start: the restart's
/// start leaves the buffer paused instead of undoing the pause.
#[test]
#[ignore = "desktop"]
fn audio_pause_during_a_restart_stands() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("pause-during");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    let mark = log_text().len();
    // The state lock held keeps the restart inside its stop while the pause comes in.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let me = b.clone();
    let state =
        thread::spawn(move || me.hold_state_for_test(secs(2), move || held_tx.send(()).unwrap()));
    held_rx.recv().unwrap();
    let me = b.clone();
    let restart = thread::spawn(move || me.restart());
    thread::sleep(ms(300));
    b.pause();
    restart.join().unwrap();
    state.join().unwrap();
    thread::sleep(secs(1));
    let text = log_since(mark);
    assert!(!b.running(), "the restart undid the pause: {text}");
    assert!(b.status().paused_by_user, "{text}");
    assert_eq!(started(&text), 0, "{text}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// Sets a wish the running engine does not match (another fps, a test profile), so a
/// `policy_restart` has something to apply.
fn wish_a_change(b: &ReplayBuffer) {
    let a = b.active();
    b.set_wanted(Some(StartParams {
        fps: if a.fps == 30 { 60 } else { 30 },
        profile: Some("test".into()),
        ..a
    }));
}

/// A policy restart for a wish already in force restarts nothing: a save that ran
/// between the policy's check and its restart already started the wished engine.
#[test]
#[ignore = "desktop"]
fn audio_policy_restart_skips_a_wish_in_force() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("in-force");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    let mark = log_text().len();
    assert!(b.policy_restart("in force (test)"), "the wish is in force");
    let text = log_since(mark);
    assert_eq!(started(&text), 0, "{text}");
    assert!(
        text.contains("policy: in force (test): already running as wished"),
        "{text}"
    );
    wish_a_change(&b);
    assert!(b.policy_restart("a change (test)"));
    let text = log_since(mark);
    assert_eq!(started(&text), 1, "{text}");
    assert_eq!(b.active().fps, 30);
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

// ---- Profile switching in the buffer ----

/// A buffer whose config holds a `{fps 30}` profile under the probe's game key. The
/// global setting stays 60 fps, quality High.
fn profiled_buffer(d: &Path) -> ReplayBuffer {
    buffer_with(d, |c| {
        c.game_profiles.insert(
            "dejavu-probe".into(),
            GameProfileCfg {
                fps: Some(30),
                ..GameProfileCfg::default()
            },
        );
    })
}

/// `profiled_buffer`, started, or `None` (printed SKIP).
fn running_profiled(d: &Path) -> Option<ReplayBuffer> {
    let b = profiled_buffer(d);
    b.start();
    if !wait_until(secs(5), || b.running()) {
        println!("SKIP: the buffer did not start");
        b.shutdown();
        return None;
    }
    Some(b)
}

/// How long a profile switch may take once its game is in front: the dwell, two polls
/// of slack and the restart itself.
fn switch_limit() -> Duration {
    PROFILE_DWELL + 2 * POLICY_POLL + secs(6)
}

/// A fake foreground the test can move.
type Front = Box<dyn Fn() -> Option<u32> + Send + Sync>;

fn front(pid: u32) -> (Arc<AtomicU32>, Front) {
    let fg = Arc::new(AtomicU32::new(pid));
    let src = fg.clone();
    (fg, Box::new(move || Some(src.load(Ordering::SeqCst))))
}

fn is_profiled(b: &ReplayBuffer) -> bool {
    let a = b.active();
    a.fps == 30 && a.quality == Quality::High && a.profile.as_deref() == Some("dejavu-probe")
}

fn shell_pid() -> Option<u32> {
    native::process_rows()?
        .into_iter()
        .find(|(_, _, n)| n.eq_ignore_ascii_case("explorer"))
        .map(|(pid, _, _)| pid)
}

#[test]
fn dejavu_in_front_opens_no_process() {
    let d = dir("no-lookups");
    let own = std::process::id();
    let before = policy::image_path_lookups(own);
    let b = profiled_buffer(&d);
    b.set_foreground_source(Box::new(move || Some(own)));
    thread::sleep(POLICY_POLL + ms(500));
    // DejaVu itself is never a game: its process is never opened. (That no candidate
    // opens nothing at all is the unit test `no_candidate_opens_nothing`.)
    assert_eq!(policy::image_path_lookups(own), before);
    assert_eq!(b.game_pid(), 0);
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_profile_switch_restarts_with_profile_fps() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("switch");
    let Some(b) = running_profiled(&d) else {
        return;
    };
    assert_eq!(b.active().fps, 60, "the global setting first");
    let mark = log_text().len();
    let child = Child0::spawn();
    let (_fg, src) = front(child.pid());
    b.set_foreground_source(src);
    assert!(
        wait_until(switch_limit(), || is_profiled(&b)),
        "no switch: {:?}\n{}",
        b.active(),
        log_since(mark)
    );
    let text = log_since(mark);
    assert!(
        text.contains("profile: switching to dejavu-probe (30 fps, quality High)"),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.contains("buffering started")
            && l.contains(" 30 fps")
            && l.contains("profile dejavu-probe")),
        "{text}"
    );
    assert_eq!(started(&text), 1, "{text}");
    // Pinned on the poll after the profile is in force.
    assert!(
        wait_until(POLICY_POLL + secs(1), || b.game_pid() == child.pid()),
        "game_pid {} is not the profiled game {}",
        b.game_pid(),
        child.pid()
    );
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_switch_waits_for_save() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("switch-waits");
    let Some(b) = running_profiled(&d) else {
        return;
    };
    let mark = log_text().len();
    let held = b.hold_engine_op_for_test();
    let child = Child0::spawn();
    let (_fg, src) = front(child.pid());
    b.set_foreground_source(src);
    // Long past the dwell: the switch waits for the save.
    thread::sleep(PROFILE_DWELL + 3 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 0, "restarted under a save: {text}");
    assert!(!text.contains("profile: switching"), "{text}");
    assert_eq!(b.active().profile, None);
    drop(held);
    assert!(
        wait_until(switch_limit(), || is_profiled(&b)),
        "no switch after the save: {}",
        log_since(mark)
    );
    thread::sleep(2 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 1, "exactly one restart: {text}");
    assert_eq!(text.matches("profile: switching to").count(), 1, "{text}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_discord_profile_never_becomes_game_pid() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("discord-profile");
    let b = profiled_buffer(&d);
    b.set_discord_names_for_test(vec!["dejavu-probe".into()]);
    b.start();
    if !wait_until(secs(5), || b.running()) {
        println!("SKIP: the buffer did not start");
        b.shutdown();
        return;
    }
    let mark = log_text().len();
    let child = Child0::spawn();
    let lookups = policy::image_path_lookups(child.pid());
    let (_fg, src) = front(child.pid());
    b.set_foreground_source(src);
    // The game stays whatever real window had the focus when the buffer started (on a
    // desktop in use that is some app's pid, not 0: measured 12 s with the stand-in in
    // front, still that app). It must never be the stand-in.
    let until = Instant::now() + PROFILE_DWELL + 3 * POLICY_POLL;
    while Instant::now() < until {
        assert_ne!(
            b.game_pid(),
            child.pid(),
            "the Discord stand-in became the game"
        );
        thread::sleep(ms(100));
    }
    let text = log_since(mark);
    assert_eq!(started(&text), 0, "{text}");
    assert!(!text.contains("profile: switching"), "{text}");
    assert_eq!(b.active().profile, None);
    assert_eq!(
        policy::image_path_lookups(child.pid()),
        lookups,
        "an excluded app's process was opened"
    );
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_game_pid_is_sticky() {
    let d = dir("sticky");
    let b = profiled_buffer(&d);
    let game = Child0::spawn();
    let other = Child0::spawn();
    let (fg, src) = front(game.pid());
    b.set_foreground_source(src);
    assert!(
        wait_until(GAME_DWELL + 2 * POLICY_POLL + secs(1), || b.game_pid()
            == game.pid()),
        "game_pid {} is not the game {}",
        b.game_pid(),
        game.pid()
    );
    // Another app in front for less than the dwell, then the game again.
    assert!(GAME_DWELL > secs(4));
    fg.store(other.pid(), Ordering::SeqCst);
    let until = Instant::now() + secs(4);
    while Instant::now() < until {
        assert_eq!(b.game_pid(), game.pid(), "an alt-tab moved the game");
        thread::sleep(ms(100));
    }
    fg.store(game.pid(), Ordering::SeqCst);
    let until = Instant::now() + 2 * POLICY_POLL;
    while Instant::now() < until {
        assert_eq!(b.game_pid(), game.pid());
        thread::sleep(ms(100));
    }
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_alt_tab_does_not_restart() {
    if !desktop_ok() {
        return;
    }
    let Some(shell) = shell_pid() else {
        println!("SKIP: no explorer process to stand for the shell");
        return;
    };
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("alt-tab");
    let Some(b) = running_profiled(&d) else {
        return;
    };
    let child = Child0::spawn();
    let (fg, src) = front(child.pid());
    b.set_foreground_source(src);
    assert!(
        wait_until(switch_limit(), || is_profiled(&b)),
        "no switch: {}",
        log_text()
    );
    let mark = log_text().len();
    // DejaVu's own window and the shell take turns in front for 10 s.
    for i in 0..10 {
        let pid = if i % 2 == 0 {
            std::process::id()
        } else {
            shell
        };
        fg.store(pid, Ordering::SeqCst);
        thread::sleep(secs(1));
    }
    thread::sleep(POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 0, "an alt-tab restarted: {text}");
    assert!(!text.contains("profile:"), "{text}");
    assert!(is_profiled(&b), "{:?}", b.active());
    assert_eq!(b.game_pid(), child.pid());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_profile_exe_path_is_cached() {
    let d = dir("exe-cache");
    let b = profiled_buffer(&d);
    let child = Child0::spawn();
    let before = policy::image_path_lookups(child.pid());
    let (_fg, src) = front(child.pid());
    b.set_foreground_source(src);
    thread::sleep(10 * POLICY_POLL);
    assert_eq!(b.game_pid(), child.pid());
    assert_eq!(
        policy::image_path_lookups(child.pid()) - before,
        1,
        "the exe path was read more than once for one pid"
    );
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_back_to_global_when_game_exits() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("back-to-global");
    let Some(b) = running_profiled(&d) else {
        return;
    };
    let child = Child0::spawn();
    let (fg, src) = front(child.pid());
    b.set_foreground_source(src);
    assert!(
        wait_until(switch_limit(), || is_profiled(&b)),
        "no switch: {}",
        log_text()
    );
    // Past the least gap between two switches, less the dwell the next one needs.
    thread::sleep(MIN_SWITCH_GAP - PROFILE_DWELL);
    let mark = log_text().len();
    fg.store(std::process::id(), Ordering::SeqCst);
    drop(child);
    assert!(
        wait_until(switch_limit(), || {
            let a = b.active();
            a.profile.is_none() && a.fps == 60
        }),
        "still on the profile: {:?}\n{}",
        b.active(),
        log_since(mark)
    );
    let text = log_since(mark);
    assert!(text.contains("profile: back to global settings"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("buffering started") && l.contains("profile global")),
        "{text}"
    );
    assert_eq!(started(&text), 1, "{text}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

// ---- Automatic HDR switching ----

/// A display in HDR as the fake display source reports it.
const FAKE_HDR: AdvancedColor = AdvancedColor {
    hdr_on: true,
    sdr_white_nits: 240.0,
};

/// A buffer with a profile under the probe's game key that only sets HDR (`None`: no
/// profile at all), and `edit` applied to its config.
fn hdr_buffer(d: &Path, hdr: Option<HdrPref>, edit: impl FnOnce(&mut Config)) -> ReplayBuffer {
    buffer_with(d, |c| {
        if let Some(hdr) = hdr {
            c.game_profiles.insert(
                "dejavu-probe".into(),
                GameProfileCfg {
                    fps: None,
                    quality: None,
                    hdr,
                },
            );
        }
        edit(c);
    })
}

/// Starts `b`, or prints SKIP, shuts it down and returns false.
fn started_or_skip(b: &ReplayBuffer) -> bool {
    b.start();
    if wait_until(secs(5), || b.running()) {
        return true;
    }
    println!("SKIP: the buffer did not start");
    b.shutdown();
    false
}

fn ten_bit_or_skip() -> bool {
    if engine::av1_10bit_available() {
        return true;
    }
    println!("SKIP: no hardware AV1 10-bit encoder");
    false
}

fn is_hdr10(f: Option<CaptureFormat>) -> bool {
    matches!(f, Some(CaptureFormat::Hdr10 { .. }))
}

/// Clears every HDR test hook and the session's HDR verdict, now and on drop (tests
/// share one process under `cargo test`).
struct HdrHooks;

impl HdrHooks {
    fn reset() -> HdrHooks {
        engine::reset_hdr_gate();
        engine::force_hdr10_self_test_failure(false);
        engine::force_hdr10_write_failure(false);
        engine::force_hdr10_open_failure(false);
        HdrHooks
    }
}

impl Drop for HdrHooks {
    fn drop(&mut self) {
        engine::force_hdr10_self_test_failure(false);
        engine::force_hdr10_write_failure(false);
        engine::force_hdr10_open_failure(false);
        engine::reset_hdr_gate();
    }
}

/// A probe child, put in front of `b`.
fn child_in_front(b: &ReplayBuffer) -> (Child0, Arc<AtomicU32>) {
    let child = Child0::spawn();
    let (fg, src) = front(child.pid());
    b.set_foreground_source(src);
    (child, fg)
}

fn on_the_profile(b: &ReplayBuffer) -> bool {
    b.active().profile.as_deref() == Some("dejavu-probe")
}

#[test]
#[ignore = "desktop"]
fn audio_hdr_needs_display_and_profile_on() {
    if !desktop_ok() || !ten_bit_or_skip() {
        return;
    }
    let _hooks = HdrHooks::reset();
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let begin = log_text().len();

    // No profile, and a profile set to Off: the stage 1 path on an HDR display.
    for (case, pref) in [("none", None), ("off", Some(HdrPref::Off))] {
        let d = dir(&format!("hdr-needs-{case}"));
        let mark = log_text().len();
        let b = hdr_buffer(&d, pref, |_| {});
        b.set_display_source(Box::new(|_| FAKE_HDR));
        if !started_or_skip(&b) {
            return;
        }
        let (_child, _fg) = child_in_front(&b);
        thread::sleep(PROFILE_DWELL + 3 * POLICY_POLL + secs(6));
        let text = log_since(mark);
        assert_eq!(b.active().format, CaptureFormat::Sdr, "{case}: {text}");
        assert_eq!(b.engine_format(), Some(CaptureFormat::Sdr), "{case}");
        assert!(
            text.contains("hdr: display on, sdr white 240 nits"),
            "{case}: {text}"
        );
        assert!(
            text.contains("hdr: recording SDR (not set to On for this game)"),
            "{case}: {text}"
        );
        assert!(!text.contains("hdr: recording HDR"), "{case}: {text}");
        // The first start, and for a profile its own switch; HDR adds nothing.
        let want = if pref.is_some() { 2 } else { 1 };
        assert_eq!(started(&text), want, "{case}: {text}");
        b.shutdown();
        assert!(wait_until(secs(2), || engine::live_engines() == 0));
    }

    // A profile set to On: one restart, into HDR10.
    let d = dir("hdr-needs-on");
    let b = hdr_buffer(&d, Some(HdrPref::On), |_| {});
    b.set_display_source(Box::new(|_| FAKE_HDR));
    if !started_or_skip(&b) {
        return;
    }
    let mark = log_text().len();
    let (_child, _fg) = child_in_front(&b);
    assert!(
        wait_until(switch_limit(), || is_hdr10(Some(b.active().format))),
        "no HDR switch: {:?}\n{}",
        b.active(),
        log_since(mark)
    );
    thread::sleep(2 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 1, "{text}");
    assert!(on_the_profile(&b));
    assert!(is_hdr10(b.engine_format()), "{:?}", b.engine_format());
    assert!(text.contains("hdr: recording HDR"), "{text}");
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
    assert!(
        !log_since(begin).contains("HDR capture is not available yet"),
        "a stand-in is left"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_hdr_self_test_failure_starts_sdr() {
    if !desktop_ok() || !ten_bit_or_skip() {
        return;
    }
    let _hooks = HdrHooks::reset();
    engine::force_hdr10_self_test_failure(true);
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-self-test");
    let b = hdr_buffer(&d, Some(HdrPref::On), |_| {});
    b.set_display_source(Box::new(|_| FAKE_HDR));
    if !started_or_skip(&b) {
        return;
    }
    let mark = log_text().len();
    let (_child, _fg) = child_in_front(&b);
    assert!(
        wait_until(switch_limit(), || log_since(mark)
            .contains("profile: switching to dejavu-probe")),
        "no switch: {}",
        log_since(mark)
    );
    let asked = Instant::now();
    assert!(
        wait_until(RESTART_WORST_CASE, || on_the_profile(&b) && b.running()),
        "no start within one restart: {}",
        log_since(mark)
    );
    assert!(asked.elapsed() <= RESTART_WORST_CASE);
    assert_eq!(b.active().format, CaptureFormat::Sdr);
    assert_eq!(b.engine_format(), Some(CaptureFormat::Sdr));
    assert!(engine::hdr_rejected());
    let av1 = engine::av1_gate();
    assert!(av1.allows(true) && !av1.rejected(), "{av1:?}");
    assert_eq!(b.consecutive_failures(), 0);
    // The next want is SDR too: no second restart.
    thread::sleep(MIN_SWITCH_GAP + PROFILE_DWELL + POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 1, "{text}");
    assert!(
        text.contains("hdr: recording SDR (HDR encoder failed)"),
        "{text}"
    );
    assert!(
        !text.contains("buffering paused after repeated failures"),
        "{text}"
    );
    assert_eq!(b.consecutive_failures(), 0);
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// A small window that keeps repainting, to be a window target.
struct TargetWindow(isize, Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl TargetWindow {
    fn open() -> TargetWindow {
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowTextW, WS_EX_NOACTIVATE};
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("dejavu policy target"),
                WS_POPUP | WS_VISIBLE,
                80,
                80,
                320,
                180,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            tx.send(hwnd.0 as isize).unwrap();
            let mut i = 0u32;
            while !flag.load(Ordering::SeqCst) {
                i += 1;
                let text = windows::core::HSTRING::from(format!("frame {i}"));
                let _ = SetWindowTextW(hwnd, &text);
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                thread::sleep(ms(15));
            }
            let _ = DestroyWindow(hwnd);
        });
        let hwnd = rx.recv().unwrap();
        TargetWindow(hwnd, stop, Some(t))
    }
}

impl Drop for TargetWindow {
    fn drop(&mut self) {
        self.1.store(true, Ordering::SeqCst);
        if let Some(t) = self.2.take() {
            let _ = t.join();
        }
    }
}

#[test]
#[ignore = "desktop"]
fn audio_window_target_uses_its_monitor() {
    use std::sync::atomic::AtomicIsize;
    if !desktop_ok() || !ten_bit_or_skip() {
        return;
    }
    // The 320x180 target window: HDR10 there needs 10-bit AV1 at that size to read back.
    // HDR10 stays on the encoder MFT (NVENC is 8-bit only here), and NVIDIA's AV1 MFT
    // writes AV1 below 1920x1088 that Media Foundation cannot read (driver 621.47).
    if !hdr10_reads_back_at(320, 180) {
        println!("SKIP: 10-bit AV1 at 320x180 does not read back on this PC's encoder");
        return;
    }
    let _hooks = HdrHooks::reset();
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let window = TargetWindow::open();
    let d = dir("hdr-window");
    let b = hdr_buffer(&d, Some(HdrPref::On), |_| {});
    // Monitor A (111) is in HDR, monitor B (222) is not; 0 must never be asked about.
    let monitor = Arc::new(AtomicIsize::new(111));
    let m = monitor.clone();
    b.set_window_monitor_source(Box::new(move |_| m.load(Ordering::SeqCst)));
    let asked_zero = Arc::new(AtomicBool::new(false));
    let z = asked_zero.clone();
    b.set_display_source(Box::new(move |m| {
        if m == 0 {
            z.store(true, Ordering::SeqCst);
        }
        if m == 111 {
            FAKE_HDR
        } else {
            AdvancedColor::SDR
        }
    }));
    if !started_or_skip(&b) {
        return;
    }
    b.set_window_target(window.0);
    assert!(wait_until(secs(5), || b.running()));
    let (_child, _fg) = child_in_front(&b);
    assert!(
        wait_until(switch_limit(), || is_hdr10(Some(b.active().format))),
        "no HDR on monitor A: {:?}\n{}",
        b.active(),
        log_text()
    );
    assert!(is_hdr10(b.engine_format()), "{:?}", b.engine_format());
    let mark = log_text().len();
    monitor.store(222, Ordering::SeqCst);
    assert!(
        wait_until(MIN_SWITCH_GAP + switch_limit(), || b.active().format
            == CaptureFormat::Sdr),
        "the decision did not follow the window: {:?}\n{}",
        b.active(),
        log_since(mark)
    );
    thread::sleep(2 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(
        started(&text),
        1,
        "one restart through the debounce: {text}"
    );
    assert!(text.contains("hdr: display off"), "{text}");
    assert!(text.contains("target window"), "{text}");
    assert!(!asked_zero.load(Ordering::SeqCst), "monitor 0 was queried");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_display_off_means_stage1_path() {
    if !desktop_ok() {
        return;
    }
    let _hooks = HdrHooks::reset();
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-display-off");
    let mark = log_text().len();
    let b = hdr_buffer(&d, Some(HdrPref::On), |_| {});
    b.set_display_source(Box::new(|_| AdvancedColor::SDR));
    if !started_or_skip(&b) {
        return;
    }
    let (_child, _fg) = child_in_front(&b);
    assert!(
        wait_until(switch_limit(), || on_the_profile(&b)),
        "no profile switch: {}",
        log_since(mark)
    );
    thread::sleep(2 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(b.active().format, CaptureFormat::Sdr);
    assert_eq!(b.engine_format(), Some(CaptureFormat::Sdr));
    assert!(
        text.contains("hdr: display off, sdr white 80 nits"),
        "{text}"
    );
    assert!(
        text.contains("hdr: recording SDR (display not in HDR)"),
        "{text}"
    );
    assert_eq!(
        started(&text),
        2,
        "the start and the profile switch: {text}"
    );
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_record_hdr_off() {
    if !desktop_ok() {
        return;
    }
    let _hooks = HdrHooks::reset();
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-record-off");
    let mark = log_text().len();
    let b = hdr_buffer(&d, Some(HdrPref::On), |c| c.record_hdr = false);
    b.set_display_source(Box::new(|_| FAKE_HDR));
    if !started_or_skip(&b) {
        return;
    }
    let (_child, _fg) = child_in_front(&b);
    assert!(
        wait_until(switch_limit(), || on_the_profile(&b)),
        "no profile switch: {}",
        log_since(mark)
    );
    thread::sleep(2 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(b.active().format, CaptureFormat::Sdr);
    assert_eq!(b.engine_format(), Some(CaptureFormat::Sdr));
    assert!(text.contains("hdr: recording SDR (turned off)"), "{text}");
    assert!(!text.contains("hdr: recording HDR"), "{text}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

#[test]
#[ignore = "desktop"]
fn audio_hdr_poison_falls_back() {
    if !desktop_ok() || !ten_bit_or_skip() {
        return;
    }
    let _hooks = HdrHooks::reset();
    // Every 10-bit capture writer fails after three frames.
    engine::force_hdr10_write_failure(true);
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-poison");
    let b = hdr_buffer(&d, Some(HdrPref::On), |_| {});
    b.set_display_source(Box::new(|_| FAKE_HDR));
    if !started_or_skip(&b) {
        return;
    }
    let mark = log_text().len();
    let (_child, _fg) = child_in_front(&b);
    assert!(
        wait_until(
            switch_limit() + RESTART_WORST_CASE,
            || engine::hdr_rejected()
                && on_the_profile(&b)
                && b.active().format == CaptureFormat::Sdr
                && b.running()
        ),
        "no fall back to SDR: {:?}\n{}",
        b.active(),
        log_since(mark)
    );
    let poisoned = log_text().len();
    // Never back to HDR10 this session.
    let until = Instant::now() + MIN_SWITCH_GAP + PROFILE_DWELL + POLICY_POLL;
    while Instant::now() < until {
        assert!(!is_hdr10(Some(b.active().format)), "back to HDR10");
        thread::sleep(ms(200));
    }
    let text = log_since(mark);
    assert!(
        text.contains(dejavu_core::capture_math::HDR_POISON_TAG),
        "{text}"
    );
    // The profile switch into HDR10, then exactly one restart into SDR.
    assert_eq!(started(&text), 2, "{text}");
    assert_eq!(started(&log_since(poisoned)), 0, "{text}");
    assert!(
        !text.contains("buffering paused after repeated failures"),
        "{text}"
    );
    assert_eq!(b.consecutive_failures(), 0);
    assert!(b.running());
    let av1 = engine::av1_gate();
    assert!(av1.allows(true) && !av1.rejected(), "{av1:?}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// An HDR10 buffer on the probe's profile with a verified HDR segment, or `None`
/// (printed SKIP or failed).
fn verified_hdr10(d: &Path) -> Option<(ReplayBuffer, Child0, Arc<AtomicU32>)> {
    let b = hdr_buffer(d, Some(HdrPref::On), |_| {});
    b.set_display_source(Box::new(|_| FAKE_HDR));
    if !started_or_skip(&b) {
        return None;
    }
    let mark = log_text().len();
    let (child, fg) = child_in_front(&b);
    assert!(
        wait_until(switch_limit() + RESTART_WORST_CASE, || on_the_profile(&b)
            && is_hdr10(b.engine_format())),
        "no switch into HDR10: {:?}
{}",
        b.active(),
        log_since(mark)
    );
    // The first finalized HDR10 segment is read back at a rotation (2 s segments).
    assert!(
        wait_until(secs(10), || engine::hdr_gate().verified()),
        "no verified HDR10 segment: {}",
        log_since(mark)
    );
    Some((b, child, fg))
}

/// One refused 10-bit writer open at a restart, after a verified segment, keeps the
/// buffer recording (SDR for now), counts no failure, and HDR comes back.
#[test]
#[ignore = "desktop"]
fn audio_hdr_open_failure_at_restart_keeps_recording() {
    if !desktop_ok() || !ten_bit_or_skip() {
        return;
    }
    let _hooks = HdrHooks::reset();
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-open-restart");
    let Some((b, _child, _fg)) = verified_hdr10(&d) else {
        return;
    };
    let mark = log_text().len();
    engine::force_hdr10_open_failure(true);
    b.restart();
    engine::force_hdr10_open_failure(false);
    let text = log_since(mark);
    assert!(b.running(), "the buffer stopped: {text}");
    assert_eq!(b.consecutive_failures(), 0, "{text}");
    assert!(!engine::hdr_rejected(), "one refusal is no streak: {text}");
    assert!(
        text.contains("hdr: recording SDR for now (HDR start failed)"),
        "{text}"
    );
    assert!(!text.contains("capture could not start"), "{text}");
    assert!(!is_hdr10(b.engine_format()), "{text}");
    // The policy sees SDR against the HDR wish and switches back.
    assert!(
        wait_until(switch_limit() + RESTART_WORST_CASE, || is_hdr10(
            b.engine_format()
        ) && b.running()),
        "HDR10 never came back: {}",
        log_since(mark)
    );
    assert_eq!(b.consecutive_failures(), 0);
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// Several HDR-rejected reports for one engine restart it once.
#[test]
#[ignore = "desktop"]
fn audio_hdr_rejected_twice_restarts_once() {
    if !desktop_ok() || !ten_bit_or_skip() {
        return;
    }
    let _hooks = HdrHooks::reset();
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-rejected-twice");
    let Some((b, _child, _fg)) = verified_hdr10(&d) else {
        return;
    };
    let mark = log_text().len();
    // The header error poisons a verified HDR at once; then two more reports.
    engine::force_hdr10_write_failure(true);
    assert!(
        wait_until(secs(10), engine::hdr_rejected),
        "no poison: {}",
        log_since(mark)
    );
    assert!(
        wait_until(RESTART_WORST_CASE, || b.running()
            && b.engine_format().is_some()
            && !is_hdr10(b.engine_format())),
        "no SDR engine: {}",
        log_since(mark)
    );
    // Late reports for the HDR10 engine (a late self-test failure, a rotation's error)
    // find SDR running and restart nothing. Called while running: a report between a
    // restart's stop and start spawns nothing anyway.
    let late = log_text().len();
    b.debug_on_hdr_rejected();
    b.debug_on_hdr_rejected();
    // Let any queued restart run.
    thread::sleep(secs(4));
    let text = log_since(mark);
    let late_text = log_since(late);
    assert_eq!(started(&text), 1, "{text}");
    assert_eq!(started(&late_text), 0, "{late_text}");
    assert_eq!(
        late_text
            .matches("hdr: already off HDR10; no second restart")
            .count(),
        2,
        "{late_text}"
    );
    assert_eq!(b.consecutive_failures(), 0);
    assert!(b.running());
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// While paused, the policy keeps the wish current without a restart, so the resume
/// starts with it.
#[test]
#[ignore = "desktop"]
fn audio_paused_policy_refreshes_the_wish() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("paused-wish");
    let Some(b) = running_profiled(&d) else {
        return;
    };
    b.pause();
    assert!(!b.running());
    let mark = log_text().len();
    let (_child, _fg) = child_in_front(&b);
    thread::sleep(PROFILE_DWELL + 3 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 0, "a restart while paused: {text}");
    assert!(!b.running());
    b.start();
    assert!(wait_until(secs(5), || b.running()));
    assert!(
        is_profiled(&b),
        "the resume used a stale wish: {:?}",
        b.active()
    );
    thread::sleep(2 * POLICY_POLL);
    let text = log_since(mark);
    assert_eq!(started(&text), 1, "{text}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// D-A4: a profile's fps change mid-buffer saves as one variable-frame-rate clip.
#[test]
#[ignore = "desktop"]
fn audio_mixed_fps_save_is_one_clip() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("mixed-fps");
    let Some(b) = running_buffer(&d) else {
        return;
    };
    assert_eq!(b.active().fps, 60);
    thread::sleep(secs(3));
    b.set_wanted(Some(StartParams {
        fps: 30,
        profile: Some("dejavu-probe".into()),
        ..b.active()
    }));
    assert!(b.policy_restart("mixed fps (test)"));
    assert_eq!(b.active().fps, 30);
    // Every segment on disk now was recorded at 60 fps.
    let at_60: Vec<PathBuf> = std::fs::read_dir(d.join("buffer"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("seg_") && n.ends_with(".mp4"))
        })
        .collect();
    assert!(!at_60.is_empty());
    thread::sleep(secs(3));
    let saved = b.save("mixedfps").expect("a save");
    assert_eq!(saved.runs.len(), 1, "one clip: {saved:?}");
    let run = &saved.runs[0];
    assert!(run.error.is_none(), "{run:?}");
    let frames = |p: &Path| {
        dejavu_win::mf::probe_video(p, u32::MAX)
            .unwrap_or_else(|e| panic!("{p:?}: {e}"))
            .frames
    };
    let (mut first, mut second) = (0u32, 0u32);
    for s in &run.segments {
        if at_60.contains(s) {
            first += frames(s);
        } else {
            second += frames(s);
        }
    }
    assert!(
        first > 0 && second > 0,
        "{first} at 60 fps, {second} at 30 fps"
    );
    let total = frames(&run.path);
    assert!(
        total.abs_diff(first + second) <= 1,
        "the clip has {total} frames, its parts {first} + {second}"
    );
    // Each part keeps its frame interval. Frames arrive when the test's activity
    // repaints (about every 20.8 ms here: it sleeps on the 15.6 ms timer), and each cap
    // keeps what its interval allows: the 60 fps part runs faster than a 30 fps cap
    // ever could, the 30 fps part never faster than its cap. One clip re-timed to one
    // rate would break one of the two.
    let tracks = dejavu_core::mp4::read_tracks_path(&run.path).expect("clip tracks");
    let video = tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .expect("a video track");
    let median = |s: &[dejavu_core::mp4::SampleRef]| {
        let mut d: Vec<u32> = s.iter().map(|x| x.duration).collect();
        d.sort_unstable();
        f64::from(d[d.len() / 2]) / f64::from(video.timescale)
    };
    let split = (first as usize).min(video.samples.len());
    let (a, z) = (
        median(&video.samples[..split]),
        median(&video.samples[split..]),
    );
    println!("frame interval: {a} s at 60 fps, {z} s at 30 fps");
    let slack = 0.002;
    assert!(
        z >= 1.0 / 30.0 - slack && z < 0.1,
        "second part {z} s per frame"
    );
    assert!(
        a >= 1.0 / 60.0 - slack && a < 1.0 / 30.0 - slack,
        "first part {a} s per frame"
    );
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}

/// True when an HDR10 fixture at `w`x`h` (the recorder's HDR10 sink) decodes back.
fn hdr10_reads_back_at(w: u32, h: u32) -> bool {
    let path = std::env::temp_dir().join(format!(
        "dejavu-hdr10-readback-{}-{w}x{h}.mp4",
        std::process::id()
    ));
    let spec = dejavu_win::testutil::FixtureSpec {
        width: w,
        height: h,
        frames: 6,
        fps: 30,
        luma: 128,
        fragmented: true,
        audio: false,
    };
    let ok = {
        let _com = ComGuard::mta();
        dejavu_win::testutil_hdr::write_hdr_fixture(&path, &spec).is_ok()
            && dejavu_win::mf::probe_video(&path, 6).is_ok_and(|p| p.frames > 0)
    };
    let _ = std::fs::remove_file(&path);
    ok
}
