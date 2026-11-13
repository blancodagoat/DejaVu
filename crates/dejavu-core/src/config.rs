//! config.json: load, parse, save. Port of `AppConfig.cs`.

use crate::hotkey::HotkeyBinding;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub const BUFFER_CHOICES: [u32; 5] = [5, 10, 15, 20, 25];
pub const DEFAULT_AUDIO_EXCLUDE: [&str; 4] = ["Discord", "DiscordCanary", "DiscordPTB", "Vesktop"];
/// The frame rates a game profile may ask for (the global `fps` clamp).
pub const PROFILE_FPS: RangeInclusive<u32> = 15..=360;
/// Output devices recorded on their own track, at most. With Mix, Game, Microphone and
/// Discord that is at most 6 audio tracks in a clip.
pub const MAX_DEVICE_TRACKS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Low,
    Medium,
    High,
    Other(i64),
}

impl Quality {
    /// Constant-quality target (1-100) for the encoder's quality rate-control mode.
    pub fn value(self) -> u32 {
        match self {
            Quality::Low => 50,
            Quality::Medium => 70,
            _ => 85,
        }
    }

    /// As `to_json` writes it, and as 1.x reads it back.
    fn file_text(self) -> String {
        match self {
            Quality::Low => "Low".into(),
            Quality::Medium => "Medium".into(),
            Quality::High => "High".into(),
            Quality::Other(n) => n.to_string(),
        }
    }
}

/// Whether a game profile records HDR: `Auto` follows the display and the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdrPref {
    #[default]
    Auto,
    On,
    Off,
}

impl HdrPref {
    fn file_text(self) -> &'static str {
        match self {
            HdrPref::Auto => "auto",
            HdrPref::On => "on",
            HdrPref::Off => "off",
        }
    }
}

/// One game's overrides. A `None` field follows the global setting. No display name:
/// the Games section shows the library's name for the id.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GameProfileCfg {
    pub fps: Option<u32>,
    pub quality: Option<Quality>,
    pub hdr: HdrPref,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub buffer_minutes: u32,
    pub quality: Quality,
    pub fps: u32,
    pub save_hotkey: HotkeyBinding,
    pub save_root: PathBuf,
    pub show_indicator: bool,
    /// "dot" or "icon".
    pub indicator_style: String,
    pub system_audio: bool,
    pub microphone: bool,
    /// "auto" or a GDI device name such as \\.\DISPLAY2 (or a window target).
    pub capture_target: String,
    /// "wgc" or "duplication".
    pub capture_backend: String,
    pub audio_exclude: Vec<String>,
    pub app_audio_only: bool,
    pub save_sound: bool,
    pub update_notify: bool,
    /// Endpoint IDs of output devices recorded on top of the default one (1.5, #11):
    /// virtual mixers such as SteelSeries Sonar or Elgato Wave Link put game and chat on
    /// separate outputs. Blank and repeated IDs (case-insensitive) are dropped on read.
    pub extra_audio_devices: Vec<String>,
    /// "Record Discord on its own track", the one Discord control. Discord never enters
    /// the track-1 mix either way (`mix_exclude`). A 1.x file without the key that put
    /// Discord in its clips starts with it on.
    pub discord_track: bool,
    /// Endpoint IDs of output devices recorded on their own track instead of in the mix
    /// (at most `MAX_DEVICE_TRACKS`). An ID here wins over the same ID in
    /// `extra_audio_devices` (`mixed_devices`).
    pub extra_audio_tracks: Vec<String>,
    /// Record HDR when both the display and the game are in HDR.
    pub record_hdr: bool,
    /// Per-game overrides keyed by game id (`library_store::game_id`, see `profile_key`).
    pub game_profiles: BTreeMap<String, GameProfileCfg>,
    /// The screenshot hotkey; `None` is off. Never the save hotkey.
    pub screenshot_hotkey: Option<HotkeyBinding>,
    /// Every key this version does not model (1.4's `clipCapGB`, keys from later
    /// versions), kept as read so a rewrite never drops them.
    pub other_keys: Map<String, Value>,
}

/// The keys `to_json` writes: 1.5's in its order, then 2.0's. Anything else in the file
/// is `other_keys`.
const KNOWN_KEYS: [&str; 21] = [
    "bufferMinutes",
    "quality",
    "fps",
    "saveHotkey",
    "saveRoot",
    "showIndicator",
    "indicatorStyle",
    "systemAudio",
    "microphone",
    "captureTarget",
    "captureBackend",
    "audioExclude",
    "appAudioOnly",
    "saveSound",
    "updateNotify",
    "extraAudioDevices",
    "discordTrack",
    "extraAudioTracks",
    "recordHdr",
    "gameProfiles",
    "screenshotHotkey",
];

/// What `screenshotHotkey` holds when the screenshot hotkey is off.
pub const HOTKEY_OFF: &str = "None";

impl Config {
    pub fn defaults(default_save_root: PathBuf) -> Config {
        Config {
            buffer_minutes: 5,
            quality: Quality::High,
            fps: 60,
            save_hotkey: HotkeyBinding::DEFAULT_SAVE,
            save_root: default_save_root,
            show_indicator: true,
            indicator_style: "dot".into(),
            system_audio: true,
            microphone: false,
            capture_target: "auto".into(),
            capture_backend: "wgc".into(),
            audio_exclude: DEFAULT_AUDIO_EXCLUDE
                .iter()
                .map(|s| s.to_string())
                .collect(),
            app_audio_only: true,
            save_sound: true,
            update_notify: false,
            extra_audio_devices: Vec::new(),
            discord_track: false,
            extra_audio_tracks: Vec::new(),
            record_hdr: true,
            game_profiles: BTreeMap::new(),
            screenshot_hotkey: Some(HotkeyBinding::DEFAULT_SCREENSHOT),
            other_keys: Map::new(),
        }
    }

    /// Constant-quality target (1-100) for the encoder's quality rate-control mode.
    pub fn quality_value(&self) -> u32 {
        self.quality.value()
    }
}

/// The Discord clients, always `DEFAULT_AUDIO_EXCLUDE`. Never derived from
/// `audio_exclude`, which is a general list in 1.x (it may hold `["Spotify"]`).
pub fn discord_names() -> Vec<String> {
    DEFAULT_AUDIO_EXCLUDE
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// A process name without `.exe`, the form the exclude lists use.
fn stem(name: &str) -> &str {
    let name = name.trim();
    match name
        .len()
        .checked_sub(4)
        .and_then(|i| name.get(i..).map(|e| (i, e)))
    {
        Some((i, ext)) if ext.eq_ignore_ascii_case(".exe") => &name[..i],
        _ => name,
    }
}

/// Whether `name` is one of the Discord clients (any case, a trailing `.exe` ignored).
pub fn is_discord_name(name: &str) -> bool {
    let name = stem(name);
    DEFAULT_AUDIO_EXCLUDE
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name))
}

/// The non-Discord entries of `audio_exclude`, blanks and repeats dropped, first
/// spelling kept. A repeat is the same trimmed name in any case: `Spotify.exe` and
/// `Spotify` both stay, because the process matcher compares names exactly and only
/// the second one matches, as in 1.x.
pub fn custom_excludes(c: &Config) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in &c.audio_exclude {
        if stem(name).is_empty() || is_discord_name(name) {
            continue;
        }
        if !out
            .iter()
            .any(|o| o.trim().eq_ignore_ascii_case(name.trim()))
        {
            out.push(name.clone());
        }
    }
    out
}

