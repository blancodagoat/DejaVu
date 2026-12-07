//! The rolling buffer on top of [`CaptureEngine`]: capture runs continuously and the
//! engine rotates between fixed-length segment files without stopping, so a seam costs
//! at most one frame. Old segments are pruned as they age out, and "save" stitches the
//! segments covering the configured window into one MP4 without re-encoding. Port of
//! `ReplayBuffer.cs`.

use std::any::Any;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, RwLockReadGuard, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::{Local, NaiveDateTime};
use dejavu_core::apps::{self, AppMap, AppState, DiscordState, Loaded};
use dejavu_core::audio_devices::{OutputDevice, same_id};
use dejavu_core::audio_route::{self, Snapshot, TrackOne};
use dejavu_core::buffer_logic::{FailureState, buffered_secs, parse_test_fill, status_window_secs};
use dejavu_core::capture_math::{
    AV1_SELF_TEST_TIMEOUT, AV1_SELF_TEST_WORST_CASE, Codec, HDR10_SELF_TEST_TIMEOUT,
    SelfTestAnswer, is_hdr_poison,
};
use dejavu_core::config::{self, Config, Quality};
use dejavu_core::exit::{ExitReason, emergency_save_wanted};
use dejavu_core::hdr_math::AdvancedColor;
use dejavu_core::log;
use dejavu_core::naming::{
    SegmentPaths, emergency_clip_path, emergency_clip_paths, enough_space, enough_space_recording,
    parse_segment_start, path_too_long, prune_keep, prune_span_secs, segment_halves, segment_paths,
    select_segments, tracks_sidecar, unique_clip_path, unique_clip_paths,
};
use dejavu_core::segment_pins::{SegmentPins, prune_victims_pinned};
use dejavu_core::tracks::{self, AppTrackWant, TrackInputs, TrackKind, TrackSet, plan_tracks};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::HSTRING;

use crate::audio::{AudioLoopback, AudioPlan, Extras, LiveApps};
use crate::com::{MtaSend, lock, lock_for, spawn_mta};
use crate::engine::{self, CaptureEngine, CaptureFormat, EngineOptions, Target};
use crate::remux::Saved;
use crate::sessions::{AppsSnapshot, SessionWatcher};
use crate::{mf, native, paths, policy, recovery, remux};

/// How long an engine start or teardown may block before it is abandoned. Sized
/// between the two: ~25x the normal segment finalize (~250 ms), and clear of the 10 s
/// shutdown watchdog that Exit runs under.
pub const ENGINE_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// How long `shutdown` may take in all, waiting out an in-flight save included: past
/// one engine op, and inside the 10 s shutdown watchdog with room for the rest of Exit.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(8);

/// The longest one restart holds `engine_op`, so the longest a save waits on it: the
/// stop and the start are separate engine ops, and the start may run one self-test,
/// never two: the AV1 one, or for an `Hdr10` engine the 10-bit one instead (the HDR10
/// timeout is at most the AV1 worst case). A start whose 10-bit self-test failed builds
/// its SDR engine in the same op without an 8-bit self-test.
pub const RESTART_WORST_CASE: Duration = ENGINE_OP_TIMEOUT
    .saturating_mul(2)
    .saturating_add(AV1_SELF_TEST_WORST_CASE);

/// How long `shutdown` waits for `engine_op` before stopping without it: what is left
/// of the budget once one engine op (the stop after the wait) is set aside.
fn engine_op_wait(deadline: Instant, now: Instant) -> Duration {
    deadline
        .saturating_duration_since(now)
        .saturating_sub(ENGINE_OP_TIMEOUT)
}

/// How long a stop may take in all before it stops waiting for rotated-out segments
/// still finalizing or joining: one second inside the engine op that runs it, so the
/// stop never outlasts the op and is never abandoned for it.
const STOP_BUDGET: Duration = ENGINE_OP_TIMEOUT.saturating_sub(Duration::from_secs(1));

/// How long a stop that has run for `elapsed` still waits for rotated-out segments.
fn finalize_wait(elapsed: Duration) -> Duration {
    STOP_BUDGET.saturating_sub(elapsed)
}

/// Rotated-out segments whose finalize and join still run on their finalize worker. A
/// stop waits for them: a save lists only joined `seg_` files, and one listed before
/// the join lost a whole segment just before the clip's end.
#[derive(Default)]
struct InFlight {
    n: Mutex<usize>,
    idle: Condvar,
}

/// One rotated-out segment in [`InFlight`]; dropped once its join is done, or with a
/// callback the engine never ran.
struct InFlightTicket(Arc<InFlight>);

impl InFlight {
    fn enter(self: &Arc<Self>) -> InFlightTicket {
        *lock(&self.n) += 1;
        InFlightTicket(self.clone())
    }

    /// Waits up to `limit` for every ticket to drop; false when some are still out.
    fn wait_idle(&self, limit: Duration) -> bool {
        let n = lock(&self.n);
        let (n, _) = self
            .idle
            .wait_timeout_while(n, limit, |n| *n > 0)
            .unwrap_or_else(PoisonError::into_inner);
        *n == 0
    }
}

impl Drop for InFlightTicket {
    fn drop(&mut self) {
        let mut n = lock(&self.0.n);
        *n = n.saturating_sub(1);
        drop(n);
        self.0.idle.notify_all();
    }
}

/// Quarantined buffers exist for diagnosis, not as a permanent archive.
const QUARANTINE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// The cool-down between a give-up and the automatic retry.
const GIVE_UP_RETRY: Duration = Duration::from_secs(60);

/// Media Foundation's sink writer, sample allocator and DXGI device manager do not
/// aggregate the free-threaded marshaler, and tray clicks arrive on the STA UI thread,
/// so every engine-touching operation runs on a fresh MTA thread. Synchronous on
/// purpose: callers read state (`running`, the saved path) right after.
///
/// Bounded as well as confined: a wedged Media Foundation call (WriteSample against an
/// encoder the driver dropped, Finalize against a hung MFT) never returns, and it holds
/// the engine's lock while it hangs. Every caller that waited on that lock inherited
/// the hang: save, pause, a settings change, and Exit (#4, #5). Past the limit the
/// engine is abandoned instead: the in-flight segment is lost, everything already on
/// disk still saves, and the app answers again. The thread is never joined.
pub fn on_mta(
    what: &str,
    work: impl FnOnce() -> Result<(), String> + Send + 'static,
    limit: Duration,
) {
    let (tx, rx) = mpsc::channel();
    spawn_mta(&format!("DejaVu {what}"), move || {
        let result =
            catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|p| Err(payload_text(&*p)));
        let _ = tx.send(result);
    });
    match rx.recv_timeout(limit) {
        Ok(Ok(())) => {}
        // Teardown failing used to abort the save that asked for it, losing a clip
        // whose segments were already safe on disk. Log and let the caller continue.
        Ok(Err(msg)) => log::write(&format!("{what} failed: {msg}")),
        Err(RecvTimeoutError::Timeout) => {
            log::write(&format!("{what} timed out; abandoning the capture engine"))
        }
        Err(RecvTimeoutError::Disconnected) => log::write(&format!("{what} failed: (no result)")),
    }
}

fn payload_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(non-string panic payload)".into())
}

/// A game key to its display name (the library's), set by the bin at startup.
pub type GameNamer = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// What the window's title bar shows, read without the engine lock (see
/// [`ReplayBuffer::status`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BufferStatus {
    pub running: bool,
    /// The user paused it (tray or window); a give-up cool-down is not a pause.
    pub paused_by_user: bool,
    /// Seconds a save made now would hold, at most `window_secs`.
    pub buffered_secs: u32,
    pub window_secs: u32,
    /// The codec the running engine writes; `None` while stopped.
    pub codec: Option<Codec>,
}

const CODEC_NONE: u8 = 0;
const CODEC_H264: u8 = 1;
const CODEC_AV1: u8 = 2;

/// `DEJAVU_TEST_BUFFER_FILL_S=<seconds>` (test-hooks builds only: debug, or `--features
/// test-hooks`): the title bar's fill counts up to this instead of the whole buffer, so
/// an exe test of the full buffer's idle title bar waits seconds, not a minute. Only
/// `status` reads it; saves and pruning keep the real buffer. Read once per process.
fn test_buffer_fill() -> Option<u32> {
    static FILL: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *FILL.get_or_init(|| {
        if !cfg!(any(debug_assertions, feature = "test-hooks")) {
            return None;
        }
        let v = std::env::var("DEJAVU_TEST_BUFFER_FILL_S").ok()?;
        let fill = parse_test_fill(&v);
        match fill {
            Some(s) => log::write(&format!("test hook: the title bar's fill stops at {s} s")),
            None => log::write(&format!("test: DEJAVU_TEST_BUFFER_FILL_S={v} ignored")),
        }
        fill
    })
}

fn codec_code(c: Codec) -> u8 {
    match c {
        Codec::H264 => CODEC_H264,
        Codec::Av1 => CODEC_AV1,
    }
}

fn codec_of(code: u8) -> Option<Codec> {
    match code {
        CODEC_H264 => Some(Codec::H264),
        CODEC_AV1 => Some(Codec::Av1),
        _ => None,
    }
}

/// What an engine start uses: the policy's wish (a game profile, the HDR decision) or
/// the global config. `quality` is the setting, so the title bar can name it; the
/// engine gets `quality.value()`.
#[derive(Debug, Clone, PartialEq)]
pub struct StartParams {
    pub fps: u32,
    pub quality: Quality,
    pub format: CaptureFormat,
    /// The game id of the profile in use; `None` is the global config.
    pub profile: Option<String>,
}

impl StartParams {
    fn global(c: &Config) -> StartParams {
        StartParams {
            fps: c.fps,
            quality: c.quality,
            format: CaptureFormat::Sdr,
            profile: None,
        }
    }
}

/// The format a start builds for a wished one: once HDR is rejected this session, a
/// wished `Hdr10` becomes the SDR format of the display rule, whatever the policy still
/// asks, so no restart rebuilds a poisoned HDR10 writer.
fn start_format(format: CaptureFormat, hdr_rejected: bool) -> CaptureFormat {
    match format {
        CaptureFormat::Hdr10 { sdr_white_nits } if hdr_rejected => {
            engine::sdr_format_for(sdr_white_nits)
        }
        f => f,
    }
}

/// Why `build_engine` built nothing: HDR10 was ruled out on the way (the start then
/// builds the SDR engine), or anything else.
enum Built {
    Hdr(String),
    Other(String),
}

impl From<String> for Built {
    fn from(msg: String) -> Built {
        if is_hdr_poison(&msg) {
            Built::Hdr(msg)
        } else {
            Built::Other(msg)
        }
    }
}

/// An engine error that is the HDR10 encoder being ruled out (`HDR_POISON_TAG`), also
/// behind the rotation's `rotate: ` prefix.
fn hdr_poisoned(message: &str) -> bool {
    is_hdr_poison(message.strip_prefix("rotate: ").unwrap_or(message))
}

type ForegroundSource = Arc<dyn Fn() -> Option<u32> + Send + Sync>;
type DisplaySource = Arc<dyn Fn(isize) -> AdvancedColor + Send + Sync>;
type WindowMonitorSource = Arc<dyn Fn(isize) -> isize + Send + Sync>;

/// Test stand-ins for what the policy thread reads from the system. Unset is the real
/// source.
#[derive(Default)]
struct Sources {
    foreground: RwLock<Option<ForegroundSource>>,
    display: RwLock<Option<DisplaySource>>,
    window_monitor: RwLock<Option<WindowMonitorSource>>,
}

fn read<T: Clone>(l: &RwLock<T>) -> T {
    l.read().unwrap_or_else(PoisonError::into_inner).clone()
}

fn write<T>(l: &RwLock<T>, v: T) {
    *l.write().unwrap_or_else(PoisonError::into_inner) = v;
}

/// What `shutdown` waits for before it clears the buffer directory. Saves and policy
/// restarts are counted apart: only a save in flight writes a clip of its own, so
/// only a save makes the emergency save unnecessary.
#[derive(Default)]
struct Holds {
    saves: usize,
    restarts: usize,
}

impl Holds {
    fn total(&self) -> usize {
        self.saves + self.restarts
    }
}

enum TimerCmd {
    Arm,
    Disarm,
    Quit,
}

/// Everything 1.4 guarded with `gate`.
struct State {
    engine: Option<CaptureEngine>,
    engine_monitor: isize,
    engine_window: isize,
    paths: Option<SegmentPaths>,
    // The live capture writing `paths.audio`. Dropped (finalized) only off the lock:
    // its teardown joins the pump for up to 2 s.
    current_audio: Option<MtaSend<AudioLoopback>>,
    failure: FailureState,
    manually_paused: bool,
    audio_warned: bool,
}

pub(crate) struct Inner {
    config: Arc<RwLock<Config>>,
    buffer_dir: PathBuf,
    segment_seconds: u32,
    on_failed: Arc<dyn Fn(String) + Send + Sync>,
    // Read without the state lock: every UI-thread wait on that lock is a window where
    // a slow engine start or rotation stalls the message pump, and a stalled pump means
    // a queued hotkey save that looks like it did nothing until minutes later.
    running: AtomicBool,
    // Lock-free for the same reason; not persisted, window handles die with a session.
    window_target: AtomicIsize,
    // Mirrors of `State::manually_paused` and the running engine's codec, written next
    // to every change under the state lock and read without it by `status`.
    paused_by_user: AtomicBool,
    codec: AtomicU8,
    // Set by `shutdown`: a give-up cool-down that wakes afterwards must not start a
    // recorder nobody owns any more.
    closed: AtomicBool,
    // Saves and policy restarts in flight. The buffer directory is cleared at shutdown
    // only once both are back to zero: the concat reads the segments long after the
    // engine stopped, and a restart may still be starting an engine.
    saves: Mutex<Holds>,
    saves_done: Condvar,
    // Rotated-out segments still finalizing or joining; a stop waits for them.
    finalizing: Arc<InFlight>,
    // Serializes every engine restart with saves and with each other. Taken before
    // `state`, never after it, and never held across a callback.
    engine_op: Mutex<()>,
    // The segments saves in flight still read (`Picked`): `prune` skips them. Leaf
    // lock: held across one listing and its deletes (file calls only, no other lock,
    // no callback), so a pick and a prune never interleave.
    pins: Mutex<SegmentPins>,
    // One save's stitch at a time: two saves in flight never pick the same clip name.
    // Taken with no other lock held, and only by a save past its engine stop.
    remux_serial: Mutex<()>,
    // `hold_remux_for_test`: while held, each save waits after it resumed the engine
    // and before it stitches. Leaf lock.
    remux_gate: Mutex<RemuxGate>,
    remux_gate_cv: Condvar,
    // The newest stamp a save picked at: what an exit during that save's remux still
    // has to save is what was recorded after it. Leaf lock.
    last_pick: Mutex<Option<NaiveDateTime>>,
    // What the running engine was started with; the title bar reads it, never `state`.
    active: RwLock<StartParams>,
    // The policy's wish for the next start; `None` is the global config.
    wanted: RwLock<Option<StartParams>>,
    // The foreground game as the policy thread last saw it; 0 for none.
    game_pid: AtomicU32,
    // Set by `set_game_pid_for_test`: the policy thread leaves `game_pid` alone.
    game_pid_pinned: AtomicBool,
    // Replaces `DEFAULT_AUDIO_EXCLUDE` in the Discord-name wrappers (tests only).
    discord_override: RwLock<Option<Vec<String>>>,
    // The bin's library names, for the profile switch log; `None` logs the game key.
    game_namer: RwLock<Option<GameNamer>>,
    // The tracks of the last audio capture started; for tests and the log.
    last_tracks: Mutex<TrackSet>,
    // Audio notes already logged this session (one line each, not one per segment).
    audio_notes: Mutex<Vec<String>>,
    sources: Sources,
    pub(crate) policy_wake: Arc<policy::Wake>,
    state: Mutex<State>,
    timer: Mutex<Sender<TimerCmd>>,
    // Stage 4b. Leaf locks: each taken alone, cloned out and dropped before any other
    // lock, snapshot, activation or callback. A toggle never takes `engine_op` or
    // `state`.
    apps: RwLock<AppMap>,
    apps_loaded: RwLock<Loaded>,
    // Where `apps.json` lives (`paths::data_dir`, or a test's directory).
    apps_dir: Arc<RwLock<PathBuf>>,
    // The one live channel between toggles and the running capture.
    live: Arc<LiveApps>,
    // The captured game's key at the last plan, for toggles (which read no process).
    game_key: RwLock<Option<String>>,
    // Track 1's route at the last plan, for `track_one_status`.
    last_route: RwLock<Option<TrackOne>>,
    // Pids posted on the sum's join channel since the last plan, so a session event
    // never starts a second activation for an app already joining.
    joins_posted: Mutex<Vec<u32>>,
    watcher: Mutex<Option<SessionWatcher>>,
    writer: Arc<AppsWriter>,
    // `pause_after_plan_for_test`: the audio start sleeps this long between its plan
    // and its start.
    plan_pause_ms: AtomicU64,
    // One `publish_keys` at a time. Held only across leaf reads and writes, and never
    // taken with a leaf lock held.
    publish: Mutex<()>,
    // `pause_before_publish_for_test`: each plan sleeps this long before it publishes
    // the live keys.
    publish_pause_ms: AtomicU64,
    // Bumped by every change of `apps` (`change_map`, `set_data_dir_for_test`): the
    // cycle thread holds a toggle's ask until it stops moving (`MapSettle`).
    map_gen: AtomicU64,
    // The map the running segment's audio was planned with, recorded when the plan is
    // made (not once its devices are up), and None while no segment's audio runs. A
    // toggle's ask is dropped when the map is back to it (`ask_step`). Leaf lock: read
    // by cloning, never held while another lock is taken.
    planned_map: RwLock<Option<AppMap>>,
    // True while no `apps.json` was ever written: the map follows `discordTrack`
    // (`follow_discord_track`) until the first change writes the file.
    apps_derived: AtomicBool,
    // `plan_as_stranger_for_test`: the pid route planning treats as DejaVu's
    // (`u32::MAX`: this process). Read only in test-hooks builds.
    self_pid_for_test: AtomicU32,
}

