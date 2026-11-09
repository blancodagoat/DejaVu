//! The prefilled GitHub issue a failure balloon opens (port of `IssueReport.cs`).
//!
//! Failure reporting keeps "never phones home" literally true: the app only builds a
//! prefilled new-issue URL and hands it to the browser, where the user reads exactly
//! what would be sent and submits it themselves, or closes the tab.

use crate::text::{ordinal_upper, tail_utf16, utf16_len};

/// GitHub 414s somewhere past 8 KB of URL; the encoded log tail is the bulk of it.
pub const MAX_LOG: usize = 1800;

/// `AppInfo.GitHubUrl`.
pub const GITHUB_URL: &str = "https://github.com/blancodagoat/dejavu";

/// The issue's environment line: `v{pkg} · Windows {maj.min.build.rev} · AV1 hw: {yes|no}`,
/// plus ` (off this session)` when the hardware is there but AV1 was ruled out (1.5).
pub fn environment(pkg: &str, windows: [u32; 4], av1: bool, av1_off: bool) -> String {
    let [major, minor, build, revision] = windows;
    format!(
        "v{pkg} \u{b7} Windows {major}.{minor}.{build}.{revision} \u{b7} AV1 hw: {}{}",
        if av1 { "yes" } else { "no" },
        if av1 && av1_off {
            " (off this session)"
        } else {
            ""
        }
    )
}

/// The new-issue URL: title and body prefilled, the log tail scrubbed of identity and
/// cut to `MAX_LOG` UTF-16 units (never splitting a surrogate pair).
pub fn build_url(
    context: &str,
    environment: &str,
    log_tail: &str,
    profile: &str,
    user: &str,
) -> String {
    let log_tail = tail_utf16(log_tail, MAX_LOG);
    let body = format!(
        "**What happened:** {context}\n\n**Environment:** {environment}\n\n**Log tail:**\n```\n{}\n```\n",
        scrub(log_tail, profile, user)
    );
    format!(
        "{GITHUB_URL}/issues/new?title={}&body={}",
        escape_data_string(&format!("{context} (from the app)")),
        escape_data_string(&body)
    )
}

/// Log lines carry paths; paths carry the username. Neither belongs in a public issue.
/// The profile path goes first (case-insensitive), then the bare name, word-bounded and
/// only for names of 3+ characters: a username like "PC" or "user" used to shred every
/// unrelated occurrence in the log.
pub fn scrub(text: &str, profile: &str, user: &str) -> String {
    let mut text = text.to_string();
    if !profile.is_empty() {
        text = replace_ignore_case(&text, profile, "~", false);
    }
    if utf16_len(user) >= 3 {
        text = replace_ignore_case(&text, user, "<user>", true);
    }
    text
}

/// .NET `Uri.EscapeDataString`: RFC 3986 unreserved characters stay, everything else
/// is percent-encoded as UTF-8 with uppercase hex.
pub fn escape_data_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// .NET regex `\w`: letters, digits, marks, connector punctuation, ZWNJ and ZWJ.
fn is_word(c: char) -> bool {
    c.is_alphanumeric()
        || c == '_'
        || matches!(c, '\u{200C}' | '\u{200D}' | '\u{203F}' | '\u{2040}')
}

