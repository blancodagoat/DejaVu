//! App paths, shared byte for byte with 1.4 (`AppInfo.cs`).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_RoamingAppData, FOLDERID_Videos, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath,
};
use windows::core::GUID;

use crate::com::lock;

const NAME: &str = "DejaVu";

static RENAMED_TO: Mutex<Option<PathBuf>> = Mutex::new(None);

/// SelfTidy renamed the running exe; `current_exe` keeps reporting the old name.
pub fn note_renamed(path: PathBuf) {
    *lock(&RENAMED_TO) = Some(path);
}

/// The running executable, never canonicalised.
pub fn exe_path() -> PathBuf {
    lock(&RENAMED_TO)
        .clone()
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from(format!("{NAME}.exe")))
}

/// `known\leaf...`, or `exe_dir\leaf...` when the known folder is unregistered:
/// a relative path would resolve against the CWD, which for autostart is System32.
pub fn known_or_exe_dir(known: &str, exe_dir: &Path, leaf: &[&str]) -> PathBuf {
    let mut p = if known.is_empty() {
        exe_dir.to_path_buf()
    } else {
        PathBuf::from(known)
    };
    p.extend(leaf);
    p
}

fn known(id: &GUID, leaf: &[&str]) -> PathBuf {
    let path = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }
        .map(|p| unsafe {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        })
        .unwrap_or_default();
    let exe = exe_path();
    known_or_exe_dir(&path, exe.parent().unwrap_or(Path::new("")), leaf)
}

