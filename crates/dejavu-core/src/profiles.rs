//! Per-game profiles, the sticky game and the capture policy rules (stage 4, profiles lane).

/// Windows shell processes that hold the foreground between games: never the game.
pub const SHELL_APPS: [&str; 8] = [
    "explorer",
    "shellexperiencehost",
    "startmenuexperiencehost",
    "searchhost",
    "searchapp",
    "lockapp",
    "textinputhost",
    "applicationframehost",
];

/// A process name without a trailing `.exe` (any case) and surrounding blanks.
fn stem(name: &str) -> &str {
    let name = name.trim();
    match name.len().checked_sub(4) {
        Some(i)
            if name
                .get(i..)
                .is_some_and(|e| e.eq_ignore_ascii_case(".exe")) =>
        {
            name[..i].trim_end()
        }
        _ => name,
    }
}

/// The game the foreground process stands for, or 0 for none: no foreground, DejaVu
/// itself, a process whose name is unknown, an excluded app (every Discord client among
/// them) or a shell process. Names compare without `.exe`, in any case.
pub fn pick_game_pid(fg_pid: u32, own_pid: u32, fg_name: Option<&str>, excluded: &[String]) -> u32 {
    if fg_pid == 0 || fg_pid == own_pid {
        return 0;
    }
    let Some(name) = fg_name.map(stem).filter(|n| !n.is_empty()) else {
        return 0;
    };
    let excluded_name = excluded.iter().any(|e| stem(e).eq_ignore_ascii_case(name));
    let shell = SHELL_APPS.iter().any(|s| s.eq_ignore_ascii_case(name));
    if excluded_name || shell { 0 } else { fg_pid }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::discord_names;

    #[test]
    fn no_foreground_is_no_game() {
        assert_eq!(pick_game_pid(0, 9, Some("eldenring.exe"), &[]), 0);
    }

    #[test]
    fn dejavu_itself_is_no_game() {
        assert_eq!(pick_game_pid(9, 9, Some("DejaVu.exe"), &[]), 0);
    }

    #[test]
    fn an_unknown_name_is_no_game() {
        assert_eq!(pick_game_pid(5, 9, None, &[]), 0);
        assert_eq!(pick_game_pid(5, 9, Some("  "), &[]), 0);
    }

    #[test]
    fn discord_is_never_the_game() {
        for name in ["Discord.exe", "discord", "DISCORDPTB.EXE", "Vesktop.exe"] {
            assert_eq!(
                pick_game_pid(5, 9, Some(name), &discord_names()),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn a_custom_exclude_is_never_the_game() {
        let excluded = vec!["Spotify.exe".to_string()];
        assert_eq!(pick_game_pid(5, 9, Some("spotify.exe"), &excluded), 0);
        assert_eq!(pick_game_pid(5, 9, Some("Spotify"), &excluded), 0);
    }

    #[test]
    fn shell_apps_are_never_the_game() {
        assert_eq!(pick_game_pid(5, 9, Some("explorer"), &[]), 0);
        for name in SHELL_APPS {
            assert_eq!(
                pick_game_pid(5, 9, Some(&format!("{name}.EXE")), &[]),
                0,
                "{name}"
            );
        }
    }

    #[test]
    fn a_game_is_its_pid() {
        assert_eq!(pick_game_pid(5, 9, Some("eldenring"), &[]), 5);
        assert_eq!(
            pick_game_pid(5, 9, Some("eldenring.exe"), &discord_names()),
            5
        );
        // Only a whole name matches: a game whose name contains "discord" is a game.
        assert_eq!(
            pick_game_pid(5, 9, Some("discordgame.exe"), &discord_names()),
            5
        );
    }
}
