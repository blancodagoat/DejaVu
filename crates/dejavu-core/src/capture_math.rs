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

/// `MF_E_SINK_HEADERS_NOT_FOUND`: "Sink could not create valid output file because
/// required headers were not provided to the sink."
pub const MF_E_SINK_HEADERS_NOT_FOUND: i32 = 0xC00D_4A45_u32 as i32;

/// Frames the startup AV1 self-test encodes: enough for the encoder's output latency to
/// reach the sink, which is where the header failure shows up.
pub const AV1_SELF_TEST_FRAMES: u32 = 12;

/// How long the first start waits for one AV1 self-test attempt. No answer in time is
/// inconclusive: AV1 stays on and the runtime gate (`Av1Gate`) decides.
pub const AV1_SELF_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The longest the first start waits for the self-test: the first attempt, plus the
/// untagged retry after a colour-tagged writer failed, each with its own timeout. Well
/// inside the 6 s engine op that bounds the whole start.
pub const AV1_SELF_TEST_WORST_CASE: std::time::Duration =
    std::time::Duration::from_millis(2 * AV1_SELF_TEST_TIMEOUT.as_millis() as u64);

/// How the startup AV1 self-test ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfTestAnswer {
    /// The test clip was written, finalized and decoded back.
    Passed,
    /// An explicit failure: an error HRESULT, or a clip that did not decode.
    Failed,
    /// No answer within the timeout, typically a GPU busy with a game at startup.
    NoAnswer,
    /// The test thread panicked (contained) before it answered.
    Panicked,
}

impl SelfTestAnswer {
    /// Only an explicit failure means H.264 for the session. A timeout or a panic proves
    /// nothing about the sink: AV1 stays on, and the runtime gate still rules it out on the
    /// header error, on any failure before the first verified AV1 segment (#9, #10), on a
    /// writer that hangs before then (`Av1Gate::on_writer_hang`), and on the abandoned
    /// test's own failure if it arrives late. A difference from 1.5, where no answer
    /// meant H.264; the hang guard keeps 1.5's protection against a stalling AV1 path.
    pub fn rules_av1_out(self) -> bool {
        self == SelfTestAnswer::Failed
    }
}

/// Whether an AV1 writer failing with `hresult` takes AV1 out for the session (#9, #10).
/// The sink can take the first few AV1 frames and only then fail with the header error,
/// so "failed before its first frame" never fired and every rebuilt engine chose AV1
/// again. Until one AV1 segment has been finalized and read back (`verified`), any
/// failure means this PC's AV1 path cannot write MP4. After that a failure is a device
/// loss H.264 would not have survived either, except the header error, which is the sink
/// rejecting this encoder's output and never a device loss.
pub fn poisons_av1(c: Codec, hresult: i32, verified: bool, rejected: bool) -> bool {
    c == Codec::Av1 && !rejected && (!verified || hresult == MF_E_SINK_HEADERS_NOT_FOUND)
}

/// What a writer failure means for the session's AV1 verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1Failure {
    /// Not the codec's fault: an ordinary engine error (counted, may show a balloon).
    Engine,
    /// A colour-tagged AV1 writer failed: drop the tags for the process and rebuild
    /// silently, still on AV1.
    DropTags,
    /// This call ruled AV1 out for the session: log once, rebuild silently on H.264.
    Rejected,
    /// AV1 was already ruled out (by another thread, possibly a moment ago): rebuild
    /// silently on H.264.
    AlreadyOut,
}

/// The session's AV1 verdict (1.5's `Av1Gate`). The hardware probe proves an AV1
/// encoder and decoder exist, not that the fragmented-MP4 sink can write what the
/// encoder produces. Rejection is sticky: every later segment is H.264, so the save mux
/// never sees mixed codecs. The caller keeps it behind a lock.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Av1Gate {
    rejected: bool,
    verified: bool,
    /// The capture sizes (and whether through NVENC) a self-test was claimed for (a
    /// ring; `0x0` is empty).
    self_tested: [(u32, u32, bool); AV1_SELF_TEST_SIZES],
    next_tested: usize,
}

