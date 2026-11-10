//! The capture-policy thread (stage 4, profiles lane).
//!
//! One `DejaVu policy` thread per buffer. Every [`POLICY_POLL`], or at once on
//! [`wake`], it reads the foreground process and the recorded display's colour state,
//! keeps the buffer's game pid, and switches the recording to a game's profile and back
//! and between HDR and SDR. It owns no COM objects and never waits on a buffer lock:
//! process and display queries, the config read lock for one clone per poll, a
//! `try_lock` for the engine's monitor, and restarts go through
//! `ReplayBuffer::policy_restart` on a thread of their own, so the poll never waits
//! behind a save or an engine op.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use dejavu_core::capture_math::CONVERT_SDR_ON_HDR;
use dejavu_core::config::{Config, GameProfileCfg};
use dejavu_core::hdr_math::{AdvancedColor, decide_hdr};
use dejavu_core::library_store::game_id;
use dejavu_core::log;
use dejavu_core::naming::sanitise;
pub use dejavu_core::profiles::POLICY_POLL;
use dejavu_core::profiles::{
    CaptureKind, GAME_DWELL, GameFocus, HdrWant, MIN_SWITCH_GAP, PROFILE_DWELL, Policy,
    PolicyDebounce, ProfileTracker, find_profile, pick_game_pid, resolve,
};

use crate::buffer::{Inner, ReplayBuffer, StartParams};
use crate::com::{lock, spawn_mta};
use crate::engine::{self, CaptureFormat};
use crate::native;

/// The wake-up flag. Shared with the buffer through an `Arc`, so the thread waits
/// without keeping the buffer alive.
#[derive(Default)]
pub(crate) struct Wake {
    woken: Mutex<bool>,
    cv: Condvar,
}

impl Wake {
    fn notify(&self) {
        *lock(&self.woken) = true;
        self.cv.notify_all();
    }

    /// Waits up to `d` or until notified, and clears the flag.
    fn wait(&self, d: Duration) {
        let mut woken = lock(&self.woken);
        if !*woken {
            woken = self
                .cv
                .wait_timeout(woken, d)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *woken = false;
    }
}

/// Exe path reads (`native::process_image_path`) per pid, by every policy thread in
/// this process, for the last [`LOOKUP_PIDS`] pids read. Tests check that a pid is
/// opened once, not once per poll; counting per pid keeps parallel tests, each with a
/// child of its own, out of each other's counts.
static IMAGE_PATH_LOOKUPS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
const LOOKUP_PIDS: usize = 64;

/// How often `pid`'s exe path was read (0 once it fell out of the last 64 pids).
#[doc(hidden)]
pub fn image_path_lookups(pid: u32) -> u32 {
    lock(&IMAGE_PATH_LOOKUPS)
        .iter()
        .find(|(p, _)| *p == pid)
        .map_or(0, |(_, n)| *n)
}

fn count_lookup(pid: u32) {
    let mut seen = lock(&IMAGE_PATH_LOOKUPS);
    let n = match seen.iter().position(|(p, _)| *p == pid) {
        Some(i) => seen.remove(i).1,
        None => 0,
    };
    if seen.len() >= LOOKUP_PIDS {
        seen.remove(0);
    }
    seen.push((pid, n + 1));
}

fn image_path(pid: u32) -> Option<String> {
    count_lookup(pid);
    native::process_image_path(pid).map(|p| p.to_string_lossy().into_owned())
}

/// A foreground process the policy has looked up: its snapshot name, game key and exe.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    pid: u32,
    name: String,
    key: String,
    exe: Option<String>,
}

/// The last [`ExeCache::MAX`] foreground pids, so a game's process is opened once
/// (`process_image_path`), not once per poll. An entry goes once its pid is gone or
/// runs under another name (a reused pid).
#[derive(Default)]
struct ExeCache {
    seen: Vec<Seen>,
}

impl ExeCache {
    const MAX: usize = 16;

    /// Keeps the entries whose pid still runs under the same name.
    fn prune(&mut self, still: &dyn Fn(u32, &str) -> bool) {
        self.seen.retain(|s| still(s.pid, &s.name));
    }

