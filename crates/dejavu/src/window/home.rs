//! The library home: what the rail and the grid show, built from a library `Snapshot`.
//!
//! Slint thread only. The view owns the selection, the filter, the query, the columns
//! and the poster cache; the markup (`ui/home.slint`, `ui/rail.slint`) only draws the
//! rows it is given and reports keys and clicks back through `LibraryVm`.
//!
//! Rows are a flat model: a header row per day, then rows of up to `columns` cards.
//! The list is virtualized, so a row exists only while it is in view, and a new row
//! asks for its posters (`row-shown`). Decoded posters live in an LRU of 200; one that
//! falls out of it is cleared from its row too, so memory stays bounded however far the
//! user scrolls.
//!
//! Hover preview: a card the pointer comes onto (or the keyboard preview starts on)
//! asks for its thumbnail strip, decoded once on the images worker; the markup scrubs
//! its tiles. Decoded strips live in an LRU of 24 and, like posters, leave their card
//! when they fall out. No video is decoded for a hover.
//!
//! Screenshots (`ClipRecord::shot`) are cards like clips: their poster is the PNG itself,
//! decoded on the images worker at the poster size, and they have no strip.
//!
//! Borrow rule: nothing calls the loader or an action while `Inner` is borrowed, so a
//! loader that answers at once (the tests' does) never re-enters a borrow.

use dejavu_core::job_proto::{JobState, job_fraction, job_text};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDateTime;
use dejavu_core::config::Config;
use dejavu_core::image_math::{TILE, TILES};
use dejavu_core::library::{self as lib, Filter};
use dejavu_core::library_store::clip_key;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::images::{LoadFn, Loader, Pixels};
use super::{AppWindow, ClipCard, GameItem, HomeRow, LibraryVm};
use crate::library::{LibEvent, Snapshot};

/// Decoded posters kept on the Slint side.
const POSTER_CACHE: usize = 200;
/// Posters are made at 480x270; a card is about 205 to 240 px wide, so this covers 2x.
const POSTER_MAX: (u32, u32) = (480, 270);
/// Decoded hover strips kept on the Slint side (one is 3840x180, about 2.6 MB).
const STRIP_CACHE: usize = 24;
/// The strip as it is saved: `TILES` tiles of `TILE`, decoded at full size.
const STRIP_MAX: (u32, u32) = (TILES * TILE.0, TILE.1);
/// Game icons are drawn at 16 px; 32 covers 2x.
const ICON_MAX: (u32, u32) = (32, 32);
/// Under this much free space the disk bar turns `warning`.
const LOW_DISK: u64 = 10 * 1024 * 1024 * 1024;
/// The first snapshot may take this long before "Reading clips…" shows.
const LOADING_AFTER: Duration = Duration::from_millis(300);

// Grid geometry, mirrored from home.slint and card.slint (logical px).
const RAIL: f32 = 200.0;
const PAD: f32 = 26.0;
const CARD_MIN: f32 = 220.0;
const COLUMN_GAP: f32 = 16.0;
const ROW_GAP: f32 = 18.0;
const GROUP_GAP: f32 = 22.0;
const HEADER: f32 = 27.0;
const TEXT_BLOCK: f32 = 43.0;
/// Title bar, the main area's top padding, the header row and its gap.
const ABOVE_LIST: f32 = 40.0 + 22.0 + 32.0 + 20.0;

/// The grid's columns for a window `width` logical px wide (the plan's rule).
pub fn columns_for(width: f32) -> usize {
    let n = ((width - 2.0 * PAD + COLUMN_GAP) / (CARD_MIN + COLUMN_GAP)).floor();
    if n.is_finite() {
        (n as i64).max(2) as usize
    } else {
        2
    }
}

/// Home's states, as home.slint numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeState {
    Ready = 0,
    Loading = 1,
    Empty = 2,
    NoMatch = 3,
    Error = 4,
}

/// What the home screen asks the rest of the app to do. Each runs outside any borrow.
pub struct Actions {
    pub open: Box<dyn Fn(PathBuf)>,
    pub retry: Box<dyn Fn()>,
    pub change_folder: Box<dyn Fn()>,
    pub settings: Box<dyn Fn()>,
    /// The rail's Ko-fi link.
    pub support: Box<dyn Fn()>,
    /// The rail's Report a bug (beta builds).
    pub report: Box<dyn Fn()>,
}

