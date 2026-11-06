//! The player view: the clip in the video well, its actions, the same-game list and the
//! keys (plan stage 2 Task 18).
//!
//! Slint thread only. `PlayerController` owns what `PlayerVm` shows and drives a
//! [`Backend`]: in the app that is the video surface, the `DejaVu video` thread
//! (`dejavu_win::player`), the library and the shell; tests swap in a recording fake.
//!
//! The video surface is a native child window over the well, so Slint cannot draw on
//! it. It is shown only while the player is the visible view, the window is shown and
//! not minimized, and nothing of Slint's needs the well's space: no delete question,
//! no rename editor, no error.
//!
//! Delete releases the file before it asks the library: the engine's byte stream holds
//! the clip open, and recycling an open file fails with a sharing violation. Confirming
//! closes the engine, waits (asynchronously, at most 3 s) for its `Closed`, and only
//! then sends the delete.
//!
//! Trim (Task 19): the clip's keyframes are read on the `DejaVu keyframes` worker when
//! it opens, and until they arrive the trim controls stay off. Save trim hands the
//! snapped start and the out-point to `Library::trim`; one trim writes at a time, and
//! the original stays open and untouched.

use dejavu_core::job_proto::{JobState, job_fraction, job_text};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use dejavu_core::image_math::{TILE, TILES};
use dejavu_core::library as lib;
use dejavu_core::library::ClipRecord;
use dejavu_core::library_store::clip_key;
use dejavu_core::log;
use dejavu_win::player::{self as engine, Player, PlayerEvent, PlayerOptions};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::images::{Loader, Pixels};
use super::trim::{self, TrimState};
use super::{AppWindow, ListRow, PlayerVm};
use crate::jobs::{EXPORT_CANCELLED, ExportEvent};
use crate::library::{LibEvent, Snapshot};

/// How long a delete waits for the engine to let go of the file.
const CLOSE_WAIT: Duration = Duration::from_secs(3);
/// How long an info notice stays.
const NOTICE_FOR: Duration = Duration::from_secs(3);
/// The arrow keys' seek, in 100 ns.
const SEC: i64 = 10_000_000;
/// List posters kept decoded.
const POSTER_CACHE: usize = 200;
/// A 92 px poster at 2x.
const POSTER_MAX: (u32, u32) = (192, 108);
/// The hover strip as saved, decoded at full size for the trim bar.
const STRIP_MAX: (u32, u32) = (TILES * TILE.0, TILE.1);
/// Mirrors player.slint's `ListMetrics.row-height`.
const ROW_HEIGHT: f32 = 68.0;
/// Above and below the list's rows: the title bar, list header, chips and footer.
const AROUND_LIST: f32 = 40.0 + 46.0 + 32.0 + 44.0;

/// What the player asks of the rest of the app. Every call returns at once.
pub trait Backend {
    fn open(&mut self, path: &Path);
    fn play(&mut self);
    fn pause(&mut self);
    fn seek(&mut self, t_100ns: i64);
    fn step(&mut self, frames: i32);
    fn set_volume(&mut self, v: f64);
    fn set_muted(&mut self, m: bool);
    /// Shuts the engine down and closes the file; `PlayerEvent::Closed` follows.
    fn close(&mut self);
    /// The video surface at `rect` (window client pixels), shown or hidden.
    fn place(&mut self, rect: (i32, i32, u32, u32), visible: bool);
    fn delete(&mut self, path: &Path, permanently: bool);
    fn set_star(&mut self, file: &str, on: bool);
    fn set_title(&mut self, file: &str, title: Option<String>);
    fn reveal(&mut self, path: &Path);
    fn copy(&mut self, path: &Path) -> Result<(), String>;
    /// Volume or mute changed: remembered in `window.json`.
    fn audio_changed(&mut self, volume: f64, muted: bool);
    /// Reads the clip's keyframes off the UI thread; `keys_loaded` follows.
    fn load_keys(&mut self, path: &Path);
    /// Asks the library for a trim; `false` when there is no library to ask.
    fn trim(&mut self, src: &Path, start_key: i64, out: i64) -> bool;
    /// The clip the player has open, or `None` once it let go: the job service never
    /// swaps the open clip.
    fn set_open_clip(&mut self, path: Option<&Path>);
    /// Starts a Discord export of `src` (`JobService::export`); `ExportEvent`s follow.
    fn export(&mut self, src: &Path);
    /// Stops the running export.
    fn cancel_export(&mut self);
}

/// One clip's Discord export as the player shows it.
#[derive(Debug, Clone, PartialEq)]
struct ExportUi {
    /// player.slint's `export-state`: 1 running, 2 done, 3 refused, 4 failed.
    state: i32,
    pct: f32,
    /// The notice row's words (states 2 to 4).
    text: String,
    /// The exported file, once done.
    out: Option<PathBuf>,
}

const EXPORT_RUNNING: i32 = 1;
const EXPORT_DONE: i32 = 2;
const EXPORT_REFUSED: i32 = 3;
const EXPORT_FAILED: i32 = 4;

