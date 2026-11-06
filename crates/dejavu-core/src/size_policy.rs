//! What the background shrink and the Discord export decide before any file is opened:
//! which clips are shrunk, the quality bar, the VMAF windows and the export's size budget.
//! Pure: the encode, the verify and the swap live in `dejavu-win`.

use crate::library::parse_clip_name;

/// The VMAF score a shrunk or exported copy must reach against its source.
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

pub const DISCORD_LIMIT_BYTES: u64 = 10_000_000;
pub const EXPORT_TARGET_BYTES: u64 = 9_700_000;
/// Bytes per second of the track-1 mix in an export.
pub const EXPORT_AUDIO_MIX_BPS: u32 = 16_000;
/// Bytes per second of every other audio track in an export.
pub const EXPORT_AUDIO_EXTRA_BPS: u32 = 12_000;
pub const EXPORT_MIN_VIDEO_KBPS: u32 = 200;
pub const EXPORT_MIN_BPP: f64 = 0.009;
pub const EXPORT_MAX_ATTEMPTS: u32 = 3;
pub const EXPORT_WATCHABLE_VMAF: f64 = 70.0;

/// Frames per VMAF window.
pub const VMAF_WINDOW: u32 = 24;

const TICKS_PER_SEC: i64 = 10_000_000;
/// The frame rate the export budget assumes for its container overhead.
const BUDGET_FPS: f64 = 60.0;
/// AAC frames per second per track at 48 kHz (48_000 / 1024).
const AAC_FRAMES_PER_SEC: f64 = 46.875;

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
    Export,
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
    if name.discord {
        return skip(Skip::Export);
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
        Skip::Export => "a Discord export",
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

/// One export size and speed. `width` is the long side for the table; `pick_rung` returns
/// the output size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rung {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub preset: u8,
}

/// The export ladder, best first.
pub const RUNGS: [Rung; 4] = [
    Rung {
        width: 1920,
        height: 1080,
        fps: 60,
        preset: 6,
    },
    Rung {
        width: 1920,
        height: 1080,
        fps: 30,
        preset: 6,
    },
    Rung {
        width: 1280,
        height: 720,
        fps: 30,
        preset: 4,
    },
    Rung {
        width: 960,
        height: 540,
        fps: 30,
        preset: 4,
    },
];

/// How an export's bytes are shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub video_kbps: u32,
    pub audio_bytes: u64,
    pub overhead_bytes: u64,
}

/// The `moov` and box overhead estimate for an MP4 with this many samples.
pub fn container_overhead(video_frames: u64, audio_frames: u64) -> u64 {
    8_192 + 16 * (video_frames + audio_frames)
}

/// The video bitrate that fits `target` bytes after the audio and the container.
pub fn export_budget(duration_100ns: i64, audio_tracks: u32, target: u64) -> Budget {
    let d = duration_100ns.max(0);
    let rate = if audio_tracks == 0 {
        0
    } else {
        EXPORT_AUDIO_MIX_BPS as u64 + (audio_tracks as u64 - 1) * EXPORT_AUDIO_EXTRA_BPS as u64
    };
    let audio_bytes = (d as u128 * rate as u128 / TICKS_PER_SEC as u128) as u64;
    let secs = d as f64 / TICKS_PER_SEC as f64;
    let video_frames = (secs * BUDGET_FPS).ceil() as u64;
    let audio_frames = (secs * AAC_FRAMES_PER_SEC * audio_tracks as f64).ceil() as u64;
    let overhead_bytes = container_overhead(video_frames, audio_frames);
    let video_kbps = if d == 0 {
        0
    } else {
        let left = target
            .saturating_sub(audio_bytes)
            .saturating_sub(overhead_bytes);
        (left as u128 * 8 * TICKS_PER_SEC as u128 / d as u128 / 1000).min(u32::MAX as u128) as u32
    };
    Budget {
        video_kbps,
        audio_bytes,
        overhead_bytes,
    }
}

fn even(v: u64) -> u32 {
    (v.max(2) & !1).min(u32::MAX as u64 & !1) as u32
}

