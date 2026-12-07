//! Synthetic MP4 fixtures and the loopback test tone for the gated tests (not used by
//! the app).

use std::f64::consts::TAU;
use std::path::Path;

use dejavu_core::capture_math::{bitrate_for, frame_ticks, pack_rate, pack_size};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FLAGS, SND_LOOP, SND_MEMORY};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HSTRING, Interface, PCWSTR, Result};

use crate::mf::{create_audio_type, ensure_started, hr_text, sink_writer_attrs, write_pcm};

pub struct FixtureSpec {
    pub width: u32,
    pub height: u32,
    pub frames: u32,
    pub fps: u32,
    pub luma: u8,
    pub fragmented: bool,
    pub audio: bool,
}

const RATE: i64 = 48_000;

/// The fixture's video codec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FixtureCodec {
    #[default]
    H264,
    /// The hardware AV1 encoder; the fixture is refused with `Err("no AV1 encoder")`
    /// where `engine::av1_available()` is false, so callers SKIP.
    Av1,
}

/// Frequency of audio track `track` (0-based): 440, 660, 880 Hz, then on in 220 Hz
/// steps, so a test can tell the tracks apart.
pub fn fixture_track_hz(track: u32) -> f64 {
    440.0 + 220.0 * track as f64
}

/// Optional fixture features for the keyframe, trim and thumbnail tests.
#[derive(Debug, Clone, Default)]
pub struct FixtureExtras {
    /// Keyframe interval in frames, handed to the encoder as `CODECAPI_AVEncMPVGOPSize`
    /// in `SetInputMediaType`'s encoding parameters (NVENC reads it only there) and
    /// again through `ICodecAPI`.
    pub gop: Option<u32>,
    /// Frame `i` gets luma `16 + i * 200 / frames` instead of `spec.luma`.
    pub luma_ramp: bool,
    /// The frame index as 16 blocks of 64x32 px along the top-left, bit 0 first: luma 235
    /// for a 1, 16 for a 0 (the spike's strip). Needs a width of at least 1024.
    pub index_strip: bool,
    /// The video codec (H.264 by default).
    pub codec: FixtureCodec,
    /// AAC tracks to write; 0 means `spec.audio as u32`. Track `n` carries the sine at
    /// `fixture_track_hz(n)`.
    pub audio_tracks: u32,
    /// The tone is gated on and off in 100 ms blocks (`fixture_audio_on`), so the
    /// audio has an envelope a cross-correlation can lock onto (a plain sine repeats
    /// every few milliseconds).
    pub audio_marks: bool,
    /// Track titles in `trak` order. When non-empty its length overrides `audio_tracks`,
    /// and after writing the fixture is patched with `mp4_tracks::patch_file` (these
    /// names, `group_audio: true`).
    pub track_titles: Vec<String>,
    /// `track_silent[n]` makes track `n` silence; tracks past the end keep their tone.
    pub track_silent: Vec<bool>,
    /// Adds one more audio track after the others, as the last `trak`, carrying the
    /// first track's tone (the Mix copy of the per-app design). Without `track_titles`
    /// the tracks are titled "Mix", "Track 2" ... and "Mix (copy)", and the patch's
    /// `group_audio` gives the last one `tkhd` flags 2 like every non-first track. With
    /// `track_titles` the caller names the copy itself and the length already counts it.
    pub mix_copy_last: bool,
    /// Peak amplitude of the tones in 16-bit units (default 8000). A test that plays the
    /// file through the speakers passes `TONE_PEAK`.
    pub tone_peak: Option<f64>,
    /// Frames the encoder is told to make keys (`CODECAPI_AVEncVideoForceKeyFrame`, as
    /// the engine forces them), on top of the GOP's.
    pub force_keys: Vec<u32>,
    /// Paints the scrolling detail pattern instead of flat luma (see
    /// `write_detail_fixture`).
    pub detail: bool,
    /// Times frames as a capture does: each up to 3 ms off its slot, every 37th frame
    /// missing, each lasting until the next, all from `start_100ns`.
    pub capture_timing: bool,
    /// Time of the first frame (and of the audio's start), in 100 ns.
    pub start_100ns: i64,
}

/// Time of frame `i` of a fixture with `extras`, at `ft` per frame.
fn fixture_frame_time(extras: &FixtureExtras, i: i64, ft: i64) -> i64 {
    if !extras.capture_timing {
        return extras.start_100ns + i * ft;
    }
    // Skip every 37th slot: frame i lands in slot i + i / 36.
    let slot = i + i / 36;
    let jitter = (hash(slot as u32, 0, 0x7155) % 60_001) as i64 - 30_000;
    let jitter = if slot == 0 { 0 } else { jitter };
    extras.start_100ns + slot * ft + jitter
}

/// Length of one `audio_marks` block, in 48 kHz samples (100 ms).
pub const AUDIO_MARK_SAMPLES: u64 = 4800;

/// True when track `track`'s tone sounds at 48 kHz sample `n` of a fixture written with
/// `audio_marks`: about three blocks in four, in a pattern that does not repeat.
pub fn fixture_audio_on(track: u32, n: u64) -> bool {
    !hash((n / AUDIO_MARK_SAMPLES) as u32, track, 0x5EED).is_multiple_of(4)
}

impl FixtureExtras {
    /// The number of audio tracks the fixture gets.
    fn tracks(&self, spec: &FixtureSpec) -> u32 {
        if !self.track_titles.is_empty() {
            self.track_titles.len() as u32
        } else if self.audio_tracks == 0 {
            spec.audio as u32 + self.mix_copy_last as u32
        } else {
            self.audio_tracks + self.mix_copy_last as u32
        }
    }

    /// The tone of track `track` in a file of `total` audio tracks: the Mix copy (the
    /// last track with `mix_copy_last`) repeats the first track's tone.
    fn track_hz(&self, track: u32, total: u32) -> f64 {
        if self.mix_copy_last && total > 1 && track + 1 == total {
            fixture_track_hz(0)
        } else {
            fixture_track_hz(track)
        }
    }

    /// The titles patched into the file: the caller's, else the generated ones for a
    /// `mix_copy_last` file, else none.
    fn effective_titles(&self, total: u32) -> Vec<String> {
        if !self.track_titles.is_empty() {
            return self.track_titles.clone();
        }
        if !self.mix_copy_last || total < 2 {
            return Vec::new();
        }
        (0..total)
            .map(|i| match i {
                0 => "Mix".to_string(),
                i if i + 1 == total => "Mix (copy)".to_string(),
                i => format!("Track {}", i + 1),
            })
            .collect()
    }

    /// The tone amplitude in 16-bit units.
    fn amplitude(&self) -> f64 {
        self.tone_peak.unwrap_or(8000.0)
    }
}

/// The Media Foundation writer's `uuid` box (5ca708fb-328e-4205-a861-650eca0a9596).
const MF_WRITER_UUID: [u8; 16] = [
    0x5c, 0xa7, 0x08, 0xfb, 0x32, 0x8e, 0x42, 0x05, 0xa8, 0x61, 0x65, 0x0e, 0xca, 0x0a, 0x95, 0x96,
];

/// The Windows version Media Foundation stamped into the MP4 at `path` (its top-level
/// writer `uuid` box: a u32 length, then that many ASCII bytes), e.g. `10.0.26200.0`.
/// It is the version the writing process sees: `10.0.x` from a process whose manifest
/// declares Windows 10 (DejaVu.exe, and this crate's integration tests), `6.2.9200.0`
/// from one without. MF's reader times fragments differently by it (see
/// `reader_mistime_fixture` in tests/remux.rs).
pub fn mf_writer_version(path: &Path) -> Option<String> {
    let d = std::fs::read(path).ok()?;
    let mut i = 0usize;
    while i + 8 <= d.len() {
        let mut size = u32::from_be_bytes(d[i..i + 4].try_into().ok()?) as usize;
        let mut head = 8;
        if size == 1 {
            size = u64::from_be_bytes(d.get(i + 8..i + 16)?.try_into().ok()?) as usize;
            head = 16;
        } else if size == 0 {
            size = d.len() - i;
        }
        if size < head {
            return None;
        }
        if &d[i + 4..i + 8] == b"uuid" && d.get(i + head..i + head + 16)? == MF_WRITER_UUID {
            let body = d.get(i + head + 16..i.checked_add(size)?)?;
            let n = u32::from_be_bytes(body.get(..4)?.try_into().ok()?) as usize;
            return Some(String::from_utf8_lossy(body.get(4..4 + n)?).into_owned());
        }
        i = i.checked_add(size)?;
    }
    None
}

