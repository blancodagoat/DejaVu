//! The capture engine: frames go straight from the GPU into a Media Foundation sink
//! writer with hardware transforms. Port of `CaptureEngine.cs`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

use dejavu_core::capture_math::{
    AV1_SELF_TEST_FRAMES, Av1Failure, Av1Gate, CONVERT_SDR_ON_HDR, Codec, Depth, ErrorLatch,
    FailureGate, HDR_POISON_TAG, HdrGate, MF_E_SINK_HEADERS_NOT_FOUND, SelfTestAnswer, frame_ticks,
    pick_codec, route_failure,
};
use dejavu_core::log;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::MFVideoFormat_AV1;
use windows::core::HRESULT;

use crate::com::{MtaSend, lock, lock_for, spawn_mta};
use crate::mf::{self, hr_text};
use device::GpuDevice;
use duplication::Duplication;
use sink::{Sink, SinkInput};
use wgc::{Frame, Wgc};

pub mod device;
mod duplication;
pub mod hdr;
pub mod sink;
mod wgc;

// The session's AV1 verdict. The probe proves the machine has an AV1 encoder and
// decoder, not that the fragmented-MP4 sink can write what that encoder produces; see
// `Av1Gate` for when a failure takes AV1 out (#7, #9, #10).
static AV1: Mutex<Av1Gate> = Mutex::new(Av1Gate::NEW);

/// Probed once: a hardware AV1 encoder AND an AV1 decoder. Saves are decode-verified,
/// and Win10 has no in-box AV1 decoder even on GPUs that encode it. Under the
/// `DEJAVU_TEST_NO_HW_AV1` hook the encoder is looked for on the WARP adapter only.
pub fn av1_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let started = mf::ensure_started().is_ok();
        let encoder = if mf::simulate_no_hw_av1() {
            crate::dll::warp_adapter()
                .is_ok_and(|w| mf::has_hardware_encoder_on(&MFVideoFormat_AV1, &w))
        } else {
            mf::has_hardware_encoder(&MFVideoFormat_AV1)
        };
        started && encoder && mf::has_decoder(&MFVideoFormat_AV1)
    })
}

// The session's 10-bit verdict, separate from `AV1` so a 10-bit failure never takes
// 8-bit AV1 out and an 8-bit verified segment never excuses a 10-bit failure.
static HDR: Mutex<HdrGate> = Mutex::new(HdrGate::NEW);

/// Probed once: a hardware AV1 encoder that takes P010 input, on top of `av1_available`.
pub fn av1_10bit_available() -> bool {
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_P010,
    };
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if !av1_available() {
            return false;
        }
        let info = |sub| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: sub,
        };
        let (input, output) = (info(MFVideoFormat_P010), info(MFVideoFormat_AV1));
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        let hr = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut activates,
                &mut count,
            )
        };
        if hr.is_err() {
            return false;
        }
        if !activates.is_null() {
            unsafe {
                for a in std::slice::from_raw_parts_mut(activates, count as usize) {
                    drop(a.take());
                }
                windows::Win32::System::Com::CoTaskMemFree(Some(activates as *const _));
            }
        }
        count > 0
    })
}

/// A copy of the session's 10-bit verdict.
pub fn hdr_gate() -> HdrGate {
    *lock(&HDR)
}

/// True once HDR has been ruled out in this process; never reset outside tests.
pub fn hdr_rejected() -> bool {
    lock(&HDR).rejected()
}

/// Clears the session's 10-bit verdict. Only tests call it.
#[doc(hidden)]
pub fn reset_hdr_gate() {
    *lock(&HDR) = HdrGate::NEW;
}

/// An HDR10 start failed and recorded SDR. True when this call ruled HDR out for the
/// session (`HDR_START_FAILURE_LIMIT` in a row).
pub fn hdr_start_failed() -> bool {
    lock(&HDR).on_start_failure()
}

/// An HDR10 engine started: the start-failure streak starts over.
pub fn hdr_started() {
    lock(&HDR).on_started();
}

/// True for the one start that should run the 10-bit self-test this session.
pub fn claim_hdr10_self_test() -> bool {
    lock(&HDR).try_claim_self_test()
}

/// The SDR format an HDR display records on when HDR10 is not what it records: the
/// stage 1 path until a display in HDR verified the converter (D-B5).
pub fn sdr_format_for(sdr_white_nits: f32) -> CaptureFormat {
    if CONVERT_SDR_ON_HDR {
        CaptureFormat::SdrFromHdrDisplay { sdr_white_nits }
    } else {
        CaptureFormat::Sdr
    }
}

/// Feeds a 10-bit writer failure to `HdrGate` (never to `Av1Gate`). True when this call
/// poisoned HDR for the session.
fn hdr_writer_failed(why: &str, hresult: i32, frames: u32) -> bool {
    debug_assert_eq!(route_failure(Depth::Ten), FailureGate::Hdr);
    let poisoned = lock(&HDR).on_writer_failure(hresult, frames);
    if poisoned {
        log::write(&format!(
            "HDR encoder failed; recording SDR this session ({why})"
        ));
    }
    poisoned
}

/// `msg` with `HDR_POISON_TAG` in front once HDR is out, so the buffer can tell an HDR
/// poisoning from any other engine error.
fn hdr_message(msg: String) -> String {
    if hdr_rejected() {
        format!("{HDR_POISON_TAG}{msg}")
    } else {
        msg
    }
}

/// The 10-bit twin of `verify_first_av1_segment`: until one HDR10 segment has been
/// read back, a finalized one is the evidence. True when it poisoned HDR.
fn verify_first_hdr_segment(path: Option<&Path>, frames: u32) -> bool {
    let Some(path) = path else {
        return false;
    };
    {
        let g = lock(&HDR);
        if frames == 0 || g.verified() || g.rejected() {
            return false;
        }
    }
    match mf::probe_video(path, 1) {
        Ok(p) if p.frames > 0 => {
            lock(&HDR).on_segment_verified();
            log::write("HDR segment read back; HDR stays on");
            false
        }
        Ok(_) => hdr_writer_failed(
            "the first HDR segment decoded to no frames",
            MF_E_SINK_HEADERS_NOT_FOUND,
            frames,
        ),
        Err(e) => hdr_writer_failed(
            &format!("the first HDR segment did not read back: {e}"),
            MF_E_SINK_HEADERS_NOT_FOUND,
            frames,
        ),
    }
}

/// Test hook: 10-bit capture writers take three frames, then fail with the header error.
static HDR10_WRITE_FAIL: AtomicBool = AtomicBool::new(false);
/// Test hook: the 10-bit self-test's writer fails that way.
static HDR10_SELF_TEST_FAIL: AtomicBool = AtomicBool::new(false);
/// Test hook: the 10-bit self-test waits this long before it starts. 0 is off.
static HDR10_SELF_TEST_STALL_MS: AtomicU32 = AtomicU32::new(0);

/// Makes every 10-bit capture writer fail after three frames (true) or not. Only tests
/// call it.
#[doc(hidden)]
pub fn force_hdr10_write_failure(on: bool) {
    HDR10_WRITE_FAIL.store(on, Ordering::SeqCst);
}

/// Makes the 10-bit self-test's writer fail as `MF_E_SINK_HEADERS_NOT_FOUND` after a
/// few frames (true) or not. Only tests call it.
#[doc(hidden)]
pub fn force_hdr10_self_test_failure(on: bool) {
    HDR10_SELF_TEST_FAIL.store(on, Ordering::SeqCst);
}

