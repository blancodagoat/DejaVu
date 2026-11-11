//! Audio arithmetic (port of `AudioLoopback.cs`: constants, `QueueMic`/`MixMic`,
//! `Pump` pacing, `Emit` timestamps, the `Dispose` silence diagnostic, route
//! selection in the constructor, the `InitializeCapture` format, the
//! `ActivateProcessLoopback` params, `LogDeviceError` and `DumpAudioSessions` lines).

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
    /// No Discord client beyond the ones the route was picked with.
    Clear,
    /// A Discord client that started after the route was picked.
    Hit,
    /// The process list could not be read, so nothing is known: track 1 keeps its
    /// system part back until a check works again (fail closed).
    Blind,
}

/// Every Discord process (`names`, with their descendants) in `rows`, read just before
/// the mix route is picked: the guard's baseline.
pub fn discord_at_route(names: &[String], rows: &[(u32, u32, String)]) -> Vec<u32> {
    crate::procs::excluded_tree(names, rows)
}

/// The mix guard's check over one process list (`None`: it could not be read).
///
/// Process loopback excludes one tree (`root`; 0: none). A Discord client that already
/// ran when the route was picked (`baseline`) and is not that tree cannot be kept out
/// by this route or by the next one, so it is no hit, and neither are processes it
/// starts later: muting track 1 and rotating early would cost the game audio and
/// change nothing (1.4 recorded the game with that client audible). A hit is a Discord
/// process outside the excluded tree and outside the baseline trees: a client started
/// after the route was picked, or the excluded one back under a new pid.
pub fn guard_check(
    rows: Option<&[(u32, u32, String)]>,
    names: &[String],
    root: u32,
    baseline: &[u32],
) -> GuardCheck {
    let Some(rows) = rows else {
        return GuardCheck::Blind;
    };
    let discord = crate::procs::excluded_tree(names, rows);
    if discord.is_empty() {
        return GuardCheck::Clear;
    }
    let mut known = if root != 0 {
        crate::procs::pid_tree(root, rows)
    } else {
        Vec::new()
    };
    for pid in baseline {
        if !known.contains(pid) {
            known.extend(crate::procs::pid_tree(*pid, rows));
        }
    }
    if discord.iter().all(|p| known.contains(p)) {
        GuardCheck::Clear
    } else {
        GuardCheck::Hit
    }
}

/// The Discord clients in `rows` that the excluded tree (`root`) does not cover, by
/// process name, each once, sorted: what track 1 can still hear on the exclude route.
pub fn unexcluded_discord(names: &[String], root: u32, rows: &[(u32, u32, String)]) -> Vec<String> {
    let tree = crate::procs::pid_tree(root, rows);
    let mut out: Vec<String> = rows
        .iter()
        .filter(|(pid, _, n)| {
            !tree.contains(pid) && names.iter().any(|x| x.eq_ignore_ascii_case(n))
        })
        .map(|r| r.2.clone())
        .collect();
    out.sort();
    out.dedup();
    out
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
/// on the edge of the search (the true place may lie outside it). The caller checks
/// `Lag::usable` before placing by the result.
///
/// The sum route subtracts the result from every stamp of that member, so the member
/// lands where the endpoint capture has it. A periodic clip (a steady tone) matches at
/// every period; calibrate on a stretch with a start or a change in it.
pub fn measure_lag(reference: &[i16], clip: &[i16], at: usize, max_lag: usize) -> Option<Lag> {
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
    let scores: Vec<f64> = (lo..=hi).map(score_at).collect();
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
    Some(Lag {
        frames: at as f64 - place,
        score,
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

#[cfg(test)]
mod tests {
    use super::*;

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

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn guard_ignores_a_discord_client_that_ran_when_the_route_was_picked() {
        let discord = names(&["Discord", "Vesktop"]);
        // Discord (10, children 11 and 12) is the excluded tree; Vesktop (20, child 21)
        // already ran when the route was picked.
        let at_start = rows(&[
            (10, 1, "Discord"),
            (11, 10, "Discord"),
            (12, 11, "voice"),
            (20, 1, "vesktop"),
            (21, 20, "vesktop"),
            (30, 1, "game"),
        ]);
        let baseline = discord_at_route(&discord, &at_start);
        assert_eq!(
            guard_check(Some(&at_start), &discord, 10, &baseline),
            GuardCheck::Clear
        );
        assert_eq!(unexcluded_discord(&discord, 10, &at_start), ["vesktop"]);
        // Without the baseline the same rows are a hit: the old behavior.
        assert_eq!(
            guard_check(Some(&at_start), &discord, 10, &[]),
            GuardCheck::Hit
        );
        // A helper the second client spawns later is still that client.
        let mut later = at_start.clone();
        later.push((22, 21, "vesktop".into()));
        later.push((13, 10, "Discord".into()));
        assert_eq!(
            guard_check(Some(&later), &discord, 10, &baseline),
            GuardCheck::Clear
        );
    }

    #[test]
    fn guard_hits_on_a_discord_client_started_after_the_route() {
        let discord = names(&["Discord", "Vesktop"]);
        let at_start = rows(&[(10, 1, "Discord"), (20, 1, "vesktop"), (30, 1, "game")]);
        let baseline = discord_at_route(&discord, &at_start);
        // A new client, a restart of the excluded one with a new pid, and a first
        // client on a route that excludes nothing.
        let mut ptb = at_start.clone();
        ptb.push((40, 1, "Vesktop".into()));
        assert_eq!(
            guard_check(Some(&ptb), &discord, 10, &baseline),
            GuardCheck::Hit
        );
        let restarted = rows(&[(50, 1, "discord"), (20, 1, "vesktop"), (30, 1, "game")]);
        assert_eq!(
            guard_check(Some(&restarted), &discord, 10, &baseline),
            GuardCheck::Hit
        );
        let none = rows(&[(30, 1, "game")]);
        assert_eq!(
            guard_check(Some(&none), &discord, 0, &[]),
            GuardCheck::Clear
        );
        let first = rows(&[(30, 1, "game"), (60, 1, "Discord")]);
        assert_eq!(guard_check(Some(&first), &discord, 0, &[]), GuardCheck::Hit);
        // Its child is no hit while the excluded tree covers it.
        let child = rows(&[(10, 1, "Discord"), (14, 10, "Discord"), (30, 1, "game")]);
        assert_eq!(
            guard_check(Some(&child), &discord, 10, &[10]),
            GuardCheck::Clear
        );
    }

    #[test]
    fn guard_is_blind_without_a_process_list() {
        let discord = names(&["Discord"]);
        assert_eq!(guard_check(None, &discord, 10, &[10]), GuardCheck::Blind);
        assert_eq!(guard_check(None, &discord, 0, &[]), GuardCheck::Blind);
    }

    #[test]
    fn unexcluded_discord_names_each_client_once() {
        let discord = names(&["Discord", "DiscordCanary", "Vesktop"]);
        let r = rows(&[
            (10, 1, "Discord"),
            (11, 10, "Discord"),
            (20, 1, "Vesktop"),
            (21, 20, "Vesktop"),
            (25, 1, "DiscordCanary"),
            (30, 1, "game"),
        ]);
        assert_eq!(
            unexcluded_discord(&discord, 10, &r),
            ["DiscordCanary", "Vesktop"]
        );
        assert!(unexcluded_discord(&discord, 10, &r[..2]).is_empty());
        // A second tree of the same name is a second client too.
        let twice = rows(&[(10, 1, "Discord"), (70, 1, "Discord")]);
        assert_eq!(unexcluded_discord(&discord, 10, &twice), ["Discord"]);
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
}