    fn get(&mut self, pid: u32, name: &str, exe: &dyn Fn(u32) -> Option<String>) -> Seen {
        if let Some(s) = self.seen.iter().find(|s| s.pid == pid && s.name == name) {
            return s.clone();
        }
        // A pid that changed name is a new process.
        self.seen.retain(|s| s.pid != pid);
        if self.seen.len() >= Self::MAX {
            self.seen.remove(0);
        }
        let s = Seen {
            pid,
            name: name.to_owned(),
            key: sanitise(Some(name)),
            exe: exe(pid),
        };
        self.seen.push(s.clone());
        s
    }
}

/// The looked-up foreground: only a game candidate with a snapshot name is opened, so
/// an excluded app, DejaVu or no foreground at all opens nothing.
fn look(
    cache: &mut ExeCache,
    candidate: u32,
    name: Option<&str>,
    exe: &dyn Fn(u32) -> Option<String>,
) -> Option<Seen> {
    match (candidate, name) {
        (0, _) | (_, None) => None,
        (pid, Some(n)) => Some(cache.get(pid, n, exe)),
    }
}

/// The profile for a game id as `ProfileTracker` holds it (`key` or `key|exe`).
fn profile_for<'a>(c: &'a Config, id: &str) -> Option<(&'a str, &'a GameProfileCfg)> {
    let (key, exe) = match id.split_once('|') {
        Some((k, e)) => (k, Some(e)),
        None => (id, None),
    };
    find_profile(c, key, exe)
}

fn capture_of(f: CaptureFormat) -> CaptureKind {
    match f {
        CaptureFormat::Sdr => CaptureKind::Sdr,
        CaptureFormat::SdrFromHdrDisplay { .. } => CaptureKind::SdrFromHdr,
        CaptureFormat::Hdr10 { .. } => CaptureKind::Hdr10,
    }
}

/// The running engine's settings as a `Policy`. The engine does not record the HDR
/// wish, only the format it got, so `hdr` is the wanted one: the format decides.
fn running_policy(a: &StartParams, hdr: HdrWant) -> Policy {
    Policy {
        eff: dejavu_core::profiles::Effective {
            fps: a.fps,
            quality: a.quality,
            hdr,
            profile: a.profile.clone(),
        },
        capture: capture_of(a.format),
    }
}

/// The start parameters for a wanted policy; `None` is the global config on the stage 1
/// path, so a later settings change applies without the policy. Any other format needs a
/// wish of its own even without a profile, or the start would build `Sdr` and the want
/// would never match. `sdr_white_nits` is the recorded display's white level.
fn wanted_params(want: &Policy, sdr_white_nits: f32) -> Option<StartParams> {
    let format = match want.capture {
        CaptureKind::Sdr => CaptureFormat::Sdr,
        CaptureKind::SdrFromHdr => CaptureFormat::SdrFromHdrDisplay { sdr_white_nits },
        CaptureKind::Hdr10 => CaptureFormat::Hdr10 { sdr_white_nits },
    };
    if want.eff.profile.is_none() && format == CaptureFormat::Sdr {
        return None;
    }
    Some(StartParams {
        fps: want.eff.fps,
        quality: want.eff.quality,
        format,
        profile: want.eff.profile.clone(),
    })
}

/// The capture for a resolved HDR want on `display`, and why it is not HDR10 (`None`
/// when it is). `av1_10bit` is asked only when it decides. Under the D-B1 fallback there
/// is no game-HDR signal, so `IfGameHdr` never records HDR. An HDR display records the
/// stage 1 `Sdr` path unless `CONVERT_SDR_ON_HDR` (D-B5 shipped no-go).
fn decide_capture(
    record_hdr: bool,
    want: HdrWant,
    display: AdvancedColor,
    av1_10bit: &dyn Fn() -> bool,
    rejected: bool,
) -> (CaptureKind, Option<&'static str>) {
    if !display.hdr_on {
        return (CaptureKind::Sdr, Some("display not in HDR"));
    }
    if !record_hdr {
        return (CaptureKind::Sdr, Some("turned off"));
    }
    let why = if want != HdrWant::IfDisplayHdr {
        "not set to On for this game"
    } else if rejected {
        "HDR encoder failed"
    } else if !av1_10bit() {
        "no AV1 10-bit encoder"
    } else if decide_hdr(want, display, false, true, false) {
        return (CaptureKind::Hdr10, None);
    } else {
        "not set to On for this game"
    };
    let kind = if CONVERT_SDR_ON_HDR {
        CaptureKind::SdrFromHdr
    } else {
        CaptureKind::Sdr
    };
    (kind, Some(why))
}

