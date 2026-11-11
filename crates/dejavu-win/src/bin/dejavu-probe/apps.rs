//! Probe modes for the stage 4b per-app audio spikes.
//!
//! `apps trees`: spike S7, one process snapshot plus every render endpoint's audio
//! sessions, with the raw `GetProcessId` result, so a session that is not one process
//! (`AUDCLNT_S_NO_SINGLE_PROCESS`) or belongs to the system sounds is visible.
//! `apps orphan`: spike S7 step 2, does include process loopback on a parent still hear
//! a grandchild whose own parent has already exited.
//! `apps level <pid> <include|exclude> [s]` measures one capture; `apps fixture <mp4>` writes a clip.
//! `apps spawn-child --orphan` and `apps tone-child <ms>` are its helpers.
//! `apps sum <n> [runs <r>] [out <dir>]`: spike S1, n include captures placed against
//! one QPC origin and summed, beside the exclude route and the endpoint capture.

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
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
        Some("trees") => trees(),
        Some("orphan") => orphan(),
        Some("sum") => sum(&args[1..]),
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
        Some("tone-child") => {
            tone_child(args.get(1).and_then(|m| m.parse().ok()).unwrap_or(10_000))
        }
        other => {
            eprintln!("unknown apps command: {other:?}");
            ExitCode::from(2)
        }
    }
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
/// The level member's stream: silence for this long, then 1 kHz until `STREAM_MS`.
const LEVEL_LEAD_MS: u32 = 1400;
/// The first onset member's lead; the next ones follow `ONSET_STEP_MS` apart.
const ONSET_LEAD_MS: u32 = 1500;
const ONSET_STEP_MS: u32 = 200;
/// Each onset member plays a 660 Hz burst this long, then its stream ends.
const BURST_MS: u32 = 100;
/// The probe's `tone` caps a stream at 3000 ms.
const STREAM_MS: u32 = 3000;
/// How long the captures run after the last member is up.
const LISTEN_MS: u64 = 3400;
/// Onset detection: a 4 ms Goertzel window stepped 1 ms.
const ONSET_WIN: usize = RATE / 250;
const ONSET_HOP: usize = RATE / 1000;
/// Windows below the threshold before a rise counts as a new onset (20 ms).
const ONSET_QUIET: usize = 20;
/// A hole: this many frames or more in a row at |sample| <= 1 on both channels (2 ms).
const HOLE_FRAMES: usize = RATE / 500;
/// Pass bars (design 5).
const ONSET_BAR_MS: f64 = 10.0;
const LEVEL_BAR_DB: f64 = 1.0;
/// An onset in the routes is paired with a member's own onset within this much.
const PAIR_MS: f64 = 60.0;

