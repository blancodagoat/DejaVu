//! System-audio capture that can leave one app out of the mix, or keep only one in.
//! Port of `AudioLoopback.cs`.
//!
//! With a pid it activates Windows' process-loopback virtual device (Win10 2004+):
//! exclude mode drops that app's tree (Discord and its voice children, typically),
//! include mode captures nothing but it (the captured game, keeping virtual-mixer mic
//! re-renders out). With pid 0 it captures the default render endpoint whole. PCM is
//! encoded to AAC on the fly through a Media Foundation sink writer, one file per
//! buffer segment; silence is synthesized whenever the system renders nothing,
//! because loopback delivers no packets then and the AAC timeline must stay
//! continuous. The default microphone, when opted in, is mixed into that same stream,
//! and so is every extra output device ticked in settings (1.5, #11), each through its
//! own drift corrector because each device runs on its own clock.
//!
//! Stage 4 records several tracks in that one file, one AAC stream per track of an
//! `AudioPlan` (`Mix` first, then `Game`, `Microphone`, `Discord`): the mix is the
//! stream above; the game track is a tee of the system frames (app-only window mode)
//! or its own include-mode capture, the microphone track a tee of the mic samples the
//! mix consumed, and the Discord track its own include-mode capture. Discord is never
//! mixed into track 1. Every track is paced against the mix, and a side capture's
//! packets are placed on the mix's timeline by their capture time, so they stay aligned.
//!
//! DejaVu's own player never reaches a clip (Task 17'): while `player::audible` holds,
//! every capture that can hear it records silence for the packets it reads then (track
//! 1's system part off the sum and off an include of another app, every extra device,
//! every device track and every routed device an Own track records whole). Include
//! captures and the sum's members never take DejaVu in, so they are left as they are,
//! and track 1 holds the Game track's frames for that time (`GameFill`), so the game's
//! sound stays in the clip.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dejavu_core::audio_devices::{self as ad, MainHears, OutputDevice, SessionSeen};
use dejavu_core::audio_math::{
    self as am, AUDCLNT_BUFFERFLAGS_SILENT, BITS_PER_SAMPLE, BLOCK_ALIGN, BYTES_PER_SEC, CHANNELS,
    JITTER_FRAMES, MicRing, PaceAction, RATE, TrackClock,
};
use dejavu_core::audio_route::{self, SessionRow, TrackOne};
use dejavu_core::drift_mixer::DriftMixer;
use dejavu_core::tracks::{self, RouteKind, Track, TrackKind, TrackSet};
use dejavu_core::{log, naming};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{E_POINTER, ERROR_TIMEOUT, HMODULE};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AudioSessionStateActive, DEVICE_STATE_ACTIVE, EDataFlow,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl2, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator,
    WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMFSinkWriter, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateSinkWriterFromURL,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl, STGM_READ,
};
use windows::Win32::System::LibraryLoader::GetProcAddress;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{
    Error, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, Ref, Result, implement, s, w,
};

use crate::com::{self, MtaSend, spawn_mta};
use crate::mf::{self, hr_text};
use crate::sessions::{AppsSnapshot, SnapshotReader};

/// Activation wait for the process-loopback virtual device.
const ACTIVATION_WAIT: Duration = Duration::from_secs(5);
/// How long `Drop` waits for the pump before abandoning the segment.
const PUMP_JOIN: Duration = Duration::from_secs(2);
/// Shared-mode buffer: 200 ms in 100 ns units.
const BUFFER_100NS: i64 = 2_000_000;

/// `AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR`: the packet's QPC position is not to be trusted.
const TIMESTAMP_ERROR: u32 = 0x4;
/// How often the pump checks the default output while an extra could double up, and
/// re-checks keep-out on the opened extras. Known difference from 1.5, which reacts to
/// the default-device notification at once: after a switch to a ticked device that
/// device can be mixed twice for up to this long before its extra fades out.
const DEFAULT_POLL: Duration = Duration::from_secs(1);
/// `PKEY_Device_FriendlyName`.
const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Time the whole start may use before the optional track sources (game, Discord) are
/// skipped as silence, so one wedged endpoint cannot hold a segment's audio start much
/// past the mix's own bound.
pub const TRACKS_START_BUDGET: Duration = Duration::from_secs(5);
/// A side track's held-back frames past this are dropped, oldest first (its source
/// runs ahead of the mix, or the mix stalled), and counted for the segment's log line.
const SIDE_HOLD_MAX_FRAMES: usize = RATE as usize / 2;
/// How far a side packet's capture time may stray from where the frames before it end
/// before the track is re-placed on the mix's timeline (a gap in the source, or a
/// stamp that jumped). Under this the packet just follows on, so stamp jitter never
/// cuts or pads the audio. 1.5 ms: the mix's own stamps wander by up to about 1 ms.
const SIDE_REALIGN_FRAMES: i64 = RATE as i64 * 3 / 2000;
/// How far behind the mix a side capture's frames are held before they are written,
/// so a move of the mix's stamp map (`restamp`) still finds them held. Measured on the
/// second PC with a process-loopback mix: when an app opens or closes a stream the mix
/// loses 9 to 17 ms against its stamps, then its pacing fills 1.5 to 2 ms at a time for
/// the next 100 ms or so. Every track is levelled to the mix's length at the end of the
/// segment, so the hold costs nothing in the file.
const SIDE_SETTLE_FRAMES: i64 = RATE as i64 * 60 / 1000;
/// The largest move of the mix's stamp map the side captures follow (`restamp`). The
/// measured moves are 9 to 17 ms; one past the frames held behind the mix cannot be
/// followed anyway, and a lone packet with an outlier stamp (`TIMESTAMP_ERROR` not set)
/// would otherwise push every side track off by the outlier and, with the move back
/// on the next packet, leave it silent that long. Past this the side captures are
/// not shifted and `read_side` re-places their next packets, as before `restamp`.
const SIDE_RESTAMP_MAX_FRAMES: i64 = SIDE_SETTLE_FRAMES;
/// How much later the process-loopback device stamps a frame than an endpoint loopback
/// capture stamps the same frame. Measured on the second PC (default output through
/// SteelSeries Sonar, a 660 Hz onset seen by both captures at once): 37.4, 38.4 and
/// 39.3 ms; two process-loopback captures agree within a few ms. A side track and a mix
/// of different kinds are offset by it, so their onsets line up in the file. Known gap
/// (stage 4 spikes, A7): that was measured at a stream start; inside a running stream
/// the lag measures 24 to 38 ms, so against an endpoint mix the track can be up to
/// 14 ms early.
const VAD_STAMP_LAG_FRAMES: i64 = RATE as i64 * 38 / 1000;
/// The lag a sum member is written at on track 1 until its own is measured (owner
/// decision 2026-11-12: sound is never dropped to keep the 3 ms bar; the bar applies
/// once a member is measured). The measured default, not the stamp rule: include
/// captures run 21.6 to 33.7 ms behind the endpoint capture inside a running stream
/// (spike S1 second pass, 280 onsets) and 21.9 to 32.7 ms (second PC, 2026-11-12, 140
/// member lags of 30 clean runs), so the middle, 27.65 ms, is at most about 6 ms off
/// (5.7 ms here, median 2.5 ms). `VAD_STAMP_LAG_FRAMES` (38 ms) is 5.3 to 16.1 ms off
/// the same lags. A measurement that lands within `GUARD_HOLD` replaces it before the
/// sound it was measured on is written.
const SUM_PROVISIONAL_LAG_FRAMES: i64 = RATE as i64 * 2765 / 100_000;
/// How long track 1's system and extra-device part is held in memory before the mic is
/// mixed in and it is written, while the mix guard runs: longer than one guard check
/// (`DEFAULT_POLL`) plus a process snapshot, so the second before a check can never
/// reach the file.
pub const GUARD_HOLD: Duration = Duration::from_millis(1500);
const GUARD_HOLD_FRAMES: i64 = RATE as i64 * GUARD_HOLD.as_millis() as i64 / 1000;
/// Seconds past a clear check that follows a held one during which frames stay
/// closed: an app that just exited may still have had its last packet in the engine.
const HELD_TAIL: f64 = 0.1;
/// How long `Drop` waits for the guard thread to see its stop.
const GUARD_JOIN: Duration = Duration::from_millis(200);

/// The code carried by the activation-timeout error, so its text is reported alone.
const TIMEOUT_HR: HRESULT = ERROR_TIMEOUT.to_hresult();

/// An error's text for the log: the bare message for our own timeout (as 1.4's
/// `TimeoutException`), `0xHHHHHHHH message` for everything else.
fn error_text(e: Error) -> String {
    if e.code() == TIMEOUT_HR {
        e.message()
    } else {
        hr_text(e)
    }
}

/// Extra output devices for one capture (1.5, #11).
#[derive(Debug, Clone, Default)]
pub struct Extras {
    /// Endpoint IDs ticked in settings (`extraAudioDevices`).
    pub devices: Vec<String>,
    /// Exe names kept out of clips (`audioExclude`): a ticked device where one of them
    /// has an audio session is not captured whole, since that would carry it in.
    pub keep_out: Vec<String>,
}

/// What one segment's audio file records: the tracks, in stream order, and the sources
/// behind them.
#[derive(Debug, Clone, Default)]
pub struct AudioPlan {
    /// Stream `k` of the file is track `k` (`trak` order). `Mix` is always first.
    pub tracks: TrackSet,
    /// The mix's process-loopback pid (0: the default device whole).
    pub mix_pid: u32,
    /// The mix is `mix_pid`'s tree alone ("captured app audio only") instead of
    /// everything but it.
    pub mix_include: bool,
    /// The game track's pid. Equal to `mix_pid` on the include route, the game track is
    /// a tee of the mix's system frames (no second capture); 0 records silence.
    pub game_pid: u32,
    /// The Discord track's pid (0: silence). Only ever captured for that track.
    pub discord_pid: u32,
    pub system: bool,
    pub mic: bool,
    pub extras: Extras,
    /// The Discord clients the mix guard watches for. Not empty on a route that can
    /// hear a Discord started after the segment began (everything but one excluded
    /// tree, or the default device whole): the guard then checks once a second and
    /// track 1's system part is held `GUARD_HOLD` before it is written. Empty: no
    /// guard, track 1 is written as it is captured (the stage 1 and A3 behavior).
    pub discord_names: Vec<String>,
    /// Track 1's route as `audio_route::plan_track_one` picked it (stage 4b). `None`: the
    /// fields above decide, as before (the buffer's plan until P9 rewrites it). With a
    /// route the guard checks every app kept out (`live.k_keys`, read per check) and
    /// `mix_pid`, `mix_include` and `discord_names` are not read.
    pub route: Option<TrackOne>,
    /// The route's log line (`RoutePlan::label`); empty: one is made here.
    pub route_label: String,
    /// `RoutePlan::lost_roots`: apps whose tree holds an app kept out, so their own
    /// process is not a sum member and only their clean children are recorded. Each is
    /// logged once a session when the segment starts.
    pub lost_roots: Vec<String>,
    /// The buffer's live channel; a plan built without one gets its own.
    pub live: Arc<LiveApps>,
    /// Stage 4b, read only with a planned `route`: each Own app track and the Discord
    /// track, with the include roots `audio_route::own_capture_roots` left for it (one
    /// capture per root, summed) and the keys whose entry in `live.muted` silences it.
    /// Two Discord clients set to Own share the one `Discord` entry.
    pub apps: Vec<(Track, Vec<u32>, Vec<String>)>,
    /// The Game track's include roots on a planned route (`game_pid` without one).
    pub game_roots: Vec<u32>,
    /// The captured game's key: the Game track is silent while it is in `live.muted`.
    pub game_key: Option<String>,
    /// Titles of apps that wanted a track and got no slot (`SlotPlan::no_slot`): they
    /// are in track 1 this segment, logged once each a session.
    pub no_slot: Vec<String>,
    /// Task 16': each planned `Device` track and the endpoint id it records whole.
    /// A Device track with no entry here holds silence.
    pub devices: Vec<(Track, String)>,
}

impl AudioPlan {
    /// The stage 1 and A3 plan: one `Mix` track.
    pub fn mix_only(pid: u32, include: bool, system: bool, mic: bool, extras: &Extras) -> Self {
        let mut tracks = TrackSet::default();
        tracks.insert(Track::mix());
        AudioPlan {
            tracks,
            mix_pid: pid,
            mix_include: include,
            game_pid: 0,
            discord_pid: 0,
            system,
            mic,
            extras: extras.clone(),
            discord_names: Vec::new(),
            route: None,
            route_label: String::new(),
            lost_roots: Vec::new(),
            live: Arc::default(),
            apps: Vec::new(),
            game_roots: Vec::new(),
            game_key: None,
            no_slot: Vec::new(),
            devices: Vec::new(),
        }
    }
}

/// D-P1 (spike S0): the default MF player plays the last audio track, so a file with
/// more than one track carries a copy of the Mix last (`Track::mix_copy`, `tkhd` flags
/// 2 from the remux patch). The planner passes it to `tracks::plan_tracks`; the writer
/// feeds a planned copy the frames of stream 0.
pub const MIX_COPY_LAST: bool = true;

/// Frames after the newest captured mix frame that a side mute also closes: a member's
/// frames for this moment reach the pump later than the mix's do.
const SIDE_MUTE_TAIL_FRAMES: i64 = (RATE as f64 * HELD_TAIL) as i64;

/// The live mute of an Own, Game or Discord track (`LiveApps::muted`, or the guard's
/// `side_track_hit`). Those tracks are written `GUARD_HOLD` behind the mix, so a mute
/// silences everything written while it holds, and every frame captured while it held
/// stays silent when it is written after the mute ended. Pump thread only.
#[derive(Debug, Default)]
struct SideMute {
    /// Track positions before this are silent whatever the mute says later.
    closed_to: i64,
    /// The mute holds at the last tick.
    now: bool,
}

impl SideMute {
    /// One tick: `muted` is whether the mute holds now, `captured_to` the mix position
    /// of the newest frame captured.
    fn tick(&mut self, muted: bool, captured_to: i64) {
        self.now = muted;
        if muted {
            self.close(captured_to);
        }
    }

    /// Closes everything captured up to mix position `captured_to` without holding the
    /// mute: a member found taking in a kept-out app is left out from now on, and what
    /// it captured since the last clear check is still in the hold.
    fn close(&mut self, captured_to: i64) {
        self.closed_to = self.closed_to.max(captured_to + SIDE_MUTE_TAIL_FRAMES);
    }

    /// Silences the frames of `out` (interleaved stereo from track position `from`) that
    /// the mute closes: all of them while it holds, else those before `closed_to`.
    fn apply(&self, from: i64, out: &mut [i16]) {
        let n = (out.len() / CHANNELS as usize) as i64;
        let shut = if self.now {
            n
        } else {
            (self.closed_to - from).clamp(0, n)
        };
        out[..shut as usize * CHANNELS as usize].fill(0);
    }
}

/// Whether each capture of `roots` takes in a kept-out process right now
/// (`audio_math::side_track_hit`). A process list that cannot be read is a hit for
/// every track (fail closed). A track with no roots captures nothing.
fn side_hits(
    rows: Option<&[(u32, u32, String)]>,
    k_keys: &[String],
    roots: &[Vec<u32>],
) -> Vec<bool> {
    roots
        .iter()
        .map(|r| {
            !r.is_empty()
                && match rows {
                    None => true,
                    Some(rows) => am::side_track_hit(rows, k_keys, r),
                }
        })
        .collect()
}

/// Whether an Own track's captures are placed by a lag measured against track 1's
/// system capture (`reference`: it captures anything), as sum members are (D-P2, the
/// owner's 3 ms bar). Only a track whose app is in that capture can be measured: an
/// Own app or the game on every planned route but the app-only window, and the Discord
/// track only on the sum, whose reference is the default device whole. The others keep
/// the stamp-kind rule (`fixed_member_lag`).
fn own_calibrates(kind: TrackKind, route: Option<&TrackOne>, reference: bool) -> bool {
    let Some(route) = route else {
        return false;
    };
    reference
        && match kind {
            TrackKind::App | TrackKind::Game => !matches!(route, TrackOne::AppOnly { .. }),
            TrackKind::Discord => matches!(route, TrackOne::Sum { .. }),
            _ => false,
        }
}

/// The lag (frames) a capture that is not measured is placed by: a process-loopback
/// capture's stamps run `VAD_STAMP_LAG_FRAMES` late, so only a difference in kind from
/// the mix moves it (the Task 13 rule of `open_side`).
fn fixed_member_lag(vad: bool, mix_vad: bool) -> f64 {
    (VAD_STAMP_LAG_FRAMES * (vad as i64 - mix_vad as i64)) as f64
}

/// The lag (frames) a side track's capture is written at until its own is measured
/// (owner decision 2026-11-12: sound is never dropped to keep the 3 ms bar). A capture
/// that is measured (`calibrate`) starts at the measured default between the two
/// kinds, `SUM_PROVISIONAL_LAG_FRAMES` either way: a device track's endpoint capture
/// measured 26.1 to 31.1 ms ahead of a process-loopback track 1 on the second PC
/// (2026-11-12), where the stamp rule's 38 ms left a tone that opens its stream 7 to 14
/// ms off. One that is never measured keeps the stamp rule (`fixed_member_lag`).
fn unmeasured_member_lag(calibrate: bool, vad: bool, mix_vad: bool) -> f64 {
    if calibrate {
        (SUM_PROVISIONAL_LAG_FRAMES * (vad as i64 - mix_vad as i64)) as f64
    } else {
        fixed_member_lag(vad, mix_vad)
    }
}

/// A side track's assembler: member `i` is written at `lags[i]` (frames, from
/// `unmeasured_member_lag`) wherever it has no measured lag, every stretch of it, so
/// no sound is dropped while one is unmeasured (owner answer A, 2026-11-12).
fn side_assembler(lags: &[f64]) -> am::SumAssembler {
    let mut asm = am::SumAssembler::new(lags.len());
    for (i, &frames) in lags.iter().enumerate() {
        asm.set_member_provisional(i, frames);
    }
    asm
}

/// Titles already logged as having no slot this session.
static NO_SLOT_REPORTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Logs once a session that an app got no track of its own; true when logged now.
fn report_no_slot(title: &str) -> bool {
    let mut r = com::lock(&NO_SLOT_REPORTED);
    if r.iter().any(|t| t == title) {
        return false;
    }
    r.push(title.to_string());
    drop(r);
    log::write(&format!(
        "audio: {title} has no free track this segment; it is in track 1"
    ));
    true
}

/// Where one track after the Mix comes from, as the plan says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SideWant {
    /// A tee of the mix's frames (the game as the captured window, the microphone).
    Tee,
    /// The Mix copy: stream 0's frames as written.
    MixCopy,
    /// The pre-4b single capture of this pid (no planned route).
    Legacy(u32),
    /// One include capture per root, summed; silent while a key is muted.
    Own(Vec<u32>, Vec<String>),
    /// An output device recorded whole, by endpoint id (Task 16').
    Device(String),
    /// Nothing to record.
    Silent,
}

/// The source the plan gives track `t`. `game_tee`: the game is the captured window,
/// whose frames are track 1's own. With a planned route the Game track takes
/// `game_roots` and every other app track its `apps` entry; without one the legacy
/// pids decide and app tracks are silent.
fn side_want(plan: &AudioPlan, t: &Track, game_tee: bool) -> SideWant {
    let planned = plan.route.is_some();
    let entry = || {
        plan.apps
            .iter()
            .find(|(a, _, _)| a.kind == t.kind && a.title == t.title)
    };
    match t.kind {
        TrackKind::MixCopy => SideWant::MixCopy,
        TrackKind::Mic => SideWant::Tee,
        TrackKind::Game if game_tee => SideWant::Tee,
        TrackKind::Game if planned => SideWant::Own(
            plan.game_roots.clone(),
            plan.game_key.iter().cloned().collect(),
        ),
        TrackKind::Game => SideWant::Legacy(plan.game_pid),
        TrackKind::Discord if !planned => SideWant::Legacy(plan.discord_pid),
        TrackKind::Discord | TrackKind::App if planned => match entry() {
            Some((_, roots, keys)) => SideWant::Own(roots.clone(), keys.clone()),
            None => SideWant::Silent,
        },
        TrackKind::Device => match plan.devices.iter().find(|(d, _)| d == t) {
            Some((_, id)) => SideWant::Device(id.clone()),
            None => SideWant::Silent,
        },
        _ => SideWant::Silent,
    }
}

/// Capture activations per `TrackKind`, process-wide, for the tests: the mix's system
/// capture counts as `Mix`, the microphone (opened for the mix, whether or not a `Mic`
/// track tees it) as `Mic`, the game and Discord captures as theirs. Tees and silence
/// are not activations.
static ACTIVATIONS: [AtomicU32; TrackKind::COUNT] = [const { AtomicU32::new(0) }; TrackKind::COUNT];

#[doc(hidden)]
pub fn activations(kind: TrackKind) -> u32 {
    ACTIVATIONS[kind as usize].load(Ordering::SeqCst)
}

fn count_activation(kind: TrackKind) {
    ACTIVATIONS[kind as usize].fetch_add(1, Ordering::SeqCst);
}

/// Timed-out process-loopback activations the process may leave outstanding (each
/// leaks its params and handler, since the service may still read them). At the cap no
/// new activation starts: the source records silence and track 1 fails closed, logged
/// once (design 2.13).
pub const MAX_LEAKED_ACTIVATIONS: u32 = 8;

/// Activations that timed out and were leaked, process-wide.
static LEAKED_ACTIVATIONS: AtomicU32 = AtomicU32::new(0);
static CAP_LOGGED: AtomicBool = AtomicBool::new(false);

/// Timed-out activations still outstanding in this process; logged at shutdown.
pub fn activation_leaks() -> u32 {
    LEAKED_ACTIVATIONS.load(Ordering::SeqCst)
}

/// Sets the leak counter, for the tests of the cap.
#[doc(hidden)]
pub fn set_activation_leaks_for_test(n: u32) {
    LEAKED_ACTIVATIONS.store(n, Ordering::SeqCst);
    CAP_LOGGED.store(false, Ordering::SeqCst);
}

/// The cap's refusal, checked before every process-loopback activation: `None` below
/// `MAX_LEAKED_ACTIVATIONS`, else the error the caller turns into silence. Logged once.
fn cap_refusal() -> Option<Error> {
    if activation_leaks() < MAX_LEAKED_ACTIVATIONS {
        return None;
    }
    if !CAP_LOGGED.swap(true, Ordering::SeqCst) {
        log::write(&format!(
            "audio: {MAX_LEAKED_ACTIVATIONS} activations timed out; no new app capture starts this session"
        ));
    }
    Some(Error::new(TIMEOUT_HR, CAP_TEXT))
}

/// The live channel between app toggles and the running capture (stage 4b): one per
/// buffer, a clone in every plan. Every lock inside is a leaf: each is taken alone,
/// read or written, and dropped before any other lock, snapshot, activation or callback.
#[derive(Debug, Default)]
pub struct LiveApps {
    /// `audio_route::kept_out_keys`, read by the guard on every check.
    pub k_keys: std::sync::RwLock<Vec<String>>,
    /// `audio_route::listed_on_keys`, published with `k_keys`: the keys that may play
    /// on a device recorded whole while `k_keys` holds `UNLISTED_OFF`.
    pub listed: std::sync::RwLock<Vec<String>>,
    /// The sum route's member roots, updated before a joined capture reaches the pump.
    pub members: std::sync::RwLock<Vec<u32>>,
    /// Keys whose own track writes silence.
    pub muted: std::sync::RwLock<std::collections::BTreeSet<String>>,
    /// A toggle asks the timer loop for an early rotation.
    pub rotate_wanted: AtomicBool,
    /// The running pump's join channel.
    pub join_tx: Mutex<Option<mpsc::Sender<u32>>>,
    /// The session watcher's snapshots (P9 sets it from `SessionWatcher::reader`). A
    /// planned route's capture of a routed device whole is checked against them; while
    /// it is `None` such a capture stays silent.
    pub sessions: std::sync::RwLock<Option<SnapshotReader>>,
}

/// Writes `aud_<ts>.tracks` through `aud_<ts>.tracks.part` and a rename, so a
/// multi-track `aud_` file never exists without the titles of its streams. `route` is
/// how track 1 was captured: remux moves a process-loopback segment's audio by it
/// (spike S2). `durable` flushes it to disk before the rename; a one-title sidecar
/// that only carries the route skips that, so a segment rotation on the audio worker
/// never waits on the disk: one lost or cut short by a power cut reads as no sidecar,
/// a Mix-alone segment that keeps its capture timing.
fn write_sidecar(
    aud: &Path,
    set: &TrackSet,
    route: Option<RouteKind>,
    durable: bool,
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let done = naming::tracks_sidecar(aud);
    let part = aud.with_extension(&naming::TRACKS_PART_SUFFIX[1..]);
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&part)?;
        f.write_all(tracks::sidecar_text(set, route).as_bytes())?;
        if durable {
            f.sync_all()?;
        }
        drop(f);
        std::fs::rename(&part, &done)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })?;
    Ok(done)
}

/// Deletes a sidecar written for a start that then failed, unless disarmed.
struct SidecarGuard(Option<PathBuf>);

impl Drop for SidecarGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Optional-track messages already logged (`{title}|{message}`), so a source that stays
/// unavailable costs one log line per session, not one per segment.
static SIDE_REPORTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn report_side(title: &str, what: &str) {
    let key = format!("{title}|{what}");
    let mut r = com::lock(&SIDE_REPORTED);
    if !r.contains(&key) {
        r.push(key);
        drop(r);
        log::write(&format!("{title} track {what}"));
    }
}

fn forget_side(title: &str) {
    let prefix = format!("{title}|");
    com::lock(&SIDE_REPORTED).retain(|k| !k.starts_with(&prefix));
}

/// Opens an include-mode capture of `pid` for one optional track, with the routed-device
/// rule (an app routed to its own endpoint is recorded from there). Any failure is
/// logged once and the track records silence; it never costs the mix. `mix_vad`: the
/// mix is a process-loopback capture (its stamps run `VAD_STAMP_LAG_FRAMES` late).
///
/// A game routed to its own endpoint is recorded from the whole endpoint, so an
/// excluded app (`keep_out`, Discord at least) playing there would land in the Game
/// track whatever `discordTrack` says. That endpoint is checked as the extras are: an
/// excluded app there, or sessions that cannot be read, keeps the track silent (fail
/// closed), and the returned guard re-checks it every second. Also returns the id of
/// that endpoint (`None` for a process-loopback capture), so a device track never
/// records it again.
fn open_side(
    track: &Track,
    pid: u32,
    system: bool,
    began: Instant,
    mix_vad: bool,
    keep_out: &[String],
    sessions: SnapshotReader,
) -> (Source, String, Option<String>) {
    let title = track.title.as_str();
    let keep_out = if keep_out.is_empty() {
        dejavu_core::config::discord_names()
    } else {
        keep_out.to_vec()
    };
    let feed = Feed::Direct(sessions);
    match open_capture(track, pid, system, began, &keep_out, &[pid], &feed) {
        Ok(OpenedCapture {
            client,
            capture,
            vad,
            guard,
            device,
        }) => {
            forget_side(title);
            (
                Source::Capture(Box::new(SideCapture {
                    client,
                    capture,
                    pending: VecDeque::new(),
                    start: 0,
                    anchored: false,
                    lag: VAD_STAMP_LAG_FRAMES * (vad as i64 - mix_vad as i64),
                    dropped: 0,
                    guard,
                })),
                format!("{title} (pid {pid})"),
                device,
            )
        }
        Err(why) => (Source::Silence, why.label(title), None),
    }
}

/// One include capture of a side track's process, opened and not yet started.
struct OpenedCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// A process-loopback capture (its stamps run `VAD_STAMP_LAG_FRAMES` late); false
    /// for a routed device recorded whole.
    vad: bool,
    /// The keep-out re-check of a routed device recorded whole.
    guard: Option<SideGuard>,
    /// The endpoint a routed capture records whole; `None` for process loopback.
    device: Option<String>,
}

/// Why `open_capture` opened nothing; each is logged once a session by `label`.
enum OpenFail {
    /// No system audio, or no process to capture.
    Silent,
    Skipped,
    KeptOut,
    /// A routed device recorded whole with no session watcher to check it against.
    Unwatched,
    Failed(Error),
}

impl OpenFail {
    /// Logs the reason (once a session) and gives the track's label for the route line.
    fn label(self, title: &str) -> String {
        match self {
            OpenFail::Silent => title.to_string(),
            OpenFail::Skipped => {
                report_side(title, "skipped: audio start took too long");
                format!("{title} (skipped)")
            }
            OpenFail::KeptOut => {
                report_side(title, "kept out: an excluded app plays on its device");
                format!("{title} (kept out)")
            }
            OpenFail::Unwatched => {
                report_side(
                    title,
                    "silent: it plays on its own device, and no session list watches that device",
                );
                format!("{title} (unwatched)")
            }
            OpenFail::Failed(e) => {
                report_side(title, &format!("unavailable: {}", error_text(e)));
                format!("{title} (unavailable)")
            }
        }
    }
}

/// Where a `SideGuard` reads the sessions of the device it watches. Always a session
/// watcher's snapshot, so a check never calls `GetSessionEnumerator` (each call keeps
/// about 4 KB that is never freed).
#[derive(Clone)]
enum Feed {
    /// The legacy Game track only: the keep-out names are fixed for the segment.
    Direct(SnapshotReader),
    /// A planned route, read from `LiveApps::sessions`. The keep-out follows
    /// `LiveApps::k_keys` at each check. No reader: the routed device cannot be
    /// watched and the capture does not open (fail closed).
    Watched(Option<SnapshotReader>, Arc<LiveApps>),
}

/// A watched snapshot older than this says nothing about the device now: the watcher
/// publishes every `REFRESH_EVERY` (500 ms), so this is a stopped or wedged watcher.
const WATCH_STALE: Duration = Duration::from_secs(3);

/// How long a capture's start waits for a watcher's first snapshot (a capture started
/// right after its watcher). Only the audio-start thread waits, and only until that
/// first snapshot exists.
const FIRST_SNAPSHOT_WAIT: Duration = Duration::from_millis(500);

/// The session watcher of captures started with no buffer behind them (the tests and
/// the probe): one per process, started at its first use and never stopped. The app
/// never starts it: its buffer sets `LiveApps::sessions`.
static OWN_WATCHER: OnceLock<Mutex<crate::sessions::SessionWatcher>> = OnceLock::new();

/// Where a capture reads the audio sessions: the buffer's watcher, else the process's
/// own. Every session read of a capture goes through one of these snapshots.
fn session_reader(live: &LiveApps) -> SnapshotReader {
    if let Some(r) = read(&live.sessions).clone() {
        return r;
    }
    let own = OWN_WATCHER.get_or_init(|| Mutex::new(crate::sessions::SessionWatcher::start()));
    com::lock(own).reader()
}

/// The reader's snapshot when it says something about now; `None` (fail closed) before
/// the watcher's first one, after the watcher is gone, or older than `WATCH_STALE`.
fn fresh_snapshot(reader: &SnapshotReader) -> Option<Arc<AppsSnapshot>> {
    reader
        .snapshot()
        .filter(|s| s.taken.elapsed() <= WATCH_STALE)
}

/// The sessions on `device` in the watcher's snapshot, as `(pid, playing)`. `None`
/// (fail closed): no snapshot, one older than `WATCH_STALE`, or a device whose session
/// list the watcher does not hold whole (`AppsSnapshot::watched`).
fn watched_table(snap: Option<&AppsSnapshot>, device: &str) -> Option<Vec<(u32, bool)>> {
    watched_table_within(snap, device, WATCH_STALE)
}

/// A whole-device track 1 (Task 15') trusts a snapshot at most this old. A session is
/// created before its first frame plays and the watcher rebuilds on that event within
/// `audio_route::REBUILD_EVERY`, so a check every `DEFAULT_POLL` finds it inside
/// `GUARD_HOLD`; an older snapshot means a wedged or late watcher, and the check is
/// `Blind`. Two of the watcher's `REFRESH_EVERY`, so one late publish is not a mute; it
/// is not raised further because a late watcher may also be late with a new session.
/// `WHOLE_STALE_BLIND` counts the checks it mutes.
const WHOLE_STALE: Duration = Duration::from_secs(1);

/// Whole-device guard checks that found no snapshot at most `WHOLE_STALE` old (each one
/// mutes track 1's system part until a clear check), for the gated runs to report.
static WHOLE_STALE_BLIND: AtomicU32 = AtomicU32::new(0);

/// How many whole-device guard checks were `Blind` for want of a fresh snapshot, process
/// wide (`WHOLE_STALE`).
#[doc(hidden)]
pub fn whole_stale_blind_checks() -> u32 {
    WHOLE_STALE_BLIND.load(Ordering::SeqCst)
}

/// `watched_table` for a snapshot at most `max_age` old.
fn watched_table_within(
    snap: Option<&AppsSnapshot>,
    device: &str,
    max_age: Duration,
) -> Option<Vec<(u32, bool)>> {
    watched_rows_within(snap, device, max_age)
        .map(|rows| rows.iter().map(|s| (s.pid, s.active)).collect())
}

/// The session rows on `device` in a snapshot at most `max_age` old; `None` (fail
/// closed) as `watched_table`.
fn watched_rows_within<'a>(
    snap: Option<&'a AppsSnapshot>,
    device: &str,
    max_age: Duration,
) -> Option<Vec<&'a SessionRow>> {
    let snap = snap?;
    if snap.taken.elapsed() > max_age || !snap.watched.iter().any(|w| ad::same_id(w, device)) {
        return None;
    }
    Some(
        snap.sessions
            .iter()
            .filter(|s| ad::same_id(&s.device, device))
            .collect(),
    )
}

/// Every session owner on `device` (idle ones too), from a snapshot at most
/// `WHOLE_STALE` old; `None` (fail closed) as `watched_table`.
fn device_owners(reader: &SnapshotReader, device: &str) -> Option<Vec<u32>> {
    let snap = reader.snapshot();
    watched_table_within(snap.as_deref(), device, WHOLE_STALE)
        .map(|t| t.into_iter().map(|s| s.0).collect())
}

/// Track 1 of an exclude-route segment recorded from the default device whole (Task
/// 15', `audio_math::MixRoute::DefaultEndpointWhole`).
struct WholeEndpoint {
    device: IMMDevice,
    id: String,
    /// The route line: `default device whole (Discord plays on Chat)`.
    label: String,
}

/// The last "not in track 1" line, so a steady setup logs it once, not every segment.
/// Cleared by a segment on another route, so the line is logged again when the whole
/// route comes back.
static UNHEARD_NOTE: Mutex<String> = Mutex::new(String::new());

/// Stores `note` as the last line and returns it when it differs from the one before
/// and is not empty (it is to be logged).
fn changed_note(last: &Mutex<String>, note: String) -> Option<String> {
    let mut last = com::lock(last);
    if *last == note {
        return None;
    }
    last.clone_from(&note);
    (!note.is_empty()).then_some(note)
}

