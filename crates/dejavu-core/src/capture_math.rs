//! Capture arithmetic (port of `CaptureEngine.cs` `FitEncoder`, `WriteFrame`
//! pacing and epoch, `CreateVideoType` packing and bitrate, `Fail` poisoning;
//! `DesktopDuplication.cs` `Step` wait and `DrawCursor` mapping;
//! `MfInterop.cs` `ProbeVideo` luma sampling).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Av1,
}

/// Even-aligned and clamped to the codec's ceiling, aspect preserved.
/// H.264 encoders cap at 4096 per axis; hardware AV1 goes to 8192.
pub fn fit_encoder(w: u32, h: u32, c: Codec) -> (u32, u32) {
    let cap = if c == Codec::Av1 { 8192 } else { 4096 };
    let (mut w, mut h) = (w, h);
    if w > cap || h > cap {
        let scale = (cap as f64 / w as f64).min(cap as f64 / h as f64);
        w = (w as f64 * scale) as u32;
        h = (h as f64 * scale) as u32;
    }
    ((w & !1).max(2), (h & !1).max(2))
}

/// One frame interval in 100 ns ticks.
pub fn frame_ticks(fps: u32) -> i64 {
    10_000_000 / fps as i64
}

/// Steady frame pacing with catch-up capped at one interval, so a stall does
/// not cause a burst.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacer {
    next_due: i64,
    interval: i64,
}

impl Pacer {
    pub fn new(interval: i64) -> Self {
        Self {
            next_due: 0,
            interval,
        }
    }

    pub fn accept(&mut self, now: i64) -> bool {
        if now < self.next_due {
            return false;
        }
        self.next_due = (self.next_due + self.interval).max(now - self.interval);
        true
    }
}

/// Milliseconds to wait for the next duplication frame (QPC units).
pub fn dup_wait_ms(due: i64, now: i64, freq: i64) -> u32 {
    let remaining = due - now;
    if remaining <= 0 {
        0
    } else {
        (remaining * 1000 / freq) as u32
    }
}

pub fn qpc_to_ticks(qpc: i64, freq: i64) -> i64 {
    (qpc as f64 * (1e7 / freq as f64)) as i64
}

/// `MF_MT_AVG_BITRATE` for a quality preset; also the real rate if quality
/// mode is refused.
pub fn bitrate_for(quality: u32) -> u32 {
    if quality <= 50 {
        12_000_000
    } else if quality <= 70 {
        25_000_000
    } else {
        45_000_000
    }
}

/// `MF_MT_FRAME_SIZE`.
pub fn pack_size(w: u32, h: u32) -> u64 {
    ((w as u64) << 32) | h as u64
}

/// `MF_MT_FRAME_RATE` (fps / 1).
pub fn pack_rate(fps: u32) -> u64 {
    ((fps as u64) << 32) | 1
}

pub fn pick_codec(av1_available: bool, av1_rejected: bool) -> Codec {
    if av1_available && !av1_rejected {
        Codec::Av1
    } else {
        Codec::H264
    }
}

/// The rate control the encoder reports after `BeginWriting`
/// (`CODECAPI_AVEncCommonRateControlMode`), which is not always what it accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    Cbr,
    Quality,
    Other(u32),
    Unknown,
}

/// Maps the read-back `eAVEncCommonRateControlMode`; `None` is a failed read.
pub fn rate_control_from(mode: Option<u32>) -> RateControl {
    match mode {
        Some(0) => RateControl::Cbr,
        Some(3) => RateControl::Quality,
        Some(m) => RateControl::Other(m),
        None => RateControl::Unknown,
    }
}

/// The log line for a sink's rate control.
pub fn rate_control_line(codec: Codec, rc: RateControl, bitrate: u32, quality: u32) -> String {
    let name = match codec {
        Codec::H264 => "H.264",
        Codec::Av1 => "AV1",
    };
    match rc {
        RateControl::Cbr => format!("rate control: {name} CBR {} Mbps", bitrate / 1_000_000),
        RateControl::Quality => format!("rate control: {name} quality {quality}"),
        RateControl::Other(m) => {
            format!("rate control: {name} mode {m} (asked for quality {quality})")
        }
        RateControl::Unknown => {
            format!("rate control: {name} unknown (asked for quality {quality})")
        }
    }
}

/// An AV1 segment that failed before writing a single frame marks AV1 as
/// rejected for the rest of the process.
pub fn poisons_av1(c: Codec, frames_in_segment: u32, rejected: bool) -> bool {
    c == Codec::Av1 && frames_in_segment == 0 && !rejected
}

/// Reports an error once until reset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ErrorLatch(bool);

impl ErrorLatch {
    /// True on the first trip since the last reset.
    pub fn trip(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }

    pub fn reset(&mut self) {
        self.0 = false;
    }
}

/// Sample times relative to the first frame of the segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SegmentClock {
    epoch: Option<i64>,
}

