//! The shrink state: `shrink.json` under the local data dir. It records what the
//! background shrink did with each clip (so a clip is tried once, and a shrunk clip is
//! never shrunk again) and the originals whose trip to the Recycle Bin is still pending.
//!
//! Like `library.json` it is never trusted blindly: `load` never fails, a corrupt or newer
//! file is set aside as `shrink.json.bad-<stamp>`, and a file that exists but could not be
//! read gives an untrusted store that `save` refuses.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

pub const SCHEMA: u32 = 1;

/// What the shrink did with one clip.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    /// Replaced by a verified re-encode.
    #[serde(rename_all = "camelCase")]
    Shrunk {
        from_bytes: u64,
        to_bytes: u64,
        vmaf_min: f64,
        crf: u8,
    },
    /// Re-encoded, but the new file failed verification; the original stays.
    Rejected { reason: String },
    /// Not worth a try (already small, cloud-only, no decoder, ...).
    Skipped { reason: String },
    /// The attempt itself failed (decode error, disk full, ...).
    Failed { reason: String },
    /// Made from a shrunk clip (a trim): never shrunk.
    Derived,
}

/// One clip's record, valid while the file's size and mtime match it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub size: u64,
    pub modified_ms: i64,
    pub outcome: Outcome,
    pub attempts: u32,
    /// Local wall time of the outcome.
    #[serde(with = "local_time")]
    pub at: NaiveDateTime,
}

/// The whole of `shrink.json`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ShrinkStore {
    pub schema: u32,
    /// Keyed by `library_store::clip_key`.
    #[serde(default)]
    pub clips: BTreeMap<String, Entry>,
    /// Full paths of `.original.mp4` files on their way to the Recycle Bin.
    #[serde(default)]
    pub recycle_pending: Vec<String>,
    /// True when the file exists but could not be read: `save` then refuses.
    #[serde(skip)]
    untrusted: bool,
}

impl Default for ShrinkStore {
    fn default() -> ShrinkStore {
        ShrinkStore {
            schema: SCHEMA,
            clips: BTreeMap::new(),
            recycle_pending: Vec::new(),
            untrusted: false,
        }
    }
}

impl ShrinkStore {
    /// Whether `save` may write this store.
    pub fn is_trusted(&self) -> bool {
        !self.untrusted
    }

    /// The entry for `key` if it still describes the file. An entry whose size or mtime
    /// no longer match is stale, except a `Shrunk` one, which matches the new file: its
    /// `to_bytes` and the original's mtime (the replace keeps it).
    pub fn get_current(&self, key: &str, size: u64, modified_ms: i64) -> Option<&Entry> {
        let e = self.clips.get(key)?;
        let want = match e.outcome {
            Outcome::Shrunk { to_bytes, .. } => to_bytes,
            _ => e.size,
        };
        (size == want && modified_ms == e.modified_ms).then_some(e)
    }

    /// How many clips were shrunk, and the bytes that saved.
    pub fn totals(&self) -> (u32, u64) {
        self.clips
            .values()
            .fold((0u32, 0u64), |(n, saved), e| match e.outcome {
                Outcome::Shrunk {
                    from_bytes,
                    to_bytes,
                    ..
                } => (
                    n.saturating_add(1),
                    saved.saturating_add(from_bytes.saturating_sub(to_bytes)),
                ),
                _ => (n, saved),
            })
    }
}

/// Reads `path`. Never fails; see the module notes.
pub fn load(path: &Path) -> ShrinkStore {
    let name = file_name(path);
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ShrinkStore::default(),
        Err(e) => {
            crate::log::write(&format!(
                "{name} could not be read ({e}); not saving the shrink state until it can"
            ));
            return untrusted();
        }
    };
    match parse(&bytes) {
        Ok(s) => s,
        Err(e) => {
            crate::log::write(&format!(
                "{name} unreadable ({e}); starting a fresh shrink state"
            ));
            match set_aside(path) {
                Ok(_) => ShrinkStore::default(),
                Err(re) => {
                    // Still in place: a save would overwrite it, so refuse saves instead.
                    crate::log::write(&format!(
                        "{name} could not be set aside ({re}); not saving the shrink state"
                    ));
                    untrusted()
                }
            }
        }
    }
}