/// Makes the next 10-bit self-tests wait `stall` before they start (`None` turns it
/// off). Only tests call it.
#[doc(hidden)]
pub fn stall_hdr10_self_test(stall: Option<Duration>) {
    let ms = stall.map_or(0, |d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX));
    HDR10_SELF_TEST_STALL_MS.store(ms, Ordering::SeqCst);
}

/// Makes every FP16 desktop duplication fail as if `DuplicateOutput1` refused it, so
/// the duplication backend falls back to the stage 1 path. Only tests call it.
#[doc(hidden)]
pub fn force_dup1_failure(on: bool) {
    duplication::force_dup1_failure(on);
}

/// Test hook: lets a duplication engine build a non-`Sdr` format (FP16, no pointer).
static ALLOW_FP16_DUP: AtomicBool = AtomicBool::new(false);
/// Test hook: every converter pass on an engine fails as a `convert` stage error.
static CONVERT_FAIL: AtomicBool = AtomicBool::new(false);
/// Test hook: every 10-bit `create_writer` (start and rotate) is refused.
static HDR10_OPEN_FAIL: AtomicBool = AtomicBool::new(false);

/// Lets a duplication engine build `Hdr10` or `SdrFromHdrDisplay` (true), which records
/// with no mouse pointer; shipped code never does, so the FP16 source stays tested until
/// it draws the pointer. Only tests call it.
#[doc(hidden)]
pub fn allow_fp16_duplication(on: bool) {
    ALLOW_FP16_DUP.store(on, Ordering::SeqCst);
}

/// Makes every converter pass fail as a `convert` stage error (true) or not. Only tests
/// call it.
#[doc(hidden)]
pub fn force_convert_failure(on: bool) {
    CONVERT_FAIL.store(on, Ordering::SeqCst);
}

/// Makes every 10-bit writer refuse to open (true) or not. Only tests call it.
#[doc(hidden)]
pub fn force_hdr10_open_failure(on: bool) {
    HDR10_OPEN_FAIL.store(on, Ordering::SeqCst);
}

/// Opens the sink's next writer; a 10-bit one goes through the open-failure hook and,
/// on success, restarts `HdrGate`'s open-failure streak.
fn open_writer(sink: &mut Sink, depth: Depth, path: &Path) -> Result<(), String> {
    if depth != Depth::Ten {
        return sink.create_writer(path);
    }
    if HDR10_OPEN_FAIL.load(Ordering::SeqCst) {
        return Err("test hook: the 10-bit writer refused to open".into());
    }
    sink.create_writer(path)?;
    lock(&HDR).on_writer_opened();
    Ok(())
}

/// A 10-bit writer that refused to open, fed to `HdrGate` (never to `Av1Gate`). True when
/// this call poisoned HDR for the session.
fn hdr_writer_open_failed(why: &str) -> bool {
    let poisoned = lock(&HDR).on_writer_open_failure();
    if poisoned {
        log::write(&format!(
            "HDR encoder failed; recording SDR this session ({why})"
        ));
    }
    poisoned
}

/// How many times this process compiled the converter's shaders (at most once).
#[doc(hidden)]
pub fn shader_compiles() -> u32 {
    hdr::shader_compiles()
}

/// True once AV1 has been ruled out in this process; never reset outside tests.
pub fn av1_rejected() -> bool {
    lock(&AV1).rejected()
}

/// A copy of the session's AV1 verdict.
pub fn av1_gate() -> Av1Gate {
    *lock(&AV1)
}

/// AV1 is out for the session. True only for the call that rejected it.
pub(crate) fn reject_av1() -> bool {
    lock(&AV1).reject()
}

/// True for the one start that should run the AV1 self-test for an engine capturing
/// at `width`x`height`: once per capture size and encoder (NVENC or the MFT) this
/// session (`Av1Gate::try_claim_self_test`).
pub fn claim_av1_self_test(width: u32, height: u32, nvenc: bool) -> bool {
    lock(&AV1).try_claim_self_test(width, height, nvenc)
}

/// Clears the session's AV1 verdict. Only tests call it.
#[doc(hidden)]
pub fn reset_av1_gate() {
    *lock(&AV1) = Av1Gate::NEW;
}

/// Where the `DEJAVU_TEST_AV1_FAIL` hook forces the #9/#10 header failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1Fail {
    /// AV1 writers take three frames, then fail with `MF_E_SINK_HEADERS_NOT_FOUND`.
    Write = 1,
    /// The startup self-test fails the same way.
    SelfTest = 2,
    /// The startup self-test fails that way only while its writer carries colour tags.
    SelfTestTagged = 3,
}

/// 0 is unread, 1 off, else `Av1Fail as u8 + 1`.
static AV1_FAIL: AtomicU8 = AtomicU8::new(0);

/// `DEJAVU_TEST_AV1_FAIL=write|selftest` (test-hooks builds only: debug, or `--features
/// test-hooks`; shipped builds never) forces the header failure, which proves the H.264
/// fallback on a PC whose AV1 works. Read once per process unless a test sets it.
pub(crate) fn forced_av1_failure() -> Option<Av1Fail> {
    let mut v = AV1_FAIL.load(Ordering::SeqCst);
    if v == 0 {
        let hook = if cfg!(any(debug_assertions, feature = "test-hooks")) {
            match std::env::var("DEJAVU_TEST_AV1_FAIL").ok().as_deref() {
                Some("write") => Some(Av1Fail::Write),
                Some("selftest") => Some(Av1Fail::SelfTest),
                Some("selftest-tagged") => Some(Av1Fail::SelfTestTagged),
                _ => None,
            }
        } else {
            None
        };
        if let Some(h) = hook {
            log::write(&format!("test hook: AV1 fails at {h:?}"));
        }
        v = hook.map_or(1, |h| h as u8 + 1);
        AV1_FAIL.store(v, Ordering::SeqCst);
    }
    match v {
        2 => Some(Av1Fail::Write),
        3 => Some(Av1Fail::SelfTest),
        4 => Some(Av1Fail::SelfTestTagged),
        _ => None,
    }
}

/// Sets the forced AV1 failure for this process (`None` turns it off). Only tests call
/// it; shipped code never does.
#[doc(hidden)]
pub fn force_av1_failure(at: Option<Av1Fail>) {
    AV1_FAIL.store(at.map_or(1, |h| h as u8 + 1), Ordering::SeqCst);
}

/// Feeds a writer failure to the gate in one locked step. True when the engine should
/// rebuild silently (no failure count, no balloon): AV1 was ruled out, just now or by
/// another thread, or a colour-tagged AV1 writer died and the tags are dropped first.
/// False for an ordinary engine error. Logs nothing under the gate lock.
fn av1_writer_failed(why: &str, codec: Codec, hresult: i32, tagged: bool) -> bool {
    let verdict = lock(&AV1).on_writer_failure(codec, hresult, tagged);
    match verdict {
        Av1Failure::Engine => false,
        Av1Failure::AlreadyOut => true,
        Av1Failure::DropTags => {
            // Both are silent rebuilds, as 1.5's straight fallback is (it has no tags).
            sink::colour_tags_refused();
            log::write(&format!(
                "AV1 failed with colour tags ({why}); retrying without them"
            ));
            true
        }
        Av1Failure::Rejected => {
            log::write(&format!(
                "AV1 cannot write MP4 on this PC ({why}); H264 for the rest of this session"
            ));
            true
        }
    }
}

