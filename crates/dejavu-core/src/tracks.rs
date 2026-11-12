//! Track model and track planning (stage 4, tracks lane; stage 4b adds app tracks).

use crate::config::MAX_DEVICE_TRACKS;

/// What a track carries. The derive order is the canonical track order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TrackKind {
    Mix = 0,
    Game = 1,
    App = 2,
    Mic = 3,
    Discord = 4,
    Device = 5,
    MixCopy = 6,
}

impl TrackKind {
    /// The number of variants; sizes arrays indexed by `kind as usize`.
    pub const COUNT: usize = 7;
}

/// Longest track title in bytes of UTF-8.
const TITLE_MAX_BYTES: usize = 64;

/// Longest key stem inside a ` (<stem>)` title suffix, in bytes. With the longest
/// number suffix after it the base title still keeps 24 bytes.
const SUFFIX_STEM_MAX_BYTES: usize = 24;

/// The most audio tracks one file holds (the measured limit).
pub const MAX_AUDIO_TRACKS: usize = 6;

/// Titles no app or device may carry, in track order.
pub const ROLE_TITLES: [&str; 5] = ["Mix", "Game", "Microphone", "Discord", "Mix (copy)"];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Track {
    pub kind: TrackKind,
    pub title: String,
    /// The app key, on `App` tracks only.
    pub app: Option<String>,
}

/// Control characters (CR and LF included) become spaces, runs of spaces collapse,
/// the ends are trimmed, then the text is cut to 64 bytes on a char boundary.
fn clean_title(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_space = true;
    for c in raw.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if c == ' ' {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
    }
    let end = cut(&out, TITLE_MAX_BYTES).len();
    out.truncate(end);
    out
}

/// `s` cut to at most `max` bytes on a char boundary, with no space left at the end.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end()
}

/// `title` with `tail` after it in at most 64 bytes: the title is cut to make room,
/// never the tail, so a suffix that settles a clash cannot be cut off again.
fn with_tail(title: &str, tail: &str) -> String {
    let room = TITLE_MAX_BYTES.saturating_sub(tail.len());
    format!("{}{tail}", cut(title, room))
        .trim_start()
        .to_string()
}

impl Track {
    pub fn mix() -> Self {
        Self::known(TrackKind::Mix, "Mix")
    }

    pub fn game() -> Self {
        Self::known(TrackKind::Game, "Game")
    }

    pub fn mic() -> Self {
        Self::known(TrackKind::Mic, "Microphone")
    }

    pub fn discord() -> Self {
        Self::known(TrackKind::Discord, "Discord")
    }

    /// A copy of the mix, always the last stream (tkhd flags 2).
    pub fn mix_copy() -> Self {
        Self::known(TrackKind::MixCopy, "Mix (copy)")
    }

    fn known(kind: TrackKind, title: &str) -> Self {
        Self {
            kind,
            title: title.to_string(),
            app: None,
        }
    }

    /// A device track titled with its friendly name, cleaned and cut to 64 bytes on a
    /// char boundary. An empty name becomes `Output`.
    pub fn device(name: &str) -> Self {
        let title = clean_title(name);
        Self {
            kind: TrackKind::Device,
            title: if title.is_empty() {
                "Output".to_string()
            } else {
                title
            },
            app: None,
        }
    }

    /// An app track for `key` titled `title` (cleaned and cut; an empty title falls
    /// back to the key).
    pub fn app(key: &str, title: &str) -> Self {
        Self {
            kind: TrackKind::App,
            title: app_title(Some(title), key),
            app: Some(key.to_string()),
        }
    }

    /// The five role titles (trimmed, case-insensitive) map to their roles;
    /// anything else is a `Device` with that title.
    pub fn from_title(title: &str) -> Self {
        let t = title.trim();
        for known in [
            Self::mix(),
            Self::game(),
            Self::mic(),
            Self::discord(),
            Self::mix_copy(),
        ] {
            if known.title.eq_ignore_ascii_case(t) {
                return known;
            }
        }
        Self::device(t)
    }
}

/// Tracks in canonical order (kind, then insertion order among devices and apps) with
/// no duplicate titles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackSet(Vec<Track>);

impl TrackSet {
    /// Adds a track; a track whose title is already present is ignored, except that a
    /// richer kind replaces a `Device` read back from file names (an app or the Mix
    /// copy, whose title alone says nothing).
    pub fn insert(&mut self, track: Track) {
        if let Some(at) = self.0.iter().position(|t| t.title == track.title) {
            if self.0[at].kind == TrackKind::Device && track.kind != TrackKind::Device {
                self.0.remove(at);
            } else {
                return;
            }
        }
        let at = self.0.partition_point(|t| t.kind <= track.kind);
        self.0.insert(at, track);
    }

    pub fn contains_kind(&self, kind: TrackKind) -> bool {
        self.0.iter().any(|t| t.kind == kind)
    }

    pub fn index_of(&self, track: &Track) -> Option<usize> {
        self.0.iter().position(|t| t == track)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Track> {
        self.0.iter()
    }

    /// Every track of both sets; devices and apps keep the order they first appear in.
    pub fn union(&self, other: &TrackSet) -> TrackSet {
        let mut out = self.clone();
        for t in other.iter() {
            out.insert(t.clone());
        }
        out
    }
}

/// How track 1 and the app tracks are routed, as recorded in the sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Endpoint,
    Exclude,
    Sum,
    AppOnly,
}

impl RouteKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Endpoint => "endpoint",
            Self::Exclude => "exclude",
            Self::Sum => "sum",
            Self::AppOnly => "app-only",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "endpoint" => Self::Endpoint,
            "exclude" => Self::Exclude,
            "sum" => Self::Sum,
            "app-only" => Self::AppOnly,
            _ => return None,
        })
    }

    /// The route a segment's track 1 was actually captured on, for the sidecar: the sum
    /// (`sum`), else a process-loopback capture (`loopback`: `Some(include)`), else a
    /// whole device (`captures_system` alone). `None` when track 1 records no system
    /// audio (the microphone alone, or failed closed), which remux reads as no shift.
    pub fn of_capture(sum: bool, loopback: Option<bool>, captures_system: bool) -> Option<Self> {
        if !captures_system {
            return None;
        }
        Some(match (sum, loopback) {
            (true, _) => Self::Sum,
            (false, Some(true)) => Self::AppOnly,
            (false, Some(false)) => Self::Exclude,
            (false, None) => Self::Endpoint,
        })
    }

    /// Track 1 is a process-loopback capture, whose sound runs behind the endpoint
    /// route's (spike S2). The sum is placed against the endpoint capture already.
    pub fn is_process_loopback(self) -> bool {
        matches!(self, Self::Exclude | Self::AppOnly)
    }
}