/// The (major, minor) Windows version this process is shown by `GetVersionExW`, which
/// the application manifest decides: 10.0 with a Windows 10 `supportedOS`, 6.2
/// without, whatever Windows actually runs.
pub fn process_windows_version() -> (u32, u32) {
    use windows::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};
    let mut v = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: `v` is a valid OSVERSIONINFOW with its size field set.
    unsafe { GetVersionExW(&mut v) }.expect("GetVersionExW");
    (v.dwMajorVersion, v.dwMinorVersion)
}

/// Writes `spec.frames` constant-luma NV12 frames (UV 128) through the in-box H.264
/// encoder, plus, with `audio`, a 440 Hz AAC 48 kHz stereo tone of the same length.
/// The tone is only written to the file, never played.
/// `fragmented` writes FMPEG4, shaped like 1.4 engine segments.
/// Whether this PC's hardware AV1 encoder writes AV1 at `width`x`height` that Media
/// Foundation reads back: false without one, and false at the sizes NVIDIA's AV1 MFT
/// pads (driver 621.47 on an RTX 5070 Ti: every frame below 1920x1088 is an override
/// the reader refuses with MF_E_BUFFERTOOSMALL; `Av1Gate::try_claim_self_test`). One
/// six-frame encode
/// per size, cached for the process.
pub fn av1_reads_back_at(width: u32, height: u32) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<(u32, u32), bool>>> = OnceLock::new();
    if !crate::engine::av1_available() {
        return false;
    }
    let seen = SEEN.get_or_init(Mutex::default);
    if let Some(&known) = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(width, height))
    {
        return known;
    }
    let path = std::env::temp_dir().join(format!(
        "dejavu-av1-readback-{}-{width}x{height}.mp4",
        std::process::id()
    ));
    let spec = FixtureSpec {
        width,
        height,
        frames: 6,
        fps: 30,
        luma: 128,
        fragmented: false,
        audio: false,
    };
    let extras = FixtureExtras {
        codec: FixtureCodec::Av1,
        ..FixtureExtras::default()
    };
    let ok = write(&path, &spec, &extras, None, 1_000_000).is_ok()
        && crate::mf::probe_video(&path, 3).is_ok_and(|p| p.frames > 0);
    let _ = std::fs::remove_file(&path);
    seen.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((width, height), ok);
    ok
}

/// For gated tests that encode AV1 at `width`x`height` through the hardware encoder and
/// read it back: prints a SKIP line and returns true where that cannot work on this PC
/// (no AV1 encoder, or one whose AV1 at this size does not read back,
/// `av1_reads_back_at`). A SKIP is not coverage.
pub fn skip_unless_av1_reads_back(width: u32, height: u32) -> bool {
    if av1_reads_back_at(width, height) {
        return false;
    }
    if crate::engine::av1_available() {
        println!(
            "SKIP: this PC's AV1 encoder writes {width}x{height} AV1 that Media Foundation cannot read back (NVIDIA's MFT pads frames below 1920x1088)"
        );
    } else {
        println!("SKIP: no hardware AV1 encoder and decoder");
    }
    true
}

pub fn write_fixture(path: &Path, spec: &FixtureSpec) -> std::result::Result<(), String> {
    write_fixture_ex(path, spec, &FixtureExtras::default())
}

/// `write_fixture` with a GOP size, a luma ramp, a frame-index strip, AV1 or more than
/// one audio track.
pub fn write_fixture_ex(
    path: &Path,
    spec: &FixtureSpec,
    extras: &FixtureExtras,
) -> std::result::Result<(), String> {
    if extras.codec == FixtureCodec::Av1 && !crate::engine::av1_available() {
        return Err("no AV1 encoder".into());
    }
    if extras.codec == FixtureCodec::Av1 && !av1_reads_back_at(spec.width, spec.height) {
        // Callers SKIP on this error; the line says why it is not "no encoder at all".
        println!(
            "AV1 at {}x{} does not read back through Media Foundation on this PC's encoder (NVIDIA's MFT pads frames below 1920x1088): no AV1 fixture",
            spec.width, spec.height
        );
        return Err("no AV1 encoder".into());
    }
    if extras.detail {
        let detail = Detail::new(spec.width as usize, spec.height as usize);
        let paint = |frame: &mut [u8], i: u32| detail.paint(frame, i);
        write(path, spec, extras, Some(&paint), bitrate_for(85)).map_err(hr_text)?;
    } else {
        write(path, spec, extras, None, 1_000_000).map_err(hr_text)?;
    }
    let titles = extras.effective_titles(extras.tracks(spec));
    if !titles.is_empty() {
        let patch = dejavu_core::mp4_tracks::TrackPatch {
            names: titles.into_iter().map(Some).collect(),
            group_audio: true,
            colr: None,
        };
        dejavu_core::mp4_tracks::patch_file(path, &patch)?;
    }
    Ok(())
}

/// Paints the whole NV12 frame `i` (Y plane, then interleaved UV).
type Painter<'a> = &'a dyn Fn(&mut [u8], u32);

/// A moving, high-detail clip for the shrink and VMAF tests: a scrolling noise texture
/// (coarse blobs plus fine grain, with some colour), a static HUD of thin text-like
/// lines in two corners and one fast block. `fps * seconds` frames, a 1 s GOP as
/// recordings have, encoded as AV1 where `engine::av1_available()`, else H.264, at the
/// High preset's bitrate. `audio_tracks` AAC tracks carry `fixture_track_hz(n)`.
pub fn write_detail_fixture(
    path: &Path,
    w: u32,
    h: u32,
    fps: u32,
    seconds: u32,
    audio_tracks: u32,
) -> std::result::Result<(), String> {
    let codec = if av1_reads_back_at(w, h) {
        FixtureCodec::Av1
    } else {
        FixtureCodec::H264
    };
    write_detail_fixture_as(path, w, h, fps, seconds, audio_tracks, codec)
}

/// `write_detail_fixture` in a chosen codec (an H.264 source on a PC with AV1, say).
/// `FixtureCodec::Av1` is refused with `Err("no AV1 encoder")` where there is none.
pub fn write_detail_fixture_as(
    path: &Path,
    w: u32,
    h: u32,
    fps: u32,
    seconds: u32,
    audio_tracks: u32,
    codec: FixtureCodec,
) -> std::result::Result<(), String> {
    write_detail_fixture_marked(path, w, h, fps, seconds, audio_tracks, codec, false)
}

/// `write_detail_fixture_as`, with `audio_marks` gating each track's tone so audio sync
/// can be measured by cross-correlation.
#[allow(clippy::too_many_arguments)]
pub fn write_detail_fixture_marked(
    path: &Path,
    w: u32,
    h: u32,
    fps: u32,
    seconds: u32,
    audio_tracks: u32,
    codec: FixtureCodec,
    audio_marks: bool,
) -> std::result::Result<(), String> {
    if codec == FixtureCodec::Av1 && !crate::engine::av1_available() {
        return Err("no AV1 encoder".into());
    }
    if codec == FixtureCodec::Av1 && !av1_reads_back_at(w, h) {
        println!(
            "AV1 at {w}x{h} does not read back through Media Foundation on this PC's encoder (NVIDIA's MFT pads frames below 1920x1088): no AV1 fixture"
        );
        return Err("no AV1 encoder".into());
    }
    if w < 128
        || h < 128
        || !w.is_multiple_of(2)
        || !h.is_multiple_of(2)
        || fps == 0
        || seconds == 0
    {
        return Err(format!(
            "bad detail fixture {w}x{h} at {fps} fps for {seconds} s"
        ));
    }
    let spec = FixtureSpec {
        width: w,
        height: h,
        frames: fps * seconds,
        fps,
        luma: 0,
        fragmented: false,
        audio: audio_tracks > 0,
    };
    let extras = FixtureExtras {
        gop: Some(fps),
        codec,
        audio_tracks,
        audio_marks,
        ..Default::default()
    };
    let detail = Detail::new(w as usize, h as usize);
    let paint = |frame: &mut [u8], i: u32| detail.paint(frame, i);
    write(path, &spec, &extras, Some(&paint), bitrate_for(85)).map_err(hr_text)
}

fn hash(x: u32, y: u32, seed: u32) -> u32 {
    let mut v = x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B) ^ seed;
    v ^= v >> 15;
    v = v.wrapping_mul(0x2C1B_3C6D);
    v ^= v >> 12;
    v
}