/// Left-to-right, non-overlapping, per-character case-insensitive replace. With
/// `word_bounded`, a match must also sit on regex `\b` boundaries at both ends.
fn replace_ignore_case(text: &str, pattern: &str, with: &str, word_bounded: bool) -> String {
    let pattern: Vec<char> = pattern.chars().map(ordinal_upper).collect();
    let chars: Vec<char> = text.chars().collect();
    let n = pattern.len();
    let boundary = |k: usize| {
        let before = k > 0 && is_word(chars[k - 1]);
        let after = k < chars.len() && is_word(chars[k]);
        before != after
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let hit = n > 0
            && i + n <= chars.len()
            && chars[i..i + n]
                .iter()
                .zip(&pattern)
                .all(|(&c, &p)| ordinal_upper(c) == p)
            && (!word_bounded || (boundary(i) && boundary(i + n)));
        if hit {
            out.push_str(with);
            i += n;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_is_word_bounded() {
        // Tests.cs: username scrubbed at word boundaries.
        assert_eq!(
            scrub("saved by Jax_ok for Jax", "C:\\Users\\Jax", "Jax"),
            "saved by Jax_ok for <user>"
        );
        // Two-letter username left alone.
        assert_eq!(scrub("PC restarted", "C:\\Users\\PC", "PC"), "PC restarted");
        // The profile path folds first, case-insensitively.
        assert_eq!(
            scrub(
                "C:\\Users\\casey\\x and casey again",
                "C:\\Users\\casey",
                "casey"
            ),
            "~\\x and <user> again"
        );
        assert_eq!(
            scrub("c:\\USERS\\Casey\\v CASEY", "C:\\Users\\casey", "casey"),
            "~\\v <user>"
        );
        // Word boundaries are Unicode-aware, and digits count as word characters.
        assert_eq!(
            scrub("Jaxé Jax2 éJax Jax.", "", "Jax"),
            "Jaxé Jax2 éJax <user>."
        );
        // An empty profile is not a pattern.
        assert_eq!(scrub("abc", "", ""), "abc");
        // Non-ASCII names fold too.
        assert_eq!(scrub("by JOSÉ.", "", "José"), "by <user>.");
    }

    #[test]
    fn issue_url_scrubs_and_targets_the_repo() {
        let u = build_url(
            "Save failed",
            "v2 \u{b7} Windows 10.0.26100.0 \u{b7} AV1 hw: no",
            "saved clip.mp4 for casey",
            "C:\\Users\\casey",
            "casey",
        );
        assert!(u.starts_with("https://github.com/blancodagoat/dejavu/issues/new?title="));
        assert!(u.contains("clip.mp4"));
        assert!(!u.to_lowercase().contains("casey"));
        assert!(u.starts_with(&format!(
            "{GITHUB_URL}/issues/new?title=Save%20failed%20%28from%20the%20app%29&body="
        )));
        // Tests.cs: the log reaches the URL with its path scrubbed.
        let u = build_url(
            "Recording failed",
            "e",
            "2026-08-12 saved C:\\Users\\casey\\Videos\\DejaVu\\clip.mp4",
            "C:\\Users\\casey",
            "casey",
        );
        assert!(u.contains(&escape_data_string("~\\Videos\\DejaVu\\clip.mp4")));
        assert!(!u.to_lowercase().contains("casey"));
    }

    #[test]
    fn issue_body_layout() {
        let u = build_url("ctx", "env", "log", "", "");
        let body =
            "**What happened:** ctx\n\n**Environment:** env\n\n**Log tail:**\n```\nlog\n```\n";
        assert_eq!(
            u,
            format!(
                "{GITHUB_URL}/issues/new?title=ctx%20%28from%20the%20app%29&body={}",
                escape_data_string(body)
            )
        );
    }

    #[test]
    fn huge_log_tail_stays_under_the_url_limit() {
        assert!(build_url("x", "e", &"x".repeat(100_000), "", "").len() < 8000);
        assert!(
            build_url("t", "e", &"x".repeat(100_000), "C:\\Users\\casey", "casey").len() < 8000
        );
        // The cut keeps the newest end and never splits a surrogate pair.
        let tail = format!("{}{}", "a".repeat(10), "\u{1F600}".repeat(1000));
        let u = build_url("t", "e", &tail, "", "");
        assert!(!u.contains("aaa"));
    }

    #[test]
    fn escape_data_string_matches_dotnet() {
        assert_eq!(escape_data_string("a b\u{b7}~"), "a%20b%C2%B7~");
        assert_eq!(escape_data_string("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(
            escape_data_string("!*'()&=+/?#\n\u{1F600}"),
            "%21%2A%27%28%29%26%3D%2B%2F%3F%23%0A%F0%9F%98%80"
        );
    }

    #[test]
    fn environment_line() {
        assert_eq!(
            environment("2.0.0-beta.1", [10, 0, 26100, 0], false, false),
            "v2.0.0-beta.1 \u{b7} Windows 10.0.26100.0 \u{b7} AV1 hw: no"
        );
        assert_eq!(
            environment("2.0.0", [10, 0, 19045, 0], true, false),
            "v2.0.0 \u{b7} Windows 10.0.19045.0 \u{b7} AV1 hw: yes"
        );
        assert_eq!(
            environment("2.0.0", [10, 0, 19045, 0], true, true),
            "v2.0.0 \u{b7} Windows 10.0.19045.0 \u{b7} AV1 hw: yes (off this session)"
        );
        assert_eq!(
            environment("2.0.0", [10, 0, 19045, 0], false, true),
            "v2.0.0 \u{b7} Windows 10.0.19045.0 \u{b7} AV1 hw: no",
            "no hardware: nothing to turn off"
        );
    }
}
