//! The clip player: a child video surface over the window, and one MTA video thread that
//! owns the D3D11 device, the `IMFMediaEngine` (frame-server mode) and a flip-model
//! swapchain on that surface (stage 2 spike, `.superpowers/spikes/stage2-mediaengine`).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dejavu_core::library::fit_rect;
use dejavu_core::log;
use dejavu_core::mp4::{self, Detail, MediaInfo};
use windows::Win32::Foundation::{
    DXGI_STATUS_OCCLUDED, E_POINTER, ERROR_CLASS_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT,
    RECT, S_OK, WPARAM,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::SetEvent;
use windows::Win32::System::Variant::VT_CLSID;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, RegisterClassExW,
    SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos,
    WINDOW_EX_STYLE, WM_ERASEBKGND, WM_NCHITTEST, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS,
};
use windows::core::{
    BSTR, GUID, HRESULT, HSTRING, Interface, PCWSTR, Result as WinResult, implement, w,
};

use crate::com::{self, spawn_mta};
use crate::dll;
use crate::imaging::Rgba;
use crate::mf::{ensure_started, hr_text};

/// How long a seek may wait after `SEEKED` for its frame before it counts as settled on
/// the frame already shown (the spike's rule).
const SETTLE_AFTER_DONE: Duration = Duration::from_millis(150);
/// A seek that never reports `SEEKED` is given up after this long.
const SEEK_GIVE_UP: Duration = Duration::from_secs(3);
/// A frame step that never shows a frame is given up after this long.
const STEP_GIVE_UP: Duration = Duration::from_millis(1500);
/// `Time` events while playing: at most 30 per second.
const TIME_EVERY: Duration = Duration::from_micros(33_334);

/// A seek or a frame step asked for while another is in flight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Request {
    Seek(i64),
    Step(i32),
    /// Steps queued behind a seek to this time: they count from it, not from wherever
    /// the request in flight lands (a hop sits two frames off its target).
    StepFrom(i64, i32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Op {
    Seek,
    Step,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    op: Op,
    issued: Instant,
    done: Option<Instant>,
    frame: bool,
    /// A hop on the way to the queued seek: its frame is not presented.
    hidden: bool,
}

/// What `Seeker::poll` found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Settled {
    /// Nothing finished.
    No,
    /// The last request finished and nothing is queued: report `Seeked`.
    Final,
    /// A request finished and this queued one must be issued now (no `Seeked` yet).
    Next(Request),
}

/// Latest-wins coalescing of seeks and steps. Only one is ever in flight; while it is,
/// a new seek replaces the queued request, and steps add up.
#[derive(Debug, Default)]
pub(crate) struct Seeker {
    inflight: Option<InFlight>,
    pending: Option<Request>,
}

impl Seeker {
    /// `Some(r)` when `r` must be issued now; `None` when it was queued.
    pub(crate) fn request(&mut self, r: Request) -> Option<Request> {
        if self.inflight.is_none() && self.pending.is_none() {
            return Some(r);
        }
        self.pending = Some(match (self.pending, r) {
            (Some(Request::Step(a)), Request::Step(b)) => Request::Step(a.saturating_add(b)),
            (Some(Request::Seek(t)), Request::Step(b)) => Request::StepFrom(t, b),
            (Some(Request::StepFrom(t, a)), Request::Step(b)) => {
                Request::StepFrom(t, a.saturating_add(b))
            }
            _ => r,
        });
        None
    }

    /// The caller issued `op`.
    pub(crate) fn started(&mut self, op: Op, now: Instant) {
        self.inflight = Some(InFlight {
            op,
            issued: now,
            done: None,
            frame: false,
            hidden: false,
        });
    }

    /// The request in flight is a hop: hold presentation until it is done.
    pub(crate) fn hide(&mut self) {
        if let Some(f) = self.inflight.as_mut() {
            f.hidden = true;
        }
    }

    /// A hop is in flight.
    pub(crate) fn hidden(&self) -> bool {
        self.inflight.is_some_and(|f| f.hidden)
    }

    /// Issues `r` once the request in flight finishes, unless something newer is
    /// already queued (latest wins).
    pub(crate) fn then(&mut self, r: Request) {
        if self.pending.is_none() {
            self.pending = Some(r);
        }
    }

    /// The engine's own completion event (`SEEKED`, `FRAMESTEPCOMPLETED`) for `op`.
    pub(crate) fn engine_done(&mut self, op: Op, now: Instant) {
        if let Some(f) = self.inflight.as_mut()
            && f.op == op
            && f.done.is_none()
        {
            f.done = Some(now);
        }
    }

    /// `OnVideoStreamTick` gave a new frame.
    pub(crate) fn frame(&mut self) {
        if let Some(f) = self.inflight.as_mut() {
            f.frame = true;
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.inflight.is_some() || self.pending.is_some()
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Settled {
        let Some(f) = self.inflight else {
            return match self.pending.take() {
                Some(r) => Settled::Next(r),
                None => Settled::No,
            };
        };
        let after_done = f
            .done
            .is_some_and(|d| now.saturating_duration_since(d) >= SETTLE_AFTER_DONE);
        let age = now.saturating_duration_since(f.issued);
        let finished = match f.op {
            Op::Seek => (f.done.is_some() && (f.frame || after_done)) || age >= SEEK_GIVE_UP,
            Op::Step => f.frame || after_done || age >= STEP_GIVE_UP,
        };
        if !finished {
            return Settled::No;
        }
        self.inflight = None;
        match self.pending.take() {
            Some(r) => Settled::Next(r),
            None => Settled::Final,
        }
    }

    /// Forgets everything (a new clip, a close, an error).
    pub(crate) fn reset(&mut self) {
        *self = Seeker::default();
    }
}

/// `Time` events while playing, at most one per `TIME_EVERY`.
#[derive(Debug, Default)]
pub(crate) struct TimeGate {
    last: Option<Instant>,
}

impl TimeGate {
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        let due = self
            .last
            .is_none_or(|l| now.saturating_duration_since(l) >= TIME_EVERY);
        if due {
            self.last = Some(now);
        }
        due
    }

    /// An event was sent outside the gate (after a seek or a pause).
    pub(crate) fn sent(&mut self, now: Instant) {
        self.last = Some(now);
    }
}

/// The index of the frame showing at `t_100ns`, `floor(t * fps)` with a hundredth of a
/// frame of slack for times that sit a rounding error below a frame start.
pub(crate) fn frame_at(t_100ns: i64, fps_milli: u32) -> i64 {
    if t_100ns <= 0 || fps_milli == 0 {
        return 0;
    }
    (t_100ns as f64 * fps_milli as f64 / 1e10 + 0.001).floor() as i64
}

/// The middle of frame `frame`, in 100 ns, for an accurate seek onto that frame.
pub(crate) fn frame_middle(frame: i64, fps_milli: u32) -> i64 {
    if fps_milli == 0 {
        return 0;
    }
    ((frame as f64 + 0.5) * 1e10 / fps_milli as f64).round() as i64
}

/// Where `step(n)` lands from `current_100ns`: the middle of frame `current + n`, kept
/// inside `0..frames` (`frames` 0 means unknown, so only the lower bound holds).
pub(crate) fn step_target(current_100ns: i64, n: i32, fps_milli: u32, frames: u32) -> i64 {
    let mut f = (frame_at(current_100ns, fps_milli) + n as i64).max(0);
    if frames > 0 {
        f = f.min(frames as i64 - 1);
    }
    frame_middle(f, fps_milli)
}

/// Where to seek first on the way to `target_100ns`, if anywhere. The engine skips an
/// accurate seek that lands less than a frame from its current position, as if it
/// were the frame already shown, even when it is the next or the previous frame
/// (measured: 0.95 frames is skipped, 0.99 is not). A click a fraction of a frame
/// over, or a step back after `FrameStep`, kept the old frame. The hop goes two frames
/// past the target, away from the position, so both moves are at least a frame long.
pub(crate) fn hop_before(
    target_100ns: i64,
    position_100ns: i64,
    fps_milli: u32,
    duration_100ns: i64,
) -> Option<i64> {
    if fps_milli == 0 {
        return None;
    }
    let frame = 10_000_000_000 / fps_milli as i64;
    let near = (target_100ns - position_100ns).abs() < frame;
    if !near || frame_at(target_100ns, fps_milli) == frame_at(position_100ns, fps_milli) {
        return None;
    }
    let back = target_100ns - 2 * frame;
    let ahead = target_100ns + 2 * frame;
    let fits_ahead = duration_100ns <= 0 || ahead < duration_100ns;
    // Before the target, unless that runs off the start; after it, unless that runs off
    // the end. A clip of under three frames has nowhere to hop.
    if back >= 0 {
        Some(back)
    } else if fits_ahead {
        Some(ahead)
    } else {
        None
    }
}

/// `MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED`.
pub(crate) const ERR_SRC_NOT_SUPPORTED: u32 = 4;

/// The message for an engine error: a missing Store codec by name, otherwise the HRESULT.
pub(crate) fn error_text(err: u32, hr: u32, codec: Option<[u8; 4]>) -> String {
    if err == ERR_SRC_NOT_SUPPORTED {
        match codec.as_ref().map(|c| &c[..]) {
            Some(b"av01") => {
                return "Windows can't decode AV1 here. Install the AV1 Video Extension from the Microsoft Store.".into();
            }
            Some(b"hvc1" | b"hev1") => {
                return "Windows can't decode HEVC here. Install the HEVC Video Extensions from the Microsoft Store.".into();
            }
            _ => {}
        }
    }
    if hr != 0 {
        format!("This clip can't be played: 0x{hr:08X}.")
    } else {
        format!("This clip can't be played: media engine error {err}.")
    }
}

// ---------------------------------------------------------------------------------
// The video surface (caller's thread, which must be the parent's thread)
// ---------------------------------------------------------------------------------

const SURFACE_CLASS: PCWSTR = w!("DejaVu.Video");

extern "system" fn surface_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        // Clicks and hover go to the window under it (the Slint view).
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // The swapchain paints every pixel; GDI must not flash a background first.
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(h, m, w, l) },
    }
}