/// Until one AV1 segment has been read back, a finalized segment is the evidence of
/// whether this PC's AV1 path writes playable MP4: decoded, AV1 stays for the session
/// and later failures count as device losses; not decoded, AV1 is out. One decode of
/// one frame, for the session's first AV1 segment only. True when it rejected AV1.
fn verify_first_av1_segment(path: Option<&Path>, frames: u32, codec: Codec, tagged: bool) -> bool {
    let Some(path) = path else {
        return false;
    };
    if !av1_gate().needs_verify(codec, frames) {
        return false;
    }
    match mf::probe_video(path, 1) {
        Ok(p) if p.frames > 0 => {
            lock(&AV1).on_segment_verified();
            log::write("AV1 segment read back; AV1 stays on");
            false
        }
        Ok(_) => av1_writer_failed(
            "the first AV1 segment decoded to no frames",
            codec,
            MF_E_SINK_HEADERS_NOT_FOUND,
            tagged,
        ),
        Err(e) => av1_writer_failed(
            &format!("the first AV1 segment did not read back: {e}"),
            codec,
            MF_E_SINK_HEADERS_NOT_FOUND,
            tagged,
        ),
    }
}

/// How long a rotation waits for the writer lock before calling the engine dead.
/// Rotation blocks on the previous segment's finalize, normally ~250 ms.
const ROTATE_WAIT: Duration = Duration::from_secs(3);

/// Why a rotation did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotateError {
    /// An engine error for the restart machinery: counted, may show a balloon.
    Failed(String),
    /// The AV1 writer stopped answering before the session's first verified AV1
    /// segment, which ruled AV1 out (`Av1Gate::on_writer_hang`). Not an error to report:
    /// rebuild silently, and the new engine is H.264. The engine's codec-rejected
    /// callback does not fire for it as well.
    CodecRejected(String),
}

impl std::fmt::Display for RotateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RotateError::Failed(e) | RotateError::CodecRejected(e) => f.write_str(e),
        }
    }
}

/// Holds the next AV1 write (from its fourth frame) for this long with the writer lock
/// taken, once (test-hooks only: tests set it to force a stalling AV1 writer on a PC
/// whose AV1 works). 0 is off.
static HANG_AV1_WRITE_MS: AtomicU32 = AtomicU32::new(0);

/// Makes the next AV1 write hang for `hold` under the writer lock (`None` turns it
/// off). Only tests call it; shipped code never does.
#[doc(hidden)]
pub fn hang_next_av1_write(hold: Option<Duration>) {
    let ms = hold.map_or(0, |d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX));
    HANG_AV1_WRITE_MS.store(ms, Ordering::SeqCst);
}

/// How the engine captures and encodes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CaptureFormat {
    /// The stage 1 path: an 8-bit desktop, 8-bit encode.
    Sdr,
    /// An HDR display recorded as SDR: FP16 capture, tone mapped to 8-bit.
    SdrFromHdrDisplay { sdr_white_nits: f32 },
    /// An HDR game on an HDR display: FP16 capture, 10-bit HDR10 encode.
    Hdr10 { sdr_white_nits: f32 },
}

/// What `CaptureEngine::new` builds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EngineOptions {
    pub fps: u32,
    /// The encoder value (`Quality::value`), not the setting.
    pub quality: u32,
    /// Asks for the Desktop Duplication source; ignored for a window target.
    pub duplicate: bool,
    pub format: CaptureFormat,
}

// Engines built and not yet dropped, process-wide.
static LIVE_ENGINES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Capture engines alive in this process right now. For tests of "never two at once".
#[doc(hidden)]
pub fn live_engines() -> usize {
    LIVE_ENGINES.load(Ordering::SeqCst)
}

/// What to capture: a monitor (`HMONITOR`) or a window (`HWND`), as `isize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Monitor(isize),
    Window(isize),
}

/// The state frame callbacks share with the engine's owner. Frame sources hold it
/// only weakly, so dropping the engine tears everything down.
struct Inner {
    sink: Mutex<MtaSend<Sink>>,
    // Outside the sink lock: the size check and `fail` trip it without the writer.
    latch: Mutex<ErrorLatch>,
    // Mirrors of the sink's counters, readable without waiting on a busy writer.
    frames: AtomicU32,
    av1: AtomicBool,
    tagged: AtomicBool,
    width: u32,
    height: u32,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
    /// Raised once when this engine's AV1 writer failed in a way that rules AV1 (or the
    /// colour tags on it) out for the session. Not an error to report: the owner
    /// rebuilds, and the new engine runs without what failed.
    on_rejected: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    rejected_raised: AtomicBool,
    /// `Ten` for an HDR10 engine: its failures go to `HdrGate` only, never to `Av1Gate`.
    depth: Depth,
}

impl Inner {
    fn sync(&self, sink: &Sink) {
        self.frames
            .store(sink.frames_in_segment(), Ordering::SeqCst);
        self.av1.store(sink.codec() == Codec::Av1, Ordering::SeqCst);
        self.tagged.store(sink.colour_tagged(), Ordering::SeqCst);
    }

    fn codec(&self) -> Codec {
        if self.av1.load(Ordering::SeqCst) {
            Codec::Av1
        } else {
            Codec::H264
        }
    }

    fn on_frame(&self, frame: Result<Frame, String>) {
        let frame = match frame {
            Ok(f) => f,
            Err(e) => return self.fail("surface-access", E_FAIL.0, e),
        };
        // A resized window (or changed display mode) delivers frames at a new size;
        // CopyResource silently no-ops on mismatched textures and the clip freezes
        // while looking healthy. Surface it through the error path: the restart
        // rebuilds the engine at the new size.
        if (frame.width, frame.height) != (self.width as i32, self.height as i32) {
            let first = lock(&self.latch).trip();
            if first {
                (self.on_error)(format!(
                    "capture size changed to {}x{}",
                    frame.width, frame.height
                ));
            }
            return;
        }
        self.write(&frame.texture, frame.time);
    }

    /// The write path every frame source shares. `fail` runs after the guard is gone.
    fn write(&self, texture: &ID3D11Texture2D, now: i64) {
        let result = {
            let mut g = lock(&self.sink);
            let eight = self.depth == Depth::Eight;
            if eight
                && g.0.codec() == Codec::Av1
                && g.0.frames_in_segment() >= 3
                && HANG_AV1_WRITE_MS.load(Ordering::SeqCst) > 0
            {
                let ms = HANG_AV1_WRITE_MS.swap(0, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(u64::from(ms)));
            }
            // The #9/#10 failure, forced on the capture path only (the self-test has its
            // own hook): a few AV1 frames accepted, then the header error.
            let forced = if eight {
                g.0.codec() == Codec::Av1 && forced_av1_failure() == Some(Av1Fail::Write)
            } else {
                HDR10_WRITE_FAIL.load(Ordering::SeqCst)
            };
            let r = if forced && g.0.frames_in_segment() >= 3 {
                Err(("write", HRESULT(MF_E_SINK_HEADERS_NOT_FOUND).into()))
            } else if CONVERT_FAIL.load(Ordering::SeqCst) && g.0.has_converter() {
                Err(("convert", E_FAIL.into()))
            } else {
                g.0.write_frame(texture, now)
            };
            self.sync(&g.0);
            r
        };
        if let Err((stage, e)) = result {
            self.fail(stage, e.code().0, hr_text(e));
        }
    }

