//! The library model: what a clip file name says, which clips a view shows, how they
//! group by day, and every string the home grid and the player print about a clip.
//! Pure: the scan, the index and the thumbnails live elsewhere.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime};
use std::collections::HashMap;
use std::path::PathBuf;

/// What a clip's file name says about it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipName {
    /// The process-name key before the stamp, or `unknown` for a name that is not ours.
    pub game: String,
    /// The save time in the name; `None` when the name is not ours (use the mtime).
    pub stamp: Option<NaiveDateTime>,
    pub emergency: bool,
    pub recovered: bool,
    pub trim: bool,
    /// The run or collision number (`_3`), not the trim's own number.
    pub run: Option<u32>,
}

/// One clip as the library shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipRecord {
    pub file_name: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified: NaiveDateTime,
    /// The name's stamp, else `modified`.
    pub when: NaiveDateTime,
    /// The game key the clip groups under.
    pub game: String,
    pub duration_100ns: Option<i64>,
    pub width: u32,
    pub height: u32,
    pub fps_milli: u32,
    pub title: Option<String>,
    pub starred: bool,
    /// A screenshot (`.png`), not a clip: no media, no thumbnails, no jobs.
    pub shot: bool,
}

/// Which clips a view shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    All,
    Starred,
    Game(String),
}

/// One day's heading and the clips under it, as indices into the clip list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayGroup {
    pub label: String,
    pub items: Vec<usize>,
}

const UNKNOWN: &str = "unknown";
const RECOVERED: &str = "recovered";

/// Parses `<game>_<yyyy-MM-dd>_<HHmmss><rest>.mp4`, where `rest` is any sequence of
/// `_emergency`, `_N` and `_trim[_N]`. Anything else is `unknown` with no stamp.
pub fn parse_clip_name(file_name: &str) -> ClipName {
    parse_with(file_name, strip_mp4)
}

/// `parse_clip_name` for anything the library lists: a clip, or a screenshot named
/// `<game>_<yyyy-MM-dd>_<HHmmss>[_N].png` (`shot::screenshot_path`).
pub fn parse_library_name(file_name: &str) -> ClipName {
    parse_with(file_name, |n| strip_mp4(n).or_else(|| strip_png(n)))
}

fn parse_with(file_name: &str, strip: impl Fn(&str) -> Option<&str>) -> ClipName {
    let unknown = ClipName {
        game: UNKNOWN.into(),
        stamp: None,
        emergency: false,
        recovered: false,
        trim: false,
        run: None,
    };
    let Some(stem) = strip(file_name) else {
        return unknown;
    };
    // `.+?`: the shortest game whose remainder parses wins.
    for (i, _) in stem.match_indices('_') {
        if i == 0 {
            continue;
        }
        let tail = &stem[i + 1..];
        let Some((stamp, rest)) = parse_stamp(tail) else {
            continue;
        };
        let Some(tags) = parse_rest(rest) else {
            continue;
        };
        let game = stem[..i].to_string();
        return ClipName {
            recovered: game == RECOVERED,
            game,
            stamp,
            emergency: tags.emergency,
            trim: tags.trim,
            run: tags.run,
        };
    }
    unknown
}

fn strip_mp4(name: &str) -> Option<&str> {
    strip_ext(name, ".mp4")
}

fn strip_png(name: &str) -> Option<&str> {
    strip_ext(name, ".png")
}

fn strip_ext<'a>(name: &'a str, ext: &str) -> Option<&'a str> {
    let cut = name.len().checked_sub(ext.len())?;
    let tail = name.get(cut..)?;
    tail.eq_ignore_ascii_case(ext).then(|| &name[..cut])
}

