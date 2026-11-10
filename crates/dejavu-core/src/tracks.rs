//! Track model and track planning (stage 4, tracks lane).

use crate::config::MAX_DEVICE_TRACKS;

/// What a track carries. The derive order is the canonical track order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TrackKind {
    Mix = 0,
    Game = 1,
    Mic = 2,
    Discord = 3,
    Device = 4,
}

/// Longest track title in bytes of UTF-8.
const TITLE_MAX_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Track {
    pub kind: TrackKind,
    pub title: String,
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

    fn known(kind: TrackKind, title: &str) -> Self {
        Self {
            kind,
            title: title.to_string(),
        }
    }

    /// A device track titled with its friendly name, cut to 64 bytes on a char
    /// boundary. An empty name becomes `Output`.
    pub fn device(name: &str) -> Self {
        let mut end = name.len().min(TITLE_MAX_BYTES);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let title = if end == 0 {
            "Output".to_string()
        } else {
            name[..end].to_string()
        };
        Self {
            kind: TrackKind::Device,
            title,
        }
    }

    /// The four known titles (trimmed, case-insensitive) map to their roles;
    /// anything else is a `Device` with that title.
    pub fn from_title(title: &str) -> Self {
        let t = title.trim();
        for known in [Self::mix(), Self::game(), Self::mic(), Self::discord()] {
            if known.title.eq_ignore_ascii_case(t) {
                return known;
            }
        }
        Self::device(t)
    }
}

/// Tracks in canonical order (kind, then insertion order among devices) with
/// no duplicate titles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackSet(Vec<Track>);

impl TrackSet {
    /// Adds a track; a track whose title is already present is ignored.
    pub fn insert(&mut self, track: Track) {
        if self.0.iter().any(|t| t.title == track.title) {
            return;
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

    /// Every track of both sets; devices keep the order they first appear in.
    pub fn union(&self, other: &TrackSet) -> TrackSet {
        let mut out = self.clone();
        for t in other.iter() {
            out.insert(t.clone());
        }
        out
    }
}

pub struct TrackInputs<'a> {
    pub system: bool,
    pub mic: bool,
    pub app_only_window: bool,
    pub discord_track: bool,
    /// Friendly names of the devices set to "Own track".
    pub device_tracks: &'a [String],
}

/// The tracks a segment should carry for these settings.
pub fn plan_tracks(i: &TrackInputs) -> TrackSet {
    let mut set = TrackSet::default();
    if !(i.system || i.mic) {
        return set;
    }
    set.insert(Track::mix());
    let devices: &[String] = if i.system {
        &i.device_tracks[..i.device_tracks.len().min(MAX_DEVICE_TRACKS)]
    } else {
        &[]
    };
    if i.system {
        // In app-only window mode the mix is the game unless something else
        // is mixed in next to it.
        let differs = !i.app_only_window || i.mic || i.discord_track || !devices.is_empty();
        if differs {
            set.insert(Track::game());
        }
    }
    if i.mic && i.system {
        set.insert(Track::mic());
    }
    if i.discord_track && i.system {
        set.insert(Track::discord());
    }
    for d in devices {
        set.insert(Track::device(d));
    }
    set
}

/// The `aud_<ts>.tracks` sidecar line: the titles in stream (`trak`) order, joined by
/// `,`, with `\` and `,` in a title escaped as `\\` and `\,`.
pub fn sidecar_text(set: &TrackSet) -> String {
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
    out
}

/// Reads a sidecar line back. Strict: `None` unless every title is non-empty and
/// distinct, the first is `Mix` and the titles are already in canonical order (so the
/// set's order is the stream order), with no dangling escape.
pub fn parse_sidecar(text: &str) -> Option<TrackSet> {
    let line = text.trim_end_matches(['\r', '\n']);
    let mut titles: Vec<String> = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => titles.last_mut()?.push(chars.next()?),
            ',' => titles.push(String::new()),
            c => titles.last_mut()?.push(c),
        }
    }
    let tracks: Vec<Track> = titles
        .iter()
        .map(|t| (!t.trim().is_empty()).then(|| Track::from_title(t)))
        .collect::<Option<_>>()?;
    if tracks.first() != Some(&Track::mix()) {
        return None;
    }
    let mut set = TrackSet::default();
    for t in &tracks {
        set.insert(t.clone());
    }
    (set.iter().eq(tracks.iter())).then_some(set)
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
        let text = sidecar_text(&s);
        assert_eq!(text, "Mix,Game,Discord,Chat\\, Sonar,A\\\\B");
        assert_eq!(parse_sidecar(&text), Some(s.clone()));
        assert_eq!(parse_sidecar(&format!("{text}\r\n")), Some(s));
        let plain = set_of(&[Track::mix(), Track::device("Chat (Sonar)")]);
        assert_eq!(sidecar_text(&plain), "Mix,Chat (Sonar)");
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
        let one = parse_sidecar("Mix").unwrap();
        assert_eq!(titles(&one), ["Mix"]);
    }

    #[test]
    fn device_named_like_a_role_is_dropped() {
        // Titles are unique; Task 7 renames such a clash with " (N)" at the writer.
        assert_eq!(
            plan(true, false, false, false, &["Game", "Chat"]),
            ["Mix", "Game", "Chat"]
        );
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
}
