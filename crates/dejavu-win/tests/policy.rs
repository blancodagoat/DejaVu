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

use dejavu_core::config::Config;
use dejavu_core::log;
use dejavu_win::buffer::{RESTART_WORST_CASE, ReplayBuffer, SHUTDOWN_BUDGET, StartParams};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{self, CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::native;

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
        let p = std::env::temp_dir().join(format!("dejavu-policy-log-{}.txt", std::process::id()));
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

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-policy-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A buffer over `<dir>/buffer` saving into `<dir>/clips`, 2 s segments, pinned to the
/// first display, with every flag a test config needs off the live config.
fn buffer(d: &Path) -> ReplayBuffer {
    log_file();
    let mut config = Config::defaults(d.join("clips"));
    if let Some((_, device)) = native::list_displays().into_iter().next() {
        config.capture_target = device;
    }
    // No audio: the policy suite never opens a device.
    config.system_audio = false;
    config.microphone = false;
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
        .find("save: stopping the engine")
        .expect("the save logged its stop");
    assert!(policy_at < restarted_at, "{text}");
    assert!(
        restarted_at < stop_at,
        "the save stopped the engine inside the restart: {text}"
    );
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
    assert!(
        wait_until(secs(5), || b.game_pid() == child.pid()),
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

/// Until the HDR path lands, a wished HDR format records SDR (logged once) instead of
/// failing every start into the give-up cool-down.
#[test]
#[ignore = "desktop"]
fn audio_an_hdr_wish_records_sdr() {
    if !desktop_ok() {
        return;
    }
    let _com = ComGuard::mta();
    let _activity = Activity::start();
    let d = dir("hdr-wish");
    let b = buffer(&d);
    let mark = log_text().len();
    let c = Config::defaults(d.join("clips"));
    b.set_wanted(Some(StartParams {
        fps: c.fps,
        quality: c.quality,
        format: CaptureFormat::Hdr10 {
            sdr_white_nits: 80.0,
        },
        profile: Some("hdrgame".into()),
    }));
    b.start();
    assert!(wait_until(secs(5), || b.running()), "{}", log_since(mark));
    assert!(b.policy_restart("hdr wish (test)"));
    assert!(b.running());
    let active = b.active();
    assert_eq!(active.format, CaptureFormat::Sdr);
    assert_eq!(active.profile.as_deref(), Some("hdrgame"));
    let text = log_since(mark);
    assert_eq!(started(&text), 2, "{text}");
    assert_eq!(
        text.matches("HDR capture is not available yet; recording SDR")
            .count(),
        1,
        "{text}"
    );
    assert!(!text.contains("capture could not start"), "{text}");
    b.shutdown();
    assert!(wait_until(secs(2), || engine::live_engines() == 0));
}