/// The pure part of `whole_endpoint_for`: the devices where an app kept out of track 1
/// (`root`'s tree and every Discord client) has a session, when every one of them is
/// another device than the default, `default_id`. `None` (the exclude route stays): no
/// snapshot at most `WHOLE_STALE` old, keys that name no process, no default device,
/// or a route that is not `MixRoute::DefaultEndpointWhole`. Also returns the kept-out
/// and mixer processes.
fn whole_route_devices(
    rows: &[(u32, u32, String)],
    k_keys: &[String],
    root: u32,
    snap: Option<&AppsSnapshot>,
    default_id: Option<&str>,
) -> Option<(Vec<String>, Vec<u32>, Vec<u32>)> {
    let kept = am::kept_out_pids(rows, k_keys, root)?;
    let snap = snap.filter(|s| s.taken.elapsed() <= WHOLE_STALE)?;
    let mixers = am::mixer_pids(rows);
    let devices = am::kept_out_devices(&snap.sessions, &snap.watched, &kept, &mixers, default_id)?;
    (am::mix_route_for_kept_out(Some(&devices), default_id) == am::MixRoute::DefaultEndpointWhole)
        .then_some((devices, kept, mixers))
}

/// The default device whole for a segment that excludes `root`'s tree, when every
/// device where an app kept out of track 1 has a session is another device
/// (`audio_math::kept_out_devices`, `mix_route_for_kept_out`). A virtual mixer
/// re-renders other endpoints into a real one, and the exclude route hears that
/// re-render, so it would carry the kept-out app back in. `None` (the exclude route
/// stays): the process list, the session snapshot or the default device cannot be
/// read, the keys name apps no process list can name, or the app plays on the default
/// device. Logs, once per change, the devices with sound that track 1 then leaves out.
fn whole_endpoint_for(
    root: u32,
    live: &LiveApps,
    sessions: &SnapshotReader,
    ticked: &[String],
) -> Option<WholeEndpoint> {
    let rows = crate::native::process_rows()?;
    let k_keys = read(&live.k_keys).clone();
    let snap = sessions.snapshot()?;
    let enumerator = enumerator().ok()?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    let id = device_id(&device)?;
    let (devices, kept, mixers) =
        whole_route_devices(&rows, &k_keys, root, Some(&snap), Some(&id))?;
    let name_of = |d: &str| {
        let wide = HSTRING::from(d);
        unsafe { enumerator.GetDevice(&wide) }
            .ok()
            .and_then(|d| friendly_name(&d))
            .unwrap_or_else(|| d.to_string())
    };
    let app = rows
        .iter()
        .find(|r| r.0 == root)
        .map_or_else(|| format!("pid {root}"), |r| r.2.clone());
    let on: Vec<String> = devices.iter().map(|d| name_of(d)).collect();
    let on = on.join(", ");
    let mut skip = kept;
    skip.extend(mixers);
    let unheard: Vec<String> = am::unheard_devices(&snap.sessions, &id, ticked, &skip)
        .iter()
        .map(|d| name_of(d))
        .collect();
    let note = if unheard.is_empty() {
        String::new()
    } else {
        format!(
            "audio: {} {} not in track 1 while {app} plays on {on}; tick them under \"Also record these outputs\"",
            unheard.join(", "),
            if unheard.len() == 1 { "is" } else { "are" },
        )
    };
    if let Some(note) = changed_note(&UNHEARD_NOTE, note) {
        log::write(&note);
    }
    Some(WholeEndpoint {
        device,
        id,
        label: format!("default device whole ({app} plays on {on})"),
    })
}

/// The devices where `pid` has a session in `rows`, by id, and what the session search
/// sees on each (`audio_devices::pick_session_device` picks among them).
fn session_devices(
    rows: &[SessionRow],
    pid: u32,
    default_id: Option<&str>,
) -> (Vec<String>, Vec<SessionSeen>) {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: Vec<SessionSeen> = Vec::new();
    for r in rows.iter().filter(|r| r.pid == pid && !r.system_sounds) {
        match ids.iter().position(|d| ad::same_id(d, &r.device)) {
            Some(i) => seen[i].active |= r.active,
            None => {
                ids.push(r.device.clone());
                seen.push(SessionSeen {
                    has: true,
                    active: r.active,
                    is_default: default_id.is_some_and(|d| ad::same_id(d, &r.device)),
                });
            }
        }
    }
    (ids, seen)
}

/// The names a routed device recorded whole is checked for: every Discord client and
/// every key kept out of track 1, without the markers that name no process.
fn routed_keep_out(k_keys: &[String]) -> Vec<String> {
    let mut out = dejavu_core::config::discord_names();
    out.extend(
        k_keys
            .iter()
            .filter(|k| {
                k.as_str() != audio_route::UNLISTED_OFF
                    && k.as_str() != dejavu_core::apps::SYSTEM_SOUNDS_KEY
            })
            .cloned(),
    );
    out
}

/// `open_side`'s capture of `pid` for `track`, with the routed-device rule. A routed
/// device is recorded whole, so it is checked first (`SideGuard`): an app kept out
/// (`keep_out`, Discord at least) playing there keeps the track silent. On the legacy
/// route (`Feed::Direct`) that is the Game track; on a planned one it is every Own,
/// Game and Discord track, whose own roots (`roots`) never count. Never logs; the
/// caller does (`OpenFail::label`).
fn open_capture(
    track: &Track,
    pid: u32,
    system: bool,
    began: Instant,
    keep_out: &[String],
    roots: &[u32],
    feed: &Feed,
) -> std::result::Result<OpenedCapture, OpenFail> {
    if !system || pid == 0 {
        return Err(OpenFail::Silent);
    }
    let Some(remaining) = TRACKS_START_BUDGET.checked_sub(began.elapsed()) else {
        return Err(OpenFail::Skipped);
    };
    count_activation(track.kind);
    let guarded = match feed {
        Feed::Direct(_) => matches!(track.kind, TrackKind::Game | TrackKind::App),
        Feed::Watched(..) => matches!(
            track.kind,
            TrackKind::Game | TrackKind::App | TrackKind::Discord
        ),
    };
    let mut fail = None;
    // The search for the app's device always has a reader, so a routed app is known
    // as routed even when its device cannot be watched (it then stays silent below).
    let search = match feed {
        Feed::Direct(r) => r.clone(),
        Feed::Watched(r, live) => r.clone().unwrap_or_else(|| session_reader(live)),
    };
    let opened = (|| -> Result<OpenedCapture> {
        let session = find_session_device(pid, &search).unwrap_or(None);
        let chosen = am::choose_route(pid, true, true, session.as_ref().map(|s| s.1));
        let mut guard = None;
        let mut whole = None;
        let (client, vad) = match chosen.path {
            Some(am::Path::RoutedDevice) => match &session {
                Some((device, _)) => {
                    whole = device_id(device);
                    if guarded {
                        if matches!(feed, Feed::Watched(None, _)) {
                            fail = Some(OpenFail::Unwatched);
                            return Err(E_POINTER.into());
                        }
                        let mut g = SideGuard::new(device, roots, keep_out, feed);
                        if !g.keep() {
                            fail = Some(OpenFail::KeptOut);
                            return Err(E_POINTER.into());
                        }
                        guard = Some(g);
                    }
                    (activate_device(device)?, false)
                }
                None => return Err(E_POINTER.into()),
            },
            Some(am::Path::ProcessLoopback { pid, include }) => {
                (activate_process_loopback(pid, include, remaining)?, true)
            }
            Some(am::Path::DefaultEndpoint) | None => return Err(E_POINTER.into()),
        };
        drop(session);
        let capture = initialize_capture(&client, chosen.flags)?;
        Ok(OpenedCapture {
            client,
            capture,
            vad,
            guard,
            device: whole,
        })
    })();
    opened.map_err(|e| fail.unwrap_or(OpenFail::Failed(e)))
}

/// The names an output device on its own track is checked for: every Discord client,
/// every key kept out of track 1 (`routed_keep_out`) and the virtual mixers, which
/// re-render other devices (Sonar's Chat, Discord on it) into a real one. The two keys
/// that name no process are `DeviceMarkers`.
fn device_keep_out(k_keys: &[String]) -> Vec<String> {
    let mut out = routed_keep_out(k_keys);
    out.extend(audio_route::VIRTUAL_MIXERS.iter().map(|m| m.to_string()));
    out
}

/// One session on a device recorded whole for its own track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OnDevice {
    pid: u32,
    /// The Windows sounds session (it has no process).
    system_sounds: bool,
}

/// The two keys of K that name no process, as a device recorded whole reads them. The
/// device carries everything that plays on it, so both keep sound out of its track as
/// they keep it out of track 1.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DeviceMarkers {
    /// Windows sounds are Off (`apps::SYSTEM_SOUNDS_KEY`): their session on the device
    /// keeps the track silent.
    sounds_off: bool,
    /// Unlisted apps are Off (`audio_route::UNLISTED_OFF`): only a process with one of
    /// these keys (`LiveApps::listed`) may have a session there. `None`: they are not.
    listed: Option<Vec<String>>,
}

fn device_markers(k_keys: &[String], listed: &[String]) -> DeviceMarkers {
    let has = |marker: &str| k_keys.iter().any(|k| k == marker);
    DeviceMarkers {
        sounds_off: has(dejavu_core::apps::SYSTEM_SOUNDS_KEY),
        listed: has(audio_route::UNLISTED_OFF).then(|| listed.to_vec()),
    }
}

/// With unlisted apps Off: the session owners in `on` whose own key is not one of
/// `listed`, or that `rows` cannot name (fail closed). A child with another name than
/// its listed parent counts as unlisted, as it does for an include capture
/// (`audio_math::side_track_hit`). Pid 0 names no process and is `whole_device_check`'s.
fn unlisted_owners(rows: &[(u32, u32, String)], listed: &[String], on: &[u32]) -> Vec<u32> {
    on.iter()
        .copied()
        .filter(|p| *p != 0)
        .filter(|p| {
            let key = rows
                .iter()
                .find(|r| r.0 == *p)
                .and_then(|r| dejavu_core::apps::app_key(&r.2));
            !key.is_some_and(|k| listed.contains(&k))
        })
        .collect()
}

/// One keep-out check of a device recorded whole for its own track. `kept` holds every
/// process kept out of it (`device_keep_out`'s trees and, with unlisted apps Off,
/// `unlisted_owners`). A session of one of them keeps the track silent, as does the
/// Windows sounds session while Windows sounds are Off, and, with unlisted apps Off, a
/// session no process owns. Sessions or a process list that cannot be read give no
/// answer (fail closed).
fn whole_device_check(
    sessions: Option<&[OnDevice]>,
    kept: Option<&[u32]>,
    markers: &DeviceMarkers,
) -> ad::ExtraCheck {
    let (Some(sessions), Some(kept)) = (sessions, kept) else {
        return ad::ExtraCheck::Unchecked;
    };
    let kept_out = |s: &OnDevice| {
        if s.system_sounds {
            markers.sounds_off
        } else {
            kept.contains(&s.pid) || (s.pid == 0 && markers.listed.is_some())
        }
    };
    if sessions.iter().any(kept_out) {
        ad::ExtraCheck::ExcludedAppThere
    } else {
        ad::ExtraCheck::Keep
    }
}

/// What one keep-out check does to a device track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceStep {
    /// Nothing kept out there: recorded (again, after a muted stretch).
    Record,
    /// The check could not answer: silent until a clear one, and what was captured
    /// meanwhile stays closed.
    Muted,
    /// An app kept out of track 1 has a session there: silent for the segment.
    LeftOut,
}

fn device_step(found: ad::ExtraCheck) -> DeviceStep {
    match found {
        ad::ExtraCheck::Keep => DeviceStep::Record,
        ad::ExtraCheck::Unchecked => DeviceStep::Muted,
        ad::ExtraCheck::ExcludedAppThere => DeviceStep::LeftOut,
    }
}

/// What a keep-out check logs for its track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnNote {
    /// A device track's sessions can be read again: it records.
    Again,
    /// A device track's sessions cannot be read: silent until they can.
    Silent,
    /// The member is left out until the next segment.
    LeftOut,
}

/// Applies one keep-out check (`step`) of a member recorded as a device whole to its
/// track: `device` is a device track (Task 16'), `blind` its flag, `mute` its live mute
/// and `written` the mix position of the newest frame captured. Returns whether the
/// member is left out for the rest of the segment, and what to log.
///
/// - `Record`: nothing closes; a device track that was blind records again.
/// - `Muted` on a device track: everything captured so far is closed and the track is
///   blind until a clear check (`Pump::refresh_own_mutes` holds the mute meanwhile).
/// - `Muted` on any other track, and `LeftOut`: everything captured so far is closed
///   and the member is left out.
///
/// The frames since the last clear check are still in the assembler (`GUARD_HOLD`), so
/// closing up to `written` closes every one of them, also at the segment's end.
fn apply_own_step(
    device: bool,
    blind: &mut bool,
    mute: &mut SideMute,
    written: i64,
    step: DeviceStep,
) -> (bool, Option<OwnNote>) {
    match step {
        DeviceStep::Record => {
            let again = device && std::mem::take(blind);
            (false, again.then_some(OwnNote::Again))
        }
        DeviceStep::Muted if device => {
            mute.close(written);
            let first = !std::mem::replace(blind, true);
            (false, first.then_some(OwnNote::Silent))
        }
        DeviceStep::Muted | DeviceStep::LeftOut => {
            mute.close(written);
            (true, Some(OwnNote::LeftOut))
        }
    }
}

/// The route line's label of a device track that records nothing this segment, logged
/// once a session.
fn skipped_device_label(title: &str, why: &ad::DeviceTrackSkip) -> String {
    let (what, label) = match why {
        ad::DeviceTrackSkip::DefaultDevice => (
            "not recorded: it is the default device, which is in track 1".to_string(),
            format!("{title} (the default device)"),
        ),
        ad::DeviceTrackSkip::MainDevice => (
            "not recorded: track 1 records that device whole".to_string(),
            format!("{title} (in track 1)"),
        ),
        ad::DeviceTrackSkip::RecordedBy(other) => (
            format!("not recorded: the {other} track records that device whole"),
            format!("{title} is the {other} track"),
        ),
        ad::DeviceTrackSkip::Repeated => (
            "not recorded: the device is listed twice".to_string(),
            format!("{title} (listed twice)"),
        ),
    };
    report_side(title, &what);
    label
}

/// What `open_device_track` brings back: the capture and whether it opens muted.
type DeviceOpened = std::result::Result<(OpenedCapture, bool), OpenFail>;

/// Task 16': output device `id` recorded whole for its own track, checked first for
/// every app kept out of track 1, every Discord client and the virtual mixers
/// (`SideGuard::whole_device`). An app kept out playing there keeps the track silent
/// for the segment; a check that cannot answer opens it muted (`true`), until a clear
/// one. A device the session watcher does not hold whole is never opened. Runs on an
/// `open_all` worker, so an endpoint whose activation hangs costs only its own track.
fn open_device_track(id: &str, system: bool, began: Instant, feed: &Feed) -> DeviceOpened {
    if !system {
        return Err(OpenFail::Silent);
    }
    if TRACKS_START_BUDGET.checked_sub(began.elapsed()).is_none() {
        return Err(OpenFail::Skipped);
    }
    let mut fail = None;
    let opened = (|| -> Result<(OpenedCapture, bool)> {
        let enumerator = enumerator()?;
        let device = unsafe { enumerator.GetDevice(&HSTRING::from(id))? };
        count_activation(TrackKind::Device);
        let mut guard = SideGuard::new(&device, &[], &[], feed).whole_device();
        let blind = match device_step(guard.check()) {
            DeviceStep::Record => false,
            DeviceStep::LeftOut => {
                fail = Some(OpenFail::KeptOut);
                return Err(E_POINTER.into());
            }
            DeviceStep::Muted if guard.watchable() => true,
            DeviceStep::Muted => {
                fail = Some(OpenFail::Unwatched);
                return Err(E_POINTER.into());
            }
        };
        let flags = am::AUDCLNT_STREAMFLAGS_LOOPBACK
            | am::AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | am::AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let client = activate_device(&device)?;
        let capture = initialize_capture(&client, flags)?;
        Ok((
            OpenedCapture {
                client,
                capture,
                vad: false,
                guard: Some(guard),
                device: Some(id.to_string()),
            },
            blind,
        ))
    })();
    opened.map_err(|e| fail.unwrap_or(OpenFail::Failed(e)))
}

/// Re-checks the endpoint a routed track records whole: a kept-out app with a session
/// there, or sessions or a process tree that cannot be read, mutes the capture for the
/// rest of the segment (`audio_devices::check_extra`, fails closed). The trees of the
/// track's own roots never count, so a game that shares a name with a kept-out app is
/// decided upstream (Task 14 refuses it), not here, and the Discord track's own clients
/// are not kept out of it. A kept-out process inside a root's tree is the guard
/// thread's side hit instead. Pump thread only after construction.
struct SideGuard {
    /// The watcher's snapshots; `None`: the device cannot be watched (fails closed).
    reader: Option<SnapshotReader>,
    /// The device's id in those snapshots.
    device: Option<String>,
    /// `Feed::Watched`: the live keep-out, read at each check.
    live: Option<Arc<LiveApps>>,
    tree: ExtraGuard,
    roots: Vec<u32>,
    /// A device on its own track: the names it is checked for are `device_keep_out`
    /// (the virtual mixers too, whose re-render of another device may carry an app
    /// kept out), not `routed_keep_out`.
    whole: bool,
    /// A device on its own track: the two keys of K that name no process, as they were
    /// at the last check.
    markers: DeviceMarkers,
    /// A snapshot older than this is no answer (`watched_table_within`).
    max_age: Duration,
}

impl SideGuard {
    fn new(device: &IMMDevice, roots: &[u32], keep_out: &[String], feed: &Feed) -> Self {
        let (reader, live) = match feed {
            Feed::Direct(reader) => (Some(reader.clone()), None),
            Feed::Watched(reader, live) => (reader.clone(), Some(Arc::clone(live))),
        };
        SideGuard {
            reader,
            device: device_id(device),
            live,
            tree: ExtraGuard {
                keep_out: keep_out.to_vec(),
                excluded: None,
                pids: vec![u32::MAX],
                checked: Instant::now(),
            },
            roots: roots.to_vec(),
            whole: false,
            markers: DeviceMarkers::default(),
            max_age: WATCH_STALE,
        }
    }

    /// The guard of an output device recorded on its own track (Task 16'): the virtual
    /// mixers are kept out too, as are Windows sounds and unlisted apps while they are
    /// Off (`DeviceMarkers`), and a snapshot is trusted only `WHOLE_STALE`, as for
    /// track 1 recorded from a device whole. The first `check` reads the keys.
    fn whole_device(mut self) -> Self {
        self.whole = true;
        self.tree.keep_out = device_keep_out(&[]);
        self.tree.pids = vec![u32::MAX];
        self.max_age = WHOLE_STALE;
        self
    }

    /// The device's sessions right now; `None` when they cannot be read.
    fn sessions(&self) -> Option<Vec<OnDevice>> {
        let device = self.device.as_deref()?;
        let snap = self.reader.as_ref()?.snapshot();
        watched_rows_within(snap.as_deref(), device, self.max_age).map(|rows| {
            rows.iter()
                .map(|s| OnDevice {
                    pid: s.pid,
                    system_sounds: s.system_sounds,
                })
                .collect()
        })
    }

    /// Whether the device is in the watcher's list of devices it holds whole, in any
    /// snapshot it has published; false before the first one.
    fn watchable(&self) -> bool {
        let (Some(reader), Some(device)) = (self.reader.as_ref(), self.device.as_deref()) else {
            return false;
        };
        reader
            .snapshot()
            .is_some_and(|s| s.watched.iter().any(|w| ad::same_id(w, device)))
    }

    /// Whether the endpoint holds nothing kept out right now.
    fn keep(&mut self) -> bool {
        self.check() == ad::ExtraCheck::Keep
    }

    /// What the endpoint holds right now: nothing kept out, an app kept out, or no
    /// answer (sessions or process list unreadable, or a snapshot too old).
    fn check(&mut self) -> ad::ExtraCheck {
        self.tree.checked = Instant::now();
        if let Some(live) = &self.live {
            // Leaf locks, each cloned out and dropped at once.
            let k_keys = read(&live.k_keys).clone();
            let (names, markers) = if self.whole {
                let listed = read(&live.listed).clone();
                (device_keep_out(&k_keys), device_markers(&k_keys, &listed))
            } else {
                (routed_keep_out(&k_keys), DeviceMarkers::default())
            };
            if names != self.tree.keep_out || markers != self.markers {
                self.tree.keep_out = names;
                self.markers = markers;
                self.tree.pids = vec![u32::MAX];
            }
        }
        let sessions = self.sessions();
        let mut pids: Vec<u32> = sessions.iter().flatten().map(|s| s.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        // A process list that could not be read is read again at the next check, so
        // one failed snapshot does not leave the check unanswered for the segment.
        if pids != self.tree.pids || self.tree.excluded.is_none() {
            self.tree.pids = pids;
            self.tree.excluded = crate::native::process_rows().map(|r| {
                let own: Vec<u32> = self
                    .roots
                    .iter()
                    .flat_map(|root| dejavu_core::procs::pid_tree(*root, &r))
                    .collect();
                let mut t = dejavu_core::procs::excluded_tree(&self.tree.keep_out, &r);
                t.retain(|p| !own.contains(p));
                if let Some(listed) = &self.markers.listed {
                    t.extend(unlisted_owners(&r, listed, &self.tree.pids));
                }
                t
            });
        }
        if self.whole {
            return whole_device_check(
                sessions.as_deref(),
                self.tree.excluded.as_deref(),
                &self.markers,
            );
        }
        let table: Option<Vec<(u32, bool)>> =
            sessions.map(|s| s.iter().map(|s| (s.pid, false)).collect());
        ad::check_extra(table.as_deref(), self.tree.excluded.as_deref())
    }
}

/// The mid-segment Discord check on track 1. The mix route is fixed for the segment, so
/// a Discord client that starts (or restarts with a new pid) after the route was
/// picked would be in the mix: on the exclude route a Discord-name process outside
/// the excluded tree, on the default-device route any Discord-name process. A client
/// that already ran when the route was picked counts too (owner Q3, `dd4f0dd`
/// reversed): a route that cannot keep it out mutes or fails closed. One Toolhelp
/// snapshot per check, on the guard's own thread, never on the pump's.
#[derive(Debug, Clone)]
struct MixGuard {
    names: Vec<String>,
    /// The excluded tree's root; 0 when the mix excludes nothing.
    root: u32,
    /// A planned route (stage 4b): checked with `audio_math::guard_route_check` against
    /// `live`'s kept-out keys and members as they are at each check, with no baseline
    /// exemption. `None`: the same check of `names` on the single capture of `root`.
    route: Option<TrackOne>,
    live: Arc<LiveApps>,
    /// The include roots of each Own track (P8): `side_hits[i]` is set while track
    /// `i`'s capture takes in a kept-out process (`side_hits`), from the same process
    /// rows as the track 1 check, so no extra snapshot runs.
    side_roots: Vec<Vec<u32>>,
    side_hits: Arc<Vec<AtomicBool>>,
    /// The exclude route's segment records this device whole (Task 15'): each check also
    /// reads its session owners from the watcher's snapshot (`device_owners`).
    whole: Option<String>,
}

/// Guard checks that report a failed process snapshot, for the tests.
static GUARD_BLIND_CHECKS: AtomicU32 = AtomicU32::new(0);

/// Makes the next `checks` mix guard checks, process-wide, fail as a process snapshot
/// that could not be taken does.
#[doc(hidden)]
pub fn blind_guard_checks_for_test(checks: u32) {
    GUARD_BLIND_CHECKS.store(checks, Ordering::SeqCst);
}

impl MixGuard {
    /// One check (`audio_math::guard_route_check`) over a fresh process snapshot. A
    /// snapshot that cannot be taken is `Blind`, never `Clear`.
    fn check(&self) -> am::GuardCheck {
        let forced = GUARD_BLIND_CHECKS
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        let rows = if forced {
            None
        } else {
            crate::native::process_rows()
        };
        let owners = self
            .whole
            .as_ref()
            .map(|d| device_owners(&session_reader(&self.live), d));
        if matches!(owners, Some(None)) {
            WHOLE_STALE_BLIND.fetch_add(1, Ordering::SeqCst);
        }
        self.check_with(rows.as_deref(), owners.as_ref().map(Option::as_deref))
    }

    /// `check` over `rows` (`None`: the list could not be read), without a device table.
    #[cfg(test)]
    fn check_rows(&self, rows: Option<&[(u32, u32, String)]>) -> am::GuardCheck {
        self.check_with(rows, self.whole.as_ref().map(|_| None))
    }

    /// `check` over `rows` and, for a whole-device segment (`whole`), the session owners
    /// on that device (`Some(None)`: the list cannot be trusted now, so `Blind`).
    fn check_with(
        &self,
        rows: Option<&[(u32, u32, String)]>,
        owners: Option<Option<&[u32]>>,
    ) -> am::GuardCheck {
        let Some(route) = &self.route else {
            // An unplanned route watches `names` on its single capture, with no
            // baseline exemption (owner Q3): a second client is a hit.
            let route = match self.root {
                0 => am::GuardRoute::Endpoint,
                root => am::GuardRoute::Exclude { root },
            };
            return am::guard_route_check(rows, &self.names, &route);
        };
        // Leaf locks: each cloned out and dropped before the check.
        let k_keys = read(&self.live.k_keys).clone();
        let members = read(&self.live.members).clone();
        for (flag, hit) in self
            .side_hits
            .iter()
            .zip(side_hits(rows, &k_keys, &self.side_roots))
        {
            flag.store(hit, Ordering::SeqCst);
        }
        let route = match route {
            TrackOne::MicOnly => return am::GuardCheck::Clear,
            TrackOne::Endpoint => am::GuardRoute::Endpoint,
            TrackOne::Exclude { root } => match owners {
                Some(on_device) => am::GuardRoute::DefaultWhole {
                    root: *root,
                    on_device,
                },
                None => am::GuardRoute::Exclude { root: *root },
            },
            TrackOne::Sum { .. } => am::GuardRoute::Sum { members: &members },
            TrackOne::FailClosed {
                root, held_roots, ..
            } => am::GuardRoute::FailClosed {
                root: *root,
                held_roots,
            },
            TrackOne::AppOnly { pid } => am::GuardRoute::AppOnly { pid: *pid },
        };
        am::guard_route_check(rows, &k_keys, &route)
    }
}

/// A leaf `RwLock` read with poison recovery.
fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A leaf `RwLock` write with poison recovery.
fn write<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What the mix guard found this segment, shared by its thread, the pump and `Drop`.
#[derive(Debug, Default)]
struct GuardFlags {
    /// A Discord client the route cannot keep out; stays set for the segment.
    hit: AtomicBool,
    /// The last check could not read the process list. Until one can, nothing says
    /// that no Discord client started, so track 1 is written without its system part
    /// (fail closed, as the extras' keep-out is).
    blind: AtomicBool,
    blind_logged: AtomicBool,
    held_logged: AtomicBool,
    /// A kept-out tree this route hears is running (the last check that ran was
    /// `Held`), or may be (a fail-closed segment before its first check). Unlike a
    /// blind span, a later clear check does not vouch for the frames captured under
    /// it: they hold that app's sound, so they stay closed (`MixHold::closed_to`).
    held: AtomicBool,
    /// QPC seconds (`f64` bits; 0: never) before which every captured frame stays
    /// closed: the time of the last clear check that ended a hold, plus `HELD_TAIL`.
    /// The pump may read frames captured under a hold only after that check, so
    /// `MixHold::mark` compares each packet's capture time with it.
    held_until: AtomicU64,
}

impl GuardFlags {
    /// Takes one check's result, timed when it was recorded (after the check ran); true
    /// on a hit, which ends the checking.
    fn record(&self, check: am::GuardCheck) -> bool {
        self.record_at(check, qpc_now())
    }

    /// `record` for a check recorded at QPC time `now` (seconds). A hit is logged once,
    /// a blind check once per segment.
    fn record_at(&self, check: am::GuardCheck, now: f64) -> bool {
        match check {
            am::GuardCheck::Hit => {
                if !self.hit.swap(true, Ordering::SeqCst) {
                    log::write(
                        "audio: Discord appeared mid-segment; track 1 holds the microphone only until the next segment",
                    );
                }
                true
            }
            am::GuardCheck::Blind => {
                if !self.blind.swap(true, Ordering::SeqCst)
                    && !self.blind_logged.swap(true, Ordering::SeqCst)
                {
                    log::write(
                        "audio: could not check for Discord; track 1 holds the microphone only until a check works",
                    );
                }
                false
            }
            // A K tree the route cannot separate runs: muted as `Blind`, never a hit,
            // so no early rotation (no cycle spin). Logged once per segment.
            am::GuardCheck::Held => {
                if !self.blind.swap(true, Ordering::SeqCst)
                    && !self.held_logged.swap(true, Ordering::SeqCst)
                {
                    log::write(
                        "audio: an app kept out of track 1 runs and this route cannot leave it out; track 1 holds the microphone only while it runs",
                    );
                }
                self.held.store(true, Ordering::SeqCst);
                false
            }
            am::GuardCheck::Clear => {
                self.blind.store(false, Ordering::SeqCst);
                // The held tree ran until some time before `now`: every frame captured
                // before it (and the tail) stays closed, read by the pump when it may.
                if self.held.swap(false, Ordering::SeqCst) && now.is_finite() {
                    let until = now + HELD_TAIL;
                    self.held_until.fetch_max(until.to_bits(), Ordering::SeqCst);
                }
                false
            }
        }
    }

    /// The guard found a Discord client: the buffer starts the next segment early. A
    /// blind check never asks for that; a new segment would be as blind.
    fn hit(&self) -> bool {
        self.hit.load(Ordering::SeqCst)
    }

    /// Track 1 is written without its system and extra-device part.
    fn muted(&self) -> bool {
        self.hit() || self.blind.load(Ordering::SeqCst)
    }

    /// The frames captured right now hold a kept-out app's sound, or may.
    fn held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    /// A fail-closed segment: held from its first frame, since the first check has not
    /// run yet and a clear one later says nothing about the frames before it.
    fn start_held(&self) {
        self.held.store(true, Ordering::SeqCst);
    }

    /// QPC seconds before which captured frames stay closed; 0 when no hold ended.
    fn held_until(&self) -> f64 {
        f64::from_bits(self.held_until.load(Ordering::SeqCst))
    }

    /// Track 1 is written as the mic alone at QPC time `now`: blind, held, or still
    /// writing the frames closed by the last hold (they leave the hold `GUARD_HOLD`
    /// after their capture).
    fn track_one_held(&self, now: f64) -> bool {
        self.blind.load(Ordering::SeqCst)
            || self.held()
            || now < self.held_until() + GUARD_HOLD.as_secs_f64()
    }
}

/// Checks now and then every `poll` until a hit or until `stop`'s sender is dropped.
/// With `keep_on` (Own tracks are watched, P8) a hit does not end the checking: the
/// side tracks' mutes still follow every check until the segment ends.
///
/// A blind check mutes from the moment it is recorded, so the frames it could not
/// vouch for (captured since the last clear check, at most `poll` plus a snapshot
/// before, and all still inside the hold) are written without their system part. The
/// next clear check vouches for everything captured before it, held frames included.
fn run_mix_guard(
    mut check: impl FnMut() -> am::GuardCheck,
    flags: &GuardFlags,
    stop: &mpsc::Receiver<()>,
    poll: Duration,
    keep_on: bool,
) {
    loop {
        if flags.record(check()) && !keep_on {
            return;
        }
        match stop.recv_timeout(poll) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return,
        }
    }
}

/// Runs `guard` on its own thread (`run_mix_guard`, every `DEFAULT_POLL`).
fn spawn_mix_guard(guard: MixGuard, flags: Arc<GuardFlags>) -> (mpsc::Sender<()>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<()>();
    let keep_on = !guard.side_roots.is_empty();
    let handle = spawn_mta("DejaVu audio guard", move || {
        run_mix_guard(|| guard.check(), &flags, &rx, DEFAULT_POLL, keep_on);
    });
    (tx, handle)
}

/// Track 1's system and extra-device part (`sys`) and the mic samples for the same
/// frames (`mic`), held `GUARD_HOLD` before they are mixed and written. Held frames
/// count as written for the pacing; each is written at its own position.
struct MixHold {
    /// Mix position of the first held frame.
    from: i64,
    sys: VecDeque<i16>,
    mic: VecDeque<i16>,
    /// The guard's findings: while `muted`, every frame written is the mic alone.
    flags: Arc<GuardFlags>,
    /// Mix position up to which the held frames were captured while a kept-out tree
    /// ran (`GuardFlags::held`): they are written as the mic alone whatever the guard
    /// says by then. Without it the last `GUARD_HOLD` of an app that just exited would
    /// be written with its sound once the next check came back clear.
    closed_to: i64,
    out: Vec<i16>,
}

impl MixHold {
    /// The `frames` going into the hold from mix position `from`, the first captured at
    /// QPC time `time` (seconds, NaN when unknown). They stay closed when a kept-out
    /// tree runs right now, and so does every frame captured before the clear check
    /// that ended a hold (`GuardFlags::held_until`), however late the pump reads it.
    fn mark(&mut self, from: i64, frames: i64, time: f64) {
        let end = from + frames.max(0);
        if self.flags.held() {
            self.closed_to = self.closed_to.max(end);
            return;
        }
        let until = self.flags.held_until();
        if until <= 0.0 {
            return;
        }
        let shut = if time.is_finite() {
            (((until - time) * RATE as f64).ceil().max(0.0) as i64).min(frames.max(0))
        } else if qpc_now() < until + GUARD_HOLD.as_secs_f64() {
            // No capture time: closed whole while it may still be the held app's.
            frames.max(0)
        } else {
            0
        };
        // Nothing of this packet closed: the frames before it keep what they had.
        if shut > 0 {
            self.closed_to = self.closed_to.max(from + shut);
        }
    }

    /// How many of the `n` frames from mix position `from` are written as the mic
    /// alone: all of them while the guard mutes, else those captured under a hold.
    fn closed(&self, from: i64, n: i64) -> usize {
        if self.flags.muted() {
            n.max(0) as usize
        } else {
            (self.closed_to - from).clamp(0, n.max(0)) as usize
        }
    }

