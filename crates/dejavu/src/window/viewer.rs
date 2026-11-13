//! The screenshot viewer: one PNG from the library, fit to the window (`ui/viewer.slint`).
//!
//! Slint thread only. The picture is decoded on the images worker at up to 4K (aspect
//! kept) and only the open one is kept. Left and Right step through the screenshots the
//! home grid shows (its filter and search, in its order, newest first); a screenshot
//! the grid does not show (opened from the tray) steps through all of them. Delete asks the player's question (Recycle Bin, then
//! "delete permanently" only when the drive has no Recycle Bin) and goes to a neighbour
//! once the library's snapshot no longer lists the file. Copy decodes the full picture
//! on its own MTA worker and puts it on the clipboard there, so the UI never waits.
//!
//! Borrow rule: nothing calls the loader or the backend's callbacks while `Inner` is
//! borrowed in a way they could re-enter.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use dejavu_core::library::{self as lib, ClipRecord, Filter};
use dejavu_core::library_store::clip_key;
use dejavu_core::log;
use slint::{ComponentHandle, Image, SharedString};

use super::images::{Loader, Pixels};
use super::{AppWindow, ViewerVm};
use crate::library::{LibEvent, Snapshot};

/// The picture is decoded at most this large; a 4K screen shows it 1:1.
const VIEW_MAX: (u32, u32) = (3840, 2160);
/// How long an info notice stays.
const NOTICE_FOR: Duration = Duration::from_secs(3);

/// Done with a copy: `Ok` or why not, on the Slint thread.
pub type CopyDone = Box<dyn FnOnce(Result<(), String>)>;

/// What the viewer asks of the rest of the app. Every call returns at once.
pub trait ViewerBackend {
    fn delete(&mut self, path: &Path, permanently: bool);
    fn set_star(&mut self, file: &str, on: bool);
    fn reveal(&mut self, path: &Path);
    /// Puts the picture at `path` on the clipboard; `done` follows on the Slint thread.
    fn copy(&mut self, path: &Path, done: CopyDone);
}

/// Where a delete is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delete {
    Idle,
    /// The question shows: Recycle Bin (`false`) or permanent (`true`).
    Asking {
        permanently: bool,
    },
    /// The library was asked; `next` opens once the file is gone.
    Deleting {
        permanently: bool,
        next: Option<String>,
    },
}

struct Inner {
    ui: slint::Weak<AppWindow>,
    backend: Box<dyn ViewerBackend>,
    snap: Option<Arc<Snapshot>>,
    names: HashMap<String, String>,
    today: NaiveDate,
    open: bool,
    key: String,
    shot: Option<ClipRecord>,
    /// The screenshots Left and Right step through, in the grid's order, by key.
    keys: Vec<String>,
    /// The grid's filter and search when the viewer opened.
    scope: (Filter, String),
    /// The decoded picture of `key`, and its size.
    picture: Option<(String, Image, (u32, u32))>,
    /// The key whose picture is being decoded.
    loading: Option<String>,
    delete: Delete,
    notice_gen: u64,
}

/// The viewer's Rust side. The window keeps one for its life.
pub struct ViewerController {
    inner: Rc<RefCell<Inner>>,
    loader: Loader,
}

impl ViewerController {
    /// The live controller: the images worker, the library and the shell.
    pub fn new(window: &AppWindow) -> ViewerController {
        let loader = super::images::Images::start().loader();
        let backend = LiveBackend {
            ui: window.as_weak(),
        };
        ViewerController::with_parts(window, Box::new(backend), loader)
    }

    /// The controller with its backend and loader given (tests use fakes).
    pub fn with_parts(
        window: &AppWindow,
        backend: Box<dyn ViewerBackend>,
        loader: Loader,
    ) -> ViewerController {
        let inner = Rc::new(RefCell::new(Inner {
            ui: window.as_weak(),
            backend,
            snap: None,
            names: HashMap::new(),
            today: chrono::Local::now().date_naive(),
            open: false,
            key: String::new(),
            shot: None,
            keys: Vec::new(),
            scope: (Filter::All, String::new()),
            picture: None,
            loading: None,
            delete: Delete::Idle,
            notice_gen: 0,
        }));
        let c = ViewerController { inner, loader };
        c.wire(&window.global::<ViewerVm>());
        c
    }

