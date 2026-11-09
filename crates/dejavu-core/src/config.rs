//! config.json: load, parse, save. Port of `AppConfig.cs`.

use crate::hotkey::HotkeyBinding;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const BUFFER_CHOICES: [u32; 5] = [5, 10, 15, 20, 25];
pub const DEFAULT_AUDIO_EXCLUDE: [&str; 4] = ["Discord", "DiscordCanary", "DiscordPTB", "Vesktop"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Low,
    Medium,
    High,
    Other(i64),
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
    /// Every key this version does not model (1.4's `clipCapGB`, keys from later
    /// versions), kept as read so a rewrite never drops them.
    pub other_keys: Map<String, Value>,
}

/// The keys `to_json` writes, in 1.5's order. Anything else in the file is `other_keys`.
const KNOWN_KEYS: [&str; 16] = [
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
            other_keys: Map::new(),
        }
    }

    /// Constant-quality target (1-100) for the encoder's quality rate-control mode.
    pub fn quality_value(&self) -> u32 {
        match self.quality {
            Quality::Low => 50,
            Quality::Medium => 70,
            _ => 85,
        }
    }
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
    c.other_keys = k
        .0
        .iter()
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
    #[serde(flatten)]
    other: Map<String, Value>,
}

pub fn to_json(c: &Config) -> String {
    let file = ConfigFile {
        buffer_minutes: c.buffer_minutes,
        quality: match c.quality {
            Quality::Low => "Low".into(),
            Quality::Medium => "Medium".into(),
            Quality::High => "High".into(),
            Quality::Other(n) => n.to_string(),
        },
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
    try_load(path, expand, default_save_root).unwrap_or_else(|_| {
        (Config::defaults(default_save_root.to_path_buf()), false)
    })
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

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dejavu-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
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
}
