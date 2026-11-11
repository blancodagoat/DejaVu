//! Per-app audio: the session watcher (stage 4b, P6).
//!
//! One MTA worker holds `IAudioSessionManager2` on every active render endpoint, an
//! `IAudioSessionNotification` per manager, an `IAudioSessionEvents` per session and one
//! `IMMNotificationClient` for endpoint changes. It keeps an `AppsSnapshot` that the tray,
//! the window and segment start read as a clone of an `Arc`, so nobody enumerates
//! sessions on the UI thread, the hotkey thread or the save path.
//!
//! - Every COM callback only posts a message to the worker: no lock, no activation, no
//!   snapshot. Its body runs under `panic::contained` (a panic in an `extern "system"`
//!   callback would abort the always-on process) and a send error is ignored. The one
//!   lock a callback can reach is the log gate, on the panic path only.
//! - Every registration is undone on the worker thread before its receiver drops.
//! - Rebuilds follow `audio_route::Coalescer`; the snapshot is swapped under a leaf
//!   `RwLock<Arc<_>>` that is held for the swap alone.
//! - Each session's tree root keeps a `PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`
//!   handle; a root whose handle is signalled is dropped and reported by `root_exited`.
//!   Each held session keeps the same kind of handle on its own pid and is released as
//!   soon as that handle is signalled, so a reused pid never renames an old session.
//! - It heals itself: a session that could not be held is looked for again by one
//!   re-enumeration of its endpoint (`HOLD_RETRY`), and an endpoint whose manager went
//!   invalid (the audio service restarted, the device was removed or reformatted) is
//!   dropped and opened again (`OPEN_RETRY`).
//!
//! The snapshot carries no process rows: route planning takes a fresh
//! `native::process_rows()` (a new process posts no session event).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dejavu_core::apps::{self, SYSTEM_SOUNDS_KEY};
use dejavu_core::audio_route::{Coalescer, SessionRow};
use dejavu_core::{log, procs, tracks};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AudioSessionDisconnectReason,
    AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired,
    AudioSessionStateInactive, DEVICE_STATE, DEVICE_STATE_ACTIVE, DisconnectReasonDeviceRemoval,
    DisconnectReasonFormatChanged, DisconnectReasonServerShutdown, EDataFlow, ERole,
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents, IAudioSessionEvents_Impl,
    IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR, PWSTR, Ref, Result, implement};

use crate::com;

/// How long `stop` waits for the worker (the audio pump's `PUMP_JOIN`).
const STOP_JOIN: Duration = Duration::from_secs(2);
/// Peaks, session states and root handles are read this often between rebuilds.
pub(crate) const REFRESH_EVERY: Duration = Duration::from_millis(500);
/// Roots remembered as exited after their handle was closed.
const EXITED_KEEP: usize = 512;
/// Thread ids kept by the test recorders.
const RECORD_CAP: usize = 4096;
/// A session that could not be held is looked for again by one re-enumeration of its
/// endpoint this long after the failure, then at doubled waits up to the second value.
/// The waits are long because every `GetSessionEnumerator` call keeps native memory.
const HOLD_RETRY: (Duration, Duration) = (Duration::from_secs(30), Duration::from_secs(960));
/// An endpoint that could not be opened, or was dropped because its manager went
/// invalid, is opened again this long after, then at doubled waits up to the second value.
const OPEN_RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(60));

/// One retry at a time with a doubling wait. The clock is passed in.
#[derive(Debug, Clone)]
struct Retry {
    first: Duration,
    cap: Duration,
    wait: Duration,
    at: Option<Instant>,
    last_failure: Option<Instant>,
}

impl Retry {
    fn new((first, cap): (Duration, Duration)) -> Retry {
        Retry {
            first,
            cap,
            wait: first,
            at: None,
            last_failure: None,
        }
    }

    /// Something failed at `now`. Schedules a retry unless one is scheduled already (a
    /// second failure never postpones it). Failures more than two caps apart start
    /// again from the first wait.
    fn failed(&mut self, now: Instant) {
        if self
            .last_failure
            .is_some_and(|l| now.saturating_duration_since(l) > self.cap * 2)
        {
            self.wait = self.first;
        }
        self.last_failure = Some(now);
        if self.at.is_none() {
            self.at = Some(now + self.wait);
            self.wait = (self.wait * 2).min(self.cap);
        }
    }

    /// True once when the scheduled retry is due.
    fn due(&mut self, now: Instant) -> bool {
        if self.at.is_some_and(|t| now >= t) {
            self.at = None;
            true
        } else {
            false
        }
    }
}

/// What a session's disconnect asks of its endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heal {
    /// Only that session is released.
    No,
    /// The endpoint is dropped and opened again at the next rebuild: its sessions were
    /// all disconnected, but the audio service is running.
    Now,
    /// The endpoint is dropped and opened again after `OPEN_RETRY`: the audio service
    /// went away and needs time to come back.
    Later,
}

fn heal_for(reason: AudioSessionDisconnectReason) -> Heal {
    if reason == DisconnectReasonServerShutdown {
        Heal::Later
    } else if reason == DisconnectReasonDeviceRemoval || reason == DisconnectReasonFormatChanged {
        Heal::Now
    } else {
        Heal::No
    }
}

/// True when a failed `GetState` means the session's manager is dead, not the session.
fn manager_is_dead(code: HRESULT) -> bool {
    code == AUDCLNT_E_SERVICE_NOT_RUNNING || code == AUDCLNT_E_DEVICE_INVALIDATED
}

/// What the watcher last saw. `peaks` and `titles` are keyed by app key.
#[derive(Debug, Clone)]
pub struct AppsSnapshot {
    pub taken: Instant,
    pub sessions: Vec<SessionRow>,
    /// The endpoints whose session list is whole here: opened, no session waiting to be
    /// held again, and every held session's owner known. A device that is not listed
    /// has no table a keep-out check may trust (it fails closed).
    pub watched: Vec<String>,
    pub peaks: BTreeMap<String, f32>,
    pub titles: BTreeMap<String, String>,
}

impl Default for AppsSnapshot {
    fn default() -> Self {
        AppsSnapshot {
            taken: Instant::now(),
            sessions: Vec::new(),
            watched: Vec::new(),
            peaks: BTreeMap::new(),
            titles: BTreeMap::new(),
        }
    }
}

type Listener = Arc<dyn Fn() + Send + Sync>;

/// A process handle opened for `SYNCHRONIZE` and limited queries, closed on drop.
struct ProcHandle(HANDLE);

// SAFETY: a process handle is a kernel object reference, usable from any thread.
unsafe impl Send for ProcHandle {}

impl ProcHandle {
    fn open(pid: u32) -> Option<ProcHandle> {
        let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        unsafe { OpenProcess(access, false, pid) }
            .ok()
            .map(ProcHandle)
    }

