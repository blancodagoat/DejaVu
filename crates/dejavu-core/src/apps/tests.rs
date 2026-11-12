use super::*;
use std::path::PathBuf;

/// A 1.4 `config.json` as 1.4 writes it.
const CONFIG_14: &str = r#"{"bufferMinutes":5,"quality":"High","fps":60,"saveHotkey":"Alt\u002BF10","saveRoot":"C:\\V","showIndicator":true,"indicatorStyle":"dot","systemAudio":true,"microphone":false,"clipCapGB":10,"captureTarget":"auto","captureBackend":"wgc","audioExclude":["Discord"],"appAudioOnly":true,"saveSound":true,"updateNotify":false}"#;

/// A 1.5 `config.json`: indented, with `extraAudioDevices` and a custom exclude.
const CONFIG_15: &str = "{\r\n  \"bufferMinutes\": 5,\r\n  \"quality\": \"High\",\r\n  \"fps\": 60,\r\n  \"saveHotkey\": \"Alt+F10\",\r\n  \"saveRoot\": \"C:\\\\V\",\r\n  \"showIndicator\": true,\r\n  \"indicatorStyle\": \"dot\",\r\n  \"systemAudio\": true,\r\n  \"microphone\": false,\r\n  \"clipCapGB\": 10,\r\n  \"captureTarget\": \"auto\",\r\n  \"captureBackend\": \"wgc\",\r\n  \"audioExclude\": [\r\n    \"Discord\",\r\n    \"Spotify\"\r\n  ],\r\n  \"appAudioOnly\": true,\r\n  \"saveSound\": true,\r\n  \"updateNotify\": false,\r\n  \"extraAudioDevices\": []\r\n}";

const DISCORD_KEYS: [&str; 4] = ["discord", "discordcanary", "discordptb", "vesktop"];

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-apps-{}-{test}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn cfg(exclude: &[&str], discord_track: bool) -> Config {
    let mut c = Config::defaults(PathBuf::from("C:\\V"));
    c.audio_exclude = exclude.iter().map(|s| s.to_string()).collect();
    c.discord_track = discord_track;
    c
}

fn parse_config(json: &str) -> Config {
    config::parse(json, &|s: &str| s.to_string(), Path::new("C:\\V")).0
}

fn sample() -> AppMap {
    let mut m = initial(&cfg(&[], false));
    assert!(set_state(&mut m, "Spotify.exe", AppState::Own, false));
    assert!(set_state(&mut m, "chrome", AppState::Off, false));
    set_pinned(&mut m, "spotify", true);
    m.apps.get_mut("spotify").unwrap().title = Some("Spotify \"Music\"".into());
    m
}