thread_local! {
    // `lock_counts_for_test`: this thread's acquisitions of `engine_op` and `state`
    // through the helpers below (per thread, so the policy and cycle threads' own
    // polls never show up in a test of what one call takes).
    static LOCK_COUNTS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

fn count_lock(engine_op: bool) {
    LOCK_COUNTS.with(|c| {
        let (e, s) = c.get();
        c.set(if engine_op { (e + 1, s) } else { (e, s + 1) });
    });
}

impl Inner {
    fn engine_op(&self) -> std::sync::MutexGuard<'_, ()> {
        count_lock(true);
        lock(&self.engine_op)
    }

    fn engine_op_for(&self, d: Duration) -> Option<std::sync::MutexGuard<'_, ()>> {
        count_lock(true);
        lock_for(&self.engine_op, d)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        count_lock(false);
        lock(&self.state)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.writer.stop();
    }
}

/// How many times the apps writer retries a rename that failed with a sharing
/// violation (an editor or a scanner holding `apps.json`), and how far apart.
const APPS_WRITE_TRIES: u32 = 3;
const APPS_WRITE_RETRY: Duration = Duration::from_millis(100);
/// How long the apps writer waits before it tries a map again whose write failed (a
/// newer map, a flush or the exit wakes it sooner).
const APPS_WRITE_AGAIN: Duration = Duration::from_secs(1);
/// The longest `shutdown` waits for the apps writer to put the newest map on disk.
const APPS_FLUSH: Duration = Duration::from_secs(1);

/// The dedicated `apps.json` writer: a toggle pushes the map and returns; this worker
/// writes the newest one only (`apps::WriterQueue`).
#[derive(Default)]
struct AppsWriter {
    queue: Mutex<apps::WriterQueue>,
    // Signalled on a push and on quit.
    wake: Condvar,
    // Signalled after each write attempt.
    done: Condvar,
    quit: AtomicBool,
    // `apps_loaded` was `Broken`: saves keep the last good backup.
    broken: AtomicBool,
}

impl AppsWriter {
    fn push(&self, m: AppMap) {
        lock(&self.queue).push(m);
        self.wake.notify_all();
    }

    /// Waits until the newest map is on disk, at most `limit`. True when it is. A map
    /// whose write failed is tried again now, not at the writer's next wake-up.
    fn flush(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut q = lock(&self.queue);
        self.wake.notify_all();
        while q.dirty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            q = self
                .done
                .wait_timeout(q, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn stop(&self) {
        self.quit.store(true, Ordering::SeqCst);
        self.wake.notify_all();
    }

    /// The worker body: one write per wake, the newest map only. A map whose write
    /// failed goes back into the queue and is tried again every `APPS_WRITE_AGAIN`
    /// until it is written or a newer one replaces it, so a toggle is never dropped
    /// while the process lives; at exit it gets one last try.
    fn run(&self, dir: &RwLock<PathBuf>) {
        // The generation whose failure was logged: one line per map, not per retry.
        let mut logged = 0u64;
        loop {
            let job = {
                let mut q = lock(&self.queue);
                loop {
                    if let Some(job) = q.take() {
                        break Some(job);
                    }
                    if self.quit.load(Ordering::SeqCst) {
                        break None;
                    }
                    q = self
                        .wake
                        .wait_timeout(q, Duration::from_secs(1))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            };
            let Some((generation, map)) = job else {
                return;
            };
            let dir = read(dir);
            let keep_backup = !self.broken.load(Ordering::SeqCst);
            let mut result = Ok(());
            for attempt in 0..=APPS_WRITE_TRIES {
                result = apps::save(&map, &dir, keep_backup);
                match &result {
                    Err(e) if attempt < APPS_WRITE_TRIES && sharing_violation(e) => {
                        thread::sleep(APPS_WRITE_RETRY)
                    }
                    _ => break,
                }
            }
            let mut q = lock(&self.queue);
            match result {
                Ok(()) => q.written(generation),
                Err(e) => {
                    if logged != generation {
                        logged = generation;
                        log::write(&format!(
                            "apps: could not write apps.json: {e}; trying again"
                        ));
                    }
                    q.put_back(generation, map);
                    if self.quit.load(Ordering::SeqCst) {
                        // That was the last try.
                        drop(q);
                        self.done.notify_all();
                        return;
                    }
                    self.done.notify_all();
                    q = self
                        .wake
                        .wait_timeout(q, APPS_WRITE_AGAIN)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
            drop(q);
            self.done.notify_all();
        }
    }
}

/// `ERROR_SHARING_VIOLATION` (32) or `ERROR_ACCESS_DENIED` (5), which a rename onto a
/// file another process holds open returns.
fn sharing_violation(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32) | Some(5))
}

/// What a toggle asks of the running capture, besides the new keys and mutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleAsk {
    /// Off: the guard's hit at its next check asks for the rotation.
    Nothing,
    /// Mix on the sum route: the app's session root joins the sum at once.
    Join,
    /// Own, or Mix off the sum route: the next segment's route and tracks hold it.
    Rotate,
    /// Own on the sum route: it joins track 1 at once and gets its track next segment.
    JoinAndRotate,
}

fn toggle_ask(to: AppState, on_sum: bool) -> ToggleAsk {
    match (to, on_sum) {
        (AppState::Off, _) => ToggleAsk::Nothing,
        (AppState::Mix, true) => ToggleAsk::Join,
        (AppState::Mix, false) | (AppState::Own, false) => ToggleAsk::Rotate,
        (AppState::Own, true) => ToggleAsk::JoinAndRotate,
    }
}

/// A toggle's ask waits until the app map has not changed for this long, so a run of
/// toggles is planned once, from the map it ends with.
const TOGGLE_SETTLE: Duration = Duration::from_millis(500);

/// What the cycle thread does with a toggle's ask (`LiveApps::rotate_wanted`) at one
/// poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskStep {
    /// No ask.
    Idle,
    /// Asked, but inside the early-rotation gap or while toggles still come.
    Wait,
    /// The map is the one the running segment was planned with: nothing to do.
    Drop,
    /// Start a new segment early.
    Rotate,
}

fn ask_step(asked: bool, planned_matches: bool, gap_ok: bool, settled: bool) -> AskStep {
    match (asked, planned_matches, gap_ok && settled) {
        (false, _, _) => AskStep::Idle,
        (true, true, _) => AskStep::Drop,
        (true, false, true) => AskStep::Rotate,
        (true, false, false) => AskStep::Wait,
    }
}

/// When the app map last changed, as the cycle thread sees it: the map's generation
/// (`Inner::map_gen`) at each poll.
#[derive(Debug, Clone, Copy)]
struct MapSettle {
    generation: u64,
    since: Instant,
}

impl MapSettle {
    fn new(generation: u64, now: Instant) -> MapSettle {
        MapSettle {
            generation,
            since: now,
        }
    }

    /// True when the map was at `generation` for `TOGGLE_SETTLE` or longer at `now`.
    fn settled(&mut self, generation: u64, now: Instant) -> bool {
        if generation != self.generation {
            self.generation = generation;
            self.since = now;
        }
        now.saturating_duration_since(self.since) >= TOGGLE_SETTLE
    }
}

/// While no `apps.json` was ever written (`Loaded::Missing` and no change since), the
/// map is derived from config and follows it: its Discord state is `discordTrack`'s
/// (the same rule as `apps::initial`), so a `discordTrack` changed after start still
/// counts, and the first `apps.json` written holds it.
fn follow_discord_track(m: &mut AppMap, c: &Config) {
    m.discord = apps::initial(c).discord;
}

/// Whether the Discord client `key` records its own track: its state in the user's map,
/// or for a test's stand-in (not a Discord name to the core) the Discord state.
fn discord_own(map: &AppMap, c: &Config, key: &str) -> bool {
    if discord_keys().iter().any(|d| d == key) {
        apps::state_of(map, c, key, false) == AppState::Own
    } else {
        map.discord == DiscordState::Own
    }
}

/// `live.k_keys` and `live.muted` for `map`, the user's map (`route_map` is it with a
/// test's Discord stand-ins Off): K's keys for the guard and for joins, and the keys
/// whose own track writes silence. Those are the Off ones; a Discord client is always
/// in K and is muted unless it is set to Own. A function of the map alone, so
/// whichever map is published last decides both.
fn live_keys(
    map: &AppMap,
    route_map: &AppMap,
    c: &Config,
    game: Option<&str>,
    discord_like: &[String],
) -> (Vec<String>, std::collections::BTreeSet<String>) {
    let k_keys = audio_route::kept_out_keys(route_map, c, game);
    let muted = k_keys
        .iter()
        .filter(|k| {
            if discord_like.contains(k) {
                return !discord_own(map, c, k);
            }
            apps::route_state(
                route_map,
                c,
                k,
                game == Some(k.as_str()),
                audio_route::SUM_ROUTE_VERIFIED,
            ) == AppState::Off
        })
        .cloned()
        .collect();
    (k_keys, muted)
}

/// The output devices set to their own track (`extra_audio_tracks`), as `(id, friendly
/// name)` in the config's order: connected outputs only, never the default device (it
/// is the mix), each name once.
fn device_tracks_of(ids: &[String], outputs: &[OutputDevice]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for id in ids {
        let Some(d) = outputs.iter().find(|o| same_id(&o.id, id)) else {
            continue;
        };
        if !d.is_default && !out.iter().any(|(_, n)| *n == d.name) {
            out.push((d.id.clone(), d.name.clone()));
        }
    }
    out
}

/// The endpoint id behind each planned `Device` track (`AudioPlan::devices`).
/// `plan_slots` titles the devices in the order given and keeps the first ones, and a
/// track set keeps one kind in insertion order, so the Device tracks pair with the
/// devices in order.
fn device_track_ids(
    tracks: &TrackSet,
    devices: &[(String, String)],
) -> Vec<(tracks::Track, String)> {
    tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Device)
        .zip(devices)
        .map(|(t, (id, _))| (t.clone(), id.clone()))
        .collect()
}

/// A clone of the running pump's join sender, the lock dropped at once.
fn com_lock_clone(m: &Mutex<Option<Sender<u32>>>) -> Option<Sender<u32>> {
    lock(m).clone()
}

/// What a ticked extra device recorded whole is checked for: every Discord client and
/// every key kept out of track 1, without the markers that name no process.
fn extras_keep_out(discord: &[String], k_keys: &[String]) -> Vec<String> {
    let mut out = discord.to_vec();
    for k in k_keys {
        if k != audio_route::UNLISTED_OFF
            && k != apps::SYSTEM_SOUNDS_KEY
            && !out
                .iter()
                .any(|n| apps::app_key(n).as_deref() == Some(k.as_str()))
        {
            out.push(k.clone());
        }
    }
    out
}

/// The status line while track 1 is held: the apps a fail-closed route cannot
/// separate, by title, or why else it is held.
fn track_one_status_text(route: Option<&TrackOne>, map: &AppMap) -> String {
    let title = |k: &String| {
        map.apps
            .get(k)
            .and_then(|e| e.title.clone())
            .unwrap_or_else(|| k.clone())
    };
    match route {
        Some(TrackOne::FailClosed { held, .. }) if !held.is_empty() => {
            let names: Vec<String> = held.iter().map(title).collect();
            format!(
                "Track 1 paused: {} {} off and cannot be separated",
                names.join(", "),
                if names.len() == 1 { "is" } else { "are" }
            )
        }
        Some(TrackOne::FailClosed { .. }) => {
            "Track 1 paused: the apps kept out of it cannot be separated".into()
        }
        _ => "Track 1 paused: the apps kept out of it could not be checked".into(),
    }
}

/// Appends each of `from` not yet in `v`.
fn push_new(v: &mut Vec<u32>, from: Vec<u32>) {
    for p in from {
        if !v.contains(&p) {
            v.push(p);
        }
    }
}

/// The Discord clients' keys.
fn discord_keys() -> Vec<String> {
    config::DEFAULT_AUDIO_EXCLUDE
        .iter()
        .filter_map(|d| apps::app_key(d))
        .collect()
}

/// One in-flight save, registered with the buffer so `shutdown` waits for it before
/// deleting the segments it reads. Released on drop.
pub struct SaveGuard {
    inner: Arc<Inner>,
    restart: bool,
}

impl Drop for SaveGuard {
    fn drop(&mut self) {
        let mut n = lock(&self.inner.saves);
        if self.restart {
            n.restarts = n.restarts.saturating_sub(1);
        } else {
            n.saves = n.saves.saturating_sub(1);
        }
        drop(n);
        self.inner.saves_done.notify_all();
    }
}

/// The segments one save stitches, oldest first, pinned against `prune` until it drops:
/// on every path out of the save, an error or a panic's unwind included. `stamp` is the
/// pick's moment (the press, give or take the finalize), which names the clip.
struct Picked {
    inner: Arc<Inner>,
    segments: Vec<PathBuf>,
    stamp: NaiveDateTime,
}

/// `hold_remux_for_test`'s gate.
#[derive(Default)]
struct RemuxGate {
    held: bool,
    waiting: usize,
}

/// The longest a save waits at a test's remux gate: a forgotten hold never wedges it.
const REMUX_GATE_CAP: Duration = Duration::from_secs(30);

/// `hold_remux_for_test`'s hold; dropping it lets the waiting saves stitch.
pub struct RemuxHold {
    inner: Arc<Inner>,
}

impl Drop for RemuxHold {
    fn drop(&mut self) {
        lock(&self.inner.remux_gate).held = false;
        self.inner.remux_gate_cv.notify_all();
    }
}

impl Drop for Picked {
    fn drop(&mut self) {
        lock(&self.inner.pins).unpin(&self.segments);
    }
}

/// `hold_engine_op_for_test`'s hold: `engine_op` taken and a save registered, as a save
/// in flight has them. Dropping it releases both, the lock first.
pub struct EngineOpGuard {
    release: Option<Sender<()>>,
    holder: Option<thread::JoinHandle<()>>,
    _save: Option<SaveGuard>,
}

impl Drop for EngineOpGuard {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(h) = self.holder.take() {
            let _ = h.join();
        }
    }
}

/// The replay buffer handle: cheap to clone, shared between the hotkey thread, the
/// tray and the workers.
#[derive(Clone)]
pub struct ReplayBuffer {
    inner: Arc<Inner>,
}

