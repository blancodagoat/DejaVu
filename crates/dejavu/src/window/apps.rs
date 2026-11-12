//! App audio: what the tray's "App audio" submenu and the Audio page show (stage 4b).
//!
//! Pure: everything here is built from the session watcher's snapshot
//! (`ReplayBuffer::apps_snapshot`), the app map and the config, all read before. Nothing
//! here enumerates sessions or processes, so opening the tray or the page never waits on
//! audio. A pick becomes `Command::AppState`, `Command::AppPinned` or `Command::Discord`,
//! which the shell hands to the buffer; none of them touches `config.json`.

use std::collections::BTreeSet;
use std::sync::Arc;

use dejavu_core::apps::{
    self, AppMap, AppState, DiscordState, Loaded, SELF_KEY, SYSTEM_SOUNDS_KEY,
};
use dejavu_core::config::{self, Config};
use dejavu_core::tracks::{self, AppTrackWant, Track, TrackSet};
use dejavu_win::sessions::AppsSnapshot;

use crate::ui::Command;

/// The tray lists this many apps at most; `More...` opens the Audio page for the rest.
pub const TRAY_APPS: usize = 8;

/// The note on an Own app that gets no track of its own.
pub const NO_SLOT: &str = "No free track: recorded in track 1.";
/// The note on an app set to Own on this visit of the page.
pub const NEXT_SEGMENT: &str = "Its own track starts with the next segment.";
/// The Windows sounds row, while Off is offered.
pub const SOUNDS_OFF_NOTE: &str =
    "Off switches track 1 to the separate route, which leaves Windows sounds out.";
/// The Windows sounds row, while the sum route is not verified.
pub const SOUNDS_MIX_ONLY: &str = "Off is not available yet.";
/// What the page and the tray are built from, read by the host in one go.
#[derive(Debug, Clone)]
pub struct AppsInput {
    pub snapshot: Arc<AppsSnapshot>,
    pub map: AppMap,
    pub loaded: Loaded,
    /// `ReplayBuffer::track_one_status`.
    pub status: Option<String>,
    /// The captured game's key, if one is known.
    pub game: Option<String>,
}

impl Default for AppsInput {
    fn default() -> Self {
        AppsInput {
            snapshot: Arc::new(AppsSnapshot::default()),
            map: AppMap {
                default: AppState::Mix,
                discord: DiscordState::Off,
                apps: Default::default(),
            },
            loaded: Loaded::Missing,
            status: None,
            game: None,
        }
    }
}

/// One app row.
#[derive(Debug, Clone, PartialEq)]
pub struct AppRow {
    pub key: String,
    pub title: String,
    pub state: AppState,
    /// What the picker offers for it, in `Off, Mix, Own` order (`apps::offered`).
    pub offered: Vec<AppState>,
    /// 0..1, the watcher's last peak.
    pub peak: f32,
    /// It has a session now; a remembered app without one is shown greyed.
    pub live: bool,
    pub pinned: bool,
    /// The map holds an entry for it (a pin needs one).
    pub has_entry: bool,
    pub note: String,
}

/// The Audio page's app part.
#[derive(Debug, Clone, PartialEq)]
pub struct AppsPage {
    /// Every app with a session, most active first, then remembered apps.
    pub apps: Vec<AppRow>,
    pub discord: DiscordState,
    /// The Discord clients seen now or remembered, for the per-client expander.
    pub discord_clients: Vec<AppRow>,
    /// The fail-closed line, `""` for none.
    pub status: String,
    /// The broken-file line, `""` for none.
    pub file_note: String,
}

/// The label of a state in every picker.
pub fn state_label(s: AppState) -> &'static str {
    match s {
        AppState::Off => "Off",
        AppState::Mix => "Mix",
        AppState::Own => "Own track",
    }
}

fn is_discord_key(key: &str) -> bool {
    config::DEFAULT_AUDIO_EXCLUDE
        .iter()
        .any(|d| apps::app_key(d).as_deref() == Some(key))
}