/// What one policy thread remembers between polls.
struct State {
    focus: GameFocus,
    tracker: ProfileTracker,
    debounce: PolicyDebounce,
    cache: ExeCache,
    /// The game id of the active profiled game last pinned into `focus`.
    pinned: Option<String>,
    /// A profile switch thread is still running.
    switching: Arc<AtomicBool>,
    /// The recorded display's colour state as last read: kept while the engine's monitor
    /// cannot be read (no engine, or a start holds the buffer's lock).
    display: AdvancedColor,
    /// What was last logged, so each line is written once per change.
    logged_display: Option<AdvancedColor>,
    logged_capture: Option<(CaptureKind, Option<&'static str>)>,
}

impl State {
    fn new() -> State {
        State {
            focus: GameFocus::new(GAME_DWELL),
            tracker: ProfileTracker::new(),
            debounce: PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP),
            cache: ExeCache::default(),
            pinned: None,
            switching: Arc::new(AtomicBool::new(false)),
            display: AdvancedColor::SDR,
            logged_display: None,
            logged_capture: None,
        }
    }
}

/// Starts the policy thread. It ends once the buffer is dropped or shut down.
pub(crate) fn spawn(inner: Weak<Inner>) {
    spawn_mta("DejaVu policy", move || {
        let mut state = State::new();
        loop {
            let Some(strong) = inner.upgrade() else {
                return;
            };
            let wake = strong.policy_wake.clone();
            let buffer = ReplayBuffer::from_inner(strong);
            if buffer.closed() {
                return;
            }
            // Per poll: one panic costs one poll, not the thread.
            dejavu_core::panic::contained("policy", || poll(&buffer, &mut state));
            drop(buffer);
            wake.wait(POLICY_POLL);
        }
    });
}

/// Polls now instead of at the next tick.
pub(crate) fn wake(inner: &Inner) {
    inner.policy_wake.notify();
}

