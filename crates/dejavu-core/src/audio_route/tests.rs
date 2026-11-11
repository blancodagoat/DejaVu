use super::*;
use crate::apps::{self, AppMap, AppState, DiscordState};
use crate::audio_math::{self, Path};
use std::path::PathBuf;

const SELF: u32 = 900;

fn cfg(exclude: &[&str]) -> Config {
    let mut c = Config::defaults(PathBuf::from("C:\\V"));
    c.audio_exclude = exclude.iter().map(|s| s.to_string()).collect();
    c.discord_track = false;
    c
}

fn map() -> AppMap {
    apps::initial(&cfg(&[]))
}

fn off(m: &mut AppMap, key: &str) {
    assert!(apps::set_state(m, key, AppState::Off, true));
}

fn r(pid: u32, parent: u32, name: &str) -> (u32, u32, String) {
    (pid, parent, name.to_string())
}

/// A desktop's base rows: the idle process, System, explorer and DejaVu.
fn base() -> Vec<(u32, u32, String)> {
    vec![
        r(0, 0, "[System Process]"),
        r(4, 0, "System"),
        r(100, 1, "explorer"),
        r(SELF, 100, "DejaVu"),
    ]
}

fn rows(extra: &[(u32, u32, &str)]) -> Vec<(u32, u32, String)> {
    let mut v = base();
    v.extend(extra.iter().map(|(p, q, n)| r(*p, *q, n)));
    v
}

fn sess(pid: u32, key: &str) -> SessionRow {
    SessionRow {
        pid,
        key: key.to_string(),
        active: true,
        system_sounds: false,
        multi_process: false,
        device: "dev".into(),
        on_default: true,
    }
}

fn snap<'a>(rows: &'a [(u32, u32, String)], sessions: &'a [SessionRow]) -> Snapshot<'a> {
    Snapshot {
        rows,
        sessions,
        self_pid: SELF,
    }
}

fn plan(m: &AppMap, c: &Config, s: &Snapshot, sum: bool) -> RoutePlan {
    plan_track_one(m, c, s, true, None, None, sum)
}

fn sorted(mut v: Vec<u32>) -> Vec<u32> {
    v.sort_unstable();
    v
}

#[test]
fn k_empty_gives_endpoint() {
    let rows = rows(&[(10, 100, "game"), (11, 100, "spotify")]);
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Endpoint);
    assert!(p.k.is_empty());
    assert_eq!(p.kind, Some(RouteKind::Endpoint));
    assert_eq!(
        p.label,
        audio_math::choose_route(0, false, true, None).label
    );
}

#[test]
fn one_discord_gives_exclude_of_its_root() {
    let rows = rows(&[(10, 100, "Discord"), (11, 10, "Discord"), (12, 11, "voice")]);
    for discord in [DiscordState::Off, DiscordState::Own] {
        let mut m = map();
        apps::set_discord(&mut m, discord);
        let p = plan(&m, &cfg(&[]), &snap(&rows, &[]), false);
        assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
        assert_eq!(
            p.label,
            audio_math::choose_route(10, false, true, None).label
        );
        assert_eq!(p.kind, Some(RouteKind::Exclude));
        assert_eq!(p.k.len(), 1);
        assert_eq!(p.k[0].key, "discord");
        assert_eq!(sorted(p.k[0].pids.clone()), [10, 11, 12]);
    }
}

#[test]
fn one_off_app_gives_exclude() {
    let rows = rows(&[(20, 100, "Spotify"), (21, 20, "Spotify")]);
    let mut m = map();
    off(&mut m, "spotify");
    let p = plan(&m, &cfg(&[]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 20 });
    // The same from a 1.x audioExclude name with no entry.
    let p = plan(&map(), &cfg(&["Spotify.exe"]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 20 });
}

#[test]
fn keys_match_rows_case_insensitively() {
    let rows = rows(&[(10, 100, "DiscordPTB")]);
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
    assert_eq!(p.k[0].key, "discordptb");

    let rows = self::rows(&[(20, 100, "spotify")]);
    let p = plan(&map(), &cfg(&["Spotify.exe"]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 20 });

    let mut m = map();
    off(&mut m, "SPOTIFY.EXE");
    let rows = self::rows(&[(20, 100, "Spotify")]);
    let p = plan(&m, &cfg(&[]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 20 });
}

#[test]
fn two_discord_clients_give_sum_when_allowed() {
    let rows = rows(&[
        (10, 100, "Discord"),
        (30, 100, "Vesktop"),
        (40, 100, "game"),
    ]);
    let sessions = [sess(10, "discord"), sess(30, "vesktop"), sess(40, "game")];
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &sessions), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
    assert_eq!(p.kind, Some(RouteKind::Sum));
    assert_eq!(p.k.len(), 2);
}

#[test]
fn two_trees_fail_closed_without_sum() {
    let rows = rows(&[
        (20, 100, "Spotify"),
        (10, 100, "Discord"),
        (40, 100, "game"),
    ]);
    let mut m = map();
    off(&mut m, "spotify");
    let p = plan(&m, &cfg(&[]), &snap(&rows, &[sess(40, "game")]), false);
    assert_eq!(
        p.track_one,
        TrackOne::FailClosed {
            root: 10,
            held_roots: vec![20],
            held: vec!["spotify".to_string()],
        }
    );
    assert_eq!(p.kind, Some(RouteKind::Exclude));
}

