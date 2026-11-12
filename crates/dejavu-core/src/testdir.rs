//! Temp folders for tests that remove themselves.
//!
//! `TestDir` deletes its folder when dropped, so also when the test panics.
//! `remove_at_exit` covers what a test process shares across its tests (one log
//! file, one fixture folder). Set `DEJAVU_KEEP_TEST_DIRS` to any value to keep
//! everything for debugging.

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The env var that turns the cleanup off.
pub const KEEP_ENV: &str = "DEJAVU_KEEP_TEST_DIRS";

fn keep() -> bool {
    std::env::var_os(KEEP_ENV).is_some()
}

/// A fresh, empty folder under the temp folder, removed on drop.
#[derive(Debug)]
pub struct TestDir(PathBuf);

impl TestDir {
    /// `<temp>/<prefix>-<pid>-<test>`, emptied and created.
    pub fn new(prefix: &str, test: &str) -> Self {
        Self::at(std::env::temp_dir().join(format!("{prefix}-{}-{test}", std::process::id())))
    }

    /// The folder `path`, emptied and created, removed on drop.
    pub fn at(path: PathBuf) -> Self {
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the test folder");
        Self(path)
    }

    /// The folder `path`, emptied but not created (the test makes it): removed on drop.
    pub fn adopt(path: PathBuf) -> Self {
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    /// Gives up the drop-time removal and hands the folder to the process exit instead, for
    /// a helper that returns only a path inside it. Returns the folder.
    pub fn until_exit(self) -> PathBuf {
        let p = self.0.clone();
        std::mem::forget(self);
        remove_at_exit(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for TestDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if !keep() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// A single file removed on drop.
#[derive(Debug)]
pub struct TestFile(PathBuf);

impl TestFile {
    pub fn new(path: PathBuf) -> Self {
        let _ = std::fs::remove_file(&path);
        Self(path)
    }
}

impl Deref for TestFile {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for TestFile {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl AsRef<Path> for TestFile {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestFile {
    fn drop(&mut self) {
        if !keep() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

static AT_EXIT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}

extern "C" fn run_exit_removals() {
    if keep() {
        return;
    }
    let paths = match AT_EXIT.lock() {
        Ok(p) => p.clone(),
        Err(p) => p.into_inner().clone(),
    };
    for p in paths {
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Removes `path` (a file or a folder) when the test process exits normally. For things a
/// whole test binary shares, which no single test owns. Returns `path`.
pub fn remove_at_exit(path: PathBuf) -> PathBuf {
    let mut list = AT_EXIT.lock().unwrap_or_else(|e| e.into_inner());
    if list.is_empty() {
        // SAFETY: `atexit` takes a plain `extern "C"` function that touches only a static.
        unsafe { atexit(run_exit_removals) };
    }
    if !list.contains(&path) {
        list.push(path.clone());
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn a_guard_removes_its_folder_on_drop() {
        if keep() {
            return; // the debugging switch keeps folders, so there is nothing to assert
        }
        let p;
        {
            let d = TestDir::new("dejavu-testdir", "drop");
            p = d.path().to_path_buf();
            std::fs::write(d.join("f"), b"x").unwrap();
            assert!(p.is_dir());
        }
        assert!(!p.exists());
    }

    #[test]
    fn a_guard_removes_its_folder_when_the_test_panics() {
        if keep() {
            return; // the debugging switch keeps folders, so there is nothing to assert
        }
        let p = std::env::temp_dir().join(format!("dejavu-testdir-{}-panic", std::process::id()));
        let r = catch_unwind(AssertUnwindSafe(|| {
            let d = TestDir::at(p.clone());
            std::fs::write(d.join("f"), b"x").unwrap();
            assert!(p.is_dir());
            panic!("the test fails");
        }));
        assert!(r.is_err());
        assert!(!p.exists(), "the folder survived a panic");
    }

    #[test]
    fn a_file_guard_removes_its_file_on_panic() {
        if keep() {
            return; // the debugging switch keeps folders, so there is nothing to assert
        }
        let p =
            std::env::temp_dir().join(format!("dejavu-testdir-{}-file.txt", std::process::id()));
        let r = catch_unwind(AssertUnwindSafe(|| {
            let f = TestFile::new(p.clone());
            std::fs::write(&*f, b"x").unwrap();
            panic!("the test fails");
        }));
        assert!(r.is_err());
        assert!(!p.exists());
    }
}
