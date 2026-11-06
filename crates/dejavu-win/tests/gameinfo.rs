//! Game identity from the exe: path, version strings, icon. Run with
//! `cargo test -p dejavu-win --test gameinfo --locked -- --ignored --test-threads=1`.

use std::path::Path;
use std::time::{Duration, Instant};

use dejavu_win::gameinfo::{icon_rgba, read};
use dejavu_win::native::{process_image_path, process_list};

#[test]
#[ignore = "desktop"]
fn notepad_has_a_name_and_an_icon() {
    let info = read(Path::new(r"C:\Windows\System32\notepad.exe"));
    let named = info.file_description.as_deref() == Some("Notepad")
        || info
            .product_name
            .as_deref()
            .is_some_and(|p| p.contains("Windows"));
    assert!(named, "{info:?}");
    let icon = info.icon.expect("notepad has an icon");
    assert_eq!((icon.width, icon.height), (64, 64));
    assert_eq!(icon.pixels.len(), 64 * 64 * 4);
    let alphas: Vec<u8> = icon
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| p[3])
        .collect();
    assert!(alphas.iter().any(|&a| a > 0), "some pixel is drawn");
    assert!(alphas.contains(&0), "some pixel is transparent");
}

#[test]
#[ignore = "desktop"]
fn missing_exe_is_empty() {
    let p = Path::new(r"C:\no\such\dir\dejavu-missing-game.exe");
    let info = read(p);
    assert_eq!(info.file_description, None);
    assert_eq!(info.product_name, None);
    assert!(info.icon.is_none());
    assert!(icon_rgba(p, 64).is_none());
}

#[test]
#[ignore = "desktop"]
fn own_process_path() {
    let got = process_image_path(std::process::id()).expect("our own path");
    let want = std::env::current_exe().unwrap();
    assert_eq!(
        got.to_string_lossy().to_lowercase(),
        want.to_string_lossy().to_lowercase()
    );
}

#[test]
#[ignore = "desktop"]
fn dead_pid_is_none() {
    // Pids are multiples of 4; an odd one is never a live process.
    assert_eq!(process_image_path(0xFFFF_FFF1), None);
}

#[test]
#[ignore = "desktop"]
fn protected_process_is_none() {
    let mut pids = vec![4u32];
    pids.extend(
        process_list()
            .into_iter()
            .filter(|p| p.1.eq_ignore_ascii_case("csrss"))
            .map(|p| p.0),
    );
    assert!(pids.len() > 1, "csrss found through Toolhelp");
    for pid in pids {
        let t = Instant::now();
        let got = process_image_path(pid);
        let took = t.elapsed();
        println!("pid {pid}: {got:?} in {took:?}");
        assert!(took < Duration::from_millis(50), "pid {pid} took {took:?}");
    }
}
