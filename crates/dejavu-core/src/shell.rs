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
    s.chars()
        .map(|c| {
            let mut up = c.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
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
}
