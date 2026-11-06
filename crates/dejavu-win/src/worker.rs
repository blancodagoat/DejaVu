//! The media worker: a child process (`DejaVu.exe --media-worker`) that runs one shrink or
//! export job, and the app side handle that starts, pauses and kills it.
//!
//! The worker reads `job_proto::Request` lines on stdin and writes `job_proto::Event`
//! lines on stdout. It never takes the single-instance mutex, never logs to `log.txt`,
//! never creates a window and never touches config. It opens the source read-only and
//! writes only its own part file, so suspending or killing it at any instruction is safe.
//!
//! The handle owns a kill-on-close job object: when DejaVu dies for any reason, the
//! worker dies with it.

use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dejavu_core::job_proto::{Event, Phase, Request, VerdictWire, decode_line, encode_line};
use dejavu_core::log;
use dejavu_core::size_policy::{SHRINK_CRF_LADDER, SHRINK_MIN_SAVING};
use windows::Win32::Foundation::{FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED, GetCurrentProcess,
    GetExitCodeProcess, GetPriorityClass, GetProcessInformation, GetProcessTimes,
    IDLE_PRIORITY_CLASS, MEMORY_PRIORITY_INFORMATION, OpenThread, PROCESS_MODE_BACKGROUND_BEGIN,
    ProcessMemoryPriority, ResumeThread, SetPriorityClass, SuspendThread, THREAD_SUSPEND_RESUME,
    TerminateProcess, WaitForSingleObject,
};

use crate::com::{self, ComGuard};
use crate::transcode::{Control, shrink_encode};
use crate::verify::{Verdict, check_shrink};

/// How long `kill` waits for the process to be gone.
const KILL_WAIT: Duration = Duration::from_millis(100);
/// How long the event reader waits for an exit code after EOF.
const EXIT_CODE_WAIT: Duration = Duration::from_secs(2);
/// Suspend passes until no new thread shows up; SVT starts its threads early, so a
/// handful is plenty.
const MAX_SUSPEND_PASSES: usize = 32;
const STILL_ACTIVE: u32 = 259;

/// Whether a shrink enters `PROCESS_MODE_BACKGROUND_BEGIN`; on unless a measurement turns it off.
static BACKGROUND_MODE: AtomicBool = AtomicBool::new(true);

/// Measurement hook (`dejavu-probe worker` under `shrinkstat --foreground`): a shrink keeps
/// idle priority but skips background mode, whose working-set cap (about 32 MB) makes SVT-AV1
/// page-fault millions of times a second. Inert unless called; the app never calls it.
#[doc(hidden)]
pub fn set_background_mode(on: bool) {
    BACKGROUND_MODE.store(on, Ordering::SeqCst);
}