fn register_surface_class() -> Result<(), String> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| unsafe {
            let inst = GetModuleHandleW(None).map_err(hr_text)?;
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(surface_proc),
                hInstance: inst.into(),
                lpszClassName: SURFACE_CLASS,
                ..Default::default()
            };
            if RegisterClassExW(&wc) == 0 {
                let e = windows::core::Error::from_thread();
                if e.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                    return Err(format!("video surface class: {}", hr_text(e)));
                }
            }
            Ok(())
        })
        .clone()
}

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut c_void)
}

/// Creates the hidden video surface: a `DejaVu.Video` child of `parent` at `rect`
/// (`x, y, width, height` in the parent's client pixels). Call it on the parent's
/// thread; `place_surface` shows it.
pub fn create_surface(parent: isize, rect: (i32, i32, u32, u32)) -> Result<isize, String> {
    register_surface_class()?;
    let (x, y, w, h) = rect;
    unsafe {
        let inst = GetModuleHandleW(None).map_err(hr_text)?;
        let child = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            SURFACE_CLASS,
            w!(""),
            WS_CHILD | WS_CLIPSIBLINGS,
            x,
            y,
            w.max(1) as i32,
            h.max(1) as i32,
            Some(hwnd(parent)),
            None,
            Some(inst.into()),
            None,
        )
        .map_err(|e| format!("video surface: {}", hr_text(e)))?;
        Ok(child.0 as isize)
    }
}

/// Moves and sizes the surface, and shows or hides it. On the parent's thread.
pub fn place_surface(surface: isize, rect: (i32, i32, u32, u32), visible: bool) {
    let (x, y, w, h) = rect;
    let show = if visible {
        SWP_SHOWWINDOW
    } else {
        SWP_HIDEWINDOW
    };
    unsafe {
        let _ = SetWindowPos(
            hwnd(surface),
            None,
            x,
            y,
            w.max(1) as i32,
            h.max(1) as i32,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | show,
        );
    }
}

/// Destroys the surface. On the parent's thread, after the `Player` on it is dropped.
pub fn destroy_surface(surface: isize) {
    unsafe {
        let _ = DestroyWindow(hwnd(surface));
    }
}

// ---------------------------------------------------------------------------------
// Whether a player may be heard (stage 4 Task 17')
// ---------------------------------------------------------------------------------

/// How long `audible` stays true after a player pauses, mutes, closes or ends: the
/// engine's and the endpoint's latency, so the last sample it rendered is still
/// covered when the flag falls.
pub const PLAYER_AUDIO_TAIL: Duration = Duration::from_millis(500);
const TAIL_MS: u64 = PLAYER_AUDIO_TAIL.as_millis() as u64;

/// The players that may be heard, process-wide: how many are on now, and until when
/// (ms on `now_ms`'s clock) the last one that went off is still covered. Lock-free, so
/// a command never waits on the audio pump and the pump never waits on a player.
pub(crate) struct AudibleSet {
    on: AtomicU32,
    until_ms: AtomicU64,
}

impl AudibleSet {
    pub(crate) const fn new() -> AudibleSet {
        AudibleSet {
            on: AtomicU32::new(0),
            until_ms: AtomicU64::new(0),
        }
    }

    /// Turns one player's `slot` on or off. Off keeps the set audible for the tail. The
    /// tail is stored before the count falls, so no reader sees neither; a race between
    /// two callers on one slot can only leave the count high for a moment (audible).
    pub(crate) fn turn(&self, slot: &AtomicBool, on: bool, now_ms: u64) {
        if on {
            if !slot.swap(true, Ordering::SeqCst) {
                self.on.fetch_add(1, Ordering::SeqCst);
            }
        } else if slot.swap(false, Ordering::SeqCst) {
            self.until_ms.fetch_max(now_ms + TAIL_MS, Ordering::SeqCst);
            self.on.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn audible(&self, now_ms: u64) -> bool {
        self.on.load(Ordering::SeqCst) != 0 || now_ms < self.until_ms.load(Ordering::SeqCst)
    }
}

static PLAYERS: AudibleSet = AudibleSet::new();
/// `force_audible_for_test`: 0 none, 1 false, 2 true.
static FORCED: AtomicU8 = AtomicU8::new(0);

/// Milliseconds since the first call, never 0.
fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// True while any player in this process may be heard: from the moment a `play`, an
/// unmute or a volume above 0 is asked (before the engine gets the command) while it
/// plays unmuted at a volume above 0, and for `PLAYER_AUDIO_TAIL` after it pauses,
/// mutes, closes or ends. The audio pump reads it once a tick (Task 17').
pub fn audible() -> bool {
    match FORCED.load(Ordering::SeqCst) {
        1 => false,
        2 => true,
        _ => PLAYERS.audible(now_ms()),
    }
}

/// Test hook: `Some(on)` makes `audible` say `on` whatever the players do; `None`
/// gives it back to them.
#[doc(hidden)]
pub fn force_audible_for_test(on: Option<bool>) {
    let v = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    FORCED.store(v, Ordering::SeqCst);
}

/// Whether the engine may be heard: play asked and not paused since, not at the end,
/// not muted (by `set_muted` or by the player itself), volume above 0.
pub(crate) fn engine_audible(intent: bool, ended: bool, muted: bool, volume: f64) -> bool {
    intent && !ended && !muted && volume > 0.0
}

/// One player's part in `AudibleSet`, shared by its handle and its video thread. The
/// handle turns it on before it posts a command that may make sound, from its own copy
/// of the mute and the volume; only the video thread turns it off, from the engine's
/// state after the command. Once the video thread has ended (`retire`) nothing could
/// turn it off again, so the handle no longer turns it on.
#[derive(Debug, Default)]
pub(crate) struct PlayerSound {
    slot: AtomicBool,
    muted: AtomicBool,
    silent: AtomicBool,
    /// Play was asked and no pause, step, open or close since (handle side).
    wants: AtomicBool,
    /// The video thread ended (device lost, a contained panic, quit): no engine is
    /// left to make sound and nobody is left to turn the slot off.
    dead: AtomicBool,
}

impl PlayerSound {
    pub(crate) fn new(opts: PlayerOptions) -> PlayerSound {
        let s = PlayerSound::default();
        s.muted.store(opts.muted, Ordering::SeqCst);
        s.silent
            .store(clamp_volume(opts.volume) <= 0.0, Ordering::SeqCst);
        s
    }

    fn arm(&self, set: &AudibleSet, now: u64) {
        if self.dead.load(Ordering::SeqCst) {
            return;
        }
        if self.wants.load(Ordering::SeqCst)
            && !self.muted.load(Ordering::SeqCst)
            && !self.silent.load(Ordering::SeqCst)
        {
            self.turn_on(set, now);
        }
    }

    /// `arm`'s turn. The video thread may have ended between `arm`'s check and here.
    /// `retire` stores `dead` before it turns the slot off, so either its turn comes
    /// after this one, or `dead` is seen here and this turn is undone.
    fn turn_on(&self, set: &AudibleSet, now: u64) {
        set.turn(&self.slot, true, now);
        if self.dead.load(Ordering::SeqCst) {
            set.turn(&self.slot, false, now);
        }
    }

    /// Handle side, before `Play` is posted.
    pub(crate) fn play(&self, set: &AudibleSet, now: u64) {
        self.wants.store(true, Ordering::SeqCst);
        self.arm(set, now);
    }

    /// Handle side: pause, step, open or close. The video thread turns the slot off.
    pub(crate) fn stop_wanting(&self) {
        self.wants.store(false, Ordering::SeqCst);
    }

    /// Handle side, before `Muted` is posted.
    pub(crate) fn set_muted(&self, m: bool, set: &AudibleSet, now: u64) {
        self.muted.store(m, Ordering::SeqCst);
        self.arm(set, now);
    }

    /// Handle side, before `Volume` is posted.
    pub(crate) fn set_volume(&self, v: f64, set: &AudibleSet, now: u64) {
        self.silent.store(clamp_volume(v) <= 0.0, Ordering::SeqCst);
        self.arm(set, now);
    }

    /// Video thread: the engine's state (`engine_audible`).
    pub(crate) fn engine(&self, on: bool, set: &AudibleSet, now: u64) {
        set.turn(&self.slot, on, now);
    }

    /// Video thread: the clip ended, so an unmute later is no reason to turn it on.
    pub(crate) fn ended(&self) {
        self.wants.store(false, Ordering::SeqCst);
    }

    /// The video thread's end: off for good. `dead` is stored first, so a handle that
    /// arms at the same moment either is turned off here or undoes its own turn.
    pub(crate) fn retire(&self, set: &AudibleSet, now: u64) {
        self.dead.store(true, Ordering::SeqCst);
        set.turn(&self.slot, false, now);
    }
}

/// Turns a player off for good when its video thread ends, also by a panic.
struct SoundOff(Arc<PlayerSound>);

impl Drop for SoundOff {
    fn drop(&mut self) {
        self.0.retire(&PLAYERS, now_ms());
    }
}

// ---------------------------------------------------------------------------------
// The player handle (any thread)
// ---------------------------------------------------------------------------------

/// How the engine starts out; `set_volume` and `set_muted` change it later.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayerOptions {
    pub muted: bool,
    /// 0..1.
    pub volume: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    Loaded {
        duration_100ns: i64,
        width: u32,
        height: u32,
    },
    /// At most 30 a second while playing, and once after each seek, pause, play or end.
    Time {
        position_100ns: i64,
        playing: bool,
    },
    /// A seek or a frame step has settled on its frame (only the last of a coalesced
    /// run reports it).
    Seeked {
        position_100ns: i64,
    },
    Ended,
    /// Sent after `close()` has shut the engine down and closed the file.
    Closed,
    Error(String),
}

/// Which audio streams the engine plays, one entry per audio `trak` in `trak` order
/// (entry 0 is track 1, the `Mix`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSelection {
    /// What the engine had selected when the metadata arrived, before the player chose.
    pub default: Vec<bool>,
    /// What it has selected now.
    pub selected: Vec<bool>,
}

enum Cmd {
    Open(PathBuf),
    Play,
    Pause,
    Seek(i64),
    Step(i32),
    Volume(f64),
    Muted(bool),
    Resize(u32, u32),
    Presenting(bool),
    Close,
    ReadBack(SyncSender<Option<Rgba>>),
    SelectAudio(usize),
    AudioSelection(SyncSender<Option<AudioSelection>>),
    EngineMuted(SyncSender<Option<bool>>),
    FailAudioKinds,
    Quit,
}

