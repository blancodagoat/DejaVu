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
}