/// Bilinear value noise on a `cell`-pixel grid, 0..=255.
fn value_noise(x: usize, y: usize, cell: usize, seed: u32) -> u32 {
    let (gx, gy) = ((x / cell) as u32, (y / cell) as u32);
    let (fx, fy) = ((x % cell) as u32, (y % cell) as u32);
    let c = cell as u32;
    let at = |a: u32, b: u32| hash(a, b, seed) & 0xff;
    let top = at(gx, gy) * (c - fx) + at(gx + 1, gy) * fx;
    let bottom = at(gx, gy + 1) * (c - fx) + at(gx + 1, gy + 1) * fx;
    (top * (c - fy) + bottom * fy) / (c * c)
}

/// The detail fixture's pattern: textures twice the frame width, scrolled per frame.
struct Detail {
    w: usize,
    h: usize,
    luma: Vec<u8>,
    chroma: Vec<u8>,
    hud: Vec<(usize, usize, usize)>,
}

impl Detail {
    /// Scroll speed in pixels per frame (even, so chroma stays aligned).
    const SCROLL: usize = 4;
    const BLOCK: usize = 64;

    fn new(w: usize, h: usize) -> Detail {
        let tw = w * 2;
        let mut luma = vec![0u8; tw * h];
        for y in 0..h {
            for x in 0..tw {
                let coarse = value_noise(x, y, 24, 1) as i32;
                let grain = (hash(x as u32, y as u32, 7) % 41) as i32 - 20;
                luma[y * tw + x] = (40 + coarse * 150 / 255 + grain).clamp(16, 235) as u8;
            }
        }
        let (cw, ch) = (w / 2, h / 2);
        let mut chroma = vec![128u8; cw * 2 * 2 * ch];
        for y in 0..ch {
            for x in 0..cw * 2 {
                let at = (y * cw * 2 + x) * 2;
                chroma[at] = (88 + value_noise(x, y, 32, 3) * 80 / 255) as u8;
                chroma[at + 1] = (88 + value_noise(x, y, 32, 5) * 80 / 255) as u8;
            }
        }
        // Text-like runs: (row, first column, length), one-pixel strokes.
        let mut hud = Vec::new();
        for (x0, y0) in [
            (16usize, 16usize),
            (w.saturating_sub(336), h.saturating_sub(112)),
        ] {
            for line in 0..6 {
                let mut x = x0;
                let mut k = 0u32;
                while x < x0 + 320 && x < w {
                    let len = (4 + hash(k, line, 11) % 18) as usize;
                    for stroke in [0, 3, 6] {
                        hud.push((y0 + line as usize * 14 + stroke, x, len.min(w - x)));
                    }
                    x += len + 3 + (hash(k, line, 13) % 6) as usize;
                    k += 1;
                }
            }
        }
        hud.retain(|&(row, _, _)| row < h);
        Detail {
            w,
            h,
            luma,
            chroma,
            hud,
        }
    }

    fn paint(&self, frame: &mut [u8], i: u32) {
        let (w, h) = (self.w, self.h);
        let off = (i as usize * Self::SCROLL) % w;
        let (y_plane, uv) = frame.split_at_mut(w * h);
        for (row, out) in y_plane.chunks_exact_mut(w).enumerate() {
            let at = row * w * 2 + off;
            out.copy_from_slice(&self.luma[at..at + w]);
        }
        for (row, out) in uv.chunks_exact_mut(w).take(h / 2).enumerate() {
            let at = row * w * 2 + off;
            out.copy_from_slice(&self.chroma[at..at + w]);
        }
        for &(row, x, len) in &self.hud {
            y_plane[row * w + x..row * w + x + len].fill(235);
            if row + 1 < h {
                y_plane[(row + 1) * w + x..(row + 1) * w + x + len].fill(16);
            }
        }
        // The fast block bounces across the middle at 24 px per frame.
        let span = w - Self::BLOCK;
        let t = (i as usize * 24) % (2 * span);
        let bx = if t < span { t } else { 2 * span - t };
        let by = (h - Self::BLOCK) / 2;
        for row in by..by + Self::BLOCK {
            y_plane[row * w + bx..row * w + bx + Self::BLOCK].fill(220);
        }
    }
}

/// Luma of frame `i`.
fn frame_luma(spec: &FixtureSpec, extras: &FixtureExtras, i: u32) -> u8 {
    if extras.luma_ramp {
        (16 + i as u64 * 200 / spec.frames.max(1) as u64) as u8
    } else {
        spec.luma
    }
}

/// Fills the Y plane of an NV12 frame for frame `i`.
fn fill_luma(y: &mut [u8], width: usize, spec: &FixtureSpec, extras: &FixtureExtras, i: u32) {
    y.fill(frame_luma(spec, extras, i));
    if extras.index_strip {
        for bit in 0..16 {
            let v = if i & (1 << bit) != 0 { 235 } else { 16 };
            for row in y.chunks_exact_mut(width).take(32) {
                row[bit * 64..bit * 64 + 64].fill(v);
            }
        }
    }
}

/// Encoding parameters for `SetInputMediaType`: the GOP size, as `Sink` passes it.
fn gop_params(frames: u32) -> Result<IMFAttributes> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs: IMFAttributes =
            attrs.ok_or_else(|| windows::core::Error::new(E_INVALIDARG, "no attributes"))?;
        attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, frames)?;
        Ok(attrs)
    }
}

/// Sets the encoder's GOP size through `ICodecAPI`.
fn set_gop(writer: &IMFSinkWriter, stream: u32, frames: u32) -> Result<()> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        writer.GetServiceForStream(stream, &GUID::zeroed(), &ICodecAPI::IID, &mut raw)?;
        if raw.is_null() {
            return Err(windows::core::Error::new(E_INVALIDARG, "no ICodecAPI"));
        }
        let api = ICodecAPI::from_raw(raw);
        api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(frames))
    }
}

/// Tells the encoder behind `stream` to make the next frame a key, as the engine does.
fn force_key(writer: &IMFSinkWriter, stream: u32) -> Result<()> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        writer.GetServiceForStream(stream, &GUID::zeroed(), &ICodecAPI::IID, &mut raw)?;
        if raw.is_null() {
            return Err(windows::core::Error::new(E_INVALIDARG, "no ICodecAPI"));
        }
        let api = ICodecAPI::from_raw(raw);
        api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))
    }
}

/// An NVENC session (NV12 input) for an AV1 fixture, or `None` where the recorder would
/// not use NVENC either (no NVIDIA, the no-NVENC test hook, an odd size): the MFT then.
fn fixture_nvenc(
    spec: &FixtureSpec,
    bitrate: u32,
) -> Option<(crate::engine::device::GpuDevice, crate::nvenc::Av1Encoder)> {
    if crate::engine::sink::simulate_no_nvenc() || crate::mf::simulate_no_hw_av1() {
        return None;
    }
    crate::nvenc::api().ok()?;
    let gpu = crate::engine::device::GpuDevice::create().ok()?;
    let settings = crate::nvenc::Av1Settings {
        width: spec.width,
        height: spec.height,
        fps: spec.fps,
        bitrate,
    };
    let enc = crate::nvenc::Av1Encoder::open_nv12(&gpu.device, settings).ok()?;
    Some((gpu, enc))
}

/// A sample holding a copy of `bytes`.
fn memory_sample(bytes: &[u8]) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut dest = std::ptr::null_mut();
        buffer.Lock(&mut dest, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

fn video_type(subtype: &GUID, spec: &FixtureSpec) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(spec.width, spec.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack_rate(spec.fps))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(t)
    }
}

/// The fixture's sink-writer attributes: the app's, with throttling back on. The app
/// turns it off so a capture thread never blocks, but a fixture feeds frames far faster
/// than the encoder takes them, and unthrottled every raw frame queues in memory (a
/// 10-minute 1440p120 fixture is 72000 frames of 5.5 MB: 0x8007000E). Throttled,
/// `WriteSample` waits for the encoder, so memory stays bounded at any length.
fn fixture_attrs(fragmented: bool, hw: bool) -> Result<IMFAttributes> {
    let attrs = sink_writer_attrs(fragmented, None, hw);
    unsafe { attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 0)? };
    Ok(attrs)
}

