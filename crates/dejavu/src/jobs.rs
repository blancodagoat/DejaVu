//! The background shrink service: one `DejaVu jobs` MTA thread that owns the queue, the
//! idle gate and sensors, the one running `--media-worker` and `shrink.json`, and tells
//! the window what changed through `JobEvent`s.
//!
//! Recording comes first. Every public method is a channel send, except `forget` (it
//! kills a worker on that file and waits at most 200 ms) and `shutdown` (kills at once,
//! never waits over 100 ms). The hotkey and save threads never call in here; the
//! library worker offers the clips its scans find.
//!
//! A clip is replaced only through `swap::replace_verified`, after the worker's verify
//! passed and a cheap parent-side check of the part; the original goes to the Recycle
//! Bin. A clip the player has open is never swapped: the part waits and the swap is
//! tried again every minute for an hour.
//!
//! The Discord export runs here too, never queued behind a shrink: one at a time, in a
//! below-normal worker that is never paused, while a running shrink is suspended with
//! the reason `exporting` and resumed afterwards. Its part is renamed into place
//! without replacing anything, and the library adds the new file with its source's game.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveDateTime};
use dejavu_core::idle::{Gate, IdleGate, Sample};
use dejavu_core::job_proto::{Event, Request, percent};
use dejavu_core::library_store::clip_key;
use dejavu_core::log;
use dejavu_core::mp4::{self, Detail, MediaInfo, Mp4Error};
use dejavu_core::mp4_write::moov_upper_bound;
use dejavu_core::naming::shrink_part_path;
use dejavu_core::panic::payload_text;
use dejavu_core::prefs::{self, Prefs};
use dejavu_core::shrink_store::{self, Entry, Outcome, ShrinkStore};
use dejavu_core::size_policy::{
    Budget, Candidate, Caps, Decision, EXPORT_TARGET_BYTES, EXPORT_WATCHABLE_VMAF, Rung,
    SHRINK_BACKFILL, SHRINK_MAX_ATTEMPTS, SHRINK_MIN_AGE_SECS, SHRINK_MIN_SAVING, Skip,
    SourceCodec, decide, encode_threads, is_cloud_only, skip_text, worthwhile,
};
use dejavu_win::export::{self, EXPORT_FREE_BYTES, ExportRefusal};
use dejavu_win::com::{lock, spawn_mta};
use dejavu_win::idle_sense::IdleSensors;
use dejavu_win::shellops::{self, RecycleError};
use dejavu_win::swap::{self, IN_USE, Journal};
use dejavu_win::worker::{Priority, WorkerHandle};

pub use dejavu_core::job_proto::JobState;

use crate::library::{self, FileOpFn, FileOps};

const TICK: Duration = Duration::from_secs(1);
/// An in-use swap is tried again after this many ticks...
const SWAP_RETRY_TICKS: u64 = 60;
/// ...for at most this many, then the part is deleted and the clip queued again.
const SWAP_GIVE_UP_TICKS: u64 = 3600;
/// Free space no job may eat into, on top of the buffer's when it shares the volume.
const RESERVE_BASE: u64 = 1 << 30;
const FORGET_WAIT: Duration = Duration::from_millis(200);
const RECYCLE_DEADLINE: Duration = Duration::from_secs(30);

/// `JobState::Waiting` while the idle gate holds the next job.
pub use dejavu_core::job_proto::WAIT_IDLE;
/// `JobState::Waiting` while the clip's volume lacks room for the recorder.
pub const WAIT_DISK: &str = "low disk space";
/// `JobState::Paused` while an export runs.
pub const PAUSE_EXPORT: &str = "exporting";
/// `ExportEvent::Failed` for a second export while one runs.
pub const EXPORT_BUSY: &str = "An export is already running.";
const EXPORT_NO_ROOM: &str = "There isn't enough free disk space to export this clip.";
/// `ExportEvent::Failed` after `cancel_export`: the window says nothing.
pub const EXPORT_CANCELLED: &str = "Export cancelled.";
const EXPORT_DELETED: &str = "The clip was deleted.";

