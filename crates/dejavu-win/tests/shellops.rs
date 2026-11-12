//! Recycle Bin, clipboard and disk space against the real shell. Temp files only. Run
//! with `cargo test -p dejavu-win --test shellops --locked -- --ignored --test-threads=1`.
//!
//! `recycle_moves_a_temp_file` leaves one 1-byte `dejavu-test-*.tmp` in the Recycle Bin;
//! the bin is never emptied by a test.

use std::fs;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use dejavu_win::com::{ComGuard, spawn_mta};
use dejavu_win::shellops::{
    RecycleError, copy_files_to_clipboard, disk_space, recycle, recycle_traced,
};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

fn temp_file(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let p = dejavu_core::testdir::remove_at_exit(std::env::temp_dir().join(format!(
        "dejavu-test-{tag}-{}-{nanos}.tmp",
        std::process::id()
    )));
    fs::write(&p, b"x").unwrap();
    p
}

/// Runs `f` on a fresh STA thread, as the app's `DejaVu file ops` worker does.
fn on_sta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    thread::spawn(move || {
        let _com = ComGuard::sta();
        f()
    })
    .join()
    .unwrap()
}

#[test]
#[ignore = "desktop"]
fn recycle_refuses_mta() {
    let p = temp_file("mta");
    let (tx, rx) = mpsc::channel();
    let q = p.clone();
    spawn_mta("test mta", move || {
        let _ = tx.send(recycle(&q));
    })
    .join()
    .unwrap();
    let got = rx.recv().unwrap();
    assert!(matches!(got, Err(RecycleError::Failed(_))), "{got:?}");
    assert!(p.exists(), "the file is untouched");
    let _ = fs::remove_file(&p);
}

#[test]
#[ignore = "desktop"]
fn locked_file_is_not_no_recycle_bin() {
    let p = temp_file("locked");
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&p)
        .unwrap();
    let q = p.clone();
    let got = on_sta(move || recycle(&q));
    assert!(matches!(got, Err(RecycleError::Failed(_))), "{got:?}");
    assert!(p.exists(), "the file is still there");
    drop(held);
    let _ = fs::remove_file(&p);
}

#[test]
#[ignore = "desktop"]
fn recycle_moves_a_temp_file() {
    let p = temp_file("bin");
    let q = p.clone();
    let got = on_sta(move || recycle_traced(&q));
    let trace = got.expect("recycled");
    assert!(!p.exists(), "the file is gone");
    assert!(trace.landed_in_bin, "{trace:?}");
    assert!(!trace.deleted_permanently, "{trace:?}");
    println!("left one 1-byte file in the Recycle Bin: {}", p.display());
}

#[test]
#[ignore = "desktop"]
fn missing_file_is_failed() {
    let p = std::env::temp_dir().join("dejavu-test-no-such-file.tmp");
    let got = on_sta(move || recycle(&p));
    assert!(matches!(got, Err(RecycleError::Failed(_))), "{got:?}");
}

/// A message-only window: owns the clipboard, never shows.
struct Owner(HWND);

impl Owner {
    fn new() -> Owner {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("dejavu clipboard test"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("message-only window");
        Owner(hwnd)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn open(owner: &Owner) {
    for _ in 0..20 {
        if unsafe { OpenClipboard(Some(owner.0)) }.is_ok() {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("clipboard stayed busy");
}

/// The clipboard's text, if it holds any.
fn clipboard_text(owner: &Owner) -> Option<Vec<u16>> {
    open(owner);
    let text = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }
        .ok()
        .and_then(|h| {
            let mem = HGLOBAL(h.0);
            let p = unsafe { GlobalLock(mem) } as *const u16;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while unsafe { *p.add(n) } != 0 {
                n += 1;
            }
            let v = unsafe { std::slice::from_raw_parts(p, n + 1) }.to_vec();
            let _ = unsafe { GlobalUnlock(mem) };
            Some(v)
        });
    let _ = unsafe { CloseClipboard() };
    text
}

fn restore_text(owner: &Owner, text: &[u16]) {
    open(owner);
    unsafe {
        let _ = EmptyClipboard();
        let bytes = text.len() * 2;
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes).unwrap();
        let p = GlobalLock(mem) as *mut u16;
        std::ptr::copy_nonoverlapping(text.as_ptr(), p, text.len());
        let _ = GlobalUnlock(mem);
        let _ = SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(mem.0)));
        let _ = CloseClipboard();
    }
}

fn dropped_files(owner: &Owner) -> Vec<PathBuf> {
    open(owner);
    let mut out = Vec::new();
    if let Ok(h) = unsafe { GetClipboardData(u32::from(CF_HDROP.0)) } {
        let drop = HDROP(h.0);
        let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
        for i in 0..count {
            let len = unsafe { DragQueryFileW(drop, i, None) } as usize;
            let mut buf = vec![0u16; len + 1];
            let n = unsafe { DragQueryFileW(drop, i, Some(&mut buf)) } as usize;
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
        }
    }
    let _ = unsafe { CloseClipboard() };
    out
}

#[test]
#[ignore = "desktop"]
fn copy_puts_a_file_drop_on_the_clipboard() {
    let owner = Owner::new();
    let before = clipboard_text(&owner);
    let p = temp_file("clip é");
    let result = copy_files_to_clipboard(std::slice::from_ref(&p), owner.0.0 as isize);
    let files = dropped_files(&owner);
    match &before {
        Some(text) => restore_text(&owner, text),
        None => {
            open(&owner);
            let _ = unsafe { EmptyClipboard() };
            let _ = unsafe { CloseClipboard() };
        }
    }
    let _ = fs::remove_file(&p);
    result.expect("copied");
    assert_eq!(files, vec![p]);
}

#[test]
#[ignore = "desktop"]
fn disk_space_of_temp_is_some() {
    let d = disk_space(&std::env::temp_dir()).expect("temp has a volume");
    assert!(d.total > 0 && d.free <= d.total, "{d:?}");
    assert!(Path::new(&d.root).is_absolute(), "{d:?}");
}