/// `DEJAVU_DATA_DIR` verbatim when set and non-empty, else `%APPDATA%\DejaVu`. Tests point
/// it at a temp dir so `config.json` and `log.txt` (which follow it) stay untouched.
pub fn data_dir() -> PathBuf {
    match std::env::var_os("DEJAVU_DATA_DIR") {
        Some(custom) if !custom.is_empty() => PathBuf::from(custom),
        _ => known(&FOLDERID_RoamingAppData, &[NAME]),
    }
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn log_path() -> PathBuf {
    data_dir().join("log.txt")
}

/// The window's placement, volume and mute (2.0 only; config.json keeps 1.4's schema).
pub fn window_state_path() -> PathBuf {
    data_dir().join("window.json")
}

/// `library.json` and the game icons: user data, so it roams with config.json.
pub fn library_dir() -> PathBuf {
    data_dir().join("library")
}

/// Posters and hover strips: a cache, so it stays local (`%LOCALAPPDATA%\DejaVu\thumbs`),
/// or `DEJAVU_DATA_DIR\thumbs` when that is set so tests never touch the real cache.
pub fn thumbs_dir() -> PathBuf {
    match std::env::var_os("DEJAVU_DATA_DIR") {
        Some(custom) if !custom.is_empty() => PathBuf::from(custom).join("thumbs"),
        _ => known(&FOLDERID_LocalAppData, &[NAME, "thumbs"]),
    }
}

/// Cached measurement results (`dejavu-probe shrinkstat`): local, beside the buffer but never
/// in it (`%LOCALAPPDATA%\DejaVu\bench-cache`), or `DEJAVU_DATA_DIR\bench-cache` when that
/// is set.
pub fn bench_cache_dir() -> PathBuf {
    match std::env::var_os("DEJAVU_DATA_DIR") {
        Some(custom) if !custom.is_empty() => PathBuf::from(custom).join("bench-cache"),
        _ => known(&FOLDERID_LocalAppData, &[NAME, "bench-cache"]),
    }
}

/// `prefs.json`: the app's own preferences (the shrink switch) beside `config.json`,
/// which stays byte-identical to 1.4's.
pub fn prefs_path() -> PathBuf {
    data_dir().join("prefs.json")
}

/// `shrink.json`: what the background shrink did with each clip. Local, beside the
/// buffer (`%LOCALAPPDATA%\DejaVu\shrink.json`), or `DEJAVU_DATA_DIR\shrink.json` when
/// that is set so tests never touch the real state.
pub fn shrink_state_path() -> PathBuf {
    match std::env::var_os("DEJAVU_DATA_DIR") {
        Some(custom) if !custom.is_empty() => PathBuf::from(custom).join("shrink.json"),
        _ => known(&FOLDERID_LocalAppData, &[NAME, "shrink.json"]),
    }
}

/// `DEJAVU_BUFFER_DIR` verbatim when set and non-empty, else `%LOCALAPPDATA%\DejaVu\buffer`.
pub fn buffer_dir() -> PathBuf {
    match std::env::var_os("DEJAVU_BUFFER_DIR") {
        Some(custom) if !custom.is_empty() => PathBuf::from(custom),
        _ => known(&FOLDERID_LocalAppData, &[NAME, "buffer"]),
    }
}

pub fn quarantine_dir() -> PathBuf {
    quarantine_dir_of(&buffer_dir())
}

/// The sibling `<buffer>-quarantine`.
pub fn quarantine_dir_of(buffer: &Path) -> PathBuf {
    let mut s = buffer.as_os_str().to_owned();
    s.push("-quarantine");
    PathBuf::from(s)
}

/// `Videos\DejaVu`
pub fn default_save_root() -> PathBuf {
    known(&FOLDERID_Videos, &[NAME])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env changes are process-wide: these tests take turns.
    static ENV: Mutex<()> = Mutex::new(());

    /// Sets `DEJAVU_DATA_DIR` for the guard's life, then puts the old value back.
    struct DataDir(Option<std::ffi::OsString>);

    impl DataDir {
        fn set(value: &str) -> DataDir {
            let old = std::env::var_os("DEJAVU_DATA_DIR");
            // SAFETY: every test that touches this variable holds `ENV`.
            unsafe { std::env::set_var("DEJAVU_DATA_DIR", value) };
            DataDir(old)
        }
    }

    impl Drop for DataDir {
        fn drop(&mut self) {
            // SAFETY: as in `set`.
            unsafe {
                match self.0.take() {
                    Some(v) => std::env::set_var("DEJAVU_DATA_DIR", v),
                    None => std::env::remove_var("DEJAVU_DATA_DIR"),
                }
            }
        }
    }

    #[test]
    fn data_dir_override_moves_config_and_log() {
        let _env = lock(&ENV);
        let _dir = DataDir::set(r"D:\Temp\dejavu data\x");
        assert_eq!(data_dir(), PathBuf::from(r"D:\Temp\dejavu data\x"));
        assert_eq!(
            config_path(),
            PathBuf::from(r"D:\Temp\dejavu data\x\config.json")
        );
        assert_eq!(log_path(), PathBuf::from(r"D:\Temp\dejavu data\x\log.txt"));
        assert_eq!(
            window_state_path(),
            PathBuf::from(r"D:\Temp\dejavu data\x\window.json")
        );
    }

    #[test]
    fn empty_data_dir_override_is_the_appdata_default() {
        let _env = lock(&ENV);
        let _dir = DataDir::set("");
        let expected = known(&FOLDERID_RoamingAppData, &[NAME]);
        assert_eq!(data_dir(), expected);
        assert!(data_dir().ends_with("DejaVu"));
        assert_eq!(config_path(), expected.join("config.json"));
    }

    #[test]
    fn library_and_thumbs_follow_the_data_dir_override() {
        let _env = lock(&ENV);
        let _dir = DataDir::set(r"D:\Temp\dejavu data\x");
        assert_eq!(
            library_dir(),
            PathBuf::from(r"D:\Temp\dejavu data\x\library")
        );
        assert_eq!(thumbs_dir(), PathBuf::from(r"D:\Temp\dejavu data\x\thumbs"));
    }

    #[test]
    fn library_is_roaming_and_thumbs_are_local_by_default() {
        let _env = lock(&ENV);
        let _dir = DataDir::set("");
        assert_eq!(
            library_dir(),
            known(&FOLDERID_RoamingAppData, &[NAME]).join("library")
        );
        assert_eq!(
            thumbs_dir(),
            known(&FOLDERID_LocalAppData, &[NAME, "thumbs"])
        );
        assert!(thumbs_dir().ends_with(r"DejaVu\thumbs"));
        assert_ne!(thumbs_dir().parent(), library_dir().parent());
    }
}