/// The broken-file status line for `loaded`, `None` when the file was read or is
/// missing.
pub fn file_note(loaded: &Loaded) -> Option<String> {
    let (what, moved) = match loaded {
        Loaded::Missing | Loaded::Read => return None,
        Loaded::FromBackup { moved_to, .. } => ("the last saved copy", moved_to),
        Loaded::Broken { moved_to, .. } => ("safe defaults", moved_to),
    };
    let kept = match moved {
        Some(p) => format!(
            " The old file was kept as {}.",
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        ),
        None => String::new(),
    };
    Some(format!(
        "App audio settings could not be read; using {what}.{kept}"
    ))
}

fn title_of(input: &AppsInput, key: &str) -> String {
    if let Some(t) = input.snapshot.titles.get(key) {
        return t.clone();
    }
    if let Some(t) = input.map.apps.get(key).and_then(|e| e.title.clone()) {
        return t;
    }
    if key == SYSTEM_SOUNDS_KEY {
        return "Windows sounds".into();
    }
    tracks::app_title(None, key)
}

/// Builds the page. `sum_route` is `audio_route::SUM_ROUTE_VERIFIED`; `own_now` holds
/// the keys the user set to Own on this visit (their note says when the track starts).
pub fn page(
    input: &AppsInput,
    c: &Config,
    sum_route: bool,
    own_now: &BTreeSet<String>,
) -> AppsPage {
    let snap = &input.snapshot;
    let mut live: Vec<String> = Vec::new();
    for s in &snap.sessions {
        let key = if s.system_sounds {
            SYSTEM_SOUNDS_KEY.to_string()
        } else {
            match apps::app_key(&s.key) {
                Some(k) => k,
                None => continue,
            }
        };
        if key != SELF_KEY && !live.contains(&key) {
            live.push(key);
        }
    }
    let row = |key: &str, is_live: bool| -> AppRow {
        let is_game = input.game.as_deref() == Some(key);
        let entry = input.map.apps.get(key);
        AppRow {
            key: key.to_string(),
            title: title_of(input, key),
            state: apps::route_state(&input.map, c, key, is_game, sum_route),
            offered: apps::offered(key, sum_route).to_vec(),
            peak: snap.peaks.get(key).copied().unwrap_or(0.0).clamp(0.0, 1.0),
            live: is_live,
            pinned: entry.is_some_and(|e| e.pinned),
            has_entry: entry.is_some(),
            note: String::new(),
        }
    };
    let mut rows: Vec<AppRow> = live.iter().map(|k| row(k, true)).collect();
    // A stable order, so rows do not move under the pointer while the meters tick:
    // pinned first, then by title. The peak drives the meter only (the tray sorts by it).
    rows.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            .then(a.key.cmp(&b.key))
    });
    let mut remembered: Vec<AppRow> = input
        .map
        .apps
        .keys()
        .filter(|k| !live.contains(k) && k.as_str() != SELF_KEY)
        .map(|k| row(k, false))
        .collect();
    remembered.sort_by_key(|r| r.title.to_lowercase());
    rows.extend(remembered);

    let (discord_clients, mut apps_rows): (Vec<AppRow>, Vec<AppRow>) =
        rows.into_iter().partition(|r| is_discord_key(&r.key));

    // Which Own apps get no slot: the six-track plan for track 1, the mic and the Mix
    // copy (the game and device tracks are planned per segment and can take more).
    let mut base = TrackSet::default();
    base.insert(Track::mix());
    if c.microphone {
        base.insert(Track::mic());
    }
    let wants: Vec<AppTrackWant> = apps_rows
        .iter()
        .chain(&discord_clients)
        .filter(|r| r.live && r.state == AppState::Own)
        .map(|r| AppTrackWant {
            key: r.key.clone(),
            title: r.title.clone(),
            is_discord: is_discord_key(&r.key),
            pinned: r.pinned,
            last_active_ms: (r.peak * 1000.0) as u64,
        })
        .collect();
    let no_slot = tracks::plan_slots(&base, &wants, &[], true).no_slot;
    for r in &mut apps_rows {
        r.note = if r.key == SYSTEM_SOUNDS_KEY {
            if sum_route {
                SOUNDS_OFF_NOTE
            } else {
                SOUNDS_MIX_ONLY
            }
            .to_string()
        } else if no_slot.contains(&r.key) {
            NO_SLOT.to_string()
        } else if r.state == AppState::Own && own_now.contains(&r.key) {
            NEXT_SEGMENT.to_string()
        } else {
            String::new()
        };
    }
    AppsPage {
        apps: apps_rows,
        discord: input.map.discord,
        discord_clients,
        status: input.status.clone().unwrap_or_default(),
        file_note: file_note(&input.loaded).unwrap_or_default(),
    }
}