    fn fail(&self, stage: &str, hresult: i32, msg: String) {
        let first = lock(&self.latch).trip();
        if first {
            log::write(&format!("engine error detail ({stage}): {msg}"));
        }
        if self.depth == Depth::Ten {
            // HDR10 has its own gate: a failure here never touches AV1. A poisoning is
            // still reported through `on_error`, tagged, so the owner restarts in SDR
            // without counting it as a failure.
            hdr_writer_failed(
                &format!("{stage}: {msg}"),
                hresult,
                self.frames.load(Ordering::SeqCst),
            );
            if first {
                (self.on_error)(hdr_message(format!("{stage}: {msg}")));
            }
            return;
        }
        // A failed converter pass or pool copy is not the encoder failing: it never
        // reaches `Av1Gate`, or a device reset on an 8-bit engine could rule AV1 (or its
        // colour tags) out for the session although the writer was fine.
        if matches!(stage, "convert" | "copy") {
            if first {
                (self.on_error)(format!("{stage}: {msg}"));
            }
            return;
        }
        // The sink takes the first few AV1 frames and only then fails (#9, #10), so
        // "before its first frame" never fired and every rebuild chose AV1 again. The
        // gate decides instead: the header error, or anything before the first good AV1
        // segment. A rejection is not a user-facing error, just a rebuild on H.264.
        // A segment written with colour tags may have died of the tags: they are dropped
        // for the process first, and AV1 is ruled out only if an untagged one dies too.
        if av1_writer_failed(
            &format!("{stage}: {msg}"),
            self.codec(),
            hresult,
            self.tagged.load(Ordering::SeqCst),
        ) {
            self.codec_rejected();
            return;
        }
        if first {
            (self.on_error)(format!("{stage}: {msg}"));
        }
    }

    /// Once per engine: every frame after the failure fails the same way.
    fn codec_rejected(&self) {
        if self.rejected_raised.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(f) = self.on_rejected.get() {
            f();
        }
    }
}

/// Windows.Graphics.Capture (or Desktop Duplication) frames straight into the sink
/// writer. The writer rotates between segment files without stopping capture, so a
/// seam costs one frame at most.
pub struct CaptureEngine {
    // Options so `drop` can stop frame delivery before anything else. Exactly one is
    // set: WGC for windows and by default, duplication when asked for on a monitor.
    wgc: Option<MtaSend<Wgc>>,
    dup: Option<MtaSend<Duplication>>,
    inner: Arc<Inner>,
    format: CaptureFormat,
    _gpu: MtaSend<GpuDevice>,
}

impl CaptureEngine {
    /// `opts.duplicate` asks for the Desktop Duplication source, which is ignored for a
    /// window target because DXGI duplicates outputs, not windows.
    ///
    /// `Sdr` is the stage 1 path exactly: B8G8R8A8 capture, `CopyResource`, ARGB32 input,
    /// no converter. The other formats capture FP16 and draw it through the converter.
    /// What gets built can be less than what was asked, and `format()` says what it is:
    /// `Hdr10` without a hardware AV1 Main 10 encoder, or after HDR was ruled out this
    /// session, records the SDR format of the display rule (`sdr_format_for`); a converter
    /// that does not compile, or a duplication that cannot deliver FP16, records `Sdr`.
    /// A duplication target always records `Sdr`: the FP16 duplication source draws no
    /// mouse pointer yet, and every 1.x duplication clip has one.
    pub fn new(
        target: Target,
        opts: EngineOptions,
        on_error: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<CaptureEngine, String> {
        let EngineOptions {
            fps,
            quality,
            duplicate,
            format,
        } = opts;
        let format = match target {
            Target::Monitor(_)
                if duplicate
                    && format != CaptureFormat::Sdr
                    && !ALLOW_FP16_DUP.load(Ordering::SeqCst) =>
            {
                static LOGGED: AtomicBool = AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::SeqCst) {
                    log::write(
                        "hdr: desktop duplication records SDR (its FP16 source draws no mouse pointer yet)",
                    );
                }
                CaptureFormat::Sdr
            }
            _ => buildable(format),
        };
        let gpu = GpuDevice::create()?;
        let codec = pick_codec(av1_available(), av1_rejected());
        let mut format = format;
        let fp16 = format != CaptureFormat::Sdr;
        // A live duplication is a limited system resource: every early return below
        // drops it (RAII), so a failed engine never leaks one.
        let (dup, item, width, height) = match target {
            Target::Monitor(monitor) if duplicate => {
                let d = Duplication::new(&gpu, monitor, fps, fp16)?;
                if fp16 && !d.fp16() {
                    format = CaptureFormat::Sdr;
                }
                let (w, h) = (d.width() as i32, d.height() as i32);
                (Some(d), None, w, h)
            }
            _ => {
                let item = wgc::create_item(&target).map_err(hr_text)?;
                let size = item.Size().map_err(hr_text)?;
                (None, Some(item), size.Width, size.Height)
            }
        };
        if width < 2 || height < 2 {
            return Err("The capture target has no visible size (minimized window?).".into());
        }
        let (width, height) = (width as u32, height as u32);
        let input = match format {
            CaptureFormat::Sdr => SinkInput::Argb,
            CaptureFormat::SdrFromHdrDisplay { sdr_white_nits } => {
                SinkInput::Fp16ToArgb { sdr_white_nits }
            }
            CaptureFormat::Hdr10 { sdr_white_nits } => SinkInput::Fp16ToP010 { sdr_white_nits },
        };
        let depth = if input.hdr10() {
            Depth::Ten
        } else {
            Depth::Eight
        };
        let sink = match Sink::new_with(&gpu, width, height, fps, quality, codec, input) {
            Ok(s) => s,
            Err(e) if depth == Depth::Ten => {
                hdr_writer_failed(&format!("sink: {e}"), E_FAIL.0, 0);
                return Err(hdr_message(e));
            }
            Err(e) => return Err(e),
        };
        let codec = sink.codec();
        let inner = Arc::new(Inner {
            sink: Mutex::new(MtaSend(sink)),
            latch: Mutex::new(ErrorLatch::default()),
            frames: AtomicU32::new(0),
            av1: AtomicBool::new(codec == Codec::Av1),
            tagged: AtomicBool::new(false),
            width,
            height,
            on_error,
            on_rejected: OnceLock::new(),
            rejected_raised: AtomicBool::new(false),
            depth,
        });
        let wgc = match item {
            Some(item) => {
                // Weak: pool -> handler -> state would otherwise be a cycle, Drop would
                // never run, and every restart would leak a live capture session.
                let weak = Arc::downgrade(&inner);
                let size = windows::Graphics::SizeInt32 {
                    Width: width as i32,
                    Height: height as i32,
                };
                let wgc = Wgc::new(
                    &gpu.winrt,
                    &item,
                    size,
                    format != CaptureFormat::Sdr,
                    move |frame| {
                        if let Some(inner) = weak.upgrade() {
                            inner.on_frame(frame);
                        }
                    },
                )
                .map_err(hr_text)?;
                Some(MtaSend(wgc))
            }
            None => None,
        };
        LIVE_ENGINES.fetch_add(1, Ordering::SeqCst);
        Ok(CaptureEngine {
            wgc,
            dup: dup.map(MtaSend),
            inner,
            format,
            _gpu: MtaSend(gpu),
        })
    }

