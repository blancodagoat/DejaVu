//! Probe modes for the stage 4b per-app audio tests and spikes.
//!
//! `apps blip <hz> <on_ms> <gap_ms>`: a session that plays, goes silent and plays again.
//! It renders a sine (`TONE_PEAK_DUAL`) through shared-mode WASAPI on the default output
//! for `on_ms`, stops and releases the stream for `gap_ms`, then plays `on_ms` again
//! (each at most 3000 ms). It prints `playing` once, when the first stream runs.
//!
//! `apps trees`: spike S7, one process snapshot plus every render endpoint's audio
//! sessions, with the raw `GetProcessId` result, so a session that is not one process
//! (`AUDCLNT_S_NO_SINGLE_PROCESS`) or belongs to the system sounds is visible.
//! `apps orphan`: spike S7 step 2, does include process loopback on a parent still hear
//! a grandchild whose own parent has already exited.
//! `apps level <pid> <include|exclude> [s]` measures one capture; `apps fixture <mp4>` writes a clip.
//! `apps spawn-child --orphan` and `apps tone-child <ms>` are its helpers.
//! `apps spawn-child <exe> <args..> [-- <exe> <args..>]..`: an app with child processes.
//! It starts every command as its own child (`self` for this executable), waits for each
//! one's first line, prints `ready <pid> <pid>..` and stays alive for up to 60 s. The
//! children sit in a kill-on-close job, so they end with this process however it ends.
//! `apps sum <n> [runs <r>] [out <dir>]`: spike S1, n include captures placed against
//! one QPC origin, each with its measured lag against the endpoint capture taken off,
//! and summed, beside the exclude route and the endpoint capture.
//! `apps prove`: the S1 measuring tools read known shifts of a real capture.
//! `apps member <k>` is their helper: one member's sweep and tone.
//! `apps includes <n> [secs <s>]`: spike S3, n include captures held for `s` seconds
//! (default 600), 8 at a time activated in parallel, read together; prints activation
//! and read times, the probe's and the audio engine's CPU share, handle, thread and
//! private byte growth and a verdict.
//! `apps rotate <n> [count <c>] [mode capture|threads|serial|raw|leak]`: spike S3, `c` (default
//! 1000) rounds of opening n include captures and closing them, with the same growth readings
//! and the slope of private bytes per activation; the modes split where growth comes from.
//! `apps routed [device <id>] [runs <r>]`: spike S8, an app that plays on a render endpoint
//! that is not the default (SteelSeries Sonar's Chat endpoint unless `device` names one),
//! captured by include. Per run it reads the include capture against the loopback of that
//! endpoint and prints the onset difference, raw, with the default stamp lag taken off and
//! calibrated on the sweep, and a verdict. `apps member <k> device <id>` is its helper.
//! `apps hold <ms>` is their helper: a silent stream for `ms` that plays one burst for
//! each line on its stdin and ends when stdin closes.

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use dejavu_win::audio::{AudioLoopback, output_devices};
use dejavu_win::com::ComGuard;
use dejavu_win::{mf, native, testutil};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::core::{HRESULT, Interface, Result};

/// `AUDCLNT_S_NO_SINGLE_PROCESS`: the session spans several processes.
const NO_SINGLE_PROCESS: i32 = 0x0889_000D;

type Rows = [(u32, u32, String)];

/// Handles this module's probe commands; `args[0]` is the mode word (`apps`).
pub fn run(args: &[String]) -> ExitCode {
    let args = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("blip") => blip(&args[1..]),
        Some("trees") => trees(),
        Some("orphan") => orphan(),
        Some("sum") => sum(&args[1..]),
        Some("prove") => prove(),
        Some("includes") => includes(&args[1..]),
        Some("rotate") => rotate(&args[1..]),
        Some("routed") => routed(&args[1..]),
        Some("hold") => match args.get(1).and_then(|m| m.parse::<u64>().ok()) {
            Some(ms) => hold_child(ms),
            None => {
                eprintln!("usage: apps hold <ms>");
                ExitCode::from(2)
            }
        },
        Some("member") => match args.get(1).and_then(|k| k.parse::<usize>().ok()) {
            Some(k) if k < 8 => match member_device(&args[2..]) {
                Some(device) => member_child(k, device),
                None => {
                    eprintln!("usage: apps member <0..7> [device <id>]");
                    ExitCode::from(2)
                }
            },
            _ => {
                eprintln!("usage: apps member <0..7> [device <id>]");
                ExitCode::from(2)
            }
        },
        Some("fixture") => match args.get(1) {
            Some(path) => match write_fixture(&PathBuf::from(path)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("fixture failed: {e}");
                    ExitCode::from(1)
                }
            },
            None => {
                eprintln!("usage: apps fixture <path.mp4>");
                ExitCode::from(2)
            }
        },
        Some("level") => match parse_level(&args[1..]) {
            Some((pid, include, secs)) => {
                println!(
                    "level pid {pid} {}: {:.4}",
                    if include { "include" } else { "exclude" },
                    level_for(pid, include, secs)
                );
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("usage: apps level <pid> <include|exclude> [seconds]");
                ExitCode::from(2)
            }
        },
        Some("spawn-child") if args.iter().any(|a| a == "--orphan") => spawn_orphan(),
        Some("spawn-child") => spawn_children(&args[1..]),
        Some("tone-child") => {
            tone_child(args.get(1).and_then(|m| m.parse().ok()).unwrap_or(10_000))
        }
        other => {
            eprintln!("unknown apps command: {other:?}");
            ExitCode::from(2)
        }
    }
}

fn blip(args: &[String]) -> ExitCode {
    let nums: Vec<u64> = args.iter().filter_map(|a| a.parse().ok()).collect();
    let [hz, on, gap] = nums[..] else {
        eprintln!("usage: apps blip <hz> <on_ms> <gap_ms>");
        return ExitCode::from(2);
    };
    let (on, gap) = (on.min(3000), gap.min(3000));
    let _com = dejavu_win::com::ComGuard::mta();
    let stop = AtomicBool::new(false);
    let leg = [testutil::SineLeg {
        device: None,
        until: Some(Duration::from_millis(on)),
    }];
    let mut first = true;
    for round in 0..2 {
        let r = testutil::render_sine(
            &leg,
            hz as f64,
            testutil::TONE_PEAK_DUAL,
            Duration::ZERO,
            &stop,
            &mut || {
                if first {
                    first = false;
                    use std::io::Write;
                    println!("playing");
                    let _ = std::io::stdout().flush();
                }
            },
        );
        if let Err(e) = r {
            eprintln!("blip: {e}");
            return ExitCode::from(1);
        }
        if round == 0 {
            std::thread::sleep(Duration::from_millis(gap));
        }
    }
    ExitCode::SUCCESS
}

/// The topmost ancestor of `pid` that still carries the same exe name: the root of the
/// app's own tree (a browser's main process, an updater's launcher). Stops at a missing
/// parent, a different name, or a cycle.
fn tree_root(rows: &Rows, pid: u32) -> u32 {
    let mut cur = pid;
    for _ in 0..rows.len() {
        let Some(me) = rows.iter().find(|r| r.0 == cur) else {
            return cur;
        };
        match rows.iter().find(|r| r.0 == me.1 && r.0 != cur) {
            Some(p) if p.2.eq_ignore_ascii_case(&me.2) => cur = p.0,
            _ => return cur,
        }
    }
    cur
}

/// Names from `pid` up through its parents, at most `max` long: `a < b < c`.
fn ancestry(rows: &Rows, pid: u32, max: usize) -> String {
    let mut names = Vec::new();
    let mut cur = pid;
    while names.len() < max {
        let Some(r) = rows.iter().find(|r| r.0 == cur) else {
            if names.is_empty() {
                names.push("(gone)".to_string());
            }
            break;
        };
        names.push(r.2.clone());
        if r.1 == cur || r.1 == 0 {
            break;
        }
        cur = r.1;
    }
    names.join(" < ")
}

/// One report row for a session.
fn session_line(rows: &Rows, hr: i32, pid: u32, system: bool, active: bool) -> String {
    let who = if system {
        "system sounds".to_string()
    } else if hr == NO_SINGLE_PROCESS || pid == 0 {
        "(no single process)".to_string()
    } else {
        let root = tree_root(rows, pid);
        let name = |p: u32| {
            rows.iter()
                .find(|r| r.0 == p)
                .map_or("(gone)", |r| r.2.as_str())
                .to_string()
        };
        format!(
            "{} root {} {} tree {} procs; {}",
            name(pid),
            root,
            name(root),
            dejavu_core::procs::pid_tree(root, rows).len(),
            ancestry(rows, pid, 4)
        )
    };
    format!(
        "    pid {pid} hr 0x{:08X} {} {who}",
        hr as u32,
        if active { "active" } else { "idle" }
    )
}

fn trees() -> ExitCode {
    let _com = ComGuard::mta();
    let Some(rows) = native::process_rows() else {
        eprintln!("process snapshot failed");
        return ExitCode::from(1);
    };
    let names = output_devices();
    let name_of = |id: &str| {
        names
            .iter()
            .find(|d| d.id == id)
            .map_or("?".to_string(), |d| d.name.clone())
    };
    let run = || -> Result<()> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
        let default = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| id_of(&d));
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }?;
        for i in 0..unsafe { devices.GetCount() }? {
            let device = unsafe { devices.Item(i) }?;
            let id = id_of(&device).unwrap_or_default();
            println!(
                "device {} {}{}",
                name_of(&id),
                id,
                if Some(&id) == default.as_ref() {
                    " (default)"
                } else {
                    ""
                }
            );
            let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }?;
            let sessions = unsafe { manager.GetSessionEnumerator() }?;
            for s in 0..unsafe { sessions.GetCount() }? {
                let session = unsafe { sessions.GetSession(s) }?;
                let details = session.cast::<IAudioSessionControl2>()?;
                let mut pid = 0u32;
                // SAFETY: the vtable slot is GetProcessId(this, *mut u32); read raw so
                // the success code AUDCLNT_S_NO_SINGLE_PROCESS is not folded into Ok.
                let hr: HRESULT = unsafe {
                    (Interface::vtable(&details).GetProcessId)(
                        Interface::as_raw(&details),
                        &mut pid,
                    )
                };
                let system = unsafe { details.IsSystemSoundsSession() } == HRESULT(0);
                let active =
                    unsafe { session.GetState() }.is_ok_and(|st| st == AudioSessionStateActive);
                println!("{}", session_line(&rows, hr.0, pid, system, active));
            }
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("apps trees failed: {e}");
            ExitCode::from(1)
        }
    }
}

fn id_of(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        if id.is_null() {
            return None;
        }
        let s = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const std::ffi::c_void));
        s
    }
}

/// Plays a quiet tone for `ms` (one long buffer) and exits.
fn tone_child(ms: u32) -> ExitCode {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_SYNC};
    use windows::core::PCWSTR;
    let wav = testutil::sine_wav(660.0, testutil::TONE_PEAK, ms).into_boxed_slice();
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_SYNC,
        );
    }
    ExitCode::SUCCESS
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null()).stderr(Stdio::null())
}

/// Starts a tone child with no inherited handles and prints its pid, then returns at
/// once: the child's parent is gone while it plays.
fn spawn_orphan() -> ExitCode {
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    let mut cmd = Command::new(exe);
    match quiet(cmd.args(["apps", "tone-child", "14000"]))
        .stdout(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            println!("{}", child.id());
            let _ = std::io::Write::flush(&mut std::io::stdout());
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::from(1),
    }
}

/// `apps spawn-child <exe> <args..> [-- <exe> <args..>]..` (see the module doc).
fn spawn_children(args: &[String]) -> ExitCode {
    use std::io::{BufRead, Write};
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let commands: Vec<&[String]> = args
        .split(|a| a == "--")
        .filter(|c| !c.is_empty())
        .collect();
    if commands.is_empty() {
        eprintln!("usage: apps spawn-child <exe|self> <args..> [-- <exe|self> <args..>]..");
        return ExitCode::from(2);
    }
    let Ok(me) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    // SAFETY: plain job object calls on a handle this process owns until it exits; the
    // limit struct is plain data passed with its own size. The handle is never closed
    // here: it closes with the process, which is what ends the children.
    let job = unsafe {
        let Ok(job) = CreateJobObjectW(None, None) else {
            return ExitCode::from(1);
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if set.is_err() {
            return ExitCode::from(1);
        }
        job
    };
    let mut children = Vec::new();
    let mut pids = Vec::new();
    for c in commands {
        let exe = if c[0] == "self" {
            me.clone()
        } else {
            PathBuf::from(&c[0])
        };
        let mut cmd = Command::new(exe);
        let spawned = quiet(cmd.args(&c[1..])).stdout(Stdio::piped()).spawn();
        let Ok(mut child) = spawned else {
            eprintln!("spawn-child: could not start {}", c[0]);
            return ExitCode::from(1);
        };
        // SAFETY: the child's process handle is valid while `child` lives.
        let assigned =
            unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle() as *mut _)) };
        let mut line = String::new();
        let read = child
            .stdout
            .take()
            .map(|out| std::io::BufReader::new(out).read_line(&mut line));
        pids.push(child.id().to_string());
        children.push(child);
        if assigned.is_err() || !matches!(read, Some(Ok(n)) if n > 0) {
            eprintln!("spawn-child: {} did not start", c[0]);
            for mut child in children {
                let _ = child.kill();
                let _ = child.wait();
            }
            return ExitCode::from(1);
        }
    }
    println!("ready {}", pids.join(" "));
    let _ = std::io::stdout().flush();
    std::thread::sleep(Duration::from_secs(60));
    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
    ExitCode::SUCCESS
}

/// A 40 s clip with one quiet tone track, for opening in a player.
fn write_fixture(path: &std::path::Path) -> std::result::Result<(), String> {
    let spec = testutil::FixtureSpec {
        width: 320,
        height: 240,
        frames: 400,
        fps: 10,
        luma: 100,
        fragmented: false,
        audio: true,
    };
    let extras = testutil::FixtureExtras {
        tone_peak: Some(testutil::TONE_PEAK),
        ..testutil::FixtureExtras::default()
    };
    testutil::write_fixture_ex(path, &spec, &extras)
}

/// `<pid> <include|exclude> [seconds]`, seconds default 4 and clamp to 1..=30.
fn parse_level(args: &[String]) -> Option<(u32, bool, u64)> {
    let pid = args.first()?.parse().ok()?;
    let include = match args.get(1)?.as_str() {
        "include" => true,
        "exclude" => false,
        _ => return None,
    };
    let secs = match args.get(2) {
        Some(s) => s.parse::<u64>().ok()?.clamp(1, 30),
        None => 4,
    };
    Some((pid, include, secs))
}

fn level(pid: u32, include: bool) -> f64 {
    level_for(pid, include, 4)
}

fn level_for(pid: u32, include: bool, secs: u64) -> f64 {
    let path: PathBuf = std::env::temp_dir().join(format!("s7_orphan_{}.mp4", std::process::id()));
    let value = match AudioLoopback::try_start(&path, pid, include, true, false) {
        Some(capture) => {
            std::thread::sleep(Duration::from_secs(secs));
            drop(capture);
            mf::measure_audio_level(&path).unwrap_or(-1.0)
        }
        None => -1.0,
    };
    let _ = std::fs::remove_file(&path);
    value
}

