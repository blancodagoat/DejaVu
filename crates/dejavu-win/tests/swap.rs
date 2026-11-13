//! The crash-safe replace of a verified clip and the start-up backup recovery. Encodes a
//! shrink fixture: take the GPU lock and run with
//! `cargo test -p dejavu-win --test swap --locked -- --ignored --test-threads=1`.
//!
//! `power_cut_during_swap` kills a child running the swap a few hundred times (seeded;
//! `DEJAVU_POWER_CUT_SEED` and `DEJAVU_POWER_CUT_ITERS` repeat or resize a run).
//!
//! The Recycle Bin is never used: the test journal "recycles" into a temp bin dir. The
//! fixtures' tones (-40 dBFS) are written and read, never played; the player is muted.

use std::io::{BufRead, Write};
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
use dejavu_win::swap::{
    FsOp, Journal, check_durable_order, recover_backups, replace_verified, replace_verified_with,
    trace_fs_ops,
};
use dejavu_win::testutil::{FileJournal, write_detail_fixture};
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

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-swap", test)
}

/// A real clip and its marked shrink, written once per test process.
fn fixtures() -> &'static (PathBuf, PathBuf) {
    static F: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    F.get_or_init(|| {
        let _g = ComGuard::mta();
        // The fixtures outlive this closure (the static hands them to every test), so the
        // folder goes at process exit, not when `d` drops here.
        let d = dir("fixtures").until_exit();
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

// ---- Power cuts and hard kills during a real swap ----------------------------------

const CUT_SIGNAL: &str = "DEJAVU-POWER-CUT-AT ";
const CUT_DONE: &str = "DEJAVU-POWER-CUT-DONE ";

/// splitmix64: a seeded, reproducible stream for the kill points.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn journal_in(state: &Path) -> FileJournal {
    FileJournal::new(state.join("shrink.json"), state.join("bin"))
}

/// The child half of `power_cut_during_swap`: runs the real swap of the clip in
/// `DEJAVU_POWER_CUT_ROOT` with a journal in `DEJAVU_POWER_CUT_STATE`, and prints
/// `CUT_SIGNAL` once step `DEJAVU_POWER_CUT_STEP` is done (0: before step 1). With
/// `DEJAVU_POWER_CUT_PAUSE=1` it then waits to be killed; otherwise it goes on, and the
/// parent kills it a random time later. Does nothing in a normal run.
#[test]
#[ignore = "media"]
fn power_cut_child() {
    let Ok(root) = std::env::var("DEJAVU_POWER_CUT_ROOT") else {
        return;
    };
    let var = |k: &str| std::env::var(k).unwrap();
    let state = PathBuf::from(var("DEJAVU_POWER_CUT_STATE"));
    let at: u8 = var("DEJAVU_POWER_CUT_STEP").parse().unwrap();
    let pause = var("DEJAVU_POWER_CUT_PAUSE") == "1";
    let clip = PathBuf::from(root).join(CLIP);
    let part = shrink_part_path(&clip);
    let j = journal_in(&state);
    let signalled = std::cell::Cell::new(None);
    let signal = |s: u8| {
        if s != at {
            return;
        }
        signalled.set(Some(Instant::now()));
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "{CUT_SIGNAL}{s}");
        let _ = o.flush();
        if pause {
            // Killed here; never outlives a parent that died.
            std::thread::sleep(Duration::from_secs(30));
            std::process::exit(3);
        }
    };
    signal(0);
    let r = replace_verified_with(&clip, &part, &j, &|s| {
        signal(s);
        true
    });
    let us = signalled.get().map_or(0, |t| t.elapsed().as_micros());
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{CUT_DONE}{us} {r:?}");
    let _ = o.flush();
}

/// Where a kill left the swap, read from the disk before any recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cut {
    /// The old clip and the part: steps 1-2, or before them.
    OldClipAndPart,
    /// No clip; the backup and the part (after step 3).
    BackupAndPart,
    /// The new clip and the backup (after step 4).
    NewClipAndBackup,
    /// The new clip and a journalled `.original.mp4` (after step 5).
    NewClipAndOriginal,
    /// The new clip; the original is in the bin and still journalled (inside step 6).
    Recycled,
    /// The new clip; the original is in the bin and the journal is clear (step 6).
    Done,
}

