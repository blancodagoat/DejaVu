//! Mixes one extra loopback stream into the main one when the two run on different
//! clocks. Port of 1.5's `DriftMixer.cs` (#11).
//!
//! Every audio device has its own crystal: a 48 kHz device that really runs at
//! 48.010 kHz hands over 10 extra frames a second, 15,000 over a 25-minute buffer.
//! Trimming or padding the backlog clicks; letting it grow drifts the voice off the
//! picture. Instead the stream is resampled on the fly (Catmull-Rom), and the ratio is
//! steered so the backlog holds at a small fixed cushion: no growing offset, no gaps.
//!
//! The cushion is held in time, not in frames, when both streams carry capture
//! timestamps (WASAPI's QPC position): counted in frames, the backlog depends on where
//! the two devices' 10 ms packets fall against each other, which differs every time a
//! segment opens them. Measured against the main stream's own timestamps, the extra
//! sits the same 40 ms behind every time. Single-threaded: the audio pump owns it.

/// Cushion the controller holds.
pub const TARGET_SECONDS: f64 = 0.04;
/// Hard ceiling past which the backlog is cut back (the consumer stalled).
pub const CAPACITY_SECONDS: f64 = 0.5;
/// Steering limit: ±0.5 % (8.6 cents), about 25 times any real clock gap.
pub const MAX_DEVIATION: f64 = 0.005;
/// The backlog is smoothed over about a second so packet jitter does not wobble the ratio.
const SMOOTHING_SECONDS: f64 = 1.0;
/// A raised-cosine fade at each edge turns a step (a click) into a ramp.
pub const FADE_SECONDS: f64 = 0.005;
/// Timestamps further apart than this are not one clock domain (or are stale).
const MAX_STAMP_GAP_SECONDS: f64 = 0.25;

pub struct DriftMixer {
    channels: usize,
    rate: f64,
    ring: Vec<i16>,
    capacity: usize,
    target: usize,
    gain: f64,
    previous: Vec<f32>,
    fade_frames: usize,
    fade_in_done: usize,
    mute_done: usize,
    /// Capture time (seconds) just past the newest queued frame; NaN when unknown.
    tail_time: f64,
    /// Frame index of x0, the frame the read position sits on.
    head: usize,
    /// Frames buffered from `head`.
    count: usize,
    fraction: f64,
    smoothed: f64,
    ratio: f64,
    primed: bool,
    muted: bool,
    underruns: u64,
    dropped: u64,
    aligned: u64,
}

impl DriftMixer {
    pub fn new(channels: usize, sample_rate: u32) -> DriftMixer {
        let rate = sample_rate as f64;
        let target = (rate * TARGET_SECONDS) as usize;
        let capacity = (rate * CAPACITY_SECONDS) as usize;
        DriftMixer {
            channels,
            rate,
            ring: vec![0; capacity * channels],
            capacity,
            target,
            gain: MAX_DEVIATION / target as f64,
            previous: vec![0.0; channels],
            fade_frames: ((rate * FADE_SECONDS) as usize).max(1),
            fade_in_done: 0,
            mute_done: 0,
            tail_time: f64::NAN,
            head: 0,
            count: 0,
            fraction: 0.0,
            smoothed: target as f64,
            ratio: 1.0,
            primed: false,
            muted: false,
            underruns: 0,
            dropped: 0,
            aligned: 0,
        }
    }

