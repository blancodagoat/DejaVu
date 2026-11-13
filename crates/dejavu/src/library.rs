//! The library service: one MTA worker that scans the replays folder, keeps
//! `library.json` (stars, titles, game identity, the media cache), makes the posters and
//! hover strips, and tells the window what changed through `LibEvent`s.
//!
//! Every public method only sends on a channel, so nothing here can stall the hotkey, a
//! save or the UI thread. The save worker calls `note_saved` after the clip is written
//! and its balloon posted; that is the only recorder code that touches the library.
//!
//! Emergency and recovered clips are not hooked: the next scan finds them, groups them
//! under the process-name key in their file name and backfills their thumbnails, as it
//! does for 1.4 clips.
//!
//! Delete runs on the library worker too: it drops the clip's queued thumbnail, then
//! hands the shell operation to the `DejaVu file ops` STA thread (`IFileOperation` needs
//! an STA) and waits up to 30 s for its answer. Only a clip directly in the save root
//! can be deleted.
//!
//! Trim writes on its own `DejaVu trim` MTA thread, so thumbnails and stars go on while
//! it copies; the worker records the result (the title with ` (trim)`, the game, the
//! thumbnails queued first) when the thread reports back.
//!
//! Screenshots (`<game>_<stamp>.png`, from the screenshot hotkey) are listed with the
//! clips (`ClipRecord::shot`) for one `metadata` call each: no media read, no media cache
//! entry, no thumbnails and no jobs. The window decodes the PNG itself as the poster.
//!
//! The worker is never joined. A thumbnail being written at exit dies with the process;
//! its `*.jpg.part` is swept by the next scan.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveDateTime};
use dejavu_core::known_games;
use dejavu_core::library::{ClipRecord, game_counts, parse_library_name};
use dejavu_core::library_store::{
    self, Index, MediaEntry, ThumbState, clip_key, game_id, pick_game_name, thumb_id,
};
use dejavu_core::log;
use dejavu_core::mp4::{self, Detail};
use dejavu_core::naming;
use dejavu_core::panic::payload_text;
use dejavu_win::com::{ComGuard, lock, spawn_mta};
use dejavu_win::gameinfo::{self, GameInfo};
use dejavu_win::imaging::{self, Rgba};
use dejavu_win::paths;
use dejavu_win::remux::{self, Trimmed};
use dejavu_win::shellops::{self, RecycleError};
use dejavu_win::thumbs::{self, ThumbPaths};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    TranslateMessage, WM_APP,
};

/// How long one clip's thumbnails may take (Task 10's caller budget).
const THUMB_DEADLINE: Duration = Duration::from_secs(20);
/// How long finished thumbnails may go unrecorded in `library.json` during a backfill.
/// A crash loses at most this much: those clips are made again on the next start.
const THUMB_SAVE_EVERY: Duration = Duration::from_secs(5);
/// How long the library worker waits for the shell to recycle or delete one clip.
const FILE_OP_DEADLINE: Duration = Duration::from_secs(30);

/// Where the index and the thumbnails live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryPaths {
    pub index_dir: PathBuf,
    pub thumbs_dir: PathBuf,
}

impl LibraryPaths {
    /// `%APPDATA%\DejaVu\library` and `%LOCALAPPDATA%\DejaVu\thumbs` (or both under
    /// `DEJAVU_DATA_DIR`).
    pub fn live() -> LibraryPaths {
        LibraryPaths {
            index_dir: paths::library_dir(),
            thumbs_dir: paths::thumbs_dir(),
        }
    }
}

/// Calls `rescan` when the save root it is shown differs from the last one it saw.
pub struct RootWatch {
    last: Mutex<PathBuf>,
    rescan: Box<dyn Fn() + Send + Sync>,
}

impl RootWatch {
    pub fn new(root: PathBuf, rescan: Box<dyn Fn() + Send + Sync>) -> RootWatch {
        RootWatch {
            last: Mutex::new(root),
            rescan,
        }
    }

    /// One look at the current root. The lock is released before `rescan` runs.
    pub fn check(&self, root: &Path) {
        let moved = {
            let mut last = lock(&self.last);
            if *last == root {
                false
            } else {
                *last = root.to_path_buf();
                true
            }
        };
        if moved {
            (self.rescan)();
        }
    }
}

/// One game in the rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameRow {
    /// The game id (`Index::clip_game`), which `Filter::Game` matches.
    pub key: String,
    pub name: String,
    pub count: usize,
    pub icon: Option<PathBuf>,
    /// The detected name, while the user's rename is shown instead.
    pub renamed_from: Option<String>,
}

/// The rail's disk line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskUse {
    pub clip_bytes: u64,
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// Everything the window shows about the library, as of one scan.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub root: PathBuf,
    /// Newest `when` first.
    pub clips: Vec<ClipRecord>,
    /// Count descending, then key.
    pub games: Vec<GameRow>,
    pub disk: DiskUse,
    /// `Can't read {root}: {e}` when the folder could not be listed; `clips` is empty.
    pub error: Option<String>,
    /// By clip key: where each clip's poster and strip are, or will be once its
    /// `ThumbsReady` arrives. A poster on disk means both files are complete. Clips whose
    /// thumbnails failed are absent.
    pub thumbs: HashMap<String, ThumbPaths>,
}

/// What the worker tells the window. Delivered on the worker thread.
#[derive(Debug, Clone)]
pub enum LibEvent {
    Snapshot(Arc<Snapshot>),
    /// The clip key whose poster and strip were just written.
    ThumbsReady(String),
    /// The clips a save just wrote, after the snapshot that lists them.
    Saved(Vec<PathBuf>),
    /// A trim's new clip, after the snapshot that lists it.
    Trimmed(PathBuf),
    Failed {
        action: &'static str,
        message: String,
    },
}

type Listener = Arc<dyn Fn(LibEvent) + Send + Sync>;
type SaveRoot = Arc<dyn Fn() -> PathBuf + Send + Sync>;
type ThumbFn = Box<dyn Fn(&Path, &ThumbPaths) -> Result<(), String> + Send>;
type LocateFn = Box<dyn Fn(&str) -> Option<PathBuf> + Send>;
/// Recycles (`false`) or permanently deletes (`true`) one file, on the file ops STA.
pub(crate) type FileOpFn = Arc<dyn Fn(&Path, bool) -> Result<(), RecycleError> + Send + Sync>;
/// Writes `src` from `start_key` to `out` into the new file `dst` (`remux::trim`).
type TrimFn = Arc<dyn Fn(&Path, i64, i64, &Path) -> Result<Trimmed, String> + Send + Sync>;

enum Job {
    Rescan,
    Saved {
        clips: Vec<PathBuf>,
        game_key: String,
        exe: Option<PathBuf>,
    },
    /// A screenshot the hotkey just wrote: listed now, then `Saved`.
    Shot(PathBuf),
    Star(String, bool),
    Title(String, Option<String>),
    RenameGame(String, Option<String>),
    Delete {
        path: PathBuf,
        permanently: bool,
    },
    Trim {
        src: PathBuf,
        start_key: i64,
        out: i64,
        /// The trim thread reports back on this.
        back: Sender<Job>,
    },
    TrimDone {
        src: PathBuf,
        result: Result<Trimmed, String>,
    },
    /// The jobs service replaced the clip by its verified re-encode.
    Replaced(PathBuf),
    /// Tests: the worker waits here until the sender is dropped or sends.
    #[cfg(test)]
    Stall(Receiver<()>),
}

/// The library service. Every method only sends to the worker and returns at once.
pub struct Library {
    tx: Sender<Job>,
    listener: Arc<Mutex<Option<Listener>>>,
    /// Bytes the last full scan read from clip files.
    scan_bytes: Arc<AtomicU64>,
    /// `Index::names_by_key` as of the last snapshot, for the title bar on any thread.
    names: Names,
}

type Names = Arc<RwLock<HashMap<String, String>>>;

/// What the worker calls for work that needs a GPU or an exe; tests swap in fakes.
struct Hooks {
    thumbs: ThumbFn,
    game_info: Box<dyn Fn(&Path) -> GameInfo + Send>,
    /// Where a known game's exe is installed on this PC (`known_games::locate_exe`).
    locate: LocateFn,
    file_op: FileOpFn,
    trim: TrimFn,
}

impl Hooks {
    fn live() -> Hooks {
        Hooks {
            thumbs: Box::new(|clip, out| thumbs::generate(clip, out, THUMB_DEADLINE)),
            game_info: Box::new(gameinfo::read),
            locate: Box::new(|key| {
                let env = |v: &str| std::env::var(v).ok();
                known_games::locate_exe(key, steam_root().as_deref(), &env)
            }),
            file_op: Arc::new(|path, permanently| {
                if permanently {
                    shellops::delete_permanently(path).map_err(RecycleError::Failed)
                } else {
                    shellops::recycle(path)
                }
            }),
            trim: Arc::new(remux::trim),
        }
    }
}

/// The Steam install folder, from `HKCU\Software\Valve\Steam` `SteamPath`.
fn steam_root() -> Option<PathBuf> {
    let path = crate::autostart::read_hkcu_string(r"Software\Valve\Steam", "SteamPath")?;
    let path = path.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

static GLOBAL: OnceLock<Library> = OnceLock::new();

/// The app's library, once `App::start` has started it.
pub fn global() -> Option<&'static Library> {
    GLOBAL.get()
}

/// Makes `lib` the app's library. Later calls are ignored.
pub fn install(lib: Library) {
    let _ = GLOBAL.set(lib);
}

impl Library {
    /// Starts the worker, which loads the index and runs the first scan.
    pub fn start(paths: LibraryPaths, save_root: SaveRoot) -> Library {
        Self::start_with(paths, save_root, Hooks::live())
    }

    fn start_with(paths: LibraryPaths, save_root: SaveRoot, hooks: Hooks) -> Library {
        let (tx, rx) = mpsc::channel();
        let listener: Arc<Mutex<Option<Listener>>> = Arc::new(Mutex::new(None));
        let scan_bytes = Arc::new(AtomicU64::new(0));
        let names = Names::default();
        let _ = tx.send(Job::Rescan);
        let worker = Worker {
            paths,
            save_root,
            hooks,
            listener: listener.clone(),
            scan_bytes: scan_bytes.clone(),
            names: names.clone(),
            index: Index::default(),
            records: Vec::new(),
            root: PathBuf::new(),
            root_error: None,
            queue: VecDeque::new(),
            retried_failed: false,
            last_save_error: None,
            thumbs_unsaved_since: None,
            file_ops: None,
            trimming: HashSet::new(),
            icon_tried: HashSet::new(),
        };
        spawn_mta("DejaVu library", move || worker.run(rx));
        Library {
            tx,
            listener,
            scan_bytes,
            names,
        }
    }

    fn send(&self, job: Job) {
        // A dead worker (it only ends by panicking past its guard) drops the job.
        let _ = self.tx.send(job);
    }

    /// Lists the replays folder again and emits a `Snapshot`.
    pub fn rescan(&self) {
        self.send(Job::Rescan);
    }

    /// From the save worker, after the balloon: records the game the clips came from,
    /// reads its name and icon from `exe` the first time that game is seen, and puts
    /// the clips' thumbnails ahead of any backfill.
    pub fn note_saved(&self, clips: Vec<PathBuf>, game_key: String, exe: Option<PathBuf>) {
        self.send(Job::Saved {
            clips,
            game_key,
            exe,
        });
    }

    /// From the screenshot worker, after the file is in place: a scan lists it now and a
    /// `Saved` follows, so the grid marks it "New" like a fresh clip. No game is recorded
    /// (the name carries it) and no thumbnail is made.
    pub fn note_screenshot(&self, path: PathBuf) {
        self.send(Job::Shot(path));
    }

    pub fn set_star(&self, file: String, on: bool) {
        self.send(Job::Star(file, on));
    }

    pub fn set_title(&self, file: String, title: Option<String>) {
        self.send(Job::Title(file, title));
    }

