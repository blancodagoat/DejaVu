//! Launch stills and the README screenshot, drawn by the real views (tests only).
//!
//! Every scene is set through the setters the live window uses (`HomeView::apply`,
//! `PlayerController::open`, `SettingsView`), then rendered by the software renderer at
//! 1120x680 logical, scale 2.0. The data is the fictional library in the `manifest.json`
//! of the folder `DEJAVU_DEMO_FOOTAGE` names (absolute, or relative to the repo root). The
//! footage is not part of the public tree, so without it these tests print `SKIP`. Nothing
//! here reads a real clip, the config or the registry.
//!
//! Images reach the views through a loader that decodes the footage thumbnails with
//! `imaging::decode_file` and the same `shrink` the live loader uses, and answers at
//! once: the live `Images` worker hands its answers back through the Slint event loop,
//! which the software test platform does not run. The views' own `done` path is the
//! same one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chrono::NaiveDateTime;
use dejavu_core::apps::{AppEntry, AppState, SYSTEM_SOUNDS_KEY};
use dejavu_core::audio_devices::OutputDevice;
use dejavu_core::audio_route::SessionRow;
use dejavu_core::config::{Config, GameProfileCfg, HdrPref, Quality};
use dejavu_core::job_proto::{JobState, WAIT_IDLE};
use dejavu_core::library::{self as lib, ClipRecord};
use dejavu_core::library_store::{clip_key, thumb_id};
use dejavu_win::com::ComGuard;
use dejavu_win::imaging::{self, Rgba, encode_png};
use dejavu_win::player::PlayerEvent;
use dejavu_win::thumbs::ThumbPaths;
use slint::platform::Key;
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use super::apps::AppsInput;
use super::home::{Actions, HomeView};
use super::images::{Loader, Pixels, shrink};
use super::player::{Backend, PlayerController};
use super::settings::{Host, SettingsView};
use super::testkit::{advance, hover, init, key, px, render};
use super::{AppWindow, LibraryVm, PlayerVm, SettingsVm, StatusState};
use crate::autostart::Reading;
use crate::library::{DiskUse, GameRow, Snapshot};
use crate::ui::Command;

const GIB: u64 = 1024 * 1024 * 1024;
/// Logical window size and the scale the stills are drawn at (2240x1360 px).
const W: u32 = 1120;
const H: u32 = 680;
const SCALE: f32 = 2.0;
/// The save folder every still shows.
const SAVE_ROOT: &str = r"D:\Videos\DejaVu";
const BG: [u8; 3] = [0x12, 0x10, 0x0e];
const ACCENT: [u8; 3] = [0xe0, 0x91, 0x3f];
const BORDER: [u8; 3] = [0x2a, 0x25, 0x1f];
const SEC: i64 = 10_000_000;

// Grid geometry, mirrored from home.rs (which keeps it private): rail, padding, gaps.
const RAIL: f32 = 200.0;
const PAD: f32 = 26.0;
const COLUMN_GAP: f32 = 16.0;
const ROW_GAP: f32 = 18.0;
const GROUP_GAP: f32 = 22.0;
const HEADER: f32 = 27.0;
const TEXT_BLOCK: f32 = 43.0;
const ABOVE_LIST: f32 = 40.0 + 22.0 + 32.0 + 20.0;
const TILES: usize = 12;

/// The footage folder `DEJAVU_DEMO_FOOTAGE` names, relative to the repo root unless absolute.
pub fn footage_dir() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("DEJAVU_DEMO_FOOTAGE")?);
    if p.is_absolute() {
        return Some(p);
    }
    Some(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(p),
    )
}

/// `m:ss` or `h:mm:ss` to seconds.
fn parse_len(s: &str) -> i64 {
    s.split(':')
        .fold(0, |t, p| t * 60 + p.parse::<i64>().unwrap())
}

/// One clip of the manifest.
pub struct DemoClip {
    pub file: String,
    pub key: String,
    pub game: String,
    pub secs: i64,
    pub starred: bool,
}

/// The fictional library, laid out the way the live app lays out its data folder.
pub struct Demo {
    pub now: NaiveDateTime,
    pub snap: Snapshot,
    pub clips: Vec<DemoClip>,
    names: HashMap<String, String>,
}

