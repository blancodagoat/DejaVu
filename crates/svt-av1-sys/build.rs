//! Builds SVT-AV1's encoder from the pinned `third_party/SVT-AV1` submodule with CMake, as a
//! static library against the static CRT (`/MT`), and the struct layout probe with `cc`.
//!
//! Inputs (all optional):
//! - `CMAKE`: path to cmake.exe. Otherwise `cmake` on PATH, then Visual Studio's bundled CMake.
//! - `NASM`: path to nasm.exe (`NASM=none` builds C-only). Otherwise `nasm` on PATH, then the dev
//!   PC's portable copy.
//! - `SVT_AV1_ALLOW_NO_ASM=1`: let a release build go ahead without NASM (C-only, much slower).
//!
//! CMake runs again only when the submodule's checked-out commit changes, so normal builds don't
//! reconfigure.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const CMAKE_MISSING: &str = "svt-av1-sys: CMake not found. Install the Visual Studio C++ CMake tools or set CMAKE to cmake.exe.";
const NASM_MISSING: &str =
    "svt-av1-sys: NASM not found, SVT-AV1 built without assembly (much slower)";

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest.join("../../third_party/SVT-AV1");
    let api = root.join("Source/API");
    if !root.join("CMakeLists.txt").is_file() {
        panic!(
            "svt-av1-sys: {} is empty. Run `git submodule update --init third_party/SVT-AV1`.",
            root.display()
        );
    }

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=probe/layout.c");
    println!("cargo:rerun-if-env-changed=CMAKE");
    println!("cargo:rerun-if-env-changed=NASM");
    println!("cargo:rerun-if-env-changed=SVT_AV1_ALLOW_NO_ASM");
    let head = submodule_head(&root);
    match &head {
        Some((file, sha)) => {
            println!("cargo:rerun-if-changed={}", file.display());
            let pinned = pinned_commit(&manifest);
            if pinned.as_deref() != Some(sha.as_str()) {
                println!(
                    "cargo:warning=svt-av1-sys: third_party/SVT-AV1 is at {sha}, not the pinned commit {}",
                    pinned.as_deref().unwrap_or("?")
                );
            }
        }
        None => println!(
            "cargo:rerun-if-changed={}",
            root.join("CMakeLists.txt").display()
        ),
    }

    let cmake = find_cmake().unwrap_or_else(|| panic!("{CMAKE_MISSING}"));
    // The cmake crate reads the executable from CMAKE. Build scripts are single-threaded.
    unsafe { env::set_var("CMAKE", &cmake) };

    let nasm = find_nasm();
    let release = env::var("PROFILE").as_deref() == Ok("release");
    let allow_no_asm = env::var("SVT_AV1_ALLOW_NO_ASM").as_deref() == Ok("1");
    if nasm.is_none() {
        if release && !allow_no_asm {
            panic!(
                "{NASM_MISSING}. A release build needs NASM: set NASM to nasm.exe, put it on PATH, \
                 or set SVT_AV1_ALLOW_NO_ASM=1 to build a slow encoder anyway."
            );
        }
        println!("cargo:warning={NASM_MISSING}");
    }

    let out = env::var("OUT_DIR").unwrap();
    let mut cfg = cmake::Config::new(&root);
    // A debug SVT is about 50 times slower; always build it optimised.
    cfg.profile("Release")
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("BUILD_APPS", "OFF")
        .define("BUILD_TESTING", "OFF")
        .define("CMAKE_POLICY_DEFAULT_CMP0091", "NEW")
        .define("CMAKE_MSVC_RUNTIME_LIBRARY", "MultiThreaded")
        // SVT writes its binaries to <source>/Bin by default; keep the submodule clean.
        .define("CMAKE_OUTPUT_DIRECTORY", format!("{out}/bin"))
        .define("SVT_AV1_LTO", "OFF");
    // The cmake crate fills CMAKE_<LANG>_FLAGS_RELEASE from cargo's opt-level (none in a dev
    // build) unless they are set here, which would leave SVT unoptimised and with asserts on.
    for lang in ["C", "CXX"] {
        cfg.define(format!("CMAKE_{lang}_FLAGS_RELEASE"), "/O2 /Ob2 /DNDEBUG");
    }
    match &nasm {
        Some(n) => {
            cfg.define("COMPILE_C_ONLY", "OFF")
                .define("CMAKE_ASM_NASM_COMPILER", n);
            println!("cargo:rustc-env=SVT_AV1_SYS_ASM=1");
        }
        None => {
            cfg.define("COMPILE_C_ONLY", "ON");
        }
    }
    drop_stale_generator(Path::new(&out));
    let dst = cfg.build_target("install").build();

    let lib = [dst.join("lib"), dst.join("lib64")]
        .into_iter()
        .find(|d| d.join("SvtAv1Enc.lib").is_file() || d.join("libSvtAv1Enc.a").is_file())
        .unwrap_or_else(|| {
            panic!(
                "svt-av1-sys: SvtAv1Enc.lib not found under {}",
                dst.display()
            )
        });
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static=SvtAv1Enc");

    cc::Build::new()
        .file(manifest.join("probe/layout.c"))
        .include(&api)
        .warnings(false)
        .compile("svt_layout");
}

