//! File and update versions derived from the Cargo package version.
//!
//! A `2.0.0-beta.N` build carries file version `1.99.N.0`: 1.4's SelfTidy never deletes a
//! sibling newer than itself (1.99 > 1.4), a beta never deletes a final 2.0 sibling, and a
//! beta's update check still sees `v2.0.0` as newer. A final release maps one to one.

/// The four-part file version for `pkg` (the bin's `CARGO_PKG_VERSION`).
pub fn file_version(pkg: &str) -> [u16; 4] {
    let (release, pre) = match pkg.split_once('-') {
        Some((r, p)) => (r, Some(p)),
        None => (pkg, None),
    };
    let mut parts = release.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    let (a, b, c) = (next(), next(), next());
    match pre {
        None => [a, b, c, 0],
        // A prerelease of 2.0.0 ("beta.N") sorts below every final 2.0 as 1.99.N.0.
        Some(pre) => {
            let n = pre
                .rsplit('.')
                .next()
                .and_then(|n| n.parse::<u16>().ok())
                .unwrap_or(0);
            [1, 99, n, 0]
        }
    }
}

/// The first three parts of `file_version`: the version update checks compare against.
pub fn current(pkg: &str) -> (u32, u32, u32) {
    let [a, b, c, _] = file_version(pkg);
    (a.into(), b.into(), c.into())
}

/// A .NET `System.Version`: 2 to 4 components, missing ones are -1, so `1.4 < 1.4.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NetVersion(pub [i64; 4]);

impl NetVersion {
    /// .NET `new Version(0, 0)`, what 1.4 used for an unreadable file version.
    pub const ZERO: NetVersion = NetVersion([0, 0, -1, -1]);

    /// .NET `Version.TryParse`.
    pub fn parse(s: &str) -> Option<NetVersion> {
        let mut parts = [-1i64; 4];
        let mut n = 0;
        for component in s.split('.') {
            if n == 4 {
                return None;
            }
            parts[n] = parse_component(component)?;
            n += 1;
        }
        (n >= 2).then_some(NetVersion(parts))
    }
}

/// A release version and its page URL.
pub type Release = ((u32, u32, u32), String);

/// Where an update balloon leads when a release names no page of its own.
pub const RELEASES_URL: &str = "https://github.com/blancodagoat/DejaVu/releases";

/// The host of the project's public home on GitHub, where 2.0 releases live, as the UI names
/// it. Shipped 1.5.x builds ask the Forgejo at git.blancodagoat.dev instead (`UpdateCheck.cs`).
pub const RELEASES_HOST: &str = "github.com";

/// The host the releases list is read from (GitHub's REST API lives apart from its pages).
pub const RELEASES_API_HOST: &str = "api.github.com";

/// GitHub's releases list, newest first; `per_page=10` matches the ten releases 1.5 reads.
/// Drafts are listed only to the repo's writers, and the check sends no token.
pub const RELEASES_API_PATH: &str = "/repos/blancodagoat/DejaVu/releases?per_page=10";

/// The request headers GitHub's REST API asks for, CRLF-separated for WinHTTP.
pub const RELEASES_API_HEADERS: &str =
    "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28";

/// GitHub rejects requests without a User-Agent. This one names the app only, never the user
/// or the machine.
pub const RELEASES_USER_AGENT: &str = "DejaVu-update-check";

/// Every release page the balloon may open starts with this.
const PAGE_PREFIX: &str = "https://github.com/blancodagoat/DejaVu/";

