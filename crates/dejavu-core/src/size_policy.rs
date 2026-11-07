//! What the background shrink decides before any file is opened: which clips are
//! shrunk, the quality bar and the VMAF windows.
//! Pure: the encode, the verify and the swap live in `dejavu-win`.

use crate::library::parse_clip_name;

/// The VMAF score a shrunk copy must reach against its source.
pub const VMAF_BAR: f64 = 95.0;
/// The allowed error of the VMAF port against libvmaf's default model, per clip mean. Never set
/// below the measured error. Measured 2026-11-06 (gated `dejavu-win` test `vmaf`, libvmaf in
/// ffmpeg 8.0.1, SVT-AV1 CRF 20/35/50 on testsrc2, mandelbrot and the spike's HUD scene, 120
/// 1080p frames each): worst per-clip |d| 0.0154, worst per-frame |d| 0.050, so 0.1 stands.
pub const VMAF_PORT_MARGIN: f64 = 0.1;

pub const SHRINK_PRESET: u8 = 4;
/// Tried in order: the smaller file first, then a safer one.
pub const SHRINK_CRF_LADDER: [u8; 2] = [32, 26];
pub const SHRINK_KEYFRAME_SECONDS: u32 = 2;
/// A shrink that saves less than this share is thrown away.
pub const SHRINK_MIN_SAVING: f64 = 0.15;
pub const SHRINK_MIN_AGE_SECS: i64 = 600;
pub const SHRINK_MIN_SECONDS: i64 = 2;
pub const SHRINK_MAX_ATTEMPTS: u32 = 2;
/// Off until the owner decides whether clips saved before shrink was on are shrunk too.
pub const SHRINK_BACKFILL: bool = false;

/// Frames per VMAF window.
pub const VMAF_WINDOW: u32 = 24;

const TICKS_PER_SEC: i64 = 10_000_000;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x40000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceCodec {
    H264,
    Av1,
    Other,
}

impl SourceCodec {
    /// The video sample entry's fourcc.
    pub fn from_fourcc(c: [u8; 4]) -> SourceCodec {
        match &c {
            b"avc1" | b"avc3" => SourceCodec::H264,
            b"av01" => SourceCodec::Av1,
            _ => SourceCodec::Other,
        }
    }

    fn marker_name(self) -> &'static str {
        match self {
            SourceCodec::H264 => "h264",
            SourceCodec::Av1 => "av1",
            SourceCodec::Other => "other",
        }
    }
}

/// What this PC can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub hw_av1_decode: bool,
    /// Any AV1 decoder Media Foundation can load, hardware or software.
    pub av1_decode_any: bool,
}

/// One clip as the shrink sees it. The media fields are filled only for local files.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub file_name: String,
    pub age_secs: i64,
    pub duration_100ns: i64,
    pub codec: SourceCodec,
    pub bit_depth: u8,
    /// `read_info_path` returned `Mp4Error::Fragmented`.
    pub fragmented: bool,
    /// The file carries the `dejv` marker.
    pub marked: bool,
    /// A trim of a shrunk clip.
    pub derived: bool,
    pub attempts: u32,
    /// From the file attributes alone, read before any open.
    pub cloud_only: bool,
    /// The mtime is earlier than `prefs.json` `shrinkSince`.
    pub before_backfill: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Skip {
    NotDejaVuClip,
    CloudOnly,
    AlreadyShrunk,
    DerivedFromShrunk,
    BeforeBackfill,
    TooYoung,
    TooShort,
    Fragmented,
    NoHardwareAv1Decode,
    NoAv1Decoder,
    UnsupportedCodec,
    HighBitDepth,
    GaveUp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Shrink,
    Skip(Skip),
}

/// A file whose data is not on this disk: opening it would download it.
pub fn is_cloud_only(attributes: u32) -> bool {
    attributes
        & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_OFFLINE)
        != 0
}

/// The `dejv` marker of a shrunk clip. No VMAF: the marker is written before verify scores.
pub fn marker_json(from: SourceCodec, src_bytes: u64, crf: u8) -> String {
    format!(
        r#"{{"v":1,"from":"{}","srcBytes":{src_bytes},"crf":{crf}}}"#,
        from.marker_name()
    )
}