/// `yyyy-MM-dd_HHmmss` at the start of `s`. The digits decide the match; a stamp that is
/// not a real date or time still matches, with no stamp.
fn parse_stamp(s: &str) -> Option<(Option<NaiveDateTime>, &str)> {
    let b = s.as_bytes();
    if b.len() < 17 {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    let ok = digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && b[10] == b'_'
        && digits(11..17);
    if !ok {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s[r].parse::<u32>().unwrap_or(u32::MAX);
    let date = NaiveDate::from_ymd_opt(num(0..4) as i32, num(5..7), num(8..10));
    let time = NaiveTime::from_hms_opt(num(11..13), num(13..15), num(15..17));
    let stamp = date.zip(time).map(|(d, t)| d.and_time(t));
    Some((stamp, &s[17..]))
}

#[derive(Default)]
struct Tags {
    emergency: bool,
    trim: bool,
    run: Option<u32>,
}

fn parse_rest(rest: &str) -> Option<Tags> {
    let mut tags = Tags::default();
    if rest.is_empty() {
        return Some(tags);
    }
    let parts: Vec<&str> = rest.strip_prefix('_')?.split('_').collect();
    let mut i = 0;
    while i < parts.len() {
        let p = parts[i];
        if p.eq_ignore_ascii_case("emergency") {
            tags.emergency = true;
        } else if p.eq_ignore_ascii_case("trim") {
            tags.trim = true;
            // A trim's own collision number belongs to it, not the run.
            if parts.get(i + 1).is_some_and(|n| number(n).is_some()) {
                i += 1;
            }
        } else {
            tags.run = Some(number(p)?);
        }
        i += 1;
    }
    Some(tags)
}

fn number(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The clips `f` and `query` keep, as indices, newest `when` first.
pub fn visible(
    clips: &[ClipRecord],
    f: &Filter,
    query: &str,
    game_name: &dyn Fn(&str) -> String,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    let mut out: Vec<usize> = clips
        .iter()
        .enumerate()
        .filter(|(_, c)| match f {
            Filter::All => true,
            Filter::Starred => c.starred,
            Filter::Game(k) => &c.game == k,
        })
        .filter(|(_, c)| {
            q.is_empty()
                || display_title(c).to_lowercase().contains(&q)
                || game_name(&c.game).to_lowercase().contains(&q)
                || c.file_name.to_lowercase().contains(&q)
        })
        .map(|(i, _)| i)
        .collect();
    out.sort_by(|&a, &b| {
        clips[b]
            .when
            .cmp(&clips[a].when)
            .then_with(|| clips[b].file_name.cmp(&clips[a].file_name))
    });
    out
}

/// Groups `idx` by the local day of `when`, keeping the order of `idx` within and
/// across groups.
pub fn group_by_day(clips: &[ClipRecord], idx: &[usize], today: NaiveDate) -> Vec<DayGroup> {
    let mut groups: Vec<(NaiveDate, Vec<usize>)> = Vec::new();
    let mut slot: HashMap<NaiveDate, usize> = HashMap::new();
    for &i in idx {
        let Some(c) = clips.get(i) else { continue };
        let day = c.when.date();
        let at = *slot.entry(day).or_insert_with(|| {
            groups.push((day, Vec::new()));
            groups.len() - 1
        });
        groups[at].1.push(i);
    }
    groups
        .into_iter()
        .map(|(d, items)| DayGroup {
            label: day_label(d, today),
            items,
        })
        .collect()
}

/// `Today`, `Yesterday`, a weekday for 2 to 6 days ago, then `Nov 2` this year or
/// `Nov 2, 2025` before it.
pub fn day_label(d: NaiveDate, today: NaiveDate) -> String {
    match (today - d).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => d.format("%A").to_string(),
        _ if d.year() == today.year() => d.format("%b %-d").to_string(),
        _ => d.format("%b %-d, %Y").to_string(),
    }
}

/// Clips per game key, most first, then by key.
pub fn game_counts(clips: &[ClipRecord]) -> Vec<(String, usize)> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for c in clips {
        *counts.entry(c.game.as_str()).or_default() += 1;
    }
    let mut out: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(k, n)| (k.to_string(), n))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

const TICKS_PER_SEC: i64 = 10_000_000;

fn whole_secs(t_100ns: i64) -> u64 {
    (t_100ns.max(0) / TICKS_PER_SEC) as u64
}

fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `0:38`, `2:47`, `1:04:05`, truncated.
pub fn fmt_duration(t_100ns: i64) -> String {
    clock(whole_secs(t_100ns))
}

/// `48 min`, `6 h 12 min`, `1 h`, truncated to the minute; under a minute, `38 s`.
pub fn fmt_total(t_100ns: i64) -> String {
    let secs = whole_secs(t_100ns);
    if secs > 0 && secs < 60 {
        return format!("{secs} s");
    }
    let (h, m) = (secs / 3600, secs / 60 % 60);
    match (h, m) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Whole MB below 1 GB (`96 MB`), one decimal from there (`1.2 GB`); 1024-based and
/// truncated, like the stage 1 log line.
pub fn fmt_size(bytes: u64) -> String {
    if bytes < GIB {
        format!("{} MB", bytes / MIB)
    } else {
        let tenths = (bytes as u128 * 10 / GIB as u128) as u64;
        format!("{}.{} GB", tenths / 10, tenths % 10)
    }
}

/// `1 clip · 2 min`, `48 clips · 6 h 12 min`.
pub fn summary(count: usize, total_100ns: i64) -> String {
    let noun = if count == 1 { "clip" } else { "clips" };
    format!("{count} {noun} · {}", fmt_total(total_100ns))
}

/// The header's counts with screenshots: `8 clips · 3 screenshots · 20 min`, `summary`
/// when there are none, `3 screenshots` when there are only screenshots.
pub fn summary_with_shots(clips: usize, shots: usize, total_100ns: i64) -> String {
    if shots == 0 {
        return summary(clips, total_100ns);
    }
    let shot_noun = if shots == 1 {
        "screenshot"
    } else {
        "screenshots"
    };
    if clips == 0 {
        return format!("{shots} {shot_noun}");
    }
    let noun = if clips == 1 { "clip" } else { "clips" };
    format!(
        "{clips} {noun} · {shots} {shot_noun} · {}",
        fmt_total(total_100ns)
    )
}

/// The user's title, else the file name without `.mp4` (or `.png`).
pub fn display_title(c: &ClipRecord) -> String {
    if let Some(t) = c.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        return t.to_string();
    }
    strip_mp4(&c.file_name)
        .or_else(|| strip_png(&c.file_name))
        .unwrap_or(&c.file_name)
        .to_string()
}

/// `{game} · {HH:MM} · {size}`; a screenshot's is `Screenshot · {HH:MM} · {size}`.
pub fn card_meta(c: &ClipRecord, game: &str) -> String {
    if c.shot {
        return format!(
            "Screenshot · {} · {}",
            c.when.format("%H:%M"),
            fmt_shot_size(c.size)
        );
    }
    format!("{game} · {} · {}", c.when.format("%H:%M"), fmt_size(c.size))
}

/// A screenshot's size: `740 KB` under 1 MB, else `fmt_size`.
pub fn fmt_shot_size(bytes: u64) -> String {
    if bytes < MIB {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        fmt_size(bytes)
    }
}

/// The viewer's meta line: `Elden Ring · today 22:45 · 2560×1440 · 3 MB`; the picture's
/// size shows once it is decoded (`(0, 0)` before).
pub fn shot_meta(c: &ClipRecord, game: &str, today: NaiveDate, dims: (u32, u32)) -> String {
    let day = c.when.date();
    let mut label = day_label(day, today);
    if matches!((today - day).num_days(), 0 | 1) {
        label = label.to_lowercase();
    }
    let mut parts = vec![
        game.to_string(),
        format!("{label} {}", c.when.format("%H:%M")),
    ];
    if dims.0 > 0 && dims.1 > 0 {
        parts.push(format!("{}×{}", dims.0, dims.1));
    }
    parts.push(fmt_shot_size(c.size));
    parts.join(" · ")
}

/// `Elden Ring · today 22:45 · 2560×1440 · 120 fps`; missing media info drops its part.
pub fn player_meta(c: &ClipRecord, game: &str, today: NaiveDate) -> String {
    let day = c.when.date();
    let mut label = day_label(day, today);
    if matches!((today - day).num_days(), 0 | 1) {
        label = label.to_lowercase();
    }
    let mut parts = vec![
        game.to_string(),
        format!("{label} {}", c.when.format("%H:%M")),
    ];
    if c.width > 0 && c.height > 0 {
        parts.push(format!("{}×{}", c.width, c.height));
    }
    if c.fps_milli > 0 {
        parts.push(fmt_fps(c.fps_milli));
    }
    parts.join(" · ")
}

fn fmt_fps(fps_milli: u32) -> String {
    let (whole, frac) = (fps_milli / 1000, fps_milli % 1000);
    if frac == 0 {
        return format!("{whole} fps");
    }
    let digits = format!("{frac:03}");
    format!("{whole}.{} fps", digits.trim_end_matches('0'))
}

/// `14:32 of 15:00`, the buffered time capped at the window.
pub fn fill_text(buffered_secs: u32, window_secs: u32) -> String {
    let b = buffered_secs.min(window_secs);
    format!("{} of {}", minutes_clock(b), minutes_clock(window_secs))
}

fn minutes_clock(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// What the title bar's status says, read from the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusFacts {
    pub running: bool,
    /// The user paused it (tray); a give-up cool-down is not a pause.
    pub paused: bool,
    /// Seconds a save made now would hold.
    pub buffered: u32,
    /// The buffer length in seconds.
    pub window: u32,
}

/// The title bar's state (1 buffering, 2 paused, 3 not recording), its words and the
/// dim detail that follows them: `Buffering` `14:32 of 15:00`, `Paused` `· 14:32
/// buffered`, `Not recording`. A pause wins over a running flag still catching up.
pub fn status_line(s: &StatusFacts) -> (u8, String, String) {
    if s.paused {
        let b = minutes_clock(s.buffered.min(s.window));
        (2, "Paused".into(), format!("· {b} buffered"))
    } else if s.running {
        (1, "Buffering".into(), fill_text(s.buffered, s.window))
    } else {
        (3, "Not recording".into(), String::new())
    }
}

/// `src` fitted into `dst` with its aspect kept and centered: `(x, y, w, h)`. The size
/// never exceeds `dst` and is rounded down to even; the offsets are not.
pub fn fit_rect(src: (u32, u32), dst: (u32, u32)) -> (u32, u32, u32, u32) {
    let (sw, sh) = (src.0 as u64, src.1 as u64);
    let (dw, dh) = (dst.0 as u64, dst.1 as u64);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return (0, 0, 0, 0);
    }
    let (w, h) = if sw * dh >= sh * dw {
        (dw, (sh * dw / sw).min(dh))
    } else {
        ((sw * dh / sh).min(dw), dh)
    };
    let (w, h) = (w & !1, h & !1);
    (
        ((dw - w) / 2) as u32,
        ((dh - h) / 2) as u32,
        w as u32,
        h as u32,
    )
}