fn poll(buffer: &ReplayBuffer, st: &mut State) {
    let now = Instant::now();
    let own = std::process::id();
    let fg = buffer.foreground_pid();
    // One snapshot per poll gives the foreground's name and every liveness check. A
    // failed snapshot names nothing (so nothing new becomes the game) and kills nothing.
    let rows = native::process_rows();
    let name_of = |pid: u32| -> Option<String> {
        rows.as_ref()?
            .iter()
            .find(|r| r.0 == pid)
            .map(|r| r.2.clone())
    };
    let alive = |pid: u32| rows.as_ref().is_none_or(|r| r.iter().any(|p| p.0 == pid));
    // One clone under the read lock; nothing else runs while it is held.
    let c = buffer.config().clone();
    let excluded = buffer.game_excluded(&c);

    let name = if fg != 0 && fg != own {
        name_of(fg)
    } else {
        None
    };
    // DejaVu, the shell, every Discord client and every excluded app give 0: no game,
    // and for profiles a `None` foreground, so a `discord` row with a profile never
    // activates and its process is never opened.
    let candidate = pick_game_pid(fg, own, name.as_deref(), &excluded);
    if rows.is_some() {
        st.cache
            .prune(&|pid, n| name_of(pid).is_some_and(|cur| cur == n));
    }
    let seen = look(&mut st.cache, candidate, name.as_deref(), &image_path);
    let front = seen
        .as_ref()
        .map(|s| (game_id(&s.key, s.exe.as_deref()), s.pid));
    let active = st
        .tracker
        .observe(now, front, &alive, &|id| profile_for(&c, id).is_some());

    let profile = active.as_ref().and_then(|(id, _)| profile_for(&c, id));

    // The Game track follows the same sticky choice. The profiled game is pinned once,
    // when its profile is the one recording (after the profile dwell), so an alt-tab to
    // another profiled game, or to a second process of the same game, never moves it
    // early; otherwise the focus dwell decides.
    st.focus.observe(now, candidate, &alive);
    match (&active, profile) {
        (Some((id, pid)), Some((stored, _))) if st.pinned.as_deref() != Some(id) => {
            if buffer.active().profile.as_deref() == Some(stored) {
                st.focus.pin(*pid, name_of(*pid).as_deref(), &excluded);
                st.pinned = Some(id.clone());
            }
        }
        (Some(_), _) => {}
        (None, _) => st.pinned = None,
    }
    let game = st.focus.current();
    if game != 0 {
        buffer.set_game_pid(game);
    }

    let eff = resolve(&c, profile, false);
    let display = read_display(buffer, st);
    let (capture, why) = decide_capture(
        c.record_hdr,
        eff.hdr,
        display,
        &engine::av1_10bit_available,
        engine::hdr_rejected(),
    );
    if st.logged_capture != Some((capture, why)) {
        st.logged_capture = Some((capture, why));
        log::write(&match why {
            None => "hdr: recording HDR".to_owned(),
            Some(why) => format!("hdr: recording SDR ({why})"),
        });
    }
    let want = Policy { eff, capture };
    let running = running_policy(&buffer.active(), want.eff.hdr);
    let switching = st.switching.load(Ordering::SeqCst);
    // Only noted while a switch cannot run, so the debounce stays armed, keeps its
    // dwell start current and fires on the first poll it can. `saves_in_flight` only
    // saves a poll; the restart itself waits for `engine_op`, which every save holds.
    if !buffer.running() || buffer.closed() || buffer.saves_in_flight() > 0 || switching {
        st.debounce.note(now, &want, &running);
        // Paused or given up: no restart, but the start that ends it uses this wish.
        if !buffer.running() && !buffer.closed() && buffer.saves_in_flight() == 0 && !switching {
            let params = wanted_params(&want, display.sdr_white_nits);
            if buffer.wanted() != params {
                buffer.set_wanted(params);
            }
        }
        return;
    }
    if !st.debounce.offer(now, &want, &running) {
        return;
    }
    let label = active.as_ref().map(|(id, _)| {
        id.split_once('|')
            .map_or(id.as_str(), |(k, _)| k)
            .to_owned()
    });
    switch(
        buffer,
        &want,
        &running,
        display.sdr_white_nits,
        label.as_deref(),
        st.switching.clone(),
    );
}

/// The recorded display's colour state: for a window target the window's monitor (every
/// poll: a window moves), else the running engine's. Without a monitor to ask (no
/// engine, or a start holds the buffer's lock), the last reading stands; monitor 0 is
/// never asked about.
fn read_display(buffer: &ReplayBuffer, st: &mut State) -> AdvancedColor {
    let window = buffer.window_target();
    let monitor = if window != 0 {
        Some(buffer.window_monitor(window))
    } else {
        buffer.engine_monitor_now()
    };
    if let Some(m) = monitor.filter(|&m| m != 0) {
        st.display = buffer.display_color(m);
    }
    let d = st.display;
    if st.logged_display != Some(d) {
        st.logged_display = Some(d);
        log::write(&format!(
            "hdr: display {}, sdr white {} nits",
            if d.hdr_on { "on" } else { "off" },
            d.sdr_white_nits.round()
        ));
    }
    d
}