impl SegmentClock {
    pub fn reset(&mut self) {
        self.epoch = None;
    }

    pub fn rebase(&mut self, now: i64) -> i64 {
        now - *self.epoch.get_or_insert(now)
    }
}

/// The duration of a frame shown at `time` until the next one at `next`: the real gap,
/// so encoders that rebuild timestamps from durations keep a static screen's length.
/// A gap that is not positive (a clock step) gets one frame.
pub fn held_duration(time: i64, next: i64, frame_100ns: i64) -> i64 {
    if next > time {
        next - time
    } else {
        frame_100ns.max(1)
    }
}

/// The longest keyframe gap a recording may have, so a trim's start snaps close.
/// The design allows 1 to 2 s.
pub const KEYFRAME_SECONDS: i64 = 1;

/// The encoder GOP size in frames: one keyframe every `KEYFRAME_SECONDS` at full rate.
pub fn gop_frames(fps: u32) -> u32 {
    fps.max(1) * KEYFRAME_SECONDS as u32
}

/// Forces a keyframe once `KEYFRAME_SECONDS` of sample time has passed. WGC delivers
/// frames only on change, so a GOP counted in frames can span minutes of a static
/// screen; this bounds the gap in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyClock {
    last_key: Option<i64>,
    /// Half a frame: frame times are truncated ticks (60 fps is 166 666, so frame 60
    /// lands at 9 999 960), and without it the key waits for frame 61.
    slack: i64,
}

impl KeyClock {
    /// A clock for frames `frame_100ns` apart.
    pub fn new(frame_100ns: i64) -> Self {
        Self {
            last_key: None,
            slack: frame_100ns.max(0) / 2,
        }
    }

    /// True for the first frame of a segment and whenever `KEYFRAME_SECONDS` (less half
    /// a frame) have passed since the last forced key; a true result records
    /// `now_100ns` as that key.
    pub fn force_due(&mut self, now_100ns: i64) -> bool {
        let due = match self.last_key {
            None => true,
            Some(k) => now_100ns - k + self.slack >= KEYFRAME_SECONDS * 10_000_000,
        };
        if due {
            self.last_key = Some(now_100ns);
        }
        due
    }

    /// A new segment: its first frame is a forced key.
    pub fn reset(&mut self) {
        self.last_key = None;
    }
}

/// Where to draw the cursor icon on a monitor's surface, or `None` when the
/// pointer is on another monitor.
pub fn cursor_draw_pos(
    pt: (i32, i32),
    origin: (i32, i32),
    size: (u32, u32),
    hotspot: (i32, i32),
) -> Option<(i32, i32)> {
    let (x, y) = (pt.0 - origin.0, pt.1 - origin.1);
    if x < 0 || y < 0 || x as i64 >= size.0 as i64 || y as i64 >= size.1 as i64 {
        return None;
    }
    Some((x - hotspot.0, y - hotspot.1))
}

/// NV12: the first two-thirds of the buffer is the luma plane. Sample sparsely;
/// exactness is not the point.
pub fn sample_luma(buf: &[u8]) -> (u64, u64) {
    buf[..buf.len() * 2 / 3]
        .iter()
        .step_by(251)
        .fold((0, 0), |(s, n), &b| (s + b as u64, n + 1))
}

#[cfg(test)]
mod tests {
    use super::Codec::*;
    use super::*;

    #[test]
    fn fit() {
        assert_eq!(fit_encoder(1281, 999, H264), (1280, 998));
        assert_eq!(fit_encoder(5120, 1440, H264), (4096, 1152));
        assert_eq!(fit_encoder(2560, 1440, H264), (2560, 1440));
        assert_eq!(fit_encoder(5120, 1440, Av1), (5120, 1440));
        assert_eq!(fit_encoder(1, 1, H264), (2, 2));
        assert_eq!(fit_encoder(100, 5000, H264), (80, 4096));
        assert_eq!(fit_encoder(4097, 4097, H264), (4096, 4096));
        assert_eq!(fit_encoder(8193, 100, Av1), (8192, 98));
    }

    #[test]
    fn pacing() {
        assert_eq!(frame_ticks(60), 166_666);
        let mut p = Pacer::new(100);
        assert!(p.accept(0));
        assert!(!p.accept(50));
        assert!(p.accept(100));
        assert!(p.accept(1000)); // stall: next_due = max(300, 900)
        assert!(p.accept(1001)); // the one catch-up frame
        assert!(p.accept(1050));
        assert!(!p.accept(1099));
        assert!(p.accept(1100));
        assert_eq!(dup_wait_ms(10, 20, 1000), 0);
        assert_eq!(dup_wait_ms(1999, 0, 1000), 1999);
        assert_eq!(dup_wait_ms(15, 0, 10_000), 1);
        assert_eq!(qpc_to_ticks(10_000_000, 10_000_000), 10_000_000);
        assert_eq!(qpc_to_ticks(3, 1000), 30_000);
    }

