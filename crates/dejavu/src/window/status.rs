//! The title bar's live status: the buffer's state and fill, the detected game, the
//! codec and quality, the background jobs, and the save control's words and keys.
//!
//! One worker reads `AppLink` once a second, only while the window is visible and not
//! minimized; a hidden window costs nothing. Every read is lock-free or a read lock
//! (`BufferStatus` never waits behind an engine op), so the feed can never stall the
//! recorder, and the sink only hops to the Slint loop.
//!
//! The jobs text comes from the job service's events instead (`set_jobs`), which
//! `Coalesce` thins to at most four updates a second per clip.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dejavu_core::capture_math::Codec;
use dejavu_core::config::{Config, Quality};
use dejavu_core::library::{StatusFacts, status_line};
use dejavu_core::naming::UNKNOWN;
use dejavu_core::panic;
use dejavu_win::buffer::{BufferStatus, StartParams};

use crate::ui::AppLink;

/// How often the status is read while the window shows.
const PERIOD: Duration = Duration::from_secs(1);

/// What the title bar shows. `state`: 0 idle (nothing read yet), 1 buffering, 2 paused,
/// 3 not recording, as `StatusState` orders them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusVm {
    pub state: u8,
    pub text: String,
    /// The dim words after `text`: `14:32 of 15:00`, `· 14:32 buffered`.
    pub detail: String,
    pub game: String,
    pub codec: String,
    pub save_label: String,
    pub keys: Vec<String>,
    /// The background jobs: `Re-encoding 2 clips · 42%`, `Re-encoding paused (game
    /// running)`, or "" when none runs or shrink is off.
    pub jobs: String,
    /// A job runs (not paused): the title bar adds the accent dot.
    pub jobs_running: bool,
}

/// The last jobs text the job service's events gave, for the next reading.
static JOBS: Mutex<(String, bool)> = Mutex::new((String::new(), false));

/// The job service's latest title bar words. Any thread; never blocks for more than the
/// flag lock.
pub fn set_jobs(text: String, running: bool) {
    *JOBS.lock().unwrap_or_else(PoisonError::into_inner) = (text, running);
}

