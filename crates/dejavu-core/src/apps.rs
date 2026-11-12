//! Per-app audio: the apps.json model (stage 4b). Pure logic, no Windows API.
//!
//! `%APPDATA%\DejaVu\apps.json` holds the state of every app (Off, Mix or Own) and
//! the Discord state. `config.json` is shared byte for byte with 1.x, which drops
//! keys it does not know, so none of this lives there (design 2.10).
//!
//! `{ "version": 1, "default": "mix", "discord": "off", "apps": { "<key>": { "state":
//! "off", "pinned": false, "title": "Spotify" } } }`, read strictly. A broken file is
//! renamed aside and logged, never reset in place; the last good file is kept as
//! `apps.json.bak`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::{self, Config};

pub const APPS_FILE: &str = "apps.json";
pub const APPS_BACKUP: &str = "apps.json.bak";
pub const APPS_VERSION: u32 = 1;
/// DejaVu itself: always Off, never an entry in the file.
pub const SELF_KEY: &str = "dejavu";
/// Windows sounds (the system sounds session). The `#` keeps it from ever matching an exe stem.
pub const SYSTEM_SOUNDS_KEY: &str = "#windows-sounds";

const TEMP_FILE: &str = "apps.json.tmp";
const BROKEN_PREFIX: &str = "apps.json.broken-";
const BROKEN_STAMP: &str = "%Y%m%d_%H%M%S";
/// Reads of `apps.json` and the backup that fail with anything but NotFound (a sharing
/// violation from a scanner, say) are tried this often, `READ_PAUSE` apart.
const READ_TRIES: u32 = 3;
const READ_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    Off,
    Mix,
    Own,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordState {
    Off,
    Own,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppEntry {
    pub state: AppState,
    pub pinned: bool,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppMap {
    /// The state of an app the map has no entry for.
    pub default: AppState,
    /// Every Discord client without its own entry.
    pub discord: DiscordState,
    /// Keyed by `app_key`. An entry for a Discord client is a per-client override.
    pub apps: BTreeMap<String, AppEntry>,
}

/// How `load` got its map.
#[derive(Debug, Clone, PartialEq)]
pub enum Loaded {
    /// No `apps.json`: the map is derived from config and nothing is written.
    Missing,
    Read,
    /// `apps.json` could not be used and the backup stands in. `moved_to` is the file
    /// moved aside, this start or an earlier one; None when the rename failed or the
    /// file is left in place (a read error, not a parse error).
    FromBackup {
        moved_to: Option<PathBuf>,
        reason: String,
    },
    /// Neither `apps.json` nor the backup could be read, including a later start that
    /// finds only the files a broken start left. Save with `keep_backup: false`.
    Broken {
        moved_to: Option<PathBuf>,
        reason: String,
    },
}

const OFFER_DISCORD: &[AppState] = &[AppState::Off, AppState::Own];
const OFFER_SELF: &[AppState] = &[AppState::Off];
const OFFER_SOUNDS: &[AppState] = &[AppState::Mix];
const OFFER_SOUNDS_SUM: &[AppState] = &[AppState::Mix, AppState::Off];
const OFFER_ALL: &[AppState] = &[AppState::Off, AppState::Mix, AppState::Own];

/// The key of an exe name or stem: trimmed, ASCII-lowercased, a trailing `.exe` cut.
/// None when nothing is left.
pub fn app_key(exe_or_stem: &str) -> Option<String> {
    let mut k = exe_or_stem.trim().to_ascii_lowercase();
    if k.ends_with(".exe") {
        k.truncate(k.len() - 4);
        k = k.trim_end().to_string();
    }
    if k.is_empty() { None } else { Some(k) }
}

fn is_discord_key(key: &str) -> bool {
    config::DEFAULT_AUDIO_EXCLUDE
        .iter()
        .any(|d| app_key(d).as_deref() == Some(key))
}

/// The map for a first start (no file yet). `discordTrack` already carries the 1.x
/// migration (Discord recorded in 1.x clips gives true). `audioExclude` names need no
/// entry: `state_of` reads them on every load.
pub fn initial(c: &Config) -> AppMap {
    AppMap {
        default: AppState::Mix,
        discord: if c.discord_track {
            DiscordState::Own
        } else {
            DiscordState::Off
        },
        apps: BTreeMap::new(),
    }
}

fn state_str(s: AppState) -> &'static str {
    match s {
        AppState::Off => "off",
        AppState::Mix => "mix",
        AppState::Own => "own",
    }
}

fn parse_state(v: &Value) -> Result<AppState, String> {
    match v.as_str() {
        Some("off") => Ok(AppState::Off),
        Some("mix") => Ok(AppState::Mix),
        Some("own") => Ok(AppState::Own),
        _ => Err(format!("bad state {v}")),
    }
}

fn parse_entry(key: &str, v: &Value) -> Result<AppEntry, String> {
    let Value::Object(o) = v else {
        return Err(format!("entry {key} is not an object"));
    };
    if let Some(k) = o
        .keys()
        .find(|k| !matches!(k.as_str(), "state" | "pinned" | "title"))
    {
        return Err(format!("entry {key}: unknown key {k}"));
    }
    let state = parse_state(o.get("state").ok_or(format!("entry {key}: no state"))?)
        .map_err(|e| format!("entry {key}: {e}"))?;
    let pinned = match o.get("pinned") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or(format!("entry {key}: pinned is not a bool"))?,
    };
    let title = match o.get("title") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or(format!("entry {key}: title is not a string"))?
                .to_string(),
        ),
    };
    if key == SELF_KEY {
        return Err(format!("entry {key}: DejaVu has no entry"));
    }
    if is_discord_key(key) && state == AppState::Mix {
        return Err(format!("entry {key}: a Discord client is never mix"));
    }
    if key == SYSTEM_SOUNDS_KEY && state == AppState::Own {
        return Err(format!("entry {key}: Windows sounds have no own track"));
    }
    Ok(AppEntry {
        state,
        pinned,
        title,
    })
}

