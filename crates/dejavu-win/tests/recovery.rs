//! Crash recovery, quarantine and the startup prune (port of `RecoverCrashedSession`,
//! `RecoverWithTimeout` and the Tests.cs `soak` and `smoke` phases 1-2). Pure tests run
//! by default; the gated ones with
//! `cargo test -p dejavu-win --test recovery -- --ignored --test-threads=1`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use dejavu_core::config::Config;
use dejavu_core::log;
use dejavu_core::mp4_tracks::read_track_names;
use dejavu_core::naming::{is_clip, is_part_file, tracks_sidecar};
use dejavu_win::buffer::{JoinHook, ReplayBuffer, join_segment_with};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, CaptureFormat, EngineOptions, Target};
use dejavu_win::mf::{
    audio_stream_count, measure_audio_level, measure_tone_level_stream, probe_video,
};
use dejavu_win::native;
use dejavu_win::paths::quarantine_dir_of;
use dejavu_win::recovery::{recover, recover_with, remove_part_files, with_timeout};
use dejavu_win::testutil::{
    FixtureExtras, FixtureSpec, fixture_track_hz, test_display, write_fixture, write_fixture_ex,
};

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
            std::env::temp_dir().join(format!("dejavu-recovery-log-{}.txt", std::process::id())),
        );
        let _ = std::fs::remove_file(&p);
        log::init(p.clone());
        p
    })
}

fn log_text() -> String {
    std::fs::read_to_string(log_file()).unwrap_or_default()
}

/// `<tmp>/dejavu-recovery-<pid>-<test>` with an empty `buffer` and `clips` inside.
fn dirs(test: &str) -> (dejavu_core::testdir::TestDir, PathBuf, PathBuf) {
    log_file();
    let d = dejavu_core::testdir::TestDir::adopt(
        std::env::temp_dir().join(format!("dejavu-recovery-{}-{test}", std::process::id())),
    );
    let (buffer, clips) = (d.join("buffer"), d.join("clips"));
    std::fs::create_dir_all(&buffer).unwrap();
    (d, buffer, clips)
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn segs(dir: &Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|n| n.starts_with("seg_") && n.ends_with(".mp4"))
        .collect()
}

fn spec(frames: u32, audio: bool) -> FixtureSpec {
    FixtureSpec {
        width: 320,
        height: 240,
        frames,
        fps: 30,
        luma: 200,
        fragmented: true,
        audio,
    }
}

fn fixture(dir: &Path, name: &str, s: &FixtureSpec) -> PathBuf {
    let p = dir.join(name);
    write_fixture(&p, s).unwrap();
    p
}

fn frames(p: &Path) -> u32 {
    probe_video(p, 100_000).unwrap().frames
}

fn is_recovered_clip(out: &Path, clips: &Path) {
    assert_eq!(out.parent(), Some(clips));
    let name = out.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("recovered_") && name.ends_with(".mp4"),
        "{name}"
    );
    assert!(out.is_file());
    assert!(probe_video(out, 3).unwrap().frames > 0);
}

const A: &str = "seg_20260101_120000000.mp4";
const B: &str = "seg_20260101_120100000.mp4";
const C: &str = "20260101_120200000";

#[test]
#[ignore = "media"]
fn recovers_segments_and_inflight_pair() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("pair");
    let a = fixture(&buffer, A, &spec(30, false));
    let b = fixture(&buffer, B, &spec(30, false));
    let want = frames(&a) + frames(&b);
    fixture(&buffer, &format!("vid_{C}.mp4"), &spec(30, false));
    fixture(&buffer, &format!("aud_{C}.mp4"), &spec(30, true));

    let out = recover(&buffer, &clips)
        .expect("recovered clip")
        .newest()
        .unwrap()
        .to_path_buf();
    is_recovered_clip(&out, &clips);
    assert!(
        frames(&out) > want,
        "the joined in-flight pair is stitched in"
    );
    assert!(
        measure_audio_level(&out).unwrap() > 0.005,
        "pair's audio kept"
    );
    assert_eq!(names(&buffer), Vec::<String>::new(), "buffer dir now empty");
}

