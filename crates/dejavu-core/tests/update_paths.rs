//! Update offers against a Forgejo releases response that holds the final 2.0.0
//! (characterization tests for the stage 5 versioning).

use dejavu_core::version::{RELEASES_API_PATH, RELEASES_URL, current, parse_newest};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("fixtures/forgejo-releases-2.0.0.json");
const FINAL_URL: &str = "https://git.blancodagoat.dev/blancodagoat/DejaVu/releases/tag/v2.0.0";

fn releases() -> Vec<Value> {
    serde_json::from_str(FIXTURE).unwrap()
}

fn newest(list: &[Value], from: (u32, u32, u32)) -> Option<((u32, u32, u32), String)> {
    parse_newest(&serde_json::to_string(list).unwrap(), from).unwrap()
}

fn tag_index(list: &[Value], tag: &str) -> usize {
    list.iter().position(|r| r["tag_name"] == tag).unwrap()
}

fn published(tag: &str) -> Value {
    json!({
        "id": 500,
        "tag_name": tag,
        "draft": false,
        "prerelease": false,
        "html_url": format!("https://git.blancodagoat.dev/blancodagoat/DejaVu/releases/tag/{tag}"),
        "assets": []
    })
}

#[test]
fn fixture_has_the_forgejo_shape() {
    let list = releases();
    assert_eq!(list.len(), 8);
    for r in &list {
        for field in ["id", "tag_name", "name", "draft", "prerelease", "html_url"] {
            assert!(r.get(field).is_some(), "{field} in {}", r["tag_name"]);
        }
        for a in r["assets"].as_array().unwrap() {
            for field in ["id", "name", "size", "browser_download_url"] {
                assert!(a.get(field).is_some(), "{field} in {}", r["tag_name"]);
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
            "v2.0.0",
            "v2.0.0-beta.2",
            "v2.0.0-beta.1",
            "v2.0.1",
            "v1.5.2",
            "v1.5.1",
            "v1.5.0",
            "latest"
        ]
    );
    assert_eq!(list[3]["draft"], true);
    assert_eq!(list[1]["prerelease"], true);
    let names: Vec<&str> = list[0]["assets"]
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
    // The draft v2.0.1 sits in the fixture.
    assert_eq!(newest(&releases(), current("2.0.0")), None);
}

#[test]
fn newest_wins_wherever_it_sits() {
    for after in ["v2.0.0", "v2.0.0-beta.2"] {
        let mut list = releases();
        let at = tag_index(&list, after) + 1;
        list.insert(at, published("v2.0.1"));
        for from in [current("2.0.0"), (1, 5, 2)] {
            let (v, url) = newest(&list, from).unwrap();
            assert_eq!(v, (2, 0, 1), "after {after}, from {from:?}");
            assert!(url.ends_with("/tag/v2.0.1"));
        }
    }
}

#[test]
fn without_the_final_nothing_is_offered() {
    let mut list = releases();
    list.remove(0);
    assert_eq!(newest(&list, (1, 5, 2)), None);
    assert_eq!(newest(&list, current("2.0.0-beta.1")), None);
}

#[test]
fn the_limit_10_window_hides_a_final_behind_ten_prereleases() {
    let mut list = Vec::new();
    for n in 0..10 {
        let mut r = published(&format!("v2.0.0-rc.{n}"));
        if n % 2 == 0 {
            r["prerelease"] = json!(true);
        } else {
            r["draft"] = json!(true);
        }
        list.push(r);
    }
    list.push(published("v2.0.0"));
    // Forgejo answers ?limit=10 with the first 10 objects: the final is cut off.
    assert_eq!(newest(&list[..10], (1, 5, 2)), None);
    // One fewer newer release and it is seen: fewer than 10 newer than the newest final.
    assert_eq!(newest(&list[1..11], (1, 5, 2)).unwrap().0, (2, 0, 0));
}

#[test]
fn urls_point_at_the_forgejo_repo() {
    assert!(RELEASES_API_PATH.ends_with("?limit=10"));
    assert!(RELEASES_URL.starts_with("https://git.blancodagoat.dev/blancodagoat/DejaVu/"));
}