/// Strict: an unknown key, a wrong type, a wrong version, a key that is not its own
/// `app_key`, Mix for a Discord client, any entry for DejaVu or Own for Windows sounds
/// is an error.
pub fn parse(json: &str) -> Result<AppMap, String> {
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let Value::Object(o) = v else {
        return Err("not an object".into());
    };
    if let Some(k) = o
        .keys()
        .find(|k| !matches!(k.as_str(), "version" | "default" | "discord" | "apps"))
    {
        return Err(format!("unknown key {k}"));
    }
    match o.get("version").and_then(Value::as_u64) {
        Some(v) if v == u64::from(APPS_VERSION) => {}
        _ => return Err(format!("version is not {APPS_VERSION}")),
    }
    let default =
        parse_state(o.get("default").ok_or("no default")?).map_err(|e| format!("default: {e}"))?;
    let discord = match o.get("discord").and_then(Value::as_str) {
        Some("off") => DiscordState::Off,
        Some("own") => DiscordState::Own,
        _ => return Err("discord is not off or own".into()),
    };
    let Some(Value::Object(list)) = o.get("apps") else {
        return Err("apps is not an object".into());
    };
    let mut apps = BTreeMap::new();
    for (key, v) in list {
        if app_key(key).as_deref() != Some(key.as_str()) {
            return Err(format!("key {key:?} is not an app key"));
        }
        apps.insert(key.clone(), parse_entry(key, v)?);
    }
    Ok(AppMap {
        default,
        discord,
        apps,
    })
}