/// The rung's output size for a source, keeping the source's aspect, or `None` when the
/// rung is larger than the source. Landscape matches by height; portrait puts the rung's
/// long side on the source's long side.
fn fit(src_w: u32, src_h: u32, r: &Rung) -> Option<(u32, u32)> {
    let (sw, sh) = (src_w as u64, src_h as u64);
    if sh > sw {
        let long = r.width as u64;
        (sh >= long).then(|| (even((sw * long + sh / 2) / sh), even(long)))
    } else {
        let h = r.height as u64;
        (sh >= h).then(|| (even((sw * h + sh / 2) / sh), even(h)))
    }
}

/// The export size and speed for a source `(width, height, fps)` at `video_kbps`, or
/// `None` when the bitrate is below `EXPORT_MIN_VIDEO_KBPS` (the clip must be trimmed).
pub fn pick_rung(src: (u32, u32, u32), video_kbps: u32) -> Option<Rung> {
    if video_kbps < EXPORT_MIN_VIDEO_KBPS {
        return None;
    }
    let (sw, sh, sfps) = src;
    if sw == 0 || sh == 0 {
        return None;
    }
    let sized = |any_fps: bool| -> Vec<Rung> {
        RUNGS
            .iter()
            .filter(|r| any_fps || r.fps <= sfps)
            .filter_map(|r| {
                fit(sw, sh, r).map(|(width, height)| Rung {
                    width,
                    height,
                    fps: r.fps.min(sfps.max(1)),
                    preset: r.preset,
                })
            })
            .collect()
    };
    let mut eligible = sized(false);
    if eligible.is_empty() {
        // A source slower than every rung (24 or 25 fps) keeps its own rate.
        eligible = sized(true);
    }
    let bpp =
        |r: &Rung| video_kbps as f64 * 1000.0 / (r.width as f64 * r.height as f64 * r.fps as f64);
    if let Some(r) = eligible.iter().find(|r| bpp(r) >= EXPORT_MIN_BPP) {
        return Some(*r);
    }
    if let Some(r) = eligible.last() {
        return Some(*r);
    }
    // A source smaller or slower than every rung keeps its own size, at most 30 fps.
    Some(Rung {
        width: even(sw as u64),
        height: even(sh as u64),
        fps: sfps.clamp(1, 30),
        preset: RUNGS[RUNGS.len() - 1].preset,
    })
}

/// The bitrate for the next attempt after one came out at `got_bytes`.
pub fn next_kbps(kbps: u32, got_bytes: u64, target: u64) -> u32 {
    if got_bytes == 0 {
        return kbps.max(1);
    }
    let next = kbps as f64 * target as f64 * 0.97 / got_bytes as f64;
    (next.floor().min(u32::MAX as f64) as u32).max(1)
}