/// How many capture sizes `Av1Gate` remembers as self-tested. A size that fell out of
/// the ring is tested again: one more short encode, never a wrong verdict.
pub const AV1_SELF_TEST_SIZES: usize = 8;

impl Av1Gate {
    /// No verdict yet; the same as `default()`, usable in a `static`.
    pub const NEW: Av1Gate = Av1Gate {
        rejected: false,
        verified: false,
        self_tested: [(0, 0, false); AV1_SELF_TEST_SIZES],
        next_tested: 0,
    };

    pub fn allows(&self, hardware_available: bool) -> bool {
        hardware_available && !self.rejected
    }

    pub fn rejected(&self) -> bool {
        self.rejected
    }

    /// An AV1 segment has been read back this session.
    pub fn verified(&self) -> bool {
        self.verified
    }

    /// An AV1 segment was finalized and decoded back: later failures are device losses.
    pub fn on_segment_verified(&mut self) {
        self.verified = true;
    }

    /// A writer for `codec` failed with `hresult` (a write, a finalize, or a first segment
    /// that did not read back). `tagged`: that writer carried the colour tags. Decided and
    /// applied in one step, so two threads failing at once cannot both miss the verdict.
    pub fn on_writer_failure(&mut self, codec: Codec, hresult: i32, tagged: bool) -> Av1Failure {
        if codec != Codec::Av1 {
            return Av1Failure::Engine;
        }
        // An AV1 engine built before another thread ruled AV1 out: rebuild on H.264.
        if self.rejected {
            return Av1Failure::AlreadyOut;
        }
        if !poisons_av1(codec, hresult, self.verified, self.rejected) {
            return Av1Failure::Engine;
        }
        // The tags may be what the sink refused: retry AV1 without them first.
        if tagged {
            return Av1Failure::DropTags;
        }
        self.rejected = true;
        Av1Failure::Rejected
    }

    /// A writer for `codec` stopped answering (a rotation timed out on its lock). Before
    /// the first verified AV1 segment that rules AV1 out, straight away and whatever the
    /// tags: a stall is not the header error the tags can cause. This is the guard 1.5's
    /// self-test timeout gave against a stalling AV1 path (#5 class), now that a
    /// self-test with no answer keeps AV1. After a verified segment it is an ordinary
    /// engine error.
    pub fn on_writer_hang(&mut self, codec: Codec) -> Av1Failure {
        if codec != Codec::Av1 {
            return Av1Failure::Engine;
        }
        if self.rejected {
            return Av1Failure::AlreadyOut;
        }
        if self.verified {
            return Av1Failure::Engine;
        }
        self.rejected = true;
        Av1Failure::Rejected
    }

    /// AV1 is out for the session (a failed self-test, an encoder that refused the
    /// stream). True only for the call that rejected it.
    pub fn reject(&mut self) -> bool {
        !std::mem::replace(&mut self.rejected, true)
    }

    /// True for the one caller that should run the self-test for an engine capturing at
    /// `width`x`height`; false once that size was claimed, or when AV1 is already out
    /// and there is nothing to test. Per size, not once per session: an encoder can
    /// write AV1 that reads back at one size and not at another. NVIDIA's AV1 encoder
    /// on an RTX 5070 Ti (driver 621.47, 2026-12) writes a sequence header of at least
    /// 1920x1088 and signals every smaller frame as an override with that render size,
    /// which Media Foundation cannot read back (MF_E_BUFFERTOOSMALL), while 1920x1080
    /// and up read back fine. A session that verified AV1 on its monitor and then
    /// captures a small window must test that size before recording it. `nvenc`: the
    /// engine encodes through the NVENC SDK rather than the encoder MFT; a pass with one
    /// says nothing about the other, so each is tested on its own.
    pub fn try_claim_self_test(&mut self, width: u32, height: u32, nvenc: bool) -> bool {
        let key = (width, height, nvenc);
        if self.rejected || self.self_tested.contains(&key) {
            return false;
        }
        self.self_tested[self.next_tested] = key;
        self.next_tested = (self.next_tested + 1) % AV1_SELF_TEST_SIZES;
        true
    }