#[test]
fn game_off_is_in_k() {
    let rows = rows(&[(40, 100, "Game")]);
    // Default: the captured game is Own, never in K.
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&rows, &[]),
        true,
        None,
        Some("game"),
        false,
    );
    assert_eq!(p.track_one, TrackOne::Endpoint);
    let mut m = map();
    off(&mut m, "game");
    let p = plan_track_one(
        &m,
        &cfg(&[]),
        &snap(&rows, &[]),
        true,
        None,
        Some("Game.exe"),
        false,
    );
    assert_eq!(p.track_one, TrackOne::Exclude { root: 40 });
}

#[test]
fn members_are_session_roots_minus_k_nested_removed() {
    // chrome: root 50 with an audio child 52 that owns the session; steam 60 with its
    // game 61 (both own sessions, so the game is nested in steam's tree).
    let rows = rows(&[
        (10, 100, "Discord"),
        (30, 100, "Vesktop"),
        (50, 100, "chrome"),
        (51, 50, "chrome"),
        (52, 50, "chrome"),
        (60, 100, "steam"),
        (61, 60, "game"),
    ]);
    let sessions = [
        sess(10, "discord"),
        sess(52, "chrome"),
        sess(61, "game"),
        sess(60, "steam"),
    ];
    let s = snap(&rows, &sessions);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    let (members, lost) = sum_members(&k, &s);
    assert_eq!(sorted(members), [50, 60]);
    assert!(lost.is_empty());
}

#[test]
fn member_holding_k_child_is_split() {
    let rows = rows(&[
        (70, 100, "launcher"),
        (71, 70, "Discord"),
        (72, 70, "game"),
        (73, 72, "game"),
        (30, 100, "Vesktop"),
    ]);
    let sessions = [sess(70, "launcher"), sess(73, "game")];
    let s = snap(&rows, &sessions);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    let (members, lost) = sum_members(&k, &s);
    assert_eq!(members, [72]);
    assert_eq!(lost, ["launcher"]);
    let p = plan(&map(), &cfg(&[]), &s, true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![72] });
    assert_eq!(p.lost_roots, ["launcher"]);
}

#[test]
fn own_capture_split_like_members() {
    let rows = rows(&[
        (70, 100, "launcher"),
        (71, 70, "Discord"),
        (72, 70, "helper"),
        (74, 70, "updater"),
    ]);
    let s = snap(&rows, &[]);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    let (roots, lost) = own_capture_roots(70, &k, &rows, SELF);
    assert_eq!(sorted(roots), [72, 74]);
    assert!(lost);
    // A clean tree gives itself.
    assert_eq!(own_capture_roots(72, &k, &rows, SELF), (vec![72], false));
    // The Discord track's own root: its own children are not K for it.
    let rows2 = self::rows(&[
        (10, 100, "Discord"),
        (11, 10, "Discord"),
        (30, 100, "Vesktop"),
    ]);
    let s2 = snap(&rows2, &[]);
    let k2 = keep_out(&map(), &cfg(&[]), &s2, None);
    assert_eq!(own_capture_roots(10, &k2, &rows2, SELF), (vec![10], false));
    // An Off app's root is in K: no roots.
    let rows3 = self::rows(&[(20, 100, "Spotify")]);
    let mut m = map();
    off(&mut m, "spotify");
    let k3 = keep_out(&m, &cfg(&[]), &snap(&rows3, &[]), None);
    assert_eq!(own_capture_roots(20, &k3, &rows3, SELF), (vec![], true));
    // A pid inside a K tree that is not that tree's root gives nothing.
    assert_eq!(
        own_capture_roots(11, &k2, &rows2, SELF).0,
        Vec::<u32>::new()
    );
}

#[test]
fn admit_refuses_k_and_splits() {
    let rows = rows(&[
        (10, 100, "Discord"),
        (20, 100, "Spotify"),
        (80, 100, "SteelSeriesSonar"),
        (90, 100, "joiner"),
        (91, 90, "Vesktop"),
        (92, 90, "joiner"),
        (95, 100, "newapp"),
        (96, 100, "late"),
    ]);
    let mut m = map();
    off(&mut m, "spotify");
    off(&mut m, "late");
    let c = cfg(&[]);
    // K as planned before vesktop, late and the joiner's children started.
    let early = self::rows(&[(10, 100, "Discord"), (20, 100, "Spotify")]);
    let k = keep_out(&m, &c, &snap(&early, &[]), None);
    let keys = kept_out_keys(&m, &c, None);
    assert_eq!(admit_member(&k, &keys, &rows, SELF, 20), None, "off app");
    assert_eq!(admit_member(&k, &keys, &rows, SELF, 10), None, "discord");
    assert_eq!(
        admit_member(&k, &keys, &rows, SELF, 91),
        None,
        "discord started later"
    );
    assert_eq!(admit_member(&k, &keys, &rows, SELF, 80), None, "mixer");
    assert_eq!(admit_member(&k, &keys, &rows, SELF, SELF), None, "self");
    assert_eq!(
        admit_member(&k, &keys, &rows, SELF, 96),
        None,
        "off app started later"
    );
    assert_eq!(admit_member(&k, &keys, &rows, SELF, 0), None, "pid 0");
    assert_eq!(
        admit_member(&k, &keys, &rows, SELF, 4242),
        None,
        "not in rows"
    );
    assert_eq!(
        admit_member(&k, &keys, &rows, SELF, 90),
        Some(vec![92]),
        "split"
    );
    assert_eq!(admit_member(&k, &keys, &rows, SELF, 95), Some(vec![95]));
}