/// The `dejv` marker of a trim of a shrunk clip, wrapping the source's marker.
pub fn derived_marker_json(source_marker: &str) -> String {
    format!(r#"{{"v":1,"derived":true,"of":{source_marker}}}"#)
}

/// Whether the background shrink takes this clip. The checks run in a fixed order, so the
/// first reason that applies is the one logged.
pub fn decide(c: &Candidate, caps: &Caps) -> Decision {
    let skip = |s| Decision::Skip(s);
    let name = parse_clip_name(&c.file_name);
    if name.stamp.is_none() {
        return skip(Skip::NotDejaVuClip);
    }
    // Before any media field: those are not filled for a cloud-only file.
    if c.cloud_only {
        return skip(Skip::CloudOnly);
    }
    if c.marked {
        return skip(Skip::AlreadyShrunk);
    }
    if c.derived {
        return skip(Skip::DerivedFromShrunk);
    }
    if c.before_backfill && !SHRINK_BACKFILL {
        return skip(Skip::BeforeBackfill);
    }
    if c.attempts >= SHRINK_MAX_ATTEMPTS {
        return skip(Skip::GaveUp);
    }
    if c.age_secs < SHRINK_MIN_AGE_SECS {
        return skip(Skip::TooYoung);
    }
    if c.duration_100ns < SHRINK_MIN_SECONDS * TICKS_PER_SEC {
        return skip(Skip::TooShort);
    }
    if c.fragmented {
        return skip(Skip::Fragmented);
    }
    if c.bit_depth > 8 {
        return skip(Skip::HighBitDepth);
    }
    match c.codec {
        SourceCodec::Other => skip(Skip::UnsupportedCodec),
        SourceCodec::H264 if !caps.hw_av1_decode => skip(Skip::NoHardwareAv1Decode),
        // Verify decodes the output through MF: without a decoder it could never pass.
        SourceCodec::Av1 if !caps.av1_decode_any => skip(Skip::NoAv1Decoder),
        SourceCodec::H264 | SourceCodec::Av1 => Decision::Shrink,
    }
}

/// The reason a clip was not shrunk, for the log and Settings.
pub fn skip_text(s: &Skip) -> &'static str {
    match s {
        Skip::NotDejaVuClip => "not a DejaVu clip",
        Skip::CloudOnly => "stored in the cloud only",
        Skip::AlreadyShrunk => "already re-encoded",
        Skip::DerivedFromShrunk => "made from a re-encoded clip",
        Skip::BeforeBackfill => "saved before re-encoding was turned on",
        Skip::TooYoung => "saved less than 10 minutes ago",
        Skip::TooShort => "shorter than 2 seconds",
        Skip::Fragmented => "a fragmented MP4",
        Skip::NoHardwareAv1Decode => "this PC has no hardware AV1 decoder",
        Skip::NoAv1Decoder => "this PC has no AV1 decoder",
        Skip::UnsupportedCodec => "an unsupported video format",
        Skip::HighBitDepth => "an HDR or 10-bit clip",
        Skip::GaveUp => "re-encoding did not reach the quality bar",
    }
}

/// Whether a shrunk file saves enough to replace its source.
pub fn worthwhile(src_bytes: u64, out_bytes: u64) -> bool {
    out_bytes as f64 <= src_bytes as f64 * (1.0 - SHRINK_MIN_SAVING)
}

/// How far past the bar a shrink's projected size must be, times the share of frames
/// still to come, before it stops early. See [`projected_too_big`].
pub const SHRINK_PROJECT_MARGIN: f64 = 0.2;

/// What a running shrink knows about its size, for [`projected_too_big`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SizeSoFar {
    /// Media bytes written, video and audio.
    pub written: u64,
    /// Source audio bytes not written yet. Audio is copied byte for byte, so this is exact.
    pub audio_left: u64,
    /// Video frames written, and their bytes.
    pub frames_out: u32,
    pub video_out: u64,
    /// The source's video bytes for its first `frames_out` samples, and for the rest.
    pub src_video_done: u64,
    pub src_video_left: u64,
    pub frames_total: u32,
}

/// The media size a shrink is heading for: what is written, the audio left, and the rest
/// of the source's video scaled by the output-to-source ratio so far. The source's encoder
/// spends more bits on the same busy scenes, so the ratio holds where bytes per frame
/// would not. Without source sizes it falls back to bytes per frame out. `None` before
/// the first frame is out.
pub fn projected_bytes(s: &SizeSoFar) -> Option<u64> {
    if s.frames_out == 0 || s.video_out == 0 {
        return None;
    }
    let rest = if s.src_video_done > 0 {
        s.src_video_left as f64 * s.video_out as f64 / s.src_video_done as f64
    } else {
        let left = s.frames_total.saturating_sub(s.frames_out) as f64;
        left * s.video_out as f64 / s.frames_out as f64
    };
    Some(
        s.written
            .saturating_add(s.audio_left)
            .saturating_add(rest as u64),
    )
}

