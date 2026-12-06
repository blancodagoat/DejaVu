//! Update offers against a GitHub releases response that holds the final 2.0.0
//! (characterization tests for the stage 5 versioning). 2.0 reads GitHub, the public home;
//! shipped 1.5.x builds still read the Forgejo releases list, which the last section covers.

use dejavu_core::version::{
    RELEASES_API_HOST, RELEASES_API_PATH, RELEASES_HOST, RELEASES_URL, current, parse_newest,
};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/github-releases-2.0.0.json");
const FINAL_URL: &str = "https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0";

fn releases() -> Vec<Value> {
    serde_json::from_str(FIXTURE).unwrap()
}

fn newest(list: &[Value], from: (u32, u32, u32)) -> Option<((u32, u32, u32), String)> {
    parse_newest(&serde_json::to_string(list).unwrap(), from).unwrap()
}

fn tag_index(list: &[Value], tag: &str) -> usize {
    list.iter().position(|r| r["tag_name"] == tag).unwrap()
}

/// A published, unflagged release as GitHub lists it.
fn published(tag: &str) -> Value {
    json!({
        "id": 1,
        "name": tag,
        "tag_name": tag,
        "draft": false,
        "prerelease": false,
        "assets": [],
        "html_url": format!("https://github.com/blancodagoat/DejaVu/releases/tag/{tag}")
    })
}

#[test]
fn fixture_has_the_github_shape() {
    let list = releases();
    assert_eq!(list.len(), 7);
    for r in &list {
        for field in [
            "id",
            "name",
            "tag_name",
            "draft",
            "prerelease",
            "html_url",
            "published_at",
            "assets",
        ] {
            assert!(r.get(field).is_some(), "{field} in {}", r["tag_name"]);
        }
        // None of GitLab's fields.
        for field in ["_links", "upcoming_release", "released_at"] {
            assert!(r.get(field).is_none(), "{field} in {}", r["tag_name"]);
        }
        let tag = r["tag_name"].as_str().unwrap();
        let html = r["html_url"].as_str().unwrap();
        assert!(
            html.starts_with("https://github.com/blancodagoat/DejaVu/releases/tag/"),
            "{html}"
        );
        if r["draft"] == false {
            assert_eq!(
                html,
                format!("https://github.com/blancodagoat/DejaVu/releases/tag/{tag}")
            );
        }
        for a in r["assets"].as_array().unwrap() {
            for field in ["id", "name", "size", "browser_download_url"] {
                assert!(a.get(field).is_some(), "{field} in {tag}");
            }
        }
    }
    let tags: Vec<&str> = list
        .iter()
        .map(|r| r["tag_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tags,
        [
            "v2.0.1",
            "v2.0.0",
            "v2.0.0-beta.2",
            "v2.0.0-beta.1",
            "v1.5.2",
            "v1.5.1",
            "v1.5.0",
        ]
    );
    assert_eq!(list[0]["draft"], true);
    assert_eq!(list[2]["prerelease"], true);
    assert_eq!(list[3]["prerelease"], true);
    let names: Vec<&str> = list[1]["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "DejaVu-Setup-2.0.0.exe",
            "DejaVu-Setup-2.0.0.exe.sha256",
            "THIRD-PARTY-NOTICES.txt"
        ]
    );
}

#[test]
fn every_older_build_is_offered_the_final() {
    let list = releases();
    for from in [
        (1, 5, 2),
        (1, 5, 0),
        (1, 4, 0),
        current("2.0.0-beta.1"),
        current("2.0.0-beta.2"),
    ] {
        assert_eq!(
            newest(&list, from),
            Some(((2, 0, 0), FINAL_URL.to_string())),
            "from {from:?}"
        );
    }
}

#[test]
fn the_final_is_up_to_date_and_a_draft_never_counts() {
    // The draft v2.0.1 sits on top of the fixture.
    assert_eq!(newest(&releases(), current("2.0.0")), None);
}

#[test]
fn a_flagged_prerelease_never_counts() {
    let mut r = published("v2.0.2");
    r["prerelease"] = json!(true);
    let list = vec![r, published("v1.5.2")];
    assert_eq!(newest(&list, (1, 5, 2)), None);
}

#[test]
fn a_beta_is_skipped_by_its_tag_even_unflagged() {
    // A beta published without the prerelease flag: only its tag keeps it out.
    let list = vec![published("v2.0.0-beta.3"), published("v1.5.2")];
    assert_eq!(newest(&list, (1, 5, 2)), None);
    assert_eq!(newest(&list, current("2.0.0-beta.1")), None);
}

