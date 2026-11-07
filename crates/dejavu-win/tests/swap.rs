//! The crash-safe replace of a verified clip and the start-up backup recovery. Encodes a
//! shrink fixture: take the GPU lock and run with
//! `cargo test -p dejavu-win --test swap --locked -- --ignored --test-threads=1`.
//!
//! The Recycle Bin is never used: the test journal "recycles" into a temp bin dir. The
//! fixtures' tones (-40 dBFS) are written and read, never played; the player is muted.

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use dejavu_core::naming::{backup_path, is_backup, shrink_part_path};
use dejavu_core::size_policy::encode_threads;
use dejavu_win::com::ComGuard;
use dejavu_win::mf::probe_video;
use dejavu_win::player::{
    Player, PlayerEvent, PlayerOptions, create_surface, destroy_surface, place_surface,
};
use dejavu_win::recovery::{remove_part_files, remove_shrink_leftovers};
use dejavu_win::swap::{Journal, recover_backups, replace_verified, replace_verified_with};
use dejavu_win::testutil::write_detail_fixture;
use dejavu_win::transcode::{Control, shrink_encode};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

const CLIP: &str = "game_2026-11-06_230405.mp4";

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-swap-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A real clip and its marked shrink, written once per test process.
fn fixtures() -> &'static (PathBuf, PathBuf) {
    static F: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    F.get_or_init(|| {
        let _g = ComGuard::mta();
        let d = dir("fixtures");
        let src = d.join("src.mp4");
        write_detail_fixture(&src, 640, 360, 30, 3, 1).unwrap();
        let out = d.join("shrunk.mp4");
        let threads =
            encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32));
        shrink_encode(
            &src,
            &out,
            40,
            threads,
            u64::MAX,
            &Control::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(dejavu_core::mp4::read_marker_path(&out).is_some());
        (src, out)
    })
}

