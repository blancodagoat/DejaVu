//! Checks that the repo's public documents describe 2.0 and that the shipped tree stays clean.
//! Pure: it reads files from the workspace root and runs `git ls-files`; no window, no sound.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

fn exists(rel: &str) -> bool {
    root().join(rel).exists()
}

/// Names that must never appear in a public file. They are stored hex-encoded so this source
/// file does not contain them itself. Entries: the assistant's name and its vendor's name.
const FORBIDDEN_HEX: [&str; 2] = ["636c61756465", "616e7468726f706963"];

/// Paths that stay private (not part of the public tree). Hex-encoded for the same reason:
/// the root working-rules file name and the assistant settings folder prefix.
const PRIVATE_HEX: [&str; 2] = ["434c415544452e6d64", "2e636c617564652f"];

/// Plain private prefixes (no vendor name in them).
const PRIVATE_PREFIXES: [&str; 2] = ["docs/superpowers/", ".superpowers/"];

fn unhex(s: &str) -> String {
    let bytes: Vec<u8> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn contributing_is_rust_first() {
    let text = read("CONTRIBUTING.md");
    let first_block = text
        .split("```")
        .nth(1)
        .expect("CONTRIBUTING.md has a code block");
    assert!(
        first_block.contains("cargo"),
        "first code block: {first_block}"
    );
    for needle in [
        "release.ps1",
        "-DryRun",
        "docs/release-notes/",
        "v2.0.0-*",
        "third-party-notices.ps1",
        "Inno Setup",
    ] {
        assert!(text.contains(needle), "CONTRIBUTING.md lacks {needle}");
    }
    for banned in ["~8 MB", "under 1 MB", "github.com"] {
        assert!(!text.contains(banned), "CONTRIBUTING.md still has {banned}");
    }
}

#[test]
fn security_matches_2_0() {
    let text = read("SECURITY.md");
    assert!(!text.contains("There is no auto-updater"));
    assert!(!text.contains("github.com"));
    assert!(text.contains("update check"));
}

#[test]
fn templates_match_2_0() {
    for f in [
        ".forgejo/ISSUE_TEMPLATE/bug_report.md",
        ".forgejo/ISSUE_TEMPLATE/feature_request.md",
        ".forgejo/ISSUE_TEMPLATE/config.yml",
        ".forgejo/PULL_REQUEST_TEMPLATE.md",
    ] {
        assert!(exists(f), "{f} is missing");
        let t = read(f).to_lowercase();
        assert!(!t.contains("dotnet"), "{f} mentions dotnet");
        assert!(!t.contains("self-contained"), "{f} mentions self-contained");
    }
    let pr = read(".forgejo/PULL_REQUEST_TEMPLATE.md");
    assert!(pr.contains("cargo test --workspace --locked"));
    assert!(pr.contains("cargo clippy"));
    assert!(!exists(".github/ISSUE_TEMPLATE"));
    assert!(!exists(".github/PULL_REQUEST_TEMPLATE.md"));
}

/// `(name, version)` of every locked package that has a `source` line (so not workspace
/// members), read from Cargo.lock without a TOML parser.
fn locked_registry_packages() -> BTreeSet<(String, String)> {
    let lock = read("Cargo.lock");
    let mut out = BTreeSet::new();
    for block in lock.split("[[package]]").skip(1) {
        let (mut name, mut version, mut source) = (None, None, false);
        for line in block.lines() {
            if let Some(v) = line.strip_prefix("name = ") {
                name = Some(v.trim_matches('"').to_string());
            } else if let Some(v) = line.strip_prefix("version = ") {
                version = Some(v.trim_matches('"').to_string());
            } else if line.starts_with("source = ") {
                source = true;
            }
        }
        if source {
            out.insert((name.unwrap(), version.unwrap()));
        }
    }
    out
}

/// Package ids (`name version`) in the resolve for the Windows target, from `cargo metadata`.
fn windows_resolve() -> BTreeSet<String> {
    let out = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--offline",
            "--filter-platform",
            "x86_64-pc-windows-msvc",
        ])
        .current_dir(root())
        .output()
        .expect("cargo metadata runs");
    assert!(out.status.success(), "cargo metadata failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: BTreeSet<&str> = v["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    v["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| ids.contains(p["id"].as_str().unwrap()))
        .map(|p| {
            format!(
                "{} {}",
                p["name"].as_str().unwrap(),
                p["version"].as_str().unwrap()
            )
        })
        .collect()
}

#[test]
fn notices_cover_every_locked_crate() {
    let notices = read("THIRD-PARTY-NOTICES.txt");
    let headings: BTreeSet<&str> = notices.lines().collect();
    // The script lists crates it left out (not in the Windows resolve) in a comment at the end.
    let omitted: BTreeSet<&str> = notices
        .lines()
        .skip_while(|l| *l != "Crates left out: not built for x86_64-pc-windows-msvc")
        .skip(1)
        .filter_map(|l| l.strip_prefix("- "))
        .collect();
    let resolve = windows_resolve();
    let mut missing = Vec::new();
    for (name, version) in locked_registry_packages() {
        let heading = format!("{name} {version}");
        if headings.contains(heading.as_str()) {
            continue;
        }
        // A package may be absent only if the Windows resolve does not hold it.
        if omitted.contains(heading.as_str()) && !resolve.contains(&heading) {
            continue;
        }
        missing.push(heading);
    }
    assert!(
        missing.is_empty(),
        "not in THIRD-PARTY-NOTICES.txt: {missing:?}"
    );
    for h in &omitted {
        assert!(
            !resolve.contains(*h),
            "{h} is built for Windows but left out"
        );
    }
}

#[test]
fn contributing_lists_every_gated_suite() {
    let text = read("CONTRIBUTING.md");
    let dir = root().join("crates").join("dejavu-win").join("tests");
    let mut stems: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            (p.extension().is_some_and(|x| x == "rs"))
                .then(|| p.file_stem().unwrap().to_string_lossy().into_owned())
        })
        .collect();
    stems.push("exe".to_string());
    let missing: Vec<&String> = stems
        .iter()
        .filter(|s| !text.contains(&format!("`{s}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "CONTRIBUTING.md lacks suites: {missing:?}"
    );
    for needle in [
        "--profile gated",
        "test tones",
        "-Sign",
        "release-flags.ps1",
    ] {
        assert!(text.contains(needle), "CONTRIBUTING.md lacks {needle}");
    }
}

#[test]
fn notices_have_the_slint_licence() {
    let txt = read("THIRD-PARTY-NOTICES.txt");
    assert!(
        txt.contains("# Slint Royalty-free Desktop, Mobile, and Web Applications License"),
        "the notices lack the Slint licence title line"
    );
    assert!(txt.contains("Version 2.0"));
    let md = read("THIRD-PARTY-NOTICES.md");
    assert!(
        md.contains("AboutSlint"),
        "the Slint section names the in-app credit"
    );
}

#[test]
fn legacy_github_workflow_is_gone() {
    assert!(!exists(".github/workflows/build.yml"));
}

/// Files outside our ownership that currently hold a hit. Each entry is a path prefix and why.
/// Nothing is skipped silently: add a line here and report it.
const ALLOW_LIST: [(&str, &str); 3] = [
    (
        "crates/dejavu-core/src/config.rs",
        "unit-test fixture path with the made-up user name a",
    ),
    (
        "crates/dejavu/src/window/settings.rs",
        "unit-test fixture path with the made-up user name Player",
    ),
    (
        "tests/DejaVu.Tests/Tests.cs",
        "1.x test fixture path with a made-up user name",
    ),
];

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
}