impl Demo {
    pub fn has_footage(footage: &Path) -> bool {
        footage.join("manifest.json").is_file()
    }

    /// Reads `manifest.json` in `footage` and copies its thumbnails and icons into
    /// `scratch` as `thumbs\<thumb_id>.jpg` and `.strip.jpg`, `library\icons\<key>.png`
    /// and `library\library.json`. Panics on a malformed manifest.
    pub fn load(footage: &Path, scratch: &Path) -> Demo {
        let text = std::fs::read_to_string(footage.join("manifest.json")).expect("manifest");
        let m: serde_json::Value = serde_json::from_str(&text).expect("manifest json");
        let ts = |s: &str| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").unwrap();
        let now = ts(m["now"].as_str().unwrap());
        let thumbs_dir = scratch.join("thumbs");
        let icons_dir = scratch.join("library").join("icons");
        std::fs::create_dir_all(&thumbs_dir).unwrap();
        std::fs::create_dir_all(&icons_dir).unwrap();

        let mut names = HashMap::new();
        let mut icon_of = HashMap::new();
        for g in m["games"].as_array().unwrap() {
            let slug = g["slug"].as_str().unwrap().to_string();
            names.insert(slug.clone(), g["name"].as_str().unwrap().to_string());
            let dest = icons_dir.join(format!("{slug}.png"));
            std::fs::copy(footage.join(g["icon"].as_str().unwrap()), &dest).unwrap();
            icon_of.insert(slug, dest);
        }
        let library = serde_json::json!({ "games": names });
        std::fs::write(
            scratch.join("library").join("library.json"),
            serde_json::to_string_pretty(&library).unwrap(),
        )
        .unwrap();

        let mut records = Vec::new();
        let mut clips = Vec::new();
        let mut thumbs = HashMap::new();
        for c in m["clips"].as_array().unwrap() {
            let file = c["file"].as_str().unwrap().to_string();
            let stem = file.trim_end_matches(".mp4");
            let size = c["size_bytes"].as_u64().unwrap();
            let id = thumb_id(&file, size, c["modified_ms"].as_i64().unwrap());
            let paths = ThumbPaths::in_dir(&thumbs_dir, &id);
            std::fs::copy(
                footage.join("thumbs").join(format!("{stem}.jpg")),
                &paths.poster,
            )
            .unwrap();
            std::fs::copy(
                footage.join("thumbs").join(format!("{stem}.strip.jpg")),
                &paths.strip,
            )
            .unwrap();
            let key = clip_key(&file);
            thumbs.insert(key.clone(), paths);
            let when = ts(c["saved_at"].as_str().unwrap());
            let secs = parse_len(c["display_duration"].as_str().unwrap());
            records.push(ClipRecord {
                file_name: file.clone(),
                path: PathBuf::from(SAVE_ROOT).join(&file),
                size,
                modified: when,
                when,
                game: c["game"].as_str().unwrap().to_string(),
                duration_100ns: Some(secs * SEC),
                width: 1920,
                height: 1080,
                fps_milli: 60_000,
                title: c["title"].as_str().map(str::to_string),
                starred: c["starred"].as_bool().unwrap(),
                shot: false,
            });
            clips.push(DemoClip {
                file,
                key,
                game: c["game"].as_str().unwrap().to_string(),
                secs,
                starred: c["starred"].as_bool().unwrap(),
            });
        }
        let games = lib::game_counts(&records)
            .into_iter()
            .map(|(key, count)| GameRow {
                name: names[&key].clone(),
                icon: icon_of.get(&key).cloned(),
                key,
                count,
                renamed_from: None,
            })
            .collect();
        let snap = Snapshot {
            root: PathBuf::from(SAVE_ROOT),
            disk: DiskUse {
                clip_bytes: records.iter().map(|c| c.size).sum(),
                free_bytes: Some(412 * GIB),
                total_bytes: Some(1000 * GIB),
            },
            clips: records,
            games,
            error: None,
            thumbs,
        };
        Demo {
            now,
            snap,
            clips,
            names,
        }
    }