    /// Called once, instead of `on_error`, when this engine's AV1 writer fails in a way
    /// that rules AV1 (or the colour tags on it) out for the session. Set it before
    /// `start`; a second call is ignored. It runs on a frame or finalize thread, so it
    /// must not block.
    pub fn on_codec_rejected(&self, f: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.inner.on_rejected.set(f);
    }

    /// The capture size: the encoder input.
    pub fn size(&self) -> (u32, u32) {
        (self.inner.width, self.inner.height)
    }

    /// True while this engine's AV1 goes through NVENC (`Sink::uses_nvenc`).
    pub fn uses_nvenc(&self) -> bool {
        lock(&self.inner.sink).0.uses_nvenc()
    }

    /// Opens the first segment and starts frame delivery.
    pub fn start(&self, path: &Path) -> Result<(), String> {
        {
            let mut g = lock(&self.inner.sink);
            if let Err(e) = open_writer(&mut g.0, self.inner.depth, path) {
                if self.inner.depth == Depth::Ten {
                    drop(g);
                    hdr_writer_open_failed(&format!("writer: {e}"));
                    return Err(hdr_message(e));
                }
                return Err(e);
            }
            g.0.reset_segment();
            self.inner.sync(&g.0);
            lock(&self.inner.latch).reset();
        }
        if let Some(w) = &self.wgc {
            w.0.start().map_err(hr_text)?;
        }
        if let Some(d) = &self.dup {
            // The size is fixed by the output, so the per-frame size check never
            // applies; a mode change arrives through `on_failed` and rebuilds the
            // engine. Weak for the same reason as the WGC handler.
            let frames = Arc::downgrade(&self.inner);
            let failed = Arc::downgrade(&self.inner);
            d.0.start(
                Box::new(move |texture, now| {
                    if let Some(inner) = frames.upgrade() {
                        inner.write(texture, now);
                    }
                }),
                Box::new(move |msg| {
                    if let Some(inner) = failed.upgrade() {
                        let first = lock(&inner.latch).trip();
                        if first {
                            (inner.on_error)(msg);
                        }
                    }
                }),
            );
        }
        Ok(())
    }

    /// Swaps to the next segment file without stopping capture: the new writer is
    /// live before the old one finalizes on a worker thread. `on_finalized` gets the
    /// old segment's frame count, even when its Finalize fails.
    pub fn rotate(
        &self,
        next: &Path,
        on_finalized: Box<dyn FnOnce(u32) + Send>,
    ) -> Result<(), RotateError> {
        // Bounded, unlike the other holders of this lock: a WriteSample that never
        // returns keeps it forever, and rotation runs while the buffer's own lock is
        // held, so an unbounded wait froze the whole buffer, save and exit included
        // (#5). Failing hands the engine to the caller's restart machinery.
        let Some(mut g) = lock_for(&self.inner.sink, ROTATE_WAIT) else {
            let why = "the encoder stopped responding".to_owned();
            if self.inner.depth == Depth::Ten {
                hdr_writer_failed(&why, E_FAIL.0, self.inner.frames.load(Ordering::SeqCst));
                return Err(RotateError::Failed(hdr_message(why)));
            }
            // An AV1 path that stalls instead of failing: before the first verified AV1
            // segment it rules AV1 out, or every rebuilt engine would be AV1 and wedge
            // again (1.5's guard was its self-test timeout).
            let verdict = lock(&AV1).on_writer_hang(self.inner.codec());
            return match verdict {
                Av1Failure::Engine => Err(RotateError::Failed(why)),
                Av1Failure::Rejected | Av1Failure::AlreadyOut | Av1Failure::DropTags => {
                    if verdict == Av1Failure::Rejected {
                        log::write(&format!(
                            "AV1 writer hung ({why}); H264 for the rest of this session"
                        ));
                    }
                    // The caller rebuilds; a late frame failure must not raise it again.
                    self.inner.rejected_raised.store(true, Ordering::SeqCst);
                    Err(RotateError::CodecRejected(why))
                }
            };
        };
        let sink = &mut g.0;
        let frames = sink.frames_in_segment();
        let old_codec = sink.codec();
        let old_tagged = sink.colour_tagged();
        let old_path = sink.current_path().map(Path::to_path_buf);
        let old = sink.take_writer();
        if let Err(e) = open_writer(sink, self.inner.depth, next) {
            sink.restore_writer(old, old_path);
            self.inner.sync(sink);
            if self.inner.depth == Depth::Ten {
                // As in `start`: HDR10 has no in-sink fallback, so a writer that keeps
                // refusing must end in SDR, not in the give-up streak.
                drop(g);
                hdr_writer_open_failed(&format!("writer: {e}"));
                return Err(RotateError::Failed(hdr_message(e)));
            }
            return Err(RotateError::Failed(e));
        }
        sink.reset_segment();
        self.inner.sync(sink);
        // One report per segment, not per engine: without the reset, an engine that
        // errored once cycles on mute until something else kills it.
        lock(&self.inner.latch).reset();
        drop(g);

        if let Some(old) = old {
            let inner = self.inner.clone();
            let old = MtaSend(old);
            spawn_mta("DejaVu finalize", move || {
                let old = old;
                let finalized = {
                    // Under the lock: Finalize while another thread is inside
                    // WriteSample deadlocks in Media Foundation. Frames arriving during
                    // the ~200 ms of finalization briefly wait; no seconds are lost.
                    let _g = lock(&inner.sink);
                    Sink::try_finalize(old.0)
                };
                if inner.depth == Depth::Ten {
                    let poisoned = match finalized {
                        Ok(()) => verify_first_hdr_segment(old_path.as_deref(), frames),
                        Err(e) => {
                            let why = format!("finalize: {}", hr_text(e.clone()));
                            log::write(&format!("segment {why}"));
                            hdr_writer_failed(&why, e.code().0, frames)
                        }
                    };
                    if poisoned && lock(&inner.latch).trip() {
                        (inner.on_error)(hdr_message("the HDR segment did not finalize".into()));
                    }
                    on_finalized(frames);
                    return;
                }
                // Off the sink lock: the decode check needs no writer.
                let rejected = match finalized {
                    Ok(()) => {
                        verify_first_av1_segment(old_path.as_deref(), frames, old_codec, old_tagged)
                    }
                    Err(e) => {
                        let why = format!("finalize: {}", hr_text(e.clone()));
                        log::write(&format!("segment {why}"));
                        // An H.264 finalize failure stays what it was: logged, no rebuild.
                        old_codec == Codec::Av1
                            && av1_writer_failed(&why, old_codec, e.code().0, old_tagged)
                    }
                };
                if rejected {
                    inner.codec_rejected();
                }
                // Even after a failed finalize: the owner disposes the segment's audio
                // capture here, and the join drops a video that does not decode.
                on_finalized(frames);
            });
        }
        Ok(())
    }