    /// `key` is a game id from `GameRow::key`; `None` goes back to the detected name.
    pub fn rename_game(&self, key: String, name: Option<String>) {
        self.send(Job::RenameGame(key, name));
    }

    /// Moves a clip to the Recycle Bin, or deletes it outright when `permanently` (only
    /// after the user said yes to the "no Recycle Bin" question). A clip that is not
    /// directly in the save root is refused. Success emits a `Snapshot` without it; a
    /// volume without a Recycle Bin emits `Failed { action: "recycle" }` and anything
    /// else `Failed { action: "delete" }`, with the clip left alone.
    pub fn delete(&self, path: PathBuf, permanently: bool) {
        self.send(Job::Delete { path, permanently });
    }

    /// Writes `start_key..out` of `src` to a new clip next to it without re-encoding
    /// (`naming::trim_clip_path`, then `remux::trim`) on a `DejaVu trim` thread. The
    /// original is only read. Success copies the source's title with ` (trim)` and its
    /// game, queues the new clip's thumbnails first, and emits a `Snapshot` and then
    /// `Trimmed(path)`; anything else emits `Failed { action: "trim" }`. A second trim
    /// of a clip whose trim is still writing is refused.
    pub fn trim(&self, src: PathBuf, start_key: i64, out: i64) {
        self.send(Job::Trim {
            src,
            start_key,
            out,
            back: self.tx.clone(),
        });
    }

    /// From the jobs service after a swap: re-reads the clip's media entry and moves its
    /// poster and strip to the new size's names (the pictures are unchanged).
    pub fn note_replaced(&self, path: PathBuf) {
        self.send(Job::Replaced(path));
    }

    /// The display name of a process-name key (`eldenring`): the index's rename or the
    /// name read from the exe, else the fallback. Any thread; a read lock only.
    pub fn game_name_for_key(&self, key: &str) -> String {
        let names = self.names.read().unwrap_or_else(PoisonError::into_inner);
        names
            .get(key)
            .cloned()
            .unwrap_or_else(|| known_games::display_name(key))
    }

    /// Events go to `f` on the worker thread; `None` stops them.
    pub fn set_listener(&self, f: Option<Arc<dyn Fn(LibEvent) + Send + Sync>>) {
        *lock(&self.listener) = f;
    }

    #[cfg(test)]
    fn stall(&self) -> Sender<()> {
        let (tx, rx) = mpsc::channel();
        self.send(Job::Stall(rx));
        tx
    }

    #[cfg(test)]
    fn last_scan_bytes(&self) -> u64 {
        self.scan_bytes.load(Ordering::SeqCst)
    }
}

/// A queued thumbnail: the clip key and where the file was found.
struct ThumbJob {
    key: String,
    path: PathBuf,
}

