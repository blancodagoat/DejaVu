//! The failure report a balloon click copies (port of `IssueReport.cs`, 1.5.1).
//!
//! Failure reporting keeps "never phones home" literally true: the app copies a short
//! report (what happened, the environment, a scrubbed log tail) to the clipboard and opens
//! the DejaVu Discord, where the user reads it and pastes it in #support, or doesn't.

use crate::text::{fit_utf16, ordinal_upper, tail_utf16, utf16_len};

/// A Discord message holds 2000 characters; the report around the log tail takes ~250.
pub const MAX_LOG: usize = 1400;

/// One Discord message, in UTF-16 units (`IssueReport.MaxReportChars`).
pub const MAX_REPORT: usize = 2000;

/// `AppInfo.SupportInvite`: the DejaVu Discord, a permanent invite.
pub const SUPPORT_INVITE: &str = "https://discord.gg/NHke2BwRA6";

/// A prerelease (`2.0.0-beta.1`): the window's rail and the tray offer "Report a bug".
pub fn is_beta(pkg: &str) -> bool {
    pkg.contains('-')
}

/// The public repo's new-issue page. Its bug template's headings are in `github_body`.
pub const ISSUES_NEW: &str = "https://github.com/blancodagoat/DejaVu/issues/new";

/// The longest new-issue URL the report builds. GitHub answers 414 past its own limit
/// (undocumented, about 8 KB); the log tail shrinks until the URL fits under this.
pub const MAX_ISSUE_URL: usize = 6000;

/// The developer's Ko-fi page, linked from the bottom of the window's rail.
pub const KOFI: &str = "https://ko-fi.com/blancoleo";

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

/// The clipboard report: what happened, the environment and the log tail scrubbed of
/// identity and cut to `MAX_LOG` UTF-16 units (never splitting a surrogate pair). The
/// whole report is cut to `MAX_REPORT` and a cut report still closes its code block.
pub fn build_report(
    context: &str,
    environment: &str,
    log_tail: &str,
    profile: &str,
    user: &str,
) -> String {
    let log_tail = tail_utf16(log_tail, MAX_LOG);
    let report = format!(
        "**What happened:** {context}\n**Environment:** {environment}\n**Log tail:**\n```\n{}\n```",
        scrub(log_tail, profile, user)
    );
    if utf16_len(&report) <= MAX_REPORT {
        report
    } else {
        format!("{}\n```", fit_utf16(&report, MAX_REPORT - 4))
    }
}

/// The GitHub issue body: the bug template's headings, the environment filled in and
/// the scrubbed log tail. No `labels` or `template` in the URL: a user without triage
/// rights gets a 404 for `labels`, and `template` may override `body`.
/// `log` is already scrubbed (`github_issue_url` scrubs before it cuts).
pub fn github_body(environment: &str, log: &str) -> String {
    // A log line holding a fence would close the block early.
    let log = log.replace("```", "'''");
    format!(
        "**What happened**\n\n\n\n**What you expected**\n\n\n\n**Steps to reproduce**\n\n1.\n2.\n\n\
         **Setup**\n\n- {environment}\n- Displays (count, resolutions, DPI scaling if you know it):\n\
         - Did this start after upgrading from 1.x?\n\n\
         **Log** (the end of log.txt; your user name and profile folder are already taken out. \
         Read it through before posting.)\n\n```\n{log}\n```\n"
    )
}

/// The new-issue URL carrying `github_body`, with as much of the log's newest end as
/// fits under `MAX_ISSUE_URL`. The whole tail is scrubbed first and every cut starts at
/// a line: a cut inside the profile path would leave the end of the user name, which no
/// scrub matches.
pub fn github_issue_url(environment: &str, log_tail: &str, profile: &str, user: &str) -> String {
    let log = scrub(log_tail, profile, user);
    let mut keep = MAX_LOG;
    loop {
        let mut tail = tail_utf16(&log, keep);
        if tail.len() < log.len() {
            tail = tail.find('\n').map_or("", |i| &tail[i + 1..]);
        }
        let body = github_body(environment, tail);
        let url = format!("{ISSUES_NEW}?body={}", percent_encode(&body));
        if url.len() <= MAX_ISSUE_URL || keep == 0 {
            return url;
        }
        keep = keep.saturating_sub(100);
    }
}

