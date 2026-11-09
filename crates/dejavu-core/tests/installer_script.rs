//! Text checks on `installer/dejavu.iss`, the per-user setup script (stage 5 Task 2a).
//!
//! The setup must stay per-user (no admin, no all-users paths or keys), must never reach
//! for the shared user data, and must use 1.4's identifiers byte for byte by default.
//! `sandbox_install` runs the sandboxed install tests (needs Inno Setup 6); it is ignored
//! by default and run by name: `cargo test -p dejavu-core --test installer_script -- --ignored`.

use std::path::PathBuf;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn script() -> String {
    let path = repo().join("installer").join("dejavu.iss");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Lines that are not comments (`;` in sections, `//` and `{ }` comments in code are rare
/// enough here that only whole-line `;` and `//` comments are dropped).
fn entries(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(';') && !l.starts_with("//"))
        .collect()
}

fn directive<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    let prefix = format!("{name}=");
    entries(text)
        .into_iter()
        .filter(|l| l.len() >= prefix.len() && l[..prefix.len()].eq_ignore_ascii_case(&prefix))
        .map(|l| l[prefix.len()..].trim())
        .collect()
}

/// The default `#define <name> "<value>"` (the one guarded by `#ifndef <name>`).
fn default_define(text: &str, name: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let guard = format!("#ifndef {name}");
    let start = lines
        .iter()
        .position(|l| *l == guard)
        .unwrap_or_else(|| panic!("no `{guard}`"));
    let def = format!("#define {name} ");
    let line = lines[start + 1..]
        .iter()
        .find(|l| l.starts_with(&def))
        .unwrap_or_else(|| panic!("no default `{def}`"));
    let value = line[def.len()..].trim();
    assert!(
        value.starts_with('"') && value.ends_with('"') && value.len() >= 2,
        "default {name} is not one string literal: {value}"
    );
    value[1..value.len() - 1].to_string()
}

#[test]
fn per_user_only() {
    let text = script();
    assert_eq!(directive(&text, "PrivilegesRequired"), vec!["lowest"]);
    assert!(
        !text.contains("PrivilegesRequiredOverridesAllowed"),
        "setup must never offer an all-users install"
    );
    assert_eq!(
        directive(&text, "DefaultDirName"),
        vec![r"{localappdata}\Programs\DejaVu"]
    );
}

#[test]
fn no_machine_wide_or_user_data_paths() {
    let text = script();
    for line in entries(&text) {
        let lower = line.to_ascii_lowercase();
        for bad in [
            "{commonappdata}",
            "{commonpf}",
            "{commonpf32}",
            "{commonpf64}",
            "{autopf}",
            "{autopf32}",
            "{autopf64}",
            "{userappdata}",
            "{localappdata}\\dejavu",
            "{commonprograms}",
            "{commondesktop}",
        ] {
            assert!(!lower.contains(bad), "`{bad}` in: {line}");
        }
        for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
            assert!(
                !matches!(
                    token,
                    "hklm" | "hklm32" | "hklm64" | "hka" | "hka32" | "hka64"
                ),
                "machine-wide registry root `{token}` in: {line}"
            );
        }
    }
}

#[test]
fn default_names_are_1_4_s() {
    let text = script();
    assert_eq!(default_define(&text, "MutexName"), "DejaVu.SingleInstance");
    assert_eq!(default_define(&text, "QuitEvent"), r"Local\DejaVu.Quit");
    assert_eq!(
        default_define(&text, "RunKey"),
        r"Software\Microsoft\Windows\CurrentVersion\Run"
    );
    assert_eq!(default_define(&text, "RunName"), "DejaVu");
    assert_eq!(default_define(&text, "TaskName"), "DejaVu");
    assert_eq!(default_define(&text, "AppNameValue"), "DejaVu");
    // The mutex is opened session-local, the same object as Local\DejaVu.SingleInstance.
    assert!(text.contains(r"'Local\{#MutexName}'"));
    assert!(text.contains("'{#QuitEvent}'"));
}

#[test]
fn app_id_is_a_fixed_guid() {
    let text = script();
    assert_eq!(directive(&text, "AppId"), vec!["{#AppIdValue}"]);
    let id = default_define(&text, "AppIdValue");
    // Inno writes a literal `{` as `{{`.
    let guid = id
        .strip_prefix("{{")
        .and_then(|g| g.strip_suffix('}'))
        .unwrap_or_else(|| panic!("AppId default is not {{{{GUID}}: {id}"));
    let groups: Vec<&str> = guid.split('-').collect();
    let lens: Vec<usize> = groups.iter().map(|g| g.len()).collect();
    assert_eq!(lens, vec![8, 4, 4, 4, 12], "not a GUID: {guid}");
    assert!(
        guid.chars().all(|c| c == '-' || c.is_ascii_hexdigit()),
        "not a GUID: {guid}"
    );
}

#[test]
fn output_name_is_the_release_contract() {
    let text = script();
    assert!(
        directive(&text, "OutputBaseFilename").contains(&"DejaVu-Setup-{#AppVersion}"),
        "the release setup must be DejaVu-Setup-<version>.exe"
    );
    assert_eq!(directive(&text, "VersionInfoProductName"), vec!["DejaVu"]);
    assert_eq!(
        directive(&text, "VersionInfoVersion"),
        vec!["{#FileVersion}"]
    );
    assert_eq!(
        directive(&text, "VersionInfoProductTextVersion"),
        vec!["{#AppVersion}"]
    );
}

#[test]
fn never_creates_or_deletes_a_scheduled_task() {
    let text = script().to_ascii_lowercase();
    assert!(!text.contains("/create"), "schtasks /Create in dejavu.iss");
    assert!(!text.contains("/delete"), "schtasks /Delete in dejavu.iss");
    assert!(text.contains("/query /tn"));
}

#[test]
fn never_kills_or_lets_restart_manager_close_apps() {
    let text = script();
    assert_eq!(directive(&text, "CloseApplications"), vec!["no"]);
    let lower = text.to_ascii_lowercase();
    for bad in ["taskkill", "terminateprocess", "/f /im"] {
        assert!(!lower.contains(bad), "`{bad}` in dejavu.iss");
    }
}

#[cfg(windows)]
#[test]
#[ignore = "installer"]
fn sandbox_install() {
    let script = repo()
        .join("tools")
        .join("installer")
        .join("test-installer.ps1");
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        // A pwsh 7 parent's module path hides Windows PowerShell's own modules (Get-FileHash).
        .env_remove("PSModulePath")
        .status()
        .expect("run test-installer.ps1");
    assert!(status.success(), "test-installer.ps1 failed: {status}");
}