    /// Finalizes the current segment. Blocking; frames keep arriving until drop and
    /// are discarded with no writer.
    pub fn stop(&self) {
        let (path, frames, codec, tagged, finalized) = {
            let mut g = lock(&self.inner.sink);
            let path = g.0.current_path().map(Path::to_path_buf);
            let (frames, codec) = (g.0.frames_in_segment(), g.0.codec());
            let tagged = g.0.colour_tagged();
            // Taken before finalizing: the second stop (in drop) finds no writer.
            let Some(w) = g.0.take_writer() else {
                return;
            };
            (path, frames, codec, tagged, Sink::try_finalize(w))
        };
        // Off the lock. A save inside the first segment lands here, not in rotate; the
        // owner is already stopping or restarting, so no codec-rejected callback.
        if self.inner.depth == Depth::Ten {
            match finalized {
                Ok(()) => {
                    verify_first_hdr_segment(path.as_deref(), frames);
                }
                Err(e) => {
                    hdr_writer_failed(
                        &format!("finalize: {}", hr_text(e.clone())),
                        e.code().0,
                        frames,
                    );
                }
            }
            return;
        }
        match finalized {
            Ok(()) => {
                verify_first_av1_segment(path.as_deref(), frames, codec, tagged);
            }
            Err(e) if codec == Codec::Av1 => {
                av1_writer_failed(
                    &format!("finalize: {}", hr_text(e.clone())),
                    codec,
                    e.code().0,
                    tagged,
                );
            }
            Err(_) => {}
        }
    }

    /// Frames written to the current segment file so far.
    pub fn frames_in_segment(&self) -> u32 {
        self.inner.frames.load(Ordering::SeqCst)
    }

    pub fn codec(&self) -> Codec {
        self.inner.codec()
    }

    /// The format this engine was built for.
    pub fn format(&self) -> CaptureFormat {
        self.format
    }

    /// True when frames come from Desktop Duplication rather than WGC.
    pub fn using_duplication(&self) -> bool {
        self.dup.is_some()
    }

    /// True when frames go through the FP16 converter (never on `Sdr`).
    #[doc(hidden)]
    pub fn debug_has_converter(&self) -> bool {
        lock(&self.inner.sink).0.has_converter()
    }

    /// The encoder input subtype (`MFVideoFormat_ARGB32` or `MFVideoFormat_P010`).
    #[doc(hidden)]
    pub fn debug_input_subtype(&self) -> windows::core::GUID {
        lock(&self.inner.sink).0.input_subtype()
    }

    #[doc(hidden)]
    pub fn inner_weak(&self) -> Weak<impl Send + Sync + use<>> {
        Arc::downgrade(&self.inner)
    }

    /// What takes a screenshot of this engine's frames from any thread, after the
    /// caller let go of whatever lock it found the engine under.
    pub fn snapshotter(&self) -> Snapshotter {
        Snapshotter {
            inner: Arc::downgrade(&self.inner),
            format: self.format,
        }
    }
}

/// How long a screenshot waits for the sink lock: a frame being written takes
/// milliseconds; a writer that hangs must not hang the screenshot worker for long.
const SNAPSHOT_WAIT: Duration = Duration::from_millis(500);
/// How long a screenshot waits for the GPU to finish its copy (polled, no lock held).
const SNAPSHOT_MAP_WAIT: Duration = Duration::from_secs(2);

/// Takes the newest recorded frame of one engine (`CaptureEngine::snapshotter`): the
/// picture the clip has, so every window kept out of clips is kept out here too.
pub struct Snapshotter {
    inner: Weak<Inner>,
    format: CaptureFormat,
}

impl Snapshotter {
    /// The newest recorded frame as RGBA8: B8G8R8A8 as it is, an HDR10 recording
    /// mapped to SDR the way an SDR recording of an HDR display is. The sink lock is
    /// held only to queue the GPU copy; the read and the conversion run after it, on
    /// the calling thread (an MTA worker).
    pub fn take(&self) -> Result<crate::imaging::Rgba, String> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_P010;
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

        let staging = {
            let Some(inner) = self.inner.upgrade() else {
                return Err("the recording stopped".into());
            };
            let Some(g) = lock_for(&inner.sink, SNAPSHOT_WAIT) else {
                return Err("the encoder is busy".into());
            };
            let copied = g.0.copy_last_frame();
            drop(g);
            drop(inner);
            match copied {
                None => return Err("no frame recorded yet".into()),
                Some(r) => r?,
            }
        };
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            staging.GetDesc(&mut desc);
            let device = staging.GetDevice().map_err(hr_text)?;
            let context = device.GetImmediateContext().map_err(hr_text)?;
            // A blocking Map would hold the device's multithread lock while the GPU
            // drains its queue up to the copy, delaying the frame callback and the
            // encoder on a busy GPU. Flush, then poll without waiting.
            context.Flush();
            let deadline = std::time::Instant::now() + SNAPSHOT_MAP_WAIT;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            loop {
                match context.Map(
                    &staging,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                ) {
                    Ok(()) => break,
                    Err(e)
                        if e.code() == DXGI_ERROR_WAS_STILL_DRAWING
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => return Err(hr_text(e)),
                }
            }
            let (w, h, pitch) = (desc.Width, desc.Height, mapped.RowPitch as usize);
            let len = if desc.Format == DXGI_FORMAT_P010 {
                pitch * h as usize * 3 / 2
            } else {
                pitch * h as usize
            };
            let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, len);
            let pixels = if desc.Format == DXGI_FORMAT_P010 {
                let white = match self.format {
                    CaptureFormat::Hdr10 { sdr_white_nits }
                    | CaptureFormat::SdrFromHdrDisplay { sdr_white_nits } => sdr_white_nits,
                    CaptureFormat::Sdr => 80.0,
                };
                dejavu_core::shot::p010_to_rgba(bytes, pitch, w, h, white)
            } else if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                dejavu_core::shot::bgra_to_rgba(bytes, pitch, w, h)
            } else {
                None
            };
            context.Unmap(&staging, 0);
            let pixels = pixels.ok_or_else(|| {
                format!("frame format {} at {w}x{h} (pitch {pitch})", desc.Format.0)
            })?;
            Ok(crate::imaging::Rgba {
                width: w,
                height: h,
                pixels,
            })
        }
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        // Frame delivery first: finalizing a writer that another thread is still
        // writing into deadlocks in Media Foundation.
        drop(self.wgc.take());
        drop(self.dup.take());
        self.stop();
        LIVE_ENGINES.fetch_sub(1, Ordering::SeqCst);
        // The sample allocator is uninitialized and released when the last `Inner`
        // reference goes (`Sink::drop`), after any in-flight frame callback.
    }
}

/// What `new` can build for `format` on this PC this session (see `new`).
fn buildable(format: CaptureFormat) -> CaptureFormat {
    static NO_ENCODER_LOGGED: AtomicBool = AtomicBool::new(false);
    static REJECTED_LOGGED: AtomicBool = AtomicBool::new(false);
    static NO_CONVERTER_LOGGED: AtomicBool = AtomicBool::new(false);
    let format = match format {
        CaptureFormat::Hdr10 { sdr_white_nits } if !av1_10bit_available() => {
            if !NO_ENCODER_LOGGED.swap(true, Ordering::SeqCst) {
                log::write("HDR needs a hardware AV1 encoder; recording SDR");
            }
            sdr_format_for(sdr_white_nits)
        }
        CaptureFormat::Hdr10 { sdr_white_nits } if hdr_rejected() => {
            if !REJECTED_LOGGED.swap(true, Ordering::SeqCst) {
                log::write("hdr: recording SDR (HDR encoder failed)");
            }
            sdr_format_for(sdr_white_nits)
        }
        f => f,
    };
    if format == CaptureFormat::Sdr {
        return format;
    }
    match hdr::available() {
        Ok(()) => format,
        Err(e) => {
            if !NO_CONVERTER_LOGGED.swap(true, Ordering::SeqCst) {
                log::write(&format!(
                    "hdr: the converter is unavailable ({e}); recording SDR"
                ));
            }
            CaptureFormat::Sdr
        }
    }
}