    /// Takes the oldest `frames` held frames out as they are written: the mic alone for
    /// the first `closed` of them, the system part plus the mic for the rest.
    fn take(&mut self, frames: usize, closed: usize) -> &[i16] {
        let ch = CHANNELS as usize;
        let k = (frames * ch).min(self.sys.len());
        let shut = closed * ch;
        self.out.clear();
        self.out.extend(
            self.sys
                .drain(..k)
                .zip(self.mic.drain(..k))
                .enumerate()
                .map(|(i, (s, m))| {
                    if i < shut {
                        m
                    } else {
                        (s as i32 + m as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16
                    }
                }),
        );
        &self.out
    }
}

/// How long track 1's held frames wait past `GUARD_HOLD` for the Game track's frames
/// (`held_ready`) before they are written without them. The Game track is written to
/// the same position in the same tick, so the wait is one tick unless that write
/// stalls; the bound keeps the hold from growing in an always-on process.
const GAME_FILL_WAIT_FRAMES: i64 = RATE as i64 / 2;

/// Task 17': what track 1 holds in place of the system frames the player gate took
/// out. The gate leaves silence in the hold (`MixHold::sys`) for every frame read while
/// the player may be heard. The Game track's include captures never hear DejaVu, so
/// its frames for the same mix positions (each member at its lag, after the track's
/// live mute) are put there when the held frames are written: the game's sound stays
/// in track 1 and in the Mix copy. Without a Game track with a capture nothing is fed
/// and those frames stay silent. Pump thread only.
#[derive(Debug, Default)]
struct GameFill {
    /// Mix position ranges `[from, to)` still in the hold whose system part the gate
    /// replaced with silence, oldest first.
    gated: VecDeque<(i64, i64)>,
    /// The Game track's frames (interleaved) from mix position `feed_from` on, kept
    /// only from the first gated position.
    feed: VecDeque<i16>,
    feed_from: i64,
    /// Mix position the Game track is written up to.
    fed_to: i64,
}

impl GameFill {
    /// The gate replaced the system part of the `frames` held from mix position `from`.
    fn gate(&mut self, from: i64, frames: i64) {
        if frames <= 0 {
            return;
        }
        match self.gated.back_mut() {
            Some(last) if last.1 == from => last.1 = from + frames,
            _ => self.gated.push_back((from, from + frames)),
        }
    }

    /// The Game track wrote `frames` (interleaved, after its mute) at mix position
    /// `at`; what it skipped before them is silence.
    fn feed(&mut self, at: i64, frames: &[i16]) {
        let ch = CHANNELS as usize;
        let n = (frames.len() / ch) as i64;
        self.fed_to = self.fed_to.max(at + n);
        let Some(&(first, _)) = self.gated.front() else {
            self.feed.clear();
            return;
        };
        if at + n <= first {
            return;
        }
        if self.feed.is_empty() {
            self.feed_from = at.max(first);
        }
        let mut have = self.feed_from + (self.feed.len() / ch) as i64;
        if at > have {
            self.feed
                .extend(std::iter::repeat_n(0, (at - have) as usize * ch));
            have = at;
        }
        let skip = (have - at) as usize;
        if skip < n as usize {
            self.feed.extend(&frames[skip * ch..n as usize * ch]);
        }
    }

    /// How many of the `n` held frames from mix position `from` can be written now:
    /// all of them, or those before the first gated frame the Game track is not yet
    /// written to.
    fn ready(&self, from: i64, n: i64) -> i64 {
        let unfed = self
            .gated
            .iter()
            .find(|r| r.1 > self.fed_to)
            .map(|r| r.0.max(self.fed_to));
        match unfed {
            Some(p) if p < from + n => (p - from).max(0),
            _ => n,
        }
    }

    /// Adds the Game track's frames to the gated ones among the `n` held frames from
    /// mix position `from` (`sys` starts there), as they are written, and forgets what
    /// those frames needed.
    fn fill(&mut self, from: i64, n: i64, sys: &mut VecDeque<i16>) {
        let ch = CHANNELS as usize;
        let end = from + n;
        let fed = self.feed_from + (self.feed.len() / ch) as i64;
        while let Some(&(a, b)) = self.gated.front() {
            if a >= end {
                break;
            }
            let lo = a.max(from).max(self.feed_from);
            let hi = b.min(end).min(fed);
            for p in lo..hi {
                for c in 0..ch {
                    let v = self.feed[(p - self.feed_from) as usize * ch + c];
                    if let Some(d) = sys.get_mut((p - from) as usize * ch + c) {
                        *d = d.saturating_add(v);
                    }
                }
            }
            if b > end {
                self.gated[0].0 = end;
                break;
            }
            self.gated.pop_front();
        }
        match self.gated.front() {
            None => self.feed.clear(),
            Some(&(a, _)) => {
                let cut = ((a - self.feed_from).max(0) as usize * ch).min(self.feed.len());
                self.feed.drain(..cut);
                self.feed_from += (cut / ch) as i64;
            }
        }
    }
}

/// `flush_hold` before its write: how many of the held frames beyond the newest `keep`
/// go out now, with the Game track's frames put into the gated ones (`fill`: there is a
/// Game track to feed them). Gated frames wait for that track, at most
/// `GAME_FILL_WAIT_FRAMES`; the segment's end (`keep` 0) writes everything.
fn held_ready(h: &mut MixHold, fill: Option<&mut GameFill>, keep: i64) -> i64 {
    let all = (h.sys.len() / CHANNELS as usize) as i64 - keep;
    if all <= 0 {
        return 0;
    }
    let Some(fill) = fill else {
        return all;
    };
    let n = if keep > 0 {
        fill.ready(h.from, all).max(all - GAME_FILL_WAIT_FRAMES)
    } else {
        all
    };
    if n > 0 {
        fill.fill(h.from, n, &mut h.sys);
    }
    n
}

/// The QPC clock now, in seconds (the unit of `stamp`).
fn qpc_now() -> f64 {
    let (mut v, mut f) = (0i64, 0i64);
    let _ = unsafe { QueryPerformanceCounter(&mut v) };
    let _ = unsafe { QueryPerformanceFrequency(&mut f) };
    if f > 0 { v as f64 / f as f64 } else { f64::NAN }
}

/// A packet's QPC position in seconds, or NaN when WASAPI flags it unusable.
fn stamp(qpc: u64, flags: u32) -> f64 {
    if qpc > 0 && flags & TIMESTAMP_ERROR == 0 {
        qpc as f64 / 1e7
    } else {
        f64::NAN
    }
}

/// How long past `TRACKS_START_BUDGET` the start waits for its parallel activations to
/// answer (each already gave up at the budget).
const OPEN_GRACE: Duration = Duration::from_millis(250);
/// How long the members keep recording after the reference stopped, at the segment's
/// end: an include capture hands a sound over up to 34 ms after the endpoint capture
/// did (spike S1), so the tail of the segment still has its members.
const SUM_TAIL_WAIT: Duration = Duration::from_millis(45);
/// How long the segment's end waits for lag measurements already running.
const SUM_LAG_WAIT: Duration = Duration::from_millis(100);

/// Sum-member captures activated (at start and by a join), process-wide, for the tests.
static MEMBER_ACTIVATIONS: AtomicU32 = AtomicU32::new(0);

#[doc(hidden)]
pub fn member_activations() -> u32 {
    MEMBER_ACTIVATIONS.load(Ordering::SeqCst)
}

/// `(pid, ms)`: the next member activation of `pid` sleeps `ms` first, for the tests.
static MEMBER_DELAY: Mutex<Option<(u32, u64)>> = Mutex::new(None);

#[doc(hidden)]
pub fn delay_member_activation_for_test(pid: u32, ms: u64) {
    *com::lock(&MEMBER_DELAY) = Some((pid, ms));
}

/// Tests only: a sum segment's Game track is a tee of the reference capture (the
/// default device whole), so a test can read track 1 against it frame for frame. Never
/// set in the app: the reference hears the apps kept out.
static SUM_REFERENCE_TEE: AtomicBool = AtomicBool::new(false);

#[doc(hidden)]
pub fn sum_reference_tee_for_test(on: bool) {
    SUM_REFERENCE_TEE.store(on, Ordering::SeqCst);
}

/// Tests only: the pid a join takes for DejaVu's own (`u32::MAX`: this process). The
/// gated tests' members are children of the test process, which stands in for DejaVu,
/// and DejaVu's own tree never joins. Read only in test-hooks builds (debug, or
/// `--features test-hooks`).
static JOIN_SELF: AtomicU32 = AtomicU32::new(u32::MAX);

#[doc(hidden)]
pub fn join_self_pid_for_test(pid: u32) {
    JOIN_SELF.store(pid, Ordering::SeqCst);
}

/// Pids whose member activation timed out, with how often. Twice in a session and the
/// pid is not tried again (design 2.13).
static TIMED_OUT: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

const TIMED_OUT_TEXT: &str = "Audio interface activation timed out.";
const CAP_TEXT: &str = "Audio interface activation cap reached.";

/// The activation cap refused this activation (`MAX_LEAKED_ACTIVATIONS`).
fn activation_capped(e: &Error) -> bool {
    e.code() == TIMEOUT_HR && e.message() == CAP_TEXT
}

/// One sum member's include capture, opened and not yet started.
struct MemberCap {
    pid: u32,
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

/// Activates the include capture of `pid`'s tree for the sum, waiting at most `wait`.
/// Runs on an MTA worker, never on the pump.
fn open_member(pid: u32, wait: Duration) -> Result<MemberCap> {
    if com::lock(&TIMED_OUT).iter().any(|t| t.0 == pid && t.1 >= 2) {
        return Err(Error::new(
            TIMEOUT_HR,
            "Audio interface activation timed out twice; not tried again.",
        ));
    }
    let delay = {
        let mut d = com::lock(&MEMBER_DELAY);
        match *d {
            Some((p, ms)) if p == pid => {
                *d = None;
                Some(ms)
            }
            _ => None,
        }
    };
    if let Some(ms) = delay {
        thread::sleep(Duration::from_millis(ms));
    }
    // Refused before anything runs, and not counted as an activation.
    if let Some(refused) = cap_refusal() {
        return Err(refused);
    }
    MEMBER_ACTIVATIONS.fetch_add(1, Ordering::SeqCst);
    let client = match activate_process_loopback(pid, true, wait) {
        Ok(c) => c,
        Err(e) => {
            if e.code() == TIMEOUT_HR && e.message() == TIMED_OUT_TEXT {
                let mut t = com::lock(&TIMED_OUT);
                match t.iter_mut().find(|x| x.0 == pid) {
                    Some(x) => x.1 += 1,
                    None => t.push((pid, 1)),
                }
            }
            return Err(e);
        }
    };
    let flags = am::choose_route(pid, true, true, Some(true)).flags;
    let capture = initialize_capture(&client, flags)?;
    Ok(MemberCap {
        pid,
        client,
        capture,
    })
}

/// What one parallel activation of a segment's start brought back.
enum Opened {
    /// A legacy side: its source, its label and the device it records whole.
    Side((Source, String, Option<String>)),
    Member(Result<MemberCap>),
    /// One root of an Own track.
    Own(std::result::Result<OpenedCapture, OpenFail>),
}

/// The activations one track after the Mix waits for (indices into `open_all`'s jobs).
enum SideJob {
    None,
    Legacy(usize),
    /// Its roots, its keys, and the job of each root.
    Own(Vec<u32>, Vec<String>, Vec<usize>),
    /// An output device recorded whole (opened in a second pass, after the other
    /// tracks' captures, so a device one of them records whole is never recorded twice).
    Device(String),
}

/// The devices the opened captures of the other tracks record whole, as `(id, title)`:
/// a routed Own, Game or Discord member, and a legacy side on its routed device.
fn recorded_devices(
    titles: &[&str],
    side_jobs: &[SideJob],
    opened: &[Option<Opened>],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (title, job) in titles.iter().zip(side_jobs) {
        let at: &[usize] = match job {
            SideJob::Legacy(j) => std::slice::from_ref(j),
            SideJob::Own(_, _, at) => at,
            SideJob::None | SideJob::Device(_) => &[],
        };
        for j in at {
            let device = match opened.get(*j) {
                Some(Some(Opened::Side((_, _, d)))) => d.as_ref(),
                Some(Some(Opened::Own(Ok(c)))) => c.device.as_ref(),
                _ => None,
            };
            if let Some(d) = device {
                out.push((d.clone(), title.to_string()));
            }
        }
    }
    out
}

/// What the start does with one planned device track: nothing (and why), or the job
/// that opens it (an index into the second `open_all`).
type DeviceOpen = std::result::Result<usize, ad::DeviceTrackSkip>;

/// Runs every job at once, each on its own MTA worker under `panic::contained`, and
/// waits for the answers until `until`. `None`: the job did not answer in time (its
/// worker ends on its own and releases what it opened there) or it panicked. One stuck
/// activation never delays or skips another.
fn open_all<T: 'static>(
    jobs: Vec<Box<dyn FnOnce() -> T + Send>>,
    until: Instant,
) -> Vec<Option<T>> {
    let n = jobs.len();
    let (tx, rx) = mpsc::channel::<(usize, MtaSend<T>)>();
    for (i, job) in jobs.into_iter().enumerate() {
        let tx = tx.clone();
        drop(spawn_mta("DejaVu audio open", move || {
            if let Some(r) = dejavu_core::panic::contained("audio open", job) {
                let _ = tx.send((i, MtaSend(r)));
            }
        }));
    }
    drop(tx);
    let mut out: Vec<Option<T>> = (0..n).map(|_| None).collect();
    for _ in 0..n {
        let wait = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok((i, r)) => out[i] = Some(r.0),
            Err(_) => break,
        }
    }
    out
}

/// Lost roots already logged this session (`AudioPlan::lost_roots`).
static LOST_REPORTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// An app whose tree holds an app kept out of track 1: its own process is not recorded
/// in track 1, only its clean children are. Logged once per app and session.
fn report_lost_root(key: &str) {
    let mut r = com::lock(&LOST_REPORTED);
    if r.iter().any(|k| k == key) {
        return;
    }
    r.push(key.to_string());
    drop(r);
    log::write(&format!(
        "audio: {key} runs an app kept out of track 1; its own sound is lost from track 1, its other processes are recorded"
    ));
}

/// A member that could not be captured this segment: logged once per pid and reason,
/// silent in track 1 until the next segment tries again.
fn report_member(pid: u32, what: &str) {
    report_side(
        &format!("app capture (pid {pid})"),
        &format!("unavailable this segment: {what}"),
    );
}

/// One sum member's running include capture. Pump thread only.
struct SumCap {
    pid: u32,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Its calls failed (the app's audio graph went away); silent from then on.
    dead: bool,
}

/// Track 1 on the sum route: the members, the assembler that places them against the
/// reference (the pump's main capture, the default device whole, never written), the
/// lag worker's channels and the join channels. Pump thread only.
struct SumState {
    asm: am::SumAssembler,
    /// `caps[i]` is the assembler's member `i`.
    caps: Vec<SumCap>,
    /// The reference wrote synthesized silence, or the pump resynced, since its last
    /// packet: the next one starts a new stretch of it.
    ref_gap: bool,
    out: Vec<i16>,
    jobs: mpsc::Sender<am::LagJob>,
    lags: mpsc::Receiver<(usize, Option<am::Lag>)>,
    /// Pids posted on `LiveApps::join_tx`.
    join_rx: mpsc::Receiver<u32>,
    joined_tx: mpsc::Sender<MtaSend<MemberCap>>,
    joined_rx: mpsc::Receiver<MtaSend<MemberCap>>,
    live: Arc<LiveApps>,
}

impl SumState {
    /// A lag worker's result for member `i`. A measurement that lands after sound of
    /// the stretch was written at the provisional lag moves the write position once,
    /// so track 1 skips or repeats the step there: logged with its size.
    fn take_lag(&mut self, i: usize, lag: Option<am::Lag>) {
        let Some(l) = lag else {
            self.asm.lag_failed(i);
            return;
        };
        if let Some(step) = self.asm.set_lag(i, l) {
            let pid = self.caps.get(i).map_or(0, |c| c.pid);
            log::write(&format!(
                "track 1: pid {pid} measured {:.1} ms from its provisional place while it was being written (one skip or repeat there)",
                step * 1000.0 / RATE as f64
            ));
        }
    }
}

/// An Own app track, or a planned Game or Discord track: one include capture per root,
/// placed on track 1's timeline like sum members and summed (`am::SumAssembler`), with
/// track 1's system capture as the reference. Written `GUARD_HOLD` behind the mix, so a
/// lag measured on a sound places that same sound, and a live mute (`SideMute`) closes
/// what was captured under it. Every stretch of a member with no measured lag is
/// written at that member's `unmeasured_member_lag` (`side_assembler`). Pump thread only.
struct OwnTrack {
    asm: am::SumAssembler,
    /// `caps[i]` is the assembler's member `i`.
    caps: Vec<SumCap>,
    /// The keep-out re-check of each member recorded as a routed device whole.
    guards: Vec<Option<SideGuard>>,
    /// A member is recorded as a routed device whole: an endpoint, which can carry
    /// DejaVu's player (`own_hears_player`).
    routed: bool,
    /// The members are measured against the reference (`own_calibrates`).
    calibrate: bool,
    /// Keys whose entry in `LiveApps::muted` silences the track.
    keys: Vec<String>,
    /// Index of this track's flag in the guard's side hits.
    hit: usize,
    mute: SideMute,
    /// The reference wrote synthesized silence, or the pump resynced, since its last
    /// packet: the next one starts a new stretch of it.
    ref_gap: bool,
    jobs: mpsc::Sender<am::LagJob>,
    lags: mpsc::Receiver<(usize, Option<am::Lag>)>,
    out: Vec<i16>,
    /// A device track (Task 16'): a check that cannot answer mutes it until a clear
    /// one (`blind`) instead of leaving it out for the segment; an app kept out found
    /// there still leaves it out.
    device: bool,
    /// The last check of a device track could not answer: silent, and every frame
    /// captured meanwhile stays closed.
    blind: bool,
}

impl OwnTrack {
    /// Reads every member, takes the lag results and hands out the measurements that can
    /// run now. A routed member whose device now carries an app kept out falls silent
    /// for the segment.
    fn tick(&mut self, title: &str, written: i64, timeline: f64) {
        self.check_devices(title, written, false);
        for (i, c) in self.caps.iter_mut().enumerate() {
            read_member(c, i, &mut self.asm, written, timeline);
        }
        while let Ok((i, lag)) = self.lags.try_recv() {
            self.take_lag(title, i, lag);
        }
        if self.calibrate {
            for job in self.asm.calibration_jobs() {
                if let Err(e) = self.jobs.send(job) {
                    self.asm.lag_failed(e.0.member);
                }
            }
        }
    }

    /// The keep-out check of every member recorded as a device whole (`apply_own_step`),
    /// once every `DEFAULT_POLL`. `force`: now, whatever the last check's age. The
    /// segment's end forces one before the held tail is written, so no frame captured
    /// since the last check is written unchecked.
    fn check_devices(&mut self, title: &str, written: i64, force: bool) {
        let check = force
            || self
                .guards
                .iter()
                .flatten()
                .any(|g| g.tree.checked.elapsed() >= DEFAULT_POLL);
        if !check {
            return;
        }
        for (c, g) in self.caps.iter_mut().zip(self.guards.iter_mut()) {
            let Some(g) = g.as_mut().filter(|_| !c.dead) else {
                continue;
            };
            let step = device_step(g.check());
            let (dead, note) =
                apply_own_step(self.device, &mut self.blind, &mut self.mute, written, step);
            c.dead |= dead;
            match note {
                None => {}
                Some(OwnNote::Again) => log::write(&format!(
                    "{title} track: its device's sessions are read again; recording"
                )),
                Some(OwnNote::Silent) => log::write(&format!(
                    "{title} track: silent while its device's sessions cannot be read"
                )),
                Some(OwnNote::LeftOut) if self.device => log::write(&format!(
                    "{title} track: left out until the next segment (an app kept out of track 1 now plays on that device)"
                )),
                Some(OwnNote::LeftOut) => log::write(&format!(
                    "{title} track: pid {} left out until the next segment (an excluded app now plays on its device)",
                    c.pid
                )),
            }
        }
    }

    /// A lag worker's result for member `i`. A measurement that replaces the unmeasured
    /// lag after part of the stretch was written at it moves the write position once,
    /// so that stretch skips or repeats the step there: logged with its size.
    fn take_lag(&mut self, title: &str, i: usize, lag: Option<am::Lag>) {
        let Some(l) = lag else {
            self.asm.lag_failed(i);
            return;
        };
        if let Some(step) = self.asm.set_lag(i, l) {
            let pid = self.caps.get(i).map_or(0, |c| c.pid);
            log::write(&format!(
                "{title} track: pid {pid} measured {:.1} ms from its unmeasured place while it was being written (one skip or repeat there)",
                step * 1000.0 / RATE as f64
            ));
        }
    }

    /// One reference packet at mix position `at`, as the sum's reference is pushed.
    fn push_reference(&mut self, at: i64, frames: i64, data: Option<&[i16]>, disc: bool) {
        let mut disc = disc;
        let flags = reference_flags(&mut self.ref_gap, &mut disc, data.is_some());
        self.asm
            .push_reference(at as f64, frames as u32, flags, data);
    }
}

/// The flags of one reference packet of the sum or of an Own track. `gap`: the pacing
/// wrote synthesized silence or the pump resynced since the last packet with data
/// (set there, never here); `disc`: the device reported lost frames. Either starts a
/// new stretch at the next packet with data, which asks every member for a new lag.
/// A packet the device flags silent (`data` false) is captured audio on the same
/// clock, not a gap: taken as one, every sound after a pause asked each member to
/// measure again from its newest frame, past the onset it already held (gated join
/// test: a member's only onsets were lost, so it was never written).
fn reference_flags(gap: &mut bool, disc: &mut bool, data: bool) -> u32 {
    if data && (std::mem::take(gap) | std::mem::take(disc)) {
        am::DATA_DISCONTINUITY
    } else {
        0
    }
}

/// The lag worker: runs each measurement (tens of ms) off the pump and hands the result
/// back. Ends when the pump's sender is dropped.
fn spawn_lag_worker(
    jobs: mpsc::Receiver<am::LagJob>,
    lags: mpsc::Sender<(usize, Option<am::Lag>)>,
) {
    drop(spawn_mta("DejaVu audio lag", move || {
        while let Ok(job) = jobs.recv() {
            // A measurement that panics counts as one that found no match.
            let lag = dejavu_core::panic::contained("audio lag", || job.run()).flatten();
            if lags.send((job.member, lag)).is_err() {
                return;
            }
        }
    }));
}

/// A pid that opened a session mid-segment asks to join the sum: checked against a
/// fresh process list (`audio_route::admit_member`, which refuses every app kept out,
/// Discord, mixers and DejaVu, and splits a tree that holds one), then activated here,
/// on a worker of its own. `live.members` is updated before the capture reaches the
/// pump, so the guard watches the new tree from its first frame. An unreadable process
/// list refuses the join (fail closed).
fn spawn_join(pid: u32, live: Arc<LiveApps>, joined: mpsc::Sender<MtaSend<MemberCap>>) {
    drop(spawn_mta("DejaVu audio join", move || {
        let Some(rows) = crate::native::process_rows() else {
            return;
        };
        let k_keys = read(&live.k_keys).clone();
        // The test hook is read in test-hooks builds only; a shipped build always keeps
        // its own tree out.
        let me = match JOIN_SELF.load(Ordering::SeqCst) {
            pid if pid != u32::MAX && cfg!(any(debug_assertions, feature = "test-hooks")) => pid,
            _ => std::process::id(),
        };
        let Some(pids) = audio_route::admit_member(&[], &k_keys, &rows, me, pid) else {
            return;
        };
        for p in pids {
            // Already recorded: a member itself, or inside a member's tree.
            let members = read(&live.members).clone();
            if members
                .iter()
                .any(|m| dejavu_core::procs::pid_tree(*m, &rows).contains(&p))
            {
                continue;
            }
            match open_member(p, ACTIVATION_WAIT) {
                Ok(cap) => {
                    write(&live.members).push(p);
                    let _ = joined.send(MtaSend(cap));
                }
                Err(e) => report_member(p, &error_text(e)),
            }
        }
    }));
}

/// Reads every pending packet of one member into the assembler, each stamped on the
/// mix's timeline: `written` is the mix's next position and `timeline` its capture time.
fn read_member(c: &mut SumCap, i: usize, asm: &mut am::SumAssembler, written: i64, timeline: f64) {
    if c.dead {
        return;
    }
    let r = (|| -> Result<()> {
        loop {
            if unsafe { c.capture.GetNextPacketSize()? } == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            unsafe {
                c.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?
            };
            if frames == 0 {
                // Phantom packet: see `Pump::drain`.
                let _ = unsafe { c.capture.ReleaseBuffer(0) };
                return Ok(());
            }
            let at = written as f64 + (stamp(qpc, flags) - timeline) * RATE as f64;
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || data.is_null();
            // SAFETY: WASAPI hands over `frames` frames of our 16-bit stereo format,
            // valid until ReleaseBuffer; its buffers are at least 2-byte aligned.
            let pcm = (!silent).then(|| unsafe {
                std::slice::from_raw_parts(data as *const i16, frames as usize * CHANNELS as usize)
            });
            asm.push_member(i, at, frames, flags, pcm);
            let _ = unsafe { c.capture.ReleaseBuffer(frames) };
        }
    })();
    if let Err(e) = r {
        c.dead = true;
        report_member(c.pid, &error_text(e));
    }
}

/// Task 17': whether track 1's system part can carry DejaVu's own player, so it is
/// silent while `player::audible` holds. Not on the sum (DejaVu is never a member and
/// the reference is never written) and not for an include capture of a tree without
/// DejaVu in it; every endpoint capture (the default device, a routed device, the
/// whole-device route) and every exclude can hear it. `path` None: nothing captured.
fn player_gates_track_one(path: Option<am::Path>, sum: bool, include_holds_self: bool) -> bool {
    match path {
        _ if sum => false,
        None => false,
        Some(am::Path::ProcessLoopback { include: true, .. }) => include_holds_self,
        Some(_) => true,
    }
}

/// Whether an include capture of `pid`'s tree takes in process `me`. A process list
/// that cannot be read says yes (fail closed).
fn include_holds(pid: u32, rows: Option<&[(u32, u32, String)]>, me: u32) -> bool {
    pid == me
        || match rows {
            None => true,
            Some(rows) => dejavu_core::procs::pid_tree(pid, rows).contains(&me),
        }
}

/// Task 17': an Own track's mute while the player may be heard. A device track and an
/// Own track with a member recorded as a routed device whole record an endpoint, which
/// can carry the player; an include capture never takes DejaVu in.
fn own_hears_player(device: bool, routed: bool, audible: bool) -> bool {
    audible && (device || routed)
}

/// Logged once per change while track 1's system capture could hear the player.
const PLAYER_ON_NOTE: &str = "audio: the player is playing; track 1 holds the game only";
const PLAYER_OFF_NOTE: &str = "audio: the player stopped; track 1 is the full mix again";
/// The same when track 1 cannot hear it (the sum, an include of another app) and only
/// an extra device or a track that records a device could.
const PLAYER_ON_DEVICES_NOTE: &str =
    "audio: the player is playing; the devices that could hear it record silence";
const PLAYER_OFF_DEVICES_NOTE: &str = "audio: the player stopped; every device records again";

/// The line for a change of the player flag: `track_one` is `Pump::player_gate`,
/// `devices` whether an extra device or a track that records a device is there.
fn player_note(on: bool, track_one: bool, devices: bool) -> Option<&'static str> {
    match (track_one, devices, on) {
        (true, _, true) => Some(PLAYER_ON_NOTE),
        (true, _, false) => Some(PLAYER_OFF_NOTE),
        (false, true, true) => Some(PLAYER_ON_DEVICES_NOTE),
        (false, true, false) => Some(PLAYER_OFF_DEVICES_NOTE),
        (false, false, _) => None,
    }
}

/// One main packet's system frames as `write_frames` uses them (Task 17').
struct SystemFrames<'a> {
    /// For the Own tracks' timing reference, which is never written: always the
    /// frames as captured.
    reference: Option<&'a [u8]>,
    /// For track 1, its hold and the game tee: silence while the player gate holds.
    written: Option<&'a [u8]>,
    /// The gate took real frames out (`GameFill::gate`).
    replaced: bool,
}

/// `gated`: track 1's capture can hear the player and the player may be heard now.
fn split_system(bytes: Option<&[u8]>, gated: bool) -> SystemFrames<'_> {
    SystemFrames {
        reference: bytes,
        written: if gated { None } else { bytes },
        replaced: gated && bytes.is_some(),
    }
}

/// Whether a packet of an extra device is queued as silence: the packet says so, or
/// the player may be heard (an extra is an endpoint recorded whole, Task 17').
fn extra_packet_silent(player: bool, flags: u32, null: bool) -> bool {
    player || flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || null
}

/// The side that feeds track 1 while the player gate holds (`GameFill`): the planned
/// Game track with captures of its own. `gate`: `Pump::player_gate`; `include`: track 1
/// is an include capture (the app-only window, which holds that app alone); `held`:
/// track 1 is written out of the guard's hold, where the fill happens.
fn game_feeder(
    gate: bool,
    include: bool,
    held: bool,
    mut sides: impl Iterator<Item = (TrackKind, bool)>,
) -> Option<usize> {
    if !gate || include || !held {
        return None;
    }
    sides.position(|(kind, own)| kind == TrackKind::Game && own)
}

/// What track 1's system part is captured from (`main_source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MainSource {
    /// The process-loopback pid; 0: the default device whole.
    pid: u32,
    /// `pid`'s tree is the whole capture instead of the one part left out.
    include: bool,
    /// Whether anything is captured for it.
    system: bool,
    /// Held for the whole segment with no capture and no guard: the route has no tree
    /// to exclude. `track_one_held` reports it.
    held_whole: bool,
}

/// Track 1's system capture for `plan`: from its planned route, or from the plan's own
/// fields when there is none (the buffer's plan until P9).
fn main_source(plan: &AudioPlan) -> MainSource {
    let (pid, include, system) = match &plan.route {
        None => (plan.mix_pid, plan.mix_include, plan.system),
        // The sum is timed by the default device whole, which is captured as on the
        // endpoint route and never written.
        Some(TrackOne::Sum { .. } | TrackOne::Endpoint) => (0, false, plan.system),
        Some(TrackOne::MicOnly) => (0, false, false),
        Some(TrackOne::Exclude { root }) => (*root, false, plan.system),
        // No tree to exclude: held all segment, so nothing is captured for it.
        Some(TrackOne::FailClosed { root, .. }) => (*root, false, plan.system && *root != 0),
        Some(TrackOne::AppOnly { pid }) => (*pid, true, plan.system),
    };
    let held_whole =
        plan.system && matches!(&plan.route, Some(TrackOne::FailClosed { root: 0, .. }));
    MainSource {
        pid,
        include,
        system,
        held_whole,
    }
}

/// A live capture writing one AAC file. Dropping it stops the capture and finalizes
/// the file (1.4's `Dispose`).
pub struct AudioLoopback {
    route: String,
    tracks: TrackSet,
    client: Option<MtaSend<IAudioClient>>,
    mic_client: Option<MtaSend<IAudioClient>>,
    state: Arc<Mutex<MtaSend<Pump>>>,
    stopping: Arc<AtomicBool>,
    pump: Option<JoinHandle<()>>,
    finalized: bool,
    /// The mix guard, when the route needs one (`AudioPlan::discord_names`).
    mix_guard: Option<MixGuard>,
    /// Dropped to stop the guard thread.
    guard_stop: Option<mpsc::Sender<()>>,
    guard_thread: Option<JoinHandle<()>>,
    /// What the guard found this segment.
    guard_flags: Arc<GuardFlags>,
    /// Track 1 is the microphone alone for this whole segment: the activation cap
    /// refused its system capture (or every sum member), or the route is held with no
    /// tree to exclude (`FailClosed { root: 0 }`), which captures nothing to guard.
    failed_closed: bool,
}

impl AudioLoopback {
    /// `None` when audio capture is unavailable; the caller records silent video. The
    /// reason is logged as `audio unavailable: {msg}`. With `include_only` the pid's
    /// tree is the whole mix instead of the one part left out ("captured app audio
    /// only"). `system` off with `mic` on records the microphone alone. Never panics.
    pub fn try_start(
        path: &Path,
        pid: u32,
        include_only: bool,
        system: bool,
        mic: bool,
    ) -> Option<AudioLoopback> {
        Self::try_start_with(path, pid, include_only, system, mic, &Extras::default())
    }

    /// `try_start`, with extra output devices mixed in (see `Extras`).
    pub fn try_start_with(
        path: &Path,
        pid: u32,
        include_only: bool,
        system: bool,
        mic: bool,
        extras: &Extras,
    ) -> Option<AudioLoopback> {
        Self::try_start_plan(
            path,
            &AudioPlan::mix_only(pid, include_only, system, mic, extras),
        )
    }

    /// Starts a capture writing one stream per track of `plan.tracks`, in that order
    /// (stream `k` is track `k` in `trak` order). A multi-track file gets its
    /// `aud_<ts>.tracks` sidecar before writing begins; when the sidecar cannot be
    /// written the segment records the mix only. `None` as `try_start`. Never panics.
    pub fn try_start_plan(path: &Path, plan: &AudioPlan) -> Option<AudioLoopback> {
        match dejavu_core::panic::contained("audio start", || Self::start(path, plan)) {
            Some(Ok(a)) => Some(a),
            Some(Err(e)) => {
                // The reason must reach the log: a silent audio failure in the field is
                // undiagnosable from "my clips have no sound".
                log::write(&format!("audio unavailable: {}", error_text(e)));
                None
            }
            None => None,
        }
    }

    /// How this capture is actually wired, for the log: audio bug reports are
    /// unreadable without knowing which path a session used.
    pub fn route(&self) -> &str {
        &self.route
    }

    /// The tracks this capture writes, in stream order.
    pub fn tracks(&self) -> TrackSet {
        self.tracks.clone()
    }

    /// True once the mix guard found a Discord client that started after the route was
    /// picked: the buffer then starts the next segment early, whose route excludes it
    /// (or opens its track). A client that already ran when the route was picked never
    /// sets it, and neither does a check that could not run. Never true without a guard.
    pub fn wants_new_segment(&self) -> bool {
        self.guard_flags.hit()
    }

    /// Track 1's system part is held right now: the last guard check was `Held` or
    /// `Blind`, a fail-closed segment has not had its first check yet, the frames a
    /// hold closed are still being written, or it is closed for the whole segment (the
    /// activation cap, or a fail-closed route with no tree to exclude). A hit is not
    /// counted; it ends the segment instead.
    pub fn track_one_held(&self) -> bool {
        self.failed_closed || self.guard_flags.track_one_held(qpc_now())
    }

    /// The measured lag of each sum member's newest stretch, in frames (`None`: not
    /// measured yet, so written at `SUM_PROVISIONAL_LAG_FRAMES`); empty off the sum
    /// route. For the log and the tests.
    pub fn sum_lags(&self) -> Vec<Option<f64>> {
        com::lock(&self.state)
            .0
            .sum
            .as_ref()
            .map(|s| s.asm.lags())
            .unwrap_or_default()
    }

    /// The measured lag of each member of each Own or device track's newest stretch, in
    /// frames, with whether the track measures at all (`None`: not measured, so written
    /// at its unmeasured lag). For the log and the tests.
    pub fn own_lags(&self) -> Vec<(bool, Vec<Option<f64>>)> {
        com::lock(&self.state)
            .0
            .sides
            .iter()
            .filter_map(|s| match &s.source {
                Source::Own(o) => Some((o.calibrate, o.asm.lags())),
                _ => None,
            })
            .collect()
    }

    /// The extra devices this capture opened, by name, for the log and the tests.
    pub fn extra_names(&self) -> Vec<String> {
        com::lock(&self.state)
            .0
            .extras
            .iter()
            .map(|e| e.name.clone())
            .collect()
    }

