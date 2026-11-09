//! Stale-copy self-tidy (port of `SelfTidy.cs` `Run`).
//!
//! A browser re-download lands as "DejaVu (1).exe" next to the stale one, and the
//! folder fills with numbered duplicates the user launches at random. On launch (first
//! instance only: a running old copy holds the single-instance mutex, and its file
//! couldn't be deleted anyway) stale same-name siblings are deleted and the running exe
//! sheds its " (N)" suffix: a running exe can be renamed, just not deleted. Siblings with
//! a NEWER file version are left alone.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use dejavu_core::selftidy::{eq_ignore_case, is_duplicate, should_delete, strip_copy_suffix};
use dejavu_core::version::NetVersion;
use dejavu_win::paths;
use windows::Win32::Storage::FileSystem::{
    DeleteFileW, FILE_VER_GET_LOCALISED, FILE_VER_GET_NEUTRAL, GetFileVersionInfoExW,
    GetFileVersionInfoSizeExW, MOVEFILE_COPY_ALLOWED, MoveFileExW, VerQueryValueW,
};
use windows::core::{HSTRING, PCWSTR};

/// Best effort: tidying must never block startup.
pub fn run() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = dejavu_core::panic::contained("self-tidy", || {
        if let Some(renamed) = tidy(&exe, read_version) {
            paths::note_renamed(renamed);
        }
    });
}

/// Deletes stale duplicates of `exe` beside it and drops its copy suffix. Returns the
/// new path when `exe` was renamed.
fn tidy(exe: &Path, version_of: impl Fn(&Path) -> Option<NetVersion>) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let file_name = exe.file_name()?.to_str()?;
    let name = exe.file_stem()?.to_str()?;
    let base = strip_copy_suffix(name);
    let ours = version_of(exe);

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            // Plain files only, as Directory.EnumerateFiles(dir, base + "*.exe").
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let other_name = entry.file_name();
            let Some(other_name) = other_name.to_str() else {
                continue;
            };
            let Some(other) = exe_stem(other_name) else {
                continue;
            };
            if !starts_with_ignore_case(other, base) || eq_ignore_case(other_name, file_name) {
                continue;
            }
            // Exactly "base.exe" or "base (N).exe": "DejaVu-self-contained.exe" is a
            // different artifact, not a duplicate of "DejaVu.exe".
            let path = dir.join(other_name);
            if !is_duplicate(other, base) || !should_delete(version_of(&path), ours) {
                continue;
            }
            // Locked by a scanner; the next launch retries.
            let _ = unsafe { DeleteFileW(&HSTRING::from(path.as_path())) };
        }
    }

    if name != base {
        let target = dir.join(format!("{base}.exe"));
        if !target.exists() {
            // Never replaces: MoveFileEx without MOVEFILE_REPLACE_EXISTING, as File.Move.
            let moved = unsafe {
                MoveFileExW(
                    &HSTRING::from(exe),
                    &HSTRING::from(target.as_path()),
                    MOVEFILE_COPY_ALLOWED,
                )
            };
            if moved.is_ok() {
                return Some(target);
            }
        }
    }
    None
}

/// The stem of `name` when it ends in ".exe" (any case).
fn exe_stem(name: &str) -> Option<&str> {
    let dot = name.len().checked_sub(4)?;
    let ext = name.get(dot..)?;
    ext.eq_ignore_ascii_case(".exe").then(|| &name[..dot])
}

fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    let n = prefix.chars().count();
    let head: String = s.chars().take(n).collect();
    head.chars().count() == n && eq_ignore_case(&head, prefix)
}

/// .NET `FileVersionInfo.GetVersionInfo(path).FileVersion` parsed with `Version.TryParse`;
/// `None` on any failure (1.4 then used `new Version(0, 0)`).
fn read_version(path: &Path) -> Option<NetVersion> {
    NetVersion::parse(&read_version_string(path)?)
}

