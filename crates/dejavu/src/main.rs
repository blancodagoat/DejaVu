#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod chime;
mod elevation;
mod hotkey_dialog;
mod hotkeys;
mod indicator;
mod issue;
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

    // 2. "Restart as administrator" hands over the old instance's pid: it needs seconds
    // to finalize its in-flight segment, and grabbing the mutex before it dies used to
    // end the relaunch as "already running".
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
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
        .spawn(|| std::process::exit(ui::run_shell()));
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

/// Waits up to 15 s for `pid` to exit; a process that cannot be opened is already gone.
fn wait_for_exit(pid: u32) {
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, TAKEOVER_WAIT_MS);
            let _ = CloseHandle(h);
        }
    }
}