    pub fn name(&self, game: &str) -> String {
        self.names
            .get(game)
            .cloned()
            .unwrap_or_else(|| "Unknown app".into())
    }
}

/// A loader that decodes at once (see the module notes).
fn loader() -> Loader {
    Rc::new(|path, max, done| {
        let px = imaging::decode_file(&path).ok().map(|img| {
            let img = shrink(&img, max);
            let mut buf = Pixels::new(img.width, img.height);
            buf.make_mut_bytes().copy_from_slice(&img.pixels);
            buf
        });
        done(px);
    })
}

/// A player backend that does nothing: the stills never play, open or write a file.
struct Nop;

impl Backend for Nop {
    fn open(&mut self, _: &Path) {}
    fn play(&mut self) {}
    fn pause(&mut self) {}
    fn seek(&mut self, _: i64) {}
    fn step(&mut self, _: i32) {}
    fn set_volume(&mut self, _: f64) {}
    fn set_muted(&mut self, _: bool) {}
    fn close(&mut self) {}
    fn place(&mut self, _: (i32, i32, u32, u32), _: bool) {}
    fn delete(&mut self, _: &Path, _: bool) {}
    fn set_star(&mut self, _: &str, _: bool) {}
    fn set_title(&mut self, _: &str, _: Option<String>) {}
    fn reveal(&mut self, _: &Path) {}
    fn copy(&mut self, _: &Path) -> Result<(), String> {
        Ok(())
    }
    fn audio_changed(&mut self, _: f64, _: bool) {}
    fn load_keys(&mut self, _: &Path) {}
    fn trim(&mut self, _: &Path, _: i64, _: i64) -> bool {
        true
    }
    fn set_open_clip(&mut self, _: Option<&Path>) {}
}

fn ss(s: &str) -> SharedString {
    s.into()
}

/// The title bar as the live status feed writes it: buffering, the fill, a fictional
/// game and the codec (AV1 on this PC's hardware encoder).
fn title_bar(ui: &AppWindow, game: &str) {
    ui.set_status_state(StatusState::Buffering);
    ui.set_status_text(ss("Buffering"));
    ui.set_status_detail(ss("14:32 of 15:00"));
    ui.set_game_text(format!("{game} detected").into());
    ui.set_codec_text(ss("AV1 High"));
    ui.set_save_label(ss("Save last 15 min"));
    ui.set_keys(ModelRc::new(VecModel::from(vec![ss("Alt"), ss("F10")])));
}

/// Draws the window at 2240x1360, twice with the clock moved between, so the first
/// frame lays out and creates rows and the second shows what they asked for.
fn frame(ui: &AppWindow) -> Rgba {
    let _ = render(ui.window(), W * 2, H * 2, SCALE);
    advance(250);
    render(ui.window(), W * 2, H * 2, SCALE)
}

fn out_dir(sub: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/launch")
        .join(sub);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write_png(path: &Path, img: &Rgba) {
    std::fs::write(path, encode_png(img).expect("png encode")).expect("png write");
}

fn count(img: &Rgba, rgb: [u8; 3], x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            if px(img, x, y) == rgb {
                n += 1;
            }
        }
    }
    n
}

/// The home screen and the player on one window, as the live window holds them.
struct Stage {
    ui: AppWindow,
    home: HomeView,
    player: PlayerController,
    card_w: f32,
}

impl Stage {
    fn new(demo: &Demo) -> Stage {
        init();
        let ui = AppWindow::new().unwrap();
        title_bar(&ui, &demo.name(&demo.clips[0].game));
        ui.show().unwrap();
        let mut home = HomeView::with_parts(&ui, loader(), Actions::none());
        let mut player = PlayerController::with_parts(&ui, Box::new(Nop), loader(), (0.8, false));
        player.set_today(demo.now.date());
        let _ = render(ui.window(), W, H, 1.0);
        home.set_columns_for(W as f32);
        let names = |k: &str| demo.name(k);
        home.apply(&demo.snap, &names, demo.now);
        home.note_saved(&[demo.snap.clips[0].path.clone()]);
        let card_w = ui.global::<LibraryVm>().get_card_width();
        Stage {
            ui,
            home,
            player,
            card_w,
        }
    }