fn kill(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn orphan() -> ExitCode {
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    let me = std::process::id();

    // Control: a child whose parent (this process) is alive.
    let mut cmd = Command::new(&exe);
    let live = quiet(cmd.args(["apps", "tone-child", "14000"]))
        .stdout(Stdio::null())
        .spawn();
    let Ok(mut live) = live else {
        return ExitCode::from(1);
    };
    std::thread::sleep(Duration::from_millis(800));
    println!(
        "live child {} include this process {me}: {:.4}",
        live.id(),
        level(me, true)
    );
    println!(
        "live child {} include the child: {:.4}",
        live.id(),
        level(live.id(), true)
    );
    let _ = live.kill();
    let _ = live.wait();

    // Orphan: this process starts A, A starts C and exits, C plays on.
    let mut cmd = Command::new(&exe);
    let mut a = cmd
        .args(["apps", "spawn-child", "--orphan"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok();
    let child: Option<u32> = a.as_mut().and_then(|a| {
        use std::io::BufRead;
        let mut line = String::new();
        std::io::BufReader::new(a.stdout.take()?)
            .read_line(&mut line)
            .ok()?;
        line.trim().parse().ok()
    });
    // Wait for A so C's parent is gone. (`output()` was tried first here and C was not
    // seen afterwards; reading one line and waiting keeps C visible.)
    if let Some(a) = a.as_mut() {
        let _ = a.wait();
    }
    let Some(child) = child else {
        eprintln!("orphan child did not start");
        return ExitCode::from(1);
    };
    let rows = native::process_rows().unwrap_or_default();
    let parent = rows.iter().find(|r| r.0 == child).map(|r| r.1);
    println!(
        "orphan child {child}: recorded parent {parent:?}, parent running: {}",
        parent.is_some_and(|p| rows.iter().any(|r| r.0 == p))
    );
    println!("orphan include this process {me}: {:.4}", level(me, true));
    println!("orphan include the child: {:.4}", level(child, true));
    kill(child);
    ExitCode::SUCCESS
}

// ---- spike S1: the sum route against the endpoint mix ----

const RATE: usize = dejavu_core::audio_math::RATE as usize;
/// A member's stream, in ms from its start. Every member first plays a short sweep, one
/// after the other, which the lag calibration places against the endpoint capture.
const SWEEP_LEAD_MS: u32 = 1500;
const SWEEP_STEP_MS: u32 = 250;
const SWEEP_MS: u32 = 100;
/// The sweep runs between these: clear of both measured tones (660 Hz and 1 kHz).
const SWEEP_HZ: (f64, f64) = (1500.0, 3000.0);
/// Member 0 then plays the 1 kHz level tone this long.
const LEVEL_LEAD_MS: u32 = 3600;
const LEVEL_MS: u32 = 1600;
/// Members 1.. play one 660 Hz burst each, `ONSET_STEP_MS` apart, and their streams end
/// with it, so streams close while later onsets are measured.
const ONSET_LEAD_MS: u32 = 3700;
const ONSET_STEP_MS: u32 = 200;
const BURST_MS: u32 = 100;
/// How long the captures run after the last member is up.
const LISTEN_MS: u64 = 5700;
/// The onset envelope: a Hann window this long (5.9 ms). Its response is zero 340 Hz
/// from its centre, so the 660 Hz envelope does not see the 1 kHz tone and the other way
/// round.
const ENV_WIN: usize = 282;
/// The envelope is read every `ENV_HOP` frames (0.08 ms) and the half-height crossing
/// is interpolated between two reads.
const ENV_HOP: usize = 4;
/// An onset is searched from this long before to this long after where the member's
/// own capture has it. The bursts are 200 ms apart and 100 ms long, and the routes sit
/// up to about 40 ms from each other, so the window holds one start only.
const ONSET_BEFORE: usize = RATE * 60 / 1000;
const ONSET_AFTER: usize = RATE * 90 / 1000;
/// The tone's level is read over this stretch after its start (8 to 40 ms; the bursts
/// are 100 ms long).
const PLATEAU_FROM: usize = RATE * 8 / 1000;
const PLATEAU_TO: usize = RATE * 40 / 1000;
/// An envelope peak below this (sample units) is noise, not a tone.
const ONSET_MIN_PEAK: f64 = 4.0;
/// The lag search: this far either side of where the member's stamps put its sweep.
const LAG_SEARCH: usize = RATE * 80 / 1000;
/// Margin kept around the sweep in the clip the calibration places.
const LAG_MARGIN: usize = RATE * 5 / 1000;
/// A hole: this many frames or more in a row at |sample| <= 1 on both channels (2 ms).
const HOLE_FRAMES: usize = RATE / 500;
/// Pass bars (owner, 2026-11-11: 0 ms wanted, at most 3 ms accepted; level and holes as
/// design 5).
const ONSET_BAR_MS: f64 = 3.0;
const LEVEL_BAR_DB: f64 = 1.0;
/// The onset tool must read a known shift of a real capture this closely.
const PROVE_BAR_MS: f64 = 0.5;

/// What member `k` of a run plays, in ms from its stream's start.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MemberPlan {
    sweep_at: u32,
    hz: f64,
    tone_from: u32,
    /// The tone's end, which is the stream's end too.
    tone_to: u32,
}

fn member_plan(k: usize) -> MemberPlan {
    let sweep_at = SWEEP_LEAD_MS + SWEEP_STEP_MS * k as u32;
    if k == 0 {
        MemberPlan {
            sweep_at,
            hz: 1000.0,
            tone_from: LEVEL_LEAD_MS,
            tone_to: LEVEL_LEAD_MS + LEVEL_MS,
        }
    } else {
        let from = ONSET_LEAD_MS + ONSET_STEP_MS * (k as u32 - 1);
        MemberPlan {
            sweep_at,
            hz: 660.0,
            tone_from: from,
            tone_to: from + BURST_MS,
        }
    }
}

/// Frame `n` of a member's stream: silence, its sweep, silence, its tone. Both sounds
/// peak at `TONE_PEAK_DUAL`; at most two members sound at once (the level tone and one
/// burst).
fn member_sample(plan: &MemberPlan, n: u64) -> i16 {
    use std::f64::consts::TAU;
    let peak = testutil::TONE_PEAK_DUAL;
    let frames = |ms: u32| ms as u64 * RATE as u64 / 1000;
    let (s0, s1) = (frames(plan.sweep_at), frames(plan.sweep_at + SWEEP_MS));
    let (t0, t1) = (frames(plan.tone_from), frames(plan.tone_to));
    if (s0..s1).contains(&n) {
        let t = (n - s0) as f64 / RATE as f64;
        let len = SWEEP_MS as f64 / 1000.0;
        let phase = TAU * (SWEEP_HZ.0 * t + (SWEEP_HZ.1 - SWEEP_HZ.0) * t * t / (2.0 * len));
        (phase.sin() * peak) as i16
    } else if (t0..t1).contains(&n) {
        ((TAU * plan.hz * (n - t0) as f64 / RATE as f64).sin() * peak) as i16
    } else {
        0
    }
}

/// `apps member <k>`: renders member `k`'s stream on the default output through WASAPI
/// shared mode, printing `playing` once the stream runs.
fn member_child(k: usize, device_id: Option<String>) -> ExitCode {
    use dejavu_core::audio_math::{
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, waveformatex,
    };
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, WAVEFORMATEX,
    };
    #[repr(C, align(8))]
    struct Format([u8; 18]);
    let plan = member_plan(k);
    let total = plan.tone_to as u64 * RATE as u64 / 1000;
    let _com = ComGuard::mta();
    let format = Format(waveformatex());
    let run = || -> Result<()> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = match &device_id {
                Some(id) => enumerator.GetDevice(&windows::core::HSTRING::from(id.as_str()))?,
                None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                format.0.as_ptr() as *const WAVEFORMATEX,
                None,
            )?;
            let render: IAudioRenderClient = client.GetService()?;
            let size = client.GetBufferSize()?;
            client.Start()?;
            {
                use std::io::Write;
                println!("playing");
                let _ = std::io::stdout().flush();
            }
            let mut n: u64 = 0;
            while n < total {
                let free = (size - client.GetCurrentPadding()?) as u64;
                let fill = free.min(total - n) as u32;
                if fill > 0 {
                    let data = render.GetBuffer(fill)? as *mut i16;
                    for f in 0..fill as usize {
                        let v = member_sample(&plan, n);
                        // SAFETY: GetBuffer handed over `fill` stereo 16-bit frames.
                        *data.add(2 * f) = v;
                        *data.add(2 * f + 1) = v;
                        n += 1;
                    }
                    render.ReleaseBuffer(fill, 0)?;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            // Let the device play out what is queued, then end the stream.
            for _ in 0..40 {
                if client.GetCurrentPadding()? == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = client.Stop();
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("member: {e}");
            ExitCode::from(1)
        }
    }
}

/// The optional `device <id>` after `apps member <k>`: `Some(None)` for none, `Some(Some(id))`
/// for one, `None` for anything else.
fn member_device(rest: &[String]) -> Option<Option<String>> {
    match rest {
        [] => Some(None),
        [word, id] if word == "device" && !id.is_empty() => Some(Some(id.clone())),
        _ => None,
    }
}

/// A stamp this far (2 ms) from the end of the packet before starts a new stretch of the
/// capture's own clock. Below it the stamp only jitters around the frame count (measured
/// on the endpoint capture: up to 0.7 ms either way, summing to nothing over a run).
const STEADY_STEP: f64 = RATE as f64 / 500.0;
/// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`: frames were lost before this packet.
const DATA_DISCONTINUITY: u32 = 0x1;

/// Places packets on one timeline of interleaved stereo frames, `len` frames long, frame 0
/// at QPC `origin` (seconds). A capture is a run of frames with a stamp on each packet.
/// Inside a stretch whose stamps follow the frame count (no `DATA_DISCONTINUITY`, no step
/// of `STEADY_STEP` or more) the frames are placed by count, from the median of the
/// stretch's stamps, so the jitter of single stamps neither cuts nor overlaps the audio.
/// A real step starts a new stretch at its own stamps. A packet without a stamp follows
/// the one before it. Returns the timeline and how many packets had no stamp.
fn place(packets: &[dejavu_win::audio::RawPacket], origin: f64, len: usize) -> (Vec<i16>, u32) {
    let mut out = vec![0i16; len * 2];
    let unstamped = packets.iter().filter(|p| p.at.is_nan()).count() as u32;
    let mut i = 0;
    while i < packets.len() {
        // One stretch: packets i..j, each stamp read as "frame 0 of the stretch sits here".
        let mut zero_at: Vec<f64> = Vec::new();
        let mut count = 0i64;
        let mut j = i;
        while j < packets.len() {
            let p = &packets[j];
            if !p.at.is_nan() {
                let zero = (p.at - origin) * RATE as f64 - count as f64;
                let moved = zero_at
                    .last()
                    .is_some_and(|last: &f64| (zero - last).abs() >= STEADY_STEP);
                if j > i && (moved || p.flags & DATA_DISCONTINUITY != 0) {
                    break;
                }
                zero_at.push(zero);
            }
            count += p.frames as i64;
            j += 1;
        }
        zero_at.sort_by(f64::total_cmp);
        let Some(anchor) = zero_at.get(zero_at.len() / 2).map(|z| z.round() as i64) else {
            // No usable stamp in the whole stretch: nothing says where it belongs.
            i = j;
            continue;
        };
        let mut start = anchor;
        for p in &packets[i..j] {
            let frames = p.frames as i64;
            if let Some(d) = &p.data {
                for f in 0..frames {
                    let at = start + f;
                    if at >= 0 && at < len as i64 {
                        out[2 * at as usize] = d[2 * f as usize];
                        out[2 * at as usize + 1] = d[2 * f as usize + 1];
                    }
                }
            }
            start += frames;
        }
        i = j;
    }
    (out, unstamped)
}

/// How often and how far a capture's stamps moved against its frame count: the number
/// of packets whose stamp sits 1 ms or more from the end of the packet before
/// (`lag_needs_recheck`), and the largest such step in ms.
fn stamp_moves(packets: &[dejavu_win::audio::RawPacket]) -> (usize, f64) {
    use dejavu_core::audio_math::{lag_needs_recheck, stamp_step};
    let mut count = 0;
    let mut worst = 0.0f64;
    for w in packets.windows(2) {
        let step = stamp_step(w[0].at, w[0].frames, w[1].at);
        if lag_needs_recheck(step) {
            count += 1;
            if step.abs() > worst.abs() {
                worst = step;
            }
        }
    }
    (count, ms(worst))
}

/// A stamp step this long (20 ms) means whole packets were lost. A member's stamps also
/// step when its own stream ends, by 2 to 16 ms (measured), which is not a loss.
const LOST_STEP_MS: f64 = 20.0;

/// Why a run counts as disturbed, or `None` for a clean one. Disturbed: the audio engine
/// itself glitched while the run was measured, so the endpoint capture (the reference)
/// lost frames (`DATA_DISCONTINUITY` after its first packet, or its stamps stepped) or a
/// process-loopback capture lost whole packets. Measured when other work loaded the PC.
/// A disturbed run is printed and kept apart, not judged, and measured again
/// (`SumTally::wants_another_run`).
fn disturbance(cap: &Captured) -> Option<String> {
    let cuts = cap
        .endpoint
        .iter()
        .skip(1)
        .filter(|p| p.flags & DATA_DISCONTINUITY != 0)
        .count();
    let endpoint_steps = cap
        .endpoint
        .windows(2)
        .filter(|w| {
            dejavu_core::audio_math::stamp_step(w[0].at, w[0].frames, w[1].at).abs() >= STEADY_STEP
        })
        .count();
    let lost = cap
        .members
        .iter()
        .chain(std::iter::once(&cap.exclude))
        .map(|p| stamp_moves(p).1.abs())
        .fold(0.0, f64::max);
    let mut why = Vec::new();
    if cuts > 0 {
        why.push(format!("endpoint discontinuities {cuts}"));
    }
    if endpoint_steps > 0 {
        why.push(format!("endpoint stamp steps {endpoint_steps}"));
    }
    if lost >= LOST_STEP_MS {
        why.push(format!("packets lost up to {lost:.0} ms"));
    }
    (!why.is_empty()).then(|| why.join(", "))
}

/// Adds `add` into `acc` with a saturating add, the hard clamp the sum route uses.
fn sum_into(acc: &mut [i16], add: &[i16]) {
    for (a, b) in acc.iter_mut().zip(add) {
        *a = a.saturating_add(*b);
    }
}

/// The left channel of an interleaved stereo timeline.
fn left(stereo: &[i16]) -> Vec<i16> {
    stereo.iter().step_by(2).copied().collect()
}

/// The amplitude of `hz` in `x` (sample units), by Goertzel over the whole slice.
fn goertzel(x: &[i16], hz: f64) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let w = std::f64::consts::TAU * hz / RATE as f64;
    let c = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for v in x {
        let s = *v as f64 + c * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - c * s1 * s2;
    2.0 * power.max(0.0).sqrt() / x.len() as f64
}

/// The level of `hz` in `x`: the median Goertzel amplitude of 100 ms windows. A window
/// that short is about 10 Hz wide, so a tone a fraction of a hertz off (a resampled
/// endpoint) reads the same as the exact one.
fn tone_level(x: &[i16], hz: f64) -> f64 {
    let w = RATE / 10;
    let mut amps: Vec<f64> = x.chunks_exact(w).map(|c| goertzel(c, hz)).collect();
    if amps.is_empty() {
        return 0.0;
    }
    amps.sort_by(f64::total_cmp);
    amps[amps.len() / 2]
}

/// The amplitude envelope of one tone: a Hann window of `ENV_WIN` frames times the
/// tone's cosine and sine.
struct Envelope {
    cos: Vec<f64>,
    sin: Vec<f64>,
    gain: f64,
}

impl Envelope {
    fn new(hz: f64) -> Envelope {
        use std::f64::consts::TAU;
        let hann = |i: usize| 0.5 - 0.5 * (TAU * (i as f64 + 0.5) / ENV_WIN as f64).cos();
        let w = TAU * hz / RATE as f64;
        Envelope {
            cos: (0..ENV_WIN)
                .map(|i| hann(i) * (w * i as f64).cos())
                .collect(),
            sin: (0..ENV_WIN)
                .map(|i| hann(i) * (w * i as f64).sin())
                .collect(),
            gain: 2.0 / (0..ENV_WIN).map(hann).sum::<f64>(),
        }
    }

    /// The tone's amplitude (sample units) in the window starting at frame `start`.
    fn at(&self, mono: &[i16], start: usize) -> f64 {
        let Some(x) = mono.get(start..start + ENV_WIN) else {
            return 0.0;
        };
        let (mut i, mut q) = (0.0f64, 0.0f64);
        for ((v, c), s) in x.iter().zip(&self.cos).zip(&self.sin) {
            i += *v as f64 * c;
            q += *v as f64 * s;
        }
        (i * i + q * q).sqrt() * self.gain
    }
}

/// Where `hz` starts near frame `near` of `mono`, in frames with a fraction: the place
/// where its envelope first reaches half the tone's level, interpolated between two
/// reads, taken at the window's centre. The level is the envelope's mean from
/// `PLATEAU_FROM` to `PLATEAU_TO` after the start, not the peak of the search window: the
/// hard start or end of another sound in the window adds a little to the envelope and
/// would move a peak-based threshold. `None` when no tone is in the search window or when
/// the window already starts inside one.
fn onset_near(mono: &[i16], hz: f64, near: usize) -> Option<f64> {
    let env = Envelope::new(hz);
    let from = near.saturating_sub(ONSET_BEFORE + ENV_WIN / 2);
    let to = (near + ONSET_AFTER).min(mono.len().saturating_sub(ENV_WIN));
    if from >= to {
        return None;
    }
    let amps: Vec<f64> = (from..to)
        .step_by(ENV_HOP)
        .map(|i| env.at(mono, i))
        .collect();
    let peak = amps.iter().copied().fold(0.0, f64::max);
    if peak < ONSET_MIN_PEAK || amps[0] >= peak / 2.0 {
        return None;
    }
    let rough = amps.iter().position(|a| *a >= peak / 2.0)?;
    let plateau = amps
        .get(rough + PLATEAU_FROM / ENV_HOP..(rough + PLATEAU_TO / ENV_HOP).min(amps.len()))
        .filter(|p| !p.is_empty())
        .map_or(peak, |p| p.iter().sum::<f64>() / p.len() as f64);
    let half = plateau / 2.0;
    if amps[0] >= half {
        return None;
    }
    let k = amps.iter().position(|a| *a >= half)?;
    let (a, b) = (amps[k - 1], amps[k]);
    let fine = if b > a { (half - a) / (b - a) } else { 1.0 };
    Some(from as f64 + ((k - 1) as f64 + fine) * ENV_HOP as f64 + ENV_WIN as f64 / 2.0)
}

/// The first start of `hz` anywhere in `mono` (a member's own capture, which holds one).
fn onset_first(mono: &[i16], hz: f64) -> Option<f64> {
    let env = Envelope::new(hz);
    let step = RATE / 1000;
    let amps: Vec<f64> = (0..mono.len().saturating_sub(ENV_WIN))
        .step_by(step)
        .map(|i| env.at(mono, i))
        .collect();
    let peak = amps.iter().copied().fold(0.0, f64::max);
    if peak < ONSET_MIN_PEAK {
        return None;
    }
    let k = amps.iter().position(|a| *a >= peak / 2.0)?;
    onset_near(mono, hz, k * step + ENV_WIN / 2)
}

/// The first frame of `mono` louder than a quarter of its peak: the start of a member's
/// sweep. A member's stream reads a few units of noise before it (measured +-2), so the
/// first nonzero frame is the stream's start, not the sound's. `None` when the peak is
/// noise only (|v| <= 4).
fn first_sound(mono: &[i16]) -> Option<usize> {
    let peak = mono.iter().map(|v| v.unsigned_abs()).max()?;
    if peak <= 4 {
        return None;
    }
    mono.iter().position(|v| v.unsigned_abs() > peak / 4)
}

/// The lag of a member against the endpoint capture, measured on the member's sweep:
/// how much later the member's stamps place it than the endpoint has it. `None` when the
/// sweep was not captured or does not match well enough to use.
fn calibrate(endpoint: &[i16], member: &[i16]) -> Option<dejavu_core::audio_math::Lag> {
    let start = first_sound(member)?;
    let from = start.saturating_sub(LAG_MARGIN);
    let to = (start + SWEEP_MS as usize * RATE / 1000 + LAG_MARGIN).min(member.len());
    dejavu_core::audio_math::measure_lag(endpoint, &member[from..to], from, LAG_SEARCH)
        .filter(|l| l.usable())
}

/// Runs of at least `HOLE_FRAMES` frames in `[from, to)` where both channels sit at
/// |sample| <= 1: (start frame, length).
fn holes(stereo: &[i16], from: usize, to: usize) -> Vec<(usize, usize)> {
    let to = to.min(stereo.len() / 2);
    let mut out = Vec::new();
    let mut run_start = None;
    for f in from..to {
        let quiet = stereo[2 * f].abs() <= 1 && stereo[2 * f + 1].abs() <= 1;
        match (quiet, run_start) {
            (true, None) => run_start = Some(f),
            (false, Some(s)) => {
                if f - s >= HOLE_FRAMES {
                    out.push((s, f - s));
                }
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = run_start
        && to - s >= HOLE_FRAMES
    {
        out.push((s, to - s));
    }
    out
}

/// The holes of `a` that overlap no hole of `b`.
fn unmatched(a: &[(usize, usize)], b: &[(usize, usize)]) -> Vec<(usize, usize)> {
    a.iter()
        .filter(|(s, l)| !b.iter().any(|(t, m)| *s < t + m && *t < s + l))
        .copied()
        .collect()
}

fn ms(frames: f64) -> f64 {
    frames * 1000.0 / RATE as f64
}

/// One run's numbers. The per-onset lists hold one entry per member: member 0's is the
/// start of the 1 kHz level tone, the others' their 660 Hz burst. `None`: that onset was
/// not found in one of the two routes.
#[derive(Debug, Default, Clone)]
struct RunResult {
    /// The calibrated sum's onset minus the endpoint capture's, in ms: the judged number.
    cal_vs_endpoint: Vec<Option<f64>>,
    /// The same for the sum placed by QPC stamps alone.
    qpc_vs_endpoint: Vec<Option<f64>>,
    /// The exclude route's onset minus the endpoint capture's.
    exclude_vs_endpoint: Vec<Option<f64>>,
    level_db: f64,
    exclude_level_db: f64,
    sum_holes: usize,
    endpoint_holes: usize,
    unmatched_holes: Vec<(usize, usize)>,
    /// A finding, not judged: holes of the exclude route that the endpoint capture lacks.
    exclude_only_holes: Vec<(usize, usize)>,
    unstamped: u32,
}

/// Analyses one run. `members` are the members' own captures placed by their stamps
/// (`members[0]` the level member), `sum_qpc` their sum, `sum_cal` the sum of the same
/// captures placed with each member's measured lag taken off.
fn analyse(
    members: &[Vec<i16>],
    sum_qpc: &[i16],
    sum_cal: &[i16],
    exclude: &[i16],
    endpoint: &[i16],
) -> RunResult {
    let mut r = RunResult::default();
    let (q, c, x, e) = (left(sum_qpc), left(sum_cal), left(exclude), left(endpoint));
    let mut level_at = None;
    for (k, m) in members.iter().enumerate() {
        let hz = member_plan(k).hz;
        let own = onset_first(&left(m), hz).map(|o| o.round() as usize);
        if k == 0 {
            level_at = own;
        }
        let at = |t: &[i16]| own.and_then(|o| onset_near(t, hz, o));
        let ends = at(&e);
        let diff = |a: Option<f64>| match (a, ends) {
            (Some(a), Some(e)) => Some(ms(a - e)),
            _ => None,
        };
        r.cal_vs_endpoint.push(diff(at(&c)));
        r.qpc_vs_endpoint.push(diff(at(&q)));
        r.exclude_vs_endpoint.push(diff(at(&x)));
    }
    if let Some(l0) = level_at {
        let from = l0 + RATE / 10;
        let to = (l0 + RATE * 3 / 2).min(sum_cal.len() / 2);
        let amp = |t: &[i16]| tone_level(&t[from.min(to)..to], 1000.0);
        let (s, e, x) = (amp(&c), amp(&e), amp(&x));
        let db = |a: f64, b: f64| {
            if a > 0.0 && b > 0.0 {
                20.0 * (a / b).log10()
            } else {
                f64::INFINITY
            }
        };
        r.level_db = db(s, e);
        r.exclude_level_db = db(x, e);
        let hole_from = l0 + RATE / 20;
        let sh = holes(sum_cal, hole_from, to);
        let eh = holes(endpoint, hole_from, to);
        r.sum_holes = sh.len();
        r.endpoint_holes = eh.len();
        r.unmatched_holes = unmatched(&sh, &eh);
        r.exclude_only_holes = unmatched(&holes(exclude, hole_from, to), &eh);
    } else {
        r.level_db = f64::INFINITY;
        r.exclude_level_db = f64::INFINITY;
    }
    r
}

/// A 48 kHz stereo 16-bit WAV.
fn write_wav(path: &std::path::Path, stereo: &[i16]) -> std::io::Result<()> {
    let data_len = (stereo.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&(RATE as u32).to_le_bytes());
    w.extend_from_slice(&(RATE as u32 * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in stereo {
        w.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, w)
}

/// `<n> [runs <r>] [out <dir>]`; n is 2..=8, runs 1..=20 (default 10).
fn parse_sum(args: &[String]) -> Option<(usize, usize, Option<PathBuf>)> {
    let n: usize = args.first()?.parse().ok()?;
    if !(2..=8).contains(&n) {
        return None;
    }
    let mut runs = 10;
    let mut out = None;
    let mut i = 1;
    while i < args.len() {
        match (args[i].as_str(), args.get(i + 1)) {
            ("runs", Some(r)) => runs = r.parse::<usize>().ok().filter(|r| (1..=20).contains(r))?,
            ("out", Some(d)) => out = Some(PathBuf::from(d)),
            _ => return None,
        }
        i += 2;
    }
    Some((n, runs, out))
}

/// Spawns `exe args` with its stdout piped; the first line is read later.
fn spawn_piped(exe: &std::path::Path, args: &[String]) -> Option<std::process::Child> {
    Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()
}

fn first_line(child: &mut std::process::Child) -> bool {
    use std::io::BufRead;
    let Some(out) = child.stdout.take() else {
        return false;
    };
    let mut line = String::new();
    std::io::BufReader::new(out)
        .read_line(&mut line)
        .is_ok_and(|n| n > 0)
}

fn kill_all(children: &mut [std::process::Child]) {
    for c in children.iter_mut() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// What one run captured: every packet with its stamp, against one QPC origin.
struct Captured {
    origin: f64,
    len: usize,
    endpoint: Vec<dejavu_win::audio::RawPacket>,
    /// Empty when the run had no exclude route.
    exclude: Vec<dejavu_win::audio::RawPacket>,
    members: Vec<Vec<dejavu_win::audio::RawPacket>>,
    /// How long the members' include activations took, all together.
    act_ms: f64,
}

/// Starts the endpoint capture, the exclude route (when `exclude_pid` is given), then
/// the members `first..first + n` and an include capture of each, and reads them all for
/// `LISTEN_MS`.
fn capture_run(
    exe: &std::path::Path,
    first: usize,
    n: usize,
    exclude_pid: Option<u32>,
) -> std::result::Result<Captured, String> {
    use dejavu_win::audio::{RawCapture, RawPacket, qpc_seconds};
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
    };
    let origin = qpc_seconds();
    let mut endpoint = RawCapture::endpoint().map_err(|e| format!("endpoint: {e}"))?;
    let mut exclude = match exclude_pid {
        Some(pid) => Some(RawCapture::process(pid, false).map_err(|e| format!("exclude: {e}"))?),
        None => None,
    };
    let mut children: Vec<std::process::Child> = Vec::new();
    for k in first..first + n {
        let args = ["apps".to_string(), "member".to_string(), k.to_string()];
        match spawn_piped(exe, &args) {
            Some(c) => children.push(c),
            None => break,
        }
    }
    if children.len() != n || !children.iter_mut().all(first_line) {
        kill_all(&mut children);
        return Err("a member did not start".into());
    }
    let act_start = std::time::Instant::now();
    let mut members = Vec::new();
    let pids: Vec<u32> = children.iter().map(|c| c.id()).collect();
    for pid in pids {
        match RawCapture::process(pid, true) {
            Ok(m) => members.push(m),
            Err(e) => {
                kill_all(&mut children);
                return Err(format!("member {pid}: {e}"));
            }
        }
    }
    let act_ms = act_start.elapsed().as_secs_f64() * 1000.0;
    let mut e_packets: Vec<RawPacket> = Vec::new();
    let mut x_packets: Vec<RawPacket> = Vec::new();
    let mut m_packets: Vec<Vec<RawPacket>> = vec![Vec::new(); n];
    let until = std::time::Instant::now() + Duration::from_millis(LISTEN_MS);
    let mut failed = None;
    // The reader must not be the one that loses packets when the PC is busy (other lanes
    // build on it): it runs at the highest priority while it reads.
    let lifted = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    while std::time::Instant::now() < until && failed.is_none() {
        let mut step = || -> Result<()> {
            endpoint.read(&mut e_packets)?;
            if let Some(x) = exclude.as_mut() {
                x.read(&mut x_packets)?;
            }
            for (m, p) in members.iter_mut().zip(m_packets.iter_mut()) {
                m.read(p)?;
            }
            Ok(())
        };
        if let Err(e) = step() {
            failed = Some(format!("read: {e}"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if lifted.is_ok() {
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) };
    }
    drop(members);
    drop(exclude);
    drop(endpoint);
    kill_all(&mut children);
    if let Some(f) = failed {
        return Err(f);
    }
    Ok(Captured {
        origin,
        len: ((qpc_seconds() - origin) * RATE as f64) as usize + RATE / 10,
        endpoint: e_packets,
        exclude: x_packets,
        members: m_packets,
        act_ms,
    })
}

/// One measured run of the sum, with what the calibration and the stamps did.
struct SumRun {
    result: RunResult,
    act_ms: f64,
    /// Per member: its measured lag against the endpoint in ms and the match score.
    lags: Vec<Option<(f64, f64)>>,
    /// Per member, then the exclude route and the endpoint: `stamp_moves`.
    moves: Vec<(usize, f64)>,
    /// `disturbance`: the audio engine glitched during the run.
    disturbed: Option<String>,
}

/// One measured run, or why it could not run.
fn sum_run(
    exe: &std::path::Path,
    n: usize,
    exclude_pid: u32,
    wav: Option<PathBuf>,
) -> std::result::Result<SumRun, String> {
    let cap = capture_run(exe, 0, n, Some(exclude_pid))?;
    let disturbed = disturbance(&cap);
    let (e, mut unstamped) = place(&cap.endpoint, cap.origin, cap.len);
    let (x, u) = place(&cap.exclude, cap.origin, cap.len);
    unstamped += u;
    let e_mono = left(&e);
    let mut sum_qpc = vec![0i16; cap.len * 2];
    let mut sum_cal = vec![0i16; cap.len * 2];
    let mut placed = Vec::new();
    let mut lags = Vec::new();
    let mut moves = Vec::new();
    for p in &cap.members {
        let (t, u) = place(p, cap.origin, cap.len);
        unstamped += u;
        sum_into(&mut sum_qpc, &t);
        // The per-member calibration: the member's sweep is placed against the endpoint
        // capture, and that lag is taken off every stamp of the member. A member whose
        // sweep cannot be placed stays where its stamps put it, and the run reports it.
        let lag = calibrate(&e_mono, &left(&t));
        let shift = lag.map_or(0.0, |l| l.frames / RATE as f64);
        let (c, _) = place(p, cap.origin + shift, cap.len);
        sum_into(&mut sum_cal, &c);
        lags.push(lag.map(|l| (ms(l.frames), l.score)));
        moves.push(stamp_moves(p));
        placed.push(t);
    }
    moves.push(stamp_moves(&cap.exclude));
    moves.push(stamp_moves(&cap.endpoint));
    if let Some(stem) = wav {
        let name = |what: &str| PathBuf::from(format!("{}_{what}.wav", stem.display()));
        let _ = write_wav(&name("sum"), &sum_cal);
        let _ = write_wav(&name("sum_qpc"), &sum_qpc);
        let _ = write_wav(&name("endpoint"), &e);
        let _ = write_wav(&name("exclude"), &x);
        for (k, t) in placed.iter().enumerate() {
            let _ = write_wav(&name(&format!("member{k}")), t);
        }
        let mut log = String::new();
        let mut dump = |what: &str, packets: &[dejavu_win::audio::RawPacket]| {
            for p in packets {
                log.push_str(&format!(
                    "{what} {:.6} {} {:#x} {}\n",
                    p.at - cap.origin,
                    p.frames,
                    p.flags,
                    if p.data.is_some() { "data" } else { "silent" }
                ));
            }
        };
        dump("endpoint", &cap.endpoint);
        dump("exclude", &cap.exclude);
        for (k, p) in cap.members.iter().enumerate() {
            dump(&format!("member{k}"), p);
        }
        let _ = std::fs::write(format!("{}_stamps.txt", stem.display()), log);
    }
    let mut result = analyse(&placed, &sum_qpc, &sum_cal, &x, &e);
    result.unstamped = unstamped;
    Ok(SumRun {
        result,
        act_ms: cap.act_ms,
        lags,
        moves,
        disturbed,
    })
}

fn fmt_opt(v: &[Option<f64>]) -> String {
    v.iter()
        .map(|d| d.map_or("missing".to_string(), |d| format!("{d:+.2}")))
        .collect::<Vec<_>>()
        .join(",")
}

fn fmt_holes(h: &[(usize, usize)]) -> Vec<String> {
    h.iter()
        .map(|(s, l)| format!("{:.1}ms@{:.1}ms", ms(*l as f64), ms(*s as f64)))
        .collect()
}

/// The lowest and highest of `v`, as `[lo,hi]`; `[none]` when empty.
fn fmt_range(v: &[f64]) -> String {
    if v.is_empty() {
        return "[none]".into();
    }
    let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!("[{lo:+.2},{hi:+.2}]")
}

fn print_endpoint_state() -> Option<bool> {
    let (name, sysfx_disabled) = dejavu_win::audio::default_render_effects();
    println!(
        "S1 endpoint {} effects {}",
        name.as_deref().unwrap_or("?"),
        match sysfx_disabled {
            Some(true) => "disabled (Disable_SysFx 1)",
            Some(false) => "enabled (Disable_SysFx 0)",
            None => "unknown (the endpoint has no Disable_SysFx value)",
        }
    );
    sysfx_disabled
}

/// `apps sum <n> [runs <r>] [out <dir>]`: spike S1. Each run starts n member children
/// (`apps member`: a sweep each, then one 1 kHz level tone and n-1 staggered 660 Hz
/// bursts, all at `TONE_PEAK_DUAL`), captures each member by include process loopback,
/// the exclude route (everything but an idle helper) and the default endpoint, all
/// against one QPC origin. Each member's lag against the endpoint capture is measured on
/// its sweep and taken off its stamps; the members are summed with a saturating add and
/// the sum's onsets, level and holes are compared with the endpoint capture. Prints one
/// `S1 run` line per run and an `S1 verdict` line.
fn sum(args: &[String]) -> ExitCode {
    let Some((n, runs, out)) = parse_sum(args) else {
        eprintln!("usage: apps sum <2..8> [runs <1..20>] [out <dir>]");
        return ExitCode::from(2);
    };
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    let sysfx_disabled = print_endpoint_state();
    if let Some(d) = &out {
        let _ = std::fs::create_dir_all(d);
    }
    let mut t = SumTally {
        runs,
        ..SumTally::default()
    };
    // A disturbed run (the audio engine glitched, `disturbance`) is printed, kept apart and
    // measured again, at most `runs` times in all; the verdict judges clean runs only.
    let mut attempts = 0;
    while t.wants_another_run(attempts) {
        let i = attempts;
        attempts += 1;
        if i > 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
        let wav = out.as_ref().map(|d| d.join(format!("s1_n{n}_r{i}")));
        // The exclude route leaves out an idle helper, so every member stays in it. A fresh
        // helper per run: `idle` sleeps at most 60 s, and a dead helper's PID could be
        // reused by a member child.
        let Some(mut helper) = spawn_piped(&exe, &["idle".into(), "60000".into()]) else {
            t.failed += 1;
            println!("S1 run n={n} i={i} NOT MEASURED: the exclude helper did not start");
            continue;
        };
        let result = if first_line(&mut helper) {
            sum_run(&exe, n, helper.id(), wav)
        } else {
            Err("the exclude helper did not report".to_string())
        };
        let _ = helper.kill();
        let _ = helper.wait();
        match result {
            Ok(run) => {
                let r = &run.result;
                t.add(r, &run.lags, run.disturbed.is_some());
                println!(
                    "S1 run n={n} i={i} {} act_ms {:.0} lag_ms [{}] score_min {:.2} sum_minus_endpoint_ms [{}] qpc_sum_minus_endpoint_ms [{}] exclude_minus_endpoint_ms [{}] stamp_moves [{}] level_sum_vs_endpoint_db {:+.2} level_exclude_vs_endpoint_db {:+.2} holes sum {} endpoint {} sum_only {:?} exclude_only {:?} unstamped {}",
                    run.disturbed
                        .as_ref()
                        .map_or("clean".to_string(), |d| format!(
                            "DISTURBED ({d}; not judged, measured again)"
                        )),
                    run.act_ms,
                    fmt_opt(&run.lags.iter().map(|l| l.map(|l| l.0)).collect::<Vec<_>>()),
                    run.lags
                        .iter()
                        .map(|l| l.map_or(0.0, |l| l.1))
                        .fold(f64::INFINITY, f64::min),
                    fmt_opt(&r.cal_vs_endpoint),
                    fmt_opt(&r.qpc_vs_endpoint),
                    fmt_opt(&r.exclude_vs_endpoint),
                    run.moves
                        .iter()
                        .map(|(c, w)| format!("{c}x{w:+.1}"))
                        .collect::<Vec<_>>()
                        .join(","),
                    r.level_db,
                    r.exclude_level_db,
                    r.sum_holes,
                    r.endpoint_holes,
                    fmt_holes(&r.unmatched_holes),
                    fmt_holes(&r.exclude_only_holes),
                    r.unstamped
                );
            }
            Err(e) => {
                t.failed += 1;
                println!("S1 run n={n} i={i} NOT MEASURED: {e}");
            }
        }
    }
    let (pass, level) = s1_verdict(&t, sysfx_disabled);
    let within = |bar: f64| t.onsets.iter().filter(|d| d.abs() <= bar).count();
    println!(
        "S1 verdict n={n} runs {}/{} onsets {} within_1ms {} within_2ms {} within_3ms {} worst_onset_ms {:.2} range_ms {} runs_within_1ms {} not_measured {} disturbed_runs_redone {} disturbed_range_ms {} missing_onsets {} uncalibrated {} lag_ms {} qpc_only_ms {} exclude_vs_endpoint_ms {} exclude_only_holes {} longest_ms {:.1} {level} sum_only_holes {} pass {pass}",
        t.measured,
        t.runs,
        t.onsets.len(),
        within(1.0),
        within(2.0),
        within(ONSET_BAR_MS),
        t.worst_onset(),
        fmt_range(&t.onsets),
        t.runs_within_1ms,
        t.failed,
        t.disturbed,
        fmt_range(&t.disturbed_onsets),
        t.missing,
        t.uncalibrated,
        fmt_range(&t.lags),
        fmt_range(&t.qpc),
        fmt_range(&t.exclude),
        t.exclude_holes,
        t.exclude_hole_ms,
        t.holes
    );
    ExitCode::SUCCESS
}

/// What the S1 runs of one `apps sum` added up to.
#[derive(Clone, Debug)]
struct SumTally {
    runs: usize,
    /// Runs measured clean, the ones the verdict judges.
    measured: usize,
    /// Runs that could not run (a member or the helper did not start, a read failed).
    failed: usize,
    /// Every onset of the calibrated sum against the endpoint capture in the clean runs, in
    /// ms.
    onsets: Vec<f64>,
    /// Runs whose every onset is within 1 ms.
    runs_within_1ms: usize,
    /// Runs in which the audio engine glitched (`disturbance`), and their onsets. A
    /// finding, not judged: each one is measured again. Whether a run is disturbed is
    /// read from the capture flags and stamps alone, never from its onsets.
    disturbed: usize,
    disturbed_onsets: Vec<f64>,
    /// Onsets not found in the calibrated sum or the endpoint capture.
    missing: usize,
    /// Members whose sweep could not be placed.
    uncalibrated: usize,
    /// Findings, not judged: the measured lags, the sum by QPC stamps alone and the
    /// exclude route, each against the endpoint capture.
    lags: Vec<f64>,
    qpc: Vec<f64>,
    exclude: Vec<f64>,
    lo_db: f64,
    hi_db: f64,
    holes: usize,
    /// A finding, not judged: the exclude route's holes the endpoint lacks, and the
    /// longest in ms.
    exclude_holes: usize,
    exclude_hole_ms: f64,
}

impl Default for SumTally {
    fn default() -> Self {
        SumTally {
            runs: 0,
            measured: 0,
            failed: 0,
            onsets: Vec::new(),
            runs_within_1ms: 0,
            disturbed: 0,
            disturbed_onsets: Vec::new(),
            missing: 0,
            uncalibrated: 0,
            lags: Vec::new(),
            qpc: Vec::new(),
            exclude: Vec::new(),
            lo_db: f64::INFINITY,
            hi_db: f64::NEG_INFINITY,
            holes: 0,
            exclude_holes: 0,
            exclude_hole_ms: 0.0,
        }
    }
}

impl SumTally {
    /// Adds one run. A disturbed run is a finding only: its onsets are kept apart and the
    /// run is measured again (`wants_another_run`).
    fn add(&mut self, r: &RunResult, lags: &[Option<(f64, f64)>], disturbed: bool) {
        let found: Vec<f64> = r.cal_vs_endpoint.iter().flatten().copied().collect();
        if disturbed {
            self.disturbed += 1;
            self.disturbed_onsets.extend(found);
            return;
        }
        self.measured += 1;
        self.missing += r.cal_vs_endpoint.len() - found.len();
        if found.len() == r.cal_vs_endpoint.len() && found.iter().all(|d| d.abs() <= 1.0) {
            self.runs_within_1ms += 1;
        }
        self.onsets.extend(found);
        self.uncalibrated += lags.iter().filter(|l| l.is_none()).count();
        self.lags.extend(lags.iter().flatten().map(|l| l.0));
        self.qpc.extend(r.qpc_vs_endpoint.iter().flatten());
        self.exclude.extend(r.exclude_vs_endpoint.iter().flatten());
        self.lo_db = self.lo_db.min(r.level_db);
        self.hi_db = self.hi_db.max(r.level_db);
        self.holes += r.unmatched_holes.len();
        self.exclude_holes += r.exclude_only_holes.len();
        for (_, l) in &r.exclude_only_holes {
            self.exclude_hole_ms = self.exclude_hole_ms.max(ms(*l as f64));
        }
    }

    /// Whether another run is owed after `attempts` runs: until `runs` runs are measured
    /// clean or could not run, and at most `runs` disturbed runs are measured again.
    fn wants_another_run(&self, attempts: usize) -> bool {
        self.measured + self.failed < self.runs && attempts < 2 * self.runs
    }

    fn worst_onset(&self) -> f64 {
        self.onsets.iter().map(|d| d.abs()).fold(0.0, f64::max)
    }
}

/// The S1 verdict and its level field: every run owed measured clean, every member calibrated,
/// every onset found and within `ONSET_BAR_MS` of the endpoint capture's, no hole the
/// endpoint lacks. The level bar holds only with effects off (Disable_SysFx 1); otherwise
/// the level is printed as not judged and left out of `pass`.
fn s1_verdict(t: &SumTally, sysfx_disabled: Option<bool>) -> (bool, String) {
    let judged = sysfx_disabled == Some(true);
    let level_ok = t.lo_db >= -LEVEL_BAR_DB && t.hi_db <= LEVEL_BAR_DB;
    let range = format!("level_db [{:+.2},{:+.2}]", t.lo_db, t.hi_db);
    let level = if judged {
        range
    } else {
        format!("{range} not judged (effects not disabled)")
    };
    let pass = t.measured == t.runs
        && t.runs > 0
        && t.missing == 0
        && t.uncalibrated == 0
        && !t.onsets.is_empty()
        && t.worst_onset() <= ONSET_BAR_MS
        && (!judged || level_ok)
        && t.holes == 0;
    (pass, level)
}

/// The shifts the tool proof applies to a real capture, in ms.
const PROVE_SHIFTS_MS: [f64; 4] = [0.27, 5.0, 20.0, -5.0];

/// What the two measuring tools read for one known shift: the envelope onset and the
/// lag measurement, each as its error against the shift in ms.
fn prove_shift(
    endpoint: &[i16],
    packets: &[dejavu_win::audio::RawPacket],
    origin: f64,
    len: usize,
    base: (f64, f64),
    shift_ms: f64,
) -> Option<(f64, f64)> {
    // A later copy: every stamp of the member moves by the shift.
    let (moved, _) = place(packets, origin - shift_ms / 1000.0, len);
    let moved = left(&moved);
    let onset = onset_first(&moved, 660.0)?;
    let lag = calibrate(endpoint, &moved)?;
    Some((
        ms(onset) - base.0 - shift_ms,
        ms(lag.frames) - base.1 - shift_ms,
    ))
}

/// `apps prove`: proves the S1 measuring tools on a real capture with a known offset. One
/// member (a sweep, then a 660 Hz burst) is captured twice, by endpoint loopback and by
/// include process loopback. The member's copy is then shifted in software by each of
/// `PROVE_SHIFTS_MS`, and both tools (the envelope onset and the lag measurement) must
/// read each shift within `PROVE_BAR_MS`.
fn prove() -> ExitCode {
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    print_endpoint_state();
    let cap = match capture_run(&exe, 1, 1, None) {
        Ok(c) => c,
        Err(e) => {
            println!("S1 prove NOT MEASURED: {e}");
            return ExitCode::SUCCESS;
        }
    };
    let (e, _) = place(&cap.endpoint, cap.origin, cap.len);
    let e = left(&e);
    let (m, _) = place(&cap.members[0], cap.origin, cap.len);
    let m = left(&m);
    let base = onset_first(&m, 660.0).zip(calibrate(&e, &m));
    let Some((own, lag)) = base else {
        println!("S1 prove NOT MEASURED: the member's sweep or burst was not captured");
        return ExitCode::SUCCESS;
    };
    let in_endpoint = onset_near(&e, 660.0, own.round() as usize);
    println!(
        "S1 prove base member_onset_ms {:.3} endpoint_onset_ms {} onset_lag_ms {} sweep_lag_ms {:.3} score {:.2}",
        ms(own),
        in_endpoint.map_or("missing".into(), |o| format!("{:.3}", ms(o))),
        in_endpoint.map_or("missing".into(), |o| format!("{:+.3}", ms(own - o))),
        ms(lag.frames),
        lag.score
    );
    let mut worst = 0.0f64;
    let mut read = 0;
    for shift in PROVE_SHIFTS_MS {
        match prove_shift(
            &e,
            &cap.members[0],
            cap.origin,
            cap.len,
            (ms(own), ms(lag.frames)),
            shift,
        ) {
            Some((onset_err, lag_err)) => {
                read += 1;
                worst = worst.max(onset_err.abs()).max(lag_err.abs());
                println!(
                    "S1 prove shift_ms {shift:+.2} onset_read_ms {:+.3} lag_read_ms {:+.3} onset_error_ms {onset_err:+.3} lag_error_ms {lag_err:+.3}",
                    shift + onset_err,
                    shift + lag_err
                );
            }
            None => println!("S1 prove shift_ms {shift:+.2} NOT READ"),
        }
    }
    let pass = read == PROVE_SHIFTS_MS.len() && in_endpoint.is_some() && worst <= PROVE_BAR_MS;
    println!(
        "S1 prove verdict shifts {read}/{} worst_error_ms {worst:.3} pass {pass}",
        PROVE_SHIFTS_MS.len()
    );
    ExitCode::SUCCESS
}

// ---- Spike S3: many include captures at once (P1d) ----

/// Include captures activated at the same time (the plan's "8 activated in parallel").
const S3_PARALLEL: usize = 8;
/// Bars (plan P1d): 8 activate within this long, in parallel.
const S3_ACTIVATE_BAR_MS: f64 = 5000.0;
/// The probe's own CPU while it reads, in percent of one core, at 8 members. The plan's
/// bar is 3 % of one 4500U core for the audio work: a pass here on a faster core does not
/// settle it, only the first PC's reading does.
const S3_CPU_BAR_PCT: f64 = 3.0;
/// Growth allowed between the warmed-up start and the end of a leg.
const S3_GROWTH_PCT: f64 = 5.0;
/// Slack on top of the percentage (handles, threads, bytes of heap).
const S3_SLACK: (f64, f64, f64) = (4.0, 2.0, 1_048_576.0);
/// A member whose activation takes this much longer than the median one, and at least
/// `S3_SLOW_MS`, delays the others (D-P5).
const S3_SLOW_FACTOR: f64 = 3.0;
const S3_SLOW_MS: f64 = 500.0;
/// A read pass over every capture that takes this long holds a 10 ms packet of every
/// other capture back (D-P5).
const S3_PASS_SLOW_MS: f64 = 10.0;
/// A burst is heard when a member's capture peaks above this (the burst peaks at 163).
const S3_HEARD_PEAK: i16 = 20;
/// A burst round: the probe asks one holder after the other for its burst, this far
/// apart, so that one burst sounds at a time.
const S3_BURST_STEP_MS: u64 = 250;
/// How long a round keeps listening after its last ask.
const S3_BURST_TAIL_MS: u64 = 600;
/// The captures run this long before the first usage reading; the first burst round
/// falls inside it.
const S3_WARM_MS: u64 = 5000;
/// A holder looks for a burst request and tops its stream up this often, and keeps this
/// much sound queued, so a burst sounds at most their sum after it was asked for.
const HOLD_TICK_MS: u64 = 20;
const HOLD_QUEUE_MS: u64 = 80;
/// How often the captures are read: the audio pump's tick (`run_pump` in `audio.rs`), so
/// the probe's CPU share is that of a pump reading n captures.
const S3_TICK_MS: u64 = 10;

/// `<n 1..=16> [secs <1..=1200>]`.
fn parse_includes(args: &[String]) -> Option<(usize, u64)> {
    let n: usize = args.first()?.parse().ok()?;
    if !(1..=16).contains(&n) {
        return None;
    }
    let secs = match args.get(1).map(String::as_str) {
        None => 600,
        Some("secs") => args
            .get(2)?
            .parse::<u64>()
            .ok()
            .filter(|s| (1..=1200).contains(s))?,
        Some(_) => return None,
    };
    Some((n, secs))
}

/// `<n 1..=16> [count <1..=5000>]`.
fn parse_rotate(args: &[String]) -> Option<(usize, usize, RotateMode)> {
    let n: usize = args.first()?.parse().ok()?;
    if !(1..=16).contains(&n) {
        return None;
    }
    let mut count = 1000;
    let mut mode = RotateMode::Capture;
    let mut i = 1;
    while i < args.len() {
        let value = args.get(i + 1)?;
        match args[i].as_str() {
            "count" => {
                count = value
                    .parse::<usize>()
                    .ok()
                    .filter(|c| (1..=20_000).contains(c))?
            }
            "mode" => {
                mode = match value.as_str() {
                    "capture" => RotateMode::Capture,
                    "threads" => RotateMode::Threads,
                    "serial" => RotateMode::Serial,
                    "raw" => RotateMode::Raw,
                    "leak" => RotateMode::Leak,
                    _ => return None,
                }
            }
            _ => return None,
        }
        i += 2;
    }
    Some((n, count, mode))
}

/// What one rotation round opens, to find where private bytes go (spike S3, C.5 open).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RotateMode {
    /// The buffer's path: `RawCapture::process` on an MTA thread per member, 8 at a time.
    Capture,
    /// The same threads and channels, with no activation in them.
    Threads,
    /// `RawCapture::process` one after the other on the probe's own thread.
    Serial,
    /// No DejaVu code: `ActivateAudioInterfaceAsync`, `Initialize`, `GetService`, `Start`,
    /// one `GetNextPacketSize`, `Stop` and release, written out here, one after the other.
    Raw,
    /// `Capture` that also keeps 64 bytes per activation: proves the slope sees a leak.
    Leak,
}

/// Bytes per activation the heap of a rotation may climb by: the least-squares slope of
/// the bytes in busy heap blocks (`heap_allocated`) after the warm-up. Measured (spike doc
/// C.5, X4): the buffer's path -0.5 to 3.7, a raw loop with no DejaVu code 1.2, and a
/// deliberate 64 byte leak per activation 64.0 to 66.0, so a quarter of that leak fails.
/// A leak under 16 bytes per activation passes: the bar sits above the noise (3.7) with
/// room to spare, and 16 bytes over 16,000 activations is 256 KB.
const S3_SLOPE_BAR: f64 = 16.0;
/// Busy heap bytes a reading must hold to count: the probe's own heap use (Rust's
/// allocator and COM run on the process heap) is far above this, so a reading under it
/// means `HeapWalk` saw nothing, and a flat line of nothing would pass any slope bar.
const S3_HEAP_FLOOR: f64 = 65_536.0;
/// Private bytes a rotation may gain over its run. They climb 20 to 200 bytes per
/// activation early on and level off (a raw loop with no DejaVu code does the same) while
/// the heap stays flat, so they are not judged by slope; this cap catches a capture or a
/// thread kept per round (8 per round, each far above 250 bytes). Not caught: memory kept
/// outside the heaps `HeapWalk` reads (`VirtualAlloc`, a heap that refuses `HeapLock`) at
/// under about 250 bytes per activation, which stays under the cap over 2,000 rounds. A
/// second-half slope test would not help: with no leak the halves swing from 7 to 215.
const S3_ROTATE_PRIVATE_SLACK: u64 = 4 * 1_048_576;

/// The least-squares slope of `y` over `x`; `None` with fewer than two distinct `x`.
fn slope(points: &[(f64, f64)]) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len() as f64;
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    if sxx == 0.0 {
        return None;
    }
    let sxy: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    Some(sxy / sxx)
}

/// A rotation passes the slope bar only with a slope read.
fn rotate_slope_ok(slope: Option<f64>) -> bool {
    slope.is_some_and(|s| s < S3_SLOPE_BAR)
}

/// The heap gauge saw the heap: every reading at least `S3_HEAP_FLOOR` (a heap that could
/// not be walked reads 0), and at least two of them.
fn heap_gauge_ok(points: &[(f64, f64)]) -> bool {
    points.len() >= 2 && points.iter().all(|p| p.1 >= S3_HEAP_FLOOR)
}

/// A holder's sound: silence, and one burst (`BURST_MS` at `TONE_PEAK_DUAL`) from the
/// frame it was asked at.
#[derive(Debug, Default)]
struct HoldTone {
    from: Option<u64>,
}

impl HoldTone {
    fn burst_frames() -> u64 {
        BURST_MS as u64 * RATE as u64 / 1000
    }

    /// Starts a burst at frame `n`. A request that arrives while a burst still sounds is
    /// dropped, so a burst is never cut or restarted.
    fn ask(&mut self, n: u64) {
        if !self.from.is_some_and(|f| n < f + Self::burst_frames()) {
            self.from = Some(n);
        }
    }

    fn sample(&self, n: u64) -> i16 {
        use std::f64::consts::TAU;
        match self.from {
            Some(f) if (f..f + Self::burst_frames()).contains(&n) => {
                ((TAU * 660.0 * (n - f) as f64 / RATE as f64).sin() * testutil::TONE_PEAK_DUAL)
                    as i16
            }
            _ => 0,
        }
    }
}

/// Whether the next holder (`asked` were asked so far, of `n`) is due its burst, `ms`
/// into a round.
fn burst_due(asked: usize, n: usize, ms: u64) -> bool {
    asked < n && ms >= asked as u64 * S3_BURST_STEP_MS
}

/// How long a burst round of `n` holders lasts.
fn burst_round_ms(n: usize) -> u64 {
    n.saturating_sub(1) as u64 * S3_BURST_STEP_MS + BURST_MS as u64 + S3_BURST_TAIL_MS
}

/// `apps hold <ms>`: a silent render stream on the default output for `ms`, so the
/// process has an active session. Each line on stdin makes it play one burst. The probe
/// that started it asks for the bursts after its captures are open, one holder at a
/// time. The holder ends when its stdin closes, so it never outlives that probe.
fn hold_child(ms: u64) -> ExitCode {
    use dejavu_core::audio_math::{
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, waveformatex,
    };
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, WAVEFORMATEX,
    };
    #[repr(C, align(8))]
    struct Format([u8; 18]);
    let total = ms * RATE as u64 / 1000;
    let queue = HOLD_QUEUE_MS * RATE as u64 / 1000;
    let asked = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(AtomicBool::new(false));
    {
        let (asked, closed) = (asked.clone(), closed.clone());
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                if line.is_err() {
                    break;
                }
                asked.store(true, Ordering::SeqCst);
            }
            closed.store(true, Ordering::SeqCst);
        });
    }
    let _com = ComGuard::mta();
    let format = Format(waveformatex());
    let run = || -> Result<()> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                format.0.as_ptr() as *const WAVEFORMATEX,
                None,
            )?;
            let render: IAudioRenderClient = client.GetService()?;
            let size = client.GetBufferSize()? as u64;
            client.Start()?;
            {
                use std::io::Write;
                println!("playing");
                let _ = std::io::stdout().flush();
            }
            let mut tone = HoldTone::default();
            let mut n: u64 = 0;
            while n < total && !closed.load(Ordering::SeqCst) {
                if asked.swap(false, Ordering::SeqCst) {
                    tone.ask(n);
                }
                let padding = client.GetCurrentPadding()? as u64;
                let fill = queue.min(size).saturating_sub(padding).min(total - n) as u32;
                if fill > 0 {
                    let data = render.GetBuffer(fill)? as *mut i16;
                    for f in 0..fill as usize {
                        let v = tone.sample(n);
                        // SAFETY: GetBuffer handed over `fill` stereo 16-bit frames.
                        *data.add(2 * f) = v;
                        *data.add(2 * f + 1) = v;
                        n += 1;
                    }
                    render.ReleaseBuffer(fill, 0)?;
                }
                std::thread::sleep(Duration::from_millis(HOLD_TICK_MS));
            }
            let _ = client.Stop();
        }
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hold: {e}");
            ExitCode::from(1)
        }
    }
}