/// `m:ss`, for the Refused notice.
fn mss(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The words of an export's notice row, and its state.
fn export_ui(ev: &ExportEvent) -> Option<ExportUi> {
    let ui = |state, pct, text: String, out| {
        Some(ExportUi {
            state,
            pct,
            text,
            out,
        })
    };
    match ev {
        ExportEvent::Started { .. } => ui(EXPORT_RUNNING, 0.0, String::new(), None),
        ExportEvent::Progress { pct, .. } => ui(
            EXPORT_RUNNING,
            f32::from(*pct).min(100.0) / 100.0,
            String::new(),
            None,
        ),
        ExportEvent::Done {
            out, bytes, rough, ..
        } => {
            let name = out
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut text = format!("Saved {name} ({}).", lib::fmt_size(*bytes));
            if *rough {
                text.push_str(" It fits, but it looks rough. Trim it shorter for a sharper copy.");
            }
            ui(EXPORT_DONE, 1.0, text, Some(out.clone()))
        }
        ExportEvent::Refused { max_secs, .. } => ui(
            EXPORT_REFUSED,
            0.0,
            format!(
                "This clip is too long to fit 10 MB and still look good. Trim it to about {} first.",
                mss(*max_secs)
            ),
            None,
        ),
        // Cancel asked for it: nothing to say.
        ExportEvent::Failed { message, .. } if message == EXPORT_CANCELLED => None,
        ExportEvent::Failed { message, .. } => ui(
            EXPORT_FAILED,
            0.0,
            format!("Couldn't export: {message}"),
            None,
        ),
    }
}

fn export_src(ev: &ExportEvent) -> &Path {
    match ev {
        ExportEvent::Started { src }
        | ExportEvent::Progress { src, .. }
        | ExportEvent::Done { src, .. }
        | ExportEvent::Refused { src, .. }
        | ExportEvent::Failed { src, .. } => src,
    }
}

fn key_of(path: &Path) -> String {
    path.file_name()
        .map(|n| clip_key(&n.to_string_lossy()))
        .unwrap_or_default()
}

/// The link after the notice.
#[derive(Debug, Clone, PartialEq)]
enum NoticeAction {
    None,
    /// `Open`: the clip a trim just wrote.
    Open(PathBuf),
    /// `Try again`: the trim that failed.
    Retry,
}

/// One trim request: the source, the snapped start and the out-point.
type TrimRequest = (PathBuf, i64, i64);

/// Where a delete is. The surface stays hidden in every state but `Idle`.
#[derive(Debug, Clone, PartialEq)]
pub enum DeleteState {
    Idle,
    /// The inline question shows: Recycle Bin (`false`) or permanent (`true`).
    Asking {
        permanently: bool,
    },
    /// The engine was asked to close; `attempt` names this attempt's timeout.
    Closing {
        permanently: bool,
        attempt: u64,
    },
    /// The library was asked; `next` opens after it succeeds.
    Deleting {
        permanently: bool,
        next: Option<String>,
    },
}

impl DeleteState {
    /// player.slint's `confirm-delete`: 0 none, 1 recycle, 2 permanent.
    fn confirm_kind(&self) -> i32 {
        match self {
            DeleteState::Asking { permanently: false } => 1,
            DeleteState::Asking { permanently: true } => 2,
            _ => 0,
        }
    }
}

struct Inner {
    ui: slint::Weak<AppWindow>,
    backend: Box<dyn Backend>,
    snap: Option<Arc<Snapshot>>,
    names: HashMap<String, String>,
    today: NaiveDate,
    /// The player is the visible view.
    open: bool,
    /// The window is shown and not minimized.
    shown: bool,
    key: String,
    clip: Option<ClipRecord>,
    all_games: bool,
    /// List order, by clip key.
    keys: Vec<String>,
    model: Rc<VecModel<ListRow>>,
    posters: HashMap<String, (Image, u64)>,
    asked: HashSet<String>,
    tick: u64,
    rect: (f32, f32, f32, f32),
    scale: f32,
    duration: i64,
    position: i64,
    playing: bool,
    volume: f64,
    muted: bool,
    error: Option<String>,
    delete: DeleteState,
    /// The engine was closed for a delete and must reopen if the clip stays.
    closed_for_delete: bool,
    attempt: u64,
    notice_gen: u64,
    notice_action: NoticeAction,
    renaming: bool,
    /// The selection, once the keyframes are known.
    trim: Option<TrimState>,
    /// A trim is writing (one at a time).
    trim_busy: bool,
    /// The last trim sent, for `Try again`.
    trim_retry: Option<TrimRequest>,
    /// The handle dragged last: `true` for the in-point.
    dragged_in: bool,
    /// One frame of the current clip, in 100 ns.
    frame: i64,
    strip: Option<Image>,
    strip_asked: bool,
    /// Background job states by clip key; a queued clip has none.
    jobs: HashMap<String, JobState>,
    /// Discord exports by source clip key: the running one, and finished ones until
    /// the player lets go.
    exports: HashMap<String, ExportUi>,
}

/// The player's Rust side. The window keeps one for its life.
pub struct PlayerController {
    inner: Rc<RefCell<Inner>>,
    loader: Loader,
}

impl PlayerController {
    /// The live controller: the real engine, library and shell.
    pub fn new(window: &AppWindow) -> PlayerController {
        let saved = super::placement::load();
        let loader = super::images::Images::start().loader();
        let backend = LiveBackend::new(window.as_weak(), saved.volume, saved.muted);
        let c = PlayerController::with_parts(
            window,
            Box::new(backend),
            loader,
            (saved.volume, saved.muted),
        );
        c.inner.borrow_mut().today = chrono::Local::now().date_naive();
        c
    }

    /// The controller with its backend and poster loader given (tests use fakes).
    pub fn with_parts(
        window: &AppWindow,
        backend: Box<dyn Backend>,
        loader: Loader,
        (volume, muted): (f64, bool),
    ) -> PlayerController {
        let model = Rc::new(VecModel::<ListRow>::default());
        let vm = window.global::<PlayerVm>();
        vm.set_rows(ModelRc::from(model.clone()));
        vm.set_volume(volume as f32);
        vm.set_muted(muted);
        let inner = Rc::new(RefCell::new(Inner {
            ui: window.as_weak(),
            backend,
            snap: None,
            names: HashMap::new(),
            today: chrono::Local::now().date_naive(),
            open: false,
            shown: true,
            key: String::new(),
            clip: None,
            all_games: false,
            keys: Vec::new(),
            model,
            posters: HashMap::new(),
            asked: HashSet::new(),
            tick: 0,
            rect: (0.0, 0.0, 0.0, 0.0),
            scale: 1.0,
            duration: 0,
            position: 0,
            playing: false,
            volume,
            muted,
            error: None,
            delete: DeleteState::Idle,
            closed_for_delete: false,
            attempt: 0,
            notice_gen: 0,
            notice_action: NoticeAction::None,
            renaming: false,
            trim: None,
            trim_busy: false,
            trim_retry: None,
            dragged_in: false,
            frame: trim::frame_100ns(0),
            strip: None,
            strip_asked: false,
            jobs: HashMap::new(),
            exports: HashMap::new(),
        }));
        let c = PlayerController { inner, loader };
        c.wire(&vm);
        c
    }

    fn handle(&self) -> Handle {
        Handle {
            inner: Rc::downgrade(&self.inner),
            loader: Rc::downgrade(&self.loader),
        }
    }

    fn wire(&self, vm: &PlayerVm<'_>) {
        let h = self.handle();
        vm.on_toggle_play(move || h.with(|i| i.toggle_play()));
        let h = self.handle();
        vm.on_seek_to(move |s| h.with(|i| i.seek_secs(f64::from(s))));
        let h = self.handle();
        vm.on_step(move |n| h.with(|i| i.step(n)));
        let h = self.handle();
        vm.on_next(move |d| h.run(|c| c.next(d)));
        let h = self.handle();
        vm.on_open_row(move |key| {
            h.run(|c| {
                let snap = c.inner.borrow().snap.clone();
                if let Some(snap) = snap {
                    c.open(&key, &snap);
                }
            })
        });
        let h = self.handle();
        vm.on_show_all(move |on| h.run(|c| c.show_all(on)));
        let h = self.handle();
        vm.on_star(move || h.with(|i| i.star()));
        let h = self.handle();
        vm.on_delete(move || h.with(|i| i.ask_delete()));
        let h = self.handle();
        vm.on_confirm(move |yes| h.run(|c| c.confirm(yes)));
        let h = self.handle();
        vm.on_reveal(move || h.with(|i| i.reveal()));
        let h = self.handle();
        vm.on_copy(move || h.run(|c| c.copy()));
        let h = self.handle();
        vm.on_set_volume(move |v| h.with(|i| i.set_volume(f64::from(v))));
        let h = self.handle();
        vm.on_toggle_mute(move || h.with(|i| i.toggle_mute()));
        let h = self.handle();
        vm.on_rename(move |t| h.with(|i| i.rename(&t)));
        let h = self.handle();
        vm.on_renaming_changed(move || {
            h.with(|i| {
                i.renaming = i.vm(|vm| vm.get_renaming()).unwrap_or(false);
                i.place();
            })
        });
        let h = self.handle();
        vm.on_video_rect_changed(move || {
            h.run(|c| {
                let read = c.inner.borrow().read_rect();
                if let Some((rect, scale)) = read {
                    c.layout_changed(rect, scale);
                }
            })
        });
        let h = self.handle();
        vm.on_row_shown(move |r| h.run(|c| c.row_shown(r.max(0) as usize)));
        let h = self.handle();
        vm.on_set_in(move |t| h.with(|i| i.move_point(true, f64::from(t))));
        let h = self.handle();
        vm.on_set_out(move |t| h.with(|i| i.move_point(false, f64::from(t))));
        let h = self.handle();
        vm.on_mark_in(move || h.with(|i| i.mark(true)));
        let h = self.handle();
        vm.on_mark_out(move || h.with(|i| i.mark(false)));
        let h = self.handle();
        vm.on_trim_drag_end(move || h.with(|i| i.drag_end()));
        let h = self.handle();
        vm.on_save_trim(move || h.with(|i| i.save_trim()));
        let h = self.handle();
        vm.on_notice_act(move || h.run(|c| c.notice_act()));
        let h = self.handle();
        vm.on_export(move || h.with(|i| i.start_export()));
        let h = self.handle();
        vm.on_cancel_export(move || h.with(|i| i.cancel_export()));
        let h = self.handle();
        vm.on_show_export(move || h.with(|i| i.reveal_export()));
        let h = self.handle();
        vm.on_copy_export(move || h.run(|c| c.copy_export()));
    }

    /// One `ExportEvent` from the job service, on the Slint thread.
    pub fn export_event(&mut self, ev: &ExportEvent) {
        self.inner.borrow_mut().export_event(ev);
    }

    /// Opens clip `key` of `snap` in the player and shows the player view.
    pub fn open(&mut self, key: &str, snap: &Snapshot) {
        let opened = self.inner.borrow_mut().open(key, snap);
        if opened {
            self.load_visible();
            self.load_strip();
        }
    }

    /// On the Slint thread: the keyframes of `path`, read when it opened.
    pub fn keys_loaded(&mut self, path: &Path, keys: trim::Keys) {
        self.inner.borrow_mut().keys_loaded(path, keys);
    }

    /// Back, Esc, Alt+Left or a rail pick: the surface hides and the decoder is let go.
    pub fn leave(&mut self) {
        self.inner.borrow_mut().leave();
    }

    /// The user closed the window: the clip is let go and home shows next time.
    pub fn window_hidden(&mut self) {
        if !self.inner.borrow().open {
            return;
        }
        self.leave();
        let ui = self.inner.borrow().ui.upgrade();
        if let Some(ui) = ui {
            ui.invoke_go_home();
        }
    }

    /// One clip's background job (`None` when it has none, or is only queued). Shown
    /// under the meta row while that clip is open.
    pub fn set_job(&mut self, key: &str, state: Option<&JobState>) {
        let mut i = self.inner.borrow_mut();
        let key = key.to_lowercase();
        match state.filter(|s| **s != JobState::Queued) {
            Some(s) => i.jobs.insert(key.clone(), s.clone()),
            None => i.jobs.remove(&key),
        };
        if i.open && i.key == key {
            i.show_job();
        }
    }

    /// One engine event, on the Slint thread.
    pub fn on_event(&mut self, e: PlayerEvent) {
        self.inner.borrow_mut().on_event(e);
    }

    /// One library event, on the Slint thread.
    pub fn on_lib_event(&mut self, ev: &LibEvent) {
        let after = match ev {
            LibEvent::Snapshot(snap) => self.inner.borrow_mut().snapshot(snap.clone()),
            LibEvent::Failed { action, message } => {
                self.inner.borrow_mut().failed(action, message);
                After::Nothing
            }
            LibEvent::Trimmed(path) => {
                self.inner.borrow_mut().trim_done(path);
                After::Nothing
            }
            LibEvent::ThumbsReady(key) => {
                if *key == self.inner.borrow().key {
                    self.load_strip();
                }
                After::Nothing
            }
            LibEvent::Saved(_) => After::Nothing,
        };
        match after {
            After::Nothing => self.load_visible(),
            After::Open(key) => {
                let snap = self.inner.borrow().snap.clone();
                if let Some(snap) = snap {
                    self.open(&key, &snap);
                }
            }
            After::Home => {
                self.leave();
                let ui = self.inner.borrow().ui.upgrade();
                if let Some(ui) = ui {
                    ui.invoke_go_home();
                }
            }
        }
    }

    /// The well moved or the scale changed: the surface follows, in physical pixels.
    pub fn layout_changed(&mut self, rect_logical: (f32, f32, f32, f32), scale: f32) {
        self.inner.borrow_mut().layout_changed(rect_logical, scale);
    }

    /// The window was shown (`true`) or minimized or hidden (`false`).
    pub fn shown_changed(&mut self, on: bool) {
        let mut i = self.inner.borrow_mut();
        i.shown = on;
        i.place();
    }

    /// The scale may have changed under an unchanged logical rect (a DPI change).
    pub fn refresh_layout(&mut self) {
        let mut i = self.inner.borrow_mut();
        if let Some((rect, scale)) = i.read_rect() {
            i.layout_changed(rect, scale);
        }
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        self.inner.borrow().open
    }

    #[cfg(test)]
    fn delete_state(&self) -> DeleteState {
        self.inner.borrow().delete.clone()
    }

    fn next(&mut self, d: i32) {
        let target = {
            let i = self.inner.borrow();
            if i.delete != DeleteState::Idle {
                return;
            }
            let Some(at) = i.keys.iter().position(|k| *k == i.key) else {
                return;
            };
            let to = at as i64 + i64::from(d);
            if to < 0 || to as usize >= i.keys.len() {
                return;
            }
            i.keys[to as usize].clone()
        };
        let snap = self.inner.borrow().snap.clone();
        if let Some(snap) = snap {
            self.open(&target, &snap);
        }
    }

    fn show_all(&mut self, on: bool) {
        {
            let mut i = self.inner.borrow_mut();
            if i.all_games == on {
                return;
            }
            i.all_games = on;
            i.rebuild_rows();
            i.scroll_to_current();
        }
        self.load_visible();
    }

    fn confirm(&mut self, yes: bool) {
        let attempt = self.inner.borrow_mut().confirm(yes);
        if let Some(attempt) = attempt {
            self.arm_close_timeout(attempt);
        }
    }

    fn arm_close_timeout(&self, attempt: u64) {
        let weak = Rc::downgrade(&self.inner);
        slint::Timer::single_shot(CLOSE_WAIT, move || {
            if let Some(inner) = weak.upgrade() {
                inner.borrow_mut().close_timed_out(attempt);
            }
        });
    }

    fn copy(&mut self) {
        let attempt = self.inner.borrow_mut().copy();
        self.clear_later(attempt);
    }

    /// Done's Copy: the exported file, not the source, on the clipboard.
    fn copy_export(&mut self) {
        let attempt = self.inner.borrow_mut().copy_export();
        self.clear_later(attempt);
    }

    /// The info notice `attempt` leaves after `NOTICE_FOR`.
    fn clear_later(&self, attempt: Option<u64>) {
        if let Some(attempt) = attempt {
            let weak = Rc::downgrade(&self.inner);
            slint::Timer::single_shot(NOTICE_FOR, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().clear_notice(attempt);
                }
            });
        }
    }

    /// The notice's link: open the new trim, or send the failed trim again.
    fn notice_act(&mut self) {
        let action = self.inner.borrow().notice_action.clone();
        match action {
            NoticeAction::Open(path) => {
                let key = path
                    .file_name()
                    .map(|n| clip_key(&n.to_string_lossy()))
                    .unwrap_or_default();
                let snap = self.inner.borrow().snap.clone();
                if let Some(snap) = snap {
                    self.open(&key, &snap);
                }
            }
            NoticeAction::Retry => self.inner.borrow_mut().retry_trim(),
            NoticeAction::None => {}
        }
    }

    /// The current clip's strip for the trim bar, once, if it has one on disk.
    fn load_strip(&mut self) {
        let path = {
            let mut i = self.inner.borrow_mut();
            if i.strip.is_some() || i.strip_asked || !i.open {
                return;
            }
            let Some(t) = i.snap.as_ref().and_then(|s| s.thumbs.get(&i.key)) else {
                return;
            };
            let path = t.strip.clone();
            i.strip_asked = true;
            path
        };
        let key = self.inner.borrow().key.clone();
        let weak = Rc::downgrade(&self.inner);
        (self.loader)(
            path,
            STRIP_MAX,
            Box::new(move |px| {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().strip_ready(&key, px);
                }
            }),
        );
    }

    fn row_shown(&mut self, r: usize) {
        let load = self.inner.borrow_mut().poster_load(r);
        self.start(load.into_iter().collect());
    }

    /// Posters for the rows near the top of the list's current scroll.
    fn load_visible(&mut self) {
        let loads = {
            let mut i = self.inner.borrow_mut();
            let y = i.vm(|vm| -vm.get_list_viewport_y()).unwrap_or(0.0).max(0.0);
            let first = (y / ROW_HEIGHT) as usize;
            let rows = (i.list_height() / ROW_HEIGHT).ceil() as usize + 1;
            (first..first + rows)
                .filter_map(|r| i.poster_load(r))
                .collect::<Vec<_>>()
        };
        self.start(loads);
    }

    /// Starts poster loads outside the borrow: a loader may answer at once.
    fn start(&self, loads: Vec<(String, PathBuf)>) {
        for (key, path) in loads {
            let weak = Rc::downgrade(&self.inner);
            (self.loader)(
                path,
                POSTER_MAX,
                Box::new(move |px| {
                    if let Some(inner) = weak.upgrade() {
                        inner.borrow_mut().poster_ready(&key, px);
                    }
                }),
            );
        }
    }
}

/// What a library event leaves to do once the borrow is released.
enum After {
    Nothing,
    Open(String),
    Home,
}

/// Weak handles for the markup's callbacks, which the window owns.
#[derive(Clone)]
struct Handle {
    inner: Weak<RefCell<Inner>>,
    loader: Weak<super::images::LoadFn>,
}

impl Handle {
    /// Runs `f` on the state; skipped when it is busy (a re-entrant call).
    fn with(&self, f: impl FnOnce(&mut Inner)) {
        if let Some(inner) = self.inner.upgrade()
            && let Ok(mut i) = inner.try_borrow_mut()
        {
            f(&mut i);
        }
    }

    fn run(&self, f: impl FnOnce(&mut PlayerController)) {
        let (Some(inner), Some(loader)) = (self.inner.upgrade(), self.loader.upgrade()) else {
            return;
        };
        if inner.try_borrow_mut().is_err() {
            return;
        }
        let mut c = PlayerController { inner, loader };
        f(&mut c);
    }
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn secs(t_100ns: i64) -> f32 {
    (t_100ns as f64 / SEC as f64) as f32
}

impl Inner {
    fn vm<R>(&self, f: impl FnOnce(&PlayerVm<'_>) -> R) -> Option<R> {
        let ui = self.ui.upgrade()?;
        let vm = ui.global::<PlayerVm>();
        Some(f(&vm))
    }

    fn name(&self, key: &str) -> String {
        self.names
            .get(key)
            .cloned()
            .unwrap_or_else(|| lib::display_game_fallback(key))
    }

    fn set_snap(&mut self, snap: Arc<Snapshot>) {
        self.names = snap
            .games
            .iter()
            .map(|g| (g.key.clone(), g.name.clone()))
            .collect();
        let present: HashSet<String> = snap.clips.iter().map(|c| clip_key(&c.file_name)).collect();
        self.posters.retain(|k, _| present.contains(k));
        self.asked.retain(|k| present.contains(k));
        self.snap = Some(snap);
    }

    fn find(&self, key: &str) -> Option<ClipRecord> {
        self.snap
            .as_ref()?
            .clips
            .iter()
            .find(|c| clip_key(&c.file_name) == key)
            .cloned()
    }

    /// True when the clip was found and opened.
    fn open(&mut self, key: &str, snap: &Snapshot) -> bool {
        let snap = match &self.snap {
            Some(s) if std::ptr::eq(s.as_ref(), snap) => s.clone(),
            _ => Arc::new(snap.clone()),
        };
        self.set_snap(snap);
        let key = key.to_lowercase();
        let Some(clip) = self.find(&key) else {
            log::write("player: the clip is no longer in the library");
            return false;
        };
        let same = self.open && self.key == key && self.clip.is_some();
        if !same {
            self.trim = None;
            self.strip = None;
            self.strip_asked = false;
            self.frame = trim::frame_100ns(clip.fps_milli);
            if self.key != key {
                self.clear_notice(self.notice_gen);
            }
        }
        self.key = key;
        self.delete = DeleteState::Idle;
        self.closed_for_delete = false;
        self.error = None;
        self.duration = clip.duration_100ns.unwrap_or(0);
        self.position = 0;
        self.playing = true;
        self.open = true;
        let path = clip.path.clone();
        self.clip = Some(clip);
        self.show_clip();
        self.rebuild_rows();
        self.scroll_to_current();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_view(1);
            ui.set_crumb(ss(self.game_name()));
            ui.invoke_focus_player();
        }
        if !same {
            self.backend.set_open_clip(Some(&path));
            self.backend.open(&path);
            self.backend.play();
            self.backend.load_keys(&path);
        }
        self.show_trim();
        self.place();
        true
    }