    fn handle(&self) -> Handle {
        Handle {
            inner: Rc::downgrade(&self.inner),
            loader: Rc::downgrade(&self.loader),
        }
    }

    fn wire(&self, vm: &ViewerVm<'_>) {
        let h = self.handle();
        vm.on_next(move |d| h.run(|c| c.next(d)));
        let h = self.handle();
        vm.on_star(move || h.run(|c| c.inner.borrow_mut().star()));
        let h = self.handle();
        vm.on_delete(move || h.run(|c| c.inner.borrow_mut().ask_delete()));
        let h = self.handle();
        vm.on_confirm(move |yes| h.run(|c| c.inner.borrow_mut().confirm(yes)));
        let h = self.handle();
        vm.on_reveal(move || h.run(|c| c.inner.borrow_mut().reveal()));
        let h = self.handle();
        vm.on_copy(move || h.run(|c| c.copy()));
    }

    #[cfg(test)]
    pub fn set_today(&mut self, day: NaiveDate) {
        self.inner.borrow_mut().today = day;
    }

    /// Left and Right follow what the grid shows: `filter` and `query`.
    pub fn set_scope(&mut self, filter: Filter, query: String) {
        self.inner.borrow_mut().scope = (filter, query);
    }

    /// Opens screenshot `key` of `snap` and shows the viewer.
    pub fn open(&mut self, key: &str, snap: &Snapshot) {
        let load = self.inner.borrow_mut().open(key, snap);
        self.start(load);
    }

    /// Back, Esc, Alt+Left, a rail pick or another view: the picture is let go.
    pub fn leave(&mut self) {
        self.inner.borrow_mut().leave();
    }

    /// The user closed the window: home shows next time.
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

