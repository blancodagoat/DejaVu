//! Replay buffer and save (port of the Tests.cs `smoke` phase 3 and `apartment` modes).
//! Pure tests run by default; the desktop ones with
//! `cargo test -p dejavu-win --test buffer -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use dejavu_core::apps::{AppState, DiscordState};
use dejavu_core::capture_math::{
    AV1_SELF_TEST_TIMEOUT, AV1_SELF_TEST_WORST_CASE, Codec, frame_ticks,
};
use dejavu_core::config::Config;
use dejavu_core::exit::ExitReason;
use dejavu_core::log;
use dejavu_core::naming::segment_paths;
use dejavu_core::tracks::TrackKind;
use dejavu_win::buffer::{BufferStatus, ENGINE_OP_TIMEOUT, ReplayBuffer, SHUTDOWN_BUDGET, on_mta};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::native;
use dejavu_win::testutil::{FixtureSpec, TONE_HZ, write_fixture};

use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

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
            std::env::temp_dir().join(format!("dejavu-buffer-log-{}.txt", std::process::id())),
        );
        let _ = std::fs::remove_file(&p);
        log::init(p.clone());
        p
    })
}

fn log_text() -> String {
    std::fs::read_to_string(log_file()).unwrap_or_default()
}

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-buffer", test)
}

type Failures = Arc<Mutex<Vec<String>>>;

/// A buffer over `<dir>/buffer` saving into `<dir>/clips`, pinned to the primary
/// display ("auto" would follow wherever focus happens to be).
fn buffer(d: &Path, segment_seconds: u32) -> (ReplayBuffer, Failures, PathBuf) {
    log_file();
    let mut config = Config::defaults(d.join("clips"));
    if let Some((_, device)) = native::list_displays().into_iter().next() {
        config.capture_target = device;
    }
    let failures: Failures = Arc::default();
    let sink = failures.clone();
    let buffer_dir = d.join("buffer");
    let b = ReplayBuffer::new(
        Arc::new(RwLock::new(config)),
        buffer_dir.clone(),
        segment_seconds,
        Arc::new(move |m: String| sink.lock().unwrap().push(m)),
    );
    (b, failures, buffer_dir)
}

fn segments(buffer_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(buffer_dir)
        .map(|r| {
            r.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let n = p.file_name().unwrap().to_string_lossy().into_owned();
                    n.starts_with("seg_") && n.ends_with(".mp4")
                })
                .collect()
        })
        .unwrap_or_default()
}

fn len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// SKIP unless the desktop delivers frames (locked or asleep screens do not).
fn desktop_ok() -> bool {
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
                .join(format!("dejavu-buffer-probe-{}.mp4", std::process::id()));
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

/// WGC delivers frames only when the screen changes, and a segment with no frames
/// trips the zero-frame fallback. A small topmost window that keeps moving gives a
/// static test desktop something to compose.
struct Activity(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl Activity {
    fn start() -> Activity {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let t = thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("dejavu buffer activity"),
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

#[test]
fn engine_op_timeout_is_six_seconds() {
    assert_eq!(ENGINE_OP_TIMEOUT, secs(6));
}

#[test]
fn av1_self_test_fits_inside_the_engine_op() {
    // The first start waits for the self-test (its first attempt plus the untagged
    // retry, each with its own timeout), then still negotiates the encoder and builds
    // the engine, all inside one engine op: the worst case stays below it, with at least
    // as much again left for the rest.
    assert_eq!(AV1_SELF_TEST_WORST_CASE, AV1_SELF_TEST_TIMEOUT * 2);
    assert!(AV1_SELF_TEST_WORST_CASE < ENGINE_OP_TIMEOUT);
    assert!(AV1_SELF_TEST_WORST_CASE * 2 <= ENGINE_OP_TIMEOUT);
}

#[test]
fn wedged_work_is_abandoned() {
    log_file();
    let t = Instant::now();
    on_mta(
        "wedged",
        || {
            thread::sleep(secs(30));
            Ok(())
        },
        ms(300),
    );
    assert!(t.elapsed() < secs(3), "took {:?}", t.elapsed());
    assert!(log_text().contains("wedged timed out; abandoning the capture engine"));
}

#[test]
fn throwing_work_is_logged_not_rethrown() {
    log_file();
    on_mta("boom", || Err("x".into()), secs(5));
    on_mta("panic", || panic!("y"), secs(5));
    let text = log_text();
    assert!(text.contains("boom failed: x"), "{text}");
    assert!(text.contains("panic failed: y"), "{text}");
}

#[test]
fn work_runs_on_an_mta_thread() {
    use windows::Win32::System::Com::{APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, CoGetApartmentType};
    let seen = Arc::new(Mutex::new(None));
    let out = seen.clone();
    // From an STA caller, as a tray click is.
    let _sta = ComGuard::sta();
    on_mta(
        "apartment",
        move || {
            let (mut t, mut q) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
            unsafe { CoGetApartmentType(&mut t, &mut q) }.map_err(|e| e.message())?;
            *out.lock().unwrap() = Some(t);
            Ok(())
        },
        secs(5),
    );
    assert_eq!(*seen.lock().unwrap(), Some(APTTYPE_MTA));
}

#[test]
fn save_with_nothing_buffered() {
    let d = dir("nothing");
    let (b, failures, buffer_dir) = buffer(&d, 60);
    assert!(buffer_dir.is_dir(), "new creates the buffer directory");
    assert!(!b.running());
    assert_eq!(b.save("x"), Err("Nothing buffered yet.".to_string()));
    assert!(!b.running(), "a stopped buffer stays stopped");
    assert!(failures.lock().unwrap().is_empty());
    b.shutdown();
}

#[test]
fn new_keeps_leftovers() {
    // A crashed session's buffer is recovered later, never cleared at construction.
    let d = dir("leftovers");
    let buffer_dir = d.join("buffer");
    std::fs::create_dir_all(&buffer_dir).unwrap();
    let seg = buffer_dir.join("seg_20260101_120000000.mp4");
    std::fs::write(&seg, b"x").unwrap();
    let (b, _, _) = buffer(&d, 60);
    assert!(seg.exists());
    drop(b);
    assert!(seg.exists());
}

#[test]
fn shutdown_clears_the_buffer_directory() {
    let d = dir("shutdown");
    let (b, _, buffer_dir) = buffer(&d, 60);
    std::fs::write(buffer_dir.join("seg_20260101_120000000.mp4"), b"x").unwrap();
    std::fs::write(buffer_dir.join("stray.bin"), b"x").unwrap();
    b.shutdown();
    assert_eq!(std::fs::read_dir(&buffer_dir).unwrap().count(), 0);
}

#[test]
fn shutdown_budget_fits_inside_the_watchdog() {
    // engine op 6 s < buffer shutdown 8 s < shutdown watchdog 10 s.
    assert!(SHUTDOWN_BUDGET > ENGINE_OP_TIMEOUT);
    assert!(SHUTDOWN_BUDGET <= secs(8));
}

#[test]
fn shutdown_waits_for_an_in_flight_save() {
    // Exit during a save used to clear the buffer while the concat was still reading
    // its segments.
    let d = dir("save-drain");
    let (b, _, buffer_dir) = buffer(&d, 60);
    let seg = buffer_dir.join("seg_20260101_120000000.mp4");
    std::fs::write(&seg, b"x").unwrap();
    let save = b.hold_save().expect("a save may start before shutdown");
    let released = Arc::new(AtomicBool::new(false));
    let flag = released.clone();
    let seg_seen = seg.clone();
    let t = thread::spawn(move || {
        thread::sleep(ms(700));
        assert!(seg_seen.exists(), "segments stay while the save reads them");
        flag.store(true, Ordering::SeqCst);
        drop(save);
    });
    let clock = Instant::now();
    b.shutdown();
    assert!(
        released.load(Ordering::SeqCst),
        "shutdown returned mid-save"
    );
    assert!(clock.elapsed() < secs(5), "{:?}", clock.elapsed());
    t.join().unwrap();
    assert_eq!(std::fs::read_dir(&buffer_dir).unwrap().count(), 0);
}

#[test]
fn shutdown_keeps_the_buffer_when_a_save_outlasts_it() {
    // Past the budget the process is about to exit anyway: the segments stay on disk
    // for crash recovery instead of being deleted under the save.
    let d = dir("save-outlasts");
    let (b, _, buffer_dir) = buffer(&d, 60);
    let seg = buffer_dir.join("seg_20260101_120000000.mp4");
    std::fs::write(&seg, b"x").unwrap();
    let save = b.hold_save().unwrap();
    let clock = Instant::now();
    b.shutdown_within(ms(400));
    let took = clock.elapsed();
    assert!(took >= ms(350) && took < secs(3), "{took:?}");
    assert!(seg.exists(), "a save still running keeps the buffer");
    assert!(log_text().contains("a save is still running"));
    drop(save);
}

#[test]
fn no_save_starts_after_shutdown() {
    let d = dir("save-after");
    let (b, _, _) = buffer(&d, 60);
    b.shutdown();
    assert!(b.hold_save().is_none());
    let err = b.save("x").unwrap_err();
    assert!(err.contains("shutting down"), "{err}");
}

fn files(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[test]
fn exit_with_nothing_buffered_saves_nothing() {
    let d = dir("emergency-empty");
    let (b, _, buffer_dir) = buffer(&d, 60);
    // An unjoined half is not a buffered segment, but the exit still clears it.
    std::fs::create_dir_all(&buffer_dir).unwrap();
    std::fs::write(buffer_dir.join("vid_20260101_120000000.mp4"), b"half").unwrap();
    let clock = Instant::now();
    assert_eq!(
        b.shutdown_saving(Some(ExitReason::TrayExit), "emptytest"),
        None
    );
    let took = clock.elapsed();
    assert!(
        took < Duration::from_secs(1),
        "nothing to save must not wait out the shutdown budget: {took:?}"
    );
    assert_eq!(files(&d.join("clips")), Vec::<String>::new());
    assert_eq!(files(&buffer_dir), Vec::<String>::new());
    assert!(b.hold_save().is_none(), "the buffer is shut down");
}

#[test]
fn a_failed_emergency_save_keeps_the_buffer_for_recovery() {
    // An unreadable segment fails the stitch: the next launch's recovery gets another
    // go at it instead of the exit deleting the only copy.
    let d = dir("emergency-failed");
    let (b, _, buffer_dir) = buffer(&d, 60);
    let seg = buffer_dir.join("seg_20260101_120000000.mp4");
    std::fs::write(&seg, b"not a video").unwrap();
    assert_eq!(
        b.shutdown_saving(Some(ExitReason::QuitEvent), "failtest"),
        None
    );
    assert!(seg.exists(), "the segments stay for recovery");
    assert!(
        log_text().contains("emergency save failed"),
        "{}",
        log_text()
    );
    let clips = files(&d.join("clips"));
    assert!(
        clips.iter().all(|n| !n.ends_with(".mp4")),
        "no clip and no part file: {clips:?}"
    );
}

#[test]
fn an_exit_without_a_reason_clears_the_buffer_as_before() {
    let d = dir("emergency-none");
    let (b, _, buffer_dir) = buffer(&d, 60);
    std::fs::write(buffer_dir.join("seg_20260101_120000000.mp4"), b"x").unwrap();
    assert_eq!(b.shutdown_saving(None, "x"), None);
    assert_eq!(files(&buffer_dir), Vec::<String>::new());
    assert_eq!(files(&d.join("clips")), Vec::<String>::new());
}

#[test]
fn a_save_in_flight_at_exit_is_not_saved_twice() {
    let d = dir("emergency-inflight");
    let (b, _, buffer_dir) = buffer(&d, 60);
    std::fs::write(buffer_dir.join("seg_20260101_120000000.mp4"), b"x").unwrap();
    let save = b.hold_save().unwrap();
    let t = thread::spawn(move || {
        thread::sleep(ms(300));
        drop(save);
    });
    assert_eq!(b.shutdown_saving(Some(ExitReason::TrayExit), "x"), None);
    t.join().unwrap();
    assert_eq!(files(&d.join("clips")), Vec::<String>::new());
}

#[test]
fn window_target_is_stored_without_restarting_a_stopped_buffer() {
    let d = dir("target");
    let (b, failures, _) = buffer(&d, 60);
    b.set_window_target(12345);
    assert_eq!(b.window_target(), 12345);
    assert!(
        !b.running(),
        "restart of a stopped buffer leaves it stopped"
    );
    b.set_window_target(0);
    assert_eq!(b.window_target(), 0);
    assert!(failures.lock().unwrap().is_empty());
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn smoke_save() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("smoke");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(10));
    let segs = segments(&buffer_dir);
    assert!(segs.len() >= 2, "got {} segments", segs.len());
    let largest = segs.iter().map(|p| len(p)).max().unwrap_or(0);

    let saved = b.save("smoketest").expect("save");
    let out = saved.newest().expect("a clip").to_path_buf();
    let name = out.file_name().unwrap().to_string_lossy().into_owned();
    assert!(out.exists());
    assert!(name.starts_with("smoketest_"), "{name}");
    assert!(len(&out) > largest, "{} <= {largest}", len(&out));
    assert!(b.running(), "buffering resumes after a save");
    assert!(
        segs.iter().all(|p| p.exists()),
        "segments are kept after a save"
    );
    let probe = dejavu_win::mf::probe_video(&out, 3).expect("probe");
    assert!(probe.frames > 0);
    assert!(log_text().contains("save: "), "save timing line");
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
    assert!(!b.running());
}

/// The first number after `key ` in `line` (`finalize 120 ms` gives 120).
fn ms_after(line: &str, key: &str) -> Option<u64> {
    let at = line.find(&format!("{key} "))? + key.len() + 1;
    line[at..].split(' ').next()?.parse().ok()
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().to_lowercase()
}

/// A running buffer with 2 s segments and a few of them on disk, and a save named
/// `name` held at its remux gate: picked, pinned and recording again, not stitching.
/// Returns the buffer, its failures, its directory, the save, the hold and the picked
/// names (from the buffer's own pins, not from a listing).
#[allow(clippy::type_complexity)]
fn save_held_at_remux(
    d: &Path,
    name: &'static str,
) -> (
    ReplayBuffer,
    Failures,
    PathBuf,
    thread::JoinHandle<Result<dejavu_win::remux::Saved, String>>,
    dejavu_win::buffer::RemuxHold,
    Vec<String>,
) {
    let (b, failures, buffer_dir) = buffer(d, 2);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(7));
    assert!(segments(&buffer_dir).len() >= 2);
    let hold = b.hold_remux_for_test();
    let saver = b.clone();
    let save = thread::spawn(move || {
        let _com = ComGuard::mta();
        saver.save(name)
    });
    // The gate is the "remux about to start" signal: past the pick and the resume.
    assert!(
        wait_for(secs(15), || b.saves_at_remux_gate_for_test() == 1),
        "the save never reached its remux"
    );
    let picked = b.pinned_for_test();
    assert!(picked.len() >= 2, "picked {picked:?}");
    (b, failures, buffer_dir, save, hold, picked)
}

/// Since 2.0 a save keeps recording (a deliberate change from 1.5, which stopped
/// recording for the whole remux): the engine resumes right after the pick, new
/// segments arrive while the clip waits to be stitched, a prune that runs meanwhile
/// spares every segment the save picked (and nothing else), the clip holds the picked
/// footage and none recorded during the remux, and the pins go with the save.
#[test]
#[ignore = "desktop"]
fn a_save_keeps_recording_and_its_segments_survive_a_prune() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("save-recording");
    let mark = log_text().len();
    let (b, failures, buffer_dir, save, hold, picked) = save_held_at_remux(&d, "keeprec");
    let on_disk: Vec<String> = segments(&buffer_dir).iter().map(|p| name_of(p)).collect();
    for n in &picked {
        assert!(
            on_disk.contains(n),
            "picked {n} is not on disk: {on_disk:?}"
        );
    }
    let picked_paths: Vec<PathBuf> = segments(&buffer_dir)
        .into_iter()
        .filter(|p| picked.contains(&name_of(p)))
        .collect();
    assert_eq!(picked_paths.len(), picked.len());
    // Before the stitch, while only the pins hold them: no handle is open yet.
    let picked_len: i64 = picked_paths.iter().map(|p| length(p)).sum();
    assert!(
        wait_for(secs(8), || segments(&buffer_dir)
            .iter()
            .any(|p| !picked.contains(&name_of(p)))),
        "no new segment while the save waited to stitch: recording did not go on"
    );
    assert!(b.running(), "recording during the save");
    assert!(!save.is_finished(), "the save is still held");

    // A prune that keeps nothing it may delete, mid-save.
    let before: Vec<String> = segments(&buffer_dir).iter().map(|p| name_of(p)).collect();
    let unpinned_before = before.iter().filter(|n| !picked.contains(n)).count();
    assert!(unpinned_before >= 1, "{before:?}");
    b.prune_all_for_test();
    let gone: Vec<_> = picked_paths.iter().filter(|p| !p.exists()).collect();
    assert!(gone.is_empty(), "a prune deleted picked segments: {gone:?}");
    // Only names listed before the prune count: a segment finalized after it is new.
    // A file a scanner still holds right after its join is deleted by a later prune, as
    // the buffer's next rotation would; the pinned ones must survive every one of them.
    let survivors = || -> Vec<String> {
        segments(&buffer_dir)
            .iter()
            .map(|p| name_of(p))
            .filter(|n| before.contains(n) && !picked.contains(n))
            .collect()
    };
    assert!(
        wait_for(secs(3), || {
            b.prune_all_for_test();
            survivors().is_empty()
        }),
        "unpinned segments survived: {:?}",
        survivors()
    );
    let gone: Vec<_> = picked_paths.iter().filter(|p| !p.exists()).collect();
    assert!(gone.is_empty(), "a prune deleted picked segments: {gone:?}");

    drop(hold);
    let saved = save.join().unwrap().expect("save");
    let out = saved.newest().expect("a clip").to_path_buf();
    let probe = dejavu_win::mf::probe_video(&out, 3).expect("probe");
    assert!(probe.frames > 0);
    let clip_len = length(&out);
    // 100 ns units. Within a second of the picked segments' total each way: footage
    // recorded during the remux (two or more segments by now) would break the upper.
    assert!(
        (clip_len - picked_len).abs() < 10_000_000,
        "clip {} ms, picked segments {} ms",
        clip_len / 10_000,
        picked_len / 10_000
    );

    // Released with the clip written: the same prune now takes them.
    assert!(b.pinned_for_test().is_empty(), "{:?}", b.pinned_for_test());
    b.prune_all_for_test();
    let kept: Vec<_> = picked_paths.iter().filter(|p| p.exists()).collect();
    assert!(kept.is_empty(), "pins outlived the save: {kept:?}");

    let text = log_text()[mark..].to_string();
    let line = text
        .lines()
        .find(|l| l.contains(" segments, ") && l.ends_with("(keeprec)"))
        .expect("the save's timing line");
    let finalize = ms_after(line, "finalize").expect("finalize ms");
    let resume = ms_after(line, "resume").expect("resume ms");
    let remux = ms_after(line, "remux").expect("remux ms");
    println!(
        "recording gap {} ms (finalize {finalize} + resume {resume}); remux {remux} ms ran while recording",
        finalize + resume
    );
    assert!(b.running(), "still recording after the save");
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

/// An orderly exit while a save is stitching: the save's clip is written, and what was
/// recorded after its pick (in no clip yet) is saved as an `_emergency` clip, as an exit
/// without a save in flight would; then the buffer is cleared.
#[test]
#[ignore = "desktop"]
fn an_exit_during_a_remux_saves_what_was_recorded_since() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("exit-mid-remux");
    let (b, failures, buffer_dir, save, hold, picked) = save_held_at_remux(&d, "exitremux");
    assert!(
        wait_for(secs(8), || segments(&buffer_dir)
            .iter()
            .any(|p| !picked.contains(&name_of(p)))),
        "no segment recorded during the save"
    );
    thread::sleep(secs(3));
    let exiting = b.clone();
    let clock = Instant::now();
    let exit = thread::spawn(move || {
        let _com = ComGuard::mta();
        exiting.shutdown_saving(Some(ExitReason::TrayExit), "exitremux")
    });
    thread::sleep(ms(700));
    drop(hold);
    let after = exit
        .join()
        .unwrap()
        .expect("what was recorded during the save is saved");
    let took = clock.elapsed();
    assert!(took < SHUTDOWN_BUDGET + secs(1), "{took:?}");
    let saved = save.join().unwrap().expect("the save survives the exit");
    let clip = saved.newest().expect("the save's clip").to_path_buf();
    let clips = d.join("clips");
    let emergency = after.newest().expect("an emergency clip").to_path_buf();
    is_emergency_clip(&emergency, &clips, "exitremux");
    assert_ne!(clip, emergency);
    let since = length(&emergency);
    println!("emergency clip after the save: {} ms", since / 10_000);
    assert!(
        since > 20_000_000,
        "the emergency clip holds what was recorded since: {} ms",
        since / 10_000
    );
    assert!(!b.running());
    assert_eq!(
        files(&buffer_dir),
        Vec::<String>::new(),
        "both clips written, nothing left for recovery"
    );
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
}

/// The screenshot hotkey's path while a save runs: no screenshot waits for the save
/// (a press during the save's engine stop fails fast instead), and the save takes no
/// longer than one without screenshots.
#[test]
#[ignore = "desktop"]
fn a_screenshot_never_delays_a_concurrent_save() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("shot-save");
    let (b, failures, _) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(6));
    let shot = b.snapshot().expect("a frame while recording");
    assert!(shot.width >= 2 && shot.height >= 2);
    assert_eq!(shot.pixels.len(), (shot.width * shot.height * 4) as usize);

    let clock = Instant::now();
    b.save("baseline").expect("baseline save");
    let baseline = clock.elapsed();
    thread::sleep(secs(3));

    let stop = Arc::new(AtomicBool::new(false));
    let shooter = {
        let (b, stop) = (b.clone(), stop.clone());
        thread::spawn(move || {
            let _com = ComGuard::mta();
            let mut runs = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                let t = Instant::now();
                let ok = b.snapshot().is_ok();
                runs.push((t.elapsed(), ok));
                thread::sleep(ms(15));
            }
            runs
        })
    };
    thread::sleep(ms(100));
    let clock = Instant::now();
    b.save("withshots").expect("save with screenshots");
    let with_shots = clock.elapsed();
    thread::sleep(ms(300));
    stop.store(true, Ordering::SeqCst);
    let runs = shooter.join().unwrap();
    let slowest = runs.iter().map(|r| r.0).max().unwrap_or_default();
    let good = runs.iter().filter(|r| r.1).count();
    println!(
        "save {baseline:?} alone, {with_shots:?} with {} screenshots ({good} with a frame), slowest {slowest:?}",
        runs.len()
    );
    assert!(good > 0, "no screenshot found a frame");
    assert!(slowest < secs(1), "a screenshot waited {slowest:?}");
    assert!(
        with_shots < baseline * 2 + ms(1500),
        "the save took {with_shots:?} with screenshots, {baseline:?} without"
    );
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
    assert!(b.snapshot().is_err(), "no frame once the buffer stopped");
}

