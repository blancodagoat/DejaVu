//! The library index: `library.json` under the data dir. It holds what the clip files
//! cannot: stars, titles, the game each clip was saved from, the names and icons of those
//! games, and a media cache so a rescan does not reopen every MP4.
//!
//! It is user data. `load` never fails, and a file it cannot read is never overwritten:
//! a transient read error gives an untrusted index that `save` refuses, and a corrupt or
//! newer file is set aside as `library.json.bad-<stamp>` before a fresh one is started.

use crate::known_games;
use crate::library::parse_library_name;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const SCHEMA: u32 = 1;

const FILE: &str = "library.json";
const TITLE_MAX_CHARS: usize = 120;
const GAME_NAME_MAX_CHARS: usize = 64;
const MISSING_KEEP_MS: i64 = 30 * 86_400_000;

/// Generic version strings that name an engine or a role, not a game. Compared after
/// `clean_name`, case-insensitively.
const GENERIC_NAMES: &[&str] = &[
    "game",
    "unreal engine",
    "unrealgame",
    "ue4game",
    "unity",
    "unity player",
    "launcher",
    "bootstrapper",
    "application",
    "client",
    "main",
    "win64",
    "shipping",
    "directx",
    "microsoft® windows® operating system",
];

/// One game, keyed in `Index::games` by `game_id`.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct GameEntry {
    /// The name read from the exe's version info at save time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected: Option<String>,
    /// The user's own name for it; wins over `detected`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rename: Option<String>,
    /// The exe path as first seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// The icon file, relative to the library dir.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// What the index knows about one clip, keyed by `clip_key`.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct ClipMeta {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub starred: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Set once at save time and never changed. Clips without it (emergency, recovered,
    /// 1.4, anything saved before 2.0) group under the process-name key in their name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    /// Unix ms when a scan first found the file gone; cleared when it is seen again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_since: Option<i64>,
}

/// Whether a clip's poster and hover strip exist.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThumbState {
    #[default]
    Missing,
    Ready,
    Failed,
}

/// The media facts of one clip file, valid while `size` and `modified_ms` match it.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct MediaEntry {
    pub size: u64,
    pub modified_ms: i64,
    pub duration_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub fps_milli: u32,
    pub codec: String,
    pub thumbs: ThumbState,
    /// The number of audio tracks. `None` means a file read before stage 4 probed it,
    /// which makes the entry stale so it is read once more; `Some(0)` is a real value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_tracks: Option<u8>,
    /// Whether the video is HDR. `None` is "not probed", as for `audio_tracks`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hdr: Option<bool>,
}

impl MediaEntry {
    /// True when stage 4's fields were never read for this file.
    pub fn needs_probe(&self) -> bool {
        self.audio_tracks.is_none() || self.hdr.is_none()
    }
}

/// The whole of `library.json`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Index {
    pub schema: u32,
    #[serde(default)]
    pub games: BTreeMap<String, GameEntry>,
    #[serde(default)]
    pub clips: BTreeMap<String, ClipMeta>,
    #[serde(default)]
    pub media: BTreeMap<String, MediaEntry>,
    /// False when the file exists but could not be read: `save` then refuses, so a
    /// stand-in never replaces the user's data.
    #[serde(skip)]
    trusted: bool,
}

impl Default for Index {
    fn default() -> Index {
        Index {
            schema: SCHEMA,
            games: BTreeMap::new(),
            clips: BTreeMap::new(),
            media: BTreeMap::new(),
            trusted: true,
        }
    }
}

impl Index {
    /// Whether `save` may write this index.
    pub fn is_trusted(&self) -> bool {
        self.trusted
    }

    /// The clip's `game_id`, else the process-name key parsed from its file name. A clip
    /// with no `game_id` (saved by 1.x, recovered after a crash, copied in) joins the one
    /// game saved under that key with an exe, so "cs2" clips don't list as a second game
    /// ("Cs2") beside "Counter-Strike 2". Two exes under one key stay apart: which one
    /// the clip came from is unknown.
    pub fn clip_game(&self, file: &str) -> String {
        if let Some(id) = self
            .clips
            .get(&clip_key(file))
            .and_then(|m| m.game_id.clone())
        {
            return id;
        }
        let key = parse_library_name(file).game;
        let mut with_exe = self
            .games
            .keys()
            .filter(|id| id.contains('|') && key_part(id) == key);
        match (with_exe.next(), with_exe.next()) {
            (Some(id), None) => id.clone(),
            _ => key,
        }
    }

    /// The rename, else the detected name, else the known-games name or the fallback for
    /// the key part of `id` (`known_games::display_name`). An exe-backed id also takes
    /// the bare key's rename and detected name (each after its own): clips with no id
    /// join it (`clip_game`), so a name given to them before must not vanish.
    pub fn game_name(&self, id: &str) -> String {
        let (own, bare) = self.entries(id);
        own.and_then(|g| g.rename.clone())
            .or_else(|| bare.and_then(|g| g.rename.clone()))
            .or_else(|| own.and_then(|g| g.detected.clone()))
            .or_else(|| bare.and_then(|g| g.detected.clone()))
            .unwrap_or_else(|| known_games::display_name(key_part(id)))
    }

