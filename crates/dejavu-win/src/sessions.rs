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
    AudioSessionDisconnectReason, AudioSessionState, AudioSessionStateActive,
    AudioSessionStateExpired, AudioSessionStateInactive, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    EDataFlow, ERole, IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents,
    IAudioSessionEvents_Impl, IAudioSessionManager2, IAudioSessionNotification,
    IAudioSessionNotification_Impl, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows::core::{BOOL, GUID, Interface, PCWSTR, PWSTR, Ref, Result, implement};

use crate::com;

/// How long `stop` waits for the worker (the audio pump's `PUMP_JOIN`).
const STOP_JOIN: Duration = Duration::from_secs(2);
/// Peaks, session states and root handles are read this often between rebuilds.
const REFRESH_EVERY: Duration = Duration::from_millis(500);
/// Roots remembered as exited after their handle was closed.
const EXITED_KEEP: usize = 512;
/// Thread ids kept by the test recorders.
const RECORD_CAP: usize = 4096;

/// What the watcher last saw. `peaks` and `titles` are keyed by app key.
#[derive(Debug, Clone)]
pub struct AppsSnapshot {
    pub taken: Instant,
    pub sessions: Vec<SessionRow>,
    pub peaks: BTreeMap<String, f32>,
    pub titles: BTreeMap<String, String>,
}