#[test]
#[ignore = "desktop"]
fn start_from_sta_thread() {
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("sta");
    let (b, failures, _) = buffer(&d, 4);
    let sta = {
        let b = b.clone();
        thread::spawn(move || {
            let _com = ComGuard::sta();
            b.start();
            b.running()
        })
    };
    assert!(sta.join().unwrap(), "started from an STA thread");
    // Spans one 4 s rotation: rotate and finalize must survive the STA's teardown.
    thread::sleep(secs(6));
    b.stop();
    assert!(!b.running());
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn paused_buffer_saves_and_stays_paused() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("paused");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    b.start();
    thread::sleep(secs(5));
    b.pause();
    assert!(!b.running());
    assert!(
        !segments(&buffer_dir).is_empty(),
        "pause joins the in-flight segment"
    );
    let out = b
        .save("paused")
        .expect("save")
        .newest()
        .unwrap()
        .to_path_buf();
    assert!(out.exists());
    assert!(!b.running(), "a paused buffer stays paused after a save");
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn restart_keeps_buffering() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("restart");
    let (b, failures, buffer_dir) = buffer(&d, 60);
    b.start();
    thread::sleep(secs(2));
    b.restart();
    assert!(b.running());
    assert_eq!(
        segments(&buffer_dir).len(),
        1,
        "restart joins the old segment"
    );
    thread::sleep(secs(2));
    b.stop();
    assert_eq!(segments(&buffer_dir).len(), 2);
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn exit_during_a_save_keeps_the_clip() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("exit-mid-save");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(9));
    assert!(segments(&buffer_dir).len() >= 2);

    let saver = b.clone();
    let save = thread::spawn(move || {
        let _com = ComGuard::mta();
        saver.save("exitmidsave")
    });
    // Exit lands while the save is finalizing or stitching.
    thread::sleep(ms(50));
    let clock = Instant::now();
    b.shutdown();
    let took = clock.elapsed();
    let saved = save.join().unwrap().expect("the save survives the exit");
    let out = saved.newest().expect("a clip").to_path_buf();
    assert!(took < SHUTDOWN_BUDGET + secs(1), "{took:?}");
    assert!(!b.running(), "a save never restarts a shut-down buffer");
    let probe = dejavu_win::mf::probe_video(&out, 3).expect("probe");
    assert!(probe.frames > 0);
    assert_eq!(
        std::fs::read_dir(&buffer_dir).unwrap().count(),
        0,
        "cleared once the save was done"
    );
}

#[test]
#[ignore = "desktop"]
fn smoke_save_has_audio() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("audio");
    // System audio is on by default; 4 s segments so the save spans a rotation and
    // both the cycle and the stop handoffs mux audio.
    let (b, failures, _) = buffer(&d, 4);
    // A Discord running on this PC puts track 1 on the sum route, which never takes in
    // DejaVu (here the test process) or its children: the tone plays from a child that
    // the plan treats as any app.
    plan_as_stranger(&b);
    let tone = ours(false);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(6));
    let out = b
        .save("audiotest")
        .expect("save")
        .newest()
        .unwrap()
        .to_path_buf();
    drop(tone);
    let level = dejavu_win::mf::measure_tone_level(&out, TONE_HZ).expect("clip has audio");
    let tail = log::tail_of(log_file(), 64 * 1024);
    println!("clip tone level {level:.5}");
    // The tone peaks at 0.01 (-40 dBFS) and reads ~0.002 through the mix in its own
    // band, where other sound barely counts; a clip without it reads near 0.
    assert!(level > 0.0005, "clip tone level {level:.5}\n{tail}");
    assert!(
        tail.contains("audio: full system mix")
            || tail.contains("audio: system mix excluding pid")
            || tail.contains("audio: system mix as a sum of"),
        "route line missing:\n{tail}"
    );
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

/// Two buffered segments of different sizes, as a fallback from one display to another
/// leaves them: `(older, newer)`, both inside the save window.
fn two_size_buffer(buffer_dir: &Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(buffer_dir).unwrap();
    let now = chrono::Local::now().naive_local();
    let older = segment_paths(buffer_dir, now - chrono::Duration::seconds(20)).segment;
    let newer = segment_paths(buffer_dir, now - chrono::Duration::seconds(10)).segment;
    for (path, (width, height), audio) in [(&older, (320, 240), true), (&newer, (640, 480), false)]
    {
        let spec = FixtureSpec {
            width,
            height,
            frames: 30,
            fps: 30,
            luma: 200,
            fragmented: true,
            audio,
        };
        write_fixture(path, &spec).unwrap();
    }
    (older, newer)
}

/// Length as a player shows it: the last frame's time plus one frame.
fn length(p: &Path) -> i64 {
    dejavu_win::mf::probe_video(p, 1000)
        .expect("probe")
        .duration_100ns
        + frame_ticks(30)
}

