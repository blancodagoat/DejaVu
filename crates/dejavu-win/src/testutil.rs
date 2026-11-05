//! Synthetic MP4 fixtures for the gated media tests (not used by the app).

use std::f64::consts::TAU;
use std::path::Path;

use dejavu_core::capture_math::{frame_ticks, pack_rate, pack_size};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{GUID, HSTRING, Result};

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

/// Writes `spec.frames` constant-luma NV12 frames (UV 128) through the in-box H.264
/// encoder, plus, with `audio`, a 440 Hz AAC 48 kHz stereo tone of the same length.
/// `fragmented` writes FMPEG4, shaped like 1.4 engine segments.
pub fn write_fixture(path: &Path, spec: &FixtureSpec) -> std::result::Result<(), String> {
    write(path, spec).map_err(hr_text)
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

fn write(path: &Path, spec: &FixtureSpec) -> Result<()> {
    ensure_started()?;
    let (w, h) = (spec.width as usize, spec.height as usize);
    let ft = frame_ticks(spec.fps);
    unsafe {
        let attrs = sink_writer_attrs(spec.fragmented, None, false);
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

        let out = video_type(&MFVideoFormat_H264, spec)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000)?;
        let vs = writer.AddStream(&out)?;
        writer.SetInputMediaType(vs, &video_type(&MFVideoFormat_NV12, spec)?, None)?;

        let audio = if spec.audio {
            let aac = create_audio_type(&MFAudioFormat_AAC, RATE as u32, 2, 16, 24_000, 0)?;
            let a = writer.AddStream(&aac)?;
            let pcm =
                create_audio_type(&MFAudioFormat_PCM, RATE as u32, 2, 16, RATE as u32 * 4, 4)?;
            writer.SetInputMediaType(a, &pcm, None)?;
            Some(a)
        } else {
            None
        };
        writer.BeginWriting()?;

        let mut frame = vec![128u8; w * h * 3 / 2];
        frame[..w * h].fill(spec.luma);
        let to_pcm = |t: i64| t * RATE / 10_000_000;
        let to_ticks = |n: i64| n * 10_000_000 / RATE;
        for i in 0..spec.frames as i64 {
            let buffer = MFCreateMemoryBuffer(frame.len() as u32)?;
            let mut dest = std::ptr::null_mut();
            buffer.Lock(&mut dest, None, None)?;
            std::ptr::copy_nonoverlapping(frame.as_ptr(), dest, frame.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(frame.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(i * ft)?;
            sample.SetSampleDuration(ft)?;
            writer.WriteSample(vs, &sample)?;

            if let Some(a) = audio {
                // This frame's interval of tone, interleaved with the video.
                let (from, to) = (to_pcm(i * ft), to_pcm((i + 1) * ft));
                let mut pcm = Vec::with_capacity((to - from) as usize * 4);
                for n in from..to {
                    let v = ((TAU * 440.0 * n as f64 / RATE as f64).sin() * 8000.0) as i16;
                    pcm.extend_from_slice(&v.to_le_bytes());
                    pcm.extend_from_slice(&v.to_le_bytes());
                }
                let start = to_ticks(from);
                write_pcm(
                    &writer,
                    a,
                    Some(&pcm),
                    pcm.len() as u32,
                    start,
                    to_ticks(to) - start,
                )?;
            }
        }
        writer.Finalize()
    }
}