fn untrusted() -> ShrinkStore {
    ShrinkStore {
        untrusted: true,
        ..ShrinkStore::default()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "shrink.json".into())
}

fn parse(bytes: &[u8]) -> Result<ShrinkStore, String> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let s: ShrinkStore = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if s.schema != SCHEMA {
        return Err(format!("schema {} is not {SCHEMA}", s.schema));
    }
    Ok(s)
}

/// Renames the file to `<name>.bad-<yyyyMMdd_HHmmss>`, with `_N` on a clash.
fn set_aside(path: &Path) -> std::io::Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let base = format!("{}.bad-{stamp}", file_name(path));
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

/// Writes `path` through `<path>.tmp`, then renames. Refused for an untrusted store.
pub fn save(path: &Path, s: &ShrinkStore) -> Result<(), String> {
    save_with(path, s, &|from, to| fs::rename(from, to))
}

/// `save` with the final rename of the flushed `<path>.tmp` onto `path` done by
/// `publish`. The app passes a write-through rename (`swap::publish_file`): the swap
/// journal must be on disk before the rename it covers.
pub fn save_with(
    path: &Path,
    s: &ShrinkStore,
    publish: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    if s.untrusted {
        return Err(format!(
            "{} could not be read; refusing to overwrite it",
            file_name(path)
        ));
    }
    let json = serde_json::to_vec(s).map_err(|e| e.to_string())?;
    let dir = path.parent().unwrap_or(Path::new(""));
    if !dir.as_os_str().is_empty() {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let write = || -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()
    };
    write().and_then(|_| publish(&tmp, path)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("write {}: {e}", path.display())
    })
}

/// `NaiveDateTime` as `2026-11-06T23:04:05.123` (chrono's serde feature is off).
mod local_time {
    use chrono::NaiveDateTime;
    use serde::{Deserialize, Deserializer, Serializer};

    const FMT: &str = "%Y-%m-%dT%H:%M:%S%.3f";