/// The command a pick of `to` on `key` stands for. A Discord client's pick is its own
/// override; `None` for a state the key is not offered.
pub fn state_command(key: &str, to: AppState, sum_route: bool) -> Option<Command> {
    let key = apps::app_key(key)?;
    apps::offered(&key, sum_route)
        .contains(&to)
        .then_some(Command::AppState(key, to))
}

/// The commands a pin click stands for: an app with no entry gets its current state
/// stored first, since a pin needs an entry (`apps::set_pinned`).
pub fn pin_commands(r: &AppRow) -> Vec<Command> {
    let mut out = Vec::new();
    if !r.has_entry {
        out.push(Command::AppState(r.key.clone(), r.state));
    }
    out.push(Command::AppPinned(r.key.clone(), !r.pinned));
    out
}

/// "Add app by name": an entry at the app's current state (an `audioExclude` name stays
/// Off), so it shows in the list and can be set before it plays. `None` for a blank name.
pub fn add_command(name: &str, input: &AppsInput, c: &Config, sum_route: bool) -> Option<Command> {
    let key = apps::app_key(name)?;
    let is_game = input.game.as_deref() == Some(key.as_str());
    let state = apps::route_state(&input.map, c, &key, is_game, sum_route);
    Some(Command::AppState(key, state))
}

/// One app in the tray's submenu.
#[derive(Debug, Clone, PartialEq)]
pub struct TrayApp {
    pub label: String,
    /// `(command, label, checked)` per offered state.
    pub choices: Vec<(Command, String, bool)>,
    /// A dim line under the choices, `None` for none.
    pub note: Option<String>,
}

