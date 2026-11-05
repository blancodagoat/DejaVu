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
}
