//! AAC-LC through the in-box Media Foundation AAC encoder MFT, and 16-bit PCM read
//! from one audio track of a file, for the Discord export.
//!
//! Both run on the caller's thread, which must be in the MTA. Nothing here plays sound.

use std::mem::ManuallyDrop;
use std::path::Path;

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, HSTRING};

use crate::mf::{
    EOS, audio_stream_index, create_audio_type, ensure_started, hr_text, read_sample, with_bytes,
};

/// `CLSID_AACMFTEncoder`, the in-box encoder; preferred when several are registered.
const CLSID_AAC_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);
/// AAC-LC, the profile and level `MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION` takes.
const AAC_LC_LEVEL: u32 = 0x29;
/// `HEAACWAVEINFO` past `WAVEFORMATEX`: the bytes of `MF_MT_USER_DATA` before the
/// AudioSpecificConfig.
const HEAAC_INFO_BYTES: usize = 12;
/// Samples per channel in one AAC frame.
pub const AAC_FRAME_SAMPLES: u32 = 1024;
const TICKS: i64 = 10_000_000;

/// The AAC encoder MFT, set up for one stream of 16-bit PCM.
pub struct AacEncoder {
    mft: IMFTransform,
    asc: Vec<u8>,
    rate: u32,
    block_align: u32,
    /// The output sample size the caller allocates, when the MFT does not allocate.
    out_size: Option<u32>,
}

fn enum_encoder() -> windows::core::Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_PCM,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    // SAFETY: the out-params receive a CoTaskMem array of `count` activates, each taken
    // (released) below and the array freed.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            flags,
            Some(&input as *const _),
            Some(&output as *const _),
            &mut activates,
            &mut count,
        )?;
        let list: Vec<IMFActivate> = if activates.is_null() {
            Vec::new()
        } else {
            let v = std::slice::from_raw_parts_mut(activates, count as usize)
                .iter_mut()
                .filter_map(Option::take)
                .collect();
            CoTaskMemFree(Some(activates as *const _));
            v
        };
        let pick = list
            .iter()
            .find(|a| a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok() == Some(CLSID_AAC_ENCODER))
            .or_else(|| list.first())
            .ok_or_else(|| {
                windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "no AAC encoder is registered",
                )
            })?;
        pick.ActivateObject::<IMFTransform>()
    }
}