    /// The name `id` has without the user's rename: detected (its own, then the bare
    /// key's), else the known-games name or the fallback.
    pub fn detected_name(&self, id: &str) -> String {
        let (own, bare) = self.entries(id);
        own.and_then(|g| g.detected.clone())
            .or_else(|| bare.and_then(|g| g.detected.clone()))
            .unwrap_or_else(|| known_games::display_name(key_part(id)))
    }

    /// `id`'s entry and, for an exe-backed id, its bare key's.
    fn entries(&self, id: &str) -> (Option<&GameEntry>, Option<&GameEntry>) {
        let bare = id
            .contains('|')
            .then(|| self.games.get(key_part(id)))
            .flatten();
        (self.games.get(id), bare)
    }

    /// Each process-name key's display name, for the title bar's detected game. Several
    /// ids can share a key (one per exe): one with a rename or a detected name wins over
    /// a fallback, and among equals the first id in order.
    pub fn names_by_key(&self) -> HashMap<String, String> {
        let mut out: HashMap<String, (bool, String)> = HashMap::new();
        for (id, g) in &self.games {
            let known = g.rename.is_some() || g.detected.is_some();
            let key = key_part(id);
            if out.get(key).is_none_or(|(had, _)| known && !had) {
                out.insert(key.to_owned(), (known, self.game_name(id)));
            }
        }
        out.into_iter().map(|(k, (_, n))| (k, n)).collect()
    }

    /// Fills a missing entry, or the empty fields of an existing one. Never overwrites a
    /// name, exe or icon: a different exe has a different id. True if anything changed.
    pub fn note_detected(
        &mut self,
        id: &str,
        detected: Option<String>,
        exe: Option<String>,
        icon: Option<String>,
    ) -> bool {
        let (detected, exe, icon) = (non_empty(detected), non_empty(exe), non_empty(icon));
        let Some(e) = self.games.get_mut(id) else {
            self.games.insert(
                id.to_owned(),
                GameEntry {
                    detected,
                    rename: None,
                    exe,
                    icon,
                },
            );
            return true;
        };
        let a = fill(&mut e.detected, detected);
        let b = fill(&mut e.exe, exe);
        let c = fill(&mut e.icon, icon);
        a || b || c
    }

    /// Sets the clip's `game_id` only when it has none.
    pub fn assign_game(&mut self, file: &str, id: &str) {
        let m = self.clips.entry(clip_key(file)).or_default();
        if m.game_id.is_none() {
            m.game_id = Some(id.to_owned());
        }
    }

    pub fn set_star(&mut self, file: &str, on: bool) {
        self.edit_clip(file, |m| m.starred = on);
    }

    /// Trimmed, capped at 120 chars; empty is `None`.
    pub fn set_title(&mut self, file: &str, title: Option<String>) {
        let title = clean_text(title, TITLE_MAX_CHARS);
        self.edit_clip(file, |m| m.title = title);
    }

    /// The user's name for one game; `None` or blank goes back to the detected name.
    pub fn rename_game(&mut self, id: &str, name: Option<String>) {
        match clean_text(name, TITLE_MAX_CHARS) {
            Some(n) => self.games.entry(id.to_owned()).or_default().rename = Some(n),
            None => {
                if let Some(g) = self.games.get_mut(id) {
                    g.rename = None;
                }
            }
        }
    }

    /// Drops the clip's meta and media cache. The game entry stays for other clips.
    pub fn forget_clip(&mut self, file: &str) {
        let key = clip_key(file);
        self.clips.remove(&key);
        self.media.remove(&key);
    }

    /// `present` holds the file names a scan found (matched as clip keys). Absent clips
    /// get `missing_since = now_ms` unless they have one, present ones lose it, and
    /// clips gone for more than 30 days are dropped with their media cache.
    pub fn mark_present(&mut self, present: &HashSet<String>, now_ms: i64) {
        let present: HashSet<String> = present.iter().map(|f| clip_key(f)).collect();
        // A media entry with no meta still needs a first-missing time to age out.
        let orphans: Vec<String> = self
            .media
            .keys()
            .filter(|k| !self.clips.contains_key(*k) && !present.contains(*k))
            .cloned()
            .collect();
        for k in orphans {
            self.clips.insert(k, ClipMeta::default());
        }
        let mut dropped = Vec::new();
        self.clips.retain(|key, m| {
            if present.contains(key) {
                m.missing_since = None;
                return *m != ClipMeta::default();
            }
            let since = *m.missing_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) > MISSING_KEEP_MS {
                dropped.push(key.clone());
                return false;
            }
            true
        });
        for k in dropped {
            self.media.remove(&k);
        }
    }

    /// Applies `f` to the clip's meta and drops the meta once it holds nothing.
    fn edit_clip(&mut self, file: &str, f: impl FnOnce(&mut ClipMeta)) {
        let key = clip_key(file);
        let m = self.clips.entry(key.clone()).or_default();
        f(m);
        if *m == ClipMeta::default() {
            self.clips.remove(&key);
        }
    }
}