    /// The opened extras that have since fallen silent for the rest of the segment
    /// (keep-out recheck, default switch), by name, for the tests.
    pub fn muted_extras(&self) -> Vec<String> {
        com::lock(&self.state)
            .0
            .extras
            .iter()
            .filter(|e| e.mixer.muted())
            .map(|e| e.name.clone())
            .collect()
    }

    fn start(path: &Path, plan: &AudioPlan) -> Result<AudioLoopback> {
        mf::ensure_started()?;
        let began = Instant::now();
        let sum_members: Option<Vec<u32>> = match &plan.route {
            Some(TrackOne::Sum { members }) if plan.system => Some(members.clone()),
            _ => None,
        };
        let MainSource {
            pid,
            include: include_only,
            system,
            held_whole,
        } = main_source(plan);
        let mic = plan.mic;
        // The side tracks follow the setting, whatever track 1's route does.
        let side_system = plan.system;
        let wanted = &plan.extras;
        // Every session read of this segment comes from the watcher's snapshots.
        let sessions = session_reader(&plan.live);
        if plan.system {
            let _ = sessions.first_snapshot(FIRST_SNAPSHOT_WAIT);
        }

        // Device first, writer last: activation is the step that fails on machines with
        // no working endpoint, and creating the sink writer before it leaked one writer
        // plus one locked zero-byte aud_*.mp4 per segment, forever, on those boxes.
        let mut route;
        let mut client = None;
        let mut capture = None;
        let mut extras = Vec::new();
        let mut guard = None;
        let mut main_hears = MainHears::Endpoint;
        let mut mix_vad = false;
        // Track 1's process-loopback capture, `Some(include)`, for the sidecar's route.
        let mut loopback: Option<bool> = None;
        let mut failed_closed = held_whole;
        // Task 17': track 1's system part is silent while the player may be heard.
        let mut player_gate = false;
        // The endpoint track 1 records whole, if any: never a device track too.
        let mut main_device: Option<String> = None;
        // Task 15': an exclude-route segment whose kept-out app plays only on other
        // devices records the default device whole, which a virtual mixer's re-render
        // of those devices never reaches.
        let whole = match &plan.route {
            Some(TrackOne::Exclude { root }) if system && !include_only && pid > 0 => {
                whole_endpoint_for(*root, &plan.live, &sessions, &wanted.devices)
            }
            _ => None,
        };
        if whole.is_none() && system && !include_only {
            // Another route for track 1: the note is said again when the whole route
            // comes back.
            let _ = changed_note(&UNHEARD_NOTE, String::new());
        }
        let whole_id = whole.as_ref().map(|w| w.id.clone());
        let pid = if whole.is_some() { 0 } else { pid };
        // The extras of a whole-device segment: a device a mixer plays on carries its
        // re-render of the kept-out app, so it is kept out as that app is.
        let whole_wanted;
        let wanted = match &whole {
            Some(_) => {
                let mut w = wanted.clone();
                w.keep_out
                    .extend(audio_route::VIRTUAL_MIXERS.iter().map(|m| m.to_string()));
                whole_wanted = w;
                &whole_wanted
            }
            None => wanted,
        };
        if system {
            // Per-app routing (SteelSeries Sonar/GG, Windows' per-app output devices)
            // moves the app's session to its own endpoint, where the process-loopback
            // virtual device hears NOTHING. The endpoint hosting the app's session is the
            // truth: on routed setups its mix IS the app, and only when the app shares
            // the default device is the include-tree VAD both correct and necessary.
            let session = if pid > 0 && include_only {
                find_session_device(pid, &sessions)?
            } else {
                None
            };
            let chosen = am::choose_route(pid, include_only, true, session.as_ref().map(|s| s.1));
            // The endpoint the main stream hears, so an extra that is the same one is not
            // mixed in twice.
            let mut main_device_id = default_render_id();
            main_hears = match chosen.path {
                Some(am::Path::ProcessLoopback { include: true, .. }) => {
                    MainHears::AppOnEveryDevice
                }
                Some(am::Path::ProcessLoopback { include: false, .. }) => {
                    MainHears::EveryDeviceMinusExcluded
                }
                _ => MainHears::Endpoint,
            };
            count_activation(TrackKind::Mix);
            mix_vad = matches!(chosen.path, Some(am::Path::ProcessLoopback { .. }));
            loopback = match chosen.path {
                Some(am::Path::ProcessLoopback { include, .. }) => Some(include),
                _ => None,
            };
            let holds_self = match chosen.path {
                Some(am::Path::ProcessLoopback { pid, include: true }) => include_holds(
                    pid,
                    crate::native::process_rows().as_deref(),
                    std::process::id(),
                ),
                _ => false,
            };
            player_gate = player_gates_track_one(chosen.path, sum_members.is_some(), holds_self);
            let c = match chosen.path {
                Some(am::Path::RoutedDevice) => match &session {
                    Some((device, _)) => {
                        main_device_id = device_id(device);
                        Some(activate_device(device)?)
                    }
                    None => return Err(E_POINTER.into()),
                },
                Some(am::Path::ProcessLoopback { pid, include }) => {
                    match activate_process_loopback(pid, include, ACTIVATION_WAIT) {
                        Ok(c) => Some(c),
                        // At the cap nothing new activates for the rest of the session.
                        // Track 1 fails closed (the microphone alone) and the segment
                        // keeps its microphone and its other tracks, instead of losing
                        // all audio from here on.
                        Err(e) if activation_capped(&e) => None,
                        Err(e) => return Err(e),
                    }
                }
                Some(am::Path::DefaultEndpoint) | None => match &whole {
                    // The device the choice was made for, so the guard watches the one
                    // the capture hears.
                    Some(w) => {
                        main_device_id = Some(w.id.clone());
                        main_hears = ad::main_hears_of(am::MixRoute::DefaultEndpointWhole);
                        Some(activate_device(&w.device)?)
                    }
                    None => Some(activate_default(eRender)?),
                },
            };
            drop(session);
            if !matches!(chosen.path, Some(am::Path::ProcessLoopback { .. })) {
                main_device.clone_from(&main_device_id);
            }
            route = chosen.label;
            if let Some(w) = &whole {
                route = w.label.clone();
            } else if plan.route.is_some() && !plan.route_label.is_empty() {
                route = plan.route_label.clone();
            } else if let Some(m) = &sum_members {
                route = format!(
                    "system mix as a sum of {} app capture{}, timed by the default device",
                    m.len(),
                    if m.len() == 1 { "" } else { "s" }
                );
            }
            match c {
                Some(c) => {
                    capture = Some(initialize_capture(&c, chosen.flags)?);
                    client = Some(c);
                }
                None => {
                    failed_closed = true;
                    route.push_str("; failed closed at the activation cap, microphone only");
                }
            }
            // An extra device is recorded whole and would carry the apps kept out into
            // the sum, and nothing is mixed into a track 1 that failed closed.
            if sum_members.is_none() && !failed_closed {
                let (opened, suffix, watching) = open_extras(
                    wanted,
                    main_device_id.as_deref(),
                    main_hears,
                    pid,
                    &sessions,
                );
                extras = opened;
                guard = watching;
                route.push_str(&suffix);
            }
        } else {
            route = am::choose_route(pid, include_only, false, None).label;
            // A planned route that captures nothing says why (held, or microphone only).
            if plan.route.is_some() && !plan.route_label.is_empty() {
                route = plan.route_label.clone();
            }
        }

        let mut mic_client = None;
        let mut mic_capture = None;
        let mut ring = None;
        if mic {
            count_activation(TrackKind::Mic);
            let opened = activate_default(eCapture).and_then(|c| {
                let cap = initialize_capture(&c, am::mic_flags())?;
                Ok((c, cap))
            });
            match opened {
                Ok((c, cap)) => {
                    mic_client = Some(c);
                    mic_capture = Some(cap);
                    ring = Some(MicRing::new());
                    if system {
                        route.push_str(" + microphone");
                    }
                }
                // The mic is the extra: a missing one, or Windows' privacy switch denying
                // desktop apps, must not cost the clip its game audio.
                Err(e) if system => {
                    log::write(&format!("microphone unavailable: {}", error_text(e)));
                }
                Err(e) => return Err(e),
            }
        }

        // The tracks: the mix first, always. The sidecar is in place before the
        // optional sources open and before writing begins.
        let mut tracks = plan.tracks.clone();
        if !tracks.contains_kind(TrackKind::Mix) {
            tracks.insert(Track::mix());
        }
        let mut sidecar = SidecarGuard(None);
        // The route travels in the sidecar, so a Mix-alone segment on a process-loopback
        // track 1 gets one too (no sidecar reads as the endpoint route).
        let sidecar_route =
            RouteKind::of_capture(sum_members.is_some(), loopback, capture.is_some());
        if tracks.len() == 1 && tracks::sidecar_wanted(1, sidecar_route) {
            if let Err(e) =
                write_sidecar(path, &tracks, sidecar_route, false).map(|p| sidecar.0 = Some(p))
            {
                // The mix is recorded either way; only the route's move in remux is lost.
                log::write(&format!(
                    "audio: could not write the route ({e}); this segment keeps its capture timing"
                ));
            }
        } else if tracks.len() > 1 {
            match write_sidecar(path, &tracks, sidecar_route, true) {
                Ok(p) => sidecar.0 = Some(p),
                Err(e) => {
                    log::write(&format!(
                        "audio: could not write the track list ({e}); this segment records the mix only"
                    ));
                    tracks = TrackSet::default();
                    tracks.insert(Track::mix());
                }
            }
        }
        let reference_tee = sum_members.is_some() && SUM_REFERENCE_TEE.load(Ordering::SeqCst);
        let game_is_window = if plan.route.is_some() {
            plan.game_roots == [pid]
        } else {
            plan.game_pid == pid
        };
        let game_tee = reference_tee || (system && include_only && pid != 0 && game_is_window);
        // An Own capture of a routed device whole is checked for every app kept out of
        // track 1 (and Discord, always), not only the `audioExclude` names.
        let own_keep_out = routed_keep_out(&read(&plan.live.k_keys));
        let feed = Feed::Watched(read(&plan.live.sessions).clone(), Arc::clone(&plan.live));
        // Every capture that is its own activation (the side tracks', the Own tracks'
        // roots and the sum's members) opens at once, each on its own worker with the
        // whole budget: one that hangs costs only itself.
        let mut jobs: Vec<Box<dyn FnOnce() -> Opened + Send>> = Vec::new();
        let mut side_jobs: Vec<SideJob> = Vec::new();
        for t in tracks.iter().skip(1) {
            let job = match side_want(plan, t, game_tee) {
                SideWant::Legacy(side_pid) => {
                    let keep_out = match t.kind {
                        TrackKind::Game => wanted.keep_out.clone(),
                        _ => Vec::new(),
                    };
                    let (t, sessions) = (t.clone(), sessions.clone());
                    jobs.push(Box::new(move || {
                        Opened::Side(open_side(
                            &t,
                            side_pid,
                            side_system,
                            began,
                            mix_vad,
                            &keep_out,
                            sessions,
                        ))
                    }));
                    SideJob::Legacy(jobs.len() - 1)
                }
                SideWant::Own(roots, keys) => {
                    let mut at = Vec::with_capacity(roots.len());
                    for root in roots.iter().copied() {
                        let (t, keep_out) = (t.clone(), own_keep_out.clone());
                        let (all, feed) = (roots.clone(), feed.clone());
                        jobs.push(Box::new(move || {
                            Opened::Own(open_capture(
                                &t,
                                root,
                                side_system,
                                began,
                                &keep_out,
                                &all,
                                &feed,
                            ))
                        }));
                        at.push(jobs.len() - 1);
                    }
                    SideJob::Own(roots, keys, at)
                }
                SideWant::Device(id) => SideJob::Device(id),
                SideWant::Tee | SideWant::MixCopy | SideWant::Silent => SideJob::None,
            };
            side_jobs.push(job);
        }
        let first_member = jobs.len();
        for m in sum_members.iter().flatten().copied() {
            jobs.push(Box::new(move || {
                Opened::Member(open_member(
                    m,
                    TRACKS_START_BUDGET.saturating_sub(began.elapsed()),
                ))
            }));
        }
        let mut opened = if jobs.is_empty() {
            Vec::new()
        } else {
            open_all(jobs, began + TRACKS_START_BUDGET + OPEN_GRACE)
        };
        let mut members = Vec::new();
        let mut members_capped = false;
        for (k, m) in sum_members.iter().flatten().enumerate() {
            match opened[first_member + k].take() {
                Some(Opened::Member(Ok(c))) => members.push(c),
                Some(Opened::Member(Err(e))) => {
                    members_capped |= activation_capped(&e);
                    report_member(*m, &error_text(e));
                }
                _ => report_member(*m, "audio start took too long"),
            }
        }
        // The cap left the sum without a single member, and no join can add one this
        // session: track 1 is the microphone alone, and says so.
        if members_capped && members.is_empty() && !failed_closed {
            failed_closed = true;
            route.push_str("; failed closed at the activation cap, microphone only");
        }
        for key in &plan.lost_roots {
            report_lost_root(key);
        }
        for title in &plan.no_slot {
            report_no_slot(title);
        }
        // Track 1's system capture is the Own tracks' timing reference.
        let reference = capture.is_some();
        // Task 16': the devices the other tracks record whole, as `(id, title)`, so a
        // device track never records one of them again. The device tracks open in a
        // second pass, at once and each on its own worker like the first, inside what
        // is left of the same budget: an endpoint whose activation hangs costs only
        // its own track.
        let titles: Vec<&str> = tracks.iter().skip(1).map(|t| t.title.as_str()).collect();
        let recorded = recorded_devices(&titles, &side_jobs, &opened);
        let default_id = if plan.devices.is_empty() {
            None
        } else {
            default_render_id()
        };
        let mut device_ids: Vec<String> = Vec::new();
        let mut device_plan: VecDeque<DeviceOpen> = VecDeque::new();
        let mut device_jobs: Vec<Box<dyn FnOnce() -> DeviceOpened + Send>> = Vec::new();
        for job in &side_jobs {
            let SideJob::Device(id) = job else {
                continue;
            };
            let skip = ad::device_track_skip(
                id,
                default_id.as_deref(),
                main_device.as_deref(),
                &recorded,
                &device_ids,
            );
            device_ids.push(id.clone());
            device_plan.push_back(match skip {
                Some(why) => Err(why),
                None => {
                    let id = id.clone();
                    let feed = Feed::Watched(Some(sessions.clone()), Arc::clone(&plan.live));
                    device_jobs.push(Box::new(move || {
                        open_device_track(&id, side_system, began, &feed)
                    }));
                    Ok(device_jobs.len() - 1)
                }
            });
        }
        let mut device_opened = if device_jobs.is_empty() {
            Vec::new()
        } else {
            open_all(device_jobs, began + TRACKS_START_BUDGET + OPEN_GRACE)
        };
        let mut side_roots: Vec<Vec<u32>> = Vec::new();
        let mut sides = Vec::new();
        let mut labels = vec![String::from("Mix")];
        for (t, job) in tracks.iter().skip(1).zip(side_jobs) {
            let (source, label) = match (t.kind, job) {
                (_, SideJob::Legacy(j)) => match opened[j].take() {
                    Some(Opened::Side((source, label, _))) => (source, label),
                    _ => {
                        report_side(&t.title, "skipped: audio start took too long");
                        (Source::Silence, format!("{} (skipped)", t.title))
                    }
                },
                (_, SideJob::Own(roots, keys, at)) => {
                    let calibrate = own_calibrates(t.kind, plan.route.as_ref(), reference);
                    let (mut caps, mut guards, mut unmeasured) =
                        (Vec::new(), Vec::new(), Vec::new());
                    let mut failed = None;
                    for (root, j) in roots.iter().copied().zip(at) {
                        match opened[j].take() {
                            Some(Opened::Own(Ok(c))) => {
                                unmeasured.push(unmeasured_member_lag(calibrate, c.vad, mix_vad));
                                guards.push(c.guard);
                                caps.push(SumCap {
                                    pid: root,
                                    client: c.client,
                                    capture: c.capture,
                                    dead: false,
                                });
                            }
                            Some(Opened::Own(Err(why))) => failed = Some(why.label(&t.title)),
                            _ => failed = Some(OpenFail::Skipped.label(&t.title)),
                        }
                    }
                    if caps.is_empty() {
                        let label = failed.unwrap_or_else(|| format!("{} (silent)", t.title));
                        (Source::Silence, label)
                    } else {
                        let pids: Vec<String> = caps.iter().map(|c| c.pid.to_string()).collect();
                        let label = format!(
                            "{} (pid{} {})",
                            t.title,
                            if pids.len() == 1 { "" } else { "s" },
                            pids.join("+")
                        );
                        let (jobs_tx, jobs_rx) = mpsc::channel();
                        let (lags_tx, lags_rx) = mpsc::channel();
                        if calibrate {
                            spawn_lag_worker(jobs_rx, lags_tx);
                        }
                        // Only a track with a capture is watched: the guard and the
                        // hold run for side tracks that can hear something.
                        side_roots.push(roots);
                        let routed = guards.iter().any(Option::is_some);
                        let own = OwnTrack {
                            asm: side_assembler(&unmeasured),
                            caps,
                            guards,
                            routed,
                            calibrate,
                            keys,
                            hit: side_roots.len() - 1,
                            mute: SideMute::default(),
                            ref_gap: false,
                            jobs: jobs_tx,
                            lags: lags_rx,
                            out: Vec::new(),
                            device: false,
                            blind: false,
                        };
                        (Source::Own(Box::new(own)), label)
                    }
                }
                (_, SideJob::Device(_)) => {
                    let open = device_plan
                        .pop_front()
                        .map(|open| open.map(|j| device_opened.get_mut(j).and_then(Option::take)));
                    match open {
                        // Every device job has its entry; fail closed without one.
                        None => (Source::Silence, format!("{} (silent)", t.title)),
                        Some(Err(why)) => (Source::Silence, skipped_device_label(&t.title, &why)),
                        // The endpoint did not open in time; its worker ends on its own.
                        Some(Ok(None)) => (Source::Silence, OpenFail::Skipped.label(&t.title)),
                        Some(Ok(Some(got))) => match got {
                            Err(why) => (Source::Silence, why.label(&t.title)),
                            Ok((c, blind)) => {
                                // On the exclude route track 1 hears this device too,
                                // so its lag is measured there (the 3 ms bar); on the
                                // others both are endpoint captures, placed by stamp.
                                let heard = ad::device_track_in_track_one(main_hears);
                                if heard {
                                    report_side(
                                        &t.title,
                                        "is in track 1 too: track 1 hears every device but the apps kept out of it",
                                    );
                                }
                                let calibrate = heard && reference;
                                let (jobs_tx, jobs_rx) = mpsc::channel();
                                let (lags_tx, lags_rx) = mpsc::channel();
                                if calibrate {
                                    spawn_lag_worker(jobs_rx, lags_tx);
                                }
                                side_roots.push(Vec::new());
                                let own = OwnTrack {
                                    asm: side_assembler(&[unmeasured_member_lag(
                                        calibrate, false, mix_vad,
                                    )]),
                                    caps: vec![SumCap {
                                        pid: 0,
                                        client: c.client,
                                        capture: c.capture,
                                        dead: false,
                                    }],
                                    guards: vec![c.guard],
                                    routed: false,
                                    calibrate,
                                    keys: Vec::new(),
                                    hit: side_roots.len() - 1,
                                    mute: SideMute::default(),
                                    ref_gap: false,
                                    jobs: jobs_tx,
                                    lags: lags_rx,
                                    out: Vec::new(),
                                    device: true,
                                    blind,
                                };
                                (Source::Own(Box::new(own)), format!("{} (device)", t.title))
                            }
                        },
                    }
                }
                (TrackKind::MixCopy, SideJob::None) => (Source::MixTee, t.title.clone()),
                (TrackKind::Game, SideJob::None) => {
                    let game = plan.game_roots.first().copied().unwrap_or(plan.game_pid);
                    (Source::SystemTee, format!("Game (pid {game})"))
                }
                (TrackKind::Mic, SideJob::None) if ring.is_some() => {
                    (Source::MicTee, t.title.clone())
                }
                (TrackKind::Mic, SideJob::None) => {
                    (Source::Silence, format!("{} (unavailable)", t.title))
                }
                // A Device track with no endpoint in the plan, or anything else with
                // no source.
                _ => (Source::Silence, format!("{} (silent)", t.title)),
            };
            labels.push(label);
            sides.push(Side {
                title: t.title.clone(),
                stream: 0,
                clock: TrackClock::default(),
                source,
            });
        }
        let side_hits: Arc<Vec<AtomicBool>> =
            Arc::new(side_roots.iter().map(|_| AtomicBool::new(false)).collect());
        if tracks.len() > 1 {
            route.push_str("; tracks ");
            route.push_str(&labels.join(", "));
        }

        // Same throttling opt-out as every other writer in the app: the resync path
        // can burst a second of silence at a time.
        let attrs = mf::sink_writer_attrs(false, None, false);
        let writer: IMFSinkWriter =
            unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)? };
        let ch = CHANNELS as u32;
        let bits = BITS_PER_SAMPLE as u32;
        let aac = mf::create_audio_type(&MFAudioFormat_AAC, RATE, ch, bits, 24000, 0)?;
        let pcm = mf::create_audio_type(
            &MFAudioFormat_PCM,
            RATE,
            ch,
            bits,
            BYTES_PER_SEC,
            BLOCK_ALIGN as u32,
        )?;
        // One stream per track, all declared before BeginWriting; AddStream order is
        // `trak` order.
        let stream = unsafe { writer.AddStream(&aac)? };
        unsafe { writer.SetInputMediaType(stream, &pcm, None)? };
        for side in &mut sides {
            side.stream = unsafe { writer.AddStream(&aac)? };
            unsafe { writer.SetInputMediaType(side.stream, &pcm, None)? };
        }
        unsafe { writer.BeginWriting()? };

        if let Some(c) = &client {
            unsafe { c.Start()? };
        }
        if let Some(c) = &mic_client {
            unsafe { c.Start()? };
        }
        for side in &mut sides {
            if let Source::Own(o) = &mut side.source {
                for c in &mut o.caps {
                    if let Err(err) = unsafe { c.client.Start() } {
                        // One root that will not start costs only its own sound.
                        report_side(&side.title, &format!("unavailable: {}", error_text(err)));
                        c.dead = true;
                    }
                }
                continue;
            }
            let Source::Capture(c) = &side.source else {
                continue;
            };
            if let Err(err) = unsafe { c.client.Start() } {
                // An optional track never costs the clip its mix.
                report_side(&side.title, &format!("unavailable: {}", error_text(err)));
                side.source = Source::Silence;
            }
        }
        for e in &mut extras {
            if let Err(err) = unsafe { e.client.Start() } {
                // An extra never costs the clip its main audio.
                e.dead = true;
                log::write(&format!(
                    "extra audio device {} would not start: {}",
                    e.name,
                    error_text(err)
                ));
            }
        }
        // Process loopback hears every device: a default switch to a ticked device moves
        // sound the extra already records into the main stream too.
        let watch = (main_hears.every_device() && !extras.is_empty())
            .then(|| enumerator().ok())
            .flatten()
            .map(|e| DefaultWatch {
                last: default_id_of(&e),
                enumerator: e,
                checked: Instant::now(),
            });

        // Every route that hears more than one app's tree can hear a Discord started
        // after this point; only an include capture of a non-Discord app cannot (the
        // buffer never includes a Discord pid).
        let guard_flags = Arc::new(GuardFlags::default());
        let mix_guard = match &plan.route {
            None => (system && !(include_only && pid > 0) && !plan.discord_names.is_empty()).then(
                || MixGuard {
                    names: plan.discord_names.clone(),
                    root: pid,
                    route: None,
                    live: Arc::clone(&plan.live),
                    side_roots: Vec::new(),
                    side_hits: Arc::default(),
                    whole: None,
                },
            ),
            // A planned route is always watched: an app can be turned off mid-segment,
            // and the sum is written out of the guard's hold. The same check keeps the
            // Own tracks' captures free of apps kept out, also when track 1 itself
            // captures nothing (microphone only, or held all segment).
            Some(r) => (system || !side_roots.is_empty()).then(|| MixGuard {
                names: Vec::new(),
                root: pid,
                route: Some(r.clone()),
                live: Arc::clone(&plan.live),
                side_roots: side_roots.clone(),
                side_hits: Arc::clone(&side_hits),
                whole: whole_id.clone(),
            }),
        };
        // A fail-closed segment is held from its first frame: the first check has not
        // run yet, and a clear one later says nothing about the frames before it.
        if matches!(&plan.route, Some(TrackOne::FailClosed { .. })) {
            guard_flags.start_held();
        }
        let hold = mix_guard.as_ref().map(|_| MixHold {
            from: 0,
            sys: VecDeque::new(),
            mic: VecDeque::new(),
            flags: Arc::clone(&guard_flags),
            closed_to: 0,
            out: Vec::new(),
        });

        // The live channel follows the segment: the guard reads the members per check,
        // and a pid posted on `join_tx` reaches this pump (or nobody, off the sum route).
        let (join_tx, join_rx) = mpsc::channel::<u32>();
        *write(&plan.live.members) = sum_members.clone().unwrap_or_default();
        *com::lock(&plan.live.join_tx) = sum_members.is_some().then_some(join_tx);
        let sum = sum_members.as_ref().map(|_| {
            let (jobs, jobs_rx) = mpsc::channel();
            let (lags_tx, lags) = mpsc::channel();
            spawn_lag_worker(jobs_rx, lags_tx);
            let (joined_tx, joined_rx) = mpsc::channel();
            let caps: Vec<SumCap> = members
                .into_iter()
                .map(|m| {
                    let started = unsafe { m.client.Start() };
                    if let Err(e) = &started {
                        report_member(m.pid, &error_text(e.clone()));
                    }
                    SumCap {
                        pid: m.pid,
                        client: m.client,
                        capture: m.capture,
                        dead: started.is_err(),
                    }
                })
                .collect();
            let mut asm = am::SumAssembler::new(caps.len());
            asm.set_provisional(SUM_PROVISIONAL_LAG_FRAMES as f64);
            SumState {
                asm,
                caps,
                ref_gap: false,
                out: Vec::new(),
                jobs,
                lags,
                join_rx,
                joined_tx,
                joined_rx,
                live: Arc::clone(&plan.live),
            }
        });

        let copy_side = sides
            .iter()
            .position(|s| matches!(s.source, Source::MixTee));
        // Task 17': the Game track feeds track 1 while the player gate holds.
        let game_side = game_feeder(
            player_gate,
            include_only,
            hold.is_some(),
            tracks
                .iter()
                .skip(1)
                .zip(&sides)
                .map(|(t, s)| (t.kind, matches!(&s.source, Source::Own(o) if !o.device))),
        );
        let state = Arc::new(Mutex::new(MtaSend(Pump {
            writer,
            stream,
            capture,
            mic_capture,
            ring,
            mix: Vec::new(),
            mic_in: Vec::new(),
            written: 0,
            base: 0,
            synth: 0,
            device_error_logged: false,
            mic_error_logged: false,
            clock: Instant::now(),
            extras,
            main_next_time: f64::NAN,
            timeline: qpc_now(),
            main_hears,
            watch,
            guard,
            sessions,
            sides,
            tee: Vec::new(),
            mic_copy: Vec::new(),
            side_shift: ShiftCarry::default(),
            hold,
            sum,
            main_discontinuity: false,
            copy_side,
            live: Arc::clone(&plan.live),
            side_hits,
            own_ref: Vec::new(),
            own_disc: false,
            player_gate,
            player_on: false,
            game_side,
            fill: GameFill::default(),
        })));
        let stopping = Arc::new(AtomicBool::new(false));
        let pump = {
            let state = Arc::clone(&state);
            let stopping = Arc::clone(&stopping);
            spawn_mta("DejaVu audio pump", move || run_pump(&state, &stopping))
        };
        let (guard_stop, guard_thread) = match &mix_guard {
            Some(g) => {
                let (tx, h) = spawn_mix_guard(g.clone(), Arc::clone(&guard_flags));
                (Some(tx), Some(h))
            }
            None => (None, None),
        };

        // Started: the sidecar belongs to the file from here on.
        sidecar.0 = None;
        Ok(AudioLoopback {
            route,
            tracks,
            client: client.map(MtaSend),
            mic_client: mic_client.map(MtaSend),
            state,
            stopping,
            pump: Some(pump),
            finalized: false,
            mix_guard,
            guard_stop,
            guard_thread,
            guard_flags,
            failed_closed,
        })
    }
}

impl Drop for AudioLoopback {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        self.stopping.store(true, Ordering::SeqCst);
        // The guard thread ends on the dropped sender; it is never waited on for long.
        drop(self.guard_stop.take());
        if let Some(h) = self.guard_thread.take() {
            let deadline = Instant::now() + GUARD_JOIN;
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }

        let pump = self.pump.take();
        let deadline = Instant::now() + PUMP_JOIN;
        let stopped = match &pump {
            Some(h) => {
                while !h.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                h.is_finished()
            }
            None => true,
        };
        if !stopped {
            // The pump is wedged inside a call to a dead device; finalizing or releasing
            // the writer under it is an access violation waiting to happen. A bounded,
            // logged leak beats a crash.
            log::write("audio pump did not stop; abandoning this audio segment");
            std::mem::forget(pump);
            std::mem::forget(Arc::clone(&self.state));
            std::mem::forget(self.client.take());
            std::mem::forget(self.mic_client.take());
            return;
        }
        if let Some(h) = pump {
            let _ = h.join();
        }

        let mut guard = com::lock(&self.state);
        let p = &mut guard.0;
        // Without system audio every frame is synthesized by design; nothing to report.
        if let Some(percent) = am::silence_report(p.synth, p.written, p.capture.is_some()) {
            log::write(&format!(
                "audio was {percent}% synthesized silence this segment"
            ));
        }

        let finish = (|| -> Result<()> {
            if let Some(c) = &self.client {
                let _ = unsafe { c.0.Stop() };
            }
            if let Some(c) = &self.mic_client {
                let _ = unsafe { c.0.Stop() };
            }
            for side in &p.sides {
                if let Source::Capture(c) = &side.source {
                    let _ = unsafe { c.client.Stop() };
                }
            }
            for e in &p.extras {
                // HRESULT only; a vanished device just reports an error.
                let _ = unsafe { e.client.Stop() };
                if e.mixer.dropped_frames() > 0 {
                    log::write(&format!(
                        "extra audio device {}: {} ms trimmed this segment",
                        e.name,
                        e.mixer.dropped_frames() * 1000 / RATE as u64
                    ));
                }
            }
            // The last packets are read under the player flag as it is now.
            p.note_player();
            p.drain(true)?;
            p.drain(false)?;
            let waited = p
                .sum
                .as_ref()
                .is_some_and(|s| s.caps.iter().any(|c| !c.dead));
            p.finish_sum();
            p.finish_own(waited);
            p.drain_sides()?;
            // The held parts of track 1 and of the Own tracks are written now, after one
            // last check, so the second since the guard's last one cannot carry a new
            // Discord in either. A last check that cannot run leaves the held part of
            // track 1 without its system audio and every side track silent (blind sets
            // every side hit). After a track 1 hit the check still runs for the side
            // tracks.
            if let Some(g) = &self.mix_guard
                && (!self.guard_flags.hit() || !g.side_roots.is_empty())
            {
                let check = g.check();
                if !self.guard_flags.hit() {
                    self.guard_flags.record(check);
                }
            }
            // The same for every device a track records whole (a device track, a routed
            // Own member): one last keep-out check of its sessions, whatever the age of
            // the one before, closes the whole held tail when an app kept out is there
            // now or the check cannot answer.
            p.last_device_checks();
            p.refresh_own_mutes();
            // Every track ends where the mix does.
            p.level_sides()?;
            p.flush_hold(0)?;
            for side in &p.sides {
                if let Source::Capture(c) = &side.source
                    && c.dropped > 0
                {
                    log::write(&format!(
                        "{} track: {} ms dropped this segment (held too long behind the mix)",
                        side.title,
                        c.dropped * 1000 / RATE as u64
                    ));
                }
            }
            unsafe { p.writer.Finalize() }
        })();
        // A torn-down device mid-capture: the file holds whatever was written.
        let _ = finish;
        // The pump state (writer, capture services) and the clients release as the
        // fields drop.
    }
}

/// Everything the pump thread touches. Pump thread only while it runs; `Drop` takes
/// it back after the join.
struct Pump {
    writer: IMFSinkWriter,
    stream: u32,
    capture: Option<IAudioCaptureClient>,
    mic_capture: Option<IAudioCaptureClient>,
    /// Interleaved mic samples not yet mixed; `Some` exactly when the mic opened.
    ring: Option<MicRing>,
    mix: Vec<i16>,
    mic_in: Vec<i16>,
    written: i64,
    base: i64,
    synth: i64,
    device_error_logged: bool,
    mic_error_logged: bool,
    clock: Instant,
    /// Extra output devices, each drift-corrected to this stream (1.5, #11).
    extras: Vec<Extra>,
    /// Capture time (QPC seconds) of the next main-stream frame written, from the main
    /// packets' own stamps; NaN when the route gives none. Extras are held a fixed
    /// delay behind it.
    main_next_time: f64,
    /// Capture time (QPC seconds) of mix position `written`: the mix packets' own
    /// stamps where they have them, carried on by every frame written (synthesized
    /// silence too) and started at the pump's start. Side packets are placed by it.
    timeline: f64,
    main_hears: MainHears,
    watch: Option<DefaultWatch>,
    guard: Option<ExtraGuard>,
    /// The session watcher's snapshots, for the extras' keep-out check.
    sessions: SnapshotReader,
    /// The tracks after the mix, in stream order.
    sides: Vec<Side>,
    /// The system frames of the last mix write, before the mic and extras.
    tee: Vec<i16>,
    /// The mic samples the last mix write consumed.
    mic_copy: Vec<i16>,
    /// Frames the mix's stamp map has moved by and the side captures have not yet
    /// followed (`restamp_sides`).
    side_shift: ShiftCarry,
    /// Track 1 held for the mix guard; `None` when no guard runs.
    hold: Option<MixHold>,
    /// The sum route's members and assembler; `None` on every other route. With it,
    /// `capture` is the reference (the default device whole) and `hold` is always there.
    sum: Option<SumState>,
    /// The main capture flagged lost frames since the last write.
    main_discontinuity: bool,
    /// The side that is the Mix copy (`Source::MixTee`), written with stream 0.
    copy_side: Option<usize>,
    /// The buffer's live channel: `muted` is read once a tick for the Own tracks.
    live: Arc<LiveApps>,
    /// The guard's findings per Own track (`OwnTrack::hit`).
    side_hits: Arc<Vec<AtomicBool>>,
    /// Track 1's system frames of the last write, as the Own tracks' reference.
    own_ref: Vec<i16>,
    /// The main capture flagged lost frames since the Own tracks' last reference.
    own_disc: bool,
    /// Task 17': track 1's system capture can hear DejaVu's player
    /// (`player_gates_track_one`).
    player_gate: bool,
    /// `player::audible` as read at the start of this tick (`note_player`), before any
    /// packet is read: every packet that can hold the player's sound is read in a tick
    /// that saw it. While it holds, track 1's system part (when `player_gate`), every
    /// extra device and every track that records an endpoint get silence.
    player_on: bool,
    /// The side whose frames track 1 holds while the gate is on (`game_feeder`).
    game_side: Option<usize>,
    /// The gated frames in the hold and the Game track's frames for them.
    fill: GameFill,
}