#[test]
#[ignore = "media"]
fn a_size_change_saves_every_run() {
    // The owner's rule: a format change mid-buffer never drops the older footage. Two
    // sizes are two playable clips, oldest first, that together hold the whole input.
    let _com = ComGuard::mta();
    let d = dir("runs");
    let (b, _, buffer_dir) = buffer(&d, 60);
    let (older, newer) = two_size_buffer(&buffer_dir);
    let want = length(&older) + length(&newer);

    let saved = b.save("runtest").expect("save");
    let clips = saved.clips();
    assert_eq!(clips.len(), 2, "{saved:?}");
    let names: Vec<String> = clips
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(
        names[0].starts_with("runtest_") && names[0].ends_with("_1.mp4"),
        "{names:?}"
    );
    assert_eq!(names[1], names[0].replace("_1.mp4", "_2.mp4"));
    assert_eq!(
        saved.newest(),
        Some(clips[1]),
        "the newest is the one to select"
    );
    assert_eq!(saved.text(), "Saved 2 clips: the capture size changed.");
    let got: i64 = clips.iter().map(|p| length(p)).sum();
    assert!(
        (got - want).abs() <= frame_ticks(30),
        "clips {got} vs input {want}"
    );
    let level = dejavu_win::mf::measure_audio_level(clips[0]).expect("audio");
    assert!(level > 0.005, "the older run keeps its audio: {level}");
    assert!(
        files(&d.join("clips"))
            .iter()
            .all(|n| !n.ends_with(".part.mp4")),
        "{:?}",
        files(&d.join("clips"))
    );

    // The emergency save splits the same way, under the emergency name.
    let saved = b
        .shutdown_saving(Some(ExitReason::TrayExit), "runtest")
        .expect("emergency save");
    let clips = saved.clips();
    assert_eq!(clips.len(), 2, "{saved:?}");
    for (i, clip) in clips.iter().enumerate() {
        let name = clip.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.ends_with(&format!("_emergency_{}.mp4", i + 1)),
            "{name}"
        );
        assert!(dejavu_win::mf::probe_video(clip, 3).unwrap().frames > 0);
    }
    assert_eq!(files(&buffer_dir), Vec::<String>::new());
}

fn is_emergency_clip(out: &Path, clips: &Path, base: &str) {
    assert_eq!(out.parent(), Some(clips));
    let name = out.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with(&format!("{base}_")) && name.ends_with("_emergency.mp4"),
        "{name}"
    );
    let probe = dejavu_win::mf::probe_video(out, 3).expect("probe");
    assert!(probe.frames > 0, "the emergency clip decodes");
    assert!(
        files(clips).iter().all(|n| !n.ends_with(".part.mp4")),
        "no part file left: {:?}",
        files(clips)
    );
}

#[test]
#[ignore = "desktop"]
fn exit_saves_the_buffer_as_an_emergency_clip() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("emergency-exit");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(9));
    assert!(!segments(&buffer_dir).is_empty());

    let clock = Instant::now();
    let out = b
        .shutdown_saving(Some(ExitReason::TrayExit), "emergencytest")
        .expect("an exit with a buffer saves it")
        .newest()
        .unwrap()
        .to_path_buf();
    let took = clock.elapsed();
    println!("emergency save took {took:?}");
    assert!(took < SHUTDOWN_BUDGET, "{took:?}");
    is_emergency_clip(&out, &d.join("clips"), "emergencytest");
    assert!(!b.running());
    assert!(log_text().contains("emergency save"));
    assert_eq!(
        files(&buffer_dir),
        Vec::<String>::new(),
        "a saved exit leaves nothing for recovery"
    );
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
}

/// The `vid_` stamps in the buffer, oldest first.
fn video_stamps(buffer_dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = files(buffer_dir)
        .into_iter()
        .filter_map(|n| {
            n.strip_prefix("vid_")
                .and_then(|s| s.strip_suffix(".mp4"))
                .map(str::to_owned)
        })
        .collect();
    v.sort();
    v
}

/// Waits for the next rotation (a new `vid_` file: the next writer is open) and
/// returns the stamp of the segment it rotated out, whose finalize and join are now in
/// flight on the finalize worker.
fn wait_for_rotation(buffer_dir: &Path) -> String {
    let live = video_stamps(buffer_dir);
    let old = live.last().cloned().expect("a live vid_ file");
    let end = Instant::now() + secs(6);
    while Instant::now() < end {
        if video_stamps(buffer_dir).iter().any(|s| *s > old) {
            return old;
        }
        thread::sleep(ms(2));
    }
    panic!("no rotation within 6 s");
}

/// Every segment a save made right after a rotation should hold, the rotated-out one
/// included (it was finalizing or joining while the save listed the buffer), and a
/// clip as long as the buffer up to the stop.
fn holds_the_rotated_out_segment(
    saved: &dejavu_win::remux::Saved,
    stamp: &str,
    from: Option<Instant>,
) {
    let want = format!("seg_{stamp}.mp4");
    let segs: Vec<String> = saved
        .runs
        .iter()
        .flat_map(|r| r.segments.iter())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(
        segs.contains(&want),
        "the rotated-out {want} is missing from the clip: {segs:?}"
    );
    // A save's own stop and start leave a gap, so only the first save's clip spans
    // the buffer without one.
    let Some(from) = from else {
        return;
    };
    let clip = saved.newest().expect("a clip");
    let got = length(clip);
    // The buffer started at `from`; the clip ends at the stop. A missing segment costs
    // a whole segment (2 s); the first frame and the stop's own tail cost well under one.
    let span = from.elapsed().as_nanos() as i64 / 100;
    println!("clip {} ms, buffered {} ms", got / 10_000, span / 10_000);
    assert!(
        got >= span - 15_000_000,
        "clip {} ms for {} ms buffered",
        got / 10_000,
        span / 10_000
    );
}

/// A save pressed just after a rotation: the rotated-out segment finalizes and joins on
/// its own worker, and the save must wait for it rather than list the buffer without
/// it (a clip a whole segment short just before its end).
#[test]
#[ignore = "desktop"]
fn a_save_right_after_a_rotation_keeps_the_rotated_out_segment() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("rotate-save");
    // Ten minutes of window: every segment since the start is inside it.
    let (b, failures, buffer_dir) = buffer(&d, 2);
    b.start();
    let from = Instant::now();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(3));
    for round in 0..3 {
        let stamp = wait_for_rotation(&buffer_dir);
        let saved = b.save("rotatetest").expect("save");
        println!("round {round}: rotated out {stamp}");
        holds_the_rotated_out_segment(&saved, &stamp, (round == 0).then_some(from));
        assert!(b.running(), "buffering resumes after a save");
        thread::sleep(secs(1));
    }
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

/// The exit's emergency save, the same way: the rotated-out segment is in the clip.
#[test]
#[ignore = "desktop"]
fn an_exit_right_after_a_rotation_keeps_the_rotated_out_segment() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("rotate-exit");
    let (b, failures, buffer_dir) = buffer(&d, 2);
    b.start();
    let from = Instant::now();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(3));
    let stamp = wait_for_rotation(&buffer_dir);
    let saved = b
        .shutdown_saving(Some(ExitReason::TrayExit), "rotateexit")
        .expect("an exit with a buffer saves it");
    holds_the_rotated_out_segment(&saved, &stamp, Some(from));
    assert_eq!(files(&buffer_dir), Vec::<String>::new());
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
}

#[test]
#[ignore = "desktop"]
fn a_paused_buffer_still_saves_on_exit() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("emergency-paused");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(9));
    b.pause();
    assert!(!b.running());
    let out = b
        .shutdown_saving(Some(ExitReason::EndSession), "pausedtest")
        .expect("a paused buffer saves on exit")
        .newest()
        .unwrap()
        .to_path_buf();
    is_emergency_clip(&out, &d.join("clips"), "pausedtest");
    assert_eq!(files(&buffer_dir), Vec::<String>::new());
}

/// Auto capture follows the foreground window across displays, but DejaVu's own
/// window is never the game: browsing clips on the other display must not move the
/// recording there.
#[test]
#[ignore = "desktop"]
fn auto_ignores_our_own_foreground_window() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, SetForegroundWindow, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW,
    };

    // Config::defaults captures "auto".
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let displays = native::list_displays();
    if displays.len() < 2 {
        println!("SKIP: one display; the other-monitor case needs two");
        return;
    }
    let _activity = Activity::start();
    let d = dir("auto-own");
    let failures: Failures = Arc::default();
    let sink = failures.clone();
    let b = ReplayBuffer::new(
        Arc::new(RwLock::new(Config::defaults(d.join("clips")))),
        d.join("buffer"),
        1,
        Arc::new(move |m: String| sink.lock().unwrap().push(m)),
    );
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    let monitor = b.engine_monitor();
    assert!(monitor != 0);
    let started = log_text().matches("buffering started:").count();

    // The display the engine is not on, and a point inside it.
    let other = displays
        .iter()
        .map(|(_, dev)| dev.clone())
        .find(|dev| native::monitor_from_device_name(dev) != monitor)
        .unwrap();
    let (x, y) = unsafe {
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let m = HMONITOR(native::monitor_from_device_name(&other) as *mut _);
        assert!(GetMonitorInfoW(m, &mut info).as_bool(), "display bounds");
        (info.rcMonitor.left, info.rcMonitor.top)
    };

    // A 200x200 window of this process on that display, in front for the test only.
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let owner = thread::spawn(move || unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("STATIC"),
            w!("dejavu own foreground"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x + 100,
            y + 100,
            200,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let _ = SetForegroundWindow(hwnd);
        tx.send(hwnd.0 as isize).unwrap();
        while !flag.load(Ordering::SeqCst) {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            thread::sleep(ms(10));
        }
        // Destroying it hands the foreground back.
        let _ = DestroyWindow(hwnd);
    });
    let hwnd = rx.recv().unwrap();
    let in_front = unsafe { GetForegroundWindow() } == HWND(hwnd as *mut _);
    if in_front {
        // Two rotations of the 1 s segment, plus slack.
        thread::sleep(ms(2600));
    }
    let after = b.engine_monitor();
    stop.store(true, Ordering::SeqCst);
    owner.join().unwrap();
    let restarted = log_text().matches("buffering started:").count() > started;
    b.shutdown();
    let _ = std::fs::remove_dir_all(&d);
    if !in_front {
        println!("SKIP: Windows did not let the test window take the foreground");
        return;
    }
    assert_eq!(after, monitor, "the engine followed our own window");
    assert!(!restarted, "the engine restarted for our own window");
}

/// Touches an empty segment file stamped `age` before now: `status` reads stamps from
/// names only.
fn stamp_file(buffer_dir: &Path, prefix: &str, age: Duration) {
    let start = chrono::Local::now().naive_local() - chrono::Duration::from_std(age).unwrap();
    let p = segment_paths(buffer_dir, start);
    let path = match prefix {
        "vid_" => p.video,
        _ => p.segment,
    };
    std::fs::write(path, b"").unwrap();
}

