//! The GPU sink writer: ARGB32 input on a bounded sample pool, fragmented MP4 output,
//! constant-quality rate control when the encoder takes it (read back, not assumed),
//! BT.709 colour tags when the encoder takes them, and the AV1 → H.264 fallback.
//! 8-bit AV1 on an NVIDIA GPU is encoded through the NVENC SDK instead (`crate::nvenc`)
//! and written by the same sink writer in pass-through, so the segment format is the
//! same; anything NVENC cannot take stays on the Media Foundation encoder.
//! Port of `CaptureEngine.cs` ctor steps 9a-b, `CreateWriter`, `CreateWriterFor`,
//! `CreateVideoType`, `TrySetQualityMode` and `WriteFrame`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use dejavu_core::av1_obu::strip_for_mp4;
use dejavu_core::capture_math::{
    Codec, KeyClock, Pacer, RateControl, SegmentClock, bitrate_for, fit_encoder, frame_ticks,
    gop_frames, held_duration, pack_rate, pack_size, rate_control_from, rate_control_line,
};
use dejavu_core::log;
use windows::Win32::Foundation::{E_FAIL, E_POINTER};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HSTRING, Interface, Result};

use super::device::GpuDevice;
use super::hdr::{ConvertOut, Converter};
use crate::mf::{hr_text, sink_writer_attrs};
use crate::nvenc::{Av1Encoder, Av1Settings};

/// What the sink takes in and how it gets into the encoder's pool texture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SinkInput {
    /// The stage 1 path: a B8G8R8A8 capture texture copied into an ARGB32 pool texture.
    Argb,
    /// An FP16 capture drawn as 8-bit sRGB into an ARGB32 pool texture (an HDR display
    /// recorded as SDR).
    Fp16ToArgb { sdr_white_nits: f32 },
    /// An FP16 capture drawn as P010 BT.2020 PQ into a P010 pool texture, encoded as AV1
    /// Main 10 with HDR10 tags.
    Fp16ToP010 { sdr_white_nits: f32 },
}

impl SinkInput {
    pub fn hdr10(&self) -> bool {
        matches!(self, SinkInput::Fp16ToP010 { .. })
    }

    fn convert(&self) -> Option<ConvertOut> {
        match *self {
            SinkInput::Argb => None,
            SinkInput::Fp16ToArgb { sdr_white_nits } => Some(ConvertOut::Bgra8 { sdr_white_nits }),
            SinkInput::Fp16ToP010 { sdr_white_nits } => Some(ConvertOut::P010Pq { sdr_white_nits }),
        }
    }
}

/// `MF_MT_VIDEO_PROFILE` for AV1 Main (4:2:0, 10-bit): the bindings lack the
/// `eAVEncAV1VProfile` enum. Without it the encoder also takes 8-bit input.
pub const AV1_PROFILE_MAIN_10: u32 = 2;

/// Set once an encoder refused the BT.709 colour tags: later writers in this process
/// go without them, so a tag refusal never costs a writer or AV1.
static COLOUR_TAGS_OFF: AtomicBool = AtomicBool::new(false);

/// Set once NVENC could not open an AV1 session: the reason is logged once per process.
static NVENC_REFUSAL_LOGGED: AtomicBool = AtomicBool::new(false);

/// `DEJAVU_TEST_NO_NVENC=1` (test-hooks builds only: debug, or `--features test-hooks`)
/// keeps 8-bit AV1 on the Media Foundation encoder, as on a PC without NVENC. Read once
/// per process.
pub fn simulate_no_nvenc() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = cfg!(any(debug_assertions, feature = "test-hooks"))
            && std::env::var_os("DEJAVU_TEST_NO_NVENC").is_some_and(|v| v == "1");
        if on {
            log::write("test hook: no NVENC, AV1 on the Media Foundation encoder");
        }
        on
    })
}

/// An NVENC AV1 session for an 8-bit sink of this size, or `None` (the reason logged
/// once per process) when NVENC is missing, refuses, or the frame needs scaling: NVENC
/// takes the capture as is, cropped at most to an even size, the size `fit_encoder`
/// gives too. A converter draws whole frames, so it needs the exact size.
fn open_nvenc(
    gpu: &GpuDevice,
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
    codec: Codec,
    input: SinkInput,
) -> Option<Av1Encoder> {
    if codec != Codec::Av1
        || input.hdr10()
        || simulate_no_nvenc()
        || crate::mf::simulate_no_hw_av1()
    {
        return None;
    }
    let (ew, eh) = fit_encoder(width, height, Codec::Av1);
    let fits = match input {
        SinkInput::Argb => (ew, eh) == (width & !1, height & !1),
        _ => (ew, eh) == (width, height),
    };
    if !fits {
        return None;
    }
    let settings = Av1Settings {
        width: ew,
        height: eh,
        fps,
        bitrate: bitrate_for(quality),
    };
    match Av1Encoder::open(&gpu.device, settings) {
        Ok(e) => Some(e),
        Err(e) => {
            if !NVENC_REFUSAL_LOGGED.swap(true, Ordering::SeqCst) {
                log::write(&format!("NVENC AV1 not used: {e}"));
            }
            None
        }
    }
}