/// This process's handles, threads, private bytes and CPU time (user + kernel, seconds).
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    handles: u32,
    threads: u32,
    private: u64,
    cpu_s: f64,
}

fn filetime_seconds(f: windows::Win32::Foundation::FILETIME) -> f64 {
    (((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64) as f64 / 1e7
}

fn usage() -> Usage {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
    };
    let mut u = Usage::default();
    unsafe {
        let me = GetCurrentProcess();
        let _ = GetProcessHandleCount(me, &mut u.handles);
        let mut c = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(
            me,
            (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            c.cb,
        )
        .is_ok()
        {
            u.private = c.PrivateUsage as u64;
        }
        let (mut a, mut b, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        if GetProcessTimes(me, &mut a, &mut b, &mut kernel, &mut user).is_ok() {
            u.cpu_s = filetime_seconds(kernel) + filetime_seconds(user);
        }
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) {
            let mut e = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let pid = std::process::id();
            let mut ok = Thread32First(snap, &mut e).is_ok();
            while ok {
                if e.th32OwnerProcessID == pid {
                    u.threads += 1;
                }
                ok = Thread32Next(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
    }
    u
}

/// CPU time (user + kernel, seconds) of process `pid`, when it can be opened.
fn cpu_seconds(pid: u32) -> Option<f64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut a, mut b, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let read = GetProcessTimes(process, &mut a, &mut b, &mut kernel, &mut user);
        let _ = CloseHandle(process);
        read.ok()?;
        Some(filetime_seconds(kernel) + filetime_seconds(user))
    }
}

/// Every audio engine process (`audiodg`) with its CPU time so far: the engine's side of
/// the streams and captures, which the probe's own CPU time does not show.
fn engine_cpu() -> Vec<(u32, f64)> {
    native::process_rows()
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, _, name)| dejavu_core::apps::app_key(name).as_deref() == Some("audiodg"))
        .filter_map(|(pid, _, _)| Some((pid, cpu_seconds(pid)?)))
        .collect()
}

/// CPU seconds the engine processes spent between two readings. `None` when there is no
/// reading or an engine process started or ended in between: the difference would be
/// that of a different set of processes.
fn engine_cpu_between(a: &[(u32, f64)], b: &[(u32, f64)]) -> Option<f64> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut sum = 0.0;
    for (pid, before) in a {
        let (_, after) = b.iter().find(|(p, _)| p == pid)?;
        sum += after - before;
    }
    Some(sum)
}