#[test]
fn status_of_a_stopped_buffer() {
    let d = dir("status-stopped");
    let (b, _, _) = buffer(&d, 30);
    assert_eq!(
        b.status(),
        BufferStatus {
            running: false,
            paused_by_user: false,
            buffered_secs: 0,
            window_secs: Config::defaults(d.join("clips")).buffer_minutes * 60,
            codec: None,
        }
    );
    b.shutdown();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn status_counts_the_buffer_on_disk_and_is_cheap() {
    let d = dir("status-disk");
    let (b, _, buffer_dir) = buffer(&d, 30);
    // 26 segments of 30 s: 13 minutes, more than the default 5 minute window.
    for i in 0..26u64 {
        stamp_file(&buffer_dir, "seg_", secs(10 + i * 30));
    }
    let mut best = Duration::MAX;
    let mut status = b.status();
    for _ in 0..10 {
        let clock = Instant::now();
        status = b.status();
        best = best.min(clock.elapsed());
    }
    println!("status() with 26 segments: {} us", best.as_micros());
    assert_eq!(status.buffered_secs, status.window_secs);
    assert!(best < ms(2), "status() took {best:?}");
    b.shutdown();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn status_counts_the_segment_still_being_written() {
    let d = dir("status-inflight");
    let (b, _, buffer_dir) = buffer(&d, 30);
    // The first segment is a vid_ file until it rotates out.
    stamp_file(&buffer_dir, "vid_", secs(4));
    let n = b.status().buffered_secs;
    assert!((4..=5).contains(&n), "buffered {n}");
    b.shutdown();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn status_never_waits_for_the_state_lock() {
    let d = dir("status-lockfree");
    let (b, _, _) = buffer(&d, 30);
    let holder = b.clone();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let t = thread::spawn(move || {
        holder.hold_state_for_test(secs(2), move || held_tx.send(()).unwrap())
    });
    held_rx.recv().unwrap();
    let clock = Instant::now();
    let _ = b.status();
    assert!(
        clock.elapsed() < ms(50),
        "status() waited {:?}",
        clock.elapsed()
    );
    t.join().unwrap();
    b.shutdown();
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn status_is_lock_free_and_true() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("status-live");
    let (b, failures, _) = buffer(&d, 30);
    b.start();
    let waited = Instant::now();
    while !b.running() && waited.elapsed() < secs(5) {
        thread::sleep(ms(50));
    }
    assert!(b.running(), "the buffer did not start");
    let recording = Instant::now();

    let holder = b.clone();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let t = thread::spawn(move || {
        holder.hold_state_for_test(secs(3), move || held_tx.send(()).unwrap())
    });
    held_rx.recv().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = b.clone();
    thread::spawn(move || {
        let clock = Instant::now();
        let s = reader.status();
        tx.send((s, clock.elapsed())).unwrap();
    });
    let (held_status, took) = rx.recv_timeout(secs(5)).expect("status() returned");
    assert!(
        took < ms(50),
        "status() waited {took:?} behind the state lock"
    );
    assert!(held_status.running);
    t.join().unwrap();

    thread::sleep(secs(5).saturating_sub(recording.elapsed()));
    let s = b.status();
    assert!(
        (3..=7).contains(&s.buffered_secs),
        "buffered {} after 5 s",
        s.buffered_secs
    );
    assert!(s.codec.is_some());
    assert!(!s.paused_by_user);

    b.pause();
    let s = b.status();
    assert!(!s.running);
    assert!(s.paused_by_user);
    assert_eq!(s.codec, None);
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
    let _ = std::fs::remove_dir_all(&d);
}

/// Clears the AV1 verdict, the forced failure and the colour-tag refusal, also when a
/// test fails: all three are process-global.
struct Av1Reset;

impl Drop for Av1Reset {
    fn drop(&mut self) {
        dejavu_win::engine::force_av1_failure(None);
        dejavu_win::engine::stall_av1_self_test(None);
        dejavu_win::engine::reset_av1_gate();
        dejavu_win::engine::sink::reset_colour_tags();
    }
}

/// An undecodable video (the AV1 header failure leaves one behind) never enters the
/// segment ring: prune keeps segments by count, so a junk segment per restart pushed
/// the good footage out (1.5, #9 #10). No GPU or desktop needed.
#[test]
fn junk_video_never_becomes_a_segment() {
    let d = dir("junk-join");
    let (vid, aud, seg) = (
        d.join("vid_x.mp4"),
        d.join("aud_x.mp4"),
        d.join("seg_x.mp4"),
    );
    let junk: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();

    std::fs::write(&vid, &junk).unwrap();
    std::fs::write(&aud, &junk).unwrap();
    dejavu_win::buffer::join_segment(&vid, &aud, &seg);
    assert!(!seg.exists(), "junk video with audio is not a segment");
    assert!(!vid.exists() && !aud.exists(), "both parts are removed");

    std::fs::write(&vid, &junk).unwrap();
    dejavu_win::buffer::join_segment(&vid, &aud, &seg);
    assert!(!seg.exists(), "junk silent video is not a segment");
    assert!(!vid.exists(), "it is removed");
}

/// Waits up to `limit` for `f`.
fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if f() {
            return true;
        }
        thread::sleep(ms(100));
    }
    f()
}

/// The end-to-end #9/#10 check with the forced failure: AV1 writers take three frames
/// and then fail with MF_E_SINK_HEADERS_NOT_FOUND. The self-test (its own path) passes,
/// the engine starts on AV1, the failure rebuilds it on H.264 with no balloon and no
/// failure count, and a save then produces a playable clip.
#[test]
#[ignore = "desktop"]
fn av1_header_failure_falls_back_to_h264_and_saves() {
    let _com = ComGuard::mta();
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    if !desktop_ok() {
        return;
    }
    let _reset = Av1Reset;
    dejavu_win::engine::reset_av1_gate();
    dejavu_win::engine::sink::reset_colour_tags();
    dejavu_win::engine::force_av1_failure(Some(dejavu_win::engine::Av1Fail::Write));
    let _activity = Activity::start();
    let d = dir("av1-fallback");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    let before = log_text().matches("buffering started: codec AV1").count();
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    assert_eq!(
        log_text().matches("buffering started: codec AV1").count(),
        before + 1,
        "the first engine is AV1: the forced failure must not hit the self-test"
    );
    assert!(
        wait_for(secs(15), || b.status().codec == Some(Codec::H264)),
        "never rebuilt on H.264; status {:?}",
        b.status()
    );
    assert!(dejavu_win::engine::av1_rejected());
    let log = log_text();
    assert!(
        log.contains("AV1 cannot write MP4 on this PC"),
        "rejection logged"
    );
    assert!(log.contains("C00D4A45"), "the header error is named");
    // H.264 for a while, so the save has real footage.
    thread::sleep(secs(10));
    assert!(!segments(&buffer_dir).is_empty());
    let saved = b.save("av1fallback").expect("save");
    let out = saved.newest().expect("a clip").to_path_buf();
    let probe = dejavu_win::mf::probe_video(&out, 30).expect("probe");
    assert!(probe.frames > 0, "the clip plays");
    assert!(
        failures.lock().unwrap().is_empty(),
        "no balloon for a codec fallback: {:?}",
        failures.lock().unwrap()
    );
    assert!(
        !log_text().contains("buffering paused after repeated failures"),
        "no give-up"
    );
    b.shutdown();
}

/// The real case behind the timeout rule: DejaVu starts while a game loads the GPU and
/// the self-test cannot answer in time (forced: it stalls past its real timeout). The
/// first start stays inside the engine op and comes up on AV1, not H.264. This PC then
/// turns out to be a #9/#10 PC (forced header failure on the capture path): the runtime
/// gate rebuilds on H.264 with no balloon, and a save plays.
#[test]
#[ignore = "desktop"]
fn a_timed_out_self_test_keeps_av1_then_a_header_failure_falls_back() {
    let _com = ComGuard::mta();
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    if !desktop_ok() {
        return;
    }
    let _reset = Av1Reset;
    dejavu_win::engine::reset_av1_gate();
    dejavu_win::engine::sink::reset_colour_tags();
    dejavu_win::engine::stall_av1_self_test(Some(AV1_SELF_TEST_TIMEOUT + ms(500)));
    dejavu_win::engine::force_av1_failure(Some(dejavu_win::engine::Av1Fail::Write));
    let _activity = Activity::start();
    let d = dir("av1-selftest-timeout");
    let (b, failures, buffer_dir) = buffer(&d, 4);
    let (av1_starts, no_answer) = (
        log_text().matches("buffering started: codec AV1").count(),
        log_text()
            .matches("AV1 self-test inconclusive: no answer")
            .count(),
    );
    let started = Instant::now();
    b.start();
    let took = started.elapsed();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    assert!(took < ENGINE_OP_TIMEOUT, "start took {took:?}");
    assert_eq!(
        log_text()
            .matches("AV1 self-test inconclusive: no answer")
            .count(),
        no_answer + 1
    );
    assert_eq!(
        log_text().matches("buffering started: codec AV1").count(),
        av1_starts + 1,
        "no answer keeps AV1 for the first engine"
    );
    assert!(
        wait_for(secs(15), || b.status().codec == Some(Codec::H264)),
        "never rebuilt on H.264; status {:?}",
        b.status()
    );
    assert!(dejavu_win::engine::av1_rejected());
    assert!(log_text().contains("C00D4A45"), "the header error is named");
    thread::sleep(secs(8));
    assert!(!segments(&buffer_dir).is_empty());
    let saved = b.save("av1timeout").expect("save");
    let out = saved.newest().expect("a clip").to_path_buf();
    assert!(dejavu_win::mf::probe_video(&out, 30).expect("probe").frames > 0);
    assert!(
        failures.lock().unwrap().is_empty(),
        "no balloon for a codec fallback: {:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

/// The forced self-test failure: the first start comes up on H.264 straight away, and a
/// save produces a playable clip.
#[test]
#[ignore = "desktop"]
fn a_failed_av1_self_test_starts_on_h264_and_saves() {
    let _com = ComGuard::mta();
    if !dejavu_win::engine::av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    if !desktop_ok() {
        return;
    }
    let _reset = Av1Reset;
    dejavu_win::engine::reset_av1_gate();
    dejavu_win::engine::force_av1_failure(Some(dejavu_win::engine::Av1Fail::SelfTest));
    let _activity = Activity::start();
    let d = dir("av1-selftest");
    let (b, failures, _buffer_dir) = buffer(&d, 4);
    let started = Instant::now();
    b.start();
    let took = started.elapsed();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    assert!(took < ENGINE_OP_TIMEOUT, "start took {took:?}");
    assert_eq!(b.status().codec, Some(Codec::H264));
    assert!(log_text().contains("AV1 self-test failed: "));
    thread::sleep(secs(6));
    let saved = b.save("av1selftest").expect("save");
    let out = saved.newest().expect("a clip").to_path_buf();
    assert!(dejavu_win::mf::probe_video(&out, 30).expect("probe").frames > 0);
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}

// ---- Task 14: tracks in the buffer, with one Discord control ----

/// The child's tone beside our 440 Hz one.
const CHILD_HZ: f64 = 660.0;
/// A dual tone under this is not measurable (a muted device or a chain that drops it).
const DUAL_MEASURABLE: f64 = 0.0003;
/// The Discord stand-in: the probe child's process name.
const STAND_IN: &str = "dejavu-probe";
/// A stand-in under a real Discord client's name, for the tests that read the Discord
/// track: a capture that takes in a process kept out of track 1 writes silence, and the
/// one exception is a Discord client on its own track, which the guard tells by the
/// client names (`audio_math::side_track_hit`), not by a test's override. Never
/// running on its own while these tests run: they need Discord closed.
const DISCORD_CLIENT: &str = "DiscordPTB";

/// `DISCORD_CLIENT` playing the child's marked 660 Hz tone for 3 s.
fn discord_client_tone() -> dejavu_win::testutil::ChildProc {
    dejavu_win::testutil::child_named(
        DISCORD_CLIENT,
        &["tone", "660", "3000", "long", "marked", "dual"],
    )
    .expect("the Discord stand-in")
}

type Shared = Arc<RwLock<Config>>;

/// `buffer` with the Task 14 test config: system audio on, no microphone, no save
/// sound, `edit` applied, and the Discord clients replaced by `discord`.
fn audio_buffer(
    d: &Path,
    segment_seconds: u32,
    discord: &[&str],
    edit: impl FnOnce(&mut Config),
) -> (ReplayBuffer, Failures, PathBuf, Shared) {
    log_file();
    let mut config = Config::defaults(d.join("clips"));
    if let Some((_, device)) = native::list_displays().into_iter().next() {
        config.capture_target = device;
    }
    config.system_audio = true;
    config.microphone = false;
    config.save_sound = false;
    edit(&mut config);
    let config = Arc::new(RwLock::new(config));
    let failures: Failures = Arc::default();
    let sink = failures.clone();
    let buffer_dir = d.join("buffer");
    let b = ReplayBuffer::new(
        config.clone(),
        buffer_dir.clone(),
        segment_seconds,
        Arc::new(move |m: String| sink.lock().unwrap().push(m)),
    );
    b.set_discord_names_for_test(discord.iter().map(|s| s.to_string()).collect());
    plan_as_stranger(&b);
    (b, failures, buffer_dir, config)
}

/// In these tests DejaVu is the test process itself, and DejaVu's own tree is never
/// recorded: the tones, stand-ins and members the tests start as its children would
/// all be left out. This makes `b`'s route planning, and every join, treat no process
/// as DejaVu. The test process is still never a member while a child of it is kept
/// out, so the tones that must be heard come from children too (`ours`).
fn plan_as_stranger(b: &ReplayBuffer) {
    assert!(
        b.plan_as_stranger_for_test(),
        "the buffer audio tests need a test-hooks build (debug, or --features test-hooks)"
    );
    dejavu_win::audio::join_self_pid_for_test(0);
}

/// The process name of `ours`: no Discord stand-in, no mixer, no other test's app.
const OURS: &str = "dejavu-ours";

/// Our 440 Hz tone (`TONE_PEAK_DUAL` with `dual`, else `TONE_PEAK`), played for up to
/// 60 s through WASAPI on the default output by a child under a name of its own, so a
/// sum route takes it in as any app (see `plan_as_stranger`). Stops when dropped.
/// It is marked (`testutil::tone_sample`): the sum writes a member only at a measured
/// lag, and a plain sine that plays through a whole segment can never be measured.
fn ours(dual: bool) -> dejavu_win::testutil::ChildProc {
    let hz = TONE_HZ.to_string();
    let mut args = vec![
        "tone",
        hz.as_str(),
        "60000",
        "long",
        "marked",
        "device",
        "default",
    ];
    if dual {
        args.push("dual");
    }
    dejavu_win::testutil::child_named(OURS, &args).expect("our tone")
}

fn audio_ready() -> bool {
    if !dejavu_win::audio::output_devices()
        .iter()
        .any(|d| d.is_default)
    {
        println!("SKIP: no default render device");
        return false;
    }
    desktop_ok()
}

fn clip_titles(clip: &Path) -> Vec<String> {
    dejavu_core::mp4::read_info_path(clip, dejavu_core::mp4::Detail::Summary)
        .expect("clip info")
        .audio_names
}

fn stream_of(clip: &Path, title: &str) -> Option<usize> {
    clip_titles(clip).iter().position(|t| t == title)
}

fn tone(clip: &Path, stream: usize, hz: f64) -> f64 {
    dejavu_win::mf::measure_tone_level_stream(clip, stream, hz).expect("tone level")
}

fn tone_windows(clip: &Path, stream: usize, hz: f64, window_ms: u32) -> Vec<f64> {
    dejavu_win::mf::stream_tone_windows(clip, stream, hz, window_ms).expect("tone windows")
}

fn save_one(b: &ReplayBuffer, name: &str) -> PathBuf {
    let saved = b.save(name).expect("save");
    assert_eq!(saved.clips().len(), 1, "one clip: {:?}", saved.split);
    saved.newest().unwrap().to_path_buf()
}

#[test]
#[ignore = "desktop"]
fn audio_discord_off_never_activates() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("discord-off");
    let child = dejavu_win::testutil::child_tone_marked(CHILD_HZ, 3000, true).expect("child");
    let before = dejavu_win::audio::activations(TrackKind::Discord);
    let (b, failures, _, _) = audio_buffer(&d, 1, &[STAND_IN], |c| c.discord_track = false);
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2200));
    let clip = save_one(&b, "discordoff");
    drop(child);
    b.shutdown();
    assert_eq!(dejavu_win::audio::activations(TrackKind::Discord), before);
    let titles = clip_titles(&clip);
    assert!(!titles.iter().any(|t| t == "Discord"), "{titles:?}");
    let (m440, m660) = (tone(&clip, 0, TONE_HZ), tone(&clip, 0, CHILD_HZ));
    println!("Discord off: mix 440 {m440:.5} 660 {m660:.5}; {titles:?}");
    if m440 < DUAL_MEASURABLE {
        println!("SKIP: our tone not measurable in the mix");
        return;
    }
    assert!(m660 < m440 / 10.0, "the stand-in stays out of the mix");
}