    /// Card `n` of the first row, in logical px: (x, y, w, h) of the poster.
    fn first_row(&self, n: usize) -> (f32, f32, f32, f32) {
        let x = RAIL + PAD + n as f32 * (self.card_w + COLUMN_GAP);
        // The first day header sits above the first row.
        (
            x,
            ABOVE_LIST + HEADER,
            self.card_w,
            self.card_w * 9.0 / 16.0,
        )
    }

    /// Every card whose poster lies wholly in the window, by clip key, in output px,
    /// from the grid formula (columns and gaps as home.rs lays it out).
    fn cards(&self, demo: &Demo, scale: f32) -> serde_json::Value {
        let cols = 4usize;
        let ch = self.card_w * 9.0 / 16.0;
        let mut out = serde_json::Map::new();
        let mut y = ABOVE_LIST;
        let mut day = None;
        let mut i = 0;
        while i < demo.clips.len() {
            let d = demo.snap.clips[i].when.date();
            if day != Some(d) {
                y += if day.is_some() { GROUP_GAP } else { 0.0 } + HEADER;
                day = Some(d);
            }
            let end = (i..demo.clips.len())
                .take(cols)
                .take_while(|&j| demo.snap.clips[j].when.date() == d)
                .last()
                .unwrap()
                + 1;
            for (c, j) in (i..end).enumerate() {
                let x = RAIL + PAD + c as f32 * (self.card_w + COLUMN_GAP);
                if y + ch <= H as f32 {
                    out.insert(
                        demo.clips[j].key.clone(),
                        serde_json::json!([
                            (x * scale).round(),
                            (y * scale).round(),
                            (self.card_w * scale).round(),
                            (ch * scale).round()
                        ]),
                    );
                }
            }
            let last_of_day = end >= demo.clips.len() || demo.snap.clips[end].when.date() != d;
            y += ch + TEXT_BLOCK + if last_of_day { 0.0 } else { ROW_GAP };
            i = end;
        }
        serde_json::Value::Object(out)
    }

    fn well(&self, scale: f32) -> serde_json::Value {
        let vm = self.ui.global::<PlayerVm>();
        serde_json::json!([
            (vm.get_vx() * scale).round(),
            (vm.get_vy() * scale).round(),
            (vm.get_vw() * scale).round(),
            (vm.get_vh() * scale).round()
        ])
    }

    /// Opens clip `n` of the manifest in the player with its keyframes, `pos` seconds in.
    fn open(&mut self, demo: &Demo, n: usize, pos: f64) {
        let c = &demo.clips[n];
        let path = demo.snap.clips[n].path.clone();
        self.player.open(&c.file, &demo.snap);
        self.player.on_event(PlayerEvent::Loaded {
            duration_100ns: c.secs * SEC,
            width: 1920,
            height: 1080,
        });
        self.player.on_event(PlayerEvent::Time {
            position_100ns: (pos * SEC as f64) as i64,
            playing: false,
        });
        let grid = (0..c.secs).map(|s| s * SEC).collect();
        self.player.keys_loaded(&path, Ok((c.secs * SEC, grid)));
        let _ = frame(&self.ui);
    }

    fn at(&mut self, pos: f64) {
        self.player.on_event(PlayerEvent::Time {
            position_100ns: (pos * SEC as f64) as i64,
            playing: false,
        });
    }
}

/// A Settings host with fictional apps and a game profile with HDR on.
struct DemoHost {
    config: Config,
    apps: AppsInput,
}

impl Host for DemoHost {
    fn config(&self) -> Config {
        self.config.clone()
    }
    fn fps_choices(&self) -> Vec<u32> {
        vec![30, 60, 90, 120, 144]
    }
    fn elevated(&self) -> bool {
        false
    }
    fn window_target(&self) -> isize {
        0
    }
    fn checking_updates(&self) -> bool {
        false
    }
    fn startup(&self) -> Option<Reading> {
        Some(Reading {
            seq: 1,
            enabled: true,
        })
    }
    fn refresh_startup(&self) {}
    fn list_capture(&self) {}
    fn run(&self, _: Command) {}
    fn rename_game(&self, _: String, _: Option<String>) {}
    fn report_problem(&self) {}
    fn report_github(&self) {}
    fn icon(&self, _: &Path) -> Option<Image> {
        None
    }
    fn shrink(&self) -> Option<(bool, u32, u64, bool)> {
        Some((true, 12, 3 * GIB, false))
    }
    fn set_shrink(&self, _: bool) {}
    fn shrink_available(&self) -> bool {
        true
    }
    fn hdr_available(&self) -> bool {
        true
    }
    fn apps(&self) -> AppsInput {
        self.apps.clone()
    }
}