/// Places packets on one timeline of interleaved stereo frames, `len` frames long, frame 0
/// at QPC `origin` (seconds). A packet without a stamp follows the one before it. Returns
/// the timeline and how many packets had no stamp.
fn place(packets: &[dejavu_win::audio::RawPacket], origin: f64, len: usize) -> (Vec<i16>, u32) {
    let mut out = vec![0i16; len * 2];
    let mut next: i64 = 0;
    let mut unstamped = 0;
    for p in packets {
        let start = if p.at.is_nan() {
            unstamped += 1;
            next
        } else {
            ((p.at - origin) * RATE as f64).round() as i64
        };
        let frames = p.frames as i64;
        for f in 0..frames {
            let at = start + f;
            if at < 0 || at >= len as i64 {
                continue;
            }
            let (l, r) = match &p.data {
                Some(d) => (d[2 * f as usize], d[2 * f as usize + 1]),
                None => (0, 0),
            };
            out[2 * at as usize] = l;
            out[2 * at as usize + 1] = r;
        }
        next = start + frames;
    }
    (out, unstamped)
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

/// Onsets of `hz` in `mono`: the frame (window centre) where the windowed amplitude first
/// reaches half the loudest window after `ONSET_QUIET` quiet windows.
fn onsets(mono: &[i16], hz: f64) -> Vec<usize> {
    let amps: Vec<f64> = (0..mono.len().saturating_sub(ONSET_WIN))
        .step_by(ONSET_HOP)
        .map(|i| goertzel(&mono[i..i + ONSET_WIN], hz))
        .collect();
    let peak = amps.iter().copied().fold(0.0, f64::max);
    if peak <= 0.0 {
        return Vec::new();
    }
    let thr = peak / 2.0;
    let mut quiet = ONSET_QUIET;
    let mut out = Vec::new();
    for (k, a) in amps.iter().enumerate() {
        if *a >= thr {
            if quiet >= ONSET_QUIET {
                out.push(k * ONSET_HOP + ONSET_WIN / 2);
            }
            quiet = 0;
        } else {
            quiet += 1;
        }
    }
    out
}

/// The first frame of `mono` louder than a quarter of its peak. A member's stream reads a
/// few units of noise before its tone (measured +-2), so the first nonzero frame is the
/// stream's start, not the sound's. `None` when the peak is noise only (|v| <= 4).
fn first_sound(mono: &[i16]) -> Option<usize> {
    let peak = mono.iter().map(|v| v.unsigned_abs()).max()?;
    if peak <= 4 {
        return None;
    }
    mono.iter().position(|v| v.unsigned_abs() > peak / 4)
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

/// The entry of `list` nearest to `at`, when within `tol` frames.
fn nearest(list: &[usize], at: usize, tol: usize) -> Option<usize> {
    list.iter()
        .copied()
        .min_by_key(|v| v.abs_diff(at))
        .filter(|v| v.abs_diff(at) <= tol)
}

fn ms(frames: f64) -> f64 {
    frames * 1000.0 / RATE as f64
}

/// One run's numbers.
#[derive(Debug, Default, Clone)]
struct RunResult {
    /// Per onset member: sum onset minus exclude onset, and endpoint minus exclude, in ms.
    /// `None`: that onset was not found in one of the routes.
    sum_vs_exclude: Vec<Option<f64>>,
    endpoint_vs_exclude: Vec<Option<f64>>,
    level_db: f64,
    exclude_level_db: f64,
    sum_holes: usize,
    endpoint_holes: usize,
    unmatched_holes: Vec<(usize, usize)>,
    unstamped: u32,
}

/// Analyses one run: `members[0]` is the level member, the rest onset members.
fn analyse(members: &[Vec<i16>], exclude: &[i16], endpoint: &[i16], sum: &[i16]) -> RunResult {
    let mut r = RunResult::default();
    let tol = PAIR_MS as usize * RATE / 1000;
    let x_on = onsets(&left(exclude), 660.0);
    let s_on = onsets(&left(sum), 660.0);
    let e_on = onsets(&left(endpoint), 660.0);
    for m in members.iter().skip(1) {
        let Some(own) = first_sound(&left(m)) else {
            r.sum_vs_exclude.push(None);
            r.endpoint_vs_exclude.push(None);
            continue;
        };
        let x = nearest(&x_on, own, tol);
        let s = nearest(&s_on, own, tol);
        let e = nearest(&e_on, own, tol);
        let diff = |a: Option<usize>| match (a, x) {
            (Some(a), Some(x)) => Some(ms(a as f64 - x as f64)),
            _ => None,
        };
        r.sum_vs_exclude.push(diff(s));
        r.endpoint_vs_exclude.push(diff(e));
    }
    if let Some(l0) = members.first().and_then(|m| first_sound(&left(m))) {
        let from = l0 + RATE / 10;
        let to = (l0 + RATE * 3 / 2).min(sum.len() / 2);
        let amp = |t: &[i16]| tone_level(&left(t)[from.min(to)..to], 1000.0);
        let (s, e, x) = (amp(sum), amp(endpoint), amp(exclude));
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
        let sh = holes(sum, hole_from, to);
        let eh = holes(endpoint, hole_from, to);
        r.sum_holes = sh.len();
        r.endpoint_holes = eh.len();
        r.unmatched_holes = unmatched(&sh, &eh);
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

/// The probe `tone` arguments for member `k` of a run.
fn member_args(k: usize) -> Vec<String> {
    let s = |v: &str| v.to_string();
    if k == 0 {
        vec![
            s("tone"),
            s("1000"),
            STREAM_MS.to_string(),
            s("dual"),
            s("lead"),
            LEVEL_LEAD_MS.to_string(),
        ]
    } else {
        let lead = ONSET_LEAD_MS + ONSET_STEP_MS * (k as u32 - 1);
        vec![
            s("tone"),
            s("660"),
            (lead + BURST_MS).to_string(),
            s("dual"),
            s("lead"),
            lead.to_string(),
        ]
    }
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

/// One measured run, or why it could not run.
fn sum_run(
    exe: &std::path::Path,
    n: usize,
    exclude_pid: u32,
    wav: Option<(PathBuf, PathBuf)>,
) -> std::result::Result<(RunResult, f64), String> {
    use dejavu_win::audio::{RawCapture, RawPacket, qpc_seconds};
    let origin = qpc_seconds();
    let mut endpoint = RawCapture::endpoint().map_err(|e| format!("endpoint: {e}"))?;
    let mut exclude =
        RawCapture::process(exclude_pid, false).map_err(|e| format!("exclude: {e}"))?;
    let mut children: Vec<std::process::Child> = Vec::new();
    for k in 0..n {
        match spawn_piped(exe, &member_args(k)) {
            Some(c) => children.push(c),
            None => break,
        }
    }
    let kill_all = |children: &mut Vec<std::process::Child>| {
        for c in children.iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    };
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
    while std::time::Instant::now() < until && failed.is_none() {
        let mut step = || -> Result<()> {
            endpoint.read(&mut e_packets)?;
            exclude.read(&mut x_packets)?;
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
    drop(members);
    drop(exclude);
    drop(endpoint);
    kill_all(&mut children);
    if let Some(f) = failed {
        return Err(f);
    }
    let len = ((qpc_seconds() - origin) * RATE as f64) as usize + RATE / 10;
    let (e, mut unstamped) = place(&e_packets, origin, len);
    let (x, u) = place(&x_packets, origin, len);
    unstamped += u;
    let mut sum = vec![0i16; len * 2];
    let mut placed = Vec::new();
    for p in &m_packets {
        let (t, u) = place(p, origin, len);
        unstamped += u;
        sum_into(&mut sum, &t);
        placed.push(t);
    }
    if let Some((s_path, e_path)) = wav {
        let _ = write_wav(&s_path, &sum);
        let _ = write_wav(&e_path, &e);
    }
    let mut r = analyse(&placed, &x, &e, &sum);
    r.unstamped = unstamped;
    Ok((r, act_ms))
}

fn fmt_opt(v: &[Option<f64>]) -> String {
    v.iter()
        .map(|d| d.map_or("missing".to_string(), |d| format!("{d:+.2}")))
        .collect::<Vec<_>>()
        .join(",")
}

/// `apps sum <n> [runs <r>] [out <dir>]`: spike S1. Each run starts n member children
/// (one 1 kHz level tone, n-1 staggered 660 Hz onsets, all at `TONE_PEAK_DUAL`), captures
/// each member by include process loopback, the exclude route (everything but an idle
/// helper) and the default endpoint, all against one QPC origin, sums the members with a
/// saturating add and compares. Prints one `S1 run` line per run and an `S1 verdict` line.
fn sum(args: &[String]) -> ExitCode {
    let Some((n, runs, out)) = parse_sum(args) else {
        eprintln!("usage: apps sum <2..8> [runs <1..20>] [out <dir>]");
        return ExitCode::from(2);
    };
    let _com = ComGuard::mta();
    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::from(1);
    };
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
    if let Some(d) = &out {
        let _ = std::fs::create_dir_all(d);
    }
    let mut t = SumTally {
        runs,
        measured: 0,
        worst_onset: 0.0,
        missing: 0,
        lo_db: f64::INFINITY,
        hi_db: f64::NEG_INFINITY,
        holes: 0,
    };
    for i in 0..runs {
        let wav = out.as_ref().map(|d| {
            (
                d.join(format!("s1_sum_n{n}_r{i}.wav")),
                d.join(format!("s1_endpoint_n{n}_r{i}.wav")),
            )
        });
        // The exclude route leaves out an idle helper, so every member stays in it. A fresh
        // helper per run: `idle` sleeps at most 60 s, and a dead helper's PID could be
        // reused by a member child.
        let Some(mut helper) = spawn_piped(&exe, &["idle".into(), "60000".into()]) else {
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
            Ok((r, act_ms)) => {
                t.measured += 1;
                for d in r.sum_vs_exclude.iter() {
                    match d {
                        Some(d) => t.worst_onset = t.worst_onset.max(d.abs()),
                        None => t.missing += 1,
                    }
                }
                t.lo_db = t.lo_db.min(r.level_db);
                t.hi_db = t.hi_db.max(r.level_db);
                t.holes += r.unmatched_holes.len();
                println!(
                    "S1 run n={n} i={i} act_ms {act_ms:.0} sum_minus_exclude_ms [{}] endpoint_minus_exclude_ms [{}] level_sum_vs_endpoint_db {:+.2} level_exclude_vs_endpoint_db {:+.2} holes sum {} endpoint {} sum_only {:?} unstamped {}",
                    fmt_opt(&r.sum_vs_exclude),
                    fmt_opt(&r.endpoint_vs_exclude),
                    r.level_db,
                    r.exclude_level_db,
                    r.sum_holes,
                    r.endpoint_holes,
                    r.unmatched_holes
                        .iter()
                        .map(|(s, l)| format!("{:.1}ms@{:.1}ms", ms(*l as f64), ms(*s as f64)))
                        .collect::<Vec<_>>(),
                    r.unstamped
                );
            }
            Err(e) => println!("S1 run n={n} i={i} NOT MEASURED: {e}"),
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let (pass, level) = s1_verdict(&t, sysfx_disabled);
    println!(
        "S1 verdict n={n} runs {}/{} worst_onset_ms {:.2} missing_onsets {} {level} sum_only_holes {} pass {pass}",
        t.measured, t.runs, t.worst_onset, t.missing, t.holes
    );
    ExitCode::SUCCESS
}

/// What the S1 runs of one `apps sum` added up to.
#[derive(Clone, Copy, Debug)]
struct SumTally {
    runs: usize,
    measured: usize,
    worst_onset: f64,
    missing: usize,
    lo_db: f64,
    hi_db: f64,
    holes: usize,
}

/// The S1 verdict and its level field. The level bar holds only with effects off
/// (Disable_SysFx 1); otherwise the level is printed as not judged and left out of `pass`.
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
        && t.missing == 0
        && t.worst_onset <= ONSET_BAR_MS
        && (!judged || level_ok)
        && t.holes == 0;
    (pass, level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_win::audio::RawPacket;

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

    #[test]
    fn place_puts_packets_at_their_stamps_and_follows_unstamped_ones() {
        let a = packet(10.0 + 0.001, Some(vec![5; 20]), 10);
        let b = packet(f64::NAN, Some(vec![7; 8]), 4);
        let c = packet(10.0 + 0.002, None, 10);
        let (t, unstamped) = place(&[a, b, c], 10.0, 200);
        assert_eq!(unstamped, 1);
        let l = left(&t);
        // 1 ms = 48 frames: a covers 48..58, b follows at 58..62, c (silent) at 96.
        assert_eq!(l[47], 0);
        assert_eq!(l[48], 5);
        assert_eq!(l[57], 5);
        assert_eq!(l[58], 7);
        assert_eq!(l[61], 7);
        assert_eq!(l[62], 0);
        assert!(l[96..106].iter().all(|v| *v == 0));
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
    fn onsets_find_each_burst_within_two_ms_beside_a_steady_tone() {
        let frames = RATE * 2;
        let mut x = sine(1000.0, 163.0, frames);
        for start in [RATE / 2, RATE] {
            let burst = sine(660.0, 163.0, RATE / 10);
            for (i, v) in burst.iter().enumerate() {
                x[2 * start + i] = x[2 * start + i].saturating_add(*v);
            }
        }
        let found = onsets(&left(&x), 660.0);
        assert_eq!(found.len(), 2, "{found:?}");
        for (f, want) in found.iter().zip([RATE / 2, RATE]) {
            assert!(f.abs_diff(want) <= 2 * RATE / 1000, "{f} vs {want}");
        }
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
    fn analyse_passes_a_sum_equal_to_the_endpoint_and_flags_a_shift() {
        // Member 0: 1 kHz from 0.2 s; member 1: a 660 Hz burst at 0.5 s.
        let len = RATE;
        let mut m0 = vec![0i16; len * 2];
        let tone = sine(1000.0, 163.0, len - RATE / 5);
        m0[2 * (RATE / 5)..].copy_from_slice(&tone);
        let mut m1 = vec![0i16; len * 2];
        let burst = sine(660.0, 163.0, RATE / 10);
        m1[RATE..RATE + burst.len()].copy_from_slice(&burst);
        let mut sum = vec![0i16; len * 2];
        sum_into(&mut sum, &m0);
        sum_into(&mut sum, &m1);
        let r = analyse(&[m0.clone(), m1.clone()], &sum, &sum, &sum);
        assert_eq!(r.sum_vs_exclude.len(), 1);
        assert!(r.sum_vs_exclude[0].unwrap().abs() < 0.5);
        assert!(r.level_db.abs() < 0.1);
        assert!(r.unmatched_holes.is_empty());
        // The exclude route hears the burst 15 ms later: the sum reads -15 ms.
        let shift = 15 * RATE / 1000;
        let mut late = vec![0i16; len * 2];
        sum_into(&mut late, &m0);
        late[2 * (RATE / 2 + shift)..2 * (RATE / 2 + shift) + burst.len()]
            .iter_mut()
            .zip(&burst)
            .for_each(|(a, b)| *a = a.saturating_add(*b));
        let r = analyse(&[m0, m1], &late, &sum, &sum);
        let d = r.sum_vs_exclude[0].unwrap();
        assert!((d + 15.0).abs() < 2.0, "{d}");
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

    #[test]
    fn level_bar_is_judged_only_with_effects_disabled() {
        let clean = SumTally {
            runs: 10,
            measured: 10,
            worst_onset: 3.0,
            missing: 0,
            lo_db: -0.2,
            hi_db: 0.4,
            holes: 0,
        };
        let loud = SumTally {
            hi_db: 1.9,
            ..clean
        };
        let late = SumTally {
            worst_onset: 11.0,
            ..clean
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
            assert!(!s1_verdict(&late, fx).0);
        }
        assert!(
            !s1_verdict(
                &SumTally {
                    measured: 9,
                    ..clean
                },
                Some(true)
            )
            .0
        );
        assert!(
            !s1_verdict(
                &SumTally {
                    missing: 1,
                    ..clean
                },
                Some(true)
            )
            .0
        );
        assert!(!s1_verdict(&SumTally { holes: 1, ..clean }, Some(true)).0);
    }

    #[test]
    fn member_args_stay_inside_the_tone_cap() {
        for k in 0..8 {
            let a = member_args(k);
            let ms: u32 = a[2].parse().unwrap();
            let lead: u32 = a[5].parse().unwrap();
            assert!(ms <= STREAM_MS && lead < ms, "{a:?}");
        }
        assert_eq!(member_args(0)[1], "1000");
        assert_eq!(member_args(3)[1], "660");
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