/// The names the track-1 mix keeps out: the Discord clients first, then the custom names.
/// Never empty and independent of `discord_track`, so Discord never reaches the mix.
/// Process loopback excludes one tree, the first listed name that runs: a running
/// Discord always wins over a custom app.
pub fn mix_exclude(c: &Config) -> Vec<String> {
    let mut out = discord_names();
    out.extend(custom_excludes(c));
    out
}

/// The names the Game track and a game profile may never target: every Discord client
/// and every `audio_exclude` entry.
pub fn game_excluded(c: &Config) -> Vec<String> {
    mix_exclude(c)
}

/// `extra_audio_devices` minus the devices on their own track (`extra_audio_tracks`,
/// IDs compared case-insensitively): the extra devices the mix opens.
pub fn mixed_devices(c: &Config) -> Vec<String> {
    c.extra_audio_devices
        .iter()
        .filter(|d| {
            !c.extra_audio_tracks
                .iter()
                .any(|t| t.eq_ignore_ascii_case(d))
        })
        .cloned()
        .collect()
}

/// A game id as `library_store::game_id(naming::sanitise(..), exe)` makes it: the part
/// before the first `|` sanitised, the exe path after it lowercased.
pub fn profile_key(id: &str) -> String {
    let id = id.trim();
    let (key, exe) = match id.split_once('|') {
        Some((k, e)) => (k, Some(e)),
        None => (id, None),
    };
    crate::library_store::game_id(&crate::naming::sanitise(Some(key)), exe)
}

/// 30 and 60 always; higher steps only up to what an attached display can show
/// (1 Hz tolerance for panels reporting 59/143).
pub fn build_fps_choices(max_refresh: u32) -> Vec<u32> {
    [30, 60, 90, 120, 144, 165, 240]
        .into_iter()
        .filter(|&f| f <= 60 || f <= max_refresh + 1)
        .collect()
}

/// .NET `Path.IsPathFullyQualified` on Windows.
pub fn is_fully_qualified(p: &str) -> bool {
    let b = p.as_bytes();
    let sep = |c: u8| c == b'\\' || c == b'/';
    if b.len() < 2 {
        return false;
    }
    if sep(b[0]) {
        return b[1] == b'?' || sep(b[1]);
    }
    b.len() >= 3 && b[1] == b':' && sep(b[2]) && b[0].is_ascii_alphabetic()
}

/// .NET `Enum.TryParse<Quality>(s, ignoreCase: true)`: comma-separated names or integers, OR-ed.
fn parse_quality(s: &str) -> Option<Quality> {
    let mut n: i32 = 0;
    for part in s.split(',').map(str::trim) {
        n |= match part.to_ascii_lowercase().as_str() {
            "low" => 0,
            "medium" => 1,
            "high" => 2,
            _ => part.parse::<i32>().ok()?,
        };
    }
    Some(match n {
        0 => Quality::Low,
        1 => Quality::Medium,
        2 => Quality::High,
        n => Quality::Other(n.into()),
    })
}

type Mismatch = ();

/// A present, non-null value of the wrong type fails the whole file, as STJ did.
struct Keys<'a>(&'a Map<String, Value>);

impl Keys<'_> {
    fn get(&self, k: &str) -> Option<&Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }
    fn int(&self, k: &str) -> Result<Option<i32>, Mismatch> {
        self.get(k)
            .map(|v| v.as_i64().and_then(|n| i32::try_from(n).ok()).ok_or(()))
            .transpose()
    }
    fn str(&self, k: &str) -> Result<Option<&str>, Mismatch> {
        self.get(k).map(|v| v.as_str().ok_or(())).transpose()
    }
    fn bool(&self, k: &str) -> Result<Option<bool>, Mismatch> {
        self.get(k).map(|v| v.as_bool().ok_or(())).transpose()
    }
    fn strings(&self, k: &str) -> Result<Option<Vec<String>>, Mismatch> {
        self.get(k)
            .map(|v| {
                v.as_array()
                    .ok_or(())?
                    .iter()
                    .map(|e| e.as_str().map(str::to_string).ok_or(()))
                    .collect()
            })
            .transpose()
    }
    /// 1.5's `string[]?`: null elements are allowed (and dropped later), any other
    /// non-string element fails the file.
    fn nullable_strings(&self, k: &str) -> Result<Option<Vec<String>>, Mismatch> {
        self.get(k)
            .map(|v| {
                v.as_array()
                    .ok_or(())?
                    .iter()
                    .filter(|e| !e.is_null())
                    .map(|e| e.as_str().map(str::to_string).ok_or(()))
                    .collect()
            })
            .transpose()
    }
    /// 2.0's keys are lenient: a wrong type is logged and read as missing, never a
    /// whole-file failure (a 1.x build does not know them, so they must not cost the
    /// user's 1.x settings).
    fn lenient<'s, T>(&'s self, k: &str, read: impl FnOnce(&'s Value) -> Option<T>) -> Option<T> {
        let v = self.get(k)?;
        let got = read(v);
        if got.is_none() {
            crate::log::write(&format!("config: ignoring {k} (wrong type)"));
        }
        got
    }
    fn bool_lenient(&self, k: &str) -> Option<bool> {
        self.lenient(k, Value::as_bool)
    }
    /// Null elements are dropped; any other non-string element ignores the whole key.
    fn strings_lenient(&self, k: &str) -> Option<Vec<String>> {
        self.lenient(k, |v| {
            v.as_array()?
                .iter()
                .filter(|e| !e.is_null())
                .map(|e| e.as_str().map(str::to_string))
                .collect()
        })
    }
}

/// One `gameProfiles` entry, or `None` when it is not an object. Each field that does
/// not parse is left at its default; an unknown field is ignored.
fn parse_profile(v: &Value) -> Option<GameProfileCfg> {
    let o = v.as_object()?;
    let field = |k: &str| o.get(k).filter(|v| !v.is_null());
    let fps = field("fps").and_then(Value::as_i64).map(|f| {
        f.clamp(
            i64::from(*PROFILE_FPS.start()),
            i64::from(*PROFILE_FPS.end()),
        ) as u32
    });
    let quality = field("quality")
        .and_then(Value::as_str)
        .and_then(parse_quality);
    let hdr = match field("hdr")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("on") => HdrPref::On,
        Some("off") => HdrPref::Off,
        _ => HdrPref::Auto,
    };
    Some(GameProfileCfg { fps, quality, hdr })
}

/// `gameProfiles`: an object of objects keyed by game id. A non-object value is ignored
/// and an entry that is not an object is skipped, each logged; neither resets the file.
/// Two keys that normalise to one id keep the later one, logged.
fn parse_profiles(k: &Keys) -> BTreeMap<String, GameProfileCfg> {
    let Some(map) = k.lenient("gameProfiles", Value::as_object) else {
        return BTreeMap::new();
    };
    let (out, notes) = parse_profile_map(map);
    for n in &notes {
        crate::log::write(n);
    }
    out
}

/// The profiles in a `gameProfiles` object and the log lines its load writes.
fn parse_profile_map(
    map: &serde_json::Map<String, Value>,
) -> (BTreeMap<String, GameProfileCfg>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut raw: BTreeMap<String, &str> = BTreeMap::new();
    let mut notes = Vec::new();
    let mut skipped: Vec<&str> = Vec::new();
    for (id, v) in map {
        match parse_profile(v) {
            Some(p) => {
                let key = profile_key(id);
                if let Some(old) = raw.insert(key.clone(), id) {
                    notes.push(format!(
                        "config: gameProfiles {old} and {id} are one game; keeping {id}"
                    ));
                }
                out.insert(key, p);
            }
            None => skipped.push(id),
        }
    }
    if !skipped.is_empty() {
        notes.push(format!(
            "config: ignoring gameProfiles entries that are not objects: {}",
            skipped.join(", ")
        ));
    }
    (out, notes)
}