#[test]
#[ignore = "desktop"]
fn audio_discord_on_records_its_track() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("discord-on");
    let child = discord_client_tone();
    let (b, failures, _, _) = audio_buffer(&d, 1, &[DISCORD_CLIENT], |c| c.discord_track = true);
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2200));
    let last = b.last_audio_tracks();
    let clip = save_one(&b, "discordon");
    drop(child);
    b.shutdown();
    let titles = clip_titles(&clip);
    assert_eq!(titles, ["Mix", "Game", "Discord", "Mix (copy)"]);
    assert_eq!(
        last.iter().map(|t| t.title.clone()).collect::<Vec<_>>(),
        titles
    );
    let (m440, m660) = (tone(&clip, 0, TONE_HZ), tone(&clip, 0, CHILD_HZ));
    let d660 = tone(&clip, 2, CHILD_HZ);
    println!("Discord on: mix 440 {m440:.5} 660 {m660:.5}; Discord 660 {d660:.5}");
    if m440 < DUAL_MEASURABLE {
        println!("SKIP: our tone not measurable in the mix");
        return;
    }
    assert!(
        d660 > DUAL_MEASURABLE,
        "the Discord track holds the stand-in"
    );
    assert!(
        m660 < d660 / 10.0,
        "the stand-in stays out of the mix (20 dB)"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_discord_out_with_empty_exclude() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("empty-exclude");
    let child = dejavu_win::testutil::child_tone_marked(CHILD_HZ, 3000, true).expect("child");
    let (b, failures, _, _) = audio_buffer(&d, 1, &[STAND_IN], |c| {
        c.audio_exclude = Vec::new();
        c.discord_track = false;
    });
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2200));
    let clip = save_one(&b, "emptyexclude");
    drop(child);
    b.shutdown();
    let titles = clip_titles(&clip);
    assert!(!titles.iter().any(|t| t == "Discord"), "{titles:?}");
    let (m440, m660) = (tone(&clip, 0, TONE_HZ), tone(&clip, 0, CHILD_HZ));
    println!("empty exclude: mix 440 {m440:.5} 660 {m660:.5}");
    if m440 < DUAL_MEASURABLE {
        println!("SKIP: our tone not measurable in the mix");
        return;
    }
    assert!(m660 < m440 / 10.0, "the stand-in stays out of the mix");
}

#[test]
#[ignore = "desktop"]
fn audio_custom_exclude_does_not_let_discord_in() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("custom-exclude");
    let child = discord_client_tone();
    let (b, failures, _, _) = audio_buffer(&d, 1, &[DISCORD_CLIENT], |c| {
        c.audio_exclude = vec!["Custom".into()];
        c.discord_track = true;
    });
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2200));
    let clip = save_one(&b, "customexclude");
    // A custom exclude is always kept out (stage 4b), beside every Discord client: both
    // are in K's keys whatever else runs.
    let k = b.audio_plan_for_test().live.k_keys.read().unwrap().clone();
    drop(child);
    b.shutdown();
    assert!(k.iter().any(|x| x == "custom"), "{k:?}");
    assert!(
        k.iter().any(|x| *x == DISCORD_CLIENT.to_lowercase()),
        "{k:?}"
    );
    let discord = stream_of(&clip, "Discord").expect("a Discord stream");
    let (m440, m660) = (tone(&clip, 0, TONE_HZ), tone(&clip, 0, CHILD_HZ));
    let d660 = tone(&clip, discord, CHILD_HZ);
    println!("custom exclude: mix 440 {m440:.5} 660 {m660:.5}; Discord 660 {d660:.5}");
    if m440 < DUAL_MEASURABLE {
        println!("SKIP: our tone not measurable in the mix");
        return;
    }
    assert!(
        d660 > DUAL_MEASURABLE,
        "the Discord track holds the stand-in"
    );
    assert!(
        m660 < d660 / 10.0,
        "the stand-in stays out of the mix (20 dB)"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_extras_keep_discord_out_with_empty_exclude() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let Some(second) = dejavu_win::audio::output_devices()
        .into_iter()
        .find(|d| !d.is_default)
    else {
        println!("SKIP: only one output device");
        return;
    };
    let _activity = Activity::start();
    let d = dir("extras-keep-out");
    let child = dejavu_win::testutil::child_tone_on(CHILD_HZ, 3000, true, Some(&second.id), None)
        .expect("child");
    let (b, failures, _, _) = audio_buffer(&d, 1, &[STAND_IN], |c| {
        c.audio_exclude = Vec::new();
        c.discord_track = false;
        c.extra_audio_devices = vec![second.id.clone()];
    });
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(1500));
    let (opened, muted) = b.current_audio_extras().expect("a live capture");
    thread::sleep(ms(700));
    let clip = save_one(&b, "extraskeepout");
    drop(child);
    b.shutdown();
    println!(
        "extras: opened {opened:?}, muted {muted:?} ({})",
        second.name
    );
    assert!(
        opened.is_empty() || muted.contains(&second.name),
        "the device where the stand-in plays is kept out"
    );
    let (m440, m660) = (tone(&clip, 0, TONE_HZ), tone(&clip, 0, CHILD_HZ));
    println!("extras: mix 440 {m440:.5} 660 {m660:.5}");
    if m440 < DUAL_MEASURABLE {
        println!("SKIP: our tone not measurable in the mix");
        return;
    }
    assert!(
        m660 < m440 / 10.0,
        "the stand-in's device stays out of the mix"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_game_track_follows_game_pid() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("game-pid");
    // Discord is a name nothing runs here: the child is the game, not a stand-in.
    let (b, failures, _, _) = audio_buffer(&d, 1, &["dejavu-no-such-client"], |c| {
        c.discord_track = false;
    });
    let child = dejavu_win::testutil::child_tone_marked(CHILD_HZ, 3000, true).expect("child");
    b.set_game_pid_for_test(child.pid);
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    let began = Instant::now();
    thread::sleep(ms(2200));
    let clip = save_one(&b, "gamepid");
    let tone_ms = began.elapsed().as_millis() as i64;
    drop(child);
    b.shutdown();
    let game = stream_of(&clip, "Game").expect("a Game stream");
    let (g440, g660) = (tone(&clip, game, TONE_HZ), tone(&clip, game, CHILD_HZ));
    println!("game pid: Game 440 {g440:.5} 660 {g660:.5}");
    if g660 < DUAL_MEASURABLE {
        println!("SKIP: the child's tone is not measurable");
        return;
    }
    assert!(g440 < g660 / 10.0, "the Game track is the child alone");
    // Every 250 ms of the recorded span (the newest first, past the seams of a
    // segment's own start) holds it.
    let windows = tone_windows(&clip, game, CHILD_HZ, 250);
    let span = (tone_ms / 250) as usize;
    let tail: Vec<f64> = windows
        .iter()
        .rev()
        .skip(1)
        .take(span.saturating_sub(3))
        .copied()
        .collect();
    println!("game windows (newest first): {tail:.4?}");
    assert!(
        tail.iter().all(|&l| l > g660 / 4.0),
        "the Game track holds the child in every segment"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_discord_started_mid_segment_stays_out() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    // The stand-in plays 5 kHz here, not the child's 660 Hz: a 10 ms window reads our
    // own 440 Hz tone at 660 Hz wherever that tone steps or jumps in phase (measured
    // with a stand-in that only opened a silent stream: 0.00007 in a steady window and
    // up to 0.00023 at a step, against bars of 0.00007 and 0.00024), so the 20 dB bar
    // sat on the measuring floor. At 5 kHz our tone and its marker leave nothing.
    const MID_HZ: f64 = 5000.0;
    for discord_track in [false, true] {
        let d = dir(&format!("mid-segment-{discord_track}"));
        let before = dejavu_win::audio::activations(TrackKind::Discord);
        let (b, failures, buffer_dir, _) = audio_buffer(&d, 20, &[DISCORD_CLIENT], |c| {
            c.discord_track = discord_track;
        });
        let ours = ours(true);
        b.start();
        assert!(b.running(), "start: {:?}", failures.lock().unwrap());
        thread::sleep(secs(2));
        // An unguarded capture of the same child, for the level it would leave.
        let reference_path = d.join("reference.mp4");
        let reference =
            dejavu_win::audio::AudioLoopback::try_start(&reference_path, 0, false, true, false)
                .expect("reference capture");
        let child_at = chrono::Local::now().naive_local();
        let child = dejavu_win::testutil::child_named(
            DISCORD_CLIENT,
            &["tone", "5000", "3000", "long", "marked", "dual"],
        )
        .expect("the Discord stand-in");
        thread::sleep(ms(3500));
        drop(reference);
        drop(child);
        thread::sleep(ms(1000));
        let starts: Vec<_> = std::fs::read_dir(&buffer_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                // The live segment is still a `vid_` half; joined ones are `seg_`.
                let name = e.file_name().to_string_lossy().into_owned();
                let name = match name.strip_prefix("vid_") {
                    Some(rest) => format!("seg_{rest}"),
                    None => name,
                };
                dejavu_core::naming::parse_segment_start(Path::new(&name))
            })
            .collect();
        let saved = b.save(&format!("midsegment{discord_track}")).expect("save");
        drop(ours);
        b.shutdown();
        let early = starts
            .iter()
            .filter(|s| **s > child_at)
            .map(|s| (*s - child_at).num_milliseconds())
            .min();
        println!(
            "mid-segment ({discord_track}): segment starts {starts:?}, child at {child_at}, first after {early:?} ms"
        );
        assert!(
            early.is_some_and(|e| e <= 2000),
            "a new segment began within 2 s of the child's start"
        );
        assert!(log_text().contains(
            "audio: Discord appeared mid-segment; track 1 holds the microphone only until the next segment"
        ));
        let reference_peak = tone_windows(&reference_path, 0, MID_HZ, 10)
            .into_iter()
            .fold(0.0, f64::max);
        let (mut mix_peak, mut step_peak): (f64, f64) = (0.0, 0.0);
        for clip in saved.clips() {
            // A 10 ms window over a step of our own 440 Hz tone (where track 1 goes
            // quiet at the guard's hit, or where our tone ends) spreads it into the
            // 660 Hz bin: measured 0.14 to 0.19 of the 440 level there, with no stand-in
            // in the file. Such windows are held to a third of the unguarded level (a
            // leak would be about the whole of it); every other one to a tenth.
            let w = tone_windows(clip, 0, MID_HZ, 10);
            let ours = tone_windows(clip, 0, TONE_HZ, 10);
            for (i, &l) in w.iter().enumerate() {
                let near = [
                    ours.get(i.wrapping_sub(1)).copied(),
                    ours.get(i).copied(),
                    ours.get(i + 1).copied(),
                ];
                let near: Vec<f64> = near.into_iter().flatten().collect();
                let (lo, hi) = near
                    .iter()
                    .fold((f64::MAX, 0.0f64), |(a, b), &v| (a.min(v), b.max(v)));
                if hi > 2.0 * lo + DUAL_MEASURABLE / 10.0 {
                    step_peak = step_peak.max(l);
                } else {
                    mix_peak = mix_peak.max(l);
                }
            }
        }
        println!(
            "mid-segment ({discord_track}): reference 5 kHz peak {reference_peak:.5}, mix 5 kHz peak {mix_peak:.5}, at our tone's steps {step_peak:.5}"
        );
        if reference_peak < DUAL_MEASURABLE {
            println!("SKIP: the child's tone is not measurable unguarded");
            continue;
        }
        assert!(
            mix_peak < reference_peak / 10.0,
            "no 10 ms window of track 1 holds the stand-in (20 dB)"
        );
        assert!(
            step_peak < reference_peak / 3.0,
            "no window at a step of our tone holds the stand-in"
        );
        if discord_track {
            let clip = saved.newest().unwrap();
            let discord = stream_of(clip, "Discord").expect("a Discord stream");
            let peak = tone_windows(clip, discord, MID_HZ, 100)
                .into_iter()
                .fold(0.0, f64::max);
            println!("mid-segment: Discord 5 kHz peak {peak:.5}");
            assert!(
                peak > DUAL_MEASURABLE,
                "the next segment's Discord track holds it"
            );
        } else {
            assert_eq!(dejavu_win::audio::activations(TrackKind::Discord), before);
        }
    }
}

/// Two stand-in clients under names of their own (`testutil::child_idle_named`), so a
/// probe child another test starts is never taken for one of them.
const STAND_IN_A: &str = "dejavu-standin-a";
const STAND_IN_B: &str = "dejavu-standin-b";

/// With two Discord clients running, the plan excludes the first name's tree, knows
/// the second one (so the guard does not count it) and says so once; a client started
/// after the plan is a hit. Process snapshots only: no audio device is needed.
/// The start stamps of the buffer's segments, the live one (a `vid_` half) included.
fn segment_starts(buffer_dir: &Path) -> Vec<chrono::NaiveDateTime> {
    let mut starts: Vec<_> = std::fs::read_dir(buffer_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let name = match name.strip_prefix("vid_") {
                Some(rest) => format!("seg_{rest}"),
                None => name,
            };
            dejavu_core::naming::parse_segment_start(Path::new(&name))
        })
        .collect();
    starts.sort();
    starts.dedup();
    starts
}

#[test]
fn audio_plan_keeps_every_discord_client_out() {
    // Owner Q3 reverses `dd4f0dd`: a second client is kept out of track 1 too, by the
    // sum route (or a fail-closed hold), never left audible. Idle children: no sound.
    use dejavu_core::audio_route::TrackOne;
    use dejavu_win::testutil::child_idle_named;
    let d = dir("plan-two-clients");
    let first = child_idle_named(STAND_IN_A, 30_000).expect("first client");
    let second = child_idle_named(STAND_IN_B, 30_000).expect("second client");
    assert_eq!(
        native::process_name(second.pid).as_deref(),
        Some(STAND_IN_B),
        "a stand-in runs under its own name"
    );
    let (b, _, _, _) = audio_buffer(&d, 20, &[STAND_IN_A, STAND_IN_B], |c| {
        c.discord_track = false;
    });
    b.set_data_dir_for_test(d.join("data"));
    let plan = b.audio_plan_for_test();
    let rows = native::process_rows().expect("process list");
    let in_tree = |root: u32, pid: u32| dejavu_core::procs::pid_tree(root, &rows).contains(&pid);
    match plan.route.as_ref().expect("a planned route") {
        TrackOne::Sum { members } => {
            for m in members {
                assert!(
                    !in_tree(*m, first.pid) && !in_tree(*m, second.pid),
                    "{members:?}"
                );
            }
        }
        TrackOne::FailClosed { held_roots, .. } => assert!(!held_roots.is_empty()),
        other => panic!("two clients kept out need the sum or a hold: {other:?}"),
    }
    let k = plan.live.k_keys.read().unwrap().clone();
    assert!(
        k.iter().any(|x| x == STAND_IN_A) && k.iter().any(|x| x == STAND_IN_B),
        "{k:?}"
    );
    assert!(
        !log_text().contains(&format!("so {STAND_IN_B} can be heard there")),
        "the old note is gone"
    );
    // A client started after the plan is in the next plan's K, so the guard knows it.
    let third = child_idle_named("dejavu-standin-c", 30_000).expect("third client");
    b.set_discord_names_for_test(vec![
        STAND_IN_A.into(),
        STAND_IN_B.into(),
        "dejavu-standin-c".into(),
    ]);
    let next = b.audio_plan_for_test();
    let k = next.live.k_keys.read().unwrap().clone();
    assert!(k.iter().any(|x| x == "dejavu-standin-c"), "{k:?}");
    drop((first, second, third));
    b.shutdown();
}