/// A game's name before anything better is known: `Unknown app`, `Recovered`, or the
/// key with its first letter uppercased.
pub fn display_game_fallback(key: &str) -> String {
    match key {
        "" | UNKNOWN => "Unknown app".into(),
        RECOVERED => "Recovered".into(),
        _ => {
            let mut chars = key.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn clip(file: &str, when: &str, game: &str) -> ClipRecord {
        ClipRecord {
            file_name: file.into(),
            path: PathBuf::from(format!(r"C:\V\{file}")),
            size: 96 * MIB,
            modified: at(when),
            when: at(when),
            game: game.into(),
            duration_100ns: Some(38 * TICKS_PER_SEC),
            width: 2560,
            height: 1440,
            fps_milli: 120_000,
            title: None,
            starred: false,
            shot: false,
        }
    }

    #[test]
    fn parses_screenshot_names_like_clips() {
        let n = parse_library_name("eldenring_2026-11-05_224512.png");
        assert_eq!(n.game, "eldenring");
        assert_eq!(n.stamp.unwrap().to_string(), "2026-11-05 22:45:12");
        let n = parse_library_name("deep_rock_2026-11-05_224512_3.PNG");
        assert_eq!((n.game.as_str(), n.run), ("deep_rock", Some(3)));
        assert_eq!(
            parse_library_name("eldenring_2026-11-05_224512.mp4").game,
            "eldenring"
        );
        for name in [
            "eldenring_2026-11-05_224512.png.part",
            "eldenring_2026-11-05_224512.jpg",
            "Screenshot 2026.png",
            ".png",
            "€.png",
        ] {
            assert_eq!(parse_library_name(name).game, "unknown", "{name}");
        }
        // The clip parser stays clips only (the shrink policy reads it).
        assert_eq!(
            parse_clip_name("eldenring_2026-11-05_224512.png").game,
            "unknown"
        );
    }

    #[test]
    fn screenshot_strings() {
        let mut c = clip(
            "eldenring_2026-11-06_224512.png",
            "2026-11-06 22:45:12",
            "eldenring",
        );
        c.shot = true;
        c.size = 740 * 1024;
        assert_eq!(display_title(&c), "eldenring_2026-11-06_224512");
        assert_eq!(card_meta(&c, "Elden Ring"), "Screenshot · 22:45 · 740 KB");
        c.size = 3 * MIB + 5;
        assert_eq!(card_meta(&c, "Elden Ring"), "Screenshot · 22:45 · 3 MB");
        assert_eq!(fmt_shot_size(1), "1 KB");
        assert_eq!(fmt_shot_size(0), "0 KB");
        assert_eq!(
            shot_meta(&c, "Elden Ring", d("2026-11-06"), (2560, 1440)),
            "Elden Ring · today 22:45 · 2560×1440 · 3 MB"
        );
        assert_eq!(
            shot_meta(&c, "Elden Ring", d("2026-11-07"), (0, 0)),
            "Elden Ring · yesterday 22:45 · 3 MB"
        );
        let min = 60 * TICKS_PER_SEC;
        assert_eq!(summary_with_shots(8, 0, 20 * min), "8 clips · 20 min");
        assert_eq!(
            summary_with_shots(8, 3, 20 * min),
            "8 clips · 3 screenshots · 20 min"
        );
        assert_eq!(
            summary_with_shots(1, 1, 2 * min),
            "1 clip · 1 screenshot · 2 min"
        );
        assert_eq!(summary_with_shots(0, 3, 0), "3 screenshots");
        assert_eq!(summary_with_shots(0, 1, 0), "1 screenshot");
    }

    #[test]
    fn parses_plain_clip_names() {
        let n = parse_clip_name("eldenring_2026-11-05_224512.mp4");
        assert_eq!(n.game, "eldenring");
        assert_eq!(n.stamp.unwrap().to_string(), "2026-11-05 22:45:12");
        assert!(!n.emergency && !n.recovered && !n.trim);
        assert_eq!(n.run, None);
        assert_eq!(parse_clip_name("ELDEN_2026-11-05_224512.MP4").game, "ELDEN");
    }

    #[test]
    fn parses_tags_runs_and_games_with_underscores() {
        let e = parse_clip_name("deep_rock_2026-11-05_183310_emergency_2.mp4");
        assert!(e.emergency);
        assert_eq!(e.game, "deep_rock");
        assert_eq!(e.run, Some(2));
        assert!(!parse_clip_name("deep_rock_2026-11-05_183310_emergency.mp4").trim);

        assert_eq!(
            parse_clip_name("valorant_2026-11-05_211903_3.mp4").run,
            Some(3)
        );
        let t = parse_clip_name("valorant_2026-11-05_211903_trim_2.mp4");
        assert!(t.trim);
        assert_eq!(t.run, None, "the trim's number is not a run");
        let t = parse_clip_name("valorant_2026-11-05_211903_3_trim.mp4");
        assert!(t.trim);
        assert_eq!(t.run, Some(3));
        let tt = parse_clip_name("elden_2026-11-05_224500_trim_trim.mp4");
        assert!(tt.trim);
        assert_eq!(tt.game, "elden");
        // Multi-run emergency with a collision: `_emergency_2_1`.
        let m = parse_clip_name("game_2026-11-06_120000_emergency_2_1.mp4");
        assert!(m.emergency);
        assert_eq!(m.run, Some(1));
    }

    #[test]
    fn recovered_and_foreign_names() {
        let r = parse_clip_name("recovered_2026-11-04_101010.mp4");
        assert!(r.recovered);
        assert_eq!(r.game, "recovered");
        assert!(parse_clip_name("recovered_2026-11-04_101010_2.mp4").recovered);

        for name in [
            "My video.MP4",
            "eldenring_2026-11-05_224512 (1).mp4",
            "eldenring_2026-11-05_224512_final.mp4",
            "_2026-11-05_224512.mp4",
            "eldenring_2026-11-05_2245.mp4",
            "eldenring_2026-11-05_224512.mkv",
            "eldenring_2026-11-05_224512.part.mp4",
            "",
            ".mp4",
        ] {
            let n = parse_clip_name(name);
            assert_eq!(n.game, "unknown", "{name}");
            assert_eq!(n.stamp, None, "{name}");
        }
    }

    #[test]
    fn odd_names_never_panic() {
        let n = parse_clip_name("ゲーム_2026-11-05_224512.mp4");
        assert_eq!(n.game, "ゲーム");
        assert!(n.stamp.is_some());
        // Multi-byte right before the extension must not split a char.
        assert_eq!(parse_clip_name("ab€").game, "unknown");
        assert_eq!(parse_clip_name("€.mp4").game, "unknown");
        let long = format!("{}_2026-11-05_224512.mp4", "x".repeat(300));
        assert_eq!(parse_clip_name(&long).game.len(), 300);
        // Digits that are not a real date still match, with no stamp.
        let bad = parse_clip_name("game_2026-13-45_256199.mp4");
        assert_eq!(bad.game, "game");
        assert_eq!(bad.stamp, None);
        assert_eq!(
            parse_clip_name("game_2026-11-05_224512_99999999999.mp4").game,
            "unknown"
        );
    }

    #[test]
    fn visible_filters_queries_and_orders_newest_first() {
        let mut clips = vec![
            clip(
                "eldenring_2026-11-05_224512.mp4",
                "2026-11-05 22:45:12",
                "eldenring",
            ),
            clip(
                "valorant_2026-11-05_211903.mp4",
                "2026-11-05 21:19:03",
                "valorant",
            ),
            clip(
                "eldenring_2026-11-06_101010.mp4",
                "2026-11-06 10:10:10",
                "eldenring",
            ),
        ];
        clips[1].starred = true;
        clips[1].title = Some("Ace on Bind".into());
        let names = |k: &str| match k {
            "eldenring" => "Elden Ring".to_string(),
            _ => display_game_fallback(k),
        };
        assert_eq!(visible(&clips, &Filter::All, "", &names), vec![2, 0, 1]);
        assert_eq!(visible(&clips, &Filter::Starred, "", &names), vec![1]);
        assert_eq!(
            visible(&clips, &Filter::Game("eldenring".into()), "", &names),
            vec![2, 0]
        );
        assert_eq!(visible(&clips, &Filter::All, "  ACE ", &names), vec![1]);
        assert_eq!(
            visible(&clips, &Filter::All, "elden ring", &names),
            vec![2, 0]
        );
        assert_eq!(visible(&clips, &Filter::All, "211903", &names), vec![1]);
        assert_eq!(visible(&clips, &Filter::All, "   ", &names), vec![2, 0, 1]);
        assert!(visible(&clips, &Filter::All, "nothing", &names).is_empty());
        assert!(visible(&clips, &Filter::Game("zzz".into()), "", &names).is_empty());
    }

    #[test]
    fn groups_by_day_in_order() {
        let clips = vec![
            clip("a_2026-11-06_101010.mp4", "2026-11-06 10:10:10", "a"),
            clip("a_2026-11-05_224512.mp4", "2026-11-05 22:45:12", "a"),
            clip("a_2026-11-05_211903.mp4", "2026-11-05 21:19:03", "a"),
            clip("a_2026-11-01_090000.mp4", "2026-11-01 09:00:00", "a"),
        ];
        let idx = visible(&clips, &Filter::All, "", &display_game_fallback);
        let g = group_by_day(&clips, &idx, d("2026-11-06"));
        assert_eq!(
            g,
            vec![
                DayGroup {
                    label: "Today".into(),
                    items: vec![0]
                },
                DayGroup {
                    label: "Yesterday".into(),
                    items: vec![1, 2]
                },
                DayGroup {
                    label: "Sunday".into(),
                    items: vec![3]
                },
            ]
        );
        assert!(group_by_day(&clips, &[], d("2026-11-06")).is_empty());
        assert!(group_by_day(&clips, &[99], d("2026-11-06")).is_empty());
    }

    #[test]
    fn day_labels() {
        let today = d("2026-11-06");
        assert_eq!(day_label(d("2026-11-06"), today), "Today");
        assert_eq!(day_label(d("2026-11-05"), today), "Yesterday");
        assert_eq!(day_label(d("2026-11-04"), today), "Wednesday");
        assert_eq!(day_label(d("2026-11-03"), today), "Tuesday");
        assert_eq!(day_label(d("2026-10-31"), today), "Saturday");
        assert_eq!(day_label(d("2026-10-30"), today), "Oct 30");
        assert_eq!(day_label(d("2026-11-02"), d("2026-11-12")), "Nov 2");
        assert_eq!(day_label(d("2025-12-30"), today), "Dec 30, 2025");
        // A clock set back: a future day is a plain date, never "Today".
        assert_eq!(day_label(d("2026-11-07"), today), "Nov 7");
    }

    #[test]
    fn game_counts_most_first_then_key() {
        let clips = vec![
            clip("v.mp4", "2026-11-06 10:00:00", "valorant"),
            clip("e1.mp4", "2026-11-06 10:00:00", "eldenring"),
            clip("d.mp4", "2026-11-06 10:00:00", "deeprock"),
            clip("e2.mp4", "2026-11-06 10:00:00", "eldenring"),
            clip("a.mp4", "2026-11-06 10:00:00", "apex"),
        ];
        assert_eq!(
            game_counts(&clips),
            vec![
                ("eldenring".to_string(), 2),
                ("apex".to_string(), 1),
                ("deeprock".to_string(), 1),
                ("valorant".to_string(), 1),
            ]
        );
        assert!(game_counts(&[]).is_empty());
    }

    #[test]
    fn durations_truncate() {
        assert_eq!(fmt_duration(1_670_000_000), "2:47");
        assert_eq!(fmt_duration(38_456_789_000), "1:04:05");
        assert_eq!(fmt_duration(389_999_999), "0:38");
        assert_eq!(fmt_duration(0), "0:00");
        assert_eq!(fmt_duration(-5), "0:00");
    }

    #[test]
    fn totals_sizes_and_summaries() {
        let min = 60 * TICKS_PER_SEC;
        assert_eq!(fmt_total(48 * min), "48 min");
        assert_eq!(
            fmt_total((6 * 60 + 12) * min + 59 * TICKS_PER_SEC),
            "6 h 12 min"
        );
        assert_eq!(fmt_total(60 * min), "1 h");
        assert_eq!(fmt_total(0), "0 min");
        assert_eq!(fmt_total(38 * TICKS_PER_SEC), "38 s");

        assert_eq!(fmt_size(96 * MIB + 1000), "96 MB");
        assert_eq!(fmt_size(GIB - 1), "1023 MB");
        assert_eq!(fmt_size(GIB), "1.0 GB");
        assert_eq!(fmt_size(GIB + GIB / 5 + 1), "1.2 GB");
        assert_eq!(fmt_size(0), "0 MB");
        assert_eq!(fmt_size(u64::MAX), "17179869183.9 GB");

        assert_eq!(summary(1, 2 * min), "1 clip · 2 min");
        assert_eq!(summary(48, (6 * 60 + 12) * min), "48 clips · 6 h 12 min");
        assert_eq!(summary(0, 0), "0 clips · 0 min");
    }

    #[test]
    fn titles_and_meta_lines() {
        let mut c = clip(
            "eldenring_2026-11-06_224512.mp4",
            "2026-11-06 22:45:12",
            "eldenring",
        );
        assert_eq!(display_title(&c), "eldenring_2026-11-06_224512");
        c.title = Some("  ".into());
        assert_eq!(display_title(&c), "eldenring_2026-11-06_224512");
        c.title = Some(" Malenia, first kill ".into());
        assert_eq!(display_title(&c), "Malenia, first kill");

        assert_eq!(card_meta(&c, "Elden Ring"), "Elden Ring · 22:45 · 96 MB");
        assert_eq!(
            player_meta(&c, "Elden Ring", d("2026-11-06")),
            "Elden Ring · today 22:45 · 2560×1440 · 120 fps"
        );
        assert_eq!(
            player_meta(&c, "Elden Ring", d("2026-11-07")),
            "Elden Ring · yesterday 22:45 · 2560×1440 · 120 fps"
        );
        assert_eq!(
            player_meta(&c, "Elden Ring", d("2026-11-09")),
            "Elden Ring · Friday 22:45 · 2560×1440 · 120 fps"
        );
        c.fps_milli = 59_940;
        assert_eq!(
            player_meta(&c, "Elden Ring", d("2026-12-01")),
            "Elden Ring · Nov 6 22:45 · 2560×1440 · 59.94 fps"
        );
        c.width = 0;
        c.height = 0;
        c.fps_milli = 0;
        assert_eq!(
            player_meta(&c, "Elden Ring", d("2026-11-06")),
            "Elden Ring · today 22:45"
        );
    }

    #[test]
    fn fill_text_caps_at_the_window() {
        assert_eq!(fill_text(872, 900), "14:32 of 15:00");
        assert_eq!(fill_text(999, 900), "15:00 of 15:00");
        assert_eq!(fill_text(0, 3600), "0:00 of 60:00");
    }

    #[test]
    fn status_line_names_each_state() {
        let facts = |running, paused, buffered| StatusFacts {
            running,
            paused,
            buffered,
            window: 900,
        };
        assert_eq!(
            status_line(&facts(true, false, 872)),
            (1, "Buffering".into(), "14:32 of 15:00".into())
        );
        assert_eq!(
            status_line(&facts(false, true, 872)),
            (2, "Paused".into(), "· 14:32 buffered".into())
        );
        // A pause wins over a running flag that has not caught up yet.
        assert_eq!(status_line(&facts(true, true, 872)).0, 2);
        assert_eq!(
            status_line(&facts(false, false, 872)),
            (3, "Not recording".into(), String::new())
        );
        // Buffered time never reads past the window.
        assert_eq!(status_line(&facts(false, true, 5000)).2, "· 15:00 buffered");
        assert_eq!(status_line(&facts(true, false, 0)).2, "0:00 of 15:00");
    }

    #[test]
    fn fit_rect_fits_centers_and_evens() {
        assert_eq!(fit_rect((2560, 1440), (1000, 1000)), (0, 219, 1000, 562));
        assert_eq!(fit_rect((1080, 1920), (320, 180)), (110, 0, 100, 180));
        assert_eq!(fit_rect((1000, 563), (1000, 1000)), (0, 219, 1000, 562));
        assert_eq!(fit_rect((1920, 1080), (320, 180)), (0, 0, 320, 180));
        // Odd destination: the size goes even, the offset is not rounded.
        assert_eq!(fit_rect((1920, 1080), (321, 181)), (0, 0, 320, 180));
        assert_eq!(fit_rect((1920, 1080), (320, 183)), (0, 1, 320, 180));
        assert_eq!(fit_rect((0, 1080), (320, 180)), (0, 0, 0, 0));
        assert_eq!(fit_rect((1920, 1080), (0, 180)), (0, 0, 0, 0));
        let (x, y, w, h) = fit_rect((u32::MAX, 1), (u32::MAX, u32::MAX));
        assert_eq!((x, w, h), (0, u32::MAX - 1, 0));
        assert!(y > 0);
    }

    #[test]
    fn game_fallback_names() {
        assert_eq!(display_game_fallback("unknown"), "Unknown app");
        assert_eq!(display_game_fallback("recovered"), "Recovered");
        assert_eq!(display_game_fallback("eldenring"), "Eldenring");
        assert_eq!(display_game_fallback("deep_rock"), "Deep_rock");
        assert_eq!(display_game_fallback("ßtest"), "SStest");
        assert_eq!(display_game_fallback(""), "Unknown app");
    }
}