/// Test hook: the step at which a tagged writer attempt fails (0 is none).
static FAIL_TAGGED_AT: AtomicU8 = AtomicU8::new(0);

/// A step of a writer attempt that the test hook can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    AddStream = 1,
    SetInputMediaType = 2,
    BeginWriting = 3,
}

/// Fails every tagged writer attempt at `step` (`None` turns the hook off). For
/// `SetInputMediaType` both the call with encoding parameters and its retry fail.
/// Inert unless a test calls it; `tests/encode.rs` does.
#[doc(hidden)]
pub fn fail_tagged_at(step: Option<Step>) {
    FAIL_TAGGED_AT.store(step.map_or(0, |s| s as u8), Ordering::SeqCst);
}

/// Turns the colour tags back on for this process. Only tests call it.
#[doc(hidden)]
pub fn reset_colour_tags() {
    COLOUR_TAGS_OFF.store(false, Ordering::SeqCst);
}

/// True until an encoder refused the colour tags in this process.
pub fn colour_tags_on() -> bool {
    !COLOUR_TAGS_OFF.load(Ordering::SeqCst)
}

/// Turns the colour tags off for the rest of the process; logs the first time.
pub(crate) fn colour_tags_refused() {
    if !COLOUR_TAGS_OFF.swap(true, Ordering::SeqCst) {
        log::write("encoder refused colour tags");
    }
}

/// The test hook's failure for a tagged attempt at `step`.
fn injected(tags: bool, step: Step) -> Result<()> {
    if tags && FAIL_TAGGED_AT.load(Ordering::SeqCst) == step as u8 {
        return Err(E_FAIL.into());
    }
    Ok(())
}

/// Most samples in flight between the sink and the encoder. It also bounds how early a
/// forced key can land: the encoder applies it to the next frame it takes in, and while
/// it lags, the frames already queued come first.
pub const POOL_MAX: u32 = 6;

pub struct Sink {
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    allocator: IMFVideoSampleAllocatorEx,
    input_type: IMFMediaType,
    width: u32,
    height: u32,
    fps: u32,
    quality: u32,
    codec: Codec,
    writer: Option<IMFSinkWriter>,
    /// The file the current writer writes.
    path: Option<PathBuf>,
    stream: u32,
    pacer: Pacer,
    clock: SegmentClock,
    frames: u32,
    /// What the current writer's encoder reported after `BeginWriting`.
    rate_control: RateControl,
    /// The rate control line is logged on the sink's first writer only.
    rate_logged: bool,
    /// The current writer's output type carries the BT.709 colour tags.
    tagged: bool,
    /// The current writer's encoder, for forced keyframes; `None` when it has none
    /// or refused one.
    codec_api: Option<ICodecAPI>,
    keys: KeyClock,
    /// False only in the key-interval cost measurement, which needs the encoder default.
    key_control: bool,
    /// Each refusal is logged once per sink.
    gop_refusal_logged: bool,
    force_refusal_logged: bool,
    /// The newest frame, held until the next one arrives so its duration is the real
    /// gap. Hardware encoders (NVENC among them) rebuild output timestamps from the
    /// previous sample's duration: a fixed one-frame duration on a frame followed by a
    /// long static gap collapses that gap, and the video track ends up shorter than the
    /// audio.
    held: Option<Held>,
    /// NVENC: a frame was encoded but its packet never reached the writer, so the next
    /// frame must be a key (the encoder's references include the lost frame).
    need_key: bool,
    /// What comes in; `Argb` is the stage 1 path.
    input: SinkInput,
    /// Draws FP16 captures into the pool texture instead of `CopyResource`; `None` on the
    /// stage 1 path.
    converter: Option<Converter>,
    /// The pool texture the newest frame was drawn into, for a screenshot. Kept across
    /// segments: a static screen sends no new frame after a rotation. A pool texture
    /// only ever holds a whole recorded frame, so a recycled one is a newer frame.
    /// On NVENC it is the session's input texture, which holds the newest frame.
    last: Option<ID3D11Texture2D>,
    /// The NVENC session while this sink records AV1 through it; `None` on the Media
    /// Foundation encoder (H.264, HDR10, no NVIDIA AV1, or NVENC dropped after a
    /// writer it could not open).
    nvenc: Option<Av1Encoder>,
}

