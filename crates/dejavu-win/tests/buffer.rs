//! Replay buffer and save (port of the Tests.cs `smoke` phase 3 and `apartment` modes).
//! Pure tests run by default; the desktop ones with
//! `cargo test -p dejavu-win --test buffer -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use dejavu_core::config::Config;
use dejavu_core::log;
use dejavu_win::buffer::{ENGINE_OP_TIMEOUT, ReplayBuffer, SHUTDOWN_BUDGET, on_mta};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, Target};
use dejavu_win::native;

use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FLAGS, SND_LOOP, SND_MEMORY};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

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
        let p = std::env::temp_dir().join(format!("dejavu-buffer-log-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&p);
        log::init(p.clone());
        p
    })
}

fn log_text() -> String {
    std::fs::read_to_string(log_file()).unwrap_or_default()
}

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-buffer-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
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
        30,
        60,
        false,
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

    let out = b.save("smoketest").expect("save");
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
    let out = b.save("paused").expect("save");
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

/// 2 s of a 440 Hz tone, 44100 Hz mono 16-bit, amplitude 12000 (as `WriteToneWav`).
fn tone_wav() -> Vec<u8> {
    const RATE: u32 = 44100;
    let samples: Vec<i16> = (0..RATE * 2)
        .map(|i| {
            ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / RATE as f64).sin() * 12000.0) as i16
        })
        .collect();
    let data_len = samples.len() as u32 * 2;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

/// Plays the tone on a loop from this process until dropped.
struct Tone(#[allow(dead_code)] Box<[u8]>);

impl Tone {
    fn play() -> Tone {
        let wav = tone_wav().into_boxed_slice();
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(wav.as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_LOOP | SND_ASYNC,
            );
        }
        Tone(wav)
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        // A null sound stops playback before the memory it plays from is freed.
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0));
        }
    }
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
    let out = save.join().unwrap().expect("the save survives the exit");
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
    let _tone = Tone::play();
    let d = dir("audio");
    // System audio is on by default; 4 s segments so the save spans a rotation and
    // both the cycle and the stop handoffs mux audio.
    let (b, failures, _) = buffer(&d, 4);
    b.start();
    assert!(b.running(), "start: {:?}", failures.lock().unwrap());
    thread::sleep(secs(10));
    let out = b.save("audiotest").expect("save");
    let level = dejavu_win::mf::measure_audio_level(&out).expect("clip has an audio stream");
    let tail = log::tail_of(log_file(), 64 * 1024);
    println!("clip audio level {level:.5}");
    assert!(level > 0.002, "clip audio level {level:.5}\n{tail}");
    assert!(
        tail.contains("audio: full system mix") || tail.contains("audio: system mix excluding pid"),
        "route line missing:\n{tail}"
    );
    assert!(
        failures.lock().unwrap().is_empty(),
        "{:?}",
        failures.lock().unwrap()
    );
    b.shutdown();
}