/// An app that wants its own track.
#[derive(Debug, Clone)]
pub struct AppTrackWant {
    pub key: String,
    pub title: String,
    pub is_discord: bool,
    pub pinned: bool,
    pub last_active_ms: u64,
}

pub struct SlotPlan {
    pub tracks: TrackSet,
    /// Keys that got no slot; their audio stays in track 1 for the segment.
    pub no_slot: Vec<String>,
}

fn is_role_title(title: &str) -> bool {
    ROLE_TITLES.iter().any(|r| r.eq_ignore_ascii_case(title))
}

/// A title distinct from the role titles and `taken`: the wanted title (already
/// cleaned), else with ` (<suffix>)` when a suffix is given, else with ` (2)`, ` (3)`
/// and so on after that. The title is cut so the whole fits in 64 bytes; the suffix
/// itself is cleaned and cut to `SUFFIX_STEM_MAX_BYTES`. Every number gives another
/// title, so the search ends after at most `taken.len() + 6` tries.
fn distinct_title(title: &str, suffix: Option<&str>, taken: &[String]) -> String {
    let clash = |t: &str| is_role_title(t) || taken.iter().any(|x| x == t);
    if !clash(title) {
        return title.to_string();
    }
    let stem = suffix.map(clean_title).unwrap_or_default();
    let stem = cut(&stem, SUFFIX_STEM_MAX_BYTES);
    let stem_tail = if stem.is_empty() {
        String::new()
    } else {
        let tail = format!(" ({stem})");
        let t = with_tail(title, &tail);
        if !clash(&t) {
            return t;
        }
        tail
    };
    let mut n = 2u64;
    loop {
        let t = with_tail(title, &format!("{stem_tail} ({n})"));
        if !clash(&t) {
            return t;
        }
        n += 1;
    }
}

/// The title of an app track: the FileDescription, else the exe stem (the key).
/// Cleaned and cut to 64 bytes; role clashes are settled by `resolve_titles`.
pub fn app_title(file_description: Option<&str>, key: &str) -> String {
    let t = file_description.map(clean_title).unwrap_or_default();
    if !t.is_empty() {
        return t;
    }
    let k = clean_title(key);
    if k.is_empty() { "App".to_string() } else { k }
}

/// Settles title clashes, keys in key order: a title equal to a role title or to one of
/// `taken` gets ` (<key>)`, then ` (2)`; the first key to use a title keeps it. Each
/// wanted title is cleaned and cut first (an empty one is the key), as `Track::app`
/// does, so the titles compared are the titles written; the results fit in 64 bytes
/// and `Track::app` leaves them as they are.
pub fn resolve_titles(wanted: &[(String, String)], taken: &[String]) -> Vec<(String, String)> {
    let mut sorted: Vec<&(String, String)> = wanted.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut used: Vec<String> = taken.to_vec();
    let mut out = Vec::with_capacity(sorted.len());
    for (key, title) in sorted {
        let t = distinct_title(&app_title(Some(title), key), Some(key), &used);
        used.push(t.clone());
        out.push((key.clone(), t));
    }
    out
}

/// Gives the six slots out. `base` holds Mix, the Game track, Mic and the Discord
/// track as the settings ask for them. Priority: what `base` holds, the Discord track
/// (one for every Own client), pinned apps, Own apps by `last_active_ms` (newest
/// first, ties by key), then devices (at most `MAX_DEVICE_TRACKS`). The Mix copy
/// always comes last and always has its slot.
pub fn plan_slots(
    base: &TrackSet,
    wants: &[AppTrackWant],
    devices: &[String],
    mix_copy: bool,
) -> SlotPlan {
    let mut set = base.clone();
    let mut no_slot = Vec::new();
    let copy = usize::from(mix_copy);
    let room = |set: &TrackSet| MAX_AUDIO_TRACKS.saturating_sub(set.len() + copy);

    let discord: Vec<&AppTrackWant> = wants.iter().filter(|w| w.is_discord).collect();
    if !discord.is_empty() && !set.contains_kind(TrackKind::Discord) {
        if room(&set) > 0 {
            set.insert(Track::discord());
        } else {
            no_slot.extend(discord.iter().map(|w| w.key.clone()));
        }
    }

    let mut apps: Vec<&AppTrackWant> = wants.iter().filter(|w| !w.is_discord).collect();
    apps.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then(b.last_active_ms.cmp(&a.last_active_ms))
            .then(a.key.cmp(&b.key))
    });
    let free = room(&set);
    let mut chosen: Vec<&AppTrackWant> = apps.iter().take(free).copied().collect();
    no_slot.extend(apps.iter().skip(free).map(|w| w.key.clone()));
    chosen.sort_by(|a, b| a.key.cmp(&b.key));
    let taken: Vec<String> = set.iter().map(|t| t.title.clone()).collect();
    let wanted: Vec<(String, String)> = chosen
        .iter()
        .map(|w| (w.key.clone(), w.title.clone()))
        .collect();
    for (key, title) in resolve_titles(&wanted, &taken) {
        set.insert(Track::app(&key, &title));
    }

    let mut used: Vec<String> = set.iter().map(|t| t.title.clone()).collect();
    let names: Vec<String> = devices
        .iter()
        .map(|d| {
            let t = distinct_title(&Track::device(d).title, None, &used);
            used.push(t.clone());
            t
        })
        .collect();
    let take = names.len().min(MAX_DEVICE_TRACKS).min(room(&set));
    for n in names.iter().take(take) {
        set.insert(Track::device(n));
    }
    if mix_copy && set.contains_kind(TrackKind::Mix) {
        set.insert(Track::mix_copy());
    }
    SlotPlan {
        tracks: set,
        no_slot,
    }
}

