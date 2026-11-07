//! The media worker process. CPU and GPU heavy: take the GPU lock and run with
//! `cargo test -p dejavu-win --test worker --profile test-release --locked -- --ignored --test-threads=1`.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use dejavu_core::job_proto::{Event, Phase, Request, VerdictWire};
use dejavu_core::size_policy::encode_threads;
use dejavu_win::testutil::write_detail_fixture;
use dejavu_win::worker::WorkerHandle;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    IDLE_PRIORITY_CLASS, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

const PROBE: &str = env!("CARGO_BIN_EXE_dejavu-probe");
const FPS: u32 = 60;
const SECS: u32 = 6;
/// Generous: a 720p60 six-second shrink plus verify takes seconds in release.
const JOB_TIMEOUT: Duration = Duration::from_secs(600);

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-worker-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn fixture(d: &Path) -> (PathBuf, PathBuf) {
    let src = d.join("src.mp4");
    write_detail_fixture(&src, 1280, 720, FPS, SECS, 1).unwrap();
    (src, d.join("src.mp4.part"))
}

fn threads() -> u32 {
    encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32))
}

fn shrink_req(src: &Path, part: &Path) -> Request {
    Request::Shrink {
        src: src.into(),
        part: part.into(),
        threads: threads(),
        min_free_bytes: 0,
    }
}

fn spawn(req: &Request) -> (WorkerHandle, Receiver<Event>) {
    let (tx, rx) = channel();
    let w = WorkerHandle::spawn(
        Path::new(PROBE),
        &["worker"],
        req,
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    (w, rx)
}

fn next(rx: &Receiver<Event>) -> Event {
    let e = rx
        .recv_timeout(JOB_TIMEOUT)
        .expect("no event from the worker");
    if !matches!(e, Event::Progress { .. }) {
        println!("event: {e:?}");
    }
    e
}

/// Events up to and including the first final one.
fn until_final(rx: &Receiver<Event>) -> (Vec<Event>, Event) {
    let mut seen = Vec::new();
    loop {
        let e = next(rx);
        if e.is_final() {
            return (seen, e);
        }
        seen.push(e);
    }
}

/// The first event that matches `f`, failing on a final event first.
fn until(rx: &Receiver<Event>, f: impl Fn(&Event) -> bool) -> Event {
    loop {
        let e = next(rx);
        if f(&e) {
            return e;
        }
        assert!(!e.is_final(), "the job ended first: {e:?}");
    }
}

fn gone(pid: u32) -> bool {
    // SAFETY: a handle we open and close here.
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Err(_) => true,
            Ok(h) => {
                let done = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(h);
                done
            }
        }
    }
}