/// A copied frame waiting for its duration.
struct Held {
    sample: IMFSample,
    time: i64,
    key: bool,
}

fn subtype(c: Codec) -> GUID {
    match c {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

impl Sink {
    /// The input type and sample pool at the exact capture size. No writer yet.
    pub fn new(
        gpu: &GpuDevice,
        width: u32,
        height: u32,
        fps: u32,
        quality: u32,
        codec: Codec,
    ) -> std::result::Result<Sink, String> {
        Self::new_with(gpu, width, height, fps, quality, codec, SinkInput::Argb)
    }

    /// `new` for any input. `Fp16ToP010` always encodes AV1 Main 10 (`codec` is ignored)
    /// at the capture size rounded down to even; the converter inputs are FP16.
    pub fn new_with(
        gpu: &GpuDevice,
        width: u32,
        height: u32,
        fps: u32,
        quality: u32,
        codec: Codec,
        input: SinkInput,
    ) -> std::result::Result<Sink, String> {
        if input.hdr10() && (width < 2 || height < 2) {
            return Err(format!("{width}x{height} is too small for a P010 sink"));
        }
        let (width, height, codec) = if input.hdr10() {
            (width & !1, height & !1, Codec::Av1)
        } else {
            (width, height, codec)
        };
        let converter = match input.convert() {
            Some(out) => Some(Converter::new(gpu, width, height, out)?),
            None => None,
        };
        // After the AV1 verdict: a session the startup self-test ruled AV1 out for
        // never opens one.
        let nvenc = if super::av1_rejected() {
            None
        } else {
            open_nvenc(gpu, width, height, fps, quality, codec, input)
        };
        let render_target = windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET.0 as u32;
        let run = || -> Result<Sink> {
            let input_type = if input.hdr10() {
                video_type(&MFVideoFormat_P010, width, height, fps, |t| unsafe {
                    t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 2)?;
                    set_hdr10_tags(t)
                })?
            } else {
                // ARGB32, deliberately: MF maps it to B8G8R8A8, the exact format of WGC
                // frame textures. RGB32 would map to B8G8R8X8, and CopyResource silently
                // no-ops on a format mismatch, encoding untouched (black) pool textures.
                video_type(&MFVideoFormat_ARGB32, width, height, fps, |t| unsafe {
                    t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)
                })?
            };

            // GPU-backed sample pool with hard backpressure: initial 2, max 6 in
            // flight. A slow encoder empties the pool and frames drop; memory stays flat.
            let allocator: IMFVideoSampleAllocatorEx = unsafe {
                let mut raw = std::ptr::null_mut();
                MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                IMFVideoSampleAllocatorEx::from_raw(raw)
            };
            // The converter draws into the pool textures, so they must be render
            // targets; the stage 1 path keeps the allocator's defaults untouched.
            let pool_attrs = match converter {
                Some(_) => unsafe {
                    let mut a = None;
                    MFCreateAttributes(&mut a, 1)?;
                    let a: IMFAttributes =
                        a.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
                    a.SetUINT32(&MF_SA_D3D11_BINDFLAGS, render_target)?;
                    Some(a)
                },
                None => None,
            };
            unsafe {
                allocator.SetDirectXManager(&gpu.manager)?;
                allocator.InitializeSampleAllocatorEx(
                    2,
                    POOL_MAX,
                    pool_attrs.as_ref(),
                    &input_type,
                )?;
            }
            Ok(Sink {
                context: gpu.context.clone(),
                manager: gpu.manager.clone(),
                allocator,
                input_type,
                width,
                height,
                fps,
                quality,
                codec,
                writer: None,
                path: None,
                stream: 0,
                pacer: Pacer::new(frame_ticks(fps)),
                clock: SegmentClock::default(),
                frames: 0,
                rate_control: RateControl::Unknown,
                rate_logged: false,
                tagged: false,
                codec_api: None,
                keys: KeyClock::new(frame_ticks(fps)),
                key_control: true,
                gop_refusal_logged: false,
                force_refusal_logged: false,
                held: None,
                input,
                converter: None,
                last: None,
                nvenc: None,
                need_key: false,
            })
        };
        let mut sink = run().map_err(hr_text)?;
        sink.nvenc = nvenc;
        if let Some(c) = converter {
            // A pool texture the converter cannot draw into would encode black frames
            // that look healthy (the CopyResource hazard again): refuse it here.
            let pool = sink.pool_texture_desc().map_err(hr_text)?;
            let want = c.out().format();
            if pool.Format != want || pool.BindFlags & render_target == 0 {
                return Err(format!(
                    "the encoder's sample pool is format {} (bind 0x{:x}), the converter writes {}",
                    pool.Format.0, pool.BindFlags, want.0
                ));
            }
            sink.converter = Some(c);
        }
        Ok(sink)
    }

    /// The description of one pool texture (allocated and handed straight back).
    fn pool_texture_desc(
        &self,
    ) -> Result<windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC> {
        unsafe {
            let sample = self.allocator.AllocateSample()?;
            let buffer = sample.GetBufferByIndex(0)?;
            let dxgi: IMFDXGIBuffer = buffer.cast()?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let t = ID3D11Texture2D::from_raw(raw);
            let mut d = Default::default();
            t.GetDesc(&mut d);
            Ok(d)
        }
    }

    /// What this sink takes in.
    pub fn input(&self) -> SinkInput {
        self.input
    }

    /// True when frames go through the FP16 converter.
    pub fn has_converter(&self) -> bool {
        self.converter.is_some()
    }

    /// The encoder input subtype: `MFVideoFormat_ARGB32`, or `MFVideoFormat_P010` for
    /// HDR10.
    pub fn input_subtype(&self) -> GUID {
        unsafe { self.input_type.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default()
    }

    /// Opens a writer on `path` and makes it current. On failure the current writer,
    /// if any, is untouched. An AV1 writer that fails falls back to H.264, sticky for
    /// this sink and the process, so every later segment matches.
    pub fn create_writer(&mut self, path: &Path) -> std::result::Result<(), String> {
        if self.input.hdr10() {
            // HDR10 cannot drop its colour tags and has no H.264 to fall back to: a
            // refusal is the caller's to route to the HDR gate.
            let writer = self
                .create_writer_for(path, Codec::Av1, true)
                .map_err(hr_text)?;
            self.tagged = true;
            self.codec_api = codec_api(&writer, self.stream);
            self.writer = Some(writer);
            self.path = Some(path.to_path_buf());
            if !self.rate_logged {
                self.rate_logged = true;
                let line = rate_control_line(
                    self.codec,
                    self.rate_control,
                    bitrate_for(self.quality),
                    self.quality,
                );
                log::write(&format!("{line} (AV1 Main 10, HDR10)"));
            }
            return Ok(());
        }
        // The startup self-test can rule AV1 out between this sink's creation and its
        // first writer.
        if self.codec == Codec::Av1 && super::av1_rejected() {
            self.codec = Codec::H264;
        }
        if self.codec != Codec::Av1 {
            self.nvenc = None;
        }
        if self.nvenc.is_some() {
            // No fallback here, and nothing changes on failure: a rotation whose new
            // writer fails puts the old pass-through writer back (`restore_writer`), and
            // it must still get packets. Dropping to the MFT would also bring back its
            // unreadable small AV1. A writer that never works fails the AV1 self-test,
            // which moves the session to H.264.
            let writer = self
                .create_writer_tagged(path, Codec::Av1)
                .map_err(hr_text)?;
            self.writer_made(writer, path);
            return Ok(());
        }
        let writer = match self.create_writer_tagged(path, self.codec) {
            Ok(w) => w,
            Err(_) if self.codec == Codec::Av1 => {
                // AV1 MFTs carry their own type limits (frame-size minimums among them).
                log::write("AV1 encoder rejected the stream; falling back to H264");
                super::reject_av1();
                self.codec = Codec::H264;
                self.create_writer_tagged(path, Codec::H264)
                    .map_err(hr_text)?
            }
            Err(e) => return Err(hr_text(e)),
        };
        self.writer_made(writer, path);
        Ok(())
    }

    /// Makes `writer` current and logs the rate control on the sink's first writer.
    fn writer_made(&mut self, writer: IMFSinkWriter, path: &Path) {
        self.codec_api = codec_api(&writer, self.stream);
        self.writer = Some(writer);
        self.path = Some(path.to_path_buf());
        if !self.rate_logged {
            self.rate_logged = true;
            let line = rate_control_line(
                self.codec,
                self.rate_control,
                bitrate_for(self.quality),
                self.quality,
            );
            if self.nvenc.is_some() {
                log::write(&format!("{line} (NVENC)"));
            } else {
                log::write(&line);
            }
        }
    }

    /// `create_writer_for` with the colour tags, then once more without them when that
    /// fails for any reason: a refused tag must never pass for a refused codec.
    fn create_writer_tagged(&mut self, path: &Path, codec: Codec) -> Result<IMFSinkWriter> {
        if colour_tags_on() {
            if let Ok(w) = self.create_writer_for(path, codec, true) {
                self.tagged = true;
                return Ok(w);
            }
            let w = self.create_writer_for(path, codec, false)?;
            colour_tags_refused();
            self.tagged = false;
            return Ok(w);
        }
        let w = self.create_writer_for(path, codec, false)?;
        self.tagged = false;
        Ok(w)
    }

    fn create_writer_for(
        &mut self,
        path: &Path,
        codec: Codec,
        tags: bool,
    ) -> Result<IMFSinkWriter> {
        if codec == Codec::Av1
            && let Some(enc) = &self.nvenc
        {
            return self.create_passthrough_writer(path, enc.settings(), tags);
        }
        let attrs = sink_writer_attrs(true, Some(&self.manager), true);
        let writer = unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)? };
        // Encode size is not capture size: encoders reject odd dimensions and have
        // ceilings. Input stays at the exact capture size because CopyResource needs
        // identical textures; the sink writer inserts a video processor to scale.
        let (ew, eh) = fit_encoder(self.width, self.height, codec);
        let quality = self.quality;
        // Encoders want a bitrate even in quality mode, and if quality mode is refused
        // this becomes the actual rate.
        let hdr10 = self.input.hdr10();
        let (ew, eh) = if hdr10 { (ew & !1, eh & !1) } else { (ew, eh) };
        let output = video_type(&subtype(codec), ew, eh, self.fps, |t| unsafe {
            t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_for(quality))?;
            if hdr10 {
                t.SetUINT32(&MF_MT_VIDEO_PROFILE, AV1_PROFILE_MAIN_10)?;
                set_hdr10_tags(t)?;
            } else if tags {
                try_set_colour_tags(t)?;
            }
            Ok(())
        })?;
        injected(tags, Step::AddStream)?;
        let stream = unsafe { writer.AddStream(&output)? };
        // Encoder settings on the input type: NVENC reads its GOP only when the encoder
        // is created here; set through `ICodecAPI` afterwards it is accepted and ignored.
        let gop = gop_frames(self.fps);
        let params = encoder_params(self.key_control.then_some(gop))?;
        // An encoder that refuses a parameter fails the call; it still gets the GOP
        // through `ICodecAPI` below.
        if injected(tags, Step::SetInputMediaType)
            .and_then(|()| unsafe { writer.SetInputMediaType(stream, &self.input_type, &params) })
            .is_err()
        {
            injected(tags, Step::SetInputMediaType)?;
            unsafe { writer.SetInputMediaType(stream, &self.input_type, None)? };
        }
        // Whether the encoder took it is read back after `BeginWriting`.
        let _ = try_set_quality_mode(&writer, stream, quality);
        if self.key_control && !try_set_gop(&writer, stream, gop) && !self.gop_refusal_logged {
            self.gop_refusal_logged = true;
            log::write(&format!(
                "encoder refused GOP size {gop}; keyframes at the encoder's default"
            ));
        }
        injected(tags, Step::BeginWriting)?;
        unsafe { writer.BeginWriting()? };
        // What the encoder runs, not what it accepted: an encoder can take the quality
        // switch and still encode CBR.
        self.rate_control = rate_control_from(read_rate_control(&writer, stream));
        self.stream = stream;
        Ok(writer)
    }

    /// A writer that takes NVENC's AV1 as is: the output type is the input type, with
    /// the session's sequence header, as the save's concat writes AV1. The test hook
    /// fails its steps as it fails the encoder's.
    fn create_passthrough_writer(
        &mut self,
        path: &Path,
        s: Av1Settings,
        tags: bool,
    ) -> Result<IMFSinkWriter> {
        let header = self
            .nvenc
            .as_ref()
            .map(|e| e.sequence_header().to_vec())
            .unwrap_or_default();
        let attrs = sink_writer_attrs(true, None, false);
        let writer = unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)? };
        let t = video_type(&MFVideoFormat_AV1, s.width, s.height, s.fps, |t| unsafe {
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            t.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate)?;
            t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &header)?;
            if tags {
                try_set_colour_tags(t)?;
            }
            Ok(())
        })?;
        injected(tags, Step::AddStream)?;
        let stream = unsafe { writer.AddStream(&t)? };
        injected(tags, Step::SetInputMediaType)?;
        unsafe { writer.SetInputMediaType(stream, &t, None)? };
        injected(tags, Step::BeginWriting)?;
        unsafe { writer.BeginWriting()? };
        self.rate_control = RateControl::Cbr;
        self.stream = stream;
        Ok(writer)
    }

    /// Writes one capture texture (B8G8R8A8, capture size, this sink's device) at the
    /// 100 ns tick `now`. The caller holds its lock and drops it before acting on an
    /// `Err(stage, error)`.
    pub fn write_frame(
        &mut self,
        src: &ID3D11Texture2D,
        now: i64,
    ) -> std::result::Result<(), (&'static str, windows::core::Error)> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        if !self.pacer.accept(now) {
            return Ok(());
        }
        let time = self.clock.rebase(now);
        if self.nvenc.is_some() {
            let writer = writer.clone();
            return self.write_nvenc_frame(&writer, src, time);
        }

        // Backpressure: any allocation failure (an exhausted pool means the encoder is
        // behind) drops the frame.
        let Ok(sample) = (unsafe { self.allocator.AllocateSample() }) else {
            return Ok(());
        };
        let at = |stage: &'static str| move |e: windows::core::Error| (stage, e);
        let dest = unsafe {
            let buffer = sample.GetBufferByIndex(0).map_err(at("sample-buffer"))?;
            let dxgi: IMFDXGIBuffer = buffer.cast().map_err(at("sample-buffer"))?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
                .map_err(at("buffer-resource"))?;
            let dest = ID3D11Texture2D::from_raw(raw);
            match &mut self.converter {
                None => self.context.CopyResource(&dest, src),
                Some(c) => c
                    .run(src, &dest)
                    .map_err(|e| windows::core::Error::new(E_FAIL, e))
                    .map_err(at("convert"))?,
            }
            // DXGI-backed buffers report zero length until told otherwise, and the
            // writer rejects zero-length samples. P010 is 12 bits per pixel in 16-bit
            // words: 3 bytes per pixel.
            let bytes = if self.input.hdr10() { 3 } else { 4 };
            buffer
                .SetCurrentLength(self.width * self.height * bytes)
                .map_err(at("copy"))?;
            sample.SetSampleTime(time).map_err(at("timestamps"))?;
            dest
        };
        // The GOP bounds the key gap at full frame rate; this bounds it in sample time
        // when frames arrive only on change.
        let key = self.key_control && self.keys.force_due(time);
        self.last = Some(dest);
        let next = Held { sample, time, key };
        if let Some(prev) = self.held.replace(next) {
            let writer = writer.clone();
            self.send(&writer, prev, time).map_err(at("write"))?;
        }
        self.frames += 1;
        Ok(())
    }

    /// `write_frame` on NVENC: the frame is encoded now (the session has one input
    /// texture), and its packet is held for its duration like a pool sample. A segment's
    /// first frame is a key frame, as a new MFT's is.
    fn write_nvenc_frame(
        &mut self,
        writer: &IMFSinkWriter,
        src: &ID3D11Texture2D,
        time: i64,
    ) -> std::result::Result<(), (&'static str, windows::core::Error)> {
        let at = |stage: &'static str| move |e: windows::core::Error| (stage, e);
        let text =
            |stage: &'static str| move |e: String| (stage, windows::core::Error::new(E_FAIL, e));
        let Some(enc) = self.nvenc.as_mut() else {
            return Ok(());
        };
        let input = enc.input().clone();
        let s = enc.settings();
        match &mut self.converter {
            Some(c) => c.run(src, &input).map_err(text("convert"))?,
            None if (s.width, s.height) == (self.width, self.height) => unsafe {
                self.context.CopyResource(&input, src)
            },
            // An odd capture size: the even part, as `fit_encoder` sizes it.
            None => unsafe {
                let area = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: s.width,
                    bottom: s.height,
                    back: 1,
                };
                self.context
                    .CopySubresourceRegion(&input, 0, 0, 0, 0, src, 0, Some(&area))
            },
        }
        // The clock sees every frame, the first too, so its keys land where the MFT's do.
        let due = self.key_control && self.keys.force_due(time);
        let force = self.frames == 0 || due || self.need_key;
        // Cleared only once the packet is held, and the previous one sent.
        self.need_key = true;
        let packet = enc.encode(force, time).map_err(text("encode"))?;
        let data = strip_for_mp4(&packet.data).map_err(|e| text("encode")(format!("{e:?}")))?;
        let sample = packet_sample(&data, time, packet.key).map_err(at("sample-buffer"))?;
        self.last = Some(input);
        // The key is in the packet already: nothing to force when it is sent.
        let next = Held {
            sample,
            time,
            key: false,
        };
        if let Some(prev) = self.held.replace(next) {
            self.send(writer, prev, time).map_err(at("write"))?;
        }
        self.need_key = false;
        self.frames += 1;
        Ok(())
    }

    /// Writes a held frame lasting until `until`, forcing a key first when it is due.
    fn send(&mut self, writer: &IMFSinkWriter, h: Held, until: i64) -> Result<()> {
        if h.key {
            let forced = self.codec_api.as_ref().is_some_and(|api| unsafe {
                api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))
                    .is_ok()
            });
            if !forced && !self.force_refusal_logged {
                self.force_refusal_logged = true;
                log::write("encoder refused forced keyframes");
            }
        }
        let duration = held_duration(h.time, until, frame_ticks(self.fps));
        unsafe {
            h.sample.SetSampleDuration(duration)?;
            writer.WriteSample(self.stream, &h.sample)
        }
    }

    /// Writes the held frame, if any, with a one-frame duration: the segment ends.
    fn flush_held(&mut self) {
        let (Some(h), Some(w)) = (self.held.take(), self.writer.clone()) else {
            return;
        };
        let end = h.time + frame_ticks(self.fps);
        if let Err(e) = self.send(&w, h, end) {
            log::write(&format!(
                "last frame of the segment not written: {}",
                hr_text(e)
            ));
        }
    }

    /// A CPU-readable copy of the newest recorded frame (B8G8R8A8, or P010 on an HDR10
    /// sink), `None` before the first frame. Only queues the GPU copy: the caller maps it
    /// after letting go of the sink, so no frame waits on the read.
    pub fn copy_last_frame(&self) -> Option<std::result::Result<ID3D11Texture2D, String>> {
        let last = self.last.as_ref()?;
        let run = || -> Result<ID3D11Texture2D> {
            unsafe {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                last.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                let device = self.context.GetDevice()?;
                let mut staging = None;
                device.CreateTexture2D(&desc, None, Some(&mut staging))?;
                let staging = staging.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
                self.context.CopyResource(&staging, last);
                Ok(staging)
            }
        };
        Some(run().map_err(hr_text))
    }

    pub fn take_writer(&mut self) -> Option<IMFSinkWriter> {
        self.flush_held();
        // The encoder goes with its writer; nothing may hold it past Finalize.
        self.codec_api = None;
        self.path = None;
        self.writer.take()
    }

    /// The file the current writer writes; `None` without a writer.
    pub fn current_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Puts back a writer taken for a rotation whose replacement failed, with its file.
    pub(crate) fn restore_writer(&mut self, w: Option<IMFSinkWriter>, path: Option<PathBuf>) {
        self.path = path;
        self.codec_api = w.as_ref().and_then(|w| codec_api(w, self.stream));
        self.writer = w;
    }

    /// Finalizes and releases a writer; a failing Finalize is ignored.
    pub fn finalize(w: IMFSinkWriter) {
        let _ = Self::try_finalize(w);
    }

    /// Finalizes and releases a writer, reporting a failing Finalize.
    pub fn try_finalize(w: IMFSinkWriter) -> Result<()> {
        unsafe { w.Finalize() }
    }

    /// A new segment: sample times restart at zero. The pacer carries on.
    pub fn reset_segment(&mut self) {
        // `take_writer` already wrote it; a frame from another segment's clock must
        // not reach the new writer.
        self.held = None;
        self.clock.reset();
        self.keys.reset();
        self.frames = 0;
    }

    /// Turns the GOP size and forced keys off, leaving keyframes at the encoder's
    /// default; call it before `create_writer`. Only the gated cost measurement in
    /// `tests/encode.rs` calls it.
    #[doc(hidden)]
    pub fn set_key_control(&mut self, on: bool) {
        self.key_control = on;
    }

    pub fn frames_in_segment(&self) -> u32 {
        self.frames
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// True only when the encoder reported constant-quality rate control after
    /// `BeginWriting`.
    pub fn quality_mode_active(&self) -> bool {
        self.rate_control == RateControl::Quality
    }

    /// The rate control the current writer's encoder reported after `BeginWriting`.
    pub fn rate_control(&self) -> RateControl {
        self.rate_control
    }

    /// True when the current writer's output type carries the BT.709 colour tags.
    pub fn colour_tagged(&self) -> bool {
        self.tagged
    }

    /// True while AV1 goes through NVENC rather than the Media Foundation encoder.
    pub fn uses_nvenc(&self) -> bool {
        self.nvenc.is_some()
    }
}

