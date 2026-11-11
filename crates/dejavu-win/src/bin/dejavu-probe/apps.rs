//! Probe modes for the stage 4b per-app audio spikes.
//!
//! `apps trees`: spike S7, one process snapshot plus every render endpoint's audio
//! sessions, with the raw `GetProcessId` result, so a session that is not one process
//! (`AUDCLNT_S_NO_SINGLE_PROCESS`) or belongs to the system sounds is visible.
//! `apps orphan`: spike S7 step 2, does include process loopback on a parent still hear
//! a grandchild whose own parent has already exited.
//! `apps level <pid> <include|exclude> [s]` measures one capture; `apps fixture <mp4>` writes a clip.
//! `apps spawn-child --orphan` and `apps tone-child <ms>` are its helpers.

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

#[cfg(test)]
mod tests {
    use super::*;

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
