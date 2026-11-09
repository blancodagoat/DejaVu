//! Builds SVT-AV1's encoder from the pinned `third_party/SVT-AV1` submodule with CMake, as a
//! static library against the static CRT (`/MT`), and the struct layout probe with `cc`.
//!
//! Inputs (all optional):
//! - `CMAKE`: path to cmake.exe. Otherwise `cmake` on PATH, then Visual Studio's bundled CMake.
//! - `NASM`: path to nasm.exe (`NASM=none` builds C-only). Otherwise `nasm` on PATH, then the dev
//!   PC's portable copy.
//! - `SVT_AV1_ALLOW_NO_ASM=1`: let a release build go ahead without NASM (C-only, much slower).
//!
//! - `DEJAVU_SVT_CACHE=1`, `DEJAVU_NO_SVT_CACHE=1`, `DEJAVU_SVT_CACHE_DIR`: the machine-local
//!   install cache, see `build_cache.rs`. Off unless `%LOCALAPPDATA%\DejaVu-build-cache\svt-av1`
//!   exists (or `DEJAVU_SVT_CACHE=1` creates it), so CI and other PCs build normally.
//!
//! CMake runs again only when the submodule's checked-out commit changes, so normal builds don't
//! reconfigure.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod build_cache;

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
    println!("cargo:rerun-if-changed=build_cache.rs");
    println!("cargo:rerun-if-changed=probe/layout.c");
    for var in [
        "DEJAVU_SVT_CACHE",
        "DEJAVU_NO_SVT_CACHE",
        "DEJAVU_SVT_CACHE_DIR",
        "LOCALAPPDATA",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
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
    let cache = cache_setup(
        &root,
        head.as_ref().map(|h| h.1.as_str()),
        &cmake,
        nasm.as_deref(),
    );
    let status = Path::new(&out).join("svt-cache-status.txt");
    let hit = cache
        .as_ref()
        .and_then(|c| build_cache::lookup(&c.root, &c.key))
        .and_then(|d| find_lib_dir(&d).map(|lib| (d, lib)));
    let lib = if let Some((dir, lib)) = hit {
        // Copy the library dir into OUT_DIR so this target dir never depends on the cache after
        // the build (deleting the cache must not break later relinks).
        let local = Path::new(&out).join("svt-lib");
        let _ = fs::remove_dir_all(&local);
        let _ = fs::write(&status, format!("hit {}\n", dir.display()));
        match build_cache::copy_dir(&lib, &local) {
            Ok(()) => local,
            Err(_) => {
                // Unreadable entry: link from the cache and watch it so a deletion reruns us.
                println!(
                    "cargo:rerun-if-changed={}",
                    dir.join(build_cache::MARKER).display()
                );
                lib
            }
        }
    } else {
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
            }
            None => {
                cfg.define("COMPILE_C_ONLY", "ON");
            }
        }
        drop_stale_generator(Path::new(&out));
        let dst = cfg.build_target("install").build();
        let lib = find_lib_dir(&dst).unwrap_or_else(|| {
            panic!(
                "svt-av1-sys: SvtAv1Enc.lib not found under {}",
                dst.display()
            )
        });
        let mut note = String::from("miss\n");
        if let Some(c) = &cache {
            // Stage only what linking needs (the library dir), then publish it atomically.
            let stage = Path::new(&out).join("svt-cache-stage");
            let _ = fs::remove_dir_all(&stage);
            let name = lib.file_name().unwrap();
            match build_cache::copy_dir(&lib, &stage.join(name))
                .and_then(|()| build_cache::store(&c.root, &c.key, &stage, &c.description))
            {
                Ok(d) => note = format!("miss, stored {}\n", d.display()),
                // A cache that cannot be written is not a build failure.
                Err(e) => note = format!("miss, not stored: {e}\n"),
            }
            let _ = fs::remove_dir_all(&stage);
        }
        let _ = fs::write(&status, note);
        lib
    };
    if nasm.is_some() {
        println!("cargo:rustc-env=SVT_AV1_SYS_ASM=1");
    }
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static=SvtAv1Enc");

    cc::Build::new()
        .file(manifest.join("probe/layout.c"))
        .include(&api)
        .warnings(false)
        .compile("svt_layout");
}

fn find_lib_dir(install: &Path) -> Option<PathBuf> {
    [install.join("lib"), install.join("lib64")]
        .into_iter()
        .find(|d| d.join("SvtAv1Enc.lib").is_file() || d.join("libSvtAv1Enc.a").is_file())
}

struct CacheSetup {
    root: PathBuf,
    key: String,
    description: String,
}