    fn keys_loaded(&mut self, path: &Path, keys: trim::Keys) {
        if !self.open || self.clip.as_ref().is_none_or(|c| c.path != path) {
            return;
        }
        let mut test_trim = false;
        match keys {
            Ok((duration, keys)) if !keys.is_empty() => {
                let duration = if duration > 0 {
                    duration
                } else {
                    self.duration
                };
                let mut sel = TrimState::new(keys, duration);
                if test_hooks::trim_wanted() {
                    test_hooks::whole_minus_one(&mut sel);
                    test_trim = true;
                }
                self.trim = Some(sel);
            }
            Ok(_) => {
                log::write("trim: the clip has no keyframes to cut at");
                self.notice("This clip can't be trimmed: it has no keyframes.", 2);
            }
            Err(e) => {
                log::write(&format!("trim: keyframes not read ({e})"));
                self.notice(&format!("This clip can't be trimmed: {e}."), 2);
            }
        }
        self.show_trim();
        if test_trim {
            log::write("test: trimming the open clip");
            self.save_trim();
        }
    }

    /// The trim bar and Save trim from the current state.
    fn show_trim(&self) {
        let busy = self.trim_busy;
        let size = self.clip.as_ref().map_or(0, |c| c.size);
        let frame = self.frame;
        let t = self.trim.clone();
        let (strip, has_strip) = match &self.strip {
            Some(img) => (img.clone(), true),
            None => (Image::default(), false),
        };
        self.vm(|vm| {
            vm.set_trim_busy(busy);
            vm.set_frame_secs(secs(frame));
            vm.set_strip(strip);
            vm.set_has_strip(has_strip);
            match &t {
                Some(t) => {
                    vm.set_trim_ready(true);
                    vm.set_can_save(t.can_save());
                    vm.set_trim_in(secs(t.in_));
                    vm.set_trim_out(secs(t.out));
                    vm.set_trim_snapped(secs(t.snapped_in()));
                    vm.set_readout_in(ss(lib::fmt_duration(t.snapped_in())));
                    vm.set_readout_out(ss(lib::fmt_duration(t.out)));
                    vm.set_size_text(ss(t.size_text(size)));
                    vm.set_starts_early(t.starts_early(frame));
                }
                None => {
                    vm.set_trim_ready(false);
                    vm.set_can_save(false);
                    vm.set_starts_early(false);
                }
            }
            let label = if busy {
                "Saving trim…".to_string()
            } else {
                t.as_ref()
                    .map_or_else(|| "Save trim".to_string(), TrimState::label)
            };
            vm.set_save_trim_label(ss(label));
        });
    }

    fn strip_ready(&mut self, key: &str, px: Option<Pixels>) {
        if key != self.key {
            return;
        }
        if let Some(px) = px {
            self.strip = Some(Image::from_rgba8(px));
            self.show_trim();
        }
    }

    /// A handle moved to `s` seconds: the video scrubs there.
    fn move_point(&mut self, is_in: bool, s: f64) {
        if !self.open || self.delete != DeleteState::Idle {
            return;
        }
        // Whole milliseconds: the markup's f32 seconds carry noise below that.
        let t = (s * 1000.0).round() as i64 * 10_000;
        let Some(sel) = self.trim.as_mut() else {
            return;
        };
        let at = if is_in {
            sel.set_in(t);
            sel.in_
        } else {
            sel.set_out(t);
            sel.out
        };
        self.dragged_in = is_in;
        self.position = at;
        self.backend.seek(at);
        self.show_times();
        self.show_trim();
    }

    /// I or O: the in- or out-point at the playhead.
    fn mark(&mut self, is_in: bool) {
        if !self.open || self.delete != DeleteState::Idle {
            return;
        }
        let pos = self.position;
        let Some(sel) = self.trim.as_mut() else {
            return;
        };
        if is_in {
            sel.set_in(pos);
        } else {
            sel.set_out(pos);
        }
        self.show_trim();
    }

    /// After dragging the in handle the video shows the frame the trim starts at.
    fn drag_end(&mut self) {
        if !self.dragged_in {
            return;
        }
        if let Some(start) = self.trim.as_ref().map(TrimState::snapped_in) {
            self.position = start;
            self.backend.seek(start);
            self.show_times();
        }
    }

    fn save_trim(&mut self) {
        if !self.open || self.trim_busy || self.delete != DeleteState::Idle {
            return;
        }
        let (Some(sel), Some(clip)) = (&self.trim, &self.clip) else {
            return;
        };
        if !sel.can_save() {
            return;
        }
        let req = (clip.path.clone(), sel.snapped_in(), sel.out);
        self.send_trim(req);
    }

    fn retry_trim(&mut self) {
        if self.trim_busy {
            return;
        }
        if let Some(req) = self.trim_retry.clone() {
            self.send_trim(req);
        }
    }

    fn send_trim(&mut self, req: TrimRequest) {
        let (src, start, out) = req.clone();
        self.trim_retry = Some(req);
        if self.backend.trim(&src, start, out) {
            self.trim_busy = true;
            self.clear_notice(self.notice_gen);
        } else {
            self.notice_with(
                "Couldn't save the trim: the library is not running.",
                2,
                NoticeAction::Retry,
            );
        }
        self.show_trim();
    }

    fn trim_done(&mut self, path: &Path) {
        self.trim_busy = false;
        self.trim_retry = None;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if self.open {
            self.notice_with(
                &format!("Saved {name}"),
                1,
                NoticeAction::Open(path.to_path_buf()),
            );
        }
        self.show_trim();
    }

    fn trim_failed(&mut self, message: &str) {
        self.trim_busy = false;
        if self.open {
            self.notice_with(
                &format!("Couldn't save the trim: {message}"),
                2,
                NoticeAction::Retry,
            );
        }
        self.show_trim();
    }

    fn game_name(&self) -> String {
        self.clip
            .as_ref()
            .map(|c| self.name(&c.game))
            .unwrap_or_default()
    }

    /// The open clip's job under the meta row, or nothing.
    fn show_job(&self) {
        let job = if self.open {
            self.jobs.get(&self.key)
        } else {
            None
        };
        let (text, pct, running) = match job {
            Some(s) => (
                job_text(s),
                job_fraction(s),
                matches!(s, JobState::Running { .. }),
            ),
            None => (String::new(), -1.0, false),
        };
        self.vm(|vm| {
            vm.set_job(ss(&text));
            vm.set_job_pct(pct);
            vm.set_job_running(running);
        });
    }

    /// The open clip's export: the button's progress and the notice row.
    fn show_export(&self) {
        let e = if self.open {
            self.exports.get(&self.key).cloned()
        } else {
            None
        };
        let (state, pct, text) = e.map_or((0, 0.0, String::new()), |e| (e.state, e.pct, e.text));
        self.vm(|vm| {
            vm.set_export_state(state);
            vm.set_export_pct(pct);
            vm.set_export_text(ss(&text));
        });
    }

    /// Export for Discord, or its Try again. A click while this clip exports does
    /// nothing; one while another clip exports gets the service's busy answer.
    fn start_export(&mut self) {
        if !self.open {
            return;
        }
        let Some(path) = self.clip.as_ref().map(|c| c.path.clone()) else {
            return;
        };
        if self
            .exports
            .get(&self.key)
            .is_some_and(|e| e.state == EXPORT_RUNNING)
        {
            return;
        }
        self.exports.insert(
            self.key.clone(),
            ExportUi {
                state: EXPORT_RUNNING,
                pct: 0.0,
                text: String::new(),
                out: None,
            },
        );
        self.show_export();
        self.backend.export(&path);
    }

    fn cancel_export(&mut self) {
        if self
            .exports
            .get(&self.key)
            .is_some_and(|e| e.state == EXPORT_RUNNING)
        {
            self.exports.remove(&self.key);
            self.show_export();
            self.backend.cancel_export();
        }
    }

    fn export_event(&mut self, ev: &ExportEvent) {
        let key = key_of(export_src(ev));
        match export_ui(ev) {
            // A progress after Cancel (already dropped here) is not brought back.
            Some(ui) if ui.state == EXPORT_RUNNING && !self.exports.contains_key(&key) => {
                if matches!(ev, ExportEvent::Started { .. }) {
                    self.exports.insert(key.clone(), ui);
                }
            }
            Some(ui) => {
                self.exports.insert(key.clone(), ui);
            }
            None => {
                self.exports.remove(&key);
            }
        }
        if self.open && self.key == key {
            self.show_export();
        }
    }

    fn export_out(&self) -> Option<PathBuf> {
        self.exports
            .get(&self.key)
            .filter(|e| e.state == EXPORT_DONE)
            .and_then(|e| e.out.clone())
    }

    fn reveal_export(&mut self) {
        if let Some(out) = self.export_out() {
            self.backend.reveal(&out);
        }
    }

    /// The info notice's generation, for its 3 s timer.
    fn copy_export(&mut self) -> Option<u64> {
        let out = self.export_out()?;
        match self.backend.copy(&out) {
            Ok(()) => Some(self.notice("Copied to the clipboard", 1)),
            Err(e) => {
                log::write(&format!("copy failed: {e}"));
                self.notice(&format!("Couldn't copy the clip: {e}"), 2);
                None
            }
        }
    }

    /// Title, meta, star, times and the error from the current state.
    fn show_clip(&self) {
        let Some(clip) = &self.clip else { return };
        let game = self.name(&clip.game);
        let title = lib::display_title(clip);
        let meta = lib::player_meta(clip, &game, self.today);
        let (dur, pos, playing, err) = (
            self.duration,
            self.position,
            self.playing,
            self.error.clone(),
        );
        let delete = self.delete.confirm_kind();
        let starred = clip.starred;
        self.show_job();
        self.show_export();
        self.vm(|vm| {
            vm.set_title(ss(&title));
            vm.set_meta(ss(&meta));
            vm.set_starred(starred);
            vm.set_game_chip_name(ss(&game));
            vm.set_duration_text(ss(lib::fmt_duration(dur)));
            vm.set_duration_secs(secs(dur));
            vm.set_position_text(ss(lib::fmt_duration(pos)));
            vm.set_position_secs(secs(pos));
            vm.set_playing(playing);
            vm.set_error_text(ss(err.unwrap_or_default()));
            vm.set_confirm_delete(delete);
        });
    }

    fn show_times(&self) {
        let (dur, pos, playing) = (self.duration, self.position, self.playing);
        self.vm(|vm| {
            vm.set_duration_text(ss(lib::fmt_duration(dur)));
            vm.set_duration_secs(secs(dur));
            vm.set_position_text(ss(lib::fmt_duration(pos)));
            vm.set_position_secs(secs(pos));
            vm.set_playing(playing);
        });
    }

    /// The list: the current clip's game, or every clip; newest first.
    fn rebuild_rows(&mut self) {
        let Some(snap) = self.snap.clone() else {
            return;
        };
        let game = self
            .clip
            .as_ref()
            .map(|c| c.game.clone())
            .unwrap_or_default();
        let clips: Vec<&ClipRecord> = snap
            .clips
            .iter()
            .filter(|c| self.all_games || c.game == game)
            .collect();
        self.keys = clips.iter().map(|c| clip_key(&c.file_name)).collect();
        let rows: Vec<ListRow> = clips.iter().map(|c| self.row(c)).collect();
        self.model.set_vec(rows);
        let n = self.keys.len();
        let title = if self.all_games {
            "All games".to_string()
        } else {
            self.name(&game)
        };
        let all = self.all_games;
        self.vm(|vm| {
            vm.set_list_title(ss(&title));
            vm.set_list_count(ss(format!("{n} {}", if n == 1 { "clip" } else { "clips" })));
            vm.set_all_games(all);
        });
    }

    fn row(&self, c: &ClipRecord) -> ListRow {
        let key = clip_key(&c.file_name);
        let day = lib::day_label(c.when.date(), self.today);
        let meta = match c.duration_100ns {
            Some(d) => format!("{day} · {}", lib::fmt_duration(d)),
            None => day,
        };
        let (poster, has_poster) = match self.posters.get(&key) {
            Some((img, _)) => (img.clone(), true),
            None => (Image::default(), false),
        };
        ListRow {
            on: key == self.key,
            key: ss(&key),
            title: ss(lib::display_title(c)),
            meta: ss(meta),
            poster,
            has_poster,
        }
    }

    fn refresh_row(&self, key: &str) {
        let Some(r) = self.keys.iter().position(|k| k == key) else {
            return;
        };
        let Some(snap) = &self.snap else { return };
        let Some(c) = snap.clips.iter().find(|c| clip_key(&c.file_name) == key) else {
            return;
        };
        if r < self.model.row_count() {
            self.model.set_row_data(r, self.row(c));
        }
    }

    fn list_height(&self) -> f32 {
        self.ui
            .upgrade()
            .map(|ui| {
                let w = ui.window();
                w.size().to_logical(w.scale_factor()).height - AROUND_LIST
            })
            .unwrap_or(680.0 - AROUND_LIST)
            .max(ROW_HEIGHT)
    }

    fn scroll_to_current(&self) {
        let Some(r) = self.keys.iter().position(|k| *k == self.key) else {
            return;
        };
        let top = r as f32 * ROW_HEIGHT;
        let h = self.list_height();
        let Some(y) = self.vm(|vm| -vm.get_list_viewport_y()) else {
            return;
        };
        let new_y = if top < y {
            top
        } else if top + ROW_HEIGHT > y + h {
            top + ROW_HEIGHT - h
        } else {
            return;
        };
        self.vm(|vm| vm.set_list_viewport_y(-new_y.max(0.0)));
    }

    fn poster_load(&mut self, r: usize) -> Option<(String, PathBuf)> {
        let key = self.keys.get(r)?.clone();
        if self.posters.contains_key(&key) || self.asked.contains(&key) {
            return None;
        }
        let t = self.snap.as_ref()?.thumbs.get(&key)?;
        let path = t.poster.clone();
        self.asked.insert(key.clone());
        Some((key, path))
    }