fn pct_text(seconds: Option<f64>, wall: f64) -> String {
    match seconds {
        Some(s) => format!("{:.3}", s / wall * 100.0),
        None => "n/a".into(),
    }
}

/// `end` grew past `start` by more than `pct` percent plus `slack`.
fn grew(start: f64, end: f64, pct: f64, slack: f64) -> bool {
    end > start * (1.0 + pct / 100.0) + slack
}

/// Names what grew between two readings (handles, threads, private bytes); empty when
/// nothing did.
fn growth(a: &Usage, b: &Usage) -> Vec<&'static str> {
    let mut v = Vec::new();
    if grew(
        a.handles as f64,
        b.handles as f64,
        S3_GROWTH_PCT,
        S3_SLACK.0,
    ) {
        v.push("handles");
    }
    if grew(
        a.threads as f64,
        b.threads as f64,
        S3_GROWTH_PCT,
        S3_SLACK.1,
    ) {
        v.push("threads");
    }
    if grew(
        a.private as f64,
        b.private as f64,
        S3_GROWTH_PCT,
        S3_SLACK.2,
    ) {
        v.push("private bytes");
    }
    v
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    match s.len() {
        0 => 0.0,
        n if n % 2 == 1 => s[n / 2],
        n => (s[n / 2 - 1] + s[n / 2]) / 2.0,
    }
}

