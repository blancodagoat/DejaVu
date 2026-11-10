//! Crash recovery: segments on disk at startup mean the previous session ended without
//! a clean exit (a crash or power cut), so whatever survived is stitched into a
//! `recovered_*.mp4` clip. Port of `ReplayBuffer.cs` `RecoverCrashedSession` and
//! `RecoverWithTimeout`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, SystemTime};

use chrono::Local;
use dejavu_core::log;
use dejavu_core::mp4_tracks::repair_tail;
use dejavu_core::naming::{
    broken_stamp, is_mdat_tmp, is_part_file, owned_key, recovery_plan, stale_track_files,
    tracks_sidecar, unique_clip_paths,
};

use crate::buffer::{join_segment, list_segments};
use crate::com::spawn_mta;
use crate::remux::Saved;
use crate::{mf, remux};

/// Recovers the crashed session in `buffer_dir` into clips under `save_root`, one per
/// run of one capture format (`recovered_<stamp>.mp4`, or `_1` .. `_N` when the format
/// changed mid-buffer). A clip is accepted only when it decodes. The newest segment may
/// be truncated mid-write; if the newest clip fails it is retried without it. `None`
/// when no clip was accepted.
pub fn recover(buffer_dir: &Path, save_root: &Path) -> Option<Saved> {
    recover_with(buffer_dir, save_root, &|p| {
        mf::probe_video(p, 3).is_ok_and(|r| r.frames > 0)
    })
}

/// [`recover`] with the acceptance probe injected (tests).
#[doc(hidden)]
pub fn recover_with(
    buffer_dir: &Path,
    save_root: &Path,
    accept: &dyn Fn(&Path) -> bool,
) -> Option<Saved> {
    // Snapshot first: cleanup below is scoped to what existed at entry, so a recovery
    // that outlives its timeout can never delete the segments of the live session that
    // started without it.
    let snapshot = list_files(buffer_dir).ok()?;
    remove_stale_track_files(&snapshot);

    // The in-flight segment of a crashed session is still split into its video and
    // audio halves. Join what can be joined so the recovered clip includes it.
    let plan = recovery_plan(&snapshot, buffer_dir);
    for j in &plan.joins {
        join_segment(&j.video, &j.audio, &j.segment);
    }

    // Only segments that existed at entry or were just joined from entry-time halves
    // are ours to stitch and delete, never anything a live session wrote.
    let mut owned: Vec<_> = list_segments(buffer_dir)
        .into_iter()
        .filter(|(p, _)| plan.owned.contains(&owned_key(p)))
        .collect();
    owned.sort_by_key(|(_, start)| *start);
    let leftovers: Vec<PathBuf> = owned.into_iter().map(|(p, _)| p).collect();
    if leftovers.is_empty() {
        return None;
    }
    // A power cut can leave a torn tail (a half-written moov appended by a patch, or
    // zeros NTFS had extended the file with); cut it off before anything parses the file.
    for seg in &leftovers {
        let file = seg
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        match repair_tail(seg) {
            Ok(true) => log::write(&format!("recovery: cut a torn tail off {file}")),
            Ok(false) => {}
            // The moov points into the tail (or there is none): the file is left as it is
            // for the remuxer to salvage what it can.
            Err(e) => log::write(&format!("recovery: left {file} for salvage: {e}")),
        }
    }
    // A leftover's sidecar goes with it.
    let sidecars: Vec<PathBuf> = leftovers.iter().map(|p| tracks_sidecar(p)).collect();

    if let Err(e) = fs::create_dir_all(save_root) {
        // Unwritable save root (unplugged drive, protected folder): leave the buffer
        // for the next launch instead of destroying the only copy.
        log::write(&format!("recovery could not reach the save folder: {e}"));
        return None;
    }
    let stamp = Local::now().naive_local();
    let names =
        |runs: usize| unique_clip_paths(save_root, "recovered", stamp, runs, &|p| p.exists());

    // C# `finally`: runs on unwind too.
    let _cleanup = Cleanup(&snapshot, &leftovers, &sidecars);
    // Nothing probed at all (the truncated newest segment can fail the probe): once
    // more without it.
    let mut saved = match remux::concat_runs(&leftovers, &names) {
        Ok(s) => s,
        Err(_) if leftovers.len() > 1 => {
            remux::concat_runs(&leftovers[..leftovers.len() - 1], &names).ok()?
        }
        Err(_) => return None,
    };
    let last = saved.runs.len().saturating_sub(1);
    for (i, run) in saved.runs.iter_mut().enumerate() {
        // Concat can "succeed" over truncated inputs yet write a file no player opens.
        // A recovered clip that does not decode is garbage: never hand it to the user.
        if run.error.is_none() && accept(&run.path) {
            continue;
        }
        try_delete(&run.path);
        // Only the newest run can end in the segment the crash cut off.
        if i == last && run.segments.len() > 1 {
            let kept = &run.segments[..run.segments.len() - 1];
            if remux::concat(kept, &run.path).is_ok() && accept(&run.path) {
                run.segments.truncate(kept.len());
                run.error = None;
                continue;
            }
            try_delete(&run.path);
        }
        run.error
            .get_or_insert_with(|| "the recovered clip does not decode".to_string());
    }
    saved.newest().is_some().then_some(saved)
}