/// The newest stable release above `current` in a releases-API response, with its page URL
/// (`UpdateCheck.ParseNewest`). It reads GitHub's shape, which Forgejo shares (`html_url`,
/// `draft`, `prerelease`), and still GitLab's (the page is `_links.self`, an
/// `upcoming_release` is not out yet). Drafts and prereleases never count, and only lowercase
/// `v` + a 2-4 part version does, so the rolling `latest` tag and `v2.0.0-beta.N` are skipped
/// even unflagged. A page that is not an https page under `PAGE_PREFIX` gives `RELEASES_URL`
/// instead.
/// Versions compare on three parts. Malformed JSON fails where `JsonDocument`
/// would throw.
pub fn parse_newest(json: &str, current: (u32, u32, u32)) -> Result<Option<Release>, String> {
    use serde_json::Value;

    let doc: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let releases = doc.as_array().ok_or_else(|| wrong_kind("Array", &doc))?;
    let current = (
        i64::from(current.0),
        i64::from(current.1),
        i64::from(current.2),
    );
    let mut best: Option<((i64, i64, i64), String)> = None;
    for release in releases {
        let fields = release
            .as_object()
            .ok_or_else(|| wrong_kind("Object", release))?;
        // Prereleases, drafts and upcoming releases never count (none is out yet).
        let flagged = |name: &str| -> Result<bool, String> {
            match fields.get(name) {
                Some(v) => v.as_bool().ok_or_else(|| wrong_kind("Boolean", v)),
                None => Ok(false),
            }
        };
        if flagged("prerelease")? || flagged("draft")? || flagged("upcoming_release")? {
            continue;
        }
        let tag = fields
            .get("tag_name")
            .ok_or("The given key was not present in the dictionary.")?;
        let tag = match tag {
            Value::Null => continue,
            Value::String(s) => s.as_str(),
            other => return Err(wrong_kind("String", other)),
        };
        // The rolling "latest" tag lands here.
        let Some(version) = tag.strip_prefix('v').and_then(NetVersion::parse) else {
            continue;
        };
        let [major, minor, build, _] = version.0;
        let version = (major, minor, build.max(0));
        if version > current && best.as_ref().is_none_or(|(b, _)| version > *b) {
            let page = |v: Option<&Value>| -> Result<Option<String>, String> {
                match v {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(u)) => Ok(Some(u.clone())),
                    Some(other) => Err(wrong_kind("String", other)),
                }
            };
            // GitLab's page field first, then GitHub's, then the releases page.
            let gitlab = match fields.get("_links") {
                None | Some(Value::Null) => None,
                Some(Value::Object(links)) => page(links.get("self"))?,
                Some(other) => return Err(wrong_kind("Object", other)),
            };
            let url = match gitlab {
                Some(u) => Some(u),
                None => page(fields.get("html_url"))?,
            };
            // The balloon shell-opens this, so only a page on the public home counts.
            let url = url
                .filter(|u| is_public_page(u))
                .unwrap_or_else(|| RELEASES_URL.to_string());
            best = Some((version, url));
        }
    }
    // Components come from `i32`-range parses, so they fit `u32`.
    Ok(best.map(|((a, b, c), url)| ((a as u32, b as u32, c as u32), url)))
}

/// Whether `url` is an https page of the project on GitHub
/// (`https://github.com/blancodagoat/DejaVu/...`). The rest of the path takes plain URL
/// characters only and no `..` segment, so it cannot climb out of the repo.
fn is_public_page(url: &str) -> bool {
    url.strip_prefix(PAGE_PREFIX).is_some_and(|rest| {
        !rest.is_empty()
            && !rest.contains("..")
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~/?#=&+".contains(&b))
    })
}

/// `JsonElement`'s InvalidOperationException text.
fn wrong_kind(wanted: &str, got: &serde_json::Value) -> String {
    use serde_json::Value;
    let kind = match got {
        Value::Null => "Null",
        Value::Bool(true) => "True",
        Value::Bool(false) => "False",
        Value::Number(_) => "Number",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Object",
    };
    format!(
        "The requested operation requires an element of type '{wanted}', but the target element has type '{kind}'."
    )
}