impl ReplayBuffer {
    pub fn new(
        config: Arc<RwLock<Config>>,
        buffer_dir: PathBuf,
        segment_seconds: u32,
        on_failed: Arc<dyn Fn(String) + Send + Sync>,
    ) -> ReplayBuffer {
        let segment_seconds = segment_seconds.max(1);
        // Leftovers from a previous session are NOT cleared here: they are a crashed
        // session's buffer, and recovery turns them into a saved clip.
        if let Err(e) = prepare_dirs(&buffer_dir) {
            // An unwritable LocalAppData (quota, roaming profile offline) must not kill
            // startup here with no UI: every segment start will report it instead.
            log::write(&format!("buffer directory unavailable: {e}"));
        }

        let (tx, rx) = mpsc::channel();
        let active = StartParams::global(&config.read().unwrap_or_else(PoisonError::into_inner));
        let apps_dir = paths::data_dir();
        let (map, loaded) = {
            let c = config.read().unwrap_or_else(PoisonError::into_inner);
            apps::load(&apps_dir, &c)
        };
        let derived = matches!(loaded, Loaded::Missing);
        let writer = Arc::new(AppsWriter::default());
        writer
            .broken
            .store(matches!(loaded, Loaded::Broken { .. }), Ordering::SeqCst);
        let live = Arc::new(LiveApps::default());
        let watcher = SessionWatcher::start();
        *live
            .sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(watcher.reader());
        let inner = Arc::new(Inner {
            config,
            buffer_dir,
            segment_seconds,
            on_failed,
            running: AtomicBool::new(false),
            window_target: AtomicIsize::new(0),
            paused_by_user: AtomicBool::new(false),
            codec: AtomicU8::new(CODEC_NONE),
            closed: AtomicBool::new(false),
            saves: Mutex::new(Holds::default()),
            saves_done: Condvar::new(),
            finalizing: Arc::default(),
            engine_op: Mutex::new(()),
            pins: Mutex::new(SegmentPins::default()),
            remux_serial: Mutex::new(()),
            remux_gate: Mutex::new(RemuxGate::default()),
            remux_gate_cv: Condvar::new(),
            last_pick: Mutex::new(None),
            active: RwLock::new(active),
            wanted: RwLock::new(None),
            game_pid: AtomicU32::new(0),
            game_pid_pinned: AtomicBool::new(false),
            discord_override: RwLock::new(None),
            game_namer: RwLock::new(None),
            last_tracks: Mutex::new(TrackSet::default()),
            audio_notes: Mutex::new(Vec::new()),
            sources: Sources::default(),
            policy_wake: Arc::new(policy::Wake::default()),
            state: Mutex::new(State {
                engine: None,
                engine_monitor: 0,
                engine_window: 0,
                paths: None,
                current_audio: None,
                failure: FailureState::default(),
                manually_paused: false,
                audio_warned: false,
            }),
            timer: Mutex::new(tx),
            apps: RwLock::new(map),
            apps_loaded: RwLock::new(loaded),
            apps_dir: Arc::new(RwLock::new(apps_dir)),
            live,
            game_key: RwLock::new(None),
            last_route: RwLock::new(None),
            joins_posted: Mutex::new(Vec::new()),
            watcher: Mutex::new(None),
            writer,
            plan_pause_ms: AtomicU64::new(0),
            publish: Mutex::new(()),
            publish_pause_ms: AtomicU64::new(0),
            map_gen: AtomicU64::new(0),
            planned_map: RwLock::new(None),
            apps_derived: AtomicBool::new(derived),
            self_pid_for_test: AtomicU32::new(u32::MAX),
        });
        // A new session on the sum route joins it at once (`spawn_join` admits it or
        // not). Runs on the watcher's worker with no lock held; Weak, so the watcher
        // never keeps a dropped buffer alive. When the buffer's last handle goes
        // while this runs, the watcher is dropped here, on its own worker: its stop
        // then returns at once instead of waiting for the thread it runs on.
        let weak = Arc::downgrade(&inner);
        watcher.on_change(Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                ReplayBuffer { inner }.post_new_sessions();
            }
        }));
        *lock(&inner.watcher) = Some(watcher);
        {
            let (writer, dir) = (Arc::clone(&inner.writer), Arc::clone(&inner.apps_dir));
            spawn_mta("DejaVu apps writer", move || {
                dejavu_core::panic::contained("apps writer", || writer.run(&dir));
            });
        }
        let me = ReplayBuffer {
            inner: Arc::clone(&inner),
        };
        me.publish_keys();

        // Weak: the timer must not keep a dropped buffer alive. Ticks run on this one
        // thread and never overlap, so `cycle` never blocks on anything unbounded.
        let weak = Arc::downgrade(&inner);
        let period = Duration::from_secs(segment_seconds as u64);
        spawn_mta("DejaVu cycle", move || timer_loop(rx, weak, period));
        policy::spawn(Arc::downgrade(&inner));
        ReplayBuffer { inner }
    }

    pub(crate) fn from_inner(inner: Arc<Inner>) -> ReplayBuffer {
        ReplayBuffer { inner }
    }

    /// Set by `shutdown`; nothing starts afterwards.
    pub(crate) fn closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// What the running (or last) engine was started with. Never takes the state lock.
    pub fn active(&self) -> StartParams {
        read(&self.inner.active)
    }

    /// The policy's wish for every following start; `None` returns to the global
    /// config. Takes effect at the next start or restart.
    pub fn set_wanted(&self, w: Option<StartParams>) {
        write(&self.inner.wanted, w);
    }

    /// The policy's current wish; `None` is the global config.
    pub(crate) fn wanted(&self) -> Option<StartParams> {
        read(&self.inner.wanted)
    }

    /// Saves registered right now (policy restarts not counted). A cheap hint for the
    /// policy to skip a poll; nothing depends on it for correctness.
    pub fn saves_in_flight(&self) -> usize {
        lock(&self.inner.saves).saves
    }

    /// The foreground game's pid as the policy thread last saw it; 0 for none yet.
    pub fn game_pid(&self) -> u32 {
        self.inner.game_pid.load(Ordering::SeqCst)
    }

    /// The policy thread's update; ignored once a test pinned the pid.
    pub(crate) fn set_game_pid(&self, pid: u32) {
        if !self.inner.game_pid_pinned.load(Ordering::SeqCst) {
            self.inner.game_pid.store(pid, Ordering::SeqCst);
        }
    }

    /// Pins `game_pid` for a test: the policy thread no longer overwrites it.
    #[doc(hidden)]
    pub fn set_game_pid_for_test(&self, pid: u32) {
        self.inner.game_pid_pinned.store(true, Ordering::SeqCst);
        self.inner.game_pid.store(pid, Ordering::SeqCst);
    }

    /// Registers how a game key becomes the name the library shows (`None` removes it).
    /// The policy log reads it; it never takes a lock the hook might take.
    pub fn set_game_namer(&self, f: Option<GameNamer>) {
        write(&self.inner.game_namer, f);
    }

    /// The display name of a game key: the registered hook's, else the key itself. The
    /// hook runs with no buffer lock held.
    pub fn game_label(&self, key: &str) -> String {
        let hook = read(&self.inner.game_namer);
        hook.map_or_else(|| key.to_owned(), |f| f(key))
    }

    /// The Discord clients (`config::discord_names`), or a test's stand-in names.
    pub(crate) fn discord_names(&self) -> Vec<String> {
        read(&self.inner.discord_override).unwrap_or_else(config::discord_names)
    }

    /// `config::mix_exclude` with [`Self::discord_names`] for the Discord clients.
    pub(crate) fn mix_exclude(&self, c: &Config) -> Vec<String> {
        let mut out = self.discord_names();
        out.extend(config::custom_excludes(c));
        out
    }

    /// `config::game_excluded` with [`Self::discord_names`] for the Discord clients.
    pub(crate) fn game_excluded(&self, c: &Config) -> Vec<String> {
        self.mix_exclude(c)
    }

    /// Lets a test stand a child process in for Discord. Never called by the app.
    #[doc(hidden)]
    pub fn set_discord_names_for_test(&self, names: Vec<String>) {
        write(&self.inner.discord_override, Some(names));
        self.publish_keys();
    }

    /// Takes `engine_op` and registers a save, as a save in flight does, until the
    /// guard drops.
    #[doc(hidden)]
    pub fn hold_engine_op_for_test(&self) -> EngineOpGuard {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let inner = self.inner.clone();
        let holder = thread::spawn(move || {
            let _op = inner.engine_op();
            let _ = ready_tx.send(());
            let _ = release_rx.recv();
        });
        let _ = ready_rx.recv();
        EngineOpGuard {
            release: Some(release),
            holder: Some(holder),
            _save: self.hold_save(),
        }
    }

    /// The foreground pid the policy thread reads, instead of the real one.
    #[doc(hidden)]
    pub fn set_foreground_source(&self, f: Box<dyn Fn() -> Option<u32> + Send + Sync>) {
        write(&self.inner.sources.foreground, Some(Arc::from(f)));
    }

    /// A monitor's colour state, instead of the display's.
    #[doc(hidden)]
    pub fn set_display_source(&self, f: Box<dyn Fn(isize) -> AdvancedColor + Send + Sync>) {
        write(&self.inner.sources.display, Some(Arc::from(f)));
    }

    /// The monitor a window is on, instead of `MonitorFromWindow`.
    #[doc(hidden)]
    pub fn set_window_monitor_source(&self, f: Box<dyn Fn(isize) -> isize + Send + Sync>) {
        write(&self.inner.sources.window_monitor, Some(Arc::from(f)));
    }

    /// The foreground pid: the test source when one is set, else the real one.
    pub(crate) fn foreground_pid(&self) -> u32 {
        match read(&self.inner.sources.foreground) {
            Some(f) => f().unwrap_or(0),
            None => native::foreground_pid(),
        }
    }

    /// A monitor's colour state: the test source when one is set, else the display's.
    pub(crate) fn display_color(&self, monitor: isize) -> AdvancedColor {
        match read(&self.inner.sources.display) {
            Some(f) => f(monitor),
            None => crate::display::advanced_color(monitor),
        }
    }

    /// The monitor a window is on: the test source when one is set, else the real one.
    pub(crate) fn window_monitor(&self, window: isize) -> isize {
        match read(&self.inner.sources.window_monitor) {
            Some(f) => f(window),
            None => crate::display::monitor_of_window(window),
        }
    }

    /// The monitor the running engine records, without waiting: `None` while a start,
    /// stop or rotation holds the state lock (the policy keeps its last reading), 0
    /// while no engine runs.
    pub(crate) fn engine_monitor_now(&self) -> Option<isize> {
        let st = match self.inner.state.try_lock() {
            Ok(st) => st,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(if st.engine.is_some() {
            st.engine_monitor
        } else {
            0
        })
    }

    /// The format the running engine records (what it built, which can be less than
    /// what was asked); `None` while none runs. For tests.
    #[doc(hidden)]
    pub fn engine_format(&self) -> Option<CaptureFormat> {
        self.state().engine.as_ref().map(CaptureEngine::format)
    }

    /// The newest recorded frame, for the screenshot hotkey. The buffer lock is held
    /// only to find the engine; the copy waits for no save, restart or rotation, and
    /// none of them waits for it. `Err` when no engine runs (paused, given up, or a
    /// save between its stop and its restart) or it has no frame yet.
    pub fn snapshot(&self) -> Result<crate::imaging::Rgba, String> {
        let shot = self.state().engine.as_ref().map(CaptureEngine::snapshotter);
        match shot {
            Some(s) => s.take(),
            None => Err("nothing is recording".into()),
        }
    }

    /// Engine errors in a row toward the give-up. For tests.
    #[doc(hidden)]
    pub fn consecutive_failures(&self) -> u32 {
        self.state().failure.consecutive_failures
    }

    /// A restart the capture policy asked for (a profile or HDR switch). Registered
    /// with `shutdown` like a save, and serialized with saves and every other restart
    /// through `engine_op`. Does nothing, and returns false, once shutdown began or
    /// while the buffer is not running (paused, given up, or a save is between its
    /// stop and its start: that save's start picks up the new wish).
    pub fn policy_restart(&self, why: &str) -> bool {
        let Some(_hold) = self.hold_restart() else {
            return false;
        };
        let _op = self.inner.engine_op();
        if !self.running() || self.closed() {
            return false;
        }
        // A save that ran between the policy's check and here already started the
        // wished engine (its start reads the wish): one restart, not two.
        if self.active() == self.wished_params() {
            log::write(&format!("policy: {why}: already running as wished"));
            return true;
        }
        log::write(&format!("policy: {why}"));
        self.restart_locked();
        true
    }

    /// What the next start uses: the policy's wish or the global config, with the
    /// format mapped as `start_core` maps it.
    fn wished_params(&self) -> StartParams {
        let mut p = read(&self.inner.wanted).unwrap_or_else(|| StartParams::global(&self.config()));
        p.format = start_format(p.format, engine::hdr_rejected());
        p
    }

    /// A snapshot, deliberately lock-free.
    pub fn running(&self) -> bool {
        self.inner.running.load(Ordering::SeqCst)
    }

    /// The title bar's snapshot. Never takes the state lock, so it never waits behind
    /// a 6 s engine op: atomics, one directory listing and the config read lock.
    pub fn status(&self) -> BufferStatus {
        // The config read guard ends with this statement, before the test hook can log.
        let buffer_minutes = self.config().buffer_minutes;
        let window_secs = status_window_secs(buffer_minutes, test_buffer_fill());
        let starts = list_buffer_starts(&self.inner.buffer_dir);
        BufferStatus {
            running: self.running(),
            paused_by_user: self.inner.paused_by_user.load(Ordering::SeqCst),
            buffered_secs: buffered_secs(&starts, now(), window_secs, self.inner.segment_seconds),
            window_secs,
            codec: codec_of(self.inner.codec.load(Ordering::SeqCst)),
        }
    }

    /// Holds the state lock for `d`, calling `on_held` once it is taken. For tests of
    /// what must not wait on it.
    #[doc(hidden)]
    pub fn hold_state_for_test(&self, d: Duration, on_held: impl FnOnce()) {
        let _st = self.state();
        on_held();
        thread::sleep(d);
    }

    /// Pins capture to one window for this session (0 returns to the configured
    /// display or auto target).
    pub fn set_window_target(&self, window: isize) {
        self.inner.window_target.store(window, Ordering::SeqCst);
        self.restart();
    }

    /// The monitor the engine records now; 0 while none runs (or a window is the
    /// target). For tests.
    #[doc(hidden)]
    pub fn engine_monitor(&self) -> isize {
        let st = self.state();
        if st.engine.is_some() {
            st.engine_monitor
        } else {
            0
        }
    }

    pub fn window_target(&self) -> isize {
        self.inner.window_target.load(Ordering::SeqCst)
    }

    pub fn start(&self) {
        self.start_with(false);
    }

    /// A start on behalf of a restart or a save: a user pause that landed since the
    /// caller's stop wins, and the buffer stays stopped.
    fn resume(&self) {
        self.start_with(true);
    }

    fn start_with(&self, resume: bool) {
        let me = self.clone();
        on_mta(
            "start",
            move || {
                me.start_core(resume);
                Ok(())
            },
            ENGINE_OP_TIMEOUT,
        );
    }

    /// The user's pause: suppresses the automatic cool-down retry too.
    pub fn pause(&self) {
        {
            let mut st = self.state();
            st.manually_paused = true;
            self.inner.paused_by_user.store(true, Ordering::SeqCst);
        }
        self.stop();
    }

    pub fn stop(&self) {
        let me = self.clone();
        on_mta(
            "stop",
            move || {
                me.stop_core();
                Ok(())
            },
            ENGINE_OP_TIMEOUT,
        );
    }

    /// Applies changed settings by starting a fresh segment chain. A paused buffer
    /// stays paused; the new settings take effect on the next start. Waits for a
    /// running save's stop or start, or another restart, first: at most
    /// [`RESTART_WORST_CASE`] each.
    pub fn restart(&self) {
        let _op = self.inner.engine_op();
        self.restart_locked();
    }

    /// `restart`'s body; the caller holds `engine_op`. A pause that lands between the
    /// stop and the start keeps the buffer stopped: `pause` does not take `engine_op`,
    /// so the start checks for it under the state lock.
    fn restart_locked(&self) {
        let was_running = self.running();
        self.stop();
        if was_running {
            self.resume();
        }
    }

    /// The tracks of the last audio capture started (empty before the first). For tests.
    #[doc(hidden)]
    pub fn last_audio_tracks(&self) -> TrackSet {
        lock(&self.inner.last_tracks).clone()
    }

    /// The running capture's opened extra devices and the ones muted since, by name;
    /// `None` while no capture runs. For tests.
    #[doc(hidden)]
    pub fn current_audio_extras(&self) -> Option<(Vec<String>, Vec<String>)> {
        let st = self.state();
        st.current_audio
            .as_ref()
            .map(|a| (a.0.extra_names(), a.0.muted_extras()))
    }

    /// Whether the running capture's mix guard asked for a new segment. Never waits:
    /// false while a start, stop or rotation holds the state lock.
    fn audio_wants_new_segment(&self) -> bool {
        let st = match self.inner.state.try_lock() {
            Ok(st) => st,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        st.current_audio
            .as_ref()
            .is_some_and(|a| a.0.wants_new_segment())
    }

    /// Logs `line` the first time this buffer sees it.
    fn note_once(&self, line: String) {
        let mut notes = lock(&self.inner.audio_notes);
        if notes.contains(&line) {
            return;
        }
        notes.push(line.clone());
        drop(notes);
        log::write(&line);
    }

    /// What one segment's audio records (stage 4b): track 1's route from the apps kept
    /// out of it (`audio_route::plan_track_one`), the Own app tracks, the Discord track
    /// and the Mix copy. The app map and the watcher's snapshot are cloned out of their
    /// leaf locks and a fresh process list is read; no lock is held across them. The
    /// plan publishes `live.k_keys` and `live.muted` (always from the map as it is
    /// then, `publish_keys`), then reads the map again: a toggle that landed in between
    /// rebuilds the plan once. One that lands during that second plan is not planned
    /// for, and is not missed either: the live keys hold it, so the guard hits at its
    /// first check (Off) or the toggle's own ask rotates (Mix, Own).
    fn audio_plan(&self, window: isize) -> AudioPlan {
        self.audio_plan_map(window).0
    }

    /// `audio_plan`, with the app map the plan was made from.
    fn audio_plan_map(&self, window: isize) -> (AudioPlan, AppMap) {
        lock(&self.inner.joins_posted).clear();
        // An ask from before this plan is answered by it (a toggle while paused, or
        // one a save's restart overtook); one that lands from here on stays set.
        self.inner.live.rotate_wanted.store(false, Ordering::SeqCst);
        let map = self.app_map();
        let plan = self.plan_audio(&map, window);
        let now = self.app_map();
        if now == map {
            return (plan, map);
        }
        (self.plan_audio(&now, window), now)
    }

    /// The pid route planning treats as DejaVu's: this process, or the test's stand-in
    /// (`plan_as_stranger_for_test`, test-hooks builds only).
    fn self_pid(&self) -> u32 {
        let pid = self.inner.self_pid_for_test.load(Ordering::SeqCst);
        if cfg!(any(debug_assertions, feature = "test-hooks")) && pid != u32::MAX {
            pid
        } else {
            std::process::id()
        }
    }

    /// Tests only (debug or `--features test-hooks` builds; a shipped build ignores
    /// it): this buffer's route planning treats no process as DejaVu, so the children
    /// a gated test starts (its stand-ins, members and tones) are planned as any app
    /// would be, instead of as DejaVu's own tree. Mid-segment joins take
    /// `audio::join_self_pid_for_test` (process-wide) for the same. The test process
    /// itself is still never a member while one of its children is kept out (its tree
    /// holds a kept-out pid), so a test plays every tone it wants recorded from a
    /// child. False when the build has no test hooks.
    #[doc(hidden)]
    pub fn plan_as_stranger_for_test(&self) -> bool {
        if !cfg!(any(debug_assertions, feature = "test-hooks")) {
            return false;
        }
        self.inner.self_pid_for_test.store(0, Ordering::SeqCst);
        true
    }

    /// The map route planning reads: the user's, with a test's Discord stand-ins Off,
    /// so they are kept out as a Discord client is (`set_discord_names_for_test`).
    fn route_map(&self, map: &AppMap) -> AppMap {
        let mut m = map.clone();
        if let Some(names) = read(&self.inner.discord_override) {
            for k in names.iter().filter_map(|n| apps::app_key(n)) {
                m.apps.insert(
                    k,
                    apps::AppEntry {
                        state: AppState::Off,
                        pinned: false,
                        title: None,
                    },
                );
            }
        }
        m
    }

    /// The Discord clients' keys, a test's stand-ins included.
    fn discord_like_keys(&self) -> Vec<String> {
        let mut out = discord_keys();
        for k in read(&self.inner.discord_override)
            .iter()
            .flatten()
            .filter_map(|n| apps::app_key(n))
        {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        out
    }

    /// Publishes `live.k_keys` and `live.muted` (`live_keys`) and `live.listed`
    /// (`audio_route::listed_on_keys`) from the app map as it is now, read here and
    /// never handed in: the plan and every toggle call this, one at a time, so
    /// whichever comes last publishes the newest map and an older map's keys can never
    /// land over a newer one's. Leaf locks under `publish`, each taken alone.
    fn publish_keys(&self) {
        let c = self.config().clone();
        let discord = self.discord_like_keys();
        let _one = lock(&self.inner.publish);
        let map = self.app_map();
        let route_map = self.route_map(&map);
        let game = read(&self.inner.game_key);
        let (k_keys, muted) = live_keys(&map, &route_map, &c, game.as_deref(), &discord);
        // Written before `k_keys`, which a device track's check reads first: a check
        // between the two writes pairs the old keys with the new list, and that lets
        // nothing through that the old map kept out.
        let listed = audio_route::listed_on_keys(&route_map, &c, game.as_deref());
        write(&self.inner.live.listed, listed);
        write(&self.inner.live.k_keys, k_keys);
        write(&self.inner.live.muted, muted);
    }

    /// One plan from one map (`audio_plan`'s body).
    fn plan_audio(&self, map: &AppMap, window: isize) -> AudioPlan {
        let c = self.config().clone();
        let route_map = self.route_map(map);
        let system = c.system_audio;
        // A fresh list at plan time (never the watcher's): a new process posts no
        // session event, and a silent Discord must still be in K. Unreadable: empty,
        // and track 1 fails closed.
        let rows = native::process_rows().unwrap_or_default();
        let snap_arc = self.apps_snapshot();
        let self_pid = self.self_pid();
        let snap = Snapshot {
            rows: &rows,
            sessions: &snap_arc.sessions,
            self_pid,
        };
        let key_of = |pid: u32| {
            rows.iter()
                .find(|r| r.0 == pid)
                .and_then(|r| apps::app_key(&r.2))
        };
        let game_pid = self.checked_game_pid(&rows);
        let game_key = (game_pid != 0).then(|| key_of(game_pid)).flatten();
        write(&self.inner.game_key, game_key.clone());
        let app_window = c.app_audio_only && window != 0;
        let app_pid = if app_window {
            native::resolve_audio_pid(window)
        } else {
            0
        };
        let sum_allowed = audio_route::SUM_ROUTE_VERIFIED
            && crate::audio::activation_leaks() < crate::audio::MAX_LEAKED_ACTIVATIONS;
        let rp = audio_route::plan_track_one(
            &route_map,
            &c,
            &snap,
            system,
            (app_pid != 0).then_some(app_pid),
            game_key.as_deref(),
            sum_allowed,
        );
        for n in &rp.notes {
            self.note_once(n.clone());
        }
        let pause = self.inner.publish_pause_ms.load(Ordering::SeqCst);
        if pause > 0 {
            thread::sleep(Duration::from_millis(pause));
        }
        self.publish_keys();
        let k_keys = read(&self.inner.live.k_keys);

        // The apps that want a track: every Own app with a session, and the Discord
        // track while an Own client runs.
        let state = |k: &str| {
            apps::route_state(
                &route_map,
                &c,
                k,
                game_key.as_deref() == Some(k),
                audio_route::SUM_ROUTE_VERIFIED,
            )
        };
        let mut wants: Vec<AppTrackWant> = Vec::new();
        let mut roots_of: Vec<(String, Vec<u32>)> = Vec::new();
        let mut discord_roots: Vec<u32> = Vec::new();
        let mut discord_keys_own: Vec<String> = Vec::new();
        let discord_like = self.discord_like_keys();
        for dk in &discord_like {
            if !discord_own(map, &c, dk) {
                continue;
            }
            for (root, _) in dejavu_core::procs::trees_of(std::slice::from_ref(dk), &rows) {
                // A client's own tree is not kept out of its own track (the core's
                // rule, applied here so a test's stand-in gets it too).
                let k: Vec<audio_route::Tree> =
                    rp.k.iter().filter(|t| t.root != root).cloned().collect();
                let (r, _) = audio_route::own_capture_roots(root, &k, &rows, self_pid);
                push_new(&mut discord_roots, r);
                if !discord_keys_own.contains(dk) {
                    discord_keys_own.push(dk.clone());
                }
            }
        }
        if !discord_keys_own.is_empty() {
            wants.push(AppTrackWant {
                key: discord_keys_own[0].clone(),
                title: tracks::Track::discord().title,
                is_discord: true,
                pinned: false,
                last_active_ms: 0,
            });
        }
        let mut seen: Vec<String> = Vec::new();
        for s in snap_arc.sessions.iter().filter(|s| !s.system_sounds) {
            let Some(k) = key_of(s.pid) else {
                continue;
            };
            if seen.contains(&k)
                || k == apps::SELF_KEY
                || game_key.as_deref() == Some(k.as_str())
                || discord_like.contains(&k)
                || state(&k) != AppState::Own
            {
                continue;
            }
            seen.push(k.clone());
            let mut roots: Vec<u32> = Vec::new();
            for (root, pids) in dejavu_core::procs::trees_of(std::slice::from_ref(&k), &rows) {
                let owns = snap_arc
                    .sessions
                    .iter()
                    .any(|x| !x.system_sounds && pids.contains(&x.pid));
                if owns {
                    let (r, _) = audio_route::own_capture_roots(root, &rp.k, &rows, self_pid);
                    push_new(&mut roots, r);
                }
            }
            let title = map
                .apps
                .get(&k)
                .and_then(|e| e.title.clone())
                .or_else(|| snap_arc.titles.get(&k).cloned())
                .unwrap_or_else(|| tracks::app_title(None, &k));
            let active = snap_arc
                .sessions
                .iter()
                .any(|x| x.active && key_of(x.pid).as_deref() == Some(k.as_str()));
            wants.push(AppTrackWant {
                key: k.clone(),
                title,
                is_discord: false,
                pinned: map.apps.get(&k).is_some_and(|e| e.pinned),
                last_active_ms: u64::from(active),
            });
            roots_of.push((k, roots));
        }

        let app_only = matches!(rp.track_one, TrackOne::AppOnly { .. });
        // The devices set to their own track, by friendly name (listing the outputs
        // needs COM, which the audio-start thread has; without it there are none).
        let devices = if system && !c.extra_audio_tracks.is_empty() {
            device_tracks_of(&c.extra_audio_tracks, &crate::audio::output_devices())
        } else {
            Vec::new()
        };
        let device_tracks: Vec<String> = devices.iter().map(|(_, n)| n.clone()).collect();
        let tracks = plan_tracks(&TrackInputs {
            system,
            mic: c.microphone,
            app_only_window: app_only,
            discord_track: false,
            device_tracks: &device_tracks,
            apps: &wants,
            mix_copy: crate::audio::MIX_COPY_LAST,
        });
        let mut plan = AudioPlan::mix_only(
            0,
            false,
            system,
            c.microphone,
            &Extras {
                devices: config::mixed_devices(&c),
                keep_out: extras_keep_out(&self.discord_names(), &k_keys),
            },
        );
        plan.live = Arc::clone(&self.inner.live);
        for w in &wants {
            let has = if w.is_discord {
                tracks.contains_kind(TrackKind::Discord)
            } else {
                tracks
                    .iter()
                    .any(|t| t.app.as_deref() == Some(w.key.as_str()))
            };
            if !has {
                plan.no_slot.push(w.title.clone());
            }
        }
        for t in tracks.iter() {
            match t.kind {
                TrackKind::Discord => {
                    plan.apps
                        .push((t.clone(), discord_roots.clone(), discord_keys_own.clone()))
                }
                TrackKind::App => {
                    let key = t.app.clone().unwrap_or_default();
                    let roots = roots_of
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, r)| r.clone())
                        .unwrap_or_default();
                    plan.apps.push((t.clone(), roots, vec![key]));
                }
                _ => {}
            }
        }
        if game_pid != 0
            && game_key
                .as_deref()
                .is_some_and(|k| state(k) != AppState::Off)
        {
            plan.game_roots = match rp.track_one {
                // The window is the game: the Game track tees track 1.
                TrackOne::AppOnly { pid } if pid == game_pid => vec![pid],
                _ => audio_route::own_capture_roots(game_pid, &rp.k, &rows, self_pid).0,
            };
        }
        plan.game_key = game_key;
        // Each device on its own track is recorded whole, checked for every app kept
        // out of track 1 (Task 16').
        plan.devices = device_track_ids(&tracks, &devices);
        plan.tracks = tracks;
        write(&self.inner.last_route, Some(rp.track_one.clone()));
        plan.route = Some(rp.track_one);
        plan.route_label = rp.label;
        plan.lost_roots = rp.lost_roots;
        plan
    }

    /// The audio plan a segment started now would get in monitor mode. For tests.
    #[doc(hidden)]
    pub fn audio_plan_for_test(&self) -> AudioPlan {
        self.audio_plan(0)
    }

    /// `game_pid()` re-checked against the plan's process list, whatever decided it
    /// upstream: a process that is gone, DejaVu, or a Discord client (never a Game
    /// track) records no Game track. An app set to Off is kept out by the route
    /// (K holds it), not here.
    fn checked_game_pid(&self, rows: &[(u32, u32, String)]) -> u32 {
        let pid = self.game_pid();
        if pid == 0 {
            return 0;
        }
        let Some(name) = rows.iter().find(|r| r.0 == pid).map(|r| r.2.clone()) else {
            return 0;
        };
        let key = apps::app_key(&name);
        let discord = named_in(&self.discord_names(), &name)
            || key
                .as_deref()
                .is_some_and(|k| discord_keys().iter().any(|d| d == k));
        if discord || key.as_deref() == Some(apps::SELF_KEY) {
            self.note_once(format!("audio: the Game track will not record {name}"));
            return 0;
        }
        pid
    }

    /// Posts every app that opened a session since the plan to the sum's join channel
    /// (the watcher's change callback, on its worker). Off the sum route there is no
    /// channel and nothing is posted; `spawn_join` refuses anything kept out.
    fn post_new_sessions(&self) {
        let Some(tx) = com_lock_clone(&self.inner.live.join_tx) else {
            return;
        };
        let snap = self.apps_snapshot();
        let members = read(&self.inner.live.members);
        let me = self.self_pid();
        let mut posted = lock(&self.inner.joins_posted);
        for s in snap.sessions.iter().filter(|s| !s.system_sounds) {
            if s.pid == 0 || s.pid == me || members.contains(&s.pid) || posted.contains(&s.pid) {
                continue;
            }
            posted.push(s.pid);
            let _ = tx.send(s.pid);
        }
    }

    /// The app map (a clone; leaf lock). While no `apps.json` was ever written, its
    /// Discord state is config's `discordTrack` as it is now (`follow_discord_track`).
    pub fn app_map(&self) -> AppMap {
        let config = self
            .inner
            .apps_derived
            .load(Ordering::SeqCst)
            .then(|| self.config().clone());
        let mut m = read(&self.inner.apps);
        if let Some(c) = config
            && self.inner.apps_derived.load(Ordering::SeqCst)
        {
            follow_discord_track(&mut m, &c);
        }
        m
    }

    /// How `apps.json` was read at start (P12's broken-file row).
    pub fn apps_loaded(&self) -> Loaded {
        read(&self.inner.apps_loaded)
    }

    /// The session watcher's last snapshot; never waits on the watcher.
    pub fn apps_snapshot(&self) -> Arc<AppsSnapshot> {
        lock(&self.inner.watcher)
            .as_ref()
            .map(SessionWatcher::snapshot)
            .unwrap_or_default()
    }

    /// Sets an app's state. Returns at once: the map is updated in memory, the running
    /// capture follows through `LiveApps` (Off: muted and kept out at the next guard
    /// tick; Mix or Own: a join on the sum route, else an early rotation), and the file
    /// write is the apps writer's. Never takes `engine_op` or `state`, never restarts.
    /// False when the state is not offered for that app.
    pub fn set_app_state(&self, key: &str, to: AppState) -> bool {
        let Some(k) = apps::app_key(key) else {
            return false;
        };
        if !self.change_map(|m| apps::set_state(m, &k, to, audio_route::SUM_ROUTE_VERIFIED)) {
            return false;
        }
        self.after_toggle(&[k], to);
        true
    }

    /// Sets every Discord client's state (Off or Own), as `set_app_state` does.
    pub fn set_discord(&self, to: DiscordState) {
        self.change_map(|m| {
            apps::set_discord(m, to);
            true
        });
        self.publish_keys();
        // Discord is never in track 1: Own asks for its track, never a join.
        if to == DiscordState::Own {
            self.inner.live.rotate_wanted.store(true, Ordering::SeqCst);
        }
    }

    /// Pins or unpins an app (slot priority from the next segment on).
    pub fn set_app_pinned(&self, key: &str, pinned: bool) {
        self.change_map(|m| {
            apps::set_pinned(m, key, pinned);
            true
        });
    }

    /// One change of the app map, queued for the apps writer when `change` made it.
    /// The map is pushed while its lock is still held (the writer's queue is a leaf
    /// below it, taken nowhere else with a lock held), so the writer's generations
    /// follow the order of the changes and the last change is the one written.
    ///
    /// The first change after a start without `apps.json` takes the Discord state from
    /// `discordTrack` as it is then, so the file it writes holds a 1.x user's choice.
    fn change_map(&self, change: impl FnOnce(&mut AppMap) -> bool) -> bool {
        // Config is read before the map's lock is taken, never under it.
        let config = self
            .inner
            .apps_derived
            .load(Ordering::SeqCst)
            .then(|| self.config().clone());
        let mut m = self
            .inner
            .apps
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let derived = self.inner.apps_derived.load(Ordering::SeqCst);
        let mut next = m.clone();
        if let Some(c) = config.as_ref().filter(|_| derived) {
            follow_discord_track(&mut next, c);
        }
        if !change(&mut next) {
            return false;
        }
        *m = next;
        self.inner.apps_derived.store(false, Ordering::SeqCst);
        self.inner.map_gen.fetch_add(1, Ordering::SeqCst);
        self.inner.writer.push(m.clone());
        true
    }

    /// A toggle's effects after the map changed: K keys and mutes (from the map as it
    /// is now), and a join or an early rotation.
    fn after_toggle(&self, keys: &[String], to: AppState) {
        self.publish_keys();
        let tx = com_lock_clone(&self.inner.live.join_tx);
        match toggle_ask(to, tx.is_some()) {
            ToggleAsk::Nothing => {}
            ToggleAsk::Rotate => self.inner.live.rotate_wanted.store(true, Ordering::SeqCst),
            ask @ (ToggleAsk::Join | ToggleAsk::JoinAndRotate) => {
                if let Some(tx) = tx {
                    for s in self.apps_snapshot().sessions.iter() {
                        let k = s.key.as_str();
                        if !s.system_sounds
                            && keys.iter().any(|x| apps::app_key(k).as_ref() == Some(x))
                        {
                            let _ = tx.send(s.pid);
                        }
                    }
                }
                if ask == ToggleAsk::JoinAndRotate {
                    self.inner.live.rotate_wanted.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// "Track 1 paused: Spotify is off and cannot be separated" while the running
    /// capture holds track 1's system part; `None` otherwise or while a start, stop or
    /// rotation holds the state lock (never waits).
    pub fn track_one_status(&self) -> Option<String> {
        let held = {
            let st = match self.inner.state.try_lock() {
                Ok(st) => st,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return None,
            };
            st.current_audio
                .as_ref()
                .is_some_and(|a| a.0.track_one_held())
        };
        if !held {
            return None;
        }
        let route = read(&self.inner.last_route);
        Some(track_one_status_text(route.as_ref(), &self.app_map()))
    }

    /// Points `apps.json` at `dir` for a test, and reloads the map from there.
    #[doc(hidden)]
    pub fn set_data_dir_for_test(&self, dir: PathBuf) {
        let c = self.config().clone();
        let (map, loaded) = apps::load(&dir, &c);
        self.inner
            .writer
            .broken
            .store(matches!(loaded, Loaded::Broken { .. }), Ordering::SeqCst);
        self.inner
            .apps_derived
            .store(matches!(loaded, Loaded::Missing), Ordering::SeqCst);
        write(&self.inner.apps_dir, dir);
        write(&self.inner.apps_loaded, loaded);
        write(&self.inner.apps, map);
        self.inner.map_gen.fetch_add(1, Ordering::SeqCst);
        self.publish_keys();
    }

    /// Makes each audio plan sleep d before it publishes the live keys (zero: off).
    #[doc(hidden)]
    pub fn pause_before_publish_for_test(&self, d: Duration) {
        self.inner
            .publish_pause_ms
            .store(d.as_millis() as u64, Ordering::SeqCst);
    }

    /// Makes each audio start sleep d between its plan and its start (zero: off).
    #[doc(hidden)]
    pub fn pause_after_plan_for_test(&self, d: Duration) {
        self.inner
            .plan_pause_ms
            .store(d.as_millis() as u64, Ordering::SeqCst);
    }

    /// How often this thread took `engine_op` and `state` so far. For the tests of
    /// what a toggle must not take.
    #[doc(hidden)]
    pub fn lock_counts_for_test(&self) -> (u64, u64) {
        LOCK_COUNTS.with(|c| c.get())
    }

    /// Starts the audio capture for the current segment. Call it OUTSIDE the state
    /// lock and off the cycle thread: device activation can block for seconds, and
    /// holding the lock through it freezes the tray menu and hotkey saves.
    pub fn start_audio(&self) {
        let (system, mic) = {
            let c = self.config();
            (c.system_audio, c.microphone)
        };
        if !system && !mic {
            return;
        }

        // Restart churn (saves, retargets, resizes) can swap the segment paths while a
        // device is still activating. Discarding and giving up left whole sessions
        // silently audio-less in the field: retry against the fresh path instead.
        for _ in 0..3 {
            let (path, window) = {
                let st = self.state();
                if !self.running() {
                    return;
                }
                let Some(p) = st.paths.as_ref() else {
                    return;
                };
                (p.audio.clone(), st.engine_window)
            };

            let (plan, planned_map) = self.audio_plan_map(window);
            // The new segment's map, for the cycle thread's toggle asks, from the moment
            // it is planned: a toggle back to the old segment's map while the devices
            // start (seconds, off the cycle thread) must still rotate.
            write(&self.inner.planned_map, Some(planned_map));
            let pause = self.inner.plan_pause_ms.load(Ordering::SeqCst);
            if pause > 0 {
                thread::sleep(Duration::from_millis(pause));
            }
            let audio = AudioLoopback::try_start_plan(&path, &plan);
            let route = audio
                .as_ref()
                .map_or_else(|| "none".to_string(), |a| a.route().to_string());
            if let Some(a) = &audio {
                *lock(&self.inner.last_tracks) = a.tracks();
            }

            let warn = {
                let mut st = self.state();
                if !self.running() {
                    drop(st);
                    drop(audio);
                    write(&self.inner.planned_map, None);
                    return;
                }
                if st.paths.as_ref().map(|p| &p.audio) != Some(&path) {
                    // A restart won the race; this capture belongs to a dead segment.
                    drop(st);
                    drop(audio);
                    continue;
                }
                let stale = std::mem::replace(&mut st.current_audio, audio.map(MtaSend));
                if st.current_audio.is_none() {
                    // No audio was started from that plan: no map to drop asks against.
                    write(&self.inner.planned_map, None);
                }
                let warn = st.current_audio.is_none() && !st.audio_warned;
                if warn {
                    st.audio_warned = true;
                }
                drop(st);
                // Only a second start for the same segment leaves one here.
                drop(stale);
                warn
            };

            // Every segment start, on purpose: audio bug reports are unreadable without
            // knowing which route each session actually used.
            log::write(&format!("audio: {route}"));
            if warn {
                log::write("audio capture failed to start");
                (self.inner.on_failed)("Audio capture failed; replays will be silent.".into());
            }
            return;
        }
        write(&self.inner.planned_map, None);
        log::write("audio: gave up after restart churn");
    }

    /// Finalizes the in-flight segment, picks everything inside the window, resumes
    /// buffering, and then stitches the picked segments into MP4s under the save root
    /// while recording goes on. One clip per run of one capture format, oldest first (a
    /// format change mid-buffer never drops footage); one run is one clip, as in 1.4.
    /// Blocking: call it on an MTA worker, never the UI thread. The clips are named
    /// after `app_name`. `Ok` holds at least one written clip.
    pub fn save(&self, app_name: &str) -> Result<Saved, String> {
        let Some(_save) = self.hold_save() else {
            return Err("DejaVu is shutting down.".into());
        };
        // A deliberate change from 1.x (owner, 2026-11-13): 1.5 kept the engine stopped
        // for the whole remux, about 3.5 s of a real session unrecorded per save. Here
        // only the finalize and the restart are a gap: the engine resumes as soon as
        // the clip's segments are picked and pinned, and they are stitched after.
        //
        // `engine_op` is held for the stop, the pick and the start, never across the
        // remux: a restart asked for meanwhile (a settings change on the UI thread)
        // waits for the engine only, never for the disk, and finds a running engine to
        // restart. A pause that landed since the stop keeps the buffer stopped
        // (`resume`), and a shutdown that began meanwhile starts nothing (`start_core`).
        let clock = Instant::now();
        let (picked, finalize_ms, resume_ms) = {
            let _op = self.inner.engine_op();
            let waited_ms = clock.elapsed().as_millis();
            if waited_ms >= 100 {
                log::write(&format!(
                    "save: waited {waited_ms} ms for an engine restart"
                ));
            }
            log::write(&format!("save: stopping the engine ({app_name})"));
            let was_running = self.running();
            self.stop();
            let finalize_ms = clock.elapsed().as_millis();
            // After the stop: the in-flight segment is a joined `seg_` (video and audio
            // in one file) by now, so pinning it pins its audio as well.
            let picked = self.pick(None);
            {
                let mut last = lock(&self.inner.last_pick);
                *last = Some(last.map_or(picked.stamp, |t| t.max(picked.stamp)));
            }
            // A start that fails (or times out) only logs and reports; the clip below
            // is written either way.
            let resume_ms = was_running.then(|| {
                log::write(&format!("save: resuming the engine ({app_name})"));
                self.resume();
                clock.elapsed().as_millis() - finalize_ms
            });
            (picked, finalize_ms, resume_ms)
        };
        self.remux_gate();
        // `picked` is dropped (its pins released) on the way out, a panic's unwind too.
        self.save_segments(app_name, false, &clock, finalize_ms, resume_ms, &picked)
    }

    /// Waits while a test holds the remux (`hold_remux_for_test`), at most
    /// `REMUX_GATE_CAP`. Returns at once otherwise.
    fn remux_gate(&self) {
        let mut g = lock(&self.inner.remux_gate);
        if !g.held {
            return;
        }
        g.waiting += 1;
        let end = Instant::now() + REMUX_GATE_CAP;
        while g.held {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = self
                .inner
                .remux_gate_cv
                .wait_timeout(g, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        g.waiting -= 1;
    }

    /// The segments a save started now stitches, pinned until the result drops. The
    /// listing and the pin happen under the pins lock, the one `prune` lists and
    /// deletes under, so no prune deletes a segment between the two.
    /// With `since`, only the segments that started at or after it: what was recorded
    /// after an earlier pick.
    fn pick(&self, since: Option<NaiveDateTime>) -> Picked {
        let buffer_minutes = self.config().buffer_minutes;
        let mut pins = lock(&self.inner.pins);
        let stamp = now();
        let mut segments = self.window_segments_for(buffer_minutes);
        if let Some(since) = since {
            segments.retain(|p| parse_segment_start(p).is_some_and(|s| s >= since));
        }
        pins.pin(&segments);
        drop(pins);
        Picked {
            inner: self.inner.clone(),
            segments,
            stamp,
        }
    }

    /// Holds every save between its engine resume and its remux until the hold drops
    /// (each waits at most 30 s), so a test can watch what runs meanwhile.
    #[doc(hidden)]
    pub fn hold_remux_for_test(&self) -> RemuxHold {
        lock(&self.inner.remux_gate).held = true;
        RemuxHold {
            inner: self.inner.clone(),
        }
    }

    /// How many saves wait at the test's remux gate: resumed, pinned, not stitching.
    #[doc(hidden)]
    pub fn saves_at_remux_gate_for_test(&self) -> usize {
        lock(&self.inner.remux_gate).waiting
    }

    /// The names of the segments saves in flight have pinned, lowercase and sorted.
    #[doc(hidden)]
    pub fn pinned_for_test(&self) -> Vec<String> {
        lock(&self.inner.pins).names()
    }

    /// Runs a prune that keeps nothing but what saves in flight have pinned, as a
    /// shrunk window or a long run of new segments would. For tests.
    #[doc(hidden)]
    pub fn prune_all_for_test(&self) {
        self.prune_with(0, 0);
    }

    fn save_segments(
        &self,
        app_name: &str,
        emergency: bool,
        clock: &Instant,
        finalize_ms: u128,
        resume_ms: Option<u128>,
        picked: &Picked,
    ) -> Result<Saved, String> {
        let segments = &picked.segments;
        if segments.is_empty() {
            return Err("Nothing buffered yet.".into());
        }
        // A second save in flight (the UI ignores a press during a save; a caller that
        // does not still gets clips that never share a name) waits here for the first
        // one's clip, so its free-space check and its names see that clip. Its pins
        // already keep its own segments.
        let _serial = lock(&self.inner.remux_serial);
        let save_root = self.config().save_root.clone();

        fs::create_dir_all(&save_root).map_err(|e| e.to_string())?;

        // The remux needs roughly the buffer's size again; failing up front with a real
        // message beats a bare 0x80070070 halfway through the write. A save that resumed
        // recording also keeps room for what the engine writes during the remux, its
        // own segments pinned and so not pruned to make room.
        let seg_secs = self.inner.segment_seconds as u64;
        let buffered_secs = match (
            segments.first().and_then(|p| parse_segment_start(p)),
            segments.last().and_then(|p| parse_segment_start(p)),
        ) {
            (Some(a), Some(b)) => (b - a).num_seconds().max(0) as u64 + seg_secs,
            _ => seg_secs,
        };
        let room = |available: u64, need: u64| {
            if resume_ms.is_some() {
                enough_space_recording(available, need, buffered_secs)
            } else {
                enough_space(available, need)
            }
        };
        if let Some((root, available)) = free_space(&save_root)
            && let Some(need) = segments
                .iter()
                .map(|p| fs::metadata(p).map(|m| m.len()).ok())
                .sum::<Option<u64>>()
            && !room(available, need)
        {
            return Err(format!(
                "Not enough free space on {root}. The clip needs about {} MB.",
                need >> 20
            ));
        }

        let exists = |p: &Path| p.exists();
        let stamp = picked.stamp;
        let output = if emergency {
            emergency_clip_path(&save_root, app_name, stamp, &exists)
        } else {
            unique_clip_path(&save_root, app_name, stamp, &exists)
        };

        // System.IO handles long paths; the Media Foundation URL APIs do not, and fail
        // with a bare HRESULT after the folder was created just fine.
        if path_too_long(&output) {
            return Err(PATH_TOO_LONG.into());
        }

        // Always through the remuxer, even for a single segment: the buffer files are
        // fragmented MP4, and this pass is what turns the save into a standard one.
        let remux_start = clock.elapsed().as_millis();
        let names = |runs: usize| {
            if emergency {
                emergency_clip_paths(&save_root, app_name, stamp, runs, &exists)
            } else {
                unique_clip_paths(&save_root, app_name, stamp, runs, &exists)
            }
        };
        let saved = remux::concat_runs(segments, &names)?;
        // A field report of a slow save is unreadable without this split: a slow
        // finalize is the encoder draining, a slow remux is disk. The recording gap a
        // save makes is finalize plus resume; the remux runs while recording goes on.
        let resume = resume_ms.map_or(String::new(), |r| format!("resume {r} ms, "));
        log::write(&format!(
            "save: {} segments, {} clip(s), finalize {finalize_ms} ms, {resume}remux {} ms ({app_name})",
            segments.len(),
            saved.runs.len(),
            clock.elapsed().as_millis() - remux_start
        ));
        if saved.newest().is_none() {
            return Err(saved
                .first_error()
                .unwrap_or("No clip could be written.")
                .to_string());
        }
        Ok(saved)
    }

    /// Call once at startup, before `start`: segments on disk mean the previous session
    /// ended without a clean exit, and whatever survived is stitched into a
    /// `recovered_*.mp4` clip. Never trusted to return: on timeout the leftovers are
    /// parked in the quarantine folder and `(None, true)` comes back.
    pub fn recover_with_timeout(&self, t: Duration) -> (Option<Saved>, bool) {
        let buffer_dir = self.inner.buffer_dir.clone();
        let quarantine = paths::quarantine_dir_of(&buffer_dir);
        let save_root = self.config().save_root.clone();
        let dir = buffer_dir.clone();
        recovery::with_timeout(&buffer_dir, &quarantine, t, move || {
            // An exit cut off mid-save (the budget, the watchdog, Windows) left its
            // part file; its segments are still here for the recovery below.
            recovery::remove_part_files(&save_root);
            // A shrink cut off mid-write left its writer's temp file, and a failed
            // replace may have set a broken re-encode aside.
            recovery::remove_shrink_leftovers(&save_root);
            recovery::recover(&dir, &save_root)
        })
    }

    /// Registers a save; `None` once `shutdown` has begun. `save` takes one itself;
    /// public so a test can stand in for a long concat.
    #[doc(hidden)]
    pub fn hold_save(&self) -> Option<SaveGuard> {
        self.hold(false)
    }

    /// `hold_save` for a policy restart: `shutdown` waits for it too, but it is not a
    /// save, so it never stands in for the emergency save.
    fn hold_restart(&self) -> Option<SaveGuard> {
        self.hold(true)
    }

    fn hold(&self, restart: bool) -> Option<SaveGuard> {
        let mut n = lock(&self.inner.saves);
        if self.inner.closed.load(Ordering::SeqCst) {
            return None;
        }
        if restart {
            n.restarts += 1;
        } else {
            n.saves += 1;
        }
        Some(SaveGuard {
            inner: self.inner.clone(),
            restart,
        })
    }

    /// Stops buffering, ends the timer thread and clears the buffer directory: a clean
    /// exit leaves nothing for crash recovery to find. Waits for an in-flight save
    /// first, within [`SHUTDOWN_BUDGET`].
    pub fn shutdown(&self) {
        self.shutdown_within(SHUTDOWN_BUDGET);
    }

    /// `shutdown` with an explicit budget. A save still running when the budget runs
    /// out keeps the buffer directory: the process is about to exit regardless, and
    /// the next launch recovers the segments instead of the concat losing them.
    pub fn shutdown_within(&self, budget: Duration) {
        self.shutdown_core(None, "", budget);
    }

    /// The orderly exit: like `shutdown`, but whatever is buffered is first saved as
    /// `<app_name>_<stamp>_emergency.mp4` (`exit::emergency_save_wanted` says when).
    /// A paused buffer saves too. The whole exit, finalize and remux included, stays
    /// within [`SHUTDOWN_BUDGET`]; a save that does not finish by then keeps the buffer
    /// for startup recovery, and the part file it was writing is deleted at the next
    /// start. Returns the clips; a format change mid-buffer splits it like any save.
    pub fn shutdown_saving(&self, reason: Option<ExitReason>, app_name: &str) -> Option<Saved> {
        self.shutdown_core(reason, app_name, SHUTDOWN_BUDGET)
    }

    fn shutdown_core(
        &self,
        reason: Option<ExitReason>,
        app_name: &str,
        budget: Duration,
    ) -> Option<Saved> {
        let deadline = Instant::now() + budget;
        let (in_flight, own) = {
            // Under the save count's lock: no save registers after this. The emergency
            // save registers in the same breath, so the wait below covers it.
            let mut n = lock(&self.inner.saves);
            let in_flight = n.saves > 0;
            self.inner.closed.store(true, Ordering::SeqCst);
            let own = reason.is_some() && !in_flight;
            if own {
                n.saves += 1;
            }
            let guard = own.then(|| SaveGuard {
                inner: self.inner.clone(),
                restart: false,
            });
            (in_flight, guard)
        };
        policy::wake(&self.inner);
        // A restart still running (a policy switch, a settings change) finishes its stop
        // and then starts nothing, `closed` being set; waiting for it here means no
        // engine starts after the stop below. Bounded: exit is never hostage to it, and
        // the wait leaves one engine op of the budget for that stop, which may block as
        // long when the holder's own stop or start is wedged.
        // A toggle just before exit reaches `apps.json` first: at most `APPS_FLUSH`,
        // inside the budget, before the engine stops.
        if !self.inner.writer.flush(APPS_FLUSH.min(budget / 4)) {
            log::write("shutdown: the app audio settings could not be written in time");
        }
        self.inner.writer.stop();
        let op = self
            .inner
            .engine_op_for(engine_op_wait(deadline, Instant::now()));
        if op.is_none() {
            log::write(if lock(&self.inner.saves).restarts > 0 {
                "shutdown: a policy restart is still running"
            } else {
                "shutdown: a restart or save still holds the engine; stopping without it"
            });
        }
        // A save in flight has stopped the engine already, or is stopping it; either
        // way it cannot restart now. Otherwise this finalizes the in-flight segment the
        // emergency save stitches last.
        let clock = Instant::now();
        self.stop();
        drop(op);
        let finalize_ms = clock.elapsed().as_millis();
        // A session that hit the activation cap (or came near it) lost app captures for
        // good; the count explains that in a field log.
        let leaks = crate::audio::activation_leaks();
        if leaks > 0 {
            log::write(&format!(
                "shutdown: {leaks} audio activation(s) timed out this session (cap {})",
                crate::audio::MAX_LEAKED_ACTIVATIONS
            ));
        }
        let _ = lock(&self.inner.timer).send(TimerCmd::Quit);

        // Picked (and pinned) here, after the stop, as a save picks.
        let picked = own.as_ref().map(|_| self.pick(None));
        let buffered = picked.as_ref().is_some_and(|p| !p.segments.is_empty());
        let mut emergency = match (own, picked) {
            (Some(guard), Some(picked)) if emergency_save_wanted(reason, buffered, in_flight) => {
                let label = reason.map_or("", ExitReason::label);
                log::write(&format!("emergency save requested ({label})"));
                Some(self.spawn_emergency(picked, Some(guard), app_name, clock, finalize_ms))
            }
            // Nothing to save: release the guard (and the pins) now, or the wait below
            // would wait on it until the budget runs out.
            other => {
                drop(other);
                None
            }
        };

        let mut n = lock(&self.inner.saves);
        while n.total() > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            n = self
                .inner
                .saves_done
                .wait_timeout(n, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        let pending = n.total();
        drop(n);
        if pending > 0 {
            log::write(if emergency.is_some() {
                "shutdown: the emergency save did not finish in time; leaving the buffer for recovery"
            } else {
                "shutdown: a save is still running; leaving the buffer for recovery"
            });
            return None;
        }

        // A save was writing when the exit began. Since 2.0 it resumed recording before
        // its remux, so what was recorded after its pick (finalized by the stop above)
        // is in no clip yet: it is saved as the emergency clip an exit without a save in
        // flight would write, by the same rule (`emergency_save_wanted`).
        let mut after_save: Option<Vec<PathBuf>> = None;
        if in_flight && emergency.is_none() {
            let since = *lock(&self.inner.last_pick);
            if let Some(since) = since {
                let picked = self.pick(Some(since));
                if emergency_save_wanted(reason, !picked.segments.is_empty(), false) {
                    let label = reason.map_or("", ExitReason::label);
                    log::write(&format!(
                        "emergency save requested ({label}): {} segment(s) recorded during a save",
                        picked.segments.len()
                    ));
                    after_save = Some(picked.segments.clone());
                    emergency =
                        Some(self.spawn_emergency(picked, None, app_name, clock, finalize_ms));
                }
            }
        }

        // The segments of a run that could not be written stay for startup recovery.
        let mut keep: Vec<PathBuf> = Vec::new();
        let result = emergency.map(|rx| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| ())
        });
        let clip = match result {
            Some(Ok(Ok(saved))) => {
                for path in saved.clips() {
                    let mb = fs::metadata(path).map(|m| m.len()).unwrap_or(0) / 1024 / 1024;
                    let file = path
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    log::write(&format!("emergency save: saved {file} ({mb} MB)"));
                }
                for run in saved.runs.iter().filter(|r| r.error.is_some()) {
                    keep.extend(run.segments.iter().cloned());
                }
                if !keep.is_empty() {
                    log::write(&format!(
                        "shutdown: leaving {} segment(s) of an unsaved run for recovery",
                        keep.len()
                    ));
                }
                Some(saved)
            }
            Some(failed) => {
                match failed {
                    Ok(Err(msg)) => log::write(&format!("emergency save failed: {msg}")),
                    _ => log::write("emergency save failed: (no result in time)"),
                }
                // After a save: the rest is in that save's clip already, and only what
                // was recorded since is left for recovery.
                let Some(own) = after_save else {
                    log::write("shutdown: leaving the buffer for recovery");
                    return None;
                };
                log::write(&format!(
                    "shutdown: leaving {} segment(s) recorded during a save for recovery",
                    own.len()
                ));
                keep = own;
                None
            }
            None => None,
        };
        if let Ok(entries) = fs::read_dir(&self.inner.buffer_dir) {
            for e in entries.flatten() {
                // A kept segment keeps its track sidecar.
                let kept = keep
                    .iter()
                    .any(|k| *k == e.path() || tracks_sidecar(k) == e.path());
                if e.file_type().is_ok_and(|t| t.is_file()) && !kept {
                    try_delete(&e.path());
                }
            }
        }
        clip
    }

    /// Runs the emergency save of `picked` on its own worker; the result comes on the
    /// channel. `guard` is the save registration `shutdown` waits for, when it took one.
    fn spawn_emergency(
        &self,
        picked: Picked,
        guard: Option<SaveGuard>,
        app_name: &str,
        clock: Instant,
        finalize_ms: u128,
    ) -> mpsc::Receiver<Result<Saved, String>> {
        let (tx, rx) = mpsc::channel();
        let me = self.clone();
        let name = app_name.to_string();
        spawn_mta("DejaVu emergency save", move || {
            let _guard = guard;
            let result = catch_unwind(AssertUnwindSafe(|| {
                me.save_segments(&name, true, &clock, finalize_ms, None, &picked)
            }))
            .unwrap_or_else(|p| Err(payload_text(&*p)));
            let _ = tx.send(result);
        });
        rx
    }

    /// The segments a save started now would stitch, oldest first, for a window of
    /// `buffer_minutes`. Takes no lock: `pick` calls it under the pins lock.
    fn window_segments_for(&self, buffer_minutes: u32) -> Vec<PathBuf> {
        select_segments(
            &list_segments(&self.inner.buffer_dir),
            now(),
            buffer_minutes as i64 * 60,
            self.inner.segment_seconds as i64,
        )
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state()
    }

    pub(crate) fn config(&self) -> RwLockReadGuard<'_, Config> {
        self.inner
            .config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn timer(&self, cmd: TimerCmd) {
        let _ = lock(&self.inner.timer).send(cmd);
    }

    /// `resume`: started for a restart or a save, so a user pause stands.
    fn start_core(&self, resume: bool) {
        {
            let mut st = self.state();
            if self.running() || self.inner.closed.load(Ordering::SeqCst) {
                return;
            }
            if resume && st.manually_paused {
                log::write("start: skipped, the user paused meanwhile");
                return;
            }
            self.inner.running.store(true, Ordering::SeqCst);
            st.manually_paused = false;
            self.inner.paused_by_user.store(false, Ordering::SeqCst);
            st.failure.on_start();
            st.audio_warned = false;

            let (params, duplicate) = {
                let c = self.config();
                let wanted = read(&self.inner.wanted);
                (
                    wanted.unwrap_or_else(|| StartParams::global(&c)),
                    c.capture_backend == "duplication",
                )
            };
            let mut params = params;
            params.format = start_format(params.format, engine::hdr_rejected());
            let (fps, quality) = (params.fps, params.quality.value());
            let opts = EngineOptions {
                fps,
                quality,
                duplicate,
                format: params.format,
            };
            let (monitor, window) = self.resolve_target(&st);
            let target = if window != 0 {
                Target::Window(window)
            } else {
                Target::Monitor(monitor)
            };
            let weak = Arc::downgrade(&self.inner);
            let on_error: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg: String| {
                if let Some(inner) = weak.upgrade() {
                    ReplayBuffer { inner }.on_engine_error(msg);
                }
            });
            let paths = segment_paths(&self.inner.buffer_dir, now());
            // Inside the guard on purpose: encoder negotiation happens in `start`, not
            // in `new`, and an unguarded failure there is a silently dead buffer with
            // the red dot still lit.
            let started = match self.build_engine(target, opts, &on_error, &paths.video, true) {
                // HDR10 was ruled out while this engine was built (its self-test, its
                // sink or its first writer): the SDR engine in the same op, with no
                // second self-test, so one start stays inside one engine op.
                Err(Built::Hdr(why)) => {
                    log::write(&format!("hdr: recording SDR (HDR encoder failed): {why}"));
                    params.format = start_format(params.format, true);
                    let opts = EngineOptions {
                        format: params.format,
                        ..opts
                    };
                    self.build_engine(target, opts, &on_error, &paths.video, false)
                }
                // Anything else failed an Hdr10 engine, such as one refused 10-bit
                // writer open after a verified segment (`HdrGate` counts it, but only a
                // streak rules HDR out). Nothing would retry a failed start, so record
                // SDR now without ruling HDR out: the policy sees SDR running against an
                // HDR wish and switches back, and a second refusal then poisons HDR.
                Err(Built::Other(why)) if matches!(opts.format, CaptureFormat::Hdr10 { .. }) => {
                    log::write(&format!(
                        "hdr: recording SDR for now (HDR start failed): {why}"
                    ));
                    if engine::hdr_start_failed() {
                        log::write(
                            "hdr: HDR start failed twice in a row; recording SDR this session",
                        );
                    }
                    // `start_format` with `true` maps, it rules nothing out.
                    params.format = start_format(params.format, true);
                    let opts = EngineOptions {
                        format: params.format,
                        ..opts
                    };
                    self.build_engine(target, opts, &on_error, &paths.video, false)
                }
                other => other,
            };
            let engine = match started {
                Ok(engine) => {
                    if matches!(params.format, CaptureFormat::Hdr10 { .. }) {
                        engine::hdr_started();
                    }
                    engine
                }
                Err(Built::Hdr(msg) | Built::Other(msg)) => {
                    // The engine (if any) was dropped inside `build_engine`.
                    self.inner.running.store(false, Ordering::SeqCst);
                    log::write(&format!("capture could not start: {msg}"));
                    (self.inner.on_failed)(format!("Capture could not start: {msg}"));
                    return;
                }
            };
            log::write(&format!(
                "buffering started: codec {}, target {}{}, {fps} fps, quality {quality}, profile {}{}",
                if engine.codec() == Codec::Av1 {
                    "AV1"
                } else {
                    "H264"
                },
                if window != 0 { "window" } else { "monitor" },
                if engine.using_duplication() {
                    " (duplication)"
                } else {
                    ""
                },
                params.profile.as_deref().unwrap_or("global"),
                if matches!(engine.format(), CaptureFormat::Hdr10 { .. }) {
                    ", HDR10"
                } else {
                    ""
                },
            ));
            write(&self.inner.active, params);
            self.inner
                .codec
                .store(codec_code(engine.codec()), Ordering::SeqCst);
            st.engine = Some(engine);
            st.engine_monitor = monitor;
            st.engine_window = window;
            st.paths = Some(paths);
            self.timer(TimerCmd::Arm);
        }

        // Off the lock AND off the caller's thread: audio activation can block for
        // seconds on a wedged audio service.
        let me = self.clone();
        spawn_mta("DejaVu audio", move || me.start_audio());
    }

    /// Builds and starts one engine for `start_core`, under its state lock. With
    /// `self_tests`, the session's one self-test for the engine's writer runs first: the
    /// 10-bit one for an `Hdr10` engine (never also the 8-bit one), else the AV1 one.
    fn build_engine(
        &self,
        target: Target,
        opts: EngineOptions,
        on_error: &Arc<dyn Fn(String) + Send + Sync>,
        video: &Path,
        self_tests: bool,
    ) -> Result<CaptureEngine, Built> {
        let engine = CaptureEngine::new(target, opts, on_error.clone()).map_err(Built::from)?;
        let weak = Arc::downgrade(&self.inner);
        engine.on_codec_rejected(Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                ReplayBuffer { inner }.on_codec_rejected();
            }
        }));
        let (fps, quality) = (opts.fps, opts.quality);
        let hdr10 = matches!(engine.format(), CaptureFormat::Hdr10 { .. });
        if self_tests && hdr10 {
            // Once per session, before the first HDR10 writer, at this engine's size,
            // fps and quality. An explicit failure rules HDR out (`HdrGate` only); no
            // answer leaves the verdict to the first-verified-segment rule, and a late
            // failure takes the HDR-poison path.
            if engine::claim_hdr10_self_test() {
                let (w, h) = engine.size();
                let weak = Arc::downgrade(&self.inner);
                let answer = engine::self_test_hdr10(
                    w,
                    h,
                    fps,
                    quality,
                    HDR10_SELF_TEST_TIMEOUT,
                    move || {
                        if let Some(inner) = weak.upgrade() {
                            ReplayBuffer { inner }.on_hdr_rejected();
                        }
                    },
                );
                if answer == SelfTestAnswer::Failed {
                    return Err(Built::Hdr("the HDR self-test failed".into()));
                }
            }
        } else if self_tests
            && engine.codec() == Codec::Av1
            && engine::claim_av1_self_test(engine.size().0, engine.size().1, engine.uses_nvenc())
        {
            // Once per capture size this session, before AV1's first writer at that
            // size, at this engine's size, fps and quality (#9, #10; a size of its own
            // because an encoder may write AV1 that reads back at one size and not at
            // another, see `Av1Gate::try_claim_self_test`). Bounded by
            // `AV1_SELF_TEST_WORST_CASE`, inside the engine op. An explicit failure
            // means H.264, which `start` then picks up; no answer keeps AV1 and leaves
            // the verdict to the runtime gate, except that a failure arriving late still
            // rebuilds this engine on H.264.
            let (w, h) = engine.size();
            let weak = Arc::downgrade(&self.inner);
            let _ = engine::self_test_av1(w, h, fps, quality, AV1_SELF_TEST_TIMEOUT, move || {
                if let Some(inner) = weak.upgrade() {
                    ReplayBuffer { inner }.on_codec_rejected();
                }
            });
        }
        engine.start(video).map_err(Built::from)?;
        Ok(engine)
    }

    fn stop_core(&self) {
        let started = Instant::now();
        let (engine, audio, paths, frames) = {
            let mut st = self.state();
            if !self.running() {
                return;
            }
            self.inner.running.store(false, Ordering::SeqCst);
            self.inner.codec.store(CODEC_NONE, Ordering::SeqCst);
            self.timer(TimerCmd::Disarm);
            let engine = st.engine.take();
            let audio = st.current_audio.take();
            write(&self.inner.planned_map, None);
            let frames = engine.as_ref().map_or(0, |e| e.frames_in_segment());
            (engine, audio, st.paths.clone(), frames)
        };
        let Some(engine) = engine else {
            drop(audio);
            return;
        };

        // Finalizing a corrupted writer can blow up; letting that escape here would skip
        // the teardown below and leak a live recorder.
        if let Err(p) = catch_unwind(AssertUnwindSafe(|| engine.stop())) {
            log::write(&format!("engine stop failed: {}", payload_text(&*p)));
        }

        // After the engine stop even when it failed: skipping this leaked a live
        // loopback that kept writing for minutes after its engine died (seen in the
        // field). Before the join, which needs the finalized audio file.
        drop(audio);
        if let Some(p) = paths {
            if frames > 0 {
                join_segment(&p.video, &p.audio, &p.segment);
            } else {
                try_delete(&p.video);
                try_delete(&p.audio);
            }
        }

        // A rotation just before this stop left its segment finalizing and joining on
        // the finalize worker; a save that listed the buffer now would miss it. No new
        // rotation can start (`running` is off), and none of this thread's locks are
        // held: the worker takes the sink and state locks on its way.
        if !self
            .inner
            .finalizing
            .wait_idle(finalize_wait(started.elapsed()))
        {
            log::write("stop: a rotated-out segment is still finalizing; going on without it");
        }

        drop(engine);
        self.prune();
    }

    /// What the engine records: a window, or the monitor resolved from the configured
    /// target. "auto" is the display hosting the active window; a dead window target
    /// falls back to the configured display instead of erroring forever.
    /// Returns `(monitor, window)`; exactly one is non-zero.
    fn resolve_target(&self, st: &State) -> (isize, isize) {
        if st.failure.source_fallback {
            return (native::primary_monitor(), 0);
        }
        let window = self.window_target();
        if window != 0 {
            if native::is_window(window) {
                return (0, window);
            }
            // Only clear the handle that proved dead, not one set meanwhile.
            let _ = self.inner.window_target.compare_exchange(
                window,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
        let target = self.config().capture_target.clone();
        if target == "auto" && native::foreground_pid() == std::process::id() {
            // DejaVu's own window is never the game: browsing clips on another display
            // must not move the recording there (and split the next save into runs).
            return (
                if st.engine.is_some() && st.engine_monitor != 0 {
                    st.engine_monitor
                } else {
                    native::primary_monitor()
                },
                0,
            );
        }
        let device = if target == "auto" {
            native::foreground_display_device()
        } else {
            Some(target)
        };
        let monitor = device
            .filter(|d| !d.is_empty())
            .map_or(0, |d| native::monitor_from_device_name(&d));
        (
            if monitor != 0 {
                monitor
            } else {
                native::primary_monitor()
            },
            0,
        )
    }

    fn cycle(&self) {
        let mut retarget = false;
        let mut rotated = false;
        // An audio capture the rotation did not hand on, dropped once the lock is gone.
        let mut orphan = None;
        {
            let mut st = self.state();
            if !self.running() || st.engine.is_none() {
                return;
            }
            // Auto mode follows the active window across monitors; a target change
            // means a fresh engine rather than a rotation. At most one segment of lag.
            let (monitor, window) = self.resolve_target(&st);
            if monitor != st.engine_monitor || window != st.engine_window {
                retarget = true;
            } else if let Some(old) = st.paths.clone() {
                let next = segment_paths(&self.inner.buffer_dir, now());
                // 1.4 quirk, kept: the paths advance before the rotate, so a failed
                // rotate leaves them pointing at a file the engine never opened.
                st.paths = Some(next.clone());
                // The rotated-out segment's capture rides with its finalize callback.
                // Through a slot rather than moved in: a callback the engine drops
                // unrun (a failed rotate) must not finalize the capture under this
                // lock, and a failed rotate keeps it as the current one, as 1.4 did.
                let slot = Arc::new(Mutex::new(st.current_audio.take()));
                let me = self.clone();
                let handed = slot.clone();
                // Under the state lock, which `stop_core` takes to end the run: a stop
                // either sees this ticket or comes before the rotation.
                let ticket = self.inner.finalizing.enter();
                let rotate = st.engine.as_ref().map(|e| {
                    e.rotate(
                        &next.video,
                        Box::new(move |frames| {
                            // Dropped at the end, after the join.
                            let _ticket = ticket;
                            let audio = lock(&handed).take();
                            me.on_segment_finalized(&old, audio, frames)
                        }),
                    )
                });
                // Gone unless the finalize worker still holds the callback.
                let unrun = Arc::try_unwrap(slot)
                    .ok()
                    .and_then(|m| m.into_inner().unwrap_or_else(PoisonError::into_inner));
                match rotate {
                    Some(Err(engine::RotateError::CodecRejected(e))) => {
                        st.current_audio = unrun;
                        // A stalled AV1 writer ruled AV1 out: a silent rebuild on H.264,
                        // not a failure to count or report.
                        log::write(&format!("rotate failed: {e}"));
                        let me = self.clone();
                        spawn_mta("DejaVu rotate error", move || me.on_codec_rejected());
                        return;
                    }
                    Some(Err(engine::RotateError::Failed(e))) => {
                        st.current_audio = unrun;
                        // A writer that cannot be created mid-rotation is an engine
                        // death, not a process death: route it into the restart
                        // machinery.
                        log::write(&format!("rotate failed: {e}"));
                        let me = self.clone();
                        spawn_mta("DejaVu rotate error", move || {
                            me.on_engine_error(format!("rotate: {e}"))
                        });
                        return;
                    }
                    Some(Ok(())) => {
                        orphan = unrun;
                        rotated = true;
                    }
                    None => st.current_audio = unrun,
                }
            }
        }
        drop(orphan);

        if retarget {
            self.restart();
        } else if rotated {
            // Spawned, unlike 1.4's inline call: 1.4's timer ticks ran on separate pool
            // threads, so a hung endpoint activation never stopped rotation. Here one
            // hung call would freeze the cycle thread and the segment would grow until
            // the disk filled.
            let me = self.clone();
            spawn_mta("DejaVu audio", move || me.start_audio());
        }
    }

    /// Runs on the finalize worker once the rotated-out segment's writer has finalized.
    /// The audio chunk records marginally past the video seam; the mux does not mind a
    /// tail.
    fn on_segment_finalized(
        &self,
        p: &SegmentPaths,
        audio: Option<MtaSend<AudioLoopback>>,
        frames: u32,
    ) {
        // Finalized before the join, which reads the file it writes.
        drop(audio);

        // Zero frames across a whole segment means the source silently delivered
        // nothing: a sleeping or locked screen, or a dead capture source. A static
        // desktop still yields its initial frames, so this does not misfire when idle.
        if frames > 0 {
            join_segment(&p.video, &p.audio, &p.segment);
            self.state().failure.on_good_segment();
        } else {
            try_delete(&p.video);
            try_delete(&p.audio);
            let rebuild = {
                let mut st = self.state();
                // Keep cycling (recording resumes the moment the desktop is back) but
                // move future capture to the main display in case the source is dead.
                // Reported once, never silently.
                let action = st.failure.on_empty_segment();
                if action.report_fallback {
                    log::write("segment had zero frames; falling back to the main display");
                    (self.inner.on_failed)(
                        "Capture produced no frames; watching the main display until it recovers."
                            .into(),
                    );
                }
                // A frame pool killed without an error (TDR, driver update, GPU switch,
                // resume) delivers nothing forever, and when the target already IS the
                // fallback display the retarget check never differs: a full rebuild is
                // the only way back. Once per streak: a locked screen also produces
                // empty segments.
                action.rebuild
            };
            if rebuild {
                log::write("two empty segments; rebuilding the capture engine");
                let me = self.clone();
                spawn_mta("DejaVu restart", move || me.restart());
            }
        }
        self.prune();
    }

    /// The engine's AV1 path (or its colour tags) can't write MP4 on this PC. Not a
    /// failure to count or report: rebuild, and the new engine runs without it.
    fn on_codec_rejected(&self) {
        if self.running() {
            log::write("rebuilding the capture engine without what AV1 failed on");
            let me = self.clone();
            spawn_mta("DejaVu restart", move || me.restart());
        }
    }

    /// HDR10 was ruled out for the session after its engine started (a late self-test
    /// failure, or the writer through `on_engine_error`). Not a failure to count: the
    /// policy hears of it, and the restart comes back up in SDR (`start_format`).
    /// Several reports can arrive for one engine (a late self-test failure and its
    /// writer's error, a sink error and a rotation's): only a restart that still finds
    /// an Hdr10 engine running, once it holds `engine_op`, restarts.
    fn on_hdr_rejected(&self) {
        policy::wake(&self.inner);
        if self.running() {
            log::write("hdr: the HDR encoder failed; restarting in SDR");
            let me = self.clone();
            spawn_mta("DejaVu restart", move || {
                let _op = me.inner.engine_op();
                if !matches!(me.engine_format(), Some(CaptureFormat::Hdr10 { .. })) {
                    log::write("hdr: already off HDR10; no second restart");
                    return;
                }
                me.restart_locked();
            });
        }
    }

    /// Runs the HDR-rejected path as an engine report would. For tests.
    #[doc(hidden)]
    pub fn debug_on_hdr_rejected(&self) {
        self.on_hdr_rejected();
    }

    fn on_engine_error(&self, message: String) {
        log::write(&format!("engine error: {message}"));
        // Never toward the give-up or the display fallback: recording goes on in SDR.
        if hdr_poisoned(&message) {
            self.on_hdr_rejected();
            return;
        }
        let give_up = {
            let mut st = self.state();
            let action = st.failure.on_engine_error();
            if action.report {
                (self.inner.on_failed)(message.clone());
            }
            action.give_up
        };

        if !self.running() {
            return;
        }

        let me = self.clone();
        if !give_up {
            spawn_mta("DejaVu restart", move || me.restart());
            return;
        }

        // Repeated failures: tear down COMPLETELY, report once per streak, and retry on
        // a cool-down instead of dying for good. "It silently stopped recording" must
        // never be this app.
        spawn_mta("DejaVu give-up", move || {
            {
                let _op = me.inner.engine_op();
                me.stop();
            }
            let (first, streak) = {
                let mut st = me.state();
                let first = st.failure.on_give_up();
                (first, st.failure.give_up_streak)
            };
            log::write(&format!(
                "buffering paused after repeated failures (streak {streak}); retrying in 60 s"
            ));
            if first {
                (me.inner.on_failed)(format!(
                    "Recording keeps failing; retrying every minute. {message}"
                ));
            }
            thread::sleep(GIVE_UP_RETRY);
            let _op = me.inner.engine_op();
            let paused = me.state().manually_paused;
            if !me.running() && !paused {
                me.start();
            }
        });
    }

    /// Deletes segments beyond the largest possible window. By count, not wall clock: a
    /// forward clock jump (first NTP sync, dual-boot RTC offset) used to age out the
    /// entire buffer in one sweep. Segments within the window of the newest one are
    /// kept whatever the count says, so segments cut short by an early rotation never
    /// shrink the buffer.
    ///
    /// A segment a save in flight still stitches (`Picked`) is skipped, whatever the
    /// count: recording goes on during a save's remux, so new segments arrive, and a
    /// shrunk window prunes, while it reads.
    fn prune(&self) {
        let buffer_minutes = self.config().buffer_minutes;
        let keep = prune_keep(buffer_minutes, self.inner.segment_seconds);
        let span = prune_span_secs(buffer_minutes, self.inner.segment_seconds);
        self.prune_with(keep, span);
    }

    fn prune_with(&self, keep: usize, span: i64) {
        // Listed, filtered and deleted under the pins lock: a save picking meanwhile
        // waits for these deletes, and then lists what is left.
        let pins = lock(&self.inner.pins);
        let victims =
            prune_victims_pinned(&list_segments(&self.inner.buffer_dir), keep, span, &pins);
        for victim in victims {
            try_delete(&victim);
            try_delete(&tracks_sidecar(&victim));
            // Kept by a join that could not finish, or left by a crash between deletes.
            for half in segment_halves(&victim) {
                try_delete(&half);
            }
        }
    }
}

/// Whether `name` (a process name, `.exe` or not) is one of `names`, in any case.
fn named_in(names: &[String], name: &str) -> bool {
    fn stem(n: &str) -> &str {
        let n = n.trim();
        match n.len().checked_sub(4) {
            Some(i) if n.is_char_boundary(i) && n[i..].eq_ignore_ascii_case(".exe") => &n[..i],
            _ => n,
        }
    }
    let name = stem(name);
    names.iter().any(|n| stem(n).eq_ignore_ascii_case(name))
}

/// How often the cycle thread asks the running capture whether its mix guard wants a
/// new segment. An atomic read under a `try_lock`, so it costs nothing.
const GUARD_POLL: Duration = Duration::from_millis(250);
/// Early rotations are at least this far apart, so a Discord that keeps restarting
/// cannot spin the segment cycle.
const EARLY_ROTATION_GAP: Duration = Duration::from_secs(5);

fn timer_loop(rx: mpsc::Receiver<TimerCmd>, inner: Weak<Inner>, period: Duration) {
    let mut due: Option<Instant> = None;
    let mut last_early: Option<Instant> = None;
    let mut settle = MapSettle::new(0, Instant::now());
    loop {
        let cmd = match due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(at) => {
                rx.recv_timeout(at.saturating_duration_since(Instant::now()).min(GUARD_POLL))
            }
        };
        match cmd {
            Ok(TimerCmd::Arm) => due = Some(Instant::now() + period),
            Ok(TimerCmd::Disarm) => due = None,
            Ok(TimerCmd::Quit) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let b = ReplayBuffer { inner };
                let timed = due.is_some_and(|at| Instant::now() >= at);
                // A Discord the segment's route cannot keep out: the same rotation as a
                // timed one, now, so the next segment's route excludes it.
                let gap_ok = last_early.is_none_or(|t| t.elapsed() >= EARLY_ROTATION_GAP);
                let guard_hit = !timed && gap_ok && b.audio_wants_new_segment();
                // A toggle's ask, under the same gap, once the map has not moved for
                // `TOGGLE_SETTLE`, so a run of toggles is planned once from the map it
                // ends with. One whose map is back to the running segment's is dropped
                // (`ask_step`), so ten toggles in a row give one rotation at most. A
                // timed rotation carries it, and every audio plan drops the asks from
                // before it (`audio_plan`), so a toggle while paused rotates nothing
                // later.
                let generation = b.inner.map_gen.load(Ordering::SeqCst);
                let settled = settle.settled(generation, Instant::now());
                let asked = !timed
                    && !guard_hit
                    && b.running()
                    && b.inner.live.rotate_wanted.load(Ordering::SeqCst);
                // Two locals: the leaf lock is released (cloned) before `app_map` takes
                // the config and apps locks.
                let planned_matches = asked && {
                    let planned = read(&b.inner.planned_map);
                    let current = b.app_map();
                    planned.is_some_and(|p| p == current)
                };
                let toggled = match ask_step(asked, planned_matches, gap_ok, settled) {
                    AskStep::Idle | AskStep::Wait => false,
                    AskStep::Drop => {
                        b.inner.live.rotate_wanted.store(false, Ordering::SeqCst);
                        // A toggle bumps the generation before it asks: one that came
                        // since this check keeps its ask.
                        if b.inner.map_gen.load(Ordering::SeqCst) != generation {
                            b.inner.live.rotate_wanted.store(true, Ordering::SeqCst);
                        }
                        false
                    }
                    AskStep::Rotate => b.inner.live.rotate_wanted.swap(false, Ordering::SeqCst),
                };
                if timed {
                    b.inner.live.rotate_wanted.store(false, Ordering::SeqCst);
                }
                let early = guard_hit || toggled;
                if !timed && !early {
                    continue;
                }
                if early {
                    last_early = Some(Instant::now());
                    log::write(if toggled {
                        "audio: starting a new segment early for an app setting"
                    } else {
                        "audio: starting a new segment early to keep an app out of track 1"
                    });
                    due = Some(Instant::now() + period);
                } else {
                    // The period runs from the tick, not from the end of a slow cycle.
                    due = due.map(|at| (at + period).max(Instant::now()));
                }
                dejavu_core::panic::contained("cycle", || b.cycle());
            }
        }
    }
}

fn prepare_dirs(buffer_dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(buffer_dir)?;
    // On exactly the machines that crash most, quarantined buffers accumulate
    // gigabytes forever.
    let quarantine = paths::quarantine_dir_of(buffer_dir);
    if quarantine.is_dir() {
        let cutoff = SystemTime::now()
            .checked_sub(QUARANTINE_MAX_AGE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        for e in fs::read_dir(&quarantine)?.flatten() {
            let Ok(meta) = e.metadata() else {
                continue;
            };
            if meta.is_file() && meta.modified().is_ok_and(|m| m < cutoff) {
                try_delete(&e.path());
            }
        }
    }
    Ok(())
}

fn now() -> NaiveDateTime {
    Local::now().naive_local()
}

/// `seg_*.mp4` files with a parseable stamp. An unreadable directory lists nothing.
pub(crate) fn list_segments(dir: &Path) -> Vec<(PathBuf, NaiveDateTime)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("seg_") || !name.to_ascii_lowercase().ends_with(".mp4") {
                return None;
            }
            parse_segment_start(&path).map(|start| (path, start))
        })
        .collect()
}

