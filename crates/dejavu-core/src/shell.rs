//! Command lines and log lines the shell builds (port of Program.cs helpers).

use std::path::Path;

/// `--takeover <pid>` (exactly two arguments, program name excluded): the pid of the
/// instance a "Restart as administrator" relaunch must wait for.
pub fn takeover_pid(args: &[String]) -> Option<u32> {
    match args {
        [flag, pid] if flag == "--takeover" => {
            // int.TryParse: surrounding whitespace and a leading '+' are accepted; a
            // negative pid parses there but names no process, so it is no wait here.
            let pid = pid.trim();
            pid.strip_prefix('+').unwrap_or(pid).parse().ok()
        }
        _ => None,
    }
}

/// The first log line of a run: version, elevation and where the exe runs from.
pub fn startup_line(pkg: &str, elevated: bool, exe: &Path) -> String {
    let elevation = if elevated { "elevated" } else { "not elevated" };
    format!("startup: v{pkg} {elevation} from {}", exe.display())
}

// StartupRegistry.cs: the scheduled task an elevated install starts from. Passed to
// schtasks.exe verbatim (`CommandExt::raw_arg`).
pub const SCHTASKS_DELETE: &str = "/Delete /F /TN DejaVu";
pub const SCHTASKS_QUERY: &str = "/Query /TN DejaVu";
pub const SCHTASKS_QUERY_VERBOSE: &str = "/Query /TN DejaVu /FO LIST /V";

/// A highest-run-level logon task that starts `exe`; the path is quoted inside the
/// quoted `/TR` value.
pub fn schtasks_create(exe: &Path) -> String {
    format!(
        "/Create /F /RL HIGHEST /SC ONLOGON /TN DejaVu /TR \"\\\"{}\\\"\"",
        exe.display()
    )
}

/// The HKCU Run value's data: the exe path, quoted.
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// Whether a verbose task listing runs `exe`. A task left over from an exe that has
/// since moved is worse than none (Windows runs a missing target without a word), so
/// only a listing carrying this exact path counts. The path, not the "Task To Run"
/// label, keeps this working on non-English Windows. Case-insensitive like .NET's
/// `OrdinalIgnoreCase`.
pub fn task_runs_exe(query_out: &str, exe: &Path) -> bool {
    let needle = fold(&exe.to_string_lossy());
    fold(query_out).contains(&needle)
}

/// Per-character simple uppercase, as `OrdinalIgnoreCase` compares.
fn fold(s: &str) -> String {
    s.chars().map(crate::text::ordinal_upper).collect()
}

/// Whether `exe` runs from a scoop install (`ScoopInstall.Active`): a scoop install
/// updates through scoop, since handing those users a raw exe download would orphan
/// their package.
pub fn scoop_active(exe: &Path) -> bool {
    fold(&exe.to_string_lossy()).contains(&fold("\\scoop\\apps\\"))
}

/// Two commands on purpose: "scoop update <app>" alone compares against the LOCAL
/// bucket clone and happily reports a stale version as latest; the bare "scoop update"
/// first is what actually pulls the buckets.
pub const SCOOP_UPDATE: &str = "scoop update; scoop update dejavu";

/// powershell.exe's arguments for the scoop update: the whole update in a visible
/// terminal, then a relaunch that passes `pid` as `--takeover`, so the new instance
/// waits out this one's shutdown instead of concluding "already running". The exe path
/// survives the update: scoop swaps the "current" junction underneath it. A `'` in the
/// path is doubled for the single-quoted PowerShell string (deviation 5).
pub fn scoop_relaunch_args(exe: &Path, pid: u32) -> String {
    let exe = exe.to_string_lossy().replace('\'', "''");
    format!(
        "-NoProfile -Command \"{SCOOP_UPDATE}; Start-Process '{exe}' -ArgumentList '--takeover {pid}'\""
    )
}

