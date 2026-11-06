//! Crash recovery: segments on disk at startup mean the previous session ended without
//! a clean exit (a crash or power cut), so whatever survived is stitched into a
//! `recovered_*.mp4` clip. Port of `ReplayBuffer.cs` `RecoverCrashedSession` and
//! `RecoverWithTimeout`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use chrono::Local;
use dejavu_core::log;
use dejavu_core::naming::{is_part_file, owned_key, recovery_plan, unique_clip_path};

use crate::buffer::{join_segment, list_segments};
use crate::com::spawn_mta;
use crate::{mf, remux};

/// Recovers the crashed session in `buffer_dir` into a clip under `save_root`. A
/// result is accepted only when it decodes. The newest segment may be truncated
/// mid-write; if the stitch fails it is retried without it.
pub fn recover(buffer_dir: &Path, save_root: &Path) -> Option<PathBuf> {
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
) -> Option<PathBuf> {
    // Snapshot first: cleanup below is scoped to what existed at entry, so a recovery
    // that outlives its timeout can never delete the segments of the live session that
    // started without it.
    let snapshot = list_files(buffer_dir).ok()?;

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

    let output = match fs::create_dir_all(save_root) {
        Ok(()) => unique_clip_path(save_root, "recovered", Local::now().naive_local(), &|p| {
            p.exists()
        }),
        Err(e) => {
            // Unwritable save root (unplugged drive, protected folder): leave the
            // buffer for the next launch instead of destroying the only copy.
            log::write(&format!("recovery could not reach the save folder: {e}"));
            return None;
        }
    };

    // C# `finally`: runs on unwind too.
    let _cleanup = Cleanup(&snapshot, &leftovers);
    let mut dropped = 0;
    while dropped <= 1 && leftovers.len() > dropped {
        // Concat can "succeed" over truncated inputs yet write a file no player opens.
        // A recovered clip that does not decode is garbage: never hand it to the user.
        if remux::concat(&leftovers[..leftovers.len() - dropped], &output).is_ok()
            && accept(&output)
        {
            return Some(output);
        }
        try_delete(&output);
        dropped += 1;
    }
    None
}

struct Cleanup<'a>(&'a [PathBuf], &'a [PathBuf]);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        for file in self.0.iter().chain(self.1) {
            try_delete(file);
        }
    }
}

/// Runs `f` (recovery) on an MTA thread, but never trusts it to return: Media
/// Foundation can hang forever parsing a file truncated at exactly the wrong byte. On
/// timeout every file in `buffer_dir` is moved into `quarantine_dir` (locked ones stay
/// behind for the next launch) so the app starts buffering instead of sitting dead, and
/// nothing is deleted unseen. The hung thread is never joined.
pub fn with_timeout(
    buffer_dir: &Path,
    quarantine_dir: &Path,
    t: Duration,
    f: impl FnOnce() -> Option<PathBuf> + Send + 'static,
) -> (Option<PathBuf>, bool) {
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
