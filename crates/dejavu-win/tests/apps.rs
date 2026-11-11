//! Stage 4b per-app audio suite. Plain tests run by default; the gated ones are named
//! `audio_*` or `desk_*` for their nextest group and run with
//! `cargo test -p dejavu-win --test apps --locked -- --ignored --test-threads=1`.

#[test]
fn apps_suite_links() {
    // Reaching this body proves the target builds and links.
    let linked = std::mem::size_of::<u8>() == 1;
    assert!(linked);
}