/// 1.5's clean-up of a hand-edited device list: blanks dropped, and repeats dropped
/// comparing case-insensitively (endpoint IDs are), first spelling kept.
pub fn clean_device_ids(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if !id.trim().is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&id)) {
            out.push(id);
        }
    }
    out
}

/// Returns the config and whether the file must be rewritten. Rewrite ONLY to fill in
/// missing keys: an out-of-range value is clamped in memory but stays on disk untouched.
pub fn parse(
    json: &str,
    expand: &dyn Fn(&str) -> String,
    default_save_root: &Path,
) -> (Config, bool) {
    let defaults = || Config::defaults(default_save_root.to_path_buf());
    match serde_json::from_str::<Value>(json) {
        Ok(Value::Object(o)) => {
            parse_object(&Keys(&o), expand, defaults()).unwrap_or_else(|()| (defaults(), true))
        }
        _ => (defaults(), true),
    }
}

fn parse_object(
    k: &Keys,
    expand: &dyn Fn(&str) -> String,
    mut c: Config,
) -> Result<(Config, bool), Mismatch> {
    let minutes = k.int("bufferMinutes")?;
    let quality = k.str("quality")?;
    let fps = k.int("fps")?;
    let hotkey = k.str("saveHotkey")?;
    let root = k.str("saveRoot")?;
    let show_indicator = k.bool("showIndicator")?;
    let indicator_style = k.str("indicatorStyle")?;
    let system_audio = k.bool("systemAudio")?;
    let microphone = k.bool("microphone")?;
    k.int("clipCapGB")?; // read and ignored (no clip folder cap in 2.0)
    let capture_target = k.str("captureTarget")?;
    let capture_backend = k.str("captureBackend")?;
    let audio_exclude = k.strings("audioExclude")?;
    let app_audio_only = k.bool("appAudioOnly")?;
    let save_sound = k.bool("saveSound")?;
    let update_notify = k.bool("updateNotify")?;
    let extra_devices = k.nullable_strings("extraAudioDevices")?;

    if let Some(m) = minutes {
        c.buffer_minutes = m.clamp(1, 60) as u32;
    }
    if let Some(q) = quality.and_then(parse_quality) {
        c.quality = q;
    }
    // Not validated against the fps choices: a monitor asleep at logon must not cost the setting.
    if let Some(f) = fps {
        c.fps = f.clamp(15, 360) as u32;
    }
    if let Some(h) = hotkey.and_then(HotkeyBinding::parse) {
        c.save_hotkey = h;
    }
    // Users hand-edit this: expand %VARS%, and refuse relative paths (System32 under autostart).
    if let Some(r) = root.filter(|r| !r.trim().is_empty()) {
        let r = expand(r);
        if is_fully_qualified(&r) {
            c.save_root = PathBuf::from(r);
        }
    }
    c.show_indicator = show_indicator.unwrap_or(true);
    c.indicator_style = match indicator_style {
        Some(s @ ("dot" | "icon")) => s.into(),
        _ => "dot".into(),
    };
    c.system_audio = system_audio.unwrap_or(true);
    c.microphone = microphone.unwrap_or(false);
    c.capture_target = match capture_target {
        Some(t) if !t.trim().is_empty() => t.into(),
        _ => "auto".into(),
    };
    c.capture_backend = if capture_backend == Some("duplication") {
        "duplication"
    } else {
        "wgc"
    }
    .into();
    if let Some(a) = &audio_exclude {
        c.audio_exclude = a.clone();
    }
    c.app_audio_only = app_audio_only.unwrap_or(true);
    c.save_sound = save_sound.unwrap_or(true);
    c.update_notify = update_notify.unwrap_or(false);
    // Optional, as in 1.5: a config without it loads exactly as it is, no rewrite.
    c.extra_audio_devices = clean_device_ids(extra_devices.unwrap_or_default());

    // 2.0's keys: a missing or wrong-typed one is its default and never a rewrite, so a
    // 1.x file stays byte-identical until the user changes a setting.
    c.discord_track = match k.bool_lenient("discordTrack") {
        Some(v) => v,
        None => {
            // 1.x put Discord in clips when its exclude list named no Discord client
            // (its "Keep Discord out" off wrote []). Keep recording it, on its own track.
            // 1.x matched each name exactly (any case) against process names without
            // `.exe`, so "Discord.exe" or " Discord" never kept Discord out.
            let recorded = !c.audio_exclude.iter().any(|n| {
                DEFAULT_AUDIO_EXCLUDE
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(n))
            });
            if recorded {
                crate::log::write(
                    "config: Discord was recorded in 1.x clips; recording it on its own track",
                );
            }
            recorded
        }
    };
    let mut tracks = clean_device_ids(k.strings_lenient("extraAudioTracks").unwrap_or_default());
    if tracks.len() > MAX_DEVICE_TRACKS {
        crate::log::write(&format!(
            "config: keeping the first {MAX_DEVICE_TRACKS} of {} extraAudioTracks",
            tracks.len()
        ));
        tracks.truncate(MAX_DEVICE_TRACKS);
    }
    c.extra_audio_tracks = tracks;
    c.record_hdr = k.bool_lenient("recordHdr").unwrap_or(true);
    c.game_profiles = parse_profiles(k);
    c.screenshot_hotkey = parse_screenshot_hotkey(k.get("screenshotHotkey"), c.save_hotkey);

    c.other_keys =
        k.0.iter()
            .filter(|(key, _)| !KNOWN_KEYS.contains(&key.as_str()))
            .map(|(key, v)| (key.clone(), v.clone()))
            .collect();

    let rewrite = minutes.is_none()
        || quality.is_none()
        || fps.is_none()
        || hotkey.is_none()
        || root.is_none()
        || show_indicator.is_none()
        || indicator_style.is_none()
        || system_audio.is_none()
        || microphone.is_none()
        || capture_target.is_none()
        || capture_backend.is_none()
        || audio_exclude.is_none()
        || app_audio_only.is_none()
        || save_sound.is_none()
        || update_notify.is_none();
    Ok((c, rewrite))
}

/// `screenshotHotkey`: a binding, or `"None"` (any case) for off. Missing, wrong-typed
/// or unparsable is the default; one equal to the save hotkey is off, so the save
/// hotkey always wins.
fn parse_screenshot_hotkey(v: Option<&Value>, save: HotkeyBinding) -> Option<HotkeyBinding> {
    let picked = match v.and_then(Value::as_str) {
        Some(s) if s.trim().eq_ignore_ascii_case(HOTKEY_OFF) => None,
        Some(s) => Some(HotkeyBinding::parse(s).unwrap_or(HotkeyBinding::DEFAULT_SCREENSHOT)),
        None => Some(HotkeyBinding::DEFAULT_SCREENSHOT),
    };
    if picked == Some(save) {
        crate::log::write(&format!(
            "config: screenshotHotkey {save} is the save hotkey; screenshots are off"
        ));
        return None;
    }
    picked
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigFile<'a> {
    buffer_minutes: u32,
    quality: String,
    fps: u32,
    save_hotkey: String,
    save_root: String,
    show_indicator: bool,
    indicator_style: &'a str,
    system_audio: bool,
    microphone: bool,
    capture_target: &'a str,
    capture_backend: &'a str,
    audio_exclude: &'a [String],
    app_audio_only: bool,
    save_sound: bool,
    update_notify: bool,
    extra_audio_devices: &'a [String],
    discord_track: bool,
    extra_audio_tracks: &'a [String],
    record_hdr: bool,
    game_profiles: BTreeMap<&'a str, ProfileFile>,
    screenshot_hotkey: String,
    #[serde(flatten)]
    other: Map<String, Value>,
}

