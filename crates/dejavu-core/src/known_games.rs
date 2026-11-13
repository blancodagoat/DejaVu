//! Built-in names for popular games, and where their exe sits on a PC, for clips that
//! carry no exe info: saved by 1.x, recovered after a crash, copied in, saved with "last
//! game" naming, or saved while anti-cheat denied the process query.
//!
//! A game's name comes from, in order: the user's rename, the exe's version info, this
//! table, then `display_game_fallback`. No artwork is bundled: the icon is read from the
//! game's own exe when `locate_exe` finds it installed.
//!
//! Each key is the lowercase process name without `.exe` (`apps::app_key`). Every exe
//! name and Steam app id was checked against Discord's public detectable-applications
//! list (`https://discord.com/api/v9/applications/detectable`, read 2026-11-13: its
//! `executables` and `third_party_skus`), unless the entry's `source` says otherwise.
//! Left out on purpose: `javaw` (any Java program), `hl2` (any Source mod), `tf` (the
//! 32-bit Team Fortress 2 exe, also the name of Visual Studio's `tf.exe` command line
//! tool), and bare `valorant` (the Riot bootstrap stub: no source shows it as the
//! foreground process in play, and Discord lists only `valorant-win64-shipping`).
//! `minecraft.windows` has no icon lookup: its Microsoft Store install sits under
//! `WindowsApps`, which a normal process cannot read.
//! The Path of Exile exes are one entry named plain "Path of Exile" with no icon lookup:
//! Discord lists the same names under both Path of Exile 1 and 2, so the name is right
//! either way, but an exe found by Steam app id could belong to the other game.

use crate::library::display_game_fallback;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

/// One game: every process key it runs under, its name, and where to look for its exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownGame {
    /// Lowercase process names without `.exe`.
    pub keys: &'static [&'static str],
    /// The name as the game styles it.
    pub name: &'static str,
    /// Steam app ids whose install folder may hold the exe.
    pub steam: &'static [u32],
    /// Default install folders outside Steam; `%VAR%` is read from the environment.
    pub roots: &'static [&'static str],
    /// Where the keys and ids were checked.
    pub source: &'static str,
}

const DISCORD: &str = "Discord detectable list";

macro_rules! game {
    ($keys:expr, $name:expr, $steam:expr, $roots:expr) => {
        game!($keys, $name, $steam, $roots, DISCORD)
    };
    ($keys:expr, $name:expr, $steam:expr, $roots:expr, $source:expr) => {
        KnownGame {
            keys: &$keys,
            name: $name,
            steam: &$steam,
            roots: &$roots,
            source: $source,
        }
    };
}