fn write(
    path: &Path,
    spec: &FixtureSpec,
    extras: &FixtureExtras,
    paint: Option<Painter>,
    bitrate: u32,
) -> Result<()> {
    ensure_started()?;
    if extras.index_strip && spec.width < 1024 {
        return Err(windows::core::Error::new(
            E_INVALIDARG,
            "the frame-index strip needs a width of at least 1024",
        ));
    }
    let (w, h) = (spec.width as usize, spec.height as usize);
    let ft = frame_ticks(spec.fps);
    unsafe {
        // There is no software AV1 encoder in the box: AV1 needs the hardware MFT, or
        // NVENC on NVIDIA, as the recorder uses it (the MFT's AV1 below 1920x1088 does
        // not read back on driver 621.47).
        let av1 = extras.codec == FixtureCodec::Av1;
        let mut nvenc = if av1 {
            fixture_nvenc(spec, bitrate)
        } else {
            None
        };
        let attrs = fixture_attrs(spec.fragmented, av1 && nvenc.is_none())?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

        let subtype = if av1 {
            MFVideoFormat_AV1
        } else {
            MFVideoFormat_H264
        };
        let out = video_type(&subtype, spec)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        if let Some((_, enc)) = &nvenc {
            out.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, enc.sequence_header())?;
        }
        let vs = writer.AddStream(&out)?;
        let input = video_type(&MFVideoFormat_NV12, spec)?;
        if nvenc.is_some() {
            // Pass-through: NVENC's packets go in as they are.
            writer.SetInputMediaType(vs, &out, None)?;
        } else if let Some(gop) = extras.gop {
            // NVENC reads its GOP only when the encoder is created here; an encoder that
            // refuses the parameter fails the call and gets it through `ICodecAPI` alone.
            if writer
                .SetInputMediaType(vs, &input, &gop_params(gop)?)
                .is_err()
            {
                writer.SetInputMediaType(vs, &input, None)?;
            }
            set_gop(&writer, vs, gop)?;
        } else {
            writer.SetInputMediaType(vs, &input, None)?;
        }

        let mut audio = Vec::new();
        let total = extras.tracks(spec);
        for track in 0..total {
            let aac = create_audio_type(&MFAudioFormat_AAC, RATE as u32, 2, 16, 24_000, 0)?;
            let a = writer.AddStream(&aac)?;
            let pcm =
                create_audio_type(&MFAudioFormat_PCM, RATE as u32, 2, 16, RATE as u32 * 4, 4)?;
            writer.SetInputMediaType(a, &pcm, None)?;
            audio.push((a, track, extras.track_hz(track, total)));
        }
        writer.BeginWriting()?;

        let mut frame = vec![128u8; w * h * 3 / 2];
        let varies = extras.luma_ramp || extras.index_strip;
        if paint.is_none() {
            fill_luma(&mut frame[..w * h], w, spec, extras, 0);
        }
        let to_pcm = |t: i64| t * RATE / 10_000_000;
        let to_ticks = |n: i64| n * 10_000_000 / RATE;
        for i in 0..spec.frames as i64 {
            if let Some(paint) = paint {
                paint(&mut frame, i as u32);
            } else if varies && i > 0 {
                fill_luma(&mut frame[..w * h], w, spec, extras, i as u32);
            }
            let at = fixture_frame_time(extras, i, ft);
            let sample = match &mut nvenc {
                Some((gpu, enc)) => {
                    gpu.context.UpdateSubresource(
                        enc.input(),
                        0,
                        None,
                        frame.as_ptr().cast(),
                        w as u32,
                        0,
                    );
                    // Keys where the MFT puts them: the GOP asked for, else once a
                    // second (its default here), plus the forced ones.
                    let gop = extras.gop.unwrap_or(spec.fps).max(1) as i64;
                    let key = i % gop == 0 || extras.force_keys.contains(&(i as u32));
                    let packet = enc
                        .encode(key, at)
                        .map_err(|e| windows::core::Error::new(E_FAIL, e))?;
                    let data = dejavu_core::av1_obu::strip_for_mp4(&packet.data)
                        .map_err(|e| windows::core::Error::new(E_FAIL, format!("{e:?}")))?;
                    let sample = memory_sample(&data)?;
                    sample.SetUINT32(&MFSampleExtension_CleanPoint, packet.key as u32)?;
                    sample
                }
                None => {
                    if extras.force_keys.contains(&(i as u32)) {
                        force_key(&writer, vs)?;
                    }
                    memory_sample(&frame)?
                }
            };
            sample.SetSampleTime(at)?;
            sample.SetSampleDuration(fixture_frame_time(extras, i + 1, ft) - at)?;
            writer.WriteSample(vs, &sample)?;

            for &(a, track, hz) in &audio {
                // This frame's interval of tone, interleaved with the video.
                let (from, to) = (to_pcm(i * ft), to_pcm((i + 1) * ft));
                let mut pcm = Vec::with_capacity((to - from) as usize * 4);
                for n in from..to {
                    let on = !extras.audio_marks || fixture_audio_on(track, n as u64);
                    let silent = extras.track_silent.get(track as usize) == Some(&true);
                    let amp = if on && !silent {
                        extras.amplitude()
                    } else {
                        0.0
                    };
                    let v = ((TAU * hz * n as f64 / RATE as f64).sin() * amp) as i16;
                    pcm.extend_from_slice(&v.to_le_bytes());
                    pcm.extend_from_slice(&v.to_le_bytes());
                }
                let start = to_ticks(from);
                write_pcm(
                    &writer,
                    a,
                    Some(&pcm),
                    pcm.len() as u32,
                    extras.start_100ns + start,
                    to_ticks(to) - start,
                )?;
            }
        }
        writer.Finalize()
    }
}

/// Peak of the loopback test tone: 327 / 32768 is -40.0 dBFS, barely audible at a normal
/// listening volume, yet `mf::measure_tone_level` picks it out of a busy mix.
pub const TONE_PEAK: f64 = 327.0;

/// Frequency of the loopback test tone; `mf::measure_tone_level` listens for it.
pub const TONE_HZ: f64 = 440.0;

/// Peak of the second tone when two play at once (a child process beside this one):
/// half of `TONE_PEAK`, so the sum stays at `TONE_PEAK`.
pub const TONE_PEAK_DUAL: f64 = TONE_PEAK / 2.0;

/// 1 s of a 440 Hz tone (a whole number of cycles, so it loops without a click),
/// 44100 Hz mono 16-bit at `TONE_PEAK`.
pub fn tone_wav() -> Vec<u8> {
    sine_wav(TONE_HZ, TONE_PEAK, 1000)
}

/// `ms` of a sine at `hz` and `peak`, 44100 Hz mono 16-bit, as a WAV file in memory.
pub fn sine_wav(hz: f64, peak: f64, ms: u32) -> Vec<u8> {
    const RATE: u32 = 44100;
    let count = (RATE as u64 * ms as u64 / 1000) as u32;
    let samples: Vec<i16> = (0..count)
        .map(|i| (TAU * hz * i as f64 / RATE as f64).sin() * peak)
        .map(|v| v as i16)
        .collect();
    let data_len = samples.len() as u32 * 2;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

/// Plays `tone_wav` on a loop from this process until dropped.
pub struct Tone(#[allow(dead_code)] Box<[u8]>);

impl Tone {
    pub fn play() -> Tone {
        Tone::start(tone_wav())
    }

    /// The same 440 Hz loop at `TONE_PEAK_DUAL`, for a test that plays a second tone
    /// from a child process at the same time.
    pub fn play_dual() -> Tone {
        Tone::start(sine_wav(TONE_HZ, TONE_PEAK_DUAL, 1000))
    }

    fn start(wav: Vec<u8>) -> Tone {
        let wav = wav.into_boxed_slice();
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(wav.as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_LOOP | SND_ASYNC,
            );
        }
        Tone(wav)
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        // A null sound stops playback before the memory it plays from is freed.
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0));
        }
    }
}

/// Plays the loopback test tone (`TONE_HZ` at `TONE_PEAK`, the level `Tone` plays at)
/// on one output device, through a shared-mode WASAPI render stream, until dropped.
pub struct DeviceTone {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DeviceTone {
    /// `None` when the device cannot be opened for rendering.
    pub fn play(device_id: &str) -> Option<DeviceTone> {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, mpsc};
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let id = device_id.to_string();
        let flag = Arc::clone(&stop);
        let thread = crate::com::spawn_mta("DejaVu test tone", move || {
            let started = render_tone(&id, &flag, &tx);
            if let Err(e) = started {
                let _ = tx.send(Err(hr_text(e)));
            }
        });
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(())) => Some(DeviceTone {
                stop,
                thread: Some(thread),
            }),
            other => {
                println!("device tone did not start: {other:?}");
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = thread.join();
                None
            }
        }
    }
}