    fn poster_ready(&mut self, key: &str, px: Option<Pixels>) {
        // Still asked on failure: no retry for this snapshot.
        let Some(px) = px else { return };
        if !self.asked.remove(key) {
            return;
        }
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
                self.refresh_row(&old);
            }
        }
        self.refresh_row(key);
    }

    fn leave(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        self.renaming = false;
        if self.delete != DeleteState::Idle {
            self.delete = DeleteState::Idle;
            self.vm(|vm| vm.set_confirm_delete(0));
        }
        self.closed_for_delete = false;
        self.playing = false;
        self.place();
        self.backend.close();
        self.backend.set_open_clip(None);
        self.show_job();
        // Finished exports' notices end with the visit; a running one stays.
        self.exports.retain(|_, e| e.state == EXPORT_RUNNING);
        self.show_export();
        self.notice_gen += 1;
        self.notice_action = NoticeAction::None;
        self.vm(|vm| {
            vm.set_notice(SharedString::new());
            vm.set_notice_kind(0);
            vm.set_notice_action(SharedString::new());
            vm.set_playing(false);
        });
    }

    /// The surface's physical rect and whether it should show.
    fn place(&mut self) {
        let (x, y, w, h) = self.rect;
        let s = self.scale.max(0.1);
        let px = (
            (x * s).round() as i32,
            (y * s).round() as i32,
            (w * s).round().max(0.0) as u32,
            (h * s).round().max(0.0) as u32,
        );
        let visible = self.open
            && self.shown
            && self.delete == DeleteState::Idle
            && !self.renaming
            && self.error.is_none()
            && px.2 >= 2
            && px.3 >= 2;
        self.backend.place(px, visible);
    }

    fn read_rect(&self) -> Option<((f32, f32, f32, f32), f32)> {
        let ui = self.ui.upgrade()?;
        let vm = ui.global::<PlayerVm>();
        Some((
            (vm.get_vx(), vm.get_vy(), vm.get_vw(), vm.get_vh()),
            ui.window().scale_factor(),
        ))
    }

    fn layout_changed(&mut self, rect: (f32, f32, f32, f32), scale: f32) {
        self.rect = rect;
        self.scale = scale;
        self.place();
    }

    fn toggle_play(&mut self) {
        if !self.open || self.error.is_some() {
            return;
        }
        if self.playing {
            self.playing = false;
            self.backend.pause();
        } else {
            // From the end, play starts over.
            if self.duration > 0 && self.position >= self.duration {
                self.position = 0;
                self.backend.seek(0);
            }
            self.playing = true;
            self.backend.play();
        }
        self.show_times();
    }

    fn seek_secs(&mut self, s: f64) {
        if !self.open {
            return;
        }
        let mut t = (s * SEC as f64).round() as i64;
        if self.duration > 0 {
            t = t.clamp(0, self.duration);
        }
        self.position = t.max(0);
        self.backend.seek(self.position);
        self.show_times();
    }

    fn step(&mut self, n: i32) {
        if !self.open {
            return;
        }
        self.playing = false;
        self.backend.step(n);
        self.show_times();
    }

    fn star(&mut self) {
        let Some(clip) = self.clip.as_mut() else {
            return;
        };
        clip.starred = !clip.starred;
        let (file, on) = (clip.file_name.clone(), clip.starred);
        self.backend.set_star(&file, on);
        self.vm(|vm| vm.set_starred(on));
    }

    fn rename(&mut self, text: &str) {
        let Some(clip) = self.clip.as_mut() else {
            return;
        };
        let t = text.trim();
        let title = (!t.is_empty()).then(|| t.to_string());
        clip.title = title.clone();
        let file = clip.file_name.clone();
        self.backend.set_title(&file, title);
        let shown = self
            .clip
            .as_ref()
            .map(lib::display_title)
            .unwrap_or_default();
        self.vm(|vm| vm.set_title(ss(&shown)));
        let key = self.key.clone();
        if let Some(snap) = self.snap.as_mut() {
            let mut s = (**snap).clone();
            if let Some(c) = s.clips.iter_mut().find(|c| clip_key(&c.file_name) == key) {
                c.title = self.clip.as_ref().and_then(|c| c.title.clone());
            }
            *snap = Arc::new(s);
        }
        self.refresh_row(&key);
    }

    fn reveal(&mut self) {
        if let Some(path) = self.clip.as_ref().map(|c| c.path.clone()) {
            self.backend.reveal(&path);
        }
    }

    fn set_volume(&mut self, v: f64) {
        let v = v.clamp(0.0, 1.0);
        self.volume = v;
        self.backend.set_volume(v);
        if self.muted && v > 0.0 {
            self.muted = false;
            self.backend.set_muted(false);
        }
        self.backend.audio_changed(self.volume, self.muted);
        let m = self.muted;
        self.vm(|vm| {
            vm.set_volume(v as f32);
            vm.set_muted(m);
        });
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        self.backend.set_muted(self.muted);
        self.backend.audio_changed(self.volume, self.muted);
        let m = self.muted;
        self.vm(|vm| vm.set_muted(m));
    }

    fn notice(&mut self, text: &str, kind: i32) -> u64 {
        self.notice_with(text, kind, NoticeAction::None)
    }

    fn notice_with(&mut self, text: &str, kind: i32, action: NoticeAction) -> u64 {
        self.notice_gen += 1;
        let link = match &action {
            NoticeAction::None => "",
            NoticeAction::Open(_) => "Open",
            NoticeAction::Retry => "Try again",
        };
        self.notice_action = action;
        self.vm(|vm| {
            vm.set_notice(ss(text));
            vm.set_notice_kind(kind);
            vm.set_notice_action(ss(link));
        });
        self.notice_gen
    }

    fn clear_notice(&mut self, attempt: u64) {
        if self.notice_gen == attempt {
            self.notice_action = NoticeAction::None;
            self.vm(|vm| {
                vm.set_notice(SharedString::new());
                vm.set_notice_kind(0);
                vm.set_notice_action(SharedString::new());
            });
        }
    }

    /// The info notice's generation, for its 3 s timer.
    fn copy(&mut self) -> Option<u64> {
        let path = self.clip.as_ref()?.path.clone();
        match self.backend.copy(&path) {
            Ok(()) => Some(self.notice("Copied to the clipboard", 1)),
            Err(e) => {
                log::write(&format!("copy failed: {e}"));
                self.notice(&format!("Couldn't copy the clip: {e}"), 2);
                None
            }
        }
    }

    fn ask_delete(&mut self) {
        if !self.open || self.clip.is_none() || self.delete != DeleteState::Idle {
            return;
        }
        if self.playing {
            self.playing = false;
            self.backend.pause();
        }
        self.delete = DeleteState::Asking { permanently: false };
        self.show_delete();
    }

    fn show_delete(&mut self) {
        let k = self.delete.confirm_kind();
        let playing = self.playing;
        self.vm(|vm| {
            vm.set_confirm_delete(k);
            vm.set_playing(playing);
        });
        self.place();
    }

    /// `Some(attempt)` when the engine was asked to close and the timeout must be armed.
    fn confirm(&mut self, yes: bool) -> Option<u64> {
        let DeleteState::Asking { permanently } = self.delete else {
            return None;
        };
        if !yes {
            self.delete = DeleteState::Idle;
            self.reopen_if_closed();
            self.show_delete();
            return None;
        }
        if self.closed_for_delete {
            // The second question: the file is already let go.
            self.send_delete(permanently);
            return None;
        }
        self.attempt += 1;
        let attempt = self.attempt;
        self.delete = DeleteState::Closing {
            permanently,
            attempt,
        };
        self.show_delete();
        self.backend.close();
        Some(attempt)
    }

    fn send_delete(&mut self, permanently: bool) {
        let at = self.keys.iter().position(|k| *k == self.key);
        let next = at.and_then(|i| {
            self.keys
                .get(i + 1)
                .or_else(|| i.checked_sub(1).and_then(|p| self.keys.get(p)))
                .cloned()
        });
        self.delete = DeleteState::Deleting { permanently, next };
        self.show_delete();
        if let Some(path) = self.clip.as_ref().map(|c| c.path.clone()) {
            self.backend.delete(&path, permanently);
        }
    }

    fn close_timed_out(&mut self, attempt: u64) {
        if self.delete
            != (DeleteState::Closing {
                permanently: false,
                attempt,
            })
            && self.delete
                != (DeleteState::Closing {
                    permanently: true,
                    attempt,
                })
        {
            return;
        }
        log::write("delete abandoned: the player did not release the clip within 3 s");
        self.delete = DeleteState::Idle;
        self.closed_for_delete = true;
        self.reopen_if_closed();
        self.show_delete();
        self.notice("Couldn't delete the clip: it is still in use.", 2);
    }

    fn reopen_if_closed(&mut self) {
        if self.closed_for_delete {
            self.closed_for_delete = false;
            if let Some(path) = self.clip.as_ref().map(|c| c.path.clone()) {
                self.position = 0;
                self.playing = false;
                self.backend.open(&path);
                self.show_times();
            }
        }
    }

    fn on_event(&mut self, e: PlayerEvent) {
        match e {
            PlayerEvent::Closed => {
                if let DeleteState::Closing { permanently, .. } = self.delete {
                    self.closed_for_delete = true;
                    self.send_delete(permanently);
                }
            }
            _ if !self.open => {}
            PlayerEvent::Loaded { duration_100ns, .. } => {
                self.duration = duration_100ns;
                self.show_times();
            }
            PlayerEvent::Time {
                position_100ns,
                playing,
            } => {
                self.position = position_100ns;
                self.playing = playing;
                self.show_times();
            }
            PlayerEvent::Seeked { position_100ns } => {
                self.position = position_100ns;
                self.show_times();
            }
            PlayerEvent::Ended => {
                self.playing = false;
                if self.duration > 0 {
                    self.position = self.duration;
                }
                self.show_times();
            }
            PlayerEvent::Error(msg) => {
                log::write(&format!("player error: {msg}"));
                self.error = Some(msg.clone());
                self.playing = false;
                self.vm(|vm| {
                    vm.set_error_text(ss(&msg));
                    vm.set_playing(false);
                });
                self.place();
            }
        }
    }

    fn snapshot(&mut self, snap: Arc<Snapshot>) -> After {
        self.set_snap(snap.clone());
        if !self.open {
            return After::Nothing;
        }
        let present = self.find(&self.key);
        if let DeleteState::Deleting { next, .. } = &self.delete {
            if present.is_none() {
                let next = next.clone().filter(|k| self.find(k).is_some());
                self.delete = DeleteState::Idle;
                self.closed_for_delete = false;
                self.vm(|vm| vm.set_confirm_delete(0));
                return match next {
                    Some(k) => After::Open(k),
                    None => After::Home,
                };
            }
            return After::Nothing;
        }
        match present {
            Some(c) => {
                // Stars and titles the library now holds; the engine keeps playing.
                self.clip = Some(c);
                self.show_clip();
                self.rebuild_rows();
                After::Nothing
            }
            // Gone behind our back (Explorer): the list goes on without it.
            None => {
                self.rebuild_rows();
                After::Nothing
            }
        }
    }

    fn failed(&mut self, action: &str, message: &str) {
        if action == "trim" {
            self.trim_failed(message);
            return;
        }
        let DeleteState::Deleting { permanently, .. } = self.delete else {
            return;
        };
        match action {
            "recycle" if !permanently => {
                self.delete = DeleteState::Asking { permanently: true };
                self.show_delete();
            }
            "recycle" | "delete" => {
                self.delete = DeleteState::Idle;
                self.reopen_if_closed();
                self.show_delete();
                self.notice(&format!("Couldn't delete the clip: {message}"), 2);
            }
            _ => {}
        }
    }
}

// -------------------------------------------------------------------------------------
// The live backend: the video surface and thread, the library, the shell
// -------------------------------------------------------------------------------------

/// A command for a player that is still starting.
enum Pending {
    Open(PathBuf),
    Play,
    Pause,
    Seek(i64),
    Step(i32),
    Volume(f64),
    Muted(bool),
    Close,
}

enum Slot {
    None,
    Starting(Vec<Pending>),
    Ready(Player),
    Failed,
}

thread_local! {
    // Main thread only. Never dropped: the process ends without running it down, so
    // the video thread's 2 s join never sits in the exit.
    static SLOT: RefCell<Slot> = const { RefCell::new(Slot::None) };
    /// The video surface, 0 before the first open.
    static SURFACE: Cell<isize> = const { Cell::new(0) };
}

fn apply(p: &Player, c: Pending) {
    match c {
        Pending::Open(path) => p.open(&path),
        Pending::Play => p.play(),
        Pending::Pause => p.pause(),
        Pending::Seek(t) => p.seek(t),
        Pending::Step(n) => p.step(n),
        Pending::Volume(v) => p.set_volume(v),
        Pending::Muted(m) => p.set_muted(m),
        Pending::Close => p.close(),
    }
}

struct LiveBackend {
    ui: slint::Weak<AppWindow>,
    volume: f64,
    muted: bool,
    /// The swapchain size last asked for.
    size: (u32, u32),
    visible: bool,
    last_rect: (i32, i32, u32, u32),
}

impl LiveBackend {
    fn new(ui: slint::Weak<AppWindow>, volume: f64, muted: bool) -> LiveBackend {
        LiveBackend {
            ui,
            volume,
            muted,
            size: (0, 0),
            visible: false,
            last_rect: (0, 0, 0, 0),
        }
    }

    /// The surface, created on first use as a child of the window.
    fn surface(&mut self) -> Option<isize> {
        let have = SURFACE.with(Cell::get);
        if have != 0 {
            return Some(have);
        }
        let parent = self.ui.upgrade().as_ref().and_then(super::hwnd_of)?;
        match engine::create_surface(parent.0 as isize, self.last_rect) {
            Ok(s) => {
                SURFACE.with(|c| c.set(s));
                Some(s)
            }
            Err(e) => {
                log::write(&format!("video surface failed: {e}"));
                None
            }
        }
    }

