//! Per-app audio: track 1's route from the apps kept out of it (stage 4b, P4).
//!
//! K is every running process tree that must not be heard in track 1: each app whose
//! state is Off and every Discord client, whatever its state. K empty records the
//! default endpoint, one tree the system mix minus that tree, two or more a sum of
//! include captures of the apps that stay (only once spike S1 passes; until then track
//! 1 fails closed). `plan_track_one` is the one place the route is picked; the
//! single-capture arms still go through `audio_math::choose_route`.
//!
//! Every name is compared through `apps::app_key` on both sides. Route planning reads
//! states with `apps::route_state`, never `state_of`, so the Windows sounds clamp holds.

use crate::apps::{self, AppMap, AppState};
use crate::audio_math::{self, Route};
use crate::config::{self, Config};
use crate::procs;
use crate::tracks::RouteKind;

/// `(pid, parent pid, name without .exe)`, as `native::process_rows` reads them.
pub type Rows<'a> = &'a [(u32 /*pid*/, u32 /*parent*/, String /*name*/)];

/// One audio session, from the session watcher's snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub pid: u32,
    pub key: String,
    pub active: bool,
    pub system_sounds: bool,
    /// `AUDCLNT_S_NO_SINGLE_PROCESS`: the session spans processes; it is resolved
    /// through the tree of its pid, like any other.
    pub multi_process: bool,
    pub device: String,
    pub on_default: bool,
}

/// What a route is planned from. `rows` is a fresh `process_rows()` read at plan time
/// (never the watcher's); `sessions` is the watcher's snapshot. An empty `rows` means
/// the list could not be read, and track 1 fails closed.
#[derive(Debug, Clone, Copy)]
pub struct Snapshot<'a> {
    pub rows: Rows<'a>,
    pub sessions: &'a [SessionRow],
    pub self_pid: u32,
}

/// One kept-out tree. Windows sounds Off is an entry with `root: 0` and no pids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub root: u32,
    pub key: String,
    pub pids: Vec<u32>,
}

/// Processes that only re-render other apps' audio (a K app's among them), so they are
/// never a sum member and a tree holding one is split. S7 measured SteelSeries Sonar's
/// mixer `SteelSeriesSonar` under the GG launchers `SteelSeriesGG` and `SteelSeriesGGEZ`
/// (spike doc C.2). The Voicemeeter names were not measured (the spike PC has none);
/// they are deliberate extras, because a mixer left off this list would make a sum
/// member of a process that replays a K app. `mixers_are_the_names_s7_measured` pins
/// the whole list.
pub const VIRTUAL_MIXERS: &[&str] = &[
    "SteelSeriesSonar",
    "SteelSeriesGG",
    "SteelSeriesGGEZ",
    "voicemeeter",
    "voicemeeter_x64",
    "voicemeeterpro",
    "voicemeeterpro_x64",
    "voicemeeter8",
    "voicemeeter8x64",
];

/// The sum route ships only after spike S1 passes (the `CONVERT_SDR_ON_HDR` pattern).
/// S1's second pass passed (spike doc C.3.1, D-P2): every onset of the calibrated sum
/// within 3 ms of the endpoint capture. Its conditions are part of the route: an
/// endpoint capture runs beside the members as the timing reference and is never
/// written, and every member is placed by frame count with its measured lag taken off.
pub const SUM_ROUTE_VERIFIED: bool = true;

/// Logged once when one tree is kept out and the sum cannot start (the activation cap):
/// track 1 falls back to the exclude route of that tree.
pub const SUM_FALLBACK_NOTE: &str =
    "audio: the sum route cannot start; track 1 excludes the one app kept out instead";

/// Track 1's route for one segment. Owner decision 2026-11-11: with the sum route
/// verified, one or more trees kept out take `Sum`; `Exclude` is the fallback for one
/// tree when the sum cannot start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackOne {
    /// System audio off, or the captured window is Discord, an Off app or holds one.
    MicOnly,
    /// K empty.
    Endpoint,
    /// K is one tree and no sum (unverified, or the sum cannot start).
    Exclude { root: u32 },
    /// K is one or more trees and the sum route is allowed; also an app-only window
    /// whose tree holds a K process, split into its clean subtrees.
    Sum { members: Vec<u32> },
    /// K is two or more trees and no sum: the exclude route on `root` with the system
    /// part held while any of `held_roots` runs. `root: 0`: nothing to exclude (Windows
    /// sounds Off, or the process list unreadable), held all segment.
    FailClosed {
        root: u32,
        held_roots: Vec<u32>,
        held: Vec<String>,
    },
    /// `appAudioOnly` with a captured window: the include of its process (1.5 parity).
    AppOnly { pid: u32 },
}