/// Whether a shrink stops early as too big: once at least `min_frames` frames are out
/// (one keyframe interval, so the sample holds a key frame), its projection is past
/// `max_bytes` by more than [`SHRINK_PROJECT_MARGIN`] times the share of frames still to
/// come. A clip well over the bar stops after its first interval; a borderline one runs
/// on toward the exact byte check, so a busy opening does not throw away a clip that
/// would have saved enough.
pub fn projected_too_big(s: &SizeSoFar, min_frames: u32, max_bytes: u64) -> bool {
    if s.frames_out < min_frames.max(1) {
        return false;
    }
    let Some(p) = projected_bytes(s) else {
        return false;
    };
    let left = if s.frames_total == 0 {
        0.0
    } else {
        s.frames_total.saturating_sub(s.frames_out) as f64 / s.frames_total as f64
    };
    p as f64 > max_bytes as f64 * (1.0 + SHRINK_PROJECT_MARGIN * left)
}

/// Encoder threads for a background job: half the logical CPUs, at least one.
pub fn encode_threads(logical_cpus: u32) -> u32 {
    (logical_cpus / 2).max(1)
}

/// A run of frames VMAF scores: `first..first + len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub first: u32,
    pub len: u32,
}

/// The windows verify scores: one per 10 s (4 to 12), spread evenly from frame 1 to
/// frame `frames - 2`, so every scored frame has both neighbours for motion2.
pub fn vmaf_windows(frames: u32, duration_100ns: i64) -> Vec<Window> {
    if frames < 3 {
        return Vec::new();
    }
    if frames < VMAF_WINDOW + 2 {
        return vec![Window {
            first: 1,
            len: frames - 2,
        }];
    }
    let count = (duration_100ns / TICKS_PER_SEC / 10).clamp(4, 12) as u64;
    // The last window ends at frame `frames - 2`.
    let last_first = (frames - 1 - VMAF_WINDOW) as u64;
    let mut out: Vec<Window> = Vec::new();
    for i in 0..count {
        let first = (1 + i * (last_first - 1) / (count - 1)) as u32;
        match out.last_mut() {
            Some(prev) if first < prev.first + prev.len => {
                prev.len = first + VMAF_WINDOW - prev.first;
            }
            _ => out.push(Window {
                first,
                len: VMAF_WINDOW,
            }),
        }
    }
    out
}