/// Whether one activation delays the rest: the slowest is `S3_SLOW_FACTOR` times the
/// median and at least `S3_SLOW_MS`.
fn slow_client(each_ms: &[f64]) -> bool {
    let max = each_ms.iter().copied().fold(0.0, f64::max);
    max >= S3_SLOW_MS && max > S3_SLOW_FACTOR * median(each_ms)
}

/// One leg's readings.
#[derive(Debug, Clone, Default)]
struct S3Leg {
    n: usize,
    failures: usize,
    /// Wall time of the first parallel batch.
    batch_ms: f64,
    /// The probe's own CPU while it read, in percent of one core.
    cpu_pct: f64,
    /// Members whose burst the capture heard right after it opened, and again after the
    /// leg's hold.
    heard: usize,
    heard_end: usize,
    growth: Vec<&'static str>,
}

/// The verdict of one `includes` leg: no failure, a batch of 8 within the bar, the
/// probe's CPU within the bar at 8 members (the count the plan's bar names), every member
/// heard at the start and at the end, no growth.
fn s3_verdict(l: &S3Leg) -> (bool, String) {
    let mut why = Vec::new();
    if l.failures > 0 {
        why.push(format!("{} activation failures", l.failures));
    }
    if l.n >= S3_PARALLEL && l.batch_ms > S3_ACTIVATE_BAR_MS {
        why.push(format!(
            "8 activate in {:.0} ms (bar {S3_ACTIVATE_BAR_MS:.0})",
            l.batch_ms
        ));
    }
    if l.n == S3_PARALLEL && l.cpu_pct > S3_CPU_BAR_PCT {
        why.push(format!(
            "probe cpu {:.2} % (bar {S3_CPU_BAR_PCT})",
            l.cpu_pct
        ));
    }
    let open = l.n.saturating_sub(l.failures);
    if l.heard < open {
        why.push(format!("{} of {} heard", l.heard, l.n));
    }
    if l.heard_end < open {
        why.push(format!("{} of {} heard at the end", l.heard_end, l.n));
    }
    if !l.growth.is_empty() {
        why.push(format!("grew: {}", l.growth.join(", ")));
    }
    (why.is_empty(), why.join("; "))
}

/// Starts `n` silent holders, each with a pipe to ask it for its burst, and waits for
/// each one's first line.
fn start_holders(
    exe: &std::path::Path,
    n: usize,
    ms: u64,
) -> std::result::Result<Vec<std::process::Child>, String> {
    let mut kids = Vec::new();
    for _ in 0..n {
        let spawned = Command::new(exe)
            .args(["apps", "hold", &ms.to_string()])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn();
        match spawned {
            Ok(c) => kids.push(c),
            Err(_) => break,
        }
    }
    if kids.len() != n || !kids.iter_mut().all(first_line) {
        kill_all(&mut kids);
        return Err("a holder did not start".into());
    }
    Ok(kids)
}

type S3Captures = Vec<(usize, dejavu_win::audio::RawCapture)>;

/// Opens an include capture of each pid, at most `S3_PARALLEL` at a time, each on an MTA
/// thread of its own. Returns the captures that opened (with their index), each one's time
/// in ms (`None` for a failure) and the wall time of the first batch.
fn activate_parallel(pids: &[u32]) -> (S3Captures, Vec<Option<f64>>, f64) {
    use dejavu_win::audio::RawCapture;
    use dejavu_win::com::MtaSend;
    let mut caps = Vec::new();
    let mut times: Vec<Option<f64>> = vec![None; pids.len()];
    let mut first_batch = 0.0;
    for (b, batch) in pids.chunks(S3_PARALLEL).enumerate() {
        let began = std::time::Instant::now();
        let handles: Vec<_> = batch
            .iter()
            .enumerate()
            .map(|(j, &pid)| {
                let i = b * S3_PARALLEL + j;
                let (tx, rx) = std::sync::mpsc::channel();
                let h = dejavu_win::com::spawn_mta("s3-activate", move || {
                    let t = std::time::Instant::now();
                    let r = RawCapture::process(pid, true);
                    // The capture is made on this MTA thread and read on the probe's
                    // main thread, which is in the MTA too (`ComGuard::mta`).
                    let _ = tx.send(MtaSend((r, t.elapsed().as_secs_f64() * 1000.0)));
                });
                (i, h, rx)
            })
            .collect();
        for (i, h, rx) in handles {
            if let Ok(MtaSend((Ok(c), ms))) = rx.recv() {
                times[i] = Some(ms);
                caps.push((i, c));
            }
            let _ = h.join();
        }
        if b == 0 {
            first_batch = began.elapsed().as_secs_f64() * 1000.0;
        }
    }
    (caps, times, first_batch)
}

/// Reads what one capture holds and raises its member's peak. False when the read failed.
fn read_one(
    capture: &mut dejavu_win::audio::RawCapture,
    scratch: &mut Vec<dejavu_win::audio::RawPacket>,
    peak: &mut i16,
) -> bool {
    scratch.clear();
    if capture.read(scratch).is_err() {
        return false;
    }
    for p in scratch.iter() {
        if let Some(d) = &p.data {
            let m = d.iter().map(|s| s.saturating_abs()).max().unwrap_or(0);
            *peak = (*peak).max(m);
        }
    }
    true
}

/// One burst round: asks each holder in turn for its burst, `S3_BURST_STEP_MS` apart,
/// and reads the captures meanwhile. Returns each member's peak over the round and
/// whether every read worked. The captures are open before the first ask, so no burst
/// can sound before its capture listens.
fn burst_round(
    kids: &mut [std::process::Child],
    caps: &mut S3Captures,
    scratch: &mut Vec<dejavu_win::audio::RawPacket>,
) -> (Vec<i16>, bool) {
    use std::io::Write;
    let n = kids.len();
    let mut peak = vec![0i16; n];
    let mut ok = true;
    let mut asked = 0;
    let began = std::time::Instant::now();
    loop {
        let ms = began.elapsed().as_millis() as u64;
        if ms >= burst_round_ms(n) {
            break;
        }
        if burst_due(asked, n, ms) {
            if let Some(pipe) = kids[asked].stdin.as_mut() {
                let _ = pipe.write_all(b"burst\n");
                let _ = pipe.flush();
            }
            asked += 1;
        }
        for (i, c) in caps.iter_mut() {
            ok &= read_one(c, scratch, &mut peak[*i]);
        }
        std::thread::sleep(Duration::from_millis(S3_TICK_MS));
    }
    (peak, ok)
}

fn heard_count(peak: &[i16]) -> usize {
    peak.iter().filter(|p| **p > S3_HEARD_PEAK).count()
}

/// `apps includes <n> [secs <s>]`: one leg of the spike. In order: the holders start
/// (silent streams), the engine's CPU is read without captures, the captures open in
/// parallel, a burst round shows every capture hears its member, the captures are read
/// for `s` seconds, and a second burst round shows they still hear.
fn includes(args: &[String]) -> ExitCode {
    use dejavu_win::audio::RawPacket;
    use std::time::Instant;
    let Some((n, secs)) = parse_includes(args) else {
        eprintln!("usage: apps includes <1..16> [secs <1..1200>]");
        return ExitCode::from(2);
    };
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    let base_secs = (secs / 4).clamp(2, 30);
    let mut kids = match start_holders(&exe, n, (secs + base_secs + 120) * 1000) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let pids: Vec<u32> = kids.iter().map(|c| c.id()).collect();

    // The engine with the n silent streams and no capture.
    let (base0, base_at) = (engine_cpu(), Instant::now());
    std::thread::sleep(Duration::from_secs(base_secs));
    let base = engine_cpu_between(&base0, &engine_cpu());
    let base_wall = base_at.elapsed().as_secs_f64().max(0.001);

    let (mut caps, times, batch_ms) = activate_parallel(&pids);
    let opened = Instant::now();
    let failures = times.iter().filter(|t| t.is_none()).count();
    let mut scratch: Vec<RawPacket> = Vec::new();
    let mut idle = vec![0i16; n];
    let (first, mut reads_ok) = burst_round(&mut kids, &mut caps, &mut scratch);
    while opened.elapsed() < Duration::from_millis(S3_WARM_MS) {
        for (i, c) in caps.iter_mut() {
            reads_ok &= read_one(c, &mut scratch, &mut idle[*i]);
        }
        std::thread::sleep(Duration::from_millis(S3_TICK_MS));
    }

    let (u0, e0, t0) = (usage(), engine_cpu(), Instant::now());
    let (mut read_max, mut pass_max) = (0.0f64, 0.0f64);
    let (mut passes, mut slow_passes) = (0u64, 0u64);
    while t0.elapsed() < Duration::from_secs(secs) {
        let pass = Instant::now();
        for (i, c) in caps.iter_mut() {
            let one = Instant::now();
            reads_ok &= read_one(c, &mut scratch, &mut idle[*i]);
            read_max = read_max.max(one.elapsed().as_secs_f64() * 1000.0);
        }
        let ms = pass.elapsed().as_secs_f64() * 1000.0;
        pass_max = pass_max.max(ms);
        passes += 1;
        slow_passes += u64::from(ms >= S3_PASS_SLOW_MS);
        std::thread::sleep(Duration::from_millis(S3_TICK_MS));
    }
    let (end, e1) = (usage(), engine_cpu());
    let wall = t0.elapsed().as_secs_f64().max(0.001);

    let (last, last_ok) = burst_round(&mut kids, &mut caps, &mut scratch);
    reads_ok &= last_ok;
    drop(caps);
    kill_all(&mut kids);

    let each: Vec<f64> = times.iter().flatten().copied().collect();
    let leg = S3Leg {
        n,
        failures: failures + usize::from(!reads_ok),
        batch_ms,
        cpu_pct: (end.cpu_s - u0.cpu_s) / wall * 100.0,
        heard: heard_count(&first),
        heard_end: heard_count(&last),
        growth: growth(&u0, &end),
    };
    println!(
        "S3 n={n} secs {secs} activated {}/{n} batch_ms {batch_ms:.0} each_ms median {:.0} max {:.0} slow_activation {} read_ms max {read_max:.3} pass_ms max {pass_max:.3} slow_passes {slow_passes}/{passes} probe_cpu_pct {:.3} engine_cpu_pct {} engine_base_pct {} heard {}/{n} heard_end {}/{n} handles {} -> {} threads {} -> {} private {} -> {}",
        n - failures,
        median(&each),
        each.iter().copied().fold(0.0, f64::max),
        slow_client(&each),
        leg.cpu_pct,
        pct_text(engine_cpu_between(&e0, &e1), wall),
        pct_text(base, base_wall),
        leg.heard,
        leg.heard_end,
        u0.handles,
        end.handles,
        u0.threads,
        end.threads,
        u0.private,
        end.private
    );
    let (pass, why) = s3_verdict(&leg);
    println!("S3 verdict n={n} pass {pass} {why}");
    ExitCode::SUCCESS
}

/// `apps rotate <n> [count <c>] [mode capture|threads|serial|raw|leak]`: `c` rounds of open n,
/// read a moment, close. The holders stay silent throughout. Private bytes are read every
/// `S3_SAMPLE_EVERY` rounds after the warm-up and their least-squares slope per activation
/// is printed beside the slope of the bytes in busy heap blocks, which the verdict judges
/// (`S3_SLOPE_BAR`); every buffer the loop fills is allocated before the first reading.
fn rotate(args: &[String]) -> ExitCode {
    use dejavu_win::audio::RawPacket;
    let Some((n, count, mode)) = parse_rotate(args) else {
        eprintln!(
            "usage: apps rotate <1..16> [count <1..20000>] [mode capture|threads|serial|raw|leak]"
        );
        return ExitCode::from(2);
    };
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    let mut kids = match start_holders(&exe, n, 3_600_000) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let pids: Vec<u32> = kids.iter().map(|c| c.id()).collect();
    let warm = (count / 20).clamp(1, 200);
    let mut failures = 0;
    let mut each_all: Vec<f64> = Vec::with_capacity(n * count);
    let mut samples: Vec<(f64, f64)> = Vec::with_capacity(count / S3_SAMPLE_EVERY + 2);
    let mut heap: Vec<(f64, f64)> = Vec::with_capacity(count / S3_SAMPLE_EVERY + 2);
    let mut base = None;
    let began = std::time::Instant::now();
    let mut scratch: Vec<RawPacket> = Vec::with_capacity(64);
    let mut peak = 0i16;
    for round in 0..count {
        if round >= warm && (round - warm) % S3_SAMPLE_EVERY == 0 {
            let u = usage();
            samples.push(((round * n) as f64, u.private as f64));
            heap.push(((round * n) as f64, heap_allocated() as f64));
            if base.is_none() {
                base = Some(u);
            }
        }
        match mode {
            RotateMode::Capture | RotateMode::Serial | RotateMode::Leak => {
                let (mut caps, times) = if mode != RotateMode::Serial {
                    let (c, t, _) = activate_parallel(&pids);
                    (c, t)
                } else {
                    activate_serial(&pids)
                };
                failures += times.iter().filter(|t| t.is_none()).count();
                each_all.extend(times.iter().flatten());
                if mode == RotateMode::Leak {
                    for _ in 0..caps.len() {
                        // `black_box`: an allocation nothing reads is removed at opt-level 2.
                        std::hint::black_box(Box::leak(Box::new([0u8; 64])));
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
                for (_, c) in caps.iter_mut() {
                    if !read_one(c, &mut scratch, &mut peak) {
                        failures += 1;
                    }
                }
                drop(caps);
            }
            RotateMode::Threads => {
                let times = threads_only(&pids);
                failures += times.iter().filter(|t| t.is_none()).count();
                each_all.extend(times.iter().flatten());
                std::thread::sleep(Duration::from_millis(20));
            }
            RotateMode::Raw => {
                let mut open = Vec::with_capacity(n);
                for &pid in &pids {
                    let t = std::time::Instant::now();
                    match raw::open(pid) {
                        Ok(c) => {
                            each_all.push(t.elapsed().as_secs_f64() * 1000.0);
                            open.push(c);
                        }
                        Err(_) => failures += 1,
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
                for c in &open {
                    if !c.poll() {
                        failures += 1;
                    }
                }
                drop(open);
            }
        }
    }
    let end = usage();
    samples.push(((count * n) as f64, end.private as f64));
    heap.push(((count * n) as f64, heap_allocated() as f64));
    kill_all(&mut kids);
    let a = base.unwrap_or(end);
    let mut grown = growth(&a, &end);
    if end.private.saturating_sub(a.private) <= S3_ROTATE_PRIVATE_SLACK {
        grown.retain(|g| *g != "private bytes");
    }
    let per = slope(&samples);
    let per_heap = slope(&heap);
    let mode_word = format!("{mode:?}").to_lowercase();
    println!(
        "S3 rotate n={n} mode {mode_word} rounds {count} in {:.0} s failures {failures} each_ms median {:.0} max {:.0} handles {} -> {} threads {} -> {} private {} -> {} slope_bytes_per_activation {} heap_slope_bytes_per_activation {} samples {}",
        began.elapsed().as_secs_f64(),
        median(&each_all),
        each_all.iter().copied().fold(0.0, f64::max),
        a.handles,
        end.handles,
        a.threads,
        end.threads,
        a.private,
        end.private,
        per.map_or("n/a".into(), |s| format!("{s:.1}")),
        per_heap.map_or("n/a".into(), |s| format!("{s:.1}")),
        samples.len()
    );
    let half = samples.len() / 2;
    let text = |s: Option<f64>| s.map_or("n/a".into(), |s| format!("{s:.1}"));
    println!(
        "S3 rotate halves slope first {} second {} heap first {} second {}",
        text(slope(&samples[..half])),
        text(slope(&samples[half..])),
        text(slope(&heap[..half])),
        text(slope(&heap[half..]))
    );
    let gauge_ok = heap_gauge_ok(&heap);
    let slope_ok = gauge_ok && rotate_slope_ok(per_heap);
    let pass = failures == 0 && grown.is_empty() && slope_ok;
    let lowest = heap.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    println!(
        "S3 rotate verdict pass {pass} grew [{}] heap slope_ok {slope_ok}{} (bar {S3_SLOPE_BAR} bytes per activation, lowest heap reading {lowest:.0})",
        grown.join(", "),
        if gauge_ok { "" } else { " gauge blind" }
    );
    ExitCode::SUCCESS
}

/// Bytes in busy blocks of every heap of this process, by `HeapWalk`: what was asked for
/// and not freed, without the commit steps that make private bytes jump. A heap that
/// cannot be locked is left out; with none locked it reads 0, which `heap_gauge_ok` fails.
fn heap_allocated() -> u64 {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Memory::{
        GetProcessHeaps, HeapLock, HeapUnlock, HeapWalk, PROCESS_HEAP_ENTRY,
    };
    /// `PROCESS_HEAP_ENTRY_BUSY`.
    const BUSY: u16 = 0x0004;
    let mut heaps = [HANDLE::default(); 64];
    let count = unsafe { GetProcessHeaps(&mut heaps) } as usize;
    let mut total = 0u64;
    for &h in &heaps[..count.min(heaps.len())] {
        if unsafe { HeapLock(h) }.is_err() {
            continue;
        }
        let mut e = PROCESS_HEAP_ENTRY::default();
        while unsafe { HeapWalk(h, &mut e) }.is_ok() {
            if e.wFlags & BUSY != 0 {
                total += e.cbData as u64;
            }
        }
        let _ = unsafe { HeapUnlock(h) };
    }
    total
}

/// Rounds between two private byte readings of a rotation.
const S3_SAMPLE_EVERY: usize = 25;

/// `RawCapture::process` for each pid, one after the other on this thread.
fn activate_serial(pids: &[u32]) -> (S3Captures, Vec<Option<f64>>) {
    use dejavu_win::audio::RawCapture;
    let mut caps = Vec::with_capacity(pids.len());
    let mut times = vec![None; pids.len()];
    for (i, &pid) in pids.iter().enumerate() {
        let t = std::time::Instant::now();
        if let Ok(c) = RawCapture::process(pid, true) {
            times[i] = Some(t.elapsed().as_secs_f64() * 1000.0);
            caps.push((i, c));
        }
    }
    (caps, times)
}

/// `activate_parallel`'s threads and channels with nothing activated in them.
fn threads_only(pids: &[u32]) -> Vec<Option<f64>> {
    let mut times: Vec<Option<f64>> = vec![None; pids.len()];
    for (b, batch) in pids.chunks(S3_PARALLEL).enumerate() {
        let handles: Vec<_> = batch
            .iter()
            .enumerate()
            .map(|(j, _)| {
                let i = b * S3_PARALLEL + j;
                let (tx, rx) = std::sync::mpsc::channel();
                let h = dejavu_win::com::spawn_mta("s3-activate", move || {
                    let t = std::time::Instant::now();
                    let _ = tx.send(t.elapsed().as_secs_f64() * 1000.0);
                });
                (i, h, rx)
            })
            .collect();
        for (i, h, rx) in handles {
            if let Ok(ms) = rx.recv() {
                times[i] = Some(ms);
            }
            let _ = h.join();
        }
    }
    times
}

/// Include process loopback written out with no DejaVu code, for the rotation's `raw`
/// mode: is the growth ours or the system's?
mod raw {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, ActivateAudioInterfaceAsync,
        IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
        IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
        WAVEFORMATEX,
    };
    use windows::Win32::System::Com::BLOB;
    use windows::Win32::System::Com::IAgileObject;
    use windows::Win32::System::Com::IAgileObject_Impl;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{Error, HRESULT, IUnknown, Interface, Ref, Result, implement, w};

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct Done(HANDLE);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
        fn ActivateCompleted(
            &self,
            _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> Result<()> {
            unsafe { SetEvent(self.0) }
        }
    }

    impl IAgileObject_Impl for Done_Impl {}

    pub struct Open {
        client: IAudioClient,
        capture: IAudioCaptureClient,
    }

    impl Open {
        /// One `GetNextPacketSize`: the stream answers.
        pub fn poll(&self) -> bool {
            unsafe { self.capture.GetNextPacketSize() }.is_ok()
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            let _ = unsafe { self.client.Stop() };
        }
    }

    /// Include loopback of `pid`, started.
    pub fn open(pid: u32) -> Result<Open> {
        // AUDIOCLIENT_ACTIVATION_PARAMS: PROCESS_LOOPBACK, pid, include tree.
        let mut params = [0u8; 12];
        params[0..4].copy_from_slice(&1i32.to_le_bytes());
        params[4..8].copy_from_slice(&(pid as i32).to_le_bytes());
        let mut variant = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        unsafe {
            let inner = &mut *variant.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: 12,
                pBlobData: params.as_mut_ptr(),
            };
        }
        let event = unsafe { CreateEventW(None, false, false, None)? };
        // Set when the handler is forgotten on a timeout: it may still call `SetEvent`, so
        // the event is leaked with it rather than closed under it.
        let mut forgotten = false;
        let result = (|| {
            let handler: IActivateAudioInterfaceCompletionHandler = Done(event).into();
            let operation = unsafe {
                ActivateAudioInterfaceAsync(
                    w!("VAD\\Process_Loopback"),
                    &IAudioClient::IID,
                    Some(&*variant as *const PROPVARIANT),
                    &handler,
                )?
            };
            if unsafe { WaitForSingleObject(event, 5000) } != WAIT_OBJECT_0 {
                // Never seen in the rotations; leak rather than free under the service.
                std::mem::forget(operation);
                std::mem::forget(handler);
                forgotten = true;
                return Err(Error::from(HRESULT(0x8000_000Au32 as i32)));
            }
            let mut hr = HRESULT(0);
            let mut activated: Option<IUnknown> = None;
            unsafe { operation.GetActivateResult(&mut hr, &mut activated)? };
            hr.ok()?;
            let client: IAudioClient = activated
                .ok_or_else(|| Error::from(HRESULT(0x8000_4003u32 as i32)))?
                .cast()?;
            let format = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 192_000,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0x0002_0000, // AUDCLNT_STREAMFLAGS_LOOPBACK
                    2_000_000,
                    0,
                    &format,
                    None,
                )?;
            }
            let capture: IAudioCaptureClient = unsafe { client.GetService()? };
            unsafe { client.Start()? };
            Ok(Open { client, capture })
        })();
        if !forgotten {
            let _ = unsafe { CloseHandle(event) };
        }
        result
    }
}