    /// Whether a finalized segment should be decoded back as the session's evidence:
    /// only the first AV1 segment with frames, while there is no verdict yet.
    pub fn needs_verify(&self, codec: Codec, frames: u32) -> bool {
        codec == Codec::Av1 && frames > 0 && !self.verified && !self.rejected
    }
}

pub use crate::hdr_math::Depth;

/// The codec and sample depth for the next engine. `hdr` reaches here only when
/// `hdr_math::decide_hdr` said yes, so it means 10-bit AV1; otherwise the 8-bit pick.
pub fn pick_video(av1_available: bool, av1_rejected: bool, hdr: bool) -> (Codec, Depth) {
    if hdr {
        (Codec::Av1, Depth::Ten)
    } else {
        (pick_codec(av1_available, av1_rejected), Depth::Eight)
    }
}

/// Which gate a writer failure belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureGate {
    Av1,
    Hdr,
}

/// A 10-bit writer failure goes to `HdrGate` only; an 8-bit one goes to `Av1Gate`
/// (which itself ignores H.264).
pub fn route_failure(depth: Depth) -> FailureGate {
    match depth {
        Depth::Ten => FailureGate::Hdr,
        Depth::Eight => FailureGate::Av1,
    }
}

/// Prefix of an engine error that poisoned HDR, so the buffer can tell it from any other.
pub const HDR_POISON_TAG: &str = "hdr-poison: ";

pub fn is_hdr_poison(message: &str) -> bool {
    message.starts_with(HDR_POISON_TAG)
}

/// An HDR display records on the plain SDR path until a
/// display actually in HDR has verified the converter (D-B5 shipped as no-go).
pub const CONVERT_SDR_ON_HDR: bool = false;

/// How long the 10-bit self-test waits for its answer. One start runs at most one
/// self-test, so this stays within the AV1 worst case.
pub const HDR10_SELF_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The session's 10-bit verdict, separate from `Av1Gate` so a 10-bit failure never drops
/// 8-bit AV1 and a verified 8-bit segment never excuses a 10-bit failure.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HdrGate {
    rejected: bool,
    verified: bool,
    self_test_claimed: bool,
    open_failures: u32,
    start_failures: u32,
}

/// Consecutive 10-bit writers that refuse to open, after a verified segment, that rule
/// HDR out for the session. HDR10 has no in-sink fallback (8-bit AV1 has H.264), so a
/// writer that keeps refusing would otherwise fail every restart until the give-up.
pub const HDR_OPEN_FAILURE_LIMIT: u32 = 2;

/// Consecutive HDR10 starts that fail for any reason the writer gates never see (an FP16
/// capture that will not start, say) that rule HDR out for the session. Each such start
/// records SDR at once, but the policy keeps wishing HDR10 and would retry it at every
/// switch gap for as long as the profile asks.
pub const HDR_START_FAILURE_LIMIT: u32 = 2;

impl HdrGate {
    pub const NEW: HdrGate = HdrGate {
        rejected: false,
        verified: false,
        self_test_claimed: false,
        open_failures: 0,
        start_failures: 0,
    };

    pub fn allows(&self) -> bool {
        !self.rejected
    }

    pub fn rejected(&self) -> bool {
        self.rejected
    }

    pub fn verified(&self) -> bool {
        self.verified
    }

    /// A 10-bit segment was finalized and decoded back.
    pub fn on_segment_verified(&mut self) {
        self.verified = true;
    }