/// Engine op budget: thread setup, a load, a read-back.
const ENGINE_OP: Duration = Duration::from_secs(6);
/// `Drop` waits this long for the video thread, then leaves it (the duplication pump's
/// rule: a wedged driver call must not hold the window or the exit).
const JOIN: Duration = Duration::from_secs(2);

/// The video thread's handle. Every call only posts a command; none blocks except
/// `read_back` (tests) and `Drop` (bounded at 2 s).
pub struct Player {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
    /// Its part in `audible` (Task 17').
    sound: Arc<PlayerSound>,
}

impl Player {
    /// Starts `DejaVu video` on `surface` with a `size` swapchain. `events` runs on the
    /// video thread, with no lock held.
    pub fn spawn(
        surface: isize,
        size: (u32, u32),
        opts: PlayerOptions,
        events: Box<dyn Fn(PlayerEvent) + Send>,
    ) -> Result<Player, String> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let sound = Arc::new(PlayerSound::new(opts));
        let video_sound = Arc::clone(&sound);
        let thread = spawn_mta("DejaVu video", move || {
            let _off = SoundOff(Arc::clone(&video_sound));
            match Video::new(surface, size, opts, events, video_sound) {
                Ok(mut v) => {
                    let _ = ready_tx.send(Ok(()));
                    v.run(&rx);
                    v.shutdown();
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        });
        match ready_rx.recv_timeout(ENGINE_OP) {
            Ok(Ok(())) => Ok(Player {
                tx,
                thread: Some(thread),
                sound,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                Err("the video thread stopped while starting".into())
            }
            Err(RecvTimeoutError::Timeout) => {
                let _ = tx.send(Cmd::Quit);
                log::write("video thread did not start within 6 s; leaving it");
                Err("the video thread did not start within 6 s".into())
            }
        }
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    pub fn open(&self, path: &Path) {
        self.sound.stop_wanting();
        self.send(Cmd::Open(path.to_path_buf()));
    }

    /// `audible` is true before the command is posted, unless it is muted or at 0.
    pub fn play(&self) {
        self.sound.play(&PLAYERS, now_ms());
        self.send(Cmd::Play);
    }

    pub fn pause(&self) {
        self.sound.stop_wanting();
        self.send(Cmd::Pause);
    }

    /// An accurate seek; while one is in flight only the newest target is kept.
    pub fn seek(&self, t_100ns: i64) {
        self.send(Cmd::Seek(t_100ns));
    }

    /// Pauses and moves `frames` frames (negative is back).
    pub fn step(&self, frames: i32) {
        if frames != 0 {
            self.sound.stop_wanting();
        }
        self.send(Cmd::Step(frames));
    }

    pub fn set_volume(&self, v: f64) {
        self.sound.set_volume(v, &PLAYERS, now_ms());
        self.send(Cmd::Volume(v));
    }

    pub fn set_muted(&self, m: bool) {
        self.sound.set_muted(m, &PLAYERS, now_ms());
        self.send(Cmd::Muted(m));
    }

    /// The swapchain's new size in physical pixels (after `place_surface`).
    pub fn resize(&self, w: u32, h: u32) {
        self.send(Cmd::Resize(w, h));
    }

    /// Off while the surface is hidden: the engine keeps ticking every 50 ms.
    pub fn set_presenting(&self, on: bool) {
        self.send(Cmd::Presenting(on));
    }

    /// Shuts the engine down and closes the file, then sends `Closed`.
    pub fn close(&self) {
        self.sound.stop_wanting();
        self.send(Cmd::Close);
    }

    /// Plays only the `k`-th audio `trak` (0 is track 1, the `Mix`). A clip opens on
    /// track 1; an index past the clip's last audio track changes nothing. Asked before
    /// the metadata arrived, it applies when it does.
    pub fn select_audio_track(&self, k: usize) {
        self.send(Cmd::SelectAudio(k));
    }

    /// Whether the engine is muted now, by `set_muted` or by the player itself.
    #[doc(hidden)]
    pub fn engine_muted(&self) -> Option<bool> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Cmd::EngineMuted(tx));
        rx.recv_timeout(ENGINE_OP).ok().flatten()
    }

    /// Test hook: the clips opened from now on act as if no stream's kind could be read.
    #[doc(hidden)]
    pub fn fail_audio_kinds(&self) {
        self.send(Cmd::FailAudioKinds);
    }

    /// The engine's audio selection, `None` before the metadata arrived or when the
    /// engine cannot report it.
    #[doc(hidden)]
    pub fn audio_selection(&self) -> Option<AudioSelection> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Cmd::AudioSelection(tx));
        rx.recv_timeout(ENGINE_OP).ok().flatten()
    }

    /// The current frame drawn at the swapchain's size, as the screen would show it.
    #[doc(hidden)]
    pub fn read_back(&self) -> Option<Rgba> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Cmd::ReadBack(tx));
        rx.recv_timeout(ENGINE_OP).ok().flatten()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        let Some(h) = self.thread.take() else {
            return;
        };
        let deadline = Instant::now() + JOIN;
        while !h.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if h.is_finished() {
            let _ = h.join();
        } else {
            log::write("video thread did not stop within 2 s; leaving it");
        }
    }
}

// ---------------------------------------------------------------------------------
// The video thread
// ---------------------------------------------------------------------------------

/// The swapchain clear and letterbox colour, `bg` (`#12100e`).
const BG: [f32; 4] = [18.0 / 255.0, 16.0 / 255.0, 14.0 / 255.0, 1.0];
const BORDER: MFARGB = MFARGB {
    rgbBlue: 0x0e,
    rgbGreen: 0x10,
    rgbRed: 0x12,
    rgbAlpha: 0xff,
};
/// Frame rate when the clip's `moov` can't be read.
const FALLBACK_FPS_MILLI: u32 = 60_000;
const SLOW_TICK: Duration = Duration::from_millis(50);
const BUSY_TICK: Duration = Duration::from_millis(4);
/// Pacing when the surface is on no output (off-screen): about 120 Hz.
const NO_OUTPUT_TICK: Duration = Duration::from_millis(8);
const OUTPUT_REFRESH: Duration = Duration::from_secs(1);
const OCCLUDED_RETRY: Duration = Duration::from_millis(250);
/// Engine notifications kept between two passes; the loop drains far more often.
const QUEUE_CAP: usize = 256;
const DEVICE_RESET: &str = "The graphics device was reset. Open the clip again.";

type Queue = Arc<Mutex<Vec<(u32, usize, u32)>>>;

/// `IMFMediaEngineNotify`: called on Media Foundation threads, so it only queues. The
/// video thread makes every engine call.
#[implement(IMFMediaEngineNotify)]
struct Notify(Queue);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> WinResult<()> {
        let e = MF_MEDIA_ENGINE_EVENT(event as i32);
        if e == MF_MEDIA_ENGINE_EVENT_NOTIFYSTABLESTATE {
            // Only sent with WAITFORSTABLE_STATE, which is not set; answer it anyway so
            // the engine can never wait on us.
            unsafe {
                let _ = SetEvent(HANDLE(param1 as *mut c_void));
            }
            return Ok(());
        }
        let wanted = [
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA,
            MF_MEDIA_ENGINE_EVENT_SEEKED,
            MF_MEDIA_ENGINE_EVENT_FRAMESTEPCOMPLETED,
            MF_MEDIA_ENGINE_EVENT_ENDED,
            MF_MEDIA_ENGINE_EVENT_ERROR,
        ];
        if wanted.contains(&e) {
            let mut q = com::lock(&self.0);
            if q.len() < QUEUE_CAP || e == MF_MEDIA_ENGINE_EVENT_ERROR {
                q.push((event, param1, param2));
            }
        }
        Ok(())
    }
}

/// The open clip: its engine, the byte stream it reads and what the `moov` said.
struct Clip {
    engine: IMFMediaEngine,
    stream: IMFByteStream,
    queue: Queue,
    info: Option<MediaInfo>,
    opened: Instant,
    loaded: bool,
    native: (u32, u32),
    duration_100ns: i64,
    have_frame: bool,
    was_playing: bool,
    /// A seek or step asked for before the metadata arrived.
    early: Option<Request>,
    /// The engine's audio stream indices in `trak` order, known once the metadata
    /// arrived; empty when the engine could not say which streams are audio.
    audio: Vec<u32>,
    /// The engine's own audio selection at load, in `trak` order.
    default_audio: Option<Vec<bool>>,
    /// The audio `trak` to play once the metadata arrived (0 is the Mix).
    want_audio: usize,
    /// The player muted the engine: the clip may hold another audio track than the Mix
    /// and the player could not select the Mix, so the engine's default (the last
    /// `trak`) would play. Set once per clip and never cleared (`SelectAudio` leaves the
    /// mute alone), so nothing unmutes the engine behind `sync_sound`; a change that
    /// clears it must call `sync_sound` before its `SetMuted`, as `Muted` does.
    audio_muted: bool,
    /// The selection changed while playing; the next pause reprimes the frame.
    prime: bool,
}

impl Clip {
    fn fps_milli(&self) -> u32 {
        match &self.info {
            Some(i) if i.fps_milli > 0 => i.fps_milli,
            _ => FALLBACK_FPS_MILLI,
        }
    }

    fn position(&self) -> i64 {
        let t = unsafe { self.engine.GetCurrentTime() } * 1e7;
        if t.is_finite() {
            t.round().max(0.0) as i64
        } else {
            0
        }
    }

    fn playing(&self) -> bool {
        unsafe { !self.engine.IsPaused().as_bool() && !self.engine.IsEnded().as_bool() }
    }

    /// `OnVideoStreamTick` through the raw vtable: windows-rs maps S_FALSE ("no new
    /// frame") to `Ok`.
    fn tick(&self) -> HRESULT {
        let mut pts = 0i64;
        unsafe {
            (Interface::vtable(&self.engine).OnVideoStreamTick)(
                Interface::as_raw(&self.engine),
                &mut pts,
            )
        }
    }

    /// Shuts the engine down, then closes the file.
    fn shut(self) {
        unsafe {
            let _ = self.engine.Shutdown();
            let _ = self.stream.Close();
        }
    }
}

enum Pace {
    VBlank(IDXGIOutput),
    Wait(Duration),
}

