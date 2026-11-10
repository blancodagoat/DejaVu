//! Per-game profiles, the sticky game and the capture policy rules (stage 4, profiles lane).

use crate::config::{Config, GameProfileCfg, HdrPref, Quality, profile_key};
use crate::library_store::game_id;
use std::time::{Duration, Instant};

/// How often the policy thread looks at the foreground.
pub const POLICY_POLL: Duration = Duration::from_secs(2);
/// A different profiled game must be in front this long before a profile switch.
pub const PROFILE_DWELL: Duration = Duration::from_secs(6);
/// The least time between two policy restarts.
pub const MIN_SWITCH_GAP: Duration = Duration::from_secs(20);
/// One unprofiled app in front this long drops the active profile.
pub const PROFILE_RELEASE: Duration = Duration::from_secs(60);
/// A different game pid must be the candidate this long before the Game track follows it.
pub const GAME_DWELL: Duration = Duration::from_secs(6);

/// Windows shell processes that hold the foreground between games: never the game.
pub const SHELL_APPS: [&str; 8] = [
    "explorer",
    "shellexperiencehost",
    "startmenuexperiencehost",
    "searchhost",
    "searchapp",
    "lockapp",
    "textinputhost",
    "applicationframehost",
];

/// A process name without a trailing `.exe` (any case) and surrounding blanks.
fn stem(name: &str) -> &str {
    let name = name.trim();
    match name.len().checked_sub(4) {
        Some(i)
            if name
                .get(i..)
                .is_some_and(|e| e.eq_ignore_ascii_case(".exe")) =>
        {
            name[..i].trim_end()
        }
        _ => name,
    }
}

/// The game the foreground process stands for, or 0 for none: no foreground, DejaVu
/// itself, a process whose name is unknown, an excluded app (every Discord client among
/// them) or a shell process. Names compare without `.exe`, in any case.
pub fn pick_game_pid(fg_pid: u32, own_pid: u32, fg_name: Option<&str>, excluded: &[String]) -> u32 {
    if fg_pid == 0 || fg_pid == own_pid {
        return 0;
    }
    let Some(name) = fg_name.map(stem).filter(|n| !n.is_empty()) else {
        return 0;
    };
    let excluded_name = excluded.iter().any(|e| stem(e).eq_ignore_ascii_case(name));
    let shell = SHELL_APPS.iter().any(|s| s.eq_ignore_ascii_case(name));
    if excluded_name || shell { 0 } else { fg_pid }
}

/// HDR recording wish: whether to record HDR given the display and the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrWant {
    Never,
    IfGameHdr,
    IfDisplayHdr,
}

/// The settings a recording runs with: global values with a game's overrides applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub fps: u32,
    /// The setting; the encoder gets `quality.value()`.
    pub quality: Quality,
    pub hdr: HdrWant,
    /// The game id of the profile in force.
    pub profile: Option<String>,
}

/// How the engine captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    Sdr,
    SdrFromHdr,
    Hdr10,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub eff: Effective,
    pub capture: CaptureKind,
}

/// The profile for a game: under the full id (`key|exe`) first, else under the key alone.
/// Both sides are normalised, so a key and a stored id always meet.
pub fn find_profile<'a>(
    c: &'a Config,
    key: &str,
    exe: Option<&str>,
) -> Option<(&'a str, &'a GameProfileCfg)> {
    let by = |wanted: String| {
        c.game_profiles
            .iter()
            .find(|(id, _)| profile_key(id) == wanted)
            .map(|(id, p)| (id.as_str(), p))
    };
    by(profile_key(&game_id(key, exe))).or_else(|| by(profile_key(key)))
}

/// Global settings with the game's overrides on top, field by field.
pub fn resolve(
    c: &Config,
    game: Option<(&str, &GameProfileCfg)>,
    auto_hdr_supported: bool,
) -> Effective {
    let auto = if auto_hdr_supported {
        HdrWant::IfGameHdr
    } else {
        HdrWant::Never
    };
    let hdr = if !c.record_hdr {
        HdrWant::Never
    } else {
        match game.map(|(_, p)| p.hdr) {
            Some(HdrPref::Off) => HdrWant::Never,
            Some(HdrPref::On) => HdrWant::IfDisplayHdr,
            Some(HdrPref::Auto) | None => auto,
        }
    };
    Effective {
        fps: game.and_then(|(_, p)| p.fps).unwrap_or(c.fps),
        quality: game.and_then(|(_, p)| p.quality).unwrap_or(c.quality),
        hdr,
        profile: game.map(|(id, _)| id.to_owned()),
    }
}

