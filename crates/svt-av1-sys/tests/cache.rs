//! Tests for the build script's machine-local SVT-AV1 install cache (`build_cache.rs`, shared
//! with `build.rs` by path).
#![allow(dead_code)]

#[path = "../build_cache.rs"]
mod build_cache;

use build_cache::*;
use std::fs;
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("svt-cache-test-{name}-{}-{n}", std::process::id()));
    fs::create_dir_all(&d).unwrap();
    d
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
    assert_eq!(cache_root(None, None, None, Some(local.clone())), None);
    assert!(!local.join("DejaVu-build-cache").exists());
    // The dir exists: on.
    let want = local.join("DejaVu-build-cache").join("svt-av1");
    fs::create_dir_all(&want).unwrap();
    assert_eq!(
        cache_root(None, None, None, Some(local.clone())),
        Some(want.clone())
    );
    // The kill switch beats everything.
    assert_eq!(
        cache_root(Some("1"), Some("1"), None, Some(local.clone())),
        None
    );
    assert_eq!(
        cache_root(
            Some("1"),
            None,
            Some(local.as_os_str()),
            Some(local.clone())
        ),
        None
    );
    // Opt-in names the path even when it is absent (the caller creates it).
    let other = scratch("other");
    assert_eq!(
        cache_root(None, Some("1"), None, Some(other.clone())),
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
        cache_root(Some("0"), Some("0"), None, Some(z.clone())),
        None
    );
    assert_eq!(
        cache_root(Some("0"), Some("1"), None, Some(z.clone())),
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
        let root = root.clone();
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