struct Worker {
    paths: LibraryPaths,
    save_root: SaveRoot,
    hooks: Hooks,
    listener: Arc<Mutex<Option<Listener>>>,
    scan_bytes: Arc<AtomicU64>,
    names: Names,
    index: Index,
    /// The last scan's clips, before index fields are applied.
    records: Vec<ClipRecord>,
    root: PathBuf,
    root_error: Option<String>,
    /// Thumbnails to make, front first. One entry per clip key.
    queue: VecDeque<ThumbJob>,
    /// The first successful scan of this run re-reads and re-queues `Failed` clips.
    retried_failed: bool,
    last_save_error: Option<String>,
    /// Thumbnail states not yet in `library.json`. A backfill saves every few seconds,
    /// not after each clip: the index of 5,000 clips is a large file.
    thumbs_unsaved_since: Option<Instant>,
    /// The `DejaVu file ops` STA, started by the first delete.
    file_ops: Option<FileOps>,
    /// Sources whose trim is writing.
    trimming: HashSet<PathBuf>,
    /// Game ids this run already looked for an installed exe for, found or not.
    icon_tried: HashSet<String>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Job>) {
        self.index = library_store::load(&self.paths.index_dir);
        loop {
            // Jobs first; thumbnails only when nothing else is waiting.
            let first = if self.queue.is_empty() {
                match rx.recv() {
                    Ok(j) => Some(j),
                    Err(_) => return,
                }
            } else {
                match rx.try_recv() {
                    Ok(j) => Some(j),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                }
            };
            let Some(first) = first else {
                self.guarded("thumbnails", |w| w.next_thumb());
                continue;
            };
            let mut jobs = vec![first];
            while let Ok(j) = rx.try_recv() {
                jobs.push(j);
            }
            self.guarded("library", |w| w.batch(jobs));
        }
    }

    /// A panic in one job is logged and the worker lives on.
    fn guarded(&mut self, what: &str, f: impl FnOnce(&mut Worker)) {
        if let Err(p) = catch_unwind(AssertUnwindSafe(|| f(self))) {
            log::write(&format!("{what} job failed: {}", payload_text(&*p)));
        }
    }

    fn batch(&mut self, jobs: Vec<Job>) {
        let mut scan = false;
        let mut edited = false;
        let mut saved: Vec<Vec<PathBuf>> = Vec::new();
        let mut trimmed: Vec<PathBuf> = Vec::new();
        let mut shots: Vec<PathBuf> = Vec::new();
        for job in jobs {
            match job {
                Job::Rescan => scan = true,
                Job::Saved {
                    clips,
                    game_key,
                    exe,
                } => {
                    self.apply_saved(&clips, &game_key, exe.as_deref());
                    saved.push(clips);
                    scan = true;
                }
                Job::Shot(path) => {
                    shots.push(path);
                    scan = true;
                }
                Job::Star(file, on) => {
                    self.index.set_star(&file, on);
                    edited = true;
                }
                Job::Title(file, title) => {
                    self.index.set_title(&file, title);
                    edited = true;
                }
                Job::RenameGame(id, name) => {
                    self.index.rename_game(&id, name);
                    edited = true;
                }
                Job::Delete { path, permanently } => self.delete(&path, permanently),
                Job::Trim {
                    src,
                    start_key,
                    out,
                    back,
                } => self.start_trim(src, start_key, out, back),
                Job::TrimDone { src, result } => {
                    self.trimming.remove(&src);
                    match result {
                        Ok(t) => {
                            self.apply_trimmed(&src, &t.path);
                            trimmed.push(t.path);
                            scan = true;
                        }
                        Err(message) => self.emit(LibEvent::Failed {
                            action: "trim",
                            message,
                        }),
                    }
                }
                Job::Replaced(path) => self.apply_replaced(&path),
                #[cfg(test)]
                Job::Stall(rx) => {
                    let _ = rx.recv();
                }
            }
        }
        if scan {
            self.scan();
        } else if edited {
            self.persist("save the library");
            self.emit_snapshot();
        }
        // The saves' clips go ahead of every backfill, oldest save last so the newest
        // clip comes first.
        for clips in &saved {
            for path in clips.iter().rev() {
                if let Some(name) = file_name(path) {
                    self.queue_front(clip_key(name), path.clone());
                }
            }
        }
        for clips in saved {
            self.emit(LibEvent::Saved(clips));
        }
        for shot in shots {
            self.emit(LibEvent::Saved(vec![shot]));
        }
        for path in trimmed {
            if let Some(name) = file_name(&path) {
                self.queue_front(clip_key(name), path.clone());
            }
            self.emit(LibEvent::Trimmed(path));
        }
    }

    fn start_trim(&mut self, src: PathBuf, start_key: i64, out: i64, back: Sender<Job>) {
        if self.trimming.contains(&src) {
            self.emit(LibEvent::Failed {
                action: "trim",
                message: "a trim of this clip is still being saved".into(),
            });
            return;
        }
        let dst = naming::trim_clip_path(&src, &|p| p.exists());
        self.trimming.insert(src.clone());
        let trim = self.hooks.trim.clone();
        spawn_mta("DejaVu trim", move || {
            let result = dejavu_core::panic::contained("trim", || {
                let t = trim(&src, start_key, out, &dst)?;
                check_start(&src, start_key, t.start_100ns);
                Ok(t)
            })
            .unwrap_or_else(|| Err("the trim stopped unexpectedly".into()));
            // A worker that is gone has nobody to tell.
            let _ = back.send(Job::TrimDone { src, result });
        });
    }

    /// The new clip takes the source's game and its title with ` (trim)`.
    fn apply_trimmed(&mut self, src: &Path, new: &Path) {
        let (Some(src_name), Some(new_name)) = (file_name(src), file_name(new)) else {
            return;
        };
        let meta = self.index.clips.get(&clip_key(src_name)).cloned();
        if let Some(id) = meta.as_ref().and_then(|m| m.game_id.as_deref()) {
            self.index.assign_game(new_name, id);
        }
        if let Some(title) = meta.and_then(|m| m.title) {
            self.index.set_title(new_name, Some(trim_title(&title)));
        }
        // A trim of a shrunk clip is never shrunk (its file carries a derived marker
        // too, so a lost shrink.json can't change that).
        if mp4::read_marker_path(src).is_some()
            && let Some(jobs) = crate::jobs::global()
        {
            jobs.note_derived(new.to_owned());
        }
    }

    /// The clip at `path` was replaced: same name and mtime, new size and media.
    fn apply_replaced(&mut self, path: &Path) {
        let Some(name) = file_name(path).map(str::to_owned) else {
            return;
        };
        let key = clip_key(&name);
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        let size = meta.len();
        let modified_ms = meta.modified().ok().map_or(0, unix_ms);
        let (mut media, _) = read_media(path, size, modified_ms);
        if let Some(old) = self.index.media.get(&key).cloned()
            && old.thumbs == ThumbState::Ready
            && media.duration_100ns > 0
        {
            let from = ThumbPaths::in_dir(
                &self.paths.thumbs_dir,
                &thumb_id(&name, old.size, old.modified_ms),
            );
            let to =
                ThumbPaths::in_dir(&self.paths.thumbs_dir, &thumb_id(&name, size, modified_ms));
            if fs::rename(&from.poster, &to.poster).is_ok()
                && fs::rename(&from.strip, &to.strip).is_ok()
            {
                media.thumbs = ThumbState::Ready;
            }
        }
        let missing = media.thumbs == ThumbState::Missing;
        self.index.media.insert(key.clone(), media.clone());
        for r in self
            .records
            .iter_mut()
            .filter(|r| clip_key(&r.file_name) == key)
        {
            r.size = size;
            r.duration_100ns = (media.duration_100ns > 0).then_some(media.duration_100ns);
            r.width = media.width;
            r.height = media.height;
            r.fps_milli = media.fps_milli;
        }
        if missing {
            self.queue_front(key, path.to_owned());
        }
        self.persist("save the library");
        self.emit_snapshot();
    }

    fn delete(&mut self, path: &Path, permanently: bool) {
        let root = (self.save_root)();
        let name = match deletable_name(path, &root) {
            Ok(n) => n.to_owned(),
            Err(why) => {
                log::write(&format!("delete refused: {why}"));
                self.emit(LibEvent::Failed {
                    action: "delete",
                    message: why,
                });
                return;
            }
        };
        let key = clip_key(&name);
        // Thumbnails run on this thread, so none is being made for it right now.
        self.queue.retain(|j| j.key != key);
        // A worker reading the clip would hold it open: killed first.
        if let Some(jobs) = crate::jobs::global() {
            jobs.forget(path);
        }
        match self.run_file_op(path, permanently) {
            Ok(()) => {
                log::write(&if permanently {
                    format!("deleted permanently: {name}")
                } else {
                    format!("deleted to the Recycle Bin: {name}")
                });
                if let Some(m) = self.index.media.get(&key) {
                    let thumbs = ThumbPaths::in_dir(
                        &self.paths.thumbs_dir,
                        &thumb_id(&name, m.size, m.modified_ms),
                    );
                    // Open in a viewer: the next scan's sweep gets it.
                    let _ = fs::remove_file(&thumbs.poster);
                    let _ = fs::remove_file(&thumbs.strip);
                }
                self.index.forget_clip(&name);
                self.records.retain(|r| clip_key(&r.file_name) != key);
                self.persist("save the library");
                self.emit_snapshot();
            }
            Err(e) => {
                let (action, message) = match e {
                    RecycleError::NoRecycleBin(m) => ("recycle", m),
                    RecycleError::Failed(m) => ("delete", m),
                };
                log::write(&format!("{action} failed for {name} ({message})"));
                self.emit(LibEvent::Failed { action, message });
            }
        }
    }

    /// Runs the hook's file operation on the file ops STA and waits for its answer,
    /// at most `FILE_OP_DEADLINE`. A dead or stuck worker is replaced on the next call.
    fn run_file_op(&mut self, path: &Path, permanently: bool) -> Result<(), RecycleError> {
        run_on_sta(
            &mut self.file_ops,
            "DejaVu file ops",
            path,
            permanently,
            self.hooks.file_op.clone(),
            FILE_OP_DEADLINE,
        )
    }

    fn apply_saved(&mut self, clips: &[PathBuf], game_key: &str, exe: Option<&Path>) {
        let exe_text = exe.map(|p| p.to_string_lossy().into_owned());
        let id = game_id(game_key, exe_text.as_deref());
        for name in clips.iter().filter_map(|p| file_name(p)) {
            self.index.assign_game(name, &id);
        }
        if let Some(exe) = exe {
            let entry = self.index.games.get(&id);
            if entry.is_none_or(|g| g.detected.is_none()) {
                let has_icon = entry.is_some_and(|g| g.icon.is_some());
                let info = (self.hooks.game_info)(exe);
                let name = pick_game_name(
                    info.file_description.as_deref(),
                    info.product_name.as_deref(),
                    game_key,
                );
                let icon = match info.icon {
                    Some(icon) if !has_icon => self.write_icon(&id, &icon),
                    _ => None,
                };
                self.index.note_detected(&id, name, exe_text, icon);
            }
        }
        self.fill_known_icons();
        self.persist("save the library");
    }

    /// Gives each game of the listed clips that has no icon yet, and is in
    /// `known_games`, the icon of its exe installed on this PC (`hooks.locate`). One look
    /// per game id a run, found or not; a game found nowhere keeps its letter. Only the
    /// icon is filled: the name stays rename, then the exe's own name, then the table.
    fn fill_known_icons(&mut self) {
        let mut ids: Vec<String> = self
            .records
            .iter()
            .map(|r| self.index.clip_game(&r.file_name))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        ids.sort();
        for id in ids {
            if self.index.games.get(&id).is_some_and(|g| g.icon.is_some())
                || self.icon_tried.contains(&id)
            {
                continue;
            }
            let key = library_store::key_part(&id).to_owned();
            if known_games::find(&key).is_none() {
                continue;
            }
            self.icon_tried.insert(id.clone());
            let Some(exe) = (self.hooks.locate)(&key) else {
                continue;
            };
            let Some(icon) = (self.hooks.game_info)(&exe).icon else {
                continue;
            };
            if let Some(rel) = self.write_icon(&id, &icon) {
                log::write(&format!("game icon for {key} read from {}", exe.display()));
                self.index.note_detected(&id, None, None, Some(rel));
            }
        }
    }

    /// Writes the game's icon as `icons\<16 hex>.png`; the path relative to the index dir.
    fn write_icon(&self, id: &str, icon: &Rgba) -> Option<String> {
        let rel = format!("icons/{:016x}.png", fnv1a64(id.as_bytes()));
        let path = self.paths.index_dir.join(&rel);
        let write = || -> Result<(), String> {
            let png = imaging::encode_png(icon)?;
            let dir = path.parent().ok_or("no icon folder")?;
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let part = path.with_extension("png.part");
            fs::write(&part, &png).map_err(|e| e.to_string())?;
            fs::rename(&part, &path).map_err(|e| {
                let _ = fs::remove_file(&part);
                e.to_string()
            })
        };
        match write() {
            Ok(()) => Some(rel),
            Err(e) => {
                log::write(&format!("game icon not saved ({e})"));
                None
            }
        }
    }

    /// Saves the index, logging a failure once until it changes.
    fn persist(&mut self, action: &'static str) {
        match library_store::save(&self.paths.index_dir, &self.index) {
            Ok(()) => {
                self.last_save_error = None;
                self.thumbs_unsaved_since = None;
            }
            Err(e) => {
                if self.last_save_error.as_deref() != Some(e.as_str()) {
                    log::write(&format!("library index not saved ({e})"));
                    self.emit(LibEvent::Failed {
                        action,
                        message: e.clone(),
                    });
                    self.last_save_error = Some(e);
                }
            }
        }
    }

    fn scan(&mut self) {
        let before = self.index.clone();
        let root = (self.save_root)();
        self.root = root.clone();
        let entries = match fs::read_dir(&root) {
            Ok(e) => e,
            Err(e) => {
                self.records.clear();
                self.root_error = Some(format!("Can't read {}: {e}", root.display()));
                self.emit_snapshot();
                return;
            }
        };
        self.root_error = None;
        let retry = !self.retried_failed;
        self.retried_failed = true;

        let mut bytes = 0u64;
        let mut records = Vec::new();
        let mut present = HashSet::new();
        // (when, key, path): new clips, and on the first scan the retried failures.
        let mut missing = Vec::new();
        let mut retried = Vec::new();
        // (path, size, mtime ms) of every clip, for the jobs service.
        let mut offers = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let shot = dejavu_core::shot::is_screenshot(&path);
            if !shot && !naming::is_clip(&path) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = file_name(&path).map(str::to_owned) else {
                continue;
            };
            let key = clip_key(&name);
            let size = meta.len();
            let mtime = meta.modified().ok();
            let modified_ms = mtime.map_or(0, unix_ms);
            let modified = mtime.map_or_else(|| local(UNIX_EPOCH), local);

            let parsed = parse_library_name(&name);
            let when = parsed.stamp.unwrap_or(modified);

            if shot {
                records.push(ClipRecord {
                    file_name: name.clone(),
                    path,
                    size,
                    modified,
                    when,
                    game: String::new(),
                    duration_100ns: None,
                    width: 0,
                    height: 0,
                    fps_milli: 0,
                    title: None,
                    starred: false,
                    shot: true,
                });
                present.insert(name);
                continue;
            }

            let cached = self
                .index
                .media
                .get(&key)
                .filter(|m| m.size == size && m.modified_ms == modified_ms && !m.needs_probe())
                .cloned();
            let failed_before = cached
                .as_ref()
                .is_some_and(|m| m.thumbs == ThumbState::Failed);
            let mut media = match cached {
                // A failed media read is tried again once per start.
                Some(m) if !(retry && failed_before && m.duration_100ns == 0) => m,
                _ => {
                    let (m, n) = read_media(&path, size, modified_ms);
                    bytes += n;
                    m
                }
            };
            if retry && failed_before && media.duration_100ns > 0 {
                media.thumbs = ThumbState::Missing;
                retried.push((when, key.clone(), path.clone()));
            } else if media.thumbs == ThumbState::Missing {
                missing.push((when, key.clone(), path.clone()));
            }
            self.index.media.insert(key.clone(), media.clone());

            records.push(ClipRecord {
                file_name: name.clone(),
                path,
                size,
                modified,
                when,
                game: String::new(),
                duration_100ns: (media.duration_100ns > 0).then_some(media.duration_100ns),
                width: media.width,
                height: media.height,
                fps_milli: media.fps_milli,
                title: None,
                starred: false,
                shot: false,
            });
            if let Some(r) = records.last() {
                offers.push((r.path.clone(), size, modified_ms));
            }
            present.insert(name);
        }
        self.scan_bytes.store(bytes, Ordering::SeqCst);
        records.sort_by(|a, b| {
            b.when
                .cmp(&a.when)
                .then_with(|| a.file_name.cmp(&b.file_name))
        });
        self.records = records;

        // Newest first; the retried failures after every new clip.
        missing.sort_by_key(|m| Reverse(m.0));
        retried.sort_by_key(|m| Reverse(m.0));
        for (_, key, path) in missing.into_iter().chain(retried) {
            self.queue_back(key, path);
        }

        let present_keys: HashSet<String> = present.iter().map(|n| clip_key(n)).collect();
        self.index.media.retain(|k, _| present_keys.contains(k));
        self.queue.retain(|j| present_keys.contains(&j.key));
        self.index
            .mark_present(&present, unix_ms(SystemTime::now()));
        self.fill_known_icons();
        if self.index != before || self.thumbs_unsaved_since.is_some() {
            self.persist("save the library");
        }
        self.sweep_thumbs();
        self.emit_snapshot();
        // Only a channel send: the jobs thread decides.
        if let Some(jobs) = crate::jobs::global() {
            jobs.offer(offers);
        }
    }

    /// Deletes thumbnails no media entry names, and leftover part files. Only names
    /// thumbs.rs writes are touched.
    fn sweep_thumbs(&self) {
        let live: HashSet<String> = self
            .index
            .media
            .iter()
            .map(|(k, m)| thumb_id(k, m.size, m.modified_ms))
            .collect();
        let Ok(entries) = fs::read_dir(&self.paths.thumbs_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let doomed = match thumb_name(&name) {
                Some((_, true)) => true,
                Some((id, false)) => !live.contains(id),
                None => false,
            };
            if doomed && entry.file_type().is_ok_and(|t| t.is_file()) {
                // Open in a viewer: the next scan gets it.
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn emit_snapshot(&mut self) {
        // Built before the write lock: a reader never waits on the index walk.
        let names = self.index.names_by_key();
        *self.names.write().unwrap_or_else(PoisonError::into_inner) = names;
        let snap = self.snapshot();
        if let Some(jobs) = crate::jobs::global() {
            // The key part of each game id, for the idle sensors' game check.
            let games = snap
                .games
                .iter()
                .map(|g| g.key.split('|').next().unwrap_or_default().to_owned())
                .collect();
            jobs.set_known_games(games);
        }
        self.emit(LibEvent::Snapshot(Arc::new(snap)));
    }

    fn snapshot(&self) -> Snapshot {
        let clips: Vec<ClipRecord> = self
            .records
            .iter()
            .map(|r| {
                let key = clip_key(&r.file_name);
                let meta = self.index.clips.get(&key);
                ClipRecord {
                    game: self.index.clip_game(&r.file_name),
                    title: meta.and_then(|m| m.title.clone()),
                    starred: meta.is_some_and(|m| m.starred),
                    ..r.clone()
                }
            })
            .collect();
        let games = game_counts(&clips)
            .into_iter()
            .map(|(key, count)| GameRow {
                name: self.index.game_name(&key),
                renamed_from: self
                    .index
                    .games
                    .get(&key)
                    .is_some_and(|g| g.rename.is_some())
                    .then(|| self.index.detected_name(&key)),
                icon: self
                    .index
                    .games
                    .get(&key)
                    .and_then(|g| g.icon.as_ref())
                    .map(|i| self.paths.index_dir.join(i)),
                key,
                count,
            })
            .collect();
        let thumbs = clips
            .iter()
            .filter_map(|c| {
                let key = clip_key(&c.file_name);
                let m = self.index.media.get(&key)?;
                (m.thumbs != ThumbState::Failed).then(|| {
                    let id = thumb_id(&c.file_name, m.size, m.modified_ms);
                    (key, ThumbPaths::in_dir(&self.paths.thumbs_dir, &id))
                })
            })
            .collect();
        let space = shellops::disk_space(&self.root);
        Snapshot {
            root: self.root.clone(),
            disk: DiskUse {
                clip_bytes: clips.iter().map(|c| c.size).sum(),
                free_bytes: space.as_ref().map(|d| d.free),
                total_bytes: space.as_ref().map(|d| d.total),
            },
            clips,
            games,
            error: self.root_error.clone(),
            thumbs,
        }
    }

    fn emit(&self, event: LibEvent) {
        // Cloned out so the listener runs without the lock.
        let listener = lock(&self.listener).clone();
        if let Some(f) = listener {
            f(event);
        }
    }

    fn queue_back(&mut self, key: String, path: PathBuf) {
        if !self.queue.iter().any(|j| j.key == key) {
            self.queue.push_back(ThumbJob { key, path });
        }
    }

    fn queue_front(&mut self, key: String, path: PathBuf) {
        self.queue.retain(|j| j.key != key);
        self.queue.push_front(ThumbJob { key, path });
    }

    /// Makes one clip's thumbnails, if the file is still the one the index describes.
    fn next_thumb(&mut self) {
        let Some(job) = self.queue.pop_front() else {
            return;
        };
        let Some(media) = self.index.media.get(&job.key).cloned() else {
            return;
        };
        if media.thumbs == ThumbState::Ready {
            return;
        }
        let Ok(meta) = fs::metadata(&job.path) else {
            return;
        };
        let modified_ms = meta.modified().ok().map_or(0, unix_ms);
        if meta.len() != media.size || modified_ms != media.modified_ms {
            // Changed since the scan: the next scan reads it again.
            return;
        }
        let Some(name) = file_name(&job.path) else {
            return;
        };
        let out = ThumbPaths::in_dir(
            &self.paths.thumbs_dir,
            &thumb_id(name, media.size, media.modified_ms),
        );
        let result = fs::create_dir_all(&self.paths.thumbs_dir)
            .map_err(|e| format!("create {}: {e}", self.paths.thumbs_dir.display()))
            .and_then(|_| (self.hooks.thumbs)(&job.path, &out));
        let state = match &result {
            Ok(()) => ThumbState::Ready,
            Err(e) => {
                log::write(&format!("thumbnails failed for {name} ({e})"));
                ThumbState::Failed
            }
        };
        if let Some(m) = self.index.media.get_mut(&job.key) {
            m.thumbs = state;
        }
        let since = *self.thumbs_unsaved_since.get_or_insert_with(Instant::now);
        if self.queue.is_empty() || since.elapsed() >= THUMB_SAVE_EVERY {
            self.persist("save the library");
        }
        if result.is_ok() {
            self.emit(LibEvent::ThumbsReady(job.key));
        }
    }
}

/// `(id, is_part)` for the names thumbs.rs writes: `<16 hex>.jpg`, `<16 hex>.strip.jpg`
/// and either with `.part` after it.
fn thumb_name(name: &str) -> Option<(&str, bool)> {
    let lower = name.to_ascii_lowercase();
    let (rest, part) = match lower.strip_suffix(".part") {
        Some(r) => (r, true),
        None => (lower.as_str(), false),
    };
    let stem_len = rest
        .strip_suffix(".strip.jpg")
        .or_else(|| rest.strip_suffix(".jpg"))?
        .len();
    let id = &name[..stem_len];
    (stem_len == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some((id, part))
}

/// Media facts of `path` and the bytes read to get them. A file that is not a readable
/// MP4 gets duration 0 and `Failed` thumbnails.
fn read_media(path: &Path, size: u64, modified_ms: i64) -> (MediaEntry, u64) {
    let failed = MediaEntry {
        size,
        modified_ms,
        thumbs: ThumbState::Failed,
        // Nothing to probe: a failed read is not read again just for these.
        audio_tracks: Some(0),
        hdr: Some(false),
        ..MediaEntry::default()
    };
    let Ok(file) = fs::File::open(path) else {
        return (failed, 0);
    };
    let mut r = Counting {
        inner: file,
        read: 0,
    };
    let info = mp4::read_info(&mut r, Detail::Summary);
    let entry = match info {
        Ok(i) if i.duration_100ns > 0 => MediaEntry {
            size,
            modified_ms,
            duration_100ns: i.duration_100ns,
            width: i.width,
            height: i.height,
            fps_milli: i.fps_milli,
            codec: String::from_utf8_lossy(&i.codec)
                .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                .to_owned(),
            thumbs: ThumbState::Missing,
            audio_tracks: Some(i.audio_tracks.min(u8::MAX as u32) as u8),
            hdr: Some(mp4::is_hdr(&mp4::VideoFormat {
                codec: i.codec,
                bit_depth: i.bit_depth,
                colour: i.colour,
            })),
        },
        _ => failed,
    };
    (entry, r.read)
}

/// A reader that counts the bytes it hands out, for the scan's read budget.
struct Counting<R> {
    inner: R,
    read: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// The clip's file name when `path` names a clip directly in `root` (compared without
/// regard to case, as Windows does); otherwise why it may not be deleted.
fn deletable_name<'a>(path: &'a Path, root: &Path) -> Result<&'a str, String> {
    use std::path::Component;
    let refuse = || format!("{} is not a clip in {}", path.display(), root.display());
    if root.as_os_str().is_empty()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || !(naming::is_clip(path) || dejavu_core::shot::is_screenshot(path))
    {
        return Err(refuse());
    }
    let (Some(parent), Some(name)) = (path.parent(), file_name(path)) else {
        return Err(refuse());
    };
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    if norm(parent) != norm(root) {
        return Err(refuse());
    }
    Ok(name)
}

/// One recycle or delete for the file ops thread.
pub(crate) struct FileJob {
    path: PathBuf,
    permanently: bool,
    op: FileOpFn,
    reply: Sender<Result<(), RecycleError>>,
}

/// The `DejaVu file ops` thread: an STA with a message loop, as `IFileOperation`
/// needs. Jobs come on a channel; a posted `WM_APP` wakes the loop.
pub(crate) struct FileOps {
    tx: Sender<FileJob>,
    thread_id: u32,
}

impl FileOps {
    /// Starts the thread and waits (briefly) for its message queue to exist.
    fn start(name: &str) -> Option<FileOps> {
        let (tx, rx) = mpsc::channel::<FileJob>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let what = name.to_owned();
        let spawned = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _com = ComGuard::sta();
                dejavu_core::panic::contained(&what, move || file_ops_loop(&rx, &ready_tx));
            });
        if let Err(e) = spawned {
            log::write(&format!("file ops thread not started ({e})"));
            return None;
        }
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(thread_id) => Some(FileOps { tx, thread_id }),
            Err(_) => {
                log::write("file ops thread did not get ready");
                None
            }
        }
    }

    /// Queues `job` and wakes the thread; `false` when the thread is gone.
    fn post(&self, job: FileJob) -> bool {
        self.tx.send(job).is_ok()
            && unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) }.is_ok()
    }
}