    pub fn target_frames(&self) -> usize {
        self.target
    }
    pub fn capacity_frames(&self) -> usize {
        self.capacity
    }
    pub fn buffered_frames(&self) -> usize {
        self.count
    }
    /// Source frames consumed per output frame. Above 1 the source runs fast.
    pub fn ratio(&self) -> f64 {
        self.ratio
    }
    /// True once the cushion has built up and output is flowing.
    pub fn primed(&self) -> bool {
        self.primed
    }
    /// Times the source ran dry. A loopback device that renders nothing delivers no
    /// packets, so this counts quiet spells as well as real dry-outs.
    pub fn underruns(&self) -> u64 {
        self.underruns
    }
    /// Frames thrown away because the backlog hit its ceiling.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped
    }
    /// Frames skipped when priming, to start exactly one cushion behind.
    pub fn aligned_frames(&self) -> u64 {
        self.aligned
    }
    pub fn muted(&self) -> bool {
        self.muted
    }

    /// Fades this source out over 5 ms and keeps it silent: the device became one the
    /// main stream already hears. The source keeps being consumed.
    pub fn mute(&mut self) {
        self.muted = true;
    }

    /// Queues a packet. `time` is the capture time of its first frame in seconds on the
    /// main stream's clock (QPC), or NaN.
    pub fn queue(&mut self, interleaved: &[i16], time: f64) {
        self.append(Some(interleaved), interleaved.len() / self.channels, time);
    }

    pub fn queue_silence(&mut self, frames: usize, time: f64) {
        self.append(None, frames, time);
    }

    fn append(&mut self, mut source: Option<&[i16]>, mut frames: usize, time: f64) {
        if frames == 0 {
            return;
        }
        let span = frames as f64 / self.rate;
        self.tail_time = if !time.is_nan() {
            time + span
        } else if !self.tail_time.is_nan() {
            self.tail_time + span
        } else {
            f64::NAN
        };

        if self.count + frames > self.capacity {
            // Only reachable when the consumer stopped pulling: keep the newest audio,
            // back at the cushion, so it lines up with the main stream when it resumes.
            let drop = self.count + frames - self.target;
            let drop_old = self.count.min(drop);
            let drop_new = drop - drop_old;
            self.dropped += drop as u64;
            self.head = (self.head + drop_old) % self.capacity;
            self.count -= drop_old;
            if let Some(s) = source {
                source = Some(&s[drop_new * self.channels..]);
            }
            frames -= drop_new;
        }

        let tail = (self.head + self.count) % self.capacity;
        for f in 0..frames {
            let at = ((tail + f) % self.capacity) * self.channels;
            for c in 0..self.channels {
                self.ring[at + c] = source.map_or(0, |s| s[f * self.channels + c]);
            }
        }
        self.count += frames;
    }

    /// The backlog as a delay in frames: how long before the main stream's `time` the
    /// next source frame was captured. Without usable timestamps, the frames queued.
    fn backlog(&self, time: f64) -> f64 {
        if time.is_nan()
            || self.tail_time.is_nan()
            || (time - self.tail_time).abs() > MAX_STAMP_GAP_SECONDS
        {
            return self.count as f64;
        }
        self.count as f64 + (time - self.tail_time) * self.rate
    }

    /// Adds resampled source audio into `mix` (interleaved, saturating). Frames the
    /// source cannot cover are left as they are. `time` is the capture time of the
    /// mix's first frame on the clock `queue` uses, or NaN.
    pub fn mix_into(&mut self, mix: &mut [i16], time: f64) {
        let ch = self.channels;
        let frames = mix.len() / ch;
        if frames == 0 {
            return;
        }
        let target = self.target as f64;

        let mut backlog = self.backlog(time);
        if !self.primed {
            if self.count < self.target || backlog < target {
                return;
            }
            // Start exactly one cushion behind the main stream: skip what is older.
            let skip = (backlog - target).min((self.count - self.target) as f64) as usize;
            if skip > 0 {
                self.head = (self.head + skip) % self.capacity;
                self.count -= skip;
                backlog -= skip as f64;
                self.aligned += skip as u64;
            }
            self.primed = true;
            self.fraction = 0.0;
            self.fade_in_done = 0;
            self.smoothed = backlog;
            for c in 0..ch {
                self.previous[c] = self.ring[self.head * ch + c] as f32;
            }
        }

        // Steer from the backlog as it stands before this pull. Frozen while unprimed,
        // so a quiet spell does not leave the ratio slammed to one end on resume.
        let alpha = (frames as f64 / (SMOOTHING_SECONDS * self.rate)).min(1.0);
        self.smoothed += alpha * (backlog - self.smoothed);
        self.ratio =
            1.0 + (self.gain * (self.smoothed - target)).clamp(-MAX_DEVIATION, MAX_DEVIATION);

        // Output frames the backlog can cover in this pull: cubic interpolation needs
        // x0..x2 ahead of the read position. Short of the whole pull, the last of them
        // fade out instead of stopping dead.
        let covered = ((self.count as f64 - 2.0 - self.fraction) / self.ratio)
            .ceil()
            .max(0.0) as usize;
        let fade_out_from = if covered < frames {
            covered.saturating_sub(self.fade_frames)
        } else {
            usize::MAX
        };
        let fade_out_len = covered.saturating_sub(fade_out_from.min(covered));
        let fade = self.fade_frames as f32;

        for f in 0..frames {
            if self.count < 3 {
                self.primed = false;
                self.underruns += 1;
                return;
            }
            let mut edge = 1.0f32;
            if self.fade_in_done < self.fade_frames {
                edge = 0.5
                    - 0.5
                        * (std::f32::consts::PI * (self.fade_in_done + 1) as f32 / (fade + 1.0))
                            .cos();
                self.fade_in_done += 1;
            }
            if f >= fade_out_from {
                edge *= 0.5
                    + 0.5
                        * (std::f32::consts::PI * (f - fade_out_from + 1) as f32
                            / (fade_out_len + 1) as f32)
                            .cos();
            }
            if self.muted {
                edge *= if self.mute_done >= self.fade_frames {
                    0.0
                } else {
                    0.5 + 0.5
                        * (std::f32::consts::PI * (self.mute_done + 1) as f32 / (fade + 1.0)).cos()
                };
                self.mute_done += 1;
            }

            let i0 = self.head * ch;
            let i1 = ((self.head + 1) % self.capacity) * ch;
            let i2 = ((self.head + 2) % self.capacity) * ch;
            let t = self.fraction as f32;
            for c in 0..ch {
                let xm1 = self.previous[c];
                let x0 = self.ring[i0 + c] as f32;
                let x1 = self.ring[i1 + c] as f32;
                let x2 = self.ring[i2 + c] as f32;
                // Catmull-Rom: exact on ramps, smooth on everything else, four taps.
                let a = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
                let b = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
                let d = 0.5 * (x1 - xm1);
                let y = ((a * t + b) * t + d) * t + x0;
                let sum = mix[f * ch + c] as i32 + (y * edge).round() as i32;
                mix[f * ch + c] = sum.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }

            self.fraction += self.ratio;
            while self.fraction >= 1.0 {
                self.fraction -= 1.0;
                for c in 0..ch {
                    self.previous[c] = self.ring[self.head * ch + c] as f32;
                }
                self.head = (self.head + 1) % self.capacity;
                self.count -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const CH: usize = 2;
    /// 10 ms packets, as WASAPI hands them over.
    const PACKET: usize = 480;

    /// A source at `source_hz` (its real crystal rate) feeding a 48 kHz mix for
    /// `seconds`, with timestamps on one clock. Returns the mixer and the most the
    /// backlog strayed from the cushion after the first 30 s, in frames.
    fn simulate(source_hz: f64, seconds: f64, stamps: bool) -> (DriftMixer, f64, Vec<i16>) {
        let mut m = DriftMixer::new(CH, RATE);
        let mut produced = 0.0f64; // source frames produced so far
        let mut src_frame = 0u64;
        let mut worst: f64 = 0.0;
        let mut last = Vec::new();
        let pulls = (seconds * 100.0) as usize;
        for pull in 0..pulls {
            let now = pull as f64 / 100.0;
            // The source delivers whole packets as its own clock produces them.
            while produced + PACKET as f64 <= (now + 0.01) * source_hz {
                let mut pkt = Vec::with_capacity(PACKET * CH);
                for i in 0..PACKET {
                    let s = (2.0 * std::f64::consts::PI * 440.0 * (src_frame + i as u64) as f64
                        / source_hz)
                        .sin()
                        * 8000.0;
                    pkt.push(s as i16);
                    pkt.push(s as i16);
                }
                let t = if stamps {
                    produced / source_hz
                } else {
                    f64::NAN
                };
                m.queue(&pkt, t);
                produced += PACKET as f64;
                src_frame += PACKET as u64;
            }
            let mut mix = vec![0i16; PACKET * CH];
            let t = if stamps { now } else { f64::NAN };
            m.mix_into(&mut mix, t);
            if now > 30.0 {
                let off = m.backlog(t) - m.target_frames() as f64;
                worst = worst.max(off.abs());
            }
            last = mix;
        }
        (m, worst, last)
    }

    #[test]
    fn holds_the_cushion_over_25_minutes_against_drifting_clocks() {
        for hz in [48_010.0, 47_990.0, 48_048.0] {
            for stamps in [true, false] {
                let (m, worst, _) = simulate(hz, 25.0 * 60.0, stamps);
                assert!(m.primed(), "{hz} {stamps}");
                assert_eq!(m.dropped_frames(), 0, "{hz} {stamps}: dropped");
                assert_eq!(m.underruns(), 0, "{hz} {stamps}: underruns");
                // The offset never grows. It stays within packet jitter (a packet timestamped,
                // two counted in frames, where the count steps a packet at a time) plus the
                // proportional controller's fixed residual: the offset that steers the
                // ratio to the clock gap, 1.6 ms at 10 Hz off and 8 ms at 48 Hz off.
                let jitter = if stamps { PACKET } else { 2 * PACKET } as f64;
                let gain = MAX_DEVIATION / m.target_frames() as f64;
                let residual = (hz / RATE as f64 - 1.0).abs() / gain;
                let bound = jitter + residual + 20.0;
                assert!(worst < bound, "{hz} {stamps}: strayed {worst} frames");
                // The ratio wobbles with packet jitter; it only has to stay inside its
                // limit, and the bounded offset above proves it averages to the clock gap.
                assert!(
                    (m.ratio() - 1.0).abs() <= MAX_DEVIATION,
                    "{hz}: ratio {}",
                    m.ratio()
                );
            }
        }
    }

    #[test]
    fn output_is_the_source_tone_without_clicks() {
        let (_, _, mix) = simulate(48_010.0, 60.0, true);
        // A clean 440 Hz at 8000 peak: no sample-to-sample step bigger than the tone's
        // own steepest slope (2*pi*440/48000*8000 = 461) plus interpolation slack.
        let left: Vec<i32> = mix.iter().step_by(2).map(|&s| s as i32).collect();
        let peak = left.iter().map(|s| s.abs()).max().unwrap();
        assert!((7000..=8200).contains(&peak), "peak {peak}");
        let step = left.windows(2).map(|w| (w[1] - w[0]).abs()).max().unwrap();
        assert!(step < 520, "step {step}");
    }

    #[test]
    fn primes_one_cushion_behind_with_timestamps() {
        let mut m = DriftMixer::new(CH, RATE);
        // 200 ms queued at once, captured 0.0..0.2; the main stream is at 0.2.
        m.queue(&vec![100; 9600 * CH], 0.0);
        let mut mix = vec![0i16; PACKET * CH];
        m.mix_into(&mut mix, 0.2);
        assert!(m.primed());
        // It skipped to 40 ms behind: 9600 - 1920 frames dropped as alignment.
        assert_eq!(m.aligned_frames(), 9600 - 1920);
        assert_eq!(m.dropped_frames(), 0);
    }

    #[test]
    fn does_not_mix_before_the_cushion_and_counts_a_dry_spell() {
        let mut m = DriftMixer::new(CH, RATE);
        m.queue(&vec![1000; 1000 * CH], f64::NAN);
        let mut mix = vec![0i16; PACKET * CH];
        m.mix_into(&mut mix, f64::NAN);
        assert!(!m.primed());
        assert!(mix.iter().all(|&s| s == 0), "nothing before the cushion");
        m.queue(&vec![1000; 1000 * CH], f64::NAN);
        for _ in 0..5 {
            m.mix_into(&mut vec![0i16; PACKET * CH], f64::NAN);
        }
        assert!(!m.primed(), "ran dry");
        assert_eq!(m.underruns(), 1);
    }

    #[test]
    fn a_stalled_consumer_keeps_the_newest_audio_at_the_cushion() {
        let mut m = DriftMixer::new(CH, RATE);
        for _ in 0..100 {
            m.queue(&vec![5; PACKET * CH], f64::NAN);
        }
        assert!(m.buffered_frames() <= m.capacity_frames());
        assert!(m.dropped_frames() > 0);
        assert!(m.buffered_frames() >= m.target_frames());
    }

    #[test]
    fn mixing_saturates_instead_of_wrapping() {
        let mut m = DriftMixer::new(CH, RATE);
        m.queue(&vec![30_000; 4000 * CH], f64::NAN);
        let mut mix = vec![30_000i16; PACKET * CH];
        m.mix_into(&mut mix, f64::NAN);
        // Past the 5 ms fade-in every sample is pinned at the top, never wrapped negative.
        assert!(mix.iter().all(|&s| s > 0));
        assert_eq!(mix[PACKET * CH - 1], i16::MAX);
    }

    #[test]
    fn fades_in_and_mute_fades_out() {
        let mut m = DriftMixer::new(CH, RATE);
        m.queue(&vec![10_000; 6000 * CH], f64::NAN);
        let mut mix = vec![0i16; PACKET * CH];
        m.mix_into(&mut mix, f64::NAN);
        assert!(mix[0].abs() < 500, "first sample ramps in: {}", mix[0]);
        assert_eq!(mix[PACKET * CH - 1], 10_000);
        m.mute();
        let mut mix = vec![0i16; PACKET * CH];
        m.mix_into(&mut mix, f64::NAN);
        assert!(mix[0] > 9_000, "mute ramps out, no step: {}", mix[0]);
        assert_eq!(mix[PACKET * CH - 1], 0);
        let before = m.buffered_frames();
        let mut mix = vec![0i16; PACKET * CH];
        m.mix_into(&mut mix, f64::NAN);
        assert!(mix.iter().all(|&s| s == 0));
        assert!(m.buffered_frames() < before, "still consumed while muted");
    }
}