/// An MP4 sample of an encoded packet (low-overhead OBUs, no temporal delimiter).
fn packet_sample(data: &[u8], time: i64, key: bool) -> Result<IMFSample> {
    unsafe {
        let len = u32::try_from(data.len()).map_err(|_| windows::core::Error::from(E_FAIL))?;
        let buffer = MFCreateMemoryBuffer(len.max(1))?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetUINT32(&MFSampleExtension_CleanPoint, key as u32)?;
        Ok(sample)
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        // Converter first (the engine's drop order: source, converter, sink).
        self.converter = None;
        self.last = None;
        if let Some(w) = self.take_writer() {
            Sink::finalize(w);
        }
        // After the last packet went to the writer.
        self.nvenc = None;
        let _ = unsafe { self.allocator.UninitializeSampleAllocator() };
    }
}

/// A video type with size, rate and progressive scan, plus `extra` (stride for the
/// input, bitrate for the output).
fn video_type(
    subtype: &GUID,
    w: u32,
    h: u32,
    fps: u32,
    extra: impl FnOnce(&IMFMediaType) -> Result<()>,
) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack_rate(fps))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, 2 /* progressive */)?;
        extra(&t)?;
        Ok(t)
    }
}

/// Encoding parameters for `SetInputMediaType`, which hands them to the encoder before
/// it starts: the GOP size in frames, when given.
fn encoder_params(gop: Option<u32>) -> Result<IMFAttributes> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs: IMFAttributes = attrs.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        if let Some(frames) = gop {
            attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, frames)?;
        }
        Ok(attrs)
    }
}