/// True when a `<drive>:\Users\<name>\` path with a real-looking name is in `text`.
fn has_user_path(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let b = lower.as_bytes();
    let pat = ":\\users\\";
    let mut from = 0;
    while let Some(i) = lower[from..].find(pat) {
        let at = from + i;
        from = at + pat.len();
        if at == 0 || !b[at - 1].is_ascii_alphabetic() {
            continue;
        }
        let rest = &text[from..];
        let name: String = rest
            .chars()
            .take_while(|c| *c != '\\' && *c != '/' && !c.is_whitespace() && *c != '`' && *c != '"')
            .collect();
        let n = name.to_lowercase();
        let placeholder = n.starts_with('%')
            || n.starts_with('<')
            || n.starts_with('$')
            || ["you", "user", "username", "name", "public", "default", "x"].contains(&n.as_str());
        if !placeholder {
            return Some(format!("{}{}", &text[at - 1..from], name));
        }
    }
    None
}

#[test]
fn public_tree_is_clean() {
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root())
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git ls-files failed");
    let listing = String::from_utf8(out.stdout).unwrap();

    let forbidden: Vec<String> = FORBIDDEN_HEX.iter().map(|h| unhex(h)).collect();
    let mut private: Vec<String> = PRIVATE_HEX.iter().map(|h| unhex(h)).collect();
    private.extend(PRIVATE_PREFIXES.iter().map(|s| s.to_string()));

    let mut hits = Vec::new();
    for rel in listing.split('\0').filter(|s| !s.is_empty()) {
        let is_private = private.iter().any(|p| {
            if p.ends_with('/') {
                rel.starts_with(p.as_str())
            } else {
                rel == p
            }
        });
        if is_private {
            continue;
        }
        let Ok(bytes) = std::fs::read(root().join(rel)) else {
            continue; // a submodule path or a file deleted in the working tree
        };
        if !is_text(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lower = text.to_lowercase();
        let mut found = Vec::new();
        if forbidden.iter().any(|w| lower.contains(w.as_str())) {
            found.push("assistant or vendor name".to_string());
        }
        if let Some(p) = has_user_path(&text) {
            found.push(format!("user path {p}"));
        }
        if found.is_empty() {
            continue;
        }
        if ALLOW_LIST.iter().any(|(prefix, _)| rel.starts_with(prefix)) {
            continue;
        }
        hits.push(format!("{rel}: {}", found.join(", ")));
    }
    assert!(
        hits.is_empty(),
        "public tree has private content:\n{}",
        hits.join("\n")
    );
}