/// `int.TryParse(c, NumberStyles.Integer, InvariantCulture)` and `>= 0`: surrounding
/// ASCII white space (0x09-0x0D, 0x20), an optional sign, ASCII digits, within `i32`.
fn parse_component(c: &str) -> Option<i64> {
    let c = c.trim_matches(|ch: char| ch == ' ' || ('\u{9}'..='\u{d}').contains(&ch));
    let (negative, digits) = match c.as_bytes().first() {
        Some(b'+') => (false, &c[1..]),
        Some(b'-') => (true, &c[1..]),
        _ => (false, c),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<i32>().ok()?;
    // "-0" parses as 0, which passes the `>= 0` check; any other negative fails.
    (!negative || value == 0).then_some(i64::from(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_versions() {
        assert_eq!(file_version("2.0.0"), [2, 0, 0, 0]);
        assert_eq!(file_version("2.0.0-beta.3"), [1, 99, 3, 0]);
        assert_eq!(file_version("2.1.4"), [2, 1, 4, 0]);
        assert_eq!(file_version("2.0.0-beta.1"), [1, 99, 1, 0]);
    }

    #[test]
    fn current_is_first_three() {
        assert_eq!(current("2.0.0-beta.3"), (1, 99, 3));
        assert_eq!(current("2.1.4"), (2, 1, 4));
    }

    const RELEASES: &str = r#"[{"tag_name":"latest","html_url":"x"},{"tag_name":"v2.0.0","prerelease":true},{"tag_name":"v1.2.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/v1.2.0"},{"tag_name":"v1.0.0"}]"#;
    const FALLBACK: &str = "https://github.com/blancodagoat/DejaVu/releases";

    fn newest(json: &str, current: (u32, u32, u32)) -> Option<((u32, u32, u32), String)> {
        parse_newest(json, current).unwrap()
    }

    #[test]
    fn parse_newest_ports_the_1_4_tests() {
        assert_eq!(
            newest(RELEASES, (1, 0, 0)),
            Some((
                (1, 2, 0),
                "https://github.com/blancodagoat/DejaVu/releases/tag/v1.2.0".into()
            ))
        );
        // The rolling "latest" tag and the prerelease are ignored.
        assert_eq!(newest(RELEASES, (1, 2, 0)), None);
        assert_eq!(newest(r#"[{"tag_name":"v1.0.0"}]"#, (1, 0, 0)), None);
    }

    #[test]
    fn parse_newest_tags() {
        // Two parts normalise to three; a fourth part is dropped.
        assert_eq!(
            newest(r#"[{"tag_name":"v1.2"}]"#, (1, 0, 0)).unwrap().0,
            (1, 2, 0)
        );
        assert_eq!(
            newest(r#"[{"tag_name":"v1.2.3.4"}]"#, (1, 0, 0)).unwrap().0,
            (1, 2, 3)
        );
        // v1.2.3.4 equals a local 1.2.3 once normalised.
        assert_eq!(newest(r#"[{"tag_name":"v1.2.3.4"}]"#, (1, 2, 3)), None);
        for tag in [
            "V1.2.0",
            "v2.0.0-beta.1",
            "v1",
            "v",
            "",
            "1.2.0",
            "v1.2.3.4.5",
        ] {
            let json = format!(r#"[{{"tag_name":"{tag}"}}]"#);
            assert_eq!(newest(&json, (0, 0, 0)), None, "{tag}");
        }
        // A null tag skips.
        assert_eq!(
            newest(r#"[{"tag_name":null},{"tag_name":"v1.1"}]"#, (1, 0, 0))
                .unwrap()
                .0,
            (1, 1, 0)
        );
    }

    #[test]
    fn parse_newest_urls_and_ties() {
        assert_eq!(
            newest(r#"[{"tag_name":"v1.1.0","html_url":null}]"#, (1, 0, 0)),
            Some(((1, 1, 0), FALLBACK.into()))
        );
        assert_eq!(
            newest(r#"[{"tag_name":"v1.1.0"}]"#, (1, 0, 0)),
            Some(((1, 1, 0), FALLBACK.into()))
        );
        // A tie keeps the first; a later greater one wins.
        assert_eq!(
            newest(
                r#"[{"tag_name":"v1.1.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/a"},{"tag_name":"v1.1","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/b"}]"#,
                (1, 0, 0)
            ),
            Some((
                (1, 1, 0),
                "https://github.com/blancodagoat/DejaVu/releases/tag/a".into()
            ))
        );
        assert_eq!(
            newest(
                r#"[{"tag_name":"v1.1.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/a"},{"tag_name":"v1.3","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/b"},{"tag_name":"v1.2","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/c"}]"#,
                (1, 0, 0)
            ),
            Some((
                (1, 3, 0),
                "https://github.com/blancodagoat/DejaVu/releases/tag/b".into()
            ))
        );
        // prerelease false is a stable release.
        assert_eq!(
            newest(r#"[{"tag_name":"v1.1","prerelease":false}]"#, (1, 0, 0))
                .unwrap()
                .0,
            (1, 1, 0)
        );
        assert_eq!(newest("[]", (1, 0, 0)), None);
    }

    #[test]
    fn parse_newest_errors_like_json_document() {
        for json in [
            "{}",
            "",
            "not json",
            r#"[{"tag_name":"v1.1","prerelease":"yes"}]"#,
            r#"[{"tag_name":"v1.1","prerelease":null}]"#,
            r#"[{"html_url":"x"}]"#,
            r#"[{"tag_name":5}]"#,
            r#"[1]"#,
            // html_url is read only for a candidate, and then it must be a string.
            r#"[{"tag_name":"v9.0","html_url":7}]"#,
        ] {
            assert!(parse_newest(json, (1, 0, 0)).is_err(), "{json}");
        }
        // A non-string html_url on a release that is not newer is never read.
        assert_eq!(
            newest(r#"[{"tag_name":"v0.9","html_url":7}]"#, (1, 0, 0)),
            None
        );
        // A prerelease is skipped before its tag is read.
        assert_eq!(newest(r#"[{"prerelease":true}]"#, (1, 0, 0)), None);
    }

    #[test]
    fn parse_newest_reads_a_forgejo_release_and_skips_drafts() {
        // Forgejo's releases API uses GitHub's field names.
        let forgejo = r#"[{"id":96,"tag_name":"v1.5.0","name":"v1.5.0","draft":false,"prerelease":false,"html_url":"https://git.blancodagoat.dev/blancodagoat/DejaVu/releases/tag/v1.5.0"}]"#;
        let (v, url) = newest(forgejo, (1, 4, 0)).unwrap();
        assert_eq!(v, (1, 5, 0));
        // 2.0 opens only pages on the public home; a Forgejo page gives the releases page.
        assert_eq!(url, FALLBACK);
        // A draft never counts, even above the running version; a later published one does.
        let draft = r#"[{"tag_name":"v9.0.0","draft":true,"prerelease":false,"html_url":"x"}]"#;
        assert_eq!(newest(draft, (1, 0, 0)), None);
        let mixed = r#"[{"tag_name":"v9.0.0","draft":true},{"tag_name":"v2.0.0","draft":false,"html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/y"}]"#;
        assert_eq!(
            newest(mixed, (1, 0, 0)),
            Some((
                (2, 0, 0),
                "https://github.com/blancodagoat/DejaVu/releases/tag/y".into()
            ))
        );
        // No html_url: the releases page.
        assert_eq!(
            newest(r#"[{"tag_name":"v3.0.0"}]"#, (1, 0, 0)).unwrap().1,
            FALLBACK
        );
        // A non-boolean draft fails like GetBoolean would.
        assert!(parse_newest(r#"[{"tag_name":"v3.0.0","draft":"no"}]"#, (1, 0, 0)).is_err());
    }

    #[test]
    fn parse_newest_reads_a_github_release() {
        // GitHub's releases API, trimmed from the real answer for v1.5.0.
        let github = r#"[{"url":"https://api.github.com/repos/blancodagoat/DejaVu/releases/437843275","upload_url":"https://uploads.github.com/repos/blancodagoat/DejaVu/releases/437843275/assets{?name,label}","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/v1.5.0","id":437843275,"tag_name":"v1.5.0","draft":false,"prerelease":false,"assets":[]}]"#;
        let (v, url) = newest(github, (1, 4, 0)).unwrap();
        assert_eq!(v, (1, 5, 0));
        assert_eq!(
            url,
            "https://github.com/blancodagoat/DejaVu/releases/tag/v1.5.0"
        );
        assert_eq!(RELEASES_HOST, "github.com");
        assert_eq!(RELEASES_API_HOST, "api.github.com");
        assert_eq!(
            RELEASES_API_PATH,
            "/repos/blancodagoat/DejaVu/releases?per_page=10"
        );
        assert_eq!(
            RELEASES_API_HEADERS,
            "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28"
        );
        assert_eq!(RELEASES_USER_AGENT, "DejaVu-update-check");
        assert_eq!(RELEASES_URL, FALLBACK);
        // A prerelease (a beta) and a draft never count, even above the running version.
        let flagged = r#"[{"tag_name":"v2.0.1","draft":false,"prerelease":true,"html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.1"},{"tag_name":"v2.0.2","draft":true,"prerelease":false},{"tag_name":"v2.0.0","draft":false,"prerelease":false,"html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0"}]"#;
        assert_eq!(
            newest(flagged, (1, 5, 0)),
            Some((
                (2, 0, 0),
                "https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0".into()
            ))
        );
    }

    #[test]
    fn parse_newest_still_reads_the_gitlab_shape() {
        // GitLab's releases API (the old public home), kept for compatibility: the page is
        // _links.self, no draft or prerelease flag, upcoming_release marks a future release.
        let gitlab = r#"[{"name":"v1.5.2","tag_name":"v1.5.2","released_at":"2026-11-07T23:01:07.000Z","upcoming_release":false,"assets":{"count":0,"sources":[],"links":[]},"_links":{"closed_issues_url":"x","self":"https://gitlab.com/blancodadev/DejaVu/-/releases/v1.5.2"}}]"#;
        let (v, url) = newest(gitlab, (1, 5, 0)).unwrap();
        assert_eq!(v, (1, 5, 2));
        // A page off the public home gives the releases page.
        assert_eq!(url, FALLBACK);
        // An upcoming release never counts; a released one below it does.
        let upcoming = r#"[{"tag_name":"v9.0.0","upcoming_release":true,"_links":{"self":"x"}},{"tag_name":"v2.0.0","upcoming_release":false,"_links":{"self":"https://github.com/blancodagoat/DejaVu/releases/tag/y"}}]"#;
        assert_eq!(
            newest(upcoming, (1, 0, 0)),
            Some((
                (2, 0, 0),
                "https://github.com/blancodagoat/DejaVu/releases/tag/y".into()
            ))
        );
        // _links.self wins over html_url; a null self, or no self, falls back to html_url,
        // then to the releases page.
        assert_eq!(
            newest(
                r#"[{"tag_name":"v2.0.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/h","_links":{"self":"https://github.com/blancodagoat/DejaVu/releases/tag/s"}}]"#,
                (1, 0, 0)
            )
            .unwrap()
            .1,
            "https://github.com/blancodagoat/DejaVu/releases/tag/s"
        );
        for json in [
            r#"[{"tag_name":"v2.0.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/h","_links":{"self":null}}]"#,
            r#"[{"tag_name":"v2.0.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/h","_links":{}}]"#,
            r#"[{"tag_name":"v2.0.0","html_url":"https://github.com/blancodagoat/DejaVu/releases/tag/h","_links":null}]"#,
        ] {
            assert_eq!(
                newest(json, (1, 0, 0)).unwrap().1,
                "https://github.com/blancodagoat/DejaVu/releases/tag/h",
                "{json}"
            );
        }
        assert_eq!(
            newest(r#"[{"tag_name":"v2.0.0","_links":{}}]"#, (1, 0, 0))
                .unwrap()
                .1,
            FALLBACK
        );
        // Wrong kinds fail like JsonDocument would, but only on a candidate.
        for json in [
            r#"[{"tag_name":"v2.0.0","upcoming_release":"no"}]"#,
            r#"[{"tag_name":"v2.0.0","_links":"s"}]"#,
            r#"[{"tag_name":"v2.0.0","_links":{"self":5}}]"#,
        ] {
            assert!(parse_newest(json, (1, 0, 0)).is_err(), "{json}");
        }
        assert_eq!(
            newest(r#"[{"tag_name":"v0.9","_links":"s"}]"#, (1, 0, 0)),
            None
        );
    }

    #[test]
    fn parse_newest_opens_only_https_pages_on_the_public_home() {
        let page = |u: &str| {
            let json = serde_json::json!([{"tag_name": "v2.0.0", "_links": {"self": u}}]);
            newest(&json.to_string(), (1, 0, 0)).unwrap().1
        };
        for ok in [
            "https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0",
            "https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0-beta.1",
            "https://github.com/blancodagoat/DejaVu/releases",
        ] {
            assert_eq!(page(ok), ok);
        }
        for bad in [
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\calc.exe",
            "http://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0",
            "https://api.github.com/repos/blancodagoat/DejaVu/releases/1",
            "https://github.com.example/blancodagoat/DejaVu/releases",
            "https://github.com@example.com/blancodagoat/DejaVu/releases",
            "https://github.com/blancodagoat/DejaVu@example.com/x",
            "https://github.com/blancodagoat/DejaVu/",
            "https://github.com/blancodagoat/DejaVu",
            "https://github.com/blancodagoat/DejaVuEvil/releases",
            "https://github.com/someone/DejaVu/releases/tag/v2.0.0",
            "https://github.com/blancodagoat/DejaVu/../../evil/releases",
            "https://github.com/blancodagoat/DejaVu/%2e%2e/evil",
            "https://github.com/blancodagoat/DejaVu/releases\\..\\x",
            "https://github.com/blancodagoat/DejaVu/releases tag",
            "https://github.com",
            "HTTPS://GITHUB.COM/blancodagoat/DejaVu/releases",
            "https://gitlab.com/blancodadev/DejaVu/-/releases/v2.0.0",
            "https://example.com/",
            "",
        ] {
            assert_eq!(page(bad), FALLBACK, "{bad}");
        }
        // The same goes for html_url.
        assert_eq!(
            newest(
                r#"[{"tag_name":"v2.0.0","html_url":"file:///C:/x.exe"}]"#,
                (1, 0, 0)
            )
            .unwrap()
            .1,
            FALLBACK
        );
    }

    #[test]
    fn parse_newest_from_a_beta() {
        // A beta (1.99.N) sees a final 2.0 as newer and 1.4 as older; other betas are
        // prereleases and never count.
        let beta = current("2.0.0-beta.1");
        assert_eq!(
            newest(r#"[{"tag_name":"v2.0.0"}]"#, beta).unwrap().0,
            (2, 0, 0)
        );
        assert_eq!(newest(r#"[{"tag_name":"v1.4.0"}]"#, beta), None);
        assert_eq!(
            newest(
                r#"[{"tag_name":"v2.0.0-beta.2","prerelease":true},{"tag_name":"v1.99.2","prerelease":true}]"#,
                beta
            ),
            None
        );
    }

    #[test]
    fn final_two_oh_versions() {
        assert_eq!(current("2.0.0"), (2, 0, 0));
        assert_eq!(file_version("2.0.1"), [2, 0, 1, 0]);
        let order =
            ["2.0.0.0", "1.99.9.0", "1.5.2.0", "1.4.0.0"].map(|s| NetVersion::parse(s).unwrap());
        assert!(order.windows(2).all(|w| w[0] > w[1]), "{order:?}");
    }

    #[test]
    fn later_prereleases_collapse_below_the_final() {
        // Known limit: only v2.0.0-* prereleases are supported (release.ps1 refuses the rest).
        assert_eq!(file_version("2.1.0-beta.1"), [1, 99, 1, 0]);
        assert!(NetVersion::parse("1.99.1.0") < NetVersion::parse("2.0.0.0"));
    }
}