/// Fictional apps playing now (their names are recorded in NAMES.md), Windows sounds
/// and a Discord client.
fn playing_apps(game: &str) -> AppsInput {
    let rows = [
        ("lumenwave", "Lumenwave", 0.62f32),
        ("tidebrowse", "Tidebrowse", 0.31),
        (game, "Vantro Rally", 0.8),
        (SYSTEM_SOUNDS_KEY, "Windows sounds", 0.04),
        ("discord", "Discord", 0.2),
    ];
    let mut snap = dejavu_win::sessions::AppsSnapshot::default();
    for (k, title, peak) in rows {
        snap.sessions.push(SessionRow {
            pid: 10,
            key: k.to_string(),
            active: true,
            system_sounds: k == SYSTEM_SOUNDS_KEY,
            multi_process: false,
            device: "{d}".into(),
            on_default: true,
        });
        snap.peaks.insert(k.to_string(), peak);
        snap.titles.insert(k.to_string(), title.to_string());
    }
    let mut input = AppsInput {
        snapshot: std::sync::Arc::new(snap),
        ..AppsInput::default()
    };
    // One app on its own track.
    input.map.apps.insert(
        "lumenwave".into(),
        AppEntry {
            state: AppState::Own,
            pinned: false,
            title: Some("Lumenwave".into()),
        },
    );
    input.game = Some(game.to_string());
    input
}

struct Settings {
    ui: AppWindow,
    view: SettingsView,
    _host: Rc<DemoHost>,
    _stage: Stage,
}

fn settings_stage(demo: &Demo) -> Settings {
    let stage = Stage::new(demo);
    let mut config = Config::defaults(PathBuf::from(SAVE_ROOT));
    config.capture_target = r"\\.\DISPLAY1".into();
    config.record_hdr = true;
    config.game_profiles.insert(
        "vantro".into(),
        GameProfileCfg {
            fps: Some(120),
            quality: Some(Quality::High),
            hdr: HdrPref::On,
        },
    );
    let host = Rc::new(DemoHost {
        config,
        apps: playing_apps("vantro"),
    });
    let ui = stage.ui.clone_strong();
    let view = SettingsView::with_host(&ui, host.clone());
    view.opened();
    view.capture_listed(
        vec![
            ("Main display".into(), r"\\.\DISPLAY1".into()),
            ("Side display".into(), r"\\.\DISPLAY2".into()),
        ],
        vec![(0x1234, "Vantro Rally".into())],
    );
    view.refresh();
    view.outputs_listed(vec![
        OutputDevice {
            id: "{headset}".into(),
            name: "Headset".into(),
            is_default: true,
        },
        OutputDevice {
            id: "{speakers}".into(),
            name: "Desk speakers".into(),
            is_default: false,
        },
    ]);
    view.set_games(&demo.snap.games);
    ui.set_view(2);
    Settings {
        ui,
        view,
        _host: host,
        _stage: stage,
    }
}

/// Collects scenes: writes each PNG and its `layout.json` entry.
struct Scenes {
    dir: PathBuf,
    layout: serde_json::Map<String, serde_json::Value>,
}

impl Scenes {
    fn new() -> Scenes {
        Scenes {
            dir: out_dir("stills"),
            layout: serde_json::Map::new(),
        }
    }

    fn put(
        &mut self,
        name: &str,
        img: &Rgba,
        well: Option<serde_json::Value>,
        cards: Option<serde_json::Value>,
        cursor: Vec<(f32, f32)>,
    ) {
        assert_eq!((img.width, img.height), (W * 2, H * 2), "{name} size");
        write_png(&self.dir.join(format!("{name}.png")), img);
        let cursor: Vec<_> = cursor
            .into_iter()
            .map(|(x, y)| serde_json::json!([(x * SCALE).round(), (y * SCALE).round()]))
            .collect();
        self.layout.insert(
            name.to_string(),
            serde_json::json!({
                "well": well,
                "cards": cards,
                "cursor": cursor,
            }),
        );
    }