/// One track after the mix.
struct Side {
    title: String,
    stream: u32,
    clock: TrackClock,
    source: Source,
}

/// Where a side track's frames come from.
enum Source {
    /// Written with the mix: its system frames before the mic and extras are mixed in.
    SystemTee,
    /// Written with the mix: the mic samples it consumed.
    MicTee,
    /// Written with the mix: silence (no source, or one that failed).
    Silence,
    /// Its own capture, paced against the mix.
    Capture(Box<SideCapture>),
    /// The Mix copy: written with stream 0, frame for frame, wherever stream 0 is.
    MixTee,
    /// An Own track (`OwnTrack`), written `GUARD_HOLD` behind the mix.
    Own(Box<OwnTrack>),
}

/// An optional track's own loopback capture. Pump thread only after construction.
struct SideCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Interleaved samples captured and not yet written (held back while the track is
    /// ahead of the mix).
    pending: VecDeque<i16>,
    /// Mix-timeline position of the first held frame; meaningful once `anchored`.
    start: i64,
    /// A packet has been placed since the start or the last resync.
    anchored: bool,
    /// Frames this source's stamps run late against the mix's (`VAD_STAMP_LAG_FRAMES`
    /// when only this side is a process-loopback capture, negative when only the mix
    /// is, 0 when both are of one kind).
    lag: i64,
    /// Frames cut this segment: held past `SIDE_HOLD_MAX_FRAMES`, late past silence
    /// already written, or held for time the mix lost (`restamp`).
    dropped: u64,
    /// The routed Game track's Discord re-check; `None` elsewhere.
    guard: Option<SideGuard>,
}

/// One extra render endpoint, loopback-captured whole and mixed in through its own
/// drift corrector. Pump thread only after construction.
struct Extra {
    id: String,
    name: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    mixer: DriftMixer,
    /// Unplugged or restarted mid-segment: its calls only fail from here on, and the
    /// next segment looks for it afresh.
    dead: bool,
}

/// Polls the default output device while an extra could end up doubled.
struct DefaultWatch {
    enumerator: IMMDeviceEnumerator,
    last: Option<String>,
    checked: Instant,
}

fn run_pump(state: &Mutex<MtaSend<Pump>>, stopping: &AtomicBool) {
    while !stopping.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(10));
        let mut guard = com::lock(state);
        if let Err(e) = guard.0.tick() {
            // Disk full, an MFT dying after device loss: the video pump survives its
            // failures, and this thread must not take the process with it either.
            log::write(&format!("audio pump stopped: {}", hr_text(e)));
            return;
        }
    }
}

impl Pump {
    fn tick(&mut self) -> Result<()> {
        self.note_player();
        self.check_default();
        self.check_extras();
        // Mic first, so the frames written next have its newest samples to mix; extras
        // likewise queue ahead of the main stream that pulls them.
        self.drain(true)?;
        for i in 0..self.extras.len() {
            self.drain_extra(i);
        }
        self.drain(false)?;
        self.tick_sum();
        self.tick_own()?;
        self.drain_sides()?;

        // Loopback goes quiet when nothing renders; keep the timeline continuous. One
        // clock for every track: the mix decides, the others follow it.
        let mut clocks: Vec<TrackClock> = Vec::with_capacity(1 + self.sides.len());
        clocks.push(TrackClock {
            written: self.written,
            synth: self.synth,
        });
        clocks.extend(self.sides.iter().map(|s| s.clock.clone()));
        let actions = am::pace_all(
            self.clock.elapsed().as_secs_f64(),
            &mut self.base,
            &mut clocks,
            0,
        );
        match actions[0] {
            PaceAction::Resync(deficit) => {
                // The thread itself was suspended (sleep/resume, hibernate): filling the
                // whole gap wrote hours of silence at 100x real time and shoved every
                // later segment's timeline forward. Resync instead.
                log::write(&format!(
                    "audio resync after a {} s gap",
                    deficit / RATE as i64
                ));
                self.clock = Instant::now();
                self.base = self.written;
                self.timeline = qpc_now();
                self.side_shift.reset();
                if let Some(s) = self.sum.as_mut() {
                    s.ref_gap = true;
                }
                // Whatever the side captures held is from before the gap; they are
                // placed afresh on the new timeline.
                for side in &mut self.sides {
                    match &mut side.source {
                        Source::Capture(c) => {
                            c.pending.clear();
                            c.anchored = false;
                        }
                        Source::Own(o) => o.ref_gap = true,
                        _ => {}
                    }
                }
            }
            PaceAction::Write(n) => {
                self.synth += n;
                // Frames the device never handed over: the reference's clock may have
                // moved under them, so its next packet starts a new stretch.
                if let Some(s) = self.sum.as_mut() {
                    s.ref_gap = true;
                }
                for side in &mut self.sides {
                    if let Source::Own(o) = &mut side.source {
                        o.ref_gap = true;
                    }
                }
                self.write_frames(None, n)?;
            }
            PaceAction::None => {}
        }
        // A side capture that delivers nothing (its app is quiet) is filled with
        // silence, but only past `SIDE_SETTLE_FRAMES` and `JITTER_FRAMES` (plus its stamp
        // lag) behind the mix, and never over frames it holds: a packet that is merely
        // late keeps its place.
        for (i, action) in actions.iter().enumerate().skip(1) {
            let Source::Capture(c) = &self.sides[i - 1].source else {
                continue;
            };
            let PaceAction::Write(k) = *action else {
                continue;
            };
            let mut fill = k - SIDE_SETTLE_FRAMES - JITTER_FRAMES - c.lag.max(0);
            if !c.pending.is_empty() {
                fill = fill.min(c.start - self.sides[i - 1].clock.written);
            }
            self.side_silence(i - 1, fill)?;
        }
        Ok(())
    }

    /// Task 17': reads `player::audible` for this tick, before any packet is read, and
    /// logs a change when something here could hear the player.
    fn note_player(&mut self) {
        let on = crate::player::audible();
        if on == self.player_on {
            return;
        }
        self.player_on = on;
        let devices = !self.extras.is_empty()
            || self
                .sides
                .iter()
                .any(|s| matches!(&s.source, Source::Own(o) if o.device || o.routed));
        if let Some(note) = player_note(on, self.player_gate, devices) {
            log::write(note);
        }
    }

    /// The player flag for packets already read: this tick's, or on at once when it
    /// came up since the tick began (it holds at least `PLAYER_AUDIO_TAIL` once up, so a
    /// packet read after it went up sees it). Off only at the next tick's start.
    fn player_now(&mut self) -> bool {
        if !self.player_on && crate::player::audible() {
            self.note_player();
        }
        self.player_on
    }

    /// The sum route's part of a tick: takes in the captures that joined, starts a
    /// worker for each pid that asks to, reads every member, takes the lag worker's
    /// results and hands it the measurements that can run now.
    fn tick_sum(&mut self) {
        let (written, timeline) = (self.written, self.timeline);
        let Some(s) = self.sum.as_mut() else {
            return;
        };
        while let Ok(pid) = s.join_rx.try_recv() {
            spawn_join(pid, Arc::clone(&s.live), s.joined_tx.clone());
        }
        while let Ok(cap) = s.joined_rx.try_recv() {
            let cap = cap.0;
            if let Err(e) = unsafe { cap.client.Start() } {
                report_member(cap.pid, &error_text(e));
                continue;
            }
            s.asm.add_member();
            s.caps.push(SumCap {
                pid: cap.pid,
                client: cap.client,
                capture: cap.capture,
                dead: false,
            });
        }
        for (i, c) in s.caps.iter_mut().enumerate() {
            read_member(c, i, &mut s.asm, written, timeline);
        }
        while let Ok((i, lag)) = s.lags.try_recv() {
            s.take_lag(i, lag);
        }
        for job in s.asm.calibration_jobs() {
            if let Err(e) = s.jobs.send(job) {
                s.asm.lag_failed(e.0.member);
            }
        }
    }

    /// The sum route's part of the segment's end, after the reference stopped and was
    /// read out: the members record `SUM_TAIL_WAIT` longer (their frames for the
    /// reference's last moment arrive that much later), are read out and stopped, and
    /// measurements already running get `SUM_LAG_WAIT` to land.
    fn finish_sum(&mut self) {
        let (written, timeline) = (self.written, self.timeline);
        let Some(s) = self.sum.as_mut() else {
            return;
        };
        if s.caps.iter().any(|c| !c.dead) {
            thread::sleep(SUM_TAIL_WAIT);
        }
        for (i, c) in s.caps.iter_mut().enumerate() {
            read_member(c, i, &mut s.asm, written, timeline);
            let _ = unsafe { c.client.Stop() };
        }
        // What the members hold now is all there is: a sound in the segment's last
        // moment is measured on it (`final_calibration_jobs`) inside the same wait.
        let until = Instant::now() + SUM_LAG_WAIT;
        loop {
            for job in s.asm.final_calibration_jobs() {
                if let Err(e) = s.jobs.send(job) {
                    s.asm.lag_failed(e.0.member);
                }
            }
            if !(0..s.caps.len()).any(|i| s.asm.job_out(i)) {
                break;
            }
            let wait = until.saturating_duration_since(Instant::now());
            match s.lags.recv_timeout(wait) {
                Ok((i, lag)) => s.take_lag(i, lag),
                Err(_) => break,
            }
        }
    }

    /// Reads every pending packet of each side capture and writes it, holding back
    /// whatever falls within `SIDE_SETTLE_FRAMES` of the mix's end. A failing source
    /// records silence for the rest of the segment.
    fn drain_sides(&mut self) -> Result<()> {
        let check = self.sides.iter().any(|s| {
            matches!(&s.source, Source::Capture(c)
                if c.guard.as_ref().is_some_and(|g| g.tree.checked.elapsed() >= DEFAULT_POLL))
        });
        for i in 0..self.sides.len() {
            let (written, timeline) = (self.written, self.timeline);
            let side_written = self.sides[i].clock.written;
            let read = match &mut self.sides[i].source {
                Source::Capture(c) => {
                    if check && c.guard.as_mut().is_some_and(|g| !g.keep()) {
                        // Discord joined the endpoint this track records whole.
                        log::write(&format!(
                            "{} track: left out until the next segment (an excluded app now plays on its device)",
                            self.sides[i].title
                        ));
                        self.sides[i].source = Source::Silence;
                        let behind = self.written - self.sides[i].clock.written;
                        self.side_silence(i, behind)?;
                        continue;
                    }
                    read_side(c, written, timeline, side_written)
                }
                _ => continue,
            };
            if let Err(e) = read {
                log::write(&format!(
                    "{} track lost: {}; it is silence for the rest of this segment",
                    self.sides[i].title,
                    hr_text(e)
                ));
                self.sides[i].source = Source::Silence;
                let behind = self.written - self.sides[i].clock.written;
                self.side_silence(i, behind)?;
                continue;
            }
            self.side_pending(i, self.written - SIDE_SETTLE_FRAMES)?;
        }
        Ok(())
    }

    /// Writes side `i`'s held frames that fall before mix-timeline position `until`:
    /// silence up to where they start, and frames already passed by silence dropped.
    fn side_pending(&mut self, i: usize, until: i64) -> Result<()> {
        let at = self.sides[i].clock.written;
        let (gap, samples): (i64, Vec<i16>) = {
            let Source::Capture(c) = &mut self.sides[i].source else {
                return Ok(());
            };
            let held = (c.pending.len() / CHANNELS as usize) as i64;
            if held == 0 {
                return Ok(());
            }
            if c.start < at {
                // Late past silence already written: those frames' time is taken.
                let cut = (at - c.start).min(held);
                c.pending.drain(..cut as usize * CHANNELS as usize);
                c.dropped += cut as u64;
                c.start += cut;
            }
            let held = (c.pending.len() / CHANNELS as usize) as i64;
            let gap = (c.start - at).clamp(0, (until - at).max(0));
            let frames = held.min(until - at - gap).max(0);
            if gap < c.start - at {
                // The held frames start past `until`: only the silence before them.
                (gap, Vec::new())
            } else {
                c.start += frames;
                (
                    gap,
                    c.pending
                        .drain(..frames as usize * CHANNELS as usize)
                        .collect(),
                )
            }
        };
        self.side_silence(i, gap)?;
        let frames = (samples.len() / CHANNELS as usize) as i64;
        self.emit_side(i, Some(&samples), frames)
    }

    /// A mix packet's stamp is `d` frames off where the frames written before it said
    /// (its pacing wrote silence, or it lost frames): side frames held for positions from
    /// here on follow the mix's content (`restamp`), as `ShiftCarry::push` decides.
    fn restamp_sides(&mut self, d: i64) {
        let Some(d) = self.side_shift.push(d) else {
            return;
        };
        RESTAMPS.fetch_add(1, Ordering::SeqCst);
        let w = self.written;
        for side in &mut self.sides {
            if let Source::Capture(c) = &mut side.source
                && c.anchored
            {
                c.dropped += restamp(&mut c.start, &mut c.pending, w, d);
            }
        }
    }

    /// `frames` of synthesized silence on side `i`.
    fn side_silence(&mut self, i: usize, frames: i64) -> Result<()> {
        if frames <= 0 {
            return Ok(());
        }
        self.sides[i].clock.synth += frames;
        self.emit_side(i, None, frames)
    }

    /// At the end of the segment: every side capture writes what it holds up to the
    /// mix's length, then silence to exactly that length.
    fn level_sides(&mut self) -> Result<()> {
        for i in 0..self.sides.len() {
            match self.sides[i].source {
                // Written with stream 0, held frames included (`flush_hold`).
                Source::MixTee => continue,
                Source::Own(_) => self.emit_own(i, self.written)?,
                _ => {}
            }
            self.side_pending(i, self.written)?;
            let behind = self.written - self.sides[i].clock.written;
            self.side_silence(i, behind)?;
        }
        Ok(())
    }

    fn emit_side(&mut self, i: usize, data: Option<&[i16]>, frames: i64) -> Result<()> {
        if frames <= 0 {
            return Ok(());
        }
        let side = &mut self.sides[i];
        // SAFETY: an i16 slice viewed as its little-endian bytes (x64 only).
        let raw = data
            .map(|d| unsafe { std::slice::from_raw_parts(d.as_ptr() as *const u8, d.len() * 2) });
        mf::write_pcm(
            &self.writer,
            side.stream,
            raw,
            (frames * BLOCK_ALIGN as i64) as u32,
            am::ts_100ns(side.clock.written),
            am::ts_100ns(frames),
        )?;
        side.clock.written += frames;
        Ok(())
    }

    /// The side tracks written with the mix: the game tee gets `system`, the mic tee
    /// `mic` (`None`: silence), silent ones silence.
    fn emit_lockstep(
        &mut self,
        system: Option<&[i16]>,
        mic: Option<&[i16]>,
        frames: i64,
    ) -> Result<()> {
        for i in 0..self.sides.len() {
            let data = match self.sides[i].source {
                Source::SystemTee => system,
                Source::MicTee => mic,
                Source::Silence => None,
                Source::Capture(_) | Source::MixTee | Source::Own(_) => continue,
            };
            self.emit_side(i, data, frames)?;
        }
        Ok(())
    }

    /// The default output changed to a ticked device: on routes that hear every device,
    /// the main stream now carries that device's sound, so its own stream fades out
    /// until the next segment (1.5 `07ff2e7`).
    fn check_default(&mut self) {
        let Some(w) = self.watch.as_mut() else {
            return;
        };
        if w.checked.elapsed() < DEFAULT_POLL {
            return;
        }
        w.checked = Instant::now();
        let now = default_id_of(&w.enumerator);
        if now == w.last {
            return;
        }
        w.last = now.clone();
        let Some(new_default) = now else {
            return;
        };
        for e in &mut self.extras {
            if !e.mixer.muted() && ad::mute_on_default_change(&e.id, &new_default, self.main_hears)
            {
                e.mixer.mute();
                log::write(&format!(
                    "extra audio device {}: now the default device; its own stream is left out until the next segment, so it isn't recorded twice",
                    e.name
                ));
            }
        }
    }

    /// Once a second while keep-out is on, mutes an opened extra that an excluded app
    /// (Discord) now has a session on, or whose sessions or process tree cannot be read
    /// (fails closed). The start-of-segment plan saw no Discord there; the device stays
    /// out until the next segment, whose plan keeps it out.
    fn check_extras(&mut self) {
        let Some(g) = self.guard.as_mut() else {
            return;
        };
        if g.checked.elapsed() < DEFAULT_POLL {
            return;
        }
        g.checked = Instant::now();
        // One snapshot read for every device: no session is enumerated here.
        let snap = fresh_snapshot(&self.sessions);
        let tables: Vec<Option<Option<Sessions>>> = self
            .extras
            .iter()
            .map(|e| (!e.dead && !e.mixer.muted()).then(|| watched_table(snap.as_deref(), &e.id)))
            .collect();
        let mut pids: Vec<u32> = tables
            .iter()
            .flatten()
            .flatten()
            .flatten()
            .map(|s| s.0)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        if pids != g.pids {
            g.pids = pids;
            g.refresh_tree();
        }
        for (e, table) in self.extras.iter_mut().zip(tables) {
            let Some(table) = table else {
                continue;
            };
            let why = match ad::check_extra(table.as_deref(), g.excluded.as_deref()) {
                ad::ExtraCheck::Keep => continue,
                ad::ExtraCheck::ExcludedAppThere => "an excluded app now plays there",
                ad::ExtraCheck::Unchecked => "its sessions or the excluded apps could not be read",
            };
            e.mixer.mute();
            log::write(&format!(
                "extra audio device {}: left out until the next segment ({why})",
                e.name
            ));
        }
    }

    /// Queues an extra device's packets into its drift corrector. A failing device
    /// (unplugged, Sonar restarting) drops out for the rest of this segment; the main
    /// stream and the buffer carry on, and the next segment retries it.
    fn drain_extra(&mut self, i: usize) {
        // An extra is an endpoint recorded whole: it can carry the player (Task 17').
        // This tick's flag, or the flag as each packet is read.
        let player = self.player_on;
        let e = &mut self.extras[i];
        if e.dead {
            return;
        }
        loop {
            let packet = unsafe { e.capture.GetNextPacketSize() };
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            let got = packet.and_then(|p| {
                if p == 0 {
                    return Ok(false);
                }
                unsafe {
                    e.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                }
                .map(|()| true)
            });
            match got {
                Ok(false) => return,
                Ok(true) => {}
                Err(err) => {
                    e.dead = true;
                    log::write(&format!(
                        "extra audio device lost: {} ({}); recording carries on without it",
                        e.name,
                        hr_text(err)
                    ));
                    return;
                }
            }
            if frames == 0 {
                // Phantom packet: see `drain`.
                let _ = unsafe { e.capture.ReleaseBuffer(0) };
                return;
            }
            let time = stamp(qpc, flags);
            let player = player || crate::player::audible();
            if extra_packet_silent(player, flags, data.is_null()) {
                e.mixer.queue_silence(frames as usize, time);
            } else {
                // SAFETY: WASAPI hands over `frames` frames of our 16-bit stereo format,
                // valid until ReleaseBuffer; its buffers are at least 2-byte aligned.
                let pcm = unsafe {
                    std::slice::from_raw_parts(
                        data as *const i16,
                        frames as usize * CHANNELS as usize,
                    )
                };
                e.mixer.queue(pcm, time);
            }
            let _ = unsafe { e.capture.ReleaseBuffer(frames) };
        }
    }

    /// Reads every pending packet from one source. Device failures are logged once
    /// and end the drain; only a writer failure is returned.
    fn drain(&mut self, mic: bool) -> Result<()> {
        let source = if mic {
            self.mic_capture.clone()
        } else {
            self.capture.clone()
        };
        let Some(source) = source else {
            return Ok(());
        };
        loop {
            let packet = match unsafe { source.GetNextPacketSize() } {
                Ok(p) => p,
                Err(e) => {
                    self.device_error("GetNextPacketSize", e.code(), mic);
                    return Ok(());
                }
            };
            if packet == 0 {
                return Ok(());
            }

            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            if let Err(e) = unsafe {
                source.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
            } {
                self.device_error("GetBuffer", e.code(), mic);
                return Ok(());
            }
            if !mic {
                if flags & am::DATA_DISCONTINUITY != 0 {
                    self.main_discontinuity = true;
                    self.own_disc = true;
                }
                let t = stamp(qpc, flags);
                if !t.is_nan() {
                    if !self.timeline.is_nan() {
                        self.restamp_sides(((t - self.timeline) * RATE as f64).round() as i64);
                    }
                    self.main_next_time = t;
                    self.timeline = t;
                }
            }

            if frames == 0 {
                // A phantom packet (driver reports a size it cannot hand over) would
                // otherwise spin this loop at 100% CPU.
                let _ = unsafe { source.ReleaseBuffer(0) };
                return Ok(());
            }

            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || data.is_null();
            let bytes = (!silent).then(|| unsafe {
                std::slice::from_raw_parts(
                    data as *const u8,
                    frames as usize * BLOCK_ALIGN as usize,
                )
            });
            let written = if mic {
                self.queue_mic(bytes, frames as usize);
                Ok(())
            } else {
                self.write_frames(bytes, frames as i64)
            };
            let _ = unsafe { source.ReleaseBuffer(frames) };
            written?;
        }
    }

    /// Once per instance and source: a dead device (unplugged, default switched,
    /// driver restart) fails every call until the next segment builds a fresh capture.
    fn device_error(&mut self, call: &str, hr: HRESULT, mic: bool) {
        let logged = if mic {
            &mut self.mic_error_logged
        } else {
            &mut self.device_error_logged
        };
        if !*logged {
            *logged = true;
            log::write(&am::device_error_message(mic, call, hr.0));
        }
    }

    fn queue_mic(&mut self, bytes: Option<&[u8]>, frames: usize) {
        let Some(ring) = self.ring.as_mut() else {
            return;
        };
        match bytes {
            None => ring.queue(None, frames),
            Some(b) => {
                self.mic_in.clear();
                self.mic_in
                    .extend(b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)));
                ring.queue(Some(&self.mic_in), frames);
            }
        }
    }

    /// Writes `frames` frames of system audio (`None` = silence), with the mic mixed
    /// in when it is open, and the side tracks that follow the mix written with it.
    fn write_frames(&mut self, bytes: Option<&[u8]>, frames: i64) -> Result<()> {
        if frames <= 0 {
            return Ok(());
        }
        // Synthesized silence carries on the main stream's timeline from its last packet.
        let time = self.main_next_time;
        if !time.is_nan() {
            self.main_next_time += frames as f64 / RATE as f64;
        }
        let samples = frames as usize * CHANNELS as usize;
        // Task 17': frames read while the player may be heard are silence from here on,
        // in the hold too, so they stay silent whenever they are written. The Own
        // tracks' timing reference is never written, so it keeps the frames.
        let system = split_system(bytes, self.player_gate && self.player_now());
        self.push_own_reference(system.reference, frames);
        let bytes = system.written;
        if system.replaced && self.game_side.is_some() && self.hold.is_some() {
            // The Game track's frames for these positions take their place when the
            // hold is written.
            self.fill.gate(self.written, frames);
        }
        let lockstep = self.sides.iter().any(|s| {
            matches!(
                s.source,
                Source::SystemTee | Source::MicTee | Source::Silence
            )
        });
        let system_tee = self
            .sides
            .iter()
            .any(|s| matches!(s.source, Source::SystemTee));
        let mic_tee = self
            .sides
            .iter()
            .any(|s| matches!(s.source, Source::MicTee));
        if self.hold.is_some() {
            return self.write_held(bytes, frames, time, system_tee, lockstep);
        }
        if self.ring.is_none() && self.extras.is_empty() {
            self.emit(bytes, frames)?;
            if !lockstep {
                return Ok(());
            }
            let mut tee = std::mem::take(&mut self.tee);
            tee.clear();
            if let (true, Some(b)) = (system_tee, bytes) {
                tee.extend(
                    b[..samples * 2]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| i16::from_le_bytes(*c)),
                );
            }
            let system = (!tee.is_empty()).then_some(tee.as_slice());
            let r = self.emit_lockstep(system, None, frames);
            self.tee = tee;
            return r;
        }

        self.mix.clear();
        match bytes {
            None => self.mix.resize(samples, 0),
            Some(b) => self.mix.extend(
                b[..samples * 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c)),
            ),
        }
        if system_tee {
            self.tee.clear();
            self.tee.extend_from_slice(&self.mix);
        }
        let mut mic_copy = std::mem::take(&mut self.mic_copy);
        mic_copy.clear();
        if let Some(ring) = self.ring.as_mut() {
            ring.mix_into_tee(&mut self.mix, mic_tee.then_some(&mut mic_copy));
        }
        // A dead extra is still drained of what it buffered before it went: its mixer
        // just runs dry into silence.
        for e in &mut self.extras {
            e.mixer.mix_into(&mut self.mix, time);
        }

        let mix = std::mem::take(&mut self.mix);
        // SAFETY: an i16 slice viewed as its little-endian bytes (x64 only).
        let raw = unsafe { std::slice::from_raw_parts(mix.as_ptr() as *const u8, mix.len() * 2) };
        let mut r = self.emit(Some(raw), frames);
        self.mix = mix;
        if r.is_ok() && lockstep {
            let tee = std::mem::take(&mut self.tee);
            let system = (system_tee && bytes.is_some()).then_some(tee.as_slice());
            let mic = (!mic_copy.is_empty()).then_some(mic_copy.as_slice());
            r = self.emit_lockstep(system, mic, frames);
            self.tee = tee;
        }
        self.mic_copy = mic_copy;
        r
    }

    /// `write_frames` while the mix guard runs: the system frames and the extras go
    /// into the hold, the mic samples for the same frames beside them, and only what
    /// is older than `GUARD_HOLD` is written. The side tracks are written as without
    /// the guard; they never carry the mix.
    fn write_held(
        &mut self,
        bytes: Option<&[u8]>,
        frames: i64,
        time: f64,
        system_tee: bool,
        lockstep: bool,
    ) -> Result<()> {
        let samples = frames as usize * CHANNELS as usize;
        self.mix.clear();
        match bytes {
            None => self.mix.resize(samples, 0),
            Some(b) => self.mix.extend(
                b[..samples * 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c)),
            ),
        }
        if system_tee {
            self.tee.clear();
            self.tee.extend_from_slice(&self.mix);
        }
        if let Some(s) = self.sum.as_mut() {
            // On the sum route these frames are the reference: they give track 1 its
            // positions (the same ones the endpoint route would write them at) and the
            // members their timing, and they are never written, since the default
            // device hears the apps kept out. The hold gets silence here and the sum of
            // the members when it is flushed.
            let flags = reference_flags(
                &mut s.ref_gap,
                &mut self.main_discontinuity,
                bytes.is_some(),
            );
            s.asm.push_reference(
                self.written as f64,
                frames as u32,
                flags,
                bytes.is_some().then_some(&self.mix[..]),
            );
            self.mix.fill(0);
        }
        for e in &mut self.extras {
            e.mixer.mix_into(&mut self.mix, time);
        }
        // Mixed into silence, the mic ring hands over exactly the samples it consumed.
        let mut mic = std::mem::take(&mut self.mic_copy);
        mic.clear();
        mic.resize(samples, 0);
        let has_mic = match self.ring.as_mut() {
            Some(ring) => {
                ring.mix_into(&mut mic);
                true
            }
            None => false,
        };
        if let Some(h) = self.hold.as_mut() {
            h.sys.extend(self.mix.iter().copied());
            h.mic.extend(mic.iter().copied());
            h.mark(self.written, frames, self.timeline);
        }
        self.written += frames;
        self.timeline += frames as f64 / RATE as f64;
        let mut r = Ok(());
        if lockstep {
            let tee = std::mem::take(&mut self.tee);
            let system = (system_tee && bytes.is_some()).then_some(tee.as_slice());
            r = self.emit_lockstep(system, has_mic.then_some(mic.as_slice()), frames);
            self.tee = tee;
        }
        self.mic_copy = mic;
        r?;
        self.flush_hold(GUARD_HOLD_FRAMES)
    }

    /// Writes the held part of track 1 beyond the newest `keep` frames: the system part
    /// plus the mic, or the mic alone once the guard hit.
    fn flush_hold(&mut self, keep: i64) -> Result<()> {
        let Some(h) = self.hold.as_mut() else {
            return Ok(());
        };
        let ch = CHANNELS as usize;
        let n = held_ready(h, self.game_side.map(|_| &mut self.fill), keep);
        if n <= 0 {
            return Ok(());
        }
        let from = h.from;
        let closed = h.closed(from, n);
        if let Some(s) = self.sum.as_mut() {
            // The members' sum for exactly these positions, each at its measured lag.
            s.asm.take(from + n, &mut s.out);
            let want = n as usize * ch;
            let skip = want.saturating_sub(s.out.len());
            let extra = s.out.len().saturating_sub(want);
            for (d, v) in h.sys.iter_mut().skip(skip).zip(&s.out[extra..]) {
                *d = (*d as i32 + *v as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        }
        h.from += n;
        let out = h.take(n as usize, closed);
        // SAFETY: an i16 slice viewed as its little-endian bytes (x64 only).
        let raw = unsafe { std::slice::from_raw_parts(out.as_ptr() as *const u8, out.len() * 2) };
        mf::write_pcm(
            &self.writer,
            self.stream,
            Some(raw),
            (n * BLOCK_ALIGN as i64) as u32,
            am::ts_100ns(from),
            am::ts_100ns(n),
        )?;
        if let Some(i) = self.copy_side {
            write_copy(&self.writer, &mut self.sides[i], Some(raw), n)?;
        }
        Ok(())
    }

    fn emit(&mut self, data: Option<&[u8]>, frames: i64) -> Result<()> {
        mf::write_pcm(
            &self.writer,
            self.stream,
            data,
            (frames * BLOCK_ALIGN as i64) as u32,
            am::ts_100ns(self.written),
            am::ts_100ns(frames),
        )?;
        if let Some(i) = self.copy_side {
            write_copy(&self.writer, &mut self.sides[i], data, frames)?;
        }
        self.written += frames;
        self.timeline += frames as f64 / RATE as f64;
        Ok(())
    }

    /// Hands track 1's system frames of this write (`None`: silence) to every Own track
    /// as its timing reference, at the mix position they are written at.
    fn push_own_reference(&mut self, bytes: Option<&[u8]>, frames: i64) {
        if frames <= 0
            || !self
                .sides
                .iter()
                .any(|s| matches!(s.source, Source::Own(_)))
        {
            return;
        }
        let samples = frames as usize * CHANNELS as usize;
        let mut pcm = std::mem::take(&mut self.own_ref);
        pcm.clear();
        if let Some(b) = bytes {
            pcm.extend(
                b[..samples * 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c)),
            );
        }
        let disc = std::mem::take(&mut self.own_disc);
        let at = self.written;
        for side in &mut self.sides {
            if let Source::Own(o) = &mut side.source {
                o.push_reference(at, frames, bytes.is_some().then_some(&pcm[..]), disc);
            }
        }
        self.own_ref = pcm;
    }

    /// The Own tracks' part of a tick: reads their members and writes every frame
    /// older than `GUARD_HOLD`, silent where a live mute closes it.
    fn tick_own(&mut self) -> Result<()> {
        let (written, timeline) = (self.written, self.timeline);
        let mut any = false;
        for side in &mut self.sides {
            let Source::Own(o) = &mut side.source else {
                continue;
            };
            any = true;
            o.tick(&side.title, written, timeline);
        }
        if !any {
            return Ok(());
        }
        self.refresh_own_mutes();
        for i in 0..self.sides.len() {
            if matches!(self.sides[i].source, Source::Own(_)) {
                self.emit_own(i, self.written - GUARD_HOLD_FRAMES)?;
            }
        }
        if self.game_side.is_some() {
            // Held frames of track 1 that waited for the Game track's (`held_ready`).
            self.flush_hold(GUARD_HOLD_FRAMES)?;
        }
        Ok(())
    }

    /// The segment's end: one keep-out check, now, of every device an Own track records
    /// whole (`OwnTrack::check_devices`). `refresh_own_mutes` follows it.
    fn last_device_checks(&mut self) {
        let written = self.written;
        for side in &mut self.sides {
            if let Source::Own(o) = &mut side.source {
                o.check_devices(&side.title, written, true);
            }
        }
    }

    /// Each Own track's live mute from `live.muted` and the guard's side hits as they
    /// are now, closing what was captured up to `written` while one holds.
    fn refresh_own_mutes(&mut self) {
        let written = self.written;
        // After the members were read, so a flag that came up meanwhile closes them.
        let player = self.player_now();
        let muted: Vec<bool> = {
            // Leaf lock, read and dropped before anything else runs.
            let m = read(&self.live.muted);
            self.sides
                .iter()
                .map(|s| match &s.source {
                    Source::Own(o) => {
                        o.blind
                            || o.keys.iter().any(|k| m.contains(k))
                            || own_hears_player(o.device, o.routed, player)
                    }
                    _ => false,
                })
                .collect()
        };
        for (side, key_muted) in self.sides.iter_mut().zip(muted) {
            let Source::Own(o) = &mut side.source else {
                continue;
            };
            let hit = self
                .side_hits
                .get(o.hit)
                .is_some_and(|h| h.load(Ordering::SeqCst));
            o.mute.tick(key_muted || hit, written);
        }
    }

    /// Writes Own track `i` up to mix position `upto`: its members' sum, each at its
    /// lag, with what the live mute closes silenced.
    fn emit_own(&mut self, i: usize, upto: i64) -> Result<()> {
        let from = self.sides[i].clock.written;
        if upto <= from {
            return Ok(());
        }
        let Source::Own(o) = &mut self.sides[i].source else {
            return Ok(());
        };
        o.asm.take(upto, &mut o.out);
        let frames = (o.out.len() / CHANNELS as usize) as i64;
        // The assembler hands out at most 10 s a call; what it skipped is silence.
        let gap = (upto - from - frames).max(0);
        o.mute.apply(upto - frames, &mut o.out);
        let out = std::mem::take(&mut o.out);
        if self.game_side == Some(i) {
            // After the mute: a game turned Off, or one a kept-out app joined, feeds
            // silence.
            self.fill.feed(upto - frames, &out);
        }
        let r = self
            .side_silence(i, gap)
            .and_then(|()| self.emit_side(i, Some(&out), frames));
        if let Source::Own(o) = &mut self.sides[i].source {
            o.out = out;
        }
        r
    }

    /// The Own tracks' part of the segment's end, after the reference stopped and was
    /// read out: as `finish_sum` (which may already have waited the tail), then every
    /// member is stopped.
    fn finish_own(&mut self, waited: bool) {
        let (written, timeline) = (self.written, self.timeline);
        let live = self
            .sides
            .iter()
            .any(|s| matches!(&s.source, Source::Own(o) if o.caps.iter().any(|c| !c.dead)));
        if live && !waited {
            thread::sleep(SUM_TAIL_WAIT);
        }
        let until = Instant::now() + SUM_LAG_WAIT;
        for side in &mut self.sides {
            let Source::Own(o) = &mut side.source else {
                continue;
            };
            for (i, c) in o.caps.iter_mut().enumerate() {
                read_member(c, i, &mut o.asm, written, timeline);
                let _ = unsafe { c.client.Stop() };
            }
            loop {
                if o.calibrate {
                    for job in o.asm.final_calibration_jobs() {
                        if let Err(e) = o.jobs.send(job) {
                            o.asm.lag_failed(e.0.member);
                        }
                    }
                }
                if !(0..o.caps.len()).any(|i| o.asm.job_out(i)) {
                    break;
                }
                let wait = until.saturating_duration_since(Instant::now());
                match o.lags.recv_timeout(wait) {
                    Ok((i, lag)) => o.take_lag(&side.title, i, lag),
                    Err(_) => break,
                }
            }
        }
    }
}