/// Runs `op(path, permanently)` on the STA in `ops` (started as `name` when missing)
/// and waits for its answer, at most `deadline`. A dead or stuck thread is replaced on
/// the next call.
pub(crate) fn run_on_sta(
    ops: &mut Option<FileOps>,
    name: &str,
    path: &Path,
    permanently: bool,
    op: FileOpFn,
    deadline: Duration,
) -> Result<(), RecycleError> {
    for _ in 0..2 {
        if ops.is_none() {
            *ops = FileOps::start(name);
        }
        let Some(thread) = ops.as_ref() else {
            return Err(RecycleError::Failed(
                "the file operations thread did not start".into(),
            ));
        };
        let (reply, answer) = mpsc::channel();
        let job = FileJob {
            path: path.to_owned(),
            permanently,
            op: op.clone(),
            reply,
        };
        if !thread.post(job) {
            // The thread is gone and the job with it: start a new one.
            *ops = None;
            continue;
        }
        return match answer.recv_timeout(deadline) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => {
                // Dropping the sender lets the stuck thread end once it returns.
                *ops = None;
                Err(RecycleError::Failed(format!(
                    "the file operation did not finish within {} s",
                    deadline.as_secs()
                )))
            }
            Err(RecvTimeoutError::Disconnected) => {
                *ops = None;
                Err(RecycleError::Failed("the file operation stopped".into()))
            }
        };
    }
    Err(RecycleError::Failed(
        "the file operations thread is not running".into(),
    ))
}