impl Default for AppsSnapshot {
    fn default() -> Self {
        AppsSnapshot {
            taken: Instant::now(),
            sessions: Vec::new(),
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
    listeners: Mutex<Vec<Listener>>,
    roots: Mutex<Roots>,
}

enum Msg {
    /// A session was created on an endpoint (by id).
    Created(String, com::MtaSend<IAudioSessionControl>),
    /// A session changed state.
    Changed,
    /// An endpoint was added, removed, changed state or became the default.
    Endpoints,
    /// A session (by instance identifier) disconnected or expired.
    Gone(String),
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
    endpoint: String,
}

impl IAudioSessionNotification_Impl for SessionCreated_Impl {
    fn OnSessionCreated(&self, session: Ref<IAudioSessionControl>) -> Result<()> {
        // Posts the new session (one AddRef); the worker reads and registers it.
        post(&self.tx, || match session.ok() {
            Ok(s) => Msg::Created(self.endpoint.clone(), com::MtaSend(s.clone())),
            Err(_) => Msg::Changed,
        });
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    tx: Sender<Post>,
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
                Msg::Gone(self.id.clone())
            } else {
                Msg::Changed
            }
        });
        Ok(())
    }

    fn OnSessionDisconnected(&self, _reason: AudioSessionDisconnectReason) -> Result<()> {
        post(&self.tx, || Msg::Gone(self.id.clone()));
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct EndpointEvents {
    tx: Sender<Post>,
}

impl IMMNotificationClient_Impl for EndpointEvents_Impl {
    fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> Result<()> {
        post(&self.tx, || Msg::Endpoints);
        Ok(())
    }

    fn OnDeviceAdded(&self, _id: &PCWSTR) -> Result<()> {
        post(&self.tx, || Msg::Endpoints);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> Result<()> {
        post(&self.tx, || Msg::Endpoints);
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
            id: "late".to_string(),
        }
        .into();
        LateCallback(events)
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

// ---------------------------------------------------------------- the worker

/// One held session.
struct Held {
    control: IAudioSessionControl2,
    events: IAudioSessionEvents,
    meter: Option<IAudioMeterInformation>,
    raw: RawSession,
    /// Its owner as of the last rebuild; `None` when it got no row.
    owner: Option<Named>,
    active: bool,
}

struct Endpoint {
    id: String,
    manager: IAudioSessionManager2,
    notify: IAudioSessionNotification,
    sessions: BTreeMap<String, Held>,
}

struct Worker {
    shared: Arc<Shared>,
    tx: Sender<Post>,
    enumerator: Option<IMMDeviceEnumerator>,
    client: Option<IMMNotificationClient>,
    endpoints: Vec<Endpoint>,
    default_id: Option<String>,
    endpoints_dirty: bool,
    /// FileDescription per key (empty: none), read once per key.
    descriptions: BTreeMap<String, String>,
    /// Sessions announced since the last rebuild, by endpoint id.
    created: Vec<(String, IAudioSessionControl)>,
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
                    Msg::Gone(id) => w.release_session(&id),
                    Msg::Created(endpoint, control) => w.created.push((endpoint, control.0)),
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
    // `rx` drops here, after every registration is undone.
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
            log::write("session watcher: no device enumerator");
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

    /// Opens a manager on every new active render endpoint and releases those gone.
    fn reconcile_endpoints(&mut self) {
        self.endpoints_dirty = false;
        let Some(enumerator) = self.enumerator.clone() else {
            return;
        };
        self.default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| device_id(&d));
        let Ok(list) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
        else {
            // Keep what is held; the next endpoint event tries again.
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
            if !self.endpoints.iter().any(|e| e.id == id)
                && let Some(ep) = self.open_endpoint(&device, &id)
            {
                self.endpoints.push(ep);
            }
            present.push(id);
        }
        let (keep, gone): (Vec<Endpoint>, Vec<Endpoint>) = std::mem::take(&mut self.endpoints)
            .into_iter()
            .partition(|e| present.contains(&e.id));
        self.endpoints = keep;
        for ep in gone {
            release_endpoint(ep);
        }
    }

    fn open_endpoint(&self, device: &IMMDevice, id: &str) -> Option<Endpoint> {
        note_activation();
        let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
        let notify: IAudioSessionNotification = SessionCreated {
            tx: self.tx.clone(),
            endpoint: id.to_string(),
        }
        .into();
        unsafe { manager.RegisterSessionNotification(&notify) }.ok()?;
        let mut ep = Endpoint {
            id: id.to_string(),
            manager,
            notify,
            sessions: BTreeMap::new(),
        };
        // This manager's one enumeration; it also starts `OnSessionCreated`.
        if let Ok(list) = unsafe { ep.manager.GetSessionEnumerator() } {
            for i in 0..unsafe { list.GetCount() }.unwrap_or(0) {
                if let Ok(control) = unsafe { list.GetSession(i) } {
                    hold(&mut ep, &control, &self.tx);
                }
            }
        }
        Some(ep)
    }

    fn release_session(&mut self, id: &str) {
        for ep in &mut self.endpoints {
            if let Some(h) = ep.sessions.remove(id) {
                release_held(h);
            }
        }
    }

    /// Takes the sessions the managers announced, reads every held session's state,
    /// names them from a fresh process list and publishes the snapshot. It never calls
    /// `GetSessionEnumerator`: each call costs about 4 KB of native memory that is never
    /// given back (measured over 500 short-lived sessions, tenfold with ten calls per
    /// rebuild), so a manager is enumerated once, when it opens, and learns of new
    /// sessions from `OnSessionCreated`.
    fn rebuild(&mut self) {
        if self.endpoints_dirty {
            self.reconcile_endpoints();
        }
        for (endpoint, control) in std::mem::take(&mut self.created) {
            if let Some(ep) = self.endpoints.iter_mut().find(|e| e.id == endpoint) {
                hold(ep, &control, &self.tx);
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
                match resolve_owner(&h.raw, rows.as_deref()) {
                    Owner::Named(n) => {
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
                roots.open.remove(&r);
            }
            roots.exited.iter().copied().collect()
        };
        self.drop_exited(&exited);
        self.resolve_descriptions();
        self.publish();
    }

    /// Every held session's state; an expired one is released.
    fn read_states(&mut self) {
        for ep in &mut self.endpoints {
            let mut expired = Vec::new();
            for (id, h) in ep.sessions.iter_mut() {
                match unsafe { h.control.GetState() } {
                    Ok(st) if st == AudioSessionStateExpired => expired.push(id.clone()),
                    st => h.active = st.is_ok_and(|st| st == AudioSessionStateActive),
                }
            }
            for id in expired {
                if let Some(h) = ep.sessions.remove(&id) {
                    release_held(h);
                }
            }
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

    /// States, peaks and root handles between rebuilds.
    fn refresh(&mut self) {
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
        for ep in &self.endpoints {
            let on_default = self.default_id.as_deref() == Some(ep.id.as_str());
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
                    device: ep.id.clone(),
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
        if changed {
            let listeners = com::lock(&self.shared.listeners).clone();
            for f in listeners {
                dejavu_core::panic::contained("session watcher listener", || f());
            }
        }
    }

    /// Undoes every registration, on this thread, before the channel's receiver drops.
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

/// Holds one session (events registered, meter opened) unless it is held already or
/// cannot be read.
fn hold(ep: &mut Endpoint, control: &IAudioSessionControl, tx: &Sender<Post>) {
    let Ok(details) = control.cast::<IAudioSessionControl2>() else {
        return;
    };
    let Some(id) = wide_take(unsafe { details.GetSessionInstanceIdentifier() }.unwrap_or_default())
    else {
        return;
    };
    if ep.sessions.contains_key(&id) {
        return;
    }
    let Ok(row) = crate::audio::session_row(&details, &ep.id, false) else {
        return;
    };
    let ident = wide_take(unsafe { details.GetSessionIdentifier() }.unwrap_or_default())
        .unwrap_or_default();
    let events: IAudioSessionEvents = SessionEvents {
        tx: tx.clone(),
        id: id.clone(),
    }
    .into();
    if unsafe { details.RegisterAudioSessionNotification(&events) }.is_err() {
        return;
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
            owner: None,
            active: row.active,
        },
    );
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
    if file.len() < 5 || !file[file.len() - 4..].eq_ignore_ascii_case(".exe") {
        return None;
    }
    apps::app_key(file)
}

/// Who owns a session, from `(pid, parent, name)` rows (`None`: the list could not be
/// read). The system sounds flag decides alone; `NO_SINGLE_PROCESS` on an app's session
/// names it by the exe in its identifier and takes that app's tree.
fn resolve_owner(s: &RawSession, rows: Option<&[(u32, u32, String)]>) -> Owner {
    if s.system {
        return Owner::System;
    }
    let Some(rows) = rows else {
        return match ident_key(&s.ident) {
            Some(key) if s.pid != 0 => Owner::Named(Named {
                key,
                pid: s.pid,
                root: s.pid,
            }),
            _ => Owner::Unknown,
        };
    };
    if s.pid != 0
        && let Some(row) = rows.iter().find(|r| r.0 == s.pid)
    {
        let Some(key) = apps::app_key(&row.2) else {
            return Owner::Unknown;
        };
        let root = procs::trees_of(std::slice::from_ref(&key), rows)
            .into_iter()
            .find(|(_, pids)| pids.contains(&s.pid))
            .map_or(s.pid, |(root, _)| root);
        return Owner::Named(Named {
            key,
            pid: s.pid,
            root,
        });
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
            resolve_owner(&raw(0, true, true, SYSTEM), Some(&r)),
            Owner::System
        );
        // An app's active session that reports NO_SINGLE_PROCESS is never system sounds.
        match resolve_owner(&raw(10, true, false, PHOTOS), Some(&r)) {
            Owner::Named(n) => assert_eq!((n.key.as_str(), n.pid), ("photos", 10)),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn no_single_process_without_a_live_pid_takes_its_app_root() {
        // Photos.exe under a non-Photos launcher, a second Photos.exe below it.
        let r = rows(&[(5, 1, "launcher"), (20, 5, "Photos"), (21, 20, "Photos")]);
        match resolve_owner(&raw(0, true, false, PHOTOS), Some(&r)) {
            Owner::Named(n) => assert_eq!((n.pid, n.root), (20, 20)),
            o => panic!("{o:?}"),
        }
        let gone = rows(&[(5, 1, "launcher")]);
        assert_eq!(
            resolve_owner(&raw(0, true, false, PHOTOS), Some(&gone)),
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
        match resolve_owner(&raw(102, false, false, ""), Some(&r)) {
            Owner::Named(n) => assert_eq!((n.key.as_str(), n.pid, n.root), ("chrome", 102, 100)),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn a_dead_pid_is_dead_and_an_unreadable_list_is_not() {
        let r = rows(&[(5, 1, "other")]);
        assert_eq!(
            resolve_owner(&raw(77, false, false, ""), Some(&r)),
            Owner::Dead
        );
        assert_eq!(
            resolve_owner(&raw(77, false, false, ""), None),
            Owner::Unknown
        );
        match resolve_owner(&raw(77, false, false, PHOTOS), None) {
            Owner::Named(n) => assert_eq!((n.pid, n.root), (77, 77)),
            o => panic!("{o:?}"),
        }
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