struct Cleanup<'a>(&'a [PathBuf], &'a [PathBuf], &'a [PathBuf]);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        for file in self.0.iter().chain(self.1).chain(self.2) {
            try_delete(file);
        }
    }
}

/// Runs `f` (recovery) on an MTA thread, but never trusts it to return: Media
/// Foundation can hang forever parsing a file truncated at exactly the wrong byte. On
/// timeout every file in `buffer_dir` is moved into `quarantine_dir` (locked ones stay
/// behind for the next launch) so the app starts buffering instead of sitting dead, and
/// nothing is deleted unseen. The hung thread is never joined.
pub fn with_timeout<T: Send + 'static>(
    buffer_dir: &Path,
    quarantine_dir: &Path,
    t: Duration,
    f: impl FnOnce() -> Option<T> + Send + 'static,
) -> (Option<T>, bool) {
    let (tx, rx) = mpsc::channel();
    spawn_mta("DejaVu recovery", move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(t) {
        Ok(clip) => return (clip, false),
        // The work panicked; `spawn_mta` contained and logged it.
        Err(RecvTimeoutError::Disconnected) => return (None, false),
        Err(RecvTimeoutError::Timeout) => {}
    }

    // Quarantine is best-effort; buffering still starts.
    if fs::create_dir_all(quarantine_dir).is_ok()
        && let Ok(files) = list_files(buffer_dir)
    {
        for file in files {
            if let Some(name) = file.file_name() {
                // Replaces an existing file. Held open by the hung reader: the next
                // launch retries it.
                let _ = fs::rename(&file, quarantine_dir.join(name));
            }
        }
    }
    (None, true)
}

/// Deletes the part files a killed save left in `save_root` (`<clip>.mp4.part.mp4`):
/// the remuxer renames a clip into place only once it is whole, so a part file is
/// never a clip and nothing reads it again. Returns how many went. Run at startup,
/// when no save of this instance can be writing one.
pub fn remove_part_files(save_root: &Path) -> usize {
    let Ok(files) = list_files(save_root) else {
        return 0;
    };
    let mut removed = 0;
    for file in files.iter().filter(|f| is_part_file(f)) {
        // Locked (a sync client mid-scan): the next start retries it.
        if fs::remove_file(file).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        log::write(&format!("removed {removed} unfinished clip part file(s)"));
    }
    removed
}

/// Deletes the track files of a startup `snapshot` that nothing reads again: a sidecar
/// whose `aud_` and `seg_` are both gone, an unfinished `.tracks.part` and a `seg_` part
/// file a join cut off (`naming::stale_track_files`). Scoped to the snapshot, so a live
/// session's files are never touched. Returns how many went.
fn remove_stale_track_files(snapshot: &[PathBuf]) -> usize {
    let mut removed = 0;
    for file in stale_track_files(snapshot) {
        // Locked: the next start retries it.
        if fs::remove_file(&file).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        log::write(&format!("recovery: removed {removed} stale track file(s)"));
    }
    removed
}

/// How long a broken re-encode set aside by `swap::recover_backups` is kept.
pub const BROKEN_KEEP: Duration = Duration::from_secs(30 * 86_400);

/// Sweeps what an interrupted shrink left in `save_root` (flat, never recursed): every
/// writer temp file (`*.mdat.tmp`) goes, and so does a `*.dejavu-broken` re-encode once
/// it is more than 30 days old; a younger one is logged and kept. Its age counts from
/// the later of the stamp in its name (when it was set aside) and its mtime: the swap
/// gives a re-encode the original's mtime, which can be any age. Only deletes
/// files that are never clips, and never recycles, so it is safe on the MTA startup
/// thread. Returns how many files went.
pub fn remove_shrink_leftovers(save_root: &Path) -> usize {
    let Ok(files) = list_files(save_root) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for file in files {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_mdat_tmp(&file) {
            // Locked: the next start retries it.
            if fs::remove_file(&file).is_ok() {
                removed += 1;
            }
        } else if name.to_ascii_lowercase().ends_with(".dejavu-broken") {
            let set_aside = broken_stamp(&file)
                .and_then(|t| t.and_local_timezone(Local).earliest())
                .map(SystemTime::from);
            let modified = fs::metadata(&file).and_then(|m| m.modified()).ok();
            let old = set_aside
                .max(modified)
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > BROKEN_KEEP);
            if old {
                if fs::remove_file(&file).is_ok() {
                    removed += 1;
                    log::write(&format!("shrink: removed {name}"));
                }
            } else {
                log::write(&format!("shrink: kept a broken re-encode {name}"));
            }
        }
    }
    removed
}