/// What the window hears about the Discord export.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportEvent {
    Started {
        src: PathBuf,
    },
    Progress {
        src: PathBuf,
        pct: u8,
    },
    /// `out` is in the library; `rough` when its VMAF is below `EXPORT_WATCHABLE_VMAF`.
    Done {
        src: PathBuf,
        out: PathBuf,
        bytes: u64,
        rough: bool,
    },
    /// Too long for 10 MB: trim it to `max_secs`.
    Refused {
        src: PathBuf,
        max_secs: u32,
    },
    Failed {
        src: PathBuf,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub enum JobEvent {
    /// One clip's state; `None` once it is not in the queue.
    Shrink {
        key: String,
        state: Option<JobState>,
    },
    /// The service as a whole, for the title bar.
    Overall {
        active: bool,
        queued: u32,
        state: Option<JobState>,
    },
    /// `path` now holds its verified re-encode.
    Replaced { path: PathBuf, from: u64, to: u64 },
    Export(ExportEvent),
}

type Listener = Arc<dyn Fn(JobEvent) + Send + Sync>;
type SaveRoot = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// A running worker as the service drives it.
pub(crate) trait Running: Send + Sync {
    fn suspend(&self) -> Result<(), String>;
    fn resume(&self) -> Result<(), String>;
    fn kill(&self);
    fn pid(&self) -> u32;
}

impl Running for WorkerHandle {
    fn suspend(&self) -> Result<(), String> {
        WorkerHandle::suspend(self)
    }
    fn resume(&self) -> Result<(), String> {
        WorkerHandle::resume(self)
    }
    fn kill(&self) {
        WorkerHandle::kill(self)
    }
    fn pid(&self) -> u32 {
        WorkerHandle::pid(self)
    }
}

/// `shrink.json` in memory, shared by the jobs thread and the app's `Journal`.
pub(crate) struct Store {
    data: ShrinkStore,
    path: PathBuf,
    last_error: Option<String>,
}

impl Store {
    fn save(&mut self) {
        match shrink_store::save(&self.path, &self.data) {
            Ok(()) => self.last_error = None,
            Err(e) => {
                if self.last_error.as_deref() != Some(e.as_str()) {
                    log::write(&format!("shrink state not saved ({e})"));
                    self.last_error = Some(e);
                }
            }
        }
    }
}

type SharedStore = Arc<Mutex<Store>>;

/// Everything the jobs thread does to the machine; tests swap in a fake.
pub(crate) trait Env: Send {
    fn now(&self) -> SystemTime;
    /// `GetFileAttributesW`; `None` when the file is gone. Never opens the file.
    fn attributes(&self, p: &Path) -> Option<u32>;
    /// `(size, mtime ms)`; `None` when the file is gone.
    fn stamp(&self, p: &Path) -> Option<(u64, i64)>;
    fn media(&self, p: &Path) -> Result<MediaInfo, Mp4Error>;
    fn marker(&self, p: &Path) -> Option<String>;
    fn caps(&mut self) -> Caps;
    /// Free bytes on `dir`'s volume.
    fn free_space(&self, dir: &Path) -> Option<u64>;
    /// The free space a job on `dir`'s volume must leave.
    fn reserve(&self, dir: &Path) -> u64;
    /// `DEJAVU_TEST_IDLE=always`: the gate always says Run.
    fn idle_forced(&self) -> bool;
    fn sample(&mut self) -> Sample;
    fn set_known_games(&mut self, games: HashSet<String>);
    fn set_worker_pid(&mut self, pid: Option<u32>);
    fn spawn(
        &mut self,
        req: &Request,
        priority: Priority,
        on_event: Box<dyn Fn(Event) + Send>,
    ) -> Result<Arc<dyn Running>, String>;
    /// `export::plan`.
    fn export_plan(&self, src: &Path) -> Result<(Rung, Budget), ExportRefusal>;
    /// The part file a new export of `src` writes.
    fn export_part(&self, src: &Path) -> PathBuf;
    /// `export::place`: the part renamed to the next free `_discord` name, never replacing.
    fn place(&self, src: &Path, part: &Path) -> Result<PathBuf, String>;
    /// The library adds `out` with `src`'s game.
    fn exported(&self, src: &Path, out: &Path);
    fn swap(&mut self, clip: &Path, part: &Path, store: &SharedStore) -> Result<(), String>;
    fn recover(&mut self, root: &Path, store: &SharedStore);
    fn remove(&self, p: &Path);
    /// The library re-reads the clip and moves its thumbnails.
    fn replaced(&self, clip: &Path);
}

enum Msg {
    Offer(Vec<(PathBuf, u64, i64)>),
    Derived(PathBuf),
    Forget(PathBuf, Sender<()>),
    Enabled(bool),
    OpenClip(Option<PathBuf>),
    KnownGames(HashSet<String>),
    Worker { generation: u64, ev: Event },
    Export(PathBuf),
    CancelExport,
}

/// The running worker, as `forget` and `shutdown` reach it from other threads.
struct Current {
    path: PathBuf,
    worker: Arc<dyn Running>,
}

struct Shared {
    enabled: AtomicBool,
    down: AtomicBool,
    current: Mutex<Option<Current>>,
    /// The export worker, for `shutdown`.
    export: Mutex<Option<Arc<dyn Running>>>,
    states: Mutex<HashMap<String, JobState>>,
    stats: Mutex<(u32, u64)>,
    listener: Mutex<Option<Listener>>,
    /// A clip was left alone this run because it is only in the cloud (Settings).
    cloud_skipped: AtomicBool,
    /// Hardware AV1 decode once probed: `HW_UNKNOWN`, `HW_NO` or `HW_YES`.
    hw_av1: AtomicU8,
}

const HW_UNKNOWN: u8 = 0;
const HW_NO: u8 = 1;
const HW_YES: u8 = 2;

impl Shared {
    fn emit(&self, ev: JobEvent) {
        let f = lock(&self.listener).clone();
        if let Some(f) = f {
            f(ev);
        }
    }
}

/// The background shrink service. See the module notes.
pub struct JobService {
    tx: Sender<Msg>,
    shared: Arc<Shared>,
}

static GLOBAL: OnceLock<JobService> = OnceLock::new();

/// The app's job service, once `App::start` has started it.
pub fn global() -> Option<&'static JobService> {
    GLOBAL.get()
}

/// Makes `j` the app's job service. Later calls are ignored.
pub fn install(j: JobService) {
    let _ = GLOBAL.set(j);
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

impl JobService {
    /// Starts the `DejaVu jobs` thread: it recovers interrupted replaces in the save
    /// root, writes `shrinkSince` on the first start, then takes offers. Workers are
    /// `exe --media-worker`.
    pub fn start(
        exe: PathBuf,
        prefs_path: PathBuf,
        store_path: PathBuf,
        save_root: SaveRoot,
    ) -> JobService {
        Self::start_with(
            Box::new(LiveEnv::new(exe)),
            prefs_path,
            store_path,
            save_root,
        )
    }

    fn start_with(
        env: Box<dyn Env>,
        prefs_path: PathBuf,
        store_path: PathBuf,
        save_root: SaveRoot,
    ) -> JobService {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            enabled: AtomicBool::new(true),
            down: AtomicBool::new(false),
            current: Mutex::new(None),
            export: Mutex::new(None),
            states: Mutex::new(HashMap::new()),
            stats: Mutex::new((0, 0)),
            listener: Mutex::new(None),
            cloud_skipped: AtomicBool::new(false),
            hw_av1: AtomicU8::new(HW_UNKNOWN),
        });
        let core_shared = shared.clone();
        let core_tx = tx.clone();
        // The prefs are read here, not on the thread, so `enabled()` is right at once.
        let (prefs, trusted) = prefs::load(&prefs_path);
        shared.enabled.store(prefs.shrink_clips, Ordering::SeqCst);
        spawn_mta("DejaVu jobs", move || {
            let mut core = Core::new(
                env,
                core_shared,
                core_tx,
                (prefs, trusted, prefs_path),
                store_path,
                save_root,
            );
            core.startup();
            core.run(rx);
        });
        JobService { tx, shared }
    }

    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
    }

    /// The window says which clip the player has open; that clip is never swapped
    /// while open.
    pub fn set_open_clip(&self, path: Option<PathBuf>) {
        self.send(Msg::OpenClip(path));
    }

    /// Every clip a library scan found: `(path, size, modified ms)`.
    pub fn offer(&self, clips: Vec<(PathBuf, u64, i64)>) {
        self.send(Msg::Offer(clips));
    }

    /// A trim of a shrunk clip: recorded as `Derived`, never shrunk.
    pub fn note_derived(&self, path: PathBuf) {
        self.send(Msg::Derived(path));
    }

    /// Before a delete: kills a worker on `path` and drops its job. Waits at most 200 ms.
    pub fn forget(&self, path: &Path) {
        let current = {
            let g = lock(&self.shared.current);
            g.as_ref()
                .filter(|c| same_path(&c.path, path))
                .map(|c| c.worker.clone())
        };
        if let Some(w) = current {
            w.kill();
        }
        let (reply, answer) = mpsc::channel();
        self.send(Msg::Forget(path.to_owned(), reply));
        let _ = answer.recv_timeout(FORGET_WAIT);
    }

    /// The Settings switch. Off kills a running worker and deletes its part; the store
    /// is kept. Written to `prefs.json`.
    pub fn set_enabled(&self, on: bool) {
        self.shared.enabled.store(on, Ordering::SeqCst);
        self.send(Msg::Enabled(on));
    }

    pub fn enabled(&self) -> bool {
        self.shared.enabled.load(Ordering::SeqCst)
    }

    /// Clips shrunk and the bytes that saved.
    pub fn stats(&self) -> (u32, u64) {
        *lock(&self.shared.stats)
    }

    /// A clip was skipped this run because it is only in the cloud.
    pub fn cloud_skipped(&self) -> bool {
        self.shared.cloud_skipped.load(Ordering::SeqCst)
    }

    /// Whether this PC decodes AV1 in hardware; `None` until the first offer probed it.
    pub fn hw_av1_decode(&self) -> Option<bool> {
        match self.shared.hw_av1.load(Ordering::SeqCst) {
            HW_YES => Some(true),
            HW_NO => Some(false),
            _ => None,
        }
    }

    /// The state of the clip with key `key` (`library_store::clip_key`).
    pub fn state_of(&self, key: &str) -> Option<JobState> {
        lock(&self.shared.states).get(key).cloned()
    }

    /// Events go to `f` on the jobs thread; `None` stops them.
    pub fn set_listener(&self, f: Option<Arc<dyn Fn(JobEvent) + Send + Sync>>) {
        *lock(&self.shared.listener) = f;
    }

    /// Starts a Discord export of `src`, never queued behind a shrink. A second one
    /// while one runs gets `ExportEvent::Failed { message: EXPORT_BUSY }`.
    pub fn export(&self, src: PathBuf) {
        self.send(Msg::Export(src));
    }

    /// Stops the running export and deletes its part.
    pub fn cancel_export(&self) {
        self.send(Msg::CancelExport);
    }

    /// The process-name keys of the games that name clips, for the idle sensors.
    pub fn set_known_games(&self, games: HashSet<String>) {
        self.send(Msg::KnownGames(games));
    }

    /// The first step of the exit: kills the worker (`TerminateJobObject`) and stops the
    /// thread. Never waits over 100 ms; a part file left behind is swept at the next
    /// start.
    pub fn shutdown(&self) {
        self.shared.down.store(true, Ordering::SeqCst);
        let current = lock(&self.shared.current).take();
        if let Some(c) = current {
            c.worker.kill();
        }
        let export = lock(&self.shared.export).take();
        if let Some(w) = export {
            w.kill();
        }
    }
}