/// The start stamps of everything a save could stitch: the finished `seg_` files and
/// the `vid_` file still being written. Without the latter the first segment of a run
/// reads as nothing buffered for a whole segment length.
fn list_buffer_starts(dir: &Path) -> Vec<NaiveDateTime> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let name = name.to_str()?;
            if !name.to_ascii_lowercase().ends_with(".mp4") {
                return None;
            }
            if name.starts_with("seg_") {
                parse_segment_start(Path::new(name))
            } else {
                let stamp = name.strip_prefix("vid_")?;
                parse_segment_start(Path::new(&format!("seg_{stamp}")))
            }
        })
        .collect()
}

/// Turns a finished video (and its audio chunk, when one exists) into the final segment
/// file. A failed mux degrades to silent video: a replay without audio beats no replay.
/// A video that does not decode is dropped rather than kept: the ring is pruned by
/// count, so junk segments (one per restart while a broken AV1 path failed every second,
/// #9 #10) pushed every good segment out of the buffer.
///
/// The join is crash safe; no step loses the track roles: (1) the `seg_` part file is
/// written and its tracks named; (2) only when naming failed on a multi-track file,
/// `seg_<ts>.tracks` is written (through `.tracks.part`) from the `aud_` sidecar; (3) the
/// part file is renamed into place; (4) only then `vid_`, `aud_` and `aud_<ts>.tracks` go.
/// A crash before (3) leaves the `vid_` + `aud_` + sidecar pair for recovery to join
/// again; after (3) a named `seg_` or a `seg_` with its sidecar. A rename another process
/// blocks is retried, then the part is hard linked into place. When neither works, or
/// the roles of a multi-track `seg_` could not be written anywhere, the halves stay for
/// recovery to join again (prune deletes them with their `seg_`).
#[doc(hidden)]
pub fn join_segment(video: &Path, audio: &Path, segment: &Path) {
    join_segment_with(video, audio, segment, JoinHook::default());
}