#[test]
#[ignore = "media"]
fn recovery_keeps_every_format_run() {
    // A crashed session that changed capture size mid-buffer: both runs come back, as
    // recovered_<stamp>_1 and _2, oldest first.
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("runs");
    fixture(&buffer, A, &spec(30, true));
    let big = FixtureSpec {
        width: 640,
        height: 480,
        ..spec(45, false)
    };
    fixture(&buffer, B, &big);

    let saved = recover(&buffer, &clips).expect("recovered clips");
    let got = saved.clips();
    assert_eq!(got.len(), 2, "{saved:?}");
    for (i, clip) in got.iter().enumerate() {
        is_recovered_clip(clip, &clips);
        let name = clip.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.ends_with(&format!("_{}.mp4", i + 1)), "{name}");
    }
    assert_eq!(
        got.iter().map(|p| frames(p)).collect::<Vec<_>>(),
        vec![30, 45]
    );
    assert_eq!(saved.newest(), Some(got[1]));
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn recovers_csharp_style_leftovers() {
    // Review Focus 3: a 1.4 crash leaves only the in-flight halves, H.264 + AAC FMPEG4.
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("csharp");
    let stamp = "20261104_231559871";
    fixture(&buffer, &format!("vid_{stamp}.mp4"), &spec(60, false));
    fixture(&buffer, &format!("aud_{stamp}.mp4"), &spec(60, true));

    let out = recover(&buffer, &clips)
        .expect("recovered clip")
        .newest()
        .unwrap()
        .to_path_buf();
    is_recovered_clip(&out, &clips);
    assert_eq!(frames(&out), 60);
    assert!(measure_audio_level(&out).unwrap() > 0.005);
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn truncated_newest_is_dropped() {
    let _g = ComGuard::mta();
    let (d, buffer, clips) = dirs("truncated");
    fixture(&buffer, A, &spec(30, false));
    let whole = fixture(&d, "whole.mp4", &spec(30, false));
    let bytes = std::fs::read(&whole).unwrap();
    std::fs::write(buffer.join(B), &bytes[..bytes.len() / 2]).unwrap();

    let out = recover(&buffer, &clips)
        .expect("recovered clip")
        .newest()
        .unwrap()
        .to_path_buf();
    is_recovered_clip(&out, &clips);
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn drop_one_retry() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("drop1");
    let a = fixture(&buffer, A, &spec(30, false));
    fixture(&buffer, B, &spec(45, false));
    let a_frames = frames(&a);

    let calls = RefCell::new(Vec::<PathBuf>::new());
    let accept = |p: &Path| {
        calls.borrow_mut().push(p.to_path_buf());
        calls.borrow().len() > 1
    };
    let out = recover_with(&buffer, &clips, &accept)
        .expect("second attempt accepted")
        .newest()
        .unwrap()
        .to_path_buf();
    let calls = calls.into_inner();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], calls[1], "both attempts write the same output");
    assert_eq!(calls[1], out);
    assert!(out.is_file());
    assert_eq!(frames(&out), a_frames, "the newest segment was dropped");
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn rejected_twice_deletes_output_and_still_cleans() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("reject");
    fixture(&buffer, A, &spec(30, false));
    fixture(&buffer, B, &spec(30, false));
    let calls = RefCell::new(0);
    let accept = |_: &Path| {
        *calls.borrow_mut() += 1;
        false
    };
    assert_eq!(recover_with(&buffer, &clips, &accept), None);
    assert_eq!(*calls.borrow(), 2);
    assert_eq!(names(&clips), Vec::<String>::new(), "no garbage clip left");
    assert_eq!(names(&buffer), Vec::<String>::new(), "cleanup runs anyway");
}

#[test]
#[ignore = "media"]
fn single_leftover_is_tried_once() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("single");
    fixture(&buffer, A, &spec(30, false));
    let calls = RefCell::new(0);
    let accept = |_: &Path| {
        *calls.borrow_mut() += 1;
        false
    };
    assert_eq!(recover_with(&buffer, &clips, &accept), None);
    assert_eq!(*calls.borrow(), 1, "drop = 1 needs more than one leftover");
}

#[test]
#[ignore = "media"]
fn live_session_files_survive() {
    // Snapshot-scoped: a segment written after entry (a live session that started
    // while recovery ran) is neither stitched nor deleted.
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("live");
    fixture(&buffer, A, &spec(30, false));
    let live = buffer.join("seg_20260101_130000000.mp4");
    let accept = |p: &Path| {
        if !live.exists() {
            std::fs::copy(p, &live).unwrap();
        }
        probe_video(p, 3).is_ok_and(|r| r.frames > 0)
    };
    let out = recover_with(&buffer, &clips, &accept)
        .expect("recovered clip")
        .newest()
        .unwrap()
        .to_path_buf();
    assert!(out.is_file());
    assert_eq!(
        names(&buffer),
        vec!["seg_20260101_130000000.mp4".to_string()]
    );
}

#[test]
#[ignore = "media"]
fn nothing_left_keeps_strays() {
    let _g = ComGuard::mta();
    let (d, buffer, clips) = dirs("strays");
    let whole = fixture(&d, "a.mp4", &spec(30, true));
    std::fs::copy(&whole, buffer.join("aud_20260101_120000000.mp4")).unwrap();
    std::fs::write(buffer.join("notes.txt"), b"x").unwrap();
    assert_eq!(recover(&buffer, &clips), None);
    assert_eq!(
        names(&buffer),
        vec![
            "aud_20260101_120000000.mp4".to_string(),
            "notes.txt".to_string()
        ]
    );
    assert!(!clips.exists(), "no save folder made for nothing");
}

#[test]
#[ignore = "media"]
fn unreachable_save_root_keeps_buffer() {
    let _g = ComGuard::mta();
    let (d, buffer, _) = dirs("unreachable");
    fixture(&buffer, A, &spec(30, false));
    fixture(&buffer, B, &spec(30, false));
    let file = d.join("a-file");
    std::fs::write(&file, b"x").unwrap();
    let before = names(&buffer);
    assert_eq!(recover(&buffer, &file.join("clips")), None);
    assert_eq!(names(&buffer), before, "the only copy is kept");
    assert!(
        log_text().contains("recovery could not reach the save folder: "),
        "{}",
        log_text()
    );
}

#[test]
fn missing_buffer_dir_recovers_nothing() {
    let (d, _, clips) = dirs("missing");
    assert_eq!(recover(&d.join("nope"), &clips), None);
}