struct Video {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    swap: IDXGISwapChain1,
    size: (u32, u32),
    output: Option<IDXGIOutput>,
    output_at: Option<Instant>,
    opts: PlayerOptions,
    events: Box<dyn Fn(PlayerEvent) + Send>,
    clip: Option<Clip>,
    seeker: Seeker,
    gate: TimeGate,
    presenting: bool,
    occluded: bool,
    occluded_retry: Instant,
    dirty: bool,
    lost: bool,
    /// Test hook, `Player::fail_audio_kinds`.
    fail_audio_kinds: bool,
    /// Its part in `audible`.
    sound: Arc<PlayerSound>,
    /// Play was asked and no pause, step, open, close or end since.
    play_intent: bool,
}

/// What an engine stream carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Audio,
    Other,
}

/// The audio stream indices in `trak` order from the engine's per-stream kinds.
/// Unlike the source reader (reverse `trak` order, `mf::audio_streams_in_trak_order`),
/// IMFMediaEngine lists audio streams in `trak` order: measured by ear in
/// `media_selected_track_is_heard` (stage 4 spike A, Task 18 row), where the engine's
/// default, its last audio stream, plays the last `trak`.
pub(crate) fn audio_in_trak_order(kinds: &[StreamKind]) -> Vec<u32> {
    (0u32..)
        .zip(kinds)
        .filter(|(_, k)| **k == StreamKind::Audio)
        .map(|(i, _)| i)
        .collect()
}

/// `(engine index, selected)` for every audio stream so that only the `k`-th audio
/// `trak` plays; empty when the clip has no `k`-th audio track.
pub(crate) fn only_audio(audio: &[u32], k: usize) -> Vec<(u32, bool)> {
    if k >= audio.len() {
        return Vec::new();
    }
    audio
        .iter()
        .enumerate()
        .map(|(n, &i)| (i, n == k))
        .collect()
}

/// The engine's audio stream indices in `trak` order, from each stream's
/// `MF_MT_MAJOR_TYPE`. An error when any stream's kind cannot be read, so no stream is
/// ever picked by a guessed position.
fn audio_streams(engine: &IMFMediaEngine) -> WinResult<Vec<u32>> {
    let ex: IMFMediaEngineEx = engine.cast()?;
    let n = unsafe { ex.GetNumberOfStreams()? };
    let mut kinds = Vec::with_capacity(n as usize);
    for i in 0..n {
        let v = unsafe { ex.GetStreamAttribute(i, &MF_MT_MAJOR_TYPE)? };
        kinds.push(match variant_guid(&v) {
            Some(g) if g == MFMediaType_Audio => StreamKind::Audio,
            Some(_) => StreamKind::Other,
            None => return Err(windows::core::Error::from(E_POINTER)),
        });
    }
    Ok(audio_in_trak_order(&kinds))
}

/// The GUID a `VT_CLSID` PROPVARIANT holds.
fn variant_guid(v: &PROPVARIANT) -> Option<GUID> {
    // SAFETY: the union is read only as the member its `vt` names, and the pointer is
    // checked before it is read; the PROPVARIANT owns the GUID while `v` lives.
    unsafe {
        let inner = &v.Anonymous.Anonymous;
        if inner.vt != VT_CLSID {
            return None;
        }
        let p = inner.Anonymous.puuid;
        (!p.is_null()).then(|| *p)
    }
}

/// Whether a clip with `streams` engine streams can hold two audio streams: one video
/// stream leaves room for a single audio stream only. Unknown counts as yes.
pub(crate) fn may_hold_two_audio(streams: Option<u32>, has_video: bool) -> bool {
    match streams {
        Some(n) => n > 1 + u32::from(has_video),
        None => true,
    }
}

fn engine_may_hold_two_audio(engine: &IMFMediaEngine) -> bool {
    let n = engine
        .cast::<IMFMediaEngineEx>()
        .ok()
        .and_then(|ex| unsafe { ex.GetNumberOfStreams() }.ok());
    may_hold_two_audio(n, unsafe { engine.HasVideo() }.as_bool())
}

/// The selection of each audio stream in `trak` order; `None` when the engine cannot
/// report one.
fn audio_selected(engine: &IMFMediaEngine, audio: &[u32]) -> Option<Vec<bool>> {
    let ex: IMFMediaEngineEx = engine.cast().ok()?;
    audio
        .iter()
        .map(|&i| {
            unsafe { ex.GetStreamSelection(i) }
                .ok()
                .map(|b| b.as_bool())
        })
        .collect()
}

/// Selects only the `k`-th audio `trak`; `true` when that changed the selection (then
/// it is applied), `false` when it was already so.
fn select_audio(engine: &IMFMediaEngine, audio: &[u32], k: usize) -> Result<bool, String> {
    let plan = only_audio(audio, k);
    if plan.is_empty() {
        return Err(format!("the clip has {} audio tracks", audio.len()));
    }
    let want: Vec<bool> = plan.iter().map(|p| p.1).collect();
    if audio_selected(engine, audio).as_ref() == Some(&want) {
        return Ok(false);
    }
    let ex: IMFMediaEngineEx = engine.cast().map_err(hr_text)?;
    unsafe {
        for (i, on) in plan {
            ex.SetStreamSelection(i, on).map_err(hr_text)?;
        }
        ex.ApplyStreamSelections().map_err(hr_text)?;
    }
    Ok(true)
}

/// 0..1; NaN is silence.
fn clamp_volume(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The adapter that drives the monitor `surface` is on, if DXGI lists it.
fn adapter_for(surface: HWND) -> Option<IDXGIAdapter> {
    let monitor = unsafe { MonitorFromWindow(surface, MONITOR_DEFAULTTONEAREST) };
    let factory = dll::create_dxgi_factory1().ok()?;
    for i in 0.. {
        let adapter = unsafe { factory.EnumAdapters1(i) }.ok()?;
        for j in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(j) }) else {
                break;
            };
            if unsafe { output.GetDesc() }.is_ok_and(|d| d.Monitor == monitor) {
                return adapter.cast().ok();
            }
        }
    }
    None
}

/// A video-capable device on the window's adapter, else on the default adapter.
fn create_device(surface: HWND) -> WinResult<(ID3D11Device, ID3D11DeviceContext)> {
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    if let Some(adapter) = adapter_for(surface) {
        match dll::d3d11_create_device_on(Some(&adapter), flags) {
            Ok(d) => return Ok(d),
            Err(e) => log::write(&format!(
                "player: device on the window's adapter failed ({}); using the default",
                hr_text(e)
            )),
        }
    }
    dll::d3d11_create_device(flags)
}

fn texture(device: &ID3D11Device, (w, h): (u32, u32), staging: bool) -> WinResult<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: if staging {
            0
        } else {
            D3D11_BIND_RENDER_TARGET.0 as u32
        },
        CPUAccessFlags: if staging {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.ok_or_else(|| E_POINTER.into())
}

