//! The data-dir override gate for the release measurement: `DEJAVU_DATA_DIR` and
//! `DEJAVU_BUFFER_DIR` move every path the app writes, in the same profile the measured exe is
//! built with. Run alone, because it sets process environment variables:
//! `cargo test -p dejavu-win --release --locked --test paths_env -- --ignored --test-threads=1`

use std::path::{Path, PathBuf};

use dejavu_win::paths;

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dejavu-paths-env-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
#[ignore = "env"]
fn data_dir_follows_env() {
    let root = temp_root();
    let data = root.join("data");
    let buffer = root.join("buffer");
    // SAFETY: the test is ignored by default and run with one thread, so nothing else reads
    // the environment while it is changed.
    unsafe {
        std::env::set_var("DEJAVU_DATA_DIR", &data);
        std::env::set_var("DEJAVU_BUFFER_DIR", &buffer);
    }

    let under_data: [(&str, PathBuf); 8] = [
        ("data_dir", paths::data_dir()),
        ("config_path", paths::config_path()),
        ("log_path", paths::log_path()),
        ("window_state_path", paths::window_state_path()),
        ("library_dir", paths::library_dir()),
        ("thumbs_dir", paths::thumbs_dir()),
        ("prefs_path", paths::prefs_path()),
        ("shrink_state_path", paths::shrink_state_path()),
    ];
    for (name, p) in &under_data {
        assert!(p.starts_with(&data), "{name} is {p:?}, not under {data:?}");
    }
    let also: [(&str, PathBuf); 1] = [("bench_cache_dir", paths::bench_cache_dir())];
    for (name, p) in &also {
        assert!(p.starts_with(&data), "{name} is {p:?}, not under {data:?}");
    }
    assert!(paths::buffer_dir().starts_with(&buffer));
    assert!(
        paths::quarantine_dir().starts_with(&root),
        "the quarantine sits beside the buffer"
    );
    assert_eq!(paths::buffer_dir(), buffer);

    // The apps map lives in the data dir (`apps.json` beside `config.json`).
    assert_eq!(
        paths::config_path().parent(),
        Some(Path::new(&data)),
        "config.json is directly in the data dir"
    );

    // An empty value is the same as unset: the real folders again.
    unsafe {
        std::env::set_var("DEJAVU_DATA_DIR", "");
        std::env::set_var("DEJAVU_BUFFER_DIR", "");
    }
    assert!(!paths::config_path().starts_with(&data));
    assert!(!paths::buffer_dir().starts_with(&buffer));

    unsafe {
        std::env::remove_var("DEJAVU_DATA_DIR");
        std::env::remove_var("DEJAVU_BUFFER_DIR");
    }
    let _ = std::fs::remove_dir_all(&root);
}
