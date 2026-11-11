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

fn build_script() -> String {
    let path = repo().join("tools").join("installer").join("build.ps1");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn signing_is_off_by_default() {
    let text = script();
    let mut seen = 0;
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("signtool=") || lower.starts_with("signeduninstaller=") {
            seen += 1;
            assert!(
                inside_ifdef_sign(&text, line),
                "`{line}` is not inside `#ifdef Sign`"
            );
        }
    }
    assert_eq!(
        seen, 2,
        "expected one SignTool and one SignedUninstaller line"
    );
}

/// True when the first line equal to `target` sits inside an `#ifdef Sign` block.
fn inside_ifdef_sign(text: &str, target: &str) -> bool {
    let mut stack: Vec<bool> = Vec::new();
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("#ifdef ")
            || lower.starts_with("#ifndef ")
            || lower.starts_with("#if ")
        {
            stack.push(line == "#ifdef Sign");
        } else if lower.starts_with("#endif") {
            stack.pop();
        } else if line == target {
            return stack.iter().any(|s| *s);
        }
    }
    false
}

#[test]
fn build_script_signs_only_when_asked() {
    let text = build_script();
    let lower = text.to_ascii_lowercase();
    assert!(
        !lower.contains("signtool"),
        "a signtool path or name in build.ps1"
    );
    // Split at the `if ($Sign)` branch that adds ISCC arguments.
    let list_at = text
        .find("$isccArgs = @(")
        .expect("no default ISCC argument list");
    let at = list_at
        + text[list_at..]
            .find("if ($Sign) {")
            .expect("no `if ($Sign)` branch after the ISCC argument list");
    let before = &text[..at];
    let iscc_args_line = before
        .lines()
        .find(|l| l.trim_start().starts_with("$isccArgs = @("))
        .expect("no default ISCC argument list");
    assert!(
        !iscc_args_line.contains("/DSign") && !iscc_args_line.contains("\"/S"),
        "the default ISCC arguments carry a signing switch: {iscc_args_line}"
    );
    // Every /DSign and /S<name> argument sits at or after the branch.
    for (i, _) in text.match_indices("/DSign") {
        assert!(i > at, "/DSign outside the -Sign branch");
    }
    for (i, _) in text.match_indices("\"/S") {
        assert!(i > at, "an /S argument outside the -Sign branch");
    }
    assert!(text.contains("/DSign=1"));
    assert!(text.contains("/SDejaVuSign="));
    assert!(text.contains("DEJAVU_SIGN_COMMAND"));
}

#[test]
fn build_script_finds_the_source_exe_argument_by_name() {
    let text = build_script();
    assert!(
        !(0..10).any(|n| text.contains(&format!("$isccArgs[{n}]"))),
        "build.ps1 indexes $isccArgs by position; look the argument up by its /DSourceExe= prefix"
    );
    assert!(text.contains("/DSourceExe=*"));
}

#[test]
fn installer_readme_has_no_control_characters() {
    let path = repo().join("installer").join("README.md");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    for (i, b) in bytes.iter().enumerate() {
        let line_end = *b == 0x0a || *b == 0x09;
        let crlf = *b == 0x0d && bytes.get(i + 1) == Some(&0x0a);
        assert!(
            *b >= 0x20 || line_end || crlf,
            "control byte {b:#04x} at offset {i} in installer/README.md"
        );
    }
}

#[cfg(windows)]
#[test]
fn sign_without_template_fails() {
    let build = repo().join("tools").join("installer").join("build.ps1");
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&build)
        .args(["-Exe", "dummy-does-not-matter.exe", "-Sign"])
        .env_remove("DEJAVU_SIGN_COMMAND")
        .env_remove("PSModulePath")
        .output()
        .expect("run build.ps1");
    assert_eq!(out.status.code(), Some(3), "exit code");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("signing asked for but no -SignCommand or DEJAVU_SIGN_COMMAND"),
        "stderr: {err}"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "installer"]
fn default_build_is_unsigned() {
    let dir = std::env::temp_dir().join(format!("s5d_unsigned_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("DejaVu.exe");
    // This test binary: a real PE that nobody has signed.
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let build = repo().join("tools").join("installer").join("build.ps1");
    let out_dir = dir.join("out");
    let ps = |args: &[&str]| {
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass"])
            .args(args)
            .env_remove("DEJAVU_SIGN_COMMAND")
            .env_remove("PSModulePath")
            .output()
            .expect("run powershell")
    };
    let built = ps(&[
        "-File",
        build.to_str().unwrap(),
        "-Exe",
        exe.to_str().unwrap(),
        "-Version",
        "2.0.0-beta.1",
        "-Test",
        "signoff",
        "-OutDir",
        out_dir.to_str().unwrap(),
    ]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    let setup = out_dir.join("DejaVuTest-signoff-Setup.exe");
    assert!(setup.is_file(), "no setup at {}", setup.display());
    for file in [&setup, &exe] {
        let q = format!(
            "(Get-AuthenticodeSignature -LiteralPath '{}').Status",
            file.display()
        );
        let r = ps(&["-Command", &q]);
        let status = String::from_utf8_lossy(&r.stdout).trim().to_string();
        assert_eq!(status, "NotSigned", "{}", file.display());
    }
    let q = format!(
        "$v=(Get-Item -LiteralPath '{}').VersionInfo; \"$($v.ProductName.Trim())|$($v.ProductVersion.Trim())|$($v.FileVersion.Trim())\"",
        setup.display()
    );
    let r = ps(&["-Command", &q]);
    assert_eq!(
        String::from_utf8_lossy(&r.stdout).trim(),
        "DejaVu|2.0.0-beta.1|1.99.1.0"
    );
    let _ = std::fs::remove_dir_all(&dir);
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
