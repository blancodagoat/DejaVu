// Delay-load graphics and MF DLLs so none resolves before main has pinned System32
// (a game-folder dxgi.dll such as ReShade must never load).
fn main() {
    for dll in ["d3d11", "dxgi", "mfplat", "mfreadwrite", "mf"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
}
