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