#[derive(Debug, Clone)]
struct QJob {
    path: PathBuf,
    key: String,
    name: String,
    size: u64,
    mtime_ms: i64,
    attempts: u32,
    /// Interrupted jobs go behind the others: a higher rank runs later.
    rank: u32,
    frames: u32,
    duration_100ns: i64,
    audio_tracks: u32,
}

struct Run {
    job: QJob,
    generation: u64,
    worker: Arc<dyn Running>,
    part: PathBuf,
    pct: u8,
    paused: Option<&'static str>,
    started: Instant,
}

struct ExportRun {
    src: PathBuf,
    part: PathBuf,
    generation: u64,
    worker: Arc<dyn Running>,
    pct: u8,
}

struct PendingSwap {
    job: QJob,
    part: PathBuf,
    to: u64,
    vmaf_min: f64,
    crf: u8,
    secs: u64,
    first_tick: u64,
    next_tick: u64,
}

struct Core {
    env: Box<dyn Env>,
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    store: SharedStore,
    prefs: Prefs,
    prefs_trusted: bool,
    prefs_path: PathBuf,
    since: NaiveDateTime,
    save_root: SaveRoot,
    queue: Vec<QJob>,
    /// Clips too young to shrink yet: `(path, size, mtime ms)`.
    young: Vec<(PathBuf, u64, i64)>,
    /// Decided this run but not stored (caps, read errors): the key and its stamp.
    seen: HashMap<String, (u64, i64)>,
    run: Option<Run>,
    export: Option<ExportRun>,
    swaps: Vec<PendingSwap>,
    gate: IdleGate,
    ticks: u64,
    generation: u64,
    open_clip: Option<PathBuf>,
    logged_queue: Option<usize>,
    logged_disk: bool,
    last_overall: Option<(bool, u32, Option<JobState>)>,
}

fn unix_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn local_of_ms(ms: i64) -> NaiveDateTime {
    DateTime::from_timestamp_millis(ms)
        .map(|d| d.with_timezone(&Local).naive_local())
        .unwrap_or_default()
}

fn now_local(t: SystemTime) -> NaiveDateTime {
    DateTime::<Local>::from(t).naive_local()
}

fn is_derived_marker(m: &str) -> bool {
    m.contains("\"derived\":true")
}

impl Core {
    fn new(
        env: Box<dyn Env>,
        shared: Arc<Shared>,
        tx: Sender<Msg>,
        (prefs, prefs_trusted, prefs_path): (Prefs, bool, PathBuf),
        store_path: PathBuf,
        save_root: SaveRoot,
    ) -> Core {
        let data = shrink_store::load(&store_path);
        *lock(&shared.stats) = data.totals();
        let since = prefs.shrink_since.unwrap_or_else(|| now_local(env.now()));
        Core {
            env,
            shared,
            tx,
            store: Arc::new(Mutex::new(Store {
                data,
                path: store_path,
                last_error: None,
            })),
            prefs,
            prefs_trusted,
            prefs_path,
            since,
            save_root,
            queue: Vec::new(),
            young: Vec::new(),
            seen: HashMap::new(),
            run: None,
            export: None,
            swaps: Vec::new(),
            gate: IdleGate::new(),
            ticks: 0,
            generation: 0,
            open_clip: None,
            logged_queue: None,
            logged_disk: false,
            last_overall: None,
        }
    }

    /// Recovery, then the one write of `shrinkSince`.
    fn startup(&mut self) {
        let root = (self.save_root)();
        if !root.as_os_str().is_empty() {
            let store = self.store.clone();
            self.env.recover(&root, &store);
        }
        if self.prefs.shrink_since.is_none() {
            self.prefs.shrink_since = Some(self.since);
            self.save_prefs();
        }
    }

    fn save_prefs(&self) {
        if let Err(e) = prefs::save_trusted(&self.prefs_path, &self.prefs, self.prefs_trusted) {
            log::write(&format!("prefs not saved ({e})"));
        }
    }