    /// A 10-bit writer failed. Before the first verified 10-bit segment any failure
    /// poisons HDR for the session; afterwards only the sink's header error does (the
    /// rule of `poisons_av1`). True when this call poisoned it. `frames_in_segment` is
    /// kept for the caller's log; it does not change the verdict, because the sink can
    /// take several frames before it fails.
    pub fn on_writer_failure(&mut self, hresult: i32, _frames_in_segment: u32) -> bool {
        if self.rejected {
            return false;
        }
        if !self.verified || hresult == MF_E_SINK_HEADERS_NOT_FOUND {
            self.rejected = true;
            return true;
        }
        false
    }

    /// A 10-bit writer refused to open (`create_writer`). Before the first verified
    /// segment that poisons HDR at once; afterwards `HDR_OPEN_FAILURE_LIMIT` in a row do.
    /// True when this call poisoned it.
    pub fn on_writer_open_failure(&mut self) -> bool {
        if self.rejected {
            return false;
        }
        self.open_failures += 1;
        if !self.verified || self.open_failures >= HDR_OPEN_FAILURE_LIMIT {
            self.rejected = true;
            return true;
        }
        false
    }

    /// A 10-bit writer opened: the open-failure streak starts over.
    pub fn on_writer_opened(&mut self) {
        self.open_failures = 0;
    }

    /// An HDR10 start failed and recorded SDR instead. True when this call poisoned HDR
    /// (`HDR_START_FAILURE_LIMIT` in a row).
    pub fn on_start_failure(&mut self) -> bool {
        if self.rejected {
            return false;
        }
        self.start_failures += 1;
        if self.start_failures >= HDR_START_FAILURE_LIMIT {
            self.rejected = true;
            return true;
        }
        false
    }

    /// An HDR10 engine started: the start-failure streak starts over.
    pub fn on_started(&mut self) {
        self.start_failures = 0;
    }

    /// HDR is out for the session (a failed self-test). True only for the call that
    /// rejected it.
    pub fn reject(&mut self) -> bool {
        !std::mem::replace(&mut self.rejected, true)
    }