/// The files (not directories) directly in `dir`: C# `Directory.GetFiles`.
fn list_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect())
}

fn try_delete(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_core::naming::broken_path;

    fn touch(p: &Path, age: Duration) {
        fs::write(p, b"x").unwrap();
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    fn stamp(age: Duration) -> String {
        (Local::now() - chrono::Duration::from_std(age).unwrap())
            .format("%Y%m%d_%H%M%S%3f")
            .to_string()
    }

    /// A broken re-encode carries the original's mtime (swap step 2), so its age is
    /// counted from the stamp in its name, the moment it was set aside.
    #[test]
    fn broken_kept_from_when_it_was_set_aside() {
        let d = std::env::temp_dir().join(format!("dejavu-leftovers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let day = Duration::from_secs(86_400);
        let clip = |n: &str| d.join(format!("g_2026-11-06_23040{n}.mp4"));
        // Set aside just now, mtime 400 days old: kept.
        let fresh = broken_path(&clip("1"), &stamp(Duration::ZERO));
        touch(&fresh, 400 * day);
        // Set aside 29 days ago, mtime 400 days old: kept.
        let young = broken_path(&clip("2"), &stamp(29 * day));
        touch(&young, 400 * day);
        // Set aside 31 days ago: removed.
        let old = broken_path(&clip("3"), &stamp(31 * day));
        touch(&old, 400 * day);
        // Set aside 31 days ago but written since: kept (the later time counts).
        let touched = broken_path(&clip("4"), &stamp(31 * day));
        touch(&touched, day);
        // No readable stamp: the mtime decides.
        let bare_old = d.join("g_2026-11-06_230405.mp4.dejavu-broken");
        touch(&bare_old, 31 * day);
        let bare_new = d.join("g_2026-11-06_230406.mp4.broken-x.dejavu-broken");
        touch(&bare_new, day);

        assert_eq!(remove_shrink_leftovers(&d), 2);
        assert!(fresh.exists() && young.exists() && touched.exists() && bare_new.exists());
        assert!(!old.exists() && !bare_old.exists());
        let _ = fs::remove_dir_all(&d);
    }
}