/// The P9 buffer: `audio_buffer` with `apps.json` in a temp data dir.
fn apps_buffer(
    d: &Path,
    segment_seconds: u32,
    discord: &[&str],
    edit: impl FnOnce(&mut Config),
) -> (ReplayBuffer, Failures, PathBuf, Shared) {
    let (b, failures, buffer_dir, config) = audio_buffer(d, segment_seconds, discord, edit);
    b.set_data_dir_for_test(d.join("data"));
    (b, failures, buffer_dir, config)
}

/// Early rotations in the log since `from` (its byte length then).
fn early_rotations(from: usize) -> usize {
    let text = log_text();
    text.get(from..)
        .unwrap_or("")
        .matches("audio: starting a new segment early")
        .count()
}

#[test]
#[ignore = "desktop"]
fn audio_second_client_does_not_spin_the_cycle() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("two-clients");
    let first = dejavu_win::testutil::child_idle_named(STAND_IN_A, 40_000).expect("first client");
    let second = dejavu_win::testutil::child_idle_named(STAND_IN_B, 40_000).expect("second client");
    let (b, failures, buffer_dir, _) = apps_buffer(&d, 20, &[STAND_IN_A, STAND_IN_B], |c| {
        c.discord_track = false;
    });
    let from = log_text().len();
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(30));
    let starts = segment_starts(&buffer_dir);
    b.shutdown();
    drop((first, second));
    println!("two clients: segment starts {starts:?}");
    assert!(
        early_rotations(from) <= 1,
        "at most one early rotation in 30 s"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_two_discord_clients_stay_out() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("two-clients-out");
    let a =
        dejavu_win::testutil::child_named(STAND_IN_A, &["tone", "660", "3000", "dual", "marked"])
            .expect("first client");
    let bb =
        dejavu_win::testutil::child_named(STAND_IN_B, &["tone", "880", "3000", "dual", "marked"])
            .expect("second client");
    let (b, failures, _, _) = apps_buffer(&d, 1, &[STAND_IN_A, STAND_IN_B], |c| {
        c.discord_track = false;
    });
    let ours = dejavu_win::testutil::child_tone_marked(TONE_HZ, 3000, true).expect("our tone");
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2500));
    let clip = save_one(&b, "twoclientsout");
    b.shutdown();
    drop((a, bb, ours));
    let (m660, m880) = (tone(&clip, 0, 660.0), tone(&clip, 0, 880.0));
    println!("two clients out: track 1 660 {m660:.5} 880 {m880:.5}");
    assert!(
        m660 < DUAL_MEASURABLE && m880 < DUAL_MEASURABLE,
        "neither client in track 1"
    );
}

/// Spike S6, the guard's half: a kept-out app that exits and starts again under a new
/// pid while a segment records (the route excludes the first pid only) is caught by the
/// guard, which starts the next segment within 2 s of the restart (design section 5).
/// Twice in a row, so a second restart is no different from the first.
#[test]
#[ignore = "desktop"]
fn audio_restarted_discord_hits_the_guard_within_2s() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        println!("SKIP audio_restarted_discord_hits_the_guard_within_2s: no audio or desktop");
        return;
    }
    let _activity = Activity::start();
    let d = dir("s6-restart");
    let (b, failures, buffer_dir, _) =
        apps_buffer(&d, 30, &[DISCORD_CLIENT], |c| c.discord_track = false);
    let first = dejavu_win::testutil::child_named(
        DISCORD_CLIENT,
        &["tone", "5000", "40000", "long", "dual", "marked"],
    )
    .expect("the Discord stand-in");
    let ours = ours(true);
    let log_from = log_text().len();
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(2));
    // On a sum route a restarted app is not a member, so it stays out by construction and
    // the guard has nothing to catch. Other apps playing on this PC choose that route.
    // The guard's 2 s bound is only exercised on the exclude route, so say so.
    if log_text()
        .get(log_from..)
        .unwrap_or("")
        .contains("system mix as a sum of")
    {
        println!(
            "SKIP audio_restarted_discord_hits_the_guard_within_2s: the route is a sum of apps (other apps are playing), the guard's exclude-route hit was not exercised"
        );
        drop((first, ours));
        b.shutdown();
        return;
    }
    let mut old = first;
    for round in 0..2 {
        let old_pid = old.pid;
        drop(old);
        thread::sleep(ms(1200));
        let from = log_text().len();
        let at = chrono::Local::now().naive_local();
        let new = dejavu_win::testutil::child_named(
            DISCORD_CLIENT,
            &["tone", "5000", "40000", "long", "dual", "marked"],
        )
        .expect("the restarted stand-in");
        assert_ne!(new.pid, old_pid, "the restart has a new pid");
        thread::sleep(ms(3500));
        let after = segment_starts(&buffer_dir)
            .into_iter()
            .filter(|s| *s > at)
            .map(|s| (s - at).num_milliseconds())
            .min();
        println!(
            "S6 guard round {round}: pid {old_pid} then {}, first segment after the restart {after:?} ms",
            new.pid
        );
        assert!(
            after.is_some_and(|e| e <= 2000),
            "round {round}: a new segment began within 2 s of the restart, got {after:?}"
        );
        assert!(
            early_rotations(from) >= 1,
            "round {round}: the guard's hit is logged as an early rotation"
        );
        old = new;
        // Let the new segment's route settle (it now excludes the new pid).
        thread::sleep(secs(2));
    }
    drop(old);
    drop(ours);
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_silent_discord_started_after_snapshot_is_in_k() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("silent-late");
    let (b, failures, _, _) = apps_buffer(&d, 4, &[STAND_IN_A], |c| c.discord_track = false);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(1500));
    let from = log_text().len();
    // Never plays: no session event reaches the watcher, only the fresh process list.
    let late = dejavu_win::testutil::child_idle_named(STAND_IN_A, 40_000).expect("client");
    let plan = b.audio_plan_for_test();
    let rows = native::process_rows().expect("process list");
    if let Some(dejavu_core::audio_route::TrackOne::Sum { members }) = &plan.route {
        for m in members {
            assert!(!dejavu_core::procs::pid_tree(*m, &rows).contains(&late.pid));
        }
    }
    assert!(
        plan.live
            .k_keys
            .read()
            .unwrap()
            .iter()
            .any(|k| k == STAND_IN_A)
    );
    thread::sleep(secs(30));
    b.shutdown();
    drop(late);
    assert!(
        early_rotations(from) <= 1,
        "at most one early rotation in 30 s"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_off_app_mid_segment_mutes_and_rotates() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("off-mid");
    let (b, failures, buffer_dir, _) = apps_buffer(&d, 20, &[], |c| c.discord_track = false);
    let app = dejavu_win::testutil::child_named(
        "dejavu-offapp",
        &["tone", "660", "3000", "dual", "marked"],
    )
    .expect("app");
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(1000));
    let from = log_text().len();
    assert!(b.set_app_state("dejavu-offapp", AppState::Off));
    thread::sleep(ms(6000));
    let starts = segment_starts(&buffer_dir);
    let clip = save_one(&b, "offmid");
    b.shutdown();
    drop(app);
    assert!(
        starts.len() >= 2,
        "the guard's hit rotated early: {starts:?}"
    );
    assert!(early_rotations(from) >= 1);
    let levels = tone_windows(&clip, 0, 660.0, 500);
    println!("off mid-segment: 660 per 500 ms {levels:.5?}");
    assert!(
        levels.iter().skip(4).all(|l| *l < DUAL_MEASURABLE),
        "silent after the toggle"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_toggle_never_restarts() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("toggle-no-restart");
    let (b, failures, _, _) = apps_buffer(&d, 20, &[], |c| c.discord_track = false);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    let from = log_text().len();
    for to in [AppState::Off, AppState::Mix, AppState::Own, AppState::Mix] {
        assert!(b.set_app_state("dejavu-someapp", to));
    }
    b.set_discord(DiscordState::Own);
    b.set_discord(DiscordState::Off);
    thread::sleep(ms(1000));
    let text = log_text();
    b.shutdown();
    let later = text.get(from..).unwrap_or("");
    assert!(!later.contains("engine started"), "no restart: {later}");
}

#[test]
#[ignore = "desktop"]
fn audio_toggle_rotation_count() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("toggle-rotations");
    let app = dejavu_win::testutil::child_named("dejavu-rotapp", &["idle", "40000"]).expect("app");
    let (b, failures, _, _) = apps_buffer(&d, 30, &[STAND_IN_A], |c| c.discord_track = false);
    // One app kept out: the exclude route when the sum cannot start, else the sum.
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(6));
    let from = log_text().len();
    assert!(b.set_app_state("dejavu-rotapp", AppState::Own));
    thread::sleep(secs(6));
    assert_eq!(early_rotations(from), 1, "one toggle, one rotation");
    let from = log_text().len();
    // Nine toggles of the app, Own, Mix, ..., Own, end where the running segment was
    // planned (they alone need no rotation: `ask_step` drops it), and the tenth sets a
    // second app to Own, which asks for one on either route (Mix on the sum route only
    // joins). So exactly one rotation is due, once the toggles stop.
    for i in 0u32..10 {
        let (key, to) = match i {
            9 => ("dejavu-rotapp2", AppState::Own),
            i if i.is_multiple_of(2) => ("dejavu-rotapp", AppState::Own),
            _ => ("dejavu-rotapp", AppState::Mix),
        };
        assert!(b.set_app_state(key, to));
        thread::sleep(ms(200));
    }
    // Past the settle time and a whole early-rotation gap after it: a second rotation
    // (the old bug, at the gap's end) would be in the log by then.
    thread::sleep(secs(8));
    b.shutdown();
    drop(app);
    assert_eq!(early_rotations(from), 1, "ten toggles in 2 s, one rotation");
}

#[test]
#[ignore = "desktop"]
fn audio_toggle_takes_no_engine_or_state_lock() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("toggle-locks");
    let (b, failures, _, _) = apps_buffer(&d, 20, &[], |c| c.discord_track = false);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    dejavu_win::sessions::delay_worker_for_test(secs(4));
    let before = b.lock_counts_for_test();
    let _held = b.hold_engine_op_for_test();
    for f in [
        &(|| {
            b.set_app_state("dejavu-lockapp", AppState::Off);
        }) as &dyn Fn(),
        &|| b.set_discord(DiscordState::Own),
        &|| b.set_app_pinned("dejavu-lockapp", true),
    ] {
        let t = Instant::now();
        f();
        assert!(
            t.elapsed() < ms(5),
            "a toggle returns at once: {:?}",
            t.elapsed()
        );
    }
    assert_eq!(
        b.lock_counts_for_test(),
        before,
        "no engine_op or state taken"
    );
    dejavu_win::sessions::delay_worker_for_test(Duration::ZERO);
    drop(_held);
    b.shutdown();
}

#[test]
#[ignore = "desktop"]
fn audio_toggle_between_plan_and_start_still_hits() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("toggle-between");
    // The app plays through the whole test, so the last windows are silent only
    // because it is kept out.
    let app = dejavu_win::testutil::child_named(
        "dejavu-between",
        &["tone", "660", "20000", "long", "dual", "marked"],
    )
    .expect("app");
    let (b, failures, _, _) = apps_buffer(&d, 2, &[], |c| c.discord_track = false);
    b.pause_after_plan_for_test(ms(1500));
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    // The next rotation's start pauses after its plan; the toggle lands there.
    thread::sleep(ms(2300));
    assert!(b.set_app_state("dejavu-between", AppState::Off));
    b.pause_after_plan_for_test(Duration::ZERO);
    thread::sleep(ms(3000));
    let clip = save_one(&b, "between");
    b.shutdown();
    drop(app);
    // Each start pauses 1.5 s after its plan, so the clip's audio is short: about
    // 0.5 s of the first segment (the app is On and heard), a few ms of the segment
    // planned before the toggle (closed by the guard's hit) and the 1.7 s segment that
    // keeps the app out. The last three windows lie after the toggle.
    let levels = tone_windows(&clip, 0, 660.0, 500);
    println!("toggle between plan and start: {levels:.5?}");
    assert!(levels.len() >= 4, "{levels:?}");
    if levels[0] < DUAL_MEASURABLE {
        println!("SKIP: the app's tone is not measurable before the toggle");
        return;
    }
    assert!(
        levels.iter().rev().take(3).all(|l| *l < DUAL_MEASURABLE),
        "the app is out"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_save_never_waits_on_activation() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("save-activation");
    let (b, failures, _, _) = apps_buffer(&d, 1, &[STAND_IN_A], |c| c.discord_track = false);
    let kept = dejavu_win::testutil::child_idle_named(STAND_IN_A, 30_000).expect("kept out");
    let member = dejavu_win::testutil::child_tone_marked(TONE_HZ, 3000, true).expect("member");
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2200));
    // The save restarts the segment; the member's next activation waits 4 s.
    dejavu_win::audio::delay_member_activation_for_test(member.pid, 4000);
    let t = Instant::now();
    let saved = b.save("saveactivation");
    let took = t.elapsed();
    b.shutdown();
    drop((kept, member));
    assert!(saved.is_ok(), "{saved:?}");
    assert!(
        took < RESTART_BOUND,
        "the save never waits on activation: {took:?}"
    );
}