#[test]
fn newest_wins_wherever_it_sits() {
    for after in ["v2.0.0", "v2.0.0-beta.2"] {
        let mut list = releases();
        let at = tag_index(&list, after) + 1;
        list.insert(at, published("v2.0.2"));
        for from in [current("2.0.0"), (1, 5, 2)] {
            let (v, url) = newest(&list, from).unwrap();
            assert_eq!(v, (2, 0, 2), "after {after}, from {from:?}");
            assert_eq!(
                url,
                "https://github.com/blancodagoat/DejaVu/releases/tag/v2.0.2"
            );
        }
    }
}

#[test]
fn without_the_final_nothing_is_offered() {
    let mut list = releases();
    list.remove(tag_index(&list, "v2.0.0"));
    assert_eq!(newest(&list, (1, 5, 2)), None);
    assert_eq!(newest(&list, current("2.0.0-beta.1")), None);
}

#[test]
fn the_per_page_10_window_hides_a_final_behind_ten_newer_releases() {
    let mut list = Vec::new();
    for n in 0..10 {
        let mut r = published(&format!("v2.0.0-rc.{n}"));
        if n % 2 == 1 {
            r["prerelease"] = json!(true);
        }
        list.push(r);
    }
    list.push(published("v2.0.0"));
    // GitHub answers ?per_page=10 with the first 10 objects: the final is cut off.
    assert_eq!(newest(&list[..10], (1, 5, 2)), None);
    // One fewer newer release and it is seen: fewer than 10 newer than the newest final.
    assert_eq!(newest(&list[1..11], (1, 5, 2)).unwrap().0, (2, 0, 0));
}

#[test]
fn urls_point_at_the_github_repo() {
    assert_eq!(RELEASES_HOST, "github.com");
    assert_eq!(RELEASES_API_HOST, "api.github.com");
    assert_eq!(
        RELEASES_API_PATH,
        "/repos/blancodagoat/DejaVu/releases?per_page=10"
    );
    assert_eq!(
        RELEASES_URL,
        "https://github.com/blancodagoat/DejaVu/releases"
    );
    // A release without html_url falls back to the releases page.
    assert_eq!(
        newest(&[json!({"tag_name": "v2.0.0"})], (1, 5, 2))
            .unwrap()
            .1,
        RELEASES_URL
    );
    // So does a page outside the public repo.
    for page in [
        "https://github.com/someone-else/DejaVu/releases/tag/v2.0.0",
        "http://github.com/blancodagoat/DejaVu/releases/tag/v2.0.0",
        "https://gitlab.com/blancodadev/DejaVu/-/releases/v2.0.0",
    ] {
        let mut r = published("v2.0.0");
        r["html_url"] = json!(page);
        assert_eq!(newest(&[r], (1, 5, 2)).unwrap().1, RELEASES_URL, "{page}");
    }
}

// ---------------------------------------------------------------- what shipped 1.5.x reads

/// 1.5.0 to 1.5.2 ask `git.blancodagoat.dev/api/v1/repos/blancodagoat/DejaVu/releases?limit=10`
/// and their binaries cannot change. They see 2.0.0 only while that Forgejo list holds a
/// stable `v2.0.0` release. Its fields are GitHub's, which `parse_newest` (the 1.4 port)
/// still reads the way 1.5's `ParseNewest` does.
const FORGEJO_FIXTURE: &str = include_str!("fixtures/forgejo-releases-2.0.0.json");

#[test]
fn a_forgejo_release_list_still_offers_1_5_the_final() {
    let list: Vec<Value> = serde_json::from_str(FORGEJO_FIXTURE).unwrap();
    let forgejo_final = "https://git.blancodagoat.dev/blancodagoat/DejaVu/releases/tag/v2.0.0";
    for from in [(1, 5, 2), (1, 5, 0), (1, 4, 0)] {
        // 2.0's port opens only pages of github.com/blancodagoat/DejaVu, so it gives the
        // releases page here;
        // 1.5's ParseNewest opens html_url as it stands, checked on the fixture below.
        assert_eq!(
            newest(&list, from),
            Some(((2, 0, 0), RELEASES_URL.to_string())),
            "from {from:?}"
        );
    }
    let final_release = list
        .iter()
        .find(|r| r["tag_name"] == "v2.0.0")
        .expect("fixture holds v2.0.0");
    assert_eq!(final_release["html_url"], forgejo_final);
    assert_eq!(final_release["draft"], false);
    assert_eq!(final_release["prerelease"], false);
    // Its draft v2.0.1 never counts.
    assert_eq!(newest(&list, current("2.0.0")), None);
}