    fn send(&mut self, c: Pending) {
        SLOT.with(|slot| {
            let mut slot = slot.borrow_mut();
            match &mut *slot {
                Slot::Ready(p) => apply(p, c),
                Slot::Starting(q) => q.push(c),
                Slot::Failed => {}
                Slot::None => {
                    *slot = Slot::Starting(vec![c]);
                    drop(slot);
                    self.start();
                }
            }
        });
    }

    /// Starts the video thread off the main thread: `Player::spawn` waits for the
    /// device and the engine, and the loop must not.
    fn start(&mut self) {
        let Some(surface) = self.surface() else {
            // No HWND yet: the queue waits for the next `place`.
            let q = SLOT.with(|s| {
                let mut s = s.borrow_mut();
                match std::mem::replace(&mut *s, Slot::None) {
                    Slot::Starting(q) => q,
                    other => {
                        *s = other;
                        Vec::new()
                    }
                }
            });
            PENDING_START.with(|p| p.borrow_mut().extend(q));
            return;
        };
        let size = (self.last_rect.2.max(2), self.last_rect.3.max(2));
        self.size = size;
        let opts = PlayerOptions {
            muted: self.muted,
            volume: self.volume,
        };
        let spawned = std::thread::Builder::new()
            .name("DejaVu video start".into())
            .spawn(move || {
                let events: Box<dyn Fn(PlayerEvent) + Send> = Box::new(|e| {
                    let _ = slint::invoke_from_event_loop(move || {
                        super::with_player(|p| p.on_event(e));
                    });
                });
                let made = Player::spawn(surface, size, opts, events);
                let _ = slint::invoke_from_event_loop(move || player_started(made));
            });
        if let Err(e) = spawned {
            log::write(&format!("video thread not started: {e}"));
            SLOT.with(|s| *s.borrow_mut() = Slot::Failed);
        }
    }
}

thread_local! {
    /// Commands from before the window had an HWND.
    static PENDING_START: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
}

/// On the loop: the video thread is up (or failed). Queued commands go in order.
fn player_started(made: Result<Player, String>) {
    match made {
        Ok(p) => SLOT.with(|s| {
            let mut s = s.borrow_mut();
            let queued = match std::mem::replace(&mut *s, Slot::None) {
                Slot::Starting(q) => q,
                _ => Vec::new(),
            };
            for c in queued {
                apply(&p, c);
            }
            *s = Slot::Ready(p);
        }),
        Err(e) => {
            log::write(&format!("player failed: {e}"));
            SLOT.with(|s| *s.borrow_mut() = Slot::Failed);
            super::with_player(|c| {
                c.on_event(PlayerEvent::Error(format!(
                    "This clip can't be played: {e}."
                )))
            });
        }
    }
}

fn with_ready(f: impl FnOnce(&Player)) {
    SLOT.with(|s| {
        if let Slot::Ready(p) = &*s.borrow() {
            f(p);
        }
    });
}

impl Backend for LiveBackend {
    fn set_open_clip(&mut self, path: Option<&Path>) {
        if let Some(j) = crate::jobs::global() {
            j.set_open_clip(path.map(Path::to_path_buf));
        }
    }
    fn export(&mut self, src: &Path) {
        if let Some(j) = crate::jobs::global() {
            j.export(src.to_path_buf());
            return;
        }
        // No service: say so rather than spin.
        let ev = ExportEvent::Failed {
            src: src.to_path_buf(),
            message: "the background job service isn't running.".into(),
        };
        let _ = slint::invoke_from_event_loop(move || {
            super::with_player(|c| c.export_event(&ev));
        });
    }
    fn cancel_export(&mut self) {
        if let Some(j) = crate::jobs::global() {
            j.cancel_export();
        }
    }
    fn open(&mut self, path: &Path) {
        self.send(Pending::Open(path.to_path_buf()));
    }
    fn play(&mut self) {
        self.send(Pending::Play);
    }
    fn pause(&mut self) {
        self.send(Pending::Pause);
    }
    fn seek(&mut self, t_100ns: i64) {
        self.send(Pending::Seek(t_100ns));
    }
    fn step(&mut self, frames: i32) {
        self.send(Pending::Step(frames));
    }
    fn set_volume(&mut self, v: f64) {
        self.volume = v;
        self.send(Pending::Volume(v));
    }
    fn set_muted(&mut self, m: bool) {
        self.muted = m;
        self.send(Pending::Muted(m));
    }
    fn close(&mut self) {
        let mut sent = false;
        SLOT.with(|s| match &mut *s.borrow_mut() {
            Slot::Ready(p) => {
                p.close();
                sent = true;
            }
            Slot::Starting(q) => {
                q.push(Pending::Close);
                sent = true;
            }
            _ => {}
        });
        if !sent {
            // Nothing was ever open: the file is free already.
            PENDING_START.with(|p| p.borrow_mut().clear());
            let _ = slint::invoke_from_event_loop(|| {
                super::with_player(|c| c.on_event(PlayerEvent::Closed));
            });
        }
    }
    fn place(&mut self, rect: (i32, i32, u32, u32), visible: bool) {
        self.last_rect = rect;
        test_hooks::rect_placed(rect, visible);
        let queued: Vec<Pending> = PENDING_START.with(|p| std::mem::take(&mut *p.borrow_mut()));
        if !queued.is_empty() {
            for c in queued {
                self.send(c);
            }
        }
        // Created on the first open; until then a hidden placement has nothing to move.
        let have = SURFACE.with(Cell::get);
        let surface = if have != 0 {
            have
        } else if visible {
            match self.surface() {
                Some(s) => s,
                None => return,
            }
        } else {
            return;
        };
        engine::place_surface(surface, rect, visible);
        if visible != self.visible {
            self.visible = visible;
            with_ready(|p| p.set_presenting(visible));
        }
        let size = (rect.2.max(2), rect.3.max(2));
        if visible && size != self.size {
            self.size = size;
            with_ready(|p| p.resize(size.0, size.1));
        }
    }
    fn delete(&mut self, path: &Path, permanently: bool) {
        if let Some(l) = crate::library::global() {
            l.delete(path.to_path_buf(), permanently);
        }
    }
    fn set_star(&mut self, file: &str, on: bool) {
        if let Some(l) = crate::library::global() {
            l.set_star(file.to_string(), on);
        }
    }
    fn set_title(&mut self, file: &str, title: Option<String>) {
        if let Some(l) = crate::library::global() {
            l.set_title(file.to_string(), title);
        }
    }
    fn reveal(&mut self, path: &Path) {
        dejavu_win::shellops::reveal(path);
    }
    fn copy(&mut self, path: &Path) -> Result<(), String> {
        let owner = self
            .ui
            .upgrade()
            .as_ref()
            .and_then(super::hwnd_of)
            .map_or(0, |h| h.0 as isize);
        dejavu_win::shellops::copy_files_to_clipboard(&[path.to_path_buf()], owner)
    }
    fn audio_changed(&mut self, volume: f64, muted: bool) {
        super::placement::set_audio(volume, muted);
    }
    fn load_keys(&mut self, path: &Path) {
        KEYS.with(|k| {
            k.get_or_init(|| {
                trim::KeyReader::start(|path, keys| {
                    let _ = slint::invoke_from_event_loop(move || {
                        super::with_player(|p| p.keys_loaded(&path, keys));
                    });
                })
            })
            .request(path);
        });
    }
    fn trim(&mut self, src: &Path, start_key: i64, out: i64) -> bool {
        match crate::library::global() {
            Some(l) => {
                l.trim(src.to_path_buf(), start_key, out);
                true
            }
            None => false,
        }
    }
}

thread_local! {
    /// The keyframe worker, started by the first open. Main thread only.
    static KEYS: std::cell::OnceCell<trim::KeyReader> = const { std::cell::OnceCell::new() };
}

/// Debug-only hooks for the exe tests (`tests/exe.rs`). A release build has none.
pub mod test_hooks {
    use std::cell::Cell;
    use std::time::Duration;

    use dejavu_core::log;

    /// A placement: the rect in client pixels and whether it shows.
    type Placed = ((i32, i32, u32, u32), bool);

    thread_local! {
        static LAST: Cell<Option<Placed>> = const { Cell::new(None) };
        static ARMED: Cell<bool> = const { Cell::new(false) };
    }

    #[cfg(test)]
    thread_local! {
        static FORCE_TRIM: Cell<bool> = const { Cell::new(false) };
    }

    /// Unit tests: the trim hook as `DEJAVU_TEST_TRIM=1` arms it, on this thread only.
    #[cfg(test)]
    pub fn force_trim_for_test(on: bool) {
        FORCE_TRIM.with(|f| f.set(on));
    }

    /// `DEJAVU_TEST_TRIM=1`: every clip whose keyframes arrive is trimmed at once, the
    /// whole clip minus its last second, so the exe tests and the soak have a trim
    /// writing while the clip plays.
    pub fn trim_wanted() -> bool {
        #[cfg(test)]
        if FORCE_TRIM.with(Cell::get) {
            return true;
        }
        crate::ui::test_hooks_enabled()
            && std::env::var_os("DEJAVU_TEST_TRIM").is_some_and(|v| v == "1")
    }

    /// The hook's selection: from the first keyframe to 1 s before the end.
    pub fn whole_minus_one(sel: &mut super::TrimState) {
        sel.set_in(0);
        sel.set_out(sel.duration - super::SEC);
    }

    fn env_ms(name: &str) -> Option<u64> {
        if !crate::ui::test_hooks_enabled() {
            return None;
        }
        std::env::var(name).ok()?.parse().ok()
    }

    fn testing() -> bool {
        crate::ui::test_hooks_enabled() && std::env::var_os("DEJAVU_TEST_OPEN").is_some()
    }

    /// `test: video rect x,y wxh visible` on every change, so a test can compare the
    /// child window with the well.
    pub fn rect_placed(rect: (i32, i32, u32, u32), visible: bool) {
        if !testing() || LAST.with(|l| l.replace(Some((rect, visible)))) == Some((rect, visible)) {
            return;
        }
        let (x, y, w, h) = rect;
        log::write(&format!(
            "test: video rect {x},{y} {w}x{h} {}",
            if visible { "visible" } else { "hidden" }
        ));
    }