    fn run(&mut self, rx: Receiver<Msg>) {
        let mut next = Instant::now() + TICK;
        loop {
            if self.shared.down.load(Ordering::SeqCst) {
                return;
            }
            let wait = next.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(m) => self.guarded(|c| c.handle(m)),
                Err(RecvTimeoutError::Timeout) => {
                    self.guarded(Core::tick);
                    next += TICK;
                    let now = Instant::now();
                    if next < now {
                        next = now + TICK;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// A panic in one step is logged and the thread lives on.
    fn guarded(&mut self, f: impl FnOnce(&mut Core)) {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self)));
        if let Err(p) = r {
            log::write(&format!("jobs step failed: {}", payload_text(&*p)));
        }
    }

    fn enabled(&self) -> bool {
        self.prefs.shrink_clips
    }

    fn down(&self) -> bool {
        self.shared.down.load(Ordering::SeqCst)
    }

    fn handle(&mut self, m: Msg) {
        if self.down() {
            // The exit killed the worker: its end-of-stream `Failed` is not an attempt,
            // and nothing else is recorded once the exit began.
            if let Msg::Forget(_, reply) = m {
                let _ = reply.send(());
            }
            return;
        }
        match m {
            Msg::Offer(clips) => {
                for (path, size, mtime) in clips {
                    self.consider(path, size, mtime);
                }
                if self.logged_queue != Some(self.queue.len()) {
                    self.logged_queue = Some(self.queue.len());
                    log::write(&format!("shrink: {} clips queued", self.queue.len()));
                }
            }
            Msg::Derived(path) => self.note_derived(&path),
            Msg::Forget(path, reply) => {
                self.forget(&path);
                let _ = reply.send(());
            }
            Msg::Enabled(on) => self.set_enabled(on),
            Msg::OpenClip(p) => {
                self.open_clip = p;
                // A swap that waited for the player goes now.
                let open = self.open_clip.clone();
                for s in &mut self.swaps {
                    if open.as_deref().is_none_or(|o| !same_path(o, &s.job.path)) {
                        s.next_tick = self.ticks;
                    }
                }
                self.retry_swaps();
            }
            Msg::KnownGames(g) => self.env.set_known_games(g),
            Msg::Worker { generation, ev } => {
                if self
                    .run
                    .as_ref()
                    .is_some_and(|r| r.generation == generation)
                {
                    self.on_event(ev);
                } else if self
                    .export
                    .as_ref()
                    .is_some_and(|e| e.generation == generation)
                {
                    self.on_export_event(ev);
                }
            }
            Msg::Export(src) => self.start_export(src),
            Msg::CancelExport => {
                if let Some(e) = self.end_export(true) {
                    log::write("export cancelled");
                    self.shared.emit(JobEvent::Export(ExportEvent::Failed {
                        src: e.src,
                        message: EXPORT_CANCELLED.into(),
                    }));
                }
            }
        }
        self.publish();
    }

    fn set_state(&self, key: &str, state: Option<JobState>) {
        let changed = {
            let mut g = lock(&self.shared.states);
            let before = g.get(key).cloned();
            match &state {
                Some(s) => g.insert(key.to_owned(), s.clone()),
                None => g.remove(key),
            };
            before != state
        };
        if changed {
            self.shared.emit(JobEvent::Shrink {
                key: key.to_owned(),
                state,
            });
        }
    }

    fn publish(&mut self) {
        let state = self.run.as_ref().map(|r| match r.paused {
            Some(reason) => JobState::Paused { pct: r.pct, reason },
            None => JobState::Running { pct: r.pct },
        });
        let now = (self.run.is_some(), self.queue.len() as u32, state);
        if self.last_overall.as_ref() != Some(&now) {
            self.last_overall = Some(now.clone());
            self.shared.emit(JobEvent::Overall {
                active: now.0,
                queued: now.1,
                state: now.2,
            });
        }
    }

    fn known(&self, key: &str) -> bool {
        self.run.as_ref().is_some_and(|r| r.job.key == key)
            || self.queue.iter().any(|q| q.key == key)
            || self.swaps.iter().any(|s| s.job.key == key)
    }

    fn record(&mut self, job: &QJob, outcome: Outcome, attempts: u32) {
        let at = now_local(self.env.now());
        let totals = {
            let mut s = lock(&self.store);
            s.data.clips.insert(
                job.key.clone(),
                Entry {
                    size: job.size,
                    modified_ms: job.mtime_ms,
                    outcome,
                    attempts,
                    at,
                },
            );
            s.save();
            s.data.totals()
        };
        *lock(&self.shared.stats) = totals;
    }

    fn note_derived(&mut self, path: &Path) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let Some((size, mtime_ms)) = self.env.stamp(path) else {
            return;
        };
        let job = QJob {
            path: path.to_owned(),
            key: clip_key(name),
            name: name.to_owned(),
            size,
            mtime_ms,
            attempts: 0,
            rank: 0,
            frames: 0,
            duration_100ns: 0,
            audio_tracks: 0,
        };
        self.queue.retain(|q| q.key != job.key);
        self.record(&job, Outcome::Derived, 0);
    }