/// The encoder behind the writer's stream, if the writer exposes one.
fn codec_api(writer: &IMFSinkWriter, stream: u32) -> Option<ICodecAPI> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        if writer
            .GetServiceForStream(stream, &GUID::zeroed(), &ICodecAPI::IID, &mut raw)
            .is_err()
            || raw.is_null()
        {
            return None;
        }
        Some(ICodecAPI::from_raw(raw))
    }
}

/// Best-effort GOP size in frames on the encoder behind the writer, before
/// `BeginWriting`. False when the encoder has no `ICodecAPI` or refuses it.
fn try_set_gop(writer: &IMFSinkWriter, stream: u32, frames: u32) -> bool {
    codec_api(writer, stream).is_some_and(|api| unsafe {
        api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(frames))
            .is_ok()
    })
}

/// BT.709 limited-range tags on an encoder output type. The pixels already are BT.709
/// limited; the tags tell players so.
fn try_set_colour_tags(t: &IMFMediaType) -> Result<()> {
    unsafe {
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)
    }
}

/// HDR10 tags: BT.2020 primaries and matrix, PQ, limited range, and the light levels
/// (`MaxCLL` at the default, since the display peak is not read; `MaxFALL`). MF writes
/// the `colr` box from these itself.
fn set_hdr10_tags(t: &IMFMediaType) -> Result<()> {
    use dejavu_core::hdr_math::{DEFAULT_MAX_CLL_NITS, MAX_FALL_NITS};
    unsafe {
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT2020.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_2084.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT2020_10.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_MAX_LUMINANCE_LEVEL, DEFAULT_MAX_CLL_NITS)?;
        t.SetUINT32(&MF_MT_MAX_FRAME_AVERAGE_LUMINANCE_LEVEL, MAX_FALL_NITS)
    }
}

