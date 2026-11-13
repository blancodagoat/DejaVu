use dejavu_win::native::{
    app_name, find_exclude_pid, foreground_app, is_window, list_displays, list_windows,
    max_display_refresh, monitor_from_device_name, primary_monitor, process_list, process_name,
};

fn stem() -> String {
    std::env::current_exe()
        .unwrap()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn own_process_name() {
    assert_eq!(process_name(std::process::id()).unwrap(), stem());
}

#[test]
fn own_process_listed_with_start_time() {
    let me = std::process::id();
    let (_, name, start) = process_list().into_iter().find(|p| p.0 == me).unwrap();
    assert_eq!(name, stem());
    assert!(start.is_some());
}

#[test]
fn exclude_finds_self_case_insensitively() {
    assert_eq!(
        find_exclude_pid(&[stem().to_uppercase()]),
        std::process::id()
    );
    assert_eq!(find_exclude_pid(&["no-such-process-dejavu".into()]), 0);
}

#[test]
fn foreground_app_never_empty() {
    assert!(!foreground_app().is_empty());
}

#[test]
fn app_name_of_pid() {
    // The hotkey thread captures only the pid; the save worker resolves the name.
    assert_eq!(app_name(0), "unknown");
    assert_eq!(app_name(std::process::id()), stem().to_lowercase());
}

/// build.rs embeds tests/test.manifest into every integration test binary, so this
/// process is shown Windows 10.0 like DejaVu.exe (without it: 6.2). Media Foundation
/// stamps that into each MP4 it writes, and the gated suites rely on it (see
/// `reader_mistime_fixture` in tests/remux.rs).
#[test]
fn test_binary_has_the_app_compatibility_manifest() {
    assert_eq!(dejavu_win::testutil::process_windows_version(), (10, 0));
}

#[test]
fn null_window_is_not_a_window() {
    assert!(!is_window(0));
}

#[test]
#[ignore = "desktop"]
fn displays_and_primary() {
    let displays = list_displays();
    if displays.is_empty() {
        println!("SKIP: no attached display");
        return;
    }
    assert!(primary_monitor() != 0);
    assert!(max_display_refresh() >= 60);
    let (_, dev) = &displays[0];
    assert!(monitor_from_device_name(&dev.to_lowercase()) != 0);
    assert_eq!(monitor_from_device_name(r"\\.\NOPE99"), 0);
    for (h, title) in list_windows(5) {
        assert!(is_window(h) && !title.is_empty());
    }
}

#[test]
#[ignore = "desktop"]
fn list_windows_skips_own_process() {
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, IsWindowVisible, SW_SHOWNOACTIVATE, ShowWindow,
        WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    // A visible, titled top-level window: exactly what the capture picker lists. Far
    // off-screen and never activated, so the desktop does not change under the user.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("dejavu own window"),
            WS_OVERLAPPEDWINDOW,
            -32000,
            -32000,
            200,
            200,
            None,
            None,
            None,
            None,
        )
    }
    .unwrap();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let listed = list_windows(4096);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    assert!(visible);
    assert!(
        listed.iter().all(|(h, _)| *h != hwnd.0 as isize),
        "our own window was offered as a capture target"
    );
}