fn jobs() -> (String, bool) {
    JOBS.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The least time between two applied job updates of one clip: at most four a second.
pub const JOB_GAP: Duration = Duration::from_millis(250);

/// Thins a stream of per-key updates to one per `gap` per key, never losing the last.
/// An update arriving early waits as the key's pending value (a newer one replaces it)
/// until `due` hands it out.
pub struct Coalesce<V> {
    gap: Duration,
    last: HashMap<String, Instant>,
    pending: HashMap<String, V>,
}

impl<V> Coalesce<V> {
    pub fn new(gap: Duration) -> Coalesce<V> {
        Coalesce {
            gap,
            last: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    /// `Some(v)` to apply now; `None` when it waits for `due`.
    pub fn offer(&mut self, key: &str, v: V, now: Instant) -> Option<V> {
        let gap = self.gap;
        if self.last.len() > 256 {
            let pending = &self.pending;
            self.last
                .retain(|k, t| pending.contains_key(k) || now.saturating_duration_since(*t) < gap);
        }
        let free = !self.pending.contains_key(key)
            && self
                .last
                .get(key)
                .is_none_or(|t| now.saturating_duration_since(*t) >= gap);
        if free {
            self.last.insert(key.to_owned(), now);
            Some(v)
        } else {
            self.pending.insert(key.to_owned(), v);
            None
        }
    }

    /// The pending updates whose gap has passed, to apply now.
    pub fn due(&mut self, now: Instant) -> Vec<(String, V)> {
        let gap = self.gap;
        let ready: Vec<String> = self
            .pending
            .keys()
            .filter(|k| {
                self.last
                    .get(*k)
                    .is_none_or(|t| now.saturating_duration_since(*t) >= gap)
            })
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(ready.len());
        for k in ready {
            if let Some(v) = self.pending.remove(&k) {
                self.last.insert(k.clone(), now);
                out.push((k, v));
            }
        }
        out
    }

    /// When the next pending update falls due, if any waits.
    pub fn next_due(&self) -> Option<Instant> {
        self.pending
            .keys()
            .filter_map(|k| self.last.get(k).map(|t| *t + self.gap))
            .min()
    }
}

/// The view model for one reading. `active` is what the recording runs with (a game
/// profile's fps and quality while one is in force), not the global setting. `name_of`
/// turns a process-name key into the library's display name for it.
pub fn build(
    status: &BufferStatus,
    config: &Config,
    active: &StartParams,
    game_key: Option<&str>,
    name_of: impl Fn(&str) -> String,
) -> StatusVm {
    let (state, text, detail) = status_line(&StatusFacts {
        running: status.running,
        paused: status.paused_by_user,
        buffered: status.buffered_secs,
        window: status.window_secs,
    });
    let game = match game_key {
        Some(k) if !k.is_empty() && k != UNKNOWN => format!("{} detected", name_of(k)),
        _ => String::new(),
    };
    StatusVm {
        state,
        text,
        detail,
        game,
        codec: run_text(status.codec, active, &name_of),
        save_label: format!("Save last {} min", config.buffer_minutes),
        keys: config
            .save_hotkey
            .to_string()
            .split('+')
            .map(str::to_owned)
            .collect(),
        jobs: String::new(),
        jobs_running: false,
    }
}

/// The codec and quality of what runs; under a game profile also its frame rate and the
/// game, `AV1 High 120 fps, Elden Ring`. Empty with no codec running.
fn run_text(
    codec: Option<Codec>,
    active: &StartParams,
    name_of: &dyn Fn(&str) -> String,
) -> String {
    let base = codec_text(codec, active.quality);
    match (&active.profile, base.is_empty()) {
        (Some(id), false) => {
            let key = id.split_once('|').map_or(id.as_str(), |(k, _)| k);
            format!("{base} {} fps, {}", active.fps, name_of(key))
        }
        _ => base,
    }
}

/// `AV1 High`, `H.264 Medium`, `AV1 quality 7`; empty with no codec running.
fn codec_text(codec: Option<Codec>, quality: Quality) -> String {
    let Some(codec) = codec else {
        return String::new();
    };
    let name = match codec {
        Codec::Av1 => "AV1",
        Codec::H264 => "H.264",
    };
    let q = match quality {
        Quality::Low => "Low".to_string(),
        Quality::Medium => "Medium".to_string(),
        Quality::High => "High".to_string(),
        Quality::Other(n) => format!("quality {n}"),
    };
    format!("{name} {q}")
}

/// One reading from the shell.
fn read(link: &AppLink) -> StatusVm {
    let key = link.last_game_key();
    let mut vm = build(
        &link.status(),
        &link.config(),
        &link.active(),
        key.as_deref(),
        |k| {
            crate::library::global().map_or_else(
                || dejavu_core::library::display_game_fallback(k),
                |lib| lib.game_name_for_key(k),
            )
        },
    );
    (vm.jobs, vm.jobs_running) = jobs();
    vm
}

#[derive(Debug, Default)]
struct Flags {
    active: bool,
    stopped: bool,
    /// Bumped by every activation, so the worker re-sends even an unchanged status.
    generation: u64,
}

#[derive(Default)]
struct Shared {
    flags: Mutex<Flags>,
    changed: Condvar,
}

impl Shared {
    fn flags(&self) -> MutexGuard<'_, Flags> {
        self.flags.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The 1 Hz status worker. Dropping it stops the worker (without joining it).
pub struct StatusFeed {
    shared: Arc<Shared>,
}

impl StatusFeed {
    /// Starts the worker, inactive. `sink` gets each status that differs from the last
    /// one it got, on the worker thread.
    pub fn start(link: AppLink, sink: impl Fn(StatusVm) + Send + 'static) -> StatusFeed {
        Self::start_with(PERIOD, move || read(&link), sink)
    }

    fn start_with(
        period: Duration,
        mut read: impl FnMut() -> StatusVm + Send + 'static,
        sink: impl Fn(StatusVm) + Send + 'static,
    ) -> StatusFeed {
        let shared = Arc::new(Shared::default());
        let worker = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("DejaVu status".into())
            .spawn(move || {
                panic::contained("status feed", || run(&worker, period, &mut read, &sink));
            });
        if let Err(e) = spawned {
            dejavu_core::log::write(&format!("status feed failed to start: {e}"));
        }
        StatusFeed { shared }
    }

    /// On while the window is visible and not minimized. Any thread; never blocks for
    /// more than the flag lock, which the worker never holds across a read or a sink.
    pub fn set_active(&self, on: bool) {
        let mut f = self.shared.flags();
        if f.active != on {
            f.active = on;
            if on {
                f.generation += 1;
            }
            self.shared.changed.notify_all();
        }
    }
}

impl Drop for StatusFeed {
    fn drop(&mut self) {
        self.shared.flags().stopped = true;
        self.shared.changed.notify_all();
    }
}

fn run(
    shared: &Shared,
    period: Duration,
    read: &mut impl FnMut() -> StatusVm,
    sink: &impl Fn(StatusVm),
) {
    let mut last: Option<StatusVm> = None;
    let mut seen_generation = 0;
    loop {
        {
            let mut f = shared.flags();
            while !f.active && !f.stopped {
                f = shared
                    .changed
                    .wait(f)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if f.stopped {
                return;
            }
            if f.generation != seen_generation {
                seen_generation = f.generation;
                last = None;
            }
        }
        let vm = read();
        if last.as_ref() != Some(&vm) {
            sink(vm.clone());
            last = Some(vm);
        }
        // Next tick just past the wall clock's next whole period, so the fill counts
        // up one second at a time instead of drifting against the segment clock.
        let f = shared.flags();
        if f.stopped || !f.active {
            continue;
        }
        let _ = shared
            .changed
            .wait_timeout(f, until_next_tick(period))
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn until_next_tick(period: Duration) -> Duration {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    let p = period.as_micros().max(1);
    let rest = (p - since % p) as u64;
    Duration::from_micros(rest) + period / 20
}

/// The window's half: writes `vm` into the title bar. Main thread.
pub fn apply(ui: &super::AppWindow, vm: &StatusVm) {
    use super::StatusState;
    use slint::{ModelRc, SharedString, VecModel};
    ui.set_status_state(match vm.state {
        1 => StatusState::Buffering,
        2 => StatusState::Paused,
        3 => StatusState::Stopped,
        _ => StatusState::Idle,
    });
    ui.set_status_text(vm.text.as_str().into());
    ui.set_status_detail(vm.detail.as_str().into());
    ui.set_game_text(vm.game.as_str().into());
    ui.set_codec_text(vm.codec.as_str().into());
    ui.set_save_label(vm.save_label.as_str().into());
    let keys: Vec<SharedString> = vm.keys.iter().map(|k| k.as_str().into()).collect();
    ui.set_keys(ModelRc::new(VecModel::from(keys)));
    apply_jobs(ui, &vm.jobs, vm.jobs_running);
}

/// `vm` with the jobs words as they are now. The feed thread reads them before its hop
/// to the loop, so a reading made before the latest job event and applied after it
/// would show an older percent. Main thread, just before `apply`.
pub fn with_current_jobs(mut vm: StatusVm) -> StatusVm {
    (vm.jobs, vm.jobs_running) = jobs();
    vm
}

/// The jobs link's words and dot. Main thread.
pub fn apply_jobs(ui: &super::AppWindow, text: &str, running: bool) {
    ui.set_jobs_text(text.into());
    ui.set_jobs_running(running && !text.is_empty());
    super::trace_job("title", text);
}

#[cfg(test)]
mod tests {
    use super::super::AppWindow;
    use super::super::testkit::{click, init, px, render, save_png};
    use super::*;
    use dejavu_core::hotkey::HotkeyBinding;
    use dejavu_win::imaging::Rgba;
    use slint::ComponentHandle;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    fn status(running: bool, paused: bool, codec: Option<Codec>) -> BufferStatus {
        BufferStatus {
            running,
            paused_by_user: paused,
            buffered_secs: 872,
            window_secs: 900,
            codec,
        }
    }

    fn config() -> Config {
        let mut c = Config::defaults(PathBuf::from(r"C:\clips"));
        c.buffer_minutes = 15;
        c.quality = Quality::High;
        c.save_hotkey = HotkeyBinding::parse("Alt+F10").unwrap();
        c
    }

    fn name_of(k: &str) -> String {
        if k == "eldenring" {
            "Elden Ring".into()
        } else {
            "Other".into()
        }
    }

    /// A reading taken before the latest job event and applied after it keeps the newer
    /// percent (the exe test saw the title bar go 96 %, 94 %, 96 %).
    #[test]
    fn a_stale_reading_never_rolls_the_jobs_text_back() {
        init();
        let ui = AppWindow::new().unwrap();
        let mut stale = build(
            &status(true, false, None),
            &config(),
            &active(None),
            None,
            name_of,
        );
        (stale.jobs, stale.jobs_running) = ("Re-encoding 1 clip · 94%".into(), true);
        set_jobs("Re-encoding 1 clip · 96%".into(), true);
        apply(&ui, &with_current_jobs(stale));
        assert_eq!(ui.get_jobs_text().as_str(), "Re-encoding 1 clip · 96%");
        assert!(ui.get_jobs_running());
        set_jobs(String::new(), false);
    }

    #[test]
    fn buffering_shows_fill_game_codec_and_save() {
        let vm = build(
            &status(true, false, Some(Codec::Av1)),
            &config(),
            &active(None),
            Some("eldenring"),
            name_of,
        );
        assert_eq!(
            vm,
            StatusVm {
                state: 1,
                text: "Buffering".into(),
                detail: "14:32 of 15:00".into(),
                game: "Elden Ring detected".into(),
                codec: "AV1 High".into(),
                save_label: "Save last 15 min".into(),
                keys: vec!["Alt".into(), "F10".into()],
                jobs: String::new(),
                jobs_running: false,
            }
        );
    }

    #[test]
    fn paused_and_stopped_read_their_words() {
        let vm = build(
            &status(false, true, None),
            &config(),
            &active(None),
            None,
            name_of,
        );
        assert_eq!(
            (vm.state, vm.text.as_str(), vm.detail.as_str()),
            (2, "Paused", "· 14:32 buffered")
        );
        let vm = build(
            &status(false, false, None),
            &config(),
            &active(None),
            None,
            name_of,
        );
        assert_eq!(
            (vm.state, vm.text.as_str(), vm.detail.as_str()),
            (3, "Not recording", "")
        );
    }

    #[test]
    fn game_is_omitted_when_none_or_unknown() {
        let c = config();
        let s = status(true, false, None);
        assert_eq!(build(&s, &c, &active(None), None, name_of).game, "");
        assert_eq!(
            build(&s, &c, &active(None), Some("unknown"), name_of).game,
            ""
        );
        assert_eq!(build(&s, &c, &active(None), Some(""), name_of).game, "");
        assert_eq!(
            build(&s, &c, &active(None), Some("valorant"), name_of).game,
            "Other detected"
        );
    }

    fn active(profile: Option<&str>) -> StartParams {
        StartParams {
            fps: if profile.is_some() { 30 } else { 60 },
            quality: if profile.is_some() {
                Quality::Low
            } else {
                Quality::High
            },
            format: dejavu_win::engine::CaptureFormat::Sdr,
            profile: profile.map(str::to_owned),
        }
    }

    /// Global High with a running profile at Low shows the profile's Low and fps, not
    /// the global High and not `Other(50)` (the encoder value of Low).
    #[test]
    fn status_shows_active_profile() {
        let s = status(true, false, Some(Codec::Av1));
        let vm = build(&s, &config(), &active(Some("eldenring")), None, name_of);
        assert_eq!(vm.codec, "AV1 Low 30 fps, Elden Ring");
        assert!(!vm.codec.contains("High") && !vm.codec.contains("quality"));
        // The exe path half of a tracker id never reaches the name lookup.
        let vm = build(
            &s,
            &config(),
            &active(Some(r"eldenring|c:\g\er.exe")),
            None,
            name_of,
        );
        assert_eq!(vm.codec, "AV1 Low 30 fps, Elden Ring");
        // No profile: the plain codec and quality, as before.
        let vm = build(&s, &config(), &active(None), None, name_of);
        assert_eq!(vm.codec, "AV1 High");
        // Stopped: nothing, profile or not.
        let s = status(true, false, None);
        let vm = build(&s, &config(), &active(Some("eldenring")), None, name_of);
        assert_eq!(vm.codec, "");
    }

    #[test]
    fn codec_with_quality_or_nothing() {
        assert_eq!(codec_text(Some(Codec::Av1), Quality::High), "AV1 High");
        assert_eq!(
            codec_text(Some(Codec::H264), Quality::Medium),
            "H.264 Medium"
        );
        assert_eq!(codec_text(Some(Codec::H264), Quality::Low), "H.264 Low");
        assert_eq!(
            codec_text(Some(Codec::Av1), Quality::Other(7)),
            "AV1 quality 7"
        );
        assert_eq!(codec_text(None, Quality::High), "");
    }

    #[test]
    fn save_label_follows_minutes_and_hotkey() {
        let mut c = config();
        c.buffer_minutes = 5;
        c.save_hotkey = HotkeyBinding::parse("Ctrl+Shift+F9").unwrap();
        let vm = build(&status(true, false, None), &c, &active(None), None, name_of);
        assert_eq!(vm.save_label, "Save last 5 min");
        assert_eq!(vm.keys, ["Ctrl", "Shift", "F9"]);
    }

    /// A feed on a 20 ms period whose reads are counted; each read returns `vm()`.
    fn counting_feed(
        vm: impl Fn(usize) -> StatusVm + Send + 'static,
    ) -> (StatusFeed, Arc<AtomicUsize>, mpsc::Receiver<StatusVm>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let r = reads.clone();
        let feed = StatusFeed::start_with(
            Duration::from_millis(20),
            move || vm(r.fetch_add(1, Ordering::SeqCst)),
            move |v| {
                let _ = tx.send(v);
            },
        );
        (feed, reads, rx)
    }

    fn vm_n(n: usize) -> StatusVm {
        StatusVm {
            state: 1,
            detail: n.to_string(),
            ..StatusVm::default()
        }
    }

    #[test]
    fn inactive_feed_reads_nothing() {
        let (_feed, reads, rx) = counting_feed(vm_n);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn active_feed_ticks_then_stops_when_inactive() {
        let (feed, reads, rx) = counting_feed(vm_n);
        feed.set_active(true);
        let first = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first status");
        assert_eq!(first.detail, "0", "activation reads at once");
        let second = rx.recv_timeout(Duration::from_secs(2)).expect("a tick");
        assert_ne!(second, first);
        feed.set_active(false);
        // One read may be in flight when the flag drops.
        std::thread::sleep(Duration::from_millis(60));
        let settled = reads.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            settled,
            "hidden costs nothing"
        );
        while rx.try_recv().is_ok() {}
        feed.set_active(true);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("shown again reads again");
    }

    #[test]
    fn unchanged_status_is_sent_once_per_activation() {
        let (feed, reads, rx) = counting_feed(|_| vm_n(7));
        feed.set_active(true);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("first status");
        let start = Instant::now();
        while reads.load(Ordering::SeqCst) < 4 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(reads.load(Ordering::SeqCst) >= 4);
        assert!(rx.try_recv().is_err(), "no repeat of an unchanged status");
        feed.set_active(false);
        feed.set_active(true);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("a new activation sends it again");
    }

    #[test]
    fn a_dropped_feed_stops_its_worker() {
        let (feed, reads, rx) = counting_feed(vm_n);
        feed.set_active(true);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("first status");
        drop(feed);
        std::thread::sleep(Duration::from_millis(60));
        let settled = reads.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(reads.load(Ordering::SeqCst), settled);
    }

    fn hex(v: u32) -> [u8; 3] {
        [(v >> 16) as u8, (v >> 8) as u8, v as u8]
    }

    /// The top `h` rows of `img`.
    fn top(img: &Rgba, h: u32) -> Rgba {
        let row = (img.width * 4) as usize;
        Rgba {
            width: img.width,
            height: h,
            pixels: img.pixels[..row * h as usize].to_vec(),
        }
    }

    fn window_with(vm: &StatusVm) -> (AppWindow, Rgba) {
        init();
        let ui = AppWindow::new().unwrap();
        apply(&ui, vm);
        ui.show().unwrap();
        let img = render(ui.window(), 1120, 680, 1.0);
        (ui, top(&img, 40))
    }

    fn reading(running: bool, paused: bool) -> StatusVm {
        let codec = (running && !paused).then_some(Codec::Av1);
        build(
            &status(running, paused, codec),
            &config(),
            &active(None),
            Some("eldenring"),
            name_of,
        )
    }

    /// Text-colored pixels (brighter than dim) in the status words right of the dot.
    fn bright_after(img: &Rgba, dot: u32) -> usize {
        let mut n = 0;
        for y in 12..28 {
            for x in dot + 10..dot + 60 {
                if px(img, x, y)[0] > 200 {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn titlebar_renders_each_state() {
        let warning = hex(0xe0563f);
        let dim = hex(0x8b837a);

        let (ui, img) = window_with(&reading(true, false));
        save_png("titlebar-buffering", &img);
        let dot = ui.get_rec_dot_x() as u32 + 3;
        assert!(
            (18..=21).any(|y| px(&img, dot, y) == warning),
            "buffering is a filled warning dot"
        );

        let (ui, img) = window_with(&reading(false, true));
        save_png("titlebar-paused", &img);
        let dot = ui.get_rec_dot_x() as u32 + 3;
        assert!(
            (18..=21).any(|y| px(&img, dot, y) == dim),
            "paused is a dim dot"
        );
        assert!(bright_after(&img, dot) > 20, "Paused is in text color");

        let (ui, img) = window_with(&reading(false, false));
        save_png("titlebar-stopped", &img);
        let dot = ui.get_rec_dot_x() as u32 + 3;
        let center = px(&img, dot, 20);
        assert_ne!(center, warning, "stopped is a hollow ring");
        let mut ring = 0;
        for y in 14..26 {
            for x in dot - 5..=dot + 5 {
                let p = px(&img, x, y);
                if p[0] as i32 - p[1] as i32 > 60 {
                    ring += 1;
                }
            }
        }
        assert!(ring > 3, "stopped draws a warning ring");
        // The contrast rule: "Not recording" is text color, never dim.
        assert!(
            bright_after(&img, dot) > 20,
            "Not recording is in text color"
        );
        assert!(ui.get_codec_text().is_empty(), "no codec while stopped");
    }

    #[test]
    fn idle_shows_no_dot_and_the_save_label_still_clicks() {
        let (ui, img) = window_with(&StatusVm {
            save_label: "Save last 15 min".into(),
            keys: vec!["Alt".into(), "F10".into()],
            ..StatusVm::default()
        });
        let dot = ui.get_rec_dot_x() as u32 + 3;
        assert_eq!(px(&img, dot, 20), hex(0x12100e), "no words, no dot");
        let saves = Arc::new(AtomicUsize::new(0));
        let s = saves.clone();
        ui.on_save_clicked(move || {
            s.fetch_add(1, Ordering::SeqCst);
        });
        let geom = ui.get_caption_geom();
        click(ui.window(), geom.save_x + geom.save_width / 2.0, 20.0);
        assert_eq!(saves.load(Ordering::SeqCst), 1);
        // The status words are drag area, not a button.
        click(ui.window(), dot as f32 + 30.0, 20.0);
        assert_eq!(saves.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn coalescing_keeps_four_a_second_and_the_last() {
        let t0 = Instant::now();
        let mut c = Coalesce::new(JOB_GAP);
        let mut applied = Vec::new();
        // 100 events in 100 ms for one clip, ticking the flush each millisecond.
        for i in 0..100u32 {
            let now = t0 + Duration::from_millis(u64::from(i));
            if let Some(v) = c.offer("a", i, now) {
                applied.push(v);
            }
            applied.extend(c.due(now).into_iter().map(|(_, v)| v));
        }
        let mut t = t0 + Duration::from_millis(100);
        while let Some(at) = c.next_due() {
            t = t.max(at);
            applied.extend(c.due(t).into_iter().map(|(_, v)| v));
        }
        assert!(applied.len() <= 1 + 4, "{applied:?}");
        assert_eq!(applied.first(), Some(&0), "the first applies at once");
        assert_eq!(applied.last(), Some(&99), "the last is never lost");
        assert!(
            t - t0 <= Duration::from_millis(250),
            "and waits one gap at most"
        );

        // Keys are thinned on their own: another clip applies at once.
        let now = t0 + Duration::from_millis(600);
        assert_eq!(c.offer("a", 1, now), Some(1));
        assert_eq!(c.offer("b", 2, now), Some(2));
        assert_eq!(c.offer("a", 3, now), None);
        assert_eq!(c.due(now), []);
        assert_eq!(c.next_due(), Some(now + JOB_GAP));
        assert_eq!(c.due(now + JOB_GAP), [("a".to_string(), 3)]);
        assert_eq!(c.next_due(), None);
    }

    fn jobs_vm(text: &str, running: bool) -> StatusVm {
        StatusVm {
            jobs: text.into(),
            jobs_running: running,
            ..reading(true, false)
        }
    }

    #[test]
    fn titlebar_shows_the_jobs() {
        let accent = hex(0xe0913f);
        let (ui, img) = window_with(&jobs_vm("Re-encoding 2 clips · 42%", true));
        save_png("titlebar-jobs", &img);
        let geom = ui.get_caption_geom();
        assert!(geom.jobs_width > 100.0, "the jobs link has words");
        // Right of the status: past the rec dot and the status words.
        assert!(geom.jobs_x > ui.get_rec_dot_x() + 60.0);
        let x0 = geom.jobs_x as u32;
        let dot = (x0..x0 + 20)
            .flat_map(|x| (16..24).map(move |y| (x, y)))
            .filter(|&(x, y)| px(&img, x, y) == accent)
            .count();
        assert!(dot >= 12, "a 6px accent dot while running ({dot})");
        // The words are dim, never text color.
        let x1 = (geom.jobs_x + geom.jobs_width) as u32;
        let mut dim = 0;
        for y in 12..28 {
            for x in x0 + 16..x1 {
                let p = px(&img, x, y);
                assert!(p[0] < 200, "jobs words are dim, {p:?} at {x},{y}");
                if p[0] > 100 {
                    dim += 1;
                }
            }
        }
        assert!(dim > 20, "the words are drawn");

        let (ui, img) = window_with(&jobs_vm("Re-encoding paused (game running)", false));
        save_png("titlebar-jobs-paused", &img);
        let geom = ui.get_caption_geom();
        let x0 = geom.jobs_x as u32;
        let dot = (x0..x0 + 20)
            .flat_map(|x| (16..24).map(move |y| (x, y)))
            .filter(|&(x, y)| px(&img, x, y) == accent)
            .count();
        assert_eq!(dot, 0, "no dot while paused");

        let (ui, _) = window_with(&jobs_vm("", false));
        assert_eq!(ui.get_caption_geom().jobs_width, 0.0, "no jobs, no link");
    }

    #[test]
    fn jobs_click_opens_settings() {
        let (ui, _) = window_with(&jobs_vm("Re-encoding 2 clips · 42%", true));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let o = opened.clone();
        ui.on_jobs_clicked(move || {
            let o = o.clone();
            super::super::jobs_clicked(move |t| o.lock().unwrap().push(t));
        });
        let geom = ui.get_caption_geom();
        // Client area for the chrome's hit test, not drag area.
        let rects = super::super::caption_layout(&geom).controls;
        assert!(
            rects
                .iter()
                .any(|r| r.x == geom.jobs_x && r.w == geom.jobs_width && r.w > 0.0),
            "the jobs link is a control"
        );
        click(ui.window(), geom.jobs_x + geom.jobs_width / 2.0, 20.0);
        assert_eq!(
            *opened.lock().unwrap(),
            [super::super::OpenTarget::Settings]
        );
    }
}