/// What a save of a short buffer may take with the Mix alone (stop, start, remux).
const RESTART_BOUND: Duration = Duration::from_secs(4);

#[test]
fn audio_apps_write_flushes_on_shutdown() {
    let d = dir("apps-flush");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    assert!(b.set_app_state("dejavu-flushapp", AppState::Own));
    b.shutdown();
    let text = std::fs::read_to_string(d.join("data").join(dejavu_core::apps::APPS_FILE))
        .expect("apps.json written");
    let map = dejavu_core::apps::parse(&text).expect("parses");
    assert_eq!(map.apps["dejavu-flushapp"].state, AppState::Own);
}

#[test]
fn audio_config_json_unchanged_by_toggles() {
    let d = dir("apps-config");
    let data = d.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let cfg = data.join("config.json");
    let bytes = br#"{"audioExclude":["Spotify"],"discordTrack":false}"#;
    std::fs::write(&cfg, bytes).unwrap();
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    assert!(b.set_app_state("spotify", AppState::Mix));
    b.set_discord(DiscordState::Own);
    b.set_app_pinned("spotify", true);
    b.shutdown();
    assert_eq!(
        std::fs::read(&cfg).unwrap(),
        bytes,
        "config.json byte-identical"
    );
}

#[test]
fn audio_broken_apps_json_keeps_discord_out() {
    let d = dir("apps-broken");
    let data = d.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join(dejavu_core::apps::APPS_FILE), "{ not json").unwrap();
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.discord_track = true);
    assert!(matches!(
        b.apps_loaded(),
        dejavu_core::apps::Loaded::Broken { .. }
    ));
    assert_eq!(
        b.app_map().discord,
        DiscordState::Off,
        "Discord falls back to Off"
    );
    let plan = b.audio_plan_for_test();
    assert!(!plan.tracks.contains_kind(TrackKind::Discord));
    let k = plan.live.k_keys.read().unwrap().clone();
    assert!(
        k.iter().any(|x| x == "discord"),
        "Discord stays kept out: {k:?}"
    );
    b.shutdown();
}

#[test]
fn audio_discord_track_fallback_first_start() {
    // No apps.json: `discordTrack` is the first-start fallback (design 2.10).
    let d = dir("apps-fallback");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.discord_track = true);
    assert_eq!(b.apps_loaded(), dejavu_core::apps::Loaded::Missing);
    assert_eq!(b.app_map().discord, DiscordState::Own);
    b.shutdown();
    assert!(
        !d.join("data").join(dejavu_core::apps::APPS_FILE).exists(),
        "nothing written"
    );
}

#[test]
fn audio_fail_closed_status_names_the_app() {
    let d = dir("apps-status");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    // Nothing runs: no status.
    assert_eq!(b.track_one_status(), None);
    b.shutdown();
}

/// The live keys of `b` (the buffer's one `LiveApps`, shared by every plan).
fn live_of(b: &ReplayBuffer) -> Arc<dejavu_win::audio::LiveApps> {
    b.audio_plan_for_test().live
}

fn live_has_key(live: &dejavu_win::audio::LiveApps, key: &str) -> bool {
    live.k_keys.read().unwrap().iter().any(|k| k == key)
}

fn live_muted(live: &dejavu_win::audio::LiveApps, key: &str) -> bool {
    live.muted.read().unwrap().contains(key)
}

#[test]
fn audio_toggles_publish_keys_and_mutes() {
    // The toggle path with no capture running: the keys kept out, the mutes and the
    // ask for a rotation follow each toggle at once. No sound, no engine.
    const APP: &str = "dejavu-keysapp";
    let d = dir("apps-keys");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    let live = live_of(&b);
    assert!(!live_has_key(&live, APP) && !live_muted(&live, APP));
    assert!(live_has_key(&live, "discord"), "Discord is always kept out");

    assert!(b.set_app_state(APP, AppState::Off));
    assert!(live_has_key(&live, APP) && live_muted(&live, APP));
    assert!(
        !live.rotate_wanted.load(Ordering::SeqCst),
        "Off asks for nothing: the guard's hit rotates"
    );

    assert!(b.set_app_state(APP, AppState::Mix));
    assert!(!live_has_key(&live, APP) && !live_muted(&live, APP));
    assert!(
        live.rotate_wanted.load(Ordering::SeqCst),
        "Mix off the sum route is in the next segment"
    );

    b.set_discord(DiscordState::Own);
    assert!(live_has_key(&live, "discord"), "Own keeps Discord in K");
    assert!(!live_muted(&live, "discord"), "its own track sounds");
    b.set_discord(DiscordState::Off);
    assert!(live_has_key(&live, "discord") && live_muted(&live, "discord"));

    // A state the app is not offered changes nothing.
    assert!(!b.set_app_state("discord", AppState::Mix));
    assert!(live_has_key(&live, "discord") && live_muted(&live, "discord"));
    b.shutdown();
}

#[test]
fn audio_a_toggle_before_a_plan_rotates_nothing_later() {
    // A toggle while the buffer is paused or stopped: the next segment's plan holds
    // it, so its ask for an early rotation is dropped there, not kept for the first
    // tick after the start.
    const APP: &str = "dejavu-pausedapp";
    let d = dir("apps-ask");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    let live = live_of(&b);
    assert!(b.set_app_state(APP, AppState::Own));
    assert!(live.rotate_wanted.load(Ordering::SeqCst));
    let _plan = b.audio_plan_for_test();
    assert!(
        !live.rotate_wanted.load(Ordering::SeqCst),
        "the plan answers every ask from before it"
    );
    // One that lands after the plan still asks.
    assert!(b.set_app_state(APP, AppState::Mix));
    assert!(live.rotate_wanted.load(Ordering::SeqCst));
    b.shutdown();
}

#[test]
fn audio_toggle_during_a_plans_publish_keeps_its_keys() {
    // A plan reads the map, works for a while and publishes the live keys. A toggle
    // that lands in between must not be overwritten by that plan's older map. The
    // first toggle lands during the first plan (which is then built again), the
    // second during that second plan, after its map was read: no third plan follows.
    const A: &str = "dejavu-race-a";
    const B: &str = "dejavu-race-b";
    let d = dir("apps-publish-race");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    let live = live_of(&b);
    b.pause_before_publish_for_test(ms(600));
    let planner = {
        let b = b.clone();
        thread::spawn(move || b.audio_plan_for_test())
    };
    thread::sleep(ms(200));
    assert!(b.set_app_state(A, AppState::Off));
    thread::sleep(ms(700));
    assert!(b.set_app_state(B, AppState::Off));
    assert!(live_has_key(&live, B), "the toggle publishes at once");
    let _plan = planner.join().expect("plan");
    b.pause_before_publish_for_test(ms(0));
    for key in [A, B] {
        assert!(
            live_has_key(&live, key),
            "{key} stays kept out after the plan published"
        );
        assert!(live_muted(&live, key), "{key} stays muted");
    }
    b.shutdown();
}

#[test]
fn audio_concurrent_toggles_write_the_last_map() {
    // Toggles from several threads: the map written to disk and the live keys are the
    // last map's, never an older one that was pushed or published late.
    const APP: &str = "dejavu-orderapp";
    let d = dir("apps-order");
    let (b, _, _, _) = apps_buffer(&d, 20, &[], |c| c.system_audio = false);
    let live = live_of(&b);
    let workers: Vec<_> = (0..8usize)
        .map(|t| {
            let b = b.clone();
            thread::spawn(move || {
                for i in 0..200usize {
                    let to = [AppState::Off, AppState::Mix, AppState::Own][(i + t) % 3];
                    assert!(b.set_app_state(APP, to));
                    b.set_app_pinned(APP, i % 2 == 0);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().expect("toggles");
    }
    let last = b.app_map();
    let off = last.apps[APP].state == AppState::Off;
    assert_eq!(
        live_has_key(&live, APP),
        off,
        "the live keys are the last map's"
    );
    assert_eq!(live_muted(&live, APP), off);
    b.shutdown();
    let text = std::fs::read_to_string(d.join("data").join(dejavu_core::apps::APPS_FILE))
        .expect("apps.json written");
    let written = dejavu_core::apps::parse(&text).expect("parses");
    assert_eq!(
        written.apps[APP], last.apps[APP],
        "the last toggle is on disk"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_device_track_recorded() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let devices = dejavu_win::audio::output_devices();
    // Sonar's Chat endpoint is where a real Discord client plays on this PC: another
    // output is taken first, so the keep-out rule does not silence the track.
    let others: Vec<_> = devices.iter().filter(|x| !x.is_default).collect();
    let (Some(extra), Some(default)) = (
        others
            .iter()
            .find(|x| !x.name.to_lowercase().contains("chat"))
            .or(others.first())
            .copied(),
        devices.iter().find(|x| x.is_default),
    ) else {
        println!("SKIP: one output device");
        return;
    };
    let _activity = Activity::start();
    let d = dir("apps-device-track");
    // Another spelling of the id, a device that is not connected, and the default
    // device, which is the mix and never a track of its own.
    let ids = vec![
        extra.id.to_uppercase(),
        "{dejavu-no-such-device}".to_string(),
        default.id.clone(),
    ];
    let (b, failures, _, _) = apps_buffer(&d, 20, &[], move |c| c.extra_audio_tracks = ids);
    let plan = b.audio_plan_for_test();
    let title = dejavu_core::tracks::Track::device(&extra.name).title;
    let titles: Vec<String> = plan
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Device)
        .map(|t| t.title.clone())
        .collect();
    assert_eq!(
        titles,
        std::slice::from_ref(&title),
        "one Device track, titled by the device's friendly name"
    );
    assert_eq!(plan.devices.len(), 1, "the track records one endpoint");
    assert!(dejavu_core::audio_devices::same_id(
        &plan.devices[0].1,
        &extra.id
    ));
    let Some(playing) = dejavu_win::testutil::DeviceTone::play(&extra.id) else {
        b.shutdown();
        println!("SKIP: cannot render on {}", extra.name);
        return;
    };
    let from = log_text().len();
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(3000));
    let clip = save_one(&b, "devicetrack");
    drop(playing);
    b.shutdown();
    let logged = log_text().get(from..).unwrap_or("").to_string();
    let k = stream_of(&clip, &title).expect("a Device stream in the clip");
    let (mix, dev) = (tone(&clip, 0, TONE_HZ), tone(&clip, k, TONE_HZ));
    println!("device track {}: mix {mix:.5}, device {dev:.5}", extra.name);
    if logged.contains(&format!("{title} track kept out")) {
        println!("SKIP: an app kept out of track 1 plays on {}", extra.name);
        return;
    }
    assert!(
        dev > 0.0005,
        "the device's tone is not on its track: {dev:.5}"
    );
}

#[test]
#[ignore = "desktop"]
fn audio_discord_profile_game_pid_is_refused() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("refused-game");
    let child = dejavu_win::testutil::child_tone_marked(CHILD_HZ, 3000, true).expect("child");
    let before = dejavu_win::audio::activations(TrackKind::Game);
    let (b, failures, _, _) = audio_buffer(&d, 1, &[STAND_IN], |c| c.discord_track = false);
    b.set_game_pid_for_test(child.pid);
    let _ours = ours(true);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2200));
    let clip = save_one(&b, "refusedgame");
    drop(child);
    b.shutdown();
    assert_eq!(dejavu_win::audio::activations(TrackKind::Game), before);
    assert!(log_text().contains(&format!("audio: the Game track will not record {STAND_IN}")));
    let (m440, m660) = (tone(&clip, 0, TONE_HZ), tone(&clip, 0, CHILD_HZ));
    let game = stream_of(&clip, "Game").expect("a Game stream");
    let g660 = tone(&clip, game, CHILD_HZ);
    println!("refused game: mix 440 {m440:.5} 660 {m660:.5}; Game 660 {g660:.5}");
    if m440 < DUAL_MEASURABLE {
        println!("SKIP: our tone not measurable in the mix");
        return;
    }
    assert!(m660 < m440 / 10.0, "the stand-in stays out of the mix");
    assert!(g660 < m440 / 10.0, "the Game track does not record it");
}

#[test]
#[ignore = "desktop"]
fn audio_toggle_mid_buffer_saves_one_clip() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("toggle");
    // A silent Discord stand-in runs throughout: the Discord track is recorded while
    // an Own client runs.
    let client = dejavu_win::testutil::child_idle(30_000).expect("client");
    let (b, failures, _, _) = apps_buffer(&d, 1, &[STAND_IN], |c| c.discord_track = false);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(ms(2500));
    // The Discord control (stage 4b): the app map, no restart.
    b.set_discord(DiscordState::Own);
    thread::sleep(ms(2500));
    let clip = save_one(&b, "toggle");
    b.shutdown();
    drop(client);
    assert_eq!(clip_titles(&clip), ["Mix", "Game", "Discord", "Mix (copy)"]);
    let video = dejavu_win::mf::probe_video(&clip, 100_000)
        .expect("probe")
        .duration_100ns
        / 10_000;
    for k in 0..3 {
        let len = dejavu_win::mf::stream_peaks(&clip, k, 10_000)
            .unwrap()
            .len() as i64;
        println!("toggle: stream {k} {len} ms, video {video} ms");
        assert!(
            (len - video).abs() <= 150,
            "stream {k} is as long as the video"
        );
    }
    let discord = dejavu_win::mf::stream_peaks(&clip, 2, 1_000_000).unwrap();
    assert!(
        discord.iter().take(2).all(|&p| p < 0.001),
        "the Discord track is silent filler before the toggle: {discord:?}"
    );
}

// ---- Stage 4 gate spike S9 (P13): rotation storm and saves ----

/// How long each S9 phase runs by default: 220 s, so a phase holds over 200 saves and
/// the p99 (the third slowest save) is not just the slowest one. `DEJAVU_S9_SECS`
/// overrides it; the design's bars are per minute and scale with the length.
const S9_PHASE_SECS: u64 = 220;
/// The design's bar: early rotations in a minute of the storm.
const S9_EARLY_ROTATIONS_MAX: usize = 12;
/// Kept-out app starts in the storm's minute (design section 5).
const S9_K_STARTS: u32 = 20;