    /// True once the process has exited (a zero wait, never blocks).
    fn signalled(&self) -> bool {
        let r = unsafe { WaitForSingleObject(self.0, 0) };
        r == WAIT_OBJECT_0
    }
}

impl Drop for ProcHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[derive(Default)]
struct Roots {
    open: BTreeMap<u32, ProcHandle>,
    exited: VecDeque<u32>,
}

impl Roots {
    fn mark_exited(&mut self, root: u32) {
        self.open.remove(&root);
        if !self.exited.contains(&root) {
            if self.exited.len() >= EXITED_KEEP {
                self.exited.pop_front();
            }
            self.exited.push_back(root);
        }
    }

    /// Moves every signalled handle to `exited`.
    fn sweep(&mut self) {
        let gone: Vec<u32> = self
            .open
            .iter()
            .filter(|(_, h)| h.signalled())
            .map(|(r, _)| *r)
            .collect();
        for r in gone {
            self.mark_exited(r);
        }
    }
}

/// State shared between the watcher handle and its worker. Every lock here is a leaf.
struct Shared {
    snap: RwLock<Arc<AppsSnapshot>>,
    /// Set by the worker's first publish: until then `snap` is the empty placeholder.
    published: AtomicBool,
    listeners: Mutex<Vec<Listener>>,
    roots: Mutex<Roots>,
}

/// Which opening of which endpoint a callback object belongs to. An endpoint that is
/// dropped and opened again gets a new `opening`, so a late message from the old
/// manager's objects never touches the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    endpoint: String,
    opening: u64,
}

enum Msg {
    /// A session was created on an endpoint.
    Created(Origin, com::MtaSend<IAudioSessionControl>),
    /// A session changed state.
    Changed,
    /// An endpoint was added, became active or became the default.
    Endpoints,
    /// An endpoint (by id) left the active state or was removed.
    EndpointDown(String),
    /// A session (by instance identifier) expired (`None`) or disconnected (its reason).
    Gone(Origin, String, Option<AudioSessionDisconnectReason>),
    Stop,
}

struct Post {
    msg: Msg,
    /// The posting thread while the test recorder runs, else 0.
    thread: u32,
}

// ---------------------------------------------------------------- test hooks

static DELAY_WORKER_MS: AtomicU64 = AtomicU64::new(0);
static HOLD_WRITE_MS: AtomicU64 = AtomicU64::new(0);
static PANIC_IN_CALLBACK: AtomicBool = AtomicBool::new(false);
static RECORD: AtomicBool = AtomicBool::new(false);
static ENDPOINTS_OPENED: AtomicU64 = AtomicU64::new(0);
static CALLBACK_THREADS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static ACTIVATION_THREADS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The worker sleeps `d` once, at the next message it handles, before any work.
#[doc(hidden)]
pub fn delay_worker_for_test(d: Duration) {
    DELAY_WORKER_MS.store(d.as_millis() as u64, Ordering::SeqCst);
}

/// The next rebuild sleeps `d` once, after its snapshot is built and right before the
/// swap: the write lock is still taken for the swap alone.
#[doc(hidden)]
pub fn hold_snapshot_write_for_test(d: Duration) {
    HOLD_WRITE_MS.store(d.as_millis() as u64, Ordering::SeqCst);
}

/// Every session callback panics (inside its `panic::contained`) while on.
#[doc(hidden)]
pub fn panic_in_callback_for_test(on: bool) {
    PANIC_IN_CALLBACK.store(on, Ordering::SeqCst);
}

/// How many times any watcher in this process has opened an endpoint's manager.
#[doc(hidden)]
pub fn endpoints_opened_for_test() -> u64 {
    ENDPOINTS_OPENED.load(Ordering::SeqCst)
}

/// Starts (clearing) or stops recording the threads that run callbacks and activations.
#[doc(hidden)]
pub fn record_threads_for_test(on: bool) {
    if on {
        com::lock(&CALLBACK_THREADS).clear();
        com::lock(&ACTIVATION_THREADS).clear();
    }
    RECORD.store(on, Ordering::SeqCst);
}

/// Distinct threads that ran a session or endpoint callback while recording.
#[doc(hidden)]
pub fn callback_threads_for_test() -> Vec<u32> {
    com::lock(&CALLBACK_THREADS).clone()
}

/// Distinct threads that activated an audio interface (a session manager, a client or a
/// process-loopback capture) while recording.
#[doc(hidden)]
pub fn activation_threads_for_test() -> Vec<u32> {
    com::lock(&ACTIVATION_THREADS).clone()
}

fn record_thread(list: &Mutex<Vec<u32>>, thread: u32) {
    let mut l = com::lock(list);
    if !l.contains(&thread) && l.len() < RECORD_CAP {
        l.push(thread);
    }
}

/// Called by every audio activation (`audio.rs` and the watcher's session managers).
pub(crate) fn note_activation() {
    if RECORD.load(Ordering::SeqCst) {
        record_thread(&ACTIVATION_THREADS, unsafe { GetCurrentThreadId() });
    }
}