impl Drop for DeviceTone {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn render_tone(
    id: &str,
    stop: &std::sync::atomic::AtomicBool,
    started: &std::sync::mpsc::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let legs = [SineLeg {
        device: Some(id.to_string()),
        until: None,
    }];
    render_sine(
        &legs,
        TONE_HZ,
        TONE_PEAK,
        std::time::Duration::ZERO,
        stop,
        &mut || {
            let _ = started.send(Ok(()));
        },
    )
}

/// One stretch of `render_sine`: the output device (`None`: the default one) and when,
/// counted from the start, the next leg takes over (`None`: until stopped).
#[derive(Debug, Clone)]
pub struct SineLeg {
    pub device: Option<String>,
    pub until: Option<std::time::Duration>,
}

/// The marker of a marked tone repeats after this many frames (0.24 s, a whole number
/// of the sweep's cycles, so it repeats without a click).
const MARK_FRAMES: u64 = RATE as u64 * 24 / 100;

/// Frame `n` of a `hz` sine, never above `peak`. Plain, it is the sine at `peak`.
/// `marked`, the sine takes two thirds of `peak` and a sweep from 1500 to 3000 Hz that
/// repeats every 0.24 s takes the last third: a steady sine matches itself at every
/// period, so a capture of it alone can never be placed against another capture
/// (`audio_math::LagJob::run` refuses it), and a sum member or an Own track that plays
/// nothing else is never written. The sweep matches at one place only, and it sits far
/// from the 440, 660 and 1000 Hz bins the tests measure.
pub fn tone_sample(hz: f64, peak: f64, n: u64, marked: bool) -> i16 {
    let t = n as f64 / RATE as f64;
    let sine = (TAU * hz * t).sin();
    if !marked {
        return (sine * peak) as i16;
    }
    let tau = (n % MARK_FRAMES) as f64 / RATE as f64;
    let sweep = (TAU * (1500.0 * tau + 3125.0 * tau * tau)).sin();
    ((2.0 * sine + sweep) / 3.0 * peak) as i16
}

/// Renders a `hz` sine at `peak` through shared-mode WASAPI, leg by leg (a move from
/// one output device to another keeps the phase), until the last leg ends or `stop` is
/// set. The first `lead` of the stream is digital silence, so the sound starts inside a
/// stream that is already running. `started` runs once the first leg's stream is
/// running.
pub fn render_sine(
    legs: &[SineLeg],
    hz: f64,
    peak: f64,
    lead: std::time::Duration,
    stop: &std::sync::atomic::AtomicBool,
    started: &mut dyn FnMut(),
) -> Result<()> {
    render_tone_legs(legs, hz, peak, false, lead, stop, started)
}

/// `render_sine`, with the marker of `tone_sample` when `marked`.
pub fn render_tone_legs(
    legs: &[SineLeg],
    hz: f64,
    peak: f64,
    marked: bool,
    lead: std::time::Duration,
    stop: &std::sync::atomic::AtomicBool,
    started: &mut dyn FnMut(),
) -> Result<()> {
    use dejavu_core::audio_math::{
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, waveformatex,
    };
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    #[repr(C, align(8))]
    struct Format([u8; 18]);
    let format = Format(waveformatex());
    let begun = std::time::Instant::now();
    let mut n: u64 = 0;
    let lead = (lead.as_secs_f64() * RATE as f64) as u64;
    let mut first = true;
    for leg in legs {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = match &leg.device {
                Some(id) => enumerator.GetDevice(&HSTRING::from(id.as_str()))?,
                None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                format.0.as_ptr() as *const WAVEFORMATEX,
                None,
            )?;
            let render: IAudioRenderClient = client.GetService()?;
            let size = client.GetBufferSize()?;
            client.Start()?;
            if first {
                first = false;
                started();
            }
            while !stop.load(std::sync::atomic::Ordering::SeqCst)
                && leg.until.is_none_or(|u| begun.elapsed() < u)
            {
                let free = size - client.GetCurrentPadding()?;
                if free > 0 {
                    let data = render.GetBuffer(free)? as *mut i16;
                    for f in 0..free as usize {
                        let v = if n < lead {
                            0
                        } else {
                            tone_sample(hz, peak, n - lead, marked)
                        };
                        *data.add(2 * f) = v;
                        *data.add(2 * f + 1) = v;
                        n += 1;
                    }
                    render.ReleaseBuffer(free, 0)?;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = client.Stop();
        }
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
    }
    Ok(())
}

/// The display the soak and smoke tests capture, shared by the test process and
/// `dejavu-probe soakrecord`: the primary one, where the tests' activity window moves
/// (it sits near 0,0). Not the first enumerated display: with two monitors that can be
/// a static secondary one, and a static capture yields zero-frame segments.
pub fn test_display() -> Option<String> {
    use crate::native::{list_displays, monitor_from_device_name, primary_monitor};
    let primary = primary_monitor();
    let displays = list_displays();
    displays
        .iter()
        .find(|(_, device)| monitor_from_device_name(device) == primary)
        .or(displays.first())
        .map(|(_, device)| device.clone())
}

/// Runs the test `name` of the calling test binary again in a child process with the
/// `DEJAVU_TEST_NO_HW_AV1=1` hook (plus `env`), and returns its stdout. Panics when the
/// child fails, does not run exactly that one test, or prints a SKIP: the simulated PC
/// is the point, so a skipped child is a failure. Needs a test-hooks build (debug, or
/// `--features test-hooks`); check `cfg!(any(debug_assertions, feature =
/// "test-hooks"))` before calling.
pub fn rerun_without_hw_av1(name: &str, env: &[(&str, &str)]) -> String {
    let exe = std::env::current_exe().expect("the test binary");
    let mut cmd = std::process::Command::new(exe);
    cmd.args([
        name,
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("DEJAVU_TEST_NO_HW_AV1", "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run the child test");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    println!("--- child {name} (DEJAVU_TEST_NO_HW_AV1=1) ---\n{stdout}{stderr}--- end child ---");
    assert!(out.status.success(), "the child {name} failed");
    assert!(
        stdout.contains("test result: ok. 1 passed"),
        "the child did not run {name}"
    );
    assert!(!stdout.contains("SKIP"), "the child {name} skipped");
    stdout
}

/// A swap journal kept the way the app keeps it: `recycle_pending` in a `shrink.json`
/// loaded and saved (through `swap::publish_file`) on every change, so a process killed
/// mid-swap leaves it on disk for the next one. "Recycling" moves the file into `bin`.
pub struct FileJournal {
    pub path: std::path::PathBuf,
    pub bin: std::path::PathBuf,
}

impl FileJournal {
    pub fn new(path: std::path::PathBuf, bin: std::path::PathBuf) -> FileJournal {
        std::fs::create_dir_all(&bin).unwrap();
        FileJournal { path, bin }
    }

    fn change(&self, f: impl FnOnce(&mut Vec<String>)) {
        let mut s = dejavu_core::shrink_store::load(&self.path);
        f(&mut s.recycle_pending);
        dejavu_core::shrink_store::save_with(&self.path, &s, &crate::swap::publish_file)
            .expect("save the test journal");
    }
}

impl crate::swap::Journal for FileJournal {
    fn add_pending(&self, original: &Path) {
        let p = original.to_string_lossy().into_owned();
        self.change(|v| {
            if !v.contains(&p) {
                v.push(p);
            }
        });
    }
    fn clear_pending(&self, original: &Path) {
        let p = original.to_string_lossy();
        self.change(|v| v.retain(|x| *x != p));
    }
    fn pending(&self) -> Vec<std::path::PathBuf> {
        dejavu_core::shrink_store::load(&self.path)
            .recycle_pending
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect()
    }
    fn recycle(&self, p: &Path) -> std::result::Result<(), String> {
        let name = p.file_name().ok_or("no file name")?;
        std::fs::rename(p, self.bin.join(name)).map_err(|e| e.to_string())
    }
}

/// A `dejavu-probe` child that is killed and waited on when dropped.
pub struct ChildProc {
    pub pid: u32,
    /// The first line the child printed (`playing`, `ready`, or `ready <pid>..`).
    pub said: String,
    child: std::process::Child,
    /// The folders holding renamed copies of the probe (`child_named`, `child_tree`),
    /// removed once the child is gone.
    copies: Vec<std::path::PathBuf>,
}

impl ChildProc {
    /// True while the child has not exited.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Waits up to `limit` for the child to exit on its own.
    pub fn wait_exit(&mut self, limit: std::time::Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < limit {
            if !self.alive() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        !self.alive()
    }
}

impl Drop for ChildProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for dir in self.copies.drain(..) {
            // A copy run by a child of the child (`child_tree`) ends with its job a
            // moment after the parent; its file is locked until then.
            for _ in 0..40 {
                if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// The `dejavu-probe` executable: cargo's `CARGO_BIN_EXE_dejavu-probe` in a test run,
/// else next to the test executable's `deps` folder.
fn probe_exe() -> std::result::Result<std::path::PathBuf, String> {
    if let Some(p) = std::env::var_os("CARGO_BIN_EXE_dejavu-probe") {
        return Ok(p.into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe
        .parent()
        .and_then(|d| d.parent())
        .ok_or("no target dir")?;
    let p = dir.join("dejavu-probe.exe");
    if p.exists() {
        Ok(p)
    } else {
        Err(format!("dejavu-probe not found at {}", p.display()))
    }
}

/// Spawns `dejavu-probe <args>` and returns once it printed a line.
fn spawn_probe(args: &[String]) -> std::result::Result<ChildProc, String> {
    spawn_exe(&probe_exe()?, args, Vec::new())
}

/// `spawn_probe` for the probe at `exe`; `copies` are the folders to remove with the
/// child.
fn spawn_exe(
    exe: &std::path::Path,
    args: &[String],
    copies: Vec<std::path::PathBuf>,
) -> std::result::Result<ChildProc, String> {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    let mut child = Command::new(exe)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id();
    let out = child.stdout.take().ok_or("no stdout")?;
    let mut line = String::new();
    // The pipe is dropped after the first line: the child prints nothing else.
    let read = std::io::BufReader::new(out).read_line(&mut line);
    let proc = ChildProc {
        pid,
        said: line.trim().to_string(),
        child,
        copies,
    };
    match read {
        Ok(n) if n > 0 => Ok(proc),
        Ok(_) => Err("the probe exited before printing".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// `dejavu-probe spin3d`: a small (320x240 client area) window that presents all the
/// time, shown without activation, for at most 60 s. Returns once it printed its hwnd.
pub fn child_spin3d() -> std::result::Result<ChildProc, String> {
    spawn_probe(&["spin3d".to_string()])
}

/// `dejavu-probe game <args>`: a stand-in for a GPU-bound fullscreen game over the
/// primary monitor (see the probe's `game.rs`). Returns once its window is up.
pub fn child_game(args: &[&str]) -> std::result::Result<ChildProc, String> {
    let mut all = vec!["game".to_string()];
    all.extend(args.iter().map(|a| a.to_string()));
    spawn_probe(&all)
}

/// A child process playing a `hz` sine for `ms` (at most 3000) at `TONE_PEAK`, or at
/// `TONE_PEAK_DUAL` with `dual`. Returns once the child printed `playing`.
pub fn child_tone(hz: f64, ms: u32, dual: bool) -> std::result::Result<ChildProc, String> {
    let mut args = vec!["tone".to_string(), hz.to_string(), ms.to_string()];
    if dual {
        args.push("dual".into());
    }
    spawn_probe(&args)
}

/// `child_tone` with the marker of `tone_sample`, for `ms` (at most 60 000), rendered
/// through WASAPI on the default output: a tone the sum route, or a track placed by a
/// measured lag, can place while it plays steadily. A plain steady sine that began
/// before a segment did is never placed there, so it is never written.
pub fn child_tone_marked(hz: f64, ms: u32, dual: bool) -> std::result::Result<ChildProc, String> {
    let mut args = vec![
        "tone".to_string(),
        hz.to_string(),
        ms.to_string(),
        "long".into(),
        "marked".into(),
    ];
    if dual {
        args.push("dual".into());
    }
    spawn_probe(&args)
}

/// `child_tone` rendered through WASAPI shared mode: on `device` (`None`: the default
/// output) and, with `moved`, on the second device from that many ms on. The probe's
/// `tone <hz> <ms> [dual] [device <id>] [move <id> <ms>]`.
pub fn child_tone_on(
    hz: f64,
    ms: u32,
    dual: bool,
    device: Option<&str>,
    moved: Option<(&str, u32)>,
) -> std::result::Result<ChildProc, String> {
    let mut args = vec!["tone".to_string(), hz.to_string(), ms.to_string()];
    if dual {
        args.push("dual".into());
    }
    if let Some(d) = device {
        args.extend(["device".to_string(), d.to_string()]);
    }
    if let Some((d, at)) = moved {
        args.extend(["move".to_string(), d.to_string(), at.to_string()]);
    }
    if device.is_none() && moved.is_none() {
        // Without an option the probe plays through PlaySoundW; ask for WASAPI anyway.
        args.extend(["device".to_string(), "default".to_string()]);
    }
    spawn_probe(&args)
}

/// A child that prints `playing` at once and starts a `hz` sine (default output,
/// WASAPI) of `ms` after `wait_ms`, so a capture of its pid can start before its sound.
pub fn child_tone_after(
    hz: f64,
    ms: u32,
    dual: bool,
    wait_ms: u32,
) -> std::result::Result<ChildProc, String> {
    let mut args = vec!["tone".to_string(), hz.to_string(), ms.to_string()];
    if dual {
        args.push("dual".into());
    }
    args.extend(["wait".to_string(), wait_ms.to_string()]);
    spawn_probe(&args)
}

/// A child that prints `playing` and starts a default-output WASAPI stream at once, which
/// renders `lead_ms` of digital silence and then a `hz` sine of `ms`: the sound's onset
/// falls inside a running stream, as a game's does (a new stream's first packets are
/// placed only to about one packet by the process-loopback device).
pub fn child_tone_lead(hz: f64, ms: u32, lead_ms: u32) -> std::result::Result<ChildProc, String> {
    spawn_probe(&[
        "tone".to_string(),
        hz.to_string(),
        ms.to_string(),
        "lead".to_string(),
        lead_ms.to_string(),
    ])
}

/// `child_tone_lead` on the output `device`: the stream opens there at once and the
/// sine starts `lead_ms` in, inside the running stream.
pub fn child_tone_on_lead(
    hz: f64,
    ms: u32,
    device: &str,
    lead_ms: u32,
) -> std::result::Result<ChildProc, String> {
    spawn_probe(&[
        "tone".to_string(),
        hz.to_string(),
        ms.to_string(),
        "device".to_string(),
        device.to_string(),
        "lead".to_string(),
        lead_ms.to_string(),
    ])
}

/// A child that prints `playing` at once and, `wait_ms` later, opens a default-output
/// WASAPI stream that renders `ms` of digital silence and closes: nothing is heard, but
/// the audio engine sees an app open and close a stream, which moves a process-loopback
/// capture's stamps.
pub fn child_silent_stream(ms: u32, wait_ms: u32) -> std::result::Result<ChildProc, String> {
    spawn_probe(&[
        "tone".to_string(),
        "660".to_string(),
        ms.to_string(),
        "wait".to_string(),
        wait_ms.to_string(),
        "lead".to_string(),
        "3000".to_string(),
    ])
}

/// A child whose session plays a `hz` sine (`TONE_PEAK_DUAL`, WASAPI, default output)
/// for `on_ms`, closes its stream for `gap_ms`, then plays `on_ms` again: one session
/// that goes active, inactive and active. Returns once the first stream runs.
pub fn child_blip(hz: f64, on_ms: u32, gap_ms: u32) -> std::result::Result<ChildProc, String> {
    spawn_probe(&[
        "apps".to_string(),
        "blip".to_string(),
        hz.to_string(),
        on_ms.to_string(),
        gap_ms.to_string(),
    ])
}

/// A silent child that stays alive for `ms` (at most 60 000). Returns once it printed
/// `ready`.
pub fn child_idle(ms: u32) -> std::result::Result<ChildProc, String> {
    spawn_probe(&["idle".to_string(), ms.to_string()])
}

/// The probe's `apps member <k>` (spike S1): a child with its own WASAPI stream on the
/// default output that plays a 100 ms sweep from 1500 to 3000 Hz at 1500 ms + 250 ms
/// per `k`, then a tone (`k` 0: 1 kHz from 3600 to 5200 ms; else a 100 ms 660 Hz burst
/// at 3700 ms + 200 ms per `k - 1`), everything at `TONE_PEAK_DUAL`; the stream ends
/// with the tone. Returns once the child printed `playing`.
pub fn child_member(k: usize) -> std::result::Result<ChildProc, String> {
    spawn_probe(&["apps".to_string(), "member".to_string(), k.to_string()])
}

/// `child_idle` under another process name: the probe is copied to `<name>.exe` in a
/// folder of its own under the temp folder and run from there, so a test can stand in
/// two differently named Discord clients. The copy is removed with the child.
pub fn child_idle_named(name: &str, ms: u32) -> std::result::Result<ChildProc, String> {
    child_named(name, &["idle", &ms.to_string()])
}

/// A copy of the probe as `<name>.exe` in a fresh folder of its own under the temp
/// folder: `(folder, exe)`. The process it runs as is named `name`.
fn probe_copy(name: &str) -> std::result::Result<(std::path::PathBuf, std::path::PathBuf), String> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("dejavu-standin-{}-{n}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let exe = dir.join(format!("{name}.exe"));
    match std::fs::copy(probe_exe()?, &exe) {
        Ok(_) => Ok((dir, exe)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e.to_string())
        }
    }
}

/// The probe run with `args` under the process name `name` (see `child_idle_named`):
/// a stand-in for an app the tests keep out by its name, a Discord client among them.
/// Returns once it printed a line; the copy is removed with the child.
pub fn child_named(name: &str, args: &[&str]) -> std::result::Result<ChildProc, String> {
    let (dir, exe) = probe_copy(name)?;
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let spawned = spawn_exe(&exe, &args, vec![dir.clone()]);
    if spawned.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    spawned
}

/// An app with child processes: a probe (`apps spawn-child`) that starts one child per
/// entry of `children`, each the probe run with those arguments under the given process
/// name (`None`: the probe's own). Returns the parent and the children's pids, in order,
/// once every child printed its first line. The children end with the parent (a
/// kill-on-close job), and the copies are removed with it.
pub fn child_tree(
    children: &[(Option<&str>, &[&str])],
) -> std::result::Result<(ChildProc, Vec<u32>), String> {
    let mut copies = Vec::new();
    let mut args = vec!["apps".to_string(), "spawn-child".to_string()];
    let build = (|| -> std::result::Result<(), String> {
        for (i, (name, child_args)) in children.iter().enumerate() {
            if i > 0 {
                args.push("--".into());
            }
            match name {
                Some(name) => {
                    let (dir, exe) = probe_copy(name)?;
                    copies.push(dir);
                    args.push(exe.to_string_lossy().into_owned());
                }
                None => args.push("self".into()),
            }
            args.extend(child_args.iter().map(|a| a.to_string()));
        }
        Ok(())
    })();
    let spawned = build.and_then(|()| spawn_exe(&probe_exe()?, &args, copies.clone()));
    let parent = match spawned {
        Ok(p) => p,
        Err(e) => {
            for dir in copies {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(e);
        }
    };
    let pids: Vec<u32> = parent
        .said
        .strip_prefix("ready")
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    if pids.len() != children.len() {
        return Err(format!("the probe parent said {:?}", parent.said));
    }
    Ok((parent, pids))
}

extern "system" fn stage_proc(
    h: windows::Win32::Foundation::HWND,
    m: u32,
    w: windows::Win32::Foundation::WPARAM,
    l: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(h, m, w, l) }
}

/// An off-screen tool window shown without activation, with a player surface on it, for
/// the tests that play a clip beside a capture (Task 17'). No test takes the foreground;
/// both windows are destroyed on drop, on the thread that made them.
pub struct PlayerStage {
    parent: windows::Win32::Foundation::HWND,
    pub surface: isize,
}

impl PlayerStage {
    pub fn new(w: u32, h: u32) -> std::result::Result<PlayerStage, String> {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow, WNDCLASSEXW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        unsafe {
            let inst = GetModuleHandleW(None).map_err(hr_text)?;
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(stage_proc),
                hInstance: inst.into(),
                lpszClassName: windows::core::w!("DejaVu.AudioTestStage"),
                ..Default::default()
            };
            // A second registration fails with "class already exists"; that is fine.
            RegisterClassExW(&wc);
            let parent = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                windows::core::w!("DejaVu.AudioTestStage"),
                windows::core::w!("DejaVu audio test"),
                WS_POPUP,
                -32000,
                -32000,
                w as i32,
                h as i32,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .map_err(hr_text)?;
            let _ = ShowWindow(parent, SW_SHOWNOACTIVATE);
            match crate::player::create_surface(parent.0 as isize, (0, 0, w, h)) {
                Ok(surface) => {
                    crate::player::place_surface(surface, (0, 0, w, h), true);
                    Ok(PlayerStage { parent, surface })
                }
                Err(e) => {
                    let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(parent);
                    Err(e)
                }
            }
        }
    }
}

impl Drop for PlayerStage {
    fn drop(&mut self) {
        crate::player::destroy_surface(self.surface);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.parent);
        }
    }
}

/// Dispatches the calling thread's waiting window messages.
pub fn pump_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Of a fragmented file's video samples, how many Media Foundation's reader times more
/// than 1 ms off their `trun` time (on the reader's timeline through the first sample)
/// and how many it times no later than the one before: the reader error a save routes
/// around. Panics when the file does not read.
pub fn reader_time_error(p: &Path) -> (usize, usize) {
    let k = dejavu_core::mp4::fragment_keys_path(p).expect("fragments");
    let read = crate::mf::video_sample_times(p).expect("reader");
    let base = match (read.first(), k.frames.first()) {
        (Some(r), Some(f)) => r.0 - f.pts_100ns,
        _ => 0,
    };
    let off = read
        .iter()
        .zip(&k.frames)
        .filter(|(r, f)| (r.0 - f.pts_100ns - base).abs() > 10_000)
        .count()
        + read.len().abs_diff(k.frames.len());
    let back = read.windows(2).filter(|w| w[1].0 <= w[0].0).count();
    (off, back)
}

/// What `ffmpeg -v error` prints decoding every frame of `clip` with `decoder`; `None`
/// when ffmpeg is missing or lacks the decoder.
pub fn decode_errors(clip: &Path, decoder: &str) -> Option<String> {
    let list = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-decoders"])
        .output()
        .ok()?;
    let listed = String::from_utf8_lossy(&list.stdout)
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some(decoder));
    if !listed {
        return None;
    }
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-c:v", decoder, "-i"])
        .arg(clip)
        .args(["-fps_mode", "passthrough", "-f", "null", "-"])
        .output()
        .ok()?;
    // The null muxer's own complaint about two frames rounding onto one tick of its
    // frame-rate time base (capture-timed frames sit up to 3 ms off their slot) says
    // nothing about the decode.
    let mut text: String = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| !l.contains("non monotonically increasing dts to muxer"))
        .map(|l| format!("{l}\n"))
        .collect();
    text.push_str(&String::from_utf8_lossy(&out.stdout));
    if !out.status.success() {
        text.push_str(&format!("(ffmpeg exit {:?})", out.status.code()));
    }
    Some(text.trim().to_string())
}

/// Checks that `clip`, saved from the fragmented `inputs` (oldest first), holds every
/// video sample and key of their `trun` boxes, each sample lasting what it lasted in
/// its input (within 1 ms; the step from one input to the next is the save's), and
/// decodes without an error in `decoder` (skipped, and said so in the returned text,
/// when ffmpeg lacks it). `Ok` holds a summary line.
pub fn check_save_frames(
    inputs: &[std::path::PathBuf],
    clip: &Path,
    decoder: &str,
) -> std::result::Result<String, String> {
    let mut want_steps: Vec<Option<i64>> = Vec::new();
    let (mut want_n, mut want_keys) = (0usize, 0usize);
    for p in inputs {
        let k = dejavu_core::mp4::fragment_keys_path(p).map_err(|e| e.to_string())?;
        if !want_steps.is_empty() || want_n > 0 {
            want_steps.push(None);
        }
        want_steps.extend(
            k.frames
                .windows(2)
                .map(|w| Some(w[1].pts_100ns - w[0].pts_100ns)),
        );
        want_n += k.frames.len();
        want_keys += k.frames.iter().filter(|f| f.key).count();
    }
    let tracks = dejavu_core::mp4::read_tracks_path(clip).map_err(|e| e.to_string())?;
    let v = tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .ok_or("no video track")?;
    let n = v.samples.len();
    let keys = v.samples.iter().filter(|s| s.key).count();
    if n != want_n || keys != want_keys {
        return Err(format!(
            "{n} of {want_n} video samples, {keys} of {want_keys} keys"
        ));
    }
    let scale = v.timescale.max(1) as i64;
    for (i, (w, want)) in v.samples.windows(2).zip(&want_steps).enumerate() {
        let got = (w[1].dts - w[0].dts) * 10_000_000 / scale;
        if let Some(want) = want
            && (got - want).abs() > 10_000
        {
            return Err(format!(
                "sample {} lasts {got} (100 ns) in the clip, {want} in its segment",
                i
            ));
        }
    }
    let decoded = match decode_errors(clip, decoder) {
        Some(e) if e.is_empty() => format!("{decoder} decodes it cleanly"),
        Some(e) => return Err(format!("{decoder} says:\n{e}")),
        None => format!("SKIP: ffmpeg without {decoder}, decode not checked"),
    };
    Ok(format!(
        "{n} video samples, {keys} keys, timescale {scale}; {decoded}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One lag measurement of a member that plays `marked` or plain 440 Hz from before
    /// the capture began, 20 ms late against the reference.
    fn steady_tone_lag(marked: bool) -> Option<dejavu_core::audio_math::Lag> {
        use dejavu_core::audio_math::SumAssembler;
        let frames = 24_000u64;
        let pcm: Vec<i16> = (0..frames)
            .flat_map(|n| {
                let v = tone_sample(TONE_HZ, TONE_PEAK_DUAL, n + 5_000, marked);
                [v, v]
            })
            .collect();
        let mut s = SumAssembler::new(1);
        for (k, packet) in pcm.chunks(960).enumerate() {
            let at = (k * 480) as f64;
            s.push_reference(at, 480, 0, Some(packet));
            s.push_member(0, at + 960.0, 480, 0, Some(packet));
        }
        let jobs = s.calibration_jobs();
        assert_eq!(jobs.len(), 1);
        jobs[0].run()
    }

    #[test]
    fn a_marked_tone_can_be_placed_and_a_plain_one_cannot() {
        assert_eq!(steady_tone_lag(false), None, "a steady sine is ambiguous");
        let lag = steady_tone_lag(true).expect("the marker gives one place");
        assert!(lag.usable(), "{lag:?}");
        assert!((lag.frames - 960.0).abs() < 0.5, "{lag:?}");
    }

    #[test]
    fn a_marked_tone_stays_under_its_peak_and_keeps_two_thirds_of_the_sine() {
        let n = RATE as u64;
        let top = (0..n)
            .map(|i| tone_sample(TONE_HZ, TONE_PEAK, i, true).unsigned_abs())
            .max()
            .unwrap();
        assert!(f64::from(top) <= TONE_PEAK, "{top}");
        // The 440 Hz part by projection on the sine: two thirds of the peak.
        let (mut dot, mut norm) = (0.0f64, 0.0f64);
        for i in 0..n {
            let r = (TAU * TONE_HZ * i as f64 / RATE as f64).sin();
            dot += r * f64::from(tone_sample(TONE_HZ, TONE_PEAK, i, true));
            norm += r * r;
        }
        let part = dot / norm / TONE_PEAK;
        assert!((part - 2.0 / 3.0).abs() < 0.02, "{part}");
    }

    fn spec(width: u32, frames: u32) -> FixtureSpec {
        FixtureSpec {
            width,
            height: 64,
            frames,
            fps: 30,
            luma: 100,
            fragmented: false,
            audio: false,
        }
    }

    #[test]
    fn audio_tracks_default_to_the_spec() {
        let mut s = spec(320, 10);
        let none = FixtureExtras::default();
        assert_eq!(none.tracks(&s), 0);
        s.audio = true;
        assert_eq!(none.tracks(&s), 1);
        let two = FixtureExtras {
            audio_tracks: 2,
            ..FixtureExtras::default()
        };
        assert_eq!(two.tracks(&s), 2);
        assert_eq!(FixtureExtras::default().codec, FixtureCodec::H264);
    }

    #[test]
    fn mix_copy_last_adds_a_track_that_plays_the_mix_tone() {
        let s = spec(320, 10);
        let plain = FixtureExtras {
            audio_tracks: 4,
            ..FixtureExtras::default()
        };
        assert_eq!(plain.tracks(&s), 4);
        assert_eq!(plain.track_hz(3, 4), fixture_track_hz(3));
        let copy = FixtureExtras {
            mix_copy_last: true,
            ..plain.clone()
        };
        assert_eq!(copy.tracks(&s), 5);
        assert_eq!(copy.track_hz(0, 5), fixture_track_hz(0));
        assert_eq!(copy.track_hz(3, 5), fixture_track_hz(3));
        assert_eq!(copy.track_hz(4, 5), fixture_track_hz(0));
        assert_eq!(copy.effective_titles(5).len(), 5);
        assert_eq!(copy.effective_titles(5)[0], "Mix");
        assert_eq!(copy.effective_titles(5)[4], "Mix (copy)");
        assert!(plain.effective_titles(4).is_empty());
        let named = FixtureExtras {
            track_titles: vec!["Mix".into(), "Game".into(), "Mix (copy)".into()],
            mix_copy_last: true,
            ..FixtureExtras::default()
        };
        assert_eq!(named.tracks(&s), 3);
        assert_eq!(named.effective_titles(3), named.track_titles);
    }

    #[test]
    fn tone_peak_scales_the_fixture_amplitude() {
        assert_eq!(FixtureExtras::default().amplitude(), 8000.0);
        let quiet = FixtureExtras {
            tone_peak: Some(TONE_PEAK),
            ..FixtureExtras::default()
        };
        assert_eq!(quiet.amplitude(), TONE_PEAK);
    }

    #[test]
    fn fixtures_keep_the_sink_writer_throttled() {
        for (fragmented, hw) in [(false, false), (true, false), (false, true)] {
            let attrs = fixture_attrs(fragmented, hw).unwrap();
            let off = unsafe { attrs.GetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING) }.unwrap_or(0);
            assert_eq!(
                off, 0,
                "throttling disabled for fragmented={fragmented} hw={hw}"
            );
        }
        // The app's own writers stay unthrottled.
        let app = sink_writer_attrs(false, None, false);
        assert_eq!(
            unsafe { app.GetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING) }.unwrap(),
            1
        );
    }

    #[test]
    fn tracks_get_440_660_880() {
        let hz: Vec<f64> = (0..3).map(fixture_track_hz).collect();
        assert_eq!(hz, [440.0, 660.0, 880.0]);
    }

    #[test]
    fn luma_ramp_runs_from_16_toward_216() {
        let s = spec(320, 150);
        let ramp = FixtureExtras {
            luma_ramp: true,
            ..FixtureExtras::default()
        };
        assert_eq!(frame_luma(&s, &ramp, 0), 16);
        assert_eq!(frame_luma(&s, &ramp, 75), 116);
        assert_eq!(frame_luma(&s, &ramp, 149), 214);
        assert_eq!(frame_luma(&s, &FixtureExtras::default(), 75), 100);
    }

    #[test]
    fn index_strip_encodes_the_frame_number() {
        let s = spec(1024, 10);
        let strip = FixtureExtras {
            index_strip: true,
            ..FixtureExtras::default()
        };
        let mut y = vec![0u8; 1024 * 64];
        fill_luma(&mut y, 1024, &s, &strip, 0b1000_0000_0000_0101);
        let px = |x: usize, row: usize| y[row * 1024 + x];
        // The spike's decoder samples each cell at its centre column, row 16.
        let mut n = 0u32;
        for bit in 0..16 {
            if px(bit * 64 + 32, 16) > 128 {
                n |= 1 << bit;
            }
        }
        assert_eq!(n, 0b1000_0000_0000_0101);
        assert_eq!((px(0, 0), px(63, 31), px(64, 0)), (235, 235, 16));
        // Below the strip the frame keeps its luma.
        assert_eq!(px(0, 32), 100);
    }

    fn samples(wav: &[u8]) -> Vec<i16> {
        assert_eq!(&wav[36..40], b"data");
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect()
    }

    #[test]
    fn tone_peaks_at_or_below_minus_40_dbfs() {
        let peak = samples(&tone_wav())
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        let dbfs = 20.0 * (peak as f64 / 32768.0).log10();
        assert!(dbfs <= -40.0, "tone peak {peak} is {dbfs:.2} dBFS");
        // Still a tone, not silence: the loopback tests must hear it over an idle mix.
        assert!(peak >= 300, "tone peak {peak}");
    }

    #[test]
    fn tone_loops_on_a_whole_cycle() {
        let s = samples(&tone_wav());
        // The sample after the last one would be sample 0 again: no jump at the seam.
        let next = (TAU * TONE_HZ * s.len() as f64 / 44100.0).sin() * TONE_PEAK;
        assert_eq!(next as i16, s[0]);
        assert!(s.len() as u32 <= 44100, "{} samples", s.len());
    }
}
