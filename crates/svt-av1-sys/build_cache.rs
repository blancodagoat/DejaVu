//! A machine-local cache of SVT-AV1's CMake install, shared by `build.rs` and the tests in
//! `tests/cache.rs` (included by path, so keep it std-only).
//!
//! Layout: `<root>/<key>/` holds the install tree (`lib/SvtAv1Enc.lib`, ...) and a [`MARKER`] file
//! written last. An entry without the marker does not exist as far as [`lookup`] is concerned.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Written last into a finished entry; holds the key's parts for anyone inspecting the cache.
pub const MARKER: &str = "COMPLETE";

/// 128-bit hex digest (two FNV-1a 64 passes with different seeds) over the length-prefixed parts,
/// so no two part lists collide by moving a boundary. Not cryptographic; the cache is local.
pub fn cache_key(parts: &[(String, String)]) -> String {
    fn pass(seed: u64, parts: &[(String, String)]) -> u64 {
        let mut h = seed;
        let mut feed = |bytes: &[u8]| {
            for b in (bytes.len() as u64).to_le_bytes().iter().chain(bytes) {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        for (k, v) in parts {
            feed(k.as_bytes());
            feed(v.as_bytes());
        }
        h
    }
    format!(
        "{:016x}{:016x}",
        pass(0xcbf2_9ce4_8422_2325, parts),
        pass(0x8422_2325_cbf2_9ce4, parts)
    )
}

/// Where the cache lives, or None when it is off. A switch counts as set only when it is `1`.
///
/// Rule: `no_cache` (DEJAVU_NO_SVT_CACHE=1) always turns it off. Otherwise the root is
/// `dir_override` (DEJAVU_SVT_CACHE_DIR, an explicit opt-in) or
/// `<LOCALAPPDATA>\DejaVu-build-cache\svt-av1`, and the latter is used when DEJAVU_SVT_CACHE=1
/// (`force`) or when that directory already exists. CI and other PCs, where nothing created it,
/// do a normal build and create nothing.
pub fn cache_root(
    no_cache: Option<&str>,
    force: Option<&str>,
    dir_override: Option<&OsStr>,
    local_app_data: Option<PathBuf>,
) -> Option<PathBuf> {
    if no_cache == Some("1") {
        return None;
    }
    if let Some(d) = dir_override.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let root = local_app_data?.join("DejaVu-build-cache").join("svt-av1");
    (force == Some("1") || root.is_dir()).then_some(root)
}

/// The entry for `key` when it is complete.
pub fn lookup(root: &Path, key: &str) -> Option<PathBuf> {
    let dir = root.join(key);
    dir.join(MARKER).is_file().then_some(dir)
}

/// Copies `install` into `<root>/<key>` atomically: a temp dir beside it, the marker last, then a
/// rename. If another build finished the same key first, theirs is kept and returned (same key,
/// same content). An incomplete leftover at the final path is removed first.
pub fn store(root: &Path, key: &str, install: &Path, description: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    sweep_tmp(root);
    let final_dir = root.join(key);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = root.join(format!(
        ".tmp-{key}-{}-{nanos}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        copy_dir(install, &tmp)?;
        fs::write(tmp.join(MARKER), description)?;
        let mut last = None;
        for attempt in 0..6 {
            if let Some(done) = lookup(root, key) {
                return Ok(done);
            }
            if final_dir.exists() && lookup(root, key).is_none() {
                // Incomplete leftover (no marker): clear it. Entries only ever appear by
                // renaming a finished temp dir, so this is not a race with another store.
                let _ = fs::remove_dir_all(&final_dir);
            }
            match fs::rename(&tmp, &final_dir) {
                Ok(()) => return Ok(final_dir.clone()),
                Err(e) => {
                    last = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(40 * (attempt + 1)));
                }
            }
        }
        match lookup(root, key) {
            Some(done) => Ok(done),
            None => Err(last.unwrap_or_else(|| io::Error::other("rename failed"))),
        }
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// Removes `.tmp-*` directories older than an hour (left by a build killed mid-store).
fn sweep_tmp(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|d| d.as_secs() > 3600);
        if old && e.file_name().to_string_lossy().starts_with(".tmp-") {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

pub fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