    /// Decides one offered clip; see the module notes and `size_policy::decide`.
    fn consider(&mut self, path: PathBuf, size: u64, mtime_ms: i64) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            return;
        };
        let key = clip_key(&name);
        if let Some(q) = self.queue.iter().find(|q| q.key == key) {
            if (q.size, q.mtime_ms) == (size, mtime_ms) {
                return;
            }
            // Changed since it was queued: decided again.
            self.queue.retain(|q| q.key != key);
            self.set_state(&key, None);
        }
        if self.known(&key) || self.seen.get(&key) == Some(&(size, mtime_ms)) {
            return;
        }
        self.young.retain(|y| clip_key_of(&y.0) != key);
        // Attributes first: opening a cloud placeholder downloads it.
        let Some(attrs) = self.env.attributes(&path) else {
            return;
        };
        let age_secs = (unix_ms(self.env.now()) - mtime_ms) / 1000;
        let mut c = Candidate {
            file_name: name.clone(),
            age_secs,
            duration_100ns: 0,
            codec: SourceCodec::Other,
            bit_depth: 8,
            fragmented: false,
            marked: false,
            derived: false,
            attempts: 0,
            cloud_only: is_cloud_only(attrs),
            before_backfill: local_of_ms(mtime_ms) < self.since,
        };
        let entry = lock(&self.store)
            .data
            .get_current(&key, size, mtime_ms)
            .cloned();
        if let Some(e) = &entry {
            match &e.outcome {
                Outcome::Failed { .. } => c.attempts = e.attempts,
                Outcome::Skipped { reason }
                    if SHRINK_BACKFILL && reason == skip_text(&Skip::BeforeBackfill) => {}
                Outcome::Derived => c.derived = true,
                _ => {
                    self.seen.insert(key, (size, mtime_ms));
                    return;
                }
            }
        }
        let mut job = QJob {
            path: path.clone(),
            key: key.clone(),
            name,
            size,
            mtime_ms,
            attempts: c.attempts,
            rank: 0,
            frames: 0,
            duration_100ns: 0,
            audio_tracks: 0,
        };
        let caps = self.env.caps();
        self.shared.hw_av1.store(
            if caps.hw_av1_decode { HW_YES } else { HW_NO },
            Ordering::SeqCst,
        );
        // The checks that need no file contents come first in `decide`; a skip there
        // never opens the file.
        if let Decision::Skip(s) = decide(&c, &caps) {
            match s {
                Skip::NotDejaVuClip
                | Skip::Export
                | Skip::CloudOnly
                | Skip::DerivedFromShrunk
                | Skip::BeforeBackfill
                | Skip::GaveUp
                | Skip::TooYoung => return self.skip(job, s),
                _ => {}
            }
        }
        match self.env.media(&path) {
            Ok(info) => {
                c.duration_100ns = info.duration_100ns;
                c.codec = SourceCodec::from_fourcc(info.codec);
                c.bit_depth = info.bit_depth;
                job.frames = info.frames;
                job.duration_100ns = info.duration_100ns;
                job.audio_tracks = info.audio_tracks;
            }
            Err(Mp4Error::Fragmented) => c.fragmented = true,
            Err(e) => {
                log::write(&format!("shrink: skipped {}: {e}", job.name));
                self.seen.insert(key, (size, mtime_ms));
                return;
            }
        }
        if let Some(m) = self.env.marker(&path) {
            if is_derived_marker(&m) {
                c.derived = true;
            } else {
                c.marked = true;
            }
        }
        match decide(&c, &caps) {
            Decision::Shrink => {
                self.set_state(&key, Some(JobState::Queued));
                self.queue.push(job);
            }
            Decision::Skip(s) => self.skip(job, s),
        }
    }

    fn skip(&mut self, job: QJob, s: Skip) {
        match s {
            // Changes by itself: looked at again later.
            Skip::TooYoung => self.young.push((job.path, job.size, job.mtime_ms)),
            Skip::CloudOnly => self.shared.cloud_skipped.store(true, Ordering::SeqCst),
            // Depends on this PC, not the file: kept for this run only.
            Skip::NoHardwareAv1Decode | Skip::NoAv1Decoder | Skip::GaveUp => {
                self.seen.insert(job.key, (job.size, job.mtime_ms));
            }
            // Already recorded as such.
            Skip::DerivedFromShrunk => {
                self.seen.insert(job.key, (job.size, job.mtime_ms));
            }
            s => {
                let attempts = job.attempts;
                self.record(
                    &job,
                    Outcome::Skipped {
                        reason: skip_text(&s).into(),
                    },
                    attempts,
                );
                self.seen.insert(job.key, (job.size, job.mtime_ms));
            }
        }
    }

    /// The next job: lowest rank, then newest.
    fn next_index(&self) -> Option<usize> {
        self.queue
            .iter()
            .enumerate()
            .min_by_key(|(_, q)| (q.rank, Reverse(q.mtime_ms)))
            .map(|(i, _)| i)
    }

    fn tick(&mut self) {
        self.ticks += 1;
        self.retry_swaps();
        self.check_young();
        if !self.enabled() || self.down() {
            self.publish();
            return;
        }
        if self.run.is_none() && self.queue.is_empty() {
            // Nothing to do: the next job waits the full start hold again.
            self.gate = IdleGate::new();
            self.publish();
            return;
        }
        if self.export.is_some() {
            // Export suspends shrink: the gate waits until it is done.
            self.publish();
            return;
        }
        let gate = if self.env.idle_forced() {
            Gate::Run
        } else {
            let s = self.env.sample();
            self.gate.tick(&s)
        };
        if let Some(r) = &mut self.run {
            let key = r.job.key.clone();
            match gate {
                Gate::Pause(reason) if r.paused.is_none() => {
                    if let Err(e) = r.worker.suspend() {
                        log::write(&format!("shrink: pause failed ({e})"));
                    }
                    r.paused = Some(reason);
                    let pct = r.pct;
                    log::write(&format!("shrink paused: {reason}"));
                    self.set_state(&key, Some(JobState::Paused { pct, reason }));
                }
                Gate::Run if r.paused.is_some() => {
                    if let Err(e) = r.worker.resume() {
                        log::write(&format!("shrink: resume failed ({e})"));
                    }
                    r.paused = None;
                    let pct = r.pct;
                    log::write("shrink resumed");
                    self.set_state(&key, Some(JobState::Running { pct }));
                }
                _ => {}
            }
        } else if gate == Gate::Run {
            self.start_next();
        } else if let Some(i) = self.next_index() {
            let key = self.queue[i].key.clone();
            self.set_state(&key, Some(JobState::Waiting(WAIT_IDLE)));
        }
        self.publish();
    }

    fn check_young(&mut self) {
        if self.young.is_empty() || !self.ticks.is_multiple_of(30) {
            return;
        }
        let now = unix_ms(self.env.now());
        let (ready, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.young)
            .into_iter()
            .partition(|y| now - y.2 >= SHRINK_MIN_AGE_SECS * 1000);
        self.young = wait;
        for (p, s, m) in ready {
            self.consider(p, s, m);
        }
    }

    fn start_next(&mut self) {
        while let Some(i) = self.next_index() {
            let job = self.queue[i].clone();
            if self.env.stamp(&job.path) != Some((job.size, job.mtime_ms)) {
                // Gone or changed: a later scan offers it again if it is still there.
                self.queue.remove(i);
                self.set_state(&job.key, None);
                continue;
            }
            let dir = job.path.parent().unwrap_or(Path::new(".")).to_owned();
            let reserve = self.env.reserve(&dir);
            let audio_samples =
                (job.duration_100ns.max(0) as u64 * 48_000 / 10_000_000) / 1024 + 16;
            let moov = moov_upper_bound(
                job.frames as u64 + 16,
                &vec![audio_samples; job.audio_tracks as usize],
                256,
            );
            let need = (job.size as f64 * (1.0 - SHRINK_MIN_SAVING)) as u64 + moov + reserve;
            let free = self.env.free_space(&dir).unwrap_or(0);
            if free < need {
                if !self.logged_disk {
                    self.logged_disk = true;
                    log::write(&format!(
                        "shrink: waiting for disk space ({} MB free, {} MB needed)",
                        free >> 20,
                        need >> 20
                    ));
                }
                self.set_state(&job.key, Some(JobState::Waiting(WAIT_DISK)));
                return;
            }
            self.logged_disk = false;
            self.queue.remove(i);
            self.spawn(job, reserve);
            return;
        }
    }

    fn spawn(&mut self, job: QJob, reserve: u64) {
        let part = shrink_part_path(&job.path);
        self.env.remove(&part);
        let threads =
            encode_threads(std::thread::available_parallelism().map_or(2, |n| n.get() as u32));
        let req = Request::Shrink {
            src: job.path.clone(),
            part: part.clone(),
            threads,
            min_free_bytes: reserve,
        };
        self.generation += 1;
        let generation = self.generation;
        let tx = self.tx.clone();
        let on_event = Box::new(move |ev| {
            let _ = tx.send(Msg::Worker { generation, ev });
        });
        match self.env.spawn(&req, Priority::Idle, on_event) {
            Ok(worker) => {
                *lock(&self.shared.current) = Some(Current {
                    path: job.path.clone(),
                    worker: worker.clone(),
                });
                // `shutdown` sets `down` before it takes `current`: either it saw this
                // worker, or this sees `down`.
                if self.down() {
                    worker.kill();
                    lock(&self.shared.current).take();
                    return;
                }
                self.env.set_worker_pid(Some(worker.pid()));
                self.set_state(&job.key, Some(JobState::Running { pct: 0 }));
                self.run = Some(Run {
                    job,
                    generation,
                    worker,
                    part,
                    pct: 0,
                    paused: None,
                    started: Instant::now(),
                });
            }
            Err(e) => {
                log::write(&format!("shrink: worker not started ({e})"));
                self.failed(job, &e);
            }
        }
    }

    /// Ends the run, taking it out of `current`. `kill` for the stops the service makes
    /// itself (forget, off, exit); a worker that sent its final event exits by itself.
    fn end_run(&mut self, kill: bool) -> Option<Run> {
        let r = self.run.take()?;
        {
            let mut g = lock(&self.shared.current);
            if g.as_ref()
                .is_some_and(|c| Arc::ptr_eq(&c.worker, &r.worker))
            {
                g.take();
            }
        }
        if kill {
            r.worker.kill();
        }
        self.env.set_worker_pid(None);
        Some(r)
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Started { pid, .. } => self.env.set_worker_pid(Some(pid)),
            Event::Progress { phase, done, total } => {
                let pct = percent(phase, done, total);
                if let Some(r) = &mut self.run
                    && r.pct != pct
                {
                    r.pct = pct;
                    let key = r.job.key.clone();
                    let state = match r.paused {
                        Some(reason) => JobState::Paused { pct, reason },
                        None => JobState::Running { pct },
                    };
                    self.set_state(&key, Some(state));
                }
            }
            Event::Log { msg } => log::write(&format!("shrink worker: {msg}")),
            Event::Shrunk { verdict, crf } => {
                let Some(r) = self.end_run(false) else { return };
                self.shrunk(r, verdict.vmaf_min, crf);
            }
            Event::Rejected { reason, .. } => {
                let Some(r) = self.end_run(false) else { return };
                self.env.remove(&r.part);
                log::write(&format!("shrink: kept {}: {reason}", r.job.name));
                let attempts = r.job.attempts + 1;
                self.record(&r.job, Outcome::Rejected { reason }, attempts);
                self.set_state(&r.job.key, None);
            }
            Event::Failed { reason } => {
                let Some(r) = self.end_run(false) else { return };
                self.env.remove(&r.part);
                if reason == WAIT_DISK {
                    // Not an attempt: the job waits for room.
                    log::write(&format!("shrink: stopped {}: {reason}", r.job.name));
                    self.set_state(&r.job.key, Some(JobState::Waiting(WAIT_DISK)));
                    self.queue.push(r.job);
                } else {
                    self.failed(r.job, &reason);
                }
            }
            Event::Exported { .. } => {}
        }
    }

    /// An attempt that failed: counted, and the job goes behind the others until
    /// `SHRINK_MAX_ATTEMPTS` ends it.
    fn failed(&mut self, mut job: QJob, reason: &str) {
        job.attempts += 1;
        log::write(&format!("shrink: kept {}: {reason}", job.name));
        let attempts = job.attempts;
        self.record(
            &job,
            Outcome::Failed {
                reason: reason.to_owned(),
            },
            attempts,
        );
        if job.attempts < SHRINK_MAX_ATTEMPTS {
            job.rank = self
                .queue
                .iter()
                .map(|q| q.rank)
                .max()
                .unwrap_or(0)
                .max(job.rank)
                + 1;
            self.set_state(&job.key, Some(JobState::Queued));
            self.queue.push(job);
        } else {
            self.set_state(&job.key, None);
        }
    }

    fn shrunk(&mut self, r: Run, vmaf_min: f64, crf: u8) {
        // The cheap parent-side guard: the part reads as an MP4 and saves enough.
        let to = self.env.stamp(&r.part).map_or(0, |s| s.0);
        let readable = self.env.media(&r.part).is_ok_and(|i| i.duration_100ns > 0);
        if !readable || to == 0 || !worthwhile(r.job.size, to) {
            self.env.remove(&r.part);
            self.failed(r.job, "the re-encoded file did not check out");
            return;
        }
        self.swaps.push(PendingSwap {
            job: r.job,
            part: r.part,
            to,
            vmaf_min,
            crf,
            secs: r.started.elapsed().as_secs(),
            first_tick: self.ticks,
            next_tick: self.ticks,
        });
        self.retry_swaps();
    }

    fn retry_swaps(&mut self) {
        if self.swaps.is_empty() || !self.enabled() || self.down() {
            return;
        }
        let (due, wait): (Vec<_>, Vec<_>) = std::mem::take(&mut self.swaps)
            .into_iter()
            .partition(|s| s.next_tick <= self.ticks);
        self.swaps = wait;
        for mut s in due {
            let open = self
                .open_clip
                .as_deref()
                .is_some_and(|o| same_path(o, &s.job.path));
            let result = if open {
                Err(IN_USE.to_owned())
            } else {
                let store = self.store.clone();
                self.env.swap(&s.job.path, &s.part, &store)
            };
            match result {
                Ok(()) => self.replaced(s),
                Err(e) if e == IN_USE => {
                    if self.ticks.saturating_sub(s.first_tick) >= SWAP_GIVE_UP_TICKS {
                        log::write(&format!(
                            "shrink: {} stayed in use for an hour; trying again later",
                            s.job.name
                        ));
                        self.env.remove(&s.part);
                        self.set_state(&s.job.key, Some(JobState::Queued));
                        self.queue.push(s.job);
                    } else {
                        s.next_tick = self.ticks + SWAP_RETRY_TICKS;
                        self.swaps.push(s);
                    }
                }
                Err(e) => {
                    self.env.remove(&s.part);
                    self.failed(s.job, &e);
                }
            }
        }
    }

    fn replaced(&mut self, s: PendingSwap) {
        let from = s.job.size;
        let attempts = s.job.attempts;
        self.record(
            &s.job,
            Outcome::Shrunk {
                from_bytes: from,
                to_bytes: s.to,
                vmaf_min: s.vmaf_min,
                crf: s.crf,
            },
            attempts,
        );
        self.env.replaced(&s.job.path);
        let pct = if from > 0 {
            (from.saturating_sub(s.to)) as f64 * 100.0 / from as f64
        } else {
            0.0
        };
        log::write(&format!(
            "shrink: {} {from} -> {} ({pct:.0}% smaller, VMAF {:.1}, CRF {}, {} s)",
            s.job.name, s.to, s.vmaf_min, s.crf, s.secs
        ));
        self.set_state(&s.job.key, None);
        self.shared.emit(JobEvent::Replaced {
            path: s.job.path,
            from,
            to: s.to,
        });
    }

    fn forget(&mut self, path: &Path) {
        if self
            .export
            .as_ref()
            .is_some_and(|e| same_path(&e.src, path))
            && let Some(e) = self.end_export(true)
        {
            self.shared.emit(JobEvent::Export(ExportEvent::Failed {
                src: e.src,
                message: EXPORT_DELETED.into(),
            }));
        }
        if self
            .run
            .as_ref()
            .is_some_and(|r| same_path(&r.job.path, path))
            && let Some(r) = self.end_run(true)
        {
            self.env.remove(&r.part);
        }
        let mut keys: Vec<String> = Vec::new();
        self.queue.retain(|q| {
            let hit = same_path(&q.path, path);
            if hit {
                keys.push(q.key.clone());
            }
            !hit
        });
        let (gone, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.swaps)
            .into_iter()
            .partition(|s| same_path(&s.job.path, path));
        self.swaps = keep;
        for s in gone {
            self.env.remove(&s.part);
            keys.push(s.job.key);
        }
        self.young.retain(|y| !same_path(&y.0, path));
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            keys.push(clip_key(name));
        }
        for k in keys {
            self.set_state(&k, None);
        }
    }

    fn set_enabled(&mut self, on: bool) {
        if self.prefs.shrink_clips == on {
            return;
        }
        self.prefs.shrink_clips = on;
        self.save_prefs();
        log::write(if on {
            "shrink: turned on"
        } else {
            "shrink: turned off"
        });
        if on {
            return;
        }
        if let Some(r) = self.end_run(true) {
            self.env.remove(&r.part);
            self.set_state(&r.job.key, Some(JobState::Queued));
            self.queue.push(r.job);
        }
        for s in std::mem::take(&mut self.swaps) {
            self.env.remove(&s.part);
            self.set_state(&s.job.key, Some(JobState::Queued));
            self.queue.push(s.job);
        }
    }
}