/// The 10-bit self-test's temp file, unique per call.
pub fn hdr10_self_test_path() -> std::path::PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("dejavu_hdr10test_{}_{n}.mp4", std::process::id()))
}

/// The 10-bit self-test, once per session before the first `Hdr10` writer (the caller
/// claims it with `claim_hdr10_self_test`): `AV1_SELF_TEST_FRAMES` P010 PQ frames, drawn
/// by the converter from an FP16 gray, through the `Hdr10` sink at the engine's size, fps
/// and quality into a temp file, which is finalized, decoded back and deleted. Its own
/// MTA thread under `panic::contained`.
///
/// One attempt only: HDR cannot drop its colour tags, so there is no untagged retry. An
/// explicit failure poisons HDR for the session (`HdrGate` only; never `Av1Gate`, the
/// AV1 self-test or the colour tags). No answer within `timeout` is inconclusive: HDR
/// stays allowed and the first-verified-segment rule decides. A late explicit failure
/// poisons HDR and calls `on_late_reject` once; a late pass changes nothing.
pub fn self_test_hdr10(
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
    timeout: Duration,
    on_late_reject: impl FnOnce() + Send + 'static,
) -> SelfTestAnswer {
    // P010 needs an even size of at least 2x2; a degenerate target (a collapsed window)
    // says nothing about the encoder, so it never reaches `HdrGate`.
    if width < 2 || height < 2 {
        log::write(&format!(
            "HDR self-test skipped: {width}x{height} is too small; the runtime check decides"
        ));
        return SelfTestAnswer::NoAnswer;
    }
    let clock = Instant::now();
    let path = hdr10_self_test_path();
    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let abandoned = Arc::new(Mutex::new(false));
    let gave_up = Arc::clone(&abandoned);
    spawn_mta("DejaVu HDR10 self-test", move || {
        let stall = HDR10_SELF_TEST_STALL_MS.load(Ordering::SeqCst);
        if stall > 0 {
            std::thread::sleep(Duration::from_millis(u64::from(stall)));
        }
        let result = write_hdr10_self_test(&path, width, height, fps, quality).and_then(|()| {
            match mf::probe_video(&path, AV1_SELF_TEST_FRAMES) {
                Ok(p) if p.frames > 0 => Ok(()),
                Ok(_) => Err("the test file decoded to no frames".into()),
                Err(e) => Err(e),
            }
        });
        let _ = std::fs::remove_file(&path);
        let late = lock(&gave_up);
        if !*late {
            let _ = tx.send(result);
            return;
        }
        drop(late);
        let ms = clock.elapsed().as_millis();
        match result {
            Err(e) => {
                if lock(&HDR).reject() {
                    log::write(&format!(
                        "HDR self-test failed late, after {ms} ms: {e}; recording SDR this session"
                    ));
                    on_late_reject();
                }
            }
            Ok(()) => log::write(&format!(
                "HDR self-test answered late, after {ms} ms: passed; the runtime check decides"
            )),
        }
    });
    let got = match rx.recv_timeout(timeout) {
        Ok(r) => Ok(r),
        Err(e) => {
            // An answer sent just before the timeout still counts.
            let mut gone = lock(&abandoned);
            match rx.try_recv() {
                Ok(r) => Ok(r),
                Err(_) => {
                    *gone = true;
                    Err(e)
                }
            }
        }
    };
    match got {
        Ok(Ok(())) => {
            log::write(&format!(
                "HDR self-test passed in {} ms ({width}x{height}, {fps} fps)",
                clock.elapsed().as_millis()
            ));
            SelfTestAnswer::Passed
        }
        Ok(Err(why)) => {
            lock(&HDR).reject();
            log::write(&format!(
                "HDR self-test failed: {why}; recording SDR this session"
            ));
            SelfTestAnswer::Failed
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            log::write(&format!(
                "HDR self-test inconclusive: no answer within {} ms; HDR stays allowed and the runtime check decides",
                timeout.as_millis()
            ));
            SelfTestAnswer::NoAnswer
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            log::write(
                "HDR self-test inconclusive: the test panicked; HDR stays allowed and the runtime check decides",
            );
            SelfTestAnswer::Panicked
        }
    }
}

/// The 10-bit self-test's encode: an `Hdr10` sink with no capture source behind it.
fn write_hdr10_self_test(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
) -> Result<(), String> {
    let forced = HDR10_SELF_TEST_FAIL.load(Ordering::SeqCst);
    write_hdr10_frames(
        path,
        width,
        height,
        fps,
        quality,
        AV1_SELF_TEST_FRAMES,
        &|i| forced && i >= 3,
    )
}

