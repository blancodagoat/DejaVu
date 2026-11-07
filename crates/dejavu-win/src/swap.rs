//! The crash-safe replace of a clip by its verified shrink, and the start-up recovery of
//! a replace that was cut off.
//!
//! The library root is flat: clips, part files, backups and originals all sit directly
//! in the save root, and nothing here recurses.
//!
//! `replace_verified` runs six steps, each one crash-safe:
//! 1. read the original's mtime and attributes (nothing changes on disk);
//! 2. give the part file the original's mtime (only the part changes);
//! 3. rename the clip to `<clip>.dejavu-backup`;
//! 4. rename the part to the clip's name (on failure the backup goes back);
//! 5. journal `<stem>.original.mp4`, then rename the backup to it;
//! 6. recycle the original and clear the journal (a failed recycle keeps the file).
//!
//! A power cut between any two steps leaves either the old clip, or the new clip plus a
//! backup or a journalled original; `recover_backups` finishes or undoes it at the next
//! start. No step deletes a clip: a replaced original goes to the Recycle Bin.
//!
//! Durability: the one rename that publishes new data (the part onto the clip's name) comes
//! after `FlushFileBuffers` on the part (step 2), and every rename here, and the journal's
//! own save through `publish_file`, uses `MOVEFILE_WRITE_THROUGH`. The other renames move
//! bytes that were already on disk (the old clip). `trace_fs_ops` records the order and
//! the tests check it. No test can reach the disk's own write cache: a drive that
//! acknowledges a flush it has not written can still lose the last rename on a power cut.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::Local;
use dejavu_core::log;
use dejavu_core::mp4::{self, Detail, Mp4Error};
use dejavu_core::naming::{backup_path, broken_path, is_backup, original_path};
use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
use windows::Win32::Storage::FileSystem::{
    MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::HSTRING;

/// Where the originals waiting for the Recycle Bin are written down, and the recycle
/// itself. The app's implementation is backed by `ShrinkStore::recycle_pending` (saved
/// at once) and hands `recycle` to its STA file-ops thread; tests use a list and a temp
/// "bin" dir.
pub trait Journal {
    fn add_pending(&self, original: &Path);
    fn clear_pending(&self, original: &Path);
    fn pending(&self) -> Vec<PathBuf>;
    fn recycle(&self, p: &Path) -> Result<(), String>;
}

/// The error `replace_verified` returns when the clip is open elsewhere (the player,
/// another app): nothing changed, and the caller keeps the verified part for later.
pub const IN_USE: &str = "in use";

const BACKUP_SUFFIX_LEN: usize = ".dejavu-backup".len();

/// Replaces `clip` by `part`, a re-encode that `verify` passed. See the module notes.
pub fn replace_verified(clip: &Path, part: &Path, journal: &dyn Journal) -> Result<(), String> {
    replace_verified_with(clip, part, journal, &|_| true)
}

/// `replace_verified` with a hook called after each step `1..=6`; returning false stops
/// right there, as a crash would.
#[doc(hidden)]
pub fn replace_verified_with(
    clip: &Path,
    part: &Path,
    journal: &dyn Journal,
    after_step: &dyn Fn(u8) -> bool,
) -> Result<(), String> {
    let step = |n: u8| -> Result<(), String> {
        if after_step(n) {
            Ok(())
        } else {
            Err(format!("stopped after step {n}"))
        }
    };

    // 1. The original's mtime and attributes.
    let (modified, size) = stat(clip)?;
    if !part.is_file() {
        return Err(format!("{} is missing", name(part)));
    }
    step(1)?;

    // 2. The part takes the original's mtime, so the library's day grouping and sort
    //    don't move.
    let set = || -> std::io::Result<()> {
        let f = fs::OpenOptions::new().write(true).open(part)?;
        note(|| FsOp::Write(part.to_path_buf()));
        f.set_times(fs::FileTimes::new().set_modified(modified))?;
        // Step 4 publishes the part under the clip's name: its data (written by the
        // encoder) and its new time reach the disk first.
        f.sync_all()?;
        note(|| FsOp::Flush(part.to_path_buf()));
        Ok(())
    };
    set().map_err(|e| format!("set the time of {}: {e}", name(part)))?;
    step(2)?;

    // 3. The clip becomes the backup. A backup left by an earlier crash is resolved
    //    first; if that changed the clip, the part was verified against another file.
    let backup = backup_path(clip);
    if backup.exists() {
        if let Some(line) = recover_one(&backup, clip, journal) {
            log::write(&line);
        }
        if backup.exists() {
            return Err(format!("{} could not be resolved", name(&backup)));
        }
        if stat(clip).ok() != Some((modified, size)) {
            return Err(format!(
                "{} changed while an earlier replace was finished",
                name(clip)
            ));
        }
    }
    if let Err(e) = rename(clip, &backup) {
        return Err(if e.in_use { IN_USE.into() } else { e.text });
    }
    step(3)?;

    // 4. The part becomes the clip; on failure the backup goes back.
    if let Err(e) = rename(part, clip) {
        if let Err(back) = rename(&backup, clip) {
            // Startup recovery restores it (the clip is missing, the backup is whole).
            log::write(&format!(
                "shrink: could not put back {}: {}",
                name(clip),
                back.text
            ));
        }
        return Err(format!(
            "rename {} to {}: {}",
            name(part),
            name(clip),
            e.text
        ));
    }
    step(4)?;

    // 5. The backup becomes `<stem>.original.mp4`, journalled first so a crash after the
    //    rename still recycles it.
    let original = original_path(clip, &|p| p.exists());
    journal.add_pending(&original);
    if let Err(e) = rename(&backup, &original) {
        // The new clip is in place; startup recovery finishes the backup.
        journal.clear_pending(&original);
        log::write(&format!("shrink: kept {}: {}", name(&backup), e.text));
        return Ok(());
    }
    step(5)?;

    // 6. The original goes to the Recycle Bin, or stays next to the clip.
    if let Err(reason) = journal.recycle(&original) {
        log::write(&format!("shrink: kept {}: {reason}", name(&original)));
    }
    journal.clear_pending(&original);
    step(6)?;
    Ok(())
}

/// Finishes or undoes every replace a crash cut off in `root`. Each returned line is
/// also written to the log. Needs the recycle STA (through `journal`), so the app runs
/// it on the jobs thread before any shrink.
pub fn recover_backups(root: &Path, journal: &dyn Journal) -> Vec<String> {
    let mut lines = Vec::new();

    // Journalled originals: finish step 6. Only these are ever recycled, so a user who
    // restores an `.original.mp4` from the bin is never touched again.
    for original in journal.pending() {
        if !original.exists() {
            journal.clear_pending(&original);
            continue;
        }
        let finished = clip_of_original(&original).is_some_and(|c| is_finished(&c));
        if finished {
            match journal.recycle(&original) {
                Ok(()) => lines.push(format!(
                    "shrink: finished an interrupted replace of {}",
                    clip_of_original(&original)
                        .map(|c| name(&c))
                        .unwrap_or_default()
                )),
                Err(reason) => lines.push(format!("shrink: kept {}: {reason}", name(&original))),
            }
        } else {
            lines.push(format!(
                "shrink: kept {}: its clip is not a finished re-encode",
                name(&original)
            ));
        }
        journal.clear_pending(&original);
    }

    // Backups: the swap stopped between steps 3 and 5.
    let backups: Vec<PathBuf> = fs::read_dir(root)
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.path())
                .filter(|p| is_backup(p))
                .collect()
        })
        .unwrap_or_default();
    for b in backups {
        if let Some(x) = clip_of_backup(&b) {
            lines.extend(recover_one(&b, &x, journal));
        }
    }

    for l in &lines {
        log::write(l);
    }
    lines
}