impl From<&Verdict> for VerdictWire {
    fn from(v: &Verdict) -> VerdictWire {
        let min = v.vmaf_windows.iter().copied().fold(f64::INFINITY, f64::min);
        VerdictWire {
            frames: v.frames,
            duration_100ns: v.duration_100ns,
            audio_tracks: v.audio_tracks,
            vmaf_windows: v.vmaf_windows.clone(),
            vmaf_min: if min.is_finite() { min } else { 0.0 },
            vmaf_mean: v.vmaf_mean,
            out_bytes: v.out_bytes,
            src_bytes: v.src_bytes,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Worker side
// ---------------------------------------------------------------------------------------

/// Writes event lines; a broken pipe (the app is gone) cancels the job.
struct Out<W: Write> {
    w: W,
    broken: bool,
    cancel: Arc<AtomicBool>,
}

impl<W: Write> Out<W> {
    fn emit(&mut self, ev: &Event) {
        if self.broken {
            return;
        }
        let mut line = encode_line(ev);
        line.push('\n');
        if self.w.write_all(line.as_bytes()).is_err() || self.w.flush().is_err() {
            self.broken = true;
            self.cancel.store(true, Ordering::SeqCst);
        }
    }

    fn log(&mut self, msg: String) {
        self.emit(&Event::Log { msg });
    }
}

/// Runs one job read from `input`'s first line, writing events to `output`, and returns
/// the exit code: 0 after `Shrunk`, `Rejected` or `Exported`, 1 after `Failed`, 2 for a
/// first line that is not a job.
pub fn serve(mut input: impl BufRead + Send + 'static, output: impl Write) -> i32 {
    let ctl = Control::default();
    let mut out = Out {
        w: output,
        broken: false,
        cancel: ctl.cancel.clone(),
    };
    let mut first = String::new();
    let req = match input.read_line(&mut first) {
        Ok(n) if n > 0 => decode_line::<Request>(&first),
        _ => None,
    };
    let (req, min_free) = match req {
        Some(r @ Request::Shrink { min_free_bytes, .. }) => (r, min_free_bytes),
        Some(r @ Request::Export { .. }) => (r, 0),
        _ => {
            out.emit(&Event::Failed {
                reason: "bad request".into(),
            });
            return 2;
        }
    };
    if matches!(req, Request::Shrink { .. }) {
        // Lower I/O and memory priority as well as CPU. An export stays in normal mode.
        // SAFETY: the pseudo handle of this process is always valid.
        if BACKGROUND_MODE.load(Ordering::SeqCst)
            && let Err(e) =
                unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) }
        {
            out.log(format!("background mode: {e}"));
        }
        // Entering background mode reports the class as normal again; set idle back
        // (background mode stays on until PROCESS_MODE_BACKGROUND_END).
        // SAFETY: as above.
        if let Err(e) = unsafe { SetPriorityClass(GetCurrentProcess(), IDLE_PRIORITY_CLASS) } {
            out.log(format!("idle priority: {e}"));
        }
    }
    let ctl = Control {
        min_free_bytes: min_free,
        ..ctl
    };

    let (cancel, paused) = (ctl.cancel.clone(), ctl.paused.clone());
    com::spawn_mta("DejaVu worker input", move || {
        let mut line = String::new();
        loop {
            line.clear();
            match input.read_line(&mut line) {
                Ok(n) if n > 0 => match decode_line::<Request>(&line) {
                    Some(Request::Pause) => paused.store(true, Ordering::SeqCst),
                    Some(Request::Resume) => paused.store(false, Ordering::SeqCst),
                    Some(Request::Cancel) => cancel.store(true, Ordering::SeqCst),
                    _ => {}
                },
                // The app closed our stdin: nobody is left to want the result.
                _ => {
                    cancel.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    });

    out.emit(&Event::Started {
        pid: std::process::id(),
        svt: crate::svt::version(),
    });

    let _com = ComGuard::mta();
    let fin = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &req {
        Request::Shrink {
            src, part, threads, ..
        } => shrink_job(src, part, *threads, &ctl, &mut out),
        Request::Export { src, part, threads } => export_job(src, part, *threads, &ctl, &mut out),
        _ => Event::Failed {
            reason: "bad request".into(),
        },
    }))
    .unwrap_or_else(|p| Event::Failed {
        reason: format!("worker panicked: {}", dejavu_core::panic::payload_text(&*p)),
    });
    let code = if matches!(fin, Event::Failed { .. }) {
        1
    } else {
        0
    };
    out.emit(&fin);
    code
}

/// The CRF ladder: a quality miss tries the next CRF, a size miss stops at once (a lower
/// CRF only grows the file), the first pass is `Shrunk`. Every attempt's part file is
/// gone before the next.
fn shrink_job<W: Write>(
    src: &Path,
    part: &Path,
    threads: u32,
    ctl: &Control,
    out: &mut Out<W>,
) -> Event {
    let src_bytes = match std::fs::metadata(src) {
        Ok(m) => m.len(),
        Err(e) => {
            return Event::Failed {
                reason: format!("open source: {e}"),
            };
        }
    };
    let max_bytes = (src_bytes as f64 * (1.0 - SHRINK_MIN_SAVING)) as u64;
    let mut tried = Vec::new();
    let mut last = String::new();
    for crf in SHRINK_CRF_LADDER {
        tried.push(crf);
        let enc = shrink_encode(
            src,
            part,
            crf,
            threads,
            max_bytes,
            ctl,
            &mut |done, total| {
                out.emit(&Event::Progress {
                    phase: Phase::Encode,
                    done,
                    total,
                })
            },
        );
        let stats = match enc {
            Ok(s) => s,
            Err(e) if e.starts_with("too big") => {
                return Event::Rejected {
                    reason: e,
                    crf_tried: tried,
                };
            }
            // Low disk space is not an attempt; cancel and the rest are failures.
            Err(reason) => return Event::Failed { reason },
        };
        out.log(format!(
            "crf {crf}: {} frames, {} of {src_bytes} bytes in {} ms",
            stats.frames, stats.bytes, stats.encode_ms
        ));
        let v = check_shrink(src, part, ctl, &mut |done, total| {
            out.emit(&Event::Progress {
                phase: Phase::Verify,
                done,
                total,
            })
        });
        if v.ok {
            return Event::Shrunk {
                verdict: VerdictWire::from(&v),
                crf,
            };
        }
        let _ = std::fs::remove_file(part);
        let reason = v.reason.unwrap_or_else(|| "verify failed".into());
        out.log(format!("crf {crf}: rejected: {reason}"));
        if reason == "cancelled" {
            return Event::Failed { reason };
        }
        if !reason.starts_with("quality") {
            // A size miss, or a structural fault a lower CRF would repeat.
            return Event::Rejected {
                reason,
                crf_tried: tried,
            };
        }
        last = reason;
    }
    Event::Rejected {
        reason: last,
        crf_tried: tried,
    }
}

/// One export: `export::run`, its progress as `Encode` events out of
/// `export::PROGRESS_UNITS`, and `Exported` with the part it wrote.
fn export_job<W: Write>(
    src: &Path,
    part: &Path,
    threads: u32,
    ctl: &Control,
    out: &mut Out<W>,
) -> Event {
    let r = crate::export::run(src, part, threads, ctl, &mut |done, total| {
        out.emit(&Event::Progress {
            phase: Phase::Encode,
            done,
            total,
        })
    });
    match r {
        Ok(r) => Event::Exported {
            out: r.out,
            bytes: r.bytes,
            width: r.rung.width,
            height: r.rung.height,
            fps: r.rung.fps,
            vmaf_mean: r.vmaf_mean,
            attempts: r.attempts,
        },
        Err(reason) => Event::Failed { reason },
    }
}

// ---------------------------------------------------------------------------------------
// App side
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Shrink: idle priority, and the worker enters background mode.
    Idle,
    /// Export: below normal, never paused.
    BelowNormal,
}

/// A running worker. Dropping it kills the worker.
pub struct WorkerHandle {
    pid: u32,
    priority: Priority,
    process: Arc<OwnedHandle>,
    job: OwnedHandle,
    stdin: Mutex<Option<ChildStdin>>,
    /// The threads `suspend` holds, resumed once each by `resume`.
    suspended: Mutex<Vec<OwnedHandle>>,
    suspending: AtomicBool,
}

fn h(o: &OwnedHandle) -> HANDLE {
    HANDLE(o.as_raw_handle())
}

/// Every thread of `pid` in one Toolhelp pass.
fn thread_ids(pid: u32) -> Vec<u32> {
    let mut ids = Vec::new();
    // SAFETY: the snapshot handle is owned and closed by `OwnedHandle`; `THREADENTRY32`
    // is plain data with `dwSize` set as the API requires.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else {
            return ids;
        };
        let snap = OwnedHandle::from_raw_handle(snap.0);
        let mut te = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut ok = Thread32First(h(&snap), &mut te).is_ok();
        while ok {
            if te.th32OwnerProcessID == pid {
                ids.push(te.th32ThreadID);
            }
            ok = Thread32Next(h(&snap), &mut te).is_ok();
        }
    }
    ids
}