/// The table, by name; one entry per game.
pub static GAMES: &[KnownGame] = &[
    game!(["among us"], "Among Us", [945360], []),
    game!(["r5apex", "r5apex_dx12"], "Apex Legends", [1172470], []),
    game!(["bg3", "bg3_dx11"], "Baldur's Gate 3", [1086940], []),
    game!(["bf2042"], "Battlefield 2042", [1517290], []),
    game!(
        ["cod"],
        "Call of Duty",
        [1938090],
        ["%ProgramFiles(x86)%\\Call of Duty"]
    ),
    game!(["blackops4"], "Call of Duty: Black Ops 4", [], []),
    game!(
        ["sp24-cod"],
        "Call of Duty: Black Ops 6",
        [2933620, 1938090],
        ["%ProgramFiles(x86)%\\Call of Duty"]
    ),
    game!(
        ["cod25-cod", "sp25-cod"],
        "Call of Duty: Black Ops 7",
        [3606480, 1938090],
        ["%ProgramFiles(x86)%\\Call of Duty"]
    ),
    game!(
        ["blackopscoldwar"],
        "Call of Duty: Black Ops Cold War",
        [1985810],
        []
    ),
    game!(
        ["modernwarfare"],
        "Call of Duty: Modern Warfare",
        [2000950],
        []
    ),
    game!(
        ["cod22-cod", "sp22-cod"],
        "Call of Duty: Modern Warfare II",
        [3595230, 1938090],
        ["%ProgramFiles(x86)%\\Call of Duty"]
    ),
    game!(
        ["cod23-cod", "sp23-cod", "mp23-cod"],
        "Call of Duty: Modern Warfare III",
        [2519060, 3595270, 1938090],
        ["%ProgramFiles(x86)%\\Call of Duty"]
    ),
    game!(["cs2"], "Counter-Strike 2", [730], []),
    game!(["cyberpunk2077"], "Cyberpunk 2077", [1091500], []),
    game!(
        ["deadbydaylight-win64-shipping"],
        "Dead by Daylight",
        [381210],
        []
    ),
    game!(["project8", "deadlock"], "Deadlock", [1422450], []),
    game!(["destiny2"], "Destiny 2", [1085660], []),
    game!(
        ["diablo iv"],
        "Diablo IV",
        [2344520],
        ["%ProgramFiles(x86)%\\Diablo IV"]
    ),
    game!(["dota2"], "Dota 2", [570], []),
    game!(["fc25"], "EA SPORTS FC 25", [2669320], []),
    game!(["fc26"], "EA SPORTS FC 26", [3405690], []),
    game!(["eldenring"], "ELDEN RING", [1245620], []),
    game!(
        ["escapefromtarkov"],
        "Escape from Tarkov",
        [3932890],
        ["%SystemDrive%\\Battlestate Games\\EFT"]
    ),
    game!(
        ["fallguys_client_game", "fallguys_client"],
        "Fall Guys",
        [1097150],
        []
    ),
    game!(
        ["fortniteclient-win64-shipping"],
        "Fortnite",
        [],
        ["%ProgramFiles%\\Epic Games\\Fortnite"]
    ),
    game!(["forzahorizon5"], "Forza Horizon 5", [1551360], []),
    game!(
        ["genshinimpact"],
        "Genshin Impact",
        [],
        [
            "%ProgramFiles%\\HoYoPlay\\games\\Genshin Impact game",
            "%ProgramFiles%\\Genshin Impact\\Genshin Impact game"
        ]
    ),
    game!(
        ["gta5"],
        "Grand Theft Auto V",
        [271590],
        ["%ProgramFiles%\\Rockstar Games\\Grand Theft Auto V"],
        "Discord detectable list; Steam id 271590 seen holding GTA5.exe on a real install"
    ),
    game!(
        ["gta5_enhanced"],
        "Grand Theft Auto V Enhanced",
        [3240220, 271590],
        ["%ProgramFiles%\\Rockstar Games\\Grand Theft Auto V Enhanced"]
    ),
    game!(
        ["haloinfinite"],
        "Halo Infinite",
        [1240440, 1708091],
        [],
        "Discord detectable list; Steam id 1240440 from its Steam store page"
    ),
    game!(
        ["hearthstone"],
        "Hearthstone",
        [],
        ["%ProgramFiles(x86)%\\Hearthstone"]
    ),
    game!(["helldivers2"], "HELLDIVERS 2", [553850], []),
    game!(["huntgame"], "Hunt: Showdown 1896", [594650], []),
    game!(["lethal company"], "Lethal Company", [1966720], []),
    game!(
        ["league of legends"],
        "League of Legends",
        [],
        ["%SystemDrive%\\Riot Games\\League of Legends\\Game"]
    ),
    game!(["marvel-win64-shipping"], "Marvel Rivals", [2767030], []),
    game!(["minecraft.windows"], "Minecraft", [], []),
    game!(
        [
            "pathofexile",
            "pathofexile_x64",
            "pathofexilesteam",
            "pathofexile_x64steam",
            "pathofexileegs",
            "pathofexile_kg"
        ],
        "Path of Exile",
        [],
        [],
        "Discord detectable list: Path of Exile and Path of Exile 2 list these names for \
         both games; pathofexile.com forum threads 3790074 and 3902389 (same exe name in both)"
    ),
    game!(["osu!"], "osu!", [], ["%LOCALAPPDATA%\\osu!"]),
    game!(
        ["overwatch"],
        "Overwatch",
        [2357570],
        ["%ProgramFiles(x86)%\\Overwatch\\_retail_"],
        "Discord detectable list; Steam id 2357570 from its Steam store page"
    ),
    game!(["palworld-win64-shipping"], "Palworld", [1623730], []),
    game!(["tslgame"], "PUBG: BATTLEGROUNDS", [578080], []),
    game!(
        ["rainbowsix", "rainbowsix_be", "rainbowsix_vulkan"],
        "Rainbow Six Siege",
        [359550],
        []
    ),
    game!(
        ["robloxplayerbeta"],
        "Roblox",
        [],
        ["%LOCALAPPDATA%\\Roblox\\Versions"]
    ),
    game!(
        ["rocketleague"],
        "Rocket League",
        [252950],
        ["%ProgramFiles%\\Epic Games\\rocketleague"]
    ),
    game!(["rustclient"], "Rust", [252490], []),
    game!(
        ["sotgame"],
        "Sea of Thieves",
        [1172620],
        [],
        "Discord detectable list; Steam id 1172620 from its Steam store page"
    ),
    game!(["stardew valley"], "Stardew Valley", [413150], []),
    game!(
        ["sc2_x64"],
        "StarCraft II",
        [],
        ["%ProgramFiles(x86)%\\StarCraft II"]
    ),
    game!(["terraria"], "Terraria", [105600], []),
    game!(
        ["tf_win64"],
        "Team Fortress 2",
        [440],
        [],
        "Valve Developer Community, Team Fortress 2 engine branch (tf_win64.exe is the 64-bit \
         exe, added April 2024); https://www.teamfortress.tv/64517/making-pre-07-25-23-work-after-the-64-bit-update \
         (tf_win64.exe in the Team Fortress 2 folder); Steam app 440 from the Discord detectable list"
    ),
    game!(["discovery"], "THE FINALS", [2073850], []),
    game!(
        ["valorant-win64-shipping"],
        "VALORANT",
        [],
        ["%SystemDrive%\\Riot Games\\VALORANT\\live"]
    ),
    game!(["warframe.x64"], "Warframe", [230410], []),
    game!(
        ["wow", "wow-64"],
        "World of Warcraft",
        [],
        ["%ProgramFiles(x86)%\\World of Warcraft\\_retail_"]
    ),
    game!(
        ["wowclassic"],
        "World of Warcraft Classic",
        [],
        ["%ProgramFiles(x86)%\\World of Warcraft\\_classic_"]
    ),
];