/// Test hooks for [`join_segment_with`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default)]
pub struct JoinHook {
    /// Returns right after this step (1 to 3), as a crash there would.
    pub stop_after: Option<u8>,
    /// Naming the part file's tracks fails, as a full disk or a locked file would make
    /// it.
    pub fail_patch: bool,
    /// Writing `seg_<ts>.tracks` fails, as a full disk would make it.
    pub fail_sidecar: bool,
    /// The part file is held open without delete sharing until the join returns, as an
    /// antivirus or indexer scanning the new file holds it, so its rename fails.
    pub lock_part: bool,
    /// Hard links fail, as they do on a volume without them.
    pub fail_link: bool,
}

/// How often the part file's rename is tried, and the wait between tries: a scanner
/// holding the new file usually lets go within a few hundred milliseconds.
const RENAME_TRIES: u32 = 5;
const RENAME_RETRY: Duration = Duration::from_millis(60);

/// [`join_segment`] with test hooks.
#[doc(hidden)]
pub fn join_segment_with(video: &Path, audio: &Path, segment: &Path, hook: JoinHook) {
    let name = segment
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let part = remux::part_path(segment);
    let aud_tracks = tracks_sidecar(audio);
    let seg_tracks = tracks_sidecar(segment);
    // Left by a join a crash cut off; the inputs still hold everything.
    try_delete(&part);
    if audio.is_file() {
        let joined = remux::mux_parallel_part(video, audio, &part).and_then(|tracks| {
            let titles: Vec<String> = tracks.iter().map(|t| t.title.clone()).collect();
            let named = if hook.fail_patch {
                Err("test hook".to_string())
            } else {
                remux::name_part(&part, &titles, false)
            };
            if let Err(e) = &named {
                log::write(&format!("save: could not name audio tracks: {e} ({name})"));
            }
            let decodes = mf::probe_video(&part, 1).map(|p| p.frames > 0)?;
            Ok((decodes, tracks.len() > 1 && named.is_err()))
        });
        match joined {
            // The parts are only discarded once the joined file provably decodes.
            Ok((true, unnamed)) => {
                if hook.stop_after == Some(1) {
                    return;
                }
                // The halves stay when the segment would lose roles they still hold.
                let mut keep_halves = false;
                // A process-loopback segment's route travels on in `seg_<ts>.tracks`:
                // the save moves its audio by it (spike S2). Losing it costs only the
                // move, so the halves do not stay for it.
                let moves = remux::audio_shift_of(audio) != 0;
                if unnamed || moves {
                    let copy = || {
                        if hook.fail_sidecar {
                            Err(std::io::Error::other("test hook"))
                        } else {
                            copy_sidecar(&aud_tracks, &seg_tracks)
                        }
                    };
                    if let Err(e) = copy().or_else(|_| copy()) {
                        keep_halves = unnamed && aud_tracks.is_file();
                        let kept = if keep_halves {
                            "; its halves stay for recovery"
                        } else {
                            ""
                        };
                        let what = if unnamed {
                            "segment track names could not be kept"
                        } else {
                            "segment route could not be kept, its audio is not moved"
                        };
                        log::write(&format!("{what}: {e} ({name}){kept}"));
                    }
                } else {
                    // From an earlier join a crash cut off; this segment is named.
                    try_delete(&seg_tracks);
                }
                if hook.stop_after == Some(2) {
                    return;
                }
                let lock = hook.lock_part.then(|| hold_open(&part));
                let placed = match rename_retrying(&part, segment) {
                    Ok(()) => true,
                    Err(e) => {
                        log::write(&format!("segment rename failed: {e} ({name})"));
                        // Linking needs no delete access: the joined file goes in place
                        // while the holder still has the part open.
                        let linked = link(&part, segment, hook);
                        if let Err(e) = &linked {
                            log::write(&format!("segment link failed: {e} ({name})"));
                        }
                        // Fails while the holder has it open; the startup sweep gets it.
                        try_delete(&part);
                        linked.is_ok()
                    }
                };
                drop(lock);
                if !placed {
                    // The halves stay for recovery to join again; a silent copy keeps the
                    // segment in this session's saves, and prune takes the halves along
                    // with it.
                    try_delete(&seg_tracks);
                    if let Err(e) =
                        link(video, segment, hook).or_else(|_| copy_whole(video, segment))
                    {
                        log::write(&format!("segment kept as its halves only: {e} ({name})"));
                    }
                    return;
                }
                if hook.stop_after == Some(3) {
                    return;
                }
                if !keep_halves {
                    try_delete(video);
                    try_delete(audio);
                    try_delete(&aud_tracks);
                }
                return;
            }
            Ok((false, _)) => {
                log::write(&format!(
                    "muxed segment did not decode; keeping silent video ({name})"
                ));
                try_delete(&part);
                try_delete(audio);
                try_delete(&aud_tracks);
            }
            Err(e) => {
                log::write(&format!("segment mux failed: {e} ({name})"));
                try_delete(&part);
                try_delete(audio);
                try_delete(&aud_tracks);
            }
        }
    }
    // A silent segment has no tracks to name.
    try_delete(&aud_tracks);
    try_delete(&seg_tracks);
    if !mf::probe_video(video, 1).is_ok_and(|p| p.frames > 0) {
        log::write(&format!("segment video did not decode; dropped ({name})"));
        try_delete(video);
        return;
    }
    // Replaces an existing segment. The video gone or locked means the segment is lost.
    let _ = fs::rename(video, segment);
}