impl Core {
    fn export_failed(&self, src: PathBuf, message: String) {
        log::write(&format!("export failed: {message}"));
        self.shared
            .emit(JobEvent::Export(ExportEvent::Failed { src, message }));
    }

    fn start_export(&mut self, src: PathBuf) {
        if self.export.is_some() {
            self.shared.emit(JobEvent::Export(ExportEvent::Failed {
                src,
                message: EXPORT_BUSY.into(),
            }));
            return;
        }
        match self.env.export_plan(&src) {
            Ok(_) => {}
            Err(ExportRefusal::TooLong { max_secs }) => {
                log::write(&format!(
                    "export refused: {} is too long (at most {max_secs} s fit)",
                    file_text(&src)
                ));
                self.shared
                    .emit(JobEvent::Export(ExportEvent::Refused { src, max_secs }));
                return;
            }
            Err(e) => return self.export_failed(src, e.text()),
        }
        // The recorder's room on the volume comes first, as for a shrink.
        let dir = src.parent().unwrap_or(Path::new(".")).to_owned();
        let need = EXPORT_FREE_BYTES + self.env.reserve(&dir);
        let free = self.env.free_space(&dir).unwrap_or(0);
        if free < need {
            return self.export_failed(src, EXPORT_NO_ROOM.into());
        }
        let part = self.env.export_part(&src);
        self.env.remove(&part);
        let threads =
            encode_threads(std::thread::available_parallelism().map_or(2, |n| n.get() as u32));
        let req = Request::Export {
            src: src.clone(),
            part: part.clone(),
            threads,
        };
        self.generation += 1;
        let generation = self.generation;
        let tx = self.tx.clone();
        let on_event = Box::new(move |ev| {
            let _ = tx.send(Msg::Worker { generation, ev });
        });
        match self.env.spawn(&req, Priority::BelowNormal, on_event) {
            Ok(worker) => {
                *lock(&self.shared.export) = Some(worker.clone());
                // As in `spawn`: either `shutdown` saw this worker, or this sees `down`.
                if self.down() {
                    worker.kill();
                    lock(&self.shared.export).take();
                    return;
                }
                self.export = Some(ExportRun {
                    src: src.clone(),
                    part,
                    generation,
                    worker,
                    pct: 0,
                });
                self.pause_for_export();
                self.shared
                    .emit(JobEvent::Export(ExportEvent::Started { src }));
            }
            Err(e) => self.export_failed(src, format!("The export didn't start ({e}).")),
        }
    }