pub struct TrackInputs<'a> {
    pub system: bool,
    pub mic: bool,
    pub app_only_window: bool,
    pub discord_track: bool,
    /// Friendly names of the devices set to "Own track".
    pub device_tracks: &'a [String],
    /// Apps that want their own track (never the captured game).
    pub apps: &'a [AppTrackWant],
    /// Add a copy of the mix as the last track.
    pub mix_copy: bool,
}

/// The tracks a segment should carry for these settings.
pub fn plan_tracks(i: &TrackInputs) -> TrackSet {
    if !(i.system || i.mic) {
        return TrackSet::default();
    }
    let mut base = TrackSet::default();
    base.insert(Track::mix());
    let devices: &[String] = if i.system { i.device_tracks } else { &[] };
    let apps: &[AppTrackWant] = if i.system { i.apps } else { &[] };
    if i.system {
        // In app-only window mode the mix is the game unless something else
        // is mixed in next to it.
        let differs = !i.app_only_window
            || i.mic
            || i.discord_track
            || !devices.is_empty()
            || !apps.is_empty();
        if differs {
            base.insert(Track::game());
        }
    }
    if i.mic && i.system {
        base.insert(Track::mic());
    }
    if i.discord_track && i.system {
        base.insert(Track::discord());
    }
    plan_slots(&base, apps, devices, i.mix_copy && i.system).tracks
}

/// What an `aud_<ts>.tracks` sidecar holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sidecar {
    pub tracks: TrackSet,
    pub route: Option<RouteKind>,
    /// Track 1's lag behind the endpoint route, in microseconds, when the segment
    /// measured it (`lag-us:<n>`); `None` uses the route's known lag.
    pub lag_us: Option<u32>,
}

/// The largest `lag-us:` a sidecar may carry (200 ms); anything past it is not a lag.
pub const MAX_SIDECAR_LAG_US: u32 = 200_000;

/// An `aud_` file gets a sidecar when it has more than one stream, or when its route
/// moves its audio in remux (a process-loopback track 1, spike S2). A Mix-alone
/// segment on the endpoint or sum route writes none, as before; a missing sidecar
/// reads as the endpoint route.
pub fn sidecar_wanted(streams: usize, route: Option<RouteKind>) -> bool {
    streams > 1 || route.is_some_and(RouteKind::is_process_loopback)
}

/// The `aud_<ts>.tracks` sidecar text. Line 1: the titles in stream (`trak`) order,
/// joined by `,`, with `\` and `,` in a title escaped as `\\` and `\,`. Then, when
/// present, `route:<kind>` and one `app:<index>:<key>` per App stream, each on its
/// own line.
pub fn sidecar_text(set: &TrackSet, route: Option<RouteKind>) -> String {
    sidecar_text_lag(set, route, None)
}

/// [`sidecar_text`] with a measured track 1 lag (`lag-us:<n>`, after the route line).
pub fn sidecar_text_lag(set: &TrackSet, route: Option<RouteKind>, lag_us: Option<u32>) -> String {
    let mut out = String::new();
    for (i, t) in set.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        for c in t.title.chars() {
            if c == ',' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
    }
    if let Some(r) = route {
        out.push_str("\nroute:");
        out.push_str(r.as_str());
    }
    if let Some(l) = lag_us {
        out.push_str(&format!("\nlag-us:{l}"));
    }
    for (i, t) in set.iter().enumerate() {
        if let (TrackKind::App, Some(key)) = (t.kind, &t.app) {
            out.push_str(&format!("\napp:{i}:{key}"));
        }
    }
    out
}

fn parse_titles(line: &str) -> Option<Vec<Track>> {
    let mut titles: Vec<String> = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => titles.last_mut()?.push(chars.next()?),
            ',' => titles.push(String::new()),
            c => titles.last_mut()?.push(c),
        }
    }
    titles
        .iter()
        .map(|t| (!t.trim().is_empty()).then(|| Track::from_title(t)))
        .collect()
}

