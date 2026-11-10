//! Stage 4 hdr suite. Gated tests run with
//! `cargo test -p dejavu-win --test hdr --locked -- --ignored --test-threads=1`.

#[test]
fn smoke_suite_links() {
    let _ = dejavu_win::paths::data_dir;
}

#[test]
#[ignore = "gated: listed so the suite has a nextest entry"]
fn smoke_gated_suite_links() {
    let _ = dejavu_win::paths::data_dir;
}