// ---- Spike S8: an app on an endpoint that is not the default (P1e) ----

/// S4's bound for an Own track against an endpoint track 1 (design section 5): 15 ms. The
/// exclude route's 10 ms and the sum route's 5 ms are counted and printed beside it.
const S8_BAR_MS: f64 = 15.0;
const S8_TIGHTER_MS: [f64; 2] = [10.0, 5.0];
/// The include capture's stamp lag the buffer writes side tracks at before one is measured
/// (`VAD_STAMP_LAG_FRAMES` in `audio.rs`, 38 ms).
const S8_DEFAULT_LAG_MS: f64 = 38.0;
/// A burst counts as heard above this peak (as S3).
const S8_HEARD_PEAK: i16 = 20;

/// `[device <id>] [runs <1..20>]`: the endpoint (`None`: the Chat endpoint) and the number
/// of runs (default 10, S4's count).
fn parse_routed(args: &[String]) -> Option<(Option<String>, usize)> {
    let mut device = None;
    let mut runs = 10;
    let mut i = 0;
    while i < args.len() {
        match (args[i].as_str(), args.get(i + 1)) {
            ("device", Some(id)) if !id.is_empty() => device = Some(id.clone()),
            ("runs", Some(r)) => runs = r.parse::<usize>().ok().filter(|r| (1..=20).contains(r))?,
            _ => return None,
        }
        i += 2;
    }
    Some((device, runs))
}

/// One run of `routed`: the include capture of the app against the loopback of the endpoint
/// the app plays on.
#[derive(Debug, Clone, Default)]
struct S8Run {
    /// The include capture holds the app's burst.
    heard: bool,
    /// The include onset minus the endpoint loopback's, in ms: by the stamps, with the
    /// default stamp lag taken off, and with the lag measured on the sweep taken off.
    raw_ms: Option<f64>,
    default_lag_ms: Option<f64>,
    calibrated_ms: Option<f64>,
    /// The measured lag (ms) and its match score.
    lag: Option<(f64, f64)>,
    /// The default endpoint's loopback also holds the burst (the mixer re-renders it
    /// there), a finding that is not judged.
    on_default: bool,
    disturbed: Option<String>,
}

/// The verdict over the clean runs: every run heard, every calibrated onset read, and
/// every calibrated onset within `S8_BAR_MS`. A disturbed run is not judged; fewer than
/// `want` clean runs is a failure, not a pass.
fn s8_verdict(runs: &[S8Run], want: usize) -> (bool, String) {
    let clean: Vec<&S8Run> = runs.iter().filter(|r| r.disturbed.is_none()).collect();
    let mut why = Vec::new();
    if clean.len() < want {
        why.push(format!("{} of {want} clean runs", clean.len()));
    }
    let deaf = clean.iter().filter(|r| !r.heard).count();
    if deaf > 0 {
        why.push(format!("{deaf} runs did not hear the app"));
    }
    let unread = clean
        .iter()
        .filter(|r| r.heard && r.calibrated_ms.is_none())
        .count();
    if unread > 0 {
        why.push(format!("{unread} runs without a usable calibration"));
    }
    let out = clean
        .iter()
        .filter_map(|r| r.calibrated_ms)
        .filter(|d| d.abs() > S8_BAR_MS)
        .count();
    if out > 0 {
        why.push(format!("{out} runs beyond {S8_BAR_MS} ms"));
    }
    (why.is_empty(), why.join("; "))
}

/// Clean runs whose default-lag onset (the figure the sweep calibration did not touch) is
/// within `bar` ms. Counted beside the calibrated figures, not gated: the 38 ms default is
/// only the lag used before one is measured.
fn s8_default_within(runs: &[S8Run], bar: f64) -> usize {
    runs.iter()
        .filter(|r| r.disturbed.is_none())
        .filter_map(|r| r.default_lag_ms)
        .filter(|d| d.abs() <= bar)
        .count()
}

/// The id and name of SteelSeries Sonar's Chat endpoint: the render endpoint that is not
/// the default and whose name says Chat.
fn chat_endpoint() -> Option<(String, String)> {
    output_devices()
        .into_iter()
        .find(|d| !d.is_default && d.name.to_lowercase().contains("chat"))
        .map(|d| (d.id, d.name))
}