fn take_ms(hook: &AtomicU64) {
    let ms = hook.swap(0, Ordering::SeqCst);
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

// ---------------------------------------------------------------- callbacks

/// The whole of every callback: post `msg` and return. A send error (the worker is gone)
/// is ignored.
fn post(tx: &Sender<Post>, msg: impl FnOnce() -> Msg) {
    dejavu_core::panic::contained("session callback", || {
        if PANIC_IN_CALLBACK.load(Ordering::SeqCst) {
            panic!("panic_in_callback_for_test");
        }
        let thread = if RECORD.load(Ordering::SeqCst) {
            unsafe { GetCurrentThreadId() }
        } else {
            0
        };
        let _ = tx.send(Post { msg: msg(), thread });
    });
}

#[implement(IAudioSessionNotification)]
struct SessionCreated {
    tx: Sender<Post>,
    origin: Origin,
}

impl IAudioSessionNotification_Impl for SessionCreated_Impl {
    fn OnSessionCreated(&self, session: Ref<IAudioSessionControl>) -> Result<()> {
        // Posts the new session (one AddRef); the worker reads and registers it.
        post(&self.tx, || match session.ok() {
            Ok(s) => Msg::Created(self.origin.clone(), com::MtaSend(s.clone())),
            Err(_) => Msg::Changed,
        });
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    tx: Sender<Post>,
    origin: Origin,
    id: String,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _name: &PCWSTR, _context: *const GUID) -> Result<()> {
        Ok(())
    }

    fn OnIconPathChanged(&self, _path: &PCWSTR, _context: *const GUID) -> Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        _volume: f32,
        _mute: BOOL,
        _context: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _count: u32,
        _volumes: *const f32,
        _changed: u32,
        _context: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(&self, _param: *const GUID, _context: *const GUID) -> Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, state: AudioSessionState) -> Result<()> {
        post(&self.tx, || {
            if state == AudioSessionStateExpired {
                Msg::Gone(self.origin.clone(), self.id.clone(), None)
            } else {
                Msg::Changed
            }
        });
        Ok(())
    }

    fn OnSessionDisconnected(&self, reason: AudioSessionDisconnectReason) -> Result<()> {
        post(&self.tx, || {
            Msg::Gone(self.origin.clone(), self.id.clone(), Some(reason))
        });
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct EndpointEvents {
    tx: Sender<Post>,
}

impl IMMNotificationClient_Impl for EndpointEvents_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> Result<()> {
        post(&self.tx, || {
            if state == DEVICE_STATE_ACTIVE {
                Msg::Endpoints
            } else {
                endpoint_down(id)
            }
        });
        Ok(())
    }

    fn OnDeviceAdded(&self, _id: &PCWSTR) -> Result<()> {
        post(&self.tx, || Msg::Endpoints);
        Ok(())
    }

    fn OnDeviceRemoved(&self, id: &PCWSTR) -> Result<()> {
        post(&self.tx, || endpoint_down(id));
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, _role: ERole, _id: &PCWSTR) -> Result<()> {
        if flow == eRender {
            post(&self.tx, || Msg::Endpoints);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// The message for an endpoint that went away: its id, so the worker drops that
/// endpoint's manager even when the id is active again by the next rebuild.
fn endpoint_down(id: &PCWSTR) -> Msg {
    if id.is_null() {
        return Msg::Endpoints;
    }
    match unsafe { id.to_string() } {
        Ok(id) => Msg::EndpointDown(id),
        Err(_) => Msg::Endpoints,
    }
}

/// A session callback object on the watcher's channel that outlives `stop`, for the test
/// of a callback that lands after the worker is gone.
#[doc(hidden)]
pub struct LateCallback(IAudioSessionEvents);

impl LateCallback {
    /// Calls `OnStateChanged` through its COM vtable, as the audio service would.
    pub fn fire(&self) {
        let _ = unsafe { self.0.OnStateChanged(AudioSessionStateInactive) };
    }
}

// ---------------------------------------------------------------- the watcher

/// The session watcher. `stop` (or drop) undoes every registration on the worker.
pub struct SessionWatcher {
    shared: Arc<Shared>,
    tx: Sender<Post>,
    worker: Option<JoinHandle<()>>,
}

impl SessionWatcher {
    /// Starts the worker (`com::spawn_mta`, its body under `panic::contained`). Returns at
    /// once; the first snapshot follows within one enumeration.
    pub fn start() -> SessionWatcher {
        let shared = Arc::new(Shared {
            snap: RwLock::new(Arc::new(AppsSnapshot::default())),
            published: AtomicBool::new(false),
            listeners: Mutex::new(Vec::new()),
            roots: Mutex::new(Roots::default()),
        });
        let (tx, rx) = mpsc::channel();
        let worker = {
            let shared = Arc::clone(&shared);
            let tx = tx.clone();
            com::spawn_mta("session watcher", move || run(shared, rx, tx))
        };
        SessionWatcher {
            shared,
            tx,
            worker: Some(worker),
        }
    }

    /// The last snapshot: a clone of an `Arc`, never a wait on the worker.
    pub fn snapshot(&self) -> Arc<AppsSnapshot> {
        let g = self
            .shared
            .snap
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&g)
    }

    /// A handle that reads this watcher's snapshots from anywhere without keeping the
    /// watcher alive (P8: the Own tracks' routed-device guard reads it each check
    /// instead of enumerating sessions itself).
    pub fn reader(&self) -> SnapshotReader {
        SnapshotReader(Arc::downgrade(&self.shared))
    }

    /// `f` runs on the worker after each snapshot whose sessions or titles changed, with
    /// no lock held, under `panic::contained`.
    pub fn on_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        com::lock(&self.shared.listeners).push(f);
    }

    /// True once the process that `root` named when the watcher took its handle has
    /// exited. A root the watcher holds no handle for and never saw exit is false.
    pub fn root_exited(&self, root: u32) -> bool {
        let r = com::lock(&self.shared.roots);
        match r.open.get(&root) {
            Some(h) => h.signalled(),
            None => r.exited.contains(&root),
        }
    }

    #[doc(hidden)]
    pub fn late_callback_for_test(&self) -> LateCallback {
        let events: IAudioSessionEvents = SessionEvents {
            tx: self.tx.clone(),
            origin: Origin {
                endpoint: "late".to_string(),
                opening: 0,
            },
            id: "late".to_string(),
        }
        .into();
        LateCallback(events)
    }

    /// Posts what `OnDeviceStateChanged` posts when the endpoint `id` leaves the active
    /// state: the worker releases that endpoint's manager at once.
    #[doc(hidden)]
    pub fn endpoint_down_for_test(&self, id: &str) {
        let _ = self.tx.send(Post {
            msg: Msg::EndpointDown(id.to_string()),
            thread: 0,
        });
    }

    /// Stops the worker and joins it within `STOP_JOIN` (2 s); a worker still inside a
    /// call after that is abandoned and logged, never waited on.
    pub fn stop(self) {
        drop(self);
    }

    fn halt(&mut self) {
        let Some(h) = self.worker.take() else {
            return;
        };
        let _ = self.tx.send(Post {
            msg: Msg::Stop,
            thread: 0,
        });
        if h.thread().id() == std::thread::current().id() {
            // Dropped on its own worker (a listener held the last owner of what holds
            // the watcher): the loop ends at that message, and a thread cannot join
            // itself.
            return;
        }
        let deadline = Instant::now() + STOP_JOIN;
        while !h.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if h.is_finished() {
            let _ = h.join();
        } else {
            log::write("session watcher did not stop within 2 s; left running");
        }
    }
}

impl Drop for SessionWatcher {
    fn drop(&mut self) {
        self.halt();
    }
}

/// `SessionWatcher::reader`: the watcher's last snapshot, or `None` before its first one
/// and once the watcher is gone (a reader fails closed on `None`). A clone of an `Arc`
/// per read, never a wait on the worker and never a `GetSessionEnumerator` call.
#[derive(Clone)]
pub struct SnapshotReader(std::sync::Weak<Shared>);

impl SnapshotReader {
    pub fn snapshot(&self) -> Option<Arc<AppsSnapshot>> {
        let shared = self.0.upgrade()?;
        if !shared.published.load(Ordering::SeqCst) {
            return None;
        }
        let g = shared.snap.read().unwrap_or_else(PoisonError::into_inner);
        Some(Arc::clone(&g))
    }

    /// `snapshot`, waiting up to `limit` for the watcher's first one (a capture that
    /// starts right after the watcher). Never called on the hotkey, UI or save path.
    pub fn first_snapshot(&self, limit: Duration) -> Option<Arc<AppsSnapshot>> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(s) = self.snapshot() {
                return Some(s);
            }
            if self.0.strong_count() == 0 || Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl std::fmt::Debug for SnapshotReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SnapshotReader")
    }
}

// ---------------------------------------------------------------- the worker

/// One held session.
struct Held {
    control: IAudioSessionControl2,
    events: IAudioSessionEvents,
    meter: Option<IAudioMeterInformation>,
    raw: RawSession,
    /// A handle on the session's own process (`None`: pid 0, or it could not be opened).
    /// Once it is signalled the pid no longer names that process.
    proc: Option<ProcHandle>,
    /// With no handle: the key first read for its pid. Another key under the same pid
    /// later means the pid was reused.
    first_key: Option<String>,
    /// Its owner as of the last rebuild; `None` when it got no row.
    owner: Option<Named>,
    active: bool,
}

impl Held {
    /// True once the session's own process has exited.
    fn pid_exited(&self) -> bool {
        self.proc.as_ref().is_some_and(ProcHandle::signalled)
    }
}

struct Endpoint {
    origin: Origin,
    manager: IAudioSessionManager2,
    notify: IAudioSessionNotification,
    sessions: BTreeMap<String, Held>,
    /// Schedules the re-enumeration that looks again for a session that was not held.
    resync: Retry,
}

impl Endpoint {
    fn id(&self) -> &str {
        &self.origin.endpoint
    }
}

struct Worker {
    shared: Arc<Shared>,
    tx: Sender<Post>,
    enumerator: Option<IMMDeviceEnumerator>,
    client: Option<IMMNotificationClient>,
    endpoints: Vec<Endpoint>,
    default_id: Option<String>,
    endpoints_dirty: bool,
    said_no_enumerator: bool,
    /// Counts endpoint openings (`Origin::opening`).
    openings: u64,
    /// Schedules another `reconcile_endpoints` after a failed or dropped endpoint.
    reopen: Retry,
    /// FileDescription per key (empty: none), read once per key.
    descriptions: BTreeMap<String, String>,
    /// Sessions announced since the last rebuild.
    created: Vec<(Origin, IAudioSessionControl)>,
}

impl Drop for Worker {
    /// A panic on the worker unwinds through here, so every registration is still
    /// undone on the worker thread, before the channel's receiver drops.
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(shared: Arc<Shared>, rx: Receiver<Post>, tx: Sender<Post>) {
    let mut w = Worker {
        shared,
        tx,
        enumerator: None,
        client: None,
        endpoints: Vec::new(),
        default_id: None,
        endpoints_dirty: true,
        said_no_enumerator: false,
        openings: 0,
        reopen: Retry::new(OPEN_RETRY),
        descriptions: BTreeMap::new(),
        created: Vec::new(),
    };
    w.register();
    w.rebuild();
    let mut coalescer = Coalescer::new();
    // Prime it: the start counts as a rebuild.
    let _ = coalescer.on_event(Instant::now());
    let mut due: Option<Instant> = None;
    let mut next_refresh = Instant::now() + REFRESH_EVERY;
    loop {
        let wake = due.map_or(next_refresh, |d| d.min(next_refresh));
        match rx.recv_timeout(wake.saturating_duration_since(Instant::now())) {
            Ok(p) => {
                if p.thread != 0 {
                    record_thread(&CALLBACK_THREADS, p.thread);
                }
                take_ms(&DELAY_WORKER_MS);
                match p.msg {
                    Msg::Stop => break,
                    Msg::Endpoints => w.endpoints_dirty = true,
                    Msg::EndpointDown(id) => w.drop_endpoint(&id),
                    Msg::Gone(origin, id, reason) => w.session_gone(&origin, &id, reason),
                    Msg::Created(origin, control) => w.created.push((origin, control.0)),
                    Msg::Changed => {}
                }
                let now = Instant::now();
                match coalescer.on_event(now) {
                    Some(t) if t <= now => {
                        due = None;
                        w.rebuild();
                    }
                    Some(t) => due = Some(t),
                    None => {}
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if due.is_some_and(|d| now >= d) {
            due = None;
            if coalescer.on_tick(now) {
                w.rebuild();
            }
        }
        if now >= next_refresh {
            w.refresh();
            next_refresh = Instant::now() + REFRESH_EVERY;
        }
    }
    w.shutdown();
    // `w` is declared after `rx`, so on a panic too it drops (and undoes every
    // registration) before the receiver does.
    drop(w);
    drop(rx);
}

fn wide_take(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { p.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(p.0 as *const std::ffi::c_void)) };
    s
}

fn device_id(device: &IMMDevice) -> Option<String> {
    wide_take(unsafe { device.GetId() }.ok()?)
}

impl Worker {
    fn register(&mut self) {
        let Ok(enumerator) = (unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }) else {
            if !self.said_no_enumerator {
                self.said_no_enumerator = true;
                log::write("session watcher: no device enumerator");
            }
            return;
        };
        let client: IMMNotificationClient = EndpointEvents {
            tx: self.tx.clone(),
        }
        .into();
        if unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_ok() {
            self.client = Some(client);
        }
        self.enumerator = Some(enumerator);
    }

    /// Opens a manager on every new active render endpoint and releases those gone. An
    /// endpoint that could not be opened is tried again after `OPEN_RETRY`.
    fn reconcile_endpoints(&mut self) {
        self.endpoints_dirty = false;
        let now = Instant::now();
        if self.enumerator.is_none() {
            self.register();
        }
        let Some(enumerator) = self.enumerator.clone() else {
            self.reopen.failed(now);
            return;
        };
        self.default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| device_id(&d));
        let Ok(list) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
        else {
            // Keep what is held and try again later.
            self.reopen.failed(now);
            return;
        };
        let count = unsafe { list.GetCount() }.unwrap_or(0);
        let mut present = Vec::new();
        for i in 0..count {
            let Ok(device) = (unsafe { list.Item(i) }) else {
                continue;
            };
            let Some(id) = device_id(&device) else {
                continue;
            };
            if !self.endpoints.iter().any(|e| e.id() == id) {
                match self.open_endpoint(&device, &id) {
                    Some(ep) => self.endpoints.push(ep),
                    None => self.reopen.failed(now),
                }
            }
            present.push(id);
        }
        let (keep, gone): (Vec<Endpoint>, Vec<Endpoint>) = std::mem::take(&mut self.endpoints)
            .into_iter()
            .partition(|e| present.iter().any(|p| p == e.id()));
        self.endpoints = keep;
        for ep in gone {
            release_endpoint(ep);
        }
    }

    fn open_endpoint(&mut self, device: &IMMDevice, id: &str) -> Option<Endpoint> {
        note_activation();
        let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
        self.openings += 1;
        let origin = Origin {
            endpoint: id.to_string(),
            opening: self.openings,
        };
        let notify: IAudioSessionNotification = SessionCreated {
            tx: self.tx.clone(),
            origin: origin.clone(),
        }
        .into();
        unsafe { manager.RegisterSessionNotification(&notify) }.ok()?;
        let mut ep = Endpoint {
            origin,
            manager,
            notify,
            sessions: BTreeMap::new(),
            resync: Retry::new(HOLD_RETRY),
        };
        // This manager's first enumeration; it also starts `OnSessionCreated`. A manager
        // that cannot enumerate is not kept: the endpoint is opened again later.
        if !enumerate(&mut ep, &self.tx) {
            release_endpoint(ep);
            return None;
        }
        ENDPOINTS_OPENED.fetch_add(1, Ordering::SeqCst);
        Some(ep)
    }

    /// A session expired or disconnected. It is released; a disconnect reason that says
    /// every session of its manager is gone drops the whole endpoint, to be opened again
    /// (`heal_for`). A message from an earlier opening of the endpoint is ignored.
    fn session_gone(
        &mut self,
        origin: &Origin,
        id: &str,
        reason: Option<AudioSessionDisconnectReason>,
    ) {
        let Some(at) = self.endpoints.iter().position(|e| e.origin == *origin) else {
            return;
        };
        match reason.map_or(Heal::No, heal_for) {
            Heal::No => {
                if let Some(h) = self.endpoints[at].sessions.remove(id) {
                    release_held(h);
                }
            }
            Heal::Now => {
                release_endpoint(self.endpoints.remove(at));
                self.endpoints_dirty = true;
            }
            Heal::Later => {
                release_endpoint(self.endpoints.remove(at));
                self.reopen.failed(Instant::now());
            }
        }
    }

    /// An endpoint left the active state or was removed: its manager is released at
    /// once, and the next rebuild opens the id again if it is active by then.
    fn drop_endpoint(&mut self, id: &str) {
        if let Some(at) = self.endpoints.iter().position(|e| e.id() == id) {
            release_endpoint(self.endpoints.remove(at));
        }
        self.endpoints_dirty = true;
    }

    /// Takes the sessions the managers announced, reads every held session's state,
    /// names them from a fresh process list and publishes the snapshot. It never calls
    /// `GetSessionEnumerator`: each call costs about 4 KB of native memory that is never
    /// given back (measured over 500 short-lived sessions, tenfold with ten calls per
    /// rebuild), so a manager is enumerated once, when it opens, and learns of new
    /// sessions from `OnSessionCreated`. The one exception is `refresh`'s retry after a
    /// session could not be held.
    fn rebuild(&mut self) {
        if self.endpoints_dirty {
            self.reconcile_endpoints();
        }
        let now = Instant::now();
        for (origin, control) in std::mem::take(&mut self.created) {
            if let Some(ep) = self.endpoints.iter_mut().find(|e| e.origin == origin)
                && hold(ep, &control, &self.tx) == Hold::Failed
            {
                ep.resync.failed(now);
            }
        }
        self.read_states();
        let rows = crate::native::process_rows();
        {
            let mut roots = com::lock(&self.shared.roots);
            roots.sweep();
        }
        let mut wanted_roots: BTreeSet<u32> = BTreeSet::new();
        for ep in &mut self.endpoints {
            let mut dead_now = Vec::new();
            for (id, h) in ep.sessions.iter_mut() {
                match resolve_owner(&h.raw, h.pid_exited(), rows.as_deref()) {
                    Owner::Named(n) => {
                        // No handle on its process: the name under its pid is the
                        // only sign of a reused pid.
                        if rows.is_some()
                            && h.proc.is_none()
                            && n.pid == h.raw.pid
                            && renamed(&mut h.first_key, &n.key)
                        {
                            dead_now.push(id.clone());
                            continue;
                        }
                        wanted_roots.insert(n.root);
                        h.owner = Some(n);
                    }
                    Owner::System => {
                        h.owner = Some(Named {
                            key: SYSTEM_SOUNDS_KEY.to_string(),
                            pid: 0,
                            root: 0,
                        });
                    }
                    Owner::Dead => dead_now.push(id.clone()),
                    Owner::Unknown => h.owner = None,
                }
            }
            for id in dead_now {
                if let Some(h) = ep.sessions.remove(&id) {
                    release_held(h);
                }
            }
        }
        // Root handles: open the new ones, close the unused; an exited root drops its rows.
        let exited: BTreeSet<u32> = {
            let mut roots = com::lock(&self.shared.roots);
            for &root in &wanted_roots {
                if root == 0 || roots.open.contains_key(&root) {
                    continue;
                }
                match ProcHandle::open(root) {
                    Some(h) if h.signalled() => roots.mark_exited(root),
                    Some(h) => {
                        roots.exited.retain(|r| *r != root);
                        roots.open.insert(root, h);
                    }
                    // It cannot be opened, but the fresh process list has it: an exited
                    // mark under this pid belongs to an earlier process.
                    None if rows.is_some() => roots.exited.retain(|r| *r != root),
                    None => {}
                }
            }
            let unused: Vec<u32> = roots
                .open
                .keys()
                .filter(|r| !wanted_roots.contains(r))
                .copied()
                .collect();
            for r in unused {
                // One that exited since the sweep above still counts as exited.
                if roots.open.get(&r).is_some_and(ProcHandle::signalled) {
                    roots.mark_exited(r);
                } else {
                    roots.open.remove(&r);
                }
            }
            roots.exited.iter().copied().collect()
        };
        self.drop_exited(&exited);
        self.resolve_descriptions();
        self.publish();
    }

    /// Every held session's state. A session that expired, or whose own process has
    /// exited, is released (control, events and meter) here, so on every refresh too and
    /// not only at the next event. An endpoint whose manager is dead (the audio service
    /// restarted, the device was invalidated) is dropped and opened again after
    /// `OPEN_RETRY`.
    fn read_states(&mut self) {
        let mut dead_managers = Vec::new();
        for (at, ep) in self.endpoints.iter_mut().enumerate() {
            let mut over = Vec::new();
            for (id, h) in ep.sessions.iter_mut() {
                if !h.raw.spans && h.pid_exited() {
                    over.push(id.clone());
                    continue;
                }
                match unsafe { h.control.GetState() } {
                    Ok(st) if st == AudioSessionStateExpired => over.push(id.clone()),
                    Ok(st) => h.active = st == AudioSessionStateActive,
                    Err(e) => {
                        h.active = false;
                        if manager_is_dead(e.code()) {
                            dead_managers.push(at);
                            break;
                        }
                    }
                }
            }
            for id in over {
                if let Some(h) = ep.sessions.remove(&id) {
                    release_held(h);
                }
            }
        }
        for at in dead_managers.into_iter().rev() {
            release_endpoint(self.endpoints.remove(at));
            self.reopen.failed(Instant::now());
        }
    }

    /// Takes the rows of sessions whose root has exited out of the snapshot.
    fn drop_exited(&mut self, exited: &BTreeSet<u32>) {
        for ep in &mut self.endpoints {
            for h in ep.sessions.values_mut() {
                if h.owner
                    .as_ref()
                    .is_some_and(|n| n.root != 0 && exited.contains(&n.root))
                {
                    h.owner = None;
                }
            }
        }
    }

    /// Reads the FileDescription of each key seen for the first time.
    fn resolve_descriptions(&mut self) {
        let mut todo: Vec<(String, u32)> = Vec::new();
        for ep in &self.endpoints {
            for h in ep.sessions.values() {
                if let Some(n) = &h.owner
                    && n.key != SYSTEM_SOUNDS_KEY
                    && !self.descriptions.contains_key(&n.key)
                    && !todo.iter().any(|(k, _)| *k == n.key)
                {
                    todo.push((n.key.clone(), n.pid));
                }
            }
        }
        for (key, pid) in todo {
            let description = crate::native::process_image_path(pid)
                .and_then(|p| crate::gameinfo::read(&p).file_description)
                .unwrap_or_default();
            self.descriptions.insert(key, description);
        }
    }

    /// States, peaks and process handles between rebuilds, and the retries: an endpoint
    /// due to be opened again, and the re-enumeration that looks for a session that
    /// could not be held.
    fn refresh(&mut self) {
        let now = Instant::now();
        if self.reopen.due(now) {
            self.endpoints_dirty = true;
        }
        let mut resynced = false;
        for ep in &mut self.endpoints {
            if ep.resync.due(now) {
                resynced = true;
                if !enumerate(ep, &self.tx) {
                    ep.resync.failed(now);
                }
            }
        }
        if self.endpoints_dirty || resynced {
            // New sessions get their names from a fresh process list.
            self.rebuild();
            return;
        }
        let exited: BTreeSet<u32> = {
            let mut roots = com::lock(&self.shared.roots);
            roots.sweep();
            roots.exited.iter().copied().collect()
        };
        self.read_states();
        self.drop_exited(&exited);
        self.publish();
    }

    /// Builds the snapshot outside every lock and swaps it in; listeners run when the
    /// sessions or titles changed.
    fn publish(&mut self) {
        let mut sessions = Vec::new();
        let mut peaks: BTreeMap<String, f32> = BTreeMap::new();
        let mut watched = Vec::new();
        for ep in &self.endpoints {
            let on_default = self.default_id.as_deref() == Some(ep.id());
            if ep.resync.at.is_none() && ep.sessions.values().all(|h| h.owner.is_some()) {
                watched.push(ep.id().to_string());
            }
            for h in ep.sessions.values() {
                let Some(n) = &h.owner else {
                    continue;
                };
                sessions.push(SessionRow {
                    pid: n.pid,
                    key: n.key.clone(),
                    active: h.active,
                    system_sounds: h.raw.system,
                    multi_process: h.raw.spans,
                    device: ep.id().to_string(),
                    on_default,
                });
                let peak = h
                    .meter
                    .as_ref()
                    .and_then(|m| unsafe { m.GetPeakValue() }.ok())
                    .unwrap_or(0.0);
                let e = peaks.entry(n.key.clone()).or_insert(0.0);
                *e = e.max(peak);
            }
        }
        sessions.sort_by(|a, b| (&a.key, a.pid, &a.device).cmp(&(&b.key, b.pid, &b.device)));
        sessions.dedup();
        let titles = snapshot_titles(&sessions, &self.descriptions);
        watched.sort();
        watched.dedup();
        let changed = {
            let old = self
                .shared
                .snap
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            old.sessions != sessions || old.titles != titles
        };
        let next = Arc::new(AppsSnapshot {
            taken: Instant::now(),
            sessions,
            watched,
            peaks,
            titles,
        });
        take_ms(&HOLD_WRITE_MS);
        {
            let mut g = self
                .shared
                .snap
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *g = next;
        }
        self.shared.published.store(true, Ordering::SeqCst);
        if changed {
            let listeners = com::lock(&self.shared.listeners).clone();
            for f in listeners {
                dejavu_core::panic::contained("session watcher listener", || f());
            }
        }
    }

    /// Undoes every registration, on this thread, before the channel's receiver drops.
    /// Running it twice is harmless (`Drop` runs it again).
    fn shutdown(&mut self) {
        if let (Some(e), Some(c)) = (&self.enumerator, self.client.take()) {
            let _ = unsafe { e.UnregisterEndpointNotificationCallback(&c) };
        }
        for ep in std::mem::take(&mut self.endpoints) {
            release_endpoint(ep);
        }
        com::lock(&self.shared.roots).open.clear();
    }
}

/// What `hold` did with a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    Held,
    /// Held already, expired, or its process has exited: nothing to look for again.
    Skipped,
    /// It could not be read or registered: its endpoint is enumerated again later.
    Failed,
}

/// One `GetSessionEnumerator` pass over an endpoint, holding every session not held
/// yet. False when the manager gave no list. A session that could not be held
/// schedules the endpoint's next pass (`HOLD_RETRY`).
fn enumerate(ep: &mut Endpoint, tx: &Sender<Post>) -> bool {
    let Ok(list) = (unsafe { ep.manager.GetSessionEnumerator() }) else {
        return false;
    };
    let Ok(count) = (unsafe { list.GetCount() }) else {
        return false;
    };
    let now = Instant::now();
    for i in 0..count {
        let held = match unsafe { list.GetSession(i) } {
            Ok(control) => hold(ep, &control, tx),
            Err(_) => Hold::Failed,
        };
        if held == Hold::Failed {
            ep.resync.failed(now);
        }
    }
    true
}

/// Holds one session: its events registered, its meter opened and a handle on its own
/// process taken.
fn hold(ep: &mut Endpoint, control: &IAudioSessionControl, tx: &Sender<Post>) -> Hold {
    let Ok(details) = control.cast::<IAudioSessionControl2>() else {
        return Hold::Failed;
    };
    if unsafe { details.GetState() }.is_ok_and(|st| st == AudioSessionStateExpired) {
        return Hold::Skipped;
    }
    let Some(id) = wide_take(unsafe { details.GetSessionInstanceIdentifier() }.unwrap_or_default())
    else {
        return Hold::Failed;
    };
    if ep.sessions.contains_key(&id) {
        return Hold::Skipped;
    }
    let Ok(row) = crate::audio::session_row(&details, ep.id(), false) else {
        return Hold::Failed;
    };
    let proc = if row.pid != 0 {
        ProcHandle::open(row.pid)
    } else {
        None
    };
    if !row.multi_process && proc.as_ref().is_some_and(ProcHandle::signalled) {
        return Hold::Skipped;
    }
    let ident = wide_take(unsafe { details.GetSessionIdentifier() }.unwrap_or_default())
        .unwrap_or_default();
    let events: IAudioSessionEvents = SessionEvents {
        tx: tx.clone(),
        origin: ep.origin.clone(),
        id: id.clone(),
    }
    .into();
    if unsafe { details.RegisterAudioSessionNotification(&events) }.is_err() {
        return Hold::Failed;
    }
    let meter = details.cast::<IAudioMeterInformation>().ok();
    ep.sessions.insert(
        id,
        Held {
            control: details,
            events,
            meter,
            raw: RawSession {
                pid: row.pid,
                spans: row.multi_process,
                system: row.system_sounds,
                ident,
            },
            proc,
            first_key: None,
            owner: None,
            active: row.active,
        },
    );
    Hold::Held
}

fn release_held(h: Held) {
    let _ = unsafe { h.control.UnregisterAudioSessionNotification(&h.events) };
}

fn release_endpoint(ep: Endpoint) {
    let _ = unsafe { ep.manager.UnregisterSessionNotification(&ep.notify) };
    for (_, h) in ep.sessions {
        release_held(h);
    }
}

/// Titles for every key in `sessions`: Windows sounds by name, the rest from their
/// FileDescription (else the key) through the P2 cleaning and clash rules.
fn snapshot_titles(
    sessions: &[SessionRow],
    descriptions: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut wanted: Vec<(String, String)> = Vec::new();
    let mut out = BTreeMap::new();
    for s in sessions {
        if s.key == SYSTEM_SOUNDS_KEY {
            out.insert(s.key.clone(), "Windows sounds".to_string());
        } else if !wanted.iter().any(|(k, _)| *k == s.key) {
            let d = descriptions.get(&s.key).cloned().unwrap_or_default();
            wanted.push((s.key.clone(), d));
        }
    }
    out.extend(tracks::resolve_titles(&wanted, &[]));
    out
}

// ---------------------------------------------------------------- owners (pure)

/// A session as read once when it was first held.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawSession {
    pid: u32,
    /// `AUDCLNT_S_NO_SINGLE_PROCESS` on an app's session.
    spans: bool,
    system: bool,
    /// `GetSessionIdentifier`: carries the exe path of the session's app.
    ident: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    key: String,
    /// The session's pid, or for a session that spans processes with no live pid, the
    /// root of its app's first tree.
    pid: u32,
    root: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    System,
    Named(Named),
    /// Its process is gone: the session is released.
    Dead,
    /// No name could be found: no row.
    Unknown,
}

