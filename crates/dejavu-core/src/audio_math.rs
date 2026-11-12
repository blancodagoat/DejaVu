//! Audio arithmetic (port of `AudioLoopback.cs`: constants, `QueueMic`/`MixMic`,
//! `Pump` pacing, `Emit` timestamps, the `Dispose` silence diagnostic, route
//! selection in the constructor, the `InitializeCapture` format, the
//! `ActivateProcessLoopback` params, `LogDeviceError` and `DumpAudioSessions` lines).

use std::collections::VecDeque;

pub const RATE: u32 = 48000;
pub const CHANNELS: u16 = 2;
pub const BITS_PER_SAMPLE: u16 = 16;
pub const BLOCK_ALIGN: u16 = CHANNELS * BITS_PER_SAMPLE / 8;
pub const BYTES_PER_SEC: u32 = RATE * BLOCK_ALIGN as u32;

/// Mic backlog bounds, in frames: mixing starts once a cushion has built up, and
/// the backlog is trimmed back to it when the mic's clock runs ahead of render's.
pub const MIC_PRIME_FRAMES: usize = RATE as usize * 3 / 100;
pub const MIC_MAX_FRAMES: usize = RATE as usize / 5;
/// Half a second of interleaved mic samples.
pub const RING_SAMPLES: usize = RATE as usize / 2 * CHANNELS as usize;

/// Lag up to ~20 ms is packet jitter; anything beyond becomes silence.
pub const JITTER_FRAMES: i64 = RATE as i64 / 50;
/// A deficit above this means the pump thread itself was suspended.
pub const RESYNC_FRAMES: i64 = 2 * RATE as i64;
/// At most one second of silence is synthesized per pump iteration.
pub const MAX_FILL_FRAMES: i64 = RATE as i64;

pub const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
pub const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
pub const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
pub const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;

const CH: usize = CHANNELS as usize;

/// Interleaved mic samples not yet mixed. Pump thread only, like the writer.
#[derive(Debug, Clone)]
pub struct MicRing {
    ring: Vec<i16>,
    head: usize,
    count: usize,
    primed: bool,
}

impl Default for MicRing {
    fn default() -> Self {
        Self::new()
    }
}

impl MicRing {
    pub fn new() -> Self {
        Self {
            ring: vec![0; RING_SAMPLES],
            head: 0,
            count: 0,
            primed: false,
        }
    }

    /// Queued samples (frames x 2).
    pub fn count(&self) -> usize {
        self.count
    }

    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// Appends `frames` frames, overwriting the oldest when full. `None` (a
    /// silent packet) queues zeros; so do samples missing from a short slice.
    pub fn queue(&mut self, data: Option<&[i16]>, frames: usize) {
        let len = self.ring.len();
        let samples = frames.saturating_mul(CH);
        for i in 0..samples {
            let s = data.and_then(|d| d.get(i)).copied().unwrap_or(0);
            self.ring[(self.head + self.count) % len] = s;
            if self.count < len {
                self.count += 1;
            } else {
                self.head = (self.head + 1) % len;
            }
        }

        // Mic and render clocks drift apart, and trimming the backlog back to the
        // cushion clicks once in a while (1.4 does the same).
        if self.count > MIC_MAX_FRAMES * CH {
            let drop = self.count - MIC_PRIME_FRAMES * CH;
            self.head = (self.head + drop) % len;
            self.count -= drop;
        }
    }

    /// Adds queued mic samples into `mix`, saturating.
    pub fn mix_into(&mut self, mix: &mut [i16]) {
        self.mix_into_tee(mix, None);
    }

    /// `mix_into`, and with `Some(copy)` also the samples consumed (zeros for
    /// the unprimed or underrun part), so `copy.len() == mix.len()`.
    pub fn mix_into_tee(&mut self, mix: &mut [i16], mut copy: Option<&mut Vec<i16>>) {
        if let Some(c) = copy.as_deref_mut() {
            c.clear();
            c.resize(mix.len(), 0);
        }
        if !self.primed {
            if self.count < MIC_PRIME_FRAMES * CH {
                return;
            }
            self.primed = true;
        }

        let len = self.ring.len();
        let n = mix.len().min(self.count);
        for (i, m) in mix.iter_mut().take(n).enumerate() {
            if let Some(c) = copy.as_deref_mut() {
                c[i] = self.ring[self.head];
            }
            let sum = *m as i32 + self.ring[self.head] as i32;
            *m = sum.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            self.head = (self.head + 1) % len;
        }

        self.count -= n;
        if n < mix.len() {
            // Underrun: rebuild the cushion instead of stuttering on every packet.
            self.primed = false;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaceAction {
    None,
    /// Synthesize this many frames of silence.
    Write(i64),
    /// The thread was suspended: log `audio resync after a {deficit / 48000} s gap`,
    /// restart the clock, rebase to the written frames and never fill the gap.
    Resync(i64 /*deficit*/),
}

/// The pump's per-iteration silence fill. `elapsed_secs` is the stopwatch,
/// `written` the frames emitted so far, `base` the frames at the last resync.
pub fn pace(elapsed_secs: f64, written: i64, base: i64) -> PaceAction {
    let expected = base + (elapsed_secs * RATE as f64) as i64;
    let deficit = expected - written - JITTER_FRAMES;
    if deficit > RESYNC_FRAMES {
        PaceAction::Resync(deficit)
    } else if deficit > 0 {
        PaceAction::Write(deficit.min(MAX_FILL_FRAMES))
    } else {
        PaceAction::None
    }
}

/// Frames written so far on one track of a multi-track writer.
#[derive(Debug, Default, Clone)]
pub struct TrackClock {
    pub written: i64,
    pub synth: i64,
}

/// One `pace` decision from the mix track against the shared clock. `Resync`
/// rebases `base` to the mix's written frames and applies to every track;
/// `Write(n)` brings every other track level with the mix after its write.
pub fn pace_all(
    elapsed_secs: f64,
    base: &mut i64,
    tracks: &mut [TrackClock],
    mix: usize,
) -> Vec<PaceAction> {
    let mix_written = tracks[mix].written;
    match pace(elapsed_secs, mix_written, *base) {
        PaceAction::Resync(d) => {
            *base = mix_written;
            vec![PaceAction::Resync(d); tracks.len()]
        }
        PaceAction::None => tracks
            .iter()
            .enumerate()
            .map(|(i, t)| level(i == mix, mix_written - t.written))
            .collect(),
        PaceAction::Write(n) => tracks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i == mix {
                    PaceAction::Write(n)
                } else {
                    level(false, mix_written + n - t.written)
                }
            })
            .collect(),
    }
}

fn level(is_mix: bool, behind: i64) -> PaceAction {
    if !is_mix && behind > 0 {
        PaceAction::Write(behind)
    } else {
        PaceAction::None
    }
}

/// Frames to 100 ns ticks, truncating; used for both the cumulative sample time
/// and the per-block duration.
pub fn ts_100ns(frames: i64) -> i64 {
    (frames as i128 * 10_000_000 / RATE as i128) as i64
}

/// The `Dispose` diagnostic: the percentage of synthesized silence when it is at
/// least 90% of a segment longer than a second. Without system capture every frame
/// is synthesized by design, so there is nothing to report.
pub fn silence_report(synth: i64, written: i64, has_capture: bool) -> Option<i64 /*percent*/> {
    if has_capture && synth > 0 && written > RATE as i64 && synth * 10 >= written * 9 {
        Some(synth * 100 / written)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    DefaultEndpoint,
    ProcessLoopback {
        pid: u32,
        include: bool,
    },
    /// The render endpoint hosting the app's session (per-app routing).
    RoutedDevice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub label: String,
    /// `None` when system audio is off (microphone only).
    pub path: Option<Path>,
    /// Stream flags for `IAudioClient::Initialize`; 0 when `path` is `None`.
    pub flags: u32,
}

/// Route selection from the `AudioLoopback` constructor. `session` is only
/// consulted for an include-only pid: `Some(is_default)` when a live session for
/// the pid was found on an active render device, `None` when none was found.
/// The ` + microphone` suffix is the caller's, once the mic has opened.
pub fn choose_route(
    pid: u32,
    include_only: bool,
    system: bool,
    session: Option<bool /*on default device*/>,
) -> Route {
    if !system {
        return Route {
            label: "microphone only".into(),
            path: None,
            flags: 0,
        };
    }

    let (label, path) = if pid > 0 && include_only {
        match session {
            Some(false) => (
                format!("app-only via the app's output device (pid {pid})"),
                Path::RoutedDevice,
            ),
            None => (
                format!("app-only via process loopback (pid {pid}; no live session found yet)"),
                Path::ProcessLoopback { pid, include: true },
            ),
            Some(true) => (
                format!("app-only via process loopback (pid {pid})"),
                Path::ProcessLoopback { pid, include: true },
            ),
        }
    } else if pid > 0 {
        (
            format!("system mix excluding pid {pid}"),
            Path::ProcessLoopback {
                pid,
                include: false,
            },
        )
    } else {
        (
            "full system mix (default device)".to_string(),
            Path::DefaultEndpoint,
        )
    };

    let mut flags = AUDCLNT_STREAMFLAGS_LOOPBACK;
    if !matches!(path, Path::ProcessLoopback { .. }) {
        // Endpoint paths must accept our fixed format; the process-loopback
        // virtual device takes the requested format as-is.
        flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    }

    Route {
        label,
        path: Some(path),
        flags,
    }
}

/// Adds `src` into `dst` sample by sample, clamped at full scale like the mix hold's
/// mic sum; the sum route's members are added this way. Extra samples are ignored.
pub fn sum_into(dst: &mut [i16], src: &[i16]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (*d as i32 + *s as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    }
}

/// Stream flags for the default capture endpoint (the microphone).
pub fn mic_flags() -> u32 {
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
}

/// WAVEFORMATEX: PCM, stereo, 48 kHz, 16-bit, no extra bytes, little-endian.
pub fn waveformatex() -> [u8; 18] {
    let mut f = [0u8; 18];
    f[0..2].copy_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    f[2..4].copy_from_slice(&CHANNELS.to_le_bytes());
    f[4..8].copy_from_slice(&RATE.to_le_bytes());
    f[8..12].copy_from_slice(&BYTES_PER_SEC.to_le_bytes());
    f[12..14].copy_from_slice(&BLOCK_ALIGN.to_le_bytes());
    f[14..16].copy_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    f[16..18].copy_from_slice(&0u16.to_le_bytes());
    f
}

/// AUDIOCLIENT_ACTIVATION_PARAMS { type = PROCESS_LOOPBACK (1), { TargetProcessId,
/// ProcessLoopbackMode } }, where mode 0 includes the pid's tree and 1 excludes it.
pub fn activation_params(pid: u32, include: bool) -> [u8; 12] {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&1i32.to_le_bytes());
    p[4..8].copy_from_slice(&(pid as i32).to_le_bytes());
    p[8..12].copy_from_slice(&(if include { 0i32 } else { 1i32 }).to_le_bytes());
    p
}

/// The once-per-instance `LogDeviceError` line.
pub fn device_error_message(mic: bool, call: &str, hr: i32) -> String {
    format!(
        "{} device error: {call} 0x{:08X}; silence until the next segment",
        if mic { "microphone" } else { "audio" },
        hr as u32
    )
}

/// One `DumpAudioSessions` line: default marker, the device id's last 12
/// characters, then each session's `pid(name)` with `?` for an unknown name.
pub fn dump_line(id: Option<&str>, is_default: bool, pids: &[(u32, Option<String>)]) -> String {
    let tail = id
        .and_then(|id| {
            let n = id.chars().count();
            (n >= 12).then(|| id.chars().skip(n - 12).collect::<String>())
        })
        .unwrap_or_default();
    let list: Vec<String> = pids
        .iter()
        .map(|(pid, name)| format!("{pid}({})", name.as_deref().unwrap_or("?")))
        .collect();
    format!(
        "{}{tail}: {}",
        if is_default { "DEFAULT " } else { "        " },
        list.join(", ")
    )
}

/// What one check of track 1's mix guard found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardCheck {
    /// Nothing kept out of track 1 can be heard on its route.
    Clear,
    /// A kept-out process the route hears started after it was picked (or the user
    /// turned an app Off): track 1 is muted and the next segment re-plans.
    Hit,
    /// The process list could not be read, so nothing is known: track 1 keeps its
    /// system part back until a check works again (fail closed).
    Blind,
    /// A kept-out tree the route cannot separate is running (the fail-closed route), or
    /// the route may hear an app the keys cannot name (`UNLISTED_OFF`). Muted like
    /// `Blind`; never asks for a new segment, which would pick the same route.
    Held,
}