fn read_opt(p: &Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

/// Checks what a kill left on disk and names it. `old` and `new` are the clip and the
/// part as they were before the swap.
fn check_cut(root: &Path, state: &Path, old: &[u8], new: &[u8], ctx: &str) -> Cut {
    let clip = root.join(CLIP);
    let part = shrink_part_path(&clip);
    let backup = backup_path(&clip);
    let files = names(root);
    let originals: Vec<PathBuf> = files
        .iter()
        .filter(|n| n.contains(".original"))
        .map(|n| root.join(n))
        .collect();
    let expected = |n: &String| {
        let p = root.join(n);
        p == clip || p == part || p == backup || originals.contains(&p)
    };
    assert!(files.iter().all(expected), "{ctx}: stray files {files:?}");
    let bin: Vec<PathBuf> = names(&state.join("bin"))
        .iter()
        .map(|n| state.join("bin").join(n))
        .collect();

    let (c, p, b) = (read_opt(&clip), read_opt(&part), read_opt(&backup));
    let is = |x: &Option<Vec<u8>>, want: &[u8]| x.as_deref() == Some(want);
    // Renames only: each file exists exactly once, never truncated or doubled.
    let old_at = [&c, &b].into_iter().filter(|x| is(x, old)).count()
        + originals
            .iter()
            .chain(&bin)
            .filter(|o| bytes(o) == old)
            .count();
    let new_at = [&c, &p].into_iter().filter(|x| is(x, new)).count();
    assert_eq!(
        old_at, 1,
        "{ctx}: the old clip is in {old_at} places: {files:?}, bin {bin:?}"
    );
    assert_eq!(
        new_at, 1,
        "{ctx}: the new clip is in {new_at} places: {files:?}"
    );
    assert!(
        originals.len() + bin.len() <= 1,
        "{ctx}: {originals:?} {bin:?}"
    );

    // The journal file survived whole, and names every original sitting in the root.
    let store = dejavu_core::shrink_store::load(&state.join("shrink.json"));
    assert!(store.is_trusted(), "{ctx}: shrink.json unreadable");
    assert!(
        !names(state).iter().any(|n| n.contains(".bad-")),
        "{ctx}: shrink.json was set aside: {:?}",
        names(state)
    );
    let pending = journal_in(state).pending();
    for o in &originals {
        assert!(
            pending.contains(o),
            "{ctx}: {o:?} is not journalled ({pending:?})"
        );
    }

    let cut = if is(&c, old) && is(&p, new) {
        Cut::OldClipAndPart
    } else if c.is_none() && is(&b, old) && is(&p, new) {
        Cut::BackupAndPart
    } else if is(&c, new) && is(&b, old) {
        Cut::NewClipAndBackup
    } else if is(&c, new) && originals.len() == 1 {
        Cut::NewClipAndOriginal
    } else if is(&c, new) && bin.len() == 1 && files.len() == 1 && !pending.is_empty() {
        Cut::Recycled
    } else if is(&c, new) && bin.len() == 1 && files.len() == 1 {
        Cut::Done
    } else {
        panic!("{ctx}: unexpected state {files:?}, bin {bin:?}, pending {pending:?}")
    };
    // The old clip only leaves the root once the new one holds its name.
    if !bin.is_empty() {
        assert!(is(&c, new), "{ctx}: the original was recycled first");
    }
    cut
}

/// The median of a few in-process swaps: the first guess at the random kill window.
fn swap_span() -> Duration {
    let mut v: Vec<Duration> = (0..5)
        .map(|i| {
            let d = dir(&format!("span{i}"));
            let root = d.join("clips");
            std::fs::create_dir_all(&root).unwrap();
            let (clip, part, _) = setup(&root);
            let j = journal_in(&d.join("state"));
            let t = Instant::now();
            replace_verified(&clip, &part, &j).unwrap();
            let e = t.elapsed();
            let _ = std::fs::remove_dir_all(&d);
            e
        })
        .collect();
    v.sort();
    v[v.len() / 2]
}

/// Kills a child running the real swap with `TerminateProcess` at seeded random points
/// in and between every step, then runs the next start's recovery and checks that one
/// playable copy of the clip is left under its name, nothing is lost and nothing is left
/// over. A power cut stops the process the way a kill does; what a kill cannot show
/// (unflushed data lost with the power) is checked by the unit test
/// `swap_flushes_before_it_publishes` and by `recovery_renames_are_written_through`.
#[test]
#[ignore = "media"]
fn power_cut_during_swap() {
    let _g = ComGuard::mta();
    let (src, out) = fixtures();
    let (old, new) = (bytes(src), bytes(out));
    let seed = std::env::var("DEJAVU_POWER_CUT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
        });
    let iters: usize = std::env::var("DEJAVU_POWER_CUT_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(280);
    println!("power cut seed {seed} (DEJAVU_POWER_CUT_SEED={seed} repeats it), {iters} kills");
    let span = swap_span();
    // How long the child takes from each signal to the swap's end, learnt from the
    // children that finished before their kill; a random kill lands up to 1.25 times
    // that after the signal, so most land inside the swap and some after it.
    let mut remaining = [span.as_micros() as u64; 7];
    println!("an in-process swap takes {span:?} (median of 5)");
    let mut finished = 0;

    let exe = std::env::current_exe().unwrap();
    let mut rng = Rng(seed);
    let mut seen: std::collections::BTreeMap<(bool, u8, Cut), u32> = Default::default();
    let started = Instant::now();
    for i in 0..iters {
        let step = (i % 7) as u8;
        let pause = rng.next() % 10 < 4;
        let delay = if pause {
            0
        } else {
            rng.next() % (remaining[step as usize] * 5 / 4 + 50)
        };
        let ctx = format!(
            "kill {i} (seed {seed}, {} step {step}, +{delay} us)",
            if pause {
                "paused after"
            } else {
                "running from"
            }
        );
        let d = dir(&format!("cut{i}"));
        let root = d.join("clips");
        let state = d.join("state");
        std::fs::create_dir_all(&root).unwrap();
        let (clip, _, mtime) = setup(&root);
        let _ = journal_in(&state);

        let mut child = std::process::Command::new(&exe)
            .args([
                "power_cut_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("DEJAVU_POWER_CUT_ROOT", &root)
            .env("DEJAVU_POWER_CUT_STATE", &state)
            .env("DEJAVU_POWER_CUT_STEP", step.to_string())
            .env("DEJAVU_POWER_CUT_PAUSE", if pause { "1" } else { "0" })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .unwrap();
        let (tx, rx) = channel::<String>();
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut got = Vec::new();
        let at = loop {
            match rx.recv_timeout(Duration::from_secs(20)) {
                // The harness prints `test power_cut_child ... ` on the same line.
                Ok(l) if l.contains(CUT_SIGNAL) => break Instant::now(),
                Ok(l) => got.push(l),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("{ctx}: no signal from the child: {got:?}");
                }
            }
        };
        while at.elapsed() < Duration::from_micros(delay) {
            std::hint::spin_loop();
        }
        // TerminateProcess. A child that already finished is the swap's end point.
        let _ = child.kill();
        let status = child.wait().unwrap();
        let _ = reader.join();
        let done = rx.try_iter().find_map(|l| {
            let at = l.find(CUT_DONE)?;
            l[at + CUT_DONE.len()..]
                .split(' ')
                .next()?
                .parse::<u64>()
                .ok()
        });
        if let (Some(us), false) = (done, pause) {
            finished += 1;
            let r = &mut remaining[step as usize];
            *r = (*r * 3 + us) / 4;
        }
        if pause {
            assert!(!status.success(), "{ctx}: the paused child was not killed");
        }

        let cut = check_cut(&root, &state, &old, &new, &ctx);
        if pause {
            let want = match step {
                0..=2 => Cut::OldClipAndPart,
                3 => Cut::BackupAndPart,
                4 => Cut::NewClipAndBackup,
                5 => Cut::NewClipAndOriginal,
                _ => Cut::Done,
            };
            assert_eq!(cut, want, "{ctx}");
        }

        // The next start: the startup sweeps, then the jobs thread's recovery, with the
        // journal read back from disk.
        remove_part_files(&root);
        remove_shrink_leftovers(&root);
        let j = journal_in(&state);
        let lines = recover_backups(&root, &j);

        assert_eq!(names(&root), vec![CLIP.to_string()], "{ctx}: {lines:?}");
        assert!(decodes(&clip), "{ctx}: the clip does not decode");
        let now = bytes(&clip);
        assert_eq!(
            std::fs::metadata(&clip).unwrap().modified().unwrap(),
            mtime,
            "{ctx}: the clip's date moved"
        );
        let bin = names(&state.join("bin"));
        match cut {
            Cut::OldClipAndPart | Cut::BackupAndPart => {
                assert_eq!(now, old, "{ctx}: the old clip stays");
                assert!(bin.is_empty(), "{ctx}: {bin:?}");
            }
            _ => {
                assert_eq!(now, new, "{ctx}: the new clip stays");
                assert_eq!(bin.len(), 1, "{ctx}: {bin:?}");
                assert_eq!(bytes(&state.join("bin").join(&bin[0])), old, "{ctx}");
            }
        }
        assert!(j.pending().is_empty(), "{ctx}: journal {:?}", j.pending());
        // A second start finds nothing to do.
        assert!(recover_backups(&root, &j).is_empty(), "{ctx}");
        assert_eq!(remove_shrink_leftovers(&root), 0, "{ctx}");
        assert_eq!(names(&root), vec![CLIP.to_string()], "{ctx}");

        *seen.entry((pause, step, cut)).or_default() += 1;
        let _ = std::fs::remove_dir_all(&d);
    }

    println!(
        "{iters} kills in {:.1?}; {finished} children finished the swap before their kill; learnt signal-to-end times (us) {remaining:?}:",
        started.elapsed()
    );
    for ((pause, step, cut), n) in &seen {
        let mode = if *pause {
            "paused after"
        } else {
            "running from"
        };
        println!("  {mode} step {step}: {cut:?} x{n}");
    }
    let cuts: std::collections::BTreeSet<Cut> = seen.keys().map(|k| k.2).collect();
    assert_eq!(cuts.len(), 6, "every state was hit: {cuts:?}");
    for step in 0..=6u8 {
        assert!(
            seen.keys().any(|k| k.0 && k.1 == step),
            "no kill paused after step {step}"
        );
    }
    let running: std::collections::BTreeSet<Cut> =
        seen.keys().filter(|k| !k.0).map(|k| k.2).collect();
    println!("kills while the swap ran left {running:?}");
    assert!(running.len() >= 2, "the random kills all left {running:?}");
}

/// Every rename the start-up recovery makes is written through, and a finished replace
/// is journalled before its original appears.
#[test]
#[ignore = "media"]
fn recovery_renames_are_written_through() {
    let _g = ComGuard::mta();
    for n in [3u8, 4, 5] {
        let d = dir(&format!("durable{n}"));
        let root = d.join("clips");
        std::fs::create_dir_all(&root).unwrap();
        let (clip, part, _) = setup(&root);
        let j = journal_in(&d.join("state"));
        let (r, ops) = trace_fs_ops(|| replace_verified_with(&clip, &part, &j, &|s| s != n));
        assert!(r.is_err());
        let published: &[&Path] = if n >= 4 { &[&part] } else { &[] };
        check_durable_order(&ops, published).unwrap_or_else(|e| panic!("step {n}: {e}"));

        remove_part_files(&root);
        let (lines, ops) = trace_fs_ops(|| recover_backups(&root, &j));
        println!("step {n}: {lines:?}");
        for op in &ops {
            println!("  {op:?}");
        }
        check_durable_order(&ops, &[]).unwrap_or_else(|e| panic!("step {n}: {e}"));
        if n < 5 {
            assert!(
                ops.iter()
                    .any(|o| matches!(o, FsOp::Rename { from, .. } if is_backup(from))),
                "step {n}: the recovery renamed the backup"
            );
        }
        if n == 4 {
            let journalled = ops
                .iter()
                .position(|o| matches!(o, FsOp::Rename { to, .. } if to.ends_with("shrink.json")))
                .expect("journalled");
            let original = ops
                .iter()
                .position(|o| {
                    matches!(o, FsOp::Rename { to, .. } if to.to_string_lossy().contains(".original"))
                })
                .expect("the backup became the original");
            assert!(journalled < original, "step {n}: {ops:?}");
        }
        assert_eq!(names(&root), vec![CLIP.to_string()], "step {n}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
