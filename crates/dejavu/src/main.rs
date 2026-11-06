#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod chime;
mod elevation;
mod hotkey_dialog;
mod hotkeys;
mod indicator;
mod issue;
// The window reads job states and flips the switch from Task 15 on; until then only
// the library, the exit and the tests reach every item.
#[cfg_attr(not(test), allow(dead_code))]
mod jobs;
// The window reads snapshots and sends edits from Task 14 on; until then only the
// save hook, the tray's folder change and the tests reach every item.
#[cfg_attr(not(test), allow(dead_code))]
mod library;
mod panic;
mod selftidy;
mod single_instance;
mod theme;
mod ui;
mod update;
mod window;

use dejavu_core::{log, shell};
use dejavu_win::{dll, paths};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

/// How long a `--takeover` relaunch waits for the old instance to finish its segment.
const TAKEOVER_WAIT_MS: u32 = 15_000;

fn main() {
    // 1. Before anything can load a game-folder dxgi.dll or d3d11.dll.
    dll::pin_system_dlls();

    // 1b. A background media job: no mutex, no log, no window, no config.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args == ["--media-worker"] {
        std::process::exit(dejavu_win::worker::serve(
            std::io::BufReader::new(std::io::stdin()),
            std::io::stdout(),
        ));
    }

    // 2. "Restart as administrator" hands over the old instance's pid: it needs seconds
    // to finalize its in-flight segment, and grabbing the mutex before it dies used to
    // end the relaunch as "already running".
    if let Some(pid) = shell::takeover_pid(&args) {
        wait_for_exit(pid);
    }

    // 3. A second launch pokes the first and leaves without logging.
    let Some(instance) = single_instance::acquire() else {
        single_instance::signal_existing();
        return;
    };

    // 4. First instance only: a running old copy holds the mutex, and its file couldn't
    // be deleted anyway. A rename lands in paths::exe_path before the startup line.
    selftidy::run();

    // 5. Version, elevation and location up front: log tails in issue reports span
    // updates, and "runs from a game folder" is invisible without the path.
    log::init(paths::log_path());
    log::write(&shell::startup_line(
        env!("CARGO_PKG_VERSION"),
        elevation::is_elevated(),
        &paths::exe_path(),
    ));

    // 6.
    panic::install();

    // The shell listens for later launches once its hotkey window exists.
    ui::adopt_instance(instance);

    // 7. The shell (hidden window, tray, balloons, settings, the exit sequence) gets its
    // own thread and the main thread goes to the window's event loop. The shell ends
    // the process when it is done: the Slint loop never ends it and never delays it,
    // and a leftover thread must not keep the process alive with no tray icon left.
    let shell = std::thread::Builder::new()
        .name("DejaVu shell".into())
        .spawn(|| std::process::exit(shell_exit_code(ui::run_shell)));
    let shell = match shell {
        Ok(shell) => shell,
        Err(e) => {
            log::write(&format!("shell thread failed: {e}"));
            std::process::exit(1);
        }
    };

    // 8-9.
    window::run_main(shell)
}

/// Exit code when the shell thread panics, as an uncaught panic on the main thread had.
const SHELL_PANIC_EXIT: i32 = 101;

/// Runs the shell and always yields an exit code. A panic outside the WndProc wrapper
/// (`Shell::new`, `App::start`, ...) unwinds only the shell thread: without this the
/// main thread would sit in the Slint loop forever, holding the single-instance mutex
/// with no tray icon left to quit it.
///
/// Not `panic::contained`: that marks the whole shell thread as contained for the life
/// of the process, and the panic hook skips contained threads. Every panic the WndProc
/// wrapper or `drain` catches would then show the error dialog with nothing in the log.
fn shell_exit_code(run: impl FnOnce() -> i32) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(code) => code,
        Err(payload) => {
            log::write(&format!(
                "DejaVu shell panicked: {}",
                dejavu_core::panic::payload_text(&*payload)
            ));
            SHELL_PANIC_EXIT
        }
    }
}

/// Waits up to 15 s for `pid` to exit; a process that cannot be opened is already gone.
fn wait_for_exit(pid: u32) {
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, TAKEOVER_WAIT_MS);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_exit_code_passes_the_shell_code_through() {
        assert_eq!(shell_exit_code(|| 0), 0);
        assert_eq!(shell_exit_code(|| 1), 1);
    }

    /// The panic hook skips contained threads: the shell must not run as one, or the
    /// panics its WndProc wrapper catches are never logged.
    #[test]
    fn the_shell_does_not_run_contained() {
        assert_eq!(
            shell_exit_code(|| i32::from(dejavu_core::panic::is_contained())),
            0
        );
    }

    #[test]
    fn shell_exit_code_turns_a_panic_into_an_exit() {
        assert_eq!(
            shell_exit_code(|| panic!("shell thread test panic")),
            SHELL_PANIC_EXIT
        );
    }
}