/// How deep `locate_exe` looks under one install folder, and how many folders it reads
/// there at most: enough for `game\bin\win64\cs2.exe`, never a disk scan.
const SEARCH_DEPTH: usize = 5;
const SEARCH_DIRS: usize = 400;

/// The table entry for a process key (`cs2`), if there is one.
pub fn find(key: &str) -> Option<&'static KnownGame> {
    let key = key.trim().to_lowercase();
    GAMES.iter().find(|g| g.keys.contains(&key.as_str()))
}

/// The table's name for a process key.
pub fn name(key: &str) -> Option<&'static str> {
    find(key).map(|g| g.name)
}

/// The name of a key with nothing better known: the table's name, else
/// `display_game_fallback`.
pub fn display_name(key: &str) -> String {
    name(key).map_or_else(|| display_game_fallback(key), str::to_owned)
}

/// Where a known game's exe is on this PC: the Steam libraries under `steam_root` for the
/// entry's app ids, then its default roots (`%VAR%` read through `env`). Looks for any of
/// the entry's exes, the asked key's first, at most `SEARCH_DEPTH` deep and
/// `SEARCH_DIRS` folders per install folder. `None` for a key not in the table.
pub fn locate_exe(
    key: &str,
    steam_root: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let game = find(key)?;
    let key = key.trim().to_lowercase();
    let mut names: Vec<String> = vec![format!("{key}.exe")];
    names.extend(
        game.keys
            .iter()
            .filter(|k| **k != key)
            .map(|k| format!("{k}.exe")),
    );
    let mut dirs = Vec::new();
    if let Some(root) = steam_root {
        for lib in steam_libraries(root) {
            for id in game.steam {
                if let Some(dir) = steam_install_dir(&lib, *id) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs.extend(game.roots.iter().filter_map(|r| expand(r, env)));
    dirs.iter().find_map(|d| search(d, &names))
}

/// The Steam library folders: `steam_root` itself and every `"path"` in
/// `steamapps\libraryfolders.vdf`, each once.
pub fn steam_libraries(steam_root: &Path) -> Vec<PathBuf> {
    let mut out = vec![steam_root.to_path_buf()];
    let vdf = steam_root.join("steamapps").join("libraryfolders.vdf");
    if let Ok(text) = fs::read_to_string(vdf) {
        for path in vdf_values(&text, "path") {
            let p = PathBuf::from(path);
            if !out.iter().any(|o| same_path(o, &p)) {
                out.push(p);
            }
        }
    }
    out
}

/// `<library>\steamapps\common\<installdir>` from `appmanifest_<id>.acf`, if it exists.
pub fn steam_install_dir(library: &Path, app_id: u32) -> Option<PathBuf> {
    let apps = library.join("steamapps");
    let acf = fs::read_to_string(apps.join(format!("appmanifest_{app_id}.acf"))).ok()?;
    let dir = vdf_values(&acf, "installdir").into_iter().next()?;
    // An installdir is one folder name; anything else is not trusted.
    if dir.is_empty() || dir.contains(['/', '\\', ':']) || dir == ".." || dir == "." {
        return None;
    }
    let full = apps.join("common").join(dir);
    full.is_dir().then_some(full)
}

/// The values of every `"name" "value"` pair in a Valve KeyValues text, `name` compared
/// case-insensitively. Enough of the format for the two Steam files read here.
pub fn vdf_values(text: &str, name: &str) -> Vec<String> {
    let tokens = vdf_tokens(text);
    tokens
        .windows(2)
        .filter_map(|w| match (&w[0], &w[1]) {
            (Tok::Str(k), Tok::Str(v)) if k.eq_ignore_ascii_case(name) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Str(String),
    Brace,
}

fn vdf_tokens(text: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some(other) => s.push(other),
                            None => {}
                        },
                        _ => s.push(c),
                    }
                }
                out.push(Tok::Str(s));
            }
            '{' | '}' => out.push(Tok::Brace),
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// `%VAR%` parts replaced through `env`; `None` if one is unset.
fn expand(root: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let mut out = String::new();
    let mut rest = root;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('%')?;
        out.push_str(env(&after[..end])?.trim_end_matches(['\\', '/']));
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(PathBuf::from(out))
}

/// Breadth first under `dir` for a file named one of `names` (lowercase), within the
/// depth and folder budget. Earlier names win at the same depth; links are not followed.
fn search(dir: &Path, names: &[String]) -> Option<PathBuf> {
    let mut queue = VecDeque::from([(dir.to_path_buf(), 0usize)]);
    let mut read = 0usize;
    while let Some((d, depth)) = queue.pop_front() {
        if read >= SEARCH_DIRS {
            return None;
        }
        read += 1;
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        let mut best: Option<(usize, PathBuf)> = None;
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth + 1 < SEARCH_DEPTH {
                    queue.push_back((e.path(), depth + 1));
                }
            } else if ft.is_file() {
                let file = e.file_name().to_string_lossy().to_lowercase();
                if let Some(rank) = names.iter().position(|n| *n == file)
                    && best.as_ref().is_none_or(|(r, _)| rank < *r)
                {
                    best = Some((rank, e.path()));
                }
            }
        }
        if let Some((_, p)) = best {
            return Some(p);
        }
    }
    None
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::app_key;
    use crate::testdir::TestDir;
    use std::collections::HashSet;

    #[test]
    fn keys_are_lowercase_unique_and_names_are_set() {
        let mut seen = HashSet::new();
        for g in GAMES {
            assert!(!g.keys.is_empty(), "{}", g.name);
            assert!(!g.name.trim().is_empty());
            assert_eq!(g.name, g.name.trim());
            assert!(!g.source.is_empty());
            for k in g.keys {
                assert_eq!(
                    app_key(k).as_deref(),
                    Some(*k),
                    "{k} is not an app_key: lowercase, no .exe"
                );
                assert!(seen.insert(*k), "{k} is listed twice");
            }
            for r in g.roots {
                assert!(!r.ends_with('\\'), "{r}");
            }
            let mut ids = HashSet::new();
            assert!(g.steam.iter().all(|id| ids.insert(id)), "{}", g.name);
        }
        assert!(GAMES.len() >= 50, "{} games", GAMES.len());
        let names: HashSet<_> = GAMES.iter().map(|g| g.name).collect();
        assert_eq!(names.len(), GAMES.len(), "one entry per game");
    }

    #[test]
    fn ambiguous_exes_are_left_out() {
        for k in [
            "javaw",
            "java",
            "hl2",
            "tf",
            "valorant",
            "pathofexile2",
            "unrealgame",
            "launcher",
        ] {
            assert_eq!(find(k), None, "{k}");
        }
    }

    #[test]
    fn known_keys_name_their_game() {
        assert_eq!(name("cs2"), Some("Counter-Strike 2"));
        assert_eq!(name("CS2"), Some("Counter-Strike 2"));
        assert_eq!(name("valorant-win64-shipping"), Some("VALORANT"));
        assert_eq!(name("r5apex_dx12"), Some("Apex Legends"));
        assert_eq!(name("league of legends"), Some("League of Legends"));
        assert_eq!(name("warframe.x64"), Some("Warframe"));
        assert_eq!(name("osu!"), Some("osu!"));
        assert_eq!(display_name("dota2"), "Dota 2");
        assert_eq!(display_name("deep_rock"), "Deep_rock");
        assert_eq!(display_name("unknown"), "Unknown app");
    }

    #[test]
    fn team_fortress_2_64_bit_is_found_in_its_steam_folder() {
        assert_eq!(name("tf_win64"), Some("Team Fortress 2"));
        assert_eq!(find("tf_win64").unwrap().steam, &[440]);
        let tmp = TestDir::new("known-games", "tf2");
        let apps = tmp.path().join("steamapps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(
            apps.join("appmanifest_440.acf"),
            r#""AppState" { "installdir" "Team Fortress 2" }"#,
        )
        .unwrap();
        let exe = apps.join(r"common\Team Fortress 2\tf_win64.exe");
        touch(&exe);
        let no_env = |_: &str| -> Option<String> { None };
        assert_eq!(locate_exe("tf_win64", Some(tmp.path()), &no_env), Some(exe));
    }

    #[test]
    fn path_of_exile_exes_share_one_neutral_entry_without_icon_lookup() {
        for k in [
            "pathofexile",
            "pathofexile_x64",
            "pathofexilesteam",
            "pathofexile_x64steam",
            "pathofexileegs",
            "pathofexile_kg",
            "PathOfExile_x64Steam",
        ] {
            let g = find(k).unwrap();
            assert_eq!(g.name, "Path of Exile", "{k}");
            // Both games use these names, so no lookup may pick one game's folder.
            assert!(g.steam.is_empty() && g.roots.is_empty(), "{k}");
        }
        for g in GAMES {
            assert!(
                !g.steam.contains(&238_960) && !g.steam.contains(&2_694_490),
                "{}",
                g.name
            );
        }
    }

    #[test]
    fn minecraft_bedrock_has_no_icon_lookup() {
        let g = find("minecraft.windows").unwrap();
        assert!(g.steam.is_empty() && g.roots.is_empty());
    }

    #[test]
    fn vdf_values_read_quoted_pairs_with_escapes() {
        let text = r#""libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
        "apps" { "730" "123" }
    }
    // a comment "path" "nope"
    "1" { "PATH" "D:\\SteamLibrary" "label" "say \"hi\"" }
}"#;
        assert_eq!(
            vdf_values(text, "path"),
            vec![
                r"C:\Program Files (x86)\Steam".to_string(),
                r"D:\SteamLibrary".to_string()
            ]
        );
        assert_eq!(vdf_values(text, "label"), vec![r#"say "hi""#.to_string()]);
        assert!(vdf_values("\"path\"", "path").is_empty());
    }

    #[test]
    fn expand_reads_the_environment() {
        let env = |v: &str| (v == "ProgramFiles(x86)").then(|| r"C:\PF86\".to_string());
        assert_eq!(
            expand(r"%ProgramFiles(x86)%\Hearthstone", &env),
            Some(PathBuf::from(r"C:\PF86\Hearthstone"))
        );
        assert_eq!(expand("%Nope%\\x", &env), None);
        assert_eq!(expand("%broken", &env), None);
    }

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"MZ").unwrap();
    }

    #[test]
    fn locate_finds_a_steam_game_in_a_second_library() {
        let tmp = TestDir::new("known-games", "steam");
        let steam = tmp.path().join("Steam");
        let lib2 = tmp.path().join("Lib2");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        let vdf = format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} \"1\" {{ \"path\" \"{}\" }} }}",
            steam.display().to_string().replace('\\', "\\\\"),
            lib2.display().to_string().replace('\\', "\\\\"),
        );
        fs::write(steam.join("steamapps").join("libraryfolders.vdf"), vdf).unwrap();
        fs::create_dir_all(lib2.join("steamapps")).unwrap();
        fs::write(
            lib2.join("steamapps").join("appmanifest_730.acf"),
            "\"AppState\" { \"appid\" \"730\" \"installdir\" \"Counter-Strike Global Offensive\" }",
        )
        .unwrap();
        let game = lib2.join(r"steamapps\common\Counter-Strike Global Offensive");
        let exe = game.join(r"game\bin\win64\CS2.EXE");
        touch(&exe);
        // Noise beside it the search must step past.
        for i in 0..20 {
            fs::create_dir_all(game.join(format!("game\\csgo\\maps{i}"))).unwrap();
        }
        let no_env = |_: &str| -> Option<String> { None };
        assert_eq!(steam_libraries(&steam).len(), 2, "the root once");
        assert_eq!(locate_exe("cs2", Some(&steam), &no_env), Some(exe));
        assert_eq!(locate_exe("dota2", Some(&steam), &no_env), None);
        assert_eq!(locate_exe("notagame", Some(&steam), &no_env), None);
        assert_eq!(locate_exe("cs2", None, &no_env), None);
    }

    #[test]
    fn locate_uses_default_roots_and_prefers_the_asked_exe() {
        let tmp = TestDir::new("known-games", "roots");
        let pf86 = tmp.path().join("PF86");
        let retail = pf86.join(r"World of Warcraft\_retail_");
        touch(&retail.join("Wow-64.exe"));
        touch(&retail.join("Wow.exe"));
        let base = pf86.to_string_lossy().into_owned();
        let env = move |v: &str| (v == "ProgramFiles(x86)").then(|| base.clone());
        assert_eq!(locate_exe("wow", None, &env), Some(retail.join("Wow.exe")));
        assert_eq!(
            locate_exe("wow-64", None, &env),
            Some(retail.join("Wow-64.exe"))
        );
    }

    #[test]
    fn steam_install_dir_rejects_paths_in_installdir() {
        let tmp = TestDir::new("known-games", "acf");
        let apps = tmp.path().join("steamapps");
        fs::create_dir_all(apps.join(r"common\Ok")).unwrap();
        fs::write(apps.join("appmanifest_1.acf"), r#""installdir" "..\\..""#).unwrap();
        fs::write(apps.join("appmanifest_2.acf"), r#""installdir" "Ok""#).unwrap();
        fs::write(apps.join("appmanifest_3.acf"), r#""installdir" "Missing""#).unwrap();
        assert_eq!(steam_install_dir(tmp.path(), 1), None);
        assert_eq!(
            steam_install_dir(tmp.path(), 2),
            Some(apps.join(r"common\Ok"))
        );
        assert_eq!(steam_install_dir(tmp.path(), 3), None);
        assert_eq!(steam_install_dir(tmp.path(), 4), None);
    }

    #[test]
    fn search_stops_at_its_budget() {
        let tmp = TestDir::new("known-games", "budget");
        let mut deep = tmp.path().to_path_buf();
        for i in 0..SEARCH_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        touch(&deep.join("cs2.exe"));
        assert_eq!(search(tmp.path(), &["cs2.exe".into()]), None, "too deep");
        let mut shallow = tmp.path().to_path_buf();
        for i in 0..SEARCH_DEPTH - 1 {
            shallow = shallow.join(format!("s{i}"));
        }
        touch(&shallow.join("cs2.exe"));
        assert_eq!(
            search(tmp.path(), &["cs2.exe".into()]),
            Some(shallow.join("cs2.exe"))
        );
    }
}