    /// A running shrink is suspended while the export runs.
    fn pause_for_export(&mut self) {
        let Some(r) = &mut self.run else { return };
        if r.paused.is_none()
            && let Err(e) = r.worker.suspend()
        {
            log::write(&format!("shrink: pause failed ({e})"));
        }
        r.paused = Some(PAUSE_EXPORT);
        let (key, pct) = (r.job.key.clone(), r.pct);
        log::write(&format!("shrink paused: {PAUSE_EXPORT}"));
        self.set_state(
            &key,
            Some(JobState::Paused {
                pct,
                reason: PAUSE_EXPORT,
            }),
        );
    }

    /// The shrink the export suspended goes on; the idle gate decides again next tick.
    fn resume_after_export(&mut self) {
        let Some(r) = &mut self.run else { return };
        if r.paused != Some(PAUSE_EXPORT) {
            return;
        }
        if let Err(e) = r.worker.resume() {
            log::write(&format!("shrink: resume failed ({e})"));
        }
        r.paused = None;
        let (key, pct) = (r.job.key.clone(), r.pct);
        log::write("shrink resumed");
        self.set_state(&key, Some(JobState::Running { pct }));
    }

    /// Ends the export and lets the shrink go on. `kill` (cancel, delete) also kills the
    /// worker and deletes the part.
    fn end_export(&mut self, kill: bool) -> Option<ExportRun> {
        let e = self.export.take()?;
        {
            let mut g = lock(&self.shared.export);
            if g.as_ref().is_some_and(|w| Arc::ptr_eq(w, &e.worker)) {
                g.take();
            }
        }
        if kill {
            e.worker.kill();
            self.env.remove(&e.part);
        }
        self.resume_after_export();
        Some(e)
    }

    fn on_export_event(&mut self, ev: Event) {
        match ev {
            Event::Progress { done, total, .. } => {
                let pct = (u64::from(done) * 100 / u64::from(total.max(1))).min(99) as u8;
                if let Some(e) = &mut self.export
                    && e.pct != pct
                {
                    e.pct = pct;
                    let src = e.src.clone();
                    self.shared
                        .emit(JobEvent::Export(ExportEvent::Progress { src, pct }));
                }
            }
            Event::Log { msg } => log::write(&format!("export worker: {msg}")),
            Event::Exported {
                bytes,
                width,
                height,
                fps,
                vmaf_mean,
                attempts,
                ..
            } => {
                let Some(e) = self.end_export(false) else {
                    return;
                };
                // The cheap parent-side guard: the part is there and fits.
                let size = self.env.stamp(&e.part).map(|s| s.0);
                if size.is_none_or(|s| s == 0 || s > EXPORT_TARGET_BYTES) {
                    self.env.remove(&e.part);
                    return self.export_failed(e.src, "The export did not check out.".into());
                }
                match self.env.place(&e.src, &e.part) {
                    Ok(out) => {
                        // In the library before the window hears it is done.
                        self.env.exported(&e.src, &out);
                        let score =
                            vmaf_mean.map_or_else(|| "n/a".to_owned(), |m| format!("{m:.1}"));
                        log::write(&format!(
                            "export: {} -> {} {bytes} bytes, {width}x{height}@{fps}, \
                             {attempts} attempt(s), VMAF {score}",
                            file_text(&e.src),
                            file_text(&out)
                        ));
                        self.shared.emit(JobEvent::Export(ExportEvent::Done {
                            src: e.src,
                            out,
                            bytes,
                            rough: vmaf_mean.is_some_and(|m| m < EXPORT_WATCHABLE_VMAF),
                        }));
                    }
                    Err(err) => {
                        self.env.remove(&e.part);
                        self.export_failed(e.src, err);
                    }
                }
            }
            Event::Failed { reason } => {
                let Some(e) = self.end_export(false) else {
                    return;
                };
                self.env.remove(&e.part);
                self.export_failed(e.src, reason);
            }
            Event::Started { .. } | Event::Shrunk { .. } | Event::Rejected { .. } => {}
        }
    }
}