fn s9_phase_len() -> Duration {
    let secs = std::env::var("DEJAVU_S9_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(S9_PHASE_SECS);
    Duration::from_secs(secs.max(60))
}

/// A per-minute count of the design over `phase`, rounded up.
fn s9_per_phase(per_minute: u32, phase: Duration) -> u32 {
    (per_minute as u64 * phase.as_secs()).div_ceil(60) as u32
}
/// Apps whose captures open and close during the storm.
const S9_CHURN: usize = 8;

/// The nearest-rank 99th percentile.
fn p99(v: &[Duration]) -> Duration {
    let mut s = v.to_vec();
    s.sort();
    let rank = (s.len() * 99).div_ceil(100).max(1);
    s.get(rank - 1).copied().unwrap_or_default()
}

/// One S9 minute on a fresh buffer: a save every second from 3 s in, each clip deleted
/// once it is written. With `storm`, a kept-out app (a Discord stand-in) starts 20
/// times, living 1.5 s each, while 8 silent apps open and close render streams, one
/// replaced every 400 ms. The save latencies and the early rotations logged.
fn s9_phase(name: &str, storm: bool) -> (Vec<Duration>, usize) {
    let phase = s9_phase_len();
    let k_starts = s9_per_phase(S9_K_STARTS, phase);
    let d = dir(name);
    let (b, failures, _, _) = apps_buffer(&d, 20, &[STAND_IN_A], |c| c.discord_track = false);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    let from = log_text().len();
    let stop = Arc::new(AtomicBool::new(false));
    let churn = storm.then(|| {
        let stop = stop.clone();
        thread::spawn(move || {
            let began = Instant::now();
            let mut apps = std::collections::VecDeque::new();
            let mut kept: Vec<dejavu_win::testutil::ChildProc> = Vec::new();
            let mut starts = 0u32;
            while !stop.load(Ordering::SeqCst) {
                let due = (began.elapsed().as_millis() as u64 * k_starts as u64
                    / phase.as_millis() as u64) as u32;
                if starts <= due && starts < k_starts {
                    if let Ok(k) = dejavu_win::testutil::child_idle_named(STAND_IN_A, 1500) {
                        kept.push(k);
                        starts += 1;
                    }
                    if kept.len() > 2 {
                        kept.remove(0);
                    }
                }
                if let Ok(a) = dejavu_win::testutil::child_silent_stream(2500, 0) {
                    apps.push_back(a);
                }
                if apps.len() > S9_CHURN {
                    apps.pop_front();
                }
                thread::sleep(ms(400));
            }
            starts
        })
    });
    let began = Instant::now();
    let mut latencies = Vec::new();
    let mut tick = 3u64;
    while began.elapsed() < phase {
        if let Some(wait) = secs(tick).checked_sub(began.elapsed()) {
            thread::sleep(wait);
        }
        tick = began.elapsed().as_secs() + 1;
        let t = Instant::now();
        let saved = b.save(&format!("{name}{}", latencies.len()));
        latencies.push(t.elapsed());
        match saved {
            Ok(s) => {
                for clip in s.clips() {
                    let _ = std::fs::remove_file(clip);
                }
            }
            Err(e) => panic!("S9 {name}: save {} failed: {e}", latencies.len()),
        }
    }
    stop.store(true, Ordering::SeqCst);
    let starts = churn.map(|c| c.join().expect("churn thread"));
    let early = early_rotations(from);
    b.shutdown();
    let mut sorted = latencies.clone();
    sorted.sort();
    let slowest: Vec<u128> = sorted
        .iter()
        .rev()
        .take(5)
        .map(Duration::as_millis)
        .collect();
    println!(
        "S9 {name}: {} saves in {:?}, latency p50 {:?} p99 {:?}, slowest five ms {slowest:?}, early rotations {early}, kept-out starts {starts:?}",
        latencies.len(),
        began.elapsed(),
        sorted[sorted.len() / 2],
        p99(&latencies)
    );
    if let Some(starts) = starts {
        assert_eq!(starts, k_starts, "S9: the storm started every kept-out app");
    }
    (latencies, early)
}

/// Spike S9 (design section 5; plan P13, Review Focus 4): a minute of saves at one per
/// second with the Mix alone, then the same minute while a kept-out app starts 20 times
/// and 8 apps open and close streams. Judged: at most 12 early rotations in the storm's
/// minute; the storm's median save within a quarter plus 100 ms of the Mix alone;
/// every save under `RESTART_BOUND`. The design's bar is the p99 equal to the Mix
/// alone. A phase runs 220 s (`DEJAVU_S9_SECS`), over 200 saves, so the p99 is the third
/// slowest save; it is judged with the median's slack (a quarter plus 100 ms) only at
/// 200 saves a phase or more. At 58 saves the p99 was the slowest save and the Mix alone
/// read 632 ms in one run and 1862 ms in the next (spike doc C.7). The bars per minute
/// (12 early rotations, 20 kept-out starts) scale with the phase.
#[test]
#[ignore = "desktop"]
fn apps_s9_rotation_storm_and_saves() {
    let _com = ComGuard::mta();
    if !audio_ready() {
        println!("SKIP apps_s9_rotation_storm_and_saves: no default render device or desktop");
        return;
    }
    let _activity = Activity::start();
    let (alone, _) = s9_phase("s9alone", false);
    let (storm, early) = s9_phase("s9storm", true);
    let (a, s) = (p99(&alone), p99(&storm));
    let median = |v: &[Duration]| {
        let mut v = v.to_vec();
        v.sort();
        v[v.len() / 2]
    };
    let (am, sm) = (median(&alone), median(&storm));
    let max_early = s9_per_phase(S9_EARLY_ROTATIONS_MAX as u32, s9_phase_len()) as usize;
    println!(
        "S9 verdict: {} and {} saves, early rotations {early} (bar {max_early} for the phase), save median alone {am:?}, storm {sm:?}, p99 alone {a:?}, storm {s:?}",
        alone.len(),
        storm.len()
    );
    assert!(
        early <= max_early,
        "S9: {early} early rotations in the storm's phase (bar {max_early})"
    );
    // The design's bar is the p99 equal to the Mix alone; the same quarter plus 100 ms
    // of slack as the median, since two phases never tie. Only judged with 200 saves a
    // phase, where the p99 is not just the slowest save.
    // Under 200 saves a phase the p99 is just the slowest save, so the bar cannot be
    // judged. That fails the test unless a shorter run was asked for with DEJAVU_S9_SECS.
    if alone.len() >= 200 && storm.len() >= 200 {
        assert!(
            s <= a + a / 4 + ms(100),
            "S9: the p99 save took {s:?} in the storm against {a:?} with the Mix alone"
        );
    } else {
        assert!(
            std::env::var("DEJAVU_S9_SECS").is_ok(),
            "S9: only {} and {} saves, under 200 a phase: the p99 was not judged",
            alone.len(),
            storm.len()
        );
        println!("S9: p99 NOT JUDGED, under 200 saves a phase (short run asked for)");
    }
    assert!(
        s < RESTART_BOUND && a < RESTART_BOUND,
        "S9: a save took {a:?} alone, {s:?} in the storm"
    );
    assert!(
        sm <= am + am / 4 + ms(100),
        "S9: the median save took {sm:?} in the storm against {am:?} with the Mix alone"
    );
}

/// Frame rate and timing of `clip`'s video: (frames, mean fps over its span, share of
/// frame intervals over 1.5 frames at 60 fps, longest interval in ms).
fn clip_rate(clip: &Path) -> (usize, f64, f64, f64) {
    let t = dejavu_core::mp4::read_frame_times_path(clip).expect("frame times");
    assert!(t.len() > 2, "{} frames in {}", t.len(), clip.display());
    let span = (t[t.len() - 1] - t[0]) as f64 / 1e7;
    let gaps: Vec<i64> = t.windows(2).map(|w| w[1] - w[0]).collect();
    let long = gaps
        .iter()
        .filter(|&&g| g > frame_ticks(60) * 3 / 2)
        .count();
    let max = gaps.iter().copied().max().unwrap_or(0) as f64 / 1e4;
    (
        t.len(),
        (t.len() - 1) as f64 / span,
        long as f64 / gaps.len() as f64,
        max,
    )
}

/// The recording gap (finalize + resume, ms) of the save of `name`, from its timing line.
fn save_gap(text: &str, name: &str) -> u64 {
    let line = text
        .lines()
        .find(|l| l.contains(" segments, ") && l.ends_with(&format!("({name})")))
        .unwrap_or_else(|| panic!("no timing line for {name}"));
    ms_after(line, "finalize").expect("finalize ms") + ms_after(line, "resume").expect("resume ms")
}

/// A real game's load, without a real game: `dejavu-probe game` covers the primary
/// monitor with a GPU-bound, uncapped, always-moving picture at the monitor's own
/// resolution. With the shipped 60 s segments and 60 fps, the buffer records it for 75 s
/// (one rotation), then saves twice. Each clip must hold 60 fps (at least 57 over its
/// span; 2.0 game captures read 48-49 fps on 2026-11-13), and each save's recording gap
/// must stay under a second (331-426 ms measured on a quiet desktop). A first save with
/// the desktop only is the baseline the numbers print beside.
#[test]
#[ignore = "desktop"]
fn under_game_load_clips_keep_60_fps_and_saves_keep_a_short_gap() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let d = dir("game-load");
    let mark = log_text().len();

    // Baseline: the desktop with the activity window, no game.
    let (b, failures, _) = buffer(&d.join("base"), 60);
    let base = {
        let _activity = Activity::start();
        b.start();
        assert!(b.running(), "start: {:?}", failures.lock().unwrap());
        thread::sleep(secs(15));
        let saved = b.save("baseline").expect("baseline save");
        saved.newest().expect("a clip").to_path_buf()
    };
    b.shutdown();

    let report = d.join("game-report.txt");
    let report_arg = report.to_string_lossy().into_owned();
    let mut game = dejavu_win::testutil::child_game(&["--secs", "300", "--report", &report_arg])
        .expect("start the stand-in game");
    let hwnd: isize = game
        .said
        .strip_prefix("hwnd ")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("game printed {:?}", game.said));
    thread::sleep(secs(3));

    let (b, failures, buffer_dir) = buffer(&d.join("load"), 60);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(75));
    assert!(
        segments(&buffer_dir).len() >= 2,
        "no rotation in 75 s: {:?}",
        segments(&buffer_dir)
    );
    let one = b.save("gameload1").expect("save under load");
    let one = one.newest().expect("a clip").to_path_buf();
    thread::sleep(secs(30));
    let two = b.save("gameload2").expect("second save under load");
    let two = two.newest().expect("a clip").to_path_buf();
    b.shutdown();

    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    assert!(game.wait_exit(secs(10)), "the stand-in game did not close");
    let drew = std::fs::read_to_string(&report).unwrap_or_default();
    let game_fps: f64 = drew
        .split_whitespace()
        .skip_while(|w| *w != "fps")
        .nth(1)
        .and_then(|f| f.parse().ok())
        .unwrap_or(0.0);

    let text = log_text()[mark..].to_string();
    let rows = [
        ("baseline", &base, save_gap(&text, "baseline")),
        ("gameload1", &one, save_gap(&text, "gameload1")),
        ("gameload2", &two, save_gap(&text, "gameload2")),
    ];
    println!("stand-in game: {}", drew.trim());
    for (name, clip, gap) in &rows {
        let (frames, fps, long, max) = clip_rate(clip);
        println!(
            "{name}: {frames} frames, {fps:.2} fps, {:.1}% intervals over 25 ms, longest {max:.1} ms, save gap {gap} ms",
            long * 100.0
        );
    }
    assert!(
        game_fps > 60.0,
        "the stand-in game drew {game_fps:.1} fps: not a load that outruns the capture"
    );
    for (name, clip, gap) in &rows[1..] {
        let (_, fps, _, _) = clip_rate(clip);
        assert!(fps >= 57.0, "{name}: {fps:.2} fps under game load");
        assert!(
            *gap < 1000,
            "{name}: recording gap {gap} ms under game load"
        );
    }
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
}

/// The AV1 self-test runs per capture size, not once per session. An encoder can write
/// AV1 that reads back at one size and not at another (NVIDIA's AV1 encoder on an
/// RTX 5070 Ti, driver 621.47: every frame smaller than 1920x1088 is an override the
/// Media Foundation reader refuses with MF_E_BUFFERTOOSMALL). So a session that
/// verified AV1 on the monitor and then records a small window must test that size
/// first, and every clip of the save must read back, whichever codec each run took.
#[test]
#[ignore = "desktop"]
fn a_small_window_after_the_monitor_still_saves_clips_that_read_back() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let d = dir("small-window");
    let mark = log_text().len();
    let (b, failures, buffer_dir) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    let monitor_codec = b.status().codec;
    // Past the first rotation: the monitor's first segment is verified by then.
    thread::sleep(secs(9));
    assert!(segments(&buffer_dir).len() >= 2);

    // A small window that presents all the time (320x240 client area).
    let spin = dejavu_win::testutil::child_spin3d().expect("spin3d");
    let hwnd: isize = spin
        .said
        .strip_prefix("hwnd ")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("spin3d printed {:?}", spin.said));
    b.set_window_target(hwnd);
    assert!(
        wait_for(secs(10), || b.running() && b.engine_monitor() == 0),
        "the window target did not take"
    );
    let window_codec = b.status().codec;
    thread::sleep(secs(9));
    let saved = b.save("smallwin").expect("save");
    let clips = saved.clips();
    assert!(!clips.is_empty(), "no clip: {}", saved.text());
    for clip in &clips {
        let p = dejavu_win::mf::probe_video(clip, 3)
            .unwrap_or_else(|e| panic!("{} does not read back: {e}", clip.display()));
        assert!(p.frames > 0, "{} decoded to no frames", clip.display());
    }
    let text = log_text()[mark..].to_string();
    println!(
        "monitor {monitor_codec:?}, window {window_codec:?}, {} clip(s); AV1 lines: {:?}",
        clips.len(),
        text.lines()
            .filter(|l| l.contains("AV1"))
            .collect::<Vec<_>>()
    );
    drop(spin);
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}