#[test]
fn kept_out_keys_lists_discord_off_and_audio_exclude() {
    let mut m = map();
    off(&mut m, "spotify");
    off(&mut m, "game");
    let keys = kept_out_keys(&m, &cfg(&["Foo.exe"]), Some("game"));
    for k in [
        "discord",
        "discordcanary",
        "discordptb",
        "vesktop",
        "spotify",
        "foo",
        "game",
    ] {
        assert!(keys.contains(&k.to_string()), "{k}");
    }
    assert!(!keys.contains(&apps::SELF_KEY.to_string()));
    // Windows sounds Off by hand: kept out now that the sum route is verified (without
    // it, route_state clamps it to Mix; `windows_sounds_off_forces_sum_or_fails_closed`).
    m.apps.insert(
        apps::SYSTEM_SOUNDS_KEY.into(),
        apps::AppEntry {
            state: AppState::Off,
            pinned: false,
            title: None,
        },
    );
    assert!(kept_out_keys(&m, &cfg(&[]), None).contains(&apps::SYSTEM_SOUNDS_KEY.to_string()));
}

#[test]
fn mixer_is_never_a_member() {
    let rows = rows(&[
        (10, 100, "Discord"),
        (30, 100, "Vesktop"),
        (80, 100, "SteelSeriesSonar"),
        (81, 100, "voicemeeterpro"),
        (40, 100, "game"),
        (60, 100, "steam"),
        (62, 60, "SteelSeriesSonar"),
        (63, 60, "steamwebhelper"),
    ]);
    let sessions = [
        sess(80, "steelseriessonar"),
        sess(81, "voicemeeterpro"),
        sess(40, "game"),
        sess(60, "steam"),
    ];
    let s = snap(&rows, &sessions);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    let (members, lost) = sum_members(&k, &s);
    // A mixer under steam splits steam like a K child.
    assert_eq!(sorted(members), [40, 63]);
    assert_eq!(lost, ["steam"]);
    assert!(
        VIRTUAL_MIXERS
            .iter()
            .any(|n| apps::app_key(n).as_deref() == Some("steelseriessonar"))
    );
}

#[test]
fn discord_never_a_member() {
    let rows = rows(&[
        (10, 100, "Discord"),
        (11, 10, "Discord"),
        (12, 11, "voice_helper"),
        (30, 100, "Vesktop"),
        (40, 100, "game"),
    ]);
    // Sessions on the Discord tree, on a helper with an unknown name, a session whose key
    // says Discord on a pid that is not in the rows, and Discord set to Own.
    let sessions = [
        sess(11, "discord"),
        sess(12, "voice_helper"),
        sess(30, "vesktop"),
        sess(4444, "discord"),
        sess(40, "game"),
    ];
    let mut m = map();
    apps::set_discord(&mut m, DiscordState::Own);
    let s = snap(&rows, &sessions);
    let k = keep_out(&m, &cfg(&[]), &s, None);
    let (members, _) = sum_members(&k, &s);
    assert_eq!(members, [40]);
    let p = plan(&m, &cfg(&[]), &s, true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
}

#[test]
fn discord_without_a_slot_stays_out_of_track_one() {
    // Discord Own whose track got no slot: the route still keeps it out (carry from P2).
    let rows = rows(&[(10, 100, "Discord"), (40, 100, "game")]);
    let mut m = map();
    apps::set_discord(&mut m, DiscordState::Own);
    let p = plan(
        &m,
        &cfg(&[]),
        &snap(&rows, &[sess(10, "discord"), sess(40, "game")]),
        false,
    );
    assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
}

#[test]
fn dejavu_not_in_k_and_never_member() {
    let rows = rows(&[(SELF + 1, SELF, "DejaVu"), (40, 100, "game")]);
    let sessions = [
        sess(SELF, "dejavu"),
        sess(SELF + 1, "dejavu"),
        sess(40, "game"),
    ];
    let s = snap(&rows, &sessions);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    assert!(k.is_empty());
    let p = plan(&map(), &cfg(&[]), &s, true);
    assert_eq!(p.track_one, TrackOne::Endpoint);
    // On a sum route (two Discord clients) DejaVu is no member, nor its children.
    let rows = self::rows(&[
        (10, 100, "Discord"),
        (30, 100, "Vesktop"),
        (SELF + 1, SELF, "DejaVu"),
        (40, 100, "game"),
    ]);
    let s = snap(&rows, &sessions);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    assert_eq!(sum_members(&k, &s).0, [40]);
    // explorer owning a session holds DejaVu: it is split.
    let sessions = [sess(100, "explorer")];
    let s = snap(&rows, &sessions);
    let (members, lost) = sum_members(&k, &s);
    assert!(!members.contains(&100) && !members.contains(&SELF));
    assert_eq!(lost, ["explorer"]);
    assert_eq!(sorted(members), [40]);
}

#[test]
fn windows_sounds_off_forces_sum_or_fails_closed() {
    let rows = rows(&[(40, 100, "game")]);
    let sessions = [sess(40, "game")];
    let mut m = map();
    assert!(apps::set_state(
        &mut m,
        apps::SYSTEM_SOUNDS_KEY,
        AppState::Off,
        true
    ));
    let c = cfg(&[]);
    let s = snap(&rows, &sessions);
    // With the sum route verified: Sum when allowed, else held all segment.
    let p = plan_with(&m, &c, &s, true, None, None, true, true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
    let p = plan_with(&m, &c, &s, true, None, None, false, true);
    assert!(matches!(p.track_one, TrackOne::FailClosed { root: 0, .. }));
    assert_eq!(p.kind, None);
    assert!(p.track_one.single_path(true, None).is_none());
    // With Discord too and no sum: root 0, Discord's root held, both named.
    let rows2 = self::rows(&[(10, 100, "Discord"), (40, 100, "game")]);
    let p = plan_with(
        &m,
        &c,
        &snap(&rows2, &sessions),
        true,
        None,
        None,
        false,
        true,
    );
    assert_eq!(
        p.track_one,
        TrackOne::FailClosed {
            root: 0,
            held_roots: vec![10],
            held: vec!["discord".to_string(), apps::SYSTEM_SOUNDS_KEY.to_string()],
        }
    );
    // Unverified (the S1 stop rule): a hand-edited Off is Mix through route_state.
    let p = plan_with(&m, &c, &s, true, None, None, false, false);
    assert_eq!(p.track_one, TrackOne::Endpoint);
    let p = plan_with(
        &m,
        &c,
        &snap(&rows2, &sessions),
        true,
        None,
        None,
        false,
        false,
    );
    assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
}

#[test]
fn app_only_window_unchanged() {
    let rows = rows(&[(40, 100, "game"), (10, 100, "Discord")]);
    let c = cfg(&[]);
    for (sessions, on_default) in [
        (vec![sess(40, "game")], Some(true)),
        (
            vec![SessionRow {
                on_default: false,
                ..sess(40, "game")
            }],
            Some(false),
        ),
        (vec![], None),
    ] {
        let p = plan_track_one(
            &map(),
            &c,
            &snap(&rows, &sessions),
            true,
            Some(40),
            Some("game"),
            false,
        );
        assert_eq!(p.track_one, TrackOne::AppOnly { pid: 40 });
        assert_eq!(p.kind, Some(RouteKind::AppOnly));
        let want = audio_math::choose_route(40, true, true, on_default);
        assert_eq!(p.label, want.label);
        assert_eq!(p.track_one.single_path(true, on_default), Some(want));
        assert!(p.notes.is_empty());
    }
}

#[test]
fn discord_window_is_mic_only() {
    let rows = rows(&[
        (10, 100, "Discord"),
        (20, 100, "Spotify"),
        (70, 100, "launcher"),
        (71, 70, "Vesktop"),
    ]);
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&rows, &[]),
        true,
        Some(10),
        None,
        false,
    );
    assert_eq!(p.track_one, TrackOne::MicOnly);
    assert_eq!(p.kind, None);
    assert_eq!(p.label, "microphone only");
    assert_eq!(
        p.notes,
        ["audio: the captured window is Discord; it stays out of track 1"]
    );
    // An Off app's window, and a window whose tree holds a Discord client.
    let mut m = map();
    off(&mut m, "spotify");
    let p = plan_track_one(
        &m,
        &cfg(&[]),
        &snap(&rows, &[]),
        true,
        Some(20),
        None,
        false,
    );
    assert_eq!(p.track_one, TrackOne::MicOnly);
    assert_eq!(p.notes.len(), 1);
    let p = plan_track_one(
        &m,
        &cfg(&[]),
        &snap(&rows, &[]),
        true,
        Some(70),
        None,
        false,
    );
    assert_eq!(p.track_one, TrackOne::MicOnly);
    assert_eq!(p.notes.len(), 1);
    // System audio off: mic only, no note.
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&rows, &[]),
        false,
        None,
        None,
        false,
    );
    assert_eq!(p.track_one, TrackOne::MicOnly);
    assert!(p.notes.is_empty());
}