    /// One library event, on the Slint thread.
    pub fn on_lib_event(&mut self, ev: &LibEvent) {
        match ev {
            LibEvent::Snapshot(snap) => {
                let after = self.inner.borrow_mut().snapshot(snap.clone());
                match after {
                    After::Nothing => {}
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
            LibEvent::Failed { action, message } => {
                self.inner.borrow_mut().failed(action, message);
            }
            _ => {}
        }
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        self.inner.borrow().open
    }

    #[cfg(test)]
    fn key(&self) -> String {
        self.inner.borrow().key.clone()
    }

    fn next(&mut self, d: i32) {
        let target = {
            let i = self.inner.borrow();
            if !i.open || i.delete != Delete::Idle {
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

    fn copy(&mut self) {
        let path = {
            let i = self.inner.borrow();
            if !i.open || i.delete != Delete::Idle {
                return;
            }
            i.shot.as_ref().map(|s| s.path.clone())
        };
        let Some(path) = path else { return };
        let weak = Rc::downgrade(&self.inner);
        let done: CopyDone = Box::new(move |result| {
            let Some(inner) = weak.upgrade() else { return };
            let attempt = match result {
                Ok(()) => inner.borrow_mut().notice("Copied to the clipboard", 1),
                Err(e) => {
                    log::write(&format!("screenshot copy failed ({e})"));
                    inner
                        .borrow_mut()
                        .notice(&format!("Couldn't copy the screenshot: {e}"), 2);
                    return;
                }
            };
            let weak = Rc::downgrade(&inner);
            slint::Timer::single_shot(NOTICE_FOR, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().clear_notice(attempt);
                }
            });
        });
        // Outside the borrow: a fake backend answers at once.
        let mut backend = {
            let mut i = self.inner.borrow_mut();
            std::mem::replace(&mut i.backend, Box::new(NoBackend))
        };
        backend.copy(&path, done);
        self.inner.borrow_mut().backend = backend;
    }

    /// Starts a picture load outside the borrow.
    fn start(&self, load: Option<(String, PathBuf)>) {
        let Some((key, path)) = load else { return };
        let weak = Rc::downgrade(&self.inner);
        (self.loader)(
            path,
            VIEW_MAX,
            Box::new(move |px| {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().picture_ready(&key, px);
                }
            }),
        );
    }
}

/// Stands in while the real backend is lent out for a copy.
struct NoBackend;

impl ViewerBackend for NoBackend {
    fn delete(&mut self, _: &Path, _: bool) {}
    fn set_star(&mut self, _: &str, _: bool) {}
    fn reveal(&mut self, _: &Path) {}
    fn copy(&mut self, _: &Path, done: CopyDone) {
        done(Err("busy".into()));
    }
}

enum After {
    Nothing,
    Open(String),
    Home,
}

#[derive(Clone)]
struct Handle {
    inner: Weak<RefCell<Inner>>,
    loader: Weak<super::images::LoadFn>,
}

impl Handle {
    fn run(&self, f: impl FnOnce(&mut ViewerController)) {
        let (Some(inner), Some(loader)) = (self.inner.upgrade(), self.loader.upgrade()) else {
            return;
        };
        let mut c = ViewerController { inner, loader };
        f(&mut c);
    }
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

impl Inner {
    fn vm<R>(&self, f: impl FnOnce(&ViewerVm<'_>) -> R) -> Option<R> {
        let ui = self.ui.upgrade()?;
        let vm = ui.global::<ViewerVm>();
        Some(f(&vm))
    }

    fn name(&self, key: &str) -> String {
        self.names
            .get(key)
            .cloned()
            .unwrap_or_else(|| dejavu_core::known_games::display_name(key))
    }

    fn set_snap(&mut self, snap: Arc<Snapshot>) {
        self.names = snap
            .games
            .iter()
            .map(|g| (g.key.clone(), g.name.clone()))
            .collect();
        self.snap = Some(snap);
        self.keys = self.scoped_keys();
    }

    /// The screenshots the scope shows, in the grid's order; all of them when the open
    /// one is not among those.
    fn scoped_keys(&self) -> Vec<String> {
        let Some(snap) = self.snap.as_ref() else {
            return Vec::new();
        };
        let name = |k: &str| self.name(k);
        let shots = |f: &Filter, q: &str| -> Vec<String> {
            lib::visible(&snap.clips, f, q, &name)
                .into_iter()
                .filter(|&i| snap.clips[i].shot)
                .map(|i| clip_key(&snap.clips[i].file_name))
                .collect()
        };
        let (filter, query) = &self.scope;
        let keys = shots(filter, query);
        if self.key.is_empty() || keys.contains(&self.key) {
            keys
        } else {
            shots(&Filter::All, "")
        }
    }

    fn find(&self, key: &str) -> Option<ClipRecord> {
        self.snap
            .as_ref()?
            .clips
            .iter()
            .find(|c| c.shot && clip_key(&c.file_name) == key)
            .cloned()
    }

    /// The picture to load, if it is not the one shown.
    fn open(&mut self, key: &str, snap: &Snapshot) -> Option<(String, PathBuf)> {
        let snap = match &self.snap {
            Some(s) if std::ptr::eq(s.as_ref(), snap) => s.clone(),
            _ => Arc::new(snap.clone()),
        };
        self.set_snap(snap);
        let key = key.to_lowercase();
        let Some(shot) = self.find(&key) else {
            log::write("viewer: the screenshot is no longer in the library");
            return None;
        };
        if self.key != key {
            self.clear_notice(self.notice_gen);
        }
        self.key = key.clone();
        self.keys = self.scoped_keys();
        self.open = true;
        self.delete = Delete::Idle;
        let path = shot.path.clone();
        self.shot = Some(shot);
        let have = self.picture.as_ref().is_some_and(|(k, ..)| *k == key);
        if !have {
            self.picture = None;
        }
        self.show();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_view(3);
            let game = self
                .shot
                .as_ref()
                .map(|s| s.game.clone())
                .unwrap_or_default();
            ui.set_crumb(ss(self.name(&game)));
            ui.invoke_focus_viewer();
        }
        if have || self.loading.as_deref() == Some(key.as_str()) {
            return None;
        }
        self.loading = Some(key.clone());
        Some((key, path))
    }

    fn picture_ready(&mut self, key: &str, px: Option<Pixels>) {
        if self.loading.as_deref() == Some(key) {
            self.loading = None;
        }
        if !self.open || self.key != key {
            return;
        }
        match px {
            Some(px) => {
                let dims = (px.width(), px.height());
                self.picture = Some((key.to_string(), Image::from_rgba8(px), dims));
                self.show();
            }
            None => {
                self.vm(|vm| vm.set_error_text("This screenshot can't be shown.".into()));
            }
        }
    }

    /// Writes everything the markup shows about the open screenshot.
    fn show(&self) {
        let Some(shot) = self.shot.as_ref() else {
            return;
        };
        let at = self.keys.iter().position(|k| *k == self.key);
        let dims = self.picture.as_ref().map_or((0, 0), |(_, _, d)| *d);
        let meta = lib::shot_meta(shot, &self.name(&shot.game), self.today, dims);
        let position = match at {
            Some(i) if self.keys.len() > 1 => format!("{} of {}", i + 1, self.keys.len()),
            _ => String::new(),
        };
        let picture = self.picture.as_ref().map(|(_, img, _)| img.clone());
        let (has_prev, has_next) = match at {
            Some(i) => (i > 0, i + 1 < self.keys.len()),
            None => (false, false),
        };
        self.vm(|vm| {
            vm.set_title(ss(lib::display_title(shot)));
            vm.set_meta(ss(meta));
            vm.set_starred(shot.starred);
            vm.set_position_text(ss(position));
            vm.set_has_prev(has_prev);
            vm.set_has_next(has_next);
            vm.set_has_picture(picture.is_some());
            vm.set_picture(picture.unwrap_or_default());
            vm.set_error_text(SharedString::new());
            vm.set_confirm_delete(self.confirm_kind());
        });
    }

    fn confirm_kind(&self) -> i32 {
        match self.delete {
            Delete::Asking { permanently: false } => 1,
            Delete::Asking { permanently: true } => 2,
            _ => 0,
        }
    }

    fn leave(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        self.delete = Delete::Idle;
        // The decoded picture can be large: it goes with the view.
        self.picture = None;
        self.clear_notice(self.notice_gen);
        self.vm(|vm| {
            vm.set_confirm_delete(0);
            vm.set_has_picture(false);
            vm.set_picture(Image::default());
        });
    }

    fn snapshot(&mut self, snap: Arc<Snapshot>) -> After {
        self.set_snap(snap);
        if !self.open {
            return After::Nothing;
        }
        let present = self.find(&self.key);
        if let Delete::Deleting { next, .. } = &self.delete {
            if present.is_some() {
                return After::Nothing;
            }
            let next = next.clone().filter(|k| self.find(k).is_some());
            self.delete = Delete::Idle;
            self.vm(|vm| vm.set_confirm_delete(0));
            return match next {
                Some(k) => After::Open(k),
                None => After::Home,
            };
        }
        match present {
            Some(s) => {
                self.shot = Some(s);
                self.show();
                After::Nothing
            }
            // Gone behind our back (Explorer): nothing left to show.
            None => After::Home,
        }
    }

    fn star(&mut self) {
        if !self.open || self.delete != Delete::Idle {
            return;
        }
        let Some(shot) = self.shot.as_mut() else {
            return;
        };
        shot.starred = !shot.starred;
        let (file, on) = (shot.file_name.clone(), shot.starred);
        self.backend.set_star(&file, on);
        self.vm(|vm| vm.set_starred(on));
    }

    fn reveal(&mut self) {
        if let Some(path) = self.shot.as_ref().map(|s| s.path.clone()) {
            self.backend.reveal(&path);
        }
    }

    fn ask_delete(&mut self) {
        if !self.open || self.delete != Delete::Idle {
            return;
        }
        self.delete = Delete::Asking { permanently: false };
        self.vm(|vm| vm.set_confirm_delete(1));
    }

    fn confirm(&mut self, yes: bool) {
        let Delete::Asking { permanently } = self.delete else {
            return;
        };
        if !yes {
            self.delete = Delete::Idle;
            self.vm(|vm| vm.set_confirm_delete(0));
            return;
        }
        let at = self.keys.iter().position(|k| *k == self.key);
        let next = at.and_then(|i| {
            self.keys
                .get(i + 1)
                .or_else(|| i.checked_sub(1).and_then(|p| self.keys.get(p)))
                .cloned()
        });
        self.delete = Delete::Deleting { permanently, next };
        self.vm(|vm| vm.set_confirm_delete(0));
        if let Some(path) = self.shot.as_ref().map(|s| s.path.clone()) {
            self.backend.delete(&path, permanently);
        }
    }

    fn failed(&mut self, action: &str, message: &str) {
        let Delete::Deleting { permanently, .. } = self.delete else {
            return;
        };
        match action {
            "recycle" if !permanently => {
                self.delete = Delete::Asking { permanently: true };
                self.vm(|vm| vm.set_confirm_delete(2));
            }
            "recycle" | "delete" => {
                self.delete = Delete::Idle;
                self.vm(|vm| vm.set_confirm_delete(0));
                self.notice(&format!("Couldn't delete the screenshot: {message}"), 2);
            }
            _ => {}
        }
    }

    fn notice(&mut self, text: &str, kind: i32) -> u64 {
        self.notice_gen += 1;
        self.vm(|vm| {
            vm.set_notice(ss(text));
            vm.set_notice_kind(kind);
        });
        self.notice_gen
    }

    fn clear_notice(&mut self, attempt: u64) {
        if self.notice_gen == attempt {
            self.vm(|vm| {
                vm.set_notice(SharedString::new());
                vm.set_notice_kind(0);
            });
        }
    }
}

/// The real thing: the library, the shell, and a copy worker.
struct LiveBackend {
    ui: slint::Weak<AppWindow>,
}

impl ViewerBackend for LiveBackend {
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
    fn reveal(&mut self, path: &Path) {
        dejavu_win::shellops::reveal(path);
    }
    fn copy(&mut self, path: &Path, done: CopyDone) {
        let owner = self
            .ui
            .upgrade()
            .as_ref()
            .and_then(super::hwnd_of)
            .map_or(0, |h| h.0 as isize);
        // The answer comes back by id: `done` holds `Rc`s and stays on this thread.
        let id = park(done);
        let path = path.to_path_buf();
        dejavu_win::com::spawn_mta("DejaVu copy", move || {
            let result = dejavu_core::panic::contained("screenshot copy", || {
                let png = std::fs::read(&path).map_err(|e| e.to_string())?;
                let img = dejavu_win::imaging::decode(&png)?;
                dejavu_win::shellops::copy_image_to_clipboard(&png, &img, &path, owner)
            })
            .unwrap_or_else(|| Err("the copy stopped unexpectedly".into()));
            let _ = slint::invoke_from_event_loop(move || answer(id, result));
        });
    }
}

thread_local! {
    /// Copies waiting for their worker, by id. Slint thread only.
    static WAITING: RefCell<HashMap<u64, CopyDone>> = RefCell::new(HashMap::new());
    static NEXT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn park(done: CopyDone) -> u64 {
    let id = NEXT.with(|n| {
        let id = n.get() + 1;
        n.set(id);
        id
    });
    WAITING.with(|w| w.borrow_mut().insert(id, done));
    id
}

fn answer(id: u64, result: Result<(), String>) {
    let done = WAITING.with(|w| w.borrow_mut().remove(&id));
    if let Some(done) = done {
        done(result);
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{advance, init, key, px, render, save_png};
    use super::*;
    use crate::library::{DiskUse, GameRow};
    use chrono::NaiveDateTime;
    use slint::platform::Key;

    const WELL: [u8; 3] = [0x0c, 0x0b, 0x0a];

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn record(file: &str, when: &str, shot: bool) -> ClipRecord {
        ClipRecord {
            file_name: file.into(),
            path: PathBuf::from(format!(r"C:\V\DejaVu\{file}")),
            size: 3 * 1024 * 1024,
            modified: at(when),
            when: at(when),
            game: "eldenring".into(),
            duration_100ns: (!shot).then_some(10_000_000),
            width: 0,
            height: 0,
            fps_milli: 0,
            title: None,
            starred: false,
            shot,
        }
    }

    // Newest first, as the library sends it: three screenshots around one clip.
    fn snapshot() -> Snapshot {
        let clips = vec![
            record(
                "eldenring_2026-11-05_225000.png",
                "2026-11-05 22:50:00",
                true,
            ),
            record(
                "eldenring_2026-11-05_224500.mp4",
                "2026-11-05 22:45:00",
                false,
            ),
            record(
                "eldenring_2026-11-05_224000.png",
                "2026-11-05 22:40:00",
                true,
            ),
            record(
                "eldenring_2026-11-05_223000.png",
                "2026-11-05 22:30:00",
                true,
            ),
        ];
        Snapshot {
            root: PathBuf::from(r"C:\V\DejaVu"),
            disk: DiskUse::default(),
            games: vec![GameRow {
                key: "eldenring".into(),
                name: "Elden Ring".into(),
                count: 4,
                icon: None,
                renamed_from: None,
            }],
            error: None,
            thumbs: HashMap::new(),
            clips,
        }
    }

    /// Each screenshot decodes to a 160x90 fill of its own color.
    fn color_of(path: &Path) -> u32 {
        let s = path.to_string_lossy();
        if s.contains("225000") {
            0x305070
        } else if s.contains("224000") {
            0x507030
        } else {
            0x703050
        }
    }

    type Asked = Rc<RefCell<Vec<(PathBuf, (u32, u32))>>>;

    fn loader(asked: Asked) -> Loader {
        Rc::new(move |path, max, done| {
            asked.borrow_mut().push((path.clone(), max));
            let rgb = color_of(&path);
            let mut buf = Pixels::new(160, 90);
            for p in buf.make_mut_slice() {
                *p = slint::Rgba8Pixel {
                    r: (rgb >> 16) as u8,
                    g: (rgb >> 8) as u8,
                    b: rgb as u8,
                    a: 255,
                };
            }
            done(Some(buf));
        })
    }

    #[derive(Default)]
    struct Calls {
        deleted: Vec<(PathBuf, bool)>,
        starred: Vec<(String, bool)>,
        revealed: Vec<PathBuf>,
        copied: Vec<PathBuf>,
    }

    struct Fake(Rc<RefCell<Calls>>);

    impl ViewerBackend for Fake {
        fn delete(&mut self, path: &Path, permanently: bool) {
            self.0.borrow_mut().deleted.push((path.into(), permanently));
        }
        fn set_star(&mut self, file: &str, on: bool) {
            self.0.borrow_mut().starred.push((file.into(), on));
        }
        fn reveal(&mut self, path: &Path) {
            self.0.borrow_mut().revealed.push(path.into());
        }
        fn copy(&mut self, path: &Path, done: CopyDone) {
            self.0.borrow_mut().copied.push(path.into());
            done(Ok(()));
        }
    }

    struct Rig {
        ui: AppWindow,
        c: ViewerController,
        calls: Rc<RefCell<Calls>>,
        asked: Asked,
    }

    fn rig() -> Rig {
        init();
        let ui = AppWindow::new().unwrap();
        ui.show().unwrap();
        let calls = Rc::new(RefCell::new(Calls::default()));
        let asked = Rc::new(RefCell::new(Vec::new()));
        let mut c =
            ViewerController::with_parts(&ui, Box::new(Fake(calls.clone())), loader(asked.clone()));
        c.set_today(at("2026-11-05 00:00:00").date());
        let _ = render(ui.window(), 1120, 680, 1.0);
        Rig {
            ui,
            c,
            calls,
            asked,
        }
    }

    fn frame(r: &Rig) -> dejavu_win::imaging::Rgba {
        let _ = render(r.ui.window(), 1120, 680, 1.0);
        advance(50);
        render(r.ui.window(), 1120, 680, 1.0)
    }

    #[test]
    fn the_viewer_fits_the_picture_and_names_it() {
        let mut r = rig();
        let snap = snapshot();
        r.c.open("eldenring_2026-11-05_224000.png", &snap);
        let img = frame(&r);
        save_png("viewer", &img);
        assert_eq!(r.ui.get_view(), 3);
        let vm = r.ui.global::<ViewerVm>();
        assert_eq!(vm.get_title(), "eldenring_2026-11-05_224000");
        assert_eq!(vm.get_meta(), "Elden Ring · today 22:40 · 160×90 · 3 MB");
        assert_eq!(
            vm.get_position_text(),
            "2 of 3",
            "the clip is not a neighbour"
        );
        assert!(vm.get_has_prev() && vm.get_has_next());
        assert_eq!(
            r.asked.borrow().as_slice(),
            [(
                PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_224000.png"),
                VIEW_MAX
            )],
            "the PNG itself, decoded once off the UI thread"
        );
        // Fit, not fill: the picture in the middle, the well on both sides of a 16:9
        // picture in a wider stage.
        assert_eq!(px(&img, 560, 330), [0x50, 0x70, 0x30], "the picture");
        assert_eq!(px(&img, 24, 330), WELL, "letterboxed left");
        assert_eq!(px(&img, 1094, 330), WELL, "letterboxed right");
        assert_eq!(r.ui.get_crumb(), "Elden Ring");
    }

    #[test]
    fn arrows_step_through_screenshots_and_esc_goes_home() {
        let mut r = rig();
        let snap = snapshot();
        r.c.open("eldenring_2026-11-05_224000.png", &snap);
        let _ = frame(&r);
        let w = r.ui.window();
        key(w, Key::RightArrow);
        assert_eq!(r.c.key(), "eldenring_2026-11-05_223000.png");
        let img = frame(&r);
        assert_eq!(px(&img, 560, 330), [0x70, 0x30, 0x50]);
        assert!(!r.ui.global::<ViewerVm>().get_has_next());
        key(w, Key::RightArrow);
        assert_eq!(
            r.c.key(),
            "eldenring_2026-11-05_223000.png",
            "the last stays"
        );
        key(w, Key::LeftArrow);
        key(w, Key::LeftArrow);
        assert_eq!(
            r.c.key(),
            "eldenring_2026-11-05_225000.png",
            "skips the clip"
        );
        key(w, Key::LeftArrow);
        assert_eq!(
            r.c.key(),
            "eldenring_2026-11-05_225000.png",
            "the first stays"
        );
        key(w, Key::Escape);
        assert_eq!(r.ui.get_view(), 0, "Esc goes home");
        r.c.leave();
        assert!(!r.c.is_open());
        assert!(
            !r.ui.global::<ViewerVm>().get_has_picture(),
            "the picture is let go"
        );
    }

    #[test]
    fn delete_asks_then_opens_a_neighbour() {
        let mut r = rig();
        let snap = snapshot();
        r.c.open("eldenring_2026-11-05_224000.png", &snap);
        let _ = frame(&r);
        let vm = r.ui.global::<ViewerVm>();
        key(r.ui.window(), Key::Delete);
        assert_eq!(vm.get_confirm_delete(), 1, "the Recycle Bin question");
        let img = frame(&r);
        save_png("viewer-delete", &img);
        // Esc cancels the question, not the viewer.
        key(r.ui.window(), Key::Escape);
        assert_eq!((vm.get_confirm_delete(), r.ui.get_view()), (0, 3));
        assert!(r.calls.borrow().deleted.is_empty());

        vm.invoke_delete();
        vm.invoke_confirm(true);
        let path = PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_224000.png");
        assert_eq!(r.calls.borrow().deleted, [(path.clone(), false)]);
        // No Recycle Bin on this drive: the second question, then a permanent delete.
        r.c.on_lib_event(&LibEvent::Failed {
            action: "recycle",
            message: "no bin".into(),
        });
        assert_eq!(vm.get_confirm_delete(), 2);
        vm.invoke_confirm(true);
        assert_eq!(r.calls.borrow().deleted[1], (path, true));
        // The snapshot without it: the next one opens.
        let mut after = snapshot();
        after.clips.remove(2);
        r.c.on_lib_event(&LibEvent::Snapshot(Arc::new(after)));
        assert_eq!(r.c.key(), "eldenring_2026-11-05_223000.png");
        assert_eq!(vm.get_position_text(), "2 of 2");
        assert_eq!(vm.get_confirm_delete(), 0);

        // A failed delete says so and stays.
        vm.invoke_delete();
        vm.invoke_confirm(true);
        r.c.on_lib_event(&LibEvent::Failed {
            action: "delete",
            message: "in use".into(),
        });
        assert_eq!(vm.get_notice(), "Couldn't delete the screenshot: in use");
        assert_eq!(vm.get_notice_kind(), 2);
        assert_eq!(r.ui.get_view(), 3);
    }

    #[test]
    fn arrows_follow_the_home_filter() {
        let mut r = rig();
        let mut snap = snapshot();
        let mut v = record(
            "valorant_2026-11-05_223500.png",
            "2026-11-05 22:35:00",
            true,
        );
        v.game = "valorant".into();
        snap.clips.insert(3, v);
        snap.clips[0].starred = true;
        snap.clips[4].starred = true;
        let first = "eldenring_2026-11-05_225000.png";
        // A game: only its screenshots, in the grid's order.
        r.c.set_scope(Filter::Game("eldenring".into()), String::new());
        r.c.open(first, &snap);
        let vm = r.ui.global::<ViewerVm>();
        assert_eq!(vm.get_position_text(), "1 of 3");
        key(r.ui.window(), Key::RightArrow);
        key(r.ui.window(), Key::RightArrow);
        assert_eq!(
            r.c.key(),
            "eldenring_2026-11-05_223000.png",
            "skips valorant"
        );
        // Starred: the two starred ones.
        r.c.set_scope(Filter::Starred, String::new());
        r.c.open(first, &snap);
        assert_eq!(vm.get_position_text(), "1 of 2");
        key(r.ui.window(), Key::RightArrow);
        assert_eq!(r.c.key(), "eldenring_2026-11-05_223000.png");
        // A search: only the matches.
        r.c.leave();
        r.c.set_scope(Filter::All, "2240".into());
        r.c.open("eldenring_2026-11-05_224000.png", &snap);
        assert_eq!(vm.get_position_text(), "");
        assert!(!vm.get_has_prev() && !vm.get_has_next());
        // No filter: all four.
        r.c.leave();
        r.c.set_scope(Filter::All, String::new());
        r.c.open(first, &snap);
        assert_eq!(vm.get_position_text(), "1 of 4");
        // One the filter hides (opened from the tray): all of them.
        r.c.leave();
        r.c.set_scope(Filter::Game("valorant".into()), String::new());
        r.c.open(first, &snap);
        assert_eq!(vm.get_position_text(), "1 of 4");
    }

    #[test]
    fn copy_star_and_show_in_folder() {
        let mut r = rig();
        let snap = snapshot();
        r.c.open("eldenring_2026-11-05_225000.png", &snap);
        let _ = frame(&r);
        let vm = r.ui.global::<ViewerVm>();
        let path = PathBuf::from(r"C:\V\DejaVu\eldenring_2026-11-05_225000.png");
        vm.invoke_copy();
        assert_eq!(r.calls.borrow().copied, std::slice::from_ref(&path));
        assert_eq!(vm.get_notice(), "Copied to the clipboard");
        let img = frame(&r);
        save_png("viewer-copied", &img);
        advance(3100);
        assert_eq!(vm.get_notice(), "", "the notice goes after 3 s");
        vm.invoke_star();
        assert!(vm.get_starred());
        assert_eq!(
            r.calls.borrow().starred,
            [("eldenring_2026-11-05_225000.png".to_string(), true)]
        );
        vm.invoke_reveal();
        assert_eq!(r.calls.borrow().revealed, [path]);
        // Gone behind our back: home.
        let mut after = snapshot();
        after.clips.remove(0);
        r.c.on_lib_event(&LibEvent::Snapshot(Arc::new(after)));
        assert!(!r.c.is_open());
        assert_eq!(r.ui.get_view(), 0);
    }
}