/// The file text, keys in a fixed order.
pub fn to_json(m: &AppMap) -> String {
    let s = |v: &str| Value::from(v).to_string();
    let mut out = format!(
        "{{\n  \"version\": {APPS_VERSION},\n  \"default\": {},\n  \"discord\": {},\n  \"apps\": {{",
        s(state_str(m.default)),
        s(match m.discord {
            DiscordState::Off => "off",
            DiscordState::Own => "own",
        }),
    );
    for (i, (key, e)) in m.apps.iter().enumerate() {
        let mut line = format!(
            "{}\n    {}: {{ \"state\": {}, \"pinned\": {}",
            if i == 0 { "" } else { "," },
            s(key),
            s(state_str(e.state)),
            e.pinned
        );
        if let Some(t) = &e.title {
            line.push_str(&format!(", \"title\": {}", s(t)));
        }
        line.push_str(" }");
        out.push_str(&line);
    }
    out.push_str(if m.apps.is_empty() {
        "}\n}\n"
    } else {
        "\n  }\n}\n"
    });
    out
}

/// Reads the map from `dir`. A missing file is derived from config and not written,
/// unless an earlier start left a backup or a broken file: then the backup is used, or
/// the safe map below, so a start without a save loses nothing and stays safe. A file
/// that does not parse is renamed aside and logged, then the backup is tried; if that
/// fails too, the map is the first-start one with Discord forced Off. A file that cannot
/// be read at all is not proven broken: it stays in place while the backup stands in.
pub fn load(dir: &Path, c: &Config) -> (AppMap, Loaded) {
    load_logged(dir, c, &mut |m| crate::log::write(m))
}

fn load_logged(dir: &Path, c: &Config, log: &mut dyn FnMut(&str)) -> (AppMap, Loaded) {
    let main = dir.join(APPS_FILE);
    let backup = dir.join(APPS_BACKUP);
    let (reason, parse_error) = match read_retry(&main, &mut |p| fs::read(p)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return load_missing(dir, c, log),
        Err(e) => (e.to_string(), false),
        Ok(bytes) => match String::from_utf8(bytes)
            .map_err(|e| e.to_string())
            .and_then(|t| parse(&t))
        {
            Ok(m) => return (m, Loaded::Read),
            Err(e) => (e, true),
        },
    };
    if !parse_error && let Some(m) = read_map(&backup) {
        // Left in place: the first save with `keep_backup` copies it to the backup
        // once it reads again, so its choices are not lost.
        log(&format!(
            "apps: apps.json could not be read ({reason}); kept as apps.json, left in place"
        ));
        log("apps: using apps.json.bak");
        return (
            m,
            Loaded::FromBackup {
                moved_to: None,
                reason,
            },
        );
    }
    // A parse error, or a read error with no backup: the Broken save would replace the
    // file, so it is moved aside first.
    let moved_to = move_aside(dir, &main);
    let kept = match &moved_to {
        Some(p) => p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        None => "in place (rename failed)".to_string(),
    };
    log(&format!(
        "apps: apps.json could not be read ({reason}); kept as {kept}"
    ));
    if parse_error && let Some(m) = read_map(&backup) {
        log("apps: using apps.json.bak");
        return (m, Loaded::FromBackup { moved_to, reason });
    }
    log("apps: no readable apps.json.bak; Discord stays out of clips");
    (safe_map(c), Loaded::Broken { moved_to, reason })
}

/// No `apps.json`. A first start has neither a backup nor a broken file; a start after a
/// broken one, with no save in between, has one of them.
fn load_missing(dir: &Path, c: &Config, log: &mut dyn FnMut(&str)) -> (AppMap, Loaded) {
    let backup = dir.join(APPS_BACKUP);
    let moved_to = newest_broken(dir);
    if let Some(m) = read_map(&backup) {
        log("apps: apps.json is missing; using apps.json.bak");
        return (
            m,
            Loaded::FromBackup {
                moved_to,
                reason: "apps.json is missing".into(),
            },
        );
    }
    if moved_to.is_none() && !backup.exists() {
        return (initial(c), Loaded::Missing);
    }
    log("apps: apps.json is missing after a broken file; Discord stays out of clips");
    (
        safe_map(c),
        Loaded::Broken {
            moved_to,
            reason: "apps.json is missing and apps.json.bak cannot be read".into(),
        },
    )
}

/// The map while broken: the first-start one with Discord forced Off and no overrides.
fn safe_map(c: &Config) -> AppMap {
    let mut m = initial(c);
    m.discord = DiscordState::Off;
    m.apps.clear();
    m
}