#[test]
fn no_session_no_member() {
    let rows = rows(&[
        (10, 100, "Discord"),
        (30, 100, "Vesktop"),
        (40, 100, "game"),
    ]);
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &[]), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![] });
    // Windows sounds and pid 0 sessions are never members.
    let sounds = SessionRow {
        system_sounds: true,
        ..sess(0, apps::SYSTEM_SOUNDS_KEY)
    };
    let s = [sounds, sess(0, "idle")];
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &s), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![] });
}

#[test]
fn unreadable_rows_fail_closed() {
    let p = plan(&map(), &cfg(&[]), &snap(&[], &[]), true);
    assert!(matches!(p.track_one, TrackOne::FailClosed { root: 0, .. }));
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&[], &[]),
        true,
        Some(40),
        None,
        true,
    );
    assert!(matches!(p.track_one, TrackOne::FailClosed { root: 0, .. }));
}

#[test]
fn single_path_matches_choose_route() {
    for system in [true, false] {
        assert_eq!(
            TrackOne::Endpoint.single_path(system, None),
            Some(audio_math::choose_route(0, false, system, None))
        );
        assert_eq!(
            TrackOne::Exclude { root: 10 }.single_path(system, None),
            Some(audio_math::choose_route(10, false, system, None))
        );
        let fc = TrackOne::FailClosed {
            root: 10,
            held_roots: vec![20],
            held: vec!["spotify".into()],
        };
        assert_eq!(
            fc.single_path(system, None),
            Some(audio_math::choose_route(10, false, system, None))
        );
        for s in [None, Some(true), Some(false)] {
            assert_eq!(
                TrackOne::AppOnly { pid: 40 }.single_path(system, s),
                Some(audio_math::choose_route(40, true, system, s))
            );
        }
    }
    assert_eq!(
        TrackOne::Exclude { root: 10 }
            .single_path(true, None)
            .unwrap()
            .path,
        Some(Path::ProcessLoopback {
            pid: 10,
            include: false
        })
    );
    assert!(
        TrackOne::Sum { members: vec![1] }
            .single_path(true, None)
            .is_none()
    );
    assert!(TrackOne::MicOnly.single_path(true, None).is_none());
    let root0 = TrackOne::FailClosed {
        root: 0,
        held_roots: vec![],
        held: vec![],
    };
    assert!(root0.single_path(true, None).is_none());
}