/// The encoder's rate control mode after `BeginWriting`; `None` when it can't be read.
fn read_rate_control(writer: &IMFSinkWriter, stream: u32) -> Option<u32> {
    let api = codec_api(writer, stream)?;
    let v = unsafe { api.GetValue(&CODECAPI_AVEncCommonRateControlMode) }.ok()?;
    u32::try_from(&v).ok()
}

/// Best-effort constant-quality rate control on the encoder behind the writer.
/// Encoders that refuse keep the bitrate on the output type.
fn try_set_quality_mode(writer: &IMFSinkWriter, stream: u32, quality: u32) -> bool {
    let Some(api) = codec_api(writer, stream) else {
        return false;
    };
    unsafe {
        let mode = &CODECAPI_AVEncCommonRateControlMode;
        // eAVEncCommonRateControlMode_Quality
        if api.SetValue(mode, &VARIANT::from(3u32)).is_err() {
            return false;
        }
        if api
            .SetValue(&CODECAPI_AVEncCommonQuality, &VARIANT::from(quality))
            .is_ok()
        {
            return true;
        }
        // Intel/AMD accept the mode switch but not the quality knob. Left half-applied,
        // the encoder runs quality mode at a vendor default and MT_AVG_BITRATE is
        // ignored, so put it back on bitrate control (eAVEncCommonRateControlMode_CBR).
        let _ = api.SetValue(mode, &VARIANT::from(0u32));
        false
    }
}