/// .NET `FileVersionInfo.FileVersion`: `GetFileVersionInfoEx` with the same flags, then
/// the StringFileInfo `FileVersion` value.
fn read_version_string(path: &Path) -> Option<String> {
    let file = HSTRING::from(path);
    unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeExW(FILE_VER_GET_LOCALISED, &file, &mut handle);
        if size == 0 {
            return None;
        }
        // u64 storage keeps the block aligned for the WORD/DWORD reads below.
        let mut block = vec![0u64; (size as usize).div_ceil(8)];
        let data = block.as_mut_ptr().cast::<c_void>();
        GetFileVersionInfoExW(
            FILE_VER_GET_LOCALISED | FILE_VER_GET_NEUTRAL,
            &file,
            None,
            size,
            data,
        )
        .ok()?;
        file_version_string(data)
    }
}

/// The `FileVersion` string, trying code pages in .NET's order: the first
/// `\VarFileInfo\Translation` entry (default 040904E4), then 040904B0, 040904E4 and
/// 04090000, each skipped when it equals the first.
///
/// # Safety
/// `data` is a block filled by `GetFileVersionInfoExW`.
unsafe fn file_version_string(data: *const c_void) -> Option<String> {
    let lcid = unsafe { translation(data) };
    if let Some(v) = unsafe { string_value(data, &format!("{lcid:08X}")) } {
        return Some(v);
    }
    // Mirrors the nesting in FileVersionInfo.Windows.cs: each fallback runs only when
    // the first lookup was not already that code page.
    if lcid == 0x040904B0 {
        return None;
    }
    if let Some(v) = unsafe { string_value(data, "040904B0") } {
        return Some(v);
    }
    if lcid == 0x040904E4 {
        return None;
    }
    if let Some(v) = unsafe { string_value(data, "040904E4") } {
        return Some(v);
    }
    if lcid == 0x04090000 {
        return None;
    }
    unsafe { string_value(data, "04090000") }
}

/// `(lang << 16) | codepage` of the first translation, or 0x040904E4 without one.
unsafe fn translation(data: *const c_void) -> u32 {
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let found = unsafe {
        VerQueryValueW(
            data,
            &HSTRING::from("\\VarFileInfo\\Translation"),
            &mut ptr,
            &mut len,
        )
    };
    if !found.as_bool() || ptr.is_null() || len < 4 {
        return 0x040904E4;
    }
    let words = ptr.cast::<u16>();
    let (lang, codepage) = unsafe { (words.read_unaligned(), words.add(1).read_unaligned()) };
    (u32::from(lang) << 16) | u32::from(codepage)
}