#[test]
fn timeout_quarantines() {
    let (d, buffer, _) = dirs("timeout");
    let q = quarantine_dir_of(&buffer);
    std::fs::create_dir_all(&q).unwrap();
    std::fs::write(q.join(A), b"old").unwrap();
    std::fs::write(buffer.join(A), b"new").unwrap();
    std::fs::write(buffer.join("vid_x.mp4"), b"v").unwrap();
    std::fs::create_dir_all(buffer.join("sub")).unwrap();

    let t = Instant::now();
    let r = with_timeout::<PathBuf>(&buffer, &q, ms(100), || {
        thread::sleep(secs(2));
        None
    });
    assert_eq!(r, (None, true));
    assert!(t.elapsed() < secs(1), "took {:?}", t.elapsed());
    assert_eq!(names(&q), vec![A.to_string(), "vid_x.mp4".to_string()]);
    assert_eq!(
        std::fs::read(q.join(A)).unwrap(),
        b"new",
        "replaces existing"
    );
    assert_eq!(names(&buffer), vec!["sub".to_string()], "files only");
    drop(d);
}

#[test]
fn timeout_creates_the_quarantine_dir() {
    let (d, buffer, _) = dirs("timeout-mkdir");
    let q = d.join("q");
    std::fs::write(buffer.join(A), b"x").unwrap();
    let r = with_timeout::<PathBuf>(&buffer, &q, ms(50), || {
        thread::sleep(secs(1));
        None
    });
    assert_eq!(r, (None, true));
    assert_eq!(names(&q), vec![A.to_string()]);
}

#[test]
fn finished_work_returns_its_result() {
    let (d, buffer, _) = dirs("fast");
    let q = d.join("q");
    std::fs::write(buffer.join(A), b"x").unwrap();
    let clip = d.join("clip.mp4");
    let want = clip.clone();
    assert_eq!(
        with_timeout(&buffer, &q, secs(5), move || Some(clip)),
        (Some(want), false)
    );
    assert_eq!(
        with_timeout::<PathBuf>(&buffer, &q, secs(5), || None),
        (None, false)
    );
    assert!(!q.exists(), "no quarantine without a timeout");
    assert_eq!(names(&buffer), vec![A.to_string()]);
}

#[test]
fn panicking_work_is_not_a_timeout() {
    let (d, buffer, _) = dirs("panic");
    let q = d.join("q");
    std::fs::write(buffer.join(A), b"x").unwrap();
    let r = with_timeout::<PathBuf>(&buffer, &q, secs(5), || panic!("recovery blew up"));
    assert_eq!(r, (None, false));
    assert_eq!(names(&buffer), vec![A.to_string()]);
}

fn config(clips: &Path) -> Config {
    let mut config = Config::defaults(clips.to_path_buf());
    if let Some(device) = test_display() {
        config.capture_target = device;
    }
    config
}

type Failures = Arc<Mutex<Vec<String>>>;

fn buffer_over(buffer_dir: &Path, clips: &Path) -> (ReplayBuffer, Failures) {
    let failures: Failures = Arc::default();
    let sink = failures.clone();
    let b = ReplayBuffer::new(
        Arc::new(RwLock::new(config(clips))),
        buffer_dir.to_path_buf(),
        4,
        Arc::new(move |m: String| sink.lock().unwrap().push(m)),
    );
    (b, failures)
}