fn gone_within(pid: u32, t: Duration) -> bool {
    let start = Instant::now();
    loop {
        if gone(pid) {
            return true;
        }
        if start.elapsed() > t {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn files(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Runs a shrink to the end and returns its verdict.
fn run_to_shrunk(src: &Path, part: &Path) -> (Vec<Event>, VerdictWire, u8) {
    let (w, rx) = spawn(&shrink_req(src, part));
    let (seen, fin) = until_final(&rx);
    let Event::Shrunk { verdict, crf } = fin else {
        panic!("expected Shrunk, got {fin:?}");
    };
    assert_eq!(
        w.wait(Duration::from_secs(10)),
        Some(0),
        "worker did not exit 0"
    );
    (seen, verdict, crf)
}

#[test]
#[ignore = "media"]
fn worker_shrinks_a_fixture() {
    let d = dir("shrink");
    let (src, part) = fixture(&d);
    let (seen, verdict, crf) = run_to_shrunk(&src, &part);

    assert!(
        matches!(&seen[0], Event::Started { svt, .. } if !svt.is_empty()),
        "{:?}",
        seen[0]
    );
    let progress: Vec<(Phase, u32, u32)> = seen
        .iter()
        .filter_map(|e| match e {
            Event::Progress { phase, done, total } => Some((*phase, *done, *total)),
            _ => None,
        })
        .collect();
    let first_verify = progress
        .iter()
        .position(|p| p.0 == Phase::Verify)
        .expect("no verify progress");
    assert!(first_verify > 0, "no encode progress before verify");
    assert!(
        progress[first_verify..]
            .iter()
            .all(|p| p.0 == Phase::Verify),
        "encode progress after verify started"
    );
    let pct: Vec<u8> = progress
        .iter()
        .map(|p| dejavu_core::job_proto::percent(p.0, p.1, p.2))
        .collect();
    assert!(
        pct.windows(2).all(|w| w[0] <= w[1]),
        "progress fell: {pct:?}"
    );
    assert!(pct.iter().all(|p| *p < 100));

    assert_eq!(crf, 32);
    assert_eq!(verdict.frames, FPS * SECS);
    assert_eq!(verdict.audio_tracks, 1);
    assert!(verdict.vmaf_min >= 95.0 - 0.1, "{verdict:?}");
    assert!(verdict.out_bytes < verdict.src_bytes);
    assert_eq!(std::fs::metadata(&part).unwrap().len(), verdict.out_bytes);

    // The part file the worker left verifies again here.
    let _com = dejavu_win::com::ComGuard::mta();
    let v = dejavu_win::verify::check_shrink(
        &src,
        &part,
        &dejavu_win::transcode::Control::default(),
        &mut |_, _| {},
    );
    assert!(v.ok, "{v:?}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn kill_leaves_no_process() {
    let d = dir("kill");
    let (src, part) = fixture(&d);
    let (w, rx) = spawn(&shrink_req(&src, &part));
    until(&rx, |e| matches!(e, Event::Progress { .. }));
    let pid = w.pid();
    let t = Instant::now();
    w.kill();
    assert!(
        gone_within(pid, Duration::from_millis(200)),
        "worker still running"
    );
    println!("killed in {:?}", t.elapsed());
    drop(w);
    // The parent deletes the part (Task 13); nothing else may be left.
    let _ = std::fs::remove_file(&part);
    assert_eq!(files(&d), vec!["src.mp4".to_string()]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn kill_while_suspended() {
    let d = dir("killsusp");
    let (src, part) = fixture(&d);
    let (w, rx) = spawn(&shrink_req(&src, &part));
    until(&rx, |e| matches!(e, Event::Progress { .. }));
    w.suspend().unwrap();
    let pid = w.pid();
    w.kill();
    assert!(
        gone_within(pid, Duration::from_millis(200)),
        "suspended worker survived kill"
    );
    drop(w);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn parent_death_kills_worker() {
    let d = dir("parent");
    let (src, part) = fixture(&d);
    let mut parent = Command::new(PROBE)
        .args(["parent", PROBE])
        .arg(&src)
        .arg(&part)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(parent.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid: u32 = line
        .trim()
        .strip_prefix("worker pid ")
        .unwrap_or_else(|| panic!("bad line {line:?}"))
        .parse()
        .unwrap();
    let status = parent.wait().unwrap();
    assert!(status.success(), "{status:?}");
    assert!(
        gone_within(pid, Duration::from_secs(1)),
        "worker {pid} outlived its parent"
    );
    let _ = std::fs::remove_file(&part);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn pause_resume() {
    let d = dir("pause");
    let (src, part) = fixture(&d);
    let (_, plain, plain_crf) = run_to_shrunk(&src, &part);
    std::fs::remove_file(&part).unwrap();

    let (w, rx) = spawn(&shrink_req(&src, &part));
    until(&rx, |e| matches!(e, Event::Progress { .. }));
    w.suspend().unwrap();
    // Drain what was in flight, then expect silence.
    std::thread::sleep(Duration::from_millis(100));
    while rx.try_recv().is_ok() {}
    let quiet = rx.recv_timeout(Duration::from_millis(1500));
    assert!(quiet.is_err(), "event while suspended: {quiet:?}");
    w.resume().unwrap();
    let (_, fin) = until_final(&rx);
    let Event::Shrunk { verdict, crf } = fin else {
        panic!("expected Shrunk, got {fin:?}");
    };
    assert_eq!(crf, plain_crf);
    assert_eq!(verdict, plain, "a paused run gave a different verdict");
    assert_eq!(w.wait(Duration::from_secs(10)), Some(0));
    drop(w);
    let _ = std::fs::remove_dir_all(&d);
}

fn cpu_growth_while_suspended(w: &WorkerHandle) -> u64 {
    w.suspend().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let a = w.cpu_time_100ns();
    std::thread::sleep(Duration::from_secs(1));
    let b = w.cpu_time_100ns();
    w.resume().unwrap();
    b - a
}

#[test]
#[ignore = "media"]
fn pause_stops_cpu() {
    let d = dir("cpu");
    let (src, part) = fixture(&d);
    let (w, rx) = spawn(&shrink_req(&src, &part));
    until(
        &rx,
        |e| matches!(e, Event::Progress { phase: Phase::Encode, done, .. } if *done > 0),
    );
    let enc = cpu_growth_while_suspended(&w);
    println!("encode: cpu grew {} ms while suspended", enc / 10_000);
    // Scoring starts once the full decode of the output is done.
    let frames = FPS * SECS;
    until(
        &rx,
        |e| matches!(e, Event::Progress { phase: Phase::Verify, done, .. } if *done >= frames),
    );
    let score = cpu_growth_while_suspended(&w);
    println!(
        "verify scoring: cpu grew {} ms while suspended",
        score / 10_000
    );
    assert!(enc <= 200_000, "encode: {enc} x 100 ns");
    assert!(score <= 200_000, "scoring: {score} x 100 ns");
    let (_, fin) = until_final(&rx);
    assert!(matches!(fin, Event::Shrunk { .. }), "{fin:?}");
    drop(w);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn priority_is_idle() {
    let d = dir("prio");
    let (src, part) = fixture(&d);
    let (w, rx) = spawn(&shrink_req(&src, &part));
    // Priorities are lowered before Started. Memory priority 2 (low), not 1: 1 is what
    // background mode sets, and background mode caps the working set at about 32 MB.
    until(&rx, |e| matches!(e, Event::Started { .. }));
    assert_eq!(w.priority_class(), IDLE_PRIORITY_CLASS.0);
    let mem = w.memory_priority();
    println!("shrink memory priority {mem:?}");
    assert_eq!(
        mem,
        Some(2),
        "shrink worker memory priority is not MEMORY_PRIORITY_LOW"
    );
    let pid = w.pid();
    drop(w);
    assert!(gone_within(pid, Duration::from_millis(200)));
    let _ = std::fs::remove_dir_all(&d);
}

/// Every worker thread (the job thread, SVT-AV1's pool, Media Foundation's work queues
/// and decoder threads, the VMAF threads) keeps an idle-class base priority, during the
/// encode and during verify: none was raised by MMCSS (`MFRegisterPlatformWithMMCSS` is
/// never called) or by a library's own `SetThreadPriority` above `HIGHEST`.
#[test]
#[ignore = "media"]
fn threads_stay_idle() {
    let d = dir("threads");
    let (src, part) = fixture(&d);
    let (w, rx) = spawn(&shrink_req(&src, &part));
    let dump = |when: &str| {
        let t = w.thread_base_priorities();
        let mut hist = std::collections::BTreeMap::<i32, u32>::new();
        for (_, p) in &t {
            *hist.entry(*p).or_default() += 1;
        }
        println!(
            "THREADS {when}: {} threads, base priority -> count {hist:?}",
            t.len()
        );
        assert!(!t.is_empty(), "{when}: no threads");
        let high: Vec<_> = t.iter().filter(|(_, p)| *p > 6).collect();
        assert!(
            high.is_empty(),
            "{when}: threads above idle class: {high:?}"
        );
    };
    until(
        &rx,
        |e| matches!(e, Event::Progress { phase: Phase::Encode, done, .. } if *done >= 30),
    );
    dump("encode");
    until(
        &rx,
        |e| matches!(e, Event::Progress { phase: Phase::Verify, done, .. } if *done > 0),
    );
    dump("verify");
    let (_, fin) = until_final(&rx);
    assert!(matches!(fin, Event::Shrunk { .. }), "{fin:?}");
    drop(w);
    let _ = std::fs::remove_dir_all(&d);
}

/// The shrink worker's decode device: `SetGPUThreadPriority(-7)` is accepted and reads
/// back as -7.
#[test]
#[ignore = "media"]
fn gpu_priority_lowers() {
    let gpu = dejavu_win::engine::device::GpuDevice::create().expect("a GPU device");
    assert_eq!(dejavu_win::io_priority::gpu_priority(&gpu.device), Some(0));
    dejavu_win::io_priority::set_gpu_low(&gpu.device).expect("SetGPUThreadPriority");
    assert_eq!(
        dejavu_win::io_priority::gpu_priority(&gpu.device),
        Some(dejavu_win::io_priority::GPU_PRIORITY_LOW)
    );
}
