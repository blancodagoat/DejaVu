//! `prefs.json`: the app's own preferences that `config.json` (shared byte for byte with
//! 1.4) must not grow. Stage 3 keeps the shrink switch here and the line before which
//! clips count as "saved before re-encoding was turned on".
//!
//! `{"schema":1,"shrinkClips":true,"shrinkSince":"2026-11-20T21:04:11"}`, local naive
//! time. Keys this build does not know are kept on save, so a later stage can add its
//! own. A missing file gives the defaults; a file that exists but can't be read or
//! parsed gives the defaults *untrusted*, and `save` refuses to overwrite it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use serde_json::{Map, Value};

pub const SCHEMA: u64 = 1;
const FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    pub shrink_clips: bool,
    /// When the shrink service first started; never moves afterwards.
    pub shrink_since: Option<NaiveDateTime>,
    /// Every key of the file as read, written back under ours.
    extra: Map<String, Value>,
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs {
            shrink_clips: true,
            shrink_since: None,
            extra: Map::new(),
        }
    }
}

/// Reads `path`: the prefs and whether they may be saved over the file.
pub fn load(path: &Path) -> (Prefs, bool) {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Prefs::default(), true),
        Err(e) => {
            crate::log::write(&format!("prefs.json could not be read ({e})"));
            return (Prefs::default(), false);
        }
    };
    match parse(&bytes) {
        Some(p) => (p, true),
        None => {
            crate::log::write("prefs.json unreadable; using the defaults and not saving");
            (Prefs::default(), false)
        }
    }
}

fn parse(bytes: &[u8]) -> Option<Prefs> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let Value::Object(map) = serde_json::from_slice::<Value>(bytes).ok()? else {
        return None;
    };
    if map.get("schema").and_then(Value::as_u64) != Some(SCHEMA) {
        return None;
    }
    let shrink_clips = match map.get("shrinkClips") {
        None => true,
        Some(v) => v.as_bool()?,
    };
    let shrink_since = match map.get("shrinkSince") {
        None | Some(Value::Null) => None,
        Some(v) => Some(NaiveDateTime::parse_from_str(v.as_str()?, FORMAT).ok()?),
    };
    Some(Prefs {
        shrink_clips,
        shrink_since,
        extra: map,
    })
}

/// Writes `p` through `<path>.tmp`, then renames.
pub fn save(path: &Path, p: &Prefs) -> Result<(), String> {
    let mut map = p.extra.clone();
    map.insert("schema".into(), Value::from(SCHEMA));
    map.insert("shrinkClips".into(), Value::from(p.shrink_clips));
    match p.shrink_since {
        Some(t) => map.insert(
            "shrinkSince".into(),
            Value::from(t.format(FORMAT).to_string()),
        ),
        None => map.remove("shrinkSince"),
    };
    let json = serde_json::to_vec(&Value::Object(map)).map_err(|e| e.to_string())?;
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
    write().and_then(|_| fs::rename(&tmp, path)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("write {}: {e}", path.display())
    })
}

/// `save` only when the read was trusted.
pub fn save_trusted(path: &Path, p: &Prefs, trusted: bool) -> Result<(), String> {
    if !trusted {
        return Err("prefs.json could not be read; refusing to overwrite it".into());
    }
    save(path, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(test: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dejavu-prefs-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, FORMAT).unwrap()
    }

    #[test]
    fn prefs_defaults_when_missing() {
        let d = dir("missing");
        let (p, trusted) = load(&d.join("prefs.json"));
        assert!(trusted);
        assert!(p.shrink_clips);
        assert_eq!(p.shrink_since, None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn prefs_round_trip_with_since() {
        let d = dir("round");
        let path = d.join("prefs.json");
        let p = Prefs {
            shrink_clips: false,
            shrink_since: Some(at("2026-11-20T21:04:11")),
            ..Prefs::default()
        };
        save(&path, &p).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"schema":1,"shrinkClips":false,"shrinkSince":"2026-11-20T21:04:11"}"#
        );
        let (back, trusted) = load(&path);
        assert!(trusted);
        assert!(!back.shrink_clips);
        assert_eq!(back.shrink_since, Some(at("2026-11-20T21:04:11")));
        assert!(!path.with_extension("json.tmp").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn prefs_unknown_key_kept_on_save() {
        let d = dir("unknown");
        let path = d.join("prefs.json");
        fs::write(
            &path,
            r#"{"schema":1,"shrinkClips":true,"stage4":{"tracks":3}}"#,
        )
        .unwrap();
        let (mut p, trusted) = load(&path);
        assert!(trusted);
        p.shrink_clips = false;
        save_trusted(&path, &p, trusted).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["stage4"]["tracks"], 3);
        assert_eq!(v["shrinkClips"], false);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn prefs_corrupt_is_untrusted() {
        let d = dir("corrupt");
        let path = d.join("prefs.json");
        for bad in [
            "{not json",
            r#"{"schema":2,"shrinkClips":false}"#,
            r#"{"schema":1,"shrinkClips":"yes"}"#,
            r#"{"schema":1,"shrinkSince":"yesterday"}"#,
            "[]",
        ] {
            fs::write(&path, bad).unwrap();
            let (p, trusted) = load(&path);
            assert!(!trusted, "{bad}");
            assert_eq!(p, Prefs::default(), "{bad}");
            assert!(save_trusted(&path, &p, trusted).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad, "overwritten");
        }
        let _ = fs::remove_dir_all(&d);
    }
}