/// Resolves backup `b` of clip `x`; the log line, if anything happened.
fn recover_one(b: &Path, x: &Path, journal: &dyn Journal) -> Option<String> {
    if !x.exists() {
        return Some(match rename(b, x) {
            Ok(()) => format!("shrink: recovered {} from its backup", name(x)),
            Err(e) => format!("shrink: could not restore {}: {}", name(x), e.text),
        });
    }
    match mp4::read_info_path(x, Detail::Summary) {
        // Held open or unreadable for now: both stay for the next start.
        Err(Mp4Error::Io(e)) => Some(format!("shrink: left {} for later: {e}", name(b))),
        Err(_) => {
            // The new file is broken: set it aside (never deleted now) and restore.
            let stamp = Local::now().format("%Y%m%d_%H%M%S%3f").to_string();
            let broken = broken_path(x, &stamp);
            if let Err(e) = rename(x, &broken) {
                return Some(format!(
                    "shrink: could not set aside a broken {}: {}",
                    name(x),
                    e.text
                ));
            }
            Some(match rename(b, x) {
                Ok(()) => format!("shrink: recovered {} from its backup", name(x)),
                Err(e) => format!("shrink: could not restore {}: {}", name(x), e.text),
            })
        }
        Ok(_) if mp4::read_marker_path(x).is_some() => {
            // The swap completed: finish steps 5 and 6.
            let original = original_path(x, &|p| p.exists());
            journal.add_pending(&original);
            if let Err(e) = rename(b, &original) {
                journal.clear_pending(&original);
                return Some(format!("shrink: kept {}: {}", name(b), e.text));
            }
            let line = match journal.recycle(&original) {
                Ok(()) => format!("shrink: finished an interrupted replace of {}", name(x)),
                Err(reason) => format!("shrink: kept {}: {reason}", name(&original)),
            };
            journal.clear_pending(&original);
            Some(line)
        }
        Ok(_) => {
            // Some other history (a hand-copied clip): keep both, never recycled.
            let original = original_path(x, &|p| p.exists());
            Some(match rename(b, &original) {
                Ok(()) => format!(
                    "shrink: kept {} as {} next to an unrelated {}",
                    name(b),
                    name(&original),
                    name(x)
                ),
                Err(e) => format!("shrink: kept {}: {}", name(b), e.text),
            })
        }
    }
}