impl TrackOne {
    /// The single-capture path for `open_side` and the endpoint, exclude and app-only
    /// arms, from `choose_route` unchanged. `session` is `choose_route`'s: `Some(on the
    /// default device)` for a live session of the app-only pid, else None. None for
    /// Sum, MicOnly and `FailClosed { root: 0 }`.
    pub fn single_path(&self, system: bool, session: Option<bool>) -> Option<Route> {
        match self {
            Self::Endpoint => Some(audio_math::choose_route(0, false, system, None)),
            Self::Exclude { root } => Some(audio_math::choose_route(*root, false, system, None)),
            Self::FailClosed { root, .. } if *root != 0 => {
                Some(audio_math::choose_route(*root, false, system, None))
            }
            Self::AppOnly { pid } => Some(audio_math::choose_route(*pid, true, system, session)),
            Self::Sum { .. } | Self::MicOnly | Self::FailClosed { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub track_one: TrackOne,
    /// Every K tree, nested ones included (the guard and own captures need them all).
    pub k: Vec<Tree>,
    /// Keys of sum members split because their tree held a K process: their own audio
    /// is lost for the segment. Logged once by the caller.
    pub lost_roots: Vec<String>,
    /// For the sidecar; None for MicOnly and `FailClosed { root: 0 }`.
    pub kind: Option<RouteKind>,
    pub label: String,
    /// Lines for the caller to log once (`note_once`).
    pub notes: Vec<String>,
}

const DISCORD_WINDOW_NOTE: &str = "audio: the captured window is Discord; it stays out of track 1";

fn key(name: &str) -> Option<String> {
    apps::app_key(name)
}

fn is_discord_key(k: &str) -> bool {
    config::DEFAULT_AUDIO_EXCLUDE
        .iter()
        .any(|d| key(d).as_deref() == Some(k))
}

fn is_mixer_key(k: &str) -> bool {
    VIRTUAL_MIXERS.iter().any(|m| key(m).as_deref() == Some(k))
}

fn discord_keys() -> Vec<String> {
    config::DEFAULT_AUDIO_EXCLUDE
        .iter()
        .filter_map(|d| key(d))
        .collect()
}

fn mixer_keys() -> Vec<String> {
    VIRTUAL_MIXERS.iter().filter_map(|m| key(m)).collect()
}

/// The key of `pid`'s first row.
fn row_key(rows: Rows, pid: u32) -> Option<String> {
    rows.iter().find(|r| r.0 == pid).and_then(|r| key(&r.2))
}

fn push_new(v: &mut Vec<u32>, from: impl IntoIterator<Item = u32>) {
    for p in from {
        if !v.contains(&p) {
            v.push(p);
        }
    }
}

/// In `kept_out_keys`: an app with no entry is Off (`AppMap.default` is Off), so every
/// key not listed is kept out too. `admit_member` then refuses every join.
pub const UNLISTED_OFF: &str = "*";

/// The keys K is made of, without a process list: the Discord clients, every key whose
/// route state is Off (entries, 1.x `audioExclude` names, the game), Windows sounds
/// when Off and `UNLISTED_OFF` when the map's default is Off. DejaVu is not one (Task
/// 17'). `LiveApps` carries this for the guard and for joins, so an Off app that starts
/// after the route was picked is still known.
pub fn kept_out_keys(map: &AppMap, c: &Config, game_key: Option<&str>) -> Vec<String> {
    let game = game_key.and_then(key);
    let mut candidates: Vec<String> = discord_keys();
    candidates.extend(map.apps.keys().cloned());
    candidates.extend(config::custom_excludes(c).iter().filter_map(|n| key(n)));
    candidates.extend(game.clone());
    candidates.push(apps::SYSTEM_SOUNDS_KEY.to_string());
    let mut out: Vec<String> = candidates
        .into_iter()
        .filter(|k| k != apps::SELF_KEY)
        .filter(|k| {
            is_discord_key(k)
                || apps::route_state(map, c, k, game.as_deref() == Some(k), SUM_ROUTE_VERIFIED)
                    == AppState::Off
        })
        .collect();
    if map.default == AppState::Off {
        out.push(UNLISTED_OFF.to_string());
    }
    out.sort();
    out.dedup();
    out
}

/// The keys that may play while unlisted apps are Off (`UNLISTED_OFF`): every key with
/// an entry and the game, whose route state is not Off. Never a Discord client (always
/// kept out), DejaVu or Windows sounds (their own key decides). `LiveApps` carries this
/// for a device recorded whole: with `UNLISTED_OFF` in K, a session there whose owner
/// has another key belongs to an app that is Off.
pub fn listed_on_keys(map: &AppMap, c: &Config, game_key: Option<&str>) -> Vec<String> {
    let game = game_key.and_then(key);
    let mut out: Vec<String> = map
        .apps
        .keys()
        .cloned()
        .chain(game.clone())
        .filter(|k| k != apps::SELF_KEY && k != apps::SYSTEM_SOUNDS_KEY && !is_discord_key(k))
        .filter(|k| {
            apps::route_state(map, c, k, game.as_deref() == Some(k), SUM_ROUTE_VERIFIED)
                != AppState::Off
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// K: the running tree of every Discord client (first) and of every key whose route
/// state is Off, each key's trees in row order, then Windows sounds when Off.
pub fn keep_out(map: &AppMap, c: &Config, snap: &Snapshot, game_key: Option<&str>) -> Vec<Tree> {
    keep_out_with(map, c, snap, game_key, SUM_ROUTE_VERIFIED)
}

fn keep_out_with(
    map: &AppMap,
    c: &Config,
    snap: &Snapshot,
    game_key: Option<&str>,
    verified: bool,
) -> Vec<Tree> {
    let game = game_key.and_then(key);
    let mut keys: Vec<String> = snap
        .rows
        .iter()
        .filter(|r| r.0 != 0)
        .filter_map(|r| key(&r.2))
        .collect();
    keys.sort();
    keys.dedup();
    let mut discord = Vec::new();
    let mut off = Vec::new();
    for k in keys {
        if k == apps::SELF_KEY {
            continue;
        }
        if is_discord_key(&k) {
            discord.push(k);
        } else if apps::route_state(map, c, &k, game.as_deref() == Some(&k), verified)
            == AppState::Off
        {
            off.push(k);
        }
    }
    let mut out = Vec::new();
    for k in discord.into_iter().chain(off) {
        for (root, pids) in procs::trees_of(std::slice::from_ref(&k), snap.rows) {
            out.push(Tree {
                root,
                key: k.clone(),
                pids,
            });
        }
    }
    if apps::route_state(map, c, apps::SYSTEM_SOUNDS_KEY, false, verified) == AppState::Off {
        out.push(Tree {
            root: 0,
            key: apps::SYSTEM_SOUNDS_KEY.to_string(),
            pids: Vec::new(),
        });
    }
    out
}

/// The K trees the route has to separate: those not inside another K tree (a mutual
/// pair keeps the earlier one). Excluding the outer tree keeps the inner one out too.
/// A Discord tree is never folded into a tree of another key: the parent link may be
/// a stale pid reused by that app, which the OS does not treat as Discord's parent, so
/// the outer exclude would not keep Discord out. It stays its own tree (fail closed).
fn top_level(k: &[Tree]) -> Vec<&Tree> {
    k.iter()
        .enumerate()
        .filter(|(i, t)| {
            t.root == 0
                || !k.iter().enumerate().any(|(j, u)| {
                    j != *i
                        && u.pids.contains(&t.root)
                        && (j < *i || !t.pids.contains(&u.root))
                        && (!is_discord_key(&t.key) || u.key == t.key)
                })
        })
        .map(|(_, t)| t)
        .collect()
}

/// Every pid a capture must not take in: the K trees (except a Discord tree rooted at
/// `own`, for its own Discord track), DejaVu's tree and every virtual mixer's tree.
fn avoid_set(k: &[Tree], rows: Rows, self_pid: u32, own: Option<u32>) -> Vec<u32> {
    let mut avoid = Vec::new();
    for t in k {
        if Some(t.root) == own && is_discord_key(&t.key) {
            continue;
        }
        push_new(&mut avoid, t.pids.iter().copied());
        if t.root != 0 {
            push_new(&mut avoid, procs::pid_tree(t.root, rows));
        }
    }
    if self_pid != 0 {
        push_new(&mut avoid, procs::pid_tree(self_pid, rows));
    }
    for (_, pids) in procs::trees_of(&mixer_keys(), rows) {
        push_new(&mut avoid, pids);
    }
    avoid
}

/// `node` if its tree holds nothing in `avoid`; else its children, split the same way,
/// and its key in `lost`. A node in `avoid` gives nothing.
fn split(
    node: u32,
    avoid: &[u32],
    rows: Rows,
    out: &mut Vec<u32>,
    lost: &mut Vec<String>,
    seen: &mut Vec<u32>,
) {
    if node == 0 || seen.contains(&node) {
        return;
    }
    seen.push(node);
    if avoid.contains(&node) {
        return;
    }
    let tree = procs::pid_tree(node, rows);
    if !tree.iter().any(|p| avoid.contains(p)) {
        push_new(out, [node]);
        return;
    }
    let name = row_key(rows, node).unwrap_or_else(|| format!("pid {node}"));
    if !lost.contains(&name) {
        lost.push(name);
    }
    let children: Vec<u32> = rows
        .iter()
        .filter(|(pid, parent, _)| *parent == node && *pid != node)
        .map(|r| r.0)
        .collect();
    for child in children {
        split(child, avoid, rows, out, lost, seen);
    }
}

/// The root of the tree that owns a session: the top process of the session's key that
/// holds its pid, else the pid itself. None when the pid is not in the rows.
fn session_root(s: &SessionRow, rows: Rows) -> Option<u32> {
    let k = row_key(rows, s.pid)?;
    Some(
        procs::trees_of(std::slice::from_ref(&k), rows)
            .into_iter()
            .find(|(_, pids)| pids.contains(&s.pid))
            .map_or(s.pid, |(root, _)| root),
    )
}

/// The sum route's members: the root of every tree that owns a session and is not in
/// K, nested roots removed, never a mixer or DejaVu; a member whose tree holds a K pid
/// (or a mixer, or DejaVu) is replaced by its children that hold none, and its key goes
/// to the lost roots.
pub fn sum_members(k: &[Tree], snap: &Snapshot) -> (Vec<u32>, Vec<String>) {
    let rows = snap.rows;
    let avoid = avoid_set(k, rows, snap.self_pid, None);
    let mut roots: Vec<u32> = Vec::new();
    for s in snap.sessions {
        if s.system_sounds || s.pid == 0 || s.pid == snap.self_pid || avoid.contains(&s.pid) {
            continue;
        }
        let session_key = key(&s.key);
        let named = |k: &str| k == apps::SELF_KEY || is_discord_key(k) || is_mixer_key(k);
        if session_key.as_deref().is_some_and(named)
            || row_key(rows, s.pid).is_some_and(|k| named(&k))
        {
            continue;
        }
        if let Some(root) = session_root(s, rows) {
            push_new(&mut roots, [root]);
        }
    }
    let trees: Vec<Vec<u32>> = roots.iter().map(|r| procs::pid_tree(*r, rows)).collect();
    let top: Vec<u32> = roots
        .iter()
        .enumerate()
        .filter(|(i, r)| {
            !trees.iter().enumerate().any(|(j, t)| {
                j != *i && t.contains(r) && (j < *i || !trees[*i].contains(&roots[j]))
            })
        })
        .map(|(_, r)| *r)
        .collect();
    let (mut members, mut lost, mut seen) = (Vec::new(), Vec::new(), Vec::new());
    for root in top {
        split(root, &avoid, rows, &mut members, &mut lost, &mut seen);
    }
    (members, lost)
}

/// The include roots of an Own, Game or Discord-track capture of `root`, split like sum
/// members so no K process, mixer or DejaVu (`self_pid`'s tree) is captured with it. A
/// Discord client's own tree is not K for its own Discord track; any other root inside
/// K gives no roots. The flag is true when `root` itself is not captured whole.
pub fn own_capture_roots(root: u32, k: &[Tree], rows: Rows, self_pid: u32) -> (Vec<u32>, bool) {
    let avoid = avoid_set(k, rows, self_pid, Some(root));
    let (mut out, mut lost, mut seen) = (Vec::new(), Vec::new(), Vec::new());
    split(root, &avoid, rows, &mut out, &mut lost, &mut seen);
    let whole = out == [root];
    (out, !whole)
}

/// Whether a process that opened a session mid-segment may join the sum. Refused (None)
/// for pid 0, DejaVu, a pid not in `rows`, a Discord client, a mixer, a key in
/// `k_keys` (`kept_out_keys`) or a pid inside a K tree; a pid whose tree holds one is
/// split; None also when nothing is left. `k_keys` holding `UNLISTED_OFF` refuses
/// every join: `k_keys` does not say which keys have an entry that is not Off, so an
/// app with one waits for the next segment.
pub fn admit_member(
    k: &[Tree],
    k_keys: &[String],
    rows: Rows,
    self_pid: u32,
    pid: u32,
) -> Option<Vec<u32>> {
    if pid == 0 || pid == self_pid || k_keys.iter().any(|x| x == UNLISTED_OFF) {
        return None;
    }
    let pk = row_key(rows, pid)?;
    let off = |x: &str| k_keys.iter().any(|y| key(y).as_deref() == Some(x));
    if pk == apps::SELF_KEY || is_discord_key(&pk) || is_mixer_key(&pk) || off(&pk) {
        return None;
    }
    let mut avoid = avoid_set(k, rows, self_pid, None);
    let mut fresh: Vec<String> = discord_keys();
    fresh.extend(k_keys.iter().filter_map(|x| key(x)));
    for (_, pids) in procs::trees_of(&fresh, rows) {
        push_new(&mut avoid, pids);
    }
    if avoid.contains(&pid) {
        return None;
    }
    let (mut out, mut lost, mut seen) = (Vec::new(), Vec::new(), Vec::new());
    split(pid, &avoid, rows, &mut out, &mut lost, &mut seen);
    (!out.is_empty()).then_some(out)
}

/// Track 1's route for one segment. `app_window_pid` is the captured window's process
/// when `appAudioOnly` is on and a window is captured; `game_key` is the captured
/// game's key; `sum_allowed` is `SUM_ROUTE_VERIFIED` unless the activation cap is hit.
pub fn plan_track_one(
    map: &AppMap,
    c: &Config,
    snap: &Snapshot,
    system: bool,
    app_window_pid: Option<u32>,
    game_key: Option<&str>,
    sum_allowed: bool,
) -> RoutePlan {
    plan_with(
        map,
        c,
        snap,
        system,
        app_window_pid,
        game_key,
        sum_allowed,
        SUM_ROUTE_VERIFIED,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_with(
    map: &AppMap,
    c: &Config,
    snap: &Snapshot,
    system: bool,
    app_window_pid: Option<u32>,
    game_key: Option<&str>,
    sum_allowed: bool,
    verified: bool,
) -> RoutePlan {
    let rows = snap.rows;
    let k = keep_out_with(map, c, snap, game_key, verified);
    let mut plan = RoutePlan {
        track_one: TrackOne::MicOnly,
        k,
        lost_roots: Vec::new(),
        kind: None,
        label: audio_math::choose_route(0, false, false, None).label,
        notes: Vec::new(),
    };
    if !system {
        return plan;
    }
    if rows.is_empty() {
        plan.track_one = TrackOne::FailClosed {
            root: 0,
            held_roots: Vec::new(),
            held: Vec::new(),
        };
        plan.label = "system audio held: the process list could not be read".into();
        return plan;
    }
    if let Some(pid) = app_window_pid.filter(|p| *p != 0) {
        let game = game_key.and_then(key);
        if let Some(wk) = row_key(rows, pid) {
            if is_discord_key(&wk) {
                plan.notes.push(DISCORD_WINDOW_NOTE.into());
                return plan;
            }
            if wk == apps::SELF_KEY
                || apps::route_state(map, c, &wk, game.as_deref() == Some(&wk), verified)
                    == AppState::Off
            {
                plan.notes.push(format!(
                    "audio: the captured window is {wk}, which is off; it stays out of track 1"
                ));
                return plan;
            }
            // The include takes the window's whole tree: one holding a K process is
            // never included (it would rotate every segment if the guard caught it).
            // DejaVu's tree is not checked here (1.5 parity): the include cannot be
            // split, and refusing it would lose the window's audio whenever DejaVu
            // was started from that app; the player's sound is the smaller loss.
            let avoid = avoid_set(&plan.k, rows, 0, None);
            if procs::pid_tree(pid, rows).iter().any(|p| avoid.contains(p)) {
                // With the sum, the window's tree is recorded with the K process split
                // out (the members' split, DejaVu not split out, as above).
                if verified && sum_allowed {
                    let (mut members, mut lost, mut seen) = (Vec::new(), Vec::new(), Vec::new());
                    split(pid, &avoid, rows, &mut members, &mut lost, &mut seen);
                    if !members.is_empty() {
                        plan.label = format!(
                            "captured app {wk} as a sum of {} (pids {}), keeping out {}",
                            members.len(),
                            members
                                .iter()
                                .map(u32::to_string)
                                .collect::<Vec<_>>()
                                .join(", "),
                            keys_of(&top_level(&plan.k).into_iter().cloned().collect::<Vec<_>>())
                                .join(", ")
                        );
                        plan.track_one = TrackOne::Sum { members };
                        plan.lost_roots = lost;
                        plan.kind = Some(RouteKind::Sum);
                        return plan;
                    }
                }
                plan.notes.push(format!(
                    "audio: the captured window's process {wk} runs an app kept out of track 1; track 1 records no system audio"
                ));
                return plan;
            }
        }
        let session = snap
            .sessions
            .iter()
            .find(|s| s.pid == pid && !s.system_sounds)
            .map(|s| s.on_default);
        plan.track_one = TrackOne::AppOnly { pid };
        plan.kind = Some(RouteKind::AppOnly);
        plan.label = audio_math::choose_route(pid, true, true, session).label;
        return plan;
    }
    let top: Vec<Tree> = top_level(&plan.k).into_iter().cloned().collect();
    match top.as_slice() {
        [] => {
            plan.track_one = TrackOne::Endpoint;
            plan.kind = Some(RouteKind::Endpoint);
        }
        [one] if one.root != 0 && !(verified && sum_allowed) => {
            plan.track_one = TrackOne::Exclude { root: one.root };
            plan.kind = Some(RouteKind::Exclude);
            if verified {
                plan.notes.push(SUM_FALLBACK_NOTE.into());
            }
        }
        _ if sum_allowed => {
            let (members, lost) = sum_members(&plan.k, snap);
            plan.label = format!(
                "system mix as a sum of {} app{} (pids {}), keeping out {}",
                members.len(),
                if members.len() == 1 { "" } else { "s" },
                members
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                keys_of(&top).join(", ")
            );
            plan.track_one = TrackOne::Sum { members };
            plan.lost_roots = lost;
            plan.kind = Some(RouteKind::Sum);
            return plan;
        }
        _ => {
            let treeless = top.iter().any(|t| t.root == 0);
            let (root, rest): (u32, Vec<&Tree>) = if treeless {
                (0, top.iter().collect())
            } else {
                (top[0].root, top[1..].iter().collect())
            };
            let held_roots: Vec<u32> = rest.iter().map(|t| t.root).filter(|r| *r != 0).collect();
            let mut held: Vec<String> = Vec::new();
            for t in &rest {
                if !held.contains(&t.key) {
                    held.push(t.key.clone());
                }
            }
            plan.label = if root == 0 {
                format!("system audio held: {} cannot be kept out", held.join(", "))
            } else {
                format!(
                    "{}; held while {} runs",
                    audio_math::choose_route(root, false, true, None).label,
                    held.join(", ")
                )
            };
            plan.kind = (root != 0).then_some(RouteKind::Exclude);
            plan.track_one = TrackOne::FailClosed {
                root,
                held_roots,
                held,
            };
            return plan;
        }
    }
    plan.label = plan
        .track_one
        .single_path(true, None)
        .map(|r| r.label)
        .unwrap_or_default();
    plan
}

fn keys_of(trees: &[Tree]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in trees {
        if !out.contains(&t.key) {
            out.push(t.key.clone());
        }
    }
    out
}

/// Rebuild period for the session snapshot: a burst of session events costs one rebuild
/// at once and at most one more a window later.
pub const REBUILD_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// Coalesces session events into rebuilds. The clock is passed in, so it needs no thread.
#[derive(Debug, Clone, Default)]
pub struct Coalescer {
    last: Option<std::time::Instant>,
    pending: bool,
}

impl Coalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// An event arrived. `Some(t)` is when to rebuild (`now` means at once); `None` means
    /// a rebuild is already scheduled and this event is absorbed by it.
    pub fn on_event(&mut self, now: std::time::Instant) -> Option<std::time::Instant> {
        let due = self.last.map(|l| l + REBUILD_EVERY);
        match due {
            Some(due) if now < due => {
                if self.pending {
                    None
                } else {
                    self.pending = true;
                    Some(due)
                }
            }
            _ => {
                self.last = Some(now);
                self.pending = false;
                Some(now)
            }
        }
    }

    /// A timer fired. True when the scheduled rebuild is due and has not run yet.
    pub fn on_tick(&mut self, now: std::time::Instant) -> bool {
        let Some(last) = self.last else { return false };
        if self.pending && now >= last + REBUILD_EVERY {
            self.pending = false;
            self.last = Some(now);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests;