/// Writes `frames` of stream 0's bytes (`None`: silence) to the Mix copy `side`, at
/// the copy's own position, which is stream 0's.
fn write_copy(
    writer: &IMFSinkWriter,
    side: &mut Side,
    data: Option<&[u8]>,
    frames: i64,
) -> Result<()> {
    if frames <= 0 {
        return Ok(());
    }
    mf::write_pcm(
        writer,
        side.stream,
        data,
        (frames * BLOCK_ALIGN as i64) as u32,
        am::ts_100ns(side.clock.written),
        am::ts_100ns(frames),
    )?;
    side.clock.written += frames;
    Ok(())
}

/// Reads every pending packet of one side capture into its held frames, placing each
/// on the mix's timeline by its capture time: `written` is the mix's next position and
/// `timeline` its capture time, `at` the side track's next position. A packet that
/// follows on within `SIDE_REALIGN_FRAMES` is appended; one that does not (a gap in the
/// source, a jump in its stamps) is re-placed, with silence for a gap and its head cut
/// where it overlaps. Packets without a usable stamp just follow on.
fn read_side(c: &mut SideCapture, written: i64, timeline: f64, at: i64) -> Result<()> {
    loop {
        let packet = unsafe { c.capture.GetNextPacketSize()? };
        if packet == 0 {
            break;
        }
        let mut data = std::ptr::null_mut();
        let mut frames = 0u32;
        let mut flags = 0u32;
        let mut qpc = 0u64;
        unsafe {
            c.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?
        };
        if frames == 0 {
            // Phantom packet: see `Pump::drain`.
            let _ = unsafe { c.capture.ReleaseBuffer(0) };
            break;
        }
        let held = (c.pending.len() / CHANNELS as usize) as i64;
        let next = if c.anchored { c.start + held } else { at };
        let time = stamp(qpc, flags);
        let place = (!time.is_nan() && !timeline.is_nan())
            .then(|| written + ((time - timeline) * RATE as f64).round() as i64 - c.lag);
        let mut skip = 0usize;
        match place {
            Some(p) if !c.anchored || (p - next).abs() > SIDE_REALIGN_FRAMES => {
                if held == 0 {
                    c.start = p;
                } else if p > next {
                    let gap = (p - next).min(SIDE_HOLD_MAX_FRAMES as i64) as usize;
                    c.pending
                        .extend(std::iter::repeat_n(0i16, gap * CHANNELS as usize));
                } else {
                    skip = ((next - p) as usize).min(frames as usize);
                    c.dropped += skip as u64;
                }
            }
            _ if !c.anchored => c.start = at,
            _ => {}
        }
        c.anchored = true;
        let samples = frames as usize * CHANNELS as usize;
        let from = skip * CHANNELS as usize;
        if flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || data.is_null() {
            c.pending.extend(std::iter::repeat_n(0i16, samples - from));
        } else {
            // SAFETY: WASAPI hands over `frames` frames of our 16-bit stereo format,
            // valid until ReleaseBuffer; its buffers are at least 2-byte aligned.
            let pcm = unsafe { std::slice::from_raw_parts(data as *const i16, samples) };
            c.pending.extend(pcm[from..].iter().copied());
        }
        let _ = unsafe { c.capture.ReleaseBuffer(frames) };
    }
    let held = c.pending.len() / CHANNELS as usize;
    if held > SIDE_HOLD_MAX_FRAMES {
        // Keep the newest, so the track lines up with the mix again.
        let drop = held - SIDE_HOLD_MAX_FRAMES;
        c.pending.drain(..drop * CHANNELS as usize);
        c.start += drop as i64;
        c.dropped += drop as u64;
    }
    Ok(())
}

/// The mix's stamp moves the side captures have not followed yet.
#[derive(Debug, Default)]
struct ShiftCarry(i64);

impl ShiftCarry {
    /// Adds a mix packet's move `d` (frames, signed as `restamp` takes it) and returns
    /// the move to apply now, if any. Up to `SIDE_REALIGN_FRAMES` in total it is carried,
    /// since stamp jitter cancels out packet by packet. Past `SIDE_RESTAMP_MAX_FRAMES` it
    /// is dropped unapplied (an outlier stamp, or a jump no hold can follow).
    fn push(&mut self, d: i64) -> Option<i64> {
        self.0 += d;
        if self.0.abs() <= SIDE_REALIGN_FRAMES {
            return None;
        }
        let d = std::mem::take(&mut self.0);
        (d.abs() <= SIDE_RESTAMP_MAX_FRAMES).then_some(d)
    }

    /// Forgets what was carried (the pump resynced).
    fn reset(&mut self) {
        self.0 = 0;
    }
}

/// Process-wide count of mix stamp moves the side captures followed, for tests.
static RESTAMPS: AtomicU32 = AtomicU32::new(0);

#[doc(hidden)]
pub fn restamps() -> u32 {
    RESTAMPS.load(Ordering::SeqCst)
}

/// Moves a side capture's held frames when the mix's stamp-to-position map moves by
/// `d` frames at mix position `w`: a mix packet stamped `d` frames past where the frames
/// written before it said (`d > 0`, the mix lost those frames) or before it (`d < 0`,
/// the mix's pacing wrote silence its stamps do not account for). Held frames were
/// placed by the old map; the new one puts every stamp from that packet on `d` frames
/// earlier. So for `d > 0` the frames held for positions `[w, w + d)` (time the mix no
/// longer has) are cut and the rest move back; for `d < 0` silence is inserted at
/// `w + d` and the rest move on. `start` is the mix position of the first held frame
/// (or, with none held, where the next one goes). Returns the frames cut.
fn restamp(start: &mut i64, pending: &mut VecDeque<i16>, w: i64, d: i64) -> u64 {
    let ch = CHANNELS as usize;
    let s = *start;
    let held = (pending.len() / ch) as i64;
    if d > 0 {
        let (from, to) = (s.max(w), (s + held).min(w + d));
        let mut cut = 0;
        if to > from {
            pending.drain((from - s) as usize * ch..(to - s) as usize * ch);
            cut = (to - from) as u64;
        }
        if s >= w + d {
            *start = s - d;
        } else if s >= w {
            *start = w;
        }
        cut
    } else if d < 0 {
        let (n, q) = (-d, w + d);
        if s >= q {
            *start = s + n;
        } else if s + held > q {
            let at = (q - s) as usize * ch;
            let tail = pending.split_off(at);
            pending.extend(std::iter::repeat_n(0i16, n as usize * ch));
            pending.extend(tail);
        }
        0
    } else {
        0
    }
}

// ---- raw captures for the spikes ----

/// One packet of a `RawCapture`: its QPC position in seconds (NaN when WASAPI flags the
/// stamp unusable), its WASAPI buffer flags and its samples (48 kHz stereo 16-bit,
/// `None` when the packet is silent).
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct RawPacket {
    pub at: f64,
    pub frames: u32,
    pub flags: u32,
    pub data: Option<Vec<i16>>,
}

/// A loopback capture that hands its packets over as they are, with their stamps, for
/// the probe's sum spike (S1). Not used by the buffer. Started on creation, stopped on
/// drop. Must be read on the MTA thread that made it.
#[doc(hidden)]
pub struct RawCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl RawCapture {
    /// Process loopback of `pid`'s tree (`include`) or of everything but it.
    pub fn process(pid: u32, include: bool) -> Result<RawCapture> {
        let client = activate_process_loopback(pid, include, ACTIVATION_WAIT)?;
        RawCapture::begin(client, am::AUDCLNT_STREAMFLAGS_LOOPBACK)
    }

    /// Loopback of the default render endpoint: the endpoint mix.
    pub fn endpoint() -> Result<RawCapture> {
        let client = activate_default(eRender)?;
        RawCapture::begin(
            client,
            am::AUDCLNT_STREAMFLAGS_LOOPBACK
                | am::AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | am::AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        )
    }

    /// Loopback of the render endpoint with this id (a device that is not the default,
    /// such as an app's own Sonar endpoint): what that device is asked to play.
    pub fn device(id: &str) -> Result<RawCapture> {
        let device = unsafe { enumerator()?.GetDevice(&HSTRING::from(id))? };
        let client = activate_device(&device)?;
        RawCapture::begin(
            client,
            am::AUDCLNT_STREAMFLAGS_LOOPBACK
                | am::AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | am::AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        )
    }

    fn begin(client: IAudioClient, flags: u32) -> Result<RawCapture> {
        let capture = initialize_capture(&client, flags)?;
        unsafe { client.Start()? };
        Ok(RawCapture { client, capture })
    }

    /// Appends every packet waiting now to `out`.
    pub fn read(&mut self, out: &mut Vec<RawPacket>) -> Result<()> {
        loop {
            let packet = unsafe { self.capture.GetNextPacketSize()? };
            if packet == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?
            };
            if frames == 0 {
                let _ = unsafe { self.capture.ReleaseBuffer(0) };
                return Ok(());
            }
            let samples = frames as usize * CHANNELS as usize;
            let pcm = (flags & AUDCLNT_BUFFERFLAGS_SILENT == 0 && !data.is_null()).then(|| {
                // SAFETY: WASAPI hands over `frames` frames of our 16-bit stereo format,
                // valid until ReleaseBuffer; its buffers are at least 2-byte aligned.
                unsafe { std::slice::from_raw_parts(data as *const i16, samples) }.to_vec()
            });
            let _ = unsafe { self.capture.ReleaseBuffer(frames) };
            out.push(RawPacket {
                at: stamp(qpc, flags),
                frames,
                flags,
                data: pcm,
            });
        }
    }
}

impl Drop for RawCapture {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// The QPC clock now, in seconds, the unit of `RawPacket::at`.
#[doc(hidden)]
pub fn qpc_seconds() -> f64 {
    qpc_now()
}

/// The default render endpoint's name and its `PKEY_AudioEndpoint_Disable_SysFx` value
/// (`Some(true)`: effects disabled, `None`: the endpoint does not say). Read only.
#[doc(hidden)]
pub fn default_render_effects() -> (Option<String>, Option<bool>) {
    const DISABLE_SYSFX: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
        pid: 5,
    };
    let Some(device) = enumerator()
        .ok()
        .and_then(|e| unsafe { e.GetDefaultAudioEndpoint(eRender, eConsole) }.ok())
    else {
        return (None, None);
    };
    let name = friendly_name(&device);
    let disabled = unsafe { device.OpenPropertyStore(STGM_READ) }
        .ok()
        .and_then(|s| unsafe { s.GetValue(&DISABLE_SYSFX) }.ok())
        .and_then(|v| u32::try_from(&v).ok())
        .map(|v| v != 0);
    (name, disabled)
}

// ---- activation ----

/// `IAudioClient::Initialize` for our fixed PCM format, then its capture service.
fn initialize_capture(client: &IAudioClient, flags: u32) -> Result<IAudioCaptureClient> {
    #[repr(C, align(8))]
    struct Format([u8; 18]);
    let format = Format(am::waveformatex());
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_100NS,
            0,
            format.0.as_ptr() as *const WAVEFORMATEX,
            None,
        )?;
        client.GetService()
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn activate_default(flow: EDataFlow) -> Result<IAudioClient> {
    let device = unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole)? };
    activate_device(&device)
}

fn activate_device(device: &IMMDevice) -> Result<IAudioClient> {
    crate::sessions::note_activation();
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivateHandler {
    done: mpsc::Sender<()>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivateHandler_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> Result<()> {
        // A system thread: join the MTA as every COM callback here does. Sending on
        // the channel is all it does; the waiter reads the result.
        let _com = com::ComGuard::mta();
        let _ = self.done.send(());
        Ok(())
    }
}

impl IAgileObject_Impl for ActivateHandler_Impl {}

type ActivateAsync = unsafe extern "system" fn(
    path: PCWSTR,
    riid: *const GUID,
    params: *const PROPVARIANT,
    handler: *mut c_void,
    operation: *mut *mut c_void,
) -> HRESULT;

/// `ActivateAudioInterfaceAsync`, resolved from the System32 mmdevapi at run time so
/// no import resolves through the exe folder before `pin_system_dlls` runs.
fn activate_async() -> Result<ActivateAsync> {
    static MODULE: OnceLock<std::result::Result<isize, HRESULT>> = OnceLock::new();
    let module = MODULE.get_or_init(|| {
        crate::dll::load_system("mmdevapi.dll")
            .map(|h| h.0 as isize)
            .map_err(|e| e.code())
    });
    let module = HMODULE(module.map_err(Error::from)? as *mut c_void);
    let f = unsafe { GetProcAddress(module, s!("ActivateAudioInterfaceAsync")) }
        .ok_or_else(Error::from_thread)?;
    // SAFETY: the documented signature of ActivateAudioInterfaceAsync.
    Ok(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, ActivateAsync>(f) })
}

/// Activates the process-loopback virtual device for `pid`, waiting at most
/// `min(wait, ACTIVATION_WAIT)`; a timed-out activation leaks its parameters (see below).
fn activate_process_loopback(pid: u32, include: bool, wait: Duration) -> Result<IAudioClient> {
    if let Some(refused) = cap_refusal() {
        return Err(refused);
    }
    crate::sessions::note_activation();
    let activate = activate_async()?;

    // AUDIOCLIENT_ACTIVATION_PARAMS and the PROPVARIANT pointing at it live on the
    // heap so a timed-out activation can leak them. The PROPVARIANT does not own the
    // blob and must never reach PropVariantClear, which the windows crate's
    // `Drop for PROPVARIANT` calls: that frees `params` under the Box that owns it
    // (measured: heap corruption on the next free). Hence `ManuallyDrop`.
    let params: Box<[u8; 12]> = Box::new(am::activation_params(pid, include));
    let mut variant: Box<ManuallyDrop<PROPVARIANT>> =
        Box::new(ManuallyDrop::new(PROPVARIANT::default()));
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: params.len() as u32,
            pBlobData: params.as_ptr() as *mut u8,
        };
    }

    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivateHandler { done: tx }.into();
    let mut raw = std::ptr::null_mut();
    unsafe {
        activate(
            w!("VAD\\Process_Loopback"),
            &IAudioClient::IID,
            &**variant,
            handler.as_raw(),
            &mut raw,
        )
        .ok()?;
    }
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    let operation = unsafe { IActivateAudioInterfaceAsyncOperation::from_raw(raw) };

    if rx.recv_timeout(wait.min(ACTIVATION_WAIT)).is_err() {
        // The service may still be reading the params blob: leak its bytes deliberately
        // rather than free memory under a live async operation.
        Box::leak(params);
        Box::leak(variant);
        std::mem::forget(handler);
        LEAKED_ACTIVATIONS.fetch_add(1, Ordering::SeqCst);
        return Err(Error::new(TIMEOUT_HR, TIMED_OUT_TEXT));
    }

    let mut hr = HRESULT(0);
    let mut activated: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut hr, &mut activated)? };
    hr.ok()?;
    activated.ok_or_else(|| Error::from(E_POINTER))?.cast()
}

fn device_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        if id.is_null() {
            return None;
        }
        let s = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const c_void));
        s
    }
}

/// `AUDCLNT_S_NO_SINGLE_PROCESS`: a success code from `GetProcessId` for a session that
/// spans processes. The system sounds session reports it too, with pid 0.
pub(crate) const NO_SINGLE_PROCESS: HRESULT = HRESULT(0x0889_000D);

/// `GetProcessId` read through the raw vtable, so `AUDCLNT_S_NO_SINGLE_PROCESS` is
/// seen instead of folded into `Ok`: `(pid, spans processes)`.
pub(crate) fn session_pid(details: &IAudioSessionControl2) -> Result<(u32, bool)> {
    let mut pid = 0u32;
    // SAFETY: the vtable slot is GetProcessId(this, *mut u32), called on a live
    // interface with a valid out pointer.
    let hr =
        unsafe { (Interface::vtable(details).GetProcessId)(Interface::as_raw(details), &mut pid) };
    if hr == NO_SINGLE_PROCESS {
        return Ok((pid, true));
    }
    hr.ok()?;
    Ok((pid, false))
}

/// One session as a route row, `key` left empty (the session watcher names it from the
/// process rows). The system sounds flag comes from `IsSystemSoundsSession`, never from
/// the pid or the `NO_SINGLE_PROCESS` code: an app's active session reports that code
/// too (spike S7, Photos).
pub(crate) fn session_row(
    details: &IAudioSessionControl2,
    device: &str,
    on_default: bool,
) -> Result<SessionRow> {
    let (pid, spans) = session_pid(details)?;
    let system_sounds = unsafe { details.IsSystemSoundsSession() } == HRESULT(0);
    let active = unsafe { details.GetState() }.is_ok_and(|st| st == AudioSessionStateActive);
    Ok(SessionRow {
        pid,
        key: String::new(),
        active,
        system_sounds,
        multi_process: spans && !system_sounds,
        device: device.to_string(),
        on_default,
    })
}

/// The active render device where `pid` plays, and whether it is the default device;
/// `None` when it has no session anywhere or enumeration fails. Virtual mixers assign
/// apps their own endpoints; the session table is the only place that routing is
/// visible. A device where the app's session is playing wins over one where it sits
/// idle (1.5 `41e5f04`, `audio_devices::pick_session_device`). Only a failure to create
/// the device enumerator is an error, as in 1.4. The sessions are read from the
/// watcher's snapshot and only the picked device is opened, so none is left to release
/// (1.5 `3de6f3c`).
fn find_session_device(pid: u32, sessions: &SnapshotReader) -> Result<Option<(IMMDevice, bool)>> {
    let enumerator = enumerator()?;
    // Without a fresh snapshot the caller falls back to process loopback, which
    // hears nothing of an app routed to its own device: say so, once per outage.
    static NO_LIST: AtomicBool = AtomicBool::new(false);
    let Some(snap) = fresh_snapshot(sessions) else {
        if !NO_LIST.swap(true, Ordering::SeqCst) {
            log::write(
                "audio: the session list is not available; an app routed to its own device is recorded as if it played on the default device until it is",
            );
        }
        return Ok(None);
    };
    NO_LIST.store(false, Ordering::SeqCst);
    let default_id = default_id_of(&enumerator);
    let (ids, seen) = session_devices(&snap.sessions, pid, default_id.as_deref());
    let Some(i) = ad::pick_session_device(&seen) else {
        return Ok(None);
    };
    let wide = HSTRING::from(ids[i].as_str());
    // Best-effort, as the search always was: a device gone since the snapshot is no
    // session device.
    let device = unsafe { enumerator.GetDevice(&wide) }
        .ok()
        .filter(|d| unsafe { d.GetState() }.is_ok_and(|st| st == DEVICE_STATE_ACTIVE));
    Ok(device.map(|d| (d, seen[i].is_default)))
}

/// The default render device's endpoint ID.
fn default_render_id() -> Option<String> {
    enumerator().ok().and_then(|e| default_id_of(&e))
}

fn default_id_of(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|d| device_id(&d))
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let value = unsafe { store.GetValue(&FRIENDLY_NAME) }.ok()?;
    let name = value.to_string();
    (!name.is_empty()).then_some(name)
}

fn is_render(device: &IMMDevice) -> bool {
    device
        .cast::<IMMEndpoint>()
        .and_then(|e| unsafe { e.GetDataFlow() })
        .is_ok_and(|f| f == eRender)
}

/// Every active output device, the default flagged, for the settings list.
pub fn output_devices() -> Vec<OutputDevice> {
    let run = || -> Result<Vec<OutputDevice>> {
        let enumerator = enumerator()?;
        let default_id = default_id_of(&enumerator);
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { devices.GetCount()? };
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(device) = (unsafe { devices.Item(i) }) else {
                continue;
            };
            let Some(id) = device_id(&device) else {
                continue;
            };
            out.push(OutputDevice {
                name: friendly_name(&device).unwrap_or_else(|| id.clone()),
                is_default: Some(&id) == default_id.as_ref(),
                id,
            });
        }
        Ok(out)
    };
    run().unwrap_or_default()
}

/// A session table: `(owner pid, playing)` per session.
type Sessions = Vec<(u32, bool)>;

/// Every active output device's ID and session table (`watched_table` of the watcher's
/// snapshot; `None` where that device's table could not be read); `None` when the
/// devices cannot be listed.
fn session_tables(
    enumerator: &IMMDeviceEnumerator,
    snap: Option<&AppsSnapshot>,
) -> Option<Vec<(String, Option<Sessions>)>> {
    let run = || -> Result<Vec<(String, Option<Sessions>)>> {
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { devices.GetCount()? };
        let mut out = Vec::new();
        for i in 0..count {
            let device = unsafe { devices.Item(i)? };
            // An endpoint with no readable ID could be a ticked one: fail the search.
            let id = device_id(&device).ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let table = watched_table(snap, &id);
            out.push((id, table));
        }
        Ok(out)
    };
    run().ok()
}

/// Extra device IDs already reported as skipped, so a ticked device that stays
/// unplugged costs one log line, not one per segment.
static REPORTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

const KEPT_OUT: &str = "an excluded app plays there, or its sessions could not be read";

fn report_missing(id: &str, why: &str) {
    let key = format!("{why}|{id}");
    let mut r = com::lock(&REPORTED);
    if !r.contains(&key) {
        r.push(key);
        drop(r);
        log::write(&format!("extra audio device skipped ({why}): {id}"));
    }
}

fn report_present(id: &str, name: &str) {
    let mut r = com::lock(&REPORTED);
    let before = r.len();
    r.retain(|k| !k.ends_with(&format!("|{id}")));
    let back = r.len() != before;
    drop(r);
    if back {
        log::write(&format!("extra audio device back: {name}"));
    }
}

/// The device is no longer kept out (it became the default, or the main stream hears
/// it): a later keep-out logs again.
fn forget_kept_out(id: &str) {
    let key = format!("{KEPT_OUT}|{id}");
    com::lock(&REPORTED).retain(|k| *k != key);
}

/// Re-checks the opened extras during a segment while keep-out is on
/// (`audio_devices::check_extra`): Discord can start, or join voice on a ticked device,
/// after the segment's plan found it elsewhere. Pump thread only after construction.
struct ExtraGuard {
    /// `audioExclude` names, never empty.
    keep_out: Vec<String>,
    /// The excluded process tree; `None` when the process snapshot failed.
    excluded: Option<Vec<u32>>,
    /// Session owners on the opened extras at the last check; the tree is re-read only
    /// when this changes, so a steady segment costs one session listing per device a
    /// second and no process snapshot.
    pids: Vec<u32>,
    checked: Instant,
}

impl ExtraGuard {
    fn refresh_tree(&mut self) {
        self.excluded = crate::native::process_rows()
            .map(|r| dejavu_core::procs::excluded_tree(&self.keep_out, &r));
    }
}

/// Opened extras where the captured app also plays, on the include route, logged once
/// per device (`audio_devices::doubled_by_main`).
static DOUBLED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Opens what `audio_devices::plan_extras` decides; returns the streams, the route
/// suffix and the keep-out guard that re-checks them. Any failure costs only that
/// device, never the main stream.
fn open_extras(
    wanted: &Extras,
    main_device_id: Option<&str>,
    main: MainHears,
    app_pid: u32,
    sessions: &SnapshotReader,
) -> (Vec<Extra>, String, Option<ExtraGuard>) {
    let mut out = Vec::new();
    if wanted.devices.is_empty() {
        return (out, String::new(), None);
    }
    let enumerator = match enumerator() {
        Ok(e) => e,
        Err(e) => {
            log::write(&format!(
                "extra audio devices unavailable: {}",
                error_text(e)
            ));
            return (out, String::new(), None);
        }
    };
    let default_id = default_id_of(&enumerator);
    let mut guard = ExtraGuard {
        keep_out: wanted.keep_out.clone(),
        excluded: Some(Vec::new()),
        pids: Vec::new(),
        checked: Instant::now(),
    };
    let watch = main != MainHears::EveryDeviceMinusExcluded && !guard.keep_out.is_empty();
    let app_tree = (main == MainHears::AppOnEveryDevice && app_pid > 0).then(|| {
        match crate::native::process_rows() {
            Some(r) => dejavu_core::procs::pid_tree(app_pid, &r),
            None => vec![app_pid],
        }
    });
    let tables = (watch || app_tree.is_some())
        .then(|| session_tables(&enumerator, fresh_snapshot(sessions).as_deref()))
        .flatten();
    // Fails closed: a failed process snapshot or device listing keeps every ticked
    // device out, and a device whose sessions cannot be read is kept out.
    let mut excluded_devices = Some(Vec::new());
    if watch {
        guard.refresh_tree();
        excluded_devices = match (&guard.excluded, &tables) {
            (Some(tree), Some(tables)) => Some(
                tables
                    .iter()
                    .filter(|(_, t)| {
                        t.as_ref()
                            .is_none_or(|t| t.iter().any(|s| tree.contains(&s.0)))
                    })
                    .map(|(id, _)| id.clone())
                    .collect(),
            ),
            _ => {
                log::write(
                    "extra audio devices: could not check where excluded apps play; ticked devices are left out this segment",
                );
                None
            }
        };
    }
    let app_devices: Vec<String> = match (&app_tree, &tables) {
        (Some(tree), Some(tables)) => tables
            .iter()
            .filter(|(_, t)| {
                t.as_ref()
                    .is_some_and(|t| t.iter().any(|s| s.1 && tree.contains(&s.0)))
            })
            .map(|(id, _)| id.clone())
            .collect(),
        _ => Vec::new(),
    };
    let plan = ad::plan_extras(
        &wanted.devices,
        default_id.as_deref(),
        main_device_id,
        main,
        excluded_devices.as_deref(),
    );
    let name_of = |id: &str| {
        let wide = HSTRING::from(id);
        unsafe { enumerator.GetDevice(&wide) }
            .ok()
            .and_then(|d| friendly_name(&d))
            .unwrap_or_else(|| id.to_string())
    };
    let mut suffix = String::new();
    if !plan.heard_by_main.is_empty() {
        let names: Vec<String> = plan.heard_by_main.iter().map(|id| name_of(id)).collect();
        suffix.push_str(&format!(" (already hears {})", names.join(", ")));
    }
    for id in &wanted.devices {
        // Opened ones are cleared, with a log line, by `report_present`.
        let listed = |l: &[String]| l.iter().any(|k| ad::same_id(k, id));
        if !listed(&plan.kept_out) && !listed(&plan.open) {
            forget_kept_out(id);
        }
    }
    for id in &plan.kept_out {
        report_missing(id, KEPT_OUT);
    }
    for id in &plan.open {
        let wide = HSTRING::from(id.as_str());
        let Ok(device) = (unsafe { enumerator.GetDevice(&wide) }) else {
            report_missing(id, "unknown device");
            continue;
        };
        if !unsafe { device.GetState() }.is_ok_and(|st| st == DEVICE_STATE_ACTIVE) {
            report_missing(id, "not connected");
            continue;
        }
        if !is_render(&device) {
            report_missing(id, "not an output device");
            continue;
        }
        let name = friendly_name(&device).unwrap_or_else(|| id.clone());
        // A watched device's table was read from the snapshot above (one that gave
        // none is kept out by the plan), and is read from it again each second.
        let flags = am::AUDCLNT_STREAMFLAGS_LOOPBACK
            | am::AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | am::AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let opened = activate_device(&device)
            .and_then(|c| initialize_capture(&c, flags).map(|cap| (c, cap)));
        match opened {
            Ok((client, capture)) => {
                report_present(id, &name);
                out.push(Extra {
                    id: id.clone(),
                    name,
                    client,
                    capture,
                    mixer: DriftMixer::new(CHANNELS as usize, RATE),
                    dead: false,
                });
            }
            Err(e) => report_missing(id, &error_text(e)),
        }
    }
    for e in &out {
        suffix.push_str(" + ");
        suffix.push_str(&e.name);
    }
    let ids: Vec<String> = out.iter().map(|e| e.id.clone()).collect();
    for id in ad::doubled_by_main(&ids, &app_devices, main) {
        let mut d = com::lock(&DOUBLED);
        if d.iter().any(|x| ad::same_id(x, &id)) {
            continue;
        }
        d.push(id.clone());
        drop(d);
        log::write(&format!(
            "extra audio device {}: the captured app plays there too, so its sound there is in the clip twice (as in 1.5)",
            name_of(&id)
        ));
    }
    let guard = (watch && !out.is_empty()).then_some(guard);
    (out, suffix, guard)
}