/// `<key>` with no exe, else `<key>|<exe path lowercased>`: two games that share an exe
/// name (`game.exe`, `javaw.exe`) get two ids.
pub fn game_id(key: &str, exe: Option<&str>) -> String {
    match exe {
        Some(exe) if !exe.is_empty() => format!("{key}|{}", exe.to_lowercase()),
        _ => key.to_owned(),
    }
}

/// The process-name key of a game id.
pub fn key_part(id: &str) -> &str {
    id.split_once('|').map_or(id, |(k, _)| k)
}

/// The lowercase file name, not the path, so stars and titles follow the files when the
/// replays folder moves.
pub fn clip_key(file_name: &str) -> String {
    file_name.to_lowercase()
}

/// Reads `dir\library.json`. Never fails; see the module notes.
pub fn load(dir: &Path) -> Index {
    let path = dir.join(FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Index::default(),
        Err(e) => {
            crate::log::write(&format!(
                "library.json could not be read ({e}); not saving the index until it can"
            ));
            return Index {
                trusted: false,
                ..Index::default()
            };
        }
    };
    match parse(&bytes) {
        Ok(idx) => idx,
        Err(e) => {
            crate::log::write(&format!(
                "library.json unreadable ({e}); starting a fresh index"
            ));
            match set_aside(&path) {
                Ok(_) => Index::default(),
                Err(re) => {
                    // Still in place: a save would overwrite it, so refuse saves instead.
                    crate::log::write(&format!(
                        "library.json could not be set aside ({re}); not saving the index"
                    ));
                    Index {
                        trusted: false,
                        ..Index::default()
                    }
                }
            }
        }
    }
}

fn parse(bytes: &[u8]) -> Result<Index, String> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut idx: Index = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if idx.schema != SCHEMA {
        return Err(format!("schema {} is not {SCHEMA}", idx.schema));
    }
    idx.trusted = true;
    Ok(idx)
}

/// Renames the file to `library.json.bad-<yyyyMMdd_HHmmss>`, with `_N` on a clash.
fn set_aside(path: &Path) -> std::io::Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let base = format!("{FILE}.bad-{stamp}");
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut target = dir.join(&base);
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{base}_{n}"));
        n += 1;
    }
    fs::rename(path, &target)?;
    Ok(target)
}

/// Writes `dir\library.json` through `library.json.tmp`. Refused for an untrusted index.
pub fn save(dir: &Path, idx: &Index) -> Result<(), String> {
    if !idx.trusted {
        return Err("library.json could not be read; refusing to overwrite it".into());
    }
    let json = serde_json::to_vec(idx).map_err(|e| e.to_string())?;
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join(FILE);
    let tmp = dir.join(format!("{FILE}.tmp"));
    let write = || -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()
    };
    let result = write().and_then(|_| fs::rename(&tmp, &path));
    result.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("write {}: {e}", path.display())
    })
}

/// The first of FileDescription, ProductName that names a game rather than an engine,
/// a role or the exe itself; see `clean_name` for what is stripped.
pub fn pick_game_name(
    file_description: Option<&str>,
    product_name: Option<&str>,
    key: &str,
) -> Option<String> {
    let key = key.to_lowercase();
    let exe = format!("{key}.exe");
    [file_description, product_name]
        .into_iter()
        .flatten()
        .map(clean_name)
        .find(|name| {
            let lc = name.to_lowercase();
            !name.is_empty()
                && name.chars().count() <= GAME_NAME_MAX_CHARS
                && lc != key
                && lc != exe
                && !GENERIC_NAMES
                    .iter()
                    .any(|g| clean_name(g).to_lowercase() == lc)
        })
}

/// Trimmed, `™ ® ©` removed, whitespace and control characters collapsed to one space.
fn clean_name(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '™' | '®' | '©'))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Trimmed and capped at `max` chars; empty is `None`.
fn clean_text(s: Option<String>, max: usize) -> Option<String> {
    let s = s?;
    let capped: String = s.trim().chars().take(max).collect();
    let capped = capped.trim_end();
    (!capped.is_empty()).then(|| capped.to_owned())
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}