/// One run: the member child (`apps member 1 device <id>`: a sweep, then a 660 Hz burst)
/// plays on `device`; its include capture, the loopback of `device` and the default
/// endpoint's loopback are read against one QPC origin.
fn routed_run(exe: &std::path::Path, device: &str) -> std::result::Result<S8Run, String> {
    use dejavu_win::audio::{RawCapture, RawPacket, qpc_seconds};
    let origin = qpc_seconds();
    let mut chat = RawCapture::device(device).map_err(|e| format!("device capture: {e}"))?;
    let mut default = RawCapture::endpoint().map_err(|e| format!("endpoint: {e}"))?;
    let args = [
        "apps".to_string(),
        "member".to_string(),
        "1".to_string(),
        "device".to_string(),
        device.to_string(),
    ];
    let mut child = spawn_piped(exe, &args).ok_or("the child did not start")?;
    if !first_line(&mut child) {
        kill_all(std::slice::from_mut(&mut child));
        return Err("the child did not report".into());
    }
    let mut include = match RawCapture::process(child.id(), true) {
        Ok(c) => c,
        Err(e) => {
            kill_all(std::slice::from_mut(&mut child));
            return Err(format!("include: {e}"));
        }
    };
    let (mut c_p, mut d_p, mut i_p): (Vec<RawPacket>, Vec<RawPacket>, Vec<RawPacket>) =
        (Vec::new(), Vec::new(), Vec::new());
    let until = std::time::Instant::now() + Duration::from_millis(LISTEN_MS);
    let mut failed = None;
    while std::time::Instant::now() < until && failed.is_none() {
        let mut step = || -> Result<()> {
            chat.read(&mut c_p)?;
            default.read(&mut d_p)?;
            include.read(&mut i_p)
        };
        if let Err(e) = step() {
            failed = Some(format!("read: {e}"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let len = ((qpc_seconds() - origin) * RATE as f64) as usize + RATE / 10;
    drop(include);
    drop(default);
    drop(chat);
    kill_all(std::slice::from_mut(&mut child));
    if let Some(f) = failed {
        return Err(f);
    }
    let hz = member_plan(1).hz;
    let (c, _) = place(&c_p, origin, len);
    let (d, _) = place(&d_p, origin, len);
    let (inc, _) = place(&i_p, origin, len);
    let (c_m, i_m) = (left(&c), left(&inc));
    let peak = i_m.iter().map(|v| v.saturating_abs()).max().unwrap_or(0);
    let own = onset_first(&i_m, hz).map(|o| o.round() as usize);
    let at = |t: &[i16]| own.and_then(|o| onset_near(t, hz, o));
    let ref_onset = at(&c_m);
    let diff = |a: Option<f64>| match (a, ref_onset) {
        (Some(a), Some(e)) => Some(ms(a - e)),
        _ => None,
    };
    let raw = diff(at(&i_m));
    let lag = calibrate(&c_m, &i_m);
    let calibrated = lag.and_then(|l| {
        let (shifted, _) = place(&i_p, origin + l.frames / RATE as f64, len);
        diff(at(&left(&shifted)))
    });
    let mut run = S8Run {
        heard: peak > S8_HEARD_PEAK && own.is_some(),
        raw_ms: raw,
        default_lag_ms: raw.map(|r| r - S8_DEFAULT_LAG_MS),
        calibrated_ms: calibrated,
        lag: lag.map(|l| (ms(l.frames), l.score)),
        on_default: onset_first(&left(&d), hz).is_some(),
        disturbed: None,
    };
    // The loopback of the routed device is the reference; its own cuts or steps would make
    // the difference meaningless.
    let steps = c_p
        .windows(2)
        .filter(|w| {
            dejavu_core::audio_math::stamp_step(w[0].at, w[0].frames, w[1].at).abs() >= STEADY_STEP
        })
        .count();
    let cuts = c_p
        .iter()
        .skip(1)
        .filter(|p| p.flags & DATA_DISCONTINUITY != 0)
        .count();
    if steps + cuts > 0 {
        run.disturbed = Some(format!(
            "device loopback steps {steps}, discontinuities {cuts}"
        ));
    }
    Ok(run)
}

fn s8_fmt(v: Option<f64>) -> String {
    v.map_or("-".into(), |v| format!("{v:+.1}"))
}

/// `apps routed [device <id>] [runs <r>]`: spike S8. Prints `S8 run` lines and an
/// `S8 verdict` line; `S8 verdict SKIP` when there is no Chat endpoint and no `device`.
fn routed(args: &[String]) -> ExitCode {
    let Some((device, runs)) = parse_routed(args) else {
        eprintln!("usage: apps routed [device <id>] [runs <1..20>]");
        return ExitCode::from(2);
    };
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
    let (id, name) = match device {
        Some(id) => (id, "(named)".to_string()),
        None => match chat_endpoint() {
            Some(c) => c,
            None => {
                println!(
                    "S8 verdict SKIP: no Sonar Chat endpoint (no non-default output named Chat)"
                );
                return ExitCode::SUCCESS;
            }
        },
    };
    println!("S8 endpoint {name} ({id})");
    let mut all: Vec<S8Run> = Vec::new();
    let mut attempts = 0;
    let clean = |all: &[S8Run]| all.iter().filter(|r| r.disturbed.is_none()).count();
    while clean(&all) < runs && attempts < runs * 2 {
        attempts += 1;
        std::thread::sleep(Duration::from_millis(300));
        match routed_run(&exe, &id) {
            Ok(r) => {
                println!(
                    "S8 run {attempts} heard {} raw {} default-lag {} calibrated {} lag {} on-default {}{}",
                    r.heard,
                    s8_fmt(r.raw_ms),
                    s8_fmt(r.default_lag_ms),
                    s8_fmt(r.calibrated_ms),
                    r.lag
                        .map_or("-".into(), |(l, s)| format!("{l:+.1} ms score {s:.2}")),
                    r.on_default,
                    r.disturbed
                        .as_ref()
                        .map_or(String::new(), |d| format!(" DISTURBED {d}")),
                );
                all.push(r);
            }
            Err(e) => println!("S8 run {attempts} NOT MEASURED: {e}"),
        }
    }
    let (pass, why) = s8_verdict(&all, runs);
    let reads: Vec<f64> = all
        .iter()
        .filter(|r| r.disturbed.is_none())
        .filter_map(|r| r.calibrated_ms)
        .collect();
    let within = |bar: f64| reads.iter().filter(|d| d.abs() <= bar).count();
    let default_within = s8_default_within(&all, S8_BAR_MS);
    println!(
        "S8 verdict {name}: clean {} of {runs}; calibrated within {S8_BAR_MS} ms {}, {} ms {}, {} ms {}; default-lag within {S8_BAR_MS} ms {default_within} (counted, not gated); on default endpoint {} runs; pass {pass}{}",
        clean(&all),
        within(S8_BAR_MS),
        S8_TIGHTER_MS[0],
        within(S8_TIGHTER_MS[0]),
        S8_TIGHTER_MS[1],
        within(S8_TIGHTER_MS[1]),
        all.iter().filter(|r| r.on_default).count(),
        if why.is_empty() {
            String::new()
        } else {
            format!(" ({why})")
        }
    );
    if pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_win::audio::RawPacket;

    #[test]
    fn s8_arguments_parse_strictly() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_routed(&a(&[])), Some((None, 10)));
        assert_eq!(
            parse_routed(&a(&["device", "{0.0.0}.x", "runs", "3"])),
            Some((Some("{0.0.0}.x".to_string()), 3))
        );
        assert_eq!(parse_routed(&a(&["runs", "0"])), None);
        assert_eq!(parse_routed(&a(&["runs", "21"])), None);
        assert_eq!(parse_routed(&a(&["device"])), None);
        assert_eq!(parse_routed(&a(&["x", "1"])), None);
        assert_eq!(member_device(&a(&[])), Some(None));
        assert_eq!(
            member_device(&a(&["device", "id"])),
            Some(Some("id".into()))
        );
        assert_eq!(member_device(&a(&["device"])), None);
        assert_eq!(member_device(&a(&["id"])), None);
    }

    #[test]
    fn s8_verdict_needs_every_run_heard_read_and_within_the_bar() {
        let good = |ms: f64| S8Run {
            heard: true,
            calibrated_ms: Some(ms),
            ..S8Run::default()
        };
        let ok: Vec<S8Run> = (0..10).map(|i| good(i as f64 - 5.0)).collect();
        assert_eq!(s8_verdict(&ok, 10), (true, String::new()));
        let mut far = ok.clone();
        far[3] = good(15.5);
        assert_eq!(s8_verdict(&far, 10), (false, "1 runs beyond 15 ms".into()));
        let mut early = ok.clone();
        early[0] = good(-16.0);
        assert!(!s8_verdict(&early, 10).0);
        let mut deaf = ok.clone();
        deaf[1] = S8Run::default();
        assert!(s8_verdict(&deaf, 10).1.contains("1 runs did not hear"));
        let mut unread = ok.clone();
        unread[2].calibrated_ms = None;
        assert!(
            s8_verdict(&unread, 10)
                .1
                .contains("without a usable calibration")
        );
        // A disturbed run is not judged but does not count as a clean one.
        let mut disturbed = ok.clone();
        disturbed[4].disturbed = Some("x".into());
        assert_eq!(
            s8_verdict(&disturbed, 10),
            (false, "9 of 10 clean runs".into())
        );
        assert!(s8_verdict(&[], 10).1.contains("0 of 10 clean runs"));
    }

    #[test]
    fn s8_default_within_counts_clean_runs_inside_the_bar() {
        let run = |d: Option<f64>, dist: bool| S8Run {
            default_lag_ms: d,
            disturbed: dist.then(|| "x".into()),
            ..S8Run::default()
        };
        let runs = [
            run(Some(-12.0), false),
            run(Some(-30.0), false),
            run(None, false),
            run(Some(1.0), true),
            run(Some(15.0), false),
        ];
        assert_eq!(s8_default_within(&runs, 15.0), 2);
    }

    #[test]
    fn s3_arguments_parse_strictly() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_includes(&a(&["8"])), Some((8, 600)));
        assert_eq!(parse_includes(&a(&["16", "secs", "30"])), Some((16, 30)));
        assert_eq!(parse_includes(&a(&["0"])), None);
        assert_eq!(parse_includes(&a(&["17"])), None);
        assert_eq!(parse_includes(&a(&["4", "secs", "0"])), None);
        assert_eq!(parse_includes(&a(&["4", "x"])), None);
        assert_eq!(
            parse_rotate(&a(&["8"])),
            Some((8, 1000, RotateMode::Capture))
        );
        assert_eq!(
            parse_rotate(&a(&["8", "count", "5"])),
            Some((8, 5, RotateMode::Capture))
        );
        assert_eq!(
            parse_rotate(&a(&["8", "count", "20000", "mode", "raw"])),
            Some((8, 20000, RotateMode::Raw))
        );
        assert_eq!(
            parse_rotate(&a(&["4", "mode", "threads"])),
            Some((4, 1000, RotateMode::Threads))
        );
        assert_eq!(
            parse_rotate(&a(&["4", "mode", "serial"])),
            Some((4, 1000, RotateMode::Serial))
        );
        assert_eq!(
            parse_rotate(&a(&["2", "mode", "leak"])),
            Some((2, 1000, RotateMode::Leak))
        );
        assert_eq!(parse_rotate(&a(&["8", "count", "20001"])), None);
        assert_eq!(parse_rotate(&a(&["8", "mode", "x"])), None);
        assert_eq!(parse_rotate(&a(&["8", "count"])), None);
    }

    #[test]
    fn growth_slope_reads_bytes_per_step_and_ignores_a_one_off_jump() {
        // 100 bytes per activation, read every 80 activations.
        let line: Vec<(f64, f64)> = (0..20)
            .map(|i| (i as f64 * 80.0, 5e6 + i as f64 * 8000.0))
            .collect();
        assert!((slope(&line).unwrap() - 100.0).abs() < 1e-6);
        // Flat with one heap step of 64 KB in the middle of 32,000 activations: about
        // 3 bytes each, under the bar.
        let step: Vec<(f64, f64)> = (0..40)
            .map(|i| (i as f64 * 800.0, 5e6 + if i >= 20 { 65536.0 } else { 0.0 }))
            .collect();
        assert!(slope(&step).unwrap() < S3_SLOPE_BAR / 4.0);
        assert_eq!(slope(&line[..1]), None);
        assert_eq!(slope(&[(1.0, 2.0), (1.0, 3.0)]), None);
    }

    #[test]
    fn rotate_verdict_fails_a_slope_of_the_size_spike_s3_found() {
        assert!(rotate_slope_ok(Some(0.0)));
        assert!(rotate_slope_ok(Some(S3_SLOPE_BAR - 0.5)));
        // The buffer's path measured at most 3.7; the 64 byte leak control 64 to 66.
        assert!(rotate_slope_ok(Some(3.7)));
        assert!(!rotate_slope_ok(Some(S3_SLOPE_BAR)));
        assert!(!rotate_slope_ok(Some(64.0)));
        // C.5's first reading: 60 to 190 bytes per activation.
        assert!(!rotate_slope_ok(Some(60.0)));
        assert!(!rotate_slope_ok(Some(190.0)));
        assert!(!rotate_slope_ok(None));
    }

    #[test]
    fn a_blind_heap_gauge_fails_the_rotation() {
        let seen: Vec<(f64, f64)> = (0..10).map(|i| (i as f64 * 200.0, 2e6)).collect();
        assert!(heap_gauge_ok(&seen));
        // Every heap refused HeapLock: flat zeros, a slope of 0 that must not pass.
        let blind: Vec<(f64, f64)> = (0..10).map(|i| (i as f64 * 200.0, 0.0)).collect();
        assert_eq!(slope(&blind), Some(0.0));
        assert!(!heap_gauge_ok(&blind));
        // One reading that saw nothing is enough to distrust the line.
        let mut one = seen.clone();
        one[4].1 = 0.0;
        assert!(!heap_gauge_ok(&one));
        assert!(!heap_gauge_ok(&seen[..1]));
        assert!(!heap_gauge_ok(&[]));
    }

    #[test]
    fn a_holder_is_silent_until_asked_and_bursts_once_per_ask() {
        let burst = HoldTone::burst_frames();
        assert_eq!(burst, BURST_MS as u64 * RATE as u64 / 1000);
        let mut tone = HoldTone::default();
        // Never asked: silent however long it runs (the old holder burst by itself, at a
        // fixed time after its stream's start, before any capture was open).
        assert!((0..RATE as u64 * 2).all(|n| tone.sample(n) == 0));
        tone.ask(1000);
        assert!((0..1000).all(|n| tone.sample(n) == 0));
        let loudest = (1000..1000 + burst)
            .map(|n| tone.sample(n).unsigned_abs())
            .max()
            .unwrap();
        assert!(loudest > 100 && loudest as f64 <= testutil::TONE_PEAK_DUAL + 1.0);
        assert!((1000 + burst..1000 + 4 * burst).all(|n| tone.sample(n) == 0));
        // A request during a burst neither cuts nor restarts it.
        let before = tone.sample(1000 + burst / 2);
        tone.ask(1000 + burst / 2);
        assert_eq!(tone.sample(1000 + burst / 2), before);
        assert_eq!(tone.sample(1000 + burst), 0);
        // A later request plays the same burst again.
        tone.ask(50_000);
        assert_eq!(tone.sample(1000 + burst / 2), 0);
        let again = (50_000..50_000 + burst)
            .map(|n| tone.sample(n).unsigned_abs())
            .max()
            .unwrap();
        assert_eq!(again, loudest);
    }

    #[test]
    fn a_burst_round_asks_each_holder_once_in_turn_one_burst_at_a_time() {
        // The latest a burst starts after its ask is one holder tick plus its queue, so
        // with the step below the next burst never starts before this one ended.
        assert!(BURST_MS as u64 + HOLD_QUEUE_MS + 2 * HOLD_TICK_MS <= S3_BURST_STEP_MS);
        // The first round of 16 ends inside the warm-up, before usage is first read.
        assert!(burst_round_ms(16) <= S3_WARM_MS);
        assert_eq!(burst_round_ms(1), BURST_MS as u64 + S3_BURST_TAIL_MS);
        for n in [1usize, 4, 8, 16] {
            let mut asked = Vec::new();
            let mut ms = 0;
            while ms < burst_round_ms(n) {
                if burst_due(asked.len(), n, ms) {
                    asked.push(ms);
                }
                ms += S3_TICK_MS;
            }
            assert_eq!(asked.len(), n, "every holder is asked within the round");
            for (k, at) in asked.iter().enumerate() {
                assert!(*at >= k as u64 * S3_BURST_STEP_MS);
            }
            assert!(asked.windows(2).all(|w| w[1] - w[0] >= S3_BURST_STEP_MS));
            // The round still listens long enough after the last ask.
            let last = *asked.last().unwrap();
            assert!(burst_round_ms(n) - last >= BURST_MS as u64 + HOLD_QUEUE_MS + 2 * HOLD_TICK_MS);
            assert!(!burst_due(n, n, burst_round_ms(n)));
        }
    }

    #[test]
    fn engine_cpu_is_the_sum_over_the_same_processes_only() {
        let a = [(10, 1.0), (20, 5.0)];
        let b = [(20, 5.5), (10, 1.25)];
        assert_eq!(engine_cpu_between(&a, &b), Some(0.75));
        // An engine process that ended, started or was replaced: no reading.
        assert_eq!(engine_cpu_between(&a, &[(10, 1.25)]), None);
        assert_eq!(engine_cpu_between(&a, &[(10, 1.25), (30, 0.1)]), None);
        assert_eq!(engine_cpu_between(&[(10, 1.0)], &b), None);
        assert_eq!(engine_cpu_between(&[], &[]), None);
        assert_eq!(pct_text(Some(0.75), 150.0), "0.500");
        assert_eq!(pct_text(None, 150.0), "n/a");
    }

    #[test]
    fn growth_names_what_grew_beyond_its_slack() {
        let a = Usage {
            handles: 1000,
            threads: 40,
            private: 50_000_000,
            cpu_s: 0.0,
        };
        let same = Usage {
            handles: 1003,
            threads: 41,
            private: 50_900_000,
            cpu_s: 9.0,
        };
        assert!(growth(&a, &same).is_empty());
        let more = Usage {
            handles: 1100,
            threads: 80,
            private: 60_000_000,
            cpu_s: 0.0,
        };
        assert_eq!(growth(&a, &more), ["handles", "threads", "private bytes"]);
    }

    #[test]
    fn a_slow_client_is_one_far_above_the_median_and_above_half_a_second() {
        assert!(!slow_client(&[40.0, 50.0, 45.0, 400.0]));
        assert!(slow_client(&[40.0, 50.0, 45.0, 900.0]));
        assert!(!slow_client(&[800.0, 900.0, 850.0, 950.0]));
        assert!(!slow_client(&[]));
        assert_eq!(median(&[3.0, 1.0, 2.0, 10.0]), 2.5);
    }

    #[test]
    fn s3_verdict_judges_each_bar_and_names_the_failure() {
        let good = S3Leg {
            n: 8,
            batch_ms: 900.0,
            cpu_pct: 0.5,
            heard: 8,
            heard_end: 8,
            ..S3Leg::default()
        };
        assert_eq!(s3_verdict(&good), (true, String::new()));
        let slow = S3Leg {
            batch_ms: 5200.0,
            ..good.clone()
        };
        assert!(s3_verdict(&slow).1.contains("8 activate in 5200"));
        let hot = S3Leg {
            cpu_pct: 3.5,
            ..good.clone()
        };
        assert!(s3_verdict(&hot).1.contains("probe cpu 3.50"));
        let deaf = S3Leg {
            heard: 6,
            ..good.clone()
        };
        assert_eq!(s3_verdict(&deaf), (false, "6 of 8 heard".to_string()));
        // A capture that opened and heard its member, then went deaf during the hold.
        let went_deaf = S3Leg {
            heard_end: 7,
            ..good.clone()
        };
        assert_eq!(
            s3_verdict(&went_deaf),
            (false, "7 of 8 heard at the end".to_string())
        );
        let failed = S3Leg {
            failures: 1,
            heard: 7,
            heard_end: 7,
            ..good.clone()
        };
        let (pass, why) = s3_verdict(&failed);
        assert!(!pass && why == "1 activation failures", "{why}");
        let leaky = S3Leg {
            growth: vec!["handles"],
            ..good.clone()
        };
        assert!(s3_verdict(&leaky).1.contains("grew: handles"));
        // Below 8 members the batch and CPU bars do not apply.
        let few = S3Leg {
            n: 4,
            batch_ms: 9000.0,
            cpu_pct: 9.0,
            heard: 4,
            heard_end: 4,
            ..S3Leg::default()
        };
        assert!(s3_verdict(&few).0);
        // The CPU bar is for 8 members; 16 are held to the batch bar only.
        let many = S3Leg {
            n: 16,
            cpu_pct: 3.5,
            heard: 16,
            heard_end: 16,
            ..good.clone()
        };
        assert!(s3_verdict(&many).0);
        let many_slow = S3Leg {
            batch_ms: 5200.0,
            ..many.clone()
        };
        assert!(!s3_verdict(&many_slow).0);
    }

    fn sine(hz: f64, amp: f64, frames: usize) -> Vec<i16> {
        (0..frames)
            .flat_map(|i| {
                let v = (std::f64::consts::TAU * hz * i as f64 / RATE as f64).sin() * amp;
                [v as i16, v as i16]
            })
            .collect()
    }

    fn packet(at: f64, data: Option<Vec<i16>>, frames: u32) -> RawPacket {
        RawPacket {
            at,
            frames,
            flags: 0,
            data,
        }
    }

    /// Cheap repeatable noise in +-2, what a quiet capture reads.
    fn hiss(frames: usize) -> Vec<i16> {
        let mut seed = 9u32;
        (0..frames)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((seed >> 16) % 5) as i16 - 2
            })
            .collect()
    }

    /// Member `k`'s stream as a mono timeline of `len` frames, starting at frame `at`,
    /// scaled to what a capture reads (about 36 of 163).
    fn member_track(k: usize, at: usize, len: usize) -> Vec<i16> {
        let plan = member_plan(k);
        let frames = plan.tone_to as usize * RATE / 1000;
        let mut out = vec![0i16; len];
        for n in 0..frames.min(len.saturating_sub(at)) {
            out[at + n] = (member_sample(&plan, n as u64) as f64 * 0.22) as i16;
        }
        out
    }

    fn stereo(mono: &[i16]) -> Vec<i16> {
        mono.iter().flat_map(|v| [*v, *v]).collect()
    }

    #[test]
    fn place_puts_packets_at_their_stamps_and_follows_unstamped_ones() {
        let a = packet(10.0 + 0.001, Some(vec![5; 20]), 10);
        let b = packet(f64::NAN, Some(vec![7; 8]), 4);
        let c = packet(10.0 + 0.010, None, 10);
        let d = packet(10.0 + 0.020, Some(vec![9; 4]), 2);
        let (t, unstamped) = place(&[a, b, c, d], 10.0, 2000);
        assert_eq!(unstamped, 1);
        let l = left(&t);
        // 1 ms = 48 frames: a covers 48..58, b follows at 58..62, c (silent, a real step)
        // sits at 480, d (another step) at 960.
        assert_eq!(l[47], 0);
        assert_eq!(l[48], 5);
        assert_eq!(l[57], 5);
        assert_eq!(l[58], 7);
        assert_eq!(l[61], 7);
        assert_eq!(l[62], 0);
        assert!(l[480..490].iter().all(|v| *v == 0));
        assert_eq!(l[959], 0);
        assert_eq!(l[960], 9);
        assert_eq!(l[961], 9);
        assert_eq!(l[962], 0);
    }

    #[test]
    fn place_keeps_a_jittering_capture_whole() {
        // 10 ms packets whose stamps jitter up to 0.7 ms around the count, as the
        // endpoint capture's do: every frame is kept, in order, with no gap.
        let jitter = [0.0, 0.65, -0.25, 0.41, -0.39, 0.5, -0.54, 0.0, 0.3];
        let packets: Vec<RawPacket> = jitter
            .iter()
            .enumerate()
            .map(|(i, j)| {
                let data = (0..480)
                    .flat_map(|f| [(i * 480 + f) as i16 + 1; 2])
                    .collect();
                packet(10.0 + 0.1 + i as f64 * 0.010 + j / 1000.0, Some(data), 480)
            })
            .collect();
        let (t, _) = place(&packets, 10.0, 12_000);
        let l = left(&t);
        let first = l.iter().position(|v| *v != 0).unwrap();
        // The median jitter is 0: the run starts where the count says, at 100 ms.
        assert_eq!(first, 4800);
        for (n, v) in l[first..first + 9 * 480].iter().enumerate() {
            assert_eq!(*v, n as i16 + 1, "frame {n}");
        }
        assert_eq!(l[first + 9 * 480], 0);
    }

    #[test]
    fn place_starts_a_new_stretch_at_a_real_step_or_a_discontinuity() {
        let ramp = |from: i16| -> Vec<i16> { (0..480).flat_map(|f| [from + f; 2]).collect() };
        // The third packet's stamp is 8 ms past the count: the capture's clock moved.
        let mut packets = vec![
            packet(10.100, Some(ramp(1)), 480),
            packet(10.110, Some(ramp(1000)), 480),
            packet(10.128, Some(ramp(2000)), 480),
            packet(10.138, Some(ramp(3000)), 480),
        ];
        let (t, _) = place(&packets, 10.0, 12_000);
        let l = left(&t);
        assert_eq!(l[4800], 1);
        assert_eq!(l[4800 + 480], 1000);
        assert_eq!(l[4800 + 959], 1479);
        // 8 ms of nothing, then the next stretch at its own stamp.
        assert!(l[4800 + 960..6144].iter().all(|v| *v == 0));
        assert_eq!(l[6144], 2000);
        assert_eq!(l[6144 + 480], 3000);
        // A discontinuity flag does the same for a small step (0.5 ms here).
        packets[2].at = 10.1205;
        packets[2].flags = DATA_DISCONTINUITY;
        packets[3].at = 10.1305;
        let (t, _) = place(&packets, 10.0, 12_000);
        let l = left(&t);
        assert_eq!(l[4800 + 959], 1479);
        assert_eq!(l[4800 + 960 + 24], 2000);
        // Without the flag the same small step is jitter: the stretch stays whole.
        packets[2].flags = 0;
        let (t, _) = place(&packets, 10.0, 12_000);
        let l = left(&t);
        let first = l.iter().position(|v| *v != 0).unwrap();
        assert_eq!(l[first + 960], 2000);
        assert_eq!(l[first + 1440], 3000);
    }

    #[test]
    fn place_clips_packets_outside_the_timeline() {
        let early = packet(9.999, Some(vec![3; 200]), 100);
        let (t, _) = place(&[early], 10.0, 100);
        let l = left(&t);
        // Stamp -48 frames: frames 48..99 of the packet land at 0..51.
        assert_eq!(l[0], 3);
        assert_eq!(l[51], 3);
        assert_eq!(l[52], 0);
        // A capture with no usable stamp at all is not placed.
        let lost = packet(f64::NAN, Some(vec![3; 20]), 10);
        let (t, unstamped) = place(&[lost], 10.0, 100);
        assert_eq!(unstamped, 1);
        assert!(t.iter().all(|v| *v == 0));
    }

    #[test]
    fn disturbance_names_engine_glitches_and_lost_packets_only() {
        let run = |at: &[f64], flags: &[u32]| -> Vec<RawPacket> {
            at.iter()
                .zip(flags)
                .map(|(a, f)| RawPacket {
                    at: 10.0 + a,
                    frames: 480,
                    flags: *f,
                    data: None,
                })
                .collect()
        };
        let steady = [0.0, 0.010, 0.020, 0.030];
        let cap = |endpoint: Vec<RawPacket>, member: Vec<RawPacket>| Captured {
            origin: 10.0,
            len: 4800,
            endpoint,
            exclude: Vec::new(),
            members: vec![member],
            act_ms: 0.0,
        };
        // A capture's first packet always carries the discontinuity flag; a jittering
        // endpoint stamp and a member's 12 ms step at its stream's end are no glitch.
        let clean = cap(
            run(&[0.0, 0.0106, 0.0197, 0.030], &[1, 0, 0, 0]),
            run(&[0.0, 0.010, 0.032, 0.042], &[0; 4]),
        );
        assert_eq!(disturbance(&clean), None);
        let cut = cap(run(&steady, &[1, 0, 1, 0]), run(&steady, &[0; 4]));
        assert_eq!(disturbance(&cut).unwrap(), "endpoint discontinuities 1");
        let stepped = cap(
            run(&[0.0, 0.010, 0.030, 0.040], &[0; 4]),
            run(&steady, &[0; 4]),
        );
        assert_eq!(disturbance(&stepped).unwrap(), "endpoint stamp steps 1");
        let lost = cap(
            run(&steady, &[0; 4]),
            run(&[0.0, 0.010, 0.100, 0.110], &[0; 4]),
        );
        assert_eq!(disturbance(&lost).unwrap(), "packets lost up to 80 ms");
    }

    #[test]
    fn stamp_moves_count_steps_of_a_ms_and_more() {
        // 10 ms packets: the third comes 15 ms late by its stamp, the fifth 0.4 ms early.
        let at = [0.0, 0.010, 0.035, 0.045, 0.0546, f64::NAN];
        let packets: Vec<RawPacket> = at.iter().map(|a| packet(10.0 + a, None, 480)).collect();
        let (count, worst) = stamp_moves(&packets);
        assert_eq!(count, 1);
        assert!((worst - 15.0).abs() < 0.01, "{worst}");
        assert_eq!(stamp_moves(&packets[..2]), (0, 0.0));
    }

    #[test]
    fn sum_saturates_instead_of_wrapping() {
        let mut acc = vec![30_000i16, -30_000, 5];
        sum_into(&mut acc, &[10_000, -10_000, 6]);
        assert_eq!(acc, vec![i16::MAX, i16::MIN, 11]);
    }

    #[test]
    fn goertzel_reads_a_tone_amplitude_and_ignores_another() {
        let x = left(&sine(1000.0, 163.0, RATE));
        assert!((goertzel(&x, 1000.0) - 163.0).abs() < 1.0);
        assert!(goertzel(&x, 660.0) < 2.0);
    }

    #[test]
    fn envelope_reads_its_tone_and_not_the_other() {
        let tone = left(&sine(1000.0, 36.0, RATE / 10));
        let burst = left(&sine(660.0, 36.0, RATE / 10));
        let (e660, e1k) = (Envelope::new(660.0), Envelope::new(1000.0));
        for start in [0, 7, 1000, 2001] {
            assert!((e1k.at(&tone, start) - 36.0).abs() < 1.0);
            assert!((e660.at(&burst, start) - 36.0).abs() < 1.0);
            assert!(e660.at(&tone, start) < 0.5, "{}", e660.at(&tone, start));
            assert!(e1k.at(&burst, start) < 0.5, "{}", e1k.at(&burst, start));
        }
        // Past the end reads nothing instead of panicking.
        assert_eq!(e660.at(&tone, tone.len()), 0.0);
    }

    #[test]
    fn onset_reads_a_start_below_a_ms_beside_a_steady_tone_and_noise() {
        // A 660 Hz burst starting at `start`, on top of a running 1 kHz tone and noise.
        let build = |start: usize| -> Vec<i16> {
            let mut x = left(&sine(1000.0, 36.0, RATE));
            for (v, n) in x.iter_mut().zip(hiss(RATE)) {
                *v += n;
            }
            for (i, v) in left(&sine(660.0, 36.0, RATE / 10)).iter().enumerate() {
                x[start + i] += *v;
            }
            x
        };
        let base = RATE / 2;
        let at_base = onset_near(&build(base), 660.0, base).unwrap();
        assert!(ms((at_base - base as f64).abs()) < 0.3, "{at_base}");
        // Known shifts, also ones that are no multiple of the read step, searched from
        // the same place: each is read within a tenth of a ms.
        for shift in [1usize, 13, 240, 960, 1500] {
            let got = onset_near(&build(base + shift), 660.0, base).unwrap();
            let err = ms(got - at_base - shift as f64);
            assert!(err.abs() < 0.1, "shift {shift}: error {err} ms");
        }
        let early = onset_near(&build(base - 1900), 660.0, base).unwrap();
        assert!(ms(early - at_base + 1900.0).abs() < 0.1);
        // The hard start of another sound later in the search window (a burst 70 ms
        // after the 1 kHz tone starts) does not move the reading.
        let mut alone = vec![0i16; base];
        alone.extend(left(&sine(1000.0, 36.0, RATE / 2)));
        let mut with_burst = alone.clone();
        for (i, v) in left(&sine(660.0, 36.0, RATE / 10)).iter().enumerate() {
            with_burst[base + RATE * 70 / 1000 + i] += *v;
        }
        let (a, b) = (
            onset_near(&alone, 1000.0, base).unwrap(),
            onset_near(&with_burst, 1000.0, base).unwrap(),
        );
        assert!(ms((a - b).abs()) < 0.02, "{a} {b}");
    }

    #[test]
    fn onset_refuses_a_window_without_a_start() {
        let steady = left(&sine(660.0, 36.0, RATE));
        assert_eq!(onset_near(&steady, 660.0, RATE / 2), None);
        assert_eq!(onset_near(&hiss(RATE), 660.0, RATE / 2), None);
        assert_eq!(onset_near(&[], 660.0, 100), None);
        assert_eq!(onset_first(&hiss(RATE), 660.0), None);
        // A steady other tone is not this tone's start.
        let other = left(&sine(1000.0, 36.0, RATE));
        assert_eq!(onset_near(&other, 660.0, RATE / 2), None);
    }

    #[test]
    fn onset_first_finds_a_members_tone_after_its_sweep() {
        for k in [0usize, 1, 7] {
            let plan = member_plan(k);
            let at = 4321;
            let x = member_track(k, at, at + plan.tone_to as usize * RATE / 1000 + RATE / 10);
            let want = (at + plan.tone_from as usize * RATE / 1000) as f64;
            let got = onset_first(&x, plan.hz).unwrap();
            assert!(ms((got - want).abs()) < 0.3, "member {k}: {got} vs {want}");
            let sweep = first_sound(&x).unwrap();
            let sweep_at = at + plan.sweep_at as usize * RATE / 1000;
            assert!(sweep.abs_diff(sweep_at) < RATE / 1000, "{sweep} {sweep_at}");
        }
    }

    #[test]
    fn member_plans_stay_quiet_and_inside_the_tone_cap() {
        let plans: Vec<MemberPlan> = (0..8).map(member_plan).collect();
        assert_eq!(plans[0].hz, 1000.0);
        assert_eq!(plans[3].hz, 660.0);
        for p in &plans {
            // No tone longer than 3 s, and the sweep is over before any tone starts.
            assert!(p.tone_to - p.tone_from <= 3000, "{p:?}");
            assert!(p.sweep_at + SWEEP_MS < LEVEL_LEAD_MS, "{p:?}");
            assert!(p.tone_to as u64 <= LISTEN_MS, "{p:?}");
        }
        // Every ms of the run: at most two members sound (each at TONE_PEAK_DUAL), and
        // the sweeps never overlap anything.
        let sounding = |p: &MemberPlan, t: u32| {
            let sweep = (p.sweep_at..p.sweep_at + SWEEP_MS).contains(&t);
            (sweep, (p.tone_from..p.tone_to).contains(&t))
        };
        for t in 0..LISTEN_MS as u32 {
            let sweeps = plans.iter().filter(|p| sounding(p, t).0).count();
            let tones = plans.iter().filter(|p| sounding(p, t).1).count();
            assert!(tones <= 2, "{t} ms: {tones} tones");
            assert!(sweeps <= 1 && (sweeps == 0 || tones == 0), "{t} ms");
        }
        let peak = (0..plans[1].tone_to as u64 * 48)
            .map(|n| member_sample(&plans[1], n).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak as f64 <= testutil::TONE_PEAK_DUAL, "{peak}");
        // Silence before the sweep and between the sweep and the tone.
        assert_eq!(member_sample(&plans[1], 0), 0);
        assert_eq!(member_sample(&plans[1], 3000 * 48), 0);
    }

    #[test]
    fn holes_count_quiet_runs_of_two_ms_and_more() {
        let mut x = sine(1000.0, 163.0, RATE / 10);
        // A 3 ms gap at frame 1000 and a 1 ms gap at 3000.
        for f in 1000..1000 + 3 * RATE / 1000 {
            x[2 * f] = 0;
            x[2 * f + 1] = 0;
        }
        for f in 3000..3000 + RATE / 1000 {
            x[2 * f] = 0;
            x[2 * f + 1] = 0;
        }
        let h = holes(&x, 0, RATE / 10);
        assert_eq!(h.len(), 1, "{h:?}");
        assert!(h[0].0 <= 1000 && h[0].1 >= 3 * RATE / 1000);
    }

    #[test]
    fn level_reads_a_slightly_detuned_tone_like_the_exact_one() {
        // A device clock a little off moves 1 kHz by a fraction of a hertz.
        let exact = left(&sine(1000.0, 36.0, RATE));
        let off = left(&sine(1000.8, 36.0, RATE));
        let (a, b) = (tone_level(&exact, 1000.0), tone_level(&off, 1000.0));
        assert!((a - 36.0).abs() < 1.0, "{a}");
        assert!((20.0 * (b / a).log10()).abs() < 0.2, "{a} {b}");
    }

    #[test]
    fn first_sound_skips_low_noise_before_the_tone() {
        // Measured: a member's stream reads +-2 before its tone starts.
        let mut x: Vec<i16> = (0..2000).map(|i| if i % 3 == 0 { 2 } else { -1 }).collect();
        x.extend(
            left(&sine(1000.0, 36.0, 1000))
                .iter()
                .map(|v| v.saturating_add(1)),
        );
        let at = first_sound(&x).unwrap();
        assert!((2000..2010).contains(&at), "{at}");
        assert_eq!(first_sound(&[0, 1, -1, 0]), None);
    }

    #[test]
    fn unmatched_keeps_only_holes_the_other_lacks() {
        let a = [(100, 100), (500, 100)];
        let b = [(150, 10)];
        assert_eq!(unmatched(&a, &b), vec![(500, 100)]);
    }

    #[test]
    fn calibration_brings_members_with_different_lags_onto_the_endpoint() {
        // Three members whose stamps run 28, 21.5 and 35 ms late against the endpoint.
        let lags = [1344usize, 1032, 1680];
        let len = RATE * 6;
        let mut endpoint = hiss(len);
        let mut members = Vec::new();
        let mut sum_qpc = vec![0i16; len * 2];
        let mut sum_cal = vec![0i16; len * 2];
        for (k, lag) in lags.iter().enumerate() {
            let heard = member_track(k, 10_000, len);
            for (e, v) in endpoint.iter_mut().zip(&heard) {
                *e += *v;
            }
            let own = member_track(k, 10_000 + lag, len);
            let measured = calibrate(&endpoint_with(&heard, len), &own).unwrap();
            assert!(
                ms((measured.frames - *lag as f64).abs()) < 0.05,
                "member {k}: {measured:?}"
            );
            let back = measured.frames.round() as usize;
            let mut placed = vec![0i16; len];
            placed[..len - back].copy_from_slice(&own[back..]);
            sum_into(&mut sum_qpc, &stereo(&own));
            sum_into(&mut sum_cal, &stereo(&placed));
            members.push(stereo(&own));
        }
        let endpoint = stereo(&endpoint);
        let r = analyse(&members, &sum_qpc, &sum_cal, &endpoint, &endpoint);
        assert_eq!(r.cal_vs_endpoint.len(), 3);
        for (k, lag) in lags.iter().enumerate() {
            let cal = r.cal_vs_endpoint[k].unwrap();
            let qpc = r.qpc_vs_endpoint[k].unwrap();
            assert!(cal.abs() < 0.1, "member {k}: calibrated {cal} ms");
            assert!((qpc - ms(*lag as f64)).abs() < 0.1, "member {k}: {qpc} ms");
            assert!(r.exclude_vs_endpoint[k].unwrap().abs() < 0.01);
        }
        assert!(r.level_db.abs() < 0.2, "{}", r.level_db);
        assert!(r.unmatched_holes.is_empty(), "{:?}", r.unmatched_holes);
    }

    /// An endpoint capture that hears `heard` under its own noise.
    fn endpoint_with(heard: &[i16], len: usize) -> Vec<i16> {
        let mut e = hiss(len);
        for (e, v) in e.iter_mut().zip(heard) {
            *e += *v;
        }
        e
    }

    #[test]
    fn calibration_refuses_a_member_whose_sweep_the_endpoint_lacks() {
        let len = RATE * 3;
        let own = member_track(1, 5000, len);
        assert!(calibrate(&hiss(len), &own).is_none());
        assert!(calibrate(&endpoint_with(&own, len), &hiss(len)).is_none());
    }

    #[test]
    fn sum_args_parse_and_reject_bad_input() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_sum(&a(&["4"])), Some((4, 10, None)));
        assert_eq!(
            parse_sum(&a(&["8", "runs", "3", "out", "d"])),
            Some((8, 3, Some(PathBuf::from("d"))))
        );
        assert_eq!(parse_sum(&a(&["1"])), None);
        assert_eq!(parse_sum(&a(&["9"])), None);
        assert_eq!(parse_sum(&a(&["2", "runs", "0"])), None);
        assert_eq!(parse_sum(&a(&["2", "bogus"])), None);
    }

    fn tally(onsets: &[f64]) -> SumTally {
        SumTally {
            runs: 10,
            measured: 10,
            onsets: onsets.to_vec(),
            lo_db: -0.2,
            hi_db: 0.4,
            ..SumTally::default()
        }
    }

    #[test]
    fn verdict_holds_every_onset_to_three_ms() {
        let clean = tally(&[0.2, -0.9, 2.9, -3.0]);
        assert!(s1_verdict(&clean, Some(true)).0);
        assert!((clean.worst_onset() - 3.0).abs() < 1e-9);
        assert!(!s1_verdict(&tally(&[0.2, 3.1]), Some(true)).0);
        assert!(!s1_verdict(&tally(&[0.2, -3.1]), Some(false)).0);
        // Nothing measured is not a pass.
        assert!(!s1_verdict(&tally(&[]), Some(true)).0);
        assert!(!s1_verdict(&SumTally::default(), Some(true)).0);
        let fail = |t: SumTally| !s1_verdict(&t, Some(true)).0;
        assert!(fail(SumTally {
            measured: 9,
            ..clean.clone()
        }));
        assert!(fail(SumTally {
            missing: 1,
            ..clean.clone()
        }));
        assert!(fail(SumTally {
            uncalibrated: 1,
            ..clean.clone()
        }));
        assert!(fail(SumTally { holes: 1, ..clean }));
    }

    #[test]
    fn level_bar_is_judged_only_with_effects_disabled() {
        let clean = tally(&[0.5]);
        let loud = SumTally {
            hi_db: 1.9,
            ..clean.clone()
        };
        let (pass, level) = s1_verdict(&clean, Some(true));
        assert!(
            pass && level.starts_with("level_db [-0.20,+0.40]"),
            "{level}"
        );
        assert!(!s1_verdict(&loud, Some(true)).0);
        for fx in [Some(false), None] {
            let (pass, level) = s1_verdict(&loud, fx);
            assert!(pass, "level must not fail the verdict with effects {fx:?}");
            assert!(level.contains("not judged"), "{level}");
        }
    }

    #[test]
    fn tally_counts_runs_within_a_ms_missing_onsets_and_uncalibrated_members() {
        let mut t = SumTally {
            runs: 3,
            ..SumTally::default()
        };
        let run = |cal: &[Option<f64>]| RunResult {
            cal_vs_endpoint: cal.to_vec(),
            qpc_vs_endpoint: vec![Some(28.0)],
            exclude_vs_endpoint: vec![Some(-4.0)],
            ..RunResult::default()
        };
        t.add(
            &run(&[Some(0.4), Some(-1.0)]),
            &[Some((28.0, 0.9)); 2],
            false,
        );
        t.add(
            &run(&[Some(0.4), Some(1.2)]),
            &[Some((30.0, 0.9)), None],
            false,
        );
        t.add(&run(&[Some(0.1), None]), &[Some((21.0, 0.9)); 2], false);
        assert_eq!(t.measured, 3);
        assert_eq!(t.onsets.len(), 5);
        assert_eq!(t.runs_within_1ms, 1);
        assert_eq!(t.missing, 1);
        assert_eq!(t.uncalibrated, 1);
        assert_eq!(fmt_range(&t.lags), "[+21.00,+30.00]");
        assert_eq!(fmt_range(&t.qpc), "[+28.00,+28.00]");
        assert_eq!(fmt_range(&[]), "[none]");
    }

    #[test]
    fn a_disturbed_run_is_kept_apart_and_measured_again() {
        let mut t = SumTally {
            runs: 2,
            ..SumTally::default()
        };
        let run = |cal: &[Option<f64>]| RunResult {
            cal_vs_endpoint: cal.to_vec(),
            ..RunResult::default()
        };
        assert!(t.wants_another_run(0));
        t.add(
            &run(&[Some(0.1), Some(-0.1)]),
            &[Some((28.0, 1.0)); 2],
            false,
        );
        // The engine glitched: its onsets, missing ones and lags are a finding only.
        t.add(&run(&[Some(-10.0), None]), &[None; 2], true);
        assert_eq!((t.measured, t.disturbed), (1, 1));
        assert_eq!(fmt_range(&t.disturbed_onsets), "[-10.00,-10.00]");
        assert_eq!(fmt_range(&t.onsets), "[-0.10,+0.10]");
        assert_eq!((t.missing, t.uncalibrated), (0, 0));
        // One run is still owed, so the disturbed one is measured again.
        assert!(t.wants_another_run(2));
        t.add(
            &run(&[Some(0.0), Some(0.2)]),
            &[Some((29.0, 1.0)); 2],
            false,
        );
        assert!(!t.wants_another_run(3));
        assert!(s1_verdict(&t, Some(false)).0);
    }

    #[test]
    fn redoing_disturbed_runs_stops_at_its_budget_and_fails() {
        let mut t = SumTally {
            runs: 2,
            ..SumTally::default()
        };
        let quiet = RunResult {
            cal_vs_endpoint: vec![Some(0.0)],
            ..RunResult::default()
        };
        let mut attempts = 0;
        while t.wants_another_run(attempts) {
            t.add(&quiet, &[Some((28.0, 1.0))], true);
            attempts += 1;
        }
        // At most `runs` runs are measured again: a PC that keeps glitching is not measured.
        assert_eq!(attempts, 2 * 2);
        assert_eq!(t.measured, 0);
        assert!(!s1_verdict(&t, Some(false)).0);
        // A run that could not run counts against the runs owed; it is never redone.
        let mut t = SumTally {
            runs: 2,
            ..SumTally::default()
        };
        t.failed += 1;
        t.add(&quiet, &[Some((28.0, 1.0))], false);
        assert!(!t.wants_another_run(2));
        assert!(!s1_verdict(&t, Some(false)).0);
    }

    fn rows() -> Vec<(u32, u32, String)> {
        let r = |p: u32, q: u32, n: &str| (p, q, n.to_string());
        vec![
            r(1, 0, "explorer"),
            r(10, 1, "chrome"),
            r(11, 10, "chrome"),
            r(12, 11, "chrome"),
            r(20, 1, "updater"),
            r(21, 20, "game"),
            r(30, 30, "loop"),
        ]
    }

    #[test]
    fn level_args_parse_and_reject_bad_input() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_level(&a(&["12", "include"])), Some((12, true, 4)));
        assert_eq!(
            parse_level(&a(&["12", "exclude", "99"])),
            Some((12, false, 30))
        );
        assert_eq!(parse_level(&a(&["x", "include"])), None);
        assert_eq!(parse_level(&a(&["12", "both"])), None);
        assert_eq!(parse_level(&a(&["12"])), None);
    }

    #[test]
    fn root_climbs_same_name_parents_only() {
        assert_eq!(tree_root(&rows(), 12), 10);
        assert_eq!(tree_root(&rows(), 10), 10);
        // A different-named parent is not the app's own tree.
        assert_eq!(tree_root(&rows(), 21), 21);
    }

    #[test]
    fn root_survives_a_missing_pid_and_a_self_parent() {
        assert_eq!(tree_root(&rows(), 999), 999);
        assert_eq!(tree_root(&rows(), 30), 30);
    }

    #[test]
    fn ancestry_names_the_chain_and_marks_a_gone_pid() {
        assert_eq!(ancestry(&rows(), 12, 3), "chrome < chrome < chrome");
        assert_eq!(ancestry(&rows(), 21, 4), "game < updater < explorer");
        assert_eq!(ancestry(&rows(), 999, 4), "(gone)");
    }

    #[test]
    fn session_line_names_system_sounds_and_shared_sessions() {
        let l = session_line(&rows(), 0, 0, true, false);
        assert!(l.contains("system sounds") && l.contains("idle"));
        let l = session_line(&rows(), NO_SINGLE_PROCESS, 0, false, true);
        assert!(l.contains("(no single process)") && l.contains("0x0889000D"));
        let l = session_line(&rows(), 0, 12, false, true);
        assert!(l.contains("root 10 chrome tree 3 procs"), "{l}");
    }
}