/// The exe key in a session identifier (`…|\Device\…\Photos.exe%b{…}`); `None` for the
/// system sounds (`…|#%b{…}`) or anything without an exe.
fn ident_key(ident: &str) -> Option<String> {
    let after = ident.split_once('|')?.1;
    let path = after.split("%b").next()?;
    let file = path.rsplit(['\\', '/']).next()?;
    // Bytes, not a str slice: four bytes from the end may be inside a character.
    let bytes = file.as_bytes();
    if bytes.len() < 5 || !bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        return None;
    }
    apps::app_key(file)
}

/// With no handle on a session's process: true when `key` is not the key first read
/// under its pid, which means another process runs under that pid now.
fn renamed(first_key: &mut Option<String>, key: &str) -> bool {
    match first_key {
        Some(first) => first != key,
        None => {
            *first_key = Some(key.to_string());
            false
        }
    }
}

/// Who owns a session, from `(pid, parent, name)` rows (`None`: the list could not be
/// read). The system sounds flag decides alone; `NO_SINGLE_PROCESS` on an app's session
/// names it by the exe in its identifier and takes that app's tree. `pid_exited` says
/// the session's own process is gone (its handle is signalled): its pid is then never
/// looked up, because whatever runs under it now is another process.
fn resolve_owner(s: &RawSession, pid_exited: bool, rows: Option<&[(u32, u32, String)]>) -> Owner {
    if s.system {
        return Owner::System;
    }
    if pid_exited && !s.spans {
        return Owner::Dead;
    }
    let pid = if pid_exited { 0 } else { s.pid };
    let Some(rows) = rows else {
        return match ident_key(&s.ident) {
            Some(key) if pid != 0 => Owner::Named(Named {
                key,
                pid,
                root: pid,
            }),
            _ => Owner::Unknown,
        };
    };
    if pid != 0
        && let Some(row) = rows.iter().find(|r| r.0 == pid)
    {
        let Some(key) = apps::app_key(&row.2) else {
            return Owner::Unknown;
        };
        let root = procs::trees_of(std::slice::from_ref(&key), rows)
            .into_iter()
            .find(|(_, pids)| pids.contains(&pid))
            .map_or(pid, |(root, _)| root);
        return Owner::Named(Named { key, pid, root });
    }
    if s.spans || s.pid == 0 {
        let Some(key) = ident_key(&s.ident) else {
            return Owner::Unknown;
        };
        return match procs::trees_of(std::slice::from_ref(&key), rows).first() {
            Some((root, _)) => Owner::Named(Named {
                key,
                pid: *root,
                root: *root,
            }),
            None => Owner::Dead,
        };
    }
    Owner::Dead
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(pid: u32, spans: bool, system: bool, ident: &str) -> RawSession {
        RawSession {
            pid,
            spans,
            system,
            ident: ident.to_string(),
        }
    }

    fn rows(r: &[(u32, u32, &str)]) -> Vec<(u32, u32, String)> {
        r.iter().map(|(a, b, c)| (*a, *b, c.to_string())).collect()
    }

    const PHOTOS: &str = r"{0.0.0.00000000}.{6a1b}|\Device\HarddiskVolume3\Program Files\WindowsApps\Microsoft.Windows.Photos_8wekyb3d8bbwe\Photos.exe%b{00000000-0000-0000-0000-000000000000}";
    const SYSTEM: &str = "{0.0.0.00000000}.{6a1b}|#%b{A9EF3FD9-4240-455E-A4D5-F2B3301887B2}";

    #[test]
    fn ident_key_reads_the_exe() {
        assert_eq!(ident_key(PHOTOS).as_deref(), Some("photos"));
        assert_eq!(ident_key(SYSTEM), None);
        assert_eq!(ident_key("no bar"), None);
        assert_eq!(ident_key(r"x|\a\b\notes.txt%b{1}"), None);
    }

    #[test]
    fn system_sounds_flag_decides_not_the_code() {
        let r = rows(&[(10, 1, "Photos")]);
        assert_eq!(
            resolve_owner(&raw(0, true, true, SYSTEM), false, Some(&r)),
            Owner::System
        );
        // An app's active session that reports NO_SINGLE_PROCESS is never system sounds.
        match resolve_owner(&raw(10, true, false, PHOTOS), false, Some(&r)) {
            Owner::Named(n) => assert_eq!((n.key.as_str(), n.pid), ("photos", 10)),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn no_single_process_without_a_live_pid_takes_its_app_root() {
        // Photos.exe under a non-Photos launcher, a second Photos.exe below it.
        let r = rows(&[(5, 1, "launcher"), (20, 5, "Photos"), (21, 20, "Photos")]);
        match resolve_owner(&raw(0, true, false, PHOTOS), false, Some(&r)) {
            Owner::Named(n) => assert_eq!((n.pid, n.root), (20, 20)),
            o => panic!("{o:?}"),
        }
        let gone = rows(&[(5, 1, "launcher")]);
        assert_eq!(
            resolve_owner(&raw(0, true, false, PHOTOS), false, Some(&gone)),
            Owner::Dead
        );
    }

    #[test]
    fn session_root_is_the_top_of_its_key() {
        let r = rows(&[
            (100, 1, "chrome"),
            (101, 100, "chrome"),
            (102, 101, "chrome"),
        ]);
        match resolve_owner(&raw(102, false, false, ""), false, Some(&r)) {
            Owner::Named(n) => assert_eq!((n.key.as_str(), n.pid, n.root), ("chrome", 102, 100)),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn a_dead_pid_is_dead_and_an_unreadable_list_is_not() {
        let r = rows(&[(5, 1, "other")]);
        assert_eq!(
            resolve_owner(&raw(77, false, false, ""), false, Some(&r)),
            Owner::Dead
        );
        assert_eq!(
            resolve_owner(&raw(77, false, false, ""), false, None),
            Owner::Unknown
        );
        match resolve_owner(&raw(77, false, false, PHOTOS), false, None) {
            Owner::Named(n) => assert_eq!((n.pid, n.root), (77, 77)),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn ident_key_never_splits_a_character() {
        // Three 3-byte characters: four bytes from the end is inside the second one.
        assert_eq!(ident_key("x|\\a\\\u{64ad}\u{653e}\u{5668}%b{1}"), None);
        assert_eq!(ident_key("x|\\a\\\u{e9}.ex%b{1}"), None);
        assert_eq!(
            ident_key("x|\\a\\\u{64ad}\u{653e}\u{5668}.EXE%b{1}").as_deref(),
            Some("\u{64ad}\u{653e}\u{5668}")
        );
    }

    #[test]
    fn an_exited_pid_is_never_named_after_the_process_that_reuses_it() {
        // Pid 77 was a chrome renderer; a Discord helper runs under 77 now.
        let r = rows(&[(70, 1, "Discord"), (77, 70, "Discord")]);
        let renderer = raw(77, false, false, "");
        // Its handle is signalled: dead, whatever the rows say.
        assert_eq!(resolve_owner(&renderer, true, Some(&r)), Owner::Dead);
        assert_eq!(resolve_owner(&renderer, true, None), Owner::Dead);
        // A spanning session keeps its app (by identifier), never the reused pid.
        let photos = rows(&[(20, 1, "Photos"), (77, 70, "Discord")]);
        match resolve_owner(&raw(77, true, false, PHOTOS), true, Some(&photos)) {
            Owner::Named(n) => assert_eq!((n.key.as_str(), n.pid, n.root), ("photos", 20, 20)),
            o => panic!("{o:?}"),
        }
        assert_eq!(
            resolve_owner(&raw(77, true, false, PHOTOS), true, Some(&r)),
            Owner::Dead
        );
        assert_eq!(
            resolve_owner(&raw(77, true, false, PHOTOS), true, None),
            Owner::Unknown
        );
    }

    #[test]
    fn a_handle_on_an_exited_process_is_signalled_though_its_pid_may_be_reused() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .expect("cmd");
        let handle = ProcHandle::open(child.id()).expect("a handle on the child");
        child.wait().expect("wait");
        assert!(handle.signalled());
        // This process is running.
        let me = ProcHandle::open(std::process::id()).expect("a handle on this process");
        assert!(!me.signalled());
    }

    #[test]
    fn without_a_handle_another_name_under_the_pid_means_reuse() {
        let mut first = None;
        assert!(!renamed(&mut first, "chrome"));
        assert!(!renamed(&mut first, "chrome"));
        assert!(renamed(&mut first, "discord"));
        assert_eq!(first.as_deref(), Some("chrome"));
    }

    #[test]
    fn a_failed_hold_schedules_one_retry_with_a_doubling_wait() {
        let (first, cap) = (Duration::from_secs(30), Duration::from_secs(120));
        let mut r = Retry::new((first, cap));
        let t0 = Instant::now();
        assert!(!r.due(t0), "nothing failed");
        r.failed(t0);
        // A second failure does not postpone the retry.
        r.failed(t0 + Duration::from_secs(10));
        assert!(!r.due(t0 + first - Duration::from_millis(1)));
        assert!(r.due(t0 + first));
        assert!(!r.due(t0 + first * 10), "one retry per failure");
        // It failed again: 60 s, then 120 s, then 120 s (the cap).
        let mut t = t0 + first;
        for wait in [60, 120, 120] {
            r.failed(t);
            let wait = Duration::from_secs(wait);
            assert!(!r.due(t + wait - Duration::from_millis(1)));
            assert!(r.due(t + wait));
            t += wait;
        }
        // Quiet for more than two caps: the next failure starts from the first wait.
        t += cap * 2 + Duration::from_secs(1);
        r.failed(t);
        assert!(r.due(t + first));
    }

    #[test]
    fn a_dead_manager_is_reopened_and_a_single_session_is_not() {
        use windows::Win32::Media::Audio::{
            AUDCLNT_E_DEVICE_IN_USE, DisconnectReasonExclusiveModeOverride,
            DisconnectReasonSessionDisconnected, DisconnectReasonSessionLogoff,
        };
        assert_eq!(heal_for(DisconnectReasonServerShutdown), Heal::Later);
        assert_eq!(heal_for(DisconnectReasonDeviceRemoval), Heal::Now);
        assert_eq!(heal_for(DisconnectReasonFormatChanged), Heal::Now);
        for only_the_session in [
            DisconnectReasonSessionLogoff,
            DisconnectReasonSessionDisconnected,
            DisconnectReasonExclusiveModeOverride,
        ] {
            assert_eq!(heal_for(only_the_session), Heal::No);
        }
        assert!(manager_is_dead(AUDCLNT_E_SERVICE_NOT_RUNNING));
        assert!(manager_is_dead(AUDCLNT_E_DEVICE_INVALIDATED));
        assert!(!manager_is_dead(AUDCLNT_E_DEVICE_IN_USE));
        assert!(!manager_is_dead(windows::Win32::Foundation::E_FAIL));
    }

    #[test]
    fn titles_follow_the_clash_rules() {
        let row = |key: &str| SessionRow {
            pid: 1,
            key: key.to_string(),
            active: false,
            system_sounds: key == SYSTEM_SOUNDS_KEY,
            multi_process: false,
            device: "d".into(),
            on_default: true,
        };
        let sessions = [row("chrome"), row("game"), row(SYSTEM_SOUNDS_KEY)];
        let mut d = BTreeMap::new();
        d.insert("chrome".to_string(), "Google Chrome".to_string());
        // A FileDescription equal to a role title is told apart by its key.
        d.insert("game".to_string(), "Game".to_string());
        let t = snapshot_titles(&sessions, &d);
        assert_eq!(t["chrome"], "Google Chrome");
        assert_eq!(t["game"], "Game (game)");
        assert_eq!(t[SYSTEM_SOUNDS_KEY], "Windows sounds");
    }
}