/// Records the wish and restarts on a thread of its own: the restart waits for
/// `engine_op` (a save in flight) for up to `RESTART_WORST_CASE`, and the poll must not.
fn switch(
    buffer: &ReplayBuffer,
    want: &Policy,
    running: &Policy,
    sdr_white_nits: f32,
    label: Option<&str>,
    switching: Arc<AtomicBool>,
) {
    let why = match (&want.eff.profile, label) {
        // Only the capture differs: an HDR switch, not a profile one.
        _ if want.eff == running.eff => format!(
            "hdr: switching to {}",
            if want.capture == CaptureKind::Hdr10 {
                "HDR"
            } else {
                "SDR"
            }
        ),
        (Some(id), label) => format!(
            "profile: switching to {} ({} fps, quality {:?})",
            label.unwrap_or(id),
            want.eff.fps,
            want.eff.quality
        ),
        (None, _) => "profile: back to global settings".to_owned(),
    };
    log::write(&why);
    buffer.set_wanted(wanted_params(want, sdr_white_nits));
    let me = buffer.clone();
    spawn_mta(
        "DejaVu profile switch",
        guarded(switching, move || {
            // False is not a finished switch: the wish stays set, the next start uses
            // it, and the policy keeps comparing against what actually runs.
            if !me.policy_restart("profile switch") {
                log::write(
                    "profile: the switch waits for the next start (the buffer is not running)",
                );
            }
        }),
    );
}