fn files(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn broken_files(d: &Path) -> Vec<String> {
    files(d)
        .into_iter()
        .filter(|n| n.starts_with(BROKEN_PREFIX))
        .collect()
}

#[test]
fn app_key_lowercases_and_strips_exe() {
    assert_eq!(app_key("Spotify.exe").as_deref(), Some("spotify"));
    assert_eq!(app_key("  Discord.EXE ").as_deref(), Some("discord"));
    assert_eq!(app_key("DiscordPTB").as_deref(), Some("discordptb"));
    assert_eq!(app_key("my app.exe").as_deref(), Some("my app"));
    assert_eq!(app_key("exe").as_deref(), Some("exe"));
    assert_eq!(app_key(".exe"), None);
    assert_eq!(app_key("   "), None);
    assert_eq!(app_key(""), None);
    assert_eq!(
        app_key(SYSTEM_SOUNDS_KEY).as_deref(),
        Some(SYSTEM_SOUNDS_KEY)
    );
    // Both sides of a comparison give one key.
    assert_eq!(app_key("SPOTIFY"), app_key("spotify.exe"));
}

#[test]
fn missing_file_derives_from_config() {
    let d = dir("missing");
    let c = cfg(&["Discord", "Spotify"], false);
    let (m, how) = load(&d, &c);
    assert_eq!(how, Loaded::Missing);
    assert_eq!(m, initial(&c));
    assert_eq!(state_of(&m, &c, "Spotify.exe", false), AppState::Off);
    assert_eq!(state_of(&m, &c, "spotify", false), AppState::Off);
    for k in DISCORD_KEYS {
        assert_eq!(state_of(&m, &c, k, false), AppState::Off, "{k}");
    }
    assert_eq!(state_of(&m, &c, "chrome", false), AppState::Mix);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn audio_exclude_added_later_is_off() {
    let d = dir("later");
    let c = cfg(&["Discord"], false);
    save(&sample(), &d, true).unwrap();
    let (m, how) = load(&d, &c);
    assert_eq!(how, Loaded::Read);
    assert!(!m.apps.contains_key("obs64"));
    assert_eq!(state_of(&m, &c, "obs64", false), AppState::Mix);
    // 1.x adds a name to audioExclude after 2.0 wrote apps.json.
    let c = cfg(&["Discord", "OBS64.exe"], false);
    assert_eq!(state_of(&m, &c, "obs64", false), AppState::Off);
    assert_eq!(
        state_of(&m, &c, "obs64", true),
        AppState::Off,
        "even as the game"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn discord_track_migration_gives_own() {
    // 1.x with "Keep Discord out" off wrote an empty exclude list: Discord was in clips.
    let c = parse_config(&CONFIG_14.replace(r#"["Discord"]"#, "[]"));
    assert!(c.discord_track);
    let m = initial(&c);
    assert_eq!(m.discord, DiscordState::Own);
    for k in DISCORD_KEYS {
        assert_eq!(state_of(&m, &c, k, false), AppState::Own, "{k}");
    }
    // The 1.4 default kept it out.
    let c = parse_config(CONFIG_14);
    assert_eq!(initial(&c).discord, DiscordState::Off);
}

#[test]
fn discord_is_never_mix() {
    let mut m = initial(&cfg(&[], true));
    for k in DISCORD_KEYS.iter().chain(&["Discord.exe", "DISCORDPTB"]) {
        assert!(!set_state(&mut m, k, AppState::Mix, false), "{k}");
        assert!(!set_state(&mut m, k, AppState::Mix, true), "{k}");
    }
    assert!(m.apps.is_empty());
    assert_eq!(offered("Discord", true), &[AppState::Off, AppState::Own]);
    let base = r#"{"version":1,"default":"mix","discord":"off","apps":{}}"#;
    assert!(parse(base).is_ok());
    assert!(parse(&base.replace(r#""discord":"off""#, r#""discord":"mix""#)).is_err());
    assert!(
        parse(&base.replace(r#""apps":{}"#, r#""apps":{"discordptb":{"state":"mix"}}"#)).is_err()
    );
    assert!(parse(&base.replace(r#""apps":{}"#, r#""apps":{"vesktop":{"state":"own"}}"#)).is_ok());
    // Even with a Mix default, Discord stays Off or Own.
    let m = parse(&base.replace(r#""default":"mix""#, r#""default":"own""#)).unwrap();
    let c = cfg(&[], false);
    assert_eq!(state_of(&m, &c, "discord", false), AppState::Off);
    let m = initial(&c);
    assert_eq!(
        state_of(&m, &c, "discord", true),
        AppState::Off,
        "even as the game"
    );
}

#[test]
fn self_is_fixed_off() {
    let c = cfg(&[], false);
    let mut m = initial(&c);
    m.default = AppState::Own;
    assert_eq!(offered(SELF_KEY, true), &[AppState::Off]);
    assert!(!set_state(&mut m, "DejaVu.exe", AppState::Mix, true));
    assert!(!set_state(&mut m, "dejavu", AppState::Own, true));
    assert!(set_state(&mut m, "dejavu", AppState::Off, true));
    assert!(m.apps.is_empty());
    assert_eq!(state_of(&m, &c, "DejaVu.exe", false), AppState::Off);
    assert_eq!(state_of(&m, &c, "dejavu", true), AppState::Off);
    let base = r#"{"version":1,"default":"mix","discord":"off","apps":{"dejavu":{"state":"off"}}}"#;
    assert!(parse(base).is_err());
}

#[test]
fn windows_sounds_off_needs_sum_route() {
    let c = cfg(&[], false);
    let mut m = initial(&c);
    assert_eq!(offered(SYSTEM_SOUNDS_KEY, false), &[AppState::Mix]);
    assert!(!set_state(&mut m, SYSTEM_SOUNDS_KEY, AppState::Off, false));
    assert!(!set_state(&mut m, SYSTEM_SOUNDS_KEY, AppState::Own, false));
    assert!(m.apps.is_empty());
    assert_eq!(
        offered(SYSTEM_SOUNDS_KEY, true),
        &[AppState::Mix, AppState::Off]
    );
    assert!(!set_state(&mut m, SYSTEM_SOUNDS_KEY, AppState::Own, true));
    assert!(set_state(&mut m, SYSTEM_SOUNDS_KEY, AppState::Off, true));
    assert_eq!(state_of(&m, &c, SYSTEM_SOUNDS_KEY, false), AppState::Off);
    // Without an entry they are Mix, whatever the default.
    let mut m = initial(&c);
    m.default = AppState::Own;
    assert_eq!(state_of(&m, &c, SYSTEM_SOUNDS_KEY, false), AppState::Mix);
    m.default = AppState::Off;
    assert_eq!(state_of(&m, &c, SYSTEM_SOUNDS_KEY, false), AppState::Mix);
    let base = r##"{"version":1,"default":"mix","discord":"off","apps":{"#windows-sounds":{"state":"own"}}}"##;
    assert!(parse(base).is_err());
    assert!(parse(&base.replace("own", "off")).is_ok());
    assert_eq!(
        offered("chrome", false),
        &[AppState::Off, AppState::Mix, AppState::Own]
    );
}

#[test]
fn new_app_defaults_mix() {
    let c = cfg(&["Discord"], false);
    let m = initial(&c);
    assert_eq!(m.default, AppState::Mix);
    assert_eq!(state_of(&m, &c, "chrome.exe", false), AppState::Mix);
    assert_eq!(state_of(&m, &c, "spotify", false), AppState::Mix);
}

#[test]
fn captured_game_defaults_own() {
    let c = cfg(&[], false);
    let mut m = initial(&c);
    assert_eq!(state_of(&m, &c, "Game.exe", true), AppState::Own);
    assert!(set_state(&mut m, "game", AppState::Off, false));
    assert_eq!(
        state_of(&m, &c, "game", true),
        AppState::Off,
        "the user's choice wins"
    );
    assert!(set_state(&mut m, "game", AppState::Mix, false));
    assert_eq!(state_of(&m, &c, "game", true), AppState::Mix);
}

#[test]
fn entry_beats_audio_exclude() {
    let c = cfg(&["Discord", "Spotify"], false);
    let mut m = initial(&c);
    assert_eq!(state_of(&m, &c, "spotify", false), AppState::Off);
    assert!(set_state(&mut m, "Spotify", AppState::Mix, false));
    assert_eq!(state_of(&m, &c, "spotify", false), AppState::Mix);
    assert!(set_state(&mut m, "Spotify", AppState::Own, false));
    assert_eq!(state_of(&m, &c, "spotify.exe", false), AppState::Own);
    // audioExclude never makes Discord Own or Mix: its own rule applies.
    let c = cfg(&[], true);
    assert_eq!(state_of(&initial(&c), &c, "discord", false), AppState::Own);
}

#[test]
fn strict_parse_rejects_unknown_state_key_and_version() {
    let good = r#"{"version":1,"default":"mix","discord":"own","apps":{"spotify":{"state":"own","pinned":true,"title":"Spotify"},"chrome":{"state":"off"}}}"#;
    let m = parse(good).unwrap();
    assert_eq!(m.discord, DiscordState::Own);
    assert_eq!(
        m.apps["spotify"],
        AppEntry {
            state: AppState::Own,
            pinned: true,
            title: Some("Spotify".into())
        }
    );
    assert_eq!(
        m.apps["chrome"],
        AppEntry {
            state: AppState::Off,
            pinned: false,
            title: None
        }
    );
    assert!(
        parse(&format!("\u{feff}{good}")).is_ok(),
        "a BOM is allowed"
    );
    let bad = [
        good.replace(r#""state":"own","pinned""#, r#""state":"loud","pinned""#),
        good.replace(r#""version":1"#, r#""version":2"#),
        good.replace(r#""version":1"#, r#""version":"1""#),
        good.replace(r#""version":1,"#, ""),
        good.replace(r#""default":"mix""#, r#""default":"MIX""#),
        good.replace(r#""default":"mix","#, ""),
        good.replace(r#""discord":"own","#, ""),
        good.replace(r#""version":1"#, r#""version":1,"extra":0"#),
        good.replace(r#""pinned":true"#, r#""pinned":"yes""#),
        good.replace(r#""title":"Spotify""#, r#""title":5"#),
        good.replace(
            r#""chrome":{"state":"off"}"#,
            r#""chrome":{"state":"off","loud":1}"#,
        ),
        good.replace(r#""chrome":{"state":"off"}"#, r#""chrome":{}"#),
        good.replace(r#""chrome":{"state":"off"}"#, r#""chrome":"off""#),
        good.replace(r#""chrome":"#, r#""Chrome":"#),
        good.replace(r#""chrome":"#, r#""chrome.exe":"#),
        good.replace(r#""chrome":"#, r#""":"#),
        good.replace(r#""apps":{"#, r#""apps":[{"#)
            .replace("}}}", "}]}"),
        "[]".to_string(),
        "".to_string(),
        good[..good.len() - 1].to_string(),
    ];
    for b in &bad {
        assert!(parse(b).is_err(), "{b}");
    }
}

#[test]
fn broken_file_is_renamed_aside_and_safe() {
    let d = dir("broken");
    // discordTrack on in config and a Discord override in the (lost) file: still Off.
    let c = cfg(&["Discord"], true);
    fs::write(
        d.join(APPS_FILE),
        b"{\"version\":1,\"discord\":\"own\" garbage",
    )
    .unwrap();
    let mut lines = Vec::new();
    let (m, how) = load_logged(&d, &c, &mut |l| lines.push(l.to_string()));
    let Loaded::Broken { moved_to, reason } = &how else {
        panic!("{how:?}");
    };
    let moved = moved_to.as_ref().expect("renamed");
    assert!(moved.exists());
    assert_eq!(
        fs::read(moved).unwrap(),
        b"{\"version\":1,\"discord\":\"own\" garbage"
    );
    assert!(!d.join(APPS_FILE).exists(), "never reset in place");
    assert_eq!(broken_files(&d).len(), 1);
    let name = moved.file_name().unwrap().to_string_lossy().into_owned();
    let stamp = name.strip_prefix(BROKEN_PREFIX).unwrap();
    assert!(
        chrono::NaiveDateTime::parse_from_str(stamp, BROKEN_STAMP).is_ok(),
        "{name}"
    );
    assert_eq!(
        lines[0],
        format!("apps: apps.json could not be read ({reason}); kept as {name}")
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("could not be read"))
            .count(),
        1,
        "logged once"
    );
    assert_eq!(m.discord, DiscordState::Off);
    assert!(m.apps.is_empty());
    for k in DISCORD_KEYS {
        assert_eq!(state_of(&m, &c, k, false), AppState::Off, "{k}");
        assert_eq!(state_of(&m, &c, k, true), AppState::Off, "{k}");
    }
    // A second broken file in the same second gets its own name.
    fs::write(d.join(APPS_FILE), b"also broken").unwrap();
    let (_, how) = load_logged(&d, &c, &mut |_| {});
    assert!(matches!(
        how,
        Loaded::Broken {
            moved_to: Some(_),
            ..
        }
    ));
    assert_eq!(broken_files(&d).len(), 2);
    // The next start without a save points at the newest of them.
    let Loaded::Broken {
        moved_to: newest, ..
    } = load_logged(&d, &c, &mut |_| {}).1
    else {
        panic!("not broken");
    };
    let Loaded::Broken {
        moved_to: second, ..
    } = how
    else {
        unreachable!()
    };
    assert_eq!(newest, second);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn broken_file_keeps_audio_exclude_names_off() {
    let d = dir("broken-exclude");
    let c = cfg(&["Discord", "Spotify.exe", "obs64"], false);
    fs::write(d.join(APPS_FILE), b"not json").unwrap();
    let (m, how) = load_logged(&d, &c, &mut |_| {});
    assert!(matches!(how, Loaded::Broken { .. }));
    assert_eq!(state_of(&m, &c, "spotify", false), AppState::Off);
    assert_eq!(state_of(&m, &c, "OBS64.exe", true), AppState::Off);
    assert_eq!(state_of(&m, &c, "chrome", false), AppState::Mix);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn broken_file_falls_back_to_backup() {
    let d = dir("backup");
    let c = cfg(&[], false);
    let first = sample();
    save(&first, &d, true).unwrap();
    assert!(
        !d.join(APPS_BACKUP).exists(),
        "nothing to back up on the first save"
    );
    let mut second = first.clone();
    set_discord(&mut second, DiscordState::Own);
    assert!(set_state(&mut second, "chrome", AppState::Mix, false));
    save(&second, &d, true).unwrap();
    assert_eq!(read_map(&d.join(APPS_BACKUP)), Some(first.clone()));
    assert_eq!(read_map(&d.join(APPS_FILE)), Some(second));
    fs::write(d.join(APPS_FILE), b"\x00\x01garbage").unwrap();
    let (m, how) = load_logged(&d, &c, &mut |_| {});
    assert!(
        matches!(
            how,
            Loaded::FromBackup {
                moved_to: Some(_),
                ..
            }
        ),
        "{how:?}"
    );
    assert_eq!(m, first);
    assert_eq!(broken_files(&d).len(), 1);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn broken_file_stays_safe_on_the_next_start() {
    let d = dir("next-start");
    let c = cfg(&[], true);
    let good = sample();
    save(&good, &d, true).unwrap();
    save(&good, &d, true).unwrap();
    let bak = fs::read(d.join(APPS_BACKUP)).unwrap();
    // Both the main file and the backup break: Broken.
    fs::write(d.join(APPS_FILE), b"broken").unwrap();
    fs::write(d.join(APPS_BACKUP), b"broken too").unwrap();
    let (m, how) = load_logged(&d, &c, &mut |_| {});
    assert!(matches!(how, Loaded::Broken { .. }));
    assert_eq!(
        fs::read(d.join(APPS_BACKUP)).unwrap(),
        b"broken too",
        "left alone"
    );
    assert_eq!(m.discord, DiscordState::Off);
    // The backup read failed only for that start (a sharing violation, say); its good
    // bytes are back. The caller saves the fallback map without a backup, twice: the
    // second save would otherwise copy the fallback over the last good backup.
    fs::write(d.join(APPS_BACKUP), &bak).unwrap();
    let mut fallback = m.clone();
    assert!(set_state(&mut fallback, "chrome", AppState::Own, false));
    save(&fallback, &d, false).unwrap();
    assert_eq!(
        fs::read(d.join(APPS_BACKUP)).unwrap(),
        bak,
        "backup unchanged"
    );
    // A second save without a backup still leaves it.
    save(&fallback, &d, false).unwrap();
    assert_eq!(
        fs::read(d.join(APPS_BACKUP)).unwrap(),
        bak,
        "backup unchanged"
    );
    // The main file breaks again later: the last good backup is still read.
    fs::write(d.join(APPS_FILE), b"{").unwrap();
    let (m3, how) = load_logged(&d, &c, &mut |_| {});
    assert!(matches!(how, Loaded::FromBackup { .. }), "{how:?}");
    assert_eq!(m3, good);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn missing_file_is_not_written_by_load() {
    let d = dir("no-write");
    let c = cfg(&["Discord", "Spotify"], true);
    let (_, how) = load(&d, &c);
    assert_eq!(how, Loaded::Missing);
    let (_, how) = load(&d, &c);
    assert_eq!(how, Loaded::Missing);
    assert!(files(&d).is_empty(), "{:?}", files(&d));
    // A directory that does not exist is not made either.
    let gone = d.join("nope");
    let _ = load(&gone, &c);
    assert!(!gone.exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn save_is_atomic_and_round_trips() {
    let d = dir("round-trip");
    let m = sample();
    assert_eq!(parse(&to_json(&m)).unwrap(), m);
    let empty = initial(&cfg(&[], true));
    assert_eq!(parse(&to_json(&empty)).unwrap(), empty);
    let mut odd = sample();
    odd.apps.insert(
        "my app".into(),
        AppEntry {
            state: AppState::Mix,
            pinned: false,
            title: Some("Line\r\nbreak \\ \u{e9}\u{1f600}".into()),
        },
    );
    odd.apps.insert(
        SYSTEM_SOUNDS_KEY.into(),
        AppEntry {
            state: AppState::Off,
            pinned: false,
            title: None,
        },
    );
    assert_eq!(parse(&to_json(&odd)).unwrap(), odd);
    save(&odd, &d, true).unwrap();
    save(&m, &d, true).unwrap();
    assert_eq!(files(&d), [APPS_FILE, APPS_BACKUP], "no .tmp left");
    let (back, how) = load(&d, &cfg(&[], false));
    assert_eq!(how, Loaded::Read);
    assert_eq!(back, m);
    assert_eq!(read_map(&d.join(APPS_BACKUP)), Some(odd));
    // save makes the directory.
    let sub = d.join("sub");
    save(&m, &sub, true).unwrap();
    assert_eq!(files(&sub), [APPS_FILE]);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn save_never_backs_up_a_broken_main() {
    let d = dir("no-bad-backup");
    let m = sample();
    save(&m, &d, true).unwrap();
    save(&m, &d, true).unwrap();
    let bak = fs::read(d.join(APPS_BACKUP)).unwrap();
    fs::write(d.join(APPS_FILE), b"half a fi").unwrap();
    save(&m, &d, true).unwrap();
    assert_eq!(fs::read(d.join(APPS_BACKUP)).unwrap(), bak);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn config_json_stays_byte_identical() {
    for (name, text) in [("14", CONFIG_14), ("15", CONFIG_15)] {
        let d = dir(&format!("config-{name}"));
        let path = d.join("config.json");
        fs::write(&path, text).unwrap();
        let c = parse_config(text);
        let (mut m, how) = load(&d, &c);
        assert_eq!(how, Loaded::Missing);
        assert!(set_state(&mut m, "spotify", AppState::Own, false));
        set_discord(&mut m, DiscordState::Own);
        set_pinned(&mut m, "spotify", true);
        save(&m, &d, true).unwrap();
        let (m2, _) = load(&d, &c);
        save(&m2, &d, true).unwrap();
        fs::write(d.join(APPS_FILE), b"broken").unwrap();
        let (m3, _) = load_logged(&d, &c, &mut |_| {});
        save(&m3, &d, false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), text.as_bytes(), "config {name}");
        // Only the apps files were touched.
        for f in files(&d) {
            assert!(
                f == "config.json"
                    || f == APPS_FILE
                    || f == APPS_BACKUP
                    || f.starts_with(BROKEN_PREFIX),
                "{f}"
            );
        }
        let _ = fs::remove_dir_all(&d);
    }
}

#[test]
fn set_discord_clears_client_overrides() {
    let c = cfg(&[], false);
    let mut m = initial(&c);
    assert!(set_state(&mut m, "DiscordPTB", AppState::Own, false));
    assert!(set_state(&mut m, "vesktop", AppState::Off, false));
    assert!(set_state(&mut m, "spotify", AppState::Own, false));
    assert_eq!(state_of(&m, &c, "discordptb", false), AppState::Own);
    assert_eq!(state_of(&m, &c, "discord", false), AppState::Off);
    set_discord(&mut m, DiscordState::Own);
    assert_eq!(m.discord, DiscordState::Own);
    assert_eq!(m.apps.keys().collect::<Vec<_>>(), ["spotify"]);
    for k in DISCORD_KEYS {
        assert_eq!(state_of(&m, &c, k, false), AppState::Own, "{k}");
    }
    set_discord(&mut m, DiscordState::Off);
    for k in DISCORD_KEYS {
        assert_eq!(state_of(&m, &c, k, false), AppState::Off, "{k}");
    }
}

#[test]
fn set_pinned_keeps_the_state() {
    let c = cfg(&["Spotify"], false);
    let mut m = initial(&c);
    // No entry: pinning would have to invent a state that hides the audioExclude Off.
    set_pinned(&mut m, "spotify", true);
    assert!(m.apps.is_empty());
    assert_eq!(state_of(&m, &c, "spotify", false), AppState::Off);
    assert!(set_state(&mut m, "chrome", AppState::Own, false));
    set_pinned(&mut m, "Chrome.exe", true);
    assert!(m.apps["chrome"].pinned);
    assert_eq!(m.apps["chrome"].state, AppState::Own);
    assert!(set_state(&mut m, "chrome", AppState::Mix, false));
    assert!(m.apps["chrome"].pinned, "a state change keeps the pin");
    set_pinned(&mut m, "chrome", false);
    assert!(!m.apps["chrome"].pinned);
}

#[test]
fn backup_survives_a_start_without_a_save() {
    let d = dir("no-save");
    let c = cfg(&[], true);
    let first = sample();
    save(&first, &d, true).unwrap();
    save(&first, &d, true).unwrap();
    fs::write(d.join(APPS_FILE), b"garbage").unwrap();
    let (m, how) = load_logged(&d, &c, &mut |_| {});
    let Loaded::FromBackup {
        moved_to: Some(moved),
        ..
    } = &how
    else {
        panic!("{how:?}");
    };
    assert_eq!(m, first);
    // Nothing is toggled, so nothing is saved: the next start still reads the backup.
    let mut lines = Vec::new();
    let (m2, how2) = load_logged(&d, &c, &mut |l| lines.push(l.to_string()));
    assert_eq!(m2, first);
    assert_eq!(state_of(&m2, &c, "chrome", false), AppState::Off);
    let Loaded::FromBackup {
        moved_to: Some(moved2),
        ..
    } = &how2
    else {
        panic!("{how2:?}");
    };
    assert_eq!(moved2, moved, "points at the file moved aside before");
    assert!(
        lines.iter().any(|l| l.contains("apps.json.bak")),
        "{lines:?}"
    );
    assert_eq!(broken_files(&d).len(), 1, "nothing more is moved");
    assert!(!d.join(APPS_FILE).exists(), "load still writes nothing");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn broken_stays_broken_on_a_start_without_a_save() {
    let d = dir("broken-no-save");
    let c = cfg(&["Discord"], true);
    fs::write(d.join(APPS_FILE), b"garbage").unwrap();
    let (_, how) = load_logged(&d, &c, &mut |_| {});
    assert!(matches!(how, Loaded::Broken { .. }), "{how:?}");
    // No save in between: discordTrack true must not bring Discord back.
    let (m, how) = load_logged(&d, &c, &mut |_| {});
    assert!(
        matches!(
            how,
            Loaded::Broken {
                moved_to: Some(_),
                ..
            }
        ),
        "{how:?}"
    );
    assert_eq!(m.discord, DiscordState::Off);
    for k in DISCORD_KEYS {
        assert_eq!(state_of(&m, &c, k, false), AppState::Off, "{k}");
    }
    // A backup that does not parse and no main file: Broken too, never Missing.
    let d2 = dir("broken-bak-only");
    fs::write(d2.join(APPS_BACKUP), b"broken").unwrap();
    let (m, how) = load_logged(&d2, &c, &mut |_| {});
    assert!(matches!(how, Loaded::Broken { .. }), "{how:?}");
    assert_eq!(m.discord, DiscordState::Off);
    assert_eq!(files(&d2), vec![APPS_BACKUP.to_string()], "nothing written");
    let _ = fs::remove_dir_all(&d);
    let _ = fs::remove_dir_all(&d2);
}

#[test]
fn read_retry_rides_out_a_transient_error() {
    let p = Path::new("unused");
    let mut n = 0;
    let got = read_retry(p, &mut |_| {
        n += 1;
        if n < READ_TRIES {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            Ok(b"ok".to_vec())
        }
    });
    assert_eq!(got.unwrap(), b"ok");
    assert_eq!(n, READ_TRIES);
    // NotFound is final at once.
    let mut n = 0;
    let got = read_retry(p, &mut |_| {
        n += 1;
        Err(std::io::Error::from(std::io::ErrorKind::NotFound))
    });
    assert_eq!(got.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(n, 1);
    // A lasting error gives up after READ_TRIES.
    let mut n = 0;
    assert!(
        read_retry(p, &mut |_| {
            n += 1;
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .is_err()
    );
    assert_eq!(n, READ_TRIES);
}

#[test]
fn unreadable_main_is_left_in_place_when_the_backup_reads() {
    let d = dir("unreadable");
    let c = cfg(&[], false);
    let first = sample();
    save(&first, &d, true).unwrap();
    save(&first, &d, true).unwrap();
    // A directory named apps.json gives a read error that is not NotFound.
    fs::remove_file(d.join(APPS_FILE)).unwrap();
    fs::create_dir(d.join(APPS_FILE)).unwrap();
    let mut lines = Vec::new();
    let (m, how) = load_logged(&d, &c, &mut |l| lines.push(l.to_string()));
    assert!(
        matches!(how, Loaded::FromBackup { moved_to: None, .. }),
        "{how:?}"
    );
    assert_eq!(m, first);
    assert!(
        d.join(APPS_FILE).exists(),
        "not proven broken: left in place"
    );
    assert!(broken_files(&d).is_empty());
    assert!(lines[0].contains("left in place"), "{lines:?}");
    // No readable backup either: moved aside, since the Broken save would replace it.
    fs::remove_file(d.join(APPS_BACKUP)).unwrap();
    let (m, how) = load_logged(&d, &c, &mut |_| {});
    assert!(
        matches!(
            how,
            Loaded::Broken {
                moved_to: Some(_),
                ..
            }
        ),
        "{how:?}"
    );
    assert_eq!(m.discord, DiscordState::Off);
    assert!(!d.join(APPS_FILE).exists());
    assert_eq!(broken_files(&d).len(), 1);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn route_state_needs_the_sum_route_for_windows_sounds_off() {
    let c = cfg(&[], false);
    // A hand-edited file may hold Off for Windows sounds while the sum route is unverified.
    let m = parse(
        r##"{"version":1,"default":"mix","discord":"off","apps":{"#windows-sounds":{"state":"off"},"chrome":{"state":"off"}}}"##,
    )
    .unwrap();
    assert_eq!(state_of(&m, &c, SYSTEM_SOUNDS_KEY, false), AppState::Off);
    assert_eq!(
        route_state(&m, &c, SYSTEM_SOUNDS_KEY, false, false),
        AppState::Mix
    );
    assert_eq!(
        route_state(&m, &c, SYSTEM_SOUNDS_KEY, false, true),
        AppState::Off
    );
    assert_eq!(route_state(&m, &c, "chrome", false, false), AppState::Off);
    assert_eq!(route_state(&m, &c, "discord", false, false), AppState::Off);
}

mod writer_queue {
    use super::super::*;

    fn m(default: AppState) -> AppMap {
        AppMap {
            default,
            discord: DiscordState::Off,
            apps: BTreeMap::new(),
        }
    }

    #[test]
    fn a_failed_write_is_put_back_unless_a_newer_map_came() {
        // Put back: taken again under its own generation, and still dirty until written.
        let mut q = WriterQueue::new();
        let a = q.push(m(AppState::Off));
        let (ga, map) = q.take().unwrap();
        q.put_back(ga, map);
        assert!(q.dirty());
        let (again, map) = q.take().unwrap();
        assert_eq!((again, map.default), (a, AppState::Off));
        q.written(again);
        assert!(!q.dirty());

        // A newer push while the write was failing wins; the older map is dropped.
        let mut q = WriterQueue::new();
        q.push(m(AppState::Off));
        let (ga, old) = q.take().unwrap();
        let b = q.push(m(AppState::Mix));
        q.put_back(ga, old);
        let (gb, map) = q.take().unwrap();
        assert_eq!((gb, map.default), (b, AppState::Mix));
        assert!(q.take().is_none());
    }

    #[test]
    fn writer_never_reorders() {
        let mut q = WriterQueue::new();
        let a = q.push(m(AppState::Off));
        let b = q.push(m(AppState::Mix));
        let c = q.push(m(AppState::Off));
        assert!(a < b && b < c);
        let (g, map) = q.take().unwrap();
        assert_eq!(g, c);
        assert_eq!(map.default, AppState::Off);
        assert!(q.take().is_none());

        let mut q = WriterQueue::new();
        let a = q.push(m(AppState::Off));
        let (ga, _) = q.take().unwrap();
        assert_eq!(ga, a);
        let b = q.push(m(AppState::Mix));
        q.written(a);
        assert!(
            q.dirty(),
            "an older write does not mark a newer map written"
        );
        let (gb, _) = q.take().unwrap();
        assert_eq!(gb, b);
        q.written(b);
        assert!(!q.dirty());
        q.written(a);
        assert!(!q.dirty(), "an older generation never lowers the mark");
    }

    #[test]
    fn writer_take_after_write_is_none() {
        let mut q = WriterQueue::new();
        assert!(!q.dirty());
        let g = q.push(m(AppState::Mix));
        assert!(q.dirty());
        let _ = q.take().unwrap();
        q.written(g);
        assert!(q.take().is_none());
        assert!(!q.dirty());
    }
}