/// `\StringFileInfo\{codepage}\FileVersion`, or `None` when it is missing or empty.
unsafe fn string_value(data: *const c_void, codepage: &str) -> Option<String> {
    let key = HSTRING::from(format!("\\StringFileInfo\\{codepage}\\FileVersion"));
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let found = unsafe { VerQueryValueW(data, &key, &mut ptr, &mut len) };
    if !found.as_bool() || ptr.is_null() {
        return None;
    }
    // .NET reads it as a NUL-terminated string, ignoring the reported length.
    let value = unsafe { PCWSTR(ptr.cast::<u16>()).to_string() }.ok()?;
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!(
                "dejavu-selftidy-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        /// Creates `name` holding `content` (the fake version reader keys on it).
        fn put(&self, name: &str, content: &str) -> PathBuf {
            let p = self.0.join(name);
            fs::write(&p, content).unwrap();
            p
        }

        fn names(&self) -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Reads the file's content as its version string.
    fn fake(path: &Path) -> Option<NetVersion> {
        NetVersion::parse(&fs::read_to_string(path).ok()?)
    }

    #[test]
    fn exe_stems() {
        assert_eq!(exe_stem("DejaVu (1).exe"), Some("DejaVu (1)"));
        assert_eq!(exe_stem("DejaVu.EXE"), Some("DejaVu"));
        assert_eq!(exe_stem("DejaVu.exex"), None);
        assert_eq!(exe_stem("DejaVu.exe.txt"), None);
        assert_eq!(exe_stem("exe"), None);
        assert_eq!(exe_stem(".exe"), Some(""));
        assert!(starts_with_ignore_case("dejavu (2)", "DejaVu"));
        assert!(!starts_with_ignore_case("Deja", "DejaVu"));
    }

    #[test]
    fn beta_copy_deletes_older_and_renames() {
        let t = TempDir::new("rename");
        t.put("DejaVu.exe", "1.4.0.0");
        let me = t.put("DejaVu (1).exe", "1.99.1.0");
        t.put("dejavu (2).exe", "1.99.1.0");
        t.put("DejaVu (3).exe", "garbage");
        t.put("DejaVu (4).exe", "2.0.0.0");
        t.put("DejaVu-self-contained.exe", "1.0.0.0");
        t.put("DejaVu (1) (2).exe", "1.0.0.0");
        t.put("DejaVu.txt", "1.0.0.0");
        t.put("DejaVu (5).exe.bak", "1.0.0.0");
        t.put("Other.exe", "1.0.0.0");
        fs::create_dir(t.0.join("DejaVu (6).exe")).unwrap();

        let renamed = tidy(&me, fake);

        assert_eq!(renamed, Some(t.0.join("DejaVu.exe")));
        assert_eq!(
            t.names(),
            [
                "DejaVu (1) (2).exe",
                "DejaVu (4).exe",
                "DejaVu (5).exe.bak",
                "DejaVu (6).exe",
                "DejaVu-self-contained.exe",
                "DejaVu.exe",
                "DejaVu.txt",
                "Other.exe",
            ]
        );
        assert_eq!(
            fs::read_to_string(t.0.join("DejaVu.exe")).unwrap(),
            "1.99.1.0"
        );
    }

    #[test]
    fn newer_base_survives_and_blocks_rename() {
        let t = TempDir::new("newer");
        t.put("DejaVu.exe", "2.0.0.0");
        let me = t.put("DejaVu (1).exe", "1.99.1.0");

        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["DejaVu (1).exe", "DejaVu.exe"]);
        assert_eq!(
            fs::read_to_string(t.0.join("DejaVu.exe")).unwrap(),
            "2.0.0.0"
        );
    }

    #[test]
    fn older_build_never_deletes_a_beta() {
        // 1.4 started from DejaVu.exe with a beta beside it: 1.99 > 1.4.
        let t = TempDir::new("reverse");
        let me = t.put("DejaVu.exe", "1.4.0.0");
        t.put("DejaVu (1).exe", "1.99.1.0");

        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["DejaVu (1).exe", "DejaVu.exe"]);
    }

    #[test]
    fn unreadable_own_version_keeps_versioned_siblings() {
        let t = TempDir::new("noversion");
        let me = t.put("DejaVu.exe", "none");
        t.put("DejaVu (1).exe", "1.4.0.0");
        t.put("DejaVu (2).exe", "none");

        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["DejaVu (1).exe", "DejaVu.exe"]);
    }

    #[test]
    fn clean_name_is_not_renamed() {
        let t = TempDir::new("clean");
        let me = t.put("dejavu.exe", "1.99.1.0");
        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["dejavu.exe"]);
    }

    #[test]
    fn real_version_reader() {
        // A file without a version resource reads as unversioned.
        let t = TempDir::new("reader");
        let junk = t.put("DejaVu (1).exe", "MZ not really");
        assert_eq!(read_version(&junk), None);
        assert_eq!(read_version(&t.0.join("missing.exe")), None);

        // A System32 binary carries a FileVersion such as "10.0.26100.1 (WinBuild...)":
        // the string reads, and Version.TryParse rejects it, as in 1.4.
        let notepad = PathBuf::from(std::env::var("SystemRoot").unwrap())
            .join("System32")
            .join("notepad.exe");
        let text = read_version_string(&notepad).expect("notepad FileVersion");
        assert!(text.starts_with("10.0."), "{text}");
        assert_eq!(read_version(&notepad), NetVersion::parse(&text));

        // The DejaVu bin beside the test binary carries 1.99.N.0 for a beta.
        let deps = std::env::current_exe().unwrap();
        let bin = deps.parent().unwrap().parent().unwrap().join("DejaVu.exe");
        if bin.exists() {
            let [a, b, c, d] = dejavu_core::version::file_version(env!("CARGO_PKG_VERSION"));
            let want = NetVersion([a, b, c, d].map(i64::from));
            assert_eq!(read_version(&bin), Some(want));
        } else {
            println!("SKIP: {} not built", bin.display());
        }
    }

    #[test]
    fn real_binaries_in_temp_dir() {
        let deps = std::env::current_exe().unwrap();
        let bin = deps.parent().unwrap().parent().unwrap().join("DejaVu.exe");
        if !bin.exists() {
            println!("SKIP: {} not built", bin.display());
            return;
        }
        let t = TempDir::new("real");
        let me = t.0.join("DejaVu (1).exe");
        fs::copy(&bin, &me).unwrap();
        fs::copy(&bin, t.0.join("DejaVu (2).exe")).unwrap();
        t.put("DejaVu.exe", "MZ unversioned");
        t.put("DejaVu (3).exe", "MZ unversioned");

        // Same version and unversioned siblings go; the copy takes the clean name.
        assert_eq!(tidy(&me, read_version), Some(t.0.join("DejaVu.exe")));
        assert_eq!(t.names(), ["DejaVu.exe"]);
        assert_eq!(
            fs::metadata(t.0.join("DejaVu.exe")).unwrap().len(),
            fs::metadata(&bin).unwrap().len()
        );
    }

    #[test]
    fn final_copy_replaces_a_beta_and_renames() {
        let t = TempDir::new("final-over-beta");
        t.put("DejaVu.exe", "1.99.2.0");
        let me = t.put("DejaVu (1).exe", "2.0.0.0");

        assert_eq!(tidy(&me, fake), Some(t.0.join("DejaVu.exe")));
        assert_eq!(t.names(), ["DejaVu.exe"]);
        assert_eq!(
            fs::read_to_string(t.0.join("DejaVu.exe")).unwrap(),
            "2.0.0.0"
        );
    }

    #[test]
    fn final_deletes_a_1_5_copy() {
        let t = TempDir::new("final-over-1-5");
        let me = t.put("DejaVu.exe", "2.0.0.0");
        t.put("DejaVu (1).exe", "1.5.2.0");
        t.put("DejaVu (2).exe", "1.4.0.0");

        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["DejaVu.exe"]);
    }

    #[test]
    fn beta_never_deletes_a_final() {
        // Two orders: the beta is the clean name, or the beta is the numbered copy.
        let t = TempDir::new("beta-vs-final");
        let me = t.put("DejaVu.exe", "1.99.2.0");
        t.put("DejaVu (1).exe", "2.0.0.0");
        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["DejaVu (1).exe", "DejaVu.exe"]);

        let t = TempDir::new("beta-copy-vs-final");
        t.put("DejaVu.exe", "2.0.0.0");
        let me = t.put("DejaVu (1).exe", "1.99.2.0");
        assert_eq!(tidy(&me, fake), None);
        assert_eq!(t.names(), ["DejaVu (1).exe", "DejaVu.exe"]);
    }

    #[test]
    fn a_downloaded_setup_beside_the_exe_is_left_alone() {
        assert!(!is_duplicate("DejaVu-Setup-2.0.0", "DejaVu"));
        let t = TempDir::new("setup-beside");
        let me = t.put("DejaVu.exe", "2.0.0.0");
        t.put("DejaVu-Setup-2.0.0.exe", "1.0.0.0");
        t.put("DejaVu-Setup-2.0.0.exe.sha256", "x");
        assert_eq!(tidy(&me, fake), None);
        assert_eq!(
            t.names(),
            [
                "DejaVu-Setup-2.0.0.exe",
                "DejaVu-Setup-2.0.0.exe.sha256",
                "DejaVu.exe"
            ]
        );
        // Run from a numbered copy: the setup still survives.
        let t = TempDir::new("setup-beside-copy");
        let me = t.put("DejaVu (1).exe", "2.0.0.0");
        t.put("DejaVu-Setup-2.0.0.exe", "1.0.0.0");
        assert_eq!(tidy(&me, fake), Some(t.0.join("DejaVu.exe")));
        assert_eq!(t.names(), ["DejaVu-Setup-2.0.0.exe", "DejaVu.exe"]);
    }
}