#[derive(serde::Serialize)]
struct ProfileFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<String>,
    hdr: &'static str,
}

pub fn to_json(c: &Config) -> String {
    let file = ConfigFile {
        buffer_minutes: c.buffer_minutes,
        quality: c.quality.file_text(),
        fps: c.fps,
        save_hotkey: c.save_hotkey.to_string(),
        save_root: c.save_root.to_string_lossy().into_owned(),
        show_indicator: c.show_indicator,
        indicator_style: &c.indicator_style,
        system_audio: c.system_audio,
        microphone: c.microphone,
        capture_target: &c.capture_target,
        capture_backend: &c.capture_backend,
        audio_exclude: &c.audio_exclude,
        app_audio_only: c.app_audio_only,
        save_sound: c.save_sound,
        update_notify: c.update_notify,
        extra_audio_devices: &c.extra_audio_devices,
        discord_track: c.discord_track,
        extra_audio_tracks: &c.extra_audio_tracks,
        record_hdr: c.record_hdr,
        game_profiles: c
            .game_profiles
            .iter()
            .map(|(id, p)| {
                let file = ProfileFile {
                    fps: p.fps,
                    quality: p.quality.map(Quality::file_text),
                    hdr: p.hdr.file_text(),
                };
                (id.as_str(), file)
            })
            .collect(),
        screenshot_hotkey: c
            .screenshot_hotkey
            .map_or_else(|| HOTKEY_OFF.to_string(), |b| b.to_string()),
        // Never a known key twice, whatever a caller put in the stash.
        other: c
            .other_keys
            .iter()
            .filter(|(key, _)| !KNOWN_KEYS.contains(&key.as_str()))
            .map(|(key, v)| (key.clone(), v.clone()))
            .collect(),
    };
    serde_json::to_string_pretty(&file).expect("plain struct serialises")
}