/// A clip that decodes as a container and carries the shrink marker.
fn is_finished(clip: &Path) -> bool {
    clip.is_file()
        && mp4::read_info_path(clip, Detail::Summary).is_ok()
        && mp4::read_marker_path(clip).is_some()
}

/// `x.mp4.dejavu-backup` -> `x.mp4`.
fn clip_of_backup(b: &Path) -> Option<PathBuf> {
    let n = b.file_name()?.to_str()?;
    let stem = n.get(..n.len().checked_sub(BACKUP_SUFFIX_LEN)?)?;
    (!stem.is_empty()).then(|| b.with_file_name(stem))
}

/// `x.original.mp4` or `x.original_2.mp4` -> `x.mp4`.
fn clip_of_original(o: &Path) -> Option<PathBuf> {
    let n = o.file_name()?.to_str()?;
    let stem = n.get(..n.len().checked_sub(4)?)?;
    if !n[stem.len()..].eq_ignore_ascii_case(".mp4") {
        return None;
    }
    let at = stem.rfind(".original")?;
    let rest = &stem[at + ".original".len()..];
    let numbered = rest
        .strip_prefix('_')
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit()));
    if !(rest.is_empty() || numbered) || at == 0 {
        return None;
    }
    Some(o.with_file_name(format!("{}.mp4", &stem[..at])))
}

fn stat(p: &Path) -> Result<(SystemTime, u64), String> {
    let m = fs::metadata(p).map_err(|e| format!("read {}: {e}", name(p)))?;
    let modified = m
        .modified()
        .map_err(|e| format!("read the time of {}: {e}", name(p)))?;
    Ok((modified, m.len()))
}

fn name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

struct RenameError {
    in_use: bool,
    text: String,
}

/// `MoveFileExW` with `MOVEFILE_WRITE_THROUGH`: the rename is on disk when this returns.
/// Never replaces an existing file.
fn rename(from: &Path, to: &Path) -> Result<(), RenameError> {
    move_file(from, to, MOVEFILE_WRITE_THROUGH).map_err(|e| {
        let code = e.code();
        RenameError {
            in_use: code == ERROR_SHARING_VIOLATION.to_hresult()
                || code == ERROR_LOCK_VIOLATION.to_hresult(),
            text: e.message().trim().to_string(),
        }
    })
}

fn move_file(from: &Path, to: &Path, flags: MOVE_FILE_FLAGS) -> windows::core::Result<()> {
    unsafe {
        MoveFileExW(
            &HSTRING::from(from.as_os_str()),
            &HSTRING::from(to.as_os_str()),
            flags,
        )
    }?;
    note(|| FsOp::Rename {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        write_through: flags.0 & MOVEFILE_WRITE_THROUGH.0 != 0,
        replace: flags.0 & MOVEFILE_REPLACE_EXISTING.0 != 0,
    });
    Ok(())
}