/// The game the Game track follows: sticky, so an alt-tab never moves it.
pub struct GameFocus {
    dwell: Duration,
    current: u32,
    pending: Option<(u32, Instant)>,
}

impl GameFocus {
    pub fn new(dwell: Duration) -> GameFocus {
        GameFocus {
            dwell,
            current: 0,
            pending: None,
        }
    }

    /// Feed the filtered foreground candidate (`pick_game_pid`); returns the current pid.
    pub fn observe(&mut self, now: Instant, candidate: u32, alive: &dyn Fn(u32) -> bool) -> u32 {
        if candidate == 0 {
            return self.current;
        }
        if candidate == self.current {
            self.pending = None;
            return self.current;
        }
        if self.current == 0 || !alive(self.current) {
            self.current = candidate;
            self.pending = None;
            return self.current;
        }
        match self.pending {
            Some((p, since)) if p == candidate => {
                if now.saturating_duration_since(since) >= self.dwell {
                    self.current = candidate;
                    self.pending = None;
                }
            }
            _ => self.pending = Some((candidate, now)),
        }
        self.current
    }

    /// Set the game at once, but only for a name `pick_game_pid` accepts.
    pub fn pin(&mut self, pid: u32, name: Option<&str>, excluded: &[String]) -> bool {
        if pick_game_pid(pid, 0, name, excluded) == 0 {
            return false;
        }
        self.current = pid;
        self.pending = None;
        true
    }

    pub fn current(&self) -> u32 {
        self.current
    }
}

/// Which profiled game is active: it holds across alt-tabs and ends when the game
/// exits or an unprofiled app has had the foreground for `PROFILE_RELEASE`.
#[derive(Default)]
pub struct ProfileTracker {
    active: Option<(String, u32)>,
    /// The unprofiled app in front, and since when.
    away: Option<(String, Instant)>,
}

impl ProfileTracker {
    pub fn new() -> ProfileTracker {
        ProfileTracker::default()
    }

    pub fn observe(
        &mut self,
        now: Instant,
        fg: Option<(String, u32)>,
        alive: &dyn Fn(u32) -> bool,
        has_profile: &dyn Fn(&str) -> bool,
    ) -> Option<(String, u32)> {
        if self.active.as_ref().is_some_and(|(_, pid)| !alive(*pid)) {
            self.active = None;
            self.away = None;
        }
        let Some((id, pid)) = fg else {
            return self.active.clone();
        };
        if has_profile(&id) {
            self.active = Some((id, pid));
            self.away = None;
        } else if self.active.is_some() {
            match &self.away {
                Some((a, _)) if *a == id => {}
                _ => self.away = Some((id, now)),
            }
            if self
                .away
                .as_ref()
                .is_some_and(|(_, since)| now.saturating_duration_since(*since) >= PROFILE_RELEASE)
            {
                self.active = None;
                self.away = None;
            }
        }
        self.active.clone()
    }
}

/// Lets a wanted policy through only after it held for `dwell` and `min_gap` passed
/// since the last time it let one through.
pub struct PolicyDebounce {
    dwell: Duration,
    min_gap: Duration,
    pending: Option<(Policy, Instant)>,
    last: Option<Instant>,
}

impl PolicyDebounce {
    pub fn new(dwell: Duration, min_gap: Duration) -> PolicyDebounce {
        PolicyDebounce {
            dwell,
            min_gap,
            pending: None,
            last: None,
        }
    }

    pub fn offer(&mut self, now: Instant, want: &Policy, running: &Policy) -> bool {
        let Some(since) = self.track(now, want, running) else {
            return false;
        };
        let held = now.saturating_duration_since(since) >= self.dwell;
        let gap_ok = self
            .last
            .is_none_or(|l| now.saturating_duration_since(l) >= self.min_gap);
        if held && gap_ok {
            self.last = Some(now);
            return true;
        }
        false
    }

    /// The pending bookkeeping of [`offer`](Self::offer) for a poll that cannot switch
    /// (a save or a switch in flight): a wish that changes meanwhile starts its dwell
    /// when it began, not at the first offer after the block. Never fires and never
    /// spends the gap.
    pub fn note(&mut self, now: Instant, want: &Policy, running: &Policy) {
        self.track(now, want, running);
    }

