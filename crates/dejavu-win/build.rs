// Delay-load graphics and MF DLLs so none resolves before main has pinned System32
// (a game-folder dxgi.dll such as ReShade must never load).
fn main() {
    for dll in ["d3d11", "dxgi", "mfplat", "mfreadwrite", "mf"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
    // LNK4199 means "/DELAYLOAD:x ignored; no imports found from x": a bin that does not
    // import that DLL. The list stays the same for every bin, so one that gains an
    // import later is delay-loaded without anyone having to remember this file.
    println!("cargo:rustc-link-arg-bins=/IGNORE:4199");

    // The integration tests (tests/*.rs) get DejaVu.exe's Windows 10 compatibility
    // section, so Media Foundation stamps their segments 10.0 like the app's and the
    // gated suites read them through the same reader path (tests/test.manifest says
    // why). `-tests` reaches only the [[test]] targets: not the library, its unit
    // tests, the probe bin, or any other crate.
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("tests")
        .join("test.manifest");
    // `DEJAVU_TEST_NO_MANIFEST=1` builds them without it (6.2), to compare a gated
    // result across the two stamps.
    println!("cargo:rerun-if-env-changed=DEJAVU_TEST_NO_MANIFEST");
    let off = std::env::var_os("DEJAVU_TEST_NO_MANIFEST").is_some_and(|v| v == "1");
    if !off && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-tests=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rerun-if-changed=build.rs");
}