    pub fn serialize<S: Serializer>(t: &NaiveDateTime, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&t.format(FMT).to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveDateTime, D::Error> {
        let s = String::deserialize(d)?;
        NaiveDateTime::parse_from_str(&s, FMT)
            .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S"))
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(test: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("dejavu-shrink-store-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn at() -> NaiveDateTime {
        NaiveDateTime::parse_from_str("2026-11-06T23:04:05.123", "%Y-%m-%dT%H:%M:%S%.3f").unwrap()
    }

    fn entry(size: u64, modified_ms: i64, outcome: Outcome) -> Entry {
        Entry {
            size,
            modified_ms,
            outcome,
            attempts: 1,
            at: at(),
        }
    }

    fn shrunk(from: u64, to: u64) -> Outcome {
        Outcome::Shrunk {
            from_bytes: from,
            to_bytes: to,
            vmaf_min: 95.5,
            crf: 32,
        }
    }

    fn sample() -> ShrinkStore {
        let mut s = ShrinkStore::default();
        s.clips
            .insert("a.mp4".into(), entry(1000, 5, shrunk(1000, 600)));
        s.clips.insert(
            "b.mp4".into(),
            entry(
                2000,
                6,
                Outcome::Rejected {
                    reason: "vmaf".into(),
                },
            ),
        );
        s.clips.insert(
            "c.mp4".into(),
            entry(
                3000,
                7,
                Outcome::Skipped {
                    reason: "small".into(),
                },
            ),
        );
        s.clips.insert(
            "d.mp4".into(),
            entry(
                4000,
                8,
                Outcome::Failed {
                    reason: "disk".into(),
                },
            ),
        );
        s.clips
            .insert("e.mp4".into(), entry(500, 9, Outcome::Derived));
        s.clips
            .insert("f.mp4".into(), entry(900, 10, shrunk(900, 300)));
        s.recycle_pending
            .push(r"D:\Clips\a.original.mp4".to_string());
        s
    }

    #[test]
    fn round_trip() {
        let d = dir("round");
        let p = d.join("shrink.json");
        let s = sample();
        save(&p, &s).unwrap();
        assert!(!d.join("shrink.json.tmp").exists());
        let back = load(&p);
        assert_eq!(back, s);
        assert!(back.is_trusted());
        assert_eq!(back.schema, SCHEMA);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn save_with_publishes_the_whole_temp_file() {
        let d = dir("publish");
        let p = d.join("shrink.json");
        let s = sample();
        let seen = std::cell::RefCell::new(Vec::new());
        save_with(&p, &s, &|from, to| {
            // The temp file is complete and closed when it is handed over.
            assert_eq!(parse(&fs::read(from)?).unwrap(), s);
            seen.borrow_mut()
                .push((from.to_path_buf(), to.to_path_buf()));
            fs::rename(from, to)
        })
        .unwrap();
        assert_eq!(
            seen.into_inner(),
            vec![(d.join("shrink.json.tmp"), p.clone())]
        );
        assert_eq!(load(&p), s);
        // A failed publish leaves no temp file and reports the path.
        let e = save_with(&p, &s, &|_, _| Err(std::io::Error::other("no"))).unwrap_err();
        assert!(e.contains("shrink.json"), "{e}");
        assert!(!d.join("shrink.json.tmp").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_file_is_an_empty_trusted_store() {
        let d = dir("missing");
        let s = load(&d.join("shrink.json"));
        assert_eq!(s, ShrinkStore::default());
        assert!(s.is_trusted());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn get_current_stale_and_fresh() {
        let s = sample();
        // Shrunk matches the new file's size, not the original's.
        assert!(s.get_current("a.mp4", 600, 5).is_some());
        assert!(s.get_current("a.mp4", 1000, 5).is_none());
        assert!(s.get_current("a.mp4", 600, 99).is_none());
        // Every other outcome matches the recorded size and mtime.
        assert!(s.get_current("b.mp4", 2000, 6).is_some());
        assert!(s.get_current("b.mp4", 2001, 6).is_none());
        assert!(s.get_current("b.mp4", 2000, 7).is_none());
        assert!(s.get_current("e.mp4", 500, 9).is_some());
        assert!(s.get_current("e.mp4", 501, 9).is_none());
        assert!(s.get_current("nope.mp4", 1, 1).is_none());
    }

    #[test]
    fn totals_count_shrunk_only() {
        assert_eq!(sample().totals(), (2, 400 + 600));
        assert_eq!(ShrinkStore::default().totals(), (0, 0));
    }

    #[test]
    fn corrupt_file_is_set_aside() {
        let d = dir("corrupt");
        let p = d.join("shrink.json");
        fs::write(&p, b"{ not json").unwrap();
        let s = load(&p);
        assert_eq!(s, ShrinkStore::default());
        assert!(s.is_trusted());
        assert!(!p.exists());
        let bad: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("shrink.json.bad-"))
            .collect();
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(fs::read(d.join(&bad[0])).unwrap(), b"{ not json");
        // A fresh store saves over the empty slot.
        save(&p, &sample()).unwrap();
        assert_eq!(load(&p), sample());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn newer_schema_is_set_aside() {
        let d = dir("newer");
        let p = d.join("shrink.json");
        fs::write(&p, br#"{"schema":2,"clips":{}}"#).unwrap();
        assert_eq!(load(&p), ShrinkStore::default());
        assert!(!p.exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unreadable_file_is_untrusted_and_never_overwritten() {
        let d = dir("unreadable");
        // A directory where the file should be: reading it fails with something other
        // than NotFound.
        let p = d.join("shrink.json");
        fs::create_dir_all(&p).unwrap();
        let s = load(&p);
        assert!(!s.is_trusted());
        assert!(save(&p, &s).is_err());
        assert!(p.is_dir());
        let _ = fs::remove_dir_all(&d);
    }
}