/// The newest `apps.json.broken-<stamp>[-n]` in `dir`: the latest stamp, then the
/// highest `n` (none counts as 1).
fn newest_broken(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix(BROKEN_PREFIX)?;
            let (stamp, n) = match rest.split_once('-') {
                Some((s, n)) => (s.to_string(), n.parse::<u32>().unwrap_or(0)),
                None => (rest.to_string(), 1),
            };
            Some(((stamp, n), name))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, name)| dir.join(name))
}

/// `read`, tried again `READ_PAUSE` apart on any error but NotFound.
fn read_retry(
    path: &Path,
    read: &mut dyn FnMut(&Path) -> std::io::Result<Vec<u8>>,
) -> std::io::Result<Vec<u8>> {
    let mut tries = 1;
    loop {
        match read(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound && tries < READ_TRIES => {
                tries += 1;
                std::thread::sleep(READ_PAUSE);
            }
            r => return r,
        }
    }
}

fn read_map(path: &Path) -> Option<AppMap> {
    let text = String::from_utf8(read_retry(path, &mut |p| fs::read(p)).ok()?).ok()?;
    parse(&text).ok()
}

/// Renames a broken `apps.json` to `apps.json.broken-<stamp>`, with ` (2)` style
/// suffixes when that name is taken. None when the rename fails.
fn move_aside(dir: &Path, main: &Path) -> Option<PathBuf> {
    let stamp = chrono::Local::now().format(BROKEN_STAMP).to_string();
    for n in 1..100u32 {
        let name = if n == 1 {
            format!("{BROKEN_PREFIX}{stamp}")
        } else {
            format!("{BROKEN_PREFIX}{stamp}-{n}")
        };
        let to = dir.join(name);
        if to.exists() {
            continue;
        }
        return fs::rename(main, &to).ok().map(|_| to);
    }
    None
}