fn bytes(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

/// `root` holds the clip (an old mtime) and its shrink's part file.
fn setup(root: &Path) -> (PathBuf, PathBuf, SystemTime) {
    let (src, out) = fixtures();
    let clip = root.join(CLIP);
    std::fs::copy(src, &clip).unwrap();
    let old = SystemTime::now() - Duration::from_secs(3 * 86_400 + 1234);
    std::fs::File::options()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let old = std::fs::metadata(&clip).unwrap().modified().unwrap();
    let part = shrink_part_path(&clip);
    std::fs::copy(out, &part).unwrap();
    (clip, part, old)
}

fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The journal in a list; "recycled" files move into `bin`.
struct TestJournal {
    pending: Mutex<Vec<PathBuf>>,
    bin: PathBuf,
}

impl TestJournal {
    fn new(bin: PathBuf) -> TestJournal {
        std::fs::create_dir_all(&bin).unwrap();
        TestJournal {
            pending: Mutex::new(Vec::new()),
            bin,
        }
    }
}

impl Journal for TestJournal {
    fn add_pending(&self, original: &Path) {
        let mut p = self.pending.lock().unwrap();
        if !p.iter().any(|q| q == original) {
            p.push(original.to_path_buf());
        }
    }
    fn clear_pending(&self, original: &Path) {
        self.pending.lock().unwrap().retain(|q| q != original);
    }
    fn pending(&self) -> Vec<PathBuf> {
        self.pending.lock().unwrap().clone()
    }
    fn recycle(&self, p: &Path) -> Result<(), String> {
        std::fs::rename(p, self.bin.join(p.file_name().unwrap())).map_err(|e| e.to_string())
    }
}

fn decodes(p: &Path) -> bool {
    probe_video(p, 3).is_ok_and(|r| r.frames > 0)
}

#[test]
#[ignore = "media"]
fn replace_keeps_name_and_mtime() {
    let _g = ComGuard::mta();
    let d = dir("replace");
    let root = d.join("clips");
    std::fs::create_dir_all(&root).unwrap();
    let (clip, part, old) = setup(&root);
    let j = TestJournal::new(d.join("bin"));
    replace_verified(&clip, &part, &j).unwrap();

    assert_eq!(bytes(&clip), bytes(&fixtures().1));
    assert_eq!(std::fs::metadata(&clip).unwrap().modified().unwrap(), old);
    assert_eq!(names(&root), vec![CLIP.to_string()]);
    assert!(j.pending().is_empty());
    let recycled = d.join("bin").join("game_2026-11-06_230405.original.mp4");
    assert_eq!(bytes(&recycled), bytes(&fixtures().0));
    assert_eq!(names(&d.join("bin")).len(), 1);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn crash_at_every_swap_step() {
    let _g = ComGuard::mta();
    let (src, out) = fixtures();
    for n in 1..=6u8 {
        let d = dir(&format!("crash{n}"));
        let root = d.join("clips");
        std::fs::create_dir_all(&root).unwrap();
        let (clip, part, _) = setup(&root);
        let j = TestJournal::new(d.join("bin"));
        let r = replace_verified_with(&clip, &part, &j, &|s| s != n);
        assert!(r.is_err(), "step {n}: the hook stops the swap");

        // The next start: the startup sweep, then the jobs thread's recovery.
        remove_part_files(&root);
        let lines = recover_backups(&root, &j);
        println!("step {n}: {lines:?}");

        assert_eq!(names(&root), vec![CLIP.to_string()], "step {n}");
        assert!(decodes(&clip), "step {n}: the clip decodes");
        let now = bytes(&clip);
        assert!(
            now == bytes(src) || now == bytes(out),
            "step {n}: the clip is the old or the new file"
        );
        assert!(
            !names(&root).iter().any(|f| is_backup(Path::new(f))),
            "step {n}"
        );
        assert!(j.pending().is_empty(), "step {n}: journal empty");
        if n >= 4 {
            assert_eq!(now, bytes(out), "step {n}: the new file stays");
            let bin = names(&d.join("bin"));
            assert_eq!(bin.len(), 1, "step {n}: {bin:?}");
            assert_eq!(bytes(&d.join("bin").join(&bin[0])), bytes(src), "step {n}");
        } else {
            assert_eq!(now, bytes(src), "step {n}: the old file stays");
            assert!(names(&d.join("bin")).is_empty(), "step {n}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
#[ignore = "media"]
fn in_use_changes_nothing() {
    let _g = ComGuard::mta();
    let d = dir("in-use");
    let root = d.join("clips");
    std::fs::create_dir_all(&root).unwrap();
    let (clip, part, _) = setup(&root);
    let j = TestJournal::new(d.join("bin"));
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&clip)
        .unwrap();
    assert_eq!(
        replace_verified(&clip, &part, &j),
        Err("in use".to_string())
    );
    drop(held);
    assert_eq!(bytes(&clip), bytes(&fixtures().0));
    assert_eq!(bytes(&part), bytes(&fixtures().1));
    assert!(!backup_path(&clip).exists());
    assert!(j.pending().is_empty());
    assert!(names(&d.join("bin")).is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

extern "system" fn parent_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// An off-screen parent shown without activation, and its video surface.
struct Stage {
    parent: HWND,
    surface: isize,
}

impl Stage {
    fn new() -> Stage {
        unsafe {
            let inst = GetModuleHandleW(None).unwrap();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(parent_proc),
                hInstance: inst.into(),
                lpszClassName: w!("DejaVu.SwapTestParent"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let parent = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("DejaVu.SwapTestParent"),
                w!("DejaVu swap test"),
                WS_POPUP,
                -32000,
                -32000,
                640,
                360,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .unwrap();
            let _ = ShowWindow(parent, SW_SHOWNOACTIVATE);
            let surface = create_surface(parent.0 as isize, (0, 0, 640, 360)).unwrap();
            place_surface(surface, (0, 0, 640, 360), true);
            Stage { parent, surface }
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        destroy_surface(self.surface);
        unsafe {
            let _ = DestroyWindow(self.parent);
        }
    }
}

fn wait_loaded(rx: &Receiver<PlayerEvent>) {
    let end = Instant::now() + Duration::from_secs(6);
    while Instant::now() < end {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Ok(e) = rx.try_recv() {
            match e {
                PlayerEvent::Loaded { .. } => return,
                PlayerEvent::Error(m) => panic!("player error: {m}"),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no Loaded within 6 s");
}

#[test]
#[ignore = "media"]
fn player_holds_the_clip() {
    let _g = ComGuard::mta();
    let d = dir("player");
    let root = d.join("clips");
    std::fs::create_dir_all(&root).unwrap();
    let (clip, part, _) = setup(&root);
    let j = TestJournal::new(d.join("bin"));

    let stage = Stage::new();
    let (tx, rx) = channel();
    let player = Player::spawn(
        stage.surface,
        (640, 360),
        PlayerOptions {
            muted: true,
            volume: 0.0,
        },
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    player.set_muted(true);
    player.open(&clip);
    wait_loaded(&rx);
    let r = replace_verified(&clip, &part, &j);
    println!("swap while the player holds the clip: {r:?}");
    drop(player);
    drop(stage);

    // Measured 2026-11-06: IMFMediaEngine's byte stream opens the clip with delete
    // sharing, so the swap goes through under the player. Task 13's "skip the open clip"
    // rule is then the only guard and must be in place. This test pins that fact: if the
    // player ever stops sharing delete, the swap must come back "in use" with nothing
    // changed; while it shares delete, the swap must still be whole.
    match r {
        Err(e) => {
            assert_eq!(e, "in use");
            assert_eq!(bytes(&clip), bytes(&fixtures().0));
            assert!(part.exists());
        }
        Ok(()) => {
            println!(
                "NOTE: the player shares delete; Task 13's skip-the-open-clip rule is the only guard"
            );
            assert_eq!(bytes(&clip), bytes(&fixtures().1));
            assert!(!part.exists());
            assert_eq!(names(&root), vec![CLIP.to_string()]);
            assert_eq!(
                bytes(&d.join("bin").join("game_2026-11-06_230405.original.mp4")),
                bytes(&fixtures().0)
            );
        }
    }
    assert!(!backup_path(&clip).exists());
    assert!(j.pending().is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn broken_new_file_restores_backup() {
    let _g = ComGuard::mta();
    let (src, out) = fixtures();
    let d = dir("broken");
    let root = d.join("clips");
    std::fs::create_dir_all(&root).unwrap();
    let clip = root.join(CLIP);
    std::fs::copy(src, backup_path(&clip)).unwrap();
    let new = bytes(out);
    std::fs::write(&clip, &new[..new.len() / 2]).unwrap();
    // Step 2 gave the new file the original's mtime, here 40 days old.
    std::fs::File::options()
        .write(true)
        .open(&clip)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(40 * 86_400))
        .unwrap();
    let j = TestJournal::new(d.join("bin"));

    let lines = recover_backups(&root, &j);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("recovered") && l.contains(CLIP)),
        "{lines:?}"
    );
    assert_eq!(bytes(&clip), bytes(src));
    let after = names(&root);
    assert_eq!(after.len(), 2, "{after:?}");
    let broken = after
        .iter()
        .find(|n| n.ends_with(".dejavu-broken"))
        .expect("the broken file is kept");
    assert_eq!(bytes(&root.join(broken)), &new[..new.len() / 2]);
    assert!(j.pending().is_empty());

    // The broken file is not a backup: a second pass changes nothing.
    assert!(recover_backups(&root, &j).is_empty());
    assert_eq!(names(&root), after);
    assert!(names(&d.join("bin")).is_empty());
    // The next start's sweep keeps it for BROKEN_KEEP from now, whatever its mtime.
    assert_eq!(remove_shrink_leftovers(&root), 0);
    assert_eq!(names(&root), after);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn unrelated_clip_keeps_both() {
    let _g = ComGuard::mta();
    let (src, _) = fixtures();
    let d = dir("unrelated");
    let root = d.join("clips");
    std::fs::create_dir_all(&root).unwrap();
    let clip = root.join(CLIP);
    std::fs::copy(src, &clip).unwrap();
    let backup = backup_path(&clip);
    std::fs::write(&backup, b"some other history").unwrap();
    let j = TestJournal::new(d.join("bin"));

    let lines = recover_backups(&root, &j);
    assert!(lines.iter().any(|l| l.contains("unrelated")), "{lines:?}");
    assert_eq!(
        names(&root),
        vec![
            CLIP.to_string(),
            "game_2026-11-06_230405.original.mp4".to_string()
        ]
    );
    assert_eq!(bytes(&clip), bytes(src));
    assert_eq!(
        bytes(&root.join("game_2026-11-06_230405.original.mp4")),
        b"some other history"
    );
    assert!(j.pending().is_empty());
    assert!(names(&d.join("bin")).is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn restored_original_is_left_alone() {
    let _g = ComGuard::mta();
    let d = dir("restored");
    let root = d.join("clips");
    std::fs::create_dir_all(&root).unwrap();
    let (clip, part, _) = setup(&root);
    let j = TestJournal::new(d.join("bin"));
    replace_verified(&clip, &part, &j).unwrap();

    // The user restores the original from the bin.
    let name = "game_2026-11-06_230405.original.mp4";
    std::fs::rename(d.join("bin").join(name), root.join(name)).unwrap();
    let lines = recover_backups(&root, &j);
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(names(&root), vec![CLIP.to_string(), name.to_string()]);
    assert_eq!(bytes(&root.join(name)), bytes(&fixtures().0));
    assert!(names(&d.join("bin")).is_empty());
    let _ = std::fs::remove_dir_all(&d);
}