/// Puts `from` in place of `to` for good: `FlushFileBuffers` on `from`, then a rename over
/// `to` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`. The app saves the swap
/// journal (`shrink.json`) through it, so a journalled original is on disk before the
/// rename that creates it.
pub fn publish_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::OpenOptions::new().write(true).open(from)?.sync_all()?;
    note(|| FsOp::Flush(from.to_path_buf()));
    move_file(from, to, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
        .map_err(std::io::Error::from)
}

/// One file-system step of a swap, a recovery or a `publish_file`, as `trace_fs_ops`
/// records it on the calling thread.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsOp {
    /// The file's data or times are about to change.
    Write(PathBuf),
    /// `FlushFileBuffers` returned for the file.
    Flush(PathBuf),
    /// `MoveFileExW` succeeded with these flags.
    Rename {
        from: PathBuf,
        to: PathBuf,
        write_through: bool,
        replace: bool,
    },
}

thread_local! {
    static TRACE: RefCell<Option<Vec<FsOp>>> = const { RefCell::new(None) };
}

fn note(op: impl FnOnce() -> FsOp) {
    TRACE.with(|t| {
        if let Some(v) = t.borrow_mut().as_mut() {
            v.push(op());
        }
    });
}

/// Runs `f` and returns the `FsOp`s it made on this thread, in order.
#[doc(hidden)]
pub fn trace_fs_ops<R>(f: impl FnOnce() -> R) -> (R, Vec<FsOp>) {
    let prev = TRACE.with(|t| t.replace(Some(Vec::new())));
    let r = f();
    let ops = TRACE.with(|t| t.replace(prev)).unwrap_or_default();
    (r, ops)
}