    fn finish(self) {
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(self.layout)).unwrap();
        std::fs::write(self.dir.join("layout.json"), text).unwrap();
    }
}

fn skip_or_load(scratch_name: &str) -> Option<Demo> {
    let Some(footage) = footage_dir() else {
        println!("SKIP: DEJAVU_DEMO_FOOTAGE is not set (the footage folder)");
        return None;
    };
    if !Demo::has_footage(&footage) {
        println!(
            "SKIP: no manifest in {} (Task 4 makes the footage)",
            footage.display()
        );
        return None;
    }
    let scratch = out_dir(scratch_name);
    Some(Demo::load(&footage, &scratch))
}

#[test]
#[ignore = "launch"]
fn launch_stills() {
    let _com = ComGuard::mta();
    let Some(demo) = skip_or_load("scratch-stills") else {
        return;
    };
    let mut s = Scenes::new();
    let mut st = Stage::new(&demo);
    let ui_w = st.ui.window().size();
    assert_eq!((ui_w.width, ui_w.height), (W, H));

    // 1 home: all three day groups, the newest card with New, card 1 selected.
    key(st.ui.window(), Key::RightArrow);
    let img = frame(&st.ui);
    let (cx, cy, cw, ch) = st.first_row(1);
    assert_eq!(
        st.ui.global::<LibraryVm>().get_selected_key().as_str(),
        demo.clips[1].key
    );
    assert_eq!(px(&img, 100 * 2, 400 * 2), BG, "rail bg");
    let ring = count(
        &img,
        ACCENT,
        (cx * SCALE) as u32,
        ((cy - 6.0) * SCALE) as u32,
        ((cx + cw) * SCALE) as u32,
        (cy * SCALE) as u32,
    );
    assert!(ring > 200, "selection ring above card 1 ({ring})");
    for n in 0..4 {
        let (x, y, w, h) = st.first_row(n);
        let p = px(
            &img,
            ((x + w / 2.0) * SCALE) as u32,
            ((y + h / 2.0) * SCALE) as u32,
        );
        assert!(p != BG && p != BORDER, "card {n} shows a poster, got {p:?}");
    }
    let rows = st.ui.global::<LibraryVm>().get_rows();
    let newest = slint::Model::row_data(&rows, 1).unwrap();
    assert!(
        slint::Model::row_data(&newest.cards, 0).unwrap().is_new,
        "the newest card carries New"
    );
    let cards = st.cards(&demo, SCALE);
    s.put(
        "home",
        &img,
        None,
        Some(cards.clone()),
        vec![(cx + cw / 2.0, cy + ch / 2.0)],
    );

    // 2 hover-0 .. hover-11: the pointer across card 0, one tile at a time.
    let (x0, y0, w0, h0) = st.first_row(0);
    let mut hovers: Vec<Rgba> = Vec::new();
    for i in 0..TILES {
        let (hx, hy) = (x0 + w0 * (i as f32 + 0.5) / TILES as f32, y0 + h0 / 2.0);
        hover(st.ui.window(), hx, hy);
        let img = frame(&st.ui);
        s.put(
            &format!("hover-{i}"),
            &img,
            None,
            Some(cards.clone()),
            vec![(hx, hy)],
        );
        hovers.push(img);
    }
    let region = |img: &Rgba| {
        let mut v = Vec::new();
        for y in ((y0 + 4.0) * SCALE) as u32..((y0 + h0 - 4.0) * SCALE) as u32 {
            for x in ((x0 + 4.0) * SCALE) as u32..((x0 + w0 - 4.0) * SCALE) as u32 {
                v.extend_from_slice(&px(img, x, y));
            }
        }
        v
    };
    let tiles: Vec<Vec<u8>> = hovers.iter().map(region).collect();
    for i in 1..TILES {
        assert!(
            tiles[i] != tiles[i - 1],
            "tile {i} differs from tile {}",
            i - 1
        );
    }
    hover(st.ui.window(), 100.0, 400.0);

    // 3 starred and game: the rail filters.
    let vm = st.ui.global::<LibraryVm>();
    vm.invoke_pick(1, "".into());
    let img = frame(&st.ui);
    assert_eq!(vm.get_filter_kind(), 1);
    s.put("starred", &img, None, Some(st.cards(&demo, SCALE)), vec![]);
    vm.invoke_pick(2, "glimmerhop".into());
    let img = frame(&st.ui);
    assert_eq!(vm.get_title(), "Glimmerhop");
    s.put("game", &img, None, Some(st.cards(&demo, SCALE)), vec![]);
    vm.invoke_pick(0, "".into());

    // 6 shrink on a card (stage 3's job text).
    st.home
        .set_job(&demo.clips[0].key, Some(&JobState::Running { pct: 42 }));
    st.home
        .set_job(&demo.clips[2].key, Some(&JobState::Waiting(WAIT_IDLE)));
    let img = frame(&st.ui);
    let bottom = ((cy + ch) * SCALE) as u32 - 1;
    let (ax, _, aw, _) = st.first_row(0);
    let done = ((ax + aw * 0.42 - 4.0) * SCALE) as u32;
    assert_eq!(px(&img, done, bottom), ACCENT, "job bar at 42 %");
    let row = vm.get_rows();
    let first = slint::Model::row_data(&row, 1).unwrap();
    assert_eq!(
        slint::Model::row_data(&first.cards, 0).unwrap().job,
        "Re-encoding 42%"
    );
    s.put("shrink", &img, None, Some(st.cards(&demo, SCALE)), vec![]);
    st.home.set_job(&demo.clips[0].key, None);
    st.home.set_job(&demo.clips[2].key, None);

    // 4 player: clip 0 open with its game's clips listed.
    st.open(&demo, 0, 48.0);
    let img = frame(&st.ui);
    assert_eq!(st.ui.get_view(), 1);
    let well = st.well(SCALE);
    let ui2 = st.ui.clone_strong();
    let pvm = ui2.global::<PlayerVm>();
    assert_eq!(pvm.get_list_title().as_str(), "Vantro Rally");
    assert_eq!(pvm.get_list_count().as_str(), "3 clips");
    let (vx, vy, vw, vh) = (pvm.get_vx(), pvm.get_vy(), pvm.get_vw(), pvm.get_vh());
    s.put(
        "player",
        &img,
        Some(well.clone()),
        None,
        vec![(vx + vw / 2.0, vy + vh / 2.0)],
    );

    // 5 trim-0 .. trim-5: I and O through the keys; the readout is the snapped start.
    let steps = [
        (None, "0:00", "2:31"),
        (Some(('i', 20.5)), "0:20", "2:31"),
        (Some(('i', 42.3)), "0:42", "2:31"),
        (Some(('O', 100.0)), "0:42", "1:40"),
        (Some(('O', 80.7)), "0:42", "1:20"),
        (Some(('i', 35.6)), "0:35", "1:20"),
    ];
    for (n, (press, rin, rout)) in steps.into_iter().enumerate() {
        if let Some((k, at)) = press {
            st.at(at);
            key(st.ui.window(), k);
        }
        let img = frame(&st.ui);
        assert_eq!(pvm.get_readout_in().as_str(), rin, "trim-{n} in");
        assert_eq!(pvm.get_readout_out().as_str(), rout, "trim-{n} out");
        let by = st.ui.get_player_trim_bar_y();
        let cursor = vec![
            (st.ui.get_player_trim_left_x(), by + 12.0),
            (st.ui.get_player_trim_right_x(), by + 12.0),
        ];
        s.put(&format!("trim-{n}"), &img, Some(well.clone()), None, cursor);
    }

    // 6 shrink in the player.
    st.player
        .set_job(&demo.clips[0].key, Some(&JobState::Running { pct: 42 }));
    let img = frame(&st.ui);
    s.put("shrink-player", &img, Some(well), None, vec![]);

    // 8 Settings, and its Audio page.
    let set = settings_stage(&demo);
    let img = frame(&set.ui);
    s.put("settings", &img, None, None, vec![]);
    let svm = set.ui.global::<SettingsVm>();
    // The Audio heading stays in view with the Discord control under it.
    let y = (set.ui.get_settings_audio_y() + 32.0).max(0.0);
    svm.set_viewport_y(-y);
    let img = frame(&set.ui);
    let (dy, vis) = (
        set.ui.get_settings_discord_y(),
        set.ui.get_settings_visible_height(),
    );
    assert!(
        dy >= y && dy + 90.0 <= y + vis,
        "Discord row in view (row {dy}, scroll {y}, visible {vis})"
    );
    // Off by default, and the one Discord control is the switch (no client rows listed).
    assert!(!set.ui.global::<SettingsVm>().get_audio().discord_own);
    assert!(
        set.ui.get_settings_audio_y() > 300.0,
        "Audio is below Recording"
    );
    s.put("settings-audio", &img, None, None, vec![]);

    // 9 Settings: the HDR and profile controls of a game.
    svm.invoke_toggle_profile("vantro".into());
    let _ = frame(&set.ui);
    let content = set.ui.get_settings_content_height();
    let visible = set.ui.get_settings_visible_height();
    svm.set_viewport_y(-(content - visible - 330.0));
    let img = frame(&set.ui);
    assert_eq!(px(&img, 1000 * 2, 70 * 2), BG);
    s.put("settings-profiles", &img, None, None, vec![]);
    let _ = &set.view;

    s.finish();
}