#[test]
fn old_quarantine_pruned() {
    let (_guard, buffer, clips) = dirs("prune");
    let q = quarantine_dir_of(&buffer);
    std::fs::create_dir_all(&q).unwrap();
    let old = q.join("seg_old.mp4");
    let fresh = q.join("seg_fresh.mp4");
    std::fs::write(&old, b"x").unwrap();
    std::fs::write(&fresh, b"x").unwrap();
    let eight_days = SystemTime::now() - secs(8 * 24 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(eight_days)
        .unwrap();

    let (b, _) = buffer_over(&buffer, &clips);
    assert!(!old.exists(), "older than 7 days is pruned");
    assert!(fresh.exists());
    b.shutdown();
}

#[test]
#[ignore = "media"]
fn recover_with_timeout_uses_the_configured_save_root() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("method");
    fixture(&buffer, A, &spec(30, false));
    let (b, failures) = buffer_over(&buffer, &clips);
    let (clip, timed_out) = b.recover_with_timeout(secs(60));
    assert!(!timed_out);
    is_recovered_clip(clip.expect("clip").newest().unwrap(), &clips);
    assert_eq!(names(&buffer), Vec::<String>::new());
    assert!(failures.lock().unwrap().is_empty());
    b.shutdown();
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
                .join(format!("dejavu-recovery-probe-{}.mp4", std::process::id()));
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

/// WGC delivers frames only when the screen changes. A small topmost window that keeps
/// moving gives a static test desktop something to compose.
struct Activity {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    hwnd: isize,
}

impl Activity {
    fn start() -> Activity {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("dejavu recovery activity"),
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
            let _ = tx.send(hwnd.0 as isize);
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
        let hwnd = rx.recv().expect("activity window");
        Activity {
            stop,
            thread: Some(t),
            hwnd,
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// WGC delivers frames only when pixels change, so the display the soak captures must be
/// the one the Activity window moves on. With two monitors the first enumerated display
/// is not always the primary one, and a static capture produces zero-frame segments, a
/// fallback to the main display and a clip that drops everything before it.
#[test]
#[ignore = "desktop"]
fn test_display_hosts_the_activity_window() {
    let activity = Activity::start();
    let hosting = native::window_display_device(activity.hwnd).expect("activity display");
    let captured = test_display().expect("a display to capture");
    println!("activity on {hosting}; tests capture {captured}");
    assert_eq!(captured.to_lowercase(), hosting.to_lowercase());
}

#[test]
#[ignore = "desktop"]
fn smoke_crash_and_recover() {
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let (_guard, buffer, clips) = dirs("smoke");

    // Phase 1: buffer for a while, then vanish without cleanup, a simulated crash.
    // stop() finalizes segments; only shutdown() clears the buffer directory.
    let (crashed, failures) = buffer_over(&buffer, &clips);
    crashed.start();
    assert!(crashed.running(), "{:?}", failures.lock().unwrap());
    // Long enough for two full segments even with a cold first-recorder start.
    thread::sleep(secs(14));
    crashed.stop();
    assert!(
        failures.lock().unwrap().is_empty(),
        "no recorder failures: {:?}",
        failures.lock().unwrap()
    );
    let leftovers = segs(&buffer);
    assert!(
        leftovers.len() >= 2,
        "segments: {}; all files: {:?}",
        leftovers.len(),
        names(&buffer)
    );
    drop(crashed);

    // Phase 2: the next launch recovers the crashed session into a clip.
    let (next, failures) = buffer_over(&buffer, &clips);
    let (clip, timed_out) = next.recover_with_timeout(secs(60));
    assert!(!timed_out, "recovery timed out");
    let clip = clip
        .expect("crashed session recovered")
        .newest()
        .unwrap()
        .to_path_buf();
    is_recovered_clip(&clip, &clips);
    assert_eq!(
        segs(&buffer),
        Vec::<String>::new(),
        "buffer empty after recovery"
    );
    assert!(failures.lock().unwrap().is_empty());
    next.shutdown();
}

/// Kills the child on every exit path, panics included.
struct Victim(Child);

impl Drop for Victim {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// xorshift64*: the soak only needs a spread of kill times, and prints its seed.
struct Rng(u64);

impl Rng {
    fn next_in(&mut self, lo: u64, hi: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        lo + self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % (hi - lo)
    }
}

/// One soak cycle: its own buffer, save folder, soakrecord child and Activity window.
struct Cycle {
    index: usize,
    kill_ms: u64,
}

/// Record in a child, hard-kill it after `kill_ms`, recover, full-decode the clip.
/// `buffer` and `clips` belong to this worker alone; `root` is the child's log root.
fn soak_cycle(c: &Cycle, buffer: &Path, clips: &Path, root: &Path) {
    let (i, kill_ms) = (c.index, c.kill_ms);
    {
        // Each running cycle keeps its own window moving on the captured display.
        let _activity = Activity::start();
        let child = Command::new(env!("CARGO_BIN_EXE_dejavu-probe"))
            .arg("soakrecord")
            .env("DEJAVU_BUFFER_DIR", buffer)
            .env("DEJAVU_SOAK_ROOT", root)
            .spawn()
            .expect("spawn soakrecord");
        let _victim = Victim(child);
        thread::sleep(ms(kill_ms));
    }

    let leftovers = names(buffer)
        .into_iter()
        .filter(|n| n.ends_with(".mp4"))
        .count();
    assert!(
        leftovers > 0,
        "cycle {} left files to recover: the child never wrote anything",
        i + 1
    );

    let (recovery, _) = buffer_over(buffer, clips);
    let (clip, timed_out) = recovery.recover_with_timeout(secs(90));
    assert!(!timed_out, "cycle {}: recovery timed out", i + 1);
    let clip = clip.unwrap_or_else(|| {
        panic!(
            "cycle {} recovered a clip (killed at {} s, {leftovers} files): no clip produced",
            i + 1,
            kill_ms / 1000
        )
    });
    let clip = clip.newest().unwrap().to_path_buf();
    assert!(clip.is_file());
    assert_eq!(
        segs(buffer),
        Vec::<String>::new(),
        "cycle {} buffer clean after recovery",
        i + 1
    );
    recovery.shutdown();

    // Full decode, head to tail: the truncated in-flight segment is stitched LAST,
    // so a broken tail is the likeliest failure. Asserted on duration, not frame
    // count: WGC delivers frames only when pixels change. The floor allows ~2 s of
    // encoder cold start plus the unflushed tail of the in-flight fragment.
    let probe = probe_video(&clip, 500_000).expect("probe recovered clip");
    let duration = probe.duration_100ns as f64 / 1e7;
    let floor = (kill_ms as f64 / 1000.0 - 6.0).max(0.5);
    println!(
        "      cycle {}: killed at {:.1}s, {leftovers} files -> {} KB, {duration:.1}s, {} frames, luma {:.1}",
        i + 1,
        kill_ms as f64 / 1000.0,
        std::fs::metadata(&clip).map_or(0, |m| m.len()) / 1024,
        probe.frames,
        probe.luma
    );
    assert!(
        duration >= floor,
        "cycle {} clip covers the window to the tail: {duration:.1}s decoded of a {:.1}s buffer, floor {floor:.1}s",
        i + 1,
        kill_ms as f64 / 1000.0
    );
    let _ = std::fs::remove_file(&clip);
}

#[test]
#[ignore = "desktop"]
fn soak() {
    // Crash-kill soak: record in a child process, hard-kill it mid-write at a random
    // moment, recover, decode-probe the recovered clip. The automated version of
    // "killing the power mid-write still leaves playable files".
    // `SOAK_PARALLEL` cycles run at once (default 4), each on its own worker with its
    // own buffer, save folder, child log and Activity window; 1 runs them in order.
    let _com = ComGuard::mta();
    if !desktop_ok() {
        return;
    }
    let _activity = Activity::start();
    let env_num = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let cycles = env_num("SOAK_CYCLES", 12);
    let parallel = env_num("SOAK_PARALLEL", 4).clamp(1, cycles.max(1));
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64)
        | 1;
    let mut rand = Rng(seed);
    println!(
        "soak: {cycles} cycles, {parallel} at a time, seed {seed}, capturing {}",
        test_display().unwrap_or_default()
    );

    // First cycle kills a near-empty buffer; one late cycle runs long enough for many
    // segment rotations; the rest land anywhere, including mid-rotation.
    let mut plan: Vec<Cycle> = (0..cycles)
        .map(|i| Cycle {
            index: i,
            kill_ms: if i == 0 {
                3_000
            } else if cycles >= 6 && i == cycles - 1 {
                120_000
            } else {
                rand.next_in(6_000, 40_000)
            },
        })
        .collect();
    if parallel > 1 {
        // Longest first, so the 120 s cycle does not start last and set the wall time.
        plan.sort_by_key(|c| std::cmp::Reverse(c.kill_ms));
    }
    let queue = Mutex::new(plan.into_iter());
    let failed = AtomicBool::new(false);
    let clock = Instant::now();

    let outcomes: Vec<thread::Result<()>> = thread::scope(|s| {
        let workers: Vec<_> = (0..parallel)
            .map(|slot| {
                let (queue, failed) = (&queue, &failed);
                s.spawn(move || {
                    let _com = ComGuard::mta();
                    let (d, buffer, clips) = dirs(&format!("soak-{slot}"));
                    std::fs::create_dir_all(&clips).unwrap();
                    let root = d.join("soakroot");
                    loop {
                        if failed.load(Ordering::SeqCst) {
                            return;
                        }
                        let Some(c) = queue.lock().unwrap().next() else {
                            return;
                        };
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            soak_cycle(&c, &buffer, &clips, &root)
                        }));
                        if let Err(e) = r {
                            failed.store(true, Ordering::SeqCst);
                            std::panic::resume_unwind(e);
                        }
                    }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join()).collect()
    });
    println!("soak: wall {:.1}s", clock.elapsed().as_secs_f64());
    if let Some(Err(e)) = outcomes.into_iter().find(|o| o.is_err()) {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn startup_deletes_part_files_and_nothing_else() {
    let (_guard, buffer, clips) = dirs("parts");
    std::fs::create_dir_all(&clips).unwrap();
    let keep = [
        "game_2026-11-06_230405_emergency.mp4",
        "holiday.part.mp4",
        "notes.txt",
    ];
    for n in keep {
        std::fs::write(clips.join(n), b"x").unwrap();
    }
    for n in [
        "game_2026-11-06_230406_emergency.mp4.part.mp4",
        "game_2026-11-06_230407.mp4.part.mp4",
    ] {
        std::fs::write(clips.join(n), b"x").unwrap();
    }
    assert_eq!(remove_part_files(&clips), 2);
    let mut want: Vec<String> = keep.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(names(&clips), want);

    // Startup recovery runs it on the configured save root, with or without leftovers.
    std::fs::write(
        clips.join("x_2026-11-06_230408_emergency.mp4.part.mp4"),
        b"x",
    )
    .unwrap();
    let (b, _) = buffer_over(&buffer, &clips);
    let (clip, timed_out) = b.recover_with_timeout(secs(30));
    assert_eq!((clip, timed_out), (None, false));
    assert_eq!(names(&clips), want);
    b.shutdown();
}

#[test]
fn mdat_tmp_swept_at_start() {
    let (_guard, buffer, clips) = dirs("shrink-leftovers");
    std::fs::create_dir_all(&clips).unwrap();
    let set_age = |p: &Path, days: u64| {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(SystemTime::now() - secs(days * 24 * 3600))
            .unwrap();
    };
    let tmp = clips.join("x.part.mp4.mdat.tmp");
    std::fs::write(&tmp, b"x").unwrap();
    let old = clips.join("g_2026-10-01_120000.mp4.broken-20261001_120000000.dejavu-broken");
    std::fs::write(&old, b"x").unwrap();
    set_age(&old, 31);
    let young = clips.join("g_2026-11-05_120000.mp4.broken-20261105_120000000.dejavu-broken");
    std::fs::write(&young, b"x").unwrap();
    set_age(&young, 1);
    let keep = [
        "g_2026-11-06_120000.mp4",
        "g_2026-11-06_120000.original.mp4",
    ];
    for n in keep {
        std::fs::write(clips.join(n), b"x").unwrap();
    }

    let (b, _) = buffer_over(&buffer, &clips);
    let (clip, timed_out) = b.recover_with_timeout(secs(30));
    assert_eq!((clip, timed_out), (None, false));
    assert!(!tmp.exists(), "a fresh mdat.tmp goes");
    assert!(!old.exists(), "a 31-day-old broken re-encode goes");
    assert!(young.exists(), "a 1-day-old broken re-encode stays");
    for n in keep {
        assert!(clips.join(n).exists(), "{n}");
    }
    let log = log_text();
    assert!(log.contains(&format!(
        "shrink: removed {}",
        old.file_name().unwrap().to_string_lossy()
    )));
    assert!(log.contains(&format!(
        "shrink: kept a broken re-encode {}",
        young.file_name().unwrap().to_string_lossy()
    )));
    b.shutdown();
}

#[test]
#[ignore = "media"]
fn a_save_killed_mid_write_never_leaves_a_clip() {
    // The emergency save may be cut off by the shutdown watchdog or Windows itself.
    // A child process stitches clips in a loop and is hard-killed while one is being
    // written: what it leaves is either a whole clip or a part file, never a
    // half-written .mp4, and the next start removes the part file.
    let _com = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("killed-save");
    std::fs::create_dir_all(&clips).unwrap();
    let big = FixtureSpec {
        width: 1280,
        height: 720,
        frames: 600,
        ..spec(0, true)
    };
    let inputs: Vec<PathBuf> = (0..4)
        .map(|i| fixture(&buffer, &format!("seg_20260101_12{i:02}00000.mp4"), &big))
        .collect();

    let mut caught = false;
    for attempt in 0..20 {
        let child = Command::new(env!("CARGO_BIN_EXE_dejavu-probe"))
            .arg("partloop")
            .arg(&clips)
            .args(&inputs)
            .spawn()
            .expect("spawn partloop");
        let victim = Victim(child);
        // Kill the moment a part file shows up: the child is mid-write.
        let clock = Instant::now();
        while clock.elapsed() < secs(20) && !names(&clips).iter().any(|n| n.ends_with(".part.mp4"))
        {
            thread::sleep(ms(1));
        }
        thread::sleep(ms(5 * attempt as u64 % 40));
        drop(victim);

        let all: Vec<PathBuf> = names(&clips).into_iter().map(|n| clips.join(n)).collect();
        for clip in all.iter().filter(|p| is_clip(p)) {
            let name = clip.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.ends_with("_emergency.mp4"), "{name}");
            assert!(
                probe_video(clip, 3).is_ok_and(|p| p.frames > 0),
                "every finished name is a whole, playable clip: {name}"
            );
        }
        let parts = all.iter().filter(|p| is_part_file(p)).count();
        if parts > 0 {
            caught = true;
            assert!(all.iter().filter(|p| is_part_file(p)).all(|p| !is_clip(p)));
            assert_eq!(remove_part_files(&clips), parts);
            assert!(!names(&clips).iter().any(|n| n.ends_with(".part.mp4")));
            break;
        }
    }
    assert!(caught, "never killed the child mid-write");
    // The segments the save read are untouched, for recovery.
    assert_eq!(segs(&buffer).len(), inputs.len());
}

// ---- Stage 4: several audio tracks (Task 11). Fixture track `n` carries
// `fixture_track_hz(n)`.

const ROLES: [&str; 3] = ["Mix", "Game", "Discord"];

/// A 2 s fixture with `tracks` AAC tracks; named like `titles` when given (moov-first,
/// as a joined `seg_` is), else unnamed (Media Foundation's `SoundHandler`).
fn tracks_fixture(
    dir: &Path,
    name: &str,
    tracks: u32,
    titles: &[&str],
    fragmented: bool,
) -> PathBuf {
    let p = dir.join(name);
    let s = FixtureSpec {
        fragmented,
        ..spec(60, tracks > 0)
    };
    let extras = FixtureExtras {
        audio_tracks: tracks,
        track_titles: titles.iter().map(|t| t.to_string()).collect(),
        ..Default::default()
    };
    write_fixture_ex(&p, &s, &extras).unwrap();
    p
}

fn audio_names(p: &Path) -> Vec<String> {
    read_track_names(p)
        .unwrap()
        .into_iter()
        .map(|n| n.unwrap_or_default())
        .collect()
}

/// The in-flight pair of a crashed 3-track session: a fragmented video-only `vid_`, an
/// unnamed 3-stream `aud_` and its sidecar.
fn three_track_pair(buffer: &Path, stamp: &str) -> (PathBuf, PathBuf, PathBuf) {
    let vid = fixture(buffer, &format!("vid_{stamp}.mp4"), &spec(60, false));
    let aud = tracks_fixture(buffer, &format!("aud_{stamp}.mp4"), 3, &[], true);
    std::fs::write(tracks_sidecar(&aud), ROLES.join(",")).unwrap();
    (vid, aud, buffer.join(format!("seg_{stamp}.mp4")))
}

fn recovered(buffer: &Path, clips: &Path) -> PathBuf {
    let out = recover(buffer, clips)
        .expect("recovered clip")
        .newest()
        .unwrap()
        .to_path_buf();
    is_recovered_clip(&out, clips);
    out
}

#[test]
#[ignore = "media"]
fn media_recovers_single_track_leftovers() {
    // 1.4 and stage 1 leftovers: one unnamed track everywhere; it becomes the Mix.
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("single-track");
    fixture(&buffer, A, &spec(30, true));
    fixture(&buffer, &format!("vid_{C}.mp4"), &spec(30, false));
    fixture(&buffer, &format!("aud_{C}.mp4"), &spec(30, true));
    let out = recovered(&buffer, &clips);
    assert_eq!(audio_stream_count(&out).unwrap(), 1);
    assert_eq!(audio_names(&out), ["Mix"]);
    assert!(measure_audio_level(&out).unwrap() > 0.005);
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn media_recovers_multi_track_leftovers() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("multi-track");
    tracks_fixture(&buffer, A, 3, &ROLES, false);
    tracks_fixture(&buffer, B, 3, &ROLES, false);
    three_track_pair(&buffer, C);
    let out = recovered(&buffer, &clips);
    assert_eq!(audio_names(&out), ROLES, "never Microphone");
    assert_eq!(frames(&out), 180);
    for k in 0..3 {
        let own = measure_tone_level_stream(&out, k, fixture_track_hz(k as u32)).unwrap();
        assert!(own > 0.1, "stream {k}: {own}");
    }
    assert_eq!(names(&buffer), Vec::<String>::new(), "sidecars go too");
}

#[test]
#[ignore = "media"]
fn media_unpatched_seg_uses_sidecar() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("seg-sidecar");
    let seg = tracks_fixture(&buffer, A, 3, &[], false);
    std::fs::write(tracks_sidecar(&seg), ROLES.join(",")).unwrap();
    let out = recovered(&buffer, &clips);
    assert_eq!(audio_names(&out)[2], "Discord");
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn media_unnamed_streams_are_all_kept() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("unnamed");
    tracks_fixture(&buffer, A, 3, &[], false);
    let out = recovered(&buffer, &clips);
    assert_eq!(audio_names(&out), ["Mix", "Output 2", "Output 3"]);
    assert!(log_text().contains("track roles lost for"));
}

/// True when every multi-stream MP4 in `dir` that a recovery would read (no part
/// files) has its names or a sidecar.
fn roles_never_lost(dir: &Path) -> Result<(), String> {
    for n in names(dir) {
        let p = dir.join(&n);
        if !n.ends_with(".mp4") || is_part_file(&p) {
            continue;
        }
        let count = audio_stream_count(&p).unwrap_or(0);
        if count < 2 {
            continue;
        }
        let named =
            read_track_names(&p).is_ok_and(|v| v.len() == count && v.iter().all(Option::is_some));
        if !named && !tracks_sidecar(&p).is_file() {
            return Err(format!(
                "{n}: {count} streams with neither names nor a sidecar"
            ));
        }
    }
    Ok(())
}

#[test]
#[ignore = "media"]
fn media_crash_between_join_steps_keeps_tracks() {
    let _g = ComGuard::mta();
    for fail_patch in [false, true] {
        for step in 1..=3u8 {
            let (_guard, buffer, clips) = dirs(&format!("join-step-{step}-{fail_patch}"));
            let (vid, aud, seg) = three_track_pair(&buffer, C);
            join_segment_with(
                &vid,
                &aud,
                &seg,
                JoinHook {
                    stop_after: Some(step),
                    fail_patch,
                    ..Default::default()
                },
            );
            println!(
                "step {step}, patch fails {fail_patch}: {:?}",
                names(&buffer)
            );
            roles_never_lost(&buffer).unwrap();
            let out = recovered(&buffer, &clips);
            assert_eq!(
                audio_names(&out),
                ROLES,
                "step {step}, patch fails {fail_patch}"
            );
            assert_eq!(names(&buffer), Vec::<String>::new());
        }
    }
    // A join whose patch fails keeps the roles in seg_<ts>.tracks for good.
    let (_guard, buffer, clips) = dirs("join-unnamed");
    let (vid, aud, seg) = three_track_pair(&buffer, C);
    join_segment_with(
        &vid,
        &aud,
        &seg,
        JoinHook {
            fail_patch: true,
            ..Default::default()
        },
    );
    assert_eq!(
        names(&buffer),
        [format!("seg_{C}.mp4"), format!("seg_{C}.tracks")]
    );
    roles_never_lost(&buffer).unwrap();
    assert_eq!(audio_names(&recovered(&buffer, &clips)), ROLES);
}

fn halves() -> Vec<String> {
    let mut v = vec![
        format!("aud_{C}.mp4"),
        format!("aud_{C}.tracks"),
        format!("seg_{C}.mp4"),
        format!("vid_{C}.mp4"),
    ];
    v.sort();
    v
}

#[test]
#[ignore = "media"]
fn media_join_rename_blocked_keeps_audio() {
    let _g = ComGuard::mta();
    // Another process holds the part open: every rename fails, the link places it.
    let (_guard, buffer, clips) = dirs("join-locked");
    let (vid, aud, seg) = three_track_pair(&buffer, C);
    join_segment_with(
        &vid,
        &aud,
        &seg,
        JoinHook {
            lock_part: true,
            ..Default::default()
        },
    );
    let left = names(&buffer);
    println!("locked part: {left:?}");
    assert!(log_text().contains("segment rename failed:"));
    assert_eq!(audio_names(&seg), ROLES, "the joined file is in place");
    assert_eq!(frames(&seg), 60);
    // The part's own name goes once the holder lets go (here: the startup sweep).
    let part = format!("seg_{C}.mp4.part.mp4");
    assert!(
        left == [format!("seg_{C}.mp4")] || left == [format!("seg_{C}.mp4"), part.clone()],
        "{left:?}"
    );
    assert_eq!(audio_names(&recovered(&buffer, &clips)), ROLES);
    assert_eq!(names(&buffer), Vec::<String>::new());

    // Linking fails too: the halves stay and a silent copy keeps the segment in saves.
    let (_guard, buffer, clips) = dirs("join-locked-nolink");
    let (vid, aud, seg) = three_track_pair(&buffer, C);
    join_segment_with(
        &vid,
        &aud,
        &seg,
        JoinHook {
            lock_part: true,
            fail_link: true,
            ..Default::default()
        },
    );
    let left: Vec<String> = names(&buffer).into_iter().filter(|n| *n != part).collect();
    assert_eq!(left, halves());
    assert_eq!(audio_stream_count(&seg).unwrap(), 0, "silent copy");
    assert_eq!(frames(&seg), 60);
    let out = recovered(&buffer, &clips);
    assert_eq!(audio_names(&out), ROLES, "recovery joins the halves");
    for k in 0..3 {
        let own = measure_tone_level_stream(&out, k, fixture_track_hz(k as u32)).unwrap();
        assert!(own > 0.1, "stream {k}: {own}");
    }
    assert_eq!(names(&buffer), Vec::<String>::new());
}

#[test]
#[ignore = "media"]
fn media_join_unnamed_without_sidecar_keeps_halves() {
    let _g = ComGuard::mta();
    // Neither the names nor seg_<ts>.tracks could be written: the halves keep the roles.
    let (_guard, buffer, clips) = dirs("join-nosidecar");
    let (vid, aud, seg) = three_track_pair(&buffer, C);
    join_segment_with(
        &vid,
        &aud,
        &seg,
        JoinHook {
            fail_patch: true,
            fail_sidecar: true,
            ..Default::default()
        },
    );
    assert_eq!(names(&buffer), halves());
    assert_eq!(
        audio_stream_count(&seg).unwrap(),
        3,
        "the audio is in saves"
    );
    assert!(log_text().contains("; its halves stay for recovery"));
    assert_eq!(audio_names(&recovered(&buffer, &clips)), ROLES);

    // No aud_ sidecar to keep: the unnamed segment is all there is.
    let (_guard, buffer, _) = dirs("join-nosidecar-gone");
    let (vid, aud, seg) = three_track_pair(&buffer, C);
    std::fs::remove_file(tracks_sidecar(&aud)).unwrap();
    join_segment_with(
        &vid,
        &aud,
        &seg,
        JoinHook {
            fail_patch: true,
            ..Default::default()
        },
    );
    assert_eq!(names(&buffer), [format!("seg_{C}.mp4")]);
    assert_eq!(audio_stream_count(&seg).unwrap(), 3);
}

/// `p` with `tail` appended.
fn append(p: &Path, tail: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(p)
        .unwrap()
        .write_all(tail)
        .unwrap();
}

#[test]
#[ignore = "media"]
fn media_torn_patch_tail_recovers() {
    let _g = ComGuard::mta();
    let (_guard, buffer, clips) = dirs("torn-tail");
    let a = tracks_fixture(&buffer, A, 3, &ROLES, false);
    let b = tracks_fixture(&buffer, B, 3, &ROLES, false);
    // A: a patch's new moov cut off half way (its header claims the whole box).
    let bytes = std::fs::read(&a).unwrap();
    let at = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    append(&a, &bytes[at..at + size / 2]);
    // B: zeros where NTFS had extended the file before a power cut.
    append(&b, &vec![0u8; 64 * 1024]);
    let out = recovered(&buffer, &clips);
    assert_eq!(frames(&out), 120);
    assert_eq!(audio_names(&out), ROLES);
    let log = log_text();
    for seg in [A, B] {
        assert!(
            log.contains(&format!("recovery: cut a torn tail off {seg}")),
            "{seg} was repaired"
        );
    }
}

#[test]
#[ignore = "media"]
fn media_orphan_sidecar_is_swept() {
    let (_guard, buffer, clips) = dirs("orphan-sidecar");
    let orphan = buffer.join("aud_20260101_110000000.tracks");
    let stale_part = buffer.join("seg_20260101_110100000.tracks.part");
    let aud = buffer.join("aud_20260101_110200000.mp4");
    std::fs::write(&orphan, "Mix,Game").unwrap();
    std::fs::write(&stale_part, "Mix,Ga").unwrap();
    std::fs::write(&aud, b"an aud_ with no vid_").unwrap();
    std::fs::write(tracks_sidecar(&aud), "Mix,Game").unwrap();
    assert!(recover(&buffer, &clips).is_none());
    assert!(!orphan.exists() && !stale_part.exists());
    assert!(
        aud.exists() && tracks_sidecar(&aud).exists(),
        "a sidecar stays while its aud_ does"
    );
}
