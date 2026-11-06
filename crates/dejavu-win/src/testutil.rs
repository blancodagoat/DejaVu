//! Synthetic MP4 fixtures and the loopback test tone for the gated tests (not used by
//! the app).

use std::f64::consts::TAU;
use std::path::Path;

use dejavu_core::capture_math::{frame_ticks, pack_rate, pack_size};
use windows::Win32::Foundation::E_INVALIDARG;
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

/// Optional fixture features for the keyframe, trim and thumbnail tests.
#[derive(Debug, Clone, Default)]
pub struct FixtureExtras {
    /// Keyframe interval in frames, set on the encoder with `CODECAPI_AVEncMPVGOPSize`.
    pub gop: Option<u32>,
    /// Frame `i` gets luma `16 + i * 200 / frames` instead of `spec.luma`.
    pub luma_ramp: bool,
    /// The frame index as 16 blocks of 64x32 px along the top-left, bit 0 first: luma 235
    /// for a 1, 16 for a 0 (the spike's strip). Needs a width of at least 1024.
    pub index_strip: bool,
}

/// Writes `spec.frames` constant-luma NV12 frames (UV 128) through the in-box H.264
/// encoder, plus, with `audio`, a 440 Hz AAC 48 kHz stereo tone of the same length.
/// The tone is only written to the file, never played.
/// `fragmented` writes FMPEG4, shaped like 1.4 engine segments.
pub fn write_fixture(path: &Path, spec: &FixtureSpec) -> std::result::Result<(), String> {
    write_fixture_ex(path, spec, &FixtureExtras::default())
}

/// `write_fixture` with a GOP size, a luma ramp or a frame-index strip.
pub fn write_fixture_ex(
    path: &Path,
    spec: &FixtureSpec,
    extras: &FixtureExtras,
) -> std::result::Result<(), String> {
    write(path, spec, extras).map_err(hr_text)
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

fn write(path: &Path, spec: &FixtureSpec, extras: &FixtureExtras) -> Result<()> {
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
        let attrs = sink_writer_attrs(spec.fragmented, None, false);
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

        let out = video_type(&MFVideoFormat_H264, spec)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000)?;
        let vs = writer.AddStream(&out)?;
        writer.SetInputMediaType(vs, &video_type(&MFVideoFormat_NV12, spec)?, None)?;
        if let Some(gop) = extras.gop {
            set_gop(&writer, vs, gop)?;
        }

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
        let varies = extras.luma_ramp || extras.index_strip;
        fill_luma(&mut frame[..w * h], w, spec, extras, 0);
        let to_pcm = |t: i64| t * RATE / 10_000_000;
        let to_ticks = |n: i64| n * 10_000_000 / RATE;
        for i in 0..spec.frames as i64 {
            if varies && i > 0 {
                fill_luma(&mut frame[..w * h], w, spec, extras, i as u32);
            }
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

/// Peak of the loopback test tone: 327 / 32768 is -40.0 dBFS, barely audible at a normal
/// listening volume, yet `mf::measure_tone_level` picks it out of a busy mix.
pub const TONE_PEAK: f64 = 327.0;

/// Frequency of the loopback test tone; `mf::measure_tone_level` listens for it.
pub const TONE_HZ: f64 = 440.0;

/// 1 s of a 440 Hz tone (a whole number of cycles, so it loops without a click),
/// 44100 Hz mono 16-bit at `TONE_PEAK`.
pub fn tone_wav() -> Vec<u8> {
    const RATE: u32 = 44100;
    let samples: Vec<i16> = (0..RATE)
        .map(|i| (TAU * TONE_HZ * i as f64 / RATE as f64).sin() * TONE_PEAK)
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
        let wav = tone_wav().into_boxed_slice();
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

#[cfg(test)]
mod tests {
    use super::*;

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
