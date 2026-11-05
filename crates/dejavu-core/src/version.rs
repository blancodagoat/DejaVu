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
}