/// Files outside our ownership that may keep a reference to the private notes (1.x sources and
/// tests are never edited on this branch). Each entry is a path prefix and why. Empty today.
const PRIVATE_REF_ALLOW_LIST: [(&str, &str); 0] = [];

/// The public tree must stand alone: outside the private set no tracked text file names the
/// handoff notes, the plans folder or the private working folder. This file names the prefixes
/// itself, so it is the one exemption.
#[test]
fn public_tree_has_no_private_refs() {
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root())
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git ls-files failed");
    let listing = String::from_utf8(out.stdout).unwrap();

    let mut private: Vec<String> = PRIVATE_HEX.iter().map(|h| unhex(h)).collect();
    private.extend(PRIVATE_PREFIXES.iter().map(|s| s.to_string()));
    let needles = ["HANDOFF", "docs/superpowers/", ".superpowers/"];

    let mut hits = Vec::new();
    for rel in listing.split('\0').filter(|s| !s.is_empty()) {
        if rel == "crates/dejavu-core/tests/release_docs.rs" {
            continue;
        }
        let is_private = private.iter().any(|p| {
            if p.ends_with('/') {
                rel.starts_with(p.as_str())
            } else {
                rel == p
            }
        });
        if is_private {
            continue;
        }
        let Ok(bytes) = std::fs::read(root().join(rel)) else {
            continue;
        };
        if !is_text(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (n, line) in text.lines().enumerate() {
            if let Some(w) = needles.iter().find(|w| line.contains(**w)) {
                if PRIVATE_REF_ALLOW_LIST
                    .iter()
                    .any(|(prefix, _)| rel.starts_with(prefix))
                {
                    continue;
                }
                hits.push(format!("{rel}:{}: {w}", n + 1));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "public files point at private notes:\n{}",
        hits.join("\n")
    );
}

/// The public home of 2.0 is GitLab: every public document that names where releases live, or
/// where the update check goes, names gitlab.com/blancodadev/DejaVu and not the Forgejo repo.
/// (The private dev repo stays on Forgejo; it is not named in these files.)
#[test]
fn release_home_is_gitlab() {
    const HOME: &str = "https://gitlab.com/blancodadev/DejaVu";
    const OLD: &str = "git.blancodagoat.dev/blancodagoat/DejaVu";
    for f in [
        "README.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "installer/dejavu.iss",
        "packaging/scoop/README.md",
    ] {
        let t = read(f);
        assert!(!t.contains(OLD), "{f} still names the Forgejo repo");
        assert!(
            t.contains(HOME) || t.contains("GitLab"),
            "{f} does not name GitLab"
        );
    }
    let iss = read("installer/dejavu.iss");
    for line in [
        "AppPublisherURL=https://gitlab.com/blancodadev/DejaVu",
        "AppSupportURL=https://gitlab.com/blancodadev/DejaVu/-/issues",
        "AppUpdatesURL=https://gitlab.com/blancodadev/DejaVu/-/releases",
    ] {
        assert!(
            iss.lines().any(|l| l.trim_end() == line),
            "dejavu.iss lacks {line}"
        );
    }
    let readme = read("README.md");
    assert!(readme.contains("https://gitlab.com/blancodadev/DejaVu/-/releases/permalink/latest"));
    assert!(
        !readme.contains("git.blancodagoat.dev"),
        "README names the old update host"
    );
    let security = read("SECURITY.md");
    assert!(security.contains("https://gitlab.com/blancodadev/DejaVu/-/releases/permalink/latest"));
    assert!(security.contains("GitLab releases API"));
    let contributing = read("CONTRIBUTING.md");
    for needle in [
        "<https://gitlab.com/blancodadev/DejaVu/-/releases>",
        "by hand",
        "GITLAB_TOKEN",
        "/releases?per_page=10",
        "-Forge forgejo",
    ] {
        assert!(
            contributing.contains(needle),
            "CONTRIBUTING.md lacks {needle}"
        );
    }
    assert!(!contributing.contains("Forgejo prerelease"));
    assert!(!contributing.contains("?limit=10"));
}

// ---- README (Task 6) ----

/// winget and scoop wait until the owner decides the GitHub-hosted channels are back (C2), so
/// the README names neither while this is true.
const CHANNELS_PAUSED: bool = true;

/// Every millisecond figure the README may print, each with where it was measured. A figure
/// outside this list fails `readme_timing_is_measured`. Source for all of them: the stage 4
/// spike report `docs/superpowers/specs/2026-11-06-dejavu-2-stage4-spikes.md` (section C.3.1,
/// the sum route, 60 runs on this project's RTX 4070 SUPER PC) and the gated alignment suite
/// `crates/dejavu-win/tests/audio.rs` (`audio_tracks_stay_aligned` and
/// `audio_device_track_lag_within_3_ms`, 11 runs each on 2026-11-12). The stage 4 gate
/// (P13) report is the same data: no separate P13 file exists in the repo.
///   0.06  worst onset error of the calibrated sum route (track 1 with an app kept out)
///   0     what a sound inside a running stream read in 11 runs
///   3     the bar every sound inside a running stream is held to
///   4, 6  a Game track when its sound opens a stream of its own: 4 to 6 ms in 11 runs
///   11    a device track in the same case: 0 to 11 ms in 11 runs
///   19    the bound the tests hold that case to (the owner's bar is under 20 ms)
const MEASURED_MS: [&str; 7] = ["0", "0.06", "3", "4", "6", "11", "19"];

/// Numbers written as `<n> ms` (or `<n>ms`) in `text`, as the digit strings.
fn ms_figures(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'm' && bytes[i + 1] == b's' {
            let after = bytes.get(i + 2).copied();
            let word_end = !matches!(after, Some(c) if c.is_ascii_alphanumeric());
            let mut j = i;
            if j > 0 && bytes[j - 1] == b' ' {
                j -= 1;
            }
            let end = j;
            while j > 0 && (bytes[j - 1].is_ascii_digit() || bytes[j - 1] == b'.') {
                j -= 1;
            }
            if word_end && j < end {
                out.push(text[j..end].to_string());
            }
        }
        i += 1;
    }
    out
}

#[test]
fn ms_figures_reads_numbers_before_ms() {
    assert_eq!(
        ms_figures("within 3 ms, 0.06 ms and 11ms."),
        ["3", "0.06", "11"]
    );
    assert!(ms_figures("items, forms, ms-dos, arms").is_empty());
}

#[test]
fn readme_describes_2_0() {
    // Brackets stripped, so a markdown link reads as plain text.
    let text = read("README.md").replace(['[', ']'], "");
    for needle in [
        "per-app",
        "Built with Slint",
        "DejaVu-Setup-",
        "Run anyway",
        "Off, Mix or Own",
        "idle desktop",
        "separate tracks",
        "Upgrading from 1.x",
        "window.json",
        "apps.json",
        "New in 2.0",
        "at most six",
        "Per-game profiles",
        "HDR for a game whose profile turns it on",
        "never in a clip",
        "Shrink for new clips only",
        "What it cannot do",
        "Windows sounds leave track 1",
        "Discord in a browser tab is recorded with the browser",
        "exclusive mode",
    ] {
        assert!(text.contains(needle), "README lacks {needle}");
    }
}

#[test]
fn readme_drops_1_4_only_text() {
    let text = read("README.md").to_lowercase();
    for banned in [
        "clipcapgb",
        "clip folder cap",
        "there is no main window",
        "dotnet ",
        "~160 kb",
        "160 mb",
        "~8 mb",
        "a third smaller",
        "wiped on a clean exit",
        "no third-party components",
        "every setting lives in the tray menu",
        "a few times a day",
        "github.com",
        "export for discord",
        "self-contained",
        "portable",
        "one exe",
        "scoop",
        "winget",
    ] {
        assert!(!text.contains(banned), "README still has {banned}");
    }
}

#[test]
fn readme_keeps_required_sections() {
    let text = read("README.md");
    for needle in [
        "python tools/make-icons.py",
        "python tools/make-icons.py --out DIR",
        "assets/brand/guidelines.md",
        "cargo test --workspace --locked",
        "Built with [Slint]",
        "_emergency",
        "Upgrading from 1.x",
        "DejaVu-Setup-",
        "idle desktop",
        "Run anyway",
        "https://gitlab.com/blancodadev/DejaVu/-/releases/permalink/latest",
    ] {
        assert!(text.contains(needle), "README lacks {needle}");
    }
}

#[test]
fn readme_links_resolve() {
    let text = read("README.md");
    let mut targets = Vec::new();
    for marker in ["](", "src=\""] {
        let mut rest = text.as_str();
        while let Some(at) = rest.find(marker) {
            rest = &rest[at + marker.len()..];
            let end = rest.find([')', '"']).unwrap_or(rest.len());
            targets.push(rest[..end].to_string());
        }
    }
    assert!(!targets.is_empty());
    let mut private: Vec<String> = PRIVATE_HEX.iter().map(|h| unhex(h)).collect();
    private.extend(PRIVATE_PREFIXES.iter().map(|s| s.to_string()));
    for t in targets {
        if t.starts_with("http") || t.starts_with('#') || t.starts_with("mailto:") {
            continue;
        }
        let path = t.split('#').next().unwrap();
        assert!(
            exists(path),
            "README links to {path}, which is not in the repo"
        );
        assert!(
            !private
                .iter()
                .any(|p| path.starts_with(p.as_str()) || path == p),
            "README links to a private path: {path}"
        );
    }
}

#[test]
fn readme_has_no_paused_channels() {
    assert!(
        std::hint::black_box(CHANNELS_PAUSED),
        "flip the README tests together with the channels"
    );
    let text = read("README.md").to_lowercase();
    assert!(!text.contains("winget"));
    assert!(!text.contains("scoop install"));
}

#[test]
fn readme_timing_is_measured() {
    let text = read("README.md");
    let found = ms_figures(&text);
    assert!(!found.is_empty(), "the README states no timing");
    for f in found {
        assert!(
            MEASURED_MS.contains(&f.as_str()),
            "README prints {f} ms, which no report measured (MEASURED_MS)"
        );
    }
}

#[test]
fn readme_has_no_em_dash_and_no_assistant_names() {
    let text = read("README.md");
    assert!(!text.contains('\u{2014}'), "README has an em dash");
    let lower = text.to_lowercase();
    for hex in FORBIDDEN_HEX {
        assert!(
            !lower.contains(&unhex(hex)),
            "README names the assistant or its vendor"
        );
    }
}

#[test]
fn readme_tables_are_rectangular() {
    let text = read("README.md");
    let mut cols: Option<usize> = None;
    let mut in_code = false;
    for (n, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
        }
        if in_code {
            continue;
        }
        if line.trim_start().starts_with('|') {
            let count = line.matches('|').count() - line.matches("\\|").count();
            match cols {
                None => cols = Some(count),
                Some(c) => assert_eq!(
                    c,
                    count,
                    "README line {} has {count} pipes, table has {c}",
                    n + 1
                ),
            }
        } else {
            cols = None;
        }
    }
}