#[test]
fn route_kind_strings() {
    for k in [
        RouteKind::Endpoint,
        RouteKind::Exclude,
        RouteKind::Sum,
        RouteKind::AppOnly,
    ] {
        assert_eq!(RouteKind::parse(k.as_str()), Some(k));
    }
    let rows = rows(&[(10, 100, "Discord")]);
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &[]), false);
    assert_eq!(p.kind.map(RouteKind::as_str), Some("exclude"));
}

#[test]
fn nested_k_trees_count_once() {
    // An Off app started by another Off app: one tree to exclude, not a fail-closed pair.
    let rows = rows(&[(20, 100, "Spotify"), (21, 20, "Foo")]);
    let mut m = map();
    off(&mut m, "spotify");
    off(&mut m, "foo");
    let p = plan(&m, &cfg(&[]), &snap(&rows, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 20 });
    assert_eq!(
        p.k.len(),
        2,
        "both trees kept for the guard and own captures"
    );
}

#[test]
fn discord_under_another_off_app_is_not_folded() {
    // Discord's parent pid 20 may be a stale pid reused by the Off app, which the OS
    // does not treat as its parent: the exclude of 20 alone could let Discord in.
    let rows = rows(&[(20, 100, "Spotify"), (21, 20, "Discord")]);
    let mut m = map();
    off(&mut m, "spotify");
    let p = plan(&m, &cfg(&[]), &snap(&rows, &[]), false);
    match &p.track_one {
        TrackOne::FailClosed {
            root, held_roots, ..
        } => {
            let mut all = held_roots.clone();
            all.push(*root);
            assert_eq!(sorted(all), [20, 21]);
        }
        other => panic!("{other:?}"),
    }
    // With the sum route both stay out, and the Off app is no member.
    let sessions = [sess(20, "spotify"), sess(21, "discord"), sess(30, "game")];
    let rows2 = self::rows(&[(20, 100, "Spotify"), (21, 20, "Discord"), (30, 100, "game")]);
    let p = plan(&m, &cfg(&[]), &snap(&rows2, &sessions), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![30] });
    // A Discord child of a Discord root still folds.
    let rows3 = self::rows(&[(10, 100, "Discord"), (11, 10, "Discord")]);
    let p = plan(&map(), &cfg(&[]), &snap(&rows3, &[]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
}

#[test]
fn own_capture_splits_out_dejavu() {
    // DejaVu started from a launcher with its own track: the player's sound stays out.
    let rows = vec![
        r(0, 0, "[System Process]"),
        r(100, 1, "explorer"),
        r(70, 100, "launcher"),
        r(SELF, 70, "DejaVu"),
        r(72, 70, "helper"),
    ];
    let k = keep_out(&map(), &cfg(&[]), &snap(&rows, &[]), None);
    assert_eq!(own_capture_roots(70, &k, &rows, SELF), (vec![72], true));
    // Without a self pid nothing is split.
    assert_eq!(own_capture_roots(70, &k, &rows, 0), (vec![70], false));
}

#[test]
fn default_off_refuses_unlisted_joins() {
    let rows = rows(&[(95, 100, "newapp"), (96, 100, "late")]);
    let mut m = map();
    m.default = AppState::Off;
    let c = cfg(&[]);
    let keys = kept_out_keys(&m, &c, None);
    assert!(keys.iter().any(|x| x == UNLISTED_OFF), "{keys:?}");
    assert_eq!(admit_member(&[], &keys, &rows, SELF, 95), None);
    assert_eq!(admit_member(&[], &keys, &rows, SELF, 96), None);
    // The default Mix map gives no marker and admits.
    let keys = kept_out_keys(&map(), &c, None);
    assert!(!keys.iter().any(|x| x == UNLISTED_OFF));
    assert_eq!(admit_member(&[], &keys, &rows, SELF, 95), Some(vec![95]));
}

// ---------------------------------------------------------------------------
// Exhaustive check: no K pid is reachable from a member or an own-capture root.

type Row = (u32, u32, String);

const NAMES: [&str; 3] = ["Discord", "game", "launcher"];

/// Every pid whose process is a K process by an oracle that shares no code with
/// `pid_tree`: named Discord, or any ancestor (over every row of a pid) named Discord.
fn oracle_k(rows: &[(u32, u32, String)], off_launcher: bool) -> Vec<u32> {
    let is_k_name = |n: &str| n == "Discord" || (off_launcher && n == "launcher");
    let mut out = Vec::new();
    for (pid, _, _) in rows {
        if ancestors_or_self(*pid, rows)
            .iter()
            .any(|a| rows.iter().any(|(p, _, n)| p == a && is_k_name(n)))
            && !out.contains(pid)
        {
            out.push(*pid);
        }
    }
    out
}

/// `pid` and every pid above it by parent links over every row, stopping at repeats.
fn ancestors_or_self(pid: u32, rows: &[(u32, u32, String)]) -> Vec<u32> {
    let mut seen = vec![pid];
    let mut i = 0;
    while i < seen.len() {
        let cur = seen[i];
        for (p, parent, _) in rows {
            // Pid 0 is the idle process: a parent link to it is a dead parent.
            if *p == cur
                && *parent != 0
                && !seen.contains(parent)
                && rows.iter().any(|r| r.0 == *parent)
            {
                seen.push(*parent);
            }
        }
        i += 1;
    }
    seen
}

/// `deep` adds every own capture and every join to the members check.
fn check_case(rows: &[(u32, u32, String)], off_launcher: bool, deep: bool, what: &str) {
    let mut m = map();
    if off_launcher {
        off(&mut m, "launcher");
    }
    let c = cfg(&[]);
    let sessions: Vec<SessionRow> = rows
        .iter()
        .filter(|r| r.0 != 0)
        .map(|r| sess(r.0, &r.2.to_ascii_lowercase()))
        .collect();
    let s = Snapshot {
        rows,
        sessions: &sessions,
        self_pid: SELF,
    };
    let k = keep_out(&m, &c, &s, None);
    let (members, _) = sum_members(&k, &s);
    let kpids = oracle_k(rows, off_launcher);
    let bad = |root: u32, role: &str| {
        for kp in &kpids {
            let up = ancestors_or_self(*kp, rows);
            assert!(
                !up.contains(&root),
                "{what}: {role} {root} reaches K pid {kp} in {rows:?}"
            );
        }
    };
    for mbr in &members {
        bad(*mbr, "member");
    }
    if !deep {
        return;
    }
    if let TrackOne::Sum { members: m2 } = plan(&m, &c, &s, true).track_one {
        assert_eq!(&m2, &members, "{what}");
    }
    // Own captures of every non-K process (the game, the launcher when not Off).
    for (pid, _, name) in rows {
        if *pid == 0 || name == "Discord" || (off_launcher && name == "launcher") {
            continue;
        }
        for root in own_capture_roots(*pid, &k, rows, SELF).0 {
            bad(root, "own root");
        }
    }
    // Joins of every pid.
    let keys = kept_out_keys(&m, &c, None);
    for (pid, _, _) in rows {
        for root in admit_member(&k, &keys, rows, SELF, *pid).unwrap_or_default() {
            bad(root, "joiner");
        }
    }
}

/// Every forest of `n` processes up to relabelling, under every naming. Each forest is
/// listed once in breadth-first order (roots first), where the parent indices never
/// decrease: `parents[i]` is 0 for a root, else `j + 1` for an earlier process `j`.
fn forests(n: usize, f: &mut dyn FnMut(&[Row])) {
    fn walk(i: usize, n: usize, parents: &mut Vec<usize>, f: &mut dyn FnMut(&[Row])) {
        if i == n {
            for code in 0..3usize.pow(n as u32) {
                let mut c = code;
                let rows: Vec<(u32, u32, String)> = (0..n)
                    .map(|j| {
                        let name = NAMES[c % 3];
                        c /= 3;
                        let parent = if parents[j] == 0 {
                            1
                        } else {
                            10 + parents[j] as u32 - 1
                        };
                        (10 + j as u32, parent, name.to_string())
                    })
                    .collect();
                f(&rows);
            }
            return;
        }
        let low = parents.last().copied().unwrap_or(0);
        for p in low..=i {
            parents.push(p);
            walk(i + 1, n, parents, f);
            parents.pop();
        }
    }
    walk(0, n, &mut Vec::new(), f);
}

/// Every parent graph of `n` processes, each parent any process (self included) or none:
/// reused pids (a parent that is a later process) and cycles.
fn graphs(n: usize, f: &mut dyn FnMut(&[Row])) {
    let total_names = 3usize.pow(n as u32);
    let choices = n + 1;
    let total_parents = choices.pow(n as u32);
    for pc in 0..total_parents {
        let mut p = pc;
        let parents: Vec<u32> = (0..n)
            .map(|_| {
                let v = p % choices;
                p /= choices;
                if v == 0 { 1 } else { 10 + v as u32 - 1 }
            })
            .collect();
        for code in 0..total_names {
            let mut c = code;
            let rows: Vec<(u32, u32, String)> = (0..n)
                .map(|i| {
                    let name = NAMES[c % 3];
                    c /= 3;
                    (10 + i as u32, parents[i], name.to_string())
                })
                .collect();
            f(&rows);
        }
    }
}

#[test]
fn no_k_pid_reachable_from_members() {
    let mut cases = 0u64;
    // Seven processes check the members (the debug build takes about a minute for
    // the own captures and joins of all of them too); up to six check everything.
    for n in 1..=7 {
        forests(n, &mut |rows| {
            check_case(rows, false, n < 7, "forest");
            cases += 1;
        });
    }
    for n in 1..=4 {
        graphs(n, &mut |rows| {
            check_case(rows, false, true, "graph");
            check_case(rows, true, true, "graph, launcher off");
            cases += 1;
        });
    }
    for n in 1..=5 {
        forests(n, &mut |rows| {
            check_case(rows, true, true, "forest, launcher off")
        });
    }
    assert!(cases > 1_000_000, "{cases}"); // 429 forests of 7, 3^7 namings each

    // Hand cases: pid 0 and 4, a self-parent row, a two-row cycle, a reused pid.
    let hand: Vec<Vec<(u32, u32, String)>> = vec![
        vec![
            r(0, 0, "idle"),
            r(10, 0, "Discord"),
            r(11, 0, "game"),
            r(4, 0, "game"),
        ],
        vec![
            r(0, 0, "idle"),
            r(4, 0, "System"),
            r(10, 4, "Discord"),
            r(11, 0, "game"),
            r(12, 4, "launcher"),
        ],
        vec![
            r(10, 10, "Discord"),
            r(11, 10, "game"),
            r(12, 12, "launcher"),
        ],
        vec![
            r(10, 11, "launcher"),
            r(11, 10, "Discord"),
            r(12, 10, "game"),
        ],
        vec![r(10, 11, "game"), r(11, 10, "game"), r(12, 11, "Discord")],
        // 12's parent pid 20 was reused by a later, unrelated launcher.
        vec![
            r(12, 20, "Discord"),
            r(20, 1, "launcher"),
            r(21, 20, "game"),
        ],
        // The same pid listed twice (a row read across an exit and a reuse).
        vec![r(10, 1, "game"), r(10, 30, "game"), r(30, 1, "Discord")],
    ];
    for rows in &hand {
        check_case(rows, false, true, "hand");
        check_case(rows, true, true, "hand, launcher off");
    }
}

mod coalescer {
    use super::super::{Coalescer, REBUILD_EVERY};
    use std::time::{Duration, Instant};

    #[test]
    fn coalescer_bursts_give_one_rebuild_per_window() {
        let t0 = Instant::now();
        let mut c = Coalescer::new();
        let mut at_once = 0;
        let mut scheduled = Vec::new();
        for i in 0..100u64 {
            let now = t0 + Duration::from_micros(i * 100);
            match c.on_event(now) {
                Some(t) if t <= now => at_once += 1,
                Some(t) => scheduled.push(t),
                None => {}
            }
            assert!(!c.on_tick(now), "no tick inside the window");
        }
        assert_eq!(at_once, 1);
        assert_eq!(scheduled, vec![t0 + REBUILD_EVERY]);
        assert!(!c.on_tick(t0 + REBUILD_EVERY - Duration::from_millis(1)));
        assert!(c.on_tick(t0 + REBUILD_EVERY));
        assert!(
            !c.on_tick(t0 + REBUILD_EVERY * 2),
            "one rebuild per schedule"
        );
    }

    #[test]
    fn coalescer_event_after_quiet_rebuilds_at_once() {
        let t0 = Instant::now();
        let mut c = Coalescer::new();
        assert_eq!(c.on_event(t0), Some(t0));
        let later = t0 + REBUILD_EVERY * 4;
        assert_eq!(c.on_event(later), Some(later));
        assert!(!c.on_tick(later + REBUILD_EVERY * 2), "nothing pending");
    }
}

#[test]
fn mixers_are_the_names_s7_measured() {
    // The whole list, so a name added or dropped fails here. First the names S7
    // measured (spike doc C.2): Sonar's mixer process and the GG launcher chain above
    // it. Then the Voicemeeter names, which S7 did not measure (the spike PC has no
    // Voicemeeter). They are deliberate extras: a mixer missing from the list would
    // become a sum member that replays a kept-out app, and a name with no such process
    // costs nothing.
    const MEASURED: [&str; 3] = ["SteelSeriesSonar", "SteelSeriesGG", "SteelSeriesGGEZ"];
    const NOT_MEASURED: [&str; 6] = [
        "voicemeeter",
        "voicemeeter_x64",
        "voicemeeterpro",
        "voicemeeterpro_x64",
        "voicemeeter8",
        "voicemeeter8x64",
    ];
    let listed: Vec<&str> = MEASURED.iter().chain(&NOT_MEASURED).copied().collect();
    assert_eq!(VIRTUAL_MIXERS, listed.as_slice());
    for name in MEASURED {
        let k = apps::app_key(name).unwrap();
        assert!(
            VIRTUAL_MIXERS
                .iter()
                .any(|n| apps::app_key(n).as_deref() == Some(k.as_str())),
            "{name}"
        );
    }
    // The GG launcher above an app's session splits that app like a mixer does.
    let rows = rows(&[
        (90, 100, "SteelSeriesGGEZ"),
        (91, 90, "SteelSeriesSonar"),
        (40, 100, "game"),
    ]);
    let sessions = [sess(91, "steelseriessonar"), sess(40, "game")];
    let s = snap(&rows, &sessions);
    let k = keep_out(&map(), &cfg(&[]), &s, None);
    let (members, _) = sum_members(&k, &s);
    assert_eq!(members, [40]);
}

// ---------------------------------------------------------------------------
// P7 route table (owner decision 2026-11-11): one or more apps kept out use the
// calibrated sum; without it one tree falls back to the exclude route, two or more
// fail closed.

#[test]
fn route_row_no_k_is_endpoint_with_or_without_sum() {
    let rows = rows(&[(40, 100, "game")]);
    for sum in [true, false] {
        let p = plan(&map(), &cfg(&[]), &snap(&rows, &[sess(40, "game")]), sum);
        assert_eq!(p.track_one, TrackOne::Endpoint);
        assert!(p.notes.is_empty());
    }
}

#[test]
fn route_row_one_discord_gives_sum() {
    let rows = rows(&[(10, 100, "Discord"), (11, 10, "Discord"), (40, 100, "game")]);
    let sessions = [sess(11, "discord"), sess(40, "game")];
    for discord in [DiscordState::Off, DiscordState::Own] {
        let mut m = map();
        apps::set_discord(&mut m, discord);
        let p = plan(&m, &cfg(&[]), &snap(&rows, &sessions), true);
        assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
        assert_eq!(p.kind, Some(RouteKind::Sum));
        assert!(p.label.contains("keeping out discord"), "{}", p.label);
        assert!(p.notes.is_empty());
    }
}

#[test]
fn route_row_one_off_app_gives_sum() {
    let rows = rows(&[(20, 100, "Spotify"), (40, 100, "game")]);
    let sessions = [sess(20, "spotify"), sess(40, "game")];
    let mut m = map();
    off(&mut m, "spotify");
    let p = plan(&m, &cfg(&[]), &snap(&rows, &sessions), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
    // The same from a 1.x audioExclude name.
    let p = plan(
        &map(),
        &cfg(&["Spotify.exe"]),
        &snap(&rows, &sessions),
        true,
    );
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
}

#[test]
fn route_row_one_tree_without_sum_falls_back_to_exclude_with_a_note() {
    let rows = rows(&[(10, 100, "Discord"), (40, 100, "game")]);
    let p = plan(&map(), &cfg(&[]), &snap(&rows, &[sess(40, "game")]), false);
    assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
    assert_eq!(p.kind, Some(RouteKind::Exclude));
    assert_eq!(
        p.label,
        audio_math::choose_route(10, false, true, None).label
    );
    assert_eq!(p.notes, [SUM_FALLBACK_NOTE]);
    // Unverified (the S1 stop rule): the exclude route is the plain route, no note.
    let p = plan_with(
        &map(),
        &cfg(&[]),
        &snap(&rows, &[sess(40, "game")]),
        true,
        None,
        None,
        false,
        false,
    );
    assert_eq!(p.track_one, TrackOne::Exclude { root: 10 });
    assert!(p.notes.is_empty());
}

#[test]
fn route_row_two_trees_sum_or_fail_closed() {
    let rows = rows(&[
        (20, 100, "Spotify"),
        (10, 100, "Discord"),
        (40, 100, "game"),
    ]);
    let mut m = map();
    off(&mut m, "spotify");
    let s = [sess(40, "game")];
    let p = plan(&m, &cfg(&[]), &snap(&rows, &s), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
    let p = plan(&m, &cfg(&[]), &snap(&rows, &s), false);
    assert!(
        matches!(&p.track_one, TrackOne::FailClosed { root: 10, held_roots, .. } if held_roots == &[20]),
        "{:?}",
        p.track_one
    );
    assert!(p.notes.is_empty(), "two trees never fall back to exclude");
}

#[test]
fn route_row_windows_sounds_alone_sum_or_held() {
    let rows = rows(&[(40, 100, "game")]);
    let mut m = map();
    assert!(apps::set_state(
        &mut m,
        apps::SYSTEM_SOUNDS_KEY,
        AppState::Off,
        true
    ));
    let s = [sess(40, "game")];
    let p = plan(&m, &cfg(&[]), &snap(&rows, &s), true);
    assert_eq!(p.track_one, TrackOne::Sum { members: vec![40] });
    // No tree to exclude: never the exclude fallback, held instead.
    let p = plan(&m, &cfg(&[]), &snap(&rows, &s), false);
    assert!(matches!(p.track_one, TrackOne::FailClosed { root: 0, .. }));
}

#[test]
fn app_only_window_holding_k_child_records_its_tree_through_the_sum() {
    let rows = rows(&[
        (70, 100, "launcher"),
        (71, 70, "Discord"),
        (72, 70, "game"),
        (73, 72, "game"),
        (74, 70, "helper"),
    ]);
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&rows, &[sess(73, "game")]),
        true,
        Some(70),
        None,
        true,
    );
    let TrackOne::Sum { members } = &p.track_one else {
        panic!("{:?}", p.track_one);
    };
    assert_eq!(sorted(members.clone()), [72, 74]);
    assert!(!members.contains(&71) && !members.contains(&70));
    assert_eq!(p.lost_roots, ["launcher"]);
    assert_eq!(p.kind, Some(RouteKind::Sum));
    assert!(p.label.contains("captured app launcher"), "{}", p.label);
    // Without the sum it stays microphone only, with the note.
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&rows, &[sess(73, "game")]),
        true,
        Some(70),
        None,
        false,
    );
    assert_eq!(p.track_one, TrackOne::MicOnly);
    assert_eq!(p.notes.len(), 1);
    // A window process inside a K tree leaves nothing to record: microphone only.
    let rows2 = self::rows(&[(10, 100, "Discord"), (11, 10, "helper")]);
    let p = plan_track_one(
        &map(),
        &cfg(&[]),
        &snap(&rows2, &[]),
        true,
        Some(11),
        None,
        true,
    );
    assert_eq!(p.track_one, TrackOne::MicOnly);
}