/// The longest whole number of seconds that still fits the export at the lowest bitrate.
pub fn max_fit_seconds(audio_tracks: u32) -> u32 {
    let mut best = 0;
    for d in 1..=100_000u32 {
        let b = export_budget(d as i64 * TICKS_PER_SEC, audio_tracks, EXPORT_TARGET_BYTES);
        if b.video_kbps < EXPORT_MIN_VIDEO_KBPS {
            break;
        }
        best = d;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::parse_clip_name;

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
        // The Export case must hold because of the discord flag, not through a missing stamp.
        assert!(
            parse_clip_name("eldenring_2026-11-05_224512_discord.mp4")
                .stamp
                .is_some()
        );
        assert!(parse_clip_name("eldenring_2026-11-05_224512_discord.mp4").discord);
        assert!(parse_clip_name("valorant_2026-11-05_211903_trim_discord_2.mp4").discord);
        assert!(!parse_clip_name("valorant_2026-11-05_211903_trim_2.mp4").discord);
        assert_eq!(
            decide(
                &c("eldenring_2026-11-05_224512_discord.mp4", SourceCodec::Av1),
                &CAPS
            ),
            skip(Skip::Export)
        );
        assert_eq!(
            decide(&c("My video.mp4", SourceCodec::H264), &CAPS),
            skip(Skip::NotDejaVuClip)
        );
        // A foreign name wins over every other field.
        let mut f = c("My video.mp4", SourceCodec::H264);
        f.cloud_only = true;
        assert_eq!(decide(&f, &CAPS), skip(Skip::NotDejaVuClip));
        // An export wins over cloud-only.
        let mut e = c("eldenring_2026-11-05_224512_discord.mp4", SourceCodec::H264);
        e.cloud_only = true;
        assert_eq!(decide(&e, &CAPS), skip(Skip::Export));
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

    #[test]
    fn export_budget_and_rungs() {
        let b = export_budget(1_200_000_000, 1, EXPORT_TARGET_BYTES); // 120 s, one track
        assert_eq!(b.audio_bytes, 1_920_000);
        assert!((480..=520).contains(&b.video_kbps), "{}", b.video_kbps);
        let b2 = export_budget(1_200_000_000, 2, EXPORT_TARGET_BYTES);
        assert_eq!(b2.audio_bytes, 3_360_000);
        assert!(b2.video_kbps < b.video_kbps);
        assert_eq!(export_budget(0, 1, EXPORT_TARGET_BYTES).video_kbps, 0);
        assert_eq!(
            export_budget(100_000_000_000, 1, EXPORT_TARGET_BYTES).video_kbps,
            0,
            "saturates"
        );
        assert_eq!(container_overhead(0, 0), 8_192);
        assert_eq!(container_overhead(10, 5), 8_192 + 240);

        assert_eq!(pick_rung((1920, 1080, 60), 2400).unwrap().fps, 60); // 30 s clip
        assert_eq!(pick_rung((1920, 1080, 60), 1150).unwrap().height, 1080); // 60 s
        assert_eq!(pick_rung((1920, 1080, 60), 500).unwrap().height, 720); // 120 s
        assert_eq!(pick_rung((1280, 720, 30), 2400).unwrap().width, 1280); // never upscale
        assert!(pick_rung((1920, 1080, 60), 150).is_none());
        // 1440p source, aspect kept.
        let r = pick_rung((2560, 1440, 120), 5000).unwrap();
        assert_eq!((r.width, r.height, r.fps), (1920, 1080, 60));
        // Ultrawide keeps its aspect at the rung's height.
        let r = pick_rung((3440, 1440, 60), 600).unwrap();
        assert_eq!(r.height, 720);
        assert_eq!(r.width % 2, 0);
        assert_eq!(r.width, 1720);
        // Portrait: the long side gets the rung's long side.
        let r = pick_rung((1080, 1920, 60), 500).unwrap();
        assert_eq!((r.width, r.height), (720, 1280));
        // The lowest bitrate gets the smallest rung.
        let r = pick_rung((1920, 1080, 60), EXPORT_MIN_VIDEO_KBPS).unwrap();
        assert_eq!((r.width, r.height, r.fps), (960, 540, 30));
        // A 24 fps source keeps 24 fps and still scales down.
        let r = pick_rung((1920, 1080, 24), 400).unwrap();
        assert_eq!((r.width, r.height, r.fps), (1280, 720, 24));
        // A 30 fps source never gets the 60 fps rung.
        assert_eq!(pick_rung((1920, 1080, 30), 5000).unwrap().fps, 30);
        // Smaller than every rung: its own size, at most 30 fps.
        let r = pick_rung((640, 360, 60), 1000).unwrap();
        assert_eq!((r.width, r.height, r.fps), (640, 360, 30));
    }

    #[test]
    fn retry_and_fit() {
        assert_eq!(next_kbps(1000, 11_300_000, 9_700_000), 832);
        assert_eq!(next_kbps(1, 100_000_000, 1), 1);
        assert_eq!(next_kbps(500, 0, 9_700_000), 500);
        let one = max_fit_seconds(1);
        assert!((220..=250).contains(&one), "{one}");
        assert!(
            export_budget(one as i64 * 10_000_000, 1, EXPORT_TARGET_BYTES).video_kbps
                >= EXPORT_MIN_VIDEO_KBPS
        );
        assert!(
            export_budget((one as i64 + 1) * 10_000_000, 1, EXPORT_TARGET_BYTES).video_kbps
                < EXPORT_MIN_VIDEO_KBPS
        );
        assert!(max_fit_seconds(3) < one);
    }
}