/// The generator the cmake crate will use: `CMAKE_GENERATOR` (target-specific forms first), or
/// None for its default (a Visual Studio generator with MSVC).
fn wanted_generator() -> Option<String> {
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    let mut names = vec![
        format!("CMAKE_GENERATOR_{target}"),
        format!("CMAKE_GENERATOR_{}", target.replace('-', "_")),
    ];
    if target == host {
        names.push("HOST_CMAKE_GENERATOR".into());
    }
    names.push("CMAKE_GENERATOR".into());
    names.into_iter().find_map(|n| env::var(n).ok())
}

/// CMake refuses to reconfigure a build tree with a different generator ("Does not match the
/// generator used previously"). A machine-wide `CMAKE_GENERATOR` (Ninja, for a compiler launcher
/// such as sccache) set after a target dir was first built would make the next rerun of this
/// script fail, so start that tree over instead.
fn drop_stale_generator(out: &Path) {
    let build = out.join("build");
    let Ok(text) = fs::read_to_string(build.join("CMakeCache.txt")) else {
        return;
    };
    let Some(cached) = text
        .lines()
        .find_map(|l| l.strip_prefix("CMAKE_GENERATOR:INTERNAL="))
    else {
        return;
    };
    let stale = match wanted_generator() {
        Some(g) => g != cached,
        None => !cached.starts_with("Visual Studio"),
    };
    if stale {
        eprintln!("svt-av1-sys: CMake generator changed from {cached}; reconfiguring");
        let _ = fs::remove_dir_all(&build);
    }
}

/// The submodule's HEAD file and the commit it names, when it is a git checkout.
fn submodule_head(root: &Path) -> Option<(PathBuf, String)> {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = fs::read_to_string(&dot_git).ok()?;
        let rel = text.strip_prefix("gitdir:")?.trim();
        let p = PathBuf::from(rel);
        if p.is_absolute() { p } else { root.join(p) }
    };
    let head = git_dir.join("HEAD");
    let sha = fs::read_to_string(&head).ok()?.trim().to_string();
    Some((head, sha))
}

/// `[package.metadata.svt-av1] commit` from this crate's Cargo.toml.
fn pinned_commit(manifest: &Path) -> Option<String> {
    let text = fs::read_to_string(manifest.join("Cargo.toml")).ok()?;
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("commit"))?;
    Some(line.split('"').nth(1)?.to_string())
}

fn on_path(exe: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

fn env_file(var: &str) -> Option<PathBuf> {
    let p = PathBuf::from(env::var_os(var)?);
    if p.is_file() {
        Some(p)
    } else {
        println!(
            "cargo:warning=svt-av1-sys: {var}={} does not exist; ignored",
            p.display()
        );
        None
    }
}

fn find_cmake() -> Option<PathBuf> {
    if let Some(p) = env_file("CMAKE") {
        return Some(p);
    }
    if let Some(p) = on_path("cmake.exe") {
        return Some(p);
    }
    // Visual Studio's bundled CMake (the "C++ CMake tools" component), newest first.
    let mut found = Vec::new();
    for pf in ["ProgramFiles", "ProgramFiles(x86)"] {
        let Some(base) = env::var_os(pf) else {
            continue;
        };
        let vs = PathBuf::from(base).join("Microsoft Visual Studio");
        let Ok(versions) = fs::read_dir(&vs) else {
            continue;
        };
        for version in versions.flatten() {
            let Ok(editions) = fs::read_dir(version.path()) else {
                continue;
            };
            for edition in editions.flatten() {
                let p = edition
                    .path()
                    .join("Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin/cmake.exe");
                if p.is_file() {
                    found.push((version.file_name(), p));
                }
            }
        }
    }
    found.sort();
    found.pop().map(|(_, p)| p)
}

fn find_nasm() -> Option<PathBuf> {
    // An explicit NASM wins; one that doesn't exist (`NASM=none`) builds C-only.
    if env::var_os("NASM").is_some() {
        return env_file("NASM");
    }
    on_path("nasm.exe")
        // The dev PC's portable NASM (no installer), so its release builds keep the assembly
        // without a machine-wide setting.
        .or_else(|| Some(PathBuf::from(r"D:\Tools\nasm\nasm.exe")).filter(|p| p.is_file()))
}