impl AacEncoder {
    /// An AAC-LC encoder for `rate` Hz, `channels` channels of 16-bit PCM at
    /// `bytes_per_sec` (12 000, 16 000, 20 000 or 24 000: 96 to 192 kbit/s).
    pub fn new(rate: u32, channels: u32, bytes_per_sec: u32) -> Result<AacEncoder, String> {
        let run = || -> windows::core::Result<AacEncoder> {
            ensure_started()?;
            let mft = enum_encoder()?;
            let block_align = channels * 2;
            let input = create_audio_type(
                &MFAudioFormat_PCM,
                rate,
                channels,
                16,
                rate * block_align,
                block_align,
            )?;
            let output = create_audio_type(&MFAudioFormat_AAC, rate, channels, 16, bytes_per_sec, 0)?;
            // SAFETY: plain attribute and transform calls on objects we own.
            unsafe {
                output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, AAC_LC_LEVEL)?;
                mft.SetInputType(0, &input, 0)?;
                mft.SetOutputType(0, &output, 0)?;
                let current = mft.GetOutputCurrentType(0)?;
                let len = current.GetBlobSize(&MF_MT_USER_DATA)? as usize;
                let mut blob = vec![0u8; len];
                current.GetBlob(&MF_MT_USER_DATA, &mut blob, None)?;
                let info = mft.GetOutputStreamInfo(0)?;
                let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32;
                let out_size = (info.dwFlags & provides == 0).then(|| info.cbSize.max(8192));
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                Ok(AacEncoder {
                    mft,
                    asc: blob.get(HEAAC_INFO_BYTES..).unwrap_or_default().to_vec(),
                    rate,
                    block_align,
                    out_size,
                })
            }
        };
        let enc = run().map_err(|e| format!("AAC encoder: {}", hr_text(e)))?;
        if enc.asc.len() < 2 {
            return Err("AAC encoder: no AudioSpecificConfig".into());
        }
        Ok(enc)
    }

    /// The AudioSpecificConfig for `esds`.
    pub fn asc(&self) -> Vec<u8> {
        self.asc.clone()
    }

    /// Encodes interleaved 16-bit `pcm` starting at `pts` (100 ns) and returns the AAC
    /// frames that are ready, each with its sample time.
    pub fn encode(&mut self, pcm: &[u8], pts: i64) -> Result<Vec<(Vec<u8>, i64)>, String> {
        let mut out = Vec::new();
        if pcm.is_empty() {
            return Ok(out);
        }
        let frames = (pcm.len() as u32 / self.block_align.max(1)) as i64;
        let duration = frames * TICKS / self.rate.max(1) as i64;
        let sample = pcm_sample(pcm, pts, duration).map_err(hr_text)?;
        loop {
            // SAFETY: a live transform and sample.
            match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    let before = out.len();
                    self.drain(&mut out)?;
                    if out.len() == before {
                        return Err("AAC encoder: input refused with no output ready".into());
                    }
                }
                Err(e) => return Err(format!("AAC encoder input: {}", hr_text(e))),
            }
        }
        self.drain(&mut out)?;
        Ok(out)
    }

    /// Drains the encoder and returns the last frames.
    pub fn finish(&mut self) -> Result<Vec<(Vec<u8>, i64)>, String> {
        // SAFETY: a live transform.
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(|e| format!("AAC encoder drain: {}", hr_text(e)))?;
        let mut out = Vec::new();
        self.drain(&mut out)?;
        Ok(out)
    }

    /// `ProcessOutput` until the encoder wants more input.
    fn drain(&mut self, out: &mut Vec<(Vec<u8>, i64)>) -> Result<(), String> {
        loop {
            let given = match self.out_size {
                Some(n) => Some(empty_sample(n).map_err(hr_text)?),
                None => None,
            };
            let mut buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(given),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: one output buffer, its sample (if any) owned by `buf` and taken back
            // below whatever the result.
            let r = unsafe { self.mft.ProcessOutput(0, &mut buf, &mut status) };
            let [b] = buf;
            let sample = ManuallyDrop::into_inner(b.pSample);
            drop(ManuallyDrop::into_inner(b.pEvents));
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => return Err(format!("AAC encoder output: {}", hr_text(e))),
            }
            let Some(s) = sample else { continue };
            let (bytes, time) = (|| -> windows::core::Result<(Vec<u8>, i64)> {
                let time = unsafe { s.GetSampleTime() }.unwrap_or(0);
                Ok((with_bytes(&s, <[u8]>::to_vec)?, time))
            })()
            .map_err(hr_text)?;
            if !bytes.is_empty() {
                out.push((bytes, time));
            }
        }
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: a live transform; errors are ignored.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn pcm_sample(pcm: &[u8], pts: i64, duration: i64) -> windows::core::Result<IMFSample> {
    let len = u32::try_from(pcm.len()).map_err(|_| {
        windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, "PCM block too big")
    })?;
    // SAFETY: the buffer is `len` bytes, locked while `pcm` is copied in.
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut dest = std::ptr::null_mut();
        buffer.Lock(&mut dest, None, None)?;
        std::ptr::copy_nonoverlapping(pcm.as_ptr(), dest, pcm.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

fn empty_sample(size: u32) -> windows::core::Result<IMFSample> {
    // SAFETY: plain MF object creation.
    unsafe {
        let buffer = MFCreateMemoryBuffer(size)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

/// One audio track of a file (`track`, 0-based in `trak` order) decoded to interleaved
/// 16-bit PCM.
pub struct PcmReader {
    reader: IMFSourceReader,
    stream: u32,
    pub rate: u32,
    pub channels: u32,
    ended: bool,
}

impl PcmReader {
    pub fn open(path: &Path, track: u32) -> Result<PcmReader, String> {
        let run = || -> windows::core::Result<PcmReader> {
            ensure_started()?;
            // SAFETY: plain source reader calls on objects we own.
            unsafe {
                let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
                let stream = audio_stream_index(&reader, track)?;
                reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
                reader.SetStreamSelection(stream, true)?;
                let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
                reader.SetCurrentMediaType(stream, None, &pcm)?;
                let t = reader.GetCurrentMediaType(stream)?;
                let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
                let channels = t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?;
                Ok(PcmReader {
                    reader,
                    stream,
                    rate,
                    channels,
                    ended: false,
                })
            }
        };
        run().map_err(|e| format!("audio track {}: {}", track + 1, hr_text(e)))
    }

    /// The next block of PCM and its time (100 ns), or `None` at the end.
    #[allow(
        clippy::should_implement_trait,
        reason = "fallible, as FrameSource::next"
    )]
    pub fn next(&mut self) -> Result<Option<(Vec<u8>, i64)>, String> {
        while !self.ended {
            let r = read_sample(&self.reader, self.stream).map_err(hr_text)?;
            self.ended = r.flags & EOS != 0;
            if let Some(s) = r.sample {
                let bytes = with_bytes(&s, <[u8]>::to_vec).map_err(hr_text)?;
                if !bytes.is_empty() {
                    return Ok(Some((bytes, r.time)));
                }
            }
        }
        Ok(None)
    }
}
