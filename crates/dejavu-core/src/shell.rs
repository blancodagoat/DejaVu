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
}