    /// After the first open from `DEJAVU_TEST_OPEN`: `DEJAVU_TEST_DELETE_AFTER_MS` runs
    /// Delete and its confirmation; `DEJAVU_TEST_LEAVE_AFTER_MS` leaves the player.
    pub fn opened() {
        if ARMED.with(|a| a.replace(true)) {
            return;
        }
        if let Some(ms) = env_ms("DEJAVU_TEST_DELETE_AFTER_MS") {
            slint::Timer::single_shot(Duration::from_millis(ms), || {
                log::write("test: deleting the open clip");
                if let Some(ui) = super::super::current_window() {
                    let vm = slint::ComponentHandle::global::<super::PlayerVm>(&ui);
                    vm.invoke_delete();
                    vm.invoke_confirm(true);
                }
            });
        }
        if let Some(ms) = env_ms("DEJAVU_TEST_LEAVE_AFTER_MS") {
            slint::Timer::single_shot(Duration::from_millis(ms), || {
                log::write("test: leaving the player");
                if let Some(ui) = super::super::current_window() {
                    ui.invoke_leave_view();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{advance, init, key, px, render, save_png};
    use super::*;
    use crate::library::{DiskUse, GameRow};
    use chrono::NaiveDateTime;
    use dejavu_win::thumbs::ThumbPaths;
    use slint::platform::Key;

    const MIB: u64 = 1024 * 1024;
    const BG: [u8; 3] = [0x12, 0x10, 0x0e];
    const BORDER: [u8; 3] = [0x2a, 0x25, 0x1f];
    const WELL: [u8; 3] = [0x0c, 0x0b, 0x0a];
    const FIELD: [u8; 3] = [0x1c, 0x19, 0x16];
    const TEXT: [u8; 3] = [0xf2, 0xec, 0xe2];

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Open(PathBuf),
        Play,
        Pause,
        Seek(i64),
        Step(i32),
        Volume,
        Muted(bool),
        Close,
        Place(bool),
        Delete(PathBuf, bool),
        Star(String, bool),
        Title(String, Option<String>),
        Reveal(PathBuf),
        Copy(PathBuf),
        Export(PathBuf),
        CancelExport,
        Audio,
        LoadKeys(PathBuf),
        Trim(PathBuf, i64, i64),
        OpenClip(Option<PathBuf>),
    }

    type Calls = Rc<RefCell<Vec<Call>>>;

    struct Fake(Calls);

    impl Backend for Fake {
        fn set_open_clip(&mut self, path: Option<&Path>) {
            self.0
                .borrow_mut()
                .push(Call::OpenClip(path.map(Path::to_path_buf)));
        }
        fn open(&mut self, path: &Path) {
            self.0.borrow_mut().push(Call::Open(path.to_path_buf()));
        }
        fn play(&mut self) {
            self.0.borrow_mut().push(Call::Play);
        }
        fn pause(&mut self) {
            self.0.borrow_mut().push(Call::Pause);
        }
        fn seek(&mut self, t: i64) {
            self.0.borrow_mut().push(Call::Seek(t));
        }
        fn step(&mut self, n: i32) {
            self.0.borrow_mut().push(Call::Step(n));
        }
        fn set_volume(&mut self, _: f64) {
            self.0.borrow_mut().push(Call::Volume);
        }
        fn set_muted(&mut self, m: bool) {
            self.0.borrow_mut().push(Call::Muted(m));
        }
        fn close(&mut self) {
            self.0.borrow_mut().push(Call::Close);
        }
        fn place(&mut self, _: (i32, i32, u32, u32), visible: bool) {
            let mut c = self.0.borrow_mut();
            // Only changes: the log stays readable.
            let last = c.iter().rev().find_map(|c| match c {
                Call::Place(v) => Some(*v),
                _ => None,
            });
            if last != Some(visible) {
                c.push(Call::Place(visible));
            }
        }
        fn delete(&mut self, path: &Path, permanently: bool) {
            self.0
                .borrow_mut()
                .push(Call::Delete(path.to_path_buf(), permanently));
        }
        fn set_star(&mut self, file: &str, on: bool) {
            self.0.borrow_mut().push(Call::Star(file.into(), on));
        }
        fn set_title(&mut self, file: &str, title: Option<String>) {
            self.0.borrow_mut().push(Call::Title(file.into(), title));
        }
        fn reveal(&mut self, path: &Path) {
            self.0.borrow_mut().push(Call::Reveal(path.to_path_buf()));
        }
        fn copy(&mut self, path: &Path) -> Result<(), String> {
            self.0.borrow_mut().push(Call::Copy(path.to_path_buf()));
            Ok(())
        }
        fn export(&mut self, src: &Path) {
            self.0.borrow_mut().push(Call::Export(src.to_path_buf()));
        }
        fn cancel_export(&mut self) {
            self.0.borrow_mut().push(Call::CancelExport);
        }
        fn audio_changed(&mut self, _: f64, _: bool) {
            self.0.borrow_mut().push(Call::Audio);
        }
        fn load_keys(&mut self, path: &Path) {
            self.0.borrow_mut().push(Call::LoadKeys(path.to_path_buf()));
        }
        fn trim(&mut self, src: &Path, start: i64, out: i64) -> bool {
            self.0
                .borrow_mut()
                .push(Call::Trim(src.to_path_buf(), start, out));
            true
        }
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn secs_of(m: i64, s: i64) -> i64 {
        (m * 60 + s) * SEC
    }

    // TEST DATA ONLY, never shipped: the owner's mockup list (layout-v2.html, step 2).
    fn mockup_snapshot() -> Snapshot {
        let row = |file: &str, title: Option<&str>, when: &str, len: i64| ClipRecord {
            file_name: file.into(),
            path: PathBuf::from(format!(r"C:\V\DejaVu\{file}")),
            size: 96 * MIB,
            modified: at(when),
            when: at(when),
            game: if file.starts_with("eldenring") {
                "eldenring".into()
            } else {
                "valorant".into()
            },
            duration_100ns: Some(len),
            width: 2560,
            height: 1440,
            fps_milli: 120_000,
            title: title.map(str::to_string),
            starred: false,
        };
        let clips = vec![
            row(
                "eldenring_2026-11-05_224500.mp4",
                Some("Malenia, first kill"),
                "2026-11-05 22:45:00",
                secs_of(2, 47),
            ),
            row(
                "valorant_2026-11-05_211903.mp4",
                None,
                "2026-11-05 21:19:03",
                secs_of(1, 12),
            ),
            row(
                "eldenring_2026-11-04_232011.mp4",
                None,
                "2026-11-04 23:20:11",
                secs_of(6, 30),
            ),
            row(
                "eldenring_2026-11-02_201500.mp4",
                Some("Mohg, no summons"),
                "2026-11-02 20:15:00",
                secs_of(3, 15),
            ),
            row(
                "eldenring_2026-11-01_210400.mp4",
                None,
                "2026-11-01 21:04:00",
                secs_of(1, 20),
            ),
            row(
                "eldenring_2026-10-30_190000.mp4",
                Some("Invasion gone wrong"),
                "2026-10-30 19:00:00",
                secs_of(0, 52),
            ),
        ];
        let thumbs = clips
            .iter()
            .map(|c| {
                let k = clip_key(&c.file_name);
                (k.clone(), ThumbPaths::in_dir(Path::new(r"C:\thumbs"), &k))
            })
            .collect();
        Snapshot {
            root: PathBuf::from(r"C:\V\DejaVu"),
            disk: DiskUse {
                clip_bytes: 0,
                free_bytes: None,
                total_bytes: None,
            },
            games: vec![
                GameRow {
                    key: "eldenring".into(),
                    name: "Elden Ring".into(),
                    count: 5,
                    icon: None,
                    renamed_from: None,
                },
                GameRow {
                    key: "valorant".into(),
                    name: "Valorant".into(),
                    count: 1,
                    icon: None,
                    renamed_from: None,
                },
            ],
            clips,
            error: None,
            thumbs,
        }
    }

    /// The synthetic strip's 12 tile colors.
    fn tile_rgb(i: u32) -> [u8; 3] {
        [
            40 + i as u8 * 16,
            200 - i as u8 * 12,
            60 + (i as u8 % 3) * 50,
        ]
    }

    /// Posters answer at once with flat fills of the mockup's tones; strips with 12
    /// distinct tiles.
    fn fake_loader() -> Loader {
        Rc::new(|_path, max, done| {
            if max == STRIP_MAX {
                let (tw, h) = (16u32, 9u32);
                let mut buf = Pixels::new(tw * 12, h);
                let w = tw * 12;
                for (n, p) in buf.make_mut_slice().iter_mut().enumerate() {
                    let [r, g, b] = tile_rgb((n as u32 % w) / tw);
                    *p = slint::Rgba8Pixel { r, g, b, a: 255 };
                }
                done(Some(buf));
                return;
            }
            let mut buf = Pixels::new(48, 27);
            for p in buf.make_mut_slice() {
                *p = slint::Rgba8Pixel {
                    r: 0x6c,
                    g: 0x5f,
                    b: 0x3c,
                    a: 255,
                };
            }
            done(Some(buf));
        })
    }

    struct Rig {
        ui: AppWindow,
        c: PlayerController,
        calls: Calls,
        snap: Snapshot,
    }

    fn rig() -> Rig {
        init();
        let ui = AppWindow::new().unwrap();
        ui.set_status_state(super::super::StatusState::Buffering);
        ui.set_status_text("Buffering".into());
        ui.set_status_detail("14:32 of 15:00".into());
        ui.set_save_label("Save last 15 min".into());
        ui.set_keys(ModelRc::new(VecModel::from(vec![ss("Alt"), ss("F10")])));
        ui.show().unwrap();
        let calls: Calls = Rc::default();
        let mut c = PlayerController::with_parts(
            &ui,
            Box::new(Fake(calls.clone())),
            fake_loader(),
            (0.8, true),
        );
        c.inner.borrow_mut().today = at("2026-11-05 23:00:00").date();
        // As window/mod.rs wires it: every way out of the player ends in `leave`.
        let h = c.handle();
        ui.on_back_clicked(move || h.run(PlayerController::leave));
        let snap = mockup_snapshot();
        let _ = render(ui.window(), 1120, 680, 1.0);
        c.open("eldenring_2026-11-05_224500.mp4", &snap);
        c.on_event(PlayerEvent::Loaded {
            duration_100ns: secs_of(2, 47),
            width: 2560,
            height: 1440,
        });
        c.on_event(PlayerEvent::Time {
            position_100ns: secs_of(1, 8),
            playing: true,
        });
        c.keys_loaded(Path::new(CURRENT), Ok((secs_of(2, 47), key_grid())));
        Rig { ui, c, calls, snap }
    }

    const CURRENT: &str = r"C:\V\DejaVu\eldenring_2026-11-05_224500.mp4";

    /// A keyframe every second over 2:47, as a DejaVu recording has.
    fn key_grid() -> Vec<i64> {
        (0..167).map(|i| i * SEC).collect()
    }

    fn ctrl(w: &slint::Window, c: char) {
        w.dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        key(w, c);
        w.dispatch_event(slint::platform::WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
    }

    fn shot(r: &Rig) -> dejavu_win::imaging::Rgba {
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

    fn bright(img: &dejavu_win::imaging::Rgba, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
        let mut n = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                if px(img, x, y)[0] > 150 {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn player_renders_like_the_mockup() {
        let r = rig();
        let img = shot(&r);
        save_png("player", &img);
        assert_eq!(r.ui.get_view(), 1);
        // The list's left border sits at x = 1120 - 300, from below the title bar down.
        let lx = r.ui.get_player_list_x() as u32;
        assert_eq!(lx, 820, "list x");
        for y in (60..660).step_by(20) {
            assert_eq!(px(&img, 820, y), BORDER, "list border at y {y}");
        }
        // The stage: padding 18/20, then the well.
        assert_eq!(px(&img, 10, 100), BG, "stage padding");
        assert_eq!(px(&img, 400, 200), WELL, "video well");
        let vm = r.ui.global::<PlayerVm>();
        assert_eq!(
            (vm.get_vx(), vm.get_vy()),
            (20.0, 40.0 + 18.0),
            "well origin"
        );
        assert_eq!(vm.get_vw(), 1120.0 - 300.0 - 40.0, "well width");
        // Meta row: the title's text pixels just below the well.
        let below = (vm.get_vy() + vm.get_vh()) as u32;
        assert!(
            bright(&img, 22, below + 14, 200, below + 44) > 60,
            "title pixels under the well"
        );
        // The current row has the field background; the footer has its keycaps.
        assert!(
            count(&img, FIELD, 830, 110, 1110, 180) > 2000,
            "current row"
        );
        let fy = r.ui.get_player_footer_y() as u32;
        assert_eq!(px(&img, 900, fy), BORDER, "footer rule");
        // The I and O keycaps sit at the right, as in the mockup (about x 1015..1060).
        assert!(
            count(&img, BORDER, 990, fy + 8, 1080, fy + 40) > 20,
            "footer keycaps"
        );
        assert!(
            bright(&img, 990, fy + 8, 1080, fy + 40) > 4,
            "keycap letters"
        );
        // The title bar names where Back goes and drops game and codec.
        assert_eq!(r.ui.get_crumb(), "Elden Ring");
        assert_eq!(vm.get_list_title(), "Elden Ring");
        assert_eq!(vm.get_list_count(), "5 clips");
        assert_eq!(
            vm.get_meta(),
            "Elden Ring · today 22:45 · 2560×1440 · 120 fps"
        );
        assert_eq!(vm.get_position_text(), "1:08");
        assert_eq!(vm.get_duration_text(), "2:47");
        let rows = vm.get_rows();
        assert_eq!(rows.row_data(0).unwrap().meta, "Today · 2:47");
        assert_eq!(rows.row_data(1).unwrap().meta, "Yesterday · 6:30");
        assert!(rows.row_data(0).unwrap().on);
        assert!(rows.row_data(0).unwrap().has_poster, "posters loaded");
        // Text color reaches the well's play glyph row? The transport time is dim text.
        assert!(count(&img, TEXT, 22, below + 14, 300, below + 44) > 10);
    }

    #[test]
    fn keys_route() {
        let r = rig();
        let _ = shot(&r);
        let w = r.ui.window();
        assert!(r.ui.get_player_keys_focused(), "the player takes the keys");
        r.calls.borrow_mut().clear();
        key(w, ' ');
        assert_eq!(r.calls.borrow().as_slice(), [Call::Pause], "Space pauses");
        key(w, 'k');
        assert_eq!(r.calls.borrow().last(), Some(&Call::Play), "K plays");
        key(w, Key::DownArrow);
        assert!(
            r.calls.borrow().contains(&Call::Open(PathBuf::from(
                r"C:\V\DejaVu\eldenring_2026-11-04_232011.mp4"
            ))),
            "Down opens the next clip: {:?}",
            r.calls.borrow()
        );
        key(w, Key::UpArrow);
        assert_eq!(
            r.calls
                .borrow()
                .iter()
                .rev()
                .find(|c| matches!(c, Call::Open(_))),
            Some(&Call::Open(PathBuf::from(
                r"C:\V\DejaVu\eldenring_2026-11-05_224500.mp4"
            )))
        );
        r.calls.borrow_mut().clear();
        key(w, Key::Home);
        assert_eq!(r.calls.borrow().as_slice(), [Call::Seek(0)]);
        key(w, 'm');
        assert_eq!(
            r.calls.borrow().get(1),
            Some(&Call::Muted(false)),
            "M unmutes"
        );

        // F2 renames; Space types into the editor and plays nothing.
        key(w, Key::F2);
        assert!(r.ui.global::<PlayerVm>().get_renaming(), "F2 opens rename");
        assert!(r.ui.get_player_rename_focused());
        r.calls.borrow_mut().clear();
        for ch in "Big win".chars() {
            key(w, ch);
        }
        assert!(
            !r.calls
                .borrow()
                .iter()
                .any(|c| matches!(c, Call::Play | Call::Pause)),
            "Space typed, not toggled: {:?}",
            r.calls.borrow()
        );
        key(w, Key::Return);
        assert!(!r.ui.global::<PlayerVm>().get_renaming());
        assert!(r.calls.borrow().contains(&Call::Title(
            "eldenring_2026-11-05_224500.mp4".into(),
            Some("Big win".into())
        )));
        assert_eq!(r.ui.global::<PlayerVm>().get_title(), "Big win");
        // Esc in the editor cancels; empty resets to the file name.
        key(w, Key::F2);
        key(w, 'x');
        key(w, Key::Escape);
        assert!(!r.ui.global::<PlayerVm>().get_renaming());
        assert_eq!(
            r.ui.global::<PlayerVm>().get_title(),
            "Big win",
            "Esc cancels"
        );
        assert_eq!(r.ui.get_view(), 1, "Esc in the editor stays in the player");

        // Esc goes back: the surface hides and the engine lets go.
        r.calls.borrow_mut().clear();
        key(w, Key::Escape);
        assert_eq!(r.ui.get_view(), 0, "Esc goes home");
        let calls = r.calls.borrow();
        assert!(calls.contains(&Call::Place(false)), "{calls:?}");
        assert!(calls.contains(&Call::Close), "{calls:?}");
    }

    #[test]
    fn rename_to_empty_resets() {
        let mut r = rig();
        r.c.inner.borrow_mut().rename("   ");
        assert_eq!(
            r.calls.borrow().last(),
            Some(&Call::Title("eldenring_2026-11-05_224500.mp4".into(), None))
        );
        assert_eq!(
            r.ui.global::<PlayerVm>().get_title(),
            "eldenring_2026-11-05_224500"
        );
        let _ = &mut r;
    }

    fn snap_without(snap: &Snapshot, file: &str) -> Arc<Snapshot> {
        let mut s = snap.clone();
        s.clips.retain(|c| c.file_name != file);
        Arc::new(s)
    }

    #[test]
    fn delete_confirms_inline_then_recycle_fallback() {
        let mut r = rig();
        let vm = r.ui.global::<PlayerVm>();
        let path = PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_224500.mp4");
        r.calls.borrow_mut().clear();

        vm.invoke_delete();
        assert_eq!(vm.get_confirm_delete(), 1, "the inline question");
        assert!(
            r.calls.borrow().contains(&Call::Place(false)),
            "surface hidden"
        );
        vm.invoke_confirm(true);
        assert!(r.calls.borrow().contains(&Call::Close), "close requested");
        assert!(
            !r.calls
                .borrow()
                .iter()
                .any(|c| matches!(c, Call::Delete(..))),
            "no delete before Closed"
        );
        r.c.on_event(PlayerEvent::Closed);
        assert_eq!(
            r.calls.borrow().last(),
            Some(&Call::Delete(path.clone(), false))
        );
        // No Recycle Bin: the second question, then a permanent delete.
        r.c.on_lib_event(&LibEvent::Failed {
            action: "recycle",
            message: "no bin on E:\\".into(),
        });
        assert_eq!(vm.get_confirm_delete(), 2);
        vm.invoke_confirm(true);
        assert_eq!(
            r.calls.borrow().last(),
            Some(&Call::Delete(path.clone(), true))
        );
        // Success: the next clip in the list opens.
        r.calls.borrow_mut().clear();
        let gone = snap_without(&r.snap, "eldenring_2026-11-05_224500.mp4");
        r.c.on_lib_event(&LibEvent::Snapshot(gone));
        assert_eq!(r.c.delete_state(), DeleteState::Idle);
        assert!(
            r.calls.borrow().contains(&Call::Open(PathBuf::from(
                r"C:\V\DejaVu\eldenring_2026-11-04_232011.mp4"
            ))),
            "{:?}",
            r.calls.borrow()
        );
        assert_eq!(vm.get_title(), "eldenring_2026-11-04_232011");
        assert_eq!(r.ui.get_view(), 1);
    }

    #[test]
    fn a_failed_delete_shows_the_notice_and_never_asks_again() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        let mut c = r.c;
        vm.invoke_delete();
        vm.invoke_confirm(true);
        c.on_event(PlayerEvent::Closed);
        r.calls.borrow_mut().clear();
        c.on_lib_event(&LibEvent::Failed {
            action: "delete",
            message: "access denied".into(),
        });
        assert_eq!(vm.get_confirm_delete(), 0, "never the permanent question");
        assert_eq!(c.delete_state(), DeleteState::Idle);
        assert_eq!(vm.get_notice(), "Couldn't delete the clip: access denied");
        assert_eq!(vm.get_notice_kind(), 2);
        assert!(
            r.calls.borrow().iter().any(|x| matches!(x, Call::Open(_))),
            "the clip opens again"
        );
        assert!(
            r.calls.borrow().contains(&Call::Place(true)),
            "surface back"
        );
    }

    #[test]
    fn delete_gives_up_when_the_engine_never_closes() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        vm.invoke_delete();
        vm.invoke_confirm(true);
        advance(3100);
        assert_eq!(r.c.delete_state(), DeleteState::Idle);
        assert_eq!(
            vm.get_notice(),
            "Couldn't delete the clip: it is still in use."
        );
        assert!(
            !r.calls
                .borrow()
                .iter()
                .any(|c| matches!(c, Call::Delete(..)))
        );
        // A late Closed deletes nothing.
        let mut c = r.c;
        c.on_event(PlayerEvent::Closed);
        assert!(
            !r.calls
                .borrow()
                .iter()
                .any(|c| matches!(c, Call::Delete(..)))
        );
    }

    #[test]
    fn cancel_puts_the_surface_back() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        vm.invoke_delete();
        r.calls.borrow_mut().clear();
        vm.invoke_confirm(false);
        assert_eq!(vm.get_confirm_delete(), 0);
        assert_eq!(r.calls.borrow().as_slice(), [Call::Place(true)]);
    }

    #[test]
    fn deleting_the_last_clip_goes_home() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        let mut c = r.c;
        c.open("valorant_2026-11-05_211903.mp4", &r.snap);
        vm.invoke_delete();
        vm.invoke_confirm(true);
        c.on_event(PlayerEvent::Closed);
        c.on_lib_event(&LibEvent::Snapshot(snap_without(
            &r.snap,
            "valorant_2026-11-05_211903.mp4",
        )));
        assert_eq!(r.ui.get_view(), 0);
        assert!(!c.is_open());
    }

    #[test]
    fn copy_star_and_chips() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        vm.invoke_copy();
        assert_eq!(vm.get_notice(), "Copied to the clipboard");
        advance(3100);
        assert_eq!(vm.get_notice(), "", "the notice leaves after 3 s");
        vm.invoke_star();
        assert!(vm.get_starred());
        assert_eq!(
            r.calls.borrow().last(),
            Some(&Call::Star("eldenring_2026-11-05_224500.mp4".into(), true))
        );
        vm.invoke_show_all(true);
        assert_eq!(vm.get_list_title(), "All games");
        assert_eq!(vm.get_list_count(), "6 clips");
        vm.invoke_show_all(false);
        assert_eq!(vm.get_list_count(), "5 clips");
    }

    #[test]
    fn an_error_hides_the_surface() {
        let r = rig();
        let mut c = r.c;
        r.calls.borrow_mut().clear();
        c.on_event(PlayerEvent::Error("Windows can't decode AV1 here.".into()));
        assert_eq!(
            r.ui.global::<PlayerVm>().get_error_text(),
            "Windows can't decode AV1 here."
        );
        assert_eq!(r.calls.borrow().as_slice(), [Call::Place(false)]);
        let img = render(r.ui.window(), 1120, 680, 1.0);
        save_png("player-error", &img);
    }

    #[test]
    fn closing_the_window_lets_the_clip_go() {
        let r = rig();
        let mut c = r.c;
        r.calls.borrow_mut().clear();
        c.window_hidden();
        assert_eq!(r.ui.get_view(), 0);
        assert!(r.calls.borrow().contains(&Call::Close));
        assert!(r.calls.borrow().contains(&Call::Place(false)));
    }

    #[test]
    fn trimbar_renders_like_the_mockup() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        // In 22 %, out 69 % of 2:47, as in the mockup.
        let d = secs_of(2, 47) as f64 / SEC as f64;
        vm.invoke_set_in((d * 0.22) as f32);
        vm.invoke_set_out((d * 0.69) as f32);
        r.c.inner.borrow_mut().position = secs_of(1, 8);
        r.c.inner.borrow().show_times();
        let img = shot(&r);
        save_png("player-trim", &img);
        let by = r.ui.get_player_trim_bar_y() as u32;
        let (lx, rx, hx) = (
            r.ui.get_player_trim_left_x(),
            r.ui.get_player_trim_right_x(),
            r.ui.get_player_trim_head_x(),
        );
        // The crop the mockup's .tl and .tc fill: x 20..800, the bar and its readout.
        let crop = crop_of(&img, 0, by - 20, 820, 120);
        save_png("trimbar", &crop);
        assert!(vm.get_has_strip(), "the strip loaded");
        assert_eq!(vm.get_trim_snapped(), 36.0, "snapped to the key at 0:36");
        assert_eq!(vm.get_readout_in(), "0:36");
        assert_eq!(vm.get_readout_out(), "1:55");
        assert!(vm.get_starts_early(), "the in-point is 0.74 s past its key");
        assert_eq!(vm.get_save_trim_label(), "Save trim · 1:19");
        assert!(vm.get_can_save());
        let accent = [0xe0, 0x91, 0x3f];
        let mid = by + 28;
        // The selection's 2px border at both edges, away from the handles.
        assert_eq!(px(&img, lx as u32 + 1, by + 6), accent, "left edge");
        assert_eq!(px(&img, rx as u32 - 2, by + 6), accent, "right edge");
        // The handles: 8x24 accent bars centred on the edges.
        assert_eq!(px(&img, lx as u32 + 1, mid), accent, "in handle");
        assert_eq!(px(&img, rx as u32 - 1, mid), accent, "out handle");
        // The shades: the tile under the scrim, outside the selection only.
        let scrim = |c: [u8; 3]| {
            let a = 0xb8 as f64 / 255.0;
            let base = [0x0a, 0x09, 0x08];
            [0, 1, 2].map(|k| (c[k] as f64 * (1.0 - a) + base[k] as f64 * a).round() as u8)
        };
        let near = |a: [u8; 3], b: [u8; 3]| (0..3).all(|k| a[k].abs_diff(b[k]) <= 3);
        let tile_w = (780.0 - 22.0) / 12.0;
        let x0 = 20.0 + tile_w / 2.0;
        assert!(
            near(px(&img, x0 as u32, mid), scrim(tile_rgb(0))),
            "shaded left"
        );
        let last = 20.0 + 11.0 * (tile_w + 2.0) + tile_w / 2.0;
        assert!(
            near(px(&img, last as u32, mid), scrim(tile_rgb(11))),
            "shaded right"
        );
        let inside = 20.0 + 5.0 * (tile_w + 2.0) + tile_w / 2.0;
        assert!(inside > lx && inside < rx);
        assert!(
            near(px(&img, inside as u32, by + 12), tile_rgb(5)),
            "selected tile"
        );
        // The playhead: text color, 4px past the bar.
        let text = [0xf2, 0xec, 0xe2];
        assert_eq!(px(&img, hx as u32, by + 40), text, "playhead");
        assert_eq!(px(&img, hx as u32, by - 3), text, "playhead above the bar");
        // The readout under the bar: accent times in the middle.
        let mut warm = 0;
        for y in by + 60..by + 80 {
            for x in 260..560 {
                let [r0, g0, b0] = px(&img, x, y);
                if r0 > 150 && (90..170).contains(&g0) && b0 < 90 {
                    warm += 1;
                }
            }
        }
        assert!(warm > 20, "accent readout ({warm} px)");
    }

    fn crop_of(
        img: &dejavu_win::imaging::Rgba,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> dejavu_win::imaging::Rgba {
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for row in y..y + h {
            let i = ((row * img.width + x) * 4) as usize;
            pixels.extend_from_slice(&img.pixels[i..i + (w * 4) as usize]);
        }
        dejavu_win::imaging::Rgba {
            width: w,
            height: h,
            pixels,
        }
    }

    #[test]
    fn keys_set_points() {
        let r = rig();
        let _ = shot(&r);
        let w = r.ui.window();
        let mut c = r.c;
        c.on_event(PlayerEvent::Time {
            position_100ns: 10 * SEC,
            playing: true,
        });
        key(w, 'i');
        c.on_event(PlayerEvent::Time {
            position_100ns: 20 * SEC,
            playing: true,
        });
        key(w, 'O');
        let t = c.inner.borrow().trim.clone().unwrap();
        assert_eq!((t.in_, t.out), (10 * SEC, 20 * SEC));
        let vm = r.ui.global::<PlayerVm>();
        assert_eq!((vm.get_trim_in(), vm.get_trim_out()), (10.0, 20.0));
        assert_eq!(vm.get_save_trim_label(), "Save trim · 0:10");
    }

    #[test]
    fn trim_waits_for_the_keyframes() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        let mut c = r.c;
        c.open("eldenring_2026-11-04_232011.mp4", &r.snap);
        let next = PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-04_232011.mp4");
        assert!(r.calls.borrow().contains(&Call::LoadKeys(next.clone())));
        assert!(!vm.get_trim_ready());
        assert!(!vm.get_can_save());
        assert_eq!(vm.get_save_trim_label(), "Save trim");
        // A late answer for another clip changes nothing.
        c.keys_loaded(Path::new(CURRENT), Ok((secs_of(2, 47), key_grid())));
        assert!(!vm.get_trim_ready());
        c.keys_loaded(&next, Err("truncated MP4".into()));
        assert!(!vm.get_trim_ready());
        assert_eq!(
            vm.get_notice(),
            "This clip can't be trimmed: truncated MP4."
        );
        c.keys_loaded(&next, Ok((secs_of(6, 30), key_grid())));
        assert!(vm.get_trim_ready());
        assert_eq!(vm.get_save_trim_label(), "Save trim", "the whole clip");
    }

    #[test]
    fn save_trim_writes_once_then_offers_the_new_clip() {
        let r = rig();
        let _ = shot(&r);
        let w = r.ui.window();
        let vm = r.ui.global::<PlayerVm>();
        let mut c = r.c;
        // Ctrl+S on the whole clip does nothing.
        r.calls.borrow_mut().clear();
        ctrl(w, 's');
        assert!(!r.calls.borrow().iter().any(|x| matches!(x, Call::Trim(..))));

        vm.invoke_set_in(37.2);
        vm.invoke_set_out(101.0);
        assert_eq!(vm.get_save_trim_label(), "Save trim · 1:04");
        r.calls.borrow_mut().clear();
        ctrl(w, 's');
        assert_eq!(
            r.calls.borrow().as_slice(),
            [Call::Trim(PathBuf::from(CURRENT), 37 * SEC, 101 * SEC)],
            "the snapped start goes to the library"
        );
        assert_eq!(vm.get_save_trim_label(), "Saving trim…");
        assert!(vm.get_trim_busy());
        // Never two at once.
        vm.invoke_save_trim();
        ctrl(w, 's');
        assert_eq!(
            r.calls
                .borrow()
                .iter()
                .filter(|x| matches!(x, Call::Trim(..)))
                .count(),
            1
        );
        // The original stays open: no close, no new open.
        assert!(
            !r.calls
                .borrow()
                .iter()
                .any(|x| matches!(x, Call::Close | Call::Open(_)))
        );

        // Done: the library lists it, then says so.
        let new = PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_224500_trim.mp4");
        let mut snap = r.snap.clone();
        let mut rec = snap.clips[0].clone();
        rec.file_name = "eldenring_2026-11-05_224500_trim.mp4".into();
        rec.path = new.clone();
        rec.title = Some("Malenia, first kill (trim)".into());
        snap.clips.insert(1, rec);
        c.on_lib_event(&LibEvent::Snapshot(Arc::new(snap)));
        c.on_lib_event(&LibEvent::Trimmed(new.clone()));
        assert_eq!(
            vm.get_notice(),
            "Saved eldenring_2026-11-05_224500_trim.mp4"
        );
        assert_eq!(vm.get_notice_kind(), 1);
        assert_eq!(vm.get_notice_action(), "Open");
        assert!(!vm.get_trim_busy());
        assert_eq!(vm.get_save_trim_label(), "Save trim · 1:04");
        assert_eq!(
            vm.get_title(),
            "Malenia, first kill",
            "the original still shows"
        );
        let img = shot_of(&r.ui);
        save_png("player-trim-saved", &img);
        r.calls.borrow_mut().clear();
        vm.invoke_notice_act();
        assert!(
            r.calls.borrow().contains(&Call::Open(new)),
            "{:?}",
            r.calls.borrow()
        );
        assert_eq!(vm.get_title(), "Malenia, first kill (trim)");
        assert_eq!(vm.get_notice(), "", "the notice belongs to the old clip");
    }

    fn shot_of(ui: &AppWindow) -> dejavu_win::imaging::Rgba {
        let _ = render(ui.window(), 1120, 680, 1.0);
        advance(200);
        render(ui.window(), 1120, 680, 1.0)
    }

    #[test]
    fn the_test_trim_hook_saves_the_whole_clip_minus_one_second() {
        test_hooks::force_trim_for_test(true);
        let r = rig();
        test_hooks::force_trim_for_test(false);
        let trims: Vec<_> = r
            .calls
            .borrow()
            .iter()
            .filter(|x| matches!(x, Call::Trim(..)))
            .cloned()
            .collect();
        assert_eq!(
            trims,
            [Call::Trim(PathBuf::from(CURRENT), 0, secs_of(2, 47) - SEC)],
            "one trim from the first keyframe to 1 s before the end"
        );
        let vm = r.ui.global::<PlayerVm>();
        assert!(vm.get_trim_busy());
    }

    #[test]
    fn without_the_hook_keyframes_start_no_trim() {
        let r = rig();
        assert!(!r.calls.borrow().iter().any(|x| matches!(x, Call::Trim(..))));
    }

    #[test]
    fn a_failed_trim_offers_try_again() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        let mut c = r.c;
        vm.invoke_set_in(10.0);
        vm.invoke_set_out(30.0);
        vm.invoke_save_trim();
        c.on_lib_event(&LibEvent::Failed {
            action: "trim",
            message: r"Not enough free space on D:\ for the trimmed clip.".into(),
        });
        assert_eq!(
            vm.get_notice(),
            r"Couldn't save the trim: Not enough free space on D:\ for the trimmed clip."
        );
        assert_eq!(vm.get_notice_kind(), 2);
        assert_eq!(vm.get_notice_action(), "Try again");
        assert!(!vm.get_trim_busy());
        assert_eq!(
            c.delete_state(),
            DeleteState::Idle,
            "a trim failure is not a delete's"
        );
        r.calls.borrow_mut().clear();
        vm.invoke_notice_act();
        assert_eq!(
            r.calls.borrow().as_slice(),
            [Call::Trim(PathBuf::from(CURRENT), 10 * SEC, 30 * SEC)]
        );
        assert!(vm.get_trim_busy());
    }

    #[test]
    fn dragging_scrubs_and_the_in_handle_settles_on_its_key() {
        let r = rig();
        let vm = r.ui.global::<PlayerVm>();
        r.calls.borrow_mut().clear();
        vm.invoke_set_in(12.5);
        vm.invoke_set_in(14.4);
        assert_eq!(
            r.calls.borrow().as_slice(),
            [Call::Seek(125 * SEC / 10), Call::Seek(144 * SEC / 10)]
        );
        vm.invoke_trim_drag_end();
        assert_eq!(r.calls.borrow().last(), Some(&Call::Seek(14 * SEC)));
        r.calls.borrow_mut().clear();
        vm.invoke_set_out(60.0);
        vm.invoke_trim_drag_end();
        assert_eq!(r.calls.borrow().as_slice(), [Call::Seek(60 * SEC)]);
    }

    #[test]
    fn surface_follows_the_scale() {
        let r = rig();
        let mut c = r.c;
        c.layout_changed((20.0, 58.0, 780.0, 400.0), 1.5);
        let i = c.inner.borrow();
        assert_eq!(i.rect, (20.0, 58.0, 780.0, 400.0));
        assert_eq!(i.scale, 1.5);
        drop(i);
        // A tiny well hides the surface.
        r.calls.borrow_mut().clear();
        c.layout_changed((20.0, 58.0, 1.0, 400.0), 1.0);
        assert_eq!(r.calls.borrow().as_slice(), [Call::Place(false)]);
    }

    fn open_clips(calls: &Calls) -> Vec<Option<PathBuf>> {
        calls
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Call::OpenClip(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn player_reports_open_clip() {
        let r = rig();
        let mut c = r.c;
        assert_eq!(open_clips(&r.calls), [Some(PathBuf::from(CURRENT))]);
        r.calls.borrow_mut().clear();
        c.next(1);
        let next = r
            .calls
            .borrow()
            .iter()
            .find_map(|c| match c {
                Call::Open(p) => Some(p.clone()),
                _ => None,
            })
            .expect("next opens a clip");
        assert_ne!(next, PathBuf::from(CURRENT));
        c.leave();
        assert_eq!(open_clips(&r.calls), [Some(next.clone()), None]);
        // The swap may go ahead only after the engine was asked to let go.
        let calls = r.calls.borrow().clone();
        let close = calls.iter().rposition(|c| *c == Call::Close).unwrap();
        let none = calls
            .iter()
            .rposition(|c| *c == Call::OpenClip(None))
            .unwrap();
        assert!(close < none);

        // Opened again, then the window hides: it ends with `None` too.
        r.calls.borrow_mut().clear();
        c.open("eldenring_2026-11-05_224500.mp4", &r.snap);
        c.window_hidden();
        assert_eq!(open_clips(&r.calls), [Some(PathBuf::from(CURRENT)), None]);
    }

    #[test]
    fn job_shows_under_the_meta_row() {
        let r = rig();
        let mut c = r.c;
        let vm = r.ui.global::<PlayerVm>();
        assert_eq!(vm.get_job(), "");
        assert_eq!(vm.get_job_pct(), -1.0);
        c.set_job(
            "valorant_2026-11-05_211903.mp4",
            Some(&JobState::Running { pct: 9 }),
        );
        assert_eq!(vm.get_job(), "", "another clip's job is not shown");
        c.set_job(
            "eldenring_2026-11-05_224500.mp4",
            Some(&JobState::Running { pct: 42 }),
        );
        assert_eq!(vm.get_job(), "Re-encoding 42%");
        assert!((vm.get_job_pct() - 0.42).abs() < 1e-6);
        assert!(vm.get_job_running());
        let _ = render(r.ui.window(), 1120, 680, 1.0);
        advance(200);
        let img = render(r.ui.window(), 1120, 680, 1.0);
        save_png("player-shrinking", &img);
        // The 120px bar: accent to 42 %, border after, left under the title.
        let accent = (0..680u32)
            .find(|&y| {
                (0..400u32)
                    .filter(|&x| px(&img, x, y) == [0xe0, 0x91, 0x3f])
                    .count()
                    >= 45
            })
            .expect("an accent bar row");
        let run = (0..400u32)
            .filter(|&x| px(&img, x, accent) == [0xe0, 0x91, 0x3f])
            .count();
        assert!((48..=52).contains(&run), "42 % of 120px is accent ({run})");
        c.set_job(
            "eldenring_2026-11-05_224500.mp4",
            Some(&JobState::Paused {
                pct: 42,
                reason: dejavu_core::idle::REASON_GAME,
            }),
        );
        assert_eq!(vm.get_job(), "Re-encoding paused");
        assert!(!vm.get_job_running());
        c.leave();
        assert_eq!(vm.get_job(), "", "nothing once the player let go");
        c.open("valorant_2026-11-05_211903.mp4", &r.snap);
        assert_eq!(vm.get_job(), "Re-encoding 9%", "a later open shows its job");
    }

    const EXPORTED: &str = r"C:\V\DejaVu\eldenring_2026-11-05_224500_discord.mp4";

    fn export_shot(r: &Rig, name: &str) -> dejavu_win::imaging::Rgba {
        let img = shot(r);
        save_png(name, &img);
        img
    }

    #[test]
    fn export_click_calls_service() {
        let mut r = rig();
        let vm = r.ui.global::<PlayerVm>();
        assert_eq!(vm.get_export_state(), 0);
        r.calls.borrow_mut().clear();
        vm.invoke_export();
        assert_eq!(r.calls.borrow().as_slice(), [Call::Export(CURRENT.into())]);
        assert_eq!(vm.get_export_state(), 1, "running at once");
        // A second click while it runs does not start another.
        vm.invoke_export();
        assert_eq!(r.calls.borrow().len(), 1);

        r.c.export_event(&ExportEvent::Started {
            src: CURRENT.into(),
        });
        r.c.export_event(&ExportEvent::Progress {
            src: CURRENT.into(),
            pct: 37,
        });
        assert_eq!(vm.get_export_state(), 1);
        assert!((vm.get_export_pct() - 0.37).abs() < 1e-6);
        export_shot(&r, "player-export-running");
    }

    #[test]
    fn export_done_has_both_actions() {
        let mut r = rig();
        let vm = r.ui.global::<PlayerVm>();
        vm.invoke_export();
        r.c.export_event(&ExportEvent::Done {
            src: CURRENT.into(),
            out: EXPORTED.into(),
            bytes: 9 * MIB + MIB / 2,
            rough: true,
        });
        assert_eq!(vm.get_export_state(), 2);
        assert_eq!(
            vm.get_export_text(),
            "Saved eldenring_2026-11-05_224500_discord.mp4 (9 MB). It fits, but it looks rough. Trim it shorter for a sharper copy."
        );
        r.calls.borrow_mut().clear();
        vm.invoke_copy_export();
        vm.invoke_show_export();
        assert_eq!(
            r.calls.borrow().as_slice(),
            [Call::Copy(EXPORTED.into()), Call::Reveal(EXPORTED.into())],
            "the exported file, not the source"
        );
        assert_eq!(vm.get_notice(), "Copied to the clipboard");
        let img = export_shot(&r, "player-export-done");
        // The notice sits in the meta area, under the actions and above the trim bar:
        // never over the video.
        let well_end = (60..680u32).find(|&y| px(&img, 400, y) != WELL).unwrap();
        assert!(well_end > 300, "the well ends at {well_end}");
        assert_eq!(
            bright(&img, 20, 60, 800, well_end),
            0,
            "nothing on the well"
        );
        let band = bright(&img, 20, well_end + 50, 600, well_end + 90);
        assert!(band > 20, "the notice's words under the actions ({band})");
        // Not rough: the plain sentence.
        r.c.export_event(&ExportEvent::Done {
            src: CURRENT.into(),
            out: EXPORTED.into(),
            bytes: 9 * MIB,
            rough: false,
        });
        assert_eq!(
            vm.get_export_text(),
            "Saved eldenring_2026-11-05_224500_discord.mp4 (9 MB)."
        );
        // Leaving ends the finished notice.
        r.c.leave();
        assert_eq!(vm.get_export_state(), 0);
        r.c.open("eldenring_2026-11-05_224500.mp4", &r.snap);
        assert_eq!(vm.get_export_state(), 0);
    }

    #[test]
    fn export_refused_failed_and_cancel() {
        let mut r = rig();
        let vm = r.ui.global::<PlayerVm>();
        vm.invoke_export();
        r.c.export_event(&ExportEvent::Refused {
            src: CURRENT.into(),
            max_secs: 74,
        });
        assert_eq!(vm.get_export_state(), 3);
        assert_eq!(
            vm.get_export_text(),
            "This clip is too long to fit 10 MB and still look good. Trim it to about 1:14 first."
        );
        export_shot(&r, "player-export-refused");

        // Failed: Try again sends the export again.
        r.c.export_event(&ExportEvent::Failed {
            src: CURRENT.into(),
            message: "There isn't enough free disk space to export this clip.".into(),
        });
        assert_eq!(vm.get_export_state(), 4);
        assert_eq!(
            vm.get_export_text(),
            "Couldn't export: There isn't enough free disk space to export this clip."
        );
        r.calls.borrow_mut().clear();
        vm.invoke_export();
        assert_eq!(r.calls.borrow().as_slice(), [Call::Export(CURRENT.into())]);
        assert_eq!(vm.get_export_state(), 1);

        // Cancel: back to idle at once, and the service's "cancelled" says nothing;
        // a late progress does not bring the button back.
        vm.invoke_cancel_export();
        assert_eq!(r.calls.borrow().last(), Some(&Call::CancelExport));
        assert_eq!(vm.get_export_state(), 0);
        r.c.export_event(&ExportEvent::Progress {
            src: CURRENT.into(),
            pct: 50,
        });
        r.c.export_event(&ExportEvent::Failed {
            src: CURRENT.into(),
            message: EXPORT_CANCELLED.into(),
        });
        assert_eq!(vm.get_export_state(), 0);
        assert_eq!(vm.get_export_text(), "");

        // Another clip's export is not shown on this one.
        r.c.export_event(&ExportEvent::Started {
            src: r"C:\V\DejaVu\valorant_2026-11-05_211903.mp4".into(),
        });
        assert_eq!(vm.get_export_state(), 0);
        r.c.open("valorant_2026-11-05_211903.mp4", &r.snap);
        assert_eq!(vm.get_export_state(), 1, "it shows on its own clip");
    }
}
