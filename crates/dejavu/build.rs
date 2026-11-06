// Writes the whole resource script into OUT_DIR (icons, manifest, version info) and
// compiles it. Values go straight into the script: commas and quoted strings do not
// survive /D macros.
use std::path::{Path, PathBuf};

fn main() {
    // The window markup, before the resource step.
    slint_build::compile("ui/app.slint").unwrap();

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets = manifest_dir.join("..").join("..").join("assets");
    let pkg = std::env::var("CARGO_PKG_VERSION").unwrap();
    let [a, b, c, d] = dejavu_core::version::file_version(&pkg);

    let icon = |name: &str| assets.join(name);
    let app_ico = icon("app.ico");
    let tray_light = icon("tray-light.ico");
    let tray_dark = icon("tray-dark.ico");
    // The tray glyph while buffering (theme::tray_icon).
    let rec_light = icon("tray-recording-light.ico");
    let rec_dark = icon("tray-recording-dark.ico");
    let manifest = manifest_dir.join("app.manifest");

    let rc = format!(
        r#"#pragma code_page(65001)
1 ICON "{app_ico}"
101 ICON "{tray_light}"
102 ICON "{tray_dark}"
103 ICON "{rec_light}"
104 ICON "{rec_dark}"
1 24 "{manifest}"

1 VERSIONINFO
FILEVERSION {a},{b},{c},{d}
PRODUCTVERSION {a},{b},{c},{d}
FILEFLAGSMASK 0x3FL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "DejaVu"
            VALUE "FileVersion", "{a}.{b}.{c}.{d}"
            VALUE "OriginalFilename", "DejaVu.exe"
            VALUE "ProductName", "DejaVu"
            VALUE "ProductVersion", "{pkg}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#,
        app_ico = rc_path(&app_ico),
        tray_light = rc_path(&tray_light),
        tray_dark = rc_path(&tray_dark),
        rec_light = rc_path(&rec_light),
        rec_dark = rc_path(&rec_dark),
        manifest = rc_path(&manifest),
    );

    let out_rc = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.rc");
    std::fs::write(&out_rc, rc).unwrap();
    embed_resource::compile(&out_rc, embed_resource::NONE)
        .manifest_required()
        .unwrap();

    for path in [
        &app_ico,
        &tray_light,
        &tray_dark,
        &rec_light,
        &rec_dark,
        &manifest,
    ] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-changed=build.rs");

    // Same as dejavu-win's build script: graphics and MF DLLs are delay-loaded so none
    // resolves before main has pinned System32 (a game-folder dxgi.dll such as ReShade
    // must never load). The window adds more: every imported DLL that is not a KnownDLL
    // (or ntdll/kernel32, or an api-ms-* set) could be shadowed by a file next to the
    // exe, so it is delay-loaded too. ReShade also ships as opengl32.dll. Checked with
    // `dumpbin /imports` on the release exe. LNK4199 ("no imports found") is expected
    // for DLLs this bin does not import.
    for dll in [
        "d3d11",
        "dxgi",
        "mfplat",
        "mfreadwrite",
        "mf",
        "opengl32",
        "dwmapi",
        "uxtheme",
        "comctl32",
        "dwrite",
        "uiautomationcore",
        "winmm",
        "version",
        "winhttp",
        "bcryptprimitives",
    ] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
    println!("cargo:rustc-link-arg-bins=/IGNORE:4199");
}

/// An absolute path as an .rc string literal: backslashes doubled.
fn rc_path(p: &Path) -> String {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    p.display().to_string().replace('\\', "\\\\")
}
