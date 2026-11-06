//! The GPU sink writer: ARGB32 input on a bounded sample pool, fragmented MP4 output,
//! constant-quality rate control when the encoder takes it, and the AV1 → H.264
//! fallback. Port of `CaptureEngine.cs` ctor steps 9a-b, `CreateWriter`,
//! `CreateWriterFor`, `CreateVideoType`, `TrySetQualityMode` and `WriteFrame`.

use std::path::Path;

use dejavu_core::capture_math::{
    Codec, KeyClock, Pacer, SegmentClock, bitrate_for, fit_encoder, frame_ticks, gop_frames,
    held_duration, pack_rate, pack_size,
};
use dejavu_core::log;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D11::{ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HSTRING, Interface, Result};

use super::device::GpuDevice;
use crate::mf::{hr_text, sink_writer_attrs};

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
    stream: u32,
    pacer: Pacer,
    clock: SegmentClock,
    frames: u32,
    quality_mode: bool,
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
        let run = || -> Result<Sink> {
            // ARGB32, deliberately: MF maps it to B8G8R8A8, the exact format of WGC
            // frame textures. RGB32 would map to B8G8R8X8, and CopyResource silently
            // no-ops on a format mismatch, encoding untouched (black) pool textures.
            let input_type = video_type(&MFVideoFormat_ARGB32, width, height, fps, |t| unsafe {
                t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)
            })?;

            // GPU-backed sample pool with hard backpressure: initial 2, max 6 in
            // flight. A slow encoder empties the pool and frames drop; memory stays flat.
            let allocator: IMFVideoSampleAllocatorEx = unsafe {
                let mut raw = std::ptr::null_mut();
                MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                IMFVideoSampleAllocatorEx::from_raw(raw)
            };
            unsafe {
                allocator.SetDirectXManager(&gpu.manager)?;
                allocator.InitializeSampleAllocatorEx(2, 6, None, &input_type)?;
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
                stream: 0,
                pacer: Pacer::new(frame_ticks(fps)),
                clock: SegmentClock::default(),
                frames: 0,
                quality_mode: false,
                codec_api: None,
                keys: KeyClock::new(frame_ticks(fps)),
                key_control: true,
                gop_refusal_logged: false,
                force_refusal_logged: false,
                held: None,
            })
        };
        run().map_err(hr_text)
    }

    /// Opens a writer on `path` and makes it current. On failure the current writer,
    /// if any, is untouched. An AV1 writer that fails falls back to H.264, sticky for
    /// this sink and the process, so every later segment matches.
    pub fn create_writer(&mut self, path: &Path) -> std::result::Result<(), String> {
        let writer = match self.create_writer_for(path, self.codec) {
            Ok(w) => w,
            Err(_) if self.codec == Codec::Av1 => {
                // AV1 MFTs carry their own type limits (frame-size minimums among them).
                log::write("AV1 encoder rejected the stream; falling back to H264");
                super::reject_av1();
                self.codec = Codec::H264;
                self.create_writer_for(path, Codec::H264).map_err(hr_text)?
            }
            Err(e) => return Err(hr_text(e)),
        };
        self.codec_api = codec_api(&writer, self.stream);
        self.writer = Some(writer);
        Ok(())
    }

    fn create_writer_for(&mut self, path: &Path, codec: Codec) -> Result<IMFSinkWriter> {
        let attrs = sink_writer_attrs(true, Some(&self.manager), true);
        let writer = unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)? };
        // Encode size is not capture size: encoders reject odd dimensions and have
        // ceilings. Input stays at the exact capture size because CopyResource needs
        // identical textures; the sink writer inserts a video processor to scale.
        let (ew, eh) = fit_encoder(self.width, self.height, codec);
        let quality = self.quality;
        // Encoders want a bitrate even in quality mode, and if quality mode is refused
        // this becomes the actual rate.
        let output = video_type(&subtype(codec), ew, eh, self.fps, |t| unsafe {
            t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_for(quality))
        })?;
        let stream = unsafe { writer.AddStream(&output)? };
        // Encoder settings on the input type: NVENC reads its GOP only when the encoder
        // is created here; set through `ICodecAPI` afterwards it is accepted and ignored.
        let gop = gop_frames(self.fps);
        let params = encoder_params(self.key_control.then_some(gop))?;
        // An encoder that refuses a parameter fails the call; it still gets the GOP
        // through `ICodecAPI` below.
        if unsafe { writer.SetInputMediaType(stream, &self.input_type, &params) }.is_err() {
            unsafe { writer.SetInputMediaType(stream, &self.input_type, None)? };
        }
        self.quality_mode = try_set_quality_mode(&writer, stream, quality);
        if self.key_control && !try_set_gop(&writer, stream, gop) && !self.gop_refusal_logged {
            self.gop_refusal_logged = true;
            log::write(&format!(
                "encoder refused GOP size {gop}; keyframes at the encoder's default"
            ));
        }
        unsafe { writer.BeginWriting()? };
        self.stream = stream;
        Ok(writer)
    }

    /// Writes one capture texture (B8G8R8A8, capture size, this sink's device) at the
    /// 100 ns tick `now`. The caller holds its lock and drops it before acting on an
    /// `Err(stage, message)`.
    pub fn write_frame(
        &mut self,
        src: &ID3D11Texture2D,
        now: i64,
    ) -> std::result::Result<(), (&'static str, String)> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        if !self.pacer.accept(now) {
            return Ok(());
        }
        let time = self.clock.rebase(now);

        // Backpressure: any allocation failure (an exhausted pool means the encoder is
        // behind) drops the frame.
        let Ok(sample) = (unsafe { self.allocator.AllocateSample() }) else {
            return Ok(());
        };
        let at = |stage: &'static str| move |e: windows::core::Error| (stage, hr_text(e));
        unsafe {
            let buffer = sample.GetBufferByIndex(0).map_err(at("sample-buffer"))?;
            let dxgi: IMFDXGIBuffer = buffer.cast().map_err(at("sample-buffer"))?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
                .map_err(at("buffer-resource"))?;
            let dest = ID3D11Texture2D::from_raw(raw);
            self.context.CopyResource(&dest, src);
            // DXGI-backed buffers report zero length until told otherwise, and the
            // writer rejects zero-length samples.
            buffer
                .SetCurrentLength(self.width * self.height * 4)
                .map_err(at("copy"))?;
            sample.SetSampleTime(time).map_err(at("timestamps"))?;
        }
        // The GOP bounds the key gap at full frame rate; this bounds it in sample time
        // when frames arrive only on change.
        let key = self.key_control && self.keys.force_due(time);
        let next = Held { sample, time, key };
        if let Some(prev) = self.held.replace(next) {
            let writer = writer.clone();
            self.send(&writer, prev, time).map_err(at("write"))?;
        }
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

    pub fn take_writer(&mut self) -> Option<IMFSinkWriter> {
        self.flush_held();
        // The encoder goes with its writer; nothing may hold it past Finalize.
        self.codec_api = None;
        self.writer.take()
    }

    /// Puts back a writer taken for a rotation whose replacement failed.
    pub(crate) fn restore_writer(&mut self, w: Option<IMFSinkWriter>) {
        self.codec_api = w.as_ref().and_then(|w| codec_api(w, self.stream));
        self.writer = w;
    }

    /// Finalizes and releases a writer; a failing Finalize is ignored.
    pub fn finalize(w: IMFSinkWriter) {
        let _ = unsafe { w.Finalize() };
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

    /// True when the encoder accepted constant-quality rate control.
    pub fn quality_mode_active(&self) -> bool {
        self.quality_mode
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(w) = self.take_writer() {
            Sink::finalize(w);
        }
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