fn file_ops_loop(rx: &Receiver<FileJob>, ready: &Sender<u32>) {
    let mut msg = MSG::default();
    // Makes the thread's message queue before anyone posts to it.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    if ready.send(unsafe { GetCurrentThreadId() }).is_err() {
        return;
    }
    loop {
        loop {
            match rx.try_recv() {
                Ok(job) => {
                    let r = catch_unwind(AssertUnwindSafe(|| (job.op)(&job.path, job.permanently)))
                        .unwrap_or_else(|p| {
                            Err(RecycleError::Failed(format!(
                                "the file operation failed: {}",
                                payload_text(&*p)
                            )))
                        });
                    let _ = job.reply.send(r);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        // 0 is WM_QUIT, -1 an error: either way the loop is over.
        if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
            return;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// `title (trim)`, the title cut so the suffix survives the index's 120-char cap.
fn trim_title(title: &str) -> String {
    const SUFFIX: &str = "(trim)";
    let keep = 120 - SUFFIX.chars().count() - 1;
    let head: String = title.chars().take(keep).collect();
    format!("{} {SUFFIX}", head.trim_end())
}

/// Logs when the new file starts more than one frame away from the key the UI showed.
fn check_start(src: &Path, shown: i64, started: i64) {
    let fps = mp4::read_info_path(src, Detail::Summary)
        .map(|i| i.fps_milli)
        .unwrap_or(0);
    let frame = if fps == 0 {
        166_667
    } else {
        10_000_000_000 / i64::from(fps)
    };
    let delta = started - shown;
    if delta.abs() > frame {
        log::write(&format!(
            "trim started {} ms from the shown keyframe",
            delta / 10_000
        ));
    }
}

fn file_name(p: &Path) -> Option<&str> {
    p.file_name().and_then(|n| n.to_str())
}

fn unix_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Local naive wall time, as everything else in DejaVu.
fn local(t: SystemTime) -> NaiveDateTime {
    DateTime::<Local>::from(t).naive_local()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::RecvTimeoutError;

    const WAIT: Duration = Duration::from_secs(10);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!(
                "dejavu-library-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn sub(&self, name: &str) -> PathBuf {
            let p = self.0.join(name);
            fs::create_dir_all(&p).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn full(rest: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 4];
        v.extend_from_slice(rest);
        v
    }

    fn be32(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    /// The smallest MP4 the summary reader accepts: one 1920x1080 avc1 track of
    /// `seconds` at 30 fps, and a token `mdat`.
    fn mini_mp4(seconds: u32) -> Vec<u8> {
        let (w, h) = (1920u32, 1080u32);
        let mut avc1 = vec![0u8; 24];
        avc1.extend_from_slice(&(w as u16).to_be_bytes());
        avc1.extend_from_slice(&(h as u16).to_be_bytes());
        avc1.extend_from_slice(&[0; 50]);
        let mut stsd = full(&be32(&[1]));
        stsd.extend(bx(b"avc1", &avc1));
        let mut stbl = bx(b"stsd", &stsd);
        stbl.extend(bx(b"stsz", &full(&be32(&[0, seconds * 30]))));
        let minf = bx(b"minf", &bx(b"stbl", &stbl));
        let mut hdlr = full(&[0; 4]);
        hdlr.extend_from_slice(b"vide");
        hdlr.extend_from_slice(&[0; 13]);
        let mut mdia = bx(b"mdhd", &full(&be32(&[0, 0, 90_000, seconds * 90_000, 0])));
        mdia.extend(bx(b"hdlr", &hdlr));
        mdia.extend(minf);
        let mut tkhd = full(&[0; 72]);
        tkhd.extend(be32(&[w << 16, h << 16]));
        let mut trak = bx(b"tkhd", &tkhd);
        trak.extend(bx(b"mdia", &mdia));
        let mut mvhd = be32(&[0, 0, 1000, seconds * 1000]);
        mvhd.extend_from_slice(&[0; 80]);
        let mut moov = bx(b"mvhd", &full(&mvhd));
        moov.extend(bx(b"trak", &trak));
        let mut ftyp = b"isom".to_vec();
        ftyp.extend_from_slice(&[0, 0, 2, 0]);
        ftyp.extend_from_slice(b"isomavc1");
        let mut file = bx(b"ftyp", &ftyp);
        file.extend(bx(b"moov", &moov));
        file.extend(bx(b"mdat", &[0; 64]));
        file
    }

    fn put_clip(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, mini_mp4(10)).unwrap();
        p
    }

    fn stat(p: &Path) -> (u64, i64) {
        let m = fs::metadata(p).unwrap();
        (m.len(), unix_ms(m.modified().unwrap()))
    }

    /// Thumbnails succeed or fail without touching a GPU, and report each clip they
    /// were asked for; an exe under `Alpha` or `Beta` is that game.
    fn fakes(thumbs_ok: bool) -> (Hooks, Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let hooks = Hooks {
            thumbs: Box::new(move |clip, _| {
                let _ = lock(&tx).send(file_name(clip).unwrap_or("").to_owned());
                if thumbs_ok {
                    Ok(())
                } else {
                    Err("no decoder".into())
                }
            }),
            game_info: Box::new(|exe| {
                let s = exe.to_string_lossy();
                let name = ["Alpha", "Beta"].into_iter().find(|n| s.contains(n));
                GameInfo {
                    file_description: name.map(str::to_owned),
                    product_name: None,
                    icon: None,
                }
            }),
            locate: Box::new(|_| None),
            file_op: Arc::new(|_, _| Err(RecycleError::Failed("no file ops here".into()))),
            // A copy stands in for the remux: the new file is a real clip for the scan.
            trim: Arc::new(|src, start, out, dst| {
                fs::copy(src, dst).map_err(|e| e.to_string())?;
                Ok(Trimmed {
                    path: dst.to_path_buf(),
                    start_100ns: start,
                    end_100ns: out,
                })
            }),
        };
        (hooks, rx)
    }

    struct Rig {
        lib: Library,
        events: Receiver<LibEvent>,
        thumbs: Receiver<String>,
        paths: LibraryPaths,
        root: Arc<Mutex<PathBuf>>,
    }

    fn paths_in(tmp: &TempDir) -> LibraryPaths {
        LibraryPaths {
            index_dir: tmp.0.join("library"),
            thumbs_dir: tmp.0.join("thumbs"),
        }
    }

    fn rig(tmp: &TempDir, root: PathBuf, thumbs_ok: bool) -> Rig {
        rig_at(paths_in(tmp), root, thumbs_ok)
    }

    fn rig_at(paths: LibraryPaths, root: PathBuf, thumbs_ok: bool) -> Rig {
        let (hooks, thumbs) = fakes(thumbs_ok);
        rig_hooks(paths, root, hooks, thumbs)
    }

    fn rig_hooks(
        paths: LibraryPaths,
        root: PathBuf,
        hooks: Hooks,
        thumbs: Receiver<String>,
    ) -> Rig {
        let root = Arc::new(Mutex::new(root));
        let (tx, events) = mpsc::channel();
        let tx = Mutex::new(tx);
        let r = root.clone();
        let lib = Library::start_with(paths.clone(), Arc::new(move || lock(&r).clone()), hooks);
        lib.set_listener(Some(Arc::new(move |e| {
            let _ = lock(&tx).send(e);
        })));
        Rig {
            lib,
            events,
            thumbs,
            paths,
            root,
        }
    }

    /// The next snapshot, skipping other events.
    fn snapshot(rx: &Receiver<LibEvent>) -> Arc<Snapshot> {
        let end = Instant::now() + WAIT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(LibEvent::Snapshot(s)) => return s,
                Ok(_) => {}
                Err(e) => panic!("no snapshot: {e:?}"),
            }
        }
    }

    /// The last snapshot before the next `Saved`.
    fn snapshot_at_saved(rx: &Receiver<LibEvent>) -> Arc<Snapshot> {
        let end = Instant::now() + WAIT;
        let mut last = None;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(LibEvent::Snapshot(s)) => last = Some(s),
                Ok(LibEvent::Saved(_)) => return last.expect("a snapshot before Saved"),
                Ok(_) => {}
                Err(e) => panic!("no Saved: {e:?}"),
            }
        }
    }

    /// The index on disk, retried past a save in flight.
    fn index_on_disk(p: &LibraryPaths) -> Index {
        for _ in 0..50 {
            let i = library_store::load(&p.index_dir);
            if i.is_trusted() {
                return i;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("library.json stayed unreadable");
    }

    fn names(s: &Snapshot) -> Vec<&str> {
        s.clips.iter().map(|c| c.file_name.as_str()).collect()
    }

    #[test]
    fn scan_lists_screenshots_without_media_or_thumbnails() {
        let tmp = TempDir::new("shots");
        let root = tmp.sub("clips");
        put_clip(&root, "eldenring_2026-11-05_224512.mp4");
        fs::write(root.join("eldenring_2026-11-05_230000.png"), b"png").unwrap();
        fs::write(root.join("eldenring_2026-11-05_230000_2.PNG"), b"png2").unwrap();
        fs::write(root.join("valorant_2026-11-04_101010.png"), b"p").unwrap();
        fs::write(root.join("valorant_2026-11-06_101010.png.part"), b"half").unwrap();
        fs::write(root.join("holiday.png"), b"x").unwrap();
        fs::create_dir(root.join("folder.png")).unwrap();
        let r = rig(&tmp, root.clone(), true);

        let s = snapshot(&r.events);
        assert_eq!(
            names(&s),
            [
                "holiday.png",
                "eldenring_2026-11-05_230000.png",
                "eldenring_2026-11-05_230000_2.PNG",
                "eldenring_2026-11-05_224512.mp4",
                "valorant_2026-11-04_101010.png",
            ],
            "newest first (a foreign name by its mtime), no part file, no folder"
        );
        let by = |n: &str| s.clips.iter().find(|c| c.file_name == n).unwrap();
        let shot = by("eldenring_2026-11-05_230000.png");
        assert!(shot.shot && shot.duration_100ns.is_none());
        assert_eq!(shot.size, 3);
        assert_eq!(
            shot.game, "eldenring",
            "named like a clip, grouped like one"
        );
        assert_eq!(by("holiday.png").game, "unknown");
        assert!(!by("eldenring_2026-11-05_224512.mp4").shot);
        // One game row counts the clip and both of its screenshots.
        let er = s.games.iter().find(|g| g.key == "eldenring").unwrap();
        assert_eq!(er.count, 3);
        assert!(s.thumbs.keys().all(|k| k.ends_with(".mp4")));

        // No media entry and no thumbnail ever: only the clip's is made.
        let idx = index_on_disk(&r.paths);
        assert!(
            idx.media.keys().all(|k| k.ends_with(".mp4")),
            "{:?}",
            idx.media.keys()
        );
        assert_eq!(
            r.thumbs.recv_timeout(WAIT).unwrap(),
            "eldenring_2026-11-05_224512.mp4"
        );
        assert!(r.thumbs.recv_timeout(Duration::from_millis(300)).is_err());

        // Stars stick by file name, as for clips.
        r.lib
            .set_star("valorant_2026-11-04_101010.png".into(), true);
        let s = snapshot(&r.events);
        assert!(by_name(&s, "valorant_2026-11-04_101010.png").starred);
        r.lib.rescan();
        let s = snapshot(&r.events);
        assert!(by_name(&s, "valorant_2026-11-04_101010.png").starred);
    }

    #[test]
    fn a_noted_screenshot_is_listed_then_saved() {
        let tmp = TempDir::new("noteshot");
        let root = tmp.sub("clips");
        let r = rig(&tmp, root.clone(), true);
        assert!(snapshot(&r.events).clips.is_empty());
        let p = root.join("valorant_2026-11-05_230000.png");
        fs::write(&p, b"png").unwrap();
        r.lib.note_screenshot(p.clone());
        let s = snapshot_at_saved(&r.events);
        assert_eq!(names(&s), ["valorant_2026-11-05_230000.png"]);
        assert!(s.clips[0].shot);
        // The game comes from the name; nothing is assigned or thumbnailed.
        assert_eq!(s.clips[0].game, "valorant");
        assert!(r.thumbs.recv_timeout(Duration::from_millis(300)).is_err());
        let idx = index_on_disk(&r.paths);
        assert!(idx.clips.values().all(|m| m.game_id.is_none()));
    }

    fn by_name<'a>(s: &'a Snapshot, n: &str) -> &'a ClipRecord {
        s.clips.iter().find(|c| c.file_name == n).unwrap()
    }

    #[test]
    fn scan_lists_clips_newest_first_and_skips_junk() {
        let tmp = TempDir::new("junk");
        let root = tmp.sub("clips");
        for n in [
            "eldenring_2026-11-05_224512.mp4",
            "valorant_2026-11-04_211903.mp4",
            "deep_rock_2026-11-03_183310_emergency.mp4",
            "recovered_2026-11-04_101010.mp4",
            "é Ω.mp4",
        ] {
            put_clip(&root, n);
        }
        fs::write(
            root.join("eldenring_2026-11-06_100000.mp4.part.mp4"),
            mini_mp4(1),
        )
        .unwrap();
        fs::write(root.join("x.mp4"), b"").unwrap();
        fs::write(root.join("notes.txt"), b"hi").unwrap();
        let r = rig(&tmp, root.clone(), true);

        let s = snapshot(&r.events);
        assert_eq!(s.error, None);
        assert_eq!(s.root, root);
        let mut got: Vec<&str> = names(&s);
        got.sort_unstable();
        assert_eq!(
            got,
            [
                "deep_rock_2026-11-03_183310_emergency.mp4",
                "eldenring_2026-11-05_224512.mp4",
                "recovered_2026-11-04_101010.mp4",
                "valorant_2026-11-04_211903.mp4",
                "x.mp4",
                "é Ω.mp4",
            ]
        );
        assert!(s.clips.windows(2).all(|w| w[0].when >= w[1].when));
        let stamped: Vec<&str> = names(&s)
            .into_iter()
            .filter(|n| n.contains("_2026-"))
            .collect();
        assert_eq!(
            stamped,
            [
                "eldenring_2026-11-05_224512.mp4",
                "valorant_2026-11-04_211903.mp4",
                "recovered_2026-11-04_101010.mp4",
                "deep_rock_2026-11-03_183310_emergency.mp4",
            ]
        );

        let by = |n: &str| s.clips.iter().find(|c| c.file_name == n).unwrap();
        assert_eq!(by("x.mp4").duration_100ns, None);
        assert_eq!(by("é Ω.mp4").duration_100ns, Some(100_000_000));
        assert_eq!((by("é Ω.mp4").width, by("é Ω.mp4").height), (1920, 1080));
        assert_eq!(by("é Ω.mp4").fps_milli, 30_000);
        assert_eq!(
            by("deep_rock_2026-11-03_183310_emergency.mp4").game,
            "deep_rock"
        );
        assert_eq!(by("recovered_2026-11-04_101010.mp4").game, "recovered");
        assert!(!s.thumbs.contains_key("x.mp4"));
        assert!(s.thumbs.contains_key("é ω.mp4"));
        assert_eq!(
            s.disk.clip_bytes,
            s.clips.iter().map(|c| c.size).sum::<u64>()
        );
        assert!(s.disk.free_bytes.is_some() && s.disk.total_bytes.is_some());

        let idx = index_on_disk(&r.paths);
        assert_eq!(idx.media["x.mp4"].thumbs, ThumbState::Failed);
        assert_eq!(idx.media["x.mp4"].duration_100ns, 0);
        assert_eq!(idx.media["é ω.mp4"].codec, "avc1");
        assert!(!idx.media.keys().any(|k| k.contains(".part")));
    }

    #[test]
    fn stars_survive_a_rescan_and_a_missing_file_for_a_while() {
        let tmp = TempDir::new("stars");
        let root = tmp.sub("clips");
        let away = tmp.sub("away");
        let name = "eldenring_2026-11-05_224512.mp4";
        put_clip(&root, name);
        let r = rig(&tmp, root.clone(), true);
        assert!(!snapshot(&r.events).clips[0].starred);

        r.lib.set_star(name.into(), true);
        assert!(snapshot(&r.events).clips[0].starred);
        r.lib.set_title(name.into(), Some("  The jump  ".into()));
        assert_eq!(
            snapshot(&r.events).clips[0].title.as_deref(),
            Some("The jump")
        );
        r.lib.rescan();
        let s = snapshot(&r.events);
        assert!(s.clips[0].starred);
        assert_eq!(s.clips[0].title.as_deref(), Some("The jump"));

        fs::rename(root.join(name), away.join(name)).unwrap();
        r.lib.rescan();
        assert!(snapshot(&r.events).clips.is_empty());
        let idx = index_on_disk(&r.paths);
        let meta = &idx.clips[&clip_key(name)];
        assert!(meta.starred);
        assert!(meta.missing_since.is_some());

        fs::rename(away.join(name), root.join(name)).unwrap();
        r.lib.rescan();
        let s = snapshot(&r.events);
        assert!(s.clips[0].starred);
        assert_eq!(s.clips[0].title.as_deref(), Some("The jump"));
        let idx = index_on_disk(&r.paths);
        assert_eq!(idx.clips[&clip_key(name)].missing_since, None);
    }

    #[test]
    fn missing_root_reports_an_error() {
        let tmp = TempDir::new("noroot");
        let root = tmp.0.join("not-there");
        let r = rig(&tmp, root.clone(), true);
        let s = snapshot(&r.events);
        assert!(s.clips.is_empty() && s.games.is_empty());
        let e = s.error.as_deref().unwrap();
        assert!(
            e.starts_with(&format!("Can't read {}: ", root.display())),
            "{e}"
        );
    }

    #[test]
    fn missing_root_keeps_the_index() {
        let tmp = TempDir::new("unplugged");
        let root = tmp.sub("clips");
        let name = "eldenring_2026-11-05_224512.mp4";
        put_clip(&root, name);
        let r = rig(&tmp, root.clone(), true);
        snapshot(&r.events);
        r.lib.set_star(name.into(), true);
        snapshot(&r.events);
        // The drive goes away: no media drop, no missing_since, no sweep.
        *lock(&r.root) = tmp.0.join("gone");
        r.lib.rescan();
        assert!(snapshot(&r.events).error.is_some());
        let idx = index_on_disk(&r.paths);
        assert!(idx.media.contains_key(&clip_key(name)));
        assert!(idx.clips[&clip_key(name)].starred);
        assert_eq!(idx.clips[&clip_key(name)].missing_since, None);
    }

    #[test]
    fn note_saved_never_blocks() {
        let tmp = TempDir::new("block");
        let root = tmp.sub("clips");
        let clip = put_clip(&root, "eldenring_2026-11-05_224512.mp4");
        let r = rig(&tmp, root, true);
        snapshot(&r.events);
        let release = r.lib.stall();
        // Give the worker time to park on the stall.
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        r.lib.note_saved(vec![clip], "eldenring".into(), None);
        let took = t.elapsed();
        assert!(took < Duration::from_millis(1), "note_saved took {took:?}");
        drop(release);
        let s = snapshot_at_saved(&r.events);
        assert_eq!(s.clips[0].game, "eldenring");
    }

    #[test]
    fn saved_clips_get_thumbnails_before_the_backfill() {
        let tmp = TempDir::new("order");
        let root = tmp.sub("clips");
        for d in 1..=4 {
            put_clip(&root, &format!("old_2026-10-0{d}_100000.mp4"));
        }
        // Held from the start: the first scan and the save arrive as one batch.
        let paths = paths_in(&tmp);
        let r = rig_at(paths, root.clone(), true);
        let release = r.lib.stall();
        let fresh = put_clip(&root, "eldenring_2026-09-01_224512.mp4");
        r.lib.note_saved(vec![fresh], "eldenring".into(), None);
        drop(release);
        let mut seen = Vec::new();
        while let Ok(n) = r.thumbs.recv_timeout(Duration::from_secs(2)) {
            seen.push(n);
        }
        assert_eq!(seen.len(), 5, "{seen:?}");
        // Older than every backfill clip, so only the queue front puts it first. At most
        // one backfill thumbnail can be made before the save arrives.
        let at = seen
            .iter()
            .position(|n| n == "eldenring_2026-09-01_224512.mp4")
            .expect("the saved clip got thumbnails");
        assert!(at <= 1, "{seen:?}");
        // The backfill runs newest first.
        let olds: Vec<&String> = seen.iter().filter(|n| n.starts_with("old_")).collect();
        let mut sorted = olds.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(olds, sorted);
    }

    fn seed_media(paths: &LibraryPaths, name: &str, clip: &Path, entry: MediaEntry) {
        let (size, modified_ms) = stat(clip);
        let mut idx = Index::default();
        idx.media.insert(
            clip_key(name),
            MediaEntry {
                size,
                modified_ms,
                audio_tracks: entry.audio_tracks.or(Some(1)),
                hdr: entry.hdr.or(Some(false)),
                ..entry
            },
        );
        library_store::save(&paths.index_dir, &idx).unwrap();
    }

    #[test]
    fn media_read_before_stage_4_is_probed_once() {
        let tmp = TempDir::new("stale");
        let root = tmp.sub("clips");
        let name = "eldenring_2026-11-05_224512.mp4";
        let clip = put_clip(&root, name);
        let paths = paths_in(&tmp);
        let (size, modified_ms) = stat(&clip);
        let mut idx = Index::default();
        idx.media.insert(
            clip_key(name),
            MediaEntry {
                size,
                modified_ms,
                duration_100ns: 123,
                thumbs: ThumbState::Ready,
                ..MediaEntry::default()
            },
        );
        library_store::save(&paths.index_dir, &idx).unwrap();
        let r = rig_at(paths.clone(), root, false);
        snapshot(&r.events);
        drop(r);
        let after = library_store::load(&paths.index_dir);
        let m = &after.media[&clip_key(name)];
        // put_clip is not a readable MP4: the re-read replaced the stale entry with a
        // settled one, so it is not read for this reason again.
        assert_ne!(m.duration_100ns, 123);
        assert!(!m.needs_probe(), "{m:?}");
    }

    #[test]
    fn failed_thumbs_retry_once_per_start() {
        let tmp = TempDir::new("retry");
        let root = tmp.sub("clips");
        let name = "eldenring_2026-11-05_224512.mp4";
        let clip = put_clip(&root, name);
        let paths = paths_in(&tmp);
        seed_media(
            &paths,
            name,
            &clip,
            MediaEntry {
                duration_100ns: 100_000_000,
                width: 1920,
                height: 1080,
                fps_milli: 30_000,
                codec: "av01".into(),
                thumbs: ThumbState::Failed,
                ..MediaEntry::default()
            },
        );

        let r = rig_at(paths.clone(), root.clone(), false);
        snapshot(&r.events);
        assert_eq!(r.thumbs.recv_timeout(WAIT).unwrap(), name);
        r.lib.rescan();
        snapshot(&r.events);
        assert_eq!(
            r.thumbs.recv_timeout(Duration::from_millis(500)),
            Err(RecvTimeoutError::Timeout),
            "retried twice in one run"
        );
        assert_eq!(
            index_on_disk(&paths).media[&clip_key(name)].thumbs,
            ThumbState::Failed
        );
        drop(r);

        // The next start tries again.
        let r = rig_at(paths, root, false);
        snapshot(&r.events);
        assert_eq!(r.thumbs.recv_timeout(WAIT).unwrap(), name);
    }

    #[test]
    fn failed_media_is_read_again_on_the_next_start() {
        let tmp = TempDir::new("remedia");
        let root = tmp.sub("clips");
        let name = "eldenring_2026-11-05_224512.mp4";
        let clip = put_clip(&root, name);
        let paths = paths_in(&tmp);
        seed_media(
            &paths,
            name,
            &clip,
            MediaEntry {
                thumbs: ThumbState::Failed,
                ..MediaEntry::default()
            },
        );
        let r = rig_at(paths, root, true);
        assert_eq!(
            snapshot(&r.events).clips[0].duration_100ns,
            Some(100_000_000)
        );
        assert_eq!(r.thumbs.recv_timeout(WAIT).unwrap(), name);
    }

    #[test]
    fn sweep_removes_orphan_thumbs_only() {
        let tmp = TempDir::new("sweep");
        let root = tmp.sub("clips");
        let thumbs = tmp.sub("thumbs");
        let name = "eldenring_2026-11-05_224512.mp4";
        let clip = put_clip(&root, name);
        let (size, modified_ms) = stat(&clip);
        let id = thumb_id(name, size, modified_ms);
        let gone = thumb_id("deleted_2026-11-01_100000.mp4", 5, 6);
        for f in [
            format!("{id}.jpg"),
            format!("{id}.strip.jpg"),
            format!("{gone}.jpg"),
            format!("{gone}.strip.jpg"),
            format!("{gone}.jpg.part"),
            format!("{id}.strip.jpg.part"),
            "notes.txt".to_owned(),
            "cover.jpg".to_owned(),
        ] {
            fs::write(thumbs.join(f), b"x").unwrap();
        }
        let r = rig(&tmp, root, true);
        snapshot(&r.events);
        let mut left: Vec<String> = fs::read_dir(&thumbs)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want = vec![
            format!("{id}.jpg"),
            format!("{id}.strip.jpg"),
            "cover.jpg".to_owned(),
            "notes.txt".to_owned(),
        ];
        want.sort();
        assert_eq!(left, want);
    }

    #[test]
    fn thumb_names_are_recognised_strictly() {
        let id = "0123456789abcdef";
        assert_eq!(thumb_name(&format!("{id}.jpg")), Some((id, false)));
        assert_eq!(
            thumb_name("0123456789ABCDEF.strip.jpg"),
            Some(("0123456789ABCDEF", false))
        );
        assert_eq!(
            thumb_name(&format!("{id}.strip.jpg.part")),
            Some((id, true))
        );
        assert_eq!(thumb_name(&format!("{id}.jpg.part")), Some((id, true)));
        assert_eq!(thumb_name("0123456789abcde.jpg"), None);
        assert_eq!(thumb_name("0123456789abcdeg.jpg"), None);
        assert_eq!(thumb_name(&format!("{id}.png")), None);
        assert_eq!(thumb_name("x.part"), None);
        assert_eq!(thumb_name("é123456789abcde.jpg"), None);
    }

    #[test]
    fn two_games_one_exe_name() {
        let tmp = TempDir::new("games");
        let root = tmp.sub("clips");
        let first = put_clip(&root, "game_2026-11-05_100000.mp4");
        let second = put_clip(&root, "game_2026-11-06_100000.mp4");
        let r = rig(&tmp, root, true);
        snapshot(&r.events);
        // The title bar's name for a key nobody has read yet is the fallback.
        assert_eq!(r.lib.game_name_for_key("game"), "Game");

        let alpha = r"C:\Games\Alpha\game.exe";
        let beta = r"D:\Beta\Game.exe";
        r.lib
            .note_saved(vec![first.clone()], "game".into(), Some(alpha.into()));
        let s = snapshot_at_saved(&r.events);
        let a = game_id("game", Some(alpha));
        assert_eq!(s.clips.iter().find(|c| c.path == first).unwrap().game, a);
        assert_eq!(r.lib.game_name_for_key("game"), "Alpha");
        assert_eq!(r.lib.game_name_for_key("valorant"), "Valorant");

        r.lib
            .note_saved(vec![second.clone()], "game".into(), Some(beta.into()));
        let s = snapshot_at_saved(&r.events);
        let mut rows: Vec<(String, usize)> =
            s.games.iter().map(|g| (g.name.clone(), g.count)).collect();
        rows.sort();
        assert_eq!(rows, [("Alpha".to_owned(), 1), ("Beta".to_owned(), 1)]);
        let row_of = |p: &Path| {
            let c = s.clips.iter().find(|c| c.path == p).unwrap();
            s.games
                .iter()
                .find(|g| g.key == c.game)
                .unwrap()
                .name
                .clone()
        };
        assert_eq!(row_of(&first), "Alpha");
        assert_eq!(row_of(&second), "Beta");

        // A rename touches one game only.
        let b = game_id("game", Some(beta));
        r.lib.rename_game(b.clone(), Some("Beta Strike".into()));
        let s = snapshot(&r.events);
        let name = |k: &str| s.games.iter().find(|g| g.key == k).unwrap().name.clone();
        assert_eq!(name(&a), "Alpha");
        assert_eq!(name(&b), "Beta Strike");
        let idx = index_on_disk(&r.paths);
        assert_eq!(idx.games[&a].exe.as_deref(), Some(alpha));
    }

    #[test]
    fn a_save_without_an_exe_groups_under_the_key() {
        let tmp = TempDir::new("noexe");
        let root = tmp.sub("clips");
        let clip = put_clip(&root, "valorant_2026-11-05_211903.mp4");
        let r = rig(&tmp, root, true);
        snapshot(&r.events);
        r.lib.note_saved(vec![clip], "valorant".into(), None);
        let s = snapshot_at_saved(&r.events);
        assert_eq!(s.games.len(), 1);
        assert_eq!(s.games[0].key, "valorant");
        assert_eq!(s.games[0].name, "Valorant");
        assert_eq!(s.games[0].icon, None);
    }

    #[test]
    fn a_known_game_without_an_exe_gets_its_name_and_the_installed_icon() {
        use dejavu_core::testdir::TestDir;
        let tmp = TempDir::new("known");
        let root = tmp.sub("clips");
        put_clip(&root, "cs2_2026-11-05_211903.mp4");
        put_clip(&root, "dota2_2026-11-05_211904.mp4");
        put_clip(&root, "fsd_2026-11-05_211905.mp4");
        // A fake Steam install: CS2 in a second library, Dota 2 not installed.
        let steam_tmp = TestDir::new("dejavu-library-steam", "known");
        let steam = steam_tmp.path().join("Steam");
        let lib2 = steam_tmp.path().join("Lib");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        fs::write(
            steam.join(r"steamapps\libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"1\" {{ \"path\" \"{}\" }} }}",
                lib2.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        fs::create_dir_all(lib2.join("steamapps")).unwrap();
        fs::write(
            lib2.join(r"steamapps\appmanifest_730.acf"),
            "\"AppState\" { \"installdir\" \"Counter-Strike Global Offensive\" }",
        )
        .unwrap();
        let exe = lib2.join(r"steamapps\common\Counter-Strike Global Offensive\game\bin\win64");
        fs::create_dir_all(&exe).unwrap();
        fs::write(exe.join("cs2.exe"), b"MZ").unwrap();

        let (mut hooks, thumbs) = fakes(true);
        let looked = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = looked.clone();
        hooks.locate = Box::new(move |key| {
            lock(&seen).push(key.to_owned());
            let no_env = |_: &str| -> Option<String> { None };
            known_games::locate_exe(key, Some(&steam), &no_env)
        });
        hooks.game_info = Box::new(|exe| GameInfo {
            // The table's name stays: the icon is all that is taken from the found exe.
            file_description: Some("Not used".into()),
            product_name: None,
            icon: exe.ends_with("cs2.exe").then(|| Rgba {
                width: 2,
                height: 2,
                pixels: vec![255; 16],
            }),
        });
        let r = rig_hooks(paths_in(&tmp), root, hooks, thumbs);
        let s = snapshot(&r.events);
        let row = |k: &str| s.games.iter().find(|g| g.key == k).unwrap().clone();
        assert_eq!(row("cs2").name, "Counter-Strike 2");
        let icon = row("cs2").icon.expect("the installed exe's icon");
        assert!(icon.is_file(), "{}", icon.display());
        assert_eq!(row("dota2").name, "Dota 2");
        assert_eq!(row("dota2").icon, None, "not installed: the letter stays");
        assert_eq!(row("fsd").name, "Fsd");
        assert_eq!(row("fsd").icon, None);
        assert_eq!(r.lib.game_name_for_key("cs2"), "Counter-Strike 2");
        let idx = index_on_disk(&r.paths);
        assert_eq!(idx.games["cs2"].detected, None, "the table never fills it");
        assert!(idx.games["cs2"].icon.is_some());

        // A rescan looks for nothing again: one look per game a run.
        r.lib.rescan();
        snapshot(&r.events);
        let mut looked = lock(&looked).clone();
        looked.sort();
        assert_eq!(looked, ["cs2", "dota2"]);
    }

    #[test]
    fn rescan_on_root_change() {
        let tmp = TempDir::new("reroot");
        let a = tmp.sub("a");
        let b = tmp.sub("b");
        put_clip(&a, "alpha_2026-11-05_100000.mp4");
        put_clip(&b, "beta_2026-11-05_100000.mp4");
        let r = rig(&tmp, a.clone(), true);
        let s = snapshot(&r.events);
        assert_eq!(s.root, a);
        assert_eq!(names(&s), ["alpha_2026-11-05_100000.mp4"]);
        *lock(&r.root) = b.clone();
        r.lib.rescan();
        let s = snapshot(&r.events);
        assert_eq!(s.root, b);
        assert_eq!(names(&s), ["beta_2026-11-05_100000.mp4"]);
    }

    /// What the fake file operation was asked to do.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OpCall {
        path: PathBuf,
        permanently: bool,
        sta: bool,
    }

    /// A rig whose file operations end with `result`, after removing the file when it
    /// is `Ok`. Each call is reported with the apartment it ran in.
    fn rig_ops(
        tmp: &TempDir,
        root: PathBuf,
        result: Result<(), RecycleError>,
    ) -> (Rig, Receiver<OpCall>) {
        let (mut hooks, thumbs) = fakes(true);
        let (tx, calls) = mpsc::channel();
        let tx = Mutex::new(tx);
        hooks.file_op = Arc::new(move |path: &Path, permanently: bool| {
            use windows::Win32::System::Com::{
                APTTYPE, APTTYPE_STA, APTTYPEQUALIFIER, CoGetApartmentType,
            };
            let (mut kind, mut q) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
            let sta =
                unsafe { CoGetApartmentType(&mut kind, &mut q) }.is_ok() && kind == APTTYPE_STA;
            let _ = lock(&tx).send(OpCall {
                path: path.to_owned(),
                permanently,
                sta,
            });
            if result.is_ok() {
                fs::remove_file(path).map_err(|e| RecycleError::Failed(e.to_string()))?;
            }
            result.clone()
        });
        (rig_hooks(paths_in(tmp), root, hooks, thumbs), calls)
    }

    /// The next `Failed`, skipping other events.
    fn failed(rx: &Receiver<LibEvent>) -> (&'static str, String) {
        let end = Instant::now() + WAIT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(LibEvent::Failed { action, message }) => return (action, message),
                Ok(_) => {}
                Err(e) => panic!("no Failed: {e:?}"),
            }
        }
    }

    #[test]
    fn delete_recycles_on_an_sta_and_forgets_the_clip() {
        let tmp = TempDir::new("delete");
        let root = tmp.sub("clips");
        let thumbs = tmp.sub("thumbs");
        let gone = "eldenring_2026-11-05_224512.mp4";
        let kept = "valorant_2026-11-04_211903.mp4";
        let clip = put_clip(&root, gone);
        put_clip(&root, kept);
        let (size, modified_ms) = stat(&clip);
        let paths = ThumbPaths::in_dir(&thumbs, &thumb_id(gone, size, modified_ms));
        fs::write(&paths.poster, b"x").unwrap();
        fs::write(&paths.strip, b"x").unwrap();
        let (r, calls) = rig_ops(&tmp, root.clone(), Ok(()));
        snapshot(&r.events);
        r.lib.set_star(gone.into(), true);
        snapshot(&r.events);

        r.lib.delete(clip.clone(), false);
        let s = snapshot(&r.events);
        assert_eq!(names(&s), [kept]);
        let call = calls.recv_timeout(WAIT).unwrap();
        assert_eq!(
            call,
            OpCall {
                path: clip.clone(),
                permanently: false,
                sta: true
            }
        );
        assert!(!clip.exists());
        assert!(!paths.poster.exists() && !paths.strip.exists());
        let idx = index_on_disk(&r.paths);
        assert!(!idx.clips.contains_key(&clip_key(gone)));
        assert!(!idx.media.contains_key(&clip_key(gone)));
        assert!(idx.media.contains_key(&clip_key(kept)));
    }

    #[test]
    fn permanent_delete_is_passed_through() {
        let tmp = TempDir::new("permanent");
        let root = tmp.sub("clips");
        let clip = put_clip(&root, "eldenring_2026-11-05_224512.mp4");
        let (r, calls) = rig_ops(&tmp, root, Ok(()));
        snapshot(&r.events);
        r.lib.delete(clip.clone(), true);
        assert!(snapshot(&r.events).clips.is_empty());
        assert!(calls.recv_timeout(WAIT).unwrap().permanently);
    }

    #[test]
    fn no_recycle_bin_is_reported_as_recycle() {
        let tmp = TempDir::new("nobin");
        let root = tmp.sub("clips");
        let name = "eldenring_2026-11-05_224512.mp4";
        let clip = put_clip(&root, name);
        let (r, _calls) = rig_ops(
            &tmp,
            root,
            Err(RecycleError::NoRecycleBin("no bin on E:\\".into())),
        );
        snapshot(&r.events);
        r.lib.delete(clip.clone(), false);
        assert_eq!(failed(&r.events), ("recycle", "no bin on E:\\".to_owned()));
        assert!(clip.exists());
        r.lib.rescan();
        assert_eq!(names(&snapshot(&r.events)), [name]);
    }

    #[test]
    fn other_failures_are_reported_as_delete() {
        let tmp = TempDir::new("locked");
        let root = tmp.sub("clips");
        let clip = put_clip(&root, "eldenring_2026-11-05_224512.mp4");
        let (r, _calls) = rig_ops(&tmp, root, Err(RecycleError::Failed("in use".into())));
        snapshot(&r.events);
        r.lib.delete(clip.clone(), false);
        assert_eq!(failed(&r.events), ("delete", "in use".to_owned()));
        assert!(clip.exists());
    }

    #[test]
    fn delete_outside_root_is_refused() {
        let tmp = TempDir::new("outside");
        let root = tmp.sub("clips");
        let other = tmp.sub("other");
        put_clip(&root, "eldenring_2026-11-05_224512.mp4");
        let outside = put_clip(&other, "eldenring_2026-11-05_224512.mp4");
        let nested = put_clip(&tmp.sub("clips/sub"), "valorant_2026-11-04_211903.mp4");
        let not_clip = root.join("notes.txt");
        fs::write(&not_clip, b"hi").unwrap();
        let (r, calls) = rig_ops(&tmp, root.clone(), Ok(()));
        snapshot(&r.events);
        let dotted = root
            .join("..")
            .join("other")
            .join("eldenring_2026-11-05_224512.mp4");
        for p in [&outside, &nested, &not_clip, &dotted] {
            r.lib.delete(p.clone(), true);
            assert_eq!(failed(&r.events).0, "delete", "{}", p.display());
        }
        assert!(outside.exists() && nested.exists() && not_clip.exists());
        assert!(calls.try_recv().is_err(), "no file operation ran");
    }

    #[test]
    fn delete_matches_the_root_case_insensitively() {
        let tmp = TempDir::new("case");
        let root = tmp.sub("Clips");
        let clip = put_clip(&root, "eldenring_2026-11-05_224512.mp4");
        let (r, calls) = rig_ops(&tmp, root, Ok(()));
        snapshot(&r.events);
        let shouted = tmp.0.join("CLIPS").join("eldenring_2026-11-05_224512.mp4");
        r.lib.delete(shouted, false);
        assert!(snapshot(&r.events).clips.is_empty());
        assert!(calls.recv_timeout(WAIT).is_ok());
        assert!(!clip.exists());
    }

    #[test]
    fn delete_drops_the_queued_thumbnail() {
        let tmp = TempDir::new("dropthumb");
        let root = tmp.sub("clips");
        let newer = "eldenring_2026-11-05_224512.mp4";
        let older = "eldenring_2026-11-04_224512.mp4";
        put_clip(&root, newer);
        let clip = put_clip(&root, older);
        // The first thumbnail (the newer clip) holds until the delete of the older one
        // is queued, so the older one's job is still waiting when the delete runs.
        let (mut hooks, _) = fakes(true);
        let (made_tx, made) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        let (made_tx, release) = (Mutex::new(made_tx), Mutex::new(release));
        hooks.thumbs = Box::new(move |clip, _| {
            let _ = lock(&made_tx).send(file_name(clip).unwrap_or("").to_owned());
            let _ = lock(&release).recv_timeout(WAIT);
            Ok(())
        });
        hooks.file_op = Arc::new(|path: &Path, _| {
            fs::remove_file(path).map_err(|e| RecycleError::Failed(e.to_string()))
        });
        let r = rig_hooks(paths_in(&tmp), root, hooks, mpsc::channel().1);
        assert_eq!(made.recv_timeout(WAIT).unwrap(), newer);
        r.lib.delete(clip.clone(), false);
        drop(release_tx);
        loop {
            if names(&snapshot(&r.events)) == [newer] {
                break;
            }
        }
        r.lib.rescan();
        snapshot(&r.events);
        assert!(!clip.exists());
        assert!(made.try_recv().is_err(), "no thumbnail for a deleted clip");
    }

    #[test]
    #[ignore = "media"]
    fn five_thousand_clips_scan() {
        let tmp = TempDir::new("5000");
        let root = tmp.sub("clips");
        let bytes = mini_mp4(30);
        for i in 0..5000u32 {
            let name = format!(
                "game{}_2026-{:02}-{:02}_{:06}.mp4",
                i % 7,
                1 + i % 12,
                1 + i % 28,
                i
            );
            fs::write(root.join(name), &bytes).unwrap();
        }
        let t = Instant::now();
        let r = rig(&tmp, root, true);
        let s = snapshot(&r.events);
        let cold = t.elapsed();
        assert_eq!(s.clips.len(), 5000);
        let t = Instant::now();
        r.lib.rescan();
        let s = snapshot(&r.events);
        let warm = t.elapsed();
        assert_eq!(s.clips.len(), 5000);
        println!("5000 clips: cold {cold:?}, warm {warm:?}");
        assert!(cold < Duration::from_secs(3), "cold scan {cold:?}");
        assert!(warm < Duration::from_secs(1), "warm scan {warm:?}");
    }

    #[test]
    #[ignore = "media"]
    fn real_length_cold_scan() {
        use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};
        let tmp = TempDir::new("reallength");
        let free = shellops::disk_space(&tmp.0).map(|d| d.free);
        if free.is_none_or(|f| f < 5 << 30) {
            println!("SKIP: under 5 GB free in {}", tmp.0.display());
            return;
        }
        let root = tmp.sub("clips");
        let master = tmp.0.join("master.mp4");
        let _com = dejavu_win::com::ComGuard::mta();
        dejavu_win::mf::ensure_started().unwrap();
        write_fixture_ex(
            &master,
            &FixtureSpec {
                width: 2560,
                height: 1440,
                frames: 120 * 600,
                fps: 120,
                luma: 120,
                fragmented: false,
                audio: false,
            },
            &FixtureExtras::default(),
        )
        .unwrap();
        for i in 0..20 {
            fs::copy(
                &master,
                root.join(format!("game_2026-11-05_1000{i:02}.mp4")),
            )
            .unwrap();
        }
        let t = Instant::now();
        let r = rig(&tmp, root, true);
        let s = snapshot(&r.events);
        let took = t.elapsed();
        let read = r.lib.last_scan_bytes();
        println!("20 real-length clips: cold scan {took:?}, {read} bytes read");
        assert_eq!(s.clips.len(), 20);
        // Real length, not just a valid header: every clip reads as the full 10 minutes.
        for c in &s.clips {
            let d = c.duration_100ns.expect("duration");
            assert!((d - 600 * 10_000_000).abs() < 10_000_000, "duration {d}");
        }
        assert!(took < Duration::from_secs(1), "cold scan {took:?}");
        assert!(read < 20 << 20, "{read} bytes read");
    }

    /// The next `Trimmed`, with every snapshot before it.
    fn trimmed(rx: &Receiver<LibEvent>) -> (PathBuf, Vec<Arc<Snapshot>>) {
        let end = Instant::now() + WAIT;
        let mut snaps = Vec::new();
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(LibEvent::Trimmed(p)) => return (p, snaps),
                Ok(LibEvent::Snapshot(s)) => snaps.push(s),
                Ok(LibEvent::Failed { action, message }) => panic!("{action} failed: {message}"),
                Ok(_) => {}
                Err(e) => panic!("no Trimmed: {e:?}"),
            }
        }
    }

    #[test]
    fn trim_writes_a_new_clip_with_the_title_and_its_thumbnails_first() {
        let tmp = TempDir::new("trim");
        let root = tmp.sub("clips");
        let src = put_clip(&root, "eldenring_2026-11-05_224500.mp4");
        let before = (fs::read(&src).unwrap(), stat(&src));
        let r = rig(&tmp, root.clone(), true);
        snapshot(&r.events);
        while r.thumbs.recv_timeout(Duration::from_millis(500)).is_ok() {}
        r.lib
            .note_saved(vec![src.clone()], "eldenring".into(), None);
        r.lib.set_title(
            "eldenring_2026-11-05_224500.mp4".into(),
            Some("Malenia".into()),
        );
        snapshot(&r.events);
        while r.thumbs.recv_timeout(Duration::from_millis(500)).is_ok() {}

        r.lib.trim(src.clone(), 2 * 10_000_000, 8 * 10_000_000);
        let (p, snaps) = trimmed(&r.events);
        assert_eq!(p, root.join("eldenring_2026-11-05_224500_trim.mp4"));
        let snap = snaps.last().expect("a snapshot before Trimmed");
        let new = snap
            .clips
            .iter()
            .find(|c| c.path == p)
            .expect("the snapshot lists the new clip");
        assert_eq!(new.title.as_deref(), Some("Malenia (trim)"));
        assert_eq!(new.game, "eldenring");
        assert_eq!(
            r.thumbs.recv_timeout(WAIT).unwrap(),
            "eldenring_2026-11-05_224500_trim.mp4",
            "the new clip's thumbnails come first"
        );
        assert_eq!(
            (fs::read(&src).unwrap(), stat(&src)),
            before,
            "source untouched"
        );
        // A second trim never overwrites the first.
        r.lib.trim(src.clone(), 0, 5 * 10_000_000);
        let (p2, _) = trimmed(&r.events);
        assert_eq!(p2, root.join("eldenring_2026-11-05_224500_trim_2.mp4"));
    }

    #[test]
    fn an_untitled_clip_trims_untitled() {
        let tmp = TempDir::new("trim-untitled");
        let root = tmp.sub("clips");
        let src = put_clip(&root, "valorant_2026-11-05_211903.mp4");
        let r = rig(&tmp, root, true);
        snapshot(&r.events);
        r.lib.trim(src, 0, 4 * 10_000_000);
        let (p, snaps) = trimmed(&r.events);
        let snap = snaps.last().unwrap();
        let new = snap.clips.iter().find(|c| c.path == p).unwrap();
        assert_eq!(new.title, None);
    }

    #[test]
    fn a_failed_trim_is_reported_as_trim() {
        let tmp = TempDir::new("trim-fail");
        let root = tmp.sub("clips");
        let src = put_clip(&root, "valorant_2026-11-05_211903.mp4");
        let (mut hooks, thumbs) = fakes(true);
        hooks.trim =
            Arc::new(
                |_, _, _, _| Err("Not enough free space on D:\\ for the trimmed clip.".into()),
            );
        let r = rig_hooks(paths_in(&tmp), root.clone(), hooks, thumbs);
        snapshot(&r.events);
        r.lib.trim(src, 0, 4 * 10_000_000);
        let (action, message) = failed(&r.events);
        assert_eq!(action, "trim");
        assert!(message.contains("free space"), "{message}");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1, "nothing written");
    }

    #[test]
    fn two_trims_of_one_clip_never_run_at_once() {
        let tmp = TempDir::new("trim-twice");
        let root = tmp.sub("clips");
        let src = put_clip(&root, "valorant_2026-11-05_211903.mp4");
        let (mut hooks, thumbs) = fakes(true);
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        let copy = hooks.trim.clone();
        hooks.trim = Arc::new(move |src, start, out, dst| {
            let _ = lock(&go_rx).recv();
            copy(src, start, out, dst)
        });
        let r = rig_hooks(paths_in(&tmp), root, hooks, thumbs);
        snapshot(&r.events);
        r.lib.trim(src.clone(), 0, 4 * 10_000_000);
        r.lib.trim(src, 0, 4 * 10_000_000);
        let (action, message) = failed(&r.events);
        assert_eq!(action, "trim");
        assert!(message.contains("still being saved"), "{message}");
        // The worker is not held by the writing trim: stars still go through.
        r.lib
            .set_star("valorant_2026-11-05_211903.mp4".into(), true);
        assert!(snapshot(&r.events).clips[0].starred);
        go_tx.send(()).unwrap();
        trimmed(&r.events);
    }

    #[test]
    fn trim_titles_keep_their_suffix() {
        assert_eq!(trim_title("Malenia"), "Malenia (trim)");
        let long = "x".repeat(200);
        let t = trim_title(&long);
        assert_eq!(t.chars().count(), 120);
        assert!(t.ends_with(" (trim)"));
    }

    /// Stage 2 Task 19: the real remux through `Library::trim`, for every start the
    /// trim bar can show on a 1 s GOP fixture.
    #[test]
    #[ignore = "media"]
    fn save_trim_end_to_end() {
        use dejavu_core::mp4::snap_before;
        use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};
        const S: i64 = 10_000_000;
        const FRAME: i64 = S / 30;
        let tmp = TempDir::new("trim-e2e");
        let root = tmp.sub("clips");
        let src = root.join("fixture_2026-11-05_120000.mp4");
        {
            let _com = dejavu_win::com::ComGuard::mta();
            dejavu_win::mf::ensure_started().unwrap();
            write_fixture_ex(
                &src,
                &FixtureSpec {
                    width: 640,
                    height: 360,
                    frames: 300,
                    fps: 30,
                    luma: 100,
                    fragmented: false,
                    audio: false,
                },
                &FixtureExtras {
                    gop: Some(30),
                    ..FixtureExtras::default()
                },
            )
            .unwrap();
        }
        let before = (fs::read(&src).unwrap(), stat(&src));
        let info = mp4::read_info_path(&src, Detail::Keyframes).unwrap();
        let keys = info.keyframes_100ns.clone();
        assert!(keys.len() >= 9, "keys {keys:?}");

        let (mut hooks, thumbs) = fakes(true);
        let (seen_tx, seen) = mpsc::channel::<Trimmed>();
        let seen_tx = Mutex::new(seen_tx);
        hooks.trim = Arc::new(move |src, start, out, dst| {
            let t = remux::trim(src, start, out, dst)?;
            let _ = lock(&seen_tx).send(t.clone());
            Ok(t)
        });
        let r = rig_hooks(paths_in(&tmp), root.clone(), hooks, thumbs);
        snapshot(&r.events);

        let mut first = true;
        for &key in &keys[..keys.len() - 1] {
            // What the bar shows for an in-point a little after the key.
            let snapped = snap_before(&keys, key + S / 2);
            assert_eq!(snapped, key);
            let out = (snapped + 2 * S).min(info.duration_100ns);
            r.lib.trim(src.clone(), snapped, out);
            let (p, _) = trimmed(&r.events);
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if first {
                assert!(name.ends_with("_trim.mp4"), "{name}");
                first = false;
            }
            assert!(name.contains("_trim"), "{name}");
            let t = seen.recv_timeout(WAIT).unwrap();
            assert!(
                (t.start_100ns - snapped).abs() <= FRAME,
                "start {} for the shown {snapped}",
                t.start_100ns
            );
            let got = mp4::read_info_path(&p, Detail::Keyframes).unwrap();
            assert!(
                (got.duration_100ns - (out - snapped)).abs() <= FRAME,
                "{name}: {} for {}",
                got.duration_100ns,
                out - snapped
            );
        }
        assert_eq!(
            (fs::read(&src).unwrap(), stat(&src)),
            before,
            "source untouched"
        );
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().ends_with(".part")),
            "no part file left"
        );
    }
}