/// Decodes as .NET `File.ReadAllText`: UTF-8 BOM stripped, UTF-16 LE/BE by BOM, else UTF-8.
fn decode(b: &[u8]) -> String {
    let utf16 = |rest: &[u8], f: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest
            .chunks(2)
            .map(|c| f([c[0], *c.get(1).unwrap_or(&0)]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match b {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Never fails. A missing or malformed file collapses to defaults and is rewritten. An
/// existing file that cannot be read (sharing violation, access denied) also gives defaults
/// but is left alone: 1.4 rewrote it, losing the user's settings over a transient error.
/// Returns the config and whether this is the first run (no file existed).
pub fn load(
    path: &Path,
    expand: &dyn Fn(&str) -> String,
    default_save_root: &Path,
) -> (Config, bool) {
    try_load(path, expand, default_save_root)
        .unwrap_or_else(|_| (Config::defaults(default_save_root.to_path_buf()), false))
}

/// `load`, except that an existing file that cannot be read is an error rather than
/// defaults, so a caller can tell the user's settings from stand-ins. Nothing is
/// written in that case.
pub fn try_load(
    path: &Path,
    expand: &dyn Fn(&str) -> String,
    default_save_root: &Path,
) -> std::io::Result<(Config, bool)> {
    let first_run = !path.exists();
    let defaults = || Config::defaults(default_save_root.to_path_buf());
    let (config, rewrite) = if first_run {
        (defaults(), true)
    } else {
        match fs::read(path) {
            Ok(bytes) => parse(&decode(&bytes), expand, default_save_root),
            // Deleted between the exists check and the read: nothing to lose.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (defaults(), true),
            Err(e) => return Err(e),
        }
    };
    if rewrite {
        save(&config, path);
    }
    Ok((config, first_run))
}

/// Write-then-rename so a power cut mid-write cannot truncate the file. Errors are swallowed.
pub fn save(c: &Config, path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    if fs::write(&temp, to_json(c)).is_ok() {
        let _ = fs::rename(&temp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;

    const FULL: &str = r#"{"bufferMinutes":5,"quality":"High","fps":60,"saveHotkey":"Alt\u002BF10","saveRoot":"C:\\V","showIndicator":true,"indicatorStyle":"dot","systemAudio":true,"microphone":false,"clipCapGB":10,"captureTarget":"auto","captureBackend":"wgc","audioExclude":["Discord"],"appAudioOnly":true,"saveSound":true,"updateNotify":false}"#;

    fn root() -> PathBuf {
        PathBuf::from(r"C:\Default\DejaVu")
    }
    fn no_expand(s: &str) -> String {
        s.to_string()
    }
    fn p(json: &str) -> (Config, bool) {
        parse(json, &no_expand, &root())
    }
    fn edit(f: impl FnOnce(&mut serde_json::Map<String, Value>)) -> String {
        let mut v: Value = serde_json::from_str(FULL).unwrap();
        f(v.as_object_mut().unwrap());
        v.to_string()
    }
    fn set(key: &str, val: Value) -> String {
        edit(|o| {
            o.insert(key.into(), val);
        })
    }
    fn remove(key: &str) -> String {
        edit(|o| {
            o.remove(key);
        })
    }

    #[test]
    fn full_file_no_rewrite() {
        let (c, r) = p(FULL);
        assert!(!r);
        assert_eq!(c.save_hotkey, HotkeyBinding::DEFAULT_SAVE);
        assert_eq!(c.save_root, PathBuf::from(r"C:\V"));
        assert_eq!(c.audio_exclude, vec!["Discord".to_string()]);
    }

    #[test]
    fn clamps_without_rewrite() {
        for (k, v, want) in [
            ("bufferMinutes", 0, 1),
            ("bufferMinutes", 99, 60),
            ("fps", 10, 15),
            ("fps", 500, 360),
        ] {
            let (c, r) = p(&set(k, json!(v)));
            assert!(!r, "{k}={v}");
            assert_eq!(if k == "fps" { c.fps } else { c.buffer_minutes }, want);
        }
    }

    #[test]
    fn missing_or_null_rewrites() {
        for k in [
            "showIndicator",
            "indicatorStyle",
            "systemAudio",
            "microphone",
            "captureTarget",
            "captureBackend",
            "audioExclude",
            "appAudioOnly",
            "saveSound",
            "updateNotify",
            "bufferMinutes",
            "fps",
            "quality",
            "saveHotkey",
            "saveRoot",
        ] {
            assert!(p(&remove(k)).1, "missing {k}");
            assert!(p(&set(k, Value::Null)).1, "null {k}");
        }
        assert!(!p(&remove("clipCapGB")).1);
        assert!(p(r#"{"BufferMinutes":5}"#).1);
    }

    #[test]
    fn failures_give_defaults() {
        let d = Config::defaults(root());
        for bad in [
            "{",
            "{\"fps\":\"60\"}",
            "{\"fps\":60.5}",
            "[1]",
            "{\"fps\":60,}",
            "// c\n{}",
            "null",
            "{\"fps\":3000000000}",
            "{\"audioExclude\":[1]}",
            "{\"saveSound\":\"yes\"}",
        ] {
            let (c, r) = p(bad);
            assert!(r, "{bad}");
            assert_eq!(c, d, "{bad}");
        }
    }

    #[test]
    fn quality_enum_parse() {
        for (s, q) in [
            ("medium", Quality::Medium),
            (" HIGH ", Quality::High),
            ("0", Quality::Low),
            ("7", Quality::Other(7)),
            ("Low, High", Quality::High),
        ] {
            let (c, r) = p(&set("quality", json!(s)));
            assert_eq!(c.quality, q, "{s}");
            assert!(!r);
        }
        let (c, r) = p(&set("quality", json!("nope")));
        assert_eq!(c.quality, Quality::High);
        assert!(!r);
        let mut c = Config::defaults(root());
        c.quality = Quality::Other(7);
        assert_eq!(c.quality_value(), 85);
        assert!(to_json(&c).contains(r#""quality": "7""#));
        c.quality = Quality::Low;
        assert_eq!(c.quality_value(), 50);
        c.quality = Quality::Medium;
        assert_eq!(c.quality_value(), 70);
    }

    #[test]
    fn string_fields() {
        assert_eq!(
            p(&set("indicatorStyle", json!("Icon"))).0.indicator_style,
            "dot"
        );
        assert_eq!(
            p(&set("indicatorStyle", json!("icon"))).0.indicator_style,
            "icon"
        );
        assert_eq!(
            p(&set("captureBackend", json!("Duplication")))
                .0
                .capture_backend,
            "wgc"
        );
        assert_eq!(
            p(&set("captureBackend", json!("duplication")))
                .0
                .capture_backend,
            "duplication"
        );
        assert_eq!(
            p(&set("captureTarget", json!("  "))).0.capture_target,
            "auto"
        );
        assert_eq!(
            p(&set("captureTarget", json!(r"\\.\DISPLAY2")))
                .0
                .capture_target,
            r"\\.\DISPLAY2"
        );
        assert!(
            p(&set("audioExclude", json!([])))
                .0
                .audio_exclude
                .is_empty()
        );
        let (c, r) = p(&set("saveHotkey", json!("Ctrl+Bogus")));
        assert_eq!((c.save_hotkey, r), (HotkeyBinding::DEFAULT_SAVE, false));
    }

    #[test]
    fn save_root_rules() {
        let expand = |s: &str| s.replace("%X%", r"C:\Users\a");
        let (c, r) = parse(&set("saveRoot", json!(r"%X%\clips")), &expand, &root());
        assert_eq!(
            (c.save_root, r),
            (PathBuf::from(r"C:\Users\a\clips"), false)
        );
        for bad in ["C:x", r"\x", "rel", "  ", ""] {
            let (c, r) = p(&set("saveRoot", json!(bad)));
            assert_eq!((c.save_root, r), (root(), false), "{bad}");
        }
        for ok in [r"C:\x", "d:/x", r"\\server\share", r"\\?\C:\x"] {
            assert!(is_fully_qualified(ok), "{ok}");
        }
        for no in ["C:x", r"\x", "x", "C:", "1:\\x", ""] {
            assert!(!is_fully_qualified(no), "{no}");
        }
    }

    #[test]
    fn json_round_trip_and_order() {
        let d = Config::defaults(root());
        let j = to_json(&d);
        let keys = [
            "bufferMinutes",
            "quality",
            "fps",
            "saveHotkey",
            "saveRoot",
            "showIndicator",
            "indicatorStyle",
            "systemAudio",
            "microphone",
            "captureTarget",
            "captureBackend",
            "audioExclude",
            "appAudioOnly",
            "saveSound",
            "updateNotify",
            "extraAudioDevices",
        ];
        let pos: Vec<usize> = keys
            .iter()
            .map(|k| j.find(&format!("\"{k}\":")).unwrap())
            .collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]), "{j}");
        assert!(j.starts_with("{\n  \"bufferMinutes\": 5,"));
        assert_eq!(p(&j), (d, false));
        let mut c = Config::defaults(PathBuf::from(r"D:\Vidéos Ω\DejaVu"));
        c.fps = 144;
        c.quality = Quality::Low;
        c.microphone = true;
        c.audio_exclude = vec![];
        assert_eq!(p(&to_json(&c)), (c, false));
    }

    #[test]
    fn fps_choices() {
        assert_eq!(build_fps_choices(60), [30, 60]);
        assert_eq!(build_fps_choices(59), [30, 60]);
        assert_eq!(build_fps_choices(0), [30, 60]);
        assert_eq!(build_fps_choices(143), [30, 60, 90, 120, 144]);
        assert_eq!(build_fps_choices(165), [30, 60, 90, 120, 144, 165]);
        assert_eq!(build_fps_choices(239), [30, 60, 90, 120, 144, 165, 240]);
    }

    fn temp_dir(name: &str) -> crate::testdir::TestDir {
        crate::testdir::TestDir::adopt(
            std::env::temp_dir().join(format!("dejavu-config-{name}-{}", std::process::id())),
        )
    }

    #[test]
    fn load_first_run_then_existing() {
        let d = temp_dir("first");
        let path = d.join("sub").join("config.json");
        let (c, first) = load(&path, &no_expand, &root());
        assert!(first);
        assert_eq!(c, Config::defaults(root()));
        assert!(path.exists());
        assert!(!d.join("sub").join("config.json.tmp").exists());
        let (_, first) = load(&path, &no_expand, &root());
        assert!(!first);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn load_bom_files_not_rewritten() {
        let d = temp_dir("bom");
        fs::create_dir_all(&d).unwrap();
        let path = d.join("config.json");
        let mut c = Config::defaults(root());
        c.fps = 90;
        let j = to_json(&c);
        let utf8: Vec<u8> = [&[0xEF, 0xBB, 0xBF][..], j.as_bytes()].concat();
        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(j.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain(j.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        for bytes in [utf8, le, be] {
            fs::write(&path, &bytes).unwrap();
            let (got, first) = load(&path, &no_expand, &root());
            assert!(!first);
            assert_eq!(got.fps, 90);
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::write(&path, b"{").unwrap();
        let (got, _) = load(&path, &no_expand, &root());
        assert_eq!(got, Config::defaults(root()));
        assert_eq!(fs::read_to_string(&path).unwrap(), to_json(&got));
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn load_read_error_keeps_existing_file() {
        let d = temp_dir("locked");
        fs::create_dir_all(&d).unwrap();
        let path = d.join("config.json");
        let tmp = d.join("config.json.tmp");
        let mut c = Config::defaults(root());
        c.fps = 144;
        let bytes = to_json(&c).into_bytes();
        fs::write(&path, &bytes).unwrap();
        {
            // Share mode 0: the read fails with a sharing violation, as when another
            // process holds the file open exclusively.
            use std::os::windows::fs::OpenOptionsExt;
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            let (got, first) = load(&path, &no_expand, &root());
            assert!(!first);
            assert_eq!(got, Config::defaults(root()));
            assert!(!tmp.exists(), "a read error must not start a rewrite");
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn try_load_reports_a_read_error_instead_of_defaults() {
        let d = temp_dir("try");
        fs::create_dir_all(&d).unwrap();
        let path = d.join("config.json");
        let mut c = Config::defaults(root());
        c.fps = 144;
        let bytes = to_json(&c).into_bytes();
        fs::write(&path, &bytes).unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            assert!(try_load(&path, &no_expand, &root()).is_err());
            assert!(!d.join("config.json.tmp").exists());
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let (got, first) = try_load(&path, &no_expand, &root()).unwrap();
        assert!(!first);
        assert_eq!(got.fps, 144);
        // A missing file is a first run, not an error.
        let fresh = d.join("new").join("config.json");
        let (got, first) = try_load(&fresh, &no_expand, &root()).unwrap();
        assert!(first);
        assert_eq!(got, Config::defaults(root()));
        assert!(fresh.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn load_unreadable_path_not_rewritten() {
        // A directory where the file should be: exists, but cannot be read.
        let d = temp_dir("dir");
        let path = d.join("config.json");
        fs::create_dir_all(&path).unwrap();
        let (got, first) = load(&path, &no_expand, &root());
        assert!(!first);
        assert_eq!(got, Config::defaults(root()));
        assert!(!d.join("config.json.tmp").exists());
        assert!(path.is_dir());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extra_audio_devices_read_deduped_and_written() {
        // As 1.5 writes it: a list of endpoint IDs.
        let ids = json!([
            "{0.0.0.00000000}.{aaaa}",
            "",
            "  ",
            null,
            "{0.0.0.00000000}.{AAAA}",
            "{0.0.0.00000000}.{bbbb}"
        ]);
        let (c, r) = p(&set("extraAudioDevices", ids));
        assert!(!r, "the key never forces a rewrite");
        assert_eq!(
            c.extra_audio_devices,
            ["{0.0.0.00000000}.{aaaa}", "{0.0.0.00000000}.{bbbb}"]
        );
        let j = to_json(&c);
        let v: Value = serde_json::from_str(&j).unwrap();
        assert_eq!(
            v["extraAudioDevices"],
            json!(["{0.0.0.00000000}.{aaaa}", "{0.0.0.00000000}.{bbbb}"])
        );
        assert_eq!(p(&j), (c, false));
    }

    #[test]
    fn extra_audio_devices_optional_and_strict_on_type() {
        // A 1.4 config has no such key: it loads as is, with an empty list.
        let (c, r) = p(FULL);
        assert!(!r);
        assert!(c.extra_audio_devices.is_empty());
        // 1.5 always writes it, even empty.
        assert!(to_json(&c).contains("\"extraAudioDevices\": []"));
        let (c, r) = p(&set("extraAudioDevices", Value::Null));
        assert!(!r);
        assert!(c.extra_audio_devices.is_empty());
        // A wrong type fails the whole file, as 1.5's deserializer does.
        for bad in [json!("x"), json!([1]), json!({})] {
            assert_eq!(
                p(&set("extraAudioDevices", bad.clone())),
                (Config::defaults(root()), true),
                "{bad}"
            );
        }
    }

    #[test]
    fn unknown_and_ignored_keys_survive_a_rewrite() {
        // clipCapGB is a key 1.4 and 1.5 write and 2.0 ignores; futureKey stands for a
        // key from a later version. Both must survive 2.0 rewriting the file.
        let json = edit(|o| {
            o.insert("futureKey".into(), json!({"a": [1, 2]}));
            o.remove("updateNotify"); // forces the rewrite
        });
        let (c, r) = p(&json);
        assert!(r);
        let v: Value = serde_json::from_str(&to_json(&c)).unwrap();
        assert_eq!(v["clipCapGB"], json!(10));
        assert_eq!(v["futureKey"], json!({"a": [1, 2]}));
        assert_eq!(v["updateNotify"], json!(false));
        // Known keys are never written twice, whatever the stash holds.
        let j = to_json(&c);
        assert_eq!(j.matches("\"fps\"").count(), 1);
        assert_eq!(p(&j), (c, false));
    }

    #[test]
    fn load_keeps_extra_devices_and_unknown_keys_on_disk() {
        let d = temp_dir("extras");
        fs::create_dir_all(&d).unwrap();
        let path = d.join("config.json");
        let json = edit(|o| {
            o.insert("extraAudioDevices".into(), json!(["{x}"]));
            o.insert("futureKey".into(), json!(7));
            o.remove("saveSound");
        });
        fs::write(&path, &json).unwrap();
        let (c, _) = load(&path, &no_expand, &root());
        assert_eq!(c.extra_audio_devices, ["{x}"]);
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["extraAudioDevices"], json!(["{x}"]));
        assert_eq!(v["futureKey"], json!(7));
        assert_eq!(v["clipCapGB"], json!(10));
        assert_eq!(v["saveSound"], json!(true));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn constants() {
        assert_eq!(BUFFER_CHOICES, [5, 10, 15, 20, 25]);
        assert_eq!(
            DEFAULT_AUDIO_EXCLUDE,
            ["Discord", "DiscordCanary", "DiscordPTB", "Vesktop"]
        );
    }

    // Stage 4: one Discord control, device tracks, the HDR switch and game profiles.

    #[test]
    fn stage4_defaults_on_a_full_1x_file() {
        let (c, r) = p(FULL);
        assert!(!r);
        assert!(!c.discord_track);
        assert!(c.record_hdr);
        assert!(c.extra_audio_tracks.is_empty());
        assert!(c.game_profiles.is_empty());
        let d = Config::defaults(root());
        assert!(!d.discord_track);
        assert!(d.record_hdr);
        assert!(d.extra_audio_tracks.is_empty());
        assert!(d.game_profiles.is_empty());
    }

    #[test]
    fn screenshot_hotkey_reads_writes_and_never_takes_the_save_hotkey() {
        // A 1.x file has no key: the default, and no rewrite.
        let (c, r) = p(FULL);
        assert_eq!(c.screenshot_hotkey, Some(HotkeyBinding::DEFAULT_SCREENSHOT));
        assert!(!r);
        assert!(!c.other_keys.contains_key("screenshotHotkey"));
        let shot = |v: Value| p(&set("screenshotHotkey", v));
        assert_eq!(
            shot(json!("Ctrl+NumPad5")).0.screenshot_hotkey,
            HotkeyBinding::parse("Ctrl+NumPad5")
        );
        for off in ["None", "none", " NONE "] {
            let (c, r) = shot(json!(off));
            assert_eq!((c.screenshot_hotkey, r), (None, false), "{off:?}");
        }
        // Unparsable or wrong-typed: the default, never a rewrite.
        for bad in [
            json!("Ctrl+Bogus"),
            json!(7),
            json!(null),
            json!(["Alt+F11"]),
        ] {
            let (c, r) = shot(bad.clone());
            assert_eq!(
                (c.screenshot_hotkey, r),
                (Some(HotkeyBinding::DEFAULT_SCREENSHOT), false),
                "{bad}"
            );
        }
        // The save hotkey's combination turns screenshots off.
        assert_eq!(shot(json!("Alt+F10")).0.screenshot_hotkey, None);
        let both = edit(|m| {
            m.insert("saveHotkey".into(), json!("Alt+F11"));
        });
        assert_eq!(p(&both).0.screenshot_hotkey, None);
        assert_eq!(
            p(&both).0.save_hotkey,
            HotkeyBinding::DEFAULT_SCREENSHOT,
            "the save hotkey wins"
        );

        // Written after the 2.0 keys, as the binding or "None", and read back.
        let mut c = Config::defaults(root());
        let j = to_json(&c);
        assert!(j.contains("\"screenshotHotkey\": \"Alt+F11\""), "{j}");
        assert!(j.find("\"gameProfiles\"").unwrap() < j.find("\"screenshotHotkey\"").unwrap());
        c.screenshot_hotkey = None;
        let j = to_json(&c);
        assert!(j.contains("\"screenshotHotkey\": \"None\""), "{j}");
        assert_eq!(p(&j), (c.clone(), false));
        c.screenshot_hotkey = HotkeyBinding::parse("Shift+Divide");
        assert_eq!(p(&to_json(&c)), (c, false));
    }

    #[test]
    fn discord_migration() {
        let with = |ex: Value, track: Option<Value>| {
            edit(|o| {
                o.insert("audioExclude".into(), ex);
                if let Some(t) = track {
                    o.insert("discordTrack".into(), t);
                }
            })
        };
        let (c, r) = p(&with(json!([]), None));
        assert!(c.discord_track);
        assert!(!r);
        assert!(p(&with(json!(["Spotify"]), None)).0.discord_track);
        assert!(
            !p(&with(json!(["spotify", "DISCORD"]), None))
                .0
                .discord_track
        );
        assert!(!p(&with(json!(DEFAULT_AUDIO_EXCLUDE), None)).0.discord_track);
        // 1.x matched names exactly (any case) against process names without `.exe`,
        // so these never kept Discord out of a 1.x clip: Discord was recorded.
        for ex in [
            json!(["Discord.exe"]),
            json!([" Discord"]),
            json!(["vesktop.EXE"]),
        ] {
            assert!(p(&with(ex.clone(), None)).0.discord_track, "{ex}");
        }
        assert!(!p(&with(json!(["vesktop"]), None)).0.discord_track);
        // Explicit wins.
        let (c, r) = p(&with(json!([]), Some(json!(false))));
        assert!(!c.discord_track);
        assert!(!r);
        let (c, r) = p(&with(json!(["Discord"]), Some(json!(true))));
        assert!(c.discord_track);
        assert!(!r);
        // A wrong type is the same as missing, and costs nothing else.
        let (c, r) = p(&with(json!([]), Some(json!("yes"))));
        assert!(c.discord_track);
        assert!(!r);
        assert_eq!(c.fps, 60);
        assert_eq!(c.save_root, PathBuf::from(r"C:\V"));
        assert!(c.audio_exclude.is_empty());
        // audioExclude is written back as read, so 1.x reads the same thing.
        let v: Value = serde_json::from_str(&to_json(&c)).unwrap();
        assert_eq!(v["audioExclude"], json!([]));
        assert_eq!(v["discordTrack"], json!(true));
        let (c, _) = p(&with(json!(["Spotify"]), None));
        let v: Value = serde_json::from_str(&to_json(&c)).unwrap();
        assert_eq!(v["audioExclude"], json!(["Spotify"]));
    }

    fn with_exclude(ex: &[&str], discord_track: bool) -> Config {
        let mut c = Config::defaults(root());
        c.audio_exclude = ex.iter().map(|s| s.to_string()).collect();
        c.discord_track = discord_track;
        c
    }

    fn defaults_plus(extra: &[&str]) -> Vec<String> {
        DEFAULT_AUDIO_EXCLUDE
            .iter()
            .chain(extra)
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn mix_exclude_always_has_discord() {
        for on in [false, true] {
            assert_eq!(mix_exclude(&with_exclude(&[], on)), defaults_plus(&[]));
            assert_eq!(
                mix_exclude(&with_exclude(&["Spotify"], on)),
                defaults_plus(&["Spotify"])
            );
            assert_eq!(
                mix_exclude(&with_exclude(&["Discord", "Spotify", "spotify"], on)),
                defaults_plus(&["Spotify"])
            );
            assert_eq!(
                mix_exclude(&with_exclude(&["vesktop.EXE", "", "  "], on)),
                defaults_plus(&[])
            );
        }
        let names = mix_exclude(&with_exclude(&["Spotify"], false));
        let both = [
            (10, "Spotify".to_string(), Some(1)),
            (20, "Discord".to_string(), Some(2)),
        ];
        assert_eq!(crate::procs::pick_exclude_pid(&names, &both), 20);
        let spotify = [(10, "Spotify".to_string(), Some(1))];
        assert_eq!(crate::procs::pick_exclude_pid(&names, &spotify), 10);
    }

    #[test]
    fn discord_names_and_excluded_lists() {
        assert_eq!(discord_names(), defaults_plus(&[]));
        assert!(is_discord_name("vesktop.exe"));
        assert!(is_discord_name("DISCORDptb"));
        assert!(is_discord_name("Discord.EXE"));
        assert!(!is_discord_name("Spotify"));
        assert!(!is_discord_name("Discord2"));
        assert!(!is_discord_name(""));
        let g = game_excluded(&with_exclude(&["Spotify"], false));
        for n in DEFAULT_AUDIO_EXCLUDE {
            assert!(g.iter().any(|x| x == n), "{n}");
        }
        assert!(g.iter().any(|x| x == "Spotify"));
        assert_eq!(
            game_excluded(&with_exclude(&["spotify", "Spotify", "discord"], true)),
            defaults_plus(&["spotify"])
        );
        assert_eq!(
            custom_excludes(&with_exclude(&["Discord", "Spotify"], false)),
            ["Spotify"]
        );
        assert!(custom_excludes(&with_exclude(&DEFAULT_AUDIO_EXCLUDE, false)).is_empty());
    }

    #[test]
    fn custom_excludes_keep_every_spelling_the_matcher_can_hit() {
        // 1.x: "Spotify.exe" never matches a process, "Spotify" does. Both stay, so
        // Spotify is still kept out of track 1, as it was.
        let names = custom_excludes(&with_exclude(&["Spotify.exe", "Spotify"], false));
        assert_eq!(names, ["Spotify.exe", "Spotify"]);
        let names = mix_exclude(&with_exclude(&["Spotify.exe", "Spotify"], false));
        let spotify = [(10, "Spotify".to_string(), Some(1))];
        assert_eq!(crate::procs::pick_exclude_pid(&names, &spotify), 10);
        // Repeats of one exact name (any case, outer blanks ignored) are one entry.
        assert_eq!(
            custom_excludes(&with_exclude(&["Spotify", " spotify ", "SPOTIFY"], false)),
            ["Spotify"]
        );
    }

    #[test]
    fn extra_audio_tracks_cleaned_and_capped() {
        let (c, r) = p(&set(
            "extraAudioTracks",
            json!(["{a}", "{A}", "", "{b}", "{c}"]),
        ));
        assert!(!r);
        assert_eq!(c.extra_audio_tracks, ["{a}", "{b}"]);
        assert_eq!(MAX_DEVICE_TRACKS, 2);
        for bad in [json!(7), json!("x"), json!([1]), json!({})] {
            let (c, r) = p(&set("extraAudioTracks", bad.clone()));
            assert!(!r, "{bad}");
            assert!(c.extra_audio_tracks.is_empty(), "{bad}");
            assert_eq!(c.fps, 60, "{bad}");
            assert_eq!(c.audio_exclude, ["Discord"], "{bad}");
        }
        let (c, r) = p(&set("extraAudioTracks", json!([null, "{x}"])));
        assert_eq!((c.extra_audio_tracks, r), (vec!["{x}".to_string()], false));
    }

    #[test]
    fn mixed_devices_leave_out_own_tracks() {
        let mut c = Config::defaults(root());
        c.extra_audio_devices = vec!["{a}".into(), "{b}".into()];
        c.extra_audio_tracks = vec!["{B}".into()];
        assert_eq!(mixed_devices(&c), ["{a}"]);
        c.extra_audio_tracks.clear();
        assert_eq!(mixed_devices(&c), ["{a}", "{b}"]);
    }

    #[test]
    fn record_hdr_lenient() {
        assert!(!p(&set("recordHdr", json!(false))).0.record_hdr);
        let (c, r) = p(&set("recordHdr", json!("no")));
        assert!(c.record_hdr);
        assert!(!r);
        assert_eq!(c.fps, 60);
    }

    #[test]
    fn game_profiles_parse() {
        let (c, r) = p(&set(
            "gameProfiles",
            json!({
                "EldenRing.exe": {"fps": 500, "quality": "medium", "hdr": "ON", "name": "x"},
                "javaw|C:\\Games\\MC\\javaw.exe": {"fps": 60},
                "bad": 7,
                "x": {"fps": "60"},
                "y": {"fps": 5, "quality": "nope", "hdr": "maybe"},
                "z": {"quality": 2, "hdr": true, "fps": 60.5}
            }),
        ));
        assert!(!r);
        let g = &c.game_profiles;
        assert_eq!(
            g["eldenring"],
            GameProfileCfg {
                fps: Some(360),
                quality: Some(Quality::Medium),
                hdr: HdrPref::On
            }
        );
        assert_eq!(
            g["javaw|c:\\games\\mc\\javaw.exe"],
            GameProfileCfg {
                fps: Some(60),
                quality: None,
                hdr: HdrPref::Auto
            }
        );
        assert_eq!(g["x"], GameProfileCfg::default());
        assert_eq!(
            g["y"],
            GameProfileCfg {
                fps: Some(15),
                quality: None,
                hdr: HdrPref::Auto
            }
        );
        assert_eq!(g["z"], GameProfileCfg::default());
        assert!(!g.contains_key("bad"));
        assert_eq!(g.len(), 5);
        assert_eq!(PROFILE_FPS, 15..=360);
        for bad in [json!([1]), json!(3), json!("x")] {
            let (c, r) = p(&set("gameProfiles", bad.clone()));
            assert!(c.game_profiles.is_empty(), "{bad}");
            assert!(!r, "{bad}");
            assert_eq!(c.fps, 60, "{bad}");
        }
        let (c, _) = p(&set(
            "gameProfiles",
            json!({"Off": {"hdr": "off"}, "auto": {"hdr": "Auto"}}),
        ));
        assert_eq!(c.game_profiles["off"].hdr, HdrPref::Off);
        assert_eq!(c.game_profiles["auto"].hdr, HdrPref::Auto);
        // Two spellings of one id: one profile.
        let (c, _) = p(&set(
            "gameProfiles",
            json!({"Game.exe": {"fps": 30}, "game": {"fps": 90}}),
        ));
        assert_eq!(c.game_profiles.len(), 1);
        assert!(c.game_profiles.contains_key("game"));
        assert_eq!(c.game_profiles["game"].fps, Some(90));
        let map = json!({"Game.exe": {"fps": 30}, "game": {"fps": 90}, "Other": {}});
        let (out, notes) = parse_profile_map(map.as_object().unwrap());
        assert_eq!(out.len(), 2);
        assert_eq!(
            notes,
            ["config: gameProfiles Game.exe and game are one game; keeping game"]
        );
        let (_, notes) = parse_profile_map(json!({"a": {}, "b": 1}).as_object().unwrap());
        assert_eq!(
            notes,
            ["config: ignoring gameProfiles entries that are not objects: b"]
        );
    }

    #[test]
    fn profile_key_matches_game_id() {
        use crate::library_store::game_id;
        use crate::naming::sanitise;
        assert_eq!(profile_key("Elden Ring.exe"), "elden-ring");
        assert_eq!(profile_key("Half.Life 2"), "half-life-2");
        assert_eq!(profile_key("  EldenRing.exe "), "eldenring");
        assert_eq!(
            profile_key("javaw|C:\\MC\\JavaW.exe"),
            "javaw|c:\\mc\\javaw.exe"
        );
        for (name, exe) in [
            ("Elden Ring.exe", None),
            ("Half.Life 2", None),
            ("javaw", Some("C:\\MC\\JavaW.exe")),
        ] {
            let id = game_id(&sanitise(Some(name)), exe);
            assert_eq!(profile_key(&id), id, "{name}");
            let raw = match exe {
                Some(e) => format!("{name}|{e}"),
                None => name.to_string(),
            };
            assert_eq!(profile_key(&raw), id, "{name}");
        }
    }

    #[test]
    fn quality_value_method() {
        for (q, v) in [
            (Quality::Low, 50),
            (Quality::Medium, 70),
            (Quality::High, 85),
            (Quality::Other(3), 85),
        ] {
            assert_eq!(q.value(), v);
            let mut c = Config::defaults(root());
            c.quality = q;
            assert_eq!(c.quality_value(), v);
        }
    }

    #[test]
    fn stage4_keys_order_and_round_trip() {
        let mut c = Config::defaults(root());
        let j = to_json(&c);
        assert_eq!(KNOWN_KEYS.len(), 21);
        assert_eq!(
            KNOWN_KEYS[16..],
            [
                "discordTrack",
                "extraAudioTracks",
                "recordHdr",
                "gameProfiles",
                "screenshotHotkey"
            ]
        );
        let pos: Vec<usize> = KNOWN_KEYS
            .iter()
            .map(|k| j.find(&format!("\"{k}\":")).unwrap())
            .collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]), "{j}");
        assert_eq!(p(&j), (c.clone(), false));

        c.discord_track = true;
        c.record_hdr = false;
        c.extra_audio_tracks = vec!["{dev}".into()];
        c.game_profiles.insert(
            "zeta".into(),
            GameProfileCfg {
                fps: Some(144),
                quality: Some(Quality::Other(7)),
                hdr: HdrPref::Off,
            },
        );
        c.game_profiles.insert(
            "alpha|c:\\a\\alpha.exe".into(),
            GameProfileCfg {
                fps: None,
                quality: Some(Quality::Low),
                hdr: HdrPref::On,
            },
        );
        c.other_keys.insert("futureKey".into(), json!(1));
        let j = to_json(&c);
        assert!(
            j.find("\"alpha|").unwrap() < j.find("\"zeta\"").unwrap(),
            "{j}"
        );
        let v: Value = serde_json::from_str(&j).unwrap();
        assert_eq!(
            v["gameProfiles"],
            json!({
                "alpha|c:\\a\\alpha.exe": {"quality": "Low", "hdr": "on"},
                "zeta": {"fps": 144, "quality": "7", "hdr": "off"}
            })
        );
        let zeta = &j[j.find("\"zeta\"").unwrap()..];
        let (f, q, h) = (
            zeta.find("\"fps\"").unwrap(),
            zeta.find("\"quality\"").unwrap(),
            zeta.find("\"hdr\"").unwrap(),
        );
        assert!(f < q && q < h, "{j}");
        assert!(j.find("\"gameProfiles\"").unwrap() < j.find("\"futureKey\"").unwrap());
        let (back, r) = p(&j);
        assert!(!r);
        assert_eq!(back, c);
        for k in [
            "discordTrack",
            "extraAudioTracks",
            "recordHdr",
            "gameProfiles",
        ] {
            assert!(!back.other_keys.contains_key(k), "{k}");
        }
        // A stash holding a new key never writes it twice.
        c.other_keys.insert("recordHdr".into(), json!(true));
        let j = to_json(&c);
        assert_eq!(j.matches("\"recordHdr\"").count(), 1);
    }

    #[test]
    fn stage4_keys_never_force_a_rewrite() {
        for k in [
            "discordTrack",
            "extraAudioTracks",
            "recordHdr",
            "gameProfiles",
        ] {
            assert!(!p(&set(k, Value::Null)).1, "null {k}");
            assert!(!p(&remove(k)).1, "missing {k}");
        }
    }

    #[test]
    fn x1_files_stay_byte_identical_on_load() {
        let d = temp_dir("x1");
        fs::create_dir_all(&d).unwrap();
        let path = d.join("config.json");
        let v15 = edit(|o| {
            o.insert(
                "extraAudioDevices".into(),
                json!(["{0.0.0.00000000}.{aaaa}"]),
            );
            o.insert("audioExclude".into(), json!([]));
        });
        for text in [FULL.to_string(), v15] {
            fs::write(&path, &text).unwrap();
            let (_, first) = try_load(&path, &no_expand, &root()).unwrap();
            assert!(!first);
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert!(!d.join("config.json.tmp").exists());
        }
        let _ = fs::remove_dir_all(&d);
    }
}