/// `Local\DejaVu.<base>`: the single-instance mutex (`SingleInstance`) and the named events
/// (`ShowSettings`, `Quit`), byte for byte 1.4's. `instance` (the exe's `DEJAVU_TEST_INSTANCE`
/// test hook, never read in a shipped build) appends `.<instance>`, so exe tests run side by
/// side without sharing these with each other or with a real DejaVu. Only ASCII letters,
/// digits, `-` and `_` are kept, at most 64 of them; nothing left means no suffix.
pub fn named_object(base: &str, instance: Option<&str>) -> String {
    let suffix: String = instance
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if suffix.is_empty() {
        format!("Local\\DejaVu.{base}")
    } else {
        format!("Local\\DejaVu.{base}.{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s<const N: usize>(a: [&str; N]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn takeover() {
        assert_eq!(takeover_pid(&s(["--takeover", "42"])), Some(42));
        for a in [
            s(["--takeover"]),
            s(["--takeover", "x"]),
            s(["--takeover", "42", "y"]),
            s(["--other", "42"]),
        ] {
            assert_eq!(takeover_pid(&a), None);
        }
        assert_eq!(takeover_pid(&[]), None);
        // int.TryParse: surrounding whitespace and a leading sign are accepted.
        assert_eq!(takeover_pid(&s(["--takeover", " +7 "])), Some(7));
        assert_eq!(takeover_pid(&s(["--takeover", "-1"])), None);
    }

    #[test]
    fn startup() {
        assert_eq!(
            startup_line("2.0.0-beta.1", false, Path::new("C:\\d\\DejaVu.exe")),
            "startup: v2.0.0-beta.1 not elevated from C:\\d\\DejaVu.exe"
        );
        assert_eq!(
            startup_line("2.0.0", true, Path::new("C:\\d\\DejaVu.exe")),
            "startup: v2.0.0 elevated from C:\\d\\DejaVu.exe"
        );
    }

    #[test]
    fn schtasks_and_run_value() {
        assert_eq!(SCHTASKS_DELETE, "/Delete /F /TN DejaVu");
        assert_eq!(SCHTASKS_QUERY, "/Query /TN DejaVu");
        assert_eq!(SCHTASKS_QUERY_VERBOSE, "/Query /TN DejaVu /FO LIST /V");
        assert_eq!(
            schtasks_create(Path::new("C:\\a b\\DejaVu.exe")),
            "/Create /F /RL HIGHEST /SC ONLOGON /TN DejaVu /TR \"\\\"C:\\a b\\DejaVu.exe\\\"\""
        );
        assert_eq!(
            run_value(Path::new("C:\\x\\DejaVu.exe")),
            "\"C:\\x\\DejaVu.exe\""
        );
    }

    #[test]
    fn task_runs_exe_matches_the_path_case_insensitively() {
        let exe = Path::new("C:\\x\\DejaVu.exe");
        assert!(task_runs_exe("Task To Run: \"c:\\X\\dejavu.exe\"", exe));
        assert!(!task_runs_exe("Task To Run: C:\\old\\DejaVu.exe", exe));
        assert!(!task_runs_exe("", exe));
        // The path, not the label: non-English Windows names the field differently.
        assert!(task_runs_exe(
            "Auszuf\u{fc}hrende Aufgabe: C:\\X\\DEJAVU.EXE",
            exe
        ));
        // Non-ASCII folders fold too (OrdinalIgnoreCase).
        let jose = Path::new("C:\\Users\\Jos\u{e9}\\DejaVu.exe");
        assert!(task_runs_exe("C:\\USERS\\JOS\u{c9}\\DEJAVU.EXE", jose));
        assert!(!task_runs_exe("C:\\Users\\Jose\\DejaVu.exe", jose));
    }

    #[test]
    fn scoop() {
        assert!(scoop_active(Path::new(
            "C:\\Users\\a\\scoop\\apps\\dejavu\\current\\DejaVu.exe"
        )));
        assert!(scoop_active(Path::new(
            "D:\\SCOOP\\Apps\\dejavu\\1.4.0\\DejaVu.exe"
        )));
        assert!(!scoop_active(Path::new("C:\\Users\\a\\scoop\\DejaVu.exe")));
        assert!(!scoop_active(Path::new("C:\\Tools\\DejaVu.exe")));
        assert_eq!(SCOOP_UPDATE, "scoop update; scoop update dejavu");
        assert_eq!(
            scoop_relaunch_args(Path::new("C:\\O'B\\DejaVu.exe"), 7),
            "-NoProfile -Command \"scoop update; scoop update dejavu; Start-Process 'C:\\O''B\\DejaVu.exe' -ArgumentList '--takeover 7'\""
        );
    }

    #[test]
    fn named_objects_are_1_4_s_without_an_instance() {
        assert_eq!(
            named_object("SingleInstance", None),
            "Local\\DejaVu.SingleInstance"
        );
        assert_eq!(named_object("Quit", None), "Local\\DejaVu.Quit");
        assert_eq!(
            named_object("ShowSettings", Some("")),
            "Local\\DejaVu.ShowSettings"
        );
        // Nothing usable left is no suffix, never a trailing dot.
        assert_eq!(named_object("Quit", Some("\\ ./")), "Local\\DejaVu.Quit");
    }

    #[test]
    fn named_objects_take_the_test_instance() {
        assert_eq!(
            named_object("Quit", Some("exe-123_chrome")),
            "Local\\DejaVu.Quit.exe-123_chrome"
        );
        // A backslash would name another namespace: it is dropped with the rest.
        assert_eq!(
            named_object("SingleInstance", Some("a\\b c.d")),
            "Local\\DejaVu.SingleInstance.abcd"
        );
        let long = "x".repeat(100);
        assert_eq!(
            named_object("Quit", Some(&long)),
            format!("Local\\DejaVu.Quit.{}", "x".repeat(64))
        );
    }

    #[test]
    fn startup_line_for_the_final_version() {
        assert_eq!(
            startup_line("2.0.0", false, Path::new("C:\\d\\DejaVu.exe")),
            "startup: v2.0.0 not elevated from C:\\d\\DejaVu.exe"
        );
    }
}