/// The durability rules for a trace: every rename is written through; a file changed in
/// the trace is flushed after its last change and before its rename; and each of
/// `published` (new data that must survive a power cut under its new name) is flushed
/// before its rename, which must happen. The first broken rule, if any.
#[doc(hidden)]
pub fn check_durable_order(ops: &[FsOp], published: &[&Path]) -> Result<(), String> {
    let mut renamed = vec![false; published.len()];
    for (i, op) in ops.iter().enumerate() {
        let FsOp::Rename {
            from,
            to,
            write_through,
            ..
        } = op
        else {
            continue;
        };
        if !write_through {
            return Err(format!(
                "op {i}: {} -> {} is not written through",
                name(from),
                name(to)
            ));
        }
        let before = &ops[..i];
        let last_write = before
            .iter()
            .rposition(|o| matches!(o, FsOp::Write(p) if p == from));
        let last_flush = before
            .iter()
            .rposition(|o| matches!(o, FsOp::Flush(p) if p == from));
        let must_flush = last_write.is_some() || published.contains(&from.as_path());
        if must_flush && (last_flush.is_none() || last_flush < last_write) {
            return Err(format!(
                "op {i}: {} is renamed to {} before it is flushed",
                name(from),
                name(to)
            ));
        }
        for (k, p) in published.iter().enumerate() {
            if *p == from.as_path() {
                renamed[k] = true;
            }
        }
    }
    match published.iter().zip(&renamed).find(|(_, r)| !**r) {
        Some((p, _)) => Err(format!("{} was never renamed", name(p))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::FileJournal;
    use dejavu_core::naming::shrink_part_path;

    fn temp(test: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dejavu-swapu-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn rename_at(ops: &[FsOp], from: &Path, to: &Path) -> usize {
        ops.iter()
            .position(|o| matches!(o, FsOp::Rename { from: f, to: t, .. } if f == from && t == to))
            .unwrap_or_else(|| panic!("no rename {} -> {}", name(from), name(to)))
    }

    #[test]
    fn swap_flushes_before_it_publishes() {
        let d = temp("durable");
        let root = d.join("clips");
        fs::create_dir_all(&root).unwrap();
        let clip = root.join("g_2026-11-06_230405.mp4");
        fs::write(&clip, b"old clip").unwrap();
        let part = shrink_part_path(&clip);
        fs::write(&part, b"new clip").unwrap();
        let state = d.join("state").join("shrink.json");
        let j = FileJournal::new(state.clone(), d.join("bin"));

        let (r, ops) = trace_fs_ops(|| replace_verified(&clip, &part, &j));
        r.unwrap();
        for op in &ops {
            println!("{op:?}");
        }
        check_durable_order(&ops, &[&part]).unwrap();
        assert_eq!(fs::read(&clip).unwrap(), b"new clip");

        let backup = backup_path(&clip);
        let original = root.join("g_2026-11-06_230405.original.mp4");
        let to_backup = rename_at(&ops, &clip, &backup);
        let to_clip = rename_at(&ops, &part, &clip);
        let to_original = rename_at(&ops, &backup, &original);
        let journalled = ops
            .iter()
            .position(|o| matches!(o, FsOp::Rename { to, .. } if *to == state))
            .expect("the journal is saved through publish_file");
        // The old clip moves aside before the new one takes its name, and becomes an
        // original (recycled later) only once the new one is in place and journalled.
        assert!(to_backup < to_clip, "{ops:?}");
        assert!(to_clip < journalled, "{ops:?}");
        assert!(journalled < to_original, "{ops:?}");
        // Only the journal's save replaces a file.
        for op in &ops {
            if let FsOp::Rename { to, replace, .. } = op {
                assert_eq!(*replace, *to == state, "{op:?}");
            }
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn durable_order_catches_a_missing_flush() {
        let part = PathBuf::from(r"D:\c\a.part");
        let rename = |f: &Path, t: &str, write_through: bool| FsOp::Rename {
            from: f.to_path_buf(),
            to: PathBuf::from(t),
            write_through,
            replace: false,
        };
        // Never flushed.
        let ops = [rename(&part, r"D:\c\a.mp4", true)];
        assert!(check_durable_order(&ops, &[&part]).is_err());
        // Flushed, then changed again.
        let ops = [
            FsOp::Flush(part.clone()),
            FsOp::Write(part.clone()),
            rename(&part, r"D:\c\a.mp4", true),
        ];
        assert!(check_durable_order(&ops, &[]).is_err());
        // Not written through.
        let ops = [
            FsOp::Flush(part.clone()),
            rename(&part, r"D:\c\a.mp4", false),
        ];
        assert!(check_durable_order(&ops, &[&part]).is_err());
        // Never published.
        assert!(check_durable_order(&[FsOp::Flush(part.clone())], &[&part]).is_err());
        // The right order.
        let ops = [
            FsOp::Write(part.clone()),
            FsOp::Flush(part.clone()),
            rename(&part, r"D:\c\a.mp4", true),
            rename(Path::new(r"D:\c\b.mp4"), r"D:\c\b.bak", true),
        ];
        assert_eq!(check_durable_order(&ops, &[&part]), Ok(()));
    }

    #[test]
    fn clip_names_from_backups_and_originals() {
        let p = Path::new;
        assert_eq!(
            clip_of_backup(p(r"D:\c\a_2026-11-06_230405.mp4.dejavu-backup")),
            Some(PathBuf::from(r"D:\c\a_2026-11-06_230405.mp4"))
        );
        assert_eq!(clip_of_backup(p(r"D:\c\.dejavu-backup")), None);
        assert_eq!(
            clip_of_original(p(r"D:\c\a_2026-11-06_230405.original.mp4")),
            Some(PathBuf::from(r"D:\c\a_2026-11-06_230405.mp4"))
        );
        assert_eq!(
            clip_of_original(p(r"D:\c\a.original_12.mp4")),
            Some(PathBuf::from(r"D:\c\a.mp4"))
        );
        assert_eq!(clip_of_original(p(r"D:\c\a.original_x.mp4")), None);
        assert_eq!(clip_of_original(p(r"D:\c\a.mp4")), None);
        assert_eq!(clip_of_original(p(r"D:\c\.original.mp4")), None);
        // Round trips with the naming helpers.
        let clip = p(r"D:\c\g_2026-11-06_230405.mp4");
        assert_eq!(clip_of_backup(&backup_path(clip)).as_deref(), Some(clip));
        assert_eq!(
            clip_of_original(&original_path(clip, &|_| false)).as_deref(),
            Some(clip)
        );
        assert_eq!(
            clip_of_original(
                &original_path(clip, &|q| q.ends_with("g_2026-11-06_230405.original.mp4"))
            )
            .as_deref(),
            Some(clip)
        );
    }
}