/// `frames` frames of 203-nit gray (scRGB 2.5375) through the converter and an `Hdr10`
/// sink into `path` (fragmented, like a `vid_` segment), finalized. `fail_at(i)` true
/// fails frame `i` with the header error (test hooks).
pub(crate) fn write_hdr10_frames(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
    frames: u32,
    fail_at: &dyn Fn(u32) -> bool,
) -> Result<(), String> {
    let gpu = GpuDevice::create()?;
    let input = SinkInput::Fp16ToP010 {
        sdr_white_nits: 80.0,
    };
    let mut sink = Sink::new_with(&gpu, width, height, fps, quality, Codec::Av1, input)?;
    let tex = hdr::solid_fp16(&gpu, width, height, 203.0 / 80.0)?;
    sink.create_writer(path)?;
    let tick = frame_ticks(fps);
    let mut now = 0i64;
    for i in 0..frames {
        if fail_at(i) {
            return Err(hr_text(HRESULT(MF_E_SINK_HEADERS_NOT_FOUND).into()));
        }
        let mut waits = 0;
        loop {
            let before = sink.frames_in_segment();
            sink.write_frame(&tex, now)
                .map_err(|(stage, e)| format!("{stage}: {}", hr_text(e)))?;
            now += tick;
            if sink.frames_in_segment() > before {
                break;
            }
            waits += 1;
            if waits == 200 {
                return Err("the encoder never released a sample".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let w = sink.take_writer().ok_or("no writer")?;
    Sink::try_finalize(w).map_err(hr_text)
}

/// Holds the self-test for this long before its first attempt (test-hooks only: tests
/// set it to force the no-answer path on a PC whose AV1 works). 0 is off.
static SELF_TEST_STALL_MS: AtomicU32 = AtomicU32::new(0);

/// Makes the next self-tests wait `stall` before they start (`None` turns it off). Only
/// tests call it; shipped code never does.
#[doc(hidden)]
pub fn stall_av1_self_test(stall: Option<Duration>) {
    let ms = stall.map_or(0, |d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX));
    SELF_TEST_STALL_MS.store(ms, Ordering::SeqCst);
}

/// The self-test's temp file: unique per call, so an abandoned test still running can
/// never share a file with a later one in the same process.
pub fn av1_self_test_path() -> std::path::PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("dejavu_av1test_{}_{n}.mp4", std::process::id()))
}

/// The startup AV1 self-test (#9, #10): `AV1_SELF_TEST_FRAMES` frames at the capture
/// size, fps and quality through a real device, sample pool and fragmented-MP4 sink
/// writer into a temp file, which is finalized, decoded back and deleted. It runs on its
/// own MTA thread under `panic::contained`.
///
/// Only an explicit failure (an error HRESULT, a clip that does not decode) rules AV1
/// out for the session. No answer within `timeout` is inconclusive: AV1 stays on and the
/// runtime gate decides (a deliberate difference from 1.5, for a PC whose GPU is busy
/// with a game at startup). A colour-tagged attempt that fails is retried untagged with
/// a `timeout` of its own, so this blocks for at most twice `timeout`
/// (`AV1_SELF_TEST_WORST_CASE` with the real timeout). An abandoned test logs its late
/// answer and deletes its file. A late untagged failure is still evidence: it rules AV1
/// out and calls `on_late_reject` (once, on the test's thread), so the owner rebuilds
/// the AV1 engine it started meanwhile. A late tagged failure drops the colour tags, as
/// the capture path would, and a late pass changes nothing. A stall that never answers is
/// covered by `rotate` (`Av1Gate::on_writer_hang`). The thread of a test that never
/// returns cannot be stopped and is never joined, as with an abandoned engine op.
pub fn self_test_av1(
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
    timeout: Duration,
    on_late_reject: impl FnOnce() + Send + 'static,
) -> SelfTestAnswer {
    let clock = Instant::now();
    let path = av1_self_test_path();
    let (tx, rx) = mpsc::channel::<(Result<(), String>, bool)>();
    // Set by the waiting side when it stops waiting; read under the same lock before
    // every answer, so a late answer never changes the verdict or the colour tags.
    let abandoned = Arc::new(Mutex::new(false));
    let gave_up = Arc::clone(&abandoned);
    spawn_mta("DejaVu AV1 self-test", move || {
        let stall = SELF_TEST_STALL_MS.load(Ordering::SeqCst);
        if stall > 0 {
            std::thread::sleep(Duration::from_millis(u64::from(stall)));
        }
        let attempt =
            || {
                let mut tagged = false;
                let result = write_self_test(&path, width, height, fps, quality, &mut tagged)
                    .and_then(|()| match mf::probe_video(&path, AV1_SELF_TEST_FRAMES) {
                        Ok(p) if p.frames > 0 => Ok(()),
                        Ok(_) => Err("the test file decoded to no frames".into()),
                        Err(e) => Err(e),
                    });
                let _ = std::fs::remove_file(&path);
                (result, tagged)
            };
        let mut on_late_reject = Some(on_late_reject);
        let mut answer = |result: (Result<(), String>, bool)| -> bool {
            // Sent under the lock: the waiting side drains the channel once under it and
            // sets the flag only when that finds nothing, so an answer is either taken or
            // handled here as late.
            let late = lock(&gave_up);
            if *late {
                drop(late);
                let ms = clock.elapsed().as_millis();
                match &result {
                    (Err(e), false) => {
                        if reject_av1() {
                            log::write(&format!(
                                "AV1 self-test failed late, after {ms} ms: {e}; H264 for the rest of this session"
                            ));
                            if let Some(f) = on_late_reject.take() {
                                f();
                            }
                        }
                    }
                    (Err(e), true) => {
                        // As the capture path does: the next writer goes untagged.
                        sink::colour_tags_refused();
                        log::write(&format!(
                            "AV1 self-test failed late with colour tags, after {ms} ms ({e}); retrying without them is left to the runtime check"
                        ));
                    }
                    (Ok(()), _) => log::write(&format!(
                        "AV1 self-test answered late, after {ms} ms: passed; the runtime check decides"
                    )),
                }
                return false;
            }
            let sent = tx.send(result).is_ok();
            drop(late);
            sent
        };
        let first = attempt();
        let retry = matches!(first, (Err(_), true));
        if !answer(first) || !retry {
            return;
        }
        // The capture path's rule: a tagged writer that dies may have died of the tags,
        // so drop them and try AV1 once more untagged, with a timeout of its own.
        if *lock(&gave_up) {
            return;
        }
        sink::colour_tags_refused();
        let _ = answer(attempt());
    });
    let wait = |rx: &mpsc::Receiver<(Result<(), String>, bool)>| match rx.recv_timeout(timeout) {
        Ok(r) => Ok(r),
        Err(e) => {
            let mut gone = lock(&abandoned);
            // An answer sent just before the timeout still counts, and then the test is
            // not abandoned: a tagged failure taken here still gets its untagged retry,
            // with the tags dropped, instead of reading as a panic.
            match rx.try_recv() {
                Ok(r) => Ok(r),
                Err(_) => {
                    *gone = true;
                    Err(e)
                }
            }
        }
    };
    let mut got = wait(&rx);
    if let Ok((Err(e), true)) = &got {
        log::write(&format!(
            "AV1 self-test failed with colour tags ({e}); retrying without them"
        ));
        got = wait(&rx);
    }
    let answer = match got {
        Ok((Ok(()), _)) => SelfTestAnswer::Passed,
        Ok((Err(why), _)) => {
            reject_av1();
            log::write(&format!(
                "AV1 self-test failed: {why}; H264 for the rest of this session"
            ));
            SelfTestAnswer::Failed
        }
        Err(mpsc::RecvTimeoutError::Timeout) => SelfTestAnswer::NoAnswer,
        Err(mpsc::RecvTimeoutError::Disconnected) => SelfTestAnswer::Panicked,
    };
    match answer {
        SelfTestAnswer::Passed => log::write(&format!(
            "AV1 self-test passed in {} ms ({width}x{height}, {fps} fps)",
            clock.elapsed().as_millis()
        )),
        SelfTestAnswer::NoAnswer => log::write(&format!(
            "AV1 self-test inconclusive: no answer within {} ms; AV1 stays on and the runtime check decides",
            timeout.as_millis()
        )),
        SelfTestAnswer::Panicked => log::write(
            "AV1 self-test inconclusive: the test panicked; AV1 stays on and the runtime check decides",
        ),
        SelfTestAnswer::Failed => {}
    }
    answer
}

/// The self-test's encode: an AV1 sink with no capture source behind it.
fn write_self_test(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
    tagged: &mut bool,
) -> Result<(), String> {
    let gpu = GpuDevice::create()?;
    let mut sink = Sink::new(&gpu, width, height, fps, quality, Codec::Av1)?;
    // The texture's content does not matter; its format and size do.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(hr_text)?;
    let tex = tex.ok_or("no test texture")?;
    // A writer that came back as H.264 (the sink's own AV1 fallback) is a failed test.
    sink.create_writer(path)?;
    *tagged = sink.colour_tagged();
    if sink.codec() != Codec::Av1 {
        return Err("the AV1 encoder rejected the stream".into());
    }
    let tick = frame_ticks(fps);
    let mut now = 0i64;
    for i in 0..AV1_SELF_TEST_FRAMES {
        let forced = match forced_av1_failure() {
            Some(Av1Fail::SelfTest) => true,
            Some(Av1Fail::SelfTestTagged) => *tagged,
            _ => false,
        };
        if i >= 3 && forced {
            return Err(hr_text(HRESULT(MF_E_SINK_HEADERS_NOT_FOUND).into()));
        }
        // The pool refills as the encoder releases samples; this rarely waits at all.
        let mut waits = 0;
        loop {
            let before = sink.frames_in_segment();
            sink.write_frame(&tex, now)
                .map_err(|(stage, e)| format!("{stage}: {}", hr_text(e)))?;
            now += tick;
            if sink.frames_in_segment() > before {
                break;
            }
            waits += 1;
            if waits == 200 {
                return Err("the encoder never released a sample".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let w = sink.take_writer().ok_or("no writer")?;
    Sink::try_finalize(w).map_err(hr_text)
}
