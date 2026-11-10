//! The capture-policy thread (stage 4, profiles lane).
//!
//! One `DejaVu policy` thread per buffer. Every [`POLICY_POLL`], or at once on
//! [`wake`], it reads the foreground process, keeps the buffer's game pid and switches
//! the recording to a game's profile and back. It owns no COM objects and takes no
//! buffer lock: process queries only, the config read lock for one clone per poll, and
//! restarts go through `ReplayBuffer::policy_restart` on a thread of their own, so the
//! poll never waits behind a save or an engine op.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use dejavu_core::config::{Config, GameProfileCfg};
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
use crate::engine::CaptureFormat;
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

/// Exe path reads (`native::process_image_path`) made by every policy thread in this
/// process. Tests check that a pid is opened once, not once per poll.
static IMAGE_PATH_LOOKUPS: AtomicU32 = AtomicU32::new(0);

#[doc(hidden)]
pub fn image_path_lookups() -> u32 {
    IMAGE_PATH_LOOKUPS.load(Ordering::SeqCst)
}

fn image_path(pid: u32) -> Option<String> {
    IMAGE_PATH_LOOKUPS.fetch_add(1, Ordering::SeqCst);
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

/// The start parameters for a wanted policy; `None` is the global config, so a later
/// settings change applies without the policy.
fn wanted_params(want: &Policy) -> Option<StartParams> {
    want.eff.profile.as_ref().map(|id| StartParams {
        fps: want.eff.fps,
        quality: want.eff.quality,
        // The HDR decision fills this in (stage 4, Task 24).
        format: CaptureFormat::Sdr,
        profile: Some(id.clone()),
    })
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
    let seen = match (candidate, name.as_deref()) {
        (0, _) | (_, None) => None,
        (pid, Some(n)) => Some(st.cache.get(pid, n, &image_path)),
    };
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

    let want = Policy {
        eff: resolve(&c, profile, false),
        // The HDR decision fills this in (stage 4, Task 24).
        capture: CaptureKind::Sdr,
    };
    // Not offered at all while a switch cannot run, so the debounce stays armed and
    // fires on the first poll it can. `saves_in_flight` only saves a poll; the restart
    // itself waits for `engine_op`, which every save holds.
    if !buffer.running()
        || buffer.closed()
        || buffer.saves_in_flight() > 0
        || st.switching.load(Ordering::SeqCst)
    {
        return;
    }
    let running = running_policy(&buffer.active(), want.eff.hdr);
    if !st.debounce.offer(now, &want, &running) {
        return;
    }
    let label = active.as_ref().map(|(id, _)| {
        id.split_once('|')
            .map_or(id.as_str(), |(k, _)| k)
            .to_owned()
    });
    switch(buffer, &want, label.as_deref(), st.switching.clone());
}

/// Records the wish and restarts on a thread of its own: the restart waits for
/// `engine_op` (a save in flight) for up to `RESTART_WORST_CASE`, and the poll must not.
fn switch(buffer: &ReplayBuffer, want: &Policy, label: Option<&str>, switching: Arc<AtomicBool>) {
    let why = match (&want.eff.profile, label) {
        (Some(id), label) => format!(
            "profile: switching to {} ({} fps, quality {:?})",
            label.unwrap_or(id),
            want.eff.fps,
            want.eff.quality
        ),
        (None, _) => "profile: back to global settings".to_owned(),
    };
    log::write(&why);
    buffer.set_wanted(wanted_params(want));
    switching.store(true, Ordering::SeqCst);
    let me = buffer.clone();
    spawn_mta("DejaVu profile switch", move || {
        struct Done(Arc<AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done(switching);
        // False is not a finished switch: the wish stays set, the next start uses it,
        // and the policy keeps comparing against what actually runs.
        if !me.policy_restart("profile switch") {
            log::write("profile: the switch waits for the next start (the buffer is not running)");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_core::config::{HdrPref, Quality};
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
        assert_eq!(wanted_params(&want), None);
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
            wanted_params(&want),
            Some(StartParams {
                fps: 30,
                quality: Quality::Low,
                format: CaptureFormat::Sdr,
                profile: Some("dejavu-probe".into()),
            })
        );
    }
}