/// RFC 3986 percent-encoding of everything but the unreserved characters, as UTF-8.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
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
    fn report_scrubs_and_carries_the_log() {
        let r = build_report(
            "Recording failed",
            "v2 \u{b7} Windows 10.0.26100.0 \u{b7} AV1 hw: no",
            "2026-08-12 saved C:\\Users\\casey\\Videos\\DejaVu\\clip.mp4",
            "C:\\Users\\casey",
            "casey",
        );
        assert!(r.starts_with("**What happened:** Recording failed"));
        assert!(r.contains("AV1 hw: no"));
        assert!(r.contains("~\\Videos\\DejaVu\\clip.mp4"));
        assert!(!r.to_lowercase().contains("casey"));
        assert_eq!(SUPPORT_INVITE, "https://discord.gg/NHke2BwRA6");
    }

    #[test]
    fn report_layout() {
        assert_eq!(
            build_report("ctx", "env", "log", "", ""),
            "**What happened:** ctx\n**Environment:** env\n**Log tail:**\n```\nlog\n```"
        );
    }

    #[test]
    fn huge_log_tail_fits_one_discord_message() {
        for (user, profile) in [("", ""), ("casey", "C:\\Users\\casey")] {
            let r = build_report("t", "e", &"x".repeat(100_000), profile, user);
            assert!(utf16_len(&r) <= MAX_REPORT, "{}", utf16_len(&r));
            assert!(r.ends_with("```"));
        }
        // A long context pushes the report over the cap: it is cut, still closed, and
        // never splits a surrogate pair.
        let r = build_report(&"\u{1F600}".repeat(900), "e", &"y".repeat(5000), "", "");
        assert!(utf16_len(&r) <= MAX_REPORT);
        assert!(r.ends_with("\n```"));
        // The log cut keeps the newest end.
        let tail = format!("{}{}", "a".repeat(10), "\u{1F600}".repeat(1000));
        assert!(!build_report("t", "e", &tail, "", "").contains("aaa"));
    }

    #[test]
    fn github_body_fills_the_template_and_scrubs() {
        let b = github_body(
            "v2 \u{b7} Windows 10.0.26100.0 \u{b7} AV1 hw: yes",
            &scrub(
                "saved C:\\Users\\casey\\Videos\\x.mp4 by casey\nodd ``` line",
                "C:\\Users\\casey",
                "casey",
            ),
        );
        for heading in [
            "**What happened**",
            "**What you expected**",
            "**Steps to reproduce**",
            "**Setup**",
            "**Log**",
        ] {
            assert!(b.contains(heading), "{heading}");
        }
        assert!(b.contains("- v2 \u{b7} Windows 10.0.26100.0 \u{b7} AV1 hw: yes\n"));
        assert!(b.contains("~\\Videos\\x.mp4 by <user>"));
        assert!(!b.to_lowercase().contains("casey"));
        // Only the two fences remain.
        assert_eq!(b.matches("```").count(), 2);
    }

    #[test]
    fn github_url_is_encoded_and_bounded() {
        let url = github_issue_url("env", "a b&c=d#e\u{e9}", "", "");
        assert!(url.starts_with("https://github.com/blancodagoat/DejaVu/issues/new?body="));
        assert!(url.contains("a%20b%26c%3Dd%23e%C3%A9"));
        assert!(!url.contains("labels=") && !url.contains("template="));
        // Wide characters triple in UTF-8 and again in %XX: the log still shrinks to fit,
        // keeping its newest end.
        let log = format!("{}{}", "qqq\n".repeat(2000), "\u{4e2d}\n".repeat(700));
        let url = github_issue_url("env", &log, "", "");
        assert!(url.len() <= MAX_ISSUE_URL, "{}", url.len());
        assert!(url.contains("%E4%B8%AD") && !url.contains("qqq"));
        assert_eq!(percent_encode("Az09-._~ /"), "Az09-._~%20%2F");
        // A cut never starts mid-line, so never inside a scrubbed path.
        let line = format!(
            "{} C:\\Users\\casey\\Videos\\clip.mp4\n",
            "\u{4e2d}".repeat(40)
        );
        let url = github_issue_url("env", &line.repeat(40), "C:\\Users\\casey", "casey");
        assert!(url.len() <= MAX_ISSUE_URL);
        let body = url.split("%60%60%60%0A").nth(1).unwrap();
        assert!(body.starts_with("%E4%B8%AD"), "{}", &body[..60]);
        assert!(!url.contains("sey"));
    }

    #[test]
    fn beta_is_any_prerelease() {
        assert!(is_beta("2.0.0-beta.1"));
        assert!(is_beta("2.1.0-rc.2"));
        assert!(!is_beta("2.0.0"));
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

    #[test]
    fn environment_line_for_the_final_version() {
        assert_eq!(
            environment("2.0.0", [10, 0, 26100, 0], true, false),
            "v2.0.0 \u{b7} Windows 10.0.26100.0 \u{b7} AV1 hw: yes"
        );
    }
}