impl Video {
    fn new(
        surface: isize,
        size: (u32, u32),
        opts: PlayerOptions,
        events: Box<dyn Fn(PlayerEvent) + Send>,
        sound: Arc<PlayerSound>,
    ) -> Result<Video, String> {
        let surface = hwnd(surface);
        let size = (size.0.max(1), size.1.max(1));
        let opts = PlayerOptions {
            muted: opts.muted,
            volume: clamp_volume(opts.volume),
        };
        let setup = || -> WinResult<_> {
            ensure_started()?;
            let (device, ctx) = create_device(surface)?;
            let mt: ID3D11Multithread = ctx.cast()?;
            let _ = unsafe { mt.SetMultithreadProtected(true) };

            let (mut token, mut manager) = (0u32, None);
            unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
            let manager: IMFDXGIDeviceManager = manager.ok_or(E_POINTER)?;
            unsafe { manager.ResetDevice(&device, token)? };

            let factory: IDXGIFactory2 =
                unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()? };
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
                ..Default::default()
            };
            let swap =
                unsafe { factory.CreateSwapChainForHwnd(&device, surface, &desc, None, None)? };
            // A child surface: DXGI must never take Alt+Enter or watch the window.
            unsafe {
                let _ = factory.MakeWindowAssociation(
                    surface,
                    DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES,
                );
            }
            Ok((device, ctx, manager, swap))
        };
        let (device, ctx, manager, swap) =
            setup().map_err(|e| format!("player: {}", hr_text(e)))?;
        let mut v = Video {
            device,
            ctx,
            manager,
            swap,
            size,
            output: None,
            output_at: None,
            opts,
            events,
            clip: None,
            seeker: Seeker::default(),
            gate: TimeGate::default(),
            presenting: true,
            occluded: false,
            occluded_retry: Instant::now(),
            dirty: true,
            lost: false,
            fail_audio_kinds: false,
            sound,
            play_intent: false,
        };
        v.present();
        Ok(v)
    }

    /// Sets this player's part in `audible` from the engine's state. Called before an
    /// engine call that may make sound (so the flag is up before the engine renders),
    /// after every command and once a pass. The end clears `play_intent` when its event
    /// arrives (`clip_ended`), so a play right after it is never undone here.
    fn sync_sound(&mut self) {
        let on = self.clip.as_ref().is_some_and(|c| {
            engine_audible(
                self.play_intent,
                false,
                self.opts.muted || c.audio_muted,
                self.opts.volume,
            )
        });
        self.sound.engine(on, &PLAYERS, now_ms());
    }

    /// The engine said the clip ended. Off until the next play, unless a play already
    /// started it again (a seek after the end leaves the engine paused, and an unmute
    /// then must not turn it on).
    fn clip_ended(&mut self) {
        let ended = self
            .clip
            .as_ref()
            .is_some_and(|c| unsafe { c.engine.IsEnded() }.as_bool());
        if engine_audible(true, ended, false, 1.0) {
            return;
        }
        self.play_intent = false;
        self.sound.ended();
        self.sync_sound();
    }

    fn emit(&self, e: PlayerEvent) {
        (self.events)(e);
    }

    /// The loop: commands, pacing, engine events, tick, draw, settle, `Time`.
    fn run(&mut self, rx: &Receiver<Cmd>) {
        loop {
            loop {
                match rx.try_recv() {
                    Ok(c) => {
                        if !self.command(c) {
                            return;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if self.lost {
                return;
            }
            match self.pace() {
                Pace::VBlank(output) => {
                    // No lock is held here.
                    if unsafe { output.WaitForVBlank() }.is_err() {
                        self.output = None;
                        self.output_at = None;
                    }
                }
                Pace::Wait(d) => match rx.recv_timeout(d) {
                    Ok(c) => {
                        if !self.command(c) {
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                },
            }
            self.pass();
            if self.lost {
                return;
            }
        }
    }

    fn pace(&mut self) -> Pace {
        let Some(clip) = &self.clip else {
            return Pace::Wait(SLOW_TICK);
        };
        let busy = self.seeker.busy() || !clip.loaded;
        if !self.presenting || self.occluded {
            return Pace::Wait(if busy { BUSY_TICK } else { SLOW_TICK });
        }
        let stale = self.output_at.is_none_or(|t| t.elapsed() >= OUTPUT_REFRESH);
        if stale {
            self.output = unsafe { self.swap.GetContainingOutput() }.ok();
            self.output_at = Some(Instant::now());
        }
        match &self.output {
            Some(o) => Pace::VBlank(o.clone()),
            None => Pace::Wait(if busy { BUSY_TICK } else { NO_OUTPUT_TICK }),
        }
    }

    /// `false` on `Quit`.
    fn command(&mut self, c: Cmd) -> bool {
        let go = self.command_inner(c);
        if go {
            self.sync_sound();
        }
        go
    }

    fn command_inner(&mut self, c: Cmd) -> bool {
        match c {
            Cmd::Open(p) => {
                self.play_intent = false;
                self.open(&p);
            }
            Cmd::Play => {
                self.play_intent = true;
                // Up before the engine renders.
                self.sync_sound();
                if let Some(c) = &self.clip {
                    let _ = unsafe { c.engine.Play() };
                }
            }
            Cmd::Pause => {
                self.play_intent = false;
                let mut prime = None;
                if let Some(c) = self.clip.as_mut() {
                    let _ = unsafe { c.engine.Pause() };
                    if std::mem::take(&mut c.prime) {
                        prime = Some(c.position());
                    }
                }
                if let Some(at) = prime {
                    self.reprime(at, Instant::now());
                }
            }
            Cmd::Seek(t) => self.request(Request::Seek(t)),
            Cmd::Step(0) => {}
            Cmd::Step(n) => {
                // A step pauses.
                self.play_intent = false;
                self.request(Request::Step(n));
            }
            Cmd::Volume(v) => {
                self.opts.volume = clamp_volume(v);
                // Up before the engine renders louder; off is covered by the tail.
                self.sync_sound();
                if let Some(c) = &self.clip {
                    let _ = unsafe { c.engine.SetVolume(self.opts.volume) };
                }
            }
            Cmd::Muted(m) => {
                self.opts.muted = m;
                self.sync_sound();
                if let Some(c) = &self.clip {
                    let _ = unsafe { c.engine.SetMuted(m || c.audio_muted) };
                }
            }
            Cmd::Resize(w, h) => self.resize(w, h),
            Cmd::Presenting(on) => {
                self.presenting = on;
                if on {
                    self.occluded = false;
                    self.dirty = true;
                }
            }
            Cmd::Close => {
                self.play_intent = false;
                self.drop_clip();
                self.emit(PlayerEvent::Closed);
            }
            Cmd::ReadBack(tx) => {
                let _ = tx.send(self.read_back());
            }
            Cmd::SelectAudio(k) => {
                let Some(c) = self.clip.as_mut() else {
                    log::write(&format!("player: audio track {} asked with no clip", k + 1));
                    return true;
                };
                if !c.loaded {
                    c.want_audio = k;
                    return true;
                }
                match select_audio(&c.engine, &c.audio, k) {
                    Ok(true) if c.playing() => c.prime = true,
                    Ok(true) => {
                        let at = c.position();
                        self.reprime(at, Instant::now());
                    }
                    Ok(false) => {}
                    Err(e) => {
                        log::write(&format!("player: audio track {} not selected: {e}", k + 1))
                    }
                }
            }
            Cmd::AudioSelection(tx) => {
                let sel = self.clip.as_ref().filter(|c| c.loaded).and_then(|c| {
                    Some(AudioSelection {
                        default: c.default_audio.clone()?,
                        selected: audio_selected(&c.engine, &c.audio)?,
                    })
                });
                let _ = tx.send(sel);
            }
            Cmd::EngineMuted(tx) => {
                let m = self
                    .clip
                    .as_ref()
                    .map(|c| unsafe { c.engine.GetMuted() }.as_bool());
                let _ = tx.send(m);
            }
            Cmd::FailAudioKinds => self.fail_audio_kinds = true,
            Cmd::Quit => return false,
        }
        true
    }

    fn open(&mut self, path: &Path) {
        self.drop_clip();
        let info = mp4::read_info_path(path, Detail::Summary).ok();
        let codec = info.as_ref().map(|i| i.codec);
        match self.new_clip(path, info) {
            Ok(c) => self.clip = Some(c),
            Err(e) => self.emit(PlayerEvent::Error(error_text(0, e.code().0 as u32, codec))),
        }
    }

    fn new_clip(&self, path: &Path, info: Option<MediaInfo>) -> WinResult<Clip> {
        let queue: Queue = Arc::default();
        unsafe {
            let notify: IMFMediaEngineNotify = Notify(queue.clone()).into();
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs: IMFAttributes = attrs.ok_or(E_POINTER)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &self.manager)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            // No PLAYBACK_HWND: frame-server mode.
            let engine = factory.CreateInstance(0, &attrs)?;
            let set_up = || -> WinResult<IMFByteStream> {
                engine.SetAutoPlay(false)?;
                engine.SetLoop(false)?;
                engine.SetMuted(self.opts.muted)?;
                engine.SetVolume(self.opts.volume)?;
                let ex: IMFMediaEngineEx = engine.cast()?;
                let wide = HSTRING::from(path.as_os_str());
                let stream = MFCreateFile(
                    MF_ACCESSMODE_READ,
                    MF_OPENMODE_FAIL_IF_NOT_EXIST,
                    MF_FILEFLAGS_NONE,
                    &wide,
                )?;
                if let Err(e) = ex.SetSourceFromByteStream(&stream, &BSTR::from_wide(&wide)) {
                    let _ = stream.Close();
                    return Err(e);
                }
                Ok(stream)
            };
            match set_up() {
                Ok(stream) => Ok(Clip {
                    engine,
                    stream,
                    queue,
                    info,
                    opened: Instant::now(),
                    loaded: false,
                    native: (0, 0),
                    duration_100ns: 0,
                    have_frame: false,
                    was_playing: false,
                    early: None,
                    audio: Vec::new(),
                    default_audio: None,
                    want_audio: 0,
                    audio_muted: false,
                    prime: false,
                }),
                Err(e) => {
                    let _ = engine.Shutdown();
                    Err(e)
                }
            }
        }
    }

    /// Shuts the clip down (closing its file), forgets its seeks and clears the
    /// surface.
    fn drop_clip(&mut self) {
        if let Some(c) = self.clip.take() {
            c.shut();
        }
        self.seeker.reset();
        self.gate = TimeGate::default();
        self.dirty = true;
        self.play_intent = false;
        self.sync_sound();
    }

    fn fail(&mut self, msg: String) {
        self.drop_clip();
        self.emit(PlayerEvent::Error(msg));
    }

    fn device_lost(&mut self) {
        if self.lost {
            return;
        }
        self.lost = true;
        log::write("player: the graphics device was removed");
        self.emit(PlayerEvent::Error(DEVICE_RESET.into()));
    }

    fn removed(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    fn request(&mut self, r: Request) {
        let Some(clip) = self.clip.as_mut() else {
            return;
        };
        let r = match r {
            Request::Seek(t) => {
                let end = if clip.duration_100ns > 0 {
                    clip.duration_100ns
                } else {
                    i64::MAX
                };
                Request::Seek(t.clamp(0, end))
            }
            r => r,
        };
        if !clip.loaded {
            clip.early = Some(r);
            return;
        }
        if let Some(r) = self.seeker.request(r) {
            self.issue(r);
        }
    }

    fn issue(&mut self, r: Request) {
        let now = Instant::now();
        let Some(clip) = &self.clip else {
            return;
        };
        // Every step is an accurate seek, forward too. FrameStep(true) reports the start
        // of the new frame, so the frame it left sits within a frame of the position and
        // a step back was skipped (see `hop_before`); a position on a frame boundary also
        // makes the frame index fragile. FrameStep(false) skips 2-3 frames.
        let step = |from: i64, n: i32| {
            if clip.playing() {
                let _ = unsafe { clip.engine.Pause() };
            }
            let frames = clip.info.as_ref().map_or(0, |i| i.frames);
            step_target(from, n, clip.fps_milli(), frames)
        };
        let target = match r {
            Request::Seek(t) => t,
            Request::Step(n) => step(clip.position(), n),
            Request::StepFrom(t, n) => step(t, n),
        };
        let fps = clip.fps_milli();
        let hop = hop_before(target, clip.position(), fps, clip.duration_100ns);
        let first = hop.unwrap_or(target);
        let ok = unsafe { clip.engine.SetCurrentTime(first as f64 / 1e7) }.is_ok();
        let op = Op::Seek;
        self.seeker.started(op, now);
        if ok && hop.is_some() {
            // The hop's frame is never presented; the real seek follows it.
            self.seeker.hide();
            self.seeker.then(Request::Seek(target));
        }
        if !ok {
            // Settles on the frame already shown.
            self.seeker.engine_done(op, now);
        }
    }

    /// After a changed audio selection the engine does not present the frame of a seek
    /// from frame 0 to frame 1 until it has seeked once (measured on the shrunk AV1
    /// clip, `shrunk_av1_two_track_clip_plays_and_seeks`). A hidden hop two frames on,
    /// then back to `at`, primes it, through the seeker like any hop; a seek already in
    /// flight does the same, so nothing is added then.
    fn reprime(&mut self, at: i64, now: Instant) {
        let Some(clip) = &self.clip else {
            return;
        };
        if self.seeker.busy() {
            return;
        }
        let frame = 10_000_000_000 / clip.fps_milli().max(1) as i64;
        let ahead = at + 2 * frame;
        if clip.duration_100ns > 0 && ahead >= clip.duration_100ns {
            return;
        }
        if unsafe { clip.engine.SetCurrentTime(ahead as f64 / 1e7) }.is_ok() {
            self.seeker.started(Op::Seek, now);
            self.seeker.hide();
            self.seeker.then(Request::Seek(at));
        }
    }

    fn resize(&mut self, w: u32, h: u32) {
        let size = (w.max(1), h.max(1));
        if size == self.size {
            return;
        }
        // ResizeBuffers needs every back-buffer reference gone; the draws hold none
        // past their call, and the context must not keep one bound.
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.Flush();
        }
        let resize = || unsafe {
            self.swap.ResizeBuffers(
                0,
                size.0,
                size.1,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        };
        let mut r = resize();
        if r.is_err() && !self.removed() {
            unsafe {
                self.ctx.ClearState();
                self.ctx.Flush();
            }
            r = resize();
        }
        match r {
            Ok(()) => {
                self.size = size;
                self.dirty = true;
            }
            Err(e) => {
                if self.removed() {
                    self.device_lost();
                } else {
                    log::write(&format!(
                        "player: resize to {}x{}: {}",
                        size.0,
                        size.1,
                        hr_text(e)
                    ));
                }
            }
        }
    }

    /// One pass after the pacing wait.
    fn pass(&mut self) {
        self.sync_sound();
        let now = Instant::now();
        let Some(clip) = self.clip.as_ref() else {
            if self.dirty && self.presenting {
                self.present();
            }
            return;
        };
        let events = std::mem::take(&mut *com::lock(&clip.queue));
        for (e, p1, p2) in events {
            self.engine_event(MF_MEDIA_ENGINE_EVENT(e as i32), p1, p2, now);
            if self.clip.is_none() || self.lost {
                return;
            }
        }
        let Some(clip) = self.clip.as_mut() else {
            return;
        };
        if !clip.loaded {
            if now.saturating_duration_since(clip.opened) >= ENGINE_OP {
                self.fail("This clip can't be played: it did not open within 6 s.".into());
            }
            return;
        }

        let hr = clip.tick();
        let new_frame = hr == S_OK;
        if new_frame {
            clip.have_frame = true;
            self.seeker.frame();
        } else if hr.is_err() && self.removed() {
            self.device_lost();
            return;
        }

        let retry = self.occluded && now >= self.occluded_retry;
        let hop = self.seeker.hidden();
        if new_frame && hop {
            // Shown once the real seek lands; a failure there still shows it.
            self.dirty = true;
        }
        if self.presenting && !hop && (new_frame || (self.dirty && !self.occluded) || retry) {
            self.present();
            if self.lost {
                return;
            }
        }

        match self.seeker.poll(now) {
            Settled::No => {}
            Settled::Next(r) => self.issue(r),
            Settled::Final => {
                if let Some(c) = &self.clip {
                    let (pos, playing) = (c.position(), c.playing());
                    self.emit(PlayerEvent::Seeked {
                        position_100ns: pos,
                    });
                    self.emit(PlayerEvent::Time {
                        position_100ns: pos,
                        playing,
                    });
                    self.gate.sent(now);
                }
            }
        }

        let Some(clip) = self.clip.as_mut() else {
            return;
        };
        let playing = clip.playing();
        let changed = playing != clip.was_playing;
        clip.was_playing = playing;
        let pos = clip.position();
        if changed {
            self.gate.sent(now);
            self.emit(PlayerEvent::Time {
                position_100ns: pos,
                playing,
            });
        } else if playing && self.gate.due(now) {
            self.emit(PlayerEvent::Time {
                position_100ns: pos,
                playing,
            });
        }
    }

    fn engine_event(&mut self, e: MF_MEDIA_ENGINE_EVENT, p1: usize, p2: u32, now: Instant) {
        if e == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA {
            let Some(clip) = self.clip.as_mut() else {
                return;
            };
            if clip.loaded {
                return;
            }
            let (mut w, mut h) = (0u32, 0u32);
            let _ = unsafe { clip.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)) };
            let engine_secs = unsafe { clip.engine.GetDuration() };
            let duration = match &clip.info {
                Some(i) if i.duration_100ns > 0 => i.duration_100ns,
                _ if engine_secs.is_finite() && engine_secs > 0.0 => {
                    (engine_secs * 1e7).round() as i64
                }
                _ => 0,
            };
            clip.loaded = true;
            // Track 1 (the Mix) is selected explicitly: the engine's default selection
            // plays the last audio `trak` of an MF-written file whatever its `tkhd`
            // flags (stage 4 spike A), which would be a device or Discord track. When
            // that cannot be done on a clip that may hold another track, the engine is
            // muted instead, so that track is never heard in its place.
            let mut reselected = false;
            let streams = if self.fail_audio_kinds {
                Err(windows::core::Error::from(E_POINTER))
            } else {
                audio_streams(&clip.engine)
            };
            let selected = match streams {
                Ok(audio) => {
                    clip.default_audio = audio_selected(&clip.engine, &audio);
                    let mut want = clip.want_audio;
                    if want > 0 && want >= audio.len() {
                        log::write(&format!(
                            "player: audio track {} asked; the clip has {}, track 1 plays",
                            want + 1,
                            audio.len()
                        ));
                        want = 0;
                    }
                    let res = if audio.len() > 1 || want > 0 {
                        select_audio(&clip.engine, &audio, want).map(|changed| {
                            reselected = changed;
                        })
                    } else {
                        Ok(())
                    };
                    clip.audio = audio;
                    res.map_err(|e| format!("audio track {} not selected: {e}", want + 1))
                }
                Err(e) => Err(format!("audio streams unknown: {}", hr_text(e))),
            };
            if let Err(e) = selected {
                let mute = engine_may_hold_two_audio(&clip.engine);
                let tail = if mute { "; muted" } else { "" };
                log::write(&format!("player: {e}{tail}"));
                if mute {
                    clip.audio_muted = true;
                    let _ = unsafe { clip.engine.SetMuted(true) };
                }
            }
            clip.native = (w, h);
            clip.duration_100ns = duration;
            let early = clip.early.take();
            self.emit(PlayerEvent::Loaded {
                duration_100ns: duration,
                width: w,
                height: h,
            });
            if reselected {
                self.reprime(0, now);
            }
            if let Some(r) = early {
                self.request(r);
            }
        } else if e == MF_MEDIA_ENGINE_EVENT_SEEKED {
            self.seeker.engine_done(Op::Seek, now);
        } else if e == MF_MEDIA_ENGINE_EVENT_FRAMESTEPCOMPLETED {
            self.seeker.engine_done(Op::Step, now);
        } else if e == MF_MEDIA_ENGINE_EVENT_ENDED {
            self.clip_ended();
            self.emit(PlayerEvent::Ended);
        } else if e == MF_MEDIA_ENGINE_EVENT_ERROR {
            let codec = self
                .clip
                .as_ref()
                .and_then(|c| c.info.as_ref())
                .map(|i| i.codec);
            self.fail(error_text(p1 as u32, p2, codec));
        }
    }

    /// Clears `dst` to `bg` and draws the current frame into it, fitted.
    fn draw(&self, dst: &ID3D11Texture2D, size: (u32, u32)) -> WinResult<()> {
        unsafe {
            let mut rtv = None;
            self.device
                .CreateRenderTargetView(dst, None, Some(&mut rtv))?;
            let rtv = rtv.ok_or(E_POINTER)?;
            self.ctx.ClearRenderTargetView(&rtv, &BG);
        }
        let Some(clip) = self.clip.as_ref().filter(|c| c.have_frame) else {
            return Ok(());
        };
        let (x, y, w, h) = fit_rect(clip.native, size);
        if w == 0 || h == 0 {
            return Ok(());
        }
        let rect = RECT {
            left: x as i32,
            top: y as i32,
            right: (x + w) as i32,
            bottom: (y + h) as i32,
        };
        unsafe {
            clip.engine
                .TransferVideoFrame(dst, None, &rect, Some(&BORDER))
        }
    }

    fn present(&mut self) {
        let drawn = unsafe { self.swap.GetBuffer::<ID3D11Texture2D>(0) }
            .and_then(|bb| self.draw(&bb, self.size));
        if drawn.is_err() && self.removed() {
            self.device_lost();
            return;
        }
        // Present(0): WaitForVBlank already paces the loop (the spike's measurement).
        let hr = unsafe { self.swap.Present(0, DXGI_PRESENT(0)) };
        if hr == DXGI_STATUS_OCCLUDED {
            self.occluded = true;
            self.occluded_retry = Instant::now() + OCCLUDED_RETRY;
        } else if hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET {
            self.device_lost();
        } else if hr.is_ok() {
            self.occluded = false;
            self.dirty = false;
        } else if self.removed() {
            self.device_lost();
        }
    }

    fn read_back(&self) -> Option<Rgba> {
        self.clip.as_ref().filter(|c| c.have_frame)?;
        let run = || -> WinResult<Rgba> {
            let target = texture(&self.device, self.size, false)?;
            let staging = texture(&self.device, self.size, true)?;
            self.draw(&target, self.size)?;
            let (w, h) = self.size;
            let mut pixels = vec![0u8; w as usize * h as usize * 4];
            unsafe {
                self.ctx.CopyResource(&staging, &target);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                let pitch = m.RowPitch as usize;
                for (y, row) in pixels.chunks_exact_mut(w as usize * 4).enumerate() {
                    let src = std::slice::from_raw_parts(
                        (m.pData as *const u8).add(y * pitch),
                        w as usize * 4,
                    );
                    for (d, s) in row
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        *d = [s[2], s[1], s[0], 0xff];
                    }
                }
                self.ctx.Unmap(&staging, 0);
            }
            Ok(Rgba {
                width: w,
                height: h,
                pixels,
            })
        };
        run().ok()
    }

    fn shutdown(&mut self) {
        if let Some(c) = self.clip.take() {
            c.shut();
        }
        self.play_intent = false;
        self.sync_sound();
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS60: u32 = 60_000;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn opts(muted: bool, volume: f64) -> PlayerOptions {
        PlayerOptions { muted, volume }
    }

    #[test]
    fn a_player_is_audible_while_on_and_for_the_tail_after() {
        let set = AudibleSet::new();
        let slot = AtomicBool::new(false);
        assert!(!set.audible(10));
        set.turn(&slot, true, 10);
        assert!(set.audible(10_000), "on holds whatever the time");
        set.turn(&slot, true, 20);
        set.turn(&slot, false, 1_000);
        assert!(set.audible(1_000));
        assert!(set.audible(1_000 + TAIL_MS - 1), "the tail");
        assert!(!set.audible(1_000 + TAIL_MS), "off after the tail");
        // A second off changes nothing: the count never falls twice.
        set.turn(&slot, false, 5_000);
        assert!(!set.audible(5_000));
        assert_eq!(set.on.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn two_players_keep_the_set_audible_until_both_are_off() {
        let set = AudibleSet::new();
        let (a, b) = (AtomicBool::new(false), AtomicBool::new(false));
        set.turn(&a, true, 0);
        set.turn(&b, true, 0);
        set.turn(&a, false, 100);
        assert!(set.audible(10_000), "b still plays");
        set.turn(&b, false, 10_000);
        assert!(set.audible(10_000 + TAIL_MS - 1));
        assert!(!set.audible(10_000 + TAIL_MS));
        // An earlier off never shortens a later tail.
        set.turn(&a, true, 20_000);
        set.turn(&a, false, 20_000);
        set.turn(&b, true, 20_000);
        set.turn(&b, false, 19_000);
        assert!(set.audible(20_000 + TAIL_MS - 1));
    }

    #[test]
    fn the_tail_covers_twice_a_typical_output_latency() {
        // Shared-mode render latency is about 10 to 100 ms (a virtual mixer adds its
        // own); the gated test measures the real one and asserts the 2x margin.
        assert!(PLAYER_AUDIO_TAIL >= ms(2 * 200));
    }

    #[test]
    fn media_audible_flag_follows_the_handle_and_the_engine() {
        let set = AudibleSet::new();
        // Muted play: not audible.
        let s = PlayerSound::new(opts(true, 1.0));
        s.play(&set, 0);
        assert!(!set.audible(0), "a muted play");
        // Unmute while play is wanted: audible at once, before any engine state.
        s.set_muted(false, &set, 1);
        assert!(set.audible(1), "unmute gives true at once");
        // The engine paused: true for the tail, then false.
        s.stop_wanting();
        s.engine(false, &set, 100);
        assert!(set.audible(100 + TAIL_MS - 1));
        assert!(!set.audible(100 + TAIL_MS));
        // Volume 0 then up while paused: nothing; play then volume 0 keeps it up until
        // the engine says otherwise.
        s.set_volume(0.0, &set, 2_000);
        s.play(&set, 2_000);
        assert!(!set.audible(2_000), "a play at volume 0");
        s.set_volume(0.5, &set, 2_001);
        assert!(set.audible(2_001), "volume up while playing");
        s.set_volume(0.0, &set, 2_002);
        assert!(set.audible(5_000), "only the engine turns it off");
        s.engine(false, &set, 5_000);
        assert!(!set.audible(5_000 + TAIL_MS));
        // After the end an unmute does not turn it on.
        s.stop_wanting();
        s.set_volume(0.5, &set, 5_500);
        assert!(!set.audible(5_500 + TAIL_MS), "volume up while paused");
        s.play(&set, 6_000);
        assert!(set.audible(6_000));
        s.engine(false, &set, 6_000);
        s.ended();
        s.set_muted(true, &set, 7_000);
        s.set_muted(false, &set, 7_000);
        assert!(!set.audible(7_000 + TAIL_MS), "unmuted after the end");
    }

    #[test]
    fn a_player_whose_video_thread_ended_never_turns_audible_again() {
        let set = AudibleSet::new();
        let s = Arc::new(PlayerSound::new(opts(false, 1.0)));
        s.play(&set, 0);
        assert!(set.audible(0));
        // The video thread ends (device lost, a contained panic): its guard runs.
        drop(SoundOff(Arc::clone(&s)));
        assert!(!s.slot.load(Ordering::SeqCst));
        assert!(s.dead.load(Ordering::SeqCst));
        // The handle lives on and the app keeps using it: open, play, unmute, volume.
        let set = AudibleSet::new();
        s.retire(&set, 1_000);
        s.stop_wanting();
        s.play(&set, 2_000);
        s.set_muted(true, &set, 2_001);
        s.set_muted(false, &set, 2_002);
        s.set_volume(0.0, &set, 2_003);
        s.set_volume(1.0, &set, 2_004);
        assert_eq!(
            set.on.load(Ordering::SeqCst),
            0,
            "nothing left to turn it off"
        );
        assert!(
            !set.audible(2_004 + TAIL_MS),
            "false once the tail has passed"
        );
        assert!(!set.audible(1_000_000));
    }

    #[test]
    fn an_arm_that_races_the_video_threads_end_undoes_itself() {
        // The interleaving where `retire` runs whole between `arm`'s check and its
        // turn: the slot is turned on after the last off, and only the re-check of
        // `dead` undoes it.
        let set = AudibleSet::new();
        let s = PlayerSound::new(opts(false, 1.0));
        s.retire(&set, 10);
        s.turn_on(&set, 20);
        assert_eq!(set.on.load(Ordering::SeqCst), 0);
        assert!(!s.slot.load(Ordering::SeqCst));
        assert!(!set.audible(20 + TAIL_MS));
        // And many real races: the count never stays up.
        for _ in 0..200 {
            let set = Arc::new(AudibleSet::new());
            let s = Arc::new(PlayerSound::new(opts(false, 1.0)));
            let (set2, s2) = (Arc::clone(&set), Arc::clone(&s));
            let t = std::thread::spawn(move || s2.retire(&set2, 5));
            for i in 0..50 {
                s.play(&set, i);
                s.set_muted(false, &set, i);
            }
            t.join().unwrap();
            s.play(&set, 100);
            assert_eq!(set.on.load(Ordering::SeqCst), 0, "left on after the end");
            assert!(!set.audible(100 + TAIL_MS));
        }
    }

    #[test]
    fn the_engine_is_audible_only_when_playing_unmuted_above_zero() {
        assert!(engine_audible(true, false, false, 1.0));
        assert!(engine_audible(true, false, false, 0.01));
        assert!(!engine_audible(false, false, false, 1.0), "paused");
        assert!(!engine_audible(true, true, false, 1.0), "ended");
        assert!(!engine_audible(true, false, true, 1.0), "muted");
        assert!(!engine_audible(true, false, false, 0.0), "volume 0");
    }

    #[test]
    fn a_forced_flag_wins_and_is_given_back() {
        force_audible_for_test(Some(true));
        assert!(audible());
        force_audible_for_test(Some(false));
        assert!(!audible());
        force_audible_for_test(None);
        // No player runs in the unit tests.
        assert!(!audible());
    }

    #[test]
    fn the_first_request_is_issued_at_once() {
        let mut s = Seeker::default();
        assert!(!s.busy());
        assert_eq!(s.request(Request::Seek(10)), Some(Request::Seek(10)));
    }

    #[test]
    fn seeks_in_flight_coalesce_to_the_latest() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        assert_eq!(s.request(Request::Seek(1)), Some(Request::Seek(1)));
        s.started(Op::Seek, t0);
        assert!(s.busy());
        for t in 2..30 {
            assert_eq!(s.request(Request::Seek(t)), None);
        }
        s.engine_done(Op::Seek, t0 + ms(40));
        s.frame();
        // The first finishes and hands over only the newest target.
        assert_eq!(s.poll(t0 + ms(41)), Settled::Next(Request::Seek(29)));
        s.started(Op::Seek, t0 + ms(41));
        assert_eq!(s.poll(t0 + ms(42)), Settled::No);
        s.engine_done(Op::Seek, t0 + ms(90));
        s.frame();
        assert_eq!(s.poll(t0 + ms(91)), Settled::Final);
        assert!(!s.busy());
        assert_eq!(s.poll(t0 + ms(92)), Settled::No);
    }

    #[test]
    fn queued_steps_add_up_and_a_seek_replaces_them() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Seek(5));
        s.started(Op::Seek, t0);
        assert_eq!(s.request(Request::Step(1)), None);
        assert_eq!(s.request(Request::Step(1)), None);
        assert_eq!(s.request(Request::Step(-3)), None);
        assert_eq!(s.pending, Some(Request::Step(-1)));
        assert_eq!(s.request(Request::Seek(7)), None);
        assert_eq!(s.pending, Some(Request::Seek(7)));
    }

    #[test]
    fn a_seek_needs_its_frame_or_150_ms_after_seeked() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Seek(5));
        s.started(Op::Seek, t0);
        // A frame alone is not enough: SEEKED has not arrived.
        s.frame();
        assert_eq!(s.poll(t0 + ms(10)), Settled::No);
        s.engine_done(Op::Seek, t0 + ms(60));
        assert_eq!(s.poll(t0 + ms(61)), Settled::Final);

        // Same frame as before: no new frame comes, so it settles 150 ms after SEEKED.
        let mut s = Seeker::default();
        s.request(Request::Seek(5));
        s.started(Op::Seek, t0);
        s.engine_done(Op::Seek, t0 + ms(50));
        assert_eq!(s.poll(t0 + ms(199)), Settled::No);
        assert_eq!(s.poll(t0 + ms(200)), Settled::Final);
    }

    #[test]
    fn a_step_settles_on_its_frame() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Step(1));
        s.started(Op::Step, t0);
        assert_eq!(s.poll(t0 + ms(5)), Settled::No);
        s.frame();
        assert_eq!(s.poll(t0 + ms(6)), Settled::Final);
    }

    #[test]
    fn a_stuck_seek_or_step_is_given_up() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Seek(5));
        s.started(Op::Seek, t0);
        assert_eq!(s.poll(t0 + SEEK_GIVE_UP - ms(1)), Settled::No);
        assert_eq!(s.poll(t0 + SEEK_GIVE_UP), Settled::Final);

        let mut s = Seeker::default();
        s.request(Request::Step(1));
        s.started(Op::Step, t0);
        assert_eq!(s.poll(t0 + STEP_GIVE_UP), Settled::Final);
    }

    #[test]
    fn a_completion_for_another_op_is_ignored() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Step(1));
        s.started(Op::Step, t0);
        s.engine_done(Op::Seek, t0 + ms(1));
        assert_eq!(s.poll(t0 + ms(400)), Settled::No);
    }

    #[test]
    fn reset_forgets_the_queue() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Seek(5));
        s.started(Op::Seek, t0);
        s.request(Request::Seek(6));
        s.reset();
        assert!(!s.busy());
        assert_eq!(s.poll(t0 + ms(10)), Settled::No);
        assert_eq!(s.request(Request::Seek(8)), Some(Request::Seek(8)));
    }

    #[test]
    fn time_events_are_capped_at_30_a_second() {
        let t0 = Instant::now();
        let mut g = TimeGate::default();
        assert!(g.due(t0));
        assert!(!g.due(t0 + ms(20)));
        assert!(g.due(t0 + ms(34)));
        let sent: usize = (0..1000)
            .map(|i| g.due(t0 + ms(100) + ms(i)) as usize)
            .sum();
        assert!(sent <= 30, "{sent} events in one second");
        g.sent(t0 + ms(2000));
        assert!(!g.due(t0 + ms(2010)));
    }

    #[test]
    fn frames_are_floor_of_time_times_fps() {
        assert_eq!(frame_at(0, FPS60), 0);
        // 1/60 s rounds to 166_667 ticks, and truncates to 166_666.
        assert_eq!(frame_at(166_667, FPS60), 1);
        assert_eq!(frame_at(166_666, FPS60), 1);
        assert_eq!(frame_at(166_000, FPS60), 0);
        assert_eq!(frame_at(10_000_000, FPS60), 60);
        assert_eq!(frame_at(9_999_999, FPS60), 60);
        assert_eq!(frame_at(9_990_000, FPS60), 59);
        // 59.94 fps
        assert_eq!(frame_at(10_010_000, 59_940), 60);
        assert_eq!(frame_at(-5, FPS60), 0);
        assert_eq!(frame_at(1_000, 0), 0);
    }

    #[test]
    fn frame_middles_land_inside_their_frame() {
        assert_eq!(frame_middle(0, FPS60), 83_333);
        for f in [0, 1, 59, 300, 599] {
            assert_eq!(frame_at(frame_middle(f, FPS60), FPS60), f);
            assert_eq!(frame_at(frame_middle(f, 59_940), 59_940), f);
        }
    }

    #[test]
    fn steps_move_whole_frames_and_stay_in_the_clip() {
        let at = |f: i64| frame_middle(f, FPS60);
        assert_eq!(step_target(at(300), -1, FPS60, 600), at(299));
        assert_eq!(step_target(at(300), 5, FPS60, 600), at(305));
        // From a frame start too (GetCurrentTime after a frame step).
        assert_eq!(step_target(5 * 10_000_000, -1, FPS60, 600), at(299));
        assert_eq!(step_target(at(0), -1, FPS60, 600), at(0));
        assert_eq!(step_target(at(598), 4, FPS60, 600), at(599));
        assert_eq!(step_target(at(598), 4, FPS60, 0), at(602));
    }

    #[test]
    fn a_seek_under_a_frame_away_hops_first() {
        let at = |f: i64| frame_middle(f, FPS60);
        let ft = 166_666;
        let end = 600 * 166_667;
        // Middles one frame apart: a frame away, straight there.
        assert_eq!(hop_before(at(299), at(300), FPS60, end), None);
        assert_eq!(hop_before(at(301), at(300), FPS60, end), None);
        // The same frame: nothing to hop over.
        assert_eq!(hop_before(50_033_333, at(300), FPS60, end), None);
        // A click 0.7 frames back into the previous frame, or 0.9 forward into the
        // next: two frames past the target, away from the position.
        let pos = 50_033_333; // frame 300 + 0.2
        let back = 49_916_667; // frame 299 + 0.5
        assert_eq!(hop_before(back, pos, FPS60, end), Some(back - 2 * ft));
        let fwd = 50_183_333; // frame 301 + 0.1
        assert_eq!(hop_before(fwd, pos, FPS60, end), Some(fwd - 2 * ft));
        // GetCurrentTime after FrameStep reads the new frame's start a little low.
        assert!(hop_before(at(300), 50_166_500, FPS60, end).is_some());
        // Both moves are at least a frame long.
        for (t, p) in [(back, pos), (fwd, pos), (at(300), 50_166_500)] {
            let h = hop_before(t, p, FPS60, end).unwrap();
            assert!((h - p).abs() >= ft && (t - h).abs() >= ft, "{t} {p} {h}");
        }
        // Near the start the hop goes ahead; near the end it stays behind.
        assert_eq!(
            hop_before(at(0), at(1) - 60_000, FPS60, end),
            Some(at(0) + 2 * ft)
        );
        assert_eq!(
            hop_before(at(599), at(598) + 40_000, FPS60, end),
            Some(at(599) - 2 * ft)
        );
        // A two-frame clip has nowhere to go; an unknown rate never hops.
        assert_eq!(hop_before(at(0), at(1) - 60_000, FPS60, 2 * ft), None);
        assert_eq!(hop_before(back, pos, 0, end), None);
    }

    #[test]
    fn a_hop_is_hidden_and_its_follow_up_queued() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        assert_eq!(s.request(Request::Seek(10)), Some(Request::Seek(10)));
        s.started(Op::Seek, t0);
        s.hide();
        s.then(Request::Seek(20));
        assert!(s.hidden());
        s.engine_done(Op::Seek, t0);
        s.frame();
        assert_eq!(s.poll(t0), Settled::Next(Request::Seek(20)));
        s.started(Op::Seek, t0);
        assert!(!s.hidden());
        // A step during a hop counts from the hop's target, not from the hop: a click a
        // fraction into a neighbour and then Shift+Left twice lands one frame before
        // the click each time, never two frames further. A follow-up never replaces it.
        let mut s = Seeker::default();
        s.started(Op::Seek, t0);
        s.then(Request::Seek(20));
        assert_eq!(s.request(Request::Step(-1)), None);
        assert_eq!(s.request(Request::Step(-1)), None);
        s.then(Request::Seek(30));
        s.engine_done(Op::Seek, t0);
        s.frame();
        assert_eq!(s.poll(t0), Settled::Next(Request::StepFrom(20, -2)));
        // A newer seek still replaces it.
        let mut s = Seeker::default();
        s.started(Op::Seek, t0);
        s.then(Request::Seek(20));
        s.request(Request::Step(-1));
        s.request(Request::Seek(40));
        assert_eq!(s.pending, Some(Request::Seek(40)));
    }

    #[test]
    fn a_step_after_a_queued_seek_counts_from_that_seek() {
        let t0 = Instant::now();
        let mut s = Seeker::default();
        s.request(Request::Seek(5));
        s.started(Op::Seek, t0);
        s.request(Request::Seek(7));
        s.request(Request::Step(1));
        s.request(Request::Step(1));
        assert_eq!(s.pending, Some(Request::StepFrom(7, 2)));
    }

    #[test]
    fn a_step_from_a_target_moves_whole_frames_from_it() {
        // The hop sits two frames before a click at frame 299 + 0.5; one step back from
        // the click must land on frame 298, not on 296.
        let at = |f: i64| frame_middle(f, FPS60);
        let click = 49_916_667;
        let hop = click - 2 * 166_666;
        assert_eq!(step_target(click, -1, FPS60, 600), at(298));
        assert_ne!(step_target(hop, -1, FPS60, 600), at(298));
    }

    #[test]
    fn engine_audio_streams_are_in_trak_order() {
        use StreamKind::{Audio, Other};
        // The engine lists video, then audio 1, 2, 3 in `trak` order.
        let audio = audio_in_trak_order(&[Other, Audio, Audio, Audio]);
        assert_eq!(audio, vec![1, 2, 3]);
        assert_eq!(
            only_audio(&audio, 0),
            vec![(1, true), (2, false), (3, false)]
        );
        assert_eq!(
            only_audio(&audio, 1),
            vec![(1, false), (2, true), (3, false)]
        );
        assert!(only_audio(&audio, 3).is_empty());
        assert_eq!(audio_in_trak_order(&[Other]), Vec::<u32>::new());
        assert_eq!(
            only_audio(&audio_in_trak_order(&[Audio, Other]), 0),
            vec![(0, true)]
        );
    }

    #[test]
    fn unknown_stream_kinds_mute_only_a_clip_that_can_hold_two_audio_tracks() {
        // Video and one audio stream: the only audio stream is the Mix.
        assert!(!may_hold_two_audio(Some(2), true));
        assert!(!may_hold_two_audio(Some(1), false));
        assert!(!may_hold_two_audio(Some(0), false));
        // A third stream, or two with no video, may be a device or Discord track.
        assert!(may_hold_two_audio(Some(3), true));
        assert!(may_hold_two_audio(Some(2), false));
        assert!(may_hold_two_audio(None, true));
    }

    #[test]
    fn missing_store_codecs_are_named() {
        let av1 = error_text(ERR_SRC_NOT_SUPPORTED, 0xC00D_5212, Some(*b"av01"));
        assert_eq!(
            av1,
            "Windows can't decode AV1 here. Install the AV1 Video Extension from the Microsoft Store."
        );
        let hevc = "Windows can't decode HEVC here. Install the HEVC Video Extensions from the Microsoft Store.";
        assert_eq!(error_text(ERR_SRC_NOT_SUPPORTED, 1, Some(*b"hvc1")), hevc);
        assert_eq!(error_text(ERR_SRC_NOT_SUPPORTED, 1, Some(*b"hev1")), hevc);
    }

    #[test]
    fn other_errors_carry_the_hresult() {
        assert_eq!(
            error_text(ERR_SRC_NOT_SUPPORTED, 0xC00D_36C4, Some(*b"avc1")),
            "This clip can't be played: 0xC00D36C4."
        );
        assert_eq!(
            error_text(ERR_SRC_NOT_SUPPORTED, 0xC00D_36C4, None),
            "This clip can't be played: 0xC00D36C4."
        );
        // A decode error on an AV1 clip is not a missing extension.
        assert_eq!(
            error_text(3, 0x8000_4005, Some(*b"av01")),
            "This clip can't be played: 0x80004005."
        );
        // No HRESULT: the engine's error code instead.
        assert_eq!(
            error_text(3, 0, None),
            "This clip can't be played: media engine error 3."
        );
    }
}