/// Track 1's route as the guard sees it, borrowed from `audio_route::TrackOne`. There is
/// no microphone-only arm: with no system part there is nothing to guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardRoute<'a> {
    /// The default device whole.
    Endpoint,
    /// The system mix minus one tree.
    Exclude { root: u32 },
    /// The include captures of `members`' trees, summed.
    Sum { members: &'a [u32] },
    /// The exclude route on `root` with the system part held while any of `held_roots`
    /// runs; `root: 0` holds it all segment.
    FailClosed { root: u32, held_roots: &'a [u32] },
    /// The include capture of `pid`'s tree (`appAudioOnly`).
    AppOnly { pid: u32 },
    /// The exclude route's segment recorded from the default device whole, because the
    /// one tree kept out (`root`) plays only on other devices (Task 15',
    /// `MixRoute::DefaultEndpointWhole`). `on_device` is every session owner on the
    /// device the capture opened, from the session watcher's snapshot; `None`: that
    /// list cannot be trusted now.
    DefaultWhole {
        root: u32,
        on_device: Option<&'a [u32]>,
    },
}

/// The keys the guard checks: `k_keys` through `apps::app_key`, without the two markers
/// that name no process and without DejaVu (never in K for the route, Task 17': it would
/// be a hit at every check), plus every Discord client whatever the list says (Discord
/// is kept out by the route code, never by a list).
fn guard_keys(k_keys: &[String]) -> Vec<String> {
    let mut out: Vec<String> = k_keys
        .iter()
        .filter(|k| !is_marker(k, crate::audio_route::UNLISTED_OFF))
        .filter(|k| !is_marker(k, crate::apps::SYSTEM_SOUNDS_KEY))
        .filter_map(|k| crate::apps::app_key(k))
        .filter(|k| k != crate::apps::SELF_KEY)
        .collect();
    out.extend(
        crate::config::DEFAULT_AUDIO_EXCLUDE
            .iter()
            .filter_map(|d| crate::apps::app_key(d)),
    );
    out.sort();
    out.dedup();
    out
}

fn is_marker(k: &str, marker: &str) -> bool {
    k.trim() == marker || crate::apps::app_key(k).as_deref() == Some(marker)
}

fn has_marker(k_keys: &[String], marker: &str) -> bool {
    k_keys.iter().any(|k| is_marker(k, marker))
}

fn is_discord_key(k: &str) -> bool {
    crate::config::DEFAULT_AUDIO_EXCLUDE
        .iter()
        .any(|d| crate::apps::app_key(d).as_deref() == Some(k))
}

fn row_key(rows: &[(u32, u32, String)], pid: u32) -> Option<String> {
    rows.iter()
        .find(|r| r.0 == pid)
        .and_then(|r| crate::apps::app_key(&r.2))
}

/// Every kept-out process in `rows`: each process of a guard key and its descendants.
fn k_pids(rows: &[(u32, u32, String)], keys: &[String]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for (_, pids) in crate::procs::trees_of(keys, rows) {
        for p in pids {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// The union of `roots`' trees (a root not in `rows` is its own tree; 0 is none).
fn trees_union(roots: &[u32], rows: &[(u32, u32, String)]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for r in roots.iter().filter(|r| **r != 0) {
        for p in crate::procs::pid_tree(*r, rows) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// The part of the excluded tree of `root` that the OS exclude keeps out: its whole
/// tree, except a Discord tree inside it when `root` is not a process of that same
/// Discord key. The parent link to such a tree may be a stale pid reused by the root's
/// app, which the OS does not treat as Discord's parent (the planner's `top_level`
/// never folds it either), so it is not kept.
fn excluded_kept(root: u32, rows: &[(u32, u32, String)]) -> Vec<u32> {
    let tree = trees_union(&[root], rows);
    let own = row_key(rows, root);
    let mut foreign_discord: Vec<u32> = Vec::new();
    for key in guard_keys(&[]).into_iter().filter(|k| is_discord_key(k)) {
        if own.as_deref() == Some(key.as_str()) {
            continue;
        }
        for (_, pids) in crate::procs::trees_of(std::slice::from_ref(&key), rows) {
            foreign_discord.extend(pids);
        }
    }
    tree.into_iter()
        .filter(|p| !foreign_discord.contains(p))
        .collect()
}

/// With `UNLISTED_OFF`, whether an include of `roots` takes in a process of another key
/// than its root's: that app may have no entry, so it may be Off. A root that is not in
/// `rows` captures nothing.
fn foreign_in_include(rows: &[(u32, u32, String)], roots: &[u32]) -> bool {
    roots.iter().any(|r| {
        let Some(own) = row_key(rows, *r) else {
            return false;
        };
        crate::procs::pid_tree(*r, rows)
            .iter()
            .any(|p| row_key(rows, *p).is_some_and(|k| k != own))
    })
}

/// The track 1 guard's check over one process list (`None`: it could not be read),
/// against the keys kept out right now (`k_keys`, read from `LiveApps` at every check,
/// so an Off toggle is a hit at the next one). There is no baseline: a kept-out process
/// the route hears is a hit however long it has run. Every name is compared through
/// `apps::app_key`, and every Discord client counts whatever `k_keys` says.
///
/// - Endpoint: any kept-out process is a hit.
/// - Exclude: one outside the excluded tree is a hit. A Discord tree under a root of
///   another key counts as outside (its parent link may be a reused pid, as in the
///   planner's `top_level`).
/// - DefaultWhole: as Exclude, and also a hit when a kept-out process (the excluded
///   tree's too) or a virtual mixer has a session on the captured device; a session
///   list that cannot be trusted is `Blind`.
/// - Sum and AppOnly: one inside an included tree is a hit; outside, it is not heard.
/// - FailClosed: one outside the excluded and the held trees is a hit (the next segment
///   re-plans); else one in a held tree holds; `root: 0` always holds.
/// - Windows sounds Off (`SYSTEM_SOUNDS_KEY`) is a hit on the routes that hear the
///   system mix, and nothing on the include routes.
/// - `UNLISTED_OFF` holds on the mix routes and holds an include that takes in a
///   process of another key than its root's: the keys do not say which apps have an
///   entry that is not Off. A hit still comes first.
///
/// The orphan rule for the sum route (D-P4) is off until S7 measures it.
pub fn guard_route_check(
    rows: Option<&[(u32, u32, String)]>,
    k_keys: &[String],
    route: &GuardRoute,
) -> GuardCheck {
    let Some(rows) = rows else {
        return GuardCheck::Blind;
    };
    if let GuardRoute::FailClosed { root: 0, .. } = route {
        return GuardCheck::Held;
    }
    let k = k_pids(rows, &guard_keys(k_keys));
    let sounds = has_marker(k_keys, crate::apps::SYSTEM_SOUNDS_KEY);
    let unlisted = has_marker(k_keys, crate::audio_route::UNLISTED_OFF);
    let mix_route = |kept: &[u32], held: &[u32]| {
        if sounds || k.iter().any(|p| !kept.contains(p) && !held.contains(p)) {
            GuardCheck::Hit
        } else if unlisted || k.iter().any(|p| held.contains(p)) {
            GuardCheck::Held
        } else {
            GuardCheck::Clear
        }
    };
    let include_route = |roots: &[u32]| {
        let heard = trees_union(roots, rows);
        if k.iter().any(|p| heard.contains(p)) {
            GuardCheck::Hit
        } else if unlisted && foreign_in_include(rows, roots) {
            GuardCheck::Held
        } else {
            GuardCheck::Clear
        }
    };
    match *route {
        GuardRoute::Endpoint => mix_route(&[], &[]),
        GuardRoute::Exclude { root } => mix_route(&excluded_kept(root, rows), &[]),
        GuardRoute::FailClosed { root, held_roots } => {
            mix_route(&excluded_kept(root, rows), &trees_union(held_roots, rows))
        }
        GuardRoute::Sum { members } => include_route(members),
        GuardRoute::AppOnly { pid } => include_route(&[pid]),
        GuardRoute::DefaultWhole { root, on_device } => {
            let Some(on) = on_device else {
                return GuardCheck::Blind;
            };
            // A kept-out process (the excluded tree's too) or a virtual mixer with a
            // session on the captured device can be heard there now.
            let tree = trees_union(&[root], rows);
            let mixers = mixer_pids(rows);
            if on
                .iter()
                .any(|p| *p != 0 && (k.contains(p) || tree.contains(p) || mixers.contains(p)))
            {
                GuardCheck::Hit
            } else {
                mix_route(&excluded_kept(root, rows), &[])
            }
        }
    }
}

// ---- Task 15': track 1 behind a virtual mixer ----

/// How track 1 records a segment whose route excludes one tree (Task 15'). The exclude
/// route hears every process on every device but that tree, so it also hears a virtual
/// mixer's re-render of another endpoint (SteelSeries Sonar plays Chat, the kept-out
/// app with it, into the headset). The default device captured whole carries only what
/// apps play on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixRoute {
    /// The system mix minus the kept-out tree.
    ExcludeTree,
    /// The default device whole: the kept-out tree plays only on other devices.
    DefaultEndpointWhole,
}

/// `DefaultEndpointWhole` when every device where the kept-out tree has a session is a
/// non-default endpoint (it was routed away from the default); `ExcludeTree` when it has
/// one on the default device, has none at all, or the search failed (`None`): fail
/// closed toward exclusion.
pub fn mix_route_for_kept_out(
    kept_devices: Option<&[String]>,
    default_id: Option<&str>,
) -> MixRoute {
    match (kept_devices, default_id) {
        (Some(devices), Some(default))
            if !devices.is_empty()
                && !devices
                    .iter()
                    .any(|d| crate::audio_devices::same_id(d, default)) =>
        {
            MixRoute::DefaultEndpointWhole
        }
        _ => MixRoute::ExcludeTree,
    }
}

/// The processes a whole-endpoint track 1 must not find on its device: `root`'s tree
/// and every process of a guard key (each Discord client, whatever `k_keys` says) with
/// its descendants. `None` when `k_keys` holds `UNLISTED_OFF` or Windows sounds: those
/// name no process, so the device could hold one of them.
pub fn kept_out_pids(
    rows: &[(u32, u32, String)],
    k_keys: &[String],
    root: u32,
) -> Option<Vec<u32>> {
    if has_marker(k_keys, crate::audio_route::UNLISTED_OFF)
        || has_marker(k_keys, crate::apps::SYSTEM_SOUNDS_KEY)
    {
        return None;
    }
    let mut out = trees_union(&[root], rows);
    for p in k_pids(rows, &guard_keys(k_keys)) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    Some(out)
}

/// Every process of a virtual mixer (`audio_route::VIRTUAL_MIXERS`) and its descendants.
pub fn mixer_pids(rows: &[(u32, u32, String)]) -> Vec<u32> {
    let keys: Vec<String> = crate::audio_route::VIRTUAL_MIXERS
        .iter()
        .filter_map(|m| crate::apps::app_key(m))
        .collect();
    k_pids(rows, &keys)
}

/// The devices where a process of `kept` has a session, idle ones too (an idle session
/// can start playing mid-segment), each once. `None` (fail closed, so the exclude route
/// stays): no default device, a default device whose session list the snapshot does not
/// hold whole (`watched`), or a virtual mixer with a session on the default device,
/// which may play a kept-out app's sound there.
pub fn kept_out_devices(
    sessions: &[crate::audio_route::SessionRow],
    watched: &[String],
    kept: &[u32],
    mixers: &[u32],
    default_id: Option<&str>,
) -> Option<Vec<String>> {
    use crate::audio_devices::same_id;
    let default = default_id?;
    if !watched.iter().any(|w| same_id(w, default)) {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for s in sessions.iter().filter(|s| s.pid != 0) {
        let on_default = s.on_default || same_id(&s.device, default);
        if on_default && mixers.contains(&s.pid) {
            return None;
        }
        if kept.contains(&s.pid) {
            let device = if on_default { default } else { &s.device };
            if !out.iter().any(|d| same_id(d, device)) {
                out.push(device.to_string());
            }
        }
    }
    Some(out)
}

/// The non-default devices that a whole-endpoint track 1 leaves out although an app
/// plays there now: an active session of a process outside `skip` (the kept-out
/// processes and the mixers), on a device that is neither the default nor ticked under
/// "Also record these outputs" (`ticked`). Each once, in session order.
pub fn unheard_devices(
    sessions: &[crate::audio_route::SessionRow],
    default_id: &str,
    ticked: &[String],
    skip: &[u32],
) -> Vec<String> {
    use crate::audio_devices::same_id;
    let mut out: Vec<String> = Vec::new();
    for s in sessions {
        if !s.active || s.pid == 0 || s.system_sounds || skip.contains(&s.pid) {
            continue;
        }
        if s.on_default
            || same_id(&s.device, default_id)
            || ticked.iter().any(|t| same_id(t, &s.device))
            || out.iter().any(|d| same_id(d, &s.device))
        {
            continue;
        }
        out.push(s.device.clone());
    }
    out
}

/// Whether an Own, Game or Discord-track capture of `roots` takes in a kept-out
/// process right now: any process of a guard key (`k_keys` plus every Discord client)
/// or a descendant of one, inside the tree of any root. The Discord track's own client
/// (a Discord tree holding the root, when the root is a Discord process) is no hit for
/// it. With `UNLISTED_OFF`, a process of another key than its root's is a hit too. The
/// side-track writer writes silence while this is true (P8).
pub fn side_track_hit(rows: &[(u32, u32, String)], k_keys: &[String], roots: &[u32]) -> bool {
    let keys = guard_keys(k_keys);
    let unlisted = has_marker(k_keys, crate::audio_route::UNLISTED_OFF);
    let trees: Vec<(String, Vec<u32>)> = keys
        .iter()
        .flat_map(|key| {
            crate::procs::trees_of(std::slice::from_ref(key), rows)
                .into_iter()
                .map(move |(_, pids)| (key.clone(), pids))
        })
        .collect();
    for r in roots.iter().filter(|r| **r != 0) {
        let Some(own) = row_key(rows, *r) else {
            continue;
        };
        let captured = crate::procs::pid_tree(*r, rows);
        let own_client = |key: &str, pids: &[u32]| {
            is_discord_key(&own) && is_discord_key(key) && pids.contains(r)
        };
        if trees
            .iter()
            .any(|(key, pids)| !own_client(key, pids) && pids.iter().any(|p| captured.contains(p)))
        {
            return true;
        }
        if unlisted
            && captured
                .iter()
                .any(|p| row_key(rows, *p).is_some_and(|k| k != own))
        {
            return true;
        }
    }
    false
}

// ---- per-member lag calibration for the sum route (spike S1, second pass) ----

/// Where a clip of one capture sits against another capture of the same sound: the
/// clip's stamps place it `frames` later than the reference has it (negative: earlier).
/// `score` is the normalized correlation at that place, 1.0 for the same waveform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lag {
    pub frames: f64,
    pub score: f64,
}

/// The lowest `Lag::score` a calibration may use. A member alone in the reference scores
/// near 1.0 (spike S1: 1.00 against the endpoint capture in 280 of 280 measurements, with
/// both captures placed by frame count; 0.69 to 0.73 when the endpoint capture was placed
/// packet by packet at its stamps, which jitter up to 0.7 ms). The score falls with every
/// other sound in the reference, about the square root of the member's share of the
/// energy, so a member under louder apps is measured later, when it stands out.
pub const LAG_MIN_SCORE: f64 = 0.5;

impl Lag {
    /// Whether the match is good enough to place the member by.
    pub fn usable(&self) -> bool {
        self.score >= LAG_MIN_SCORE
    }
}

/// Measures how far a sum member's stamps run from the reference capture's (the endpoint
/// loopback), from a stretch both hear. `clip` is mono audio of the member that its
/// stamps put at frame `at` of `reference` (mono, the same timeline). Every place within
/// `max_lag` frames of `at` is tried; the best match is refined below one frame with a
/// parabola through its neighbours. `None` when the clip or the reference is silent
/// there, when the clip does not fit inside the reference, or when the best match sits
/// on the edge of the search (the true place may lie outside it), or when a second
/// place matches as well as the best one (`lag_is_ambiguous`). The caller checks
/// `Lag::usable` before placing by the result.
///
/// The sum route subtracts the result from every stamp of that member, so the member
/// lands where the endpoint capture has it. A periodic clip (a steady tone) matches at
/// every period and is refused; calibrate on a stretch with a start or a change in it.
/// Under other sound a periodic clip is refused sooner: see `LAG_OTHER_SOUND_MARGIN`.
pub fn measure_lag(reference: &[i16], clip: &[i16], at: usize, max_lag: usize) -> Option<Lag> {
    let (lo, scores) = lag_scores(reference, clip, at, max_lag)?;
    let (lag, best) = lag_from_scores(lo, &scores, at)?;
    (!lag_is_ambiguous(&scores, best)).then_some(lag)
}

/// The match score of `clip` at every place of `reference` within `max_lag` of `at`:
/// the first place tried and the scores from there on.
fn lag_scores(
    reference: &[i16],
    clip: &[i16],
    at: usize,
    max_lag: usize,
) -> Option<(usize, Vec<f64>)> {
    let n = clip.len();
    if n == 0 || reference.len() < n {
        return None;
    }
    let clip_energy: f64 = clip.iter().map(|v| *v as f64 * *v as f64).sum();
    if clip_energy <= 0.0 {
        return None;
    }
    let lo = at.saturating_sub(max_lag);
    let hi = at.saturating_add(max_lag).min(reference.len() - n);
    if lo > hi {
        return None;
    }
    let score_at = |p: usize| -> f64 {
        let window = &reference[p..p + n];
        let (mut dot, mut energy) = (0.0f64, 0.0f64);
        for (r, c) in window.iter().zip(clip) {
            let r = *r as f64;
            dot += r * *c as f64;
            energy += r * r;
        }
        if energy <= 0.0 {
            0.0
        } else {
            dot / (energy * clip_energy).sqrt()
        }
    };
    Some((lo, (lo..=hi).map(score_at).collect()))
}

/// The best place among `scores` (the first at reference frame `lo`), refined below one
/// frame, with its index.
fn lag_from_scores(lo: usize, scores: &[f64], at: usize) -> Option<(Lag, usize)> {
    let (best, score) = scores
        .iter()
        .copied()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    if score <= 0.0 || best == 0 || best + 1 == scores.len() {
        return None;
    }
    let (a, b, c) = (scores[best - 1], score, scores[best + 1]);
    let curve = a - 2.0 * b + c;
    let fine = if curve < 0.0 {
        (0.5 * (a - c) / curve).clamp(-0.5, 0.5)
    } else {
        0.0
    };
    let place = (lo + best) as f64 + fine;
    Some((
        Lag {
            frames: at as f64 - place,
            score,
        },
        best,
    ))
}

/// A second place this close in score to the best one, 1 ms or more away from it, makes
/// a match ambiguous: a steady tone or hum matches at every period, and nothing says
/// which period is the true place.
const LAG_AMBIGUOUS_MARGIN: f64 = 0.004;
const LAG_AMBIGUOUS_APART: usize = RATE as usize / 1000;
/// How much of the other sound in the reference a second peak may owe its score to.
/// A best score `s` leaves `sqrt(1 - s * s)` of the reference to other sound, and that
/// sound adds to or takes from the score of every place, by its own match with the clip
/// there. Two peaks closer in score than this share of it (0.12, a match of 0.06 either
/// way) are not told apart by the clip: a quiet periodic member under a louder app has
/// a peak at every period, and the louder app decided which one won. Gated run,
/// 2026-11-12: a marked 660 Hz tone under a marked 1 kHz one at twice its level scored
/// 0.50 to 0.54 where its marker met the louder tone's (12.35 ms) and 0.45 at its true
/// place (22 to 33 ms), and the wrong place lay inside the trust window. A member alone
/// scores 1.00, so nothing changes for it; a plain tone's start is told from the next
/// period by 0.017 (660 Hz), so it is measured only while the member has nearly all of
/// the reference, and sound of its own (speech, steps, a sweep) under louder sound as
/// before, since its other peaks score far lower.
const LAG_OTHER_SOUND_MARGIN: f64 = 0.12;

/// Whether `scores` hold a second place as good as `best`, `LAG_AMBIGUOUS_APART` frames
/// or more from it: any place within `LAG_AMBIGUOUS_MARGIN` of its score, or another
/// peak (a place no lower than its neighbours) within the further
/// `LAG_OTHER_SOUND_MARGIN` share of the other sound in the reference. The flank of the
/// best peak itself (low sound, whose match falls off slowly) is no second peak.
fn lag_is_ambiguous(scores: &[f64], best: usize) -> bool {
    let top = scores[best];
    let near = top - LAG_AMBIGUOUS_MARGIN;
    let other = (1.0 - top * top).max(0.0).sqrt();
    let peak_bar = near - LAG_OTHER_SOUND_MARGIN * other;
    let is_peak = |i: usize| {
        (i == 0 || scores[i] >= scores[i - 1])
            && (i + 1 == scores.len() || scores[i] >= scores[i + 1])
    };
    scores.iter().enumerate().any(|(i, s)| {
        i.abs_diff(best) >= LAG_AMBIGUOUS_APART && (*s >= near || (*s >= peak_bar && is_peak(i)))
    })
}

/// How far a packet's stamp sits from where the packet before it ended, in frames
/// (positive: the stamp is later than the count). Spike A7: a capture's stamps move
/// against its frame count when an app opens or closes a stream.
pub fn stamp_step(prev_at_secs: f64, prev_frames: u32, at_secs: f64) -> f64 {
    (at_secs - prev_at_secs) * RATE as f64 - prev_frames as f64
}

/// A member's stamps moved this far against its frame count (1 ms): its measured lag
/// may no longer hold and is measured again from the next stretch both captures hear.
pub const LAG_RECHECK_STEP_FRAMES: f64 = RATE as f64 / 1000.0;

/// Whether a stamp step asks for a new lag measurement. An unusable stamp (NaN) does not:
/// the packet follows the one before it.
pub fn lag_needs_recheck(step_frames: f64) -> bool {
    step_frames.is_finite() && step_frames.abs() >= LAG_RECHECK_STEP_FRAMES
}

/// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`: frames were lost before this packet.
pub const DATA_DISCONTINUITY: u32 = 0x1;

/// A stamp this far (2 ms) from where the packet before ended starts a new stretch of a
/// capture's clock (spike S1, C.3.1). Below it the frames are placed by count: the
/// endpoint capture's stamps jitter up to 0.7 ms either way around its count, a
/// process-loopback capture's follow its count exactly between steps.
pub const STRETCH_STEP_FRAMES: f64 = RATE as f64 / 500.0;

/// The furthest a stamp may sit from frame 0 and still be a position (about 6 years of
/// audio); past it the packet is placed as one with no stamp.
const STAMP_MAX_FRAMES: f64 = 1e13;

/// Where a packet lands on the sum's timeline (`StretchClock::place`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// Timeline frame of the packet's first frame.
    pub pos: i64,
    /// The packet starts a stretch (the first one, a discontinuity, or a real step).
    pub new_stretch: bool,
    /// Its stamp moved 1 ms or more (`lag_needs_recheck`) from where it sat at the last
    /// recheck (or the stretch's start), or a stretch starts here: a lag measured
    /// before may no longer hold.
    pub recheck: bool,
}

/// One capture's clock on the sum's timeline: frames placed by count from the stamp of
/// the stretch's first packet. Live, so no later stamp can move a stretch already
/// placed; a constant error of that first stamp is taken off with the member's lag,
/// which is measured on the placed frames.
#[derive(Debug, Clone, Default)]
pub struct StretchClock {
    zero: Option<f64>,
    count: i64,
    /// The step (stamp against count) the last recheck was asked at, 0 at a stretch's
    /// start. A step is cumulative, so a stamp that moved and stays moved would
    /// otherwise ask again on every packet, and each ask starts the measurement over at
    /// the newest packet: a member whose stamps sit 1 to 2 ms off its count was never
    /// measured (gated join test), so never written.
    asked: f64,
}

impl StretchClock {
    /// Places one packet. `at`: its stamp in timeline frames, NaN when it has none (it
    /// then follows the packet before). None for a first packet with no stamp: nothing
    /// says where it belongs.
    pub fn place(&mut self, at: f64, frames: u32, flags: u32) -> Option<Placed> {
        // A stamp that is not a position (infinite, or past any real timeline) is no stamp.
        let at = if at.abs() <= STAMP_MAX_FRAMES {
            at
        } else {
            f64::NAN
        };
        let (new_stretch, recheck) = match self.zero {
            None if at.is_nan() => return None,
            None => {
                self.zero = Some(at);
                self.count = 0;
                self.asked = 0.0;
                (true, true)
            }
            Some(_) if at.is_nan() => (false, false),
            Some(zero) => {
                let step = at - (zero + self.count as f64);
                if flags & DATA_DISCONTINUITY != 0 || step.abs() >= STRETCH_STEP_FRAMES {
                    self.zero = Some(at);
                    self.count = 0;
                    self.asked = 0.0;
                    (true, true)
                } else if lag_needs_recheck(step - self.asked) {
                    self.asked = step;
                    (false, true)
                } else {
                    (false, false)
                }
            }
        };
        let zero = self.zero.unwrap_or(0.0);
        let pos = (zero + self.count as f64).round() as i64;
        self.count += frames as i64;
        Some(Placed {
            pos,
            new_stretch,
            recheck,
        })
    }
}

/// How far either way a member's lag is searched for (80 ms, as spike S1).
pub const SUM_LAG_SEARCH_FRAMES: usize = RATE as usize * 80 / 1000;
/// The stretch of a member a lag is measured on (100 ms).
pub const SUM_CAL_FRAMES: usize = RATE as usize / 10;
/// A lag is measured again after this much audio (2 s, the oldest calibration S1
/// measured), besides after a stamp step and a reference discontinuity.
pub const SUM_RECHECK_FRAMES: i64 = 2 * RATE as i64;
/// A measured stretch starts this long (10 ms) before its first sound, so a sound's
/// start is inside the clip.
const SUM_LEAD_FRAMES: i64 = RATE as i64 / 100;
/// A clip the member does not hold whole yet is measured on what it holds only once
/// the reference is this far (250 ms) past it. A capture can hand its frames over well
/// after the reference got the same sound (measured: the endpoint loopback of a virtual
/// device held 8 frames of a tone the reference already had 140 ms of), and a clip cut
/// off there matches nothing: the one measurement that had the sound's start in it is
/// lost. After the wait, what the member holds is all there is (a short sound whose
/// stream ended).
const SUM_LATE_FRAMES: i64 = RATE as i64 / 4;
/// The furthest a stretch's first measurement may sit from the stamp rule's or the
/// provisional value it is written at until then (20 ms); one further off is taken as
/// no match. Those values are at most about 14 ms off (spike A7; include captures
/// against the endpoint 21.6 to 33.7 ms around a provisional 27.65 ms). A device's
/// stream start matched at -79 ms with a usable score (0.61) where the same device
/// measures -26 to -31 ms (gated device track), and that onset was written 40 ms off.
const LAG_TRUST_FRAMES: f64 = RATE as f64 * 20.0 / 1000.0;
/// A sample this loud (left channel) counts as sound for picking a stretch to measure on.
/// Low (-78 dB of full scale): a capture hands over an app's sound after its volume, and
/// a member below this bar would never be measured, so never written. The gated tones
/// arrive at a peak near 36.
const SUM_SOUND_LEVEL: i32 = 4;
/// A gap past this (10 s) in one capture's positions empties its buffer, so a stamp
/// that jumped can never grow it.
const SUM_MAX_GAP_FRAMES: i64 = 10 * RATE as i64;

/// Interleaved stereo frames addressed by timeline position.
#[derive(Debug, Clone, Default)]
struct PosBuf {
    from: i64,
    data: VecDeque<i16>,
}

impl PosBuf {
    fn end(&self) -> i64 {
        self.from + (self.data.len() / 2) as i64
    }

    /// Writes `frames` frames at `pos` (silence when `data` is None), over anything there.
    fn write(&mut self, pos: i64, frames: u32, data: Option<&[i16]>) {
        let frames = frames as i64;
        if self.data.is_empty() || pos > self.end() + SUM_MAX_GAP_FRAMES {
            self.data.clear();
            self.from = pos;
        }
        let skip = (self.from - pos).clamp(0, frames);
        if skip == frames {
            return;
        }
        let at = pos + skip;
        if at > self.end() {
            let pad = (at - self.end()) as usize * 2;
            self.data.extend(std::iter::repeat_n(0, pad));
        } else {
            self.data.truncate(((at - self.from) * 2) as usize);
        }
        let k = skip as usize * 2..frames as usize * 2;
        match data {
            Some(d) if d.len() >= k.end => self.data.extend(&d[k]),
            _ => self.data.extend(std::iter::repeat_n(0, k.len())),
        }
    }

    /// The frame at `pos`, silence outside the buffer.
    fn frame(&self, pos: i64) -> (i16, i16) {
        if pos < self.from || pos >= self.end() {
            return (0, 0);
        }
        let i = ((pos - self.from) * 2) as usize;
        (self.data[i], self.data[i + 1])
    }

    /// The left channel of `from..to`, silence outside the buffer.
    fn left(&self, from: i64, to: i64) -> Vec<i16> {
        (from..to).map(|p| self.frame(p).0).collect()
    }

    fn trim_before(&mut self, pos: i64) {
        let k = (pos - self.from).clamp(0, (self.data.len() / 2) as i64);
        self.data.drain(..k as usize * 2);
        self.from += k;
    }
}

/// One stretch of a member's clock and the lag its frames are placed by. A stamp step
/// of 2 ms or more starts a new one (spike S1: the lag is constant only while the
/// stamps do not step), so the frames before the step keep the lag they were measured
/// with and the frames after it wait for their own.
#[derive(Debug, Clone)]
struct Epoch {
    id: u32,
    /// Member position of the stretch's first frame; `i64::MIN` for the first one.
    from: i64,
    /// `None`: not measured yet; its frames are written at the member's provisional lag
    /// (`SumAssembler::set_member_provisional`), else the assembler's
    /// (`SumAssembler::set_provisional`), or not at all without either.
    lag: Option<f64>,
    /// `emitted` when `lag` was taken (the recheck timer).
    lag_at: i64,
    want: bool,
    /// The next measurement looks for sound from here (member positions).
    cal_from: i64,
    /// Measurements in a row that found no usable match; each one waits twice as long
    /// for the next (up to 1.6 s), so a sound that never matches costs no steady work.
    fails: u32,
    /// `lag` is a stamp rule's value (`place_fixed`), not a measurement.
    fixed: bool,
    /// A recheck asked while the stretch had no measured lag: it waits for the first
    /// measurement (`SumMember::recheck`), then asks again from here.
    again_from: Option<i64>,
    /// A frame with sound of this stretch was written at a lag that was not measured
    /// (`place_fixed` or the provisional one): the measurement that replaces it is a
    /// step someone can hear. Silence written there moves nothing audible.
    sounded: bool,
}

#[derive(Debug, Clone, Default)]
struct SumMember {
    clock: StretchClock,
    buf: PosBuf,
    epochs: VecDeque<Epoch>,
    next_id: u32,
    /// The job handed out and not yet back: its epoch and where its clip starts.
    job: Option<(u32, i64)>,
    /// `take` dropped frames from the front of `buf`: what lies before it now was
    /// sound once, not the silence before the capture's first frame.
    trimmed: bool,
    /// This member's own provisional lag (`SumAssembler::set_member_provisional`); `None`:
    /// the assembler's.
    provisional: Option<f64>,
}

impl SumMember {
    fn newest(&mut self) -> Option<&mut Epoch> {
        self.epochs.back_mut()
    }

    /// Asks for the newest stretch's lag again, on sound from `from` on. A stretch not
    /// measured yet keeps looking where it was: sound it already holds is still the
    /// best first place, and a recheck that skipped it (the reference's first packet
    /// after an idle stretch arrives once a member already handed over an onset) left
    /// a member with only that onset never measured, so never written. The recheck
    /// then follows the first measurement. A stretch on a stamp rule's value
    /// (`place_fixed`) is not measured either: a recheck that moved it to its newest
    /// packet, past its onset, left a device track's tone on the rule, 7 ms off (gated).
    fn recheck(&mut self, from: i64) {
        if let Some(e) = self.newest() {
            e.want = true;
            if e.lag.is_none() || e.fixed {
                e.again_from = Some(e.again_from.map_or(from, |a| a.max(from)));
            } else {
                e.cal_from = e.cal_from.max(from);
            }
        }
    }
}

/// One lag measurement for the caller to run off the pump thread (`measure_lag` costs
/// tens of ms), then hand back with `SumAssembler::set_lag` or `lag_failed`.
#[derive(Debug, Clone)]
pub struct LagJob {
    pub member: usize,
    reference: Vec<i16>,
    clip: Vec<i16>,
    at: usize,
}

impl LagJob {
    /// `measure_lag` over the sum route's search. None also when the match is
    /// ambiguous: a member is never placed a whole period off on a steady tone, or
    /// where a louder app's sound made one period win. It is measured again on a later
    /// sound with a start or a change in it.
    pub fn run(&self) -> Option<Lag> {
        measure_lag(&self.reference, &self.clip, self.at, SUM_LAG_SEARCH_FRAMES)
    }
}

/// Track 1 on the sum route (D-P2 conditions): the endpoint reference and every member
/// are placed by frame count on one timeline whose frame 0 is the segment's start
/// (positions are relative to it, never raw clock values); each member's lag against the
/// reference is measured on a stretch both hold and taken off its frames; the reference
/// itself is never written, since it hears the apps kept out. A stretch of a member
/// with no usable lag yet is written at the provisional lag (`set_provisional`; owner
/// decision 2026-11-12: sound is never dropped to keep the 3 ms bar, which applies once
/// a stretch is measured). The caller holds track 1 back (`GUARD_HOLD`), so a
/// measurement that lands within the hold places the sound it was measured on before
/// any of it is written at the provisional lag, and a later one steps once. `take` writes positions
/// in order and always as many as asked (up to `SUM_MAX_GAP_FRAMES` a call), so a dead
/// or silent member never shortens the track.
#[derive(Debug, Clone, Default)]
pub struct SumAssembler {
    reference: StretchClock,
    ref_buf: PosBuf,
    ref_seen: bool,
    members: Vec<SumMember>,
    emitted: i64,
    /// The lag a stretch with no measured lag is written at; `None`: not written.
    provisional: Option<f64>,
}

impl SumAssembler {
    pub fn new(members: usize) -> Self {
        SumAssembler {
            members: vec![SumMember::default(); members],
            ..Default::default()
        }
    }

    /// Writes every stretch that has no measured lag (no `set_lag` or `place_fixed` value)
    /// at `frames`, of every member, joined ones included, from its first frame. A
    /// measurement still replaces it: before the stretch's first frame is written
    /// there, with no step; later, with one step that `set_lag` hands back.
    pub fn set_provisional(&mut self, frames: f64) {
        self.provisional = frames.is_finite().then_some(frames);
    }

    /// `set_provisional` for member `i` alone, over the assembler's value: a side track
    /// whose captures differ in kind writes each at its own default. Every stretch of
    /// the member with no measured lag is written there, so a stretch a newer one
    /// followed before anything placed it is never left out (owner answer A,
    /// 2026-11-12). Not finite: the assembler's value again.
    pub fn set_member_provisional(&mut self, i: usize, frames: f64) {
        if let Some(m) = self.members.get_mut(i) {
            m.provisional = frames.is_finite().then_some(frames);
        }
    }

    /// A member that joined mid-segment; returns its index.
    pub fn add_member(&mut self) -> usize {
        self.members.push(SumMember::default());
        self.members.len() - 1
    }

    pub fn members(&self) -> usize {
        self.members.len()
    }

    /// Timeline frames written so far.
    pub fn emitted(&self) -> i64 {
        self.emitted
    }

    /// One reference packet. A discontinuity or a real step after its first packet asks
    /// every member for a new lag.
    pub fn push_reference(&mut self, at: f64, frames: u32, flags: u32, data: Option<&[i16]>) {
        let Some(p) = self.reference.place(at, frames, flags) else {
            return;
        };
        if p.new_stretch && self.ref_seen {
            for m in &mut self.members {
                let end = m.buf.end();
                m.recheck(end);
            }
        }
        self.ref_seen = true;
        self.ref_buf.write(p.pos, frames, data);
    }

    /// One packet of member `i`.
    pub fn push_member(
        &mut self,
        i: usize,
        at: f64,
        frames: u32,
        flags: u32,
        data: Option<&[i16]>,
    ) {
        let Some(m) = self.members.get_mut(i) else {
            return;
        };
        let Some(p) = m.clock.place(at, frames, flags) else {
            return;
        };
        if p.new_stretch {
            let id = m.next_id;
            m.next_id = m.next_id.wrapping_add(1);
            m.epochs.push_back(Epoch {
                id,
                from: if m.epochs.is_empty() { i64::MIN } else { p.pos },
                lag: None,
                lag_at: 0,
                want: true,
                // A member's first stretch may be measured from the silence before
                // its first frame (`calibration_jobs`).
                cal_from: if m.epochs.is_empty() {
                    p.pos - SUM_LEAD_FRAMES
                } else {
                    p.pos
                },
                fails: 0,
                fixed: false,
                again_from: None,
                sounded: false,
            });
        } else if p.recheck {
            m.recheck(p.pos);
        }
        m.buf.write(p.pos, frames, data);
    }

    /// The measured lag of each member's newest stretch; `None`: not measured yet, and
    /// that stretch is written at the provisional lag (not at all without one).
    pub fn lags(&self) -> Vec<Option<f64>> {
        self.members
            .iter()
            .map(|m| m.epochs.back().and_then(|e| e.lag))
            .collect()
    }

    /// A measurement of member `i` was handed out and has not come back.
    pub fn job_out(&self, i: usize) -> bool {
        self.members.get(i).is_some_and(|m| m.job.is_some())
    }

    pub fn wants_lag(&self, i: usize) -> bool {
        self.members
            .get(i)
            .is_some_and(|m| m.epochs.iter().any(|e| e.want))
    }

    /// Lag measurements that can run now: at most one per member, for its oldest stretch
    /// that wants one and holds sound the reference covers with the search either side.
    /// The clip never reaches into the next stretch; a stretch that ended early (a short
    /// sound) is measured on what it holds, once the reference is `SUM_LATE_FRAMES` past
    /// the clip, so every frame of it has arrived.
    pub fn calibration_jobs(&mut self) -> Vec<LagJob> {
        self.jobs(SUM_LATE_FRAMES)
    }

    /// `calibration_jobs` once the captures have stopped and been read out: what a
    /// member holds is all it will ever hold, so a clip it does not hold whole is
    /// measured without waiting `SUM_LATE_FRAMES` for the rest. Without it a stretch
    /// whose first sound falls in a segment's last moment (a member that joined just
    /// before the rotation) is never measured, so that sound is never written.
    pub fn final_calibration_jobs(&mut self) -> Vec<LagJob> {
        self.jobs(0)
    }

    fn jobs(&mut self, late: i64) -> Vec<LagJob> {
        let mut jobs = Vec::new();
        let n = SUM_CAL_FRAMES as i64;
        let search = SUM_LAG_SEARCH_FRAMES as i64;
        for (i, m) in self.members.iter_mut().enumerate() {
            if m.job.is_some() {
                continue;
            }
            for k in 0..m.epochs.len() {
                let e = &m.epochs[k];
                if !e.want {
                    continue;
                }
                let until = m.epochs.get(k + 1).map_or(i64::MAX, |x| x.from);
                // A capture hands over nothing while nothing plays (an endpoint that is
                // idle), so what lies before a member's first frame is silence, and the
                // clip may reach back into it: the first sound's start is then inside
                // the clip. Without that lead a tone that starts the capture is a
                // steady tone from the clip's first frame, which matches at every later
                // period and is refused. When the sound was playing before the capture
                // opened, the reference holds no start there either, and the tone stays
                // refused as it must.
                let held_from = if m.trimmed { m.buf.from } else { i64::MIN };
                // Never before the reference can cover the search (the member's first
                // frames at a segment's start): measured a little later instead.
                let from = e
                    .cal_from
                    .max(e.from)
                    .max(held_from)
                    .max(self.ref_buf.from + search);
                let to = until.min(m.buf.end());
                let loud = |p: &i64| (m.buf.frame(*p).0 as i32).abs() >= SUM_SOUND_LEVEL;
                let Some(sound) = (from.max(m.buf.from)..to).find(loud) else {
                    continue;
                };
                let start = (sound - SUM_LEAD_FRAMES).max(from);
                let (lo, hi) = (start - search, start + n + search);
                let whole = (start + n).min(until) <= m.buf.end();
                let wait = if whole { 0 } else { late };
                if self.ref_buf.data.is_empty()
                    || lo < self.ref_buf.from
                    || hi + wait > self.ref_buf.end()
                {
                    continue;
                }
                let mut clip = m.buf.left(start, (start + n).min(until));
                clip.resize(n as usize, 0);
                m.job = Some((e.id, start));
                jobs.push(LagJob {
                    member: i,
                    reference: self.ref_buf.left(lo, hi),
                    clip,
                    at: search as usize,
                });
                break;
            }
        }
        jobs
    }

    /// A job's result (without a job out: for the newest stretch). A usable lag is taken;
    /// anything else leaves what the stretch had and looks for a later sound. When it
    /// replaces a `place_fixed` or provisional value some of the stretch was already
    /// written at, the write position steps there once (skips or repeats that many
    /// frames, spike A7: up to about 14 ms): the step in frames is returned, for the
    /// caller to log.
    pub fn set_lag(&mut self, i: usize, lag: Lag) -> Option<f64> {
        self.job_done(i, Some(lag))
    }

    /// A job that found no match.
    pub fn lag_failed(&mut self, i: usize) {
        self.job_done(i, None);
    }

    /// Places member `i`'s newest stretch by `frames` while it has no lag: the value a
    /// stamp rule gives a capture before anything is measured. Unlike `set_lag` the
    /// stretch keeps asking for a measurement, so the first sound it shares with the
    /// reference replaces the rule's value, and a caller that writes behind the
    /// captures (`GUARD_HOLD`) writes that sound at its measured place.
    pub fn place_fixed(&mut self, i: usize, frames: f64) {
        let emitted = self.emitted;
        if let Some(e) = self.members.get_mut(i).and_then(|m| m.epochs.back_mut())
            && e.lag.is_none()
        {
            e.lag = Some(frames);
            e.lag_at = emitted;
            e.fixed = true;
        }
    }

    fn job_done(&mut self, i: usize, lag: Option<Lag>) -> Option<f64> {
        let emitted = self.emitted;
        let provisional = self.provisional;
        let m = self.members.get_mut(i)?;
        let held = m.buf.from;
        let job = m.job.take();
        let e = match job {
            Some((id, _)) => m.epochs.iter_mut().find(|e| e.id == id),
            None => m.epochs.back_mut(),
        }?;
        // A rule's or the provisional value this stretch is written at until measured.
        let old = match e.lag {
            Some(old) if e.fixed => Some(old),
            None => m.provisional.or(provisional),
            Some(_) => None,
        };
        let trusted = |l: &Lag| old.is_none_or(|o| (l.frames - o).abs() <= LAG_TRUST_FRAMES);
        match lag {
            // A lag is a place inside the search; anything else (not finite, or further
            // off than a measurement can find, or than an unmeasured stretch's value can
            // be) is no match.
            Some(l)
                if l.usable() && l.frames.abs() <= SUM_LAG_SEARCH_FRAMES as f64 && trusted(&l) =>
            {
                // Some of this stretch was written at `old`: the timeline position of
                // its first frame held is behind what was handed out.
                let step = old.filter(|_| e.sounded).and_then(|old| {
                    let first = e.from.max(held).saturating_sub(old.round() as i64);
                    (first < emitted).then_some(l.frames - old)
                });
                e.sounded = false;
                e.lag = Some(l.frames);
                e.lag_at = emitted;
                e.fails = 0;
                e.fixed = false;
                // A recheck asked meanwhile, for sound after this clip: measured again
                // from there.
                let start = job.map_or(i64::MIN, |(_, start)| start);
                match e.again_from.take() {
                    Some(from) if from > start => {
                        e.want = true;
                        e.cal_from = e.cal_from.max(from);
                    }
                    _ => e.want = false,
                }
                step
            }
            _ => {
                let past = job.map_or(e.cal_from, |(_, start)| start);
                let wait = (SUM_CAL_FRAMES as i64 / 2) << e.fails.min(5);
                e.cal_from = e.cal_from.max(past + wait);
                e.fails += 1;
                None
            }
        }
    }

    /// Writes timeline frames `emitted..upto` into `out` (cleared first): the sum of every
    /// member stretch at its own measured lag (the provisional one while it has none),
    /// silence where none holds sound or none is placed. Never fewer frames than asked, except that one call hands out at most
    /// `SUM_MAX_GAP_FRAMES`: a caller that jumps further ahead gets the newest of them and
    /// the positions before count as taken. Positions taken are never taken again.
    pub fn take(&mut self, upto: i64, out: &mut Vec<i16>) {
        out.clear();
        if upto <= self.emitted {
            return;
        }
        if upto.saturating_sub(self.emitted) > SUM_MAX_GAP_FRAMES {
            self.emitted = upto - SUM_MAX_GAP_FRAMES;
        }
        let from = self.emitted;
        let n = (upto - from) as usize;
        out.resize(n * 2, 0);
        let level = |v: i16| (v as i32).abs() >= SUM_SOUND_LEVEL;
        for m in &mut self.members {
            for k in 0..m.epochs.len() {
                let e = &m.epochs[k];
                let Some(lag) = e
                    .lag
                    .or(m.provisional)
                    .or(self.provisional)
                    .map(|l| l.round() as i64)
                else {
                    continue;
                };
                let unmeasured = e.lag.is_none() || e.fixed;
                // Member positions of this stretch, as timeline positions.
                let until = m.epochs.get(k + 1).map_or(i64::MAX, |x| x.from);
                let a = e.from.max(m.buf.from).saturating_sub(lag).max(from);
                let b = until.min(m.buf.end()).saturating_sub(lag).min(upto);
                let mut sounded = false;
                for q in a..b {
                    let (l, r) = m.buf.frame(q + lag);
                    sounded |= level(l) || level(r);
                    let f = (q - from) as usize;
                    sum_into(&mut out[2 * f..2 * f + 2], &[l, r]);
                }
                m.epochs[k].sounded |= unmeasured && sounded;
            }
        }
        self.emitted = upto;
        let search = SUM_LAG_SEARCH_FRAMES as i64;
        for m in &mut self.members {
            let had = m.buf.from;
            m.buf.trim_before(self.emitted - search);
            let kept = m.buf.from;
            m.trimmed |= kept != had;
            while m.epochs.len() > 1 && m.epochs[1].from <= kept {
                m.epochs.pop_front();
            }
            let end = m.buf.end();
            if let Some(e) = m.epochs.back_mut()
                && e.lag.is_some()
                && !e.want
                && self.emitted - e.lag_at > SUM_RECHECK_FRAMES
            {
                e.want = true;
                e.cal_from = e.cal_from.max(end);
            }
        }
        self.ref_buf
            .trim_before(self.emitted - 2 * search - SUM_CAL_FRAMES as i64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sum_saturates_at_full_scale() {
        let mut dst = [1000i16, 30000, -30000, i16::MAX, i16::MIN, 7];
        sum_into(&mut dst, &[-500, 5000, -5000, 1, -1]);
        assert_eq!(dst, [500, i16::MAX, i16::MIN, i16::MAX, i16::MIN, 7]);
        let mut short = [1i16, 2];
        sum_into(&mut short, &[10, 20, 30]);
        assert_eq!(short, [11, 22]);
    }

    fn queued(ring: &mut MicRing, frames: usize, start: i16) {
        let data: Vec<i16> = (0..frames * 2)
            .map(|i| start.wrapping_add(i as i16))
            .collect();
        ring.queue(Some(&data), frames);
    }

    #[test]
    fn tee_matches_mix_into() {
        let mic: Vec<i16> = (0..4000).map(|i| (i % 300) as i16).collect();
        for (frames, mixlen) in [(100usize, 64usize), (2000, 64), (2000, 4000), (800, 400)] {
            let mut a = MicRing::new();
            let mut b = MicRing::new();
            a.queue(Some(&mic), frames.min(2000));
            b.queue(Some(&mic), frames.min(2000));
            let mut ma = vec![5i16; mixlen];
            let mut mb = ma.clone();
            let mut copy = vec![9i16; 3];
            a.mix_into(&mut ma);
            b.mix_into_tee(&mut mb, Some(&mut copy));
            assert_eq!(ma, mb);
            assert_eq!(copy.len(), mb.len());
            assert_eq!(a.count(), b.count());
            assert_eq!(a.is_primed(), b.is_primed());
            for i in 0..mixlen {
                assert_eq!(mb[i], 5i16.saturating_add(copy[i]));
            }
            let mut ma = vec![0i16; 64];
            let mut mb = ma.clone();
            a.mix_into(&mut ma);
            b.mix_into_tee(&mut mb, None);
            assert_eq!(ma, mb);
        }
    }

    #[test]
    fn tee_primed_underrun_zeroes_the_copy_tail() {
        let mic: Vec<i16> = (1..=4000).map(|i| (i % 300 + 1) as i16).collect();
        let mut r = MicRing::new();
        r.queue(Some(&mic), 2000);
        assert!(r.is_primed() || r.count() == 4000);
        let mut mix = vec![0i16; 6000];
        let mut copy = vec![9i16; 5];
        r.mix_into_tee(&mut mix, Some(&mut copy));
        assert_eq!(copy.len(), 6000);
        assert_eq!(&copy[..4000], &mic[..]);
        assert!(copy[4000..].iter().all(|&v| v == 0));
        assert!(!r.is_primed());
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn tee_unprimed_copy_is_zeros() {
        let mut r = MicRing::new();
        let mut mix = vec![1i16; 8];
        let mut copy = vec![7i16; 2];
        r.mix_into_tee(&mut mix, Some(&mut copy));
        assert_eq!(copy, vec![0i16; 8]);
        assert_eq!(mix, vec![1i16; 8]);
    }

    #[test]
    fn pace_all_levels_tracks() {
        let mut base = 0;
        let mut t = vec![
            TrackClock {
                written: 1000,
                synth: 0,
            },
            TrackClock {
                written: 0,
                synth: 0,
            },
            TrackClock {
                written: 9000,
                synth: 0,
            },
        ];
        // expected 4360 - written 1000 - jitter 960 = 2400
        let acts = pace_all(4360.5 / RATE as f64, &mut base, &mut t, 0);
        assert_eq!(acts[0], PaceAction::Write(2400));
        assert_eq!(acts[1], PaceAction::Write(3400));
        assert_eq!(acts[2], PaceAction::None);
        assert_eq!(base, 0);
    }

    #[test]
    fn pace_all_mix_index_one_and_none_levels_laggards() {
        let tc = |w| TrackClock {
            written: w,
            synth: 0,
        };
        // Mix at index 1: expected 4360 - 1000 - 960 = 2400 frames to write.
        let mut base = 0;
        let mut t = vec![tc(0), tc(1000), tc(5000)];
        let acts = pace_all(4360.5 / RATE as f64, &mut base, &mut t, 1);
        assert_eq!(acts[1], PaceAction::Write(2400));
        assert_eq!(acts[0], PaceAction::Write(3400));
        assert_eq!(acts[2], PaceAction::None);

        // No mix write due (deficit <= 0): the laggard still catches up to the mix.
        let mut t = vec![tc(300), tc(5000), tc(5000)];
        let acts = pace_all(0.1, &mut base, &mut t, 1);
        assert_eq!(acts[1], PaceAction::None);
        assert_eq!(acts[0], PaceAction::Write(4700));
        assert_eq!(acts[2], PaceAction::None);
    }

    #[test]
    fn pace_all_resync_carries_the_deficit() {
        let mut base = 0;
        let mut t = vec![TrackClock::default(), TrackClock::default()];
        // expected 480000 - 0 - 960 = 479040
        let acts = pace_all(10.0, &mut base, &mut t, 1);
        assert_eq!(acts, vec![PaceAction::Resync(479_040); 2]);
        assert_eq!(base, 0);
    }

    #[test]
    fn pace_all_resync_rebases() {
        let mut base = 0;
        let mut t = vec![TrackClock::default(), TrackClock::default()];
        let acts = pace_all(10.0, &mut base, &mut t, 0);
        assert!(acts.iter().all(|a| matches!(a, PaceAction::Resync(_))));
        t[0].written = 500;
        let acts = pace_all(20.0, &mut base, &mut t, 0);
        assert_eq!(acts.len(), 2);
        assert_eq!(base, 500);
    }

    #[test]
    fn constants() {
        assert_eq!(RATE, 48000);
        assert_eq!(CHANNELS, 2);
        assert_eq!(BLOCK_ALIGN, 4);
        assert_eq!(BYTES_PER_SEC, 192000);
        assert_eq!(MIC_PRIME_FRAMES, 1440);
        assert_eq!(MIC_MAX_FRAMES, 9600);
        assert_eq!(RING_SAMPLES, 48000);
        assert_eq!(JITTER_FRAMES, 960);
        assert_eq!(RESYNC_FRAMES, 96000);
        assert_eq!(MAX_FILL_FRAMES, 48000);
    }

    #[test]
    fn ring_overwrites_oldest_then_trims_to_cushion() {
        let mut ring = MicRing::new();
        // 24001 frames = 48002 samples into a 48000-sample ring: the first two are
        // overwritten, then the backlog (48000 > 19200) is trimmed to 2880.
        let data: Vec<i16> = (0..48002).map(|i| (i % 30000) as i16).collect();
        ring.queue(Some(&data), 24001);
        assert_eq!(ring.count(), 2880);
        let mut mix = vec![0i16; 2880];
        ring.mix_into(&mut mix);
        let tail: Vec<i16> = data[48002 - 2880..].to_vec();
        assert_eq!(mix, tail, "the newest 2880 samples survive, oldest first");
        assert_eq!(ring.count(), 0);
    }

    #[test]
    fn ring_trims_only_above_max() {
        let mut ring = MicRing::new();
        queued(&mut ring, MIC_MAX_FRAMES, 0); // exactly 19200 samples: kept
        assert_eq!(ring.count(), 19200);
        queued(&mut ring, 1, 0); // 19202 > 19200: trimmed to 2880
        assert_eq!(ring.count(), 2880);
    }

    #[test]
    fn ring_waits_for_prime() {
        let mut ring = MicRing::new();
        queued(&mut ring, 1000, 1); // 2000 samples, values 1..=2000
        let mut mix = [0i16; 2];
        ring.mix_into(&mut mix);
        assert_eq!(mix, [0, 0], "not primed: nothing mixed");
        assert_eq!(ring.count(), 2000);
        assert!(!ring.is_primed());
        queued(&mut ring, 440, 5000); // 2880 samples
        let mut mix = [10i16; 4];
        ring.mix_into(&mut mix);
        assert_eq!(mix, [11, 12, 13, 14], "ring head added onto the mix");
        assert!(ring.is_primed());
        assert_eq!(ring.count(), 2876);
    }

    #[test]
    fn ring_underrun_unprimes() {
        let mut ring = MicRing::new();
        let data = vec![1i16; 2880];
        ring.queue(Some(&data), 1440);
        let mut mix = vec![0i16; 6000];
        ring.mix_into(&mut mix);
        assert!(mix[..2880].iter().all(|&s| s == 1));
        assert!(mix[2880..].iter().all(|&s| s == 0));
        assert!(!ring.is_primed());
        assert_eq!(ring.count(), 0);
        // Below the cushion again: the next mix leaves the buffer alone.
        ring.queue(Some(&data[..200]), 100);
        let mut mix = vec![7i16; 10];
        ring.mix_into(&mut mix);
        assert!(mix.iter().all(|&s| s == 7));
        assert_eq!(ring.count(), 200);
    }

    #[test]
    fn ring_saturates() {
        let mut ring = MicRing::new();
        let mut data = vec![0i16; 2880];
        data[0] = 10000;
        data[1] = -10000;
        ring.queue(Some(&data), 1440);
        let mut mix = [30000i16, -30000];
        ring.mix_into(&mut mix);
        assert_eq!(mix, [32767, -32768]);
    }

    #[test]
    fn ring_stereo_interleave() {
        let mut ring = MicRing::new();
        let mut data = vec![0i16; 2880];
        data[..4].copy_from_slice(&[100, 200, 101, 201]); // L1 R1 L2 R2
        ring.queue(Some(&data), 1440);
        let mut mix = [0i16; 4];
        ring.mix_into(&mut mix);
        assert_eq!(mix[0], 100);
        assert_eq!(mix[2], 101);
        assert_eq!(mix[1], 200);
        assert_eq!(mix[3], 201);
    }

    #[test]
    fn ring_silent_and_short_packets_queue_zeros() {
        let mut ring = MicRing::new();
        ring.queue(None, 1440);
        assert_eq!(ring.count(), 2880);
        // A slice shorter than frames * 2 must not panic; the missing samples are silence.
        ring.queue(Some(&[5, 6]), 2);
        assert_eq!(ring.count(), 2884);
        let mut mix = vec![1i16; 2884];
        ring.mix_into(&mut mix);
        assert!(mix[..2880].iter().all(|&s| s == 1));
        assert_eq!(&mix[2880..], &[6, 7, 1, 1]);
    }

    #[test]
    fn pacing() {
        assert!(matches!(pace(0.0, 0, 0), PaceAction::None));
        assert!(matches!(pace(1.0, 0, 0), PaceAction::Write(47040)));
        assert!(matches!(pace(1.5, 0, 0), PaceAction::Write(48000))); // deficit 71040, capped
        assert!(matches!(pace(2.0, 0, 960), PaceAction::Write(48000))); // deficit exactly 96000
        assert!(matches!(pace(2.0, 0, 961), PaceAction::Resync(96001)));
        assert!(matches!(pace(2.0, 96000, 0), PaceAction::None)); // deficit -960
        assert!(matches!(pace(0.02, 0, 0), PaceAction::None)); // exactly the jitter allowance
        assert!(matches!(pace(0.0, 0, 961), PaceAction::Write(1)));
    }

    #[test]
    fn timestamps() {
        assert_eq!(ts_100ns(480), 100_000);
        assert_eq!(ts_100ns(48000), 10_000_000);
        assert_eq!(ts_100ns(1), 208); // truncated, as C# long division
        assert_eq!(ts_100ns(0), 0);
    }

    #[test]
    fn silence() {
        assert_eq!(silence_report(45000, 50000, true), Some(90));
        assert_eq!(silence_report(44000, 50000, true), None);
        assert_eq!(silence_report(50000, 50000, false), None);
        assert_eq!(silence_report(48000, 48000, true), None);
        assert_eq!(silence_report(0, 50000, true), None);
        assert_eq!(silence_report(48001, 48001, true), Some(100));
    }

    #[test]
    fn routes() {
        let r = choose_route(42, true, true, Some(false));
        assert_eq!(r.label, "app-only via the app's output device (pid 42)");
        assert_eq!(r.path, Some(Path::RoutedDevice));
        assert_eq!(r.flags, 0x88020000);

        let r = choose_route(42, true, true, None);
        assert_eq!(
            r.label,
            "app-only via process loopback (pid 42; no live session found yet)"
        );
        assert_eq!(
            r.path,
            Some(Path::ProcessLoopback {
                pid: 42,
                include: true
            })
        );
        assert_eq!(r.flags, 0x00020000);

        let r = choose_route(42, true, true, Some(true));
        assert_eq!(r.label, "app-only via process loopback (pid 42)");
        assert_eq!(
            r.path,
            Some(Path::ProcessLoopback {
                pid: 42,
                include: true
            })
        );
        assert_eq!(r.flags, 0x00020000);

        let r = choose_route(42, false, true, None);
        assert_eq!(r.label, "system mix excluding pid 42");
        assert_eq!(
            r.path,
            Some(Path::ProcessLoopback {
                pid: 42,
                include: false
            })
        );
        assert_eq!(r.flags, 0x00020000);

        for include_only in [false, true] {
            let r = choose_route(0, include_only, true, None);
            assert_eq!(r.label, "full system mix (default device)");
            assert_eq!(r.path, Some(Path::DefaultEndpoint));
            assert_eq!(r.flags, 0x88020000);
        }

        let r = choose_route(42, true, false, Some(false));
        assert_eq!(r.label, "microphone only");
        assert_eq!(r.path, None);

        assert_eq!(mic_flags(), 0x88000000);
    }

    #[test]
    fn device_errors() {
        assert_eq!(
            device_error_message(false, "GetBuffer", 0x88890004u32 as i32),
            "audio device error: GetBuffer 0x88890004; silence until the next segment"
        );
        assert_eq!(
            device_error_message(true, "GetNextPacketSize", 0x00000001),
            "microphone device error: GetNextPacketSize 0x00000001; silence until the next segment"
        );
    }

    #[test]
    fn formats() {
        assert_eq!(
            activation_params(1234, false),
            [1, 0, 0, 0, 0xD2, 4, 0, 0, 1, 0, 0, 0]
        );
        assert_eq!(
            activation_params(0x01020304, true),
            [1, 0, 0, 0, 4, 3, 2, 1, 0, 0, 0, 0]
        );
        assert_eq!(
            waveformatex(),
            [
                1, 0, 2, 0, 0x80, 0xBB, 0, 0, 0x00, 0xEE, 0x02, 0, 4, 0, 16, 0, 0, 0
            ]
        );
    }

    #[test]
    fn dump_lines() {
        assert_eq!(
            dump_line(
                Some("{0.0.0.00000000}.{abcdef123456}"),
                true,
                &[(4, Some("game".into())), (9, None)]
            ),
            "DEFAULT bcdef123456}: 4(game), 9(?)"
        );
        assert_eq!(dump_line(Some("short"), false, &[]), "        : ");
        assert_eq!(dump_line(None, false, &[(1, None)]), "        : 1(?)");
        assert_eq!(
            dump_line(Some("123456789012"), false, &[]),
            "        123456789012: "
        );
    }

    fn rows(list: &[(u32, u32, &str)]) -> Vec<(u32, u32, String)> {
        list.iter()
            .map(|(p, q, n)| (*p, *q, n.to_string()))
            .collect()
    }

    // P5: the guard per route. `k_keys` is `audio_route::kept_out_keys`'s list.

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    fn check(rows: &[(u32, u32, String)], k: &[String], route: &GuardRoute) -> GuardCheck {
        guard_route_check(Some(rows), k, route)
    }

    #[test]
    fn endpoint_any_k_process_hits() {
        let k = keys(&["discord", "spotify"]);
        let quiet = rows(&[(30, 1, "game"), (31, 30, "helper")]);
        assert_eq!(check(&quiet, &k, &GuardRoute::Endpoint), GuardCheck::Clear);
        let off_app = rows(&[(30, 1, "game"), (40, 1, "spotify")]);
        assert_eq!(check(&off_app, &k, &GuardRoute::Endpoint), GuardCheck::Hit);
        // A K app's child counts as the app, whatever its name.
        let child = rows(&[(30, 1, "game"), (41, 40, "renderer"), (40, 1, "spotify")]);
        assert_eq!(check(&child, &k, &GuardRoute::Endpoint), GuardCheck::Hit);
        // Discord is kept out even when the caller's list lacks it: the guard adds the
        // clients itself, so no list can let one into track 1.
        let discord = rows(&[(30, 1, "game"), (50, 1, "Vesktop")]);
        assert_eq!(check(&discord, &[], &GuardRoute::Endpoint), GuardCheck::Hit);
    }

    #[test]
    fn exclude_k_outside_tree_hits_inside_clear() {
        let k = keys(&["discord"]);
        let route = GuardRoute::Exclude { root: 10 };
        let inside = rows(&[(10, 1, "Discord"), (11, 10, "Discord"), (30, 1, "game")]);
        assert_eq!(check(&inside, &k, &route), GuardCheck::Clear);
        // The excluded client back under a new pid, and a second tree of it.
        let restarted = rows(&[(50, 1, "Discord"), (30, 1, "game")]);
        assert_eq!(check(&restarted, &k, &route), GuardCheck::Hit);
        let second = rows(&[(10, 1, "Discord"), (60, 1, "discord"), (30, 1, "game")]);
        assert_eq!(check(&second, &k, &route), GuardCheck::Hit);
        // An Off app excluded as the one tree; Discord is still checked.
        let k = keys(&["spotify"]);
        let route = GuardRoute::Exclude { root: 40 };
        let spotify = rows(&[(40, 1, "Spotify"), (41, 40, "Spotify"), (30, 1, "game")]);
        assert_eq!(check(&spotify, &k, &route), GuardCheck::Clear);
        let mut with_discord = spotify.clone();
        with_discord.push((70, 1, "DiscordCanary".into()));
        assert_eq!(check(&with_discord, &k, &route), GuardCheck::Hit);
    }

    // Task 15': the exclude route's segment from the default device whole.

    fn session(
        pid: u32,
        device: &str,
        default: &str,
        active: bool,
    ) -> crate::audio_route::SessionRow {
        crate::audio_route::SessionRow {
            pid,
            key: String::new(),
            active,
            system_sounds: false,
            multi_process: false,
            device: device.to_string(),
            on_default: crate::audio_devices::same_id(device, default),
        }
    }

    #[test]
    fn mix_route_for_kept_out_truth_table() {
        let d = |l: &[&str]| keys(l);
        let gaming = Some("{gaming}");
        use MixRoute::*;
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{chat}"])), gaming),
            DefaultEndpointWhole
        );
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{chat}", "{aux}"])), gaming),
            DefaultEndpointWhole
        );
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{gaming}"])), gaming),
            ExcludeTree
        );
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{GAMING}"])), gaming),
            ExcludeTree
        );
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{gaming}", "{chat}"])), gaming),
            ExcludeTree
        );
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{chat}", "{gaming}"])), gaming),
            ExcludeTree
        );
        assert_eq!(mix_route_for_kept_out(None, gaming), ExcludeTree);
        assert_eq!(mix_route_for_kept_out(Some(&[]), gaming), ExcludeTree);
        assert_eq!(
            mix_route_for_kept_out(Some(&d(&["{chat}"])), None),
            ExcludeTree
        );
    }

    #[test]
    fn kept_out_pids_take_the_tree_and_every_discord() {
        let r = rows(&[
            (40, 1, "Spotify"),
            (41, 40, "renderer"),
            (50, 1, "Vesktop"),
            (51, 50, "helper"),
            (30, 1, "game"),
        ]);
        let mut got = kept_out_pids(&r, &keys(&["spotify"]), 40).unwrap();
        got.sort_unstable();
        assert_eq!(got, vec![40, 41, 50, 51]);
        // The markers name no process: no whole-endpoint route can trust the device.
        assert_eq!(
            kept_out_pids(
                &r,
                &keys(&["spotify", crate::audio_route::UNLISTED_OFF]),
                40
            ),
            None
        );
        assert_eq!(
            kept_out_pids(&r, &keys(&[crate::apps::SYSTEM_SOUNDS_KEY]), 40),
            None
        );
    }

    #[test]
    fn kept_out_devices_fail_closed() {
        let g = "{gaming}";
        let watched = keys(&["{gaming}", "{chat}"]);
        let kept = [10, 11];
        let mixers = [90];
        // Discord's child plays on Chat; the game on Gaming; Sonar's mixer on the headset.
        let s = vec![
            session(11, "{chat}", g, true),
            session(10, "{CHAT}", g, false),
            session(30, g, g, true),
            session(90, "{headset}", g, false),
        ];
        assert_eq!(
            kept_out_devices(&s, &watched, &kept, &mixers, Some(g)),
            Some(keys(&["{chat}"]))
        );
        // An idle session on the default device counts.
        let mut idle = s.clone();
        idle.push(session(10, g, g, false));
        let devs = kept_out_devices(&idle, &watched, &kept, &mixers, Some(g)).unwrap();
        assert_eq!(
            mix_route_for_kept_out(Some(&devs), Some(g)),
            MixRoute::ExcludeTree
        );
        // A mixer on the default device may replay Chat there.
        let mut mixer = s.clone();
        mixer.push(session(90, g, g, false));
        assert_eq!(
            kept_out_devices(&mixer, &watched, &kept, &mixers, Some(g)),
            None
        );
        // The default device's list is not whole, or there is no default.
        assert_eq!(
            kept_out_devices(&s, &keys(&["{chat}"]), &kept, &mixers, Some(g)),
            None
        );
        assert_eq!(kept_out_devices(&s, &watched, &kept, &mixers, None), None);
        // No session at all: nothing says where it plays.
        assert_eq!(
            kept_out_devices(&s[2..], &watched, &kept, &mixers, Some(g)),
            Some(Vec::new())
        );
    }

    #[test]
    fn mixer_pids_take_sonar_and_its_children() {
        let r = rows(&[
            (80, 1, "SteelSeriesGGEZ"),
            (90, 80, "SteelSeriesSonar"),
            (30, 1, "game"),
        ]);
        let mut got = mixer_pids(&r);
        got.sort_unstable();
        assert_eq!(got, vec![80, 90]);
    }

    #[test]
    fn unheard_devices_name_what_track_one_leaves_out() {
        let g = "{gaming}";
        let s = vec![
            session(11, "{chat}", g, true),
            session(30, g, g, true),
            session(31, "{media}", g, true),
            session(32, "{aux}", g, false),
            session(33, "{wave}", g, true),
            session(34, "{MEDIA}", g, true),
            session(90, "{headset}", g, true),
        ];
        // Discord (11) and the mixer (90) are skipped, idle Aux is not playing, Wave is
        // ticked, Media once.
        assert_eq!(
            unheard_devices(&s, g, &keys(&["{WAVE}"]), &[11, 90]),
            keys(&["{media}"])
        );
    }

    #[test]
    fn default_whole_guard_watches_the_device() {
        let k = keys(&["discord"]);
        let r = rows(&[
            (10, 1, "Discord"),
            (11, 10, "Discord"),
            (30, 1, "game"),
            (90, 1, "SteelSeriesSonar"),
        ]);
        let whole = |on: Option<&'static [u32]>| GuardRoute::DefaultWhole {
            root: 10,
            on_device: on,
        };
        assert_eq!(check(&r, &k, &whole(Some(&[30]))), GuardCheck::Clear);
        assert_eq!(check(&r, &k, &whole(Some(&[]))), GuardCheck::Clear);
        // Discord moved its output to the default device (its child's session).
        assert_eq!(check(&r, &k, &whole(Some(&[30, 11]))), GuardCheck::Hit);
        // The mixer started rendering on the captured device.
        assert_eq!(check(&r, &k, &whole(Some(&[90]))), GuardCheck::Hit);
        // The device's list cannot be trusted, or the process list cannot be read.
        assert_eq!(check(&r, &k, &whole(None)), GuardCheck::Blind);
        assert_eq!(
            guard_route_check(None, &k, &whole(Some(&[30]))),
            GuardCheck::Blind
        );
        // As on the exclude route: a second Discord tree is a hit wherever it plays.
        let mut second = r.clone();
        second.push((60, 1, "DiscordPTB".into()));
        assert_eq!(check(&second, &k, &whole(Some(&[30]))), GuardCheck::Hit);
        // An Off app excluded as the one tree: its own session on the device hits.
        let k = keys(&["spotify"]);
        let r = rows(&[(40, 1, "Spotify"), (41, 40, "renderer"), (30, 1, "game")]);
        let spotify = |on: Option<&'static [u32]>| GuardRoute::DefaultWhole {
            root: 40,
            on_device: on,
        };
        assert_eq!(check(&r, &k, &spotify(Some(&[30]))), GuardCheck::Clear);
        assert_eq!(check(&r, &k, &spotify(Some(&[41]))), GuardCheck::Hit);
        // Pid 0 (a system session) is nobody's.
        assert_eq!(check(&r, &k, &spotify(Some(&[0]))), GuardCheck::Clear);
    }

    #[test]
    fn exclude_discord_under_a_root_of_another_key_is_a_hit() {
        // Discord's updater (70) exited and Spotify reused its pid: the parent link of
        // Discord (60) points into Spotify's tree, but the OS exclude of 40 does not
        // keep Discord out.
        let k = keys(&["spotify"]);
        let r = rows(&[
            (40, 1, "Spotify"),
            (70, 40, "Spotify"),
            (60, 70, "Discord"),
            (30, 1, "game"),
        ]);
        assert_eq!(
            check(&r, &k, &GuardRoute::Exclude { root: 40 }),
            GuardCheck::Hit
        );
        assert_eq!(
            check(
                &r,
                &k,
                &GuardRoute::FailClosed {
                    root: 40,
                    held_roots: &[]
                }
            ),
            GuardCheck::Hit
        );
        // A Discord child of Discord's own excluded root is kept out.
        let k = keys(&["discord"]);
        let own = rows(&[(10, 1, "Discord"), (11, 10, "Discord"), (30, 1, "game")]);
        assert_eq!(
            check(&own, &k, &GuardRoute::Exclude { root: 10 }),
            GuardCheck::Clear
        );
        // Another Discord client under Discord's root is not.
        let other = rows(&[(10, 1, "Discord"), (12, 10, "Vesktop"), (30, 1, "game")]);
        assert_eq!(
            check(&other, &k, &GuardRoute::Exclude { root: 10 }),
            GuardCheck::Hit
        );
    }

    #[test]
    fn sum_k_inside_member_tree_hits_outside_clear() {
        let k = keys(&["discord", "vesktop", "spotify"]);
        let members = [30u32, 80];
        let route = GuardRoute::Sum { members: &members };
        // Discord, Vesktop and Spotify run outside every member tree: not summed.
        let base = rows(&[
            (10, 1, "Discord"),
            (20, 1, "Vesktop"),
            (40, 1, "spotify"),
            (30, 1, "game"),
            (31, 30, "game"),
            (80, 1, "browser"),
        ]);
        assert_eq!(check(&base, &k, &route), GuardCheck::Clear);
        // A K process a member starts is summed with it.
        let mut launched = base.clone();
        launched.push((90, 80, "Discord".into()));
        assert_eq!(check(&launched, &k, &route), GuardCheck::Hit);
        let mut deep = base.clone();
        deep.push((91, 31, "Spotify".into()));
        assert_eq!(check(&deep, &k, &route), GuardCheck::Hit);
        // A K process under a member's pid (reused, or the member itself turned Off).
        let mut off = base.clone();
        off.retain(|r| r.0 != 80);
        off.push((80, 1, "spotify".into()));
        assert_eq!(check(&off, &k, &route), GuardCheck::Hit);
        // A member's own new child is no hit.
        let mut child = base.clone();
        child.push((32, 30, "crashreporter".into()));
        assert_eq!(check(&child, &k, &route), GuardCheck::Clear);
    }

    #[test]
    fn app_only_k_child_hits() {
        let k = keys(&["discord", "spotify"]);
        let route = GuardRoute::AppOnly { pid: 30 };
        let base = rows(&[(30, 1, "game"), (31, 30, "game"), (10, 1, "Discord")]);
        assert_eq!(check(&base, &k, &route), GuardCheck::Clear);
        let mut child = base.clone();
        child.push((32, 31, "Discord".into()));
        assert_eq!(check(&child, &k, &route), GuardCheck::Hit);
        let mut off = base.clone();
        off.push((33, 30, "Spotify".into()));
        assert_eq!(check(&off, &k, &route), GuardCheck::Hit);
    }

    #[test]
    fn blind_on_every_route() {
        let k = keys(&["discord"]);
        let held = [20u32];
        let members = [30u32];
        for route in [
            GuardRoute::Endpoint,
            GuardRoute::Exclude { root: 10 },
            GuardRoute::Sum { members: &members },
            GuardRoute::FailClosed {
                root: 10,
                held_roots: &held,
            },
            GuardRoute::FailClosed {
                root: 0,
                held_roots: &[],
            },
            GuardRoute::AppOnly { pid: 30 },
        ] {
            assert_eq!(
                guard_route_check(None, &k, &route),
                GuardCheck::Blind,
                "{route:?}"
            );
            assert_eq!(
                guard_route_check(None, &[], &route),
                GuardCheck::Blind,
                "{route:?}"
            );
        }
    }

    #[test]
    fn second_discord_client_already_running_is_a_hit() {
        // The rows of the baseline exemption test: Discord (10) is the excluded tree and
        // Vesktop (20) already ran when the route was picked. With no exemption, Vesktop
        // is heard on this route, so it is a hit (the planner holds it instead).
        let at_start = rows(&[
            (10, 1, "Discord"),
            (11, 10, "Discord"),
            (12, 11, "voice"),
            (20, 1, "vesktop"),
            (21, 20, "vesktop"),
            (30, 1, "game"),
        ]);
        let k = keys(&["discord", "discordcanary", "discordptb", "vesktop"]);
        assert_eq!(
            check(&at_start, &k, &GuardRoute::Exclude { root: 10 }),
            GuardCheck::Hit
        );
        // The fail-closed route the planner picks for the same rows holds instead.
        let held = [20u32];
        let route = GuardRoute::FailClosed {
            root: 10,
            held_roots: &held,
        };
        assert_eq!(check(&at_start, &k, &route), GuardCheck::Held);
    }

    #[test]
    fn fail_closed_holds_while_other_k_runs() {
        let k = keys(&["discord", "vesktop", "spotify"]);
        let held = [20u32, 40];
        let route = GuardRoute::FailClosed {
            root: 10,
            held_roots: &held,
        };
        let r = rows(&[
            (10, 1, "Discord"),
            (20, 1, "Vesktop"),
            (21, 20, "Vesktop"),
            (40, 1, "spotify"),
            (30, 1, "game"),
        ]);
        assert_eq!(check(&r, &k, &route), GuardCheck::Held);
        // Held whatever the held app's audio does: it is running, that is enough. A
        // child it starts later is still held, not a new tree to re-plan for.
        let mut child = r.clone();
        child.push((22, 21, "Vesktop".into()));
        assert_eq!(check(&child, &k, &route), GuardCheck::Held);
        // One held tree gone: still held for the other.
        let one = rows(&[(10, 1, "Discord"), (40, 1, "spotify"), (30, 1, "game")]);
        assert_eq!(check(&one, &k, &route), GuardCheck::Held);
        // Both gone: the exclude route alone keeps K out.
        let none = rows(&[(10, 1, "Discord"), (30, 1, "game")]);
        assert_eq!(check(&none, &k, &route), GuardCheck::Clear);
    }

    #[test]
    fn fail_closed_new_k_tree_is_a_hit() {
        let k = keys(&["discord", "vesktop", "spotify"]);
        let held = [20u32];
        let route = GuardRoute::FailClosed {
            root: 10,
            held_roots: &held,
        };
        let mut r = rows(&[(10, 1, "Discord"), (20, 1, "Vesktop"), (30, 1, "game")]);
        r.push((40, 1, "Spotify".into()));
        assert_eq!(check(&r, &k, &route), GuardCheck::Hit);
        // The excluded client back under a new pid, with the held one still there.
        let restarted = rows(&[(50, 1, "Discord"), (20, 1, "Vesktop"), (30, 1, "game")]);
        assert_eq!(check(&restarted, &k, &route), GuardCheck::Hit);
    }

    #[test]
    fn fail_closed_root_zero_always_held() {
        let route = GuardRoute::FailClosed {
            root: 0,
            held_roots: &[],
        };
        let quiet = rows(&[(30, 1, "game")]);
        assert_eq!(check(&quiet, &[], &route), GuardCheck::Held);
        let k = keys(&["discord", crate::apps::SYSTEM_SOUNDS_KEY]);
        let busy = rows(&[(10, 1, "Discord"), (30, 1, "game")]);
        assert_eq!(check(&busy, &k, &route), GuardCheck::Held);
        assert_eq!(check(&[], &k, &route), GuardCheck::Held);
    }

    #[test]
    fn off_toggle_is_a_hit_at_next_check() {
        // The route was picked with Spotify on Mix; the user turns it Off. The next check
        // reads the new keys, so it is a hit with the same rows.
        let r = rows(&[(10, 1, "Discord"), (40, 1, "Spotify"), (30, 1, "game")]);
        let route = GuardRoute::Exclude { root: 10 };
        let before = keys(&["discord", "vesktop"]);
        assert_eq!(check(&r, &before, &route), GuardCheck::Clear);
        let after = keys(&["discord", "spotify", "vesktop"]);
        assert_eq!(check(&r, &after, &route), GuardCheck::Hit);
        // Windows sounds turned Off mid-segment: no tree, but the mix hears them.
        let sounds = keys(&["discord", crate::apps::SYSTEM_SOUNDS_KEY]);
        assert_eq!(check(&r, &sounds, &route), GuardCheck::Hit);
        let no_discord = rows(&[(40, 1, "Spotify"), (30, 1, "game")]);
        assert_eq!(
            check(&no_discord, &sounds, &GuardRoute::Endpoint),
            GuardCheck::Hit
        );
        // A sum or an app-only include never takes Windows sounds in.
        let members = [30u32];
        assert_eq!(
            check(&r, &sounds, &GuardRoute::Sum { members: &members }),
            GuardCheck::Clear
        );
        assert_eq!(
            check(&r, &sounds, &GuardRoute::AppOnly { pid: 30 }),
            GuardCheck::Clear
        );
    }

    #[test]
    fn unlisted_off_holds_instead_of_spinning() {
        // `UNLISTED_OFF`: the default is Off, and the keys do not say which apps have an
        // entry that is not. Any process the route hears may be Off, so the system part
        // is held (never rotated for: every new segment would be the same).
        let k = keys(&["discord", crate::audio_route::UNLISTED_OFF]);
        let r = rows(&[(10, 1, "Discord"), (30, 1, "game"), (31, 30, "game")]);
        assert_eq!(
            check(&r, &k, &GuardRoute::Exclude { root: 10 }),
            GuardCheck::Held
        );
        let route = GuardRoute::FailClosed {
            root: 10,
            held_roots: &[],
        };
        assert_eq!(check(&r, &k, &route), GuardCheck::Held);
        let no_discord = rows(&[(30, 1, "game")]);
        assert_eq!(
            check(&no_discord, &k, &GuardRoute::Endpoint),
            GuardCheck::Held
        );
        // An include hears only its trees: the app's own processes are not held, a
        // process of another name in them is.
        let members = [30u32];
        let sum = GuardRoute::Sum { members: &members };
        assert_eq!(check(&r, &k, &sum), GuardCheck::Clear);
        assert_eq!(
            check(&r, &k, &GuardRoute::AppOnly { pid: 30 }),
            GuardCheck::Clear
        );
        let mut other = r.clone();
        other.push((32, 31, "launcher".into()));
        assert_eq!(check(&other, &k, &sum), GuardCheck::Held);
        assert_eq!(
            check(&other, &k, &GuardRoute::AppOnly { pid: 30 }),
            GuardCheck::Held
        );
        // A known K process is still a hit first.
        other.push((33, 30, "Discord".into()));
        assert_eq!(check(&other, &k, &sum), GuardCheck::Hit);
    }

    #[test]
    fn guard_matches_keys_case_insensitively() {
        let route = GuardRoute::Endpoint;
        // Key `discordptb` against a row `DiscordPTB`; a key spelled as a config name.
        let r = rows(&[(10, 1, "DiscordPTB"), (30, 1, "game")]);
        assert_eq!(check(&r, &keys(&["discordptb"]), &route), GuardCheck::Hit);
        let s = rows(&[(40, 1, "spotify"), (30, 1, "game")]);
        assert_eq!(check(&s, &keys(&["Spotify.exe"]), &route), GuardCheck::Hit);
        assert_eq!(check(&s, &keys(&[" SPOTIFY "]), &route), GuardCheck::Hit);
        let t = rows(&[(40, 1, "SPOTIFY"), (30, 1, "game")]);
        assert_eq!(check(&t, &keys(&["spotify"]), &route), GuardCheck::Hit);
        assert!(side_track_hit(&t, &keys(&["Spotify.EXE"]), &[40]));
        // DejaVu is never kept out by the guard, however the list names it.
        let me = rows(&[(5, 1, "DejaVu"), (30, 1, "game")]);
        assert_eq!(
            check(&me, &keys(&["DejaVu.exe"]), &route),
            GuardCheck::Clear
        );
    }

    #[test]
    fn side_track_hit_on_k_child() {
        let k = keys(&["discord", "spotify"]);
        // An Own launcher (30) with a game child; Discord outside.
        let base = rows(&[(30, 1, "launcher"), (31, 30, "game"), (10, 1, "Discord")]);
        assert!(!side_track_hit(&base, &k, &[30]));
        assert!(!side_track_hit(&base, &k, &[31]));
        let mut child = base.clone();
        child.push((32, 30, "Discord".into()));
        assert!(side_track_hit(&child, &k, &[30]));
        assert!(
            !side_track_hit(&child, &k, &[31]),
            "the game's own tree holds none"
        );
        assert!(side_track_hit(&child, &k, &[31, 30]), "any root");
        let mut off = base.clone();
        off.push((33, 31, "Spotify".into()));
        assert!(side_track_hit(&off, &k, &[31]));
        // Discord is a hit for every other track even when the list lacks it.
        assert!(side_track_hit(&child, &[], &[30]));
        // The Discord track's own client is not a hit for it; another K app in its tree
        // is, and so is an Own app turned Off (its key now in the list).
        assert!(!side_track_hit(&base, &k, &[10]));
        let mut in_discord = base.clone();
        in_discord.push((11, 10, "Discord".into()));
        assert!(!side_track_hit(&in_discord, &k, &[10]));
        in_discord.push((12, 11, "Spotify".into()));
        assert!(side_track_hit(&in_discord, &k, &[10]));
        assert!(side_track_hit(&base, &keys(&["launcher"]), &[30]));
        // A Discord track split around that Off app (roots 11's other children and 13):
        // the client's own processes are no hit for it.
        let mut split = in_discord.clone();
        split.push((13, 10, "Discord".into()));
        assert!(!side_track_hit(&split, &k, &[13]));
        assert!(side_track_hit(&split, &k, &[11]), "11 still holds Spotify");
        // `UNLISTED_OFF`: a process of another name in the tree may be Off.
        let unlisted = keys(&["discord", crate::audio_route::UNLISTED_OFF]);
        assert!(!side_track_hit(&base, &unlisted, &[31]));
        assert!(side_track_hit(&base, &unlisted, &[30]));
        assert!(!side_track_hit(&split, &unlisted, &[13]));
        // No roots, or roots that have exited: nothing captured, nothing to mute.
        assert!(!side_track_hit(&child, &k, &[]));
        assert!(!side_track_hit(&child, &k, &[99]));
    }

    /// D-P4 (S7): only if include follows orphans. Rows carry no start time, so the rule
    /// needs a new input when it is switched on.
    #[test]
    #[ignore = "D-P4"]
    fn orphan_k_in_sum_is_a_hit() {
        let k = keys(&["discord"]);
        let members = [30u32];
        // Discord whose parent (its updater, pid 5) has exited.
        let r = rows(&[(30, 1, "game"), (10, 5, "Discord")]);
        assert_eq!(
            check(&r, &k, &GuardRoute::Sum { members: &members }),
            GuardCheck::Hit
        );
    }

    /// A 1500 to 3000 Hz sweep, the kind of stretch a calibration can place.
    fn sweep(frames: usize, amp: f64) -> Vec<i16> {
        (0..frames)
            .map(|i| {
                let t = i as f64 / RATE as f64;
                let len = frames as f64 / RATE as f64;
                let phase = std::f64::consts::TAU * (1500.0 * t + 750.0 * t * t / len);
                (phase.sin() * amp) as i16
            })
            .collect()
    }

    /// Cheap repeatable noise in +-`amp`.
    fn noise(frames: usize, amp: i16, mut seed: u32) -> Vec<i16> {
        (0..frames)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((seed >> 16) as i16) % (amp + 1)
            })
            .collect()
    }

    #[test]
    fn measure_lag_reads_a_known_offset_within_a_frame() {
        let clip = sweep(4800, 36.0);
        for true_lag in [0i64, 240, 960, 1344, -300] {
            // The reference holds the sound at 5000; the clip's stamps say 5000 + lag.
            let mut reference = noise(12_000, 2, 7);
            for (i, v) in clip.iter().enumerate() {
                reference[5000 + i] += *v;
            }
            let at = (5000 + true_lag) as usize;
            let lag = measure_lag(&reference, &clip, at, 2400).unwrap();
            assert!(
                (lag.frames - true_lag as f64).abs() < 1.0,
                "{lag:?} vs {true_lag}"
            );
            assert!(lag.score > 0.9, "{lag:?}");
        }
    }

    #[test]
    fn measure_lag_refines_below_one_frame() {
        // One sweep built at twice the rate: the clip takes the even samples, the
        // reference the odd ones, which sit half a frame later.
        let fine: Vec<i16> = (0..9600)
            .map(|i| {
                let t = i as f64 / (2.0 * RATE as f64);
                let phase = std::f64::consts::TAU * (300.0 * t + 2000.0 * t * t);
                (phase.sin() * 3000.0) as i16
            })
            .collect();
        let clip: Vec<i16> = fine.iter().step_by(2).copied().collect();
        let mut reference = vec![0i16; 8000];
        for (i, v) in fine.iter().skip(1).step_by(2).enumerate() {
            reference[1000 + i] = *v;
        }
        // The reference has the sound at 1000 - 0.5 frames; the clip's stamps say 1100.
        let lag = measure_lag(&reference, &clip, 1100, 400).unwrap();
        assert!((lag.frames - 100.5).abs() < 0.2, "{lag:?}");
    }

    #[test]
    fn measure_lag_finds_a_member_under_other_sound() {
        // The endpoint hears a second, louder app too.
        let clip = sweep(4800, 36.0);
        let mut reference: Vec<i16> = (0..12_000)
            .map(|i| {
                ((std::f64::consts::TAU * 1000.0 * i as f64 / RATE as f64).sin() * 60.0) as i16
            })
            .collect();
        for (i, v) in clip.iter().enumerate() {
            reference[4000 + i] += *v;
        }
        let lag = measure_lag(&reference, &clip, 4000 + 1300, 2400).unwrap();
        assert!((lag.frames - 1300.0).abs() < 1.0, "{lag:?}");
        // A lower score than alone, still the best place by far. Too low to use: the
        // member is measured again when it stands out.
        assert!(lag.score > 0.3 && lag.score < 0.9, "{lag:?}");
    }

    #[test]
    fn measure_lag_refuses_silence_edges_and_misfits() {
        let clip = sweep(2000, 36.0);
        let mut reference = vec![0i16; 10_000];
        assert_eq!(measure_lag(&reference, &clip, 4000, 1000), None);
        assert_eq!(measure_lag(&reference, &[0; 2000], 4000, 1000), None);
        assert_eq!(measure_lag(&reference, &[], 4000, 1000), None);
        // A clip longer than the reference.
        assert_eq!(measure_lag(&clip, &reference, 0, 10), None);
        // The sound lies 3000 frames early, past a 2500 frame search. Only its tail is
        // inside: whatever the search returns scores far too low to use.
        for (i, v) in clip.iter().enumerate() {
            reference[1000 + i] = *v;
        }
        let outside = measure_lag(&reference, &clip, 4000, 2500);
        assert!(outside.is_none_or(|l| !l.usable()), "{outside:?}");
        // A best place on the very edge of the search proves nothing.
        assert_eq!(measure_lag(&reference, &clip, 1000 + 500, 500), None);
        let lag = measure_lag(&reference, &clip, 4000, 3500).unwrap();
        assert!((lag.frames - 3000.0).abs() < 1.0, "{lag:?}");
        assert!(lag.usable(), "{lag:?}");
        // A search that runs off either end of the reference is cut, not a panic.
        let cut = measure_lag(&reference, &clip, 1200, usize::MAX).unwrap();
        assert!((cut.frames - 200.0).abs() < 1.0, "{cut:?}");
    }

    #[test]
    fn measure_lag_scores_an_absent_sound_low() {
        let clip = sweep(4800, 36.0);
        let reference = noise(12_000, 2, 3);
        let lag = measure_lag(&reference, &clip, 5000, 2400);
        assert!(lag.is_none_or(|l| !l.usable()), "{lag:?}");
    }

    #[test]
    fn stamp_step_reads_a_move_and_asks_for_a_recheck() {
        // 480 frames at 10.000 s end at 10.010 s.
        assert!(stamp_step(10.0, 480, 10.010).abs() < 1e-6);
        let late = stamp_step(10.0, 480, 10.025);
        assert!((late - 720.0).abs() < 1e-6, "{late}");
        assert!(lag_needs_recheck(late));
        assert!(lag_needs_recheck(-late));
        assert!(!lag_needs_recheck(stamp_step(10.0, 480, 10.0104)));
        assert!(!lag_needs_recheck(stamp_step(10.0, 480, f64::NAN)));
    }

    // P7: the calibrated sum (spike S1 second pass, D-P2 conditions).

    /// A mono noise-like signal (an LCG), stereo out, `n` frames, silent where `quiet`.
    fn sum_noise(seed: u32, n: usize, quiet: impl Fn(usize) -> bool) -> Vec<i16> {
        let mut x = seed;
        let mut out = Vec::with_capacity(n * 2);
        for f in 0..n {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = if quiet(f) { 0 } else { ((x >> 16) as i16) / 8 };
            out.push(v);
            out.push(v);
        }
        out
    }

    type Push<'a> = dyn FnMut(f64, u32, u32, Option<&[i16]>) + 'a;

    /// Feeds `signal` (stereo, timeline frame 0 at position `at0`) as packets of
    /// `packet` frames whose stamps say `at0 + lag` (in frames), with `jitter` added to
    /// every other stamp.
    fn feed(push: &mut Push, signal: &[i16], at0: i64, lag: f64, packet: usize, jitter: f64) {
        let frames = signal.len() / 2;
        let mut f = 0;
        let mut k = 0;
        while f < frames {
            let n = packet.min(frames - f);
            let j = if k % 2 == 1 { jitter } else { 0.0 };
            push(
                (at0 + f as i64) as f64 + lag + j,
                n as u32,
                0,
                Some(&signal[2 * f..2 * (f + n)]),
            );
            f += n;
            k += 1;
        }
    }

    #[test]
    fn stretch_clock_places_by_count_through_jitter() {
        let mut c = StretchClock::default();
        let p = c.place(1000.0, 480, 0).unwrap();
        assert_eq!((p.pos, p.new_stretch, p.recheck), (1000, true, true));
        // 0.7 ms of jitter: placed by count, no new stretch, no recheck.
        let p = c.place(1480.0 + 33.6, 480, 0).unwrap();
        assert_eq!((p.pos, p.new_stretch, p.recheck), (1480, false, false));
        // No stamp: follows on.
        let p = c.place(f64::NAN, 480, 0).unwrap();
        assert_eq!(p.pos, 1960);
        // A step of 1.5 ms: still by count, but the lag is measured again.
        let p = c.place(2440.0 + 72.0, 480, 0).unwrap();
        assert_eq!((p.pos, p.new_stretch, p.recheck), (2440, false, true));
        // A step of 2 ms or more starts a new stretch at its own stamp.
        let p = c.place(2920.0 + 200.0, 480, 0).unwrap();
        assert_eq!((p.pos, p.new_stretch, p.recheck), (3120, true, true));
        // A discontinuity too, even with a stamp on the count.
        let p = c.place(3600.0, 480, DATA_DISCONTINUITY).unwrap();
        assert!(p.new_stretch && p.recheck);
        // Nothing places a first packet without a stamp.
        assert!(StretchClock::default().place(f64::NAN, 480, 0).is_none());
    }

    #[test]
    fn stretch_clock_asks_once_for_a_stamp_that_stays_moved() {
        let mut c = StretchClock::default();
        c.place(0.0, 480, 0).unwrap();
        // The stamps move 1.5 ms against the count and stay there: one recheck.
        let p = c.place(480.0 + 72.0, 480, 0).unwrap();
        assert_eq!((p.pos, p.new_stretch, p.recheck), (480, false, true));
        for k in 2..40 {
            let p = c.place((480 * k) as f64 + 72.0, 480, 0).unwrap();
            assert_eq!(
                (p.pos, p.new_stretch, p.recheck),
                (480 * k, false, false),
                "{k}"
            );
        }
        // A move of 1 ms from there asks again, back to the count included.
        let p = c.place(480.0 * 40.0, 480, 0).unwrap();
        assert_eq!((p.pos, p.new_stretch, p.recheck), (480 * 40, false, true));
        let p = c.place(480.0 * 41.0 + 20.0, 480, 0).unwrap();
        assert!(!p.recheck);
        // A new stretch measures its moves from its own first stamp.
        let p = c.place(480.0 * 42.0 + 500.0, 480, 0).unwrap();
        assert!(p.new_stretch && p.recheck);
        let p = c.place(480.0 * 43.0 + 500.0 + 72.0, 480, 0).unwrap();
        assert_eq!((p.new_stretch, p.recheck), (false, true));
    }

    #[test]
    fn sum_assembler_measures_a_member_whose_stamps_sit_off_its_count() {
        // Gated: a process-loopback member whose stamps moved 1 to 2 ms against its count
        // asked for a recheck on every packet, so every measurement started at the newest
        // packet and none ever held a whole clip: the member was never written.
        let n = RATE as usize * 2;
        let a = sum_noise(5, n, |f| f < 24_000);
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        for (k, f) in (0..n).step_by(480).enumerate() {
            let off = if k == 0 { 0.0 } else { 72.0 };
            s.push_member(
                0,
                f as f64 + 1449.6 + off,
                480,
                0,
                Some(&a[2 * f..2 * (f + 480)]),
            );
        }
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1, "the onset at 0.5 s is measured");
        let lag = jobs[0].run().expect("a lag on the onset");
        assert!(lag.usable(), "{lag:?}");
        assert!((lag.frames - 1449.6).abs() < 1.0, "{lag:?}");
    }

    #[test]
    fn sum_assembler_measures_a_last_moment_sound_once_the_captures_stopped() {
        // The reference ends 200 ms after a member's sound starts (just past the clip and
        // the search), and the member holds only 40 ms of it: while the captures run, the
        // rest may still arrive, so no measurement yet; once they stopped, it is measured
        // on what it holds.
        let n = RATE as usize * 2;
        let a = sum_noise(9, n, |f| f < 40_000);
        let mut s = SumAssembler::new(1);
        let cut = 40_000 + 9_600;
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &a[..2 * cut],
            0,
            0.0,
            480,
            0.0,
        );
        let held = 40_000 + 1_920;
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a[..2 * held],
            0,
            0.0,
            480,
            0.0,
        );
        assert!(s.calibration_jobs().is_empty(), "the rest may still arrive");
        let jobs = s.final_calibration_jobs();
        assert_eq!(jobs.len(), 1, "measured on what it holds");
        let lag = jobs[0].run().expect("a lag on the onset");
        s.set_lag(0, lag);
        assert!(s.lags()[0].is_some_and(|l| l.abs() < 1.0), "{:?}", s.lags());
    }

    #[test]
    fn sum_assembler_keeps_an_unmeasured_onset_through_a_reference_gap() {
        // The member hands over its onset; the reference's next packet starts a new
        // stretch (it was idle and the pacing filled it) before the clip can be
        // measured. The onset is still measured, and the recheck follows it.
        let n = RATE as usize * 2;
        let a = sum_noise(11, n, |f| !(24_000..27_000).contains(&f));
        let mut s = SumAssembler::new(1);
        let gap = 28_000;
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &a[..2 * gap],
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a[..2 * (gap + 480)],
            0,
            432.0,
            480,
            0.0,
        );
        assert!(
            s.calibration_jobs().is_empty(),
            "the reference does not cover it yet"
        );
        s.push_reference(
            gap as f64,
            480,
            DATA_DISCONTINUITY,
            Some(&a[2 * gap..2 * (gap + 480)]),
        );
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &a[2 * (gap + 480)..],
            gap as i64 + 480,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a[2 * (gap + 480)..],
            gap as i64 + 480,
            432.0,
            480,
            0.0,
        );
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1, "the onset held before the gap is measured");
        let lag = jobs[0].run().expect("a lag on the onset");
        s.set_lag(0, lag);
        assert!((s.lags()[0].unwrap() - 432.0).abs() < 0.5, "{:?}", s.lags());
        assert!(s.wants_lag(0), "the recheck follows the first measurement");
    }

    #[test]
    fn sum_assembler_calibrates_members_onto_the_reference() {
        let n = RATE as usize * 3;
        // Two members, each starting its sound at its own time (an onset to calibrate on).
        let a = sum_noise(1, n, |f| f < 9_600);
        let b = sum_noise(2, n, |f| f < 30_000);
        let mut reference = a.clone();
        sum_into(&mut reference, &b);
        let mut s = SumAssembler::new(2);
        // The endpoint reference stamps with 0.7 ms of jitter; the members run 30.2 and
        // 22.6 ms late with stamps that follow their count.
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &reference,
            0,
            0.0,
            480,
            33.6,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            1449.6,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(1, at, fr, fl, d),
            &b,
            0,
            1084.8,
            480,
            0.0,
        );
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 2, "one job per member");
        for job in jobs {
            let lag = job.run().expect("a lag on the onset");
            assert!(lag.usable(), "{lag:?}");
            s.set_lag(job.member, lag);
        }
        let lags = s.lags();
        assert!((lags[0].unwrap() - 1449.6).abs() < 0.5, "{lags:?}");
        assert!((lags[1].unwrap() - 1084.8).abs() < 0.5, "{lags:?}");
        let mut out = Vec::new();
        s.take(n as i64 - 2_000, &mut out);
        assert_eq!(out.len(), (n - 2_000) * 2);
        let wrong = out
            .iter()
            .zip(&reference)
            .filter(|(o, r)| (**o as i32 - **r as i32).abs() > 0)
            .count();
        assert!(wrong <= 4, "{wrong} samples differ from the reference");
        assert_eq!(s.emitted(), n as i64 - 2_000);
    }

    #[test]
    fn sum_assembler_fixed_place_is_replaced_by_the_first_measurement() {
        let n = RATE as usize * 2;
        // A device that is silent until 0.5 s, 9 ms off what its stamp rule says.
        let a = sum_noise(7, n, |f| f < 24_000);
        let feed_all = |s: &mut SumAssembler| {
            feed(
                &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
                &a,
                0,
                0.0,
                480,
                0.0,
            );
            feed(
                &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
                &a,
                0,
                432.0,
                480,
                0.0,
            );
        };
        let mut s = SumAssembler::new(1);
        feed_all(&mut s);
        s.place_fixed(0, 0.0);
        assert_eq!(s.lags(), vec![Some(0.0)], "written by the rule meanwhile");
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1, "the stretch still asks for a measurement");
        let lag = jobs[0].run().expect("a lag on the onset");
        assert_eq!(
            s.set_lag(0, lag),
            None,
            "nothing was written at the rule's place"
        );
        assert!((s.lags()[0].unwrap() - 432.0).abs() < 0.5, "{:?}", s.lags());
        // A measured lag is never overwritten by the rule.
        s.place_fixed(0, 0.0);
        assert!((s.lags()[0].unwrap() - 432.0).abs() < 0.5, "{:?}", s.lags());
        let mut out = Vec::new();
        s.take(n as i64 - 2_000, &mut out);
        let wrong = out
            .iter()
            .zip(&a)
            .filter(|(o, r)| (**o as i32 - **r as i32).abs() > 0)
            .count();
        assert!(wrong <= 4, "{wrong} samples differ from the reference");

        // `set_lag` with the rule's value (the old way) ends the asking: no job runs on
        // the onset, and it is written 9 ms off.
        let mut old = SumAssembler::new(1);
        feed_all(&mut old);
        old.set_lag(
            0,
            Lag {
                frames: 0.0,
                score: 1.0,
            },
        );
        assert!(old.calibration_jobs().is_empty());

        // Written at the rule's place before the measurement lands: the step is handed
        // back, so the caller can log the one skip or repeat it makes.
        let mut late = SumAssembler::new(1);
        feed_all(&mut late);
        late.place_fixed(0, 0.0);
        let jobs = late.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        let mut out = Vec::new();
        late.take(30_000, &mut out);
        let step = late.set_lag(0, jobs[0].run().expect("a lag on the onset"));
        assert!(step.is_some_and(|f| (f - 432.0).abs() < 0.5), "{step:?}");
    }

    #[test]
    fn sum_assembler_recheck_keeps_a_fixed_stretch_on_its_held_onset() {
        // Gated (device track): a stretch on its stamp rule took every recheck as one of
        // a measured lag and moved where it looked for sound to the newest packet, past
        // the onset it held; on a steady tone nothing after the onset matches, so it
        // stayed 7 ms off on the rule.
        let n = RATE as usize;
        // 100 ms of sound from 0.5 s, silence after it.
        let a = sum_noise(11, n, |f| !(24_000..28_800).contains(&f));
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            432.0,
            480,
            0.0,
        );
        s.place_fixed(0, 0.0);
        // A reference discontinuity after the sound asks the member for a new lag.
        s.push_reference(n as f64, 480, DATA_DISCONTINUITY, Some(&a[..960]));
        assert!(s.wants_lag(0));
        let jobs = s.calibration_jobs();
        assert_eq!(
            jobs.len(),
            1,
            "the stretch is measured on the onset it holds"
        );
        let lag = jobs[0].run().expect("a lag on the onset");
        assert_eq!(s.set_lag(0, lag), None);
        assert!((s.lags()[0].unwrap() - 432.0).abs() < 0.5, "{:?}", s.lags());
    }

    #[test]
    fn sum_assembler_refuses_a_first_measurement_far_from_its_unmeasured_value() {
        let a = sum_noise(12, 4_800, |_| false);
        let far = |frames: f64| Lag {
            frames,
            score: 0.61,
        };
        // On a stamp rule: 40 ms off it is no match, 20 ms is taken.
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        s.place_fixed(0, -1_824.0);
        assert_eq!(s.set_lag(0, far(-1_824.0 - 1_920.0)), None);
        assert_eq!(s.lags(), [Some(-1_824.0)]);
        assert!(s.wants_lag(0));
        s.set_lag(0, far(-1_824.0 + LAG_TRUST_FRAMES));
        assert_eq!(s.lags(), [Some(-1_824.0 + LAG_TRUST_FRAMES)]);
        assert!(!s.wants_lag(0));
        // Once measured, a recheck may move it anywhere inside the search.
        s.push_member(0, 4_800.0 + 72.0, 480, 0, Some(&a[..960]));
        s.set_lag(0, far(2_000.0));
        assert_eq!(s.lags(), [Some(2_000.0)]);
        // At the provisional lag: the same bound around it.
        let mut p = SumAssembler::new(1);
        p.set_provisional(1_327.0);
        p.push_member(0, 0.0, 480, 0, Some(&a[..960]));
        p.set_lag(0, far(1_327.0 + 1_921.0));
        assert_eq!(p.lags(), [None]);
        p.set_lag(0, far(1_327.0 - 900.0));
        assert_eq!(p.lags(), [Some(427.0)]);
    }

    #[test]
    fn sum_assembler_dead_member_never_shortens_the_track() {
        let mut s = SumAssembler::new(2);
        let a = sum_noise(3, 4_800, |_| false);
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        // Member 1 never delivers and nothing is calibrated: the frames still come out.
        let mut out = Vec::new();
        s.take(48_000, &mut out);
        assert_eq!(out.len(), 96_000);
        assert_eq!(s.emitted(), 48_000);
        // Positions already taken are never taken again.
        s.take(10, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn sum_assembler_unmeasured_member_is_written_at_the_provisional_lag() {
        // Owner decision 2026-11-12: sound is never dropped to keep the 3 ms bar. A
        // member with no usable lag is written at the provisional lag, here 44 frames
        // short of its real 1 344, and steps once onto the measured lag.
        let a = sum_noise(4, 9_600, |_| false);
        let feed_member = |s: &mut SumAssembler| {
            feed(
                &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
                &a,
                1_000,
                1_344.0,
                480,
                0.0,
            );
        };
        // Without a provisional lag (no caller sets none on track 1): not written.
        let mut bare = SumAssembler::new(1);
        feed_member(&mut bare);
        let mut out = Vec::new();
        bare.take(4_000, &mut out);
        assert!(out.iter().all(|v| *v == 0), "written without any lag");

        let mut s = SumAssembler::new(1);
        s.set_provisional(1_300.0);
        feed_member(&mut s);
        s.take(4_000, &mut out);
        assert_eq!(out.len(), 8_000);
        assert!(out[..2 * 1_044].iter().all(|v| *v == 0));
        assert_eq!(
            &out[2 * 1_044..],
            &a[..2 * (4_000 - 1_044)],
            "the provisional place"
        );
        assert_eq!(s.lags(), [None], "not measured");
        // An unusable match changes nothing: still written, still provisional.
        s.set_lag(
            0,
            Lag {
                frames: 1_344.0,
                score: LAG_MIN_SCORE - 0.01,
            },
        );
        s.take(6_000, &mut out);
        assert_eq!(&out[..], &a[2 * (4_000 - 1_044)..2 * (6_000 - 1_044)]);
        // The measurement lands after sound was written at the provisional lag: one
        // step of 44 frames (skipped here), handed back for the log.
        let step = s.set_lag(
            0,
            Lag {
                frames: 1_344.0,
                score: 1.0,
            },
        );
        assert_eq!(step, Some(44.0));
        s.take(1_000 + 9_600, &mut out);
        assert_eq!(&out[..], &a[2 * 5_000..], "placed by the measured lag");
        // A later measurement of a measured stretch is no provisional step.
        assert_eq!(
            s.set_lag(
                0,
                Lag {
                    frames: 1_344.0,
                    score: 1.0,
                },
            ),
            None
        );
    }

    #[test]
    fn sum_assembler_measurement_inside_the_hold_never_writes_the_provisional_place() {
        // The caller writes behind the captures (`GUARD_HOLD`): a measurement that lands
        // before the sound reaches the write position places that sound at its measured
        // lag, and no frame of it is ever written at the provisional one.
        let n = RATE as usize * 2;
        let a = sum_noise(7, n, |f| f < 24_000);
        let mut s = SumAssembler::new(1);
        s.set_provisional(0.0);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            432.0,
            480,
            0.0,
        );
        // The silence before the sound is written at the provisional lag meanwhile.
        let mut out = Vec::new();
        s.take(20_000, &mut out);
        assert!(out.iter().all(|v| *v == 0));
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1, "a provisional stretch still asks for a lag");
        let lag = jobs[0].run().expect("a lag on the onset");
        assert_eq!(s.set_lag(0, lag), None, "no step: only silence moved");
        s.take(n as i64 - 2_000, &mut out);
        let wrong = out
            .iter()
            .zip(&a[2 * 20_000..])
            .filter(|(o, r)| (**o as i32 - **r as i32).abs() > 0)
            .count();
        assert!(wrong <= 4, "{wrong} samples differ from the reference");
    }

    #[test]
    fn sum_assembler_unmeasured_hum_and_joined_member_are_written() {
        // A steady tone that was playing before the capture opened is never measured
        // (ambiguous), and is now written at the provisional lag instead of never.
        let mut s = SumAssembler::new(1);
        s.set_provisional(400.0);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &sum_sine(48_000),
            0,
            0.0,
            480,
            0.0,
        );
        let hum = sum_sine(48_000)[2 * 24_000..].to_vec();
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &hum,
            24_000,
            436.0,
            480,
            0.0,
        );
        for _ in 0..3 {
            for job in s.calibration_jobs() {
                match job.run() {
                    Some(l) => drop(s.set_lag(job.member, l)),
                    None => s.lag_failed(job.member),
                }
            }
        }
        assert_eq!(s.lags(), [None], "a steady tone is not measured");
        // A member that joins mid-segment is written from its first frame.
        let j = s.add_member();
        let late = sum_noise(9, 4_800, |_| false);
        feed(
            &mut |at, fr, fl, d| s.push_member(j, at, fr, fl, d),
            &late,
            30_000,
            400.0,
            480,
            0.0,
        );
        let mut out = Vec::new();
        s.take(48_000, &mut out);
        // The hum: member position 24 436 + f holds frame f, so timeline 24 036 + f.
        for f in [0usize, 100, 4_000, 23_000] {
            let q = 24_036 + f;
            let joined = (30_000..34_800).contains(&q);
            let want = hum[2 * f] as i32
                + if joined {
                    late[2 * (q - 30_000)] as i32
                } else {
                    0
                };
            assert_eq!(out[2 * q] as i32, want.clamp(-32768, 32767), "frame {q}");
        }
        assert!(out[..2 * 24_036].iter().all(|v| *v == 0));
        // The joined member, from its first frame on (the provisional lag is its own).
        for q in [30_000usize, 30_001, 34_799] {
            let hum_at = hum[2 * (q - 24_036)] as i32;
            assert_eq!(
                out[2 * q] as i32 - hum_at,
                late[2 * (q - 30_000)] as i32,
                "{q}"
            );
        }
    }

    #[test]
    fn sum_assembler_new_stretch_waits_for_its_own_lag() {
        let mut s = SumAssembler::new(1);
        let a = sum_noise(6, 4_800, |_| false);
        let b = sum_noise(7, 4_800, |_| false);
        // First stretch at lag 1000, measured.
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            1_000.0,
            480,
            0.0,
        );
        s.set_lag(
            0,
            Lag {
                frames: 1_000.0,
                score: 1.0,
            },
        );
        // Its stream ends and the stamps step 10 ms: a new stretch, lag unknown.
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &b,
            4_800,
            1_480.0,
            480,
            0.0,
        );
        assert_eq!(s.lags(), [None]);
        assert!(s.wants_lag(0));
        let mut out = Vec::new();
        s.take(9_600, &mut out);
        assert_eq!(&out[..9_600], &a[..], "the first stretch keeps its lag");
        assert!(
            out[9_600..].iter().all(|v| *v == 0),
            "the new stretch was written before its lag was measured"
        );
    }

    #[test]
    fn sum_assembler_member_provisional_writes_every_unmeasured_stretch() {
        // Owner answer A (2026-11-12): sound is never dropped while a lag is unmeasured.
        // A side track placed only its member's newest stretch by the stamp rule
        // (`place_fixed`, once a tick), so a stretch that a newer one followed before
        // the next tick was never written. A member's own provisional lag covers every
        // stretch it has no measured lag for.
        let a = sum_noise(6, 4_800, |_| false);
        let b = sum_noise(7, 4_800, |_| false);
        // Two stretches before any tick: the second one's stamps step 10 ms.
        let feed_both = |s: &mut SumAssembler, i: usize| {
            feed(
                &mut |at, fr, fl, d| s.push_member(i, at, fr, fl, d),
                &a,
                0,
                1_000.0,
                480,
                0.0,
            );
            feed(
                &mut |at, fr, fl, d| s.push_member(i, at, fr, fl, d),
                &b,
                4_800,
                1_480.0,
                480,
                0.0,
            );
        };
        // Both stretches at the member's value, 1 000: the second sits 480 frames late.
        let check = |out: &[i16]| {
            assert_eq!(&out[..9_600], &a[..], "the first stretch");
            assert!(out[9_600..2 * 5_280].iter().all(|v| *v == 0));
            assert_eq!(&out[2 * 5_280..], &b[..2 * (9_600 - 5_280)], "the second");
        };
        let mut out = Vec::new();

        // The old way: the rule's value reaches the newest stretch only.
        let mut old = SumAssembler::new(1);
        feed_both(&mut old, 0);
        old.place_fixed(0, 1_000.0);
        old.take(9_600, &mut out);
        assert!(
            out[..9_600].iter().all(|v| *v == 0),
            "the older stretch was written without a value"
        );

        let mut s = SumAssembler::new(1);
        s.set_member_provisional(0, 1_000.0);
        feed_both(&mut s, 0);
        assert_eq!(s.lags(), [None], "not measured");
        assert!(s.wants_lag(0), "still asks for a measurement");
        s.take(9_600, &mut out);
        check(&out);

        // A member's value overrides the assembler's; a member without one, joined ones
        // included, keeps the assembler's.
        let mut g = SumAssembler::new(1);
        g.set_provisional(300.0);
        let joined = g.add_member();
        g.set_member_provisional(joined, 1_000.0);
        feed_both(&mut g, joined);
        g.take(9_600, &mut out);
        check(&out);
        let mut g = SumAssembler::new(2);
        g.set_provisional(1_000.0);
        g.set_member_provisional(0, f64::NAN);
        g.set_member_provisional(7, 0.0);
        feed_both(&mut g, 1);
        g.take(9_600, &mut out);
        check(&out);

        // A measurement far from the member's value is no match, as it is from the
        // assembler's.
        let far = |frames: f64| Lag {
            frames,
            score: 0.61,
        };
        s.set_lag(0, far(1_000.0 + LAG_TRUST_FRAMES + 1.0));
        assert_eq!(s.lags(), [None]);
        s.set_lag(0, far(1_000.0 + 400.0));
        assert_eq!(s.lags(), [Some(1_400.0)]);
    }

    /// A steady 440 Hz sine, stereo, `n` frames.
    fn sum_sine(n: usize) -> Vec<i16> {
        (0..n)
            .flat_map(|f| {
                let v =
                    ((std::f64::consts::TAU * 440.0 * f as f64 / RATE as f64).sin() * 300.0) as i16;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn sum_assembler_measures_a_tone_that_starts_the_capture() {
        // An idle endpoint hands over nothing: the device's first packet is the tone's
        // first frame, 9 ms off the reference, which heard silence before it.
        let tone = sum_sine(24_000);
        let mut reference = vec![0i16; 2 * 24_000];
        reference.extend_from_slice(&tone);
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &reference,
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &tone,
            24_000,
            432.0,
            480,
            0.0,
        );
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        let lag = jobs[0].run().expect("the tone's start is in the clip");
        assert!(lag.usable(), "{lag:?}");
        assert!((lag.frames - 432.0).abs() < 0.5, "{lag:?}");

        // The same capture opened while the tone was already playing: the reference
        // holds no start, and the steady tone is refused.
        let mut late = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| late.push_reference(at, fr, fl, d),
            &sum_sine(48_000),
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| late.push_member(0, at, fr, fl, d),
            &sum_sine(48_000)[2 * 24_000..],
            24_000,
            436.0,
            480,
            0.0,
        );
        let jobs = late.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].run(), None, "a steady tone is ambiguous");

        // Frames `take` dropped are not silence: after a trim the clip never reaches
        // back before what the buffer holds.
        let mut trimmed = SumAssembler::new(1);
        let noise = sum_noise(5, 48_000, |_| false);
        feed(
            &mut |at, fr, fl, d| trimmed.push_reference(at, fr, fl, d),
            &noise,
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| trimmed.push_member(0, at, fr, fl, d),
            &noise,
            0,
            0.0,
            480,
            0.0,
        );
        for job in trimmed.calibration_jobs() {
            let lag = job.run().expect("noise is measured");
            trimmed.set_lag(job.member, lag);
        }
        let mut out = Vec::new();
        trimmed.take(30_000, &mut out);
        assert!(trimmed.members[0].trimmed);
        trimmed.members[0].recheck(0);
        let jobs = trimmed.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        let start = trimmed.members[0].job.expect("a job is out").1;
        assert!(start >= trimmed.members[0].buf.from, "{start}");
    }

    #[test]
    fn sum_assembler_waits_for_a_member_that_hands_its_frames_over_late() {
        // A tone starts 0.5 s in. The reference has 190 ms of it when the member, 9 ms
        // off, has handed over only its first 8 frames.
        let tone = sum_sine(24_000);
        let mut reference = vec![0i16; 2 * 24_000];
        reference.extend_from_slice(&tone);
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &reference[..2 * 33_120],
            0,
            0.0,
            480,
            0.0,
        );
        // The member's silent packets up to the tone, then 8 frames of it.
        let mut member = vec![0i16; 2 * 24_000];
        member.extend_from_slice(&tone);
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &member[..2 * 24_008],
            0,
            432.0,
            480,
            0.0,
        );
        assert!(
            s.calibration_jobs().is_empty(),
            "a clip of 8 frames is not measured while the rest can still arrive"
        );
        // The rest arrives: one measurement, on the whole clip with the start in it.
        let rest = &member[2 * 24_008..2 * 33_000];
        s.push_member(0, f64::NAN, (rest.len() / 2) as u32, 0, Some(rest));
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        let lag = jobs[0].run().expect("the tone's start is in the clip");
        assert!(lag.usable(), "{lag:?}");
        assert!((lag.frames - 432.0).abs() < 0.5, "{lag:?}");
    }

    #[test]
    fn sum_assembler_short_sound_is_measured_once_the_reference_passed_it() {
        // 50 ms of sound, then the member's stream ends: no later packet extends it.
        let sound = sum_noise(8, 2_400, |_| false);
        let mut reference = vec![0i16; 2 * 4_800];
        reference.extend_from_slice(&sound);
        reference.resize(2 * 28_800, 0);
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &sound,
            4_800,
            1_200.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &reference[..2 * 7_200],
            0,
            0.0,
            480,
            0.0,
        );
        assert!(
            s.calibration_jobs().is_empty(),
            "the reference does not cover the search yet"
        );
        // The reference covers the search, but the member holds half a clip: the rest
        // may still be on its way.
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &reference[2 * 7_200..2 * 16_800],
            7_200,
            0.0,
            480,
            0.0,
        );
        assert!(
            s.calibration_jobs().is_empty(),
            "the member may still hand the rest of the clip over"
        );
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &reference[2 * 16_800..],
            16_800,
            0.0,
            480,
            0.0,
        );
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        let lag = jobs[0].run().expect("a lag on the short sound");
        assert!(lag.usable(), "{lag:?}");
        s.set_lag(0, lag);
        assert!(
            (s.lags()[0].unwrap() - 1_200.0).abs() < 0.5,
            "{:?}",
            s.lags()
        );
    }

    #[test]
    fn lag_job_refuses_a_steady_tone_and_takes_its_start() {
        use std::f64::consts::TAU;
        let tone = |f: usize| ((TAU * 660.0 * f as f64 / RATE as f64).sin() * 160.0) as i16;
        let stereo = |on: usize, n: usize| -> Vec<i16> {
            (0..n)
                .flat_map(|f| {
                    let v = if f >= on { tone(f) } else { 0 };
                    [v, v]
                })
                .collect()
        };
        let lag_of = |on: usize| -> (usize, Option<Lag>) {
            let n = RATE as usize;
            let signal = stereo(on, n);
            let mut s = SumAssembler::new(1);
            feed(
                &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
                &signal,
                0,
                0.0,
                480,
                0.0,
            );
            feed(
                &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
                &signal,
                0,
                1_200.0,
                480,
                0.0,
            );
            let jobs = s.calibration_jobs();
            (jobs.len(), jobs.first().and_then(|j| j.run()))
        };
        // A tone that already ran when both captures began matches at every period.
        let (jobs, lag) = lag_of(0);
        assert_eq!(jobs, 1);
        assert_eq!(lag, None, "a steady tone was placed");
        // Its start does not.
        let (jobs, lag) = lag_of(12_000);
        assert_eq!(jobs, 1);
        let lag = lag.expect("a lag on the tone's start");
        assert!(
            lag.usable() && (lag.frames - 1_200.0).abs() < 0.5,
            "{lag:?}"
        );
    }

    #[test]
    fn sum_assembler_measures_a_quiet_member() {
        // A member far down the volume slider (peak 30 of 32767) is still measured.
        let quiet: Vec<i16> = sum_noise(10, RATE as usize, |f| f < 9_600)
            .iter()
            .map(|v| v / 136)
            .collect();
        assert!(quiet.iter().all(|v| v.abs() <= 30));
        let mut s = SumAssembler::new(1);
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &quiet,
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &quiet,
            0,
            1_300.0,
            480,
            0.0,
        );
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1, "a quiet member is never measured");
        let lag = jobs[0].run().expect("a lag");
        assert!(
            lag.usable() && (lag.frames - 1_300.0).abs() < 0.5,
            "{lag:?}"
        );
    }

    #[test]
    fn sum_assembler_failed_measurements_back_off() {
        let mut s = SumAssembler::new(1);
        let a = sum_noise(9, RATE as usize * 4, |_| false);
        let quiet = vec![0i16; a.len()];
        feed(
            &mut |at, fr, fl, d| s.push_reference(at, fr, fl, d),
            &quiet,
            0,
            0.0,
            480,
            0.0,
        );
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        // The reference never holds the member's sound: each try waits longer than the
        // one before, so 4 s of it cost a handful of tries, not one per 50 ms.
        let mut tries = 0;
        loop {
            let jobs = s.calibration_jobs();
            let Some(job) = jobs.first() else { break };
            assert!(job.run().is_none_or(|l| !l.usable()));
            s.lag_failed(0);
            tries += 1;
            assert!(tries < 20, "no back-off");
        }
        assert!((3..=8).contains(&tries), "{tries} tries");
        assert!(!s.job_out(0));
        assert_eq!(s.lags(), [None]);
    }

    #[test]
    fn sum_assembler_first_take_far_ahead_is_bounded_and_the_gap_is_silence() {
        // A caller that hands in a raw clock value instead of a segment position: the
        // first take reaches a hundred billion frames past what was emitted.
        let far = 100_000_000_000i64;
        let mut s = SumAssembler::new(1);
        let a = sum_noise(7, 4_800, |_| false);
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            far - 4_800,
            0.0,
            480,
            0.0,
        );
        s.set_lag(
            0,
            Lag {
                frames: 0.0,
                score: 1.0,
            },
        );
        let mut out = Vec::new();
        s.take(far, &mut out);
        // The newest 10 s, never an allocation the size of the jump.
        assert_eq!(out.len() as i64, 2 * SUM_MAX_GAP_FRAMES);
        assert_eq!(s.emitted(), far);
        // The gap is silence and the member's frames sit where they belong, at the end.
        let tail = out.len() - a.len();
        assert!(
            out[..tail].iter().all(|v| *v == 0),
            "the gap is not silence"
        );
        assert_eq!(&out[tail..], &a[..]);
        // What the member holds is trimmed as after any take.
        assert!(s.members[0].buf.data.len() <= 2 * SUM_LAG_SEARCH_FRAMES);
        // The largest jump there is: still bounded, and silence.
        s.take(i64::MAX, &mut out);
        assert_eq!(out.len() as i64, 2 * SUM_MAX_GAP_FRAMES);
        assert!(out.iter().all(|v| *v == 0));
        assert_eq!(s.emitted(), i64::MAX);
        // Nothing is left to take, and the bookkeeping after it does not overflow.
        s.take(i64::MAX, &mut out);
        assert!(out.is_empty());
        s.take(i64::MIN, &mut out);
        assert!(out.is_empty());
        assert!(s.calibration_jobs().is_empty());
        // A first take that goes backwards hands out nothing.
        let mut s = SumAssembler::new(1);
        s.take(-100_000_000_000, &mut out);
        assert!(out.is_empty());
        assert_eq!(s.emitted(), 0);
    }

    #[test]
    fn a_stamp_that_is_not_a_position_never_places_a_packet() {
        let pcm = sum_noise(8, 480, |_| false);
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e300,
            -1e300,
            2.0 * STAMP_MAX_FRAMES,
        ] {
            // No first place from it, with or without a discontinuity.
            let mut c = StretchClock::default();
            assert!(c.place(bad, 480, 0).is_none(), "{bad}");
            assert!(c.place(bad, 480, DATA_DISCONTINUITY).is_none(), "{bad}");
            // After a first packet it follows on by count: no step is computed from it.
            assert_eq!(c.place(960.0, 480, 0).unwrap().pos, 960);
            let p = c.place(bad, 480, 0).unwrap();
            assert_eq!((p.pos, p.new_stretch, p.recheck), (1_440, false, false));
            let p = c.place(bad, 480, DATA_DISCONTINUITY).unwrap();
            assert_eq!((p.pos, p.new_stretch, p.recheck), (1_920, false, false));
            // The stamp after it is read against the count, as if nothing happened.
            let p = c.place(2_400.0, 480, 0).unwrap();
            assert_eq!((p.pos, p.new_stretch, p.recheck), (2_400, false, false));

            // The same through the assembler: nothing is buffered from a first packet,
            // and a later one lands right behind the frames before it.
            let mut s = SumAssembler::new(1);
            s.push_member(0, bad, 480, 0, Some(&pcm));
            s.push_reference(bad, 480, 0, Some(&pcm));
            assert!(s.members[0].buf.data.is_empty() && s.members[0].epochs.is_empty());
            assert!(s.ref_buf.data.is_empty());
            s.push_member(0, 0.0, 480, 0, Some(&pcm));
            s.push_member(0, bad, 480, 0, Some(&pcm));
            assert_eq!((s.members[0].buf.from, s.members[0].buf.end()), (0, 960));
            assert_eq!(s.members[0].epochs.len(), 1);
            s.push_reference(0.0, 480, 0, Some(&pcm));
            s.push_reference(bad, 480, 0, Some(&pcm));
            assert_eq!((s.ref_buf.from, s.ref_buf.end()), (0, 960));
            // A lag that is not a place inside the search is no lag either.
            s.set_lag(
                0,
                Lag {
                    frames: bad,
                    score: 1.0,
                },
            );
            assert_eq!(s.lags(), [None], "{bad}");
            let mut out = Vec::new();
            s.take(960, &mut out);
            assert_eq!(out.len(), 1_920);
            assert!(out.iter().all(|v| *v == 0));
        }
        // A position past the buffer's reach empties it instead of padding up to it.
        let mut b = PosBuf::default();
        b.write(0, 480, Some(&pcm));
        b.write(5_000_000_000_000, 480, Some(&pcm));
        assert_eq!(b.data.len(), 960);
        assert_eq!(b.from, 5_000_000_000_000);
    }

    #[test]
    fn sum_assembler_stamp_step_asks_for_a_new_lag_and_join_adds_a_member() {
        let mut s = SumAssembler::new(1);
        let a = sum_noise(5, 4_800, |_| false);
        feed(
            &mut |at, fr, fl, d| s.push_member(0, at, fr, fl, d),
            &a,
            0,
            0.0,
            480,
            0.0,
        );
        s.set_lag(
            0,
            Lag {
                frames: 10.0,
                score: 1.0,
            },
        );
        assert!(!s.wants_lag(0));
        // The member's stamps step by 1.5 ms: its lag is measured again.
        s.push_member(0, 4_800.0 + 72.0, 480, 0, Some(&a[..960]));
        assert!(s.wants_lag(0));
        // A reference discontinuity asks every member for a new lag.
        s.set_lag(
            0,
            Lag {
                frames: 10.0,
                score: 1.0,
            },
        );
        s.push_reference(0.0, 480, 0, Some(&a[..960]));
        s.push_reference(480.0, 480, DATA_DISCONTINUITY, Some(&a[..960]));
        assert!(s.wants_lag(0));
        // An unusable match is not taken: the old lag stays until a usable one comes.
        s.set_lag(
            0,
            Lag {
                frames: 99.0,
                score: 0.1,
            },
        );
        assert_eq!(s.lags(), [Some(10.0)]);
        assert!(s.wants_lag(0));
        // A join mid-segment.
        assert_eq!(s.add_member(), 1);
        assert_eq!(s.lags().len(), 2);
        s.push_member(1, 0.0, 480, 0, Some(&a[..960]));
        // The timer: a lag older than SUM_RECHECK_FRAMES of emitted audio is measured again.
        s.set_lag(
            1,
            Lag {
                frames: 5.0,
                score: 1.0,
            },
        );
        let mut out = Vec::new();
        s.take(SUM_RECHECK_FRAMES + 1, &mut out);
        assert!(s.wants_lag(1));
    }
    /// Frame `n` of the gated tests' marked tone (`testutil::tone_sample`): two thirds a
    /// `hz` sine, one third a 1500 to 3000 Hz sweep that repeats every 0.24 s.
    fn marked(hz: f64, peak: f64, n: i64) -> f64 {
        use std::f64::consts::TAU;
        let t = n as f64 / RATE as f64;
        let tau = n.rem_euclid(11_520) as f64 / RATE as f64;
        let sweep = (TAU * (1500.0 * tau + 3125.0 * tau * tau)).sin();
        (2.0 * (TAU * hz * t).sin() + sweep) / 3.0 * peak
    }

    /// One measurement of a quiet member that the reference has `true_lag` frames
    /// earlier, under `loud`. `lead`: the member holds nothing before that many frames
    /// into the clip (its capture opened there, the reference ran on).
    fn quiet_job(
        quiet: &dyn Fn(i64) -> f64,
        loud: &dyn Fn(i64) -> f64,
        true_lag: i64,
        lead: i64,
    ) -> Option<Lag> {
        let search = SUM_LAG_SEARCH_FRAMES as i64;
        let (start, n) = (20_000i64, SUM_CAL_FRAMES as i64);
        let clip: Vec<i16> = (start..start + n)
            .map(|p| {
                if p >= start + lead {
                    quiet(p) as i16
                } else {
                    0
                }
            })
            .collect();
        let reference: Vec<i16> = (start - search..start + n + search)
            .map(|q| (quiet(q + true_lag) as i16).saturating_add(loud(q) as i16))
            .collect();
        LagJob {
            member: 0,
            reference,
            clip,
            at: search as usize,
        }
        .run()
    }

    #[test]
    fn lag_job_never_places_a_quiet_marked_tone_by_a_louder_ones_marker() {
        // The gated quiet-member run: a marked 660 Hz tone at half the level of a marked
        // 1 kHz one, both steady. The quiet clip's sine matches at every period and its
        // marker matches the louder tone's marker wherever that one sits, so the best
        // place was the louder tone's (measured: 12.35 ms where the true lag is 22 to
        // 33 ms) with a usable score, while the true place scores under the bar.
        let true_lag = 1_056i64;
        let mut refused = 0;
        for lead in [480i64, 0] {
            for shift in (0..11_520).step_by(53) {
                let lag = quiet_job(
                    &|p| marked(660.0, 18.0, p),
                    &|p| marked(1000.0, 36.0, p + shift),
                    true_lag,
                    lead,
                );
                match lag {
                    // 1 ms: where the two markers sit that close, the louder one's place
                    // is the true one.
                    Some(l) if l.usable() => assert!(
                        (l.frames - true_lag as f64).abs() <= 48.0,
                        "lead {lead}, marker {shift} frames apart: placed at {l:?}"
                    ),
                    _ => refused += 1,
                }
            }
        }
        assert!(refused > 0);
    }

    #[test]
    fn lag_job_never_places_a_quiet_tone_start_a_period_off() {
        // A plain tone's start under a louder steady tone: the start sets the true
        // place apart from the next period by under 0.01 of score, less than the louder
        // tone moves each score. Right or refused, never a period off.
        use std::f64::consts::TAU;
        let true_lag = 1_327i64;
        for hz in [1000.0, 700.0, 440.0] {
            for phase in 0..24 {
                let quiet = |p: i64| {
                    if p >= 20_480 {
                        (TAU * 660.0 * p as f64 / RATE as f64).sin() * 18.0
                    } else {
                        0.0
                    }
                };
                let loud = |p: i64| (TAU * hz * (p + phase * 7) as f64 / RATE as f64).sin() * 29.0;
                if let Some(l) = quiet_job(&quiet, &loud, true_lag, 0)
                    && l.usable()
                {
                    assert!(
                        (l.frames - true_lag as f64).abs() <= 1.0,
                        "under {hz} Hz, phase {phase}: placed at {l:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn lag_job_places_a_quiet_member_by_its_own_sound_under_a_louder_one() {
        // Sound of its own (a sweep, a burst of noise) has one place, and the quiet
        // member is still measured there under a louder marked tone.
        let true_lag = 1_327i64;
        let own = sweep(4_320, 24.0);
        let burst = noise(4_320, 24, 7);
        for shift in (0..11_520).step_by(1_931) {
            for sound in [&own, &burst] {
                let quiet = |p: i64| {
                    usize::try_from(p - 20_480)
                        .ok()
                        .and_then(|k| sound.get(k))
                        .map_or(0.0, |v| *v as f64)
                };
                let l = quiet_job(&quiet, &|p| marked(1000.0, 36.0, p + shift), true_lag, 0)
                    .expect("a lag on the member's own sound");
                assert!(
                    l.usable() && (l.frames - true_lag as f64).abs() <= 1.0,
                    "marker {shift}: {l:?}"
                );
            }
        }
    }
}