/// The cache root and key for this build, or None when the cache is off. The key covers everything
/// that reaches the SVT build: the submodule commit, build.rs itself (the CMake definitions),
/// cmake's and NASM's versions, the CMake generator, the C compiler's identity and banner,
/// cargo's profile, opt-level, debug and target, and every compiler, flag or CMake variable in the
/// environment.
fn cache_setup(
    root: &Path,
    head: Option<&str>,
    cmake: &Path,
    nasm: Option<&Path>,
) -> Option<CacheSetup> {
    let var = |n: &str| env::var(n).ok();
    let cache_root = build_cache::cache_root(
        var("DEJAVU_NO_SVT_CACHE").as_deref(),
        var("DEJAVU_SVT_CACHE").as_deref(),
        env::var_os("DEJAVU_SVT_CACHE_DIR").as_deref(),
        env::var_os("LOCALAPPDATA").map(PathBuf::from),
    )?;
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut add = |k: &str, v: String| parts.push((k.to_string(), v));
    // A HEAD that is not a full sha (an unresolved branch ref) cannot key anything: cache off.
    if head.is_some_and(|h| !is_sha(h)) {
        return None;
    }
    // Without a git checkout, the top CMakeLists is the best stand-in for a commit.
    add(
        "svt-commit",
        head.map(str::to_string)
            .unwrap_or_else(|| fs::read_to_string(root.join("CMakeLists.txt")).unwrap_or_default()),
    );
    add("build.rs", include_str!("build.rs").to_string());
    // Uncommitted edits inside the submodule change the build without changing HEAD.
    add("svt-dirty", submodule_status(root));
    // The cmake and cc crates decide the defines and flags handed to CMake.
    add("crates", lock_versions(&["cmake", "cc"]));
    add("cmake", tool_banner(Command::new(cmake).arg("--version")));
    add(
        "nasm",
        match nasm {
            Some(n) => tool_banner(Command::new(n).arg("-v")),
            None => "none".into(),
        },
    );
    add(
        "generator",
        wanted_generator().unwrap_or_else(|| "default".into()),
    );
    for n in ["PROFILE", "OPT_LEVEL", "DEBUG", "TARGET", "HOST"] {
        add(n, var(n).unwrap_or_default());
    }
    match cc::Build::new().try_get_compiler() {
        Ok(tool) => {
            add("cc-path", tool.path().display().to_string());
            add("cc-args", format!("{:?}", tool.args()));
            // The identity is the compiler's own banner, run without our flags: cl.exe prints it
            // when started with no arguments (it suppresses it under -nologo).
            let mut cmd = Command::new(tool.path());
            for (k, v) in tool.to_command().get_envs() {
                if let Some(v) = v {
                    cmd.env(k, v);
                }
            }
            if !tool.is_like_msvc() {
                cmd.arg("--version");
            }
            add("cc-banner", tool_banner(&mut cmd));
        }
        Err(e) => add("cc-error", e.to_string()),
    }
    let mut envs: Vec<(String, String)> = env::vars()
        .filter(|(k, _)| affects_build(k))
        .map(|(k, v)| (k.to_ascii_uppercase(), v))
        .collect();
    envs.sort();
    for (k, v) in envs {
        println!("cargo:rerun-if-env-changed={k}");
        add(&format!("env:{k}"), v);
    }
    let description = parts
        .iter()
        .filter(|(k, _)| k != "build.rs")
        .map(|(k, v)| format!("{k}={}", v.replace('\n', " | ")))
        .collect::<Vec<_>>()
        .join("\n");
    let key = build_cache::cache_key(&parts);
    Some(CacheSetup {
        root: cache_root,
        key,
        description,
    })
}

/// Environment variables that can reach the SVT build through the cmake and cc crates, CMake
/// itself, the compiler or the MSVC environment. Cargo's per-package variables are not here.
fn affects_build(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    const EXACT: &[&str] = &[
        "CC",
        "CXX",
        "AR",
        "CFLAGS",
        "CXXFLAGS",
        "ASMFLAGS",
        "RANLIB",
        "LDFLAGS",
        "INCLUDE",
        "LIB",
        "LIBPATH",
        "NASM",
        "CMAKE",
        "SVT_AV1_ALLOW_NO_ASM",
        "CARGO_ENCODED_RUSTFLAGS",
    ];
    const PREFIX: &[&str] = &[
        "CMAKE_",
        "CC_",
        "CXX_",
        "CFLAGS_",
        "CXXFLAGS_",
        "AR_",
        "TARGET_",
        "HOST_",
        "CRATE_CC",
        "VSCMD_",
        "VCINSTALLDIR",
        "VCTOOLSINSTALLDIR",
        "WINDOWSSDK",
        "UCRT",
        "UNIVERSALCRT",
        "WINDOWSLIBPATH",
        "ASM_",
        "ASMFLAGS_",
    ];
    EXACT.contains(&n.as_str()) || PREFIX.iter().any(|p| n.starts_with(p))
}

/// The first lines a tool prints for a version query, or why it could not run.
fn tool_banner(cmd: &mut Command) -> String {
    match cmd.output() {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            text.lines().take(3).collect::<Vec<_>>().join("\n")
        }
        Err(e) => format!("unavailable: {e}"),
    }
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
    let mut sha = fs::read_to_string(&head).ok()?.trim().to_string();
    if let Some(r) = sha.strip_prefix("ref:").map(|r| r.trim().to_string()) {
        // A branch checkout: resolve through the loose ref, then packed-refs. Left as the raw
        // `ref: ...` text when it cannot be resolved (the cache then turns itself off).
        let loose = fs::read_to_string(git_dir.join(&r))
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| is_sha(t));
        let packed = || {
            fs::read_to_string(git_dir.join("packed-refs"))
                .ok()
                .and_then(|t| {
                    t.lines().find_map(|l| {
                        let (h, name) = l.split_once(' ')?;
                        (name == r && is_sha(h)).then(|| h.to_string())
                    })
                })
        };
        if let Some(found) = loose.or_else(packed) {
            sha = found;
        }
    }
    Some((head, sha))
}

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `git status --porcelain` of the submodule, or empty when git is unavailable.
fn submodule_status(root: &Path) -> String {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// `name@version` for each wanted package in the workspace Cargo.lock.
fn lock_versions(names: &[&str]) -> String {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let text = fs::read_to_string(manifest.join("../../Cargo.lock")).unwrap_or_default();
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for l in text.lines() {
        if let Some(n) = l.strip_prefix("name = \"") {
            cur = Some(n.trim_end_matches('"').to_string());
        } else if let Some(v) = l.strip_prefix("version = \"") {
            if let Some(n) = cur.take().filter(|n| names.contains(&n.as_str())) {
                out.push(format!("{n}@{}", v.trim_end_matches('"')));
            }
        }
    }
    out.join(",")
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