/// Sets `flag` and returns `job` holding the guard that clears it, so the flag clears
/// when the job ends, panics, or is dropped unrun (a thread that could not be made).
fn guarded(flag: Arc<AtomicBool>, job: impl FnOnce()) -> impl FnOnce() {
    struct Done(Arc<AtomicBool>);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    flag.store(true, Ordering::SeqCst);
    let done = Done(flag);
    move || {
        let _done = done;
        job();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_core::config::{HdrPref, Quality};
    use dejavu_core::hdr_math::AdvancedColor;
    use std::cell::Cell;
    use std::path::PathBuf;

    fn cfg() -> Config {
        Config::defaults(PathBuf::from("C:\\v"))
    }

    #[test]
    fn cache_opens_a_pid_once() {
        let calls = Cell::new(0);
        let exe = |_: u32| {
            calls.set(calls.get() + 1);
            Some("C:\\G\\game.exe".to_owned())
        };
        let mut c = ExeCache::default();
        let a = c.get(10, "Elden Ring", &exe);
        let b = c.get(10, "Elden Ring", &exe);
        assert_eq!(a, b);
        assert_eq!(calls.get(), 1);
        assert_eq!(a.key, "elden-ring");
        assert_eq!(a.exe.as_deref(), Some("C:\\G\\game.exe"));
    }

    #[test]
    fn cache_drops_dead_and_reused_pids() {
        let calls = Cell::new(0);
        let exe = |_: u32| {
            calls.set(calls.get() + 1);
            None
        };
        let mut c = ExeCache::default();
        c.get(10, "game", &exe);
        c.get(11, "other", &exe);
        c.prune(&|pid, _| pid != 11);
        assert_eq!(c.seen.len(), 1);
        // Pid 10 now runs another program: looked up again.
        let s = c.get(10, "notepad", &exe);
        assert_eq!(s.key, "notepad");
        assert_eq!(calls.get(), 3);
        assert_eq!(c.seen.len(), 1);
        // Pruned when the snapshot names pid 10 differently.
        c.prune(&|_, n| n == "game");
        assert!(c.seen.is_empty());
    }

    #[test]
    fn cache_keeps_the_last_sixteen() {
        let mut c = ExeCache::default();
        for pid in 1..=20 {
            c.get(pid, "g", &|_| None);
        }
        assert_eq!(c.seen.len(), ExeCache::MAX);
        assert_eq!(c.seen[0].pid, 5);
        assert_eq!(c.seen[15].pid, 20);
    }

    #[test]
    fn no_candidate_opens_nothing() {
        let calls = Cell::new(0);
        let exe = |_: u32| {
            calls.set(calls.get() + 1);
            None
        };
        let mut c = ExeCache::default();
        assert_eq!(look(&mut c, 0, Some("game"), &exe), None);
        assert_eq!(look(&mut c, 10, None, &exe), None);
        assert_eq!(calls.get(), 0);
        assert!(c.seen.is_empty());
        assert_eq!(
            look(&mut c, 10, Some("game"), &exe).map(|s| s.pid),
            Some(10)
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn lookups_count_per_pid() {
        // Pids no process has: no policy thread ever reads them.
        let (a, b) = (u32::MAX - 6, u32::MAX - 10);
        count_lookup(a);
        count_lookup(a);
        count_lookup(b);
        assert_eq!(image_path_lookups(a), 2);
        assert_eq!(image_path_lookups(b), 1);
        assert_eq!(image_path_lookups(u32::MAX - 14), 0);
    }

    #[test]
    fn a_switch_flag_clears_even_when_its_thread_never_runs() {
        let flag = Arc::new(AtomicBool::new(false));
        let ran = Arc::new(AtomicBool::new(false));
        let r = ran.clone();
        let job = guarded(flag.clone(), move || r.store(true, Ordering::SeqCst));
        assert!(flag.load(Ordering::SeqCst));
        drop(job);
        assert!(!flag.load(Ordering::SeqCst));
        assert!(!ran.load(Ordering::SeqCst));
        let r = ran.clone();
        let job = guarded(flag.clone(), move || r.store(true, Ordering::SeqCst));
        assert!(flag.load(Ordering::SeqCst));
        job();
        assert!(ran.load(Ordering::SeqCst));
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn profile_for_reads_tracker_ids() {
        let mut c = cfg();
        let p = GameProfileCfg {
            fps: Some(30),
            quality: None,
            hdr: HdrPref::Auto,
        };
        c.game_profiles.insert("dejavu-probe".into(), p.clone());
        c.game_profiles
            .insert("javaw|c:\\mc\\javaw.exe".into(), p.clone());
        let id = game_id("dejavu-probe", Some("D:\\T\\dejavu-probe.exe"));
        assert_eq!(profile_for(&c, &id).map(|(i, _)| i), Some("dejavu-probe"));
        assert_eq!(
            profile_for(&c, "javaw|C:\\MC\\javaw.exe").map(|(i, _)| i),
            Some("javaw|c:\\mc\\javaw.exe")
        );
        assert_eq!(
            profile_for(&c, "dejavu-probe").map(|(i, _)| i),
            Some("dejavu-probe")
        );
        assert!(profile_for(&c, "javaw").is_none());
        assert!(profile_for(&c, "other|c:\\x.exe").is_none());
    }

    #[test]
    fn running_matches_the_global_wish() {
        let c = cfg();
        let want = Policy {
            eff: resolve(&c, None, false),
            capture: CaptureKind::Sdr,
        };
        let active = StartParams {
            fps: c.fps,
            quality: c.quality,
            format: CaptureFormat::Sdr,
            profile: None,
        };
        assert_eq!(running_policy(&active, want.eff.hdr), want);
        assert_eq!(wanted_params(&want, 80.0), None);
        let hdr = StartParams {
            format: CaptureFormat::Hdr10 {
                sdr_white_nits: 80.0,
            },
            ..active
        };
        assert_ne!(running_policy(&hdr, want.eff.hdr), want);
    }

    #[test]
    fn a_profile_wish_names_its_id() {
        let mut c = cfg();
        c.game_profiles.insert(
            "dejavu-probe".into(),
            GameProfileCfg {
                fps: Some(30),
                quality: Some(Quality::Low),
                hdr: HdrPref::Auto,
            },
        );
        let want = Policy {
            eff: resolve(&c, profile_for(&c, "dejavu-probe"), false),
            capture: CaptureKind::Sdr,
        };
        assert_eq!(
            wanted_params(&want, 80.0),
            Some(StartParams {
                fps: 30,
                quality: Quality::Low,
                format: CaptureFormat::Sdr,
                profile: Some("dejavu-probe".into()),
            })
        );
    }

    const HDR_ON: AdvancedColor = AdvancedColor {
        hdr_on: true,
        sdr_white_nits: 240.0,
    };

    fn decide(
        record_hdr: bool,
        want: HdrWant,
        display: AdvancedColor,
        ten: bool,
        rejected: bool,
    ) -> (CaptureKind, Option<&'static str>) {
        let asked = Cell::new(false);
        let r = decide_capture(
            record_hdr,
            want,
            display,
            &|| {
                asked.set(true);
                ten
            },
            rejected,
        );
        // The encoder probe runs only when it decides.
        if !display.hdr_on || !record_hdr || want != HdrWant::IfDisplayHdr || rejected {
            assert!(!asked.get(), "probed the encoder for nothing");
        }
        r
    }

    #[test]
    fn hdr_needs_the_display_and_a_profile_set_to_on() {
        use HdrWant::*;
        let sdr = CaptureKind::Sdr;
        assert_eq!(
            decide(true, IfDisplayHdr, HDR_ON, true, false),
            (CaptureKind::Hdr10, None)
        );
        assert_eq!(
            decide(true, IfDisplayHdr, AdvancedColor::SDR, true, false),
            (sdr, Some("display not in HDR"))
        );
        assert_eq!(
            decide(false, IfDisplayHdr, HDR_ON, true, false),
            (sdr, Some("turned off"))
        );
        assert_eq!(
            decide(true, Never, HDR_ON, true, false),
            (sdr, Some("not set to On for this game"))
        );
        // D-B1 fallback: no game-HDR signal, so Auto never records HDR.
        assert_eq!(
            decide(true, IfGameHdr, HDR_ON, true, false),
            (sdr, Some("not set to On for this game"))
        );
        assert_eq!(
            decide(true, IfDisplayHdr, HDR_ON, false, false),
            (sdr, Some("no AV1 10-bit encoder"))
        );
        assert_eq!(
            decide(true, IfDisplayHdr, HDR_ON, true, true),
            (sdr, Some("HDR encoder failed"))
        );
    }

    #[test]
    fn an_hdr_display_records_on_the_stage1_path_until_verified() {
        // `CONVERT_SDR_ON_HDR` is false (D-B5): never `SdrFromHdr`.
        assert!(!std::hint::black_box(
            dejavu_core::capture_math::CONVERT_SDR_ON_HDR
        ));
        for want in [HdrWant::Never, HdrWant::IfGameHdr, HdrWant::IfDisplayHdr] {
            for (ten, rejected) in [(true, true), (false, false)] {
                let (kind, _) = decide(true, want, HDR_ON, ten, rejected);
                assert_ne!(kind, CaptureKind::SdrFromHdr);
            }
        }
    }

    #[test]
    fn wished_formats_carry_the_white_level() {
        let mut c = cfg();
        c.game_profiles.insert(
            "g".into(),
            GameProfileCfg {
                fps: None,
                quality: None,
                hdr: HdrPref::On,
            },
        );
        let eff = resolve(&c, profile_for(&c, "g"), false);
        let hdr = Policy {
            eff: eff.clone(),
            capture: CaptureKind::Hdr10,
        };
        assert_eq!(
            wanted_params(&hdr, 240.0).map(|p| p.format),
            Some(CaptureFormat::Hdr10 {
                sdr_white_nits: 240.0
            })
        );
        let tone = Policy {
            eff,
            capture: CaptureKind::SdrFromHdr,
        };
        assert_eq!(
            wanted_params(&tone, 240.0).map(|p| p.format),
            Some(CaptureFormat::SdrFromHdrDisplay {
                sdr_white_nits: 240.0
            })
        );
        // The global settings on a non-stage-1 path still need a wish of their own, or
        // the start would use `StartParams::global` (Sdr) and never match.
        let global = Policy {
            eff: resolve(&c, None, false),
            capture: CaptureKind::SdrFromHdr,
        };
        let p = wanted_params(&global, 240.0).expect("a wish");
        assert_eq!(p.profile, None);
        assert_eq!(
            p.format,
            CaptureFormat::SdrFromHdrDisplay {
                sdr_white_nits: 240.0
            }
        );
        let plain = Policy {
            eff: resolve(&c, None, false),
            capture: CaptureKind::Sdr,
        };
        assert_eq!(wanted_params(&plain, 240.0), None);
    }

    #[test]
    fn running_matches_an_hdr_wish() {
        let mut c = cfg();
        c.game_profiles.insert(
            "g".into(),
            GameProfileCfg {
                fps: None,
                quality: None,
                hdr: HdrPref::On,
            },
        );
        let want = Policy {
            eff: resolve(&c, profile_for(&c, "g"), false),
            capture: CaptureKind::Hdr10,
        };
        let active = wanted_params(&want, 80.0).unwrap();
        assert_eq!(running_policy(&active, want.eff.hdr), want);
    }
}