    /// Since when `want` has been pending, or `None` when it is what runs.
    fn track(&mut self, now: Instant, want: &Policy, running: &Policy) -> Option<Instant> {
        if want == running {
            self.pending = None;
            return None;
        }
        Some(match &self.pending {
            Some((p, since)) if p == want => *since,
            _ => {
                self.pending = Some((want.clone(), now));
                now
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::discord_names;
    use std::path::PathBuf;

    fn cfg() -> Config {
        Config::defaults(PathBuf::from("C:\\v"))
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn profile(fps: Option<u32>, quality: Option<Quality>, hdr: HdrPref) -> GameProfileCfg {
        GameProfileCfg { fps, quality, hdr }
    }

    #[test]
    fn resolve_overrides_field_by_field() {
        let c = cfg();
        let p = profile(Some(120), None, HdrPref::Auto);
        let e = resolve(&c, Some(("g", &p)), true);
        assert_eq!(
            (e.fps, e.quality, e.profile.as_deref()),
            (120, Quality::High, Some("g"))
        );
        assert_eq!(e.quality.value(), 85);
        let p = profile(None, Some(Quality::Low), HdrPref::Auto);
        let e = resolve(&c, Some(("g", &p)), true);
        assert_eq!((e.fps, e.quality.value()), (60, 50));
        let e = resolve(&c, None, true);
        assert_eq!((e.fps, e.profile), (60, None));
    }

    #[test]
    fn find_profile_by_key_and_id() {
        let mut c = cfg();
        c.game_profiles
            .insert("elden-ring".into(), profile(Some(30), None, HdrPref::Auto));
        c.game_profiles.insert(
            "javaw|c:\\mc\\javaw.exe".into(),
            profile(Some(90), None, HdrPref::Auto),
        );
        assert_eq!(
            find_profile(&c, "elden-ring", None).unwrap().0,
            "elden-ring"
        );
        assert_eq!(
            find_profile(&c, "elden-ring", Some("D:\\x\\er.exe"))
                .unwrap()
                .0,
            "elden-ring"
        );
        let (id, p) = find_profile(&c, "javaw", Some("C:\\MC\\javaw.exe")).unwrap();
        assert_eq!((id, p.fps), ("javaw|c:\\mc\\javaw.exe", Some(90)));
        assert!(find_profile(&c, "javaw", Some("D:\\other\\javaw.exe")).is_none());
        assert!(find_profile(&c, "unknown", None).is_none());
    }

    #[test]
    fn hdr_resolution() {
        let mut c = cfg();
        let hdr = |c: &Config, pref: Option<HdrPref>, probe: bool| {
            let p = pref.map(|h| profile(None, None, h));
            resolve(c, p.as_ref().map(|p| ("g", p)), probe).hdr
        };
        assert_eq!(hdr(&c, Some(HdrPref::Off), true), HdrWant::Never);
        assert_eq!(hdr(&c, Some(HdrPref::On), true), HdrWant::IfDisplayHdr);
        assert_eq!(hdr(&c, Some(HdrPref::On), false), HdrWant::IfDisplayHdr);
        assert_eq!(hdr(&c, Some(HdrPref::Auto), true), HdrWant::IfGameHdr);
        assert_eq!(hdr(&c, None, true), HdrWant::IfGameHdr);
        assert_eq!(hdr(&c, Some(HdrPref::Auto), false), HdrWant::Never);
        assert_eq!(hdr(&c, None, false), HdrWant::Never);
        c.record_hdr = false;
        assert_eq!(hdr(&c, Some(HdrPref::On), true), HdrWant::Never);
        assert_eq!(hdr(&c, None, true), HdrWant::Never);
    }

    #[test]
    fn game_focus_is_sticky() {
        let t0 = Instant::now();
        let alive = |_: u32| true;
        let mut g = GameFocus::new(GAME_DWELL);
        assert_eq!(g.observe(t0, 5, &alive), 5);
        assert_eq!(g.observe(t0 + secs(2), 0, &alive), 5);
        assert_eq!(g.observe(t0 + secs(3), 7, &alive), 5);
        assert_eq!(g.observe(t0 + secs(8), 7, &alive), 5);
        assert_eq!(g.observe(t0 + secs(9), 7, &alive), 7);
    }

    #[test]
    fn game_focus_flip_resets_the_dwell() {
        let t0 = Instant::now();
        let alive = |_: u32| true;
        let mut g = GameFocus::new(GAME_DWELL);
        g.observe(t0, 5, &alive);
        g.observe(t0 + secs(1), 7, &alive);
        g.observe(t0 + secs(4), 5, &alive);
        assert_eq!(g.observe(t0 + secs(5), 7, &alive), 5);
        assert_eq!(g.observe(t0 + secs(10), 7, &alive), 5);
        assert_eq!(g.observe(t0 + secs(11), 7, &alive), 7);
    }

    #[test]
    fn game_focus_dead_current_yields_at_once() {
        let t0 = Instant::now();
        let mut g = GameFocus::new(GAME_DWELL);
        g.observe(t0, 5, &|_| true);
        assert_eq!(g.observe(t0 + secs(1), 7, &|p| p != 5), 7);
    }

    #[test]
    fn game_focus_pin_respects_the_filter() {
        let mut g = GameFocus::new(GAME_DWELL);
        let excl = discord_names();
        assert!(g.pin(11, Some("game"), &excl));
        assert_eq!(g.current(), 11);
        assert!(!g.pin(12, Some("Discord.exe"), &excl));
        assert_eq!(g.current(), 11);
        assert!(!g.pin(13, None, &excl));
        assert!(!g.pin(14, Some("explorer"), &excl));
        assert_eq!(g.current(), 11);
    }

    fn step(
        t: &mut ProfileTracker,
        at: Instant,
        fg: Option<(&str, u32)>,
        dead: &[u32],
    ) -> Option<String> {
        let fg = fg.map(|(i, p)| (i.to_owned(), p));
        t.observe(at, fg, &|p| !dead.contains(&p), &|i| i == "a" || i == "b")
            .map(|(i, _)| i)
    }

    #[test]
    fn alt_tab_keeps_profile() {
        let t0 = Instant::now();
        let mut t = ProfileTracker::new();
        assert_eq!(step(&mut t, t0, Some(("a", 10)), &[]).as_deref(), Some("a"));
        let br = Some(("browser", 30));
        assert_eq!(step(&mut t, t0 + secs(1), br, &[]).as_deref(), Some("a"));
        assert_eq!(step(&mut t, t0 + secs(31), br, &[]).as_deref(), Some("a"));
        let a = Some(("a", 10));
        assert_eq!(step(&mut t, t0 + secs(32), a, &[]).as_deref(), Some("a"));
        let b = Some(("b", 20));
        assert_eq!(step(&mut t, t0 + secs(33), b, &[]).as_deref(), Some("b"));
        assert_eq!(step(&mut t, t0 + secs(40), None, &[20]), None);
    }

    #[test]
    fn unprofiled_game_releases() {
        let t0 = Instant::now();
        let mut t = ProfileTracker::new();
        step(&mut t, t0, Some(("a", 10)), &[]);
        let c = Some(("c", 40));
        assert!(step(&mut t, t0 + secs(1), c, &[]).is_some());
        assert!(step(&mut t, t0 + secs(30), None, &[]).is_some());
        assert!(step(&mut t, t0 + secs(35), None, &[]).is_some());
        assert!(step(&mut t, t0 + secs(60), c, &[]).is_some());
        assert_eq!(step(&mut t, t0 + secs(61), c, &[]), None);
    }

    #[test]
    fn unprofiled_count_restarts_on_another_app_and_clears_on_return() {
        let t0 = Instant::now();
        let mut t = ProfileTracker::new();
        step(&mut t, t0, Some(("a", 10)), &[]);
        step(&mut t, t0 + secs(1), Some(("c", 40)), &[]);
        let d = Some(("d", 41));
        assert!(step(&mut t, t0 + secs(40), d, &[]).is_some());
        assert!(step(&mut t, t0 + secs(99), d, &[]).is_some());
        assert_eq!(step(&mut t, t0 + secs(100), d, &[]), None);

        let mut t = ProfileTracker::new();
        step(&mut t, t0, Some(("a", 10)), &[]);
        step(&mut t, t0 + secs(1), Some(("c", 40)), &[]);
        step(&mut t, t0 + secs(50), Some(("a", 10)), &[]);
        let c = Some(("c", 40));
        assert!(step(&mut t, t0 + secs(51), c, &[]).is_some());
        assert!(step(&mut t, t0 + secs(100), c, &[]).is_some());
    }

    fn pol(fps: u32, capture: CaptureKind) -> Policy {
        let mut c = cfg();
        c.fps = fps;
        Policy {
            eff: resolve(&c, None, false),
            capture,
        }
    }

    #[test]
    fn debounce_dwell_and_gap() {
        let t0 = Instant::now();
        let running = pol(60, CaptureKind::Sdr);
        let want = pol(30, CaptureKind::Sdr);
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        assert!(!d.offer(t0, &want, &running));
        assert!(!d.offer(t0 + secs(5), &want, &running));
        assert!(d.offer(t0 + secs(6), &want, &running));
        assert!(!d.offer(t0 + secs(7), &want, &running));
        assert!(!d.offer(t0 + secs(25), &want, &running));
        assert!(d.offer(t0 + secs(26), &want, &running));
    }

    #[test]
    fn debounce_flip_back_resets() {
        let t0 = Instant::now();
        let running = pol(60, CaptureKind::Sdr);
        let want = pol(30, CaptureKind::Sdr);
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        assert!(!d.offer(t0, &want, &running));
        assert!(!d.offer(t0 + secs(3), &running, &running));
        assert!(!d.offer(t0 + secs(4), &want, &running));
        assert!(!d.offer(t0 + secs(9), &want, &running));
        assert!(d.offer(t0 + secs(10), &want, &running));
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        for i in 0..10 {
            assert!(!d.offer(t0 + secs(i * 10), &running, &running));
        }
    }

    #[test]
    fn debounce_note_keeps_the_dwell_honest_while_blocked() {
        let t0 = Instant::now();
        let running = pol(60, CaptureKind::Sdr);
        let a = pol(30, CaptureKind::Sdr);
        let b = pol(45, CaptureKind::Sdr);
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        assert!(!d.offer(t0, &a, &running));
        // Blocked (a save) for longer than the dwell; the wish changes meanwhile.
        d.note(t0 + secs(2), &a, &running);
        d.note(t0 + secs(10), &b, &running);
        // The first offer after the block counts from when `b` began, not from `a`.
        assert!(!d.offer(t0 + secs(12), &b, &running));
        assert!(d.offer(t0 + secs(16), &b, &running));
        // A wish that held through the block fires at once, and `note` never fires or
        // spends the gap.
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        d.note(t0, &a, &running);
        d.note(t0 + secs(8), &a, &running);
        assert!(d.offer(t0 + secs(9), &a, &running));
        // Matching what runs clears the pending wish.
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        d.note(t0, &a, &running);
        d.note(t0 + secs(3), &running, &running);
        assert!(!d.offer(t0 + secs(7), &a, &running));
    }

    #[test]
    fn debounce_capture_change_is_a_difference() {
        let t0 = Instant::now();
        let running = pol(60, CaptureKind::Sdr);
        let want = pol(60, CaptureKind::Hdr10);
        let mut d = PolicyDebounce::new(PROFILE_DWELL, MIN_SWITCH_GAP);
        assert!(!d.offer(t0, &want, &running));
        assert!(d.offer(t0 + secs(6), &want, &running));
    }

    #[test]
    fn no_foreground_is_no_game() {
        assert_eq!(pick_game_pid(0, 9, Some("eldenring.exe"), &[]), 0);
    }

    #[test]
    fn dejavu_itself_is_no_game() {
        assert_eq!(pick_game_pid(9, 9, Some("DejaVu.exe"), &[]), 0);
    }

    #[test]
    fn an_unknown_name_is_no_game() {
        assert_eq!(pick_game_pid(5, 9, None, &[]), 0);
        assert_eq!(pick_game_pid(5, 9, Some("  "), &[]), 0);
    }

    #[test]
    fn discord_is_never_the_game() {
        for name in ["Discord.exe", "discord", "DISCORDPTB.EXE", "Vesktop.exe"] {
            assert_eq!(
                pick_game_pid(5, 9, Some(name), &discord_names()),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn a_custom_exclude_is_never_the_game() {
        let excluded = vec!["Spotify.exe".to_string()];
        assert_eq!(pick_game_pid(5, 9, Some("spotify.exe"), &excluded), 0);
        assert_eq!(pick_game_pid(5, 9, Some("Spotify"), &excluded), 0);
    }

    #[test]
    fn shell_apps_are_never_the_game() {
        assert_eq!(pick_game_pid(5, 9, Some("explorer"), &[]), 0);
        for name in SHELL_APPS {
            assert_eq!(
                pick_game_pid(5, 9, Some(&format!("{name}.EXE")), &[]),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn a_game_is_its_pid() {
        assert_eq!(pick_game_pid(5, 9, Some("eldenring"), &[]), 5);
        assert_eq!(
            pick_game_pid(5, 9, Some("eldenring.exe"), &discord_names()),
            5
        );
        // Only a whole name matches: a game whose name contains "discord" is a game.
        assert_eq!(
            pick_game_pid(5, 9, Some("discordgame.exe"), &discord_names()),
            5
        );
    }
}