/// The tray's "App audio" submenu: up to `TRAY_APPS` apps playing now, most active first,
/// then the one Discord control.
pub fn tray_apps(p: &AppsPage, sum_route: bool) -> Vec<TrayApp> {
    let mut live: Vec<&AppRow> = p.apps.iter().filter(|r| r.live).collect();
    live.sort_by(|a, b| b.peak.total_cmp(&a.peak)); // stable: ties keep the page order
    let mut out: Vec<TrayApp> = live
        .into_iter()
        .take(TRAY_APPS)
        .map(|r| TrayApp {
            label: r.title.clone(),
            choices: r
                .offered
                .iter()
                .filter_map(|&s| {
                    state_command(&r.key, s, sum_route)
                        .map(|cmd| (cmd, state_label(s).to_string(), s == r.state))
                })
                .collect(),
            note: (r.note == NO_SLOT).then(|| NO_SLOT.to_string()),
        })
        .collect();
    out.push(TrayApp {
        label: "Discord".into(),
        choices: [DiscordState::Off, DiscordState::Own]
            .into_iter()
            .map(|d| {
                let label = match d {
                    DiscordState::Off => "Off",
                    DiscordState::Own => "Own track",
                };
                (Command::Discord(d), label.to_string(), p.discord == d)
            })
            .collect(),
        note: None,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_core::apps::AppEntry;
    use dejavu_core::audio_route::SessionRow;
    use std::path::PathBuf;

    fn cfg() -> Config {
        Config::defaults(PathBuf::from(r"C:\V"))
    }

    fn session(key: &str) -> SessionRow {
        SessionRow {
            pid: 10,
            key: key.into(),
            active: true,
            system_sounds: key == SYSTEM_SOUNDS_KEY,
            multi_process: false,
            device: "{d}".into(),
            on_default: true,
        }
    }

    /// A fake snapshot: what the watcher would hold, built by hand.
    pub(crate) fn fake_input(keys: &[(&str, f32)]) -> AppsInput {
        let mut snap = AppsSnapshot::default();
        for (k, peak) in keys {
            snap.sessions.push(session(k));
            snap.peaks.insert(k.to_string(), *peak);
            let title = match *k {
                SYSTEM_SOUNDS_KEY => "Windows sounds".to_string(),
                "spotify" => "Spotify".to_string(),
                "chrome" => "Google Chrome".to_string(),
                "discord" => "Discord".to_string(),
                k => k.to_string(),
            };
            snap.titles.insert(k.to_string(), title);
        }
        AppsInput {
            snapshot: Arc::new(snap),
            ..AppsInput::default()
        }
    }

    #[test]
    fn app_state_offers_only_allowed_states() {
        use AppState::*;
        let input = fake_input(&[
            ("discord", 0.5),
            ("dejavu", 0.9),
            (SYSTEM_SOUNDS_KEY, 0.1),
            ("spotify", 0.4),
        ]);
        let c = cfg();
        let p = page(&input, &c, false, &BTreeSet::new());
        assert!(p.apps.iter().all(|r| r.key != SELF_KEY), "DejaVu is absent");
        let sounds = p.apps.iter().find(|r| r.key == SYSTEM_SOUNDS_KEY).unwrap();
        assert_eq!(sounds.offered, [Mix], "Mix only while unverified");
        assert_eq!(sounds.note, SOUNDS_MIX_ONLY);
        let spotify = p.apps.iter().find(|r| r.key == "spotify").unwrap();
        assert_eq!(spotify.offered, [Off, Mix, Own]);
        assert_eq!(p.discord_clients.len(), 1);
        assert_eq!(p.discord_clients[0].offered, [Off, Own]);
        assert_eq!(p.discord_clients[0].state, Off, "off by default");
        assert!(p.apps.iter().all(|r| r.key != "discord"));
        // Verified: Windows sounds gain Off and say what it does.
        let p = page(&input, &c, true, &BTreeSet::new());
        let sounds = p.apps.iter().find(|r| r.key == SYSTEM_SOUNDS_KEY).unwrap();
        assert_eq!(sounds.offered, [Mix, Off]);
        assert_eq!(sounds.note, SOUNDS_OFF_NOTE);
        // The commands follow the offers.
        assert_eq!(state_command("Discord.exe", Mix, true), None);
        assert_eq!(
            state_command("Discord.exe", Own, true),
            Some(Command::AppState("discord".into(), Own))
        );
        assert_eq!(state_command(SYSTEM_SOUNDS_KEY, Off, false), None);
        assert_eq!(state_command("dejavu", Mix, true), None);
        // The tray offers the same states, and Discord Off and Own only.
        let tray = tray_apps(&page(&input, &c, false, &BTreeSet::new()), false);
        let sounds = tray.iter().find(|t| t.label == "Windows sounds").unwrap();
        assert_eq!(sounds.choices.len(), 1);
        let discord = tray.last().unwrap();
        assert_eq!(discord.label, "Discord");
        assert_eq!(
            discord
                .choices
                .iter()
                .map(|(c, _, on)| (c.clone(), *on))
                .collect::<Vec<_>>(),
            [
                (Command::Discord(DiscordState::Off), true),
                (Command::Discord(DiscordState::Own), false)
            ]
        );
    }

    #[test]
    fn tray_menu_reads_the_snapshot_only() {
        // Nine apps playing in the fake snapshot; the tray takes the eight loudest, in
        // order, and nothing else (no enumeration: the builder only sees the snapshot).
        let keys: Vec<(String, f32)> = (0..9)
            .map(|i| (format!("app{i}"), i as f32 / 10.0))
            .collect();
        let refs: Vec<(&str, f32)> = keys.iter().map(|(k, p)| (k.as_str(), *p)).collect();
        let mut input = fake_input(&refs);
        // A remembered app with no session is not in the tray.
        input.map.apps.insert(
            "gone".into(),
            AppEntry {
                state: AppState::Off,
                pinned: false,
                title: Some("Gone".into()),
            },
        );
        let p = page(&input, &cfg(), true, &BTreeSet::new());
        let tray = tray_apps(&p, true);
        let labels: Vec<&str> = tray.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "app8", "app7", "app6", "app5", "app4", "app3", "app2", "app1", "Discord"
            ]
        );
        // The page still lists every app, then the remembered one, greyed.
        assert_eq!(p.apps.len(), 10);
        assert!(!p.apps.last().unwrap().live);
        assert_eq!(p.apps.last().unwrap().title, "Gone");
        // An empty snapshot (before the watcher's first) gives Discord alone.
        let empty = tray_apps(
            &page(&AppsInput::default(), &cfg(), true, &BTreeSet::new()),
            true,
        );
        assert_eq!(empty.len(), 1);
    }

    #[test]
    fn own_apps_past_the_slots_say_no_slot() {
        let keys: Vec<(String, f32)> = (0..7)
            .map(|i| (format!("own{i}"), 0.1 + i as f32 / 10.0))
            .collect();
        let refs: Vec<(&str, f32)> = keys.iter().map(|(k, p)| (k.as_str(), *p)).collect();
        let mut input = fake_input(&refs);
        for (k, _) in &keys {
            input.map.apps.insert(
                k.clone(),
                AppEntry {
                    state: AppState::Own,
                    pinned: false,
                    title: None,
                },
            );
        }
        let own_now: BTreeSet<String> = ["own6".to_string()].into();
        let p = page(&input, &cfg(), true, &own_now);
        let notes: Vec<&str> = p.apps.iter().map(|r| r.note.as_str()).collect();
        // Mix and the Mix copy leave four slots; the three quietest get none.
        assert_eq!(
            notes.iter().filter(|n| **n == NO_SLOT).count(),
            3,
            "{notes:?}"
        );
        let own6 = p.apps.iter().find(|r| r.key == "own6").unwrap();
        assert_eq!(own6.note, NEXT_SEGMENT);
        let tray = tray_apps(&p, true);
        assert_eq!(tray.iter().filter(|t| t.note.is_some()).count(), 3);
    }

    #[test]
    fn broken_file_note_names_the_copy() {
        assert_eq!(file_note(&Loaded::Read), None);
        assert_eq!(file_note(&Loaded::Missing), None);
        assert_eq!(
            file_note(&Loaded::FromBackup {
                moved_to: Some(PathBuf::from(r"C:\A\apps.json.broken-20261112_101010")),
                reason: "x".into()
            })
            .unwrap(),
            "App audio settings could not be read; using the last saved copy. The old file was kept as apps.json.broken-20261112_101010."
        );
        assert_eq!(
            file_note(&Loaded::Broken {
                moved_to: None,
                reason: "x".into()
            })
            .unwrap(),
            "App audio settings could not be read; using safe defaults."
        );
    }

    #[test]
    fn add_and_pin_keep_the_current_state() {
        let mut c = cfg();
        c.audio_exclude.push("Spotify.exe".into());
        let input = fake_input(&[("chrome", 0.2)]);
        assert_eq!(
            add_command("  Spotify.EXE ", &input, &c, true),
            Some(Command::AppState("spotify".into(), AppState::Off)),
            "an audioExclude name stays Off"
        );
        assert_eq!(add_command("   ", &input, &c, true), None);
        let p = page(&input, &c, true, &BTreeSet::new());
        let chrome = &p.apps[0];
        assert_eq!(
            pin_commands(chrome),
            [
                Command::AppState("chrome".into(), AppState::Mix),
                Command::AppPinned("chrome".into(), true)
            ]
        );
    }

    #[test]
    fn page_order_is_stable_when_peaks_swap() {
        let c = cfg();
        let keys = |input: &AppsInput| -> Vec<String> {
            page(input, &c, false, &BTreeSet::new())
                .apps
                .iter()
                .map(|r| r.key.clone())
                .collect()
        };
        let a = fake_input(&[("spotify", 0.9), ("chrome", 0.1)]);
        let b = fake_input(&[("spotify", 0.1), ("chrome", 0.9)]);
        assert_eq!(keys(&a), keys(&b), "swapped peaks keep the row order");
        let tray = |i: &AppsInput| -> Vec<String> {
            tray_apps(&page(i, &c, false, &BTreeSet::new()), false)
                .iter()
                .map(|t| t.label.clone())
                .collect()
        };
        assert_eq!(tray(&a)[0], "Spotify");
        assert_eq!(tray(&b)[0], "Google Chrome", "the tray stays loudest first");
    }
}