/// `fs::rename`, tried [`RENAME_TRIES`] times [`RENAME_RETRY`] apart.
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 1;
    loop {
        match fs::rename(from, to) {
            Err(_) if tries < RENAME_TRIES => {
                tries += 1;
                thread::sleep(RENAME_RETRY);
            }
            done => return done,
        }
    }
}

/// `to` as a second name of `from`. Never replaces an existing `to`.
fn link(from: &Path, to: &Path, hook: JoinHook) -> std::io::Result<()> {
    if hook.fail_link {
        return Err(std::io::Error::other("test hook"));
    }
    fs::hard_link(from, to)
}

/// Copies `from` to `to`; a copy cut short leaves no `to` behind. Never replaces an
/// existing `to`.
fn copy_whole(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    let copied = fs::copy(from, to).map(|_| ());
    if copied.is_err() {
        try_delete(to);
    }
    copied
}

/// `path` opened for reading and shared for reading only, so a rename or delete of it
/// fails while it is open (test hook).
fn hold_open(path: &Path) -> Option<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .ok()
}

/// Copies the sidecar `from` to `to` through `<to>.part`, flushed before the rename, so
/// `to` is either whole or absent.
fn copy_sidecar(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let text = fs::read(from)?;
    let mut part = to.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let written = (|| {
        let mut f = fs::File::create(&part)?;
        f.write_all(&text)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&part, to)
    })();
    if written.is_err() {
        try_delete(&part);
    }
    written
}