fn open_thread(tid: u32) -> Option<OwnedHandle> {
    // SAFETY: a successful `OpenThread` returns a handle we now own.
    unsafe {
        OpenThread(THREAD_SUSPEND_RESUME, false, tid)
            .ok()
            .map(|t| OwnedHandle::from_raw_handle(t.0))
    }
}

fn wait_exit(process: &OwnedHandle, t: Duration) -> Option<i32> {
    let ms = u32::try_from(t.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: `process` is a live process handle owned by the caller.
    unsafe {
        if WaitForSingleObject(h(process), ms) != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        GetExitCodeProcess(h(process), &mut code).ok()?;
        Some(code as i32)
    }
}

impl WorkerHandle {
    /// Starts `exe args…` suspended at `priority` with no window, puts it in a fresh
    /// kill-on-close job, resumes it, sends `req` and starts the event reader, which
    /// calls `on_event` on its own thread with no lock held. An EOF without a final event
    /// becomes `Failed { reason: "worker exited (code {c})" }`.
    pub fn spawn(
        exe: &Path,
        args: &[&str],
        priority: Priority,
        req: &Request,
        on_event: Box<dyn Fn(Event) + Send>,
    ) -> Result<WorkerHandle, String> {
        let class = match priority {
            Priority::Idle => IDLE_PRIORITY_CLASS,
            Priority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        };
        let (reader, writer) = std::io::pipe().map_err(|e| format!("pipe: {e}"))?;
        let err_writer = writer.try_clone().map_err(|e| format!("pipe: {e}"))?;
        let mut child = {
            // The command holds the write ends; it is dropped right after the spawn so
            // the reader sees EOF when the worker exits.
            let mut cmd = Command::new(exe);
            cmd.args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(writer))
                .stderr(Stdio::from(err_writer))
                .creation_flags((CREATE_SUSPENDED | CREATE_NO_WINDOW | class).0);
            cmd.spawn()
                .map_err(|e| format!("spawn {}: {e}", exe.display()))?
        };
        let pid = child.id();
        let stdin = child.stdin.take();
        let process = Arc::new(OwnedHandle::from(child));

        let fail = |what: &str, e: windows::core::Error| {
            // SAFETY: `process` is the live handle of the child we just created.
            unsafe {
                let _ = TerminateProcess(h(&process), 1);
            }
            format!("{what}: {e}")
        };
        // SAFETY: plain job object calls on handles we own; the limit struct is plain
        // data passed with its own size.
        let job = unsafe {
            let job = CreateJobObjectW(None, None).map_err(|e| fail("job", e))?;
            let job = OwnedHandle::from_raw_handle(job.0);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            SetInformationJobObject(
                h(&job),
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .map_err(|e| fail("job limits", e))?;
            AssignProcessToJobObject(h(&job), h(&process)).map_err(|e| fail("job assign", e))?;
            job
        };

        let worker = WorkerHandle {
            pid,
            priority,
            process: process.clone(),
            job,
            stdin: Mutex::new(stdin),
            suspended: Mutex::new(Vec::new()),
            suspending: AtomicBool::new(false),
        };
        // A process created suspended has exactly its main thread.
        let mut resumed = false;
        for tid in thread_ids(pid) {
            if let Some(t) = open_thread(tid) {
                // SAFETY: `t` is a thread handle with THREAD_SUSPEND_RESUME.
                resumed |= unsafe { ResumeThread(h(&t)) } != u32::MAX;
            }
        }
        if !resumed {
            return Err("could not resume the worker".into());
        }
        if !worker.write_line(req) {
            return Err("could not send the job".into());
        }

        let proc_ev = process;
        com::spawn_mta("DejaVu worker events", move || {
            read_events(BufReader::new(reader), &proc_ev, on_event)
        });
        Ok(worker)
    }

    fn write_line(&self, r: &Request) -> bool {
        let mut line = encode_line(r);
        line.push('\n');
        let mut g = com::lock(&self.stdin);
        match g.as_mut() {
            Some(s) => s
                .write_all(line.as_bytes())
                .and_then(|()| s.flush())
                .is_ok(),
            None => false,
        }
    }

    /// Sends a control line. A gone worker is not an error.
    pub fn send(&self, r: &Request) {
        let _ = self.write_line(r);
    }

    /// The hard pause: sends `Pause`, then suspends every thread of the worker, repeating
    /// the snapshot until a pass finds no new thread. Refused for an export worker.
    pub fn suspend(&self) -> Result<(), String> {
        if self.priority == Priority::BelowNormal {
            return Err("an export is never paused".into());
        }
        if self.suspending.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.send(&Request::Pause);
        let mut held: Vec<(u32, OwnedHandle)> = Vec::new();
        for _ in 0..MAX_SUSPEND_PASSES {
            let mut new = 0;
            for tid in thread_ids(self.pid) {
                if held.iter().any(|(t, _)| *t == tid) {
                    continue;
                }
                let Some(t) = open_thread(tid) else { continue };
                // SAFETY: `t` is a thread handle with THREAD_SUSPEND_RESUME.
                if unsafe { SuspendThread(h(&t)) } != u32::MAX {
                    held.push((tid, t));
                    new += 1;
                }
            }
            if new == 0 {
                break;
            }
        }
        com::lock(&self.suspended).extend(held.into_iter().map(|(_, t)| t));
        Ok(())
    }

    /// Resumes every thread `suspend` holds, once, then sends `Resume`.
    pub fn resume(&self) -> Result<(), String> {
        let held = std::mem::take(&mut *com::lock(&self.suspended));
        for t in &held {
            // SAFETY: `t` is a thread handle with THREAD_SUSPEND_RESUME.
            unsafe { ResumeThread(h(t)) };
        }
        drop(held);
        self.suspending.store(false, Ordering::SeqCst);
        self.send(&Request::Resume);
        Ok(())
    }

    /// Kernel plus user CPU time of the worker, in 100 ns units.
    pub fn cpu_time_100ns(&self) -> u64 {
        let ft = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        let (mut c, mut e, mut k, mut u) = Default::default();
        // SAFETY: a live process handle and four out-params.
        match unsafe { GetProcessTimes(h(&self.process), &mut c, &mut e, &mut k, &mut u) } {
            Ok(()) => ft(k) + ft(u),
            Err(_) => 0,
        }
    }

    /// `TerminateJobObject`, then waits at most 100 ms for the process to be gone. Works
    /// on a suspended worker.
    pub fn kill(&self) {
        // SAFETY: the job handle is owned by `self`.
        unsafe {
            let _ = TerminateJobObject(h(&self.job), 1);
        }
        let _ = wait_exit(&self.process, KILL_WAIT);
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The exit code once the worker has exited within `t`.
    pub fn wait(&self, t: Duration) -> Option<i32> {
        wait_exit(&self.process, t)
    }

    /// `GetPriorityClass` of the worker, for tests.
    #[doc(hidden)]
    pub fn priority_class(&self) -> u32 {
        // SAFETY: a live process handle.
        unsafe { GetPriorityClass(h(&self.process)) }
    }

    /// The worker's memory priority (1 = very low, which background mode sets; 5 =
    /// normal), for tests.
    #[doc(hidden)]
    pub fn memory_priority(&self) -> Option<u32> {
        let mut info = MEMORY_PRIORITY_INFORMATION::default();
        // SAFETY: a live process handle and an out-param of the class's own size.
        unsafe {
            GetProcessInformation(
                h(&self.process),
                ProcessMemoryPriority,
                &mut info as *mut _ as *mut _,
                size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            )
            .ok()?;
        }
        Some(info.MemoryPriority.0)
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.kill();
    }
}

fn read_events(mut r: impl BufRead, process: &OwnedHandle, on_event: Box<dyn Fn(Event) + Send>) {
    let mut done = false;
    let mut warned = false;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match decode_line::<Event>(line) {
            Some(ev) => {
                if let Event::Log { msg } = &ev {
                    log::write(&format!("worker: {msg}"));
                }
                done |= ev.is_final();
                on_event(ev);
            }
            None if !warned => {
                warned = true;
                let cut: String = line.chars().take(200).collect();
                log::write(&format!("worker: unreadable line: {cut}"));
            }
            None => {}
        }
    }
    if !done {
        let code = wait_exit(process, EXIT_CODE_WAIT).unwrap_or(STILL_ACTIVE as i32);
        on_event(Event::Failed {
            reason: format!("worker exited (code {code})"),
        });
    }
}