fn file_text(p: &Path) -> String {
    p.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

fn clip_key_of(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(clip_key)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// The live environment
// ---------------------------------------------------------------------------------------

/// `DEJAVU_TEST_IDLE=always` (test hooks only): the idle gate always says Run.
fn test_idle_always() -> bool {
    crate::ui::test_hooks_enabled()
        && std::env::var_os("DEJAVU_TEST_IDLE").is_some_and(|v| v == "always")
}

/// `DEJAVU_TEST_RECYCLE_DIR=<dir>` (test hooks only): replaced originals move there
/// instead of the Recycle Bin.
fn test_recycle_dir() -> Option<PathBuf> {
    if !crate::ui::test_hooks_enabled() {
        return None;
    }
    std::env::var_os("DEJAVU_TEST_RECYCLE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The `DejaVu jobs recycle` STA, started on first use.
#[derive(Default)]
struct Recycler {
    ops: Mutex<Option<FileOps>>,
}

impl Recycler {
    fn recycle(&self, p: &Path) -> Result<(), String> {
        if let Some(dir) = test_recycle_dir() {
            let name = p.file_name().ok_or("no file name")?;
            return fs::rename(p, dir.join(name)).map_err(|e| e.to_string());
        }
        let op: FileOpFn = Arc::new(|path, _| shellops::recycle(path));
        let mut ops = lock(&self.ops);
        let r = library::run_on_sta(
            &mut ops,
            "DejaVu jobs recycle",
            p,
            false,
            op,
            RECYCLE_DEADLINE,
        );
        r.map_err(|e| match e {
            RecycleError::NoRecycleBin(m) | RecycleError::Failed(m) => m,
        })
    }
}

/// The app's `Journal`: `recycle_pending` in `shrink.json`, saved at once.
struct AppJournal<'a> {
    store: &'a SharedStore,
    recycler: &'a Recycler,
}

impl Journal for AppJournal<'_> {
    fn add_pending(&self, original: &Path) {
        let mut s = lock(self.store);
        let p = original.to_string_lossy().into_owned();
        if !s.data.recycle_pending.contains(&p) {
            s.data.recycle_pending.push(p);
        }
        s.save();
    }

    fn clear_pending(&self, original: &Path) {
        let mut s = lock(self.store);
        let p = original.to_string_lossy();
        s.data.recycle_pending.retain(|x| *x != p);
        s.save();
    }

    fn pending(&self) -> Vec<PathBuf> {
        lock(self.store)
            .data
            .recycle_pending
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    fn recycle(&self, p: &Path) -> Result<(), String> {
        self.recycler.recycle(p)
    }
}

struct LiveEnv {
    exe: PathBuf,
    caps: Option<Caps>,
    sensors: Option<IdleSensors>,
    exclude: Arc<Mutex<Vec<u32>>>,
    known_games: Arc<RwLock<HashSet<String>>>,
    recycler: Recycler,
    idle_forced: bool,
}

impl LiveEnv {
    fn new(exe: PathBuf) -> LiveEnv {
        LiveEnv {
            exe,
            caps: None,
            sensors: None,
            exclude: Arc::new(Mutex::new(vec![std::process::id()])),
            known_games: Arc::default(),
            recycler: Recycler::default(),
            idle_forced: test_idle_always(),
        }
    }
}

fn volume_root(dir: &Path) -> Option<String> {
    shellops::disk_space(dir).map(|d| d.root.to_lowercase())
}

impl Env for LiveEnv {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn attributes(&self, p: &Path) -> Option<u32> {
        use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
        let a = unsafe { GetFileAttributesW(&windows::core::HSTRING::from(p)) };
        (a != INVALID_FILE_ATTRIBUTES).then_some(a)
    }

    fn stamp(&self, p: &Path) -> Option<(u64, i64)> {
        let m = fs::metadata(p).ok()?;
        m.is_file()
            .then(|| (m.len(), m.modified().map_or(0, unix_ms)))
    }

    fn media(&self, p: &Path) -> Result<MediaInfo, Mp4Error> {
        mp4::read_info_path(p, Detail::Summary)
    }

    fn marker(&self, p: &Path) -> Option<String> {
        mp4::read_marker_path(p)
    }

    fn caps(&mut self) -> Caps {
        *self.caps.get_or_insert_with(|| Caps {
            hw_av1_decode: dejavu_win::mf::hardware_av1_decode(),
            av1_decode_any: dejavu_win::mf::av1_decode_any(),
        })
    }

    fn free_space(&self, dir: &Path) -> Option<u64> {
        shellops::disk_space(dir).map(|d| d.free)
    }

    fn reserve(&self, dir: &Path) -> u64 {
        let clip = volume_root(dir);
        let buffer = volume_root(&dejavu_win::paths::buffer_dir());
        if clip.is_none() || clip != buffer {
            return RESERVE_BASE;
        }
        // The buffer at the current settings, plus an emergency clip of that size.
        let buffer_bytes = crate::ui::link().map_or(0, |l| {
            let c = l.config();
            u64::from(dejavu_core::capture_math::bitrate_for(c.quality_value())) / 8
                * u64::from(c.buffer_minutes)
                * 60
        });
        RESERVE_BASE + buffer_bytes * 2
    }

    fn idle_forced(&self) -> bool {
        self.idle_forced
    }

    fn sample(&mut self) -> Sample {
        let (exclude, games) = (self.exclude.clone(), self.known_games.clone());
        self.sensors
            .get_or_insert_with(|| IdleSensors::new(exclude, games))
            .sample()
    }

    fn set_known_games(&mut self, games: HashSet<String>) {
        *self
            .known_games
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = games;
    }

    fn set_worker_pid(&mut self, pid: Option<u32>) {
        let mut g = lock(&self.exclude);
        g.truncate(1);
        g.extend(pid);
    }

    fn spawn(
        &mut self,
        req: &Request,
        priority: Priority,
        on_event: Box<dyn Fn(Event) + Send>,
    ) -> Result<Arc<dyn Running>, String> {
        WorkerHandle::spawn(&self.exe, &["--media-worker"], priority, req, on_event)
            .map(|w| Arc::new(w) as Arc<dyn Running>)
    }

    fn export_plan(&self, src: &Path) -> Result<(Rung, Budget), ExportRefusal> {
        export::plan(src)
    }

    fn export_part(&self, src: &Path) -> PathBuf {
        export::paths_for(src).1
    }

    fn place(&self, src: &Path, part: &Path) -> Result<PathBuf, String> {
        export::place(src, part)
    }

    fn exported(&self, src: &Path, out: &Path) {
        if let Some(lib) = library::global() {
            lib.note_exported(src.to_owned(), out.to_owned());
        }
    }

    fn swap(&mut self, clip: &Path, part: &Path, store: &SharedStore) -> Result<(), String> {
        let journal = AppJournal {
            store,
            recycler: &self.recycler,
        };
        swap::replace_verified(clip, part, &journal)
    }

    fn recover(&mut self, root: &Path, store: &SharedStore) {
        let journal = AppJournal {
            store,
            recycler: &self.recycler,
        };
        swap::recover_backups(root, &journal);
    }

    fn remove(&self, p: &Path) {
        let _ = fs::remove_file(p);
    }

    fn replaced(&self, clip: &Path) {
        if let Some(lib) = library::global() {
            lib.note_replaced(clip.to_owned());
        }
    }
}

#[cfg(test)]
mod tests;