/// Why a save or a trim refuses a path the media stack can't open (1.4's text, without its em dash).
pub(crate) const PATH_TOO_LONG: &str =
    "The save path is too long for Windows' media stack. Choose a shorter replays folder.";

/// The root of `dir` as `GetPathRoot` names it (`C:\`), and the bytes free there for
/// this user. `None` when the query fails: the write decides.
pub(crate) fn free_space(dir: &Path) -> Option<(String, u64)> {
    let full = std::path::absolute(dir).ok()?;
    let mut root = PathBuf::new();
    for c in full.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => root.push(c.as_os_str()),
            _ => break,
        }
    }
    let mut available = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(full.as_os_str()),
            Some(&mut available),
            None,
            None,
        )
    }
    .ok()?;
    Some((root.to_string_lossy().into_owned(), available))
}

fn try_delete(path: &Path) {
    // Still being written or scanned; the next prune gets it.
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A toy cycle thread: polls every `GUARD_POLL`, toggles at the given times (ms)
    /// to the given state, and timed rotations at `timed` (ms). Every plan, early or
    /// timed, drops the asks from before it and records its map at once, as
    /// `start_audio` does, though its devices take seconds to start after that.
    /// Returns the early rotations (ms) and the map the last segment was planned with.
    fn simulate_asks(
        planned: AppState,
        toggles: &[(u64, AppState)],
        timed: &[u64],
        until_ms: u64,
    ) -> (Vec<u64>, AppState) {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let (mut now_state, mut planned_state) = (planned, planned);
        let (mut generation, mut asked) = (0u64, false);
        let mut settle = MapSettle::new(generation, t0);
        // The last early rotation was long ago.
        let mut last_early: Option<u64> = None;
        let mut rotations = Vec::new();
        let mut next = toggles.iter().peekable();
        let mut ms = 0;
        while ms <= until_ms {
            while let Some(&&(t, to)) = next.peek() {
                if t > ms {
                    break;
                }
                next.next();
                now_state = to;
                generation += 1;
                asked = true;
            }
            if timed.contains(&ms) {
                asked = false;
                planned_state = now_state;
            }
            if ms % GUARD_POLL.as_millis() as u64 == 0 && !timed.contains(&ms) {
                let gap_ok =
                    last_early.is_none_or(|t| ms - t >= EARLY_ROTATION_GAP.as_millis() as u64);
                let settled = settle.settled(generation, at(ms));
                match ask_step(asked, now_state == planned_state, gap_ok, settled) {
                    AskStep::Idle | AskStep::Wait => {}
                    AskStep::Drop => asked = false,
                    AskStep::Rotate => {
                        asked = false;
                        last_early = Some(ms);
                        rotations.push(ms);
                        planned_state = now_state;
                    }
                }
            }
            ms += 50;
        }
        (rotations, planned_state)
    }

    #[test]
    fn ten_toggles_in_two_seconds_give_one_rotation() {
        // Own was planned; ten toggles 200 ms apart that end on Mix.
        let toggles: Vec<(u64, AppState)> = (0..10u64)
            .map(|i| {
                let to = if i % 2 == 0 {
                    AppState::Own
                } else {
                    AppState::Mix
                };
                (i * 200, to)
            })
            .collect();
        let (rot, planned) = simulate_asks(AppState::Own, &toggles, &[], 15_000);
        assert_eq!(rot.len(), 1, "{rot:?}");
        assert_eq!(planned, AppState::Mix, "planned from the map they end with");
        assert!(
            rot[0] >= 1800 + 500 && rot[0] <= 1800 + 500 + 250,
            "{rot:?}"
        );
    }

    #[test]
    fn toggles_that_end_where_the_segment_was_planned_give_none() {
        let toggles: Vec<(u64, AppState)> = (0..10u64)
            .map(|i| {
                let to = if i % 2 == 0 {
                    AppState::Mix
                } else {
                    AppState::Own
                };
                (i * 200, to)
            })
            .collect();
        let (rot, _) = simulate_asks(AppState::Own, &toggles, &[], 15_000);
        assert!(rot.is_empty(), "{rot:?}");
    }

    #[test]
    fn one_toggle_rotates_once_soon() {
        let (rot, planned) = simulate_asks(AppState::Mix, &[(100, AppState::Own)], &[], 15_000);
        assert_eq!(rot.len(), 1, "{rot:?}");
        assert!(rot[0] <= 100 + 500 + 250, "{rot:?}");
        assert_eq!(planned, AppState::Own);
    }

    #[test]
    fn a_toggle_inside_the_gap_waits_for_it_and_rotates_once() {
        // A second change 1 s after the first rotation: one more rotation, at the end
        // of the 5 s gap, and nothing after.
        let (rot, _) = simulate_asks(
            AppState::Mix,
            &[(0, AppState::Own), (1500, AppState::Mix)],
            &[],
            20_000,
        );
        assert_eq!(rot.len(), 2, "{rot:?}");
        assert!(
            rot[1] - rot[0] >= EARLY_ROTATION_GAP.as_millis() as u64,
            "{rot:?}"
        );
        assert!(
            rot[1] - rot[0] <= EARLY_ROTATION_GAP.as_millis() as u64 + 250,
            "{rot:?}"
        );
    }

    #[test]
    fn a_toggle_back_while_a_new_segment_starts_still_rotates() {
        // Own was planned. A toggle to Mix, then a timed rotation plans Mix before the
        // ask settles. While that segment's devices start, the user goes back to Own:
        // the running segment holds Mix, so the ask must rotate, not be dropped as if
        // the old Own segment were still the one running.
        let (rot, planned) = simulate_asks(
            AppState::Own,
            &[(0, AppState::Mix), (400, AppState::Own)],
            &[200],
            15_000,
        );
        assert_eq!(rot.len(), 1, "{rot:?}");
        assert!(rot[0] >= 400 + 500 && rot[0] <= 400 + 500 + 250, "{rot:?}");
        assert_eq!(planned, AppState::Own);
    }

    #[test]
    fn a_timed_rotation_answers_the_asks_before_it() {
        let (rot, planned) = simulate_asks(AppState::Own, &[(0, AppState::Mix)], &[200], 15_000);
        assert!(rot.is_empty(), "{rot:?}");
        assert_eq!(planned, AppState::Mix);
    }

    #[test]
    fn an_ask_whose_map_is_already_planned_is_dropped() {
        assert_eq!(ask_step(false, false, true, true), AskStep::Idle);
        assert_eq!(ask_step(true, true, false, false), AskStep::Drop);
        assert_eq!(ask_step(true, true, true, true), AskStep::Drop);
        assert_eq!(ask_step(true, false, false, true), AskStep::Wait);
        assert_eq!(ask_step(true, false, true, false), AskStep::Wait);
        assert_eq!(ask_step(true, false, true, true), AskStep::Rotate);
    }

    #[test]
    fn a_derived_map_follows_discord_track() {
        let mut c = Config::defaults(PathBuf::from("clips"));
        c.discord_track = false;
        let mut m = apps::initial(&c);
        assert_eq!(m.discord, DiscordState::Off);
        // A 1.x user (or the 2.0 control before P12) turns discordTrack on after start.
        c.discord_track = true;
        follow_discord_track(&mut m, &c);
        assert_eq!(m.discord, DiscordState::Own);
        assert_eq!(
            m,
            apps::initial(&c),
            "the same map a start with that config derives"
        );
        c.discord_track = false;
        follow_discord_track(&mut m, &c);
        assert_eq!(m.discord, DiscordState::Off);
    }

    #[test]
    fn a_toggle_asks_for_a_join_or_a_rotation() {
        assert_eq!(toggle_ask(AppState::Off, true), ToggleAsk::Nothing);
        assert_eq!(toggle_ask(AppState::Off, false), ToggleAsk::Nothing);
        assert_eq!(toggle_ask(AppState::Mix, true), ToggleAsk::Join);
        assert_eq!(toggle_ask(AppState::Mix, false), ToggleAsk::Rotate);
        assert_eq!(toggle_ask(AppState::Own, false), ToggleAsk::Rotate);
        assert_eq!(toggle_ask(AppState::Own, true), ToggleAsk::JoinAndRotate);
    }

    #[test]
    fn the_live_keys_and_mutes_follow_the_map() {
        let c = Config::defaults(PathBuf::from("clips"));
        let discord = discord_keys();
        let keys = |m: &AppMap, game: Option<&str>| live_keys(m, m, &c, game, &discord);
        let mut m = apps::initial(&c);
        // Off: kept out of track 1 and its own track silent.
        assert!(apps::set_state(&mut m, "spotify", AppState::Off, true));
        let (k, muted) = keys(&m, None);
        assert!(k.contains(&"spotify".to_string()), "{k:?}");
        assert!(muted.contains("spotify"));
        // Mix and Own: in neither.
        for to in [AppState::Mix, AppState::Own] {
            assert!(apps::set_state(&mut m, "spotify", to, true));
            let (k, muted) = keys(&m, None);
            assert!(!k.contains(&"spotify".to_string()), "{to:?}: {k:?}");
            assert!(!muted.contains("spotify"), "{to:?}");
        }
        // A Discord client is in K whatever its state; only Off mutes its track.
        for (to, silent) in [(DiscordState::Off, true), (DiscordState::Own, false)] {
            apps::set_discord(&mut m, to);
            let (k, muted) = keys(&m, None);
            for d in &discord {
                assert!(k.contains(d), "{to:?}: {d} in K");
                assert_eq!(muted.contains(d), silent, "{to:?}: {d}");
            }
        }
        // The game set to Off is kept out and muted like any app.
        assert!(apps::set_state(&mut m, "game", AppState::Off, true));
        let (k, muted) = keys(&m, Some("game"));
        assert!(k.contains(&"game".to_string()) && muted.contains("game"));
        // A test's Discord stand-in (Off in the route map only) follows the Discord
        // state, as a client does.
        let mut route = m.clone();
        route.apps.insert(
            "standin".into(),
            apps::AppEntry {
                state: AppState::Off,
                pinned: false,
                title: None,
            },
        );
        let like = [discord.clone(), vec!["standin".to_string()]].concat();
        let (k, muted) = live_keys(&m, &route, &c, None, &like);
        assert!(k.contains(&"standin".to_string()) && !muted.contains("standin"));
        apps::set_discord(&mut m, DiscordState::Off);
        assert!(live_keys(&m, &route, &c, None, &like).1.contains("standin"));
    }

    #[test]
    fn device_tracks_are_the_connected_non_default_devices_by_name() {
        let out = |id: &str, name: &str, is_default: bool| OutputDevice {
            id: id.into(),
            name: name.into(),
            is_default,
        };
        let outputs = [
            out("{spk}", "Speakers", true),
            out("{chat}", "Sonar Chat", false),
            out("{media}", "Sonar Media", false),
            out("{twin}", "Sonar Chat", false),
        ];
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let pair = |id: &str, name: &str| (id.to_string(), name.to_string());
        // The config's order; the id as Windows lists it; a device that is not
        // connected has no track.
        assert_eq!(
            device_tracks_of(&ids(&["{MEDIA}", "{gone}", "{chat}"]), &outputs),
            [pair("{media}", "Sonar Media"), pair("{chat}", "Sonar Chat")]
        );
        // The default device is the mix, never a track of its own; a name comes once.
        assert_eq!(
            device_tracks_of(&ids(&["{spk}", "{chat}", "{twin}"]), &outputs),
            [pair("{chat}", "Sonar Chat")]
        );
        assert!(device_tracks_of(&[], &outputs).is_empty());
    }

    #[test]
    fn each_planned_device_track_records_its_own_device() {
        let devices = vec![
            ("{media}".to_string(), "Media".to_string()),
            ("{chat}".to_string(), "Microphone".to_string()),
            ("{wave}".to_string(), "Wave".to_string()),
        ];
        let names: Vec<String> = devices.iter().map(|(_, n)| n.clone()).collect();
        // Mix, Game, Microphone, an Own app and the copy leave one slot: Media gets it;
        // the device named like a role is renamed, not paired with the wrong id.
        let wants = [AppTrackWant {
            key: "spotify".into(),
            title: "Spotify".into(),
            is_discord: false,
            pinned: false,
            last_active_ms: 1,
        }];
        let set = plan_tracks(&TrackInputs {
            system: true,
            mic: true,
            app_only_window: false,
            discord_track: false,
            device_tracks: &names,
            apps: &wants,
            mix_copy: true,
        });
        let got = device_track_ids(&set, &devices);
        assert_eq!(got.len(), 1, "{set:?}");
        assert_eq!(
            (got[0].0.title.as_str(), got[0].1.as_str()),
            ("Media", "{media}")
        );
        // With room for every device, each one pairs in order, the renamed one too.
        let set = plan_tracks(&TrackInputs {
            system: true,
            mic: true,
            app_only_window: false,
            discord_track: false,
            device_tracks: &names[..2],
            apps: &[],
            mix_copy: true,
        });
        let got: Vec<(String, String)> = device_track_ids(&set, &devices)
            .into_iter()
            .map(|(t, id)| (t.title, id))
            .collect();
        assert_eq!(got.len(), 2, "{set:?}");
        assert_eq!(got[0], ("Media".to_string(), "{media}".to_string()));
        assert_eq!(got[1].1, "{chat}");
        assert_ne!(got[1].0, "Microphone");
    }

    #[test]
    fn the_apps_writer_tries_a_failed_write_again() {
        let dir = dejavu_core::testdir::TestDir::at(
            std::env::temp_dir().join(format!("dejavu-p9-retry-{}", std::process::id())),
        );
        // A file where the data directory should be: every write fails.
        let blocked = dir.join("blocked");
        fs::write(&blocked, b"x").unwrap();
        let w = Arc::new(AppsWriter::default());
        let d = Arc::new(RwLock::new(blocked));
        let worker = {
            let (w, d) = (Arc::clone(&w), Arc::clone(&d));
            thread::spawn(move || w.run(&d))
        };
        let mut m = apps::initial(&Config::defaults(PathBuf::from("clips")));
        apps::set_state(&mut m, "spotify", AppState::Own, true);
        w.push(m.clone());
        assert!(
            !w.flush(Duration::from_millis(300)),
            "nothing is written yet"
        );
        assert!(lock(&w.queue).dirty(), "the toggle is still owed");
        // The directory works again: the same map is written at the next try, with
        // no new toggle.
        let good = dir.join("data");
        write(&d, good.clone());
        assert!(w.flush(Duration::from_secs(5)), "written on a retry");
        let text = fs::read_to_string(good.join(apps::APPS_FILE)).unwrap();
        assert_eq!(apps::parse(&text).unwrap(), m);
        // At exit a map that still cannot be written gets one last try, and the
        // worker ends.
        write(&d, dir.join("blocked"));
        apps::set_state(&mut m, "spotify", AppState::Off, true);
        w.push(m);
        w.stop();
        worker.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extras_keep_out_has_every_kept_out_key_and_no_marker() {
        let k = vec![
            "*".to_string(),
            apps::SYSTEM_SOUNDS_KEY.to_string(),
            "discord".to_string(),
            "spotify".to_string(),
        ];
        let out = extras_keep_out(&["Discord".to_string()], &k);
        assert_eq!(out, ["Discord", "spotify"]);
    }

    #[test]
    fn the_status_names_the_apps_that_hold_track_one() {
        let mut map = apps::initial(&Config::defaults(PathBuf::from("clips")));
        map.apps.insert(
            "spotify".into(),
            apps::AppEntry {
                state: AppState::Off,
                pinned: false,
                title: Some("Spotify".into()),
            },
        );
        let held = |keys: &[&str]| TrackOne::FailClosed {
            root: 4,
            held_roots: vec![8],
            held: keys.iter().map(|k| k.to_string()).collect(),
        };
        assert_eq!(
            track_one_status_text(Some(&held(&["spotify"])), &map),
            "Track 1 paused: Spotify is off and cannot be separated"
        );
        assert_eq!(
            track_one_status_text(Some(&held(&["spotify", "vlc"])), &map),
            "Track 1 paused: Spotify, vlc are off and cannot be separated"
        );
        assert!(track_one_status_text(Some(&TrackOne::Endpoint), &map).contains("checked"));
    }

    #[test]
    fn the_apps_writer_writes_the_newest_map_and_flushes() {
        let dir = dejavu_core::testdir::TestDir::at(
            std::env::temp_dir().join(format!("dejavu-p9-writer-{}", std::process::id())),
        );
        let w = Arc::new(AppsWriter::default());
        let d = Arc::new(RwLock::new(dir.to_path_buf()));
        let worker = {
            let (w, d) = (Arc::clone(&w), Arc::clone(&d));
            thread::spawn(move || w.run(&d))
        };
        let mut m = apps::initial(&Config::defaults(PathBuf::from("clips")));
        for to in [AppState::Off, AppState::Mix, AppState::Own] {
            apps::set_state(&mut m, "spotify", to, true);
            w.push(m.clone());
        }
        assert!(w.flush(Duration::from_secs(5)), "flushed");
        let text = fs::read_to_string(dir.join(apps::APPS_FILE)).unwrap();
        assert_eq!(
            apps::parse(&text).unwrap().apps["spotify"].state,
            AppState::Own
        );
        w.stop();
        worker.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_keeps_one_engine_op_for_its_stop() {
        let now = Instant::now();
        assert_eq!(
            engine_op_wait(now + SHUTDOWN_BUDGET, now),
            SHUTDOWN_BUDGET - ENGINE_OP_TIMEOUT
        );
        assert_eq!(
            engine_op_wait(now + Duration::from_millis(800), now),
            Duration::ZERO
        );
        assert_eq!(
            engine_op_wait(now, now + Duration::from_secs(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn a_rejected_hdr_wish_starts_the_display_rule_sdr_format() {
        let hdr = CaptureFormat::Hdr10 {
            sdr_white_nits: 240.0,
        };
        let tone = CaptureFormat::SdrFromHdrDisplay {
            sdr_white_nits: 240.0,
        };
        // HDR allowed: every wish is built as asked.
        for f in [CaptureFormat::Sdr, tone, hdr] {
            assert_eq!(start_format(f, false), f);
        }
        // HDR rejected: no restart rebuilds a poisoned `Hdr10`, whatever the wish says.
        assert_eq!(start_format(hdr, true), engine::sdr_format_for(240.0));
        assert_eq!(
            start_format(hdr, true),
            CaptureFormat::Sdr,
            "D-B5 ships no-go"
        );
        assert_eq!(start_format(tone, true), tone);
        assert_eq!(start_format(CaptureFormat::Sdr, true), CaptureFormat::Sdr);
    }

    #[test]
    fn an_hdr_poison_is_told_apart_from_other_engine_errors() {
        use dejavu_core::capture_math::HDR_POISON_TAG;
        assert!(hdr_poisoned(&format!("{HDR_POISON_TAG}write: 0xC00D4A45")));
        // The rotation path prefixes its own stage.
        assert!(hdr_poisoned(&format!("rotate: {HDR_POISON_TAG}writer: x")));
        assert!(!hdr_poisoned("rotate: writer: x"));
        assert!(!hdr_poisoned("capture size changed to 10x10"));
    }

    #[test]
    fn a_stop_waits_for_finalizes_inside_its_engine_op() {
        assert!(STOP_BUDGET < ENGINE_OP_TIMEOUT);
        assert_eq!(finalize_wait(Duration::ZERO), STOP_BUDGET);
        assert_eq!(
            finalize_wait(Duration::from_millis(300)),
            STOP_BUDGET - Duration::from_millis(300)
        );
        assert_eq!(finalize_wait(ENGINE_OP_TIMEOUT), Duration::ZERO);
    }

    #[test]
    fn in_flight_waits_for_every_ticket_and_gives_up_in_time() {
        let f = Arc::new(InFlight::default());
        assert!(f.wait_idle(Duration::ZERO), "nothing out");
        let a = f.enter();
        let b = f.enter();
        let t = Instant::now();
        assert!(!f.wait_idle(Duration::from_millis(50)), "two out");
        assert!(t.elapsed() >= Duration::from_millis(50));
        drop(a);
        assert!(!f.wait_idle(Duration::ZERO), "one still out");
        let late = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(b);
        });
        assert!(
            f.wait_idle(Duration::from_secs(5)),
            "woken by the last drop"
        );
        late.join().unwrap();
        // A ticket dropped by a panicking worker counts too.
        let c = f.enter();
        let _ = thread::spawn(move || {
            let _c = c;
            panic!("finalize worker");
        })
        .join();
        assert!(f.wait_idle(Duration::ZERO));
    }

    #[test]
    fn restart_worst_case_is_two_engine_ops_and_the_self_test() {
        assert_eq!(
            RESTART_WORST_CASE,
            2 * ENGINE_OP_TIMEOUT + AV1_SELF_TEST_WORST_CASE
        );
    }
}
