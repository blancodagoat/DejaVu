//! Copy-suffix and delete decisions for the stale-copy self-tidy (port of `SelfTidy.cs`).
//!
//! A browser re-download lands as "DejaVu (1).exe" next to the stale copy. On launch the
//! first instance deletes stale same-name siblings and sheds its own " (N)" suffix.
//! Siblings with a NEWER file version are left alone: autostart can launch the old copy
//! while a fresh download sits beside it, and deleting the upgrade would be the one
//! unforgivable outcome.

use crate::version::NetVersion;

/// The byte length of a trailing `" \(\d+\)"` copy suffix, if `name` ends with one.
///
/// 1.4's regex `\d` also matched non-ASCII decimal digits; only ASCII digits count
/// here, so this never treats more names as copies than 1.4 did.
fn copy_suffix_len(name: &str) -> Option<usize> {
    let inner = name.strip_suffix(')')?;
    let digits = inner.len() - inner.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    inner[..inner.len() - digits].strip_suffix(" (")?;
    Some(digits + 3)
}

/// "DejaVu (2)" -> "DejaVu"; names without a copy suffix pass through.
pub fn strip_copy_suffix(name: &str) -> &str {
    match copy_suffix_len(name) {
        Some(len) => &name[..name.len() - len],
        None => name,
    }
}

/// .NET `OrdinalIgnoreCase` equality: per-character simple upper-case mapping.
pub fn eq_ignore_case(a: &str, b: &str) -> bool {
    fn fold(c: char) -> char {
        let mut up = c.to_uppercase();
        match (up.next(), up.next()) {
            (Some(u), None) => u,
            _ => c,
        }
    }
    a.chars().map(fold).eq(b.chars().map(fold))
}

/// Exactly "base" or "base (N)", case-insensitive: "DejaVu-self-contained" is a
/// different artifact, not a duplicate of "DejaVu".
pub fn is_duplicate(other_stem: &str, base: &str) -> bool {
    eq_ignore_case(other_stem, base)
        || (copy_suffix_len(other_stem).is_some()
            && eq_ignore_case(strip_copy_suffix(other_stem), base))
}

/// A sibling is deleted unless its file version is newer than ours; an unreadable
/// version counts as .NET `new Version(0, 0)` on either side.
pub fn should_delete(theirs: Option<NetVersion>, ours: Option<NetVersion>) -> bool {
    theirs.unwrap_or(NetVersion::ZERO) <= ours.unwrap_or(NetVersion::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Option<NetVersion> {
        NetVersion::parse(s)
    }

    #[test]
    fn strips_copy_suffix() {
        assert_eq!(strip_copy_suffix("DejaVu (3)"), "DejaVu");
        assert_eq!(strip_copy_suffix("DejaVu"), "DejaVu");
        assert_eq!(strip_copy_suffix("My (old) App (2)"), "My (old) App");
        assert_eq!(strip_copy_suffix("App(1)"), "App(1)");
        assert_eq!(strip_copy_suffix("DejaVu (12)"), "DejaVu");
        assert_eq!(strip_copy_suffix("DejaVu ()"), "DejaVu ()");
        assert_eq!(strip_copy_suffix("DejaVu (1a)"), "DejaVu (1a)");
        assert_eq!(strip_copy_suffix("DejaVu  (1)"), "DejaVu ");
        assert_eq!(strip_copy_suffix("DejaVu (1) "), "DejaVu (1) ");
        assert_eq!(strip_copy_suffix("DejaVu (1) (2)"), "DejaVu (1)");
        assert_eq!(strip_copy_suffix(" (1)"), "");
    }

    #[test]
    fn duplicates() {
        assert!(is_duplicate("dejavu", "DejaVu"));
        assert!(is_duplicate("DejaVu (1)", "DejaVu"));
        assert!(is_duplicate("DEJAVU (7)", "DejaVu"));
        assert!(!is_duplicate("DejaVu-self-contained", "DejaVu"));
        assert!(!is_duplicate("DejaVu (1) (2)", "DejaVu"));
        assert!(!is_duplicate("DejaVu(1)", "DejaVu"));
        assert!(!is_duplicate("DejaVu (beta)", "DejaVu"));
        assert!(!is_duplicate("DejaVu2", "DejaVu"));
        assert!(!is_duplicate("DejaVu.old", "DejaVu"));
    }

    #[test]
    fn net_version_parse() {
        assert!(NetVersion::parse("1.4").unwrap() < NetVersion::parse("1.4.0").unwrap());
        assert!(NetVersion::parse("1").is_none());
        assert_eq!(NetVersion::parse("1.4"), Some(NetVersion([1, 4, -1, -1])));
        assert_eq!(
            NetVersion::parse("1.99.1.0"),
            Some(NetVersion([1, 99, 1, 0]))
        );
        assert_eq!(
            NetVersion::parse(" 1 . +4 .0"),
            Some(NetVersion([1, 4, 0, -1]))
        );
        assert_eq!(NetVersion::parse("-0.1"), Some(NetVersion([0, 1, -1, -1])));
        assert!(NetVersion::parse("1.4.0.0.0").is_none());
        assert!(NetVersion::parse("1..4").is_none());
        assert!(NetVersion::parse("1.-4").is_none());
        assert!(NetVersion::parse("1, 4, 0, 0").is_none());
        assert!(NetVersion::parse("1.4.0.0 beta").is_none());
        assert!(NetVersion::parse("1.2147483648").is_none());
        assert_eq!(
            NetVersion::parse("1.2147483647"),
            Some(NetVersion([1, 2_147_483_647, -1, -1]))
        );
        assert!(NetVersion::parse("").is_none());
        assert!(NetVersion::parse("1.+").is_none());
        assert!(NetVersion::parse("1.4\u{a0}").is_none());
    }

    #[test]
    fn net_version_order() {
        assert!(v("1.99.1.0") > v("1.4.0.0"));
        assert!(v("2.0.0.0") > v("1.99.1.0"));
        assert!(v("1.99.2.0") > v("1.99.1.0"));
        assert!(v("1.10.0.0") > v("1.9.0.0"));
    }

    #[test]
    fn delete_decisions() {
        assert!(should_delete(v("1.4.0.0"), v("1.99.1.0")));
        assert!(!should_delete(v("2.0.0.0"), v("1.99.1.0")));
        assert!(should_delete(v("1.99.1.0"), v("1.99.1.0")));
        assert!(should_delete(None, v("1.99.1.0")));
        assert!(should_delete(None, None));
        // A beta sibling is newer than 1.4, so 1.4 keeps it; a later beta keeps it too.
        assert!(!should_delete(v("1.99.1.0"), v("1.4.0.0")));
        assert!(!should_delete(v("1.99.2.0"), v("1.99.1.0")));
        // Our version unreadable: .NET compares against Version(0,0).
        assert!(!should_delete(v("1.4.0.0"), None));
        assert!(should_delete(v("0.0"), None));
    }

    #[test]
    fn final_two_oh_delete_decisions() {
        // Existing cases cover 1.99.1.0 against 1.4 and 1.99.1; these add the final 2.0.
        assert!(should_delete(v("1.99.2.0"), v("2.0.0.0")));
        assert!(should_delete(v("1.5.2.0"), v("2.0.0.0")));
        assert!(!should_delete(v("2.0.0.0"), v("1.99.2.0")));
        assert!(!should_delete(v("2.0.1.0"), v("2.0.0.0")));
    }
}