fn fill(slot: &mut Option<String>, v: Option<String>) -> bool {
    if slot.is_none() && v.is_some() {
        *slot = v;
        true
    } else {
        false
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The thumbnail file stem: 16 hex digits of FNV-1a 64 over
/// `lowercase name \0 size \0 mtime` (decimal), so an edited file gets new thumbnails.
pub fn thumb_id(file_name: &str, size: u64, modified_ms: i64) -> String {
    let s = format!("{}\0{size}\0{modified_ms}", file_name.to_lowercase());
    format!("{:016x}", fnv1a64(s.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const DAY_MS: i64 = 86_400_000;

    fn temp_dir(name: &str) -> crate::testdir::TestDir {
        crate::testdir::TestDir::at(std::env::temp_dir().join(format!(
            "dejavu-library-store-{name}-{}",
            std::process::id()
        )))
    }

    fn bad_files(d: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(d)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("library.json.bad-"))
            })
            .collect();
        v.sort();
        v
    }

    fn sample() -> Index {
        let mut i = Index::default();
        let id = game_id("eldenring", Some(r"C:\Games\ELDEN RING\eldenring.exe"));
        i.note_detected(
            &id,
            Some("ELDEN RING".into()),
            Some(r"C:\Games\ELDEN RING\eldenring.exe".into()),
            Some("icons/eldenring.png".into()),
        );
        i.assign_game("eldenring_2026-11-05_224512.mp4", &id);
        i.set_star("eldenring_2026-11-05_224512.mp4", true);
        i.set_title(
            "eldenring_2026-11-05_224512.mp4",
            Some("Malenia, first try".into()),
        );
        i.media.insert(
            clip_key("eldenring_2026-11-05_224512.mp4"),
            MediaEntry {
                size: 96 << 20,
                modified_ms: 1_793_888_911_000,
                duration_100ns: 1_670_000_000,
                width: 2560,
                height: 1440,
                fps_milli: 120_000,
                codec: "hevc".into(),
                thumbs: ThumbState::Ready,
                audio_tracks: Some(1),
                hdr: Some(false),
            },
        );
        i
    }

    #[test]
    fn empty_index_is_schema_one_and_trusted() {
        let i = Index::default();
        assert_eq!(i.schema, SCHEMA);
        assert_eq!(SCHEMA, 1);
        assert!(i.is_trusted());
        assert!(i.games.is_empty() && i.clips.is_empty() && i.media.is_empty());
    }

    #[test]
    fn missing_file_is_an_empty_trusted_index() {
        let d = temp_dir("missing");
        let i = load(&d.join("nope"));
        assert_eq!(i, Index::default());
        assert!(i.is_trusted());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn round_trip_in_a_temp_dir() {
        let d = temp_dir("round");
        let lib = d.join("library");
        let i = sample();
        save(&lib, &i).unwrap();
        assert!(lib.join("library.json").exists());
        assert!(!lib.join("library.json.tmp").exists());
        let back = load(&lib);
        assert_eq!(back, i);
        assert!(back.is_trusted());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn empty_file_shape() {
        let d = temp_dir("shape");
        save(&d, &Index::default()).unwrap();
        assert_eq!(
            fs::read_to_string(d.join("library.json")).unwrap(),
            r#"{"schema":1,"games":{},"clips":{},"media":{}}"#
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_file_is_set_aside_and_a_later_save_writes_fresh() {
        let d = temp_dir("corrupt");
        let path = d.join("library.json");
        for junk in [
            &b"{"[..],
            b"",
            b"\xff\xfe\x00garbage",
            b"[1,2,3]",
            br#"{"games":{}}"#,
        ] {
            for p in bad_files(&d) {
                fs::remove_file(p).unwrap();
            }
            fs::write(&path, junk).unwrap();
            let i = load(&d);
            assert_eq!(i, Index::default(), "{junk:?}");
            assert!(i.is_trusted());
            assert!(!path.exists(), "the bad file is renamed, not left in place");
            let bad = bad_files(&d);
            assert_eq!(bad.len(), 1, "{junk:?}");
            assert_eq!(fs::read(&bad[0]).unwrap(), junk);
            let name = bad[0].file_name().unwrap().to_str().unwrap().to_owned();
            let stamp = &name["library.json.bad-".len()..];
            assert_eq!(stamp.len(), "yyyyMMdd_HHmmss".len(), "{name}");
            assert!(stamp.chars().enumerate().all(|(n, c)| if n == 8 {
                c == '_'
            } else {
                c.is_ascii_digit()
            }));
            save(&d, &sample()).unwrap();
            assert_eq!(load(&d), sample());
            fs::remove_file(&path).unwrap();
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn two_bad_files_in_one_second_both_survive() {
        let d = temp_dir("twice");
        let path = d.join("library.json");
        fs::write(&path, b"one").unwrap();
        load(&d);
        fs::write(&path, b"two").unwrap();
        load(&d);
        let bad = bad_files(&d);
        assert_eq!(bad.len(), 2);
        let mut bodies: Vec<Vec<u8>> = bad.iter().map(|p| fs::read(p).unwrap()).collect();
        bodies.sort();
        assert_eq!(bodies, vec![b"one".to_vec(), b"two".to_vec()]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn higher_schema_is_set_aside_never_downgraded_in_place() {
        let d = temp_dir("schema2");
        let path = d.join("library.json");
        let v2 =
            br#"{"schema":2,"games":{},"clips":{"a.mp4":{"starred":true}},"media":{},"new":1}"#;
        fs::write(&path, v2).unwrap();
        let i = load(&d);
        assert_eq!(i, Index::default());
        assert!(!path.exists());
        let bad = bad_files(&d);
        assert_eq!(bad.len(), 1);
        assert_eq!(fs::read(&bad[0]).unwrap(), v2);
        save(&d, &i).unwrap();
        assert_eq!(
            fs::read(&bad[0]).unwrap(),
            v2,
            "the v2 file is kept as it was"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_gives_an_untrusted_index_that_refuses_to_save() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = temp_dir("locked");
        let path = d.join("library.json");
        save(&d, &sample()).unwrap();
        let bytes = fs::read(&path).unwrap();
        {
            let _lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            let mut i = load(&d);
            assert!(!i.is_trusted());
            assert!(i.clips.is_empty() && i.games.is_empty() && i.media.is_empty());
            i.set_star("x_2026-11-05_100000.mp4", true);
            assert!(save(&d, &i).is_err());
            assert!(bad_files(&d).is_empty(), "a read error never renames");
            assert!(!d.join("library.json.tmp").exists());
        }
        assert_eq!(fs::read(&path).unwrap(), bytes, "file bytes unchanged");
        // A later load that succeeds is trusted again.
        let i = load(&d);
        assert!(i.is_trusted());
        assert_eq!(i, sample());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_directory_in_the_way_is_untrusted_and_left_alone() {
        let d = temp_dir("dir");
        fs::create_dir_all(d.join("library.json")).unwrap();
        let i = load(&d);
        assert!(!i.is_trusted());
        assert!(save(&d, &i).is_err());
        assert!(d.join("library.json").is_dir());
        assert!(bad_files(&d).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unknown_fields_in_schema_one_are_tolerated() {
        let d = temp_dir("extra");
        fs::write(
            d.join("library.json"),
            br#"{"schema":1,"games":{"a":{"detected":"A","later":true}},"clips":{"a_2026-11-05_100000.mp4":{"starred":true}},"media":{},"extra":[]}"#,
        )
        .unwrap();
        let i = load(&d);
        assert!(i.is_trusted());
        assert!(bad_files(&d).is_empty());
        assert_eq!(i.game_name("a"), "A");
        assert!(i.clips["a_2026-11-05_100000.mp4"].starred);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn clip_keys_are_the_lowercase_file_name() {
        assert_eq!(
            clip_key("EldenRing_2026-11-05_224512.MP4"),
            "eldenring_2026-11-05_224512.mp4"
        );
        let mut i = Index::default();
        i.set_star("A_2026-11-05_100000.MP4", true);
        assert!(i.clips["a_2026-11-05_100000.mp4"].starred);
        i.set_star("a_2026-11-05_100000.mp4", false);
        assert!(
            i.clips
                .get("a_2026-11-05_100000.mp4")
                .is_none_or(|m| !m.starred)
        );
    }

    #[test]
    fn titles_are_trimmed_capped_and_empty_is_none() {
        let mut i = Index::default();
        let f = "a_2026-11-05_100000.mp4";
        i.set_title(f, Some("  Clutch  ".into()));
        assert_eq!(i.clips[f].title.as_deref(), Some("Clutch"));
        i.set_title(f, Some("   ".into()));
        assert!(i.clips.get(f).is_none_or(|m| m.title.is_none()));
        i.set_title(f, Some("é".repeat(130)));
        assert_eq!(i.clips[f].title.as_deref(), Some("é".repeat(120).as_str()));
        i.set_title(f, None);
        assert!(i.clips.get(f).is_none_or(|m| m.title.is_none()));
    }

    #[test]
    fn names_by_key_prefer_a_known_name_over_a_fallback() {
        let mut i = Index::default();
        assert!(i.names_by_key().is_empty());
        // A bare key with no name read yet, and the same process with its exe.
        i.note_detected("fsd", None, None, None);
        i.note_detected(
            &game_id("fsd", Some(r"C:\G\FSD.exe")),
            Some("Deep Rock Galactic".into()),
            None,
            None,
        );
        i.note_detected("eldenring", Some("ELDEN RING".into()), None, None);
        i.rename_game("eldenring", Some("Elden Ring".into()));
        let names = i.names_by_key();
        assert_eq!(names["fsd"], "Deep Rock Galactic");
        assert_eq!(names["eldenring"], "Elden Ring");
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn an_exe_game_keeps_the_name_its_bare_key_had() {
        let mut i = Index::default();
        // Named while its clips had no exe (1.x clips, a rename in the sidebar).
        i.note_detected("cs2", Some("Counter-Strike 2".into()), None, None);
        let exe = game_id("cs2", Some(r"D:\Steam\cs2.exe"));
        i.note_detected(&exe, None, Some(r"D:\Steam\cs2.exe".into()), None);
        assert_eq!(i.game_name(&exe), "Counter-Strike 2");
        assert_eq!(i.detected_name(&exe), "Counter-Strike 2");
        i.rename_game("cs2", Some("CS".into()));
        assert_eq!(
            i.game_name(&exe),
            "CS",
            "the bare key's rename carries over"
        );
        i.rename_game(&exe, Some("Counter-Strike".into()));
        assert_eq!(i.game_name(&exe), "Counter-Strike", "its own rename wins");
    }

    #[test]
    fn known_games_name_a_game_only_when_nothing_better_is_known() {
        let mut i = Index::default();
        // No entry, a bare key with no name, and an exe id with no name read.
        assert_eq!(i.game_name("cs2"), "Counter-Strike 2");
        i.note_detected("dota2", None, None, None);
        assert_eq!(i.game_name("dota2"), "Dota 2");
        let exe_id = game_id("r5apex", Some(r"C:\G\r5apex.exe"));
        i.note_detected(&exe_id, None, None, None);
        assert_eq!(i.game_name(&exe_id), "Apex Legends");
        assert_eq!(i.detected_name(&exe_id), "Apex Legends");
        // The exe's own name wins over the table, and a rename over both.
        i.note_detected("cs2", Some("Counter-Strike 2 Beta".into()), None, None);
        assert_eq!(i.game_name("cs2"), "Counter-Strike 2 Beta");
        i.rename_game("cs2", Some("CS".into()));
        assert_eq!(i.game_name("cs2"), "CS");
        assert_eq!(i.detected_name("cs2"), "Counter-Strike 2 Beta");
        // The table never fills `detected`: a later exe read still lands.
        assert_eq!(i.games["dota2"].detected, None);
        i.note_detected("dota2", Some("Dota 2 Reborn".into()), None, None);
        assert_eq!(i.game_name("dota2"), "Dota 2 Reborn");
        // Unknown keys keep the fallback.
        assert_eq!(i.game_name("fsd"), "Fsd");
        let names = i.names_by_key();
        assert_eq!(names["r5apex"], "Apex Legends");
        assert_eq!(names["cs2"], "CS");
    }

    #[test]
    fn game_names_follow_rename_then_detected_then_fallback() {
        assert_eq!(
            pick_game_name(Some("ELDEN RING™"), None, "eldenring").as_deref(),
            Some("ELDEN RING")
        );
        let mut i = Index::default();
        i.note_detected("eldenring", Some("ELDEN RING".into()), None, None);
        i.rename_game("eldenring", Some("Elden Ring".into()));
        assert_eq!(i.game_name("eldenring"), "Elden Ring");
        assert_eq!(
            i.detected_name("eldenring"),
            "ELDEN RING",
            "the rename aside"
        );
        assert_eq!(
            i.detected_name(&game_id("fsd", Some(r"C:\G\FSD.exe"))),
            "Fsd"
        );
        i.rename_game("eldenring", None);
        assert_eq!(i.game_name("eldenring"), "ELDEN RING");
        assert_eq!(i.game_name("zzz"), "Zzz");
        assert_eq!(i.game_name("unknown"), "Unknown app");
        assert_eq!(i.game_name("recovered"), "Recovered");
        // The fallback uses the key part of an id.
        assert_eq!(i.game_name(&game_id("fsd", Some(r"C:\G\FSD.exe"))), "Fsd");
        i.rename_game("eldenring", Some("   ".into()));
        assert_eq!(
            i.game_name("eldenring"),
            "ELDEN RING",
            "a blank rename clears it"
        );
    }

    #[test]
    fn a_clip_without_an_id_joins_the_one_game_under_its_key() {
        let mut i = Index::default();
        let cs = game_id("cs2", Some(r"D:\Steam\cs2.exe"));
        i.note_detected(&cs, Some("Counter-Strike 2".into()), None, None);
        i.assign_game("cs2_2026-11-13_140936.mp4", &cs);
        // Saved by 1.x, recovered after a crash or copied in: no game_id.
        for f in [
            "cs2_2026-11-01_100000.mp4",
            "cs2_2026-11-13_141000_emergency.mp4",
        ] {
            assert_eq!(i.clip_game(f), cs, "{f}");
            assert_eq!(i.game_name(&i.clip_game(f)), "Counter-Strike 2", "{f}");
        }
        // A key no exe was ever saved under keeps its fallback.
        assert_eq!(
            i.game_name(&i.clip_game("valorant_2026-11-01_100000.mp4")),
            "Valorant"
        );
    }

    #[test]
    fn game_ids_and_per_clip_identity() {
        assert_eq!(game_id("valorant", None), "valorant");
        assert_eq!(
            game_id("game", Some(r"C:\Games\Alpha\Game.EXE")),
            r"game|c:\games\alpha\game.exe"
        );
        assert_eq!(game_id("x", Some("")), "x");

        let mut i = Index::default();
        // shared exe name: two games both run as "game.exe"
        let a = game_id("game", Some(r"C:\Games\Alpha\game.exe"));
        let b = game_id("game", Some(r"D:\Beta\Game.exe"));
        assert_ne!(a, b);
        i.note_detected(&a, Some("Alpha".into()), None, None);
        i.assign_game("game_2026-11-05_100000.mp4", &a);
        i.note_detected(&b, Some("Beta".into()), None, None);
        i.assign_game("game_2026-11-06_100000.mp4", &b);
        assert_eq!(
            i.game_name(&i.clip_game("game_2026-11-05_100000.mp4")),
            "Alpha"
        ); // the earlier clip is not relabelled
        assert_eq!(
            i.game_name(&i.clip_game("game_2026-11-06_100000.mp4")),
            "Beta"
        );
        i.assign_game("game_2026-11-05_100000.mp4", &b);
        assert_eq!(i.clip_game("game_2026-11-05_100000.mp4"), a); // set once
        assert!(!i.note_detected(&a, Some("Other".into()), None, None));
        assert_eq!(i.game_name(&a), "Alpha"); // never overwritten
        assert_eq!(
            i.clip_game("deep_rock_2026-11-05_183310_emergency.mp4"),
            "deep_rock"
        ); // no hook: key fallback
        // Two exes under "game": a clip with no id can't pick one.
        assert_eq!(i.clip_game("game_2026-11-07_100000.mp4"), "game");
        assert_eq!(i.clip_game("My video.mp4"), "unknown");
        // A user rename applies to one game only.
        i.rename_game(&a, Some("Alpha Remastered".into()));
        assert_eq!(i.game_name(&b), "Beta");
    }

    #[test]
    fn note_detected_fills_but_never_overwrites() {
        let mut i = Index::default();
        assert!(
            i.note_detected("g", None, None, None),
            "a new entry is a change"
        );
        assert!(!i.note_detected("g", None, None, None));
        assert!(i.note_detected("g", Some("G".into()), Some(r"C:\g.exe".into()), None));
        assert!(
            i.note_detected("g", None, None, Some("icons/g.png".into())),
            "a missing icon is filled"
        );
        assert!(!i.note_detected(
            "g",
            Some("H".into()),
            Some(r"C:\h.exe".into()),
            Some("icons/h.png".into())
        ));
        assert_eq!(
            i.games["g"],
            GameEntry {
                detected: Some("G".into()),
                rename: None,
                exe: Some(r"C:\g.exe".into()),
                icon: Some("icons/g.png".into()),
            }
        );
        // A rename on its own entry is kept when detection lands later.
        i.rename_game("late", Some("Mine".into()));
        assert!(i.note_detected("late", Some("Detected".into()), None, None));
        assert_eq!(i.game_name("late"), "Mine");
    }

    #[test]
    fn forget_clip_drops_meta_and_media() {
        let mut i = sample();
        i.forget_clip("ELDENRING_2026-11-05_224512.mp4");
        assert!(i.clips.is_empty());
        assert!(i.media.is_empty());
        assert_eq!(i.games.len(), 1, "the game keeps its name for other clips");
    }

    #[test]
    fn missing_since_lifecycle() {
        let f = "eldenring_2026-11-05_224512.mp4";
        let key = clip_key(f);
        let none: HashSet<String> = HashSet::new();
        let seen: HashSet<String> = [key.clone()].into();
        let t0 = 1_793_888_911_000;

        let mut i = sample();
        i.mark_present(&seen, t0);
        assert_eq!(i.clips[&key].missing_since, None);

        // absent at day 0 -> set
        i.mark_present(&none, t0);
        assert_eq!(i.clips[&key].missing_since, Some(t0));
        // absent at day 29 -> kept, and the first sighting is not moved
        i.mark_present(&none, t0 + 29 * DAY_MS);
        assert_eq!(i.clips[&key].missing_since, Some(t0));
        // seen again -> cleared
        i.mark_present(&seen, t0 + 29 * DAY_MS);
        assert_eq!(i.clips[&key].missing_since, None);
        assert!(i.clips[&key].starred);
        assert!(i.media.contains_key(&key));

        // absent at day 30 exactly -> kept; day 31 -> dropped with its media
        i.mark_present(&none, t0);
        i.mark_present(&none, t0 + 30 * DAY_MS);
        assert!(i.clips.contains_key(&key));
        i.mark_present(&none, t0 + 31 * DAY_MS);
        assert!(!i.clips.contains_key(&key));
        assert!(!i.media.contains_key(&key));
        assert_eq!(i.games.len(), 1);

        // Present names are matched as clip keys, whatever their case.
        let mut i = sample();
        let upper: HashSet<String> = [f.to_uppercase()].into();
        i.mark_present(&upper, t0);
        assert_eq!(i.clips[&key].missing_since, None);
    }

    #[test]
    fn media_without_clip_meta_ages_out_too() {
        let mut i = Index::default();
        i.media
            .insert("a_2026-11-05_100000.mp4".into(), MediaEntry::default());
        let none = HashSet::new();
        i.mark_present(&none, 0);
        i.mark_present(&none, 29 * DAY_MS);
        assert!(i.media.contains_key("a_2026-11-05_100000.mp4"));
        i.mark_present(&none, 31 * DAY_MS);
        assert!(i.media.is_empty() && i.clips.is_empty());
    }

    #[test]
    fn pick_game_name_rules() {
        assert_eq!(
            pick_game_name(Some("ELDEN RING™"), None, "eldenring").as_deref(),
            Some("ELDEN RING")
        );
        assert_eq!(
            pick_game_name(Some("Unreal Engine"), Some("Deep Rock Galactic"), "fsd").as_deref(),
            Some("Deep Rock Galactic")
        );
        assert_eq!(
            pick_game_name(Some("valorant"), Some("  "), "valorant"),
            None
        );
        assert_eq!(pick_game_name(Some("VALORANT.EXE"), None, "valorant"), None);
        assert_eq!(pick_game_name(None, None, "x"), None);
        assert_eq!(
            pick_game_name(Some("  Counter-Strike \t 2 ® "), None, "cs2").as_deref(),
            Some("Counter-Strike 2")
        );
        assert_eq!(
            pick_game_name(
                Some("Microsoft® Windows® Operating System"),
                Some("Notepad"),
                "notepad"
            )
            .as_deref(),
            None,
            "Notepad equals the key"
        );
        assert_eq!(
            pick_game_name(
                Some("Microsoft® Windows® Operating System"),
                Some("Paint"),
                "mspaint"
            )
            .as_deref(),
            Some("Paint")
        );
        for generic in [
            "Game",
            "UNREAL ENGINE",
            "UnrealGame",
            "UE4Game",
            "Unity",
            "Unity Player",
            "Launcher",
            "Bootstrapper",
            "Application",
            "Client",
            "Main",
            "Win64",
            "Shipping",
            "DirectX",
            "©Game™",
        ] {
            assert_eq!(pick_game_name(Some(generic), None, "k"), None, "{generic}");
        }
        let long = "a".repeat(65);
        assert_eq!(
            pick_game_name(Some(&long), Some("Short"), "k").as_deref(),
            Some("Short")
        );
        let edge = "é".repeat(64);
        assert_eq!(
            pick_game_name(Some(&edge), None, "k").as_deref(),
            Some(edge.as_str())
        );
    }

    #[test]
    fn thumb_ids() {
        assert_eq!(thumb_id("A.mp4", 1, 2), thumb_id("a.mp4", 1, 2));
        assert_ne!(thumb_id("a.mp4", 1, 2), thumb_id("a.mp4", 1, 3));
        assert_ne!(thumb_id("a.mp4", 1, 2), thumb_id("a.mp4", 2, 2));
        assert_ne!(
            thumb_id("a.mp4", 12, 3),
            thumb_id("a.mp4", 1, 23),
            "fields are separated"
        );
        let id = thumb_id("a.mp4", 1, 2);
        assert_eq!(id.len(), 16);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        // FNV-1a 64 of the empty string is the offset basis.
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(
            thumb_id("a.mp4", 1, 2),
            format!("{:016x}", fnv1a64(b"a.mp4\x001\x002"))
        );
    }

    #[test]
    fn stage_2_media_entries_are_stale_until_probed() {
        let old = r#"{"schema":1,"media":{"a.mp4":{"size":5,"modifiedMs":6,"duration100ns":7,"width":1,"height":2,"fpsMilli":3,"codec":"av01","thumbs":"ready"}}}"#;
        let i: Index = serde_json::from_str(old).unwrap();
        let m = &i.media["a.mp4"];
        assert_eq!((m.audio_tracks, m.hdr), (None, None));
        assert!(m.needs_probe());
        // Zero and false are real values, never stale, and survive a round trip.
        let probed = MediaEntry {
            audio_tracks: Some(0),
            hdr: Some(false),
            ..m.clone()
        };
        assert!(!probed.needs_probe());
        let json = serde_json::to_string(&probed).unwrap();
        let back: MediaEntry = serde_json::from_str(&json).unwrap();
        assert_eq!((back.audio_tracks, back.hdr), (Some(0), Some(false)));
        assert!(!back.needs_probe());
        // An unprobed entry writes neither key, so an old file stays as it was.
        let json = serde_json::to_string(m).unwrap();
        assert!(
            !json.contains("audioTracks") && !json.contains("hdr"),
            "{json}"
        );
    }
}