impl Actions {
    #[cfg(test)]
    pub fn none() -> Actions {
        Actions {
            open: Box::new(|_| {}),
            retry: Box::new(|| {}),
            change_folder: Box::new(|| {}),
            settings: Box::new(|| {}),
            support: Box::new(|| {}),
            report: Box::new(|| {}),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Row {
    Header(String),
    /// Positions into `order`, end exclusive.
    Cards(usize, usize),
}

/// A load to start once the borrow is released.
enum Load {
    Poster(String, PathBuf),
    Strip(String, PathBuf),
    Icon(PathBuf),
}

struct Inner {
    ui: slint::Weak<AppWindow>,
    snap: Option<Arc<Snapshot>>,
    /// Game key to display name, from the last `apply`.
    names: HashMap<String, String>,
    /// One card per clip in the snapshot, without poster or "New".
    base: Vec<ClipCard>,
    filter: Filter,
    query: String,
    columns: usize,
    width: f32,
    now: NaiveDateTime,
    /// Clip indices shown, in grid order.
    order: Vec<usize>,
    rows: Vec<Row>,
    /// Clip key to (row, column).
    place: HashMap<String, (usize, usize)>,
    model: Rc<VecModel<HomeRow>>,
    selected: String,
    new_keys: HashSet<String>,
    posters: HashMap<String, (Image, u64)>,
    tick: u64,
    /// Requested and not answered, or answered with nothing (until `ThumbsReady`).
    asked: HashSet<String>,
    /// Hover strips by clip key, with their LRU tick.
    strips: HashMap<String, (Image, u64)>,
    /// Strips requested and not answered, or answered with nothing (until `ThumbsReady`).
    strip_asked: HashSet<String>,
    icons: HashMap<PathBuf, Option<Image>>,
    hint: Option<(String, u32)>,
    /// Background job states by clip key; a queued clip has none.
    jobs: HashMap<String, JobState>,
    /// Clips whose job changed while their row was out of view: written when it shows.
    job_stale: HashSet<String>,
}

/// The home screen's Rust side. Cheap to keep; the window holds one for its life.
pub struct HomeView {
    inner: Rc<RefCell<Inner>>,
    loader: Loader,
    actions: Rc<Actions>,
}

impl HomeView {
    /// The live view: posters through the `DejaVu images` worker, actions through the
    /// shell (`AppLink`) and the library.
    pub fn new(window: &AppWindow) -> HomeView {
        let loader = super::images::Images::start().loader();
        let weak = window.as_weak();
        let actions = Actions {
            open: Box::new(|path| super::open_clip(&path)),
            retry: Box::new(|| {
                if let Some(lib) = crate::library::global() {
                    lib.rescan();
                }
            }),
            change_folder: Box::new(move || {
                let owner = weak.upgrade().as_ref().and_then(super::hwnd_of);
                if let Some(link) = crate::ui::link() {
                    link.run(
                        crate::ui::Command::ChangeFolder,
                        owner.map(|h| h.0 as isize),
                    );
                }
            }),
            settings: Box::new(super::show_settings),
            support: Box::new(|| crate::ui::shell_open(dejavu_core::issue::KOFI)),
            report: Box::new(crate::issue::open_github),
        };
        let view = HomeView::with_parts(window, loader, actions);
        // Only when the first snapshot is slow.
        let inner = Rc::downgrade(&view.inner);
        slint::Timer::single_shot(LOADING_AFTER, move || {
            if let Some(inner) = inner.upgrade() {
                let i = inner.borrow_mut();
                if i.snap.is_none() {
                    i.set_state(HomeState::Loading);
                }
            }
        });
        view
    }

    /// The view with its loader and actions given (tests use fakes).
    pub fn with_parts(window: &AppWindow, loader: Loader, actions: Actions) -> HomeView {
        let model = Rc::new(VecModel::<HomeRow>::default());
        let vm = window.global::<LibraryVm>();
        vm.set_rows(ModelRc::from(model.clone()));
        vm.set_beta(dejavu_core::issue::is_beta(env!("CARGO_PKG_VERSION")));
        let inner = Rc::new(RefCell::new(Inner {
            ui: window.as_weak(),
            snap: None,
            names: HashMap::new(),
            base: Vec::new(),
            filter: Filter::All,
            query: String::new(),
            columns: 4,
            width: 1120.0,
            now: chrono::Local::now().naive_local(),
            order: Vec::new(),
            rows: Vec::new(),
            place: HashMap::new(),
            model,
            selected: String::new(),
            new_keys: HashSet::new(),
            posters: HashMap::new(),
            tick: 0,
            asked: HashSet::new(),
            strips: HashMap::new(),
            strip_asked: HashSet::new(),
            icons: HashMap::new(),
            hint: None,
            jobs: HashMap::new(),
            job_stale: HashSet::new(),
        }));
        let mut view = HomeView {
            inner,
            loader,
            actions: Rc::new(actions),
        };
        view.wire(&vm);
        view.set_columns_for(
            window
                .window()
                .size()
                .to_logical(window.window().scale_factor())
                .width,
        );
        view
    }

    fn wire(&self, vm: &LibraryVm<'_>) {
        let me = self.handle();
        vm.on_select(move |key| me.with(|v| v.select(&key)));
        let me = self.handle();
        vm.on_open(move |key| {
            let path = me.inner.upgrade().and_then(|i| i.borrow().path_of(&key));
            if let (Some(path), Some(actions)) = (path, me.actions.upgrade()) {
                (actions.open)(path);
            }
        });
        let me = self.handle();
        vm.on_query_edited(move |q| me.with(|v| v.set_query(&q)));
        let me = self.handle();
        vm.on_row_shown(move |row| me.with(|v| v.row_shown(row.max(0) as usize)));
        let me = self.handle();
        vm.on_navigate(move |d| me.with(|v| v.navigate(d)));
        let me = self.handle();
        vm.on_hovered(move |key, on| me.with(|v| v.hovered(&key, on)));
        let me = self.handle();
        vm.on_width_changed(move |w| me.with(|v| v.set_columns_for(w)));
        let me = self.handle();
        vm.on_retry(move || {
            if let Some(a) = me.actions.upgrade() {
                (a.retry)();
            }
        });
        let me = self.handle();
        vm.on_change_folder(move || {
            if let Some(a) = me.actions.upgrade() {
                (a.change_folder)();
            }
        });
        let me = self.handle();
        vm.on_pick(move |kind, game| match kind {
            0 => me.with(|v| v.set_filter(Filter::All)),
            1 => me.with(|v| v.set_filter(Filter::Starred)),
            2 => me.with(|v| v.set_filter(Filter::Game(game.to_string()))),
            4 => {
                if let Some(a) = me.actions.upgrade() {
                    (a.support)();
                }
            }
            5 => {
                if let Some(a) = me.actions.upgrade() {
                    (a.report)();
                }
            }
            _ => {
                if let Some(a) = me.actions.upgrade() {
                    (a.settings)();
                }
            }
        });
    }

    fn handle(&self) -> Handle {
        Handle {
            inner: Rc::downgrade(&self.inner),
            loader: Rc::downgrade(&self.loader),
            actions: Rc::downgrade(&self.actions),
        }
    }

    /// A new snapshot: names, cards, rail and grid follow it. `index_names` maps a game
    /// key to its display name; `now` decides Today and Yesterday.
    pub fn apply(
        &mut self,
        snap: &Snapshot,
        index_names: &dyn Fn(&str) -> String,
        now: NaiveDateTime,
    ) {
        let hint = crate::ui::link().map(|l| {
            let c = l.config();
            (c.save_hotkey.to_string(), c.buffer_minutes)
        });
        let loads = {
            let mut i = self.inner.borrow_mut();
            if hint.is_some() {
                i.hint = hint;
            }
            i.apply(Arc::new(snap.clone()), index_names, now)
        };
        self.start(loads);
    }

    /// A game icon the rail already decoded, for the settings page.
    pub fn icon(&self, path: &std::path::Path) -> Option<Image> {
        self.inner.borrow().icons.get(path).cloned().flatten()
    }

    pub fn set_filter(&mut self, f: Filter) {
        let loads = self.inner.borrow_mut().set_filter(f);
        self.start(loads);
    }

    pub fn set_query(&mut self, q: &str) {
        let loads = self.inner.borrow_mut().set_query(q);
        self.start(loads);
    }

    /// `width_px`: the window's logical width.
    pub fn set_columns_for(&mut self, width_px: f32) {
        let loads = self.inner.borrow_mut().set_width(width_px);
        self.start(loads);
    }

    /// One library event, on the Slint thread.
    pub fn on_event(&mut self, ev: LibEvent) {
        match ev {
            LibEvent::Snapshot(snap) => {
                let names: HashMap<String, String> = snap
                    .games
                    .iter()
                    .map(|g| (g.key.clone(), g.name.clone()))
                    .collect();
                let name = |k: &str| {
                    names
                        .get(k)
                        .cloned()
                        .unwrap_or_else(|| dejavu_core::known_games::display_name(k))
                };
                self.apply(&snap, &name, chrono::Local::now().naive_local());
            }
            LibEvent::ThumbsReady(key) => {
                let loads = self.inner.borrow_mut().thumbs_ready(&key);
                self.start(loads);
            }
            LibEvent::Saved(paths) => self.note_saved(&paths),
            LibEvent::Trimmed(_) | LibEvent::Failed { .. } => {}
        }
    }

    /// Clips a save just wrote show "New" until the window is next hidden.
    pub fn note_saved(&mut self, paths: &[PathBuf]) {
        let mut i = self.inner.borrow_mut();
        for p in paths {
            if let Some(name) = p.file_name() {
                i.new_keys.insert(clip_key(&name.to_string_lossy()));
            }
        }
        i.refresh_all_rows();
    }

    /// One clip's background job (`None` when it has none, or is only queued). Only a
    /// card in view is written now; one out of view is written when its row shows.
    pub fn set_job(&mut self, key: &str, state: Option<&JobState>) {
        let mut i = self.inner.borrow_mut();
        let state = state.filter(|s| **s != JobState::Queued);
        if i.jobs.get(key) == state {
            return;
        }
        match state {
            Some(s) => i.jobs.insert(key.to_owned(), s.clone()),
            None => i.jobs.remove(key),
        };
        let Some(&(r, _)) = i.place.get(key) else {
            return;
        };
        if i.visible_rows().contains(&r) {
            i.job_stale.remove(key);
            i.refresh_card(key);
        } else {
            i.job_stale.insert(key.to_owned());
        }
    }

    /// What the grid shows now: its filter and search, for the viewer's neighbours.
    pub fn scope(&self) -> (Filter, String) {
        let i = self.inner.borrow();
        (i.filter.clone(), i.query.clone())
    }

    /// The window was hidden after being seen: "New" is spent.
    pub fn window_hidden(&mut self) {
        let mut i = self.inner.borrow_mut();
        if !i.new_keys.is_empty() {
            i.new_keys.clear();
            i.refresh_all_rows();
        }
    }

    #[cfg(test)]
    fn selected(&self) -> String {
        self.inner.borrow().selected.clone()
    }

    #[cfg(test)]
    fn shown_keys(&self) -> Vec<String> {
        let i = self.inner.borrow();
        i.order.iter().map(|&c| i.base[c].key.to_string()).collect()
    }

    fn select(&mut self, key: &str) {
        self.inner.borrow_mut().select(key, false);
    }

    fn navigate(&mut self, d: i32) {
        let loads = self.inner.borrow_mut().navigate(d);
        self.start(loads);
    }

    fn row_shown(&mut self, row: usize) {
        let loads = {
            let mut i = self.inner.borrow_mut();
            i.stale_jobs_shown(row);
            i.row_loads(row)
        };
        self.start(loads);
    }

    /// A card's preview wants its strip (`on`). Leaving needs nothing: the markup puts
    /// the poster back and the strip stays cached.
    fn hovered(&mut self, key: &str, on: bool) {
        if !on {
            return;
        }
        let loads = self.inner.borrow_mut().strip_loads(key);
        self.start(loads);
    }

    /// Starts `loads`, outside the borrow.
    fn start(&self, loads: Vec<Load>) {
        start_loads(&self.inner, &self.loader, loads);
    }
}

/// Weak handles for the markup's callbacks: the window owns the callbacks and the view
/// owns the window's state, so the callbacks must not keep the view alive.
#[derive(Clone)]
struct Handle {
    inner: Weak<RefCell<Inner>>,
    loader: Weak<LoadFn>,
    actions: Weak<Actions>,
}

impl Handle {
    fn with(&self, f: impl FnOnce(&mut HomeView)) {
        let (Some(inner), Some(loader), Some(actions)) = (
            self.inner.upgrade(),
            self.loader.upgrade(),
            self.actions.upgrade(),
        ) else {
            return;
        };
        let mut view = HomeView {
            inner,
            loader,
            actions,
        };
        f(&mut view);
    }
}

fn start_loads(inner: &Rc<RefCell<Inner>>, loader: &Loader, loads: Vec<Load>) {
    for load in loads {
        let weak = Rc::downgrade(inner);
        match load {
            Load::Poster(key, path) => loader(
                path,
                POSTER_MAX,
                Box::new(move |px| {
                    if let Some(inner) = weak.upgrade() {
                        inner.borrow_mut().poster_ready(&key, px);
                    }
                }),
            ),
            Load::Strip(key, path) => loader(
                path,
                STRIP_MAX,
                Box::new(move |px| {
                    if let Some(inner) = weak.upgrade() {
                        inner.borrow_mut().strip_ready(&key, px);
                    }
                }),
            ),
            Load::Icon(path) => {
                let at = path.clone();
                loader(
                    path,
                    ICON_MAX,
                    Box::new(move |px| {
                        if let Some(inner) = weak.upgrade() {
                            inner.borrow_mut().icon_ready(at, px);
                        }
                    }),
                )
            }
        }
    }
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

impl Inner {
    fn vm<R>(&self, f: impl FnOnce(&LibraryVm<'_>) -> R) -> Option<R> {
        let ui = self.ui.upgrade()?;
        let vm = ui.global::<LibraryVm>();
        Some(f(&vm))
    }

    fn name(&self, key: &str) -> String {
        self.names
            .get(key)
            .cloned()
            .unwrap_or_else(|| dejavu_core::known_games::display_name(key))
    }

    fn path_of(&self, key: &str) -> Option<PathBuf> {
        let snap = self.snap.as_ref()?;
        let &(r, c) = self.place.get(key)?;
        let Row::Cards(start, _) = self.rows.get(r)? else {
            return None;
        };
        let clip = *self.order.get(start + c)?;
        Some(snap.clips.get(clip)?.path.clone())
    }

    fn apply(
        &mut self,
        snap: Arc<Snapshot>,
        index_names: &dyn Fn(&str) -> String,
        now: NaiveDateTime,
    ) -> Vec<Load> {
        self.now = now;
        self.names.clear();
        for c in &snap.clips {
            if !self.names.contains_key(&c.game) {
                self.names.insert(c.game.clone(), index_names(&c.game));
            }
        }
        for g in &snap.games {
            if !self.names.contains_key(&g.key) {
                self.names.insert(g.key.clone(), index_names(&g.key));
            }
        }
        let base: Vec<ClipCard> = snap
            .clips
            .iter()
            .map(|c| ClipCard {
                key: ss(clip_key(&c.file_name)),
                title: ss(lib::display_title(c)),
                meta: ss(lib::card_meta(c, &self.name(&c.game))),
                duration: c
                    .duration_100ns
                    .map(|d| ss(lib::fmt_duration(d)))
                    .unwrap_or_default(),
                poster: Image::default(),
                has_poster: false,
                strip: Image::default(),
                has_strip: false,
                is_new: false,
                starred: c.starred,
                job: SharedString::new(),
                job_pct: -1.0,
                job_running: false,
                shot: c.shot,
            })
            .collect();
        self.base = base;
        // A game whose clips are all gone leaves its filter.
        if let Filter::Game(k) = &self.filter
            && !snap.games.iter().any(|g| &g.key == k)
        {
            self.filter = Filter::All;
        }
        // Clips that left drop their cached posters.
        let present: HashSet<SharedString> = self.base.iter().map(|c| c.key.clone()).collect();
        self.posters.retain(|k, _| present.contains(k.as_str()));
        self.asked.retain(|k| present.contains(k.as_str()));
        self.strips.retain(|k, _| present.contains(k.as_str()));
        self.strip_asked.retain(|k| present.contains(k.as_str()));
        self.snap = Some(snap);
        let mut loads = self.rail();
        loads.extend(self.rebuild(false));
        loads
    }

    fn set_filter(&mut self, f: Filter) -> Vec<Load> {
        self.filter = f;
        self.vm(|vm| vm.set_viewport_y(0.0));
        self.rail();
        self.rebuild(false)
    }

    fn set_query(&mut self, q: &str) -> Vec<Load> {
        if self.query == q {
            return Vec::new();
        }
        self.query = q.to_string();
        self.vm(|vm| {
            if vm.get_query() != q {
                vm.set_query(ss(q));
            }
            vm.set_viewport_y(0.0);
        });
        self.rebuild(false)
    }

    fn set_width(&mut self, width: f32) -> Vec<Load> {
        if width <= 0.0 {
            return Vec::new();
        }
        self.width = width;
        let columns = columns_for(width);
        if columns == self.columns {
            return Vec::new();
        }
        self.columns = columns;
        self.vm(|vm| vm.set_columns(columns as i32));
        self.rebuild(true)
    }

    /// The rail: counts, games, the disk line, which item is current.
    fn rail(&mut self) -> Vec<Load> {
        let Some(snap) = self.snap.clone() else {
            return Vec::new();
        };
        let mut loads = Vec::new();
        let mut games = Vec::with_capacity(snap.games.len());
        for g in &snap.games {
            let icon = match g.icon.as_ref() {
                None => None,
                Some(p) => match self.icons.get(p) {
                    Some(img) => img.clone(),
                    None => {
                        // Asked once; a failed load stays `None`.
                        self.icons.insert(p.clone(), None);
                        loads.push(Load::Icon(p.clone()));
                        None
                    }
                },
            };
            games.push(GameItem {
                key: ss(&g.key),
                name: ss(self.name(&g.key)),
                count: ss(g.count.to_string()),
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
            });
        }
        let starred = snap.clips.iter().filter(|c| c.starred).count();
        let (line, fraction, low) = disk_line(&snap);
        let (kind, game) = match &self.filter {
            Filter::All => (0, String::new()),
            Filter::Starred => (1, String::new()),
            Filter::Game(k) => (2, k.clone()),
        };
        self.vm(|vm| {
            vm.set_filter_kind(kind);
            vm.set_filter_game(ss(game));
            vm.set_clips_count(ss(snap.clips.len().to_string()));
            vm.set_starred_count(if starred > 0 {
                ss(starred.to_string())
            } else {
                SharedString::new()
            });
            vm.set_games(ModelRc::new(VecModel::from(games)));
            vm.set_disk_line(ss(line));
            vm.set_disk_fraction(fraction);
            vm.set_disk_low(low);
        });
        loads
    }

    fn set_state(&self, s: HomeState) {
        self.vm(|vm| vm.set_state(s as i32));
    }

    /// Recomputes what is shown. `keep_in_view` scrolls so the selection stays visible
    /// (a width change); otherwise the scroll position is left to the caller.
    fn rebuild(&mut self, keep_in_view: bool) -> Vec<Load> {
        self.order.clear();
        self.rows.clear();
        self.place.clear();
        let Some(snap) = self.snap.clone() else {
            self.model.set_vec(Vec::new());
            return Vec::new();
        };
        let title = match &self.filter {
            Filter::All => "Clips".to_string(),
            Filter::Starred => "Starred".to_string(),
            Filter::Game(k) => self.name(k),
        };
        if let Some(e) = &snap.error {
            let head = format!("Can't read {}", snap.root.display());
            let reason = e
                .strip_prefix(&format!("{head}: "))
                .unwrap_or(e)
                .to_string();
            self.model.set_vec(Vec::new());
            self.vm(|vm| {
                vm.set_title(ss(&title));
                vm.set_summary(SharedString::new());
                vm.set_empty_title(ss(&head));
                vm.set_error_text(ss(&reason));
                vm.set_empty_body(SharedString::new());
                vm.set_empty_action(true);
                vm.set_selected_key(SharedString::new());
                vm.set_state(HomeState::Error as i32);
            });
            self.selected.clear();
            return Vec::new();
        }
        let names = &self.names;
        let name = |k: &str| {
            names
                .get(k)
                .cloned()
                .unwrap_or_else(|| dejavu_core::known_games::display_name(k))
        };
        let visible = lib::visible(&snap.clips, &self.filter, &self.query, &name);
        let groups = lib::group_by_day(&snap.clips, &visible, self.now.date());
        let columns = self.columns.max(1);
        for g in groups {
            self.rows.push(Row::Header(g.label));
            for chunk in g.items.chunks(columns) {
                let start = self.order.len();
                self.order.extend_from_slice(chunk);
                let r = self.rows.len();
                for (c, &clip) in chunk.iter().enumerate() {
                    self.place.insert(self.base[clip].key.to_string(), (r, c));
                }
                self.rows.push(Row::Cards(start, self.order.len()));
            }
        }
        let total: i64 = self
            .order
            .iter()
            .filter_map(|&c| snap.clips[c].duration_100ns)
            .sum();
        let shots = self.order.iter().filter(|&&c| snap.clips[c].shot).count();
        let summary = if self.order.is_empty() {
            String::new()
        } else {
            lib::summary_with_shots(self.order.len() - shots, shots, total)
        };
        let (state, empty_title, empty_body, action) = if !self.order.is_empty() {
            (HomeState::Ready, String::new(), String::new(), false)
        } else if !self.query.trim().is_empty() {
            (
                HomeState::NoMatch,
                format!("No clips match \"{}\"", self.query.trim()),
                String::new(),
                false,
            )
        } else if self.filter == Filter::Starred {
            (
                HomeState::Empty,
                "No starred clips".to_string(),
                "Star a clip in the player to find it here.".to_string(),
                false,
            )
        } else {
            let (hotkey, minutes) = self.hint.clone().unwrap_or_else(|| {
                let c = Config::defaults(snap.root.clone());
                (c.save_hotkey.to_string(), c.buffer_minutes)
            });
            (
                HomeState::Empty,
                "No clips yet".to_string(),
                format!(
                    "Press {hotkey} in a game to save the last {minutes} minutes. Clips are saved to {}.",
                    snap.root.display()
                ),
                true,
            )
        };
        if !self.place.contains_key(&self.selected) {
            self.selected = self
                .order
                .first()
                .map(|&c| self.base[c].key.to_string())
                .unwrap_or_default();
        }
        let rows: Vec<HomeRow> = (0..self.rows.len()).map(|r| self.row_data(r)).collect();
        self.model.set_vec(rows);
        let selected = self.selected.clone();
        self.vm(|vm| {
            vm.set_title(ss(&title));
            vm.set_summary(ss(&summary));
            vm.set_empty_title(ss(&empty_title));
            vm.set_empty_body(ss(&empty_body));
            vm.set_error_text(SharedString::new());
            vm.set_empty_action(action);
            vm.set_selected_key(ss(&selected));
            vm.set_state(state as i32);
        });
        if keep_in_view {
            self.scroll_to_selected();
        }
        // A reused list row runs no `init`: ask for what is in view now.
        self.visible_loads()
    }

    fn row_data(&self, r: usize) -> HomeRow {
        match &self.rows[r] {
            Row::Header(label) => HomeRow {
                header: true,
                label: ss(label),
                cards: ModelRc::default(),
            },
            Row::Cards(start, end) => {
                let cards: Vec<ClipCard> = self.order[*start..*end]
                    .iter()
                    .map(|&c| self.card(c))
                    .collect();
                HomeRow {
                    header: false,
                    label: SharedString::new(),
                    cards: ModelRc::new(VecModel::from(cards)),
                }
            }
        }
    }

    /// Clip `c`'s card with what is cached for it.
    fn card(&self, c: usize) -> ClipCard {
        let mut card = self.base[c].clone();
        if let Some((img, _)) = self.posters.get(card.key.as_str()) {
            card.poster = img.clone();
            card.has_poster = true;
        }
        if let Some((img, _)) = self.strips.get(card.key.as_str()) {
            card.strip = img.clone();
            card.has_strip = true;
        }
        card.is_new = self.new_keys.contains(card.key.as_str());
        if let Some(s) = self.jobs.get(card.key.as_str()) {
            card.job = ss(job_text(s));
            card.job_pct = job_fraction(s);
            card.job_running = matches!(s, JobState::Running { .. });
        }
        card
    }

    /// Row `r` came into view: its cards whose job changed meanwhile are written.
    fn stale_jobs_shown(&mut self, r: usize) {
        if self.job_stale.is_empty() {
            return;
        }
        let Some(Row::Cards(start, end)) = self.rows.get(r).cloned() else {
            return;
        };
        for &c in &self.order[start..end] {
            let key = self.base[c].key.to_string();
            if self.job_stale.remove(&key) {
                self.refresh_card(&key);
            }
        }
    }

    /// Updates one card in place. Its row and the row's other cards keep their
    /// instances, so the card under the pointer keeps its hover.
    fn refresh_card(&self, key: &str) {
        let Some(&(r, c)) = self.place.get(key) else {
            return;
        };
        let Some(Row::Cards(start, _)) = self.rows.get(r) else {
            return;
        };
        let Some(&clip) = self.order.get(start + c) else {
            return;
        };
        let Some(row) = self.model.row_data(r) else {
            return;
        };
        if c < row.cards.row_count() {
            let card = self.card(clip);
            super::trace_job(&format!("card {key}"), &card.job);
            row.cards.set_row_data(c, card);
        }
    }

    fn refresh_row(&self, r: usize) {
        if r < self.rows.len() && r < self.model.row_count() {
            self.model.set_row_data(r, self.row_data(r));
        }
    }

    fn refresh_all_rows(&self) {
        for r in 0..self.rows.len() {
            if matches!(self.rows[r], Row::Cards(..)) {
                self.refresh_row(r);
            }
        }
    }

    fn card_width(&self) -> f32 {
        let content = self.width - RAIL - 2.0 * PAD;
        let c = self.columns.max(1) as f32;
        ((content - (c - 1.0) * COLUMN_GAP) / c).max(0.0)
    }

    /// Row `r`'s height in the list, as home.slint lays it out.
    fn row_height(&self, r: usize) -> f32 {
        match &self.rows[r] {
            Row::Header(_) if r > 0 => GROUP_GAP + HEADER,
            Row::Header(_) => HEADER,
            Row::Cards(..) => {
                let below = match self.rows.get(r + 1) {
                    Some(Row::Header(_)) => 0.0,
                    _ => ROW_GAP,
                };
                self.card_width() * 9.0 / 16.0 + TEXT_BLOCK + below
            }
        }
    }

    fn row_top(&self, r: usize) -> f32 {
        (0..r.min(self.rows.len()))
            .map(|i| self.row_height(i))
            .sum()
    }

    fn list_height(&self) -> f32 {
        let h = self.vm(|vm| vm.get_list_height()).unwrap_or(0.0);
        if h > 0.0 {
            h
        } else {
            let win = self
                .ui
                .upgrade()
                .map(|ui| {
                    let w = ui.window();
                    w.size().to_logical(w.scale_factor()).height
                })
                .unwrap_or(680.0);
            (win - ABOVE_LIST).max(0.0)
        }
    }

    fn scroll_to_selected(&self) {
        let Some(&(r, _)) = self.place.get(&self.selected) else {
            return;
        };
        // A group's first card row brings its day header into view with it.
        let first = if r > 0 && matches!(self.rows[r - 1], Row::Header(_)) {
            r - 1
        } else {
            r
        };
        let top = self.row_top(first);
        let bottom = self.row_top(r) + self.row_height(r);
        let h = self.list_height();
        let Some(y) = self.vm(|vm| -vm.get_viewport_y()) else {
            return;
        };
        let new_y = if top < y {
            top
        } else if bottom > y + h {
            (bottom - h).max(0.0)
        } else {
            return;
        };
        self.vm(|vm| vm.set_viewport_y(-new_y));
    }

    /// The rows the list shows at its current scroll position.
    fn visible_rows(&self) -> std::ops::Range<usize> {
        let y = self.vm(|vm| -vm.get_viewport_y()).unwrap_or(0.0);
        let h = self.list_height();
        let mut top = 0.0;
        let mut first = None;
        let mut last = 0;
        for r in 0..self.rows.len() {
            let bottom = top + self.row_height(r);
            if bottom > y && top < y + h {
                first.get_or_insert(r);
                last = r;
            }
            if top >= y + h {
                break;
            }
            top = bottom;
        }
        match first {
            Some(f) => f..last + 1,
            None => 0..0,
        }
    }

    fn visible_loads(&mut self) -> Vec<Load> {
        let mut loads = Vec::new();
        for r in self.visible_rows() {
            loads.extend(self.row_loads(r));
        }
        loads
    }

    fn row_loads(&mut self, r: usize) -> Vec<Load> {
        let Some(Row::Cards(start, end)) = self.rows.get(r).cloned() else {
            return Vec::new();
        };
        let Some(snap) = self.snap.clone() else {
            return Vec::new();
        };
        let mut loads = Vec::new();
        for &c in &self.order[start..end] {
            let key = self.base[c].key.to_string();
            if self.posters.contains_key(&key) || self.asked.contains(&key) {
                continue;
            }
            if let Some(t) = snap.thumbs.get(&key) {
                self.asked.insert(key.clone());
                loads.push(Load::Poster(key, t.poster.clone()));
            } else if let Some(shot) = snap.clips.get(c).filter(|r| r.shot) {
                // The picture is its own poster.
                self.asked.insert(key.clone());
                loads.push(Load::Poster(key, shot.path.clone()));
            }
        }
        loads
    }

    /// The strip of `key`, unless it is cached or already asked for.
    fn strip_loads(&mut self, key: &str) -> Vec<Load> {
        if let Some((_, t)) = self.strips.get_mut(key) {
            self.tick += 1;
            *t = self.tick;
            return Vec::new();
        }
        if self.strip_asked.contains(key) || !self.place.contains_key(key) {
            return Vec::new();
        }
        let Some(t) = self.snap.as_ref().and_then(|s| s.thumbs.get(key)) else {
            return Vec::new();
        };
        let path = t.strip.clone();
        self.strip_asked.insert(key.to_string());
        vec![Load::Strip(key.to_string(), path)]
    }

    fn strip_ready(&mut self, key: &str, px: Option<Pixels>) {
        // Still asked on failure: no retry until the library says the files changed.
        let Some(px) = px else { return };
        if !self.strip_asked.remove(key) {
            // The clip left the library, or its thumbnails were remade since.
            return;
        }
        self.tick += 1;
        self.strips
            .insert(key.to_string(), (Image::from_rgba8(px), self.tick));
        if self.strips.len() > STRIP_CACHE {
            let oldest = self
                .strips
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone());
            if let Some(old) = oldest {
                self.strips.remove(&old);
                self.refresh_card(&old);
            }
        }
        self.refresh_card(key);
    }

    fn thumbs_ready(&mut self, key: &str) -> Vec<Load> {
        self.asked.remove(key);
        self.posters.remove(key);
        self.strip_asked.remove(key);
        if self.strips.remove(key).is_some() {
            self.refresh_card(key);
        }
        match self.place.get(key) {
            Some(&(r, _)) => self.row_loads(r),
            None => Vec::new(),
        }
    }

    fn poster_ready(&mut self, key: &str, px: Option<Pixels>) {
        // Still `asked` on failure: no retry until the library says the files changed.
        let Some(px) = px else { return };
        if !self.asked.contains(key) {
            // The clip left the library, or its thumbnails were remade since.
            return;
        }
        self.asked.remove(key);
        self.tick += 1;
        self.posters
            .insert(key.to_string(), (Image::from_rgba8(px), self.tick));
        if self.posters.len() > POSTER_CACHE {
            let oldest = self
                .posters
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone());
            if let Some(old) = oldest {
                self.posters.remove(&old);
                if let Some(&(r, _)) = self.place.get(&old) {
                    self.refresh_row(r);
                }
            }
        }
        if let Some(&(r, _)) = self.place.get(key) {
            self.refresh_row(r);
        }
    }

    fn icon_ready(&mut self, path: PathBuf, px: Option<Pixels>) {
        let Some(px) = px else { return };
        self.icons.insert(path, Some(Image::from_rgba8(px)));
        self.rail();
    }

    fn select(&mut self, key: &str, scroll: bool) {
        if !self.place.contains_key(key) {
            return;
        }
        self.selected = key.to_string();
        self.vm(|vm| vm.set_selected_key(ss(key)));
        if scroll {
            self.scroll_to_selected();
        }
    }

    /// 0 left, 1 right, 2 up, 3 down, 4 first, 5 last. Left and Right run through the
    /// clips in order, across rows and days; Up and Down keep the column.
    fn navigate(&mut self, d: i32) -> Vec<Load> {
        if self.order.is_empty() {
            return Vec::new();
        }
        let Some(&(r, c)) = self.place.get(&self.selected) else {
            return Vec::new();
        };
        let Row::Cards(start, _) = self.rows[r] else {
            return Vec::new();
        };
        let at = start + c;
        let last = self.order.len() - 1;
        let card_row = |from: usize, step: isize| -> Option<usize> {
            let mut i = from as isize + step;
            while i >= 0 && (i as usize) < self.rows.len() {
                if matches!(self.rows[i as usize], Row::Cards(..)) {
                    return Some(i as usize);
                }
                i += step;
            }
            None
        };
        let target = match d {
            0 => at.checked_sub(1),
            1 => (at < last).then_some(at + 1),
            2 | 3 => card_row(r, if d == 2 { -1 } else { 1 }).map(|nr| match self.rows[nr] {
                Row::Cards(s, e) => s + c.min(e - s - 1),
                Row::Header(_) => at,
            }),
            4 => Some(0),
            5 => Some(last),
            _ => None,
        };
        let Some(t) = target else {
            return Vec::new();
        };
        let key = self.base[self.order[t]].key.to_string();
        self.select(&key, true);
        self.visible_loads()
    }
}

/// `38.2 GB · 412 GB free`, the used fraction of the drive, and whether free space is
/// low (then `… · 6.1 GB free, saves may fail`).
fn disk_line(snap: &Snapshot) -> (String, f32, bool) {
    let d = &snap.disk;
    let used = lib::fmt_size(d.clip_bytes);
    let (Some(free), Some(total)) = (d.free_bytes, d.total_bytes) else {
        return (used, 0.0, false);
    };
    let fraction = if total > 0 {
        (total.saturating_sub(free) as f64 / total as f64) as f32
    } else {
        0.0
    };
    let low = free < LOW_DISK;
    let tail = if low { ", saves may fail" } else { "" };
    (
        format!("{used} · {} free{tail}", lib::fmt_size(free)),
        fraction,
        low,
    )
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{advance, hover, init, key, px, render, save_png};
    use super::*;
    use crate::library::{DiskUse, GameRow};
    use dejavu_core::library::ClipRecord;
    use dejavu_win::thumbs::ThumbPaths;
    use slint::platform::Key;
    use std::cell::Cell;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    const BG: [u8; 3] = [0x12, 0x10, 0x0e];
    const BORDER: [u8; 3] = [0x2a, 0x25, 0x1f];
    const ACCENT: [u8; 3] = [0xe0, 0x91, 0x3f];
    const WARNING: [u8; 3] = [0xe0, 0x56, 0x3f];

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn secs(m: i64, s: i64) -> i64 {
        (m * 60 + s) * 10_000_000
    }

    // TEST DATA ONLY, never shipped: the owner's mockup content (layout-v2.html, step
    // 1), its eight clips with their titles, games, times, lengths and sizes.
    fn mockup_clips() -> Vec<(ClipRecord, u32)> {
        let row = |file: &str,
                   title: Option<&str>,
                   game: &str,
                   when: &str,
                   len: i64,
                   mb: u64,
                   color: u32| {
            (
                ClipRecord {
                    file_name: file.into(),
                    path: PathBuf::from(format!(r"C:\V\DejaVu\{file}")),
                    size: mb * MIB,
                    modified: at(when),
                    when: at(when),
                    game: game.into(),
                    duration_100ns: Some(len),
                    width: 2560,
                    height: 1440,
                    fps_milli: 120_000,
                    title: title.map(str::to_string),
                    starred: false,
                    shot: false,
                },
                color,
            )
        };
        vec![
            // Flat fills of the mockup's poster tones (.er, .va, .va2, .dr, ...).
            row(
                "eldenring_2026-11-05_224500.mp4",
                Some("Malenia, first kill"),
                "eldenring",
                "2026-11-05 22:45:00",
                secs(2, 47),
                96,
                0x6c5f3c,
            ),
            row(
                "valorant_2026-11-05_211903.mp4",
                None,
                "valorant",
                "2026-11-05 21:19:03",
                secs(1, 12),
                41,
                0x4a5560,
            ),
            row(
                "valorant_2026-11-05_205200.mp4",
                Some("Ace on Bind"),
                "valorant",
                "2026-11-05 20:52:00",
                secs(0, 38),
                22,
                0x384046,
            ),
            row(
                "deeprock_2026-11-05_183310.mp4",
                None,
                "deeprock",
                "2026-11-05 18:33:10",
                secs(4, 5),
                131,
                0x3a2a1e,
            ),
            row(
                "eldenring_2026-11-04_232011.mp4",
                None,
                "eldenring",
                "2026-11-04 23:20:11",
                secs(6, 30),
                212,
                0x4d4430,
            ),
            row(
                "forzahorizon5_2026-11-04_190200.mp4",
                Some("Photo finish"),
                "forzahorizon5",
                "2026-11-04 19:02:00",
                secs(1, 54),
                70,
                0x56614a,
            ),
            row(
                "deeprock_2026-11-04_174422.mp4",
                None,
                "deeprock",
                "2026-11-04 17:44:22",
                secs(0, 57),
                33,
                0x2b211a,
            ),
            row(
                "valorant_2026-11-04_160105.mp4",
                None,
                "valorant",
                "2026-11-04 16:01:05",
                secs(2, 10),
                74,
                0x4a5560,
            ),
        ]
    }

    fn game_name(k: &str) -> String {
        match k {
            "eldenring" => "Elden Ring",
            "valorant" => "Valorant",
            "deeprock" => "Deep Rock Galactic",
            "forzahorizon5" => "Forza Horizon 5",
            _ => "Unknown app",
        }
        .to_string()
    }

    fn snapshot(clips: Vec<ClipRecord>) -> Snapshot {
        let games = lib::game_counts(&clips)
            .into_iter()
            .map(|(key, count)| GameRow {
                name: game_name(&key),
                key,
                count,
                icon: None,
                renamed_from: None,
            })
            .collect();
        // A screenshot has no thumbnails, as in the library's snapshot.
        let thumbs = clips
            .iter()
            .filter(|c| !c.shot)
            .map(|c| {
                let k = clip_key(&c.file_name);
                (
                    k.clone(),
                    ThumbPaths::in_dir(std::path::Path::new(r"C:\thumbs"), &k),
                )
            })
            .collect();
        Snapshot {
            root: PathBuf::from(r"C:\V\DejaVu"),
            disk: DiskUse {
                clip_bytes: clips.iter().map(|c| c.size).sum(),
                free_bytes: Some(412 * GIB),
                total_bytes: Some(1000 * GIB),
            },
            clips,
            games,
            error: None,
            thumbs,
        }
    }

    /// Answers at once with a flat fill, the color chosen by the poster's clip key.
    fn fake_loader(colors: HashMap<PathBuf, u32>, calls: Rc<Cell<usize>>) -> Loader {
        Rc::new(move |path, _max, done| {
            calls.set(calls.get() + 1);
            let px = colors.get(&path).map(|&rgb| {
                let mut buf = Pixels::new(48, 27);
                for p in buf.make_mut_slice() {
                    *p = slint::Rgba8Pixel {
                        r: (rgb >> 16) as u8,
                        g: (rgb >> 8) as u8,
                        b: rgb as u8,
                        a: 255,
                    };
                }
                buf
            });
            done(px);
        })
    }

    /// Tile `i` of every synthetic hover strip: twelve solid colors, none a poster's.
    fn tile_rgb(i: u32) -> u32 {
        ((0x20 + i * 16) << 16) | (0x80 << 8) | (0xff - i * 16)
    }

    fn rgb(v: u32) -> [u8; 3] {
        [(v >> 16) as u8, (v >> 8) as u8, v as u8]
    }

    /// Every image a test view asked for, with its size limit.
    type Asked = Rc<RefCell<Vec<(PathBuf, (u32, u32))>>>;

    /// Hover strips: twelve 32x18 tiles side by side, at once, for the paths in
    /// `strips`; anything else goes to `posters`. Every request is recorded.
    fn strip_loader(posters: Loader, strips: HashSet<PathBuf>, asked: Asked) -> Loader {
        Rc::new(move |path, max, done| {
            asked.borrow_mut().push((path.clone(), max));
            if !strips.contains(&path) {
                return posters(path, max, done);
            }
            let (tw, th) = (32u32, 18u32);
            let mut buf = Pixels::new(TILES * tw, th);
            for (i, p) in buf.make_mut_slice().iter_mut().enumerate() {
                let x = i as u32 % (TILES * tw);
                let [r, g, b] = rgb(tile_rgb(x / tw));
                *p = slint::Rgba8Pixel { r, g, b, a: 255 };
            }
            done(Some(buf));
        })
    }

    struct Rig {
        ui: AppWindow,
        view: HomeView,
        opened: Rc<RefCell<Vec<PathBuf>>>,
        /// Every image the view asked for, with its size limit.
        asked: Asked,
    }

    fn now() -> NaiveDateTime {
        at("2026-11-05 23:00:00")
    }

    fn rig_with(clips: Vec<(ClipRecord, u32)>) -> Rig {
        init();
        let ui = AppWindow::new().unwrap();
        // The title bar as the mockup shows it (its live feed is plan Task 16).
        ui.set_status_state(super::super::StatusState::Buffering);
        ui.set_status_text("Buffering".into());
        ui.set_status_detail("14:32 of 15:00".into());
        ui.set_game_text("Elden Ring detected".into());
        ui.set_codec_text("AV1 High".into());
        ui.set_save_label("Save last 15 min".into());
        ui.set_keys(ModelRc::new(VecModel::from(vec![ss("Alt"), ss("F10")])));
        ui.show().unwrap();
        // A screenshot's poster is the picture itself.
        let colors: HashMap<PathBuf, u32> = clips
            .iter()
            .map(|(c, rgb)| {
                let k = clip_key(&c.file_name);
                let poster = if c.shot {
                    c.path.clone()
                } else {
                    ThumbPaths::in_dir(std::path::Path::new(r"C:\thumbs"), &k).poster
                };
                (poster, *rgb)
            })
            .collect();
        // Every clip has a strip but the second (valorant 21:19:03), which has none.
        let strips: HashSet<PathBuf> = clips
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, (c, _))| {
                let k = clip_key(&c.file_name);
                ThumbPaths::in_dir(std::path::Path::new(r"C:\thumbs"), &k).strip
            })
            .collect();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let opened = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        let actions = Actions {
            open: Box::new(move |p| sink.borrow_mut().push(p)),
            support: Box::new(|| SUPPORT_CLICKS.with(|c| c.set(c.get() + 1))),
            ..Actions::none()
        };
        let loader = strip_loader(
            fake_loader(colors, Rc::new(Cell::new(0))),
            strips,
            asked.clone(),
        );
        let mut view = HomeView::with_parts(&ui, loader, actions);
        let _ = render(ui.window(), 1120, 680, 1.0);
        view.set_columns_for(1120.0);
        let snap = snapshot(clips.into_iter().map(|(c, _)| c).collect());
        view.apply(&snap, &game_name, now());
        Rig {
            ui,
            view,
            opened,
            asked,
        }
    }

    fn rig() -> Rig {
        let r = rig_with(mockup_clips());
        let first = PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_224500.mp4");
        let mut r = r;
        r.view.note_saved(&[first]);
        r
    }

    fn shot(r: &Rig) -> dejavu_win::imaging::Rgba {
        // Two frames: the first lays out and creates the rows, which ask for posters.
        let _ = render(r.ui.window(), 1120, 680, 1.0);
        advance(200);
        render(r.ui.window(), 1120, 680, 1.0)
    }

    fn count(
        img: &dejavu_win::imaging::Rgba,
        rgb: [u8; 3],
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
    ) -> usize {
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

    #[test]
    fn columns_follow_width() {
        assert_eq!(columns_for(1120.0), 4);
        assert_eq!(columns_for(960.0), 3);
        assert_eq!(columns_for(1920.0), 7);
        assert_eq!(columns_for(300.0), 2, "never fewer than two");
    }

    #[test]
    fn home_renders_like_the_mockup() {
        let r = rig();
        let img = shot(&r);
        save_png("home", &img);
        // The rail's border is its last column (the mockup's 200px border-box rail).
        for y in (60..660).step_by(20) {
            assert_eq!(px(&img, 199, y), BORDER, "rail border at y {y}");
        }
        assert_eq!(px(&img, 600, 100), BG, "main bg");
        assert_eq!(px(&img, 100, 400), BG, "rail bg");
        // The selected card's ring, on the first poster's top edge.
        assert!(
            count(&img, ACCENT, 220, 130, 440, 145) > 100,
            "selection ring"
        );
        // The rec dot in the title bar: warning pixels near x 104.
        assert!(count(&img, WARNING, 96, 14, 114, 26) > 4, "rec dot");
        // Posters drawn: the first card's flat fill below the New chip.
        assert_eq!(px(&img, 330, 220), [0x6c, 0x5f, 0x3c], "first poster");
        assert_eq!(r.ui.global::<LibraryVm>().get_title(), "Clips");
        assert_eq!(r.ui.global::<LibraryVm>().get_summary(), "8 clips · 20 min");
        assert_eq!(
            r.ui.global::<LibraryVm>().get_disk_line(),
            "679 MB · 412.0 GB free"
        );
    }

    #[test]
    fn keyboard_moves_and_opens() {
        let r = rig();
        let _ = shot(&r);
        let w = r.ui.window();
        assert!(r.ui.get_grid_focused(), "the grid has focus first");
        key(w, Key::RightArrow);
        key(w, Key::RightArrow);
        key(w, Key::Return);
        assert_eq!(
            r.opened.borrow().as_slice(),
            [PathBuf::from(r"C:\V\DejaVu\valorant_2026-11-05_205200.mp4")]
        );
        // Wraps across rows and days; Up and Down keep the column; Home and End.
        key(w, Key::RightArrow);
        key(w, Key::RightArrow);
        assert_eq!(r.view.selected(), "eldenring_2026-11-04_232011.mp4");
        key(w, Key::UpArrow);
        assert_eq!(r.view.selected(), "eldenring_2026-11-05_224500.mp4");
        key(w, Key::End);
        assert_eq!(r.view.selected(), "valorant_2026-11-04_160105.mp4");
        key(w, Key::Home);
        assert_eq!(r.view.selected(), "eldenring_2026-11-05_224500.mp4");

        // Ctrl+F, type, Esc.
        w.dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        key(w, 'f');
        w.dispatch_event(slint::platform::WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
        assert!(r.ui.get_search_focused(), "Ctrl+F focuses search");
        for c in "valo".chars() {
            key(w, c);
        }
        assert_eq!(r.view.shown_keys().len(), 3, "{:?}", r.view.shown_keys());
        let filtered = shot(&r);
        save_png("home-search", &filtered);
        key(w, Key::Escape);
        assert_eq!(r.ui.global::<LibraryVm>().get_query(), "");
        assert_eq!(r.view.shown_keys().len(), 8, "Esc clears the query");
        assert!(r.ui.get_search_focused(), "the first Esc only clears");
        key(w, Key::Escape);
        assert!(
            !r.ui.get_search_focused() && r.ui.get_grid_focused(),
            "then leaves"
        );
    }

    #[test]
    fn states_render() {
        // Empty library.
        let r = rig_with(Vec::new());
        let vm = r.ui.global::<LibraryVm>();
        let img = shot(&r);
        save_png("home-empty", &img);
        assert_eq!(vm.get_state(), HomeState::Empty as i32);
        assert_eq!(vm.get_empty_title(), "No clips yet");
        let minutes = Config::defaults(PathBuf::new()).buffer_minutes;
        assert_eq!(
            vm.get_empty_body(),
            format!(
                r"Press Alt+F10 in a game to save the last {minutes} minutes. Clips are saved to C:\V\DejaVu."
            )
        );
        assert!(vm.get_empty_action());

        // Starred, none starred.
        let mut r = rig();
        let vm = r.ui.global::<LibraryVm>();
        let view = &mut r.view;
        view.set_filter(Filter::Starred);
        assert_eq!(vm.get_state(), HomeState::Empty as i32);
        assert_eq!(vm.get_empty_title(), "No starred clips");
        assert!(!vm.get_empty_action());
        view.set_filter(Filter::All);

        // No match.
        view.set_query("zzz");
        let img = render(r.ui.window(), 1120, 680, 1.0);
        save_png("home-nomatch", &img);
        assert_eq!(vm.get_state(), HomeState::NoMatch as i32);
        assert_eq!(vm.get_empty_title(), "No clips match \"zzz\"");
        view.set_query("");
        assert_eq!(vm.get_state(), HomeState::Ready as i32);

        // Error.
        let mut snap = snapshot(Vec::new());
        snap.root = PathBuf::from(r"E:\Replays");
        snap.error = Some(r"Can't read E:\Replays: The device is not ready. (os error 21)".into());
        view.apply(&snap, &game_name, now());
        let img = render(r.ui.window(), 1120, 680, 1.0);
        save_png("home-error", &img);
        assert_eq!(vm.get_state(), HomeState::Error as i32);
        assert_eq!(vm.get_empty_title(), r"Can't read E:\Replays");
        assert_eq!(
            vm.get_error_text(),
            "The device is not ready. (os error 21)"
        );

        // Low disk: the bar is warning, the words say so.
        let mut snap = snapshot(mockup_clips().into_iter().map(|(c, _)| c).collect());
        snap.disk.free_bytes = Some(6 * GIB + 110 * MIB);
        view.apply(&snap, &game_name, now());
        let img = shot_of(&r.ui);
        save_png("home-low-disk", &img);
        assert!(vm.get_disk_low());
        assert_eq!(vm.get_disk_line(), "679 MB · 6.1 GB free, saves may fail");
        assert!(
            count(&img, WARNING, 20, 500, 190, 640) > 20,
            "the bar warns"
        );
    }

    fn shot_of(ui: &AppWindow) -> dejavu_win::imaging::Rgba {
        let _ = render(ui.window(), 1120, 680, 1.0);
        advance(200);
        render(ui.window(), 1120, 680, 1.0)
    }

    /// The first card's poster at fraction `fx` across it, half way down; and where
    /// the second card starts.
    struct Cards {
        x0: f32,
        y0: f32,
        w: f32,
        h: f32,
    }

    impl Cards {
        fn of(r: &Rig) -> Cards {
            let w = r.ui.global::<LibraryVm>().get_card_width();
            // Rail 200 + main padding 26; title bar 40 + padding 22 + header 32 + gap
            // 20 + the first day header row 27.
            Cards {
                x0: 226.0,
                y0: 141.0,
                w,
                h: w * 9.0 / 16.0,
            }
        }
        /// Card `n` (0-based, first row) at fraction `fx` across, half way down.
        fn at(&self, n: usize, fx: f32) -> (f32, f32) {
            (
                self.x0 + n as f32 * (self.w + COLUMN_GAP) + self.w * fx,
                self.y0 + self.h * 0.5,
            )
        }
        fn probe(&self, img: &dejavu_win::imaging::Rgba, n: usize) -> [u8; 3] {
            let (x, y) = self.at(n, 0.5);
            px(img, x as u32, y as u32)
        }
    }

    fn strip_requests(r: &Rig) -> Vec<(u32, u32)> {
        r.asked
            .borrow()
            .iter()
            .filter(|(p, _)| p.to_string_lossy().ends_with(".strip.jpg"))
            .map(|(_, m)| *m)
            .collect()
    }

    /// A screenshot taken at 22:50 today: newer than every mockup clip.
    fn with_screenshot() -> Vec<(ClipRecord, u32)> {
        let mut clips = mockup_clips();
        let file = "eldenring_2026-11-05_225000.png";
        let shot = ClipRecord {
            file_name: file.into(),
            path: PathBuf::from(format!(r"C:\V\DejaVu\{file}")),
            size: 3 * MIB + 200 * 1024,
            duration_100ns: None,
            width: 0,
            height: 0,
            fps_milli: 0,
            title: None,
            shot: true,
            modified: at("2026-11-05 22:50:00"),
            when: at("2026-11-05 22:50:00"),
            ..clips[0].0.clone()
        };
        clips.insert(0, (shot, 0x305070));
        clips
    }

    #[test]
    fn a_screenshot_is_a_card_with_its_picture_and_no_duration() {
        let r = rig_with(with_screenshot());
        let img = shot(&r);
        save_png("home-screenshot", &img);
        let vm = r.ui.global::<LibraryVm>();
        assert_eq!(vm.get_summary(), "8 clips · 1 screenshot · 20 min");
        assert_eq!(vm.get_clips_count(), "9");
        // It counts under its game, like a clip.
        let games = vm.get_games();
        let er = (0..games.row_count())
            .filter_map(|i| games.row_data(i))
            .find(|g| g.key == "eldenring")
            .unwrap();
        assert_eq!(er.count, "3");

        let first = vm
            .get_rows()
            .row_data(1)
            .unwrap()
            .cards
            .row_data(0)
            .unwrap();
        assert!(first.shot);
        assert_eq!(first.duration, "", "no duration chip");
        assert_eq!(first.title, "eldenring_2026-11-05_225000");
        assert_eq!(first.meta, "Screenshot · 22:50 · 3 MB");

        let cards = Cards::of(&r);
        // The picture is the poster, decoded at the poster size from the PNG.
        assert_eq!(cards.probe(&img, 0), [0x30, 0x50, 0x70]);
        let asked = r.asked.borrow().clone();
        assert!(
            asked.contains(&(
                PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_225000.png"),
                POSTER_MAX
            )),
            "{asked:?}"
        );
        // The PNG chip sits where a clip's duration does: scrim over the poster in the
        // bottom-right corner, with light text in it.
        let (x1, y1) = (
            (cards.x0 + cards.w) as u32 - 8,
            (cards.y0 + cards.h) as u32 - 7,
        );
        let corner = |n: usize| {
            let dx = n as u32 * (cards.w + COLUMN_GAP) as u32;
            let mut chip = 0;
            let mut ink = 0;
            for y in y1 - 14..y1 {
                for x in x1 + dx - 30..x1 + dx {
                    let p = px(&img, x, y);
                    if p[0] < 0x20 && p[1] < 0x28 && p[2] < 0x30 {
                        chip += 1;
                    }
                    if p.iter().all(|&c| c > 0xa0) {
                        ink += 1;
                    }
                }
            }
            (chip, ink)
        };
        let (chip, ink) = corner(0);
        assert!(chip > 80 && ink > 5, "PNG chip: {chip} scrim, {ink} ink");
        // A chip "PNG" wide, not a clip's "2:47": the left half of that box is poster.
        assert_eq!(
            px(&img, x1 - 40, y1 - 7),
            [0x30, 0x50, 0x70],
            "the chip is narrow"
        );

        // A hover asks for no strip: a screenshot has none.
        let (x, y) = cards.at(0, 0.3);
        hover(r.ui.window(), x, y);
        let img = shot(&r);
        assert!(strip_requests(&r).is_empty());
        assert_eq!(cards.probe(&img, 0), [0x30, 0x50, 0x70], "the poster stays");
    }

    #[test]
    fn a_fresh_screenshot_is_new() {
        let mut r = rig_with(with_screenshot());
        r.view.on_event(LibEvent::Saved(vec![PathBuf::from(
            r"C:\V\DejaVu\eldenring_2026-11-05_225000.png",
        )]));
        let img = shot(&r);
        save_png("home-screenshot-new", &img);
        let vm = r.ui.global::<LibraryVm>();
        let first = vm
            .get_rows()
            .row_data(1)
            .unwrap()
            .cards
            .row_data(0)
            .unwrap();
        assert!(first.shot && first.is_new);
        // The accent NEW chip in the top-left corner of the first poster.
        let cards = Cards::of(&r);
        let (x0, y0) = (cards.x0 as u32, cards.y0 as u32);
        assert!(count(&img, ACCENT, x0 + 7, y0 + 6, x0 + 40, y0 + 20) > 60);
        r.view.window_hidden();
        let first = vm
            .get_rows()
            .row_data(1)
            .unwrap()
            .cards
            .row_data(0)
            .unwrap();
        assert!(!first.is_new);
    }

    #[test]
    fn scope_is_the_filter_and_the_query() {
        let mut r = rig_with(with_screenshot());
        assert_eq!(r.view.scope(), (Filter::All, String::new()));
        r.view.set_filter(Filter::Game("valorant".into()));
        r.view.set_query("ace");
        assert_eq!(
            r.view.scope(),
            (Filter::Game("valorant".into()), "ace".to_string())
        );
    }

    #[test]
    fn only_screenshots_count_as_screenshots() {
        let mut clips = with_screenshot();
        clips.truncate(1);
        let r = rig_with(clips);
        let _ = shot(&r);
        let vm = r.ui.global::<LibraryVm>();
        assert_eq!(vm.get_summary(), "1 screenshot");
        assert_eq!(vm.get_state(), HomeState::Ready as i32);
    }

    #[test]
    fn hover_scrubs_tiles() {
        let r = rig();
        let _ = shot(&r);
        let cards = Cards::of(&r);
        let w = r.ui.window();
        let poster = [0x6c, 0x5f, 0x3c];
        assert_eq!(
            cards.probe(&shot(&r), 0),
            poster,
            "the poster before a hover"
        );
        assert!(strip_requests(&r).is_empty(), "no strip until a hover");

        let (x, y) = cards.at(0, 0.10);
        hover(w, x, y);
        let img = shot(&r);
        save_png("home-hover", &img);
        assert_eq!(cards.probe(&img, 0), rgb(tile_rgb(1)), "10 % shows tile 1");
        // The strip is decoded once, whole, on the images worker: no video.
        assert_eq!(strip_requests(&r), [STRIP_MAX]);
        assert_eq!(STRIP_MAX, (3840, 180));
        // The scrub mark: 2px of `text` at 60 % just inside the 2px ring on the bottom
        // edge, under tile 1.
        let mx = (cards.x0 + cards.w * 1.5 / 12.0) as u32;
        let bottom = (cards.y0 + cards.h) as u32;
        let mark = px(&img, mx, bottom - 3);
        let text = [0xf2u8, 0xec, 0xe2];
        let tile = rgb(tile_rgb(1));
        for ch in 0..3 {
            let want = text[ch] as f32 * 0.6 + tile[ch] as f32 * 0.4;
            assert!(
                (mark[ch] as f32 - want).abs() <= 3.0,
                "mark {mark:?} is not text at 60 % over {tile:?}"
            );
        }
        assert_eq!(px(&img, mx, bottom - 6), tile, "the mark is 2px tall");
        // Outside tile 1's slice, just inside the ring, is the tile itself.
        let off = (cards.x0 + cards.w * 6.5 / 12.0) as u32;
        assert_eq!(px(&img, off, bottom - 3), tile);

        let (x, y) = cards.at(0, 0.95);
        hover(w, x, y);
        let img = shot(&r);
        assert_eq!(
            cards.probe(&img, 0),
            rgb(tile_rgb(11)),
            "95 % shows tile 11"
        );

        // Leaving shows the poster again; coming back asks for nothing new.
        hover(w, 100.0, 400.0);
        assert_eq!(
            cards.probe(&shot(&r), 0),
            poster,
            "the poster after leaving"
        );
        let (x, y) = cards.at(0, 0.5);
        hover(w, x, y);
        assert_eq!(cards.probe(&shot(&r), 0), rgb(tile_rgb(6)));
        assert_eq!(strip_requests(&r).len(), 1, "the strip is cached");

        // A clip with no strip keeps its poster under the pointer.
        let (x, y) = cards.at(1, 0.3);
        hover(w, x, y);
        let img = shot(&r);
        assert_eq!(
            cards.probe(&img, 1),
            [0x4a, 0x55, 0x60],
            "no strip, poster stays"
        );
        assert_eq!(cards.probe(&img, 0), poster, "the first card let go");
    }

    #[test]
    fn keyboard_previews_with_comma_and_period() {
        let r = rig();
        let _ = shot(&r);
        let cards = Cards::of(&r);
        let w = r.ui.window();
        assert!(r.ui.get_grid_focused());
        let poster = [0x6c, 0x5f, 0x3c];
        key(w, '.');
        assert_eq!(
            cards.probe(&shot(&r), 0),
            rgb(tile_rgb(0)),
            "preview starts"
        );
        key(w, '.');
        key(w, '.');
        assert_eq!(cards.probe(&shot(&r), 0), rgb(tile_rgb(2)));
        key(w, ',');
        assert_eq!(cards.probe(&shot(&r), 0), rgb(tile_rgb(1)));
        for _ in 0..20 {
            key(w, '.');
        }
        assert_eq!(
            cards.probe(&shot(&r), 0),
            rgb(tile_rgb(11)),
            "stops at the end"
        );
        // Esc ends the preview and stays on the grid.
        key(w, Key::Escape);
        assert_eq!(cards.probe(&shot(&r), 0), poster);
        assert!(r.ui.get_grid_focused());
        assert_eq!(r.ui.get_view(), 0);
        // A new selection ends it too.
        key(w, ',');
        assert_eq!(cards.probe(&shot(&r), 0), rgb(tile_rgb(0)));
        key(w, Key::RightArrow);
        assert_eq!(cards.probe(&shot(&r), 0), poster, "selection moved on");
        assert_eq!(strip_requests(&r).len(), 1, "one decode for the first card");
    }

    #[test]
    fn strips_are_asked_once_and_the_cache_is_bounded() {
        let mut clips = Vec::new();
        for i in 0..40 {
            let mut c = mockup_clips()[0].0.clone();
            c.file_name = format!("eldenring_2026-11-05_21{:04}.mp4", i);
            c.when = at("2026-11-05 21:00:00") + chrono::Duration::seconds(i);
            clips.push((c, 0x6c5f3c));
        }
        // Clip 1 has no strip in the rig; the other 39 do.
        let r = rig_with(clips);
        let vm = r.ui.global::<LibraryVm>();
        let keys = r.view.shown_keys();
        for k in &keys {
            vm.invoke_hovered(k.as_str().into(), true);
            vm.invoke_hovered(k.as_str().into(), false);
        }
        assert_eq!(strip_requests(&r).len(), 40, "one request per clip");
        // The 24 newest are cached: hovering them again costs nothing, an older one
        // is decoded again.
        for k in &keys[keys.len() - STRIP_CACHE..] {
            vm.invoke_hovered(k.as_str().into(), true);
        }
        assert_eq!(
            strip_requests(&r).len(),
            40,
            "cached strips are not asked again"
        );
        vm.invoke_hovered(keys[0].as_str().into(), true);
        assert_eq!(strip_requests(&r).len(), 41, "an evicted strip is");
        let i = r.view.inner.borrow();
        assert_eq!(i.strips.len(), STRIP_CACHE);
        let drawn: usize = (0..i.model.row_count())
            .map(|r| {
                let row = i.model.row_data(r).unwrap();
                (0..row.cards.row_count())
                    .filter(|&j| row.cards.row_data(j).unwrap().has_strip)
                    .count()
            })
            .sum();
        assert_eq!(drawn, STRIP_CACHE, "cards hold only cached strips");
    }

    thread_local! {
        static SUPPORT_CLICKS: Cell<u32> = const { Cell::new(0) };
    }

    #[test]
    #[ignore = "desktop"]
    fn rail_kofi_link_opens_support_and_keeps_the_filter() {
        let r = rig();
        let vm = r.ui.global::<LibraryVm>();
        vm.invoke_pick(2, "valorant".into());
        let before = SUPPORT_CLICKS.with(Cell::get);
        vm.invoke_pick(4, "".into());
        assert_eq!(
            SUPPORT_CLICKS.with(Cell::get),
            before + 1,
            "the link ran once"
        );
        assert_eq!(vm.get_filter_kind(), 2, "the filter stays");
        assert_eq!(vm.get_title(), "Valorant");
        // Drawn at the rail's foot, under the disk line.
        let img = shot(&r);
        save_png("home-kofi", &img);
        // Text pixels in the rail's last 30 rows (the link's line), left of its border.
        let (h, area) = (img.height, 180 * 30);
        let plain = count(&img, BG, 10, h - 30, 190, h);
        assert!(area - plain > 40, "the Ko-fi link at the rail's foot");
    }

    #[test]
    fn rail_picks_filter_by_game() {
        let r = rig();
        let vm = r.ui.global::<LibraryVm>();
        vm.invoke_pick(2, "valorant".into());
        assert_eq!(r.view.shown_keys().len(), 3);
        assert_eq!(vm.get_title(), "Valorant");
        assert_eq!(vm.get_filter_kind(), 2);
        vm.invoke_pick(0, "".into());
        assert_eq!(r.view.shown_keys().len(), 8);
        assert_eq!(vm.get_games().row_count(), 4);
    }

    #[test]
    fn new_chip_clears_when_hidden() {
        let mut r = rig();
        let has_new = |ui: &AppWindow| {
            let rows = ui.global::<LibraryVm>().get_rows();
            (0..rows.row_count()).any(|i| {
                let row = rows.row_data(i).unwrap();
                (0..row.cards.row_count()).any(|j| row.cards.row_data(j).unwrap().is_new)
            })
        };
        assert!(has_new(&r.ui));
        r.view.window_hidden();
        assert!(!has_new(&r.ui));
    }

    #[test]
    fn scroll_position_survives_open_and_back() {
        // 200 clips over 40 days: far more rows than fit.
        let mut clips = Vec::new();
        for d in 0..40 {
            for k in 0..5 {
                let file = format!("valorant_2026-09-{:02}_1{k}0000.mp4", 1 + d % 28);
                let when = format!("2026-09-{:02} 1{k}:00:00", 1 + d % 28);
                let mut c = mockup_clips()[1].0.clone();
                c.file_name = format!("{d}_{file}");
                c.path = PathBuf::from(format!(r"C:\V\DejaVu\{}", c.file_name));
                c.when = at(&when) - chrono::Duration::days((d / 28) as i64 * 30);
                clips.push((c, 0x4a5560));
            }
        }
        let r = rig_with(clips);
        let _ = shot(&r);
        let vm = r.ui.global::<LibraryVm>();
        // Row 20 of the list.
        let y = r.view.inner.borrow().row_top(20);
        vm.set_viewport_y(-y);
        let _ = shot(&r);
        let before = r.ui.get_home_viewport_y();
        assert!(before < -100.0, "scrolled: {before}");
        // Open: the player view (plan Task 18) stands in as view 1; then Esc.
        r.ui.set_view(1);
        let _ = shot(&r);
        key(r.ui.window(), Key::Escape);
        assert_eq!(r.ui.get_view(), 0, "Esc returns home");
        let _ = shot(&r);
        assert_eq!(r.ui.get_home_viewport_y(), before);
    }

    #[test]
    fn width_changes_keep_the_selection_in_view() {
        let mut r = rig();
        let _ = shot(&r);
        key(r.ui.window(), Key::End);
        r.view.set_columns_for(960.0);
        assert_eq!(r.ui.global::<LibraryVm>().get_columns(), 3);
        assert_eq!(r.view.selected(), "valorant_2026-11-04_160105.mp4");
        // 8 clips in 3 columns: two days of 4 make 2 rows each.
        assert_eq!(r.view.inner.borrow().rows.len(), 6);
    }

    #[test]
    fn posters_are_asked_once_and_the_cache_is_bounded() {
        init();
        let ui = AppWindow::new().unwrap();
        let calls = Rc::new(Cell::new(0));
        let mut clips = Vec::new();
        let mut colors = HashMap::new();
        for i in 0..150 {
            let mut c = mockup_clips()[1].0.clone();
            c.file_name = format!("valorant_2026-11-05_21{:04}.mp4", i);
            c.when = at("2026-11-05 21:00:00") + chrono::Duration::seconds(i);
            let k = clip_key(&c.file_name);
            colors.insert(
                ThumbPaths::in_dir(std::path::Path::new(r"C:\thumbs"), &k).poster,
                0x4a5560,
            );
            clips.push(c);
        }
        let mut view =
            HomeView::with_parts(&ui, fake_loader(colors, calls.clone()), Actions::none());
        view.apply(&snapshot(clips), &game_name, now());
        let rows = view.inner.borrow().rows.len();
        for r in 0..rows {
            view.row_shown(r);
        }
        let asked = calls.get();
        assert_eq!(asked, 150, "one request per poster");
        let rows = view.inner.borrow().rows.len();
        for r in 0..rows {
            view.row_shown(r);
        }
        assert_eq!(calls.get(), asked, "no second request");
        // Past the cache: the oldest posters go, and their rows drop them too.
        let mut more = Vec::new();
        let mut colors = HashMap::new();
        for i in 0..300 {
            let mut c = mockup_clips()[1].0.clone();
            c.file_name = format!("valorant_2026-11-04_21{:04}.mp4", i);
            c.when = at("2026-11-04 21:00:00") + chrono::Duration::seconds(i);
            let k = clip_key(&c.file_name);
            colors.insert(
                ThumbPaths::in_dir(std::path::Path::new(r"C:\thumbs"), &k).poster,
                0x4a5560,
            );
            more.push(c);
        }
        let mut view =
            HomeView::with_parts(&ui, fake_loader(colors, calls.clone()), Actions::none());
        view.apply(&snapshot(more), &game_name, now());
        let rows = view.inner.borrow().rows.len();
        for r in 0..rows {
            view.row_shown(r);
        }
        let i = view.inner.borrow();
        assert_eq!(i.posters.len(), POSTER_CACHE);
        let drawn: usize = (0..i.model.row_count())
            .map(|r| {
                let row = i.model.row_data(r).unwrap();
                (0..row.cards.row_count())
                    .filter(|&j| row.cards.row_data(j).unwrap().has_poster)
                    .count()
            })
            .sum();
        assert_eq!(drawn, POSTER_CACHE, "rows hold only cached posters");
    }

    #[test]
    #[ignore = "perf"]
    fn apply_is_fast() {
        if cfg!(debug_assertions) {
            println!("SKIP: run with --profile test-release");
            return;
        }
        init();
        let ui = AppWindow::new().unwrap();
        let mut view = HomeView::with_parts(&ui, Rc::new(|_, _, _| {}), Actions::none());
        let mut clips = Vec::new();
        for i in 0..5000i64 {
            let mut c = mockup_clips()[i as usize % 8].0.clone();
            c.file_name = format!("{}_{i}.mp4", c.game);
            c.when = at("2026-11-05 21:00:00") - chrono::Duration::minutes(i * 37);
            clips.push(c);
        }
        let snap = Arc::new(snapshot(clips));
        // Warm once, then measure.
        view.apply(&snap, &game_name, now());
        let t = std::time::Instant::now();
        view.apply(&snap, &game_name, now());
        let took = t.elapsed();
        println!("apply of 5,000 clips: {took:?}");
        assert!(took < Duration::from_millis(10), "{took:?}");
    }

    #[test]
    fn job_progress_on_cards() {
        let mut r = rig_with(mockup_clips());
        let _ = shot(&r);
        let keys = r.view.shown_keys();
        r.view
            .set_job(&keys[0], Some(&JobState::Running { pct: 42 }));
        r.view.set_job(
            &keys[1],
            Some(&JobState::Paused {
                pct: 42,
                reason: dejavu_core::idle::REASON_GAME,
            }),
        );
        // Queued dresses nothing.
        r.view.set_job(&keys[2], Some(&JobState::Queued));
        let img = shot(&r);
        save_png("home-shrinking", &img);
        let cards = Cards::of(&r);
        // The bar is 4px tall, 8px in from the poster's sides and 6px up from its bottom
        // edge, so it never touches the selection ring that runs 2px outside the poster.
        let bottom = (cards.y0 + cards.h) as u32 - 1;
        let mid = bottom - 7;
        for n in 0..2 {
            let x0 = cards.x0 + n as f32 * (cards.w + COLUMN_GAP);
            let bar = |f: f32| (x0 + 8.0 + (cards.w - 16.0) * f) as u32;
            assert_eq!(
                px(&img, bar(0.42) - 4, mid),
                ACCENT,
                "card {n}: accent to 42 %"
            );
            assert_eq!(
                px(&img, bar(0.42) - 4, mid - 1),
                ACCENT,
                "card {n}: 4px tall"
            );
            assert_ne!(
                px(&img, bar(0.42) + 4, mid),
                ACCENT,
                "card {n}: track after 42 %"
            );
            assert_ne!(
                px(&img, bar(0.42) - 4, mid - 4),
                ACCENT,
                "card {n}: only 4px"
            );
            // Card 0 is selected: its ring owns the edge. Card 1's edge has no bar.
            if n == 1 {
                assert_ne!(
                    px(&img, bar(0.2), bottom),
                    ACCENT,
                    "card {n}: not on the edge"
                );
            }
        }
        let x0 = cards.x0 + 2.0 * (cards.w + COLUMN_GAP);
        assert_ne!(
            px(&img, (x0 + cards.w * 0.2) as u32, mid),
            ACCENT,
            "a queued card has no bar"
        );
        // The words in the meta line's place: text while running, dim while paused.
        let meta = |n: usize| {
            let x0 = cards.x0 + n as f32 * (cards.w + COLUMN_GAP);
            let y0 = (cards.y0 + cards.h + 27.0) as u32;
            let mut bright = 0;
            let mut drawn = 0;
            for y in y0..y0 + 14 {
                for x in x0 as u32..(x0 + cards.w * 0.6) as u32 {
                    let p = px(&img, x, y);
                    if p[0] > 200 {
                        bright += 1;
                    }
                    if p[0] > 90 {
                        drawn += 1;
                    }
                }
            }
            (bright, drawn)
        };
        let (bright, _) = meta(0);
        assert!(bright > 20, "running words are text color ({bright})");
        let (bright, drawn) = meta(1);
        assert_eq!(bright, 0, "paused words are dim");
        assert!(drawn > 20, "paused words are drawn");
        let row = r.ui.global::<LibraryVm>().get_rows().row_data(1).unwrap();
        let card = |n| row.cards.row_data(n).unwrap();
        assert_eq!(card(0).job, "Re-encoding 42%");
        assert_eq!(card(1).job, "Re-encoding paused");
        assert_eq!(card(2).job, "");
        assert!((card(0).job_pct - 0.42).abs() < 1e-6);
        assert!(card(0).job_running && !card(1).job_running);

        // The job ends: the meta line comes back.
        r.view.set_job(&keys[0], None);
        let row = r.ui.global::<LibraryVm>().get_rows().row_data(1).unwrap();
        assert_eq!(row.cards.row_data(0).unwrap().job, "");
    }

    #[test]
    fn job_out_of_view_is_written_when_its_row_shows() {
        let mut r = rig_with(mockup_clips());
        let _ = shot(&r);
        let keys = r.view.shown_keys();
        let last = keys.last().unwrap().clone();
        let place = r.view.inner.borrow().place.get(&last).copied().unwrap();
        r.ui.global::<LibraryVm>().set_list_height(100.0);
        assert!(!r.view.inner.borrow().visible_rows().contains(&place.0));
        r.view.set_job(&last, Some(&JobState::Running { pct: 10 }));
        let card = |r: &Rig| {
            r.ui.global::<LibraryVm>()
                .get_rows()
                .row_data(place.0)
                .unwrap()
                .cards
                .row_data(place.1)
                .unwrap()
        };
        assert_eq!(card(&r).job, "", "out of view: not written yet");
        r.view.row_shown(place.0);
        assert_eq!(card(&r).job, "Re-encoding 10%", "written as the row shows");
    }
}