/// Every window clears the bar plus the port's margin, and there is at least one.
pub fn passes(window_means: &[f64], margin: f64) -> bool {
    !window_means.is_empty() && window_means.iter().all(|&m| m >= VMAF_BAR + margin)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPS: Caps = Caps {
        hw_av1_decode: true,
        av1_decode_any: true,
    };
    // e.g. the Store AV1 extension, software only
    const NO: Caps = Caps {
        hw_av1_decode: false,
        av1_decode_any: true,
    };
    const NONE: Caps = Caps {
        hw_av1_decode: false,
        av1_decode_any: false,
    };
    const CLIP: &str = "eldenring_2026-11-05_224512.mp4";

    fn c(n: &str, codec: SourceCodec) -> Candidate {
        Candidate {
            file_name: n.into(),
            age_secs: 3600,
            duration_100ns: 600_000_000,
            codec,
            bit_depth: 8,
            fragmented: false,
            marked: false,
            derived: false,
            attempts: 0,
            cloud_only: false,
            before_backfill: false,
        }
    }

    fn skip(s: Skip) -> Decision {
        Decision::Skip(s)
    }

    #[test]
    fn decide_by_codec_and_caps() {
        assert_eq!(decide(&c(CLIP, SourceCodec::H264), &CAPS), Decision::Shrink);
        assert_eq!(
            decide(&c(CLIP, SourceCodec::H264), &NO),
            skip(Skip::NoHardwareAv1Decode)
        );
        // The original codec.
        assert_eq!(decide(&c(CLIP, SourceCodec::Av1), &NO), Decision::Shrink);
        assert_eq!(
            decide(&c(CLIP, SourceCodec::Av1), &NONE),
            skip(Skip::NoAv1Decoder)
        );
        assert_eq!(
            decide(&c(CLIP, SourceCodec::Other), &CAPS),
            skip(Skip::UnsupportedCodec)
        );
    }

    #[test]
    fn decide_names() {
        assert_eq!(
            decide(&c("My video.mp4", SourceCodec::H264), &CAPS),
            skip(Skip::NotDejaVuClip)
        );
        // A foreign name wins over every other field.
        let mut f = c("My video.mp4", SourceCodec::H264);
        f.cloud_only = true;
        assert_eq!(decide(&f, &CAPS), skip(Skip::NotDejaVuClip));
        // Trims, emergencies and runs are still clips.
        for n in [
            "eldenring_2026-11-05_224512_trim.mp4",
            "eldenring_2026-11-05_224512_emergency_2.mp4",
            "recovered_2026-11-05_224512.mp4",
        ] {
            assert_eq!(
                decide(&c(n, SourceCodec::H264), &CAPS),
                Decision::Shrink,
                "{n}"
            );
        }
    }

    #[test]
    fn decide_order() {
        // Every field set: each step, cleared in order, exposes the next reason.
        let mut x = c(CLIP, SourceCodec::Other);
        x.cloud_only = true;
        x.marked = true;
        x.derived = true;
        x.before_backfill = true;
        x.attempts = 2;
        x.age_secs = 599;
        x.duration_100ns = 19_000_000;
        x.fragmented = true;
        x.bit_depth = 10;
        let caps = NONE;
        assert_eq!(decide(&x, &caps), skip(Skip::CloudOnly));
        x.cloud_only = false;
        assert_eq!(decide(&x, &caps), skip(Skip::AlreadyShrunk));
        x.marked = false;
        assert_eq!(decide(&x, &caps), skip(Skip::DerivedFromShrunk));
        x.derived = false;
        assert_eq!(decide(&x, &caps), skip(Skip::BeforeBackfill));
        x.before_backfill = false;
        assert_eq!(decide(&x, &caps), skip(Skip::GaveUp));
        x.attempts = 1;
        assert_eq!(decide(&x, &caps), skip(Skip::TooYoung));
        x.age_secs = 600;
        assert_eq!(decide(&x, &caps), skip(Skip::TooShort));
        x.duration_100ns = 20_000_000;
        assert_eq!(decide(&x, &caps), skip(Skip::Fragmented));
        x.fragmented = false;
        assert_eq!(decide(&x, &caps), skip(Skip::HighBitDepth));
        x.bit_depth = 8;
        assert_eq!(decide(&x, &caps), skip(Skip::UnsupportedCodec));
        x.codec = SourceCodec::H264;
        assert_eq!(decide(&x, &CAPS), Decision::Shrink);
    }

    #[test]
    fn fourcc_and_markers() {
        assert_eq!(SourceCodec::from_fourcc(*b"avc1"), SourceCodec::H264);
        assert_eq!(SourceCodec::from_fourcc(*b"avc3"), SourceCodec::H264);
        assert_eq!(SourceCodec::from_fourcc(*b"av01"), SourceCodec::Av1);
        assert_eq!(SourceCodec::from_fourcc(*b"hvc1"), SourceCodec::Other);
        assert!(is_cloud_only(0x400000));
        assert!(is_cloud_only(0x40000));
        assert!(is_cloud_only(0x1000));
        assert!(!is_cloud_only(0x20 | 0x80000));
        assert_eq!(
            marker_json(SourceCodec::Av1, 56_839_023, 32),
            r#"{"v":1,"from":"av1","srcBytes":56839023,"crf":32}"#
        );
        assert_eq!(
            marker_json(SourceCodec::H264, 1, 26),
            r#"{"v":1,"from":"h264","srcBytes":1,"crf":26}"#
        );
        let m = marker_json(SourceCodec::H264, 7, 32);
        assert_eq!(
            derived_marker_json(&m),
            r#"{"v":1,"derived":true,"of":{"v":1,"from":"h264","srcBytes":7,"crf":32}}"#
        );
        for s in [Skip::NotDejaVuClip, Skip::GaveUp, Skip::HighBitDepth] {
            assert!(!skip_text(&s).is_empty());
            assert!(!skip_text(&s).contains('\u{2014}'));
        }
    }

    #[test]
    fn savings_and_threads() {
        assert!(worthwhile(100, 85));
        assert!(!worthwhile(100, 86));
        assert!(!worthwhile(0, 1));
        assert_eq!(encode_threads(16), 8);
        assert_eq!(encode_threads(1), 1);
        assert_eq!(encode_threads(0), 1);
    }

    #[test]
    fn windows() {
        // 60 s at 60 fps.
        let w = vmaf_windows(3600, 600_000_000);
        assert_eq!(w.len(), 6);
        assert_eq!(w[0].first, 1);
        let last = w.last().unwrap();
        assert_eq!(
            last.first + last.len - 1,
            3598,
            "the last ends at frames - 2"
        );
        assert!(w.iter().all(|x| x.len == VMAF_WINDOW));
        assert_eq!(
            vmaf_windows(20, 3_333_333),
            vec![Window { first: 1, len: 18 }]
        );
        assert!(vmaf_windows(2, 1).is_empty());
        assert_eq!(vmaf_windows(3, 1), vec![Window { first: 1, len: 1 }]);
        assert_eq!(vmaf_windows(36_000, 6_000_000_000).len(), 12);
        // Short clips still get 4 windows; overlapping ones merge.
        assert_eq!(vmaf_windows(600, 100_000_000).len(), 4);
        let m = vmaf_windows(40, 6_000_000);
        assert_eq!(m, vec![Window { first: 1, len: 38 }]);
        for (frames, d) in [
            (26u32, 4_000_000i64),
            (27, 1),
            (61, 10_000_000),
            (100_000, 1),
        ] {
            let w = vmaf_windows(frames, d);
            assert_eq!(w[0].first, 1);
            let l = w.last().unwrap();
            assert_eq!(l.first + l.len - 1, frames - 2, "{frames}");
            assert!(w.windows(2).all(|p| p[0].first + p[0].len < p[1].first + 1));
        }
    }

    #[test]
    fn passes_needs_every_window() {
        assert!(passes(&[95.2, 96.0], 0.1));
        assert!(!passes(&[95.09, 99.0], 0.1));
        assert!(!passes(&[], 0.1));
    }

    /// 600 frames, source video 10 MB spread evenly, no audio, output at `ratio` of the
    /// source after `out` frames.
    fn even(out: u32, ratio: f64) -> SizeSoFar {
        let per = 10_000_000 / 600;
        let done = per * out as u64;
        let video_out = (done as f64 * ratio) as u64;
        SizeSoFar {
            written: video_out,
            audio_left: 0,
            frames_out: out,
            video_out,
            src_video_done: done,
            src_video_left: 10_000_000 - done,
            frames_total: 600,
        }
    }

    #[test]
    fn projection_scales_the_rest_of_the_source() {
        // First 120 frames cheap in both; the output runs at half the source.
        let s = SizeSoFar {
            written: 600_000,
            audio_left: 400_000,
            frames_out: 120,
            video_out: 500_000,
            src_video_done: 1_000_000,
            src_video_left: 9_000_000,
            frames_total: 600,
        };
        assert_eq!(projected_bytes(&s), Some(600_000 + 400_000 + 4_500_000));
        // Without source sizes: bytes per frame out.
        let p = SizeSoFar {
            src_video_done: 0,
            src_video_left: 0,
            ..s
        };
        assert_eq!(
            projected_bytes(&p),
            Some(600_000 + 400_000 + 480 * 500_000 / 120)
        );
        assert_eq!(projected_bytes(&SizeSoFar::default()), None);
    }

    #[test]
    fn far_over_the_bar_stops_after_the_first_interval() {
        let bar = 8_500_000;
        assert!(!projected_too_big(&even(119, 1.5), 120, bar), "before min");
        assert!(projected_too_big(&even(120, 1.5), 120, bar));
        // Saving nothing (1.18 x the bar) also stops at the first interval.
        let first = (60..=600).find(|&n| projected_too_big(&even(n, 1.0), 120, bar));
        assert!(first.is_some_and(|n| n <= 120), "{first:?}");
    }

    #[test]
    fn borderline_runs_on_and_under_the_bar_never_stops() {
        let bar = 8_500_000;
        // 10 % over the bar: the margin is 0.2 x share left, so it stops past half way.
        let first = (120..=600).find(|&n| projected_too_big(&even(n, 0.935), 120, bar));
        assert!(first.is_some_and(|n| n > 300 && n < 600), "{first:?}");
        for n in [120, 300, 599, 600] {
            assert!(!projected_too_big(&even(n, 0.84), 120, bar), "{n}");
        }
        // Frames past the table's count (a decoder emitting extra) do not panic.
        assert!(!projected_too_big(&even(600, 0.5), 120, bar));
        let mut extra = even(600, 0.5);
        extra.frames_out = 700;
        assert!(!projected_too_big(&extra, 120, bar));
    }
}