/// Reads a sidecar back. Strict: `None` unless every title is non-empty and distinct,
/// the first is `Mix` and the titles are already in canonical order (so the set's
/// order is the stream order), with no dangling escape; the extra lines must be a
/// known route (once) and app lines naming a title that reads back as a device, each
/// key once. A sidecar of line 1 alone parses as it always did.
pub fn parse_sidecar(text: &str) -> Option<Sidecar> {
    let text = text.trim_end_matches(['\r', '\n']);
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let mut tracks = parse_titles(lines.next()?)?;
    if tracks.first() != Some(&Track::mix()) {
        return None;
    }
    let mut route = None;
    let mut lag_us = None;
    let mut keys: Vec<String> = Vec::new();
    for line in lines {
        if let Some(r) = line.strip_prefix("route:") {
            if route.is_some() {
                return None;
            }
            route = Some(RouteKind::parse(r)?);
        } else if let Some(l) = line.strip_prefix("lag-us:") {
            if lag_us.is_some() || l.is_empty() || !l.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let l: u32 = l.parse().ok()?;
            if l > MAX_SIDECAR_LAG_US {
                return None;
            }
            lag_us = Some(l);
        } else {
            let rest = line.strip_prefix("app:")?;
            let (idx, key) = rest.split_once(':')?;
            if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let idx: usize = idx.parse().ok()?;
            if key.is_empty() || key.chars().any(char::is_control) || keys.iter().any(|k| k == key)
            {
                return None;
            }
            let t = tracks.get_mut(idx)?;
            if t.kind != TrackKind::Device {
                return None;
            }
            t.kind = TrackKind::App;
            t.app = Some(key.to_string());
            keys.push(key.to_string());
        }
    }
    let mut set = TrackSet::default();
    for t in &tracks {
        set.insert(t.clone());
    }
    set.iter().eq(tracks.iter()).then_some(Sidecar {
        tracks: set,
        route,
        lag_us,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(set: &TrackSet) -> Vec<&str> {
        set.iter().map(|t| t.title.as_str()).collect()
    }

    fn plan(sys: bool, mic: bool, app: bool, disc: bool, dev: &[&str]) -> Vec<String> {
        let dev: Vec<String> = dev.iter().map(|s| s.to_string()).collect();
        let set = plan_tracks(&TrackInputs {
            system: sys,
            mic,
            app_only_window: app,
            discord_track: disc,
            device_tracks: &dev,
            apps: &[],
            mix_copy: false,
        });
        titles(&set).into_iter().map(String::from).collect()
    }

    fn set_of(tracks: &[Track]) -> TrackSet {
        let mut s = TrackSet::default();
        for t in tracks {
            s.insert(t.clone());
        }
        s
    }

    #[test]
    fn sidecar_round_trips_with_escapes() {
        let s = set_of(&[
            Track::mix(),
            Track::game(),
            Track::discord(),
            Track::device("Chat, Sonar"),
            Track::device("A\\B"),
        ]);
        let text = sidecar_text(&s, None);
        assert_eq!(text, "Mix,Game,Discord,Chat\\, Sonar,A\\\\B");
        let back = |t: &str| parse_sidecar(t).map(|c| c.tracks);
        assert_eq!(back(&text), Some(s.clone()));
        assert_eq!(back(&format!("{text}\r\n")), Some(s));
        let plain = set_of(&[Track::mix(), Track::device("Chat (Sonar)")]);
        assert_eq!(sidecar_text(&plain, None), "Mix,Chat (Sonar)");
    }

    #[test]
    fn sidecar_is_strict() {
        for bad in [
            "",
            "Game,Mix",
            "Mix,Mix",
            "Mix,,Game",
            "Mix,Game\\",
            "Mix,Discord,Game",
            "Mix,Chat,Chat",
            "Mix, ",
        ] {
            assert_eq!(parse_sidecar(bad), None, "{bad:?}");
        }
        let one = parse_sidecar("Mix").unwrap().tracks;
        assert_eq!(titles(&one), ["Mix"]);
    }

    #[test]
    fn plan_table() {
        let (t, f) = (true, false);
        assert!(plan(f, f, f, f, &[]).is_empty());
        assert_eq!(plan(t, f, f, f, &[]), ["Mix", "Game"]);
        assert_eq!(plan(t, f, t, f, &[]), ["Mix"]);
        assert_eq!(plan(t, t, t, f, &[]), ["Mix", "Game", "Microphone"]);
        assert_eq!(plan(f, t, f, t, &[]), ["Mix"]);
        assert_eq!(
            plan(t, t, f, t, &["Chat"]),
            ["Mix", "Game", "Microphone", "Discord", "Chat"]
        );
        assert_eq!(plan(t, f, t, f, &["Chat"]), ["Mix", "Game", "Chat"]);
    }

    #[test]
    fn plan_caps_devices() {
        let p = plan(true, false, false, false, &["A", "B", "C"]);
        assert_eq!(p, ["Mix", "Game", "A", "B"]);
    }

    #[test]
    fn order_is_canonical() {
        let mut s = TrackSet::default();
        s.insert(Track::device("Wave"));
        s.insert(Track::discord());
        s.insert(Track::device("Chat"));
        s.insert(Track::mic());
        s.insert(Track::mix());
        s.insert(Track::game());
        s.insert(Track::mix());
        assert_eq!(
            titles(&s),
            ["Mix", "Game", "Microphone", "Discord", "Wave", "Chat"]
        );
        assert_eq!(s.len(), 6);
        assert_eq!(s.index_of(&Track::mic()), Some(2));
        assert!(s.contains_kind(TrackKind::Discord));
        assert!(!TrackSet::default().contains_kind(TrackKind::Mix));
        assert!(TrackSet::default().is_empty());
    }

    #[test]
    fn union_keeps_device_order() {
        let mut a = TrackSet::default();
        a.insert(Track::mix());
        a.insert(Track::device("Chat"));
        let mut b = TrackSet::default();
        b.insert(Track::mix());
        b.insert(Track::game());
        b.insert(Track::device("Wave"));
        assert_eq!(titles(&a.union(&b)), ["Mix", "Game", "Chat", "Wave"]);
    }

    #[test]
    fn titles_map() {
        assert_eq!(Track::from_title(" microphone "), Track::mic());
        let t = Track::from_title("SoundHandler");
        assert_eq!(t.kind, TrackKind::Device);
        assert_eq!(t.title, "SoundHandler");
        assert_eq!(Track::device("").title, "Output");
    }

    #[test]
    fn long_device_names_are_cut() {
        let t = Track::device(&"x".repeat(100));
        assert_eq!(t.title.len(), 64);
        let t = Track::device(&"é".repeat(50));
        assert_eq!(t.title.len(), 64);
        assert!(t.title.chars().all(|c| c == 'é'));
        let t = Track::device(&format!("{}é", "a".repeat(63)));
        assert_eq!(t.title.len(), 63);
    }

    fn want(key: &str, title: &str, pinned: bool, last: u64) -> AppTrackWant {
        AppTrackWant {
            key: key.into(),
            title: title.into(),
            is_discord: false,
            pinned,
            last_active_ms: last,
        }
    }

    fn discord_want(key: &str) -> AppTrackWant {
        AppTrackWant {
            is_discord: true,
            ..want(key, "Discord", false, 0)
        }
    }

    fn plan_with(
        sys: bool,
        mic: bool,
        disc: bool,
        dev: &[&str],
        apps: &[AppTrackWant],
        copy: bool,
    ) -> TrackSet {
        let dev: Vec<String> = dev.iter().map(|s| s.to_string()).collect();
        plan_tracks(&TrackInputs {
            system: sys,
            mic,
            app_only_window: false,
            discord_track: disc,
            device_tracks: &dev,
            apps,
            mix_copy: copy,
        })
    }

    fn names(set: &TrackSet) -> Vec<String> {
        set.iter().map(|t| t.title.clone()).collect()
    }

    #[test]
    fn device_tracks_share_the_six_slots() {
        // Mix, Game, Microphone and the copy leave two slots: both devices get one.
        let p = plan_with(true, true, false, &["Chat", "Media"], &[], true);
        assert_eq!(
            names(&p),
            ["Mix", "Game", "Microphone", "Chat", "Media", "Mix (copy)"]
        );
        assert_eq!(p.len(), MAX_AUDIO_TRACKS);
        // An Own app takes a slot first: one device is left out, never the copy.
        let apps = [want("spotify", "Spotify", false, 1)];
        let p = plan_with(true, true, false, &["Chat", "Media"], &apps, true);
        assert_eq!(
            names(&p),
            ["Mix", "Game", "Spotify", "Microphone", "Chat", "Mix (copy)"]
        );
        // The Discord track and two Own apps fill the slots: no device track at all.
        let apps = [
            want("spotify", "Spotify", false, 1),
            want("chrome", "Chrome", false, 0),
            discord_want("discord"),
        ];
        let p = plan_with(true, true, false, &["Chat"], &apps, true);
        assert_eq!(p.len(), MAX_AUDIO_TRACKS);
        assert!(!p.contains_kind(TrackKind::Device), "{:?}", names(&p));
        assert!(p.contains_kind(TrackKind::MixCopy));
        // The sub-cap still holds with room to spare.
        let p = plan_with(true, false, false, &["A", "B", "C"], &[], false);
        assert_eq!(names(&p), ["Mix", "Game", "A", "B"]);
    }

    #[test]
    fn app_kind_sits_between_game_and_mic() {
        assert!(TrackKind::Game < TrackKind::App && TrackKind::App < TrackKind::Mic);
        assert!(TrackKind::Discord < TrackKind::Device && TrackKind::Device < TrackKind::MixCopy);
        assert_eq!(TrackKind::Mic as usize, 3);
    }

    #[test]
    fn kind_count_matches_variants() {
        use TrackKind::*;
        let all = [Mix, Game, App, Mic, Discord, Device, MixCopy];
        assert_eq!(all.len(), TrackKind::COUNT);
        for (i, k) in all.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
    }

    #[test]
    fn old_sidecars_still_parse() {
        let a = parse_sidecar("Mix").unwrap();
        assert_eq!((names(&a.tracks), a.route), (vec!["Mix".to_string()], None));
        let b = parse_sidecar("Mix,Game,Microphone,Discord").unwrap();
        assert_eq!(names(&b.tracks), ["Mix", "Game", "Microphone", "Discord"]);
        assert_eq!(b.route, None);
        let c = parse_sidecar("Mix,Game,Speakers\r\n").unwrap();
        assert_eq!(names(&c.tracks), ["Mix", "Game", "Speakers"]);
        assert_eq!(c.tracks.iter().nth(2).unwrap().kind, TrackKind::Device);
        assert_eq!(c.route, None);
    }

    #[test]
    fn sidecar_carries_a_measured_lag() {
        let s = set_of(&[Track::mix(), Track::app("spotify", "Spotify")]);
        let text = sidecar_text_lag(&s, Some(RouteKind::Exclude), Some(27_650));
        assert_eq!(
            text,
            "Mix,Spotify\nroute:exclude\nlag-us:27650\napp:1:spotify"
        );
        let back = parse_sidecar(&text).unwrap();
        assert_eq!(
            (back.tracks, back.route, back.lag_us),
            (s.clone(), Some(RouteKind::Exclude), Some(27_650))
        );
        // Mix alone with its route: the carrier of an exclude segment's route.
        let mix = set_of(&[Track::mix()]);
        let back = parse_sidecar(&sidecar_text(&mix, Some(RouteKind::Exclude))).unwrap();
        assert_eq!((back.route, back.lag_us), (Some(RouteKind::Exclude), None));
        // Strict: one lag, digits only, never past the bound.
        for bad in [
            "Mix\nlag-us:",
            "Mix\nlag-us:-5",
            "Mix\nlag-us:1.5",
            "Mix\nlag-us:1\nlag-us:1",
            "Mix\nlag-us:200001",
            "Mix\nlag-us:99999999999",
        ] {
            assert_eq!(parse_sidecar(bad), None, "{bad:?}");
        }
        assert_eq!(
            parse_sidecar("Mix\nlag-us:200000").unwrap().lag_us,
            Some(200_000)
        );
    }

    #[test]
    fn route_of_capture_follows_what_track_one_records() {
        assert_eq!(
            RouteKind::of_capture(false, None, true),
            Some(RouteKind::Endpoint)
        );
        assert_eq!(
            RouteKind::of_capture(false, Some(false), true),
            Some(RouteKind::Exclude)
        );
        assert_eq!(
            RouteKind::of_capture(false, Some(true), true),
            Some(RouteKind::AppOnly)
        );
        assert_eq!(
            RouteKind::of_capture(true, None, true),
            Some(RouteKind::Sum)
        );
        assert_eq!(
            RouteKind::of_capture(true, Some(false), true),
            Some(RouteKind::Sum)
        );
        // No system part (microphone only, failed closed): no route.
        assert_eq!(RouteKind::of_capture(false, Some(false), false), None);
        assert!(RouteKind::Exclude.is_process_loopback());
        assert!(RouteKind::AppOnly.is_process_loopback());
        assert!(!RouteKind::Endpoint.is_process_loopback());
        assert!(!RouteKind::Sum.is_process_loopback());
    }

    #[test]
    fn mix_alone_gets_a_sidecar_only_when_its_route_moves_it() {
        assert!(!sidecar_wanted(1, None));
        assert!(!sidecar_wanted(1, Some(RouteKind::Endpoint)));
        assert!(!sidecar_wanted(1, Some(RouteKind::Sum)));
        assert!(sidecar_wanted(1, Some(RouteKind::Exclude)));
        assert!(sidecar_wanted(1, Some(RouteKind::AppOnly)));
        assert!(sidecar_wanted(2, None));
        assert!(sidecar_wanted(2, Some(RouteKind::Endpoint)));
    }

    #[test]
    fn sidecar_round_trips_app_keys_and_route() {
        let s = set_of(&[
            Track::mix(),
            Track::game(),
            Track::app("spotify", "Spotify"),
            Track::app("chrome", "Chrome, the \\ one"),
            Track::mic(),
            Track::device("Speakers"),
            Track::mix_copy(),
        ]);
        for route in [
            None,
            Some(RouteKind::Endpoint),
            Some(RouteKind::Exclude),
            Some(RouteKind::Sum),
            Some(RouteKind::AppOnly),
        ] {
            let text = sidecar_text(&s, route);
            let back = parse_sidecar(&text).unwrap();
            assert_eq!(back.tracks, s, "{text:?}");
            assert_eq!(back.route, route);
        }
        let text = sidecar_text(&s, Some(RouteKind::AppOnly));
        assert!(text.ends_with("\nroute:app-only\napp:2:spotify\napp:3:chrome"));
        assert_eq!(parse_sidecar(&format!("{text}\r\n")).unwrap().tracks, s);
        for r in ["endpoint", "exclude", "sum", "app-only"] {
            assert_eq!(RouteKind::parse(r).unwrap().as_str(), r);
        }
    }

    #[test]
    fn sidecar_rejects_bad_app_lines() {
        let base = "Mix,Spotify,Microphone,Discord";
        let ok = format!("{base}\napp:1:spotify");
        assert!(parse_sidecar(&ok).is_some());
        for bad in [
            format!("{base}\napp:9:spotify"),
            format!("{base}\napp:2:spotify"),
            format!("{base}\napp:3:spotify"),
            format!("{base}\napp:0:spotify"),
            format!("{base}\napp:1:spotify\napp:1:other"),
            "Mix,A,B\napp:1:x\napp:2:x".to_string(),
            format!("{base}\nroute:warp"),
            format!("{base}\nroute:sum\nroute:sum"),
            format!("{base}\napp:1:spotify\njunk"),
            format!("{base}\n\napp:1:spotify"),
            format!("{base}\napp:x:spotify"),
            format!("{base}\napp:+1:spotify"),
            format!("{base}\napp:1:"),
            format!("{base}\napp:1"),
            // Making Spotify an App moves it before Mic only if it was after: here it
            // sits after Discord, so the canonical-order check fails.
            "Mix,Discord,Spotify\napp:2:spotify".to_string(),
        ] {
            assert!(parse_sidecar(&bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn shared_discord_track_has_no_app_line() {
        let apps = [discord_want("discord"), discord_want("discordptb")];
        let set = plan_with(true, false, false, &[], &apps, false);
        assert_eq!(names(&set), ["Mix", "Game", "Discord"]);
        let text = sidecar_text(&set, Some(RouteKind::Exclude));
        assert!(!text.contains("app:"), "{text}");
    }

    #[test]
    fn game_track_is_game_kind_not_app() {
        // The game key is never in `wants`; an Own state on it keeps the Game track.
        let set = plan_with(true, false, false, &[], &[], false);
        assert_eq!(set.iter().filter(|t| t.kind == TrackKind::Game).count(), 1);
        assert!(!set.contains_kind(TrackKind::App));
        assert!(set.iter().all(|t| t.app.is_none()));
    }

    #[test]
    fn title_from_description_or_stem_cut_to_64() {
        assert_eq!(app_title(Some("Spotify"), "spotify"), "Spotify");
        assert_eq!(app_title(None, "spotify"), "spotify");
        assert_eq!(app_title(Some("   "), "spotify"), "spotify");
        assert_eq!(app_title(Some(&"x".repeat(100)), "k").len(), 64);
        let t = app_title(Some(&"é".repeat(50)), "k");
        assert_eq!(t.len(), 64);
        assert!(t.chars().all(|c| c == 'é'));
        let t = app_title(Some(&format!("{}é", "a".repeat(63))), "k");
        assert_eq!(t.len(), 63);
        assert_eq!(Track::app("k", &"y".repeat(90)).title.len(), 64);
    }

    #[test]
    fn title_strips_control_characters() {
        assert_eq!(app_title(Some("Foo\r\nBar"), "foo"), "Foo Bar");
        assert_eq!(
            app_title(Some("\t Foo \u{7} \u{0} Bar \n"), "foo"),
            "Foo Bar"
        );
        let s = set_of(&[Track::mix(), Track::app("foo", "Foo\r\nBar")]);
        let text = sidecar_text(&s, None);
        assert_eq!(text, "Mix,Foo Bar\napp:1:foo");
        assert_eq!(parse_sidecar(&text).unwrap().tracks, s);
        assert_eq!(Track::device("Dev\nice").title, "Dev ice");
    }

    #[test]
    fn title_equal_to_a_role_is_renamed() {
        let r = resolve_titles(&[("mic".into(), "Microphone".into())], &[]);
        assert_eq!(r, [("mic".to_string(), "Microphone (mic)".to_string())]);
        let r = resolve_titles(&[("x".into(), "mix".into())], &[]);
        assert_eq!(r[0].1, "mix (x)");
        let set = plan_with(true, false, false, &["Mix (copy)"], &[], true);
        assert_eq!(names(&set), ["Mix", "Game", "Mix (copy) (2)", "Mix (copy)"]);
        assert_eq!(set.iter().last().unwrap().kind, TrackKind::MixCopy);
    }

    #[test]
    fn title_clash_appends_stem_in_key_order() {
        let r = resolve_titles(
            &[
                ("zed".into(), "Player".into()),
                ("alpha".into(), "Player".into()),
                ("mid".into(), "Player".into()),
            ],
            &[],
        );
        assert_eq!(
            r,
            [
                ("alpha".to_string(), "Player".to_string()),
                ("mid".to_string(), "Player (mid)".to_string()),
                ("zed".to_string(), "Player (zed)".to_string()),
            ]
        );
        // The suffixed title clashes again: ` (2)`.
        let r = resolve_titles(
            &[
                ("a".into(), "P".into()),
                ("b".into(), "P".into()),
                ("c".into(), "P (b)".into()),
            ],
            &[],
        );
        assert_eq!(r[1].1, "P (b)");
        assert_eq!(r[2].1, "P (b) (c)");
        let r = resolve_titles(&[("b".into(), "P".into())], &["P".into(), "P (b)".into()]);
        assert_eq!(r[0].1, "P (b) (2)");
    }

    #[test]
    fn same_title_never_drops_an_app() {
        let apps = [want("one", "Same", false, 5), want("two", "Same", false, 4)];
        let set = plan_with(true, false, false, &[], &apps, false);
        assert_eq!(names(&set), ["Mix", "Game", "Same", "Same (two)"]);
        assert_eq!(set.iter().filter(|t| t.kind == TrackKind::App).count(), 2);
    }

    /// Every title fits, differs from the others and survives `Track::app` unchanged.
    fn assert_titles_hold(resolved: &[(String, String)]) {
        let mut set = TrackSet::default();
        for (key, title) in resolved {
            assert!(title.len() <= TITLE_MAX_BYTES, "{title:?} is too long");
            let t = Track::app(key, title);
            assert_eq!(&t.title, title, "the title must already be clean");
            set.insert(t);
        }
        assert_eq!(set.len(), resolved.len(), "an app was dropped");
    }

    #[test]
    fn long_title_clash_makes_room_for_the_suffix() {
        // At the cut and past it: the suffix must fit, not be cut off again.
        for len in [64, 70] {
            let long = "x".repeat(len);
            let r = resolve_titles(
                &[("a".into(), long.clone()), ("b".into(), long.clone())],
                &[],
            );
            assert_eq!(r[0], ("a".to_string(), "x".repeat(64)));
            assert_eq!(r[1], ("b".to_string(), format!("{} (b)", "x".repeat(60))));
            assert_titles_hold(&r);

            // The stem suffix is taken too: the number goes after it.
            let taken = [format!("{} (b)", "x".repeat(60))];
            let r = resolve_titles(
                &[("a".into(), long.clone()), ("b".into(), long.clone())],
                &taken,
            );
            assert_eq!(r[1].1, format!("{} (b) (2)", "x".repeat(56)));
            assert_titles_hold(&r);

            let apps = [want("one", &long, false, 5), want("two", &long, false, 4)];
            let mut base = TrackSet::default();
            base.insert(Track::mix());
            let plan = plan_slots(&base, &apps, &[], false);
            assert!(plan.no_slot.is_empty());
            assert_eq!(
                names(&plan.tracks),
                [
                    "Mix".to_string(),
                    "x".repeat(64),
                    format!("{} (two)", "x".repeat(58))
                ]
            );
            let keys: Vec<_> = plan.tracks.iter().filter_map(|t| t.app.clone()).collect();
            assert_eq!(keys, ["one", "two"]);
        }
    }

    #[test]
    fn long_title_clash_cuts_on_a_char_boundary() {
        let long = "é".repeat(40);
        let r = resolve_titles(&[("a".into(), long.clone()), ("b".into(), long)], &[]);
        assert_eq!(r[0].1, "é".repeat(32));
        assert_eq!(r[1].1, format!("{} (b)", "é".repeat(30)));
        // 61 bytes of room would split the last `é`.
        let odd = format!("y{}", "é".repeat(40));
        let r = resolve_titles(&[("a".into(), odd.clone()), ("b".into(), odd)], &[]);
        assert_eq!(r[1].1, format!("y{} (b)", "é".repeat(29)));
        assert_titles_hold(&r);
        // A space left at the cut is not kept before the suffix.
        let spaced = format!("{} {}", "z".repeat(59), "w".repeat(10));
        let r = resolve_titles(&[("a".into(), spaced.clone()), ("b".into(), spaced)], &[]);
        assert_eq!(r[1].1, format!("{} (b)", "z".repeat(59)));
        assert_titles_hold(&r);
    }

    #[test]
    fn resolve_titles_cleans_before_it_compares() {
        // Uncut, these differ only past the cut; cut, they are one title.
        let r = resolve_titles(
            &[("a".into(), "x".repeat(70)), ("b".into(), "x".repeat(71))],
            &[],
        );
        assert_eq!(r[0].1, "x".repeat(64));
        assert_eq!(r[1].1, format!("{} (b)", "x".repeat(60)));
        assert_titles_hold(&r);
        let r = resolve_titles(
            &[
                ("a".into(), "Foo\r\nBar".into()),
                ("b".into(), " Foo  Bar ".into()),
            ],
            &[],
        );
        assert_eq!(r[0].1, "Foo Bar");
        assert_eq!(r[1].1, "Foo Bar (b)");
        // An empty title is the key, as `Track::app` has it, and clashes as the key.
        let r = resolve_titles(
            &[
                ("a".into(), "".into()),
                ("b".into(), " \n".into()),
                ("c".into(), "a".into()),
            ],
            &[],
        );
        assert_eq!(r[0].1, "a");
        assert_eq!(r[1].1, "b");
        assert_eq!(r[2].1, "a (c)");
        assert_titles_hold(&r);
    }

    #[test]
    fn long_keys_never_push_the_title_out() {
        // A stem longer than the title limit is cut inside the suffix; two keys that
        // share that cut get a number.
        let k1 = format!("{}1", "k".repeat(100));
        let k2 = format!("{}2", "k".repeat(100));
        let wanted = [
            ("a".to_string(), "Player".to_string()),
            (k1, "Player".to_string()),
            (k2, "Player".to_string()),
        ];
        let r = resolve_titles(&wanted, &[]);
        assert_eq!(r[0].1, "Player");
        let stem = "k".repeat(SUFFIX_STEM_MAX_BYTES);
        assert_eq!(r[1].1, format!("Player ({stem})"));
        assert_eq!(r[2].1, format!("Player ({stem}) (2)"));
        assert_titles_hold(&r);

        let long = "x".repeat(64);
        let wanted: Vec<(String, String)> = (0..12)
            .map(|i| (format!("{}{i:02}", "k".repeat(100)), long.clone()))
            .collect();
        let r = resolve_titles(&wanted, &[]);
        assert_eq!(r[11].1.len(), 64);
        assert!(r[11].1.ends_with(&format!(" ({stem}) (11)")));
        assert_titles_hold(&r);
    }

    #[test]
    fn long_device_names_that_clash_get_a_number_that_fits() {
        for len in [64, 70] {
            let long = "d".repeat(len);
            let set = plan_with(true, false, false, &[&long, &long], &[], false);
            assert_eq!(
                names(&set),
                [
                    "Mix".to_string(),
                    "Game".to_string(),
                    "d".repeat(64),
                    format!("{} (2)", "d".repeat(60)),
                ]
            );
            // A third one, and an app that holds the title first.
            let apps = [want("app", &long, false, 1)];
            let mut base = TrackSet::default();
            base.insert(Track::mix());
            let plan = plan_slots(&base, &apps, &[long.clone(), long.clone()], false);
            assert_eq!(
                names(&plan.tracks),
                [
                    "Mix".to_string(),
                    "d".repeat(64),
                    format!("{} (2)", "d".repeat(60)),
                    format!("{} (3)", "d".repeat(60)),
                ]
            );
            assert!(plan.tracks.iter().all(|t| t.title.len() <= TITLE_MAX_BYTES));
        }
    }

    #[test]
    fn device_named_like_a_role_is_renamed_not_dropped() {
        let set = plan_with(true, false, false, &["Microphone", "Mix"], &[], false);
        assert_eq!(names(&set), ["Mix", "Game", "Microphone (2)", "Mix (2)"]);
    }

    #[test]
    fn slot_cap_is_six_with_mix_mic_and_copy() {
        let apps: Vec<AppTrackWant> = (0..5)
            .map(|i| want(&format!("app{i}"), &format!("App {i}"), false, i))
            .collect();
        let mut base = TrackSet::default();
        base.insert(Track::mix());
        base.insert(Track::mic());
        let plan = plan_slots(&base, &apps, &[], true);
        assert_eq!(plan.tracks.len(), 6);
        assert_eq!(
            plan.tracks
                .iter()
                .filter(|t| t.kind == TrackKind::App)
                .count(),
            3
        );
        // Newest three win; the others stay in track 1.
        assert_eq!(plan.no_slot, ["app1", "app0"]);
        assert_eq!(plan.tracks.iter().last().unwrap().kind, TrackKind::MixCopy);
    }

    #[test]
    fn slot_priority_game_discord_pinned_recent() {
        let mut apps = vec![
            want("recent", "Recent", false, 900),
            want("old", "Old", false, 10),
            want("pinned", "Pinned", true, 1),
            want("tie_b", "TieB", false, 500),
            want("tie_a", "TieA", false, 500),
            discord_want("discord"),
        ];
        // Game, Mix, Mic in base (3) + Discord (1) leaves two app slots.
        let set = plan_with(true, true, false, &[], &apps, false);
        assert_eq!(
            names(&set),
            ["Mix", "Game", "Pinned", "Recent", "Microphone", "Discord"]
        );
        // Without the pinned app: the two newest, ties by key.
        apps.retain(|w| w.key != "pinned" && w.key != "recent");
        let set = plan_with(true, true, false, &[], &apps, false);
        assert_eq!(
            names(&set),
            ["Mix", "Game", "TieA", "TieB", "Microphone", "Discord"]
        );
        let mut base = TrackSet::default();
        for t in [Track::mix(), Track::game(), Track::mic()] {
            base.insert(t);
        }
        let plan = plan_slots(&base, &apps, &[], false);
        assert_eq!(plan.no_slot, ["old"]);
    }

    #[test]
    fn device_sub_cap_applies_after_dedupe() {
        // The first two names clash with a role; the old order cut to two and then
        // dropped the clash, leaving one device.
        let set = plan_with(true, false, false, &["Game", "Chat", "Third"], &[], false);
        assert_eq!(names(&set), ["Mix", "Game", "Game (2)", "Chat"]);
        // Apps take slots before devices.
        let apps: Vec<AppTrackWant> = (0..4)
            .map(|i| want(&format!("a{i}"), &format!("A{i}"), false, i))
            .collect();
        let set = plan_with(true, false, false, &["Chat"], &apps, false);
        assert_eq!(names(&set), ["Mix", "Game", "A0", "A1", "A2", "A3"]);
    }

    #[test]
    fn discord_clients_share_one_track() {
        let apps = [
            discord_want("discord"),
            discord_want("discordcanary"),
            want("spotify", "Spotify", false, 1),
        ];
        let plan = plan_slots(&set_of(&[Track::mix(), Track::game()]), &apps, &[], false);
        assert_eq!(names(&plan.tracks), ["Mix", "Game", "Spotify", "Discord"]);
        assert!(plan.no_slot.is_empty());
        // Already in base (the Discord track switch): not added twice.
        let plan = plan_slots(
            &set_of(&[Track::mix(), Track::game(), Track::discord()]),
            &apps,
            &[],
            false,
        );
        assert_eq!(
            plan.tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Discord)
                .count(),
            1
        );
    }

    #[test]
    fn mix_copy_is_always_last() {
        let a = set_of(&[Track::mix(), Track::mix_copy(), Track::device("Spk")]);
        let b = set_of(&[Track::mix(), Track::device("Spk"), Track::mix_copy()]);
        for s in [&a, &b] {
            assert_eq!(names(s), ["Mix", "Spk", "Mix (copy)"]);
        }
        assert_eq!(
            names(&a.union(&set_of(&[Track::mix(), Track::device("Hs")]))),
            ["Mix", "Spk", "Hs", "Mix (copy)"]
        );
        let set = plan_with(true, false, false, &["Spk"], &[], true);
        assert_eq!(names(&set), ["Mix", "Game", "Spk", "Mix (copy)"]);
        let text = sidecar_text(&set, None);
        assert!(text.ends_with(",Mix (copy)"));
        assert_eq!(parse_sidecar(&text).unwrap().tracks, set);
    }

    #[test]
    fn mix_copy_read_back_from_file_names() {
        assert_eq!(Track::from_title("Mix (copy)").kind, TrackKind::MixCopy);
        let file = set_of(&[
            Track::mix(),
            Track::device("Speakers"),
            Track::from_title("Mix (copy)"),
        ]);
        let other = set_of(&[Track::mix(), Track::device("Headset")]);
        assert_eq!(
            names(&file.union(&other)),
            ["Mix", "Speakers", "Headset", "Mix (copy)"]
        );
        assert_eq!(
            names(&other.union(&file)),
            ["Mix", "Headset", "Speakers", "Mix (copy)"]
        );
    }

    #[test]
    fn app_track_read_back_as_device_keeps_its_place() {
        let sidecar = set_of(&[Track::mix(), Track::app("spotify", "Spotify"), Track::mic()]);
        let file = set_of(&[Track::mix(), Track::device("Spotify"), Track::mic()]);
        for u in [sidecar.union(&file), file.union(&sidecar)] {
            assert_eq!(names(&u), ["Mix", "Spotify", "Microphone"]);
            assert_eq!(u.iter().nth(1).unwrap().kind, TrackKind::App);
            assert_eq!(u.iter().nth(1).unwrap().app.as_deref(), Some("spotify"));
        }
    }

    #[test]
    fn plan_without_system_has_no_apps() {
        let apps = [want("spotify", "Spotify", true, 1)];
        let set = plan_with(false, true, false, &[], &apps, true);
        assert_eq!(names(&set), ["Mix"]);
    }
}