#[test]
fn listed_on_keys_are_the_entries_and_the_game_that_are_not_off() {
    let c = cfg(&["Foo.exe"]);
    let mut m = map();
    m.default = AppState::Off;
    assert!(apps::set_state(&mut m, "Spotify.exe", AppState::Mix, true));
    assert!(apps::set_state(&mut m, "chrome", AppState::Own, true));
    off(&mut m, "vlc");
    assert!(apps::set_state(&mut m, "Vesktop", AppState::Own, true));
    apps::set_discord(&mut m, DiscordState::Own);
    // The game has no entry: it is Own, so it may play. An `audioExclude` name is Off.
    assert_eq!(
        listed_on_keys(&m, &c, Some("Game.exe")),
        ["chrome", "game", "spotify"]
    );
    assert_eq!(listed_on_keys(&m, &c, Some("foo")), ["chrome", "spotify"]);
    off(&mut m, "game");
    assert_eq!(listed_on_keys(&m, &c, Some("game")), ["chrome", "spotify"]);
    // Never a Discord client, DejaVu or Windows sounds, whatever their entries say.
    let keys = listed_on_keys(&m, &c, Some(apps::SELF_KEY));
    for never in [
        "discord",
        "vesktop",
        apps::SELF_KEY,
        apps::SYSTEM_SOUNDS_KEY,
    ] {
        assert!(!keys.iter().any(|k| k == never), "{never}: {keys:?}");
    }
    // A listed key is never a kept-out key.
    let k = kept_out_keys(&m, &c, Some("game"));
    assert!(k.iter().any(|x| x == UNLISTED_OFF));
    assert!(keys.iter().all(|x| !k.contains(x)), "{keys:?} / {k:?}");
}