    #[test]
    fn media_type() {
        assert_eq!(bitrate_for(50), 12_000_000);
        assert_eq!(bitrate_for(70), 25_000_000);
        assert_eq!(bitrate_for(85), 45_000_000);
        assert_eq!(pack_size(1920, 1080), (1920u64 << 32) | 1080);
        assert_eq!(pack_rate(60), (60u64 << 32) | 1);
    }

    #[test]
    fn codec_and_poison() {
        assert_eq!(pick_codec(true, false), Av1);
        assert_eq!(pick_codec(true, true), H264);
        assert_eq!(pick_codec(false, false), H264);
        assert!(poisons_av1(Av1, 0, false));
        assert!(!poisons_av1(Av1, 1, false));
        assert!(!poisons_av1(H264, 0, false));
        assert!(!poisons_av1(Av1, 0, true));
    }

    #[test]
    fn latch_and_clock() {
        let mut l = ErrorLatch::default();
        assert!(l.trip());
        assert!(!l.trip());
        l.reset();
        assert!(l.trip());
        let mut c = SegmentClock::default();
        c.reset();
        assert_eq!(c.rebase(500), 0);
        assert_eq!(c.rebase(700), 200);
        c.reset();
        assert_eq!(c.rebase(900), 0);
    }

    #[test]
    fn keyframe_interval() {
        assert_eq!(KEYFRAME_SECONDS, 1);
        assert_eq!(gop_frames(60), 60);
        assert_eq!(gop_frames(0), 1);
        assert_eq!(gop_frames(144), 144);
        let mut k = KeyClock::new(frame_ticks(60));
        assert!(k.force_due(0));
        assert!(!k.force_due(5_000_000));
        assert!(k.force_due(10_000_000));
        assert!(!k.force_due(10_000_001));
        k.reset();
        assert!(k.force_due(10_000_002));
        // A static screen: the next frame after a long gap is due at once.
        assert!(k.force_due(40_000_000));
        assert!(!k.force_due(40_166_666));

        // 60 fps frame times are truncated: frame 60 is at 9 999 960, one tick short of
        // a second, and is still the key; every 60th frame after it too.
        let ft = frame_ticks(60);
        let mut k = KeyClock::new(ft);
        let keys: Vec<i64> = (0..301).filter(|&i| k.force_due(i * ft)).collect();
        assert_eq!(keys, vec![0, 60, 120, 180, 240, 300]);
        // Frame 59 is not: the slack is half a frame, not a whole one.
        let mut k = KeyClock::new(ft);
        assert!(k.force_due(0));
        assert!(!k.force_due(59 * ft));
    }

    #[test]
    fn held_duration_is_the_gap() {
        let ft = frame_ticks(60);
        assert_eq!(held_duration(0, ft, ft), ft);
        // A static screen: the frame lasts until the next change.
        assert_eq!(held_duration(8_000_000, 38_000_000, ft), 30_000_000);
        // Never zero or negative.
        assert_eq!(held_duration(5, 5, ft), ft);
        assert_eq!(held_duration(9, 5, ft), ft);
        assert_eq!(held_duration(9, 5, 0), 1);
    }

    #[test]
    fn cursor() {
        assert_eq!(
            cursor_draw_pos((1930, 10), (1920, 0), (1920, 1080), (1, 1)),
            Some((9, 9))
        );
        assert_eq!(
            cursor_draw_pos((5, 5), (1920, 0), (1920, 1080), (0, 0)),
            None
        );
        assert_eq!(
            cursor_draw_pos((3840, 0), (1920, 0), (1920, 1080), (0, 0)),
            None
        );
    }

    #[test]
    fn luma() {
        assert_eq!(sample_luma(&[10u8; 753]), (20, 2));
        assert_eq!(sample_luma(&[]), (0, 0));
    }

    #[test]
    fn rate_control_read_back() {
        assert_eq!(rate_control_from(Some(0)), RateControl::Cbr);
        assert_eq!(rate_control_from(Some(3)), RateControl::Quality);
        assert_eq!(rate_control_from(Some(7)), RateControl::Other(7));
        assert_eq!(rate_control_from(None), RateControl::Unknown);
    }

    #[test]
    fn rate_control_lines() {
        assert_eq!(
            rate_control_line(Av1, RateControl::Cbr, 45_000_000, 85),
            "rate control: AV1 CBR 45 Mbps"
        );
        assert_eq!(
            rate_control_line(H264, RateControl::Quality, 45_000_000, 85),
            "rate control: H.264 quality 85"
        );
        assert_eq!(
            rate_control_line(Av1, RateControl::Unknown, 45_000_000, 85),
            "rate control: AV1 unknown (asked for quality 85)"
        );
        assert_eq!(
            rate_control_line(H264, RateControl::Other(7), 25_000_000, 70),
            "rate control: H.264 mode 7 (asked for quality 70)"
        );
    }
}