    /// True for the one start that should run the 10-bit self-test.
    pub fn try_claim_self_test(&mut self) -> bool {
        if self.self_test_claimed || self.rejected {
            return false;
        }
        self.self_test_claimed = true;
        true
    }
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
    }

    const HEADERS: i32 = MF_E_SINK_HEADERS_NOT_FOUND;
    const DEVICE_REMOVED: i32 = 0x887A_0005_u32 as i32;

    #[test]
    fn poison_rule() {
        // #9, #10: the sink takes a few AV1 frames, then fails with the header error.
        assert_eq!(MF_E_SINK_HEADERS_NOT_FOUND as u32, 0xC00D_4A45);
        assert!(poisons_av1(Av1, HEADERS, false, false));
        assert!(
            poisons_av1(Av1, HEADERS, true, false),
            "headers error after a good segment"
        );
        assert!(
            poisons_av1(Av1, DEVICE_REMOVED, false, false),
            "anything before a good segment"
        );
        assert!(
            !poisons_av1(Av1, DEVICE_REMOVED, true, false),
            "a device loss keeps AV1"
        );
        assert!(!poisons_av1(H264, HEADERS, false, false));
        assert!(!poisons_av1(Av1, HEADERS, false, true), "already rejected");
    }

    #[test]
    fn av1_gate() {
        let mut gate = Av1Gate::default();
        assert!(gate.allows(true), "hardware and no verdict");
        assert!(!gate.allows(false), "never without hardware");
        use Av1Failure::*;
        assert_eq!(
            gate.on_writer_failure(Av1, HEADERS, false),
            Rejected,
            "headers error a few frames in"
        );
        assert!(!gate.allows(true));
        assert_eq!(
            gate.on_writer_failure(Av1, HEADERS, false),
            AlreadyOut,
            "logged once, still a silent rebuild for the thread that lost the race"
        );
        assert_eq!(
            gate.on_writer_failure(Av1, DEVICE_REMOVED, false),
            AlreadyOut
        );
        assert_eq!(gate.on_writer_failure(Av1, HEADERS, true), AlreadyOut);
        assert_eq!(gate.on_writer_failure(H264, HEADERS, false), Engine);

        let mut early = Av1Gate::default();
        assert_eq!(
            early.on_writer_failure(Av1, DEVICE_REMOVED, false),
            Rejected,
            "any failure before a good segment"
        );

        let mut tagged = Av1Gate::default();
        assert_eq!(
            tagged.on_writer_failure(Av1, HEADERS, true),
            DropTags,
            "a tagged writer retries untagged first"
        );
        assert!(tagged.allows(true), "AV1 stays for the untagged retry");
        assert_eq!(
            tagged.on_writer_failure(Av1, HEADERS, false),
            Rejected,
            "an untagged writer dying too rules AV1 out"
        );

        let mut proven = Av1Gate::default();
        assert!(!proven.verified());
        proven.on_segment_verified();
        assert!(proven.verified());
        assert_eq!(
            proven.on_writer_failure(Av1, DEVICE_REMOVED, false),
            Engine,
            "device loss keeps AV1"
        );
        assert_eq!(proven.on_writer_failure(Av1, DEVICE_REMOVED, true), Engine);
        assert!(proven.allows(true));
        assert_eq!(
            proven.on_writer_failure(Av1, HEADERS, false),
            Rejected,
            "headers error even after a good segment"
        );
        assert!(!proven.allows(true));
        assert_eq!(
            Av1Gate::default().on_writer_failure(H264, HEADERS, true),
            Engine
        );

        let mut rejected = Av1Gate::default();
        assert!(rejected.reject());
        assert!(!rejected.reject(), "idempotent");
        rejected.on_segment_verified();
        assert!(
            !rejected.allows(true),
            "a verified segment cannot revive AV1"
        );
        assert!(rejected.rejected());

        let mut test = Av1Gate::default();
        assert!(
            test.try_claim_self_test(2560, 1440, false),
            "first start claims it"
        );
        assert!(
            !test.try_claim_self_test(2560, 1440, false),
            "once per size"
        );
        assert!(
            test.try_claim_self_test(1280, 720, false),
            "a new capture size is tested again"
        );
        assert!(!test.try_claim_self_test(1280, 720, false));
        assert!(
            test.try_claim_self_test(1280, 720, true),
            "the MFT passing says nothing about NVENC at the same size"
        );
        assert!(!test.try_claim_self_test(1280, 720, true));
        test.on_segment_verified();
        assert!(
            test.try_claim_self_test(800, 600, false),
            "a verified segment at one size proves nothing about another"
        );
        let mut none = Av1Gate::default();
        none.reject();
        assert!(
            !none.try_claim_self_test(1920, 1080, false),
            "nothing to test once rejected"
        );
    }

    #[test]
    fn av1_self_test_sizes_ring_retests_what_fell_out() {
        let mut g = Av1Gate::NEW;
        assert_eq!(g, Av1Gate::default());
        for i in 0..AV1_SELF_TEST_SIZES as u32 {
            assert!(g.try_claim_self_test(100 + i, 100, false));
        }
        for i in 0..AV1_SELF_TEST_SIZES as u32 {
            assert!(!g.try_claim_self_test(100 + i, 100, false), "remembered");
        }
        assert!(g.try_claim_self_test(999, 999, false), "a ninth size");
        assert!(
            g.try_claim_self_test(100, 100, false),
            "the oldest fell out and is tested again"
        );
    }

    #[test]
    fn av1_verify_only_the_first_segment() {
        let mut gate = Av1Gate::default();
        assert!(gate.needs_verify(Av1, 5));
        assert!(
            !gate.needs_verify(Av1, 0),
            "an empty segment proves nothing"
        );
        assert!(!gate.needs_verify(H264, 5));
        gate.on_segment_verified();
        assert!(!gate.needs_verify(Av1, 5));
        let mut out = Av1Gate::default();
        out.reject();
        assert!(!out.needs_verify(Av1, 5));
    }

    #[test]
    fn av1_self_test_constants() {
        // The bound against the 6 s engine op is checked in dejavu-win's tests/buffer.rs,
        // where ENGINE_OP_TIMEOUT lives.
        assert_eq!(AV1_SELF_TEST_FRAMES, 12);
        assert_eq!(AV1_SELF_TEST_TIMEOUT, std::time::Duration::from_secs(1));
        // The colour-tag retry gets a timeout of its own.
        assert_eq!(AV1_SELF_TEST_WORST_CASE, AV1_SELF_TEST_TIMEOUT * 2);
    }

    #[test]
    fn only_an_explicit_self_test_failure_rules_av1_out() {
        // Deliberate difference from 1.5: a self-test with no answer in time (a game
        // loading the GPU at startup) is inconclusive, not a failure.
        assert!(SelfTestAnswer::Failed.rules_av1_out());
        assert!(!SelfTestAnswer::Passed.rules_av1_out());
        assert!(!SelfTestAnswer::NoAnswer.rules_av1_out());
        assert!(!SelfTestAnswer::Panicked.rules_av1_out());
    }

    #[test]
    fn a_timed_out_self_test_leaves_the_runtime_gate_in_charge() {
        // No answer: the gate is untouched and AV1 stays on.
        let mut gate = Av1Gate::default();
        assert!(!SelfTestAnswer::NoAnswer.rules_av1_out());
        assert!(gate.allows(true));
        assert_eq!(pick_codec(true, gate.rejected()), Av1);
        // The first AV1 writer then fails with the header error: AV1 is out (#9, #10).
        assert_eq!(
            gate.on_writer_failure(Av1, MF_E_SINK_HEADERS_NOT_FOUND, false),
            Av1Failure::Rejected
        );
        assert!(!gate.allows(true));
        // Any failure before the first verified AV1 segment does the same.
        let mut gate = Av1Gate::default();
        assert_eq!(
            gate.on_writer_failure(Av1, 0x8000_4005_u32 as i32, false),
            Av1Failure::Rejected
        );
        // The header error still rules AV1 out after a verified segment.
        let mut gate = Av1Gate::default();
        gate.on_segment_verified();
        assert_eq!(
            gate.on_writer_failure(Av1, MF_E_SINK_HEADERS_NOT_FOUND, false),
            Av1Failure::Rejected
        );
    }

    #[test]
    fn an_av1_writer_that_hangs_before_its_first_verified_segment_rules_av1_out() {
        // 1.5's guard against a stalling AV1 path was its self-test timeout. Here the
        // self-test's no answer keeps AV1, so a hang at runtime has to rule it out.
        let mut gate = Av1Gate::default();
        assert_eq!(gate.on_writer_hang(Av1), Av1Failure::Rejected);
        assert!(gate.rejected());
        assert_eq!(gate.on_writer_hang(Av1), Av1Failure::AlreadyOut);
        // A hang has nothing to do with the colour tags: no DropTags round first.
        // After a verified segment it is a device loss H.264 would not survive either.
        let mut proven = Av1Gate::default();
        proven.on_segment_verified();
        assert_eq!(proven.on_writer_hang(Av1), Av1Failure::Engine);
        assert!(!proven.rejected());
        assert_eq!(Av1Gate::default().on_writer_hang(H264), Av1Failure::Engine);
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

    #[test]
    fn pick_video_table() {
        assert_eq!(pick_video(true, false, true), (Av1, Depth::Ten));
        assert_eq!(pick_video(false, false, false), (H264, Depth::Eight));
        assert_eq!(pick_video(true, false, false), (Av1, Depth::Eight));
        assert_eq!(pick_video(true, true, false), (H264, Depth::Eight));
    }

    #[test]
    fn hdr_failure_never_poisons_av1() {
        let mut hdr = HdrGate::default();
        let av1 = Av1Gate::default();
        assert!(hdr.on_writer_failure(0x8000_4005_u32 as i32, 3));
        assert!(hdr.rejected());
        assert!(!hdr.allows());
        assert!(av1.allows(true));
        assert!(!av1.rejected());
    }

    #[test]
    fn av1_verify_never_verifies_hdr() {
        let mut av1 = Av1Gate::default();
        av1.on_segment_verified();
        let mut hdr = HdrGate::default();
        assert!(!hdr.verified());
        assert!(hdr.on_writer_failure(0x8000_4005_u32 as i32, 3));
    }

    #[test]
    fn hdr_failure_after_verify() {
        let mut hdr = HdrGate::default();
        hdr.on_segment_verified();
        assert!(hdr.verified());
        assert!(!hdr.on_writer_failure(0x8000_4005_u32 as i32, 3));
        assert!(!hdr.rejected());
        assert!(hdr.on_writer_failure(MF_E_SINK_HEADERS_NOT_FOUND, 3));
        assert!(
            !hdr.on_writer_failure(MF_E_SINK_HEADERS_NOT_FOUND, 3),
            "already out"
        );
    }

    #[test]
    fn hdr_writer_open_failures() {
        // Before the first verified segment one refusal is enough.
        let mut g = HdrGate::default();
        assert!(g.on_writer_open_failure());
        assert!(g.rejected());
        // Afterwards a streak of HDR_OPEN_FAILURE_LIMIT poisons; an open in between resets it.
        let mut v = HdrGate::default();
        v.on_segment_verified();
        for _ in 1..HDR_OPEN_FAILURE_LIMIT {
            assert!(!v.on_writer_open_failure());
        }
        v.on_writer_opened();
        for _ in 1..HDR_OPEN_FAILURE_LIMIT {
            assert!(!v.on_writer_open_failure());
        }
        assert!(!v.rejected());
        assert!(v.on_writer_open_failure());
        assert!(v.rejected());
        assert!(!v.on_writer_open_failure(), "already out");
    }

    #[test]
    fn hdr_start_failures() {
        // A streak of HDR_START_FAILURE_LIMIT failed HDR10 starts rules HDR out; a
        // started HDR10 engine in between resets it, verified or not.
        let mut g = HdrGate::default();
        for _ in 1..HDR_START_FAILURE_LIMIT {
            assert!(!g.on_start_failure());
        }
        g.on_started();
        for _ in 1..HDR_START_FAILURE_LIMIT {
            assert!(!g.on_start_failure());
        }
        assert!(!g.rejected());
        assert!(g.on_start_failure());
        assert!(g.rejected());
        assert!(!g.on_start_failure(), "already out");
    }

    #[test]
    fn hdr_self_test_claim() {
        let mut g = HdrGate::default();
        assert!(g.try_claim_self_test());
        assert!(!g.try_claim_self_test());
        let mut r = HdrGate::default();
        assert!(r.reject());
        assert!(!r.reject());
        assert!(!r.try_claim_self_test());
    }

    #[test]
    fn route_failure_table() {
        assert_eq!(route_failure(Depth::Ten), FailureGate::Hdr);
        assert_eq!(route_failure(Depth::Eight), FailureGate::Av1);
    }

    #[test]
    fn hdr_poison_tag() {
        assert!(is_hdr_poison(&format!("{HDR_POISON_TAG}writer failed")));
        assert!(!is_hdr_poison("writer failed"));
        assert!(!is_hdr_poison(" hdr-poison: x"));
    }

    #[test]
    fn hdr_constants() {
        assert!(HDR10_SELF_TEST_TIMEOUT <= AV1_SELF_TEST_WORST_CASE);
        assert!(!std::hint::black_box(CONVERT_SDR_ON_HDR));
        assert_eq!(crate::hdr_math::MAX_FALL_NITS, 400);
        assert_eq!(crate::hdr_math::DEFAULT_MAX_CLL_NITS, 1000);
    }
}