/// Writes `apps.json.tmp`, then (with `keep_backup`) copies the current `apps.json` to
/// `apps.json.bak` when it parses, then renames the temp file into place.
pub fn save(m: &AppMap, dir: &Path, keep_backup: bool) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join(TEMP_FILE);
    let main = dir.join(APPS_FILE);
    let write = |path: &Path, bytes: &[u8]| -> std::io::Result<()> {
        let mut f = fs::File::create(path)?;
        f.write_all(bytes)?;
        f.sync_all()
    };
    let result = (|| {
        write(&tmp, to_json(m).as_bytes())?;
        if keep_backup
            && let Ok(bytes) = fs::read(&main)
            && std::str::from_utf8(&bytes).is_ok_and(|t| parse(t).is_ok())
        {
            write(&dir.join(APPS_BACKUP), &bytes)?;
        }
        fs::rename(&tmp, &main)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The state of `key` (any spelling; it goes through `app_key`). DejaVu is always Off.
/// A Discord client gives its override, else the Discord state, never Mix. Windows
/// sounds give their entry, else Mix. Any other key gives its entry; without one, Off
/// when an `audioExclude` name has the same key (read on every load, so a name 1.x adds
/// later is Off here too), else Own for the captured game, else the default.
pub fn state_of(m: &AppMap, c: &Config, key: &str, is_game: bool) -> AppState {
    let Some(key) = app_key(key) else {
        return m.default;
    };
    if key == SELF_KEY {
        return AppState::Off;
    }
    let entry = m.apps.get(&key).map(|e| e.state);
    if is_discord_key(&key) {
        return match entry {
            Some(AppState::Own) => AppState::Own,
            Some(_) => AppState::Off,
            None => match m.discord {
                DiscordState::Off => AppState::Off,
                DiscordState::Own => AppState::Own,
            },
        };
    }
    if key == SYSTEM_SOUNDS_KEY {
        return match entry {
            Some(AppState::Off) => AppState::Off,
            _ => AppState::Mix,
        };
    }
    if let Some(s) = entry {
        return s;
    }
    if config::custom_excludes(c)
        .iter()
        .any(|n| app_key(n).as_deref() == Some(key.as_str()))
    {
        return AppState::Off;
    }
    if is_game {
        return AppState::Own;
    }
    m.default
}

/// `state_of` for route planning (P4, P9): Off for Windows sounds needs the sum route
/// (`audio_route::SUM_ROUTE_VERIFIED`), so a hand-edited Off without it is Mix, the only
/// state the picker offers then.
pub fn route_state(m: &AppMap, c: &Config, key: &str, is_game: bool, sum_route: bool) -> AppState {
    let s = state_of(m, c, key, is_game);
    if !sum_route && s == AppState::Off && app_key(key).as_deref() == Some(SYSTEM_SOUNDS_KEY) {
        AppState::Mix
    } else {
        s
    }
}

/// The states the picker offers for `key`. `sum_route` is
/// `audio_route::SUM_ROUTE_VERIFIED`: without it, Windows sounds have no process to
/// keep out and no root to fail closed on, so they are Mix only.
pub fn offered(key: &str, sum_route: bool) -> &'static [AppState] {
    let Some(key) = app_key(key) else {
        return OFFER_ALL;
    };
    if key == SELF_KEY {
        OFFER_SELF
    } else if is_discord_key(&key) {
        OFFER_DISCORD
    } else if key == SYSTEM_SOUNDS_KEY {
        if sum_route {
            OFFER_SOUNDS_SUM
        } else {
            OFFER_SOUNDS
        }
    } else {
        OFFER_ALL
    }
}

/// Sets `key` to `to`. False (and the map unchanged) when `to` is not offered for it.
/// DejaVu set to Off is accepted and stores nothing.
pub fn set_state(m: &mut AppMap, key: &str, to: AppState, sum_route: bool) -> bool {
    let Some(key) = app_key(key) else {
        return false;
    };
    if !offered(&key, sum_route).contains(&to) {
        return false;
    }
    if key == SELF_KEY {
        return true;
    }
    m.apps
        .entry(key)
        .and_modify(|e| e.state = to)
        .or_insert(AppEntry {
            state: to,
            pinned: false,
            title: None,
        });
    true
}

/// Sets the Discord state for every client and drops the per-client overrides.
pub fn set_discord(m: &mut AppMap, to: DiscordState) {
    m.discord = to;
    m.apps.retain(|k, _| !is_discord_key(k));
}

/// Pins or unpins an app that has an entry. A key without one is left alone: an entry
/// made here would need a state, and any guess could override an `audioExclude` Off.
pub fn set_pinned(m: &mut AppMap, key: &str, pinned: bool) {
    if let Some(e) = app_key(key).and_then(|k| m.apps.get_mut(&k)) {
        e.pinned = pinned;
    }
}

/// Latest-wins queue between the UI and the thread that writes `apps.json`. Only the
/// newest map is ever written, and an older write finishing never marks a newer one done.
#[derive(Debug, Default)]
pub struct WriterQueue {
    latest: Option<(u64, AppMap)>,
    generation: u64,
    written: u64,
}

impl WriterQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues `m`, replacing any map not yet taken. Returns its generation.
    pub fn push(&mut self, m: AppMap) -> u64 {
        self.generation += 1;
        self.latest = Some((self.generation, m));
        self.generation
    }

    /// The newest pushed map, once.
    pub fn take(&mut self) -> Option<(u64, AppMap)> {
        self.latest.take()
    }

    /// Puts back a map whose write failed, with its generation, so it is taken again.
    /// A newer push since it was taken wins: the older map is dropped.
    pub fn put_back(&mut self, generation: u64, m: AppMap) {
        if self.latest.is_none() && generation == self.generation {
            self.latest = Some((generation, m));
        }
    }

    /// Records that `generation` reached the disk.
    pub fn written(&mut self, generation: u64) {
        self.written = self.written.max(generation);
    }

    /// True while the newest pushed map is not on disk.
    pub fn dirty(&self) -> bool {
        self.written < self.generation
    }
}

#[cfg(test)]
mod tests;
