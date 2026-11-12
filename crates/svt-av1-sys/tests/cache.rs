//! Tests for the build script's machine-local SVT-AV1 install cache (`build_cache.rs`, shared
//! with `build.rs` by path).
#![allow(dead_code)]

#[path = "../build_cache.rs"]
mod build_cache;

use build_cache::*;
use std::fs;
use std::path::{Path, PathBuf};

/// A fresh folder, removed on drop (also on a panic) unless `DEJAVU_KEEP_TEST_DIRS` is set.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for Scratch {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("DEJAVU_KEEP_TEST_DIRS").is_none() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn scratch(name: &str) -> Scratch {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("svt-cache-test-{name}-{}-{n}", std::process::id()));
    fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn fake_install(dir: &Path, payload: &str) {
    fs::create_dir_all(dir.join("lib")).unwrap();
    fs::write(dir.join("lib/SvtAv1Enc.lib"), payload).unwrap();
    fs::create_dir_all(dir.join("include/svt-av1")).unwrap();
    fs::write(dir.join("include/svt-av1/EbSvtAv1.h"), "h").unwrap();
}

fn parts() -> Vec<(String, String)> {
    [
        ("commit", "e3d6"),
        ("generator", "Ninja"),
        ("compiler", "cl 19.44"),
        ("env:CFLAGS", ""),
        ("opt-level", "0"),
        ("debug", "true"),
        ("target", "x86_64-pc-windows-msvc"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect()
}

fn names(root: &Path) -> Vec<std::ffi::OsString> {
    fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect()
}

#[test]
fn key_is_stable_and_every_part_changes_it() {
    let base = parts();
    let k = cache_key(&base);
    assert_eq!(k, cache_key(&parts()));
    assert_eq!(k.len(), 32);
    for i in 0..base.len() {
        let mut v = base.clone();
        v[i].1.push('x');
        assert_ne!(
            k,
            cache_key(&v),
            "value of part {} must change the key",
            base[i].0
        );
        let mut v = base.clone();
        v[i].0.push('x');
        assert_ne!(
            k,
            cache_key(&v),
            "name of part {} must change the key",
            base[i].0
        );
    }
    let mut v = base.clone();
    v.pop();
    assert_ne!(k, cache_key(&v), "a missing part must change the key");
}

#[test]
fn key_does_not_confuse_part_boundaries() {
    let a = vec![("ab".to_string(), "c".to_string())];
    let b = vec![("a".to_string(), "bc".to_string())];
    assert_ne!(cache_key(&a), cache_key(&b));
}

#[test]
fn enabled_rules() {
    let local = scratch("local");
    // No cache dir and no opt-in: off, and nothing is created.
    assert_eq!(
        cache_root(None, None, None, Some(local.to_path_buf())),
        None
    );
    assert!(!local.join("DejaVu-build-cache").exists());
    // The dir exists: on.
    let want = local.join("DejaVu-build-cache").join("svt-av1");
    fs::create_dir_all(&want).unwrap();
    assert_eq!(
        cache_root(None, None, None, Some(local.to_path_buf())),
        Some(want.clone())
    );
    // The kill switch beats everything.
    assert_eq!(
        cache_root(Some("1"), Some("1"), None, Some(local.to_path_buf())),
        None
    );
    assert_eq!(
        cache_root(
            Some("1"),
            None,
            Some(local.as_os_str()),
            Some(local.to_path_buf())
        ),
        None
    );
    // Opt-in names the path even when it is absent (the caller creates it).
    let other = scratch("other");
    assert_eq!(
        cache_root(None, Some("1"), None, Some(other.to_path_buf())),
        Some(other.join("DejaVu-build-cache").join("svt-av1"))
    );
    // Opt-in with no LOCALAPPDATA at all: off.
    assert_eq!(cache_root(None, Some("1"), None, None), None);
    // An explicit directory is an opt-in.
    let dir = other.join("explicit");
    assert_eq!(
        cache_root(None, None, Some(dir.as_os_str()), None),
        Some(dir)
    );
    // "0" opts in to nothing and kills nothing.
    let z = scratch("z");
    assert_eq!(
        cache_root(Some("0"), Some("0"), None, Some(z.to_path_buf())),
        None
    );
    assert_eq!(
        cache_root(Some("0"), Some("1"), None, Some(z.to_path_buf())),
        Some(z.join("DejaVu-build-cache").join("svt-av1"))
    );
}

#[test]
fn incomplete_entries_are_not_hits() {
    let root = scratch("incomplete");
    assert!(lookup(&root, "k1").is_none());
    fs::create_dir_all(root.join("k1/lib")).unwrap();
    fs::write(root.join("k1/lib/SvtAv1Enc.lib"), "x").unwrap();
    assert!(lookup(&root, "k1").is_none(), "no marker, no hit");
}

#[test]
fn store_then_lookup_and_miss_for_other_key() {
    let root = scratch("store");
    let src = scratch("src");
    fake_install(&src, "lib-bytes");
    let dst = store(&root, "k1", &src, "desc").unwrap();
    assert_eq!(lookup(&root, "k1"), Some(dst.clone()));
    assert_eq!(
        fs::read_to_string(dst.join("lib/SvtAv1Enc.lib")).unwrap(),
        "lib-bytes"
    );
    assert!(dst.join("include/svt-av1/EbSvtAv1.h").is_file());
    assert!(lookup(&root, "k2").is_none());
    assert_eq!(names(&root).len(), 1, "temp dirs left: {:?}", names(&root));
}

#[test]
fn storing_a_key_that_already_exists_keeps_the_first_and_succeeds() {
    let root = scratch("twice");
    let a = scratch("a");
    let b = scratch("b");
    fake_install(&a, "first");
    fake_install(&b, "second");
    let d1 = store(&root, "k", &a, "").unwrap();
    let d2 = store(&root, "k", &b, "").unwrap();
    assert_eq!(d1, d2);
    assert_eq!(
        fs::read_to_string(d2.join("lib/SvtAv1Enc.lib")).unwrap(),
        "first"
    );
}

#[test]
fn an_incomplete_leftover_is_replaced() {
    let root = scratch("leftover");
    fs::create_dir_all(root.join("k/lib")).unwrap();
    fs::write(root.join("k/lib/junk"), "x").unwrap();
    let src = scratch("src2");
    fake_install(&src, "good");
    let d = store(&root, "k", &src, "").unwrap();
    assert!(lookup(&root, "k").is_some());
    assert_eq!(
        fs::read_to_string(d.join("lib/SvtAv1Enc.lib")).unwrap(),
        "good"
    );
    assert!(!d.join("lib/junk").exists());
}

#[test]
fn concurrent_stores_of_one_key_all_succeed_and_leave_a_complete_entry() {
    let root = scratch("race");
    let mut handles = Vec::new();
    for i in 0..12 {
        let root = root.to_path_buf();
        handles.push(std::thread::spawn(move || {
            let src = scratch(&format!("race-src{i}"));
            fake_install(&src, "same-bytes");
            store(&root, "k", &src, "").unwrap()
        }));
    }
    for h in handles {
        let d = h.join().unwrap();
        assert!(d.join(MARKER).is_file());
    }
    let hit = lookup(&root, "k").unwrap();
    assert_eq!(
        fs::read_to_string(hit.join("lib/SvtAv1Enc.lib")).unwrap(),
        "same-bytes"
    );
    assert_eq!(names(&root).len(), 1, "temp dirs left: {:?}", names(&root));
}

const SHA_A: &str = "e3d63405f9ba8219913a7276c2c47d10e5d022fe";
const SHA_B: &str = "0123456789abcdef0123456789abcdef01234567";

/// A fake submodule checkout whose `.git` is a `gitdir:` file, as in a real submodule.
fn fake_checkout(name: &str, head: &str) -> (Scratch, PathBuf) {
    let root = scratch(name);
    let git_dir = root.join("modules-git");
    fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    fs::write(git_dir.join("HEAD"), format!("{head}\n")).unwrap();
    fs::write(root.join(".git"), "gitdir: modules-git\n").unwrap();
    (root, git_dir)
}

#[test]
fn a_detached_head_is_its_sha() {
    let (root, git_dir) = fake_checkout("head-sha", SHA_A);
    let (head, sha) = submodule_head(&root).unwrap();
    assert_eq!(head, git_dir.join("HEAD"));
    assert_eq!(sha, SHA_A);
}

#[test]
fn a_branch_head_resolves_through_the_loose_ref_then_packed_refs() {
    let (root, git_dir) = fake_checkout("head-loose", "ref: refs/heads/main");
    fs::write(git_dir.join("refs/heads/main"), format!("{SHA_A}\n")).unwrap();
    assert_eq!(submodule_head(&root).unwrap().1, SHA_A);

    let (root, git_dir) = fake_checkout("head-packed", "ref: refs/heads/main");
    fs::write(
        git_dir.join("packed-refs"),
        format!("# pack-refs with: peeled fully-peeled sorted\n{SHA_B} refs/heads/other\n{SHA_A} refs/heads/main\n"),
    )
    .unwrap();
    assert_eq!(submodule_head(&root).unwrap().1, SHA_A);

    // The loose ref wins over a stale packed one.
    fs::write(git_dir.join("refs/heads/main"), SHA_B).unwrap();
    assert_eq!(submodule_head(&root).unwrap().1, SHA_B);
}

#[test]
fn an_unresolved_branch_is_not_a_sha_so_the_cache_turns_off() {
    let (root, _) = fake_checkout("head-missing", "ref: refs/heads/gone");
    let (_, sha) = submodule_head(&root).unwrap();
    assert!(!is_sha(&sha), "{sha}");
    // A loose ref that holds junk is not taken either.
    let (root, git_dir) = fake_checkout("head-junk", "ref: refs/heads/main");
    fs::write(git_dir.join("refs/heads/main"), "not a sha").unwrap();
    assert!(!is_sha(&submodule_head(&root).unwrap().1));
    // No checkout at all: nothing to key on.
    assert!(submodule_head(&scratch("no-git")).is_none());
    assert!(is_sha(SHA_A) && !is_sha(&SHA_A[..39]) && !is_sha(&SHA_A.replace('e', "g")));
}

#[test]
fn an_edit_inside_the_submodule_changes_the_key() {
    let root = scratch("dirty");
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    fs::write(root.join("CMakeLists.txt"), "a").unwrap();
    git(&["add", "CMakeLists.txt"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "-m",
        "x",
    ]);
    let key_of = |status: String| {
        let mut p = parts();
        p.push(("svt-dirty".into(), status));
        cache_key(&p)
    };
    let clean = submodule_status(&root);
    assert_eq!(clean, "");
    fs::write(root.join("CMakeLists.txt"), "b").unwrap();
    let dirty = submodule_status(&root);
    assert!(dirty.contains("CMakeLists.txt"), "{dirty:?}");
    assert_ne!(key_of(clean), key_of(dirty.clone()));
    // An untracked file counts too.
    fs::write(root.join("CMakeLists.txt"), "a").unwrap();
    fs::write(root.join("new.c"), "").unwrap();
    let untracked = submodule_status(&root);
    assert!(untracked.contains("new.c"), "{untracked:?}");
    assert_ne!(key_of(String::new()), key_of(untracked));
}

#[test]
fn the_sweep_removes_only_old_tmp_dirs() {
    let root = scratch("sweep");
    for d in [".tmp-k-1-2-x", ".tmp-k-3-4-y", "k", "other"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    // Fresh temp dirs belong to a store that may still be running.
    sweep_tmp(&root, TMP_MAX_AGE);
    assert_eq!(names(&root).len(), 4, "{:?}", names(&root));
    std::thread::sleep(std::time::Duration::from_millis(30));
    sweep_tmp(&root, std::time::Duration::from_millis(10));
    let mut left = names(&root);
    left.sort();
    assert_eq!(left, ["k", "other"]);
}
