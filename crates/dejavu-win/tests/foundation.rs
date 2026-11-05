use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dejavu_win::com::{ComGuard, lock, lock_for, spawn_mta};
use dejavu_win::paths::{known_or_exe_dir, quarantine_dir_of};
use windows::Win32::System::Com::{APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, CoGetApartmentType};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn apartment() -> APTTYPE {
    let (mut t, mut q) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
    unsafe { CoGetApartmentType(&mut t, &mut q) }.unwrap();
    t
}

#[test]
fn mta_guard_is_mta() {
    let _g = ComGuard::mta();
    assert_eq!(apartment(), APTTYPE_MTA);
}

#[test]
fn lock_for_times_out() {
    let m = Mutex::new(());
    let _h = m.lock();
    let t = Instant::now();
    assert!(lock_for(&m, ms(100)).is_none());
    assert!(t.elapsed() >= ms(100));
}

#[test]
fn poisoned_lock_recovers() {
    let m = Arc::new(Mutex::new(1));
    let m2 = m.clone();
    let _ = thread::spawn(move || {
        let _g = m2.lock();
        panic!()
    })
    .join();
    assert!(m.is_poisoned());
    assert_eq!(*lock(&m), 1);
    assert!(lock_for(&m, ms(10)).is_some());
}

#[test]
fn spawn_mta_contains_panic() {
    // join is Ok: the panic was contained
    spawn_mta("t", || {
        assert_eq!(apartment(), APTTYPE_MTA);
        panic!("x")
    })
    .join()
    .unwrap();
}

#[test]
fn known_folder_fallback() {
    assert_eq!(
        known_or_exe_dir("", Path::new(r"C:\app"), &["DejaVu"]),
        PathBuf::from(r"C:\app\DejaVu")
    );
    assert_eq!(
        known_or_exe_dir(
            r"C:\Users\x\AppData\Local",
            Path::new(r"C:\app"),
            &["DejaVu", "buffer"]
        ),
        PathBuf::from(r"C:\Users\x\AppData\Local\DejaVu\buffer")
    );
}

#[test]
fn quarantine_is_sibling() {
    assert_eq!(
        quarantine_dir_of(Path::new(r"C:\b\buffer")),
        PathBuf::from(r"C:\b\buffer-quarantine")
    );
}

#[test]
#[ignore = "desktop"]
fn shadowed_dlls_do_not_break_pin() {
    let dir = std::env::temp_dir().join(format!("dejavu-pin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("dejavu-probe.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_dejavu-probe"), &exe).unwrap();
    let decoy = Path::new(r"C:\Windows\System32\version.dll");
    std::fs::copy(decoy, dir.join("d3d11.dll")).unwrap();
    std::fs::copy(decoy, dir.join("dxgi.dll")).unwrap();

    // "probe" builds a full capture engine on top of the pinned DLLs.
    let statuses: Vec<_> = ["pin", "probe"]
        .into_iter()
        .map(|mode| (mode, run_within_60s(&exe, mode, &dir)))
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    if !has_hardware_device() {
        println!("SKIP: no hardware D3D11 device");
        return;
    }
    for (mode, code) in statuses {
        assert_eq!(code, Some(0), "probe {mode} failed with shadowed DLLs");
    }
}

fn run_within_60s(exe: &Path, mode: &str, dir: &Path) -> Option<i32> {
    let mut child = Command::new(exe)
        .arg(mode)
        .current_dir(dir)
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s.code();
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("probe {mode} did not exit within 60 s");
        }
        thread::sleep(ms(50));
    }
}

/// Same probe without decoys: tells "no GPU" apart from "the decoy was loaded".
fn has_hardware_device() -> bool {
    Command::new(env!("CARGO_BIN_EXE_dejavu-probe"))
        .arg("pin")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