#[test]
#[ignore = "launch"]
fn readme_screenshot() {
    let _com = ComGuard::mta();
    let Some(demo) = skip_or_load("scratch-shot") else {
        return;
    };
    let st = Stage::new(&demo);
    let _ = render(st.ui.window(), W, H, 1.0);
    advance(250);
    let img = render(st.ui.window(), W, H, 1.0);
    assert_eq!((img.width, img.height), (W, H));
    assert_eq!(px(&img, 100, 400), BG, "rail bg");
    let ring = count(&img, ACCENT, 220, 130, 440, 145);
    assert!(ring > 100, "selection ring ({ring})");
    let png = encode_png(&img).unwrap();
    assert!(png.len() <= 400 * 1024, "screenshot is {} bytes", png.len());
    let out = out_dir(".").join("screenshot.png");
    std::fs::write(&out, &png).unwrap();
    if std::env::var("DEJAVU_WRITE_SCREENSHOT").as_deref() == Ok("1") {
        let dest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/screenshot.png");
        std::fs::write(dest, &png).unwrap();
    }
}

#[test]
#[ignore = "footage"]
fn the_manifest_becomes_a_library() {
    let Some(footage) = footage_dir() else {
        println!("SKIP: DEJAVU_DEMO_FOOTAGE is not set (the footage folder)");
        return;
    };
    assert!(
        Demo::has_footage(&footage),
        "no manifest in {}",
        footage.display()
    );
    let scratch = std::env::temp_dir().join(format!("dejavu-demo-{}", std::process::id()));
    let demo = Demo::load(&footage, &scratch);
    let s = &demo.snap;
    assert_eq!(s.clips.len(), 14);
    assert_eq!(s.games.len(), 6);
    assert_eq!(s.root, PathBuf::from(SAVE_ROOT));
    assert!(
        s.clips.windows(2).all(|w| w[0].when >= w[1].when),
        "newest first"
    );
    assert_eq!(demo.now.to_string(), "2026-11-06 21:50:00");
    assert!(demo.clips[0].starred && demo.clips[0].secs == 151);
    for c in &s.clips {
        let t = &s.thumbs[&clip_key(&c.file_name)];
        assert!(t.poster.is_file() && t.strip.is_file(), "{}", c.file_name);
        assert!(t.poster.starts_with(&scratch), "thumbs live under scratch");
    }
    for g in &s.games {
        assert!(g.icon.as_ref().unwrap().is_file());
    }
    assert!(scratch.join("library").join("library.json").is_file());
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn lengths_parse() {
    assert_eq!(parse_len("2:31"), 151);
    assert_eq!(parse_len("1:02:03"), 3723);
}