/// Diagnostic: every active render device and the pids with sessions on it, one
/// `dump_line` per device, joined with `\r\n`. This table is the ground truth
/// per-app routing hides in. A failure is reported as the text of the error.
pub fn dump_audio_sessions() -> String {
    let run = || -> Result<String> {
        let enumerator = enumerator()?;
        // The sessions as the process's own watcher holds them (a device it does not
        // hold whole lists none).
        let snap = session_reader(&LiveApps::default()).first_snapshot(Duration::from_secs(1));
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| device_id(&d));
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { devices.GetCount()? };
        let mut lines = Vec::new();
        for i in 0..count {
            let Ok(device) = (unsafe { devices.Item(i) }) else {
                continue;
            };
            let id = device_id(&device);
            let pids: Vec<(u32, Option<String>)> = id
                .as_deref()
                .and_then(|id| watched_table(snap.as_deref(), id))
                .unwrap_or_default()
                .into_iter()
                .map(|(pid, _)| (pid, crate::native::process_name(pid)))
                .collect();
            lines.push(am::dump_line(id.as_deref(), id == default_id, &pids));
        }
        Ok(lines.join("\r\n"))
    };
    run().unwrap_or_else(|e| format!("audio session dump failed: {}", hr_text(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_packet_is_no_gap_in_the_reference() {
        // Sound, a packet the device flags silent, sound again: one clock, no new
        // stretch, so no member is asked to measure again from its newest frame.
        let (mut gap, mut disc) = (false, false);
        assert_eq!(reference_flags(&mut gap, &mut disc, true), 0);
        assert_eq!(reference_flags(&mut gap, &mut disc, false), 0);
        assert_eq!(reference_flags(&mut gap, &mut disc, true), 0);
        // Synthesized silence or a resync (the pacing sets the gap): the next packet with
        // data starts a new stretch, and only that one.
        gap = true;
        assert_eq!(reference_flags(&mut gap, &mut disc, false), 0);
        assert_eq!(
            reference_flags(&mut gap, &mut disc, true),
            am::DATA_DISCONTINUITY
        );
        assert_eq!(reference_flags(&mut gap, &mut disc, true), 0);
        // A device discontinuity waits for the next packet with data too.
        disc = true;
        assert_eq!(reference_flags(&mut gap, &mut disc, false), 0);
        assert_eq!(
            reference_flags(&mut gap, &mut disc, true),
            am::DATA_DISCONTINUITY
        );
        assert!(!gap && !disc);
    }

    #[test]
    fn guard_flags_hold_mutes_without_a_hit_and_clears() {
        let f = GuardFlags::default();
        assert!(
            !f.record(am::GuardCheck::Held),
            "a hold never ends the checking"
        );
        assert!(f.muted() && !f.hit());
        assert!(f.held());
        assert!(!f.record(am::GuardCheck::Held));
        assert!(!f.record(am::GuardCheck::Clear));
        assert!(!f.muted() && !f.hit() && !f.held());
        // A check that cannot run is not a hold, and does not end one.
        assert!(!f.record(am::GuardCheck::Blind));
        assert!(!f.held());
        assert!(!f.record(am::GuardCheck::Held));
        assert!(!f.record(am::GuardCheck::Blind));
        assert!(f.held());
    }

    #[test]
    fn main_source_follows_the_planned_route() {
        let source = |route: Option<TrackOne>, system: bool| {
            let mut p = AudioPlan::mix_only(7, true, system, false, &Extras::default());
            p.route = route;
            let m = main_source(&p);
            (m.pid, m.include, m.system, m.held_whole)
        };
        // No planned route: the plan's own fields.
        assert_eq!(source(None, true), (7, true, true, false));
        assert_eq!(source(None, false), (7, true, false, false));
        // The endpoint and the sum capture the default device whole.
        assert_eq!(
            source(Some(TrackOne::Endpoint), true),
            (0, false, true, false)
        );
        let sum = TrackOne::Sum { members: vec![9] };
        assert_eq!(source(Some(sum), true), (0, false, true, false));
        assert_eq!(
            source(Some(TrackOne::MicOnly), true),
            (0, false, false, false)
        );
        assert_eq!(
            source(Some(TrackOne::Exclude { root: 5 }), true),
            (5, false, true, false)
        );
        assert_eq!(
            source(Some(TrackOne::AppOnly { pid: 6 }), true),
            (6, true, true, false)
        );
        // Fail closed on a tree: the exclude capture, held by the guard while it must.
        let held = |root: u32| TrackOne::FailClosed {
            root,
            held_roots: vec![8],
            held: vec!["b".into()],
        };
        assert_eq!(source(Some(held(5)), true), (5, false, true, false));
        // Fail closed with nothing to exclude: no capture, held for the whole segment.
        assert_eq!(source(Some(held(0)), true), (0, false, false, true));
        // System audio off is not a hold.
        assert_eq!(source(Some(held(0)), false), (0, false, false, false));
        assert_eq!(source(Some(held(5)), false), (5, false, false, false));
    }

    #[test]
    fn a_lost_root_is_logged_once_a_session() {
        let key = format!("p7f-lost-root-{}", std::process::id());
        report_lost_root(&key);
        report_lost_root(&key);
        let n = com::lock(&LOST_REPORTED)
            .iter()
            .filter(|k| **k == key)
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn activation_cap_refuses_before_any_activation() {
        assert!(cap_refusal().is_none(), "nothing is refused below the cap");
        set_activation_leaks_for_test(MAX_LEAKED_ACTIVATIONS);
        let r = activate_process_loopback(4, true, Duration::from_millis(10));
        // A sum member is refused the same way, and is not counted as an activation.
        let members = member_activations();
        let m = open_member(4, Duration::from_millis(10));
        let members_after = member_activations();
        assert_eq!(
            activation_leaks(),
            MAX_LEAKED_ACTIVATIONS,
            "the refusal leaks nothing"
        );
        set_activation_leaks_for_test(0);
        let Err(e) = r else {
            panic!("not refused at the cap");
        };
        assert_eq!(e.code(), TIMEOUT_HR);
        assert!(e.message().contains("cap reached"), "{}", e.message());
        assert!(activation_capped(&e));
        assert!(m.is_err_and(|e| activation_capped(&e)));
        assert_eq!(members_after, members);
    }

    #[test]
    fn frames_captured_while_a_kept_out_app_ran_stay_closed_after_it_exits() {
        use am::GuardCheck::{Blind, Clear, Held, Hit};
        let hold = |flags: &Arc<GuardFlags>| MixHold {
            from: 0,
            sys: VecDeque::new(),
            mic: VecDeque::new(),
            flags: Arc::clone(flags),
            closed_to: 0,
            out: Vec::new(),
        };
        // Capture time of mix position `p`.
        let t = |p: i64| 100.0 + p as f64 / RATE as f64;
        let flags = Arc::new(GuardFlags::default());
        let mut h = hold(&flags);
        // Captured under a clear guard: open.
        h.mark(0, 100, t(0));
        assert_eq!(h.closed_to, 0);
        assert_eq!(h.closed(0, 100), 0);
        // The held app runs: muted now, and what is captured meanwhile is closed.
        flags.record_at(Held, t(100));
        h.mark(100, 200, t(100));
        assert_eq!(h.closed(0, 100), 100);
        // A check that cannot run in between changes nothing about that.
        flags.record_at(Blind, t(300));
        h.mark(300, 100, t(300));
        // The app exited and a check came back clear (its tail ends at position 400):
        // the guard no longer mutes, but the frames captured up to that check still
        // hold the app's last sound.
        flags.record_at(Clear, t(400) - HELD_TAIL);
        assert!(!flags.muted() && !flags.held());
        h.mark(400, 100, t(400));
        assert_eq!(h.closed_to, 400);
        assert_eq!(
            h.closed(100, 200),
            200,
            "frames 100..300 were captured held"
        );
        assert_eq!(
            h.closed(300, 200),
            100,
            "frames 300..400 too, 400..500 are open"
        );
        assert_eq!(h.closed(400, 100), 0);
        assert_eq!(h.closed(450, 0), 0);
        // A blind span alone is vouched for by the next clear check, as before.
        let flags = Arc::new(GuardFlags::default());
        let mut h = hold(&flags);
        flags.record_at(Blind, t(0));
        h.mark(0, 100, t(0));
        assert_eq!(h.closed(0, 100), 100);
        flags.record_at(Clear, t(100));
        assert_eq!(h.closed(0, 100), 0);
        // A hit mutes everything written from then on.
        flags.record_at(Hit, t(100));
        assert_eq!(h.closed(0, 100), 100);
    }

    #[test]
    fn a_held_apps_frames_read_after_the_clear_check_stay_closed() {
        use am::GuardCheck::{Clear, Held};
        let hold = |flags: &Arc<GuardFlags>| MixHold {
            from: 0,
            sys: VecDeque::new(),
            mic: VecDeque::new(),
            flags: Arc::clone(flags),
            closed_to: 0,
            out: Vec::new(),
        };
        let r = RATE as i64;
        // Capture time of mix position `p`: position 0 is captured at 10 s.
        let t = |p: i64| 10.0 + p as f64 / RATE as f64;
        let flags = Arc::new(GuardFlags::default());
        let mut h = hold(&flags);
        // Held at 10 s; the app exits; the check at 11 s comes back clear before the
        // pump has read the frames of 10.5 s to 11 s (a late pump).
        flags.record_at(Held, t(0));
        h.mark(0, r / 2, t(0));
        assert_eq!(h.closed_to, r / 2);
        flags.record_at(Clear, t(r));
        assert!(!flags.held() && !flags.muted());
        // Read after the clear check, captured before it: closed.
        h.mark(r / 2, r / 2, t(r / 2));
        assert_eq!(h.closed_to, r);
        // Captured across the check: closed up to the check plus the tail.
        let tail = (HELD_TAIL * RATE as f64).ceil() as i64;
        h.mark(r, r / 2, t(r));
        assert_eq!(h.closed_to, r + tail);
        // Captured past the tail: open.
        h.mark(r + r / 2, r / 2, t(r + r / 2));
        assert_eq!(h.closed_to, r + tail);
        assert_eq!(h.closed(r + r / 2, r / 2), 0);
        // A whole held span the pump never read until after the clear: closed too.
        let flags = Arc::new(GuardFlags::default());
        let mut h = hold(&flags);
        flags.record_at(Held, t(0));
        flags.record_at(Clear, t(r));
        h.mark(0, r, t(0));
        assert_eq!(h.closed_to, r);
        // A packet without a capture time read right after the clear: closed whole.
        let flags = Arc::new(GuardFlags::default());
        let mut h = hold(&flags);
        flags.record_at(Held, qpc_now());
        flags.record_at(Clear, qpc_now());
        h.mark(0, 480, f64::NAN);
        assert_eq!(h.closed_to, 480);
        // A clear check after a blind span, never held, closes nothing.
        let flags = Arc::new(GuardFlags::default());
        let mut h = hold(&flags);
        flags.record_at(am::GuardCheck::Blind, t(0));
        flags.record_at(Clear, t(r));
        h.mark(0, r, t(0));
        assert_eq!(h.closed_to, 0);
    }

    #[test]
    fn track_one_reads_held_from_a_fail_closed_start_until_the_closed_frames_are_written() {
        use am::GuardCheck::{Blind, Clear};
        let hold_s = GUARD_HOLD.as_secs_f64();
        // Never held: not reported held, before or after a clear check.
        let f = GuardFlags::default();
        assert!(!f.track_one_held(50.0));
        f.record_at(Clear, 50.0);
        assert!(!f.track_one_held(50.0));
        // A blind check is reported until one runs.
        f.record_at(Blind, 51.0);
        assert!(f.track_one_held(51.0));
        f.record_at(Clear, 52.0);
        assert!(!f.track_one_held(52.0));
        // A fail-closed segment is held from its start, before its first check.
        let f = GuardFlags::default();
        f.start_held();
        assert!(f.held() && !f.muted());
        assert!(f.track_one_held(10.0));
        // After the clear check, the frames captured before it are still waiting in
        // the hold: reported held until they are written.
        f.record_at(Clear, 11.0);
        assert!(f.track_one_held(11.0));
        assert!(f.track_one_held(11.0 + HELD_TAIL + hold_s - 0.01));
        assert!(!f.track_one_held(11.0 + HELD_TAIL + hold_s + 0.01));
    }

    #[test]
    fn guard_flags_mute_while_blind_and_stay_hit() {
        use am::GuardCheck::{Blind, Clear, Held, Hit};
        let f = GuardFlags::default();
        assert!(!f.record(Clear));
        assert!(!f.muted() && !f.hit());
        // A held tree mutes like a blind check and asks for no new segment either.
        assert!(!f.record(Held));
        assert!(f.muted() && !f.hit());
        assert!(!f.record(Clear));
        assert!(!f.muted() && !f.hit());
        // A check that could not run mutes, and asks for no new segment.
        assert!(!f.record(Blind));
        assert!(f.muted() && !f.hit());
        assert!(!f.record(Blind));
        assert!(f.muted() && !f.hit());
        // The next one that runs vouches for what is held.
        assert!(!f.record(Clear));
        assert!(!f.muted() && !f.hit());
        // A hit ends the checking and stays for the segment.
        assert!(f.record(Hit));
        assert!(f.muted() && f.hit());
        assert!(!f.record(Clear));
        assert!(f.muted() && f.hit());
    }

    #[test]
    fn guard_loop_runs_until_a_hit_or_its_stop() {
        use am::GuardCheck::{Blind, Clear, Hit};
        let poll = Duration::from_millis(1);
        // Blind, clear, hit: three checks, then no more.
        let f = GuardFlags::default();
        let (_tx, rx) = mpsc::channel::<()>();
        let mut script = [Blind, Clear, Hit, Clear].into_iter();
        let mut checks = 0;
        run_mix_guard(
            || {
                checks += 1;
                script.next().unwrap()
            },
            &f,
            &rx,
            poll,
            false,
        );
        assert_eq!(checks, 3);
        assert!(f.hit());
        // Blind throughout: muted, never a new segment, and the loop ends on its stop.
        let f = Arc::new(GuardFlags::default());
        let (tx, rx) = mpsc::channel::<()>();
        let seen = Arc::new(AtomicU32::new(0));
        let t = {
            let (f, seen) = (Arc::clone(&f), Arc::clone(&seen));
            thread::spawn(move || {
                run_mix_guard(
                    || {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Blind
                    },
                    &f,
                    &rx,
                    poll,
                    false,
                )
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while seen.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
            thread::sleep(poll);
        }
        assert!(seen.load(Ordering::SeqCst) >= 3);
        assert!(f.muted() && !f.hit());
        drop(tx);
        t.join().unwrap();
    }

    #[test]
    fn a_forced_blind_check_is_blind_then_the_real_list_is_read() {
        // No process has this name, so a check that runs is clear.
        let g = MixGuard {
            names: vec!["dejavu-no-such-client".into()],
            root: 0,
            route: None,
            live: Arc::default(),
            side_roots: Vec::new(),
            side_hits: Arc::default(),
            whole: None,
        };
        blind_guard_checks_for_test(2);
        assert_eq!(g.check(), am::GuardCheck::Blind);
        assert_eq!(g.check(), am::GuardCheck::Blind);
        // The forced checks are used up and the real list is read: never blind. What
        // it holds is this PC's (a real Discord client is a hit, whatever `names`
        // holds), so the states are asserted on lists of the test's own.
        assert_ne!(g.check(), am::GuardCheck::Blind);
        let rows = |names: &[&str]| -> Vec<(u32, u32, String)> {
            let mut out = vec![(4, 0, "System".to_string())];
            for (i, n) in names.iter().enumerate() {
                out.push((100 + i as u32, 4, n.to_string()));
            }
            out
        };
        assert_eq!(g.check_rows(None), am::GuardCheck::Blind);
        assert_eq!(
            g.check_rows(Some(&rows(&["explorer", "game"]))),
            am::GuardCheck::Clear
        );
        assert_eq!(
            g.check_rows(Some(&rows(&["explorer", "dejavu-no-such-client"]))),
            am::GuardCheck::Hit,
            "a kept-out name on the endpoint route"
        );
        assert_eq!(
            g.check_rows(Some(&rows(&["explorer", "Discord"]))),
            am::GuardCheck::Hit,
            "a Discord client is kept out whatever the names hold"
        );
        // The exclude route keeps the tree of its root out, and no second client.
        let exclude = MixGuard {
            root: 100,
            ..g.clone()
        };
        assert_eq!(
            exclude.check_rows(Some(&rows(&["Discord", "game"]))),
            am::GuardCheck::Clear
        );
        assert_eq!(
            exclude.check_rows(Some(&rows(&["Discord", "game", "Vesktop"]))),
            am::GuardCheck::Hit,
            "a second client the route cannot keep out (dd4f0dd reversed)"
        );
        // A planned route reads the keys kept out and the members at every check: an
        // app turned off mid-segment is a hit at the next one.
        let me = std::env::current_exe().unwrap();
        let me = me.file_stem().unwrap().to_string_lossy().to_string();
        let live = Arc::new(LiveApps::default());
        let endpoint = MixGuard {
            route: Some(TrackOne::Endpoint),
            live: Arc::clone(&live),
            ..g.clone()
        };
        // (No Clear is asserted on the endpoint route: a Discord client running on
        // this PC is a hit there, with no key listed.)
        *write(&live.k_keys) = vec![me.clone()];
        assert_eq!(endpoint.check(), am::GuardCheck::Hit);
        // On the sum route a kept-out process counts only inside a member's tree.
        let sum = MixGuard {
            route: Some(TrackOne::Sum {
                members: Vec::new(),
            }),
            live: Arc::clone(&live),
            ..g.clone()
        };
        assert_eq!(sum.check(), am::GuardCheck::Clear);
        *write(&live.members) = vec![std::process::id()];
        assert_eq!(sum.check(), am::GuardCheck::Hit);
    }

    #[test]
    fn a_whole_device_segment_is_guarded_on_its_device() {
        // Task 15': an exclude-route segment recorded from the default device whole.
        // Discord (10, its child 11) plays on Chat; the game (30) on the device.
        let rows = |extra: &[(u32, u32, &str)]| -> Vec<(u32, u32, String)> {
            let mut r = vec![
                (10, 1, "Discord".to_string()),
                (11, 10, "Discord".to_string()),
                (30, 1, "game".to_string()),
            ];
            r.extend(extra.iter().map(|(p, q, n)| (*p, *q, n.to_string())));
            r
        };
        let live = Arc::new(LiveApps::default());
        *write(&live.k_keys) = vec!["discord".into()];
        let g = MixGuard {
            names: Vec::new(),
            root: 0,
            route: Some(TrackOne::Exclude { root: 10 }),
            live,
            side_roots: Vec::new(),
            side_hits: Arc::default(),
            whole: Some("{gaming}".into()),
        };
        let r = rows(&[]);
        assert_eq!(
            g.check_with(Some(&r), Some(Some(&[30]))),
            am::GuardCheck::Clear
        );
        assert_eq!(
            g.check_with(Some(&r), Some(Some(&[30, 11]))),
            am::GuardCheck::Hit,
            "Discord moved its output onto the captured device"
        );
        let sonar = rows(&[(90, 1, "SteelSeriesSonar")]);
        assert_eq!(
            g.check_with(Some(&sonar), Some(Some(&[90]))),
            am::GuardCheck::Hit,
            "a mixer started rendering on the captured device"
        );
        assert_eq!(
            g.check_with(Some(&r), Some(None)),
            am::GuardCheck::Blind,
            "a session list that cannot be trusted fails closed"
        );
        assert_eq!(g.check_rows(Some(&r)), am::GuardCheck::Blind);
        // The exclude route without a whole device is checked as before.
        let exclude = MixGuard {
            whole: None,
            ..g.clone()
        };
        assert_eq!(exclude.check_rows(Some(&r)), am::GuardCheck::Clear);
    }

    #[test]
    fn a_new_session_is_found_inside_the_hold() {
        // A session created on the captured device is in a snapshot within one
        // rebuild wait, and the next check (one poll later) mutes it while its first
        // frames are still in the hold, with 200 ms left for the rebuild itself and the
        // process list.
        const MARGIN: u128 = 200;
        const {
            assert!(
                audio_route::REBUILD_EVERY.as_millis() + DEFAULT_POLL.as_millis() + MARGIN
                    <= GUARD_HOLD.as_millis()
            )
        };
        // One late publish of the watcher is not a mute; a wedged watcher still is.
        const { assert!(WHOLE_STALE.as_millis() >= 2 * crate::sessions::REFRESH_EVERY.as_millis()) };
        const { assert!(WHOLE_STALE.as_millis() <= WATCH_STALE.as_millis()) };
    }

    #[test]
    fn an_unheard_note_is_logged_again_after_another_route() {
        let last = Mutex::new(String::new());
        let note = || "audio: Media is not in track 1".to_string();
        assert_eq!(changed_note(&last, note()), Some(note()));
        // A steady setup logs it once.
        assert_eq!(changed_note(&last, note()), None);
        // A segment on the exclude route clears it, logging nothing.
        assert_eq!(changed_note(&last, String::new()), None);
        // The whole route is back with the same device left out: logged again.
        assert_eq!(changed_note(&last, note()), Some(note()));
    }

    #[test]
    fn the_whole_route_is_chosen_only_when_every_kept_out_app_plays_elsewhere() {
        let key = |n: &str| dejavu_core::apps::app_key(n).unwrap();
        let rows: Vec<(u32, u32, String)> = [
            (40, 1, "Spotify"),
            (41, 40, "renderer"),
            (50, 1, "Discord"),
            (51, 50, "helper"),
            (30, 1, "game"),
            (90, 1, "SteelSeriesSonar"),
        ]
        .iter()
        .map(|(p, q, n)| (*p, *q, n.to_string()))
        .collect();
        let k = vec![key("Spotify")];
        let g = "{gaming}";
        let row = |pid: u32, device: &str| SessionRow {
            pid,
            key: String::new(),
            active: true,
            system_sounds: false,
            multi_process: false,
            device: device.to_string(),
            on_default: ad::same_id(device, g),
        };
        let with = |sessions: Vec<SessionRow>, watched: &[&str]| AppsSnapshot {
            sessions,
            watched: watched.iter().map(|w| w.to_string()).collect(),
            ..AppsSnapshot::default()
        };
        let base = vec![
            row(51, "{chat}"),
            row(41, "{media}"),
            row(30, g),
            row(90, "{headset}"),
        ];
        let all = [g, "{chat}", "{media}"];
        let snap = with(base.clone(), &all);
        let (devices, mut kept, mixers) =
            whole_route_devices(&rows, &k, 40, Some(&snap), Some(g)).unwrap();
        assert_eq!(devices, ["{chat}", "{media}"]);
        kept.sort_unstable();
        assert_eq!(kept, [40, 41, 50, 51]);
        assert_eq!(mixers, [90]);
        // The default device compares as the config compares ids.
        assert!(whole_route_devices(&rows, &k, 40, Some(&snap), Some("{GAMING}")).is_some());
        // A kept-out app with a session on the default device, idle too: exclude route.
        let mut s = base.clone();
        s.push(SessionRow {
            active: false,
            ..row(50, g)
        });
        assert!(whole_route_devices(&rows, &k, 40, Some(&with(s, &all)), Some(g)).is_none());
        // A mixer that plays on the default device may replay Chat there.
        let mut s = base.clone();
        s.push(row(90, g));
        assert!(whole_route_devices(&rows, &k, 40, Some(&with(s, &all)), Some(g)).is_none());
        // No snapshot, a default device the watcher does not hold whole, or no default.
        assert!(whole_route_devices(&rows, &k, 40, None, Some(g)).is_none());
        let unwatched = with(base.clone(), &["{chat}", "{media}"]);
        assert!(whole_route_devices(&rows, &k, 40, Some(&unwatched), Some(g)).is_none());
        assert!(whole_route_devices(&rows, &k, 40, Some(&snap), None).is_none());
        // No kept-out session anywhere: nothing says where it plays.
        let none = with(vec![row(30, g)], &all);
        assert!(whole_route_devices(&rows, &k, 40, Some(&none), Some(g)).is_none());
        // Keys that name no process: the device could hold one of them.
        let unlisted = vec![key("Spotify"), audio_route::UNLISTED_OFF.to_string()];
        assert!(whole_route_devices(&rows, &unlisted, 40, Some(&snap), Some(g)).is_none());
        // A snapshot older than `WHOLE_STALE`: exclude route.
        let Some(old) = Instant::now().checked_sub(WHOLE_STALE + Duration::from_millis(100)) else {
            return;
        };
        let stale = AppsSnapshot { taken: old, ..snap };
        assert!(whole_route_devices(&rows, &k, 40, Some(&stale), Some(g)).is_none());
    }

    #[test]
    fn the_guard_sets_side_hits_from_the_rows_it_checks() {
        // One Own track whose capture is this process's tree; the test process is the
        // app, turned Off mid-segment.
        let me = std::env::current_exe().unwrap();
        let me = me.file_stem().unwrap().to_string_lossy().to_string();
        let live = Arc::new(LiveApps::default());
        let hits: Arc<Vec<AtomicBool>> = Arc::new(vec![AtomicBool::new(false)]);
        let g = MixGuard {
            names: Vec::new(),
            root: 0,
            route: Some(TrackOne::Sum {
                members: Vec::new(),
            }),
            live: Arc::clone(&live),
            side_roots: vec![vec![std::process::id()]],
            side_hits: Arc::clone(&hits),
            whole: None,
        };
        g.check();
        assert!(!hits[0].load(Ordering::SeqCst), "nothing kept out yet");
        *write(&live.k_keys) = vec![me];
        g.check();
        assert!(
            hits[0].load(Ordering::SeqCst),
            "the app turned Off is a hit"
        );
        *write(&live.k_keys) = Vec::new();
        g.check();
        assert!(!hits[0].load(Ordering::SeqCst), "and clear again");
        // A check that cannot read the process list mutes the track (fail closed).
        blind_guard_checks_for_test(1);
        assert_eq!(g.check(), am::GuardCheck::Blind);
        assert!(
            hits[0].load(Ordering::SeqCst),
            "blind is a hit for the side track"
        );
    }

    #[test]
    fn the_guard_keeps_checking_after_a_hit_while_side_tracks_are_watched() {
        use am::GuardCheck::{Clear, Hit};
        let f = GuardFlags::default();
        let (tx, rx) = mpsc::channel::<()>();
        let mut script = [Clear, Hit, Clear, Clear].into_iter();
        let mut checks = 0;
        run_mix_guard(
            || {
                checks += 1;
                match script.next() {
                    Some(c) => c,
                    None => {
                        // Ends the loop at its next wait.
                        let _ = tx.send(());
                        Clear
                    }
                }
            },
            &f,
            &rx,
            Duration::from_millis(1),
            true,
        );
        assert_eq!(checks, 5, "every check ran, past the hit");
        assert!(f.hit(), "the hit stays set for the segment");
    }

    #[test]
    fn parallel_opens_do_not_wait_on_a_stuck_one() {
        let began = Instant::now();
        let jobs: Vec<Box<dyn FnOnce() -> u32 + Send>> = vec![
            Box::new(|| 1),
            Box::new(|| {
                thread::sleep(Duration::from_millis(1500));
                2
            }),
            Box::new(|| 3),
            Box::new(|| panic!("an activation that panics")),
        ];
        let out = open_all(jobs, began + Duration::from_millis(300));
        assert_eq!(out, [Some(1), None, Some(3), None]);
        let took = began.elapsed();
        assert!(
            took >= Duration::from_millis(250) && took < Duration::from_millis(1000),
            "{took:?}"
        );
    }

    #[test]
    fn the_cap_error_is_told_from_a_timeout() {
        assert!(activation_capped(&Error::new(TIMEOUT_HR, CAP_TEXT)));
        assert!(!activation_capped(&Error::new(TIMEOUT_HR, TIMED_OUT_TEXT)));
        assert!(!activation_capped(&Error::from(E_POINTER)));
    }

    #[test]
    fn held_frames_lose_the_system_part_when_muted() {
        let hold = || MixHold {
            from: 0,
            sys: VecDeque::from(vec![100, 100, 200, 200, i16::MAX, i16::MIN, 7, 7]),
            mic: VecDeque::from(vec![1, 2, 3, 4, 5, -5, 9, 9]),
            flags: Arc::default(),
            closed_to: 0,
            out: Vec::new(),
        };
        let mut h = hold();
        assert_eq!(h.take(3, 0), [101, 102, 203, 204, i16::MAX, i16::MIN]);
        assert_eq!((h.sys.len(), h.mic.len()), (2, 2));
        // More than is held: what is there.
        assert_eq!(h.take(5, 0), [16, 16]);
        let mut h = hold();
        assert_eq!(h.take(3, 3), [1, 2, 3, 4, 5, -5]);
        assert_eq!(h.take(1, 0), [16, 16]);
        // Closed for its first frames only: those are the mic alone, the rest is mixed.
        let mut h = hold();
        assert_eq!(h.take(4, 2), [1, 2, 3, 4, i16::MAX, i16::MIN, 16, 16]);
    }

    /// Held frames numbered 1.. (one value per frame, both channels).
    fn held(frames: i16) -> VecDeque<i16> {
        (1..=frames).flat_map(|f| [f, f]).collect()
    }

    fn frames(p: &VecDeque<i16>) -> Vec<i16> {
        p.iter().step_by(2).copied().collect()
    }

    #[test]
    fn restamp_silence_the_mix_wrote_moves_held_frames_on() {
        // Held at 100..110; the mix wrote 4 frames of silence its stamps do not count,
        // seen at its position 105: frames from 101 on (stamps from the new packet)
        // move 4 later.
        let (mut s, mut p) = (100, held(10));
        assert_eq!(restamp(&mut s, &mut p, 105, -4), 0);
        assert_eq!(s, 100);
        assert_eq!(frames(&p), [1, 0, 0, 0, 0, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        // All held frames past the change: the start moves.
        let (mut s, mut p) = (120, held(3));
        restamp(&mut s, &mut p, 105, -4);
        assert_eq!((s, frames(&p)), (124, vec![1, 2, 3]));
        // Nothing held: the next frame's place moves.
        let (mut s, mut p) = (110, VecDeque::new());
        restamp(&mut s, &mut p, 110, -4);
        assert_eq!(s, 114);
        // Held frames all before the change keep their place.
        let (mut s, mut p) = (80, held(5));
        restamp(&mut s, &mut p, 105, -4);
        assert_eq!((s, frames(&p)), (80, vec![1, 2, 3, 4, 5]));
    }

    #[test]
    fn restamp_frames_the_mix_lost_are_cut() {
        // Held at 100..110; the mix lost 3 frames at its position 104: the frames held
        // for 104..107 go, the rest move back.
        let (mut s, mut p) = (100, held(10));
        assert_eq!(restamp(&mut s, &mut p, 104, 3), 3);
        assert_eq!(s, 100);
        assert_eq!(frames(&p), [1, 2, 3, 4, 8, 9, 10]);
        // Held from inside the lost span: its head goes, the rest start at the change.
        let (mut s, mut p) = (105, held(10));
        assert_eq!(restamp(&mut s, &mut p, 104, 3), 2);
        assert_eq!((s, frames(&p)), (104, vec![3, 4, 5, 6, 7, 8, 9, 10]));
        // Held past it: they move back whole.
        let (mut s, mut p) = (120, held(2));
        assert_eq!(restamp(&mut s, &mut p, 104, 3), 0);
        assert_eq!((s, frames(&p)), (117, vec![1, 2]));
        // No change, no move.
        let (mut s, mut p) = (100, held(2));
        assert_eq!(restamp(&mut s, &mut p, 104, 0), 0);
        assert_eq!((s, frames(&p)), (100, vec![1, 2]));
    }

    #[test]
    fn shift_carry_adds_small_moves_until_they_count() {
        let mut c = ShiftCarry::default();
        // Moves of half the threshold are carried; once they add up past it they apply
        // together, sign kept.
        let half = SIDE_REALIGN_FRAMES / 2;
        assert_eq!(c.push(half), None);
        assert_eq!(c.push(half), None);
        assert_eq!(c.push(half), Some(3 * half));
        // Carried, then cancelled by jitter the other way: nothing to apply.
        assert_eq!(c.push(-40), None);
        assert_eq!(c.push(40), None);
        // A pacing fill (2 ms, negative) applies with its sign.
        assert_eq!(c.push(-96), Some(-96));
        // A measured move (17 ms) applies in one go.
        assert_eq!(c.push(816), Some(816));
        assert_eq!(c.push(0), None);
    }

    #[test]
    fn shift_carry_resets_what_it_carried() {
        let mut c = ShiftCarry::default();
        assert_eq!(c.push(50), None);
        c.reset();
        assert_eq!(c.push(50), None);
        assert_eq!(c.push(-50), None);
    }

    #[test]
    fn an_outlier_stamp_and_its_move_back_leave_held_frames_alone() {
        // Held side frames at W-3000 (3000 held). One mix packet stamped 10 s ahead, the
        // next one back on the real stamps: neither move is followed, so the held frames
        // keep their place and the next side packets are placed by `read_side` afresh.
        let w = 100_000;
        let (mut s, mut p) = (w - 3000, held(3000));
        let mut c = ShiftCarry::default();
        for d in [10 * RATE as i64, -10 * RATE as i64] {
            if let Some(d) = c.push(d) {
                restamp(&mut s, &mut p, w, d);
            }
        }
        assert_eq!((s, p.len()), (w - 3000, 6000));
        // Just past the limit is dropped too; at the limit it applies.
        assert_eq!(c.push(SIDE_RESTAMP_MAX_FRAMES + 1), None);
        assert_eq!(
            c.push(SIDE_RESTAMP_MAX_FRAMES),
            Some(SIDE_RESTAMP_MAX_FRAMES)
        );
        assert_eq!(c.push(-SIDE_RESTAMP_MAX_FRAMES - 1), None);
    }

    #[test]
    fn a_followed_move_and_its_move_back_end_where_they_began() {
        // A 10 ms pacing fill, then the mix losing 10 ms: a held run past both changes
        // moves on, then back.
        let (mut s, mut p) = (2000, held(100));
        let mut c = ShiftCarry::default();
        for (w, d) in [(1000, -480), (1500, 480)] {
            let d = c.push(d).expect("applied");
            restamp(&mut s, &mut p, w, d);
        }
        assert_eq!((s, p.len()), (2000, 200));
    }

    // ---- stage 4b P8: Own app tracks, live mutes, the Mix copy ----

    #[test]
    fn audio_off_toggle_silences_own_track_from_the_next_tick() {
        // Positions up to 1000 written plain; the key is muted at the tick where the
        // newest captured frame is 5000: every frame written from then on is silence,
        // the older ones still in the delay included.
        let mut m = SideMute::default();
        m.tick(false, 1000);
        let mut out = vec![7i16; 200];
        m.apply(0, &mut out);
        assert!(
            out.iter().all(|v| *v == 7),
            "nothing muted before the toggle"
        );
        m.tick(true, 5000);
        let mut out = vec![7i16; 200];
        m.apply(100, &mut out);
        assert!(out.iter().all(|v| *v == 0), "muted from the next tick");
    }

    #[test]
    fn frames_captured_under_a_side_mute_stay_silent_after_it_ends() {
        // Muted while frames up to 5000 were captured, then clear: those frames (and
        // the tail after them) are written later, and stay silent.
        let mut m = SideMute::default();
        m.tick(true, 5000);
        m.tick(false, 6000);
        let until = 5000 + SIDE_MUTE_TAIL_FRAMES;
        let mut out = vec![7i16; 2 * 1000];
        m.apply(until - 400, &mut out);
        assert!(
            out[..800].iter().all(|v| *v == 0),
            "captured under the mute"
        );
        assert!(out[800..].iter().all(|v| *v == 7), "captured after it");
        // Far past it: untouched.
        let mut out = vec![7i16; 20];
        m.apply(until + 10_000, &mut out);
        assert!(out.iter().all(|v| *v == 7));
    }

    #[test]
    fn a_member_left_out_closes_what_it_already_captured() {
        // A routed member fails its re-check while frames up to 5000 are captured: the
        // ones still held (behind 5000) and the member tail after them are written
        // silent, with no mute holding, so the next tick's clear state keeps them shut.
        let mut m = SideMute::default();
        m.close(5000);
        m.tick(false, 5100);
        let until = 5000 + SIDE_MUTE_TAIL_FRAMES;
        let mut out = vec![7i16; 2 * 1000];
        m.apply(until - 600, &mut out);
        assert!(out[..1200].iter().all(|v| *v == 0), "held frames closed");
        assert!(out[1200..].iter().all(|v| *v == 7), "later frames written");
        // A close never opens what a mute already closed further.
        m.tick(true, 9000);
        m.tick(false, 9100);
        m.close(1000);
        let mut out = vec![7i16; 2];
        m.apply(9000, &mut out);
        assert!(out.iter().all(|v| *v == 0));
    }

    #[test]
    fn a_watched_routed_device_reads_only_its_own_fresh_rows() {
        let row = |pid: u32, device: &str, active: bool| SessionRow {
            pid,
            key: String::new(),
            active,
            system_sounds: false,
            multi_process: false,
            device: device.to_string(),
            on_default: false,
        };
        let snap = AppsSnapshot {
            sessions: vec![
                row(10, "chat", true),
                row(20, "game", true),
                row(30, "chat", false),
                row(40, "torn", true),
            ],
            watched: vec!["chat".into(), "game".into(), "idle".into()],
            ..AppsSnapshot::default()
        };
        assert_eq!(
            watched_table(Some(&snap), "chat"),
            Some(vec![(10, true), (30, false)])
        );
        // Endpoint ids are compared as the config compares them.
        assert_eq!(watched_table(Some(&snap), "GAME"), Some(vec![(20, true)]));
        assert_eq!(watched_table(Some(&snap), "idle"), Some(Vec::new()));
        // A device the watcher does not hold whole (not opened, a session it could not
        // hold or name) has no table: fail closed, whatever rows it has.
        assert_eq!(watched_table(Some(&snap), "other"), None);
        assert_eq!(watched_table(Some(&snap), "torn"), None);
        // No watcher, or one that stopped publishing: fail closed.
        assert_eq!(watched_table(None, "chat"), None);
        let Some(old) = Instant::now().checked_sub(WATCH_STALE + Duration::from_secs(1)) else {
            return;
        };
        let stale = AppsSnapshot { taken: old, ..snap };
        assert_eq!(watched_table(Some(&stale), "chat"), None);
    }

    #[test]
    fn the_session_search_reads_the_snapshot_rows() {
        let row = |pid: u32, device: &str, active: bool, system_sounds: bool| SessionRow {
            pid,
            key: String::new(),
            active,
            system_sounds,
            multi_process: false,
            device: device.to_string(),
            on_default: false,
        };
        let rows = vec![
            row(7, "{speakers}", false, false),
            row(7, "{game}", false, false),
            row(7, "{GAME}", true, false),
            row(9, "{chat}", true, false),
            row(0, "{speakers}", true, true),
        ];
        let (ids, seen) = session_devices(&rows, 7, Some("{SPEAKERS}"));
        assert_eq!(ids, ["{speakers}", "{game}"]);
        assert_eq!(
            seen,
            [
                SessionSeen {
                    has: true,
                    active: false,
                    is_default: true
                },
                SessionSeen {
                    has: true,
                    active: true,
                    is_default: false
                },
            ]
        );
        // 1.5 `41e5f04`: the device where it plays wins over one where it sits idle.
        assert_eq!(ad::pick_session_device(&seen), Some(1));
        // No session anywhere, and the system sounds session is nobody's.
        assert!(session_devices(&rows, 8, None).0.is_empty());
        assert!(session_devices(&rows, 0, None).0.is_empty());
    }

    #[test]
    fn a_reader_fails_closed_until_the_first_snapshot_and_when_stale() {
        // A watcher that is gone: no snapshot, so every table read fails closed.
        let w = crate::sessions::SessionWatcher::start();
        let reader = w.reader();
        drop(w);
        assert!(fresh_snapshot(&reader).is_none());
        assert!(reader.first_snapshot(Duration::from_millis(50)).is_none());
    }

    #[test]
    fn a_routed_device_is_checked_for_discord_and_every_key_kept_out() {
        let keys = vec![
            "firefox".to_string(),
            audio_route::UNLISTED_OFF.to_string(),
            dejavu_core::apps::SYSTEM_SOUNDS_KEY.to_string(),
        ];
        let names = routed_keep_out(&keys);
        for d in dejavu_core::config::discord_names() {
            assert!(names.contains(&d), "{d}");
        }
        assert!(names.contains(&"firefox".to_string()));
        assert!(!names.iter().any(|n| n == audio_route::UNLISTED_OFF));
        assert!(
            !names
                .iter()
                .any(|n| n == dejavu_core::apps::SYSTEM_SOUNDS_KEY)
        );
    }

    #[test]
    fn side_hits_fail_closed_when_the_process_list_is_unreadable() {
        let roots = vec![vec![10], vec![20], Vec::new()];
        // A track with no roots captures nothing, so nothing can reach it.
        assert_eq!(side_hits(None, &[], &roots), [true, true, false]);
        // A Discord child under the first root, an ordinary child under the second.
        let rows: Vec<(u32, u32, String)> = vec![
            (10, 1, "launcher".into()),
            (11, 10, "Discord".into()),
            (20, 1, "spotify".into()),
            (21, 20, "spotify".into()),
        ];
        assert_eq!(side_hits(Some(&rows), &[], &roots), [true, false, false]);
        // Spotify turned Off: its own track is a hit too.
        let off = vec!["spotify".to_string()];
        assert_eq!(side_hits(Some(&rows), &off, &roots), [true, true, false]);
    }

    #[test]
    fn own_tracks_calibrate_only_against_a_reference_that_holds_them() {
        let sum = TrackOne::Sum { members: vec![1] };
        let exclude = TrackOne::Exclude { root: 2 };
        let app_only = TrackOne::AppOnly { pid: 3 };
        for (kind, route, reference, want) in [
            // An Own app and the game are in track 1 on the mix routes and the sum.
            (TrackKind::App, Some(&TrackOne::Endpoint), true, true),
            (TrackKind::App, Some(&exclude), true, true),
            (TrackKind::App, Some(&sum), true, true),
            (TrackKind::Game, Some(&exclude), true, true),
            // The window alone is track 1: nothing else is in it.
            (TrackKind::App, Some(&app_only), true, false),
            // No reference captured.
            (TrackKind::App, Some(&exclude), false, false),
            // Discord is never in track 1; only the sum's endpoint reference hears it.
            (TrackKind::Discord, Some(&exclude), true, false),
            (TrackKind::Discord, Some(&sum), true, true),
            // No planned route: the legacy plan, never an Own track.
            (TrackKind::App, None, true, false),
        ] {
            assert_eq!(
                own_calibrates(kind, route, reference),
                want,
                "{kind:?} {route:?} {reference}"
            );
        }
    }

    #[test]
    fn a_fixed_member_lag_follows_the_kind_rule() {
        let v = VAD_STAMP_LAG_FRAMES as f64;
        assert_eq!(fixed_member_lag(true, false), v);
        assert_eq!(fixed_member_lag(false, true), -v);
        assert_eq!(fixed_member_lag(true, true), 0.0);
        assert_eq!(fixed_member_lag(false, false), 0.0);
    }

    #[test]
    fn an_unmeasured_side_capture_is_written_at_the_measured_default() {
        let p = SUM_PROVISIONAL_LAG_FRAMES as f64;
        // Measured: written at once, at the default between the kinds.
        assert_eq!(unmeasured_member_lag(true, true, false), p);
        assert_eq!(unmeasured_member_lag(true, false, true), -p);
        assert_eq!(unmeasured_member_lag(true, true, true), 0.0);
        assert_eq!(unmeasured_member_lag(true, false, false), 0.0);
        // Never measured: the stamp rule.
        for (vad, mix) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                unmeasured_member_lag(false, vad, mix),
                fixed_member_lag(vad, mix)
            );
        }
    }

    #[test]
    fn a_side_track_writes_every_unmeasured_stretch_of_each_member() {
        // Member 0 at 0, member 1 at 480 frames. Member 1's stamps step 10 ms before
        // anything is placed: both of its stretches are written at its own value.
        let mut asm = side_assembler(&[0.0, 480.0]);
        let packet: Vec<i16> = vec![1_000; 960];
        for k in 0..10i64 {
            asm.push_member(0, (480 * k) as f64, 480, 0, Some(&packet));
            asm.push_member(1, (480 * k + 480) as f64, 480, 0, Some(&packet));
        }
        for k in 10..20i64 {
            asm.push_member(1, (480 * k + 960) as f64, 480, 0, Some(&packet));
        }
        let mut out = Vec::new();
        asm.take(9_600, &mut out);
        assert_eq!(out.len(), 19_200);
        // Member 1's first stretch sums with member 0 over 0..4 800, its second stretch
        // starts 480 frames later (5 280).
        assert!(out[..2 * 4_800].iter().all(|v| *v == 2_000), "both members");
        assert!(out[2 * 4_800..2 * 5_280].iter().all(|v| *v == 0));
        assert!(
            out[2 * 5_280..].iter().all(|v| *v == 1_000),
            "the newer stretch"
        );
    }

    #[test]
    fn audio_slot_cap_logs_no_slot_once_a_session() {
        let title = format!("no-slot-test-{}", std::process::id());
        assert!(report_no_slot(&title), "first time: logged");
        assert!(!report_no_slot(&title), "second time: not again");
    }

    #[test]
    fn side_sources_follow_the_plan() {
        let mut p = AudioPlan::mix_only(0, false, true, false, &Extras::default());
        p.route = Some(TrackOne::Exclude { root: 4 });
        p.game_roots = vec![30];
        p.game_key = Some("game".into());
        let spotify = Track::app("spotify", "Spotify");
        p.apps = vec![
            (spotify.clone(), vec![40, 41], vec!["spotify".into()]),
            (
                Track::discord(),
                vec![50, 51],
                vec!["discord".into(), "discordptb".into()],
            ),
        ];
        let want = |t: &Track| side_want(&p, t, false);
        assert_eq!(
            want(&Track::game()),
            SideWant::Own(vec![30], vec!["game".into()])
        );
        assert_eq!(
            want(&spotify),
            SideWant::Own(vec![40, 41], vec!["spotify".into()])
        );
        assert_eq!(
            want(&Track::discord()),
            SideWant::Own(vec![50, 51], vec!["discord".into(), "discordptb".into()])
        );
        assert_eq!(want(&Track::mix_copy()), SideWant::MixCopy);
        assert_eq!(want(&Track::mic()), SideWant::Tee);
        // An app the plan has no roots for records silence, never anything else.
        assert_eq!(want(&Track::app("other", "Other")), SideWant::Silent);
        // The game as the captured window's tee.
        assert_eq!(side_want(&p, &Track::game(), true), SideWant::Tee);
        // Without a planned route the legacy pids decide, and app tracks are silent.
        let mut legacy = AudioPlan::mix_only(0, false, true, false, &Extras::default());
        legacy.game_pid = 9;
        legacy.discord_pid = 8;
        legacy.apps = p.apps.clone();
        assert_eq!(
            side_want(&legacy, &Track::game(), false),
            SideWant::Legacy(9)
        );
        assert_eq!(
            side_want(&legacy, &Track::discord(), false),
            SideWant::Legacy(8)
        );
        assert_eq!(side_want(&legacy, &spotify, false), SideWant::Silent);
    }

    #[test]
    fn a_planned_device_track_records_its_endpoint_and_nothing_else() {
        let mut p = AudioPlan::mix_only(0, false, true, false, &Extras::default());
        p.route = Some(TrackOne::Endpoint);
        let (media, chat) = (Track::device("Media"), Track::device("Chat"));
        p.devices = vec![(media.clone(), "{media}".into())];
        assert_eq!(
            side_want(&p, &media, false),
            SideWant::Device("{media}".into())
        );
        // A Device track the plan gave no endpoint holds silence.
        assert_eq!(side_want(&p, &chat, false), SideWant::Silent);
        // Without a planned route too: the endpoint is the plan's, not the route's.
        p.route = None;
        assert_eq!(
            side_want(&p, &media, false),
            SideWant::Device("{media}".into())
        );
    }

    #[test]
    fn a_device_track_keeps_out_discord_every_key_kept_out_and_the_mixers() {
        let names = device_keep_out(&[
            "spotify".to_string(),
            audio_route::UNLISTED_OFF.to_string(),
            dejavu_core::apps::SYSTEM_SOUNDS_KEY.to_string(),
        ]);
        for n in [
            "Discord",
            "Vesktop",
            "spotify",
            "SteelSeriesSonar",
            "voicemeeter",
        ] {
            assert!(names.iter().any(|x| x == n), "{n}: {names:?}");
        }
        // The two keys that name no process are not names: `device_markers` reads them
        // (the next test).
        assert!(!names.iter().any(|x| x == audio_route::UNLISTED_OFF));
        assert!(
            !names
                .iter()
                .any(|x| x == dejavu_core::apps::SYSTEM_SOUNDS_KEY)
        );
        // A device where the mixer (re-rendering another device), Discord's child or
        // an app kept out has a session is kept out; one with other apps only is kept.
        let rows = vec![
            (100, 0, "SteelSeriesSonar".to_string()),
            (200, 0, "Discord".to_string()),
            (201, 200, "Discord".to_string()),
            (300, 0, "Spotify".to_string()),
            (400, 0, "game".to_string()),
        ];
        let tree = dejavu_core::procs::excluded_tree(&names, &rows);
        for pid in [100, 201, 300] {
            assert_eq!(
                ad::check_extra(Some(&[(400, true), (pid, false)]), Some(&tree)),
                ad::ExtraCheck::ExcludedAppThere,
                "pid {pid}"
            );
        }
        assert_eq!(
            ad::check_extra(Some(&[(400, true)]), Some(&tree)),
            ad::ExtraCheck::Keep
        );
    }

    #[test]
    fn a_device_track_is_left_out_for_an_app_kept_out_and_muted_while_unread() {
        assert_eq!(device_step(ad::ExtraCheck::Keep), DeviceStep::Record);
        assert_eq!(
            device_step(ad::ExtraCheck::ExcludedAppThere),
            DeviceStep::LeftOut
        );
        assert_eq!(device_step(ad::ExtraCheck::Unchecked), DeviceStep::Muted);
        // A muted track closes what it captured since its last clear check, and the
        // frames captured while muted stay closed after a clear check.
        let mut m = SideMute::default();
        m.tick(false, 1000);
        m.close(2000);
        m.tick(true, 3000);
        m.tick(false, 3100);
        let mut out = vec![1i16; 2 * (3100 + 2 * SIDE_MUTE_TAIL_FRAMES as usize)];
        m.apply(0, &mut out);
        let open = (out.iter().position(|s| *s != 0).unwrap() / 2) as i64;
        assert_eq!(open, 3000 + SIDE_MUTE_TAIL_FRAMES);
    }

    #[test]
    fn a_device_track_keeps_out_unlisted_apps_and_windows_sounds_while_they_are_off() {
        let s = |x: &str| x.to_string();
        let k_keys = [
            s("spotify"),
            s(audio_route::UNLISTED_OFF),
            s(dejavu_core::apps::SYSTEM_SOUNDS_KEY),
        ];
        let listed = [s("chrome"), s("game")];
        let both = device_markers(&k_keys, &listed);
        assert!(both.sounds_off);
        assert_eq!(both.listed.as_deref(), Some(&listed[..]));
        // Without the two keys nothing more is kept out, whatever the list holds.
        let none = device_markers(&[s("spotify")], &listed);
        assert_eq!(none, DeviceMarkers::default());
        let sounds_only = device_markers(
            &k_keys[..1]
                .iter()
                .chain(&k_keys[2..])
                .cloned()
                .collect::<Vec<_>>(),
            &listed,
        );
        assert!(sounds_only.sounds_off && sounds_only.listed.is_none());

        let rows = vec![
            (100, 0, s("SteelSeriesSonar")),
            (300, 0, s("Spotify")),
            (400, 0, s("Game")),
            (500, 0, s("chrome.exe")),
            (501, 500, s("crashpad_handler")),
            (600, 0, s("firefox")),
        ];
        // Unlisted: another key than a listed one (a listed app's child of another
        // name too), and an owner the process list cannot name. Pid 0 is no process.
        assert_eq!(
            unlisted_owners(&rows, &listed, &[0, 400, 500, 501, 600, 999]),
            [501, 600, 999]
        );
        let app = |pid| OnDevice {
            pid,
            system_sounds: false,
        };
        let sounds = OnDevice {
            pid: 0,
            system_sounds: true,
        };
        let names = device_keep_out(&k_keys);
        let kept = |m: &DeviceMarkers, on: &[OnDevice]| {
            let mut t = dejavu_core::procs::excluded_tree(&names, &rows);
            if let Some(listed) = &m.listed {
                let pids: Vec<u32> = on.iter().map(|s| s.pid).collect();
                t.extend(unlisted_owners(&rows, listed, &pids));
            }
            t
        };
        let check = |m: &DeviceMarkers, on: &[OnDevice]| {
            whole_device_check(Some(on), Some(&kept(m, on)), m)
        };
        use ad::ExtraCheck::{ExcludedAppThere, Keep, Unchecked};
        // The listed apps alone: recorded on every setting.
        for m in [&both, &none, &sounds_only] {
            assert_eq!(check(m, &[app(400), app(500)]), Keep, "{m:?}");
            assert_eq!(check(m, &[]), Keep, "{m:?}");
        }
        // An unlisted browser on the device: kept out while unlisted apps are Off, and
        // recorded when they are not.
        assert_eq!(check(&both, &[app(400), app(600)]), ExcludedAppThere);
        assert_eq!(check(&both, &[app(501)]), ExcludedAppThere);
        assert_eq!(check(&both, &[app(999)]), ExcludedAppThere);
        assert_eq!(check(&none, &[app(400), app(600)]), Keep);
        assert_eq!(check(&sounds_only, &[app(600)]), Keep);
        // The Windows sounds session: kept out while Windows sounds are Off, playing
        // or not. It is not an unlisted app.
        assert_eq!(check(&both, &[app(400), sounds]), ExcludedAppThere);
        assert_eq!(check(&sounds_only, &[sounds]), ExcludedAppThere);
        assert_eq!(check(&none, &[app(400), sounds]), Keep);
        let unlisted_only = DeviceMarkers {
            sounds_off: false,
            listed: Some(listed.to_vec()),
        };
        assert_eq!(check(&unlisted_only, &[app(400), sounds]), Keep);
        // A session no process owns is nobody's listed app.
        assert_eq!(check(&unlisted_only, &[app(0)]), ExcludedAppThere);
        assert_eq!(check(&none, &[app(0)]), Keep);
        // An app kept out by name stays kept out on every setting.
        for m in [&both, &none, &sounds_only, &unlisted_only] {
            assert_eq!(check(m, &[app(400), app(300)]), ExcludedAppThere, "{m:?}");
            assert_eq!(check(m, &[app(100)]), ExcludedAppThere, "{m:?}");
        }
        // No session list, or no process list: no answer (fail closed).
        assert_eq!(whole_device_check(None, Some(&[]), &none), Unchecked);
        assert_eq!(whole_device_check(Some(&[]), None, &none), Unchecked);
    }

    #[test]
    fn an_own_track_follows_each_check_of_its_device() {
        use DeviceStep::{LeftOut, Muted, Record};
        const W: i64 = 480_000;
        // (device track, blind before, step) -> (left out, note, blind after, closed).
        let table = [
            (true, false, Record, false, None, false, false),
            (
                true,
                true,
                Record,
                false,
                Some(OwnNote::Again),
                false,
                false,
            ),
            (true, false, Muted, false, Some(OwnNote::Silent), true, true),
            (true, true, Muted, false, None, true, true),
            (
                true,
                false,
                LeftOut,
                true,
                Some(OwnNote::LeftOut),
                false,
                true,
            ),
            (
                true,
                true,
                LeftOut,
                true,
                Some(OwnNote::LeftOut),
                true,
                true,
            ),
            // A routed Own member has no blind state: no answer leaves it out.
            (false, false, Record, false, None, false, false),
            (
                false,
                false,
                Muted,
                true,
                Some(OwnNote::LeftOut),
                false,
                true,
            ),
            (
                false,
                false,
                LeftOut,
                true,
                Some(OwnNote::LeftOut),
                false,
                true,
            ),
        ];
        for (device, before, step, dead, note, after, closed) in table {
            let mut blind = before;
            let mut mute = SideMute::default();
            let got = apply_own_step(device, &mut blind, &mut mute, W, step);
            let case = format!("device {device}, blind {before}, {step:?}");
            assert_eq!(got, (dead, note), "{case}");
            assert_eq!(blind, after, "{case}");
            // The segment's end writes the whole hold, `GUARD_HOLD` back from the
            // newest frame: a step that closes leaves none of it open.
            let mut out = vec![1i16; 2 * GUARD_HOLD_FRAMES as usize];
            mute.apply(W - GUARD_HOLD_FRAMES, &mut out);
            assert_eq!(out.iter().all(|s| *s == 0), closed, "{case}");
            assert_eq!(out.contains(&0), closed, "{case}");
        }
        // A blind device track stays silent through the writer's mute for as long as
        // it is blind (`refresh_own_mutes`), and what it captured meanwhile stays
        // closed after the clear check that ends it.
        let (mut blind, mut mute) = (false, SideMute::default());
        apply_own_step(true, &mut blind, &mut mute, W, Muted);
        mute.tick(blind, W + 4800);
        apply_own_step(true, &mut blind, &mut mute, W + 9600, Record);
        mute.tick(blind, W + 9600);
        let mut out = vec![1i16; 2 * (9600 + 2 * SIDE_MUTE_TAIL_FRAMES as usize)];
        mute.apply(W, &mut out);
        let open = (out.iter().position(|s| *s != 0).unwrap() / 2) as i64;
        assert_eq!(open, 4800 + SIDE_MUTE_TAIL_FRAMES);
    }

    #[test]
    fn a_device_another_track_records_whole_is_listed_for_legacy_sides_too() {
        let titles = ["Game", "Spotify", "Chat", "Media"];
        let jobs = [
            SideJob::Legacy(0),
            SideJob::Own(vec![7], Vec::new(), vec![1, 2]),
            SideJob::Device("{chat}".into()),
            SideJob::None,
        ];
        let opened = vec![
            Some(Opened::Side((
                Source::Silence,
                "Game (pid 5)".to_string(),
                Some("{CHAT}".to_string()),
            ))),
            Some(Opened::Own(Err(OpenFail::Silent))),
            // An activation that did not answer in time.
            None,
        ];
        let recorded = recorded_devices(&titles, &jobs, &opened);
        assert_eq!(recorded, [("{CHAT}".to_string(), "Game".to_string())]);
        assert_eq!(
            ad::device_track_skip("{chat}", None, None, &recorded, &[]),
            Some(ad::DeviceTrackSkip::RecordedBy("Game".into()))
        );
        // A process-loopback side records no device.
        let opened = vec![Some(Opened::Side((
            Source::Silence,
            "Game (pid 5)".to_string(),
            None,
        )))];
        assert!(recorded_devices(&titles, &jobs, &opened).is_empty());
    }

    #[test]
    fn a_skipped_device_track_says_why_on_the_route_line() {
        let label = |why| skipped_device_label("Chat", &why);
        assert_eq!(
            label(ad::DeviceTrackSkip::RecordedBy("Discord".into())),
            "Chat is the Discord track"
        );
        assert_eq!(
            label(ad::DeviceTrackSkip::DefaultDevice),
            "Chat (the default device)"
        );
        assert_eq!(label(ad::DeviceTrackSkip::MainDevice), "Chat (in track 1)");
        assert_eq!(label(ad::DeviceTrackSkip::Repeated), "Chat (listed twice)");
    }

    #[test]
    fn the_player_gate_covers_every_track_one_capture_that_can_hear_it() {
        use am::Path;
        let include = Some(Path::ProcessLoopback {
            pid: 40,
            include: true,
        });
        let exclude = Some(Path::ProcessLoopback {
            pid: 40,
            include: false,
        });
        // Endpoint, the whole-device route and a routed device: always.
        assert!(player_gates_track_one(
            Some(Path::DefaultEndpoint),
            false,
            false
        ));
        assert!(player_gates_track_one(
            Some(Path::RoutedDevice),
            false,
            false
        ));
        // The exclude of a tree kept out (Discord, an Off app) still hears DejaVu.
        assert!(player_gates_track_one(exclude, false, false));
        // An include of another app's tree never takes DejaVu in; one holding it does.
        assert!(!player_gates_track_one(include, false, false));
        assert!(player_gates_track_one(include, false, true));
        // The sum: DejaVu is never a member and the reference is never written.
        assert!(!player_gates_track_one(
            Some(Path::DefaultEndpoint),
            true,
            false
        ));
        // Nothing captured.
        assert!(!player_gates_track_one(None, false, true));
    }

    #[test]
    fn an_include_holds_dejavu_when_it_is_in_the_tree_or_the_list_is_unread() {
        let rows = |r: &[(u32, u32, &str)]| -> Vec<(u32, u32, String)> {
            r.iter()
                .map(|(p, pp, n)| (*p, *pp, n.to_string()))
                .collect()
        };
        let r = rows(&[(10, 1, "steam"), (20, 10, "DejaVu"), (30, 10, "game")]);
        assert!(
            include_holds(10, Some(&r), 20),
            "DejaVu started from the app"
        );
        assert!(!include_holds(30, Some(&r), 20));
        assert!(include_holds(20, Some(&r), 20), "the window is DejaVu");
        assert!(include_holds(30, None, 20), "unread: fail closed");
    }

    #[test]
    fn device_and_routed_tracks_mute_while_the_player_is_audible() {
        assert!(own_hears_player(true, false, true));
        assert!(own_hears_player(false, true, true));
        assert!(!own_hears_player(false, false, true), "an include capture");
        assert!(!own_hears_player(true, true, false));
        // A device track's frames read while the player was audible stay silent when
        // they are written after it stopped (written `GUARD_HOLD` behind the mix).
        let mut m = SideMute::default();
        m.tick(own_hears_player(true, false, true), 48_000);
        m.tick(own_hears_player(true, false, false), 48_480);
        let mut out = vec![7i16; 2 * 2000];
        m.apply(47_000, &mut out);
        assert!(
            out[..2 * 1000].iter().all(|v| *v == 0),
            "read while audible"
        );
        // The close reaches past the newest frame read, further than a device frame can
        // be placed ahead of the mix.
        const {
            assert!(SIDE_MUTE_TAIL_FRAMES > VAD_STAMP_LAG_FRAMES + JITTER_FRAMES);
        }
    }

    /// Track 1's path through the pump for the player gate, on the pump's own pieces:
    /// `split_system` and `GameFill::gate` as `write_frames` runs them, the hold as
    /// `write_held` fills it, the Game track's write as `emit_own` feeds it and
    /// `held_ready` plus `MixHold::take` as `flush_hold` writes. The mic is 1 on every
    /// frame; the Game track's frame at mix position `p` is `game(p)`.
    struct HoldRig {
        h: MixHold,
        fill: GameFill,
        feeder: bool,
        keep: i64,
        written: i64,
        game_to: i64,
        /// What the Own tracks' reference got, and what track 1 wrote.
        reference: Vec<i16>,
        out: Vec<i16>,
    }

    fn game(p: i64) -> i16 {
        1000 + p as i16
    }

    impl HoldRig {
        fn new(feeder: bool, keep: i64) -> HoldRig {
            HoldRig {
                h: MixHold {
                    from: 0,
                    sys: VecDeque::new(),
                    mic: VecDeque::new(),
                    flags: Arc::default(),
                    closed_to: 0,
                    out: Vec::new(),
                },
                fill: GameFill::default(),
                feeder,
                keep,
                written: 0,
                game_to: 0,
                reference: Vec::new(),
                out: Vec::new(),
            }
        }

        /// One main packet of `frames` frames of value `v`, read while the player gate
        /// holds (`gated`) or not.
        fn packet(&mut self, v: i16, frames: i64, gated: bool) {
            let samples = frames as usize * CHANNELS as usize;
            let raw: Vec<u8> = std::iter::repeat_n(v.to_le_bytes(), samples)
                .flatten()
                .collect();
            let system = split_system(Some(&raw), gated);
            self.reference.extend(
                system
                    .reference
                    .expect("the reference keeps the frames")
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c)),
            );
            if system.replaced && self.feeder {
                self.fill.gate(self.written, frames);
            }
            match system.written {
                None => self.h.sys.extend(std::iter::repeat_n(0, samples)),
                Some(b) => self
                    .h
                    .sys
                    .extend(b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c))),
            }
            self.h.mic.extend(std::iter::repeat_n(1, samples));
            self.written += frames;
            self.flush(self.keep);
        }

        /// `tick_own`, or `level_sides` with `upto` at the mix's end: the Game track
        /// writes up to `upto`, then track 1's hold is written again.
        fn game_tick(&mut self, upto: i64, keep: i64) {
            if upto > self.game_to {
                let frames: Vec<i16> = (self.game_to..upto)
                    .flat_map(|p| [game(p), game(p)])
                    .collect();
                self.fill.feed(self.game_to, &frames);
                self.game_to = upto;
            }
            self.flush(keep);
        }

        fn flush(&mut self, keep: i64) {
            let fill = self.feeder.then_some(&mut self.fill);
            let n = held_ready(&mut self.h, fill, keep);
            if n <= 0 {
                return;
            }
            let closed = self.h.closed(self.h.from, n);
            self.h.from += n;
            self.out.extend_from_slice(self.h.take(n as usize, closed));
        }

        /// Track 1's value at frame `p` (both channels alike).
        fn at(&self, p: i64) -> i16 {
            let i = p as usize * CHANNELS as usize;
            assert_eq!(self.out[i], self.out[i + 1]);
            self.out[i]
        }
    }

    #[test]
    fn track_one_holds_the_game_only_while_the_player_is_audible() {
        // Packets of 2 frames, the hold keeps 6. Frames 4..10 are read while the player
        // may be heard: the endpoint's frames there (20, with the player in them) are
        // never written, the Game track's are.
        let mut r = HoldRig::new(true, 6);
        for i in 0..12i64 {
            let gated = (2..5).contains(&i);
            r.packet(if gated { 20 } else { 10 }, 2, gated);
            r.game_tick(r.written - r.keep, r.keep);
        }
        assert_eq!(r.out.len(), 2 * (24 - 6), "written up to the hold");
        for p in 0..18 {
            let want = if (4..10).contains(&p) {
                game(p) + 1
            } else {
                10 + 1
            };
            assert_eq!(r.at(p), want, "frame {p}");
        }
        // The Own tracks' timing reference kept every frame, the gated ones too.
        assert_eq!(&r.reference[2 * 4..2 * 6], [20, 20, 20, 20]);
        assert!(r.fill.gated.is_empty() && r.fill.feed.is_empty());
    }

    #[test]
    fn gated_frames_wait_for_the_game_track_and_no_others_do() {
        let mut r = HoldRig::new(true, 4);
        // Not gated: written as the hold lets them go, before the Game track is.
        for _ in 0..4 {
            r.packet(10, 2, false);
        }
        assert_eq!(r.out.len(), 2 * 4);
        // Gated frames 8..12 leave the hold only once the Game track is written there.
        r.packet(20, 2, true);
        r.packet(20, 2, true);
        r.packet(10, 2, false);
        r.packet(10, 2, false);
        assert_eq!(r.out.len(), 2 * 8, "the frames before the gated ones");
        r.packet(10, 2, false);
        assert_eq!(r.out.len(), 2 * 8, "frame 8 waits for the Game track");
        r.game_tick(r.written - r.keep, r.keep);
        assert_eq!(r.out.len(), 2 * 14);
        assert_eq!(
            (8..14).map(|p| r.at(p)).collect::<Vec<_>>(),
            [game(8) + 1, game(9) + 1, game(10) + 1, game(11) + 1, 11, 11]
        );
    }

    #[test]
    fn gated_frames_stay_silent_without_a_game_track_also_after_the_player_stopped() {
        let mut r = HoldRig::new(false, 6);
        r.packet(10, 2, false);
        r.packet(20, 2, true);
        r.packet(20, 2, true);
        // The player stopped; the gated frames are still in the hold.
        assert_eq!(r.out.len(), 0);
        for _ in 0..3 {
            r.packet(10, 2, false);
        }
        r.flush(0);
        assert_eq!(
            (0..12).map(|p| r.at(p)).collect::<Vec<_>>(),
            [11, 11, 1, 1, 1, 1, 11, 11, 11, 11, 11, 11],
            "the mic alone where the player could be heard"
        );
    }

    #[test]
    fn the_segments_end_fills_the_held_tail_from_the_game_track() {
        let mut r = HoldRig::new(true, 6);
        r.packet(10, 2, false);
        r.packet(20, 2, true);
        r.packet(20, 2, true);
        assert!(r.out.is_empty());
        // `level_sides` writes the Game track to the mix's end, then `flush_hold(0)`.
        r.game_tick(r.written, 0);
        assert_eq!(
            (0..6).map(|p| r.at(p)).collect::<Vec<_>>(),
            [11, 11, game(2) + 1, game(3) + 1, game(4) + 1, game(5) + 1]
        );
        assert!(r.h.sys.is_empty() && r.fill.gated.is_empty() && r.fill.feed.is_empty());
    }

    #[test]
    fn a_game_track_that_stalls_never_grows_the_hold_or_opens_the_gate() {
        let keep = 6;
        let mut r = HoldRig::new(true, keep);
        // The Game track is never written: gated frames go out as the mic alone once
        // they waited `GAME_FILL_WAIT_FRAMES`, and the hold stays bounded.
        let packets = (keep + GAME_FILL_WAIT_FRAMES) / 100 + 20;
        for _ in 0..packets {
            r.packet(20, 100, true);
            let held = (r.h.sys.len() / CHANNELS as usize) as i64;
            assert!(
                held <= keep + GAME_FILL_WAIT_FRAMES,
                "the hold grew to {held}"
            );
        }
        assert!(r.out.len() >= 2 * 1000);
        assert!(r.out.iter().all(|v| *v == 1), "silence plus the mic");
        // A wait that is far shorter than the hold: the frames behind it never queue up
        // past the guard's own bound.
        const {
            assert!(GAME_FILL_WAIT_FRAMES < GUARD_HOLD_FRAMES);
        }
    }

    #[test]
    fn frames_the_guard_closed_stay_the_mic_alone_whatever_the_game_track_feeds() {
        let mut r = HoldRig::new(true, 2);
        // A kept-out app ran while frames 0..4 were captured.
        r.h.closed_to = 4;
        for _ in 0..4 {
            r.packet(20, 2, true);
            r.game_tick(r.written - r.keep, r.keep);
        }
        assert_eq!(
            (0..6).map(|p| r.at(p)).collect::<Vec<_>>(),
            [1, 1, 1, 1, game(4) + 1, game(5) + 1]
        );
    }

    #[test]
    fn the_game_fill_places_each_fed_frame_at_its_own_position() {
        let mut f = GameFill::default();
        // Nothing gated: nothing is kept, only the position.
        f.feed(0, &[5, 5, 5, 5]);
        assert!(f.feed.is_empty());
        assert_eq!(f.fed_to, 2);
        // Ranges that touch are one; a later one is its own.
        f.gate(10, 2);
        f.gate(12, 2);
        f.gate(20, 1);
        f.gate(21, 0);
        assert_eq!(f.gated, [(10, 14), (20, 21)]);
        // Frames before the first gated one are dropped, a skipped stretch is silence.
        f.feed(8, &[1, 1, 2, 2, 3, 3]);
        assert_eq!((f.feed_from, f.feed.len()), (10, 2));
        f.feed(12, &[7, 7]);
        assert_eq!(f.feed, [3, 3, 0, 0, 7, 7]);
        assert_eq!(f.fed_to, 13);
        // Held frames 9..15: 13 is gated and not fed yet, so 9..13 can go.
        assert_eq!(f.ready(9, 6), 4);
        let mut sys: VecDeque<i16> = VecDeque::from(vec![9, 9, 0, 0, 0, 0, 0, 0]);
        f.fill(9, 4, &mut sys);
        assert_eq!(sys, [9, 9, 3, 3, 0, 0, 7, 7]);
        assert_eq!(f.gated, [(13, 14), (20, 21)]);
        assert_eq!((f.feed_from, f.feed.len()), (13, 0));
        // Fed past the range: everything up to the next gated frame goes.
        f.feed(13, &[4, 4, 6, 6]);
        assert_eq!(f.ready(13, 5), 5);
        assert_eq!(f.ready(13, 8), 7, "frame 20 is gated and not fed");
        // A sum that would overflow saturates.
        let mut sys: VecDeque<i16> = VecDeque::from(vec![i16::MAX, i16::MIN, 1, 1]);
        f.fill(13, 2, &mut sys);
        assert_eq!(sys, [i16::MAX, i16::MIN + 4, 1, 1]);
        assert_eq!(f.gated, [(20, 21)]);
    }

    #[test]
    fn the_game_track_feeds_track_one_only_where_the_gate_and_the_hold_are() {
        let sides = || {
            [
                (TrackKind::Mic, false),
                (TrackKind::App, true),
                (TrackKind::Game, true),
                (TrackKind::Device, false),
            ]
            .into_iter()
        };
        assert_eq!(game_feeder(true, false, true, sides()), Some(2));
        assert_eq!(game_feeder(false, false, true, sides()), None, "no gate");
        // The app-only window holds that app alone, DejaVu's own window too.
        assert_eq!(game_feeder(true, true, true, sides()), None);
        assert_eq!(game_feeder(true, false, false, sides()), None, "no hold");
        // A Game track that is a tee of track 1, silent or without a capture.
        let tee = [(TrackKind::Game, false), (TrackKind::App, true)].into_iter();
        assert_eq!(game_feeder(true, false, true, tee), None);
    }

    #[test]
    fn an_extra_devices_packets_are_silence_while_the_player_is_audible() {
        assert!(extra_packet_silent(true, 0, false));
        assert!(extra_packet_silent(
            false,
            AUDCLNT_BUFFERFLAGS_SILENT,
            false
        ));
        assert!(extra_packet_silent(false, 0, true));
        assert!(!extra_packet_silent(false, 0, false));
        assert!(!extra_packet_silent(false, am::DATA_DISCONTINUITY, false));
    }

    #[test]
    fn the_player_note_names_track_one_only_when_track_one_is_gated() {
        assert_eq!(
            player_note(true, true, false),
            Some("audio: the player is playing; track 1 holds the game only")
        );
        assert_eq!(
            player_note(false, true, true),
            Some("audio: the player stopped; track 1 is the full mix again")
        );
        assert_eq!(player_note(true, false, true), Some(PLAYER_ON_DEVICES_NOTE));
        assert_eq!(
            player_note(false, false, true),
            Some(PLAYER_OFF_DEVICES_NOTE)
        );
        assert_eq!(player_note(true, false, false), None);
        assert_eq!(player_note(false, false, false), None);
    }

    #[test]
    fn the_gate_takes_the_frames_from_track_one_and_leaves_the_reference() {
        let raw = [1u8, 0, 2, 0];
        let open = split_system(Some(&raw), false);
        assert_eq!(open.written, Some(&raw[..]));
        assert_eq!(open.reference, Some(&raw[..]));
        assert!(!open.replaced);
        let shut = split_system(Some(&raw), true);
        assert_eq!(shut.written, None, "silence in track 1 and its hold");
        assert_eq!(shut.reference, Some(&raw[..]), "the Own tracks' timing");
        assert!(shut.replaced);
        // Silence in: nothing was taken out, so nothing is filled in.
        let quiet = split_system(None, true);
        assert!(quiet.written.is_none() && quiet.reference.is_none() && !quiet.replaced);
    }

    #[test]
    fn the_save_moves_by_the_lag_the_sum_is_written_at() {
        // The save's move of a process-loopback segment (spike S2) and the sum's
        // provisional member lag are one measured value, within one frame.
        let us = SUM_PROVISIONAL_LAG_FRAMES as f64 * 1_000_000.0 / RATE as f64;
        let save = f64::from(dejavu_core::remux_plan::PROCESS_LOOPBACK_LAG_US);
        assert!((us - save).abs() < 1_000_000.0 / RATE as f64, "{us} {save}");
    }
}
