//! Media Foundation process-wide startup, codec enumeration, decode probes and the
//! small writer helpers shared by the remuxer, the encoder and the audio path.
//! Port of `MfInterop.cs`.

use std::path::Path;
use std::sync::OnceLock;

use dejavu_core::capture_math::sample_luma;
use dejavu_core::log;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, ID3D11Device, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, HSTRING, Interface, Result};

/// `MFStartup(MF_VERSION, MFSTARTUP_FULL)` once per process; never shut down.
/// A failure is returned and the next call retries, as 1.4's `EnsureStarted` did.
/// Two racing first calls may both start MF; MFStartup is reference counted, so that
/// is harmless. Call it before any other MF function: it is what checks that the
/// delay-loaded MF DLLs exist.
pub fn ensure_started() -> Result<()> {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.get().is_none() {
        require_dlls(MF_DLLS)?;
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        let _ = STARTED.set(());
    }
    Ok(())
}

/// The delay-loaded MF DLLs this crate calls into.
const MF_DLLS: &[&str] = &["mfplat.dll", "mfreadwrite.dll"];

/// Loads each DLL from System32. A delay-loaded call into a missing DLL raises SEH
/// 0xC06D007E, which `contained()` cannot catch; probing first turns it into an error.
/// Windows N without the Media Feature Pack has no MF DLLs (1.4 got a catchable
/// DllNotFoundException there).
fn require_dlls(names: &[&str]) -> Result<()> {
    for name in names {
        crate::dll::load_system(name).map_err(|e| {
            windows::core::Error::new(
                e.code(),
                format!("{name} not found in System32 (Windows N needs the Media Feature Pack)"),
            )
        })?;
    }
    Ok(())
}

/// `0xHHHHHHHH message`, the form every MF error is reported in.
pub(crate) fn hr_text(e: windows::core::Error) -> String {
    format!("0x{:08X} {}", e.code().0 as u32, e.message())
}

// HARDWARE | SYNCMFT | ASYNCMFT | SORTANDFILTER
const ENUM_FLAGS: MFT_ENUM_FLAG = MFT_ENUM_FLAG(0x47);

// HARDWARE | SORTANDFILTER: hardware MFTs only (a GPU vendor's decoder or encoder).
const HARDWARE_ENUM_FLAGS: MFT_ENUM_FLAG =
    MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);

/// True when `MFTEnumEx` finds any MFT; releases each activate and the array.
fn any_mft(
    category: GUID,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> bool {
    any_mft_with(ENUM_FLAGS, category, input, output)
}

fn any_mft_with(
    flags: MFT_ENUM_FLAG,
    category: GUID,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> bool {
    any_mft_on(flags, category, input, output, None)
}

/// `any_mft_with`; with `adapter`, through `MFTEnum2` filtered to that adapter's LUID
/// (`MFT_ENUM_ADAPTER_LUID`), so a hardware MFT of another GPU is not counted.
fn any_mft_on(
    flags: MFT_ENUM_FLAG,
    category: GUID,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
    adapter: Option<&IDXGIAdapter>,
) -> bool {
    if ensure_started().is_err() {
        return false;
    }
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let hr = match adapter {
        None => unsafe {
            MFTEnumEx(
                category,
                flags,
                input.map(|i| i as *const _),
                output.map(|o| o as *const _),
                &mut activates,
                &mut count,
            )
        },
        Some(a) => (|| unsafe {
            let luid = a.GetDesc()?.AdapterLuid;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs: IMFAttributes = attrs.ok_or(windows::Win32::Foundation::E_POINTER)?;
            let bytes = std::slice::from_raw_parts(
                (&luid as *const windows::Win32::Foundation::LUID).cast::<u8>(),
                std::mem::size_of_val(&luid),
            );
            attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes)?;
            MFTEnum2(
                category,
                flags,
                input.map(|i| i as *const _),
                output.map(|o| o as *const _),
                &attrs,
                &mut activates,
                &mut count,
            )
        })(),
    };
    if hr.is_err() {
        return false;
    }
    if !activates.is_null() {
        unsafe {
            for a in std::slice::from_raw_parts_mut(activates, count as usize) {
                drop(a.take());
            }
            CoTaskMemFree(Some(activates as *const _));
        }
    }
    count > 0
}

fn video_info(subtype: &GUID) -> MFT_REGISTER_TYPE_INFO {
    MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: *subtype,
    }
}

/// True when a hardware encoder MFT for the subtype is registered.
pub fn has_hardware_encoder(subtype: &GUID) -> bool {
    any_mft(MFT_CATEGORY_VIDEO_ENCODER, None, Some(&video_info(subtype)))
}

/// `has_hardware_encoder` for one adapter only (`MFTEnum2` with its LUID).
pub fn has_hardware_encoder_on(subtype: &GUID, adapter: &IDXGIAdapter) -> bool {
    any_mft_on(
        ENUM_FLAGS,
        MFT_CATEGORY_VIDEO_ENCODER,
        None,
        Some(&video_info(subtype)),
        Some(adapter),
    )
}

/// `DEJAVU_TEST_NO_HW_AV1=1` (test-hooks builds only: debug, or `--features
/// test-hooks`) simulates a PC without hardware AV1. The AV1 decode probe, the AV1
/// encoder check (`engine::av1_available`) and the frame source's decode device all
/// run against the WARP software adapter instead of the default GPU; what they report
/// is WARP's own answer. Read once per process.
pub fn simulate_no_hw_av1() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = cfg!(any(debug_assertions, feature = "test-hooks"))
            && std::env::var_os("DEJAVU_TEST_NO_HW_AV1").is_some_and(|v| v == "1");
        if on {
            log::write("test hook: no hardware AV1, AV1 probes run on the WARP adapter");
        }
        on
    })
}

/// True when any decoder MFT (hardware or software) for the subtype is registered.
/// Encoder presence alone is not enough to pick a codec: saves are decode-verified,
/// and Win10 ships no AV1 decoder even on AV1-encoding GPUs.
pub fn has_decoder(subtype: &GUID) -> bool {
    any_mft(MFT_CATEGORY_VIDEO_DECODER, Some(&video_info(subtype)), None)
}

/// True when a hardware decoder MFT (`MFT_ENUM_FLAG_HARDWARE`) for the subtype is
/// registered. Most GPUs decode through an in-box DXVA decoder that is not a hardware
/// MFT, so this alone says little; `d3d11_decode_profile` is the real check.
pub fn has_hardware_decoder_mft(subtype: &GUID) -> bool {
    any_mft_with(
        HARDWARE_ENUM_FLAGS,
        MFT_CATEGORY_VIDEO_DECODER,
        Some(&video_info(subtype)),
        None,
    )
}

/// True when the decode adapter's video device offers the D3D11 decoder `profile`
/// and can decode it to NV12. Uses a fresh `GpuDevice::create_for_decode` of its own,
/// dropped on return.
pub fn d3d11_decode_profile(profile: &GUID) -> bool {
    crate::engine::device::GpuDevice::create_for_decode()
        .is_ok_and(|gpu| d3d11_decode_profile_on(&gpu.device, profile))
}

/// `d3d11_decode_profile` on `device`: false when it has no video device at all.
pub fn d3d11_decode_profile_on(device: &ID3D11Device, profile: &GUID) -> bool {
    let Ok(video) = device.cast::<ID3D11VideoDevice>() else {
        return false;
    };
    unsafe {
        let listed = (0..video.GetVideoDecoderProfileCount())
            .any(|i| video.GetVideoDecoderProfile(i).is_ok_and(|g| g == *profile));
        listed
            && video
                .CheckVideoDecoderFormat(profile, DXGI_FORMAT_NV12)
                .is_ok_and(|ok| ok.as_bool())
    }
}

/// `(hardware, any)`, probed and logged once per process.
fn av1_decode_probe() -> (bool, bool) {
    static PROBE: OnceLock<(bool, bool)> = OnceLock::new();
    *PROBE.get_or_init(|| {
        let any = has_decoder(&MFVideoFormat_AV1);
        let hardware = any && d3d11_decode_profile(&D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0);
        log::write(&format!(
            "AV1 hardware decode: {}",
            if hardware { "yes" } else { "no" }
        ));
        log::write(&format!(
            "AV1 decode: {}",
            match (hardware, any) {
                (true, _) => "hardware",
                (false, true) => "software only",
                (false, false) => "none",
            }
        ));
        (hardware, any)
    })
}

/// True when this PC decodes AV1 on the GPU: an AV1 decoder MFT is registered and the
/// adapter has the D3D11 AV1 profile 0 decoder with NV12 output. Probed once.
pub fn hardware_av1_decode() -> bool {
    av1_decode_probe().0
}

/// True when any AV1 decoder MFT is registered, hardware or software (the Store AV1
/// Video Extension, say). Probed once, with `hardware_av1_decode`.
pub fn av1_decode_any() -> bool {
    av1_decode_probe().1
}

/// An audio media type; pass 0 to skip an attribute.
pub fn create_audio_type(
    subtype: &GUID,
    rate: u32,
    ch: u32,
    bits: u32,
    avg_bytes: u32,
    block_align: u32,
) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        for (key, v) in [
            (MF_MT_AUDIO_SAMPLES_PER_SECOND, rate),
            (MF_MT_AUDIO_NUM_CHANNELS, ch),
            (MF_MT_AUDIO_BITS_PER_SAMPLE, bits),
            (MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes),
            (MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align),
        ] {
            if v > 0 {
                t.SetUINT32(&key, v)?;
            }
        }
        Ok(t)
    }
}

/// Writes one block of `bytes` bytes as a sample; `None` writes silence. Time and
/// duration in 100 ns units.
pub fn write_pcm(
    writer: &IMFSinkWriter,
    stream: u32,
    data: Option<&[u8]>,
    bytes: u32,
    time: i64,
    duration: i64,
) -> Result<()> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes)?;
        let mut dest = std::ptr::null_mut();
        buffer.Lock(&mut dest, None, None)?;
        match data {
            Some(d) => {
                let src = &d[..bytes as usize];
                std::ptr::copy_nonoverlapping(src.as_ptr(), dest, src.len());
            }
            None => std::ptr::write_bytes(dest, 0, bytes as usize),
        }
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        writer.WriteSample(stream, &sample)
    }
}

/// Sink writer attributes: throttling always disabled; optionally hardware
/// transforms, a DXGI device manager, and the fragmented-MP4 container.
pub fn sink_writer_attrs(
    fragmented: bool,
    d3d_manager: Option<&IMFDXGIDeviceManager>,
    hw: bool,
) -> IMFAttributes {
    unsafe {
        let mut attrs = None;
        // An in-memory attribute store fails only on out-of-memory.
        MFCreateAttributes(&mut attrs, 4).expect("MFCreateAttributes");
        let attrs: IMFAttributes = attrs.expect("MFCreateAttributes returned null");
        let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
        if hw {
            let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        }
        if let Some(m) = d3d_manager {
            let _ = attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, m);
        }
        if fragmented {
            let _ = attrs.SetGUID(
                &MF_TRANSCODE_CONTAINERTYPE,
                &MFTranscodeContainerType_FMPEG4,
            );
        }
        attrs
    }
}

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const FIRST_AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
pub(crate) const EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
const READER_ERROR: u32 = MF_SOURCE_READERF_ERROR.0 as u32;

/// One synchronous `ReadSample`.
pub(crate) struct Read {
    pub index: u32,
    pub flags: u32,
    pub time: i64,
    pub sample: Option<IMFSample>,
}

/// `ReadSample` with `MF_SOURCE_READERF_ERROR` turned into an error. After that flag the
/// reader is dead: it never reports end of stream, so a read loop that only stops on
/// EOS would spin forever on the save path.
pub(crate) fn read_sample(reader: &IMFSourceReader, stream: u32) -> Result<Read> {
    let mut r = Read {
        index: 0,
        flags: 0,
        time: 0,
        sample: None,
    };
    unsafe {
        reader.ReadSample(
            stream,
            0,
            Some(&mut r.index),
            Some(&mut r.flags),
            Some(&mut r.time),
            Some(&mut r.sample),
        )?
    };
    if r.flags & READER_ERROR != 0 {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "source reader error (MF_SOURCE_READERF_ERROR)",
        ));
    }
    Ok(r)
}

/// A reader with only `stream` (`FIRST_VIDEO`/`FIRST_AUDIO`) selected, set to the
/// partial `current` type when one is given.
fn open_reader(path: &Path, stream: u32, current: Option<IMFMediaType>) -> Result<IMFSourceReader> {
    ensure_started()?;
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
        reader.SetStreamSelection(ALL_STREAMS, false)?;
        reader.SetStreamSelection(stream, true)?;
        if let Some(t) = current {
            reader.SetCurrentMediaType(stream, None, &t)?;
        }
        Ok(reader)
    }
}

/// Reads `stream` until `f` returns false or EOS. `f` gets each non-null sample and
/// its timestamp; a null sample without EOS is skipped.
fn read_samples(
    reader: &IMFSourceReader,
    stream: u32,
    mut f: impl FnMut(&IMFSample, i64) -> Result<bool>,
) -> Result<()> {
    loop {
        let r = read_sample(reader, stream)?;
        if let Some(s) = r.sample
            && !f(&s, r.time)?
        {
            return Ok(());
        }
        if r.flags & EOS != 0 {
            return Ok(());
        }
    }
}

/// Runs `f` on the locked contiguous bytes of a sample.
pub(crate) fn with_bytes<R>(sample: &IMFSample, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let r = f(std::slice::from_raw_parts(data, len as usize));
        buffer.Unlock()?;
        Ok(r)
    }
}

pub struct Probe {
    pub frames: u32,
    pub luma: f64,
    pub duration_100ns: i64,
}

/// Decodes up to `max_samples` frames of the first video stream and returns the
/// decoded frame count, mean luma 0..255 and the last sample timestamp. A file that
/// parses but decodes to nothing or to black fails here, the check the container
/// metadata can't fake.
pub fn probe_video(path: &Path, max_samples: u32) -> std::result::Result<Probe, String> {
    let run = || -> Result<Probe> {
        ensure_started()?;
        let nv12 = unsafe { MFCreateMediaType()? };
        unsafe {
            nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        }
        let reader = open_reader(path, FIRST_VIDEO, Some(nv12))?;
        let (mut frames, mut total, mut count, mut last) = (0u32, 0u64, 0u64, 0i64);
        if max_samples > 0 {
            read_samples(&reader, FIRST_VIDEO, |s, ts| {
                // WGC delivers frames only on change, so duration, not frame count,
                // is what length means.
                last = last.max(ts);
                let (sum, n) = with_bytes(s, sample_luma)?;
                total += sum;
                count += n;
                frames += 1;
                Ok(frames < max_samples)
            })?;
        }
        let luma = if count == 0 {
            0.0
        } else {
            total as f64 / count as f64
        };
        Ok(Probe {
            frames,
            luma,
            duration_100ns: last,
        })
    };
    run().map_err(hr_text)
}

/// Mean absolute sample level (0..1) of a file's first audio stream, decoded to
/// 16-bit PCM. Test instrumentation for the loopback-exclusion checks.
pub fn measure_audio_level(path: &Path) -> std::result::Result<f64, String> {
    let run = || -> Result<f64> {
        ensure_started()?;
        let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        let reader = open_reader(path, FIRST_AUDIO, Some(pcm))?;
        let (mut total, mut count) = (0u64, 0u64);
        read_samples(&reader, FIRST_AUDIO, |s, _| {
            with_bytes(s, |b| {
                for c in b.as_chunks::<2>().0 {
                    total += i16::from_le_bytes(*c).unsigned_abs() as u64;
                    count += 1;
                }
            })?;
            Ok(true)
        })?;
        Ok(if count == 0 {
            0.0
        } else {
            total as f64 / (count as f64 * 32768.0)
        })
    };
    run().map_err(hr_text)
}

/// Peak amplitude (0..1) of a steady `hz` tone in a file's first audio stream, decoded
/// to 16-bit PCM: the channels are averaged, a Goertzel filter runs over each 100 ms
/// block (a 10 Hz bin) and the median block is the level, so other sound in the mix,
/// and brief sound at `hz`, barely registers. Test instrumentation: it finds a quiet
/// test tone under whatever else is playing.
pub fn measure_tone_level(path: &Path, hz: f64) -> std::result::Result<f64, String> {
    measure_tone_level_track(path, hz, 0)
}

/// The source reader's stream index of the `track`-th audio stream (0-based) in the
/// file's `trak` order. The MF MPEG-4 source lists its streams in reverse `trak` order
/// (a video + two audio file reads as audio 2, audio 1, video, and the stream
/// identifiers are just 1, 2, 3 in that listing), so the last audio index is track 0.
/// `fixture_two_audio_tracks` (tests/media.rs) pins this down.
pub(crate) fn audio_stream_index(reader: &IMFSourceReader, track: u32) -> Result<u32> {
    audio_streams_in_trak_order(reader)?
        .get(track as usize)
        .copied()
        .ok_or_else(|| windows::core::Error::from(MF_E_INVALIDSTREAMNUMBER))
}

/// The reader's audio stream indices in `trak` order: entry `k` is the `k`-th audio
/// `trak`. The reader lists audio streams in reverse `trak` order (spike A, Q2), so this
/// is its own list reversed. Every pairing of a reader stream with a track title goes
/// through this rule.
pub(crate) fn audio_streams_in_trak_order(reader: &IMFSourceReader) -> Result<Vec<u32>> {
    let mut audio = Vec::new();
    for index in 0u32.. {
        // Past the last stream this fails with MF_E_INVALIDSTREAMNUMBER.
        let Ok(t) = (unsafe { reader.GetNativeMediaType(index, 0) }) else {
            break;
        };
        if unsafe { t.GetGUID(&MF_MT_MAJOR_TYPE)? } == MFMediaType_Audio {
            audio.push(index);
        }
    }
    audio.reverse();
    Ok(audio)
}

/// `measure_tone_level` on the file's `track`-th audio stream (0-based). An error when
/// the file has no such stream.
pub fn measure_tone_level_track(
    path: &Path,
    hz: f64,
    track: u32,
) -> std::result::Result<f64, String> {
    let run = || -> Result<f64> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let stream = audio_stream_index(&probe, track)?;
        drop(probe);
        let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        let reader = open_reader(path, stream, Some(pcm))?;
        let (rate, channels) = unsafe {
            let t = reader.GetCurrentMediaType(stream)?;
            (
                t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?,
                t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?,
            )
        };
        let mut samples = Vec::new();
        read_samples(&reader, stream, |s, _| {
            with_bytes(s, |b| {
                samples.extend(b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)));
            })?;
            Ok(true)
        })?;
        Ok(tone_amplitude(&samples, channels.max(1) as usize, rate, hz))
    };
    run().map_err(hr_text)
}

/// The number of audio streams the source reader lists for `path`.
pub fn audio_stream_count(path: &Path) -> std::result::Result<usize, String> {
    let run = || -> Result<usize> {
        ensure_started()?;
        let reader = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let mut count = 0;
        for index in 0u32.. {
            let Ok(t) = (unsafe { reader.GetNativeMediaType(index, 0) }) else {
                break;
            };
            if unsafe { t.GetGUID(&MF_MT_MAJOR_TYPE)? } == MFMediaType_Audio {
                count += 1;
            }
        }
        Ok(count)
    };
    run().map_err(hr_text)
}

/// `measure_tone_level` on the `stream`-th audio stream in `trak` order (the reverse of
/// the reader's own order, see `audio_stream_index`).
pub fn measure_tone_level_stream(
    path: &Path,
    stream: usize,
    hz: f64,
) -> std::result::Result<f64, String> {
    measure_tone_level_track(path, hz, stream as u32)
}

/// Start of the first 10 ms window of the `stream`-th audio stream (`trak` order) whose
/// peak is over half of the fixture tone's peak (8000 of 32768), in 100 ns on the
/// stream's own clock. `None` when the stream never gets that loud. `hz` only names the
/// tone the caller expects; the level is the stream's whole signal, so a test uses it on
/// a stream that holds just that tone; the argument is not used in the measurement. Test instrumentation.
pub fn tone_onset_100ns(
    path: &Path,
    stream: usize,
    hz: f64,
) -> std::result::Result<Option<i64>, String> {
    let _ = hz;
    const WINDOW: i64 = 100_000;
    const THRESHOLD: f64 = 4000.0;
    let run = || -> Result<Option<i64>> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let index = audio_stream_index(&probe, stream as u32)?;
        drop(probe);
        let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        let reader = open_reader(path, index, Some(pcm))?;
        let (rate, channels) = unsafe {
            let t = reader.GetCurrentMediaType(index)?;
            (
                t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? as i64,
                t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize,
            )
        };
        let mut onset = None;
        read_samples(&reader, index, |s, ts| {
            with_bytes(s, |b| {
                let samples: Vec<i16> = b
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c))
                    .collect();
                for (n, frame) in samples.chunks_exact(channels).enumerate() {
                    let level = frame.iter().map(|&v| v as f64).sum::<f64>() / channels as f64;
                    if level.abs() > THRESHOLD {
                        let t = ts + n as i64 * 10_000_000 / rate;
                        onset = Some(t.div_euclid(WINDOW) * WINDOW);
                        return;
                    }
                }
            })?;
            Ok(onset.is_none())
        })?;
        Ok(onset)
    };
    run().map_err(hr_text)
}

/// The peak level (0..1 of full scale, channels averaged) of the `stream`-th audio
/// stream (`trak` order) in each `window_100ns` window of the stream's own clock, from
/// time 0: entry `n` covers `[n * window, (n + 1) * window)`. Test instrumentation.
pub fn stream_peaks(
    path: &Path,
    stream: usize,
    window_100ns: i64,
) -> std::result::Result<Vec<f64>, String> {
    let window = window_100ns.max(1);
    let run = || -> Result<Vec<f64>> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let index = audio_stream_index(&probe, stream as u32)?;
        drop(probe);
        let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        let reader = open_reader(path, index, Some(pcm))?;
        let (rate, channels) = unsafe {
            let t = reader.GetCurrentMediaType(index)?;
            (
                t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? as i64,
                t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize,
            )
        };
        let mut peaks: Vec<f64> = Vec::new();
        read_samples(&reader, index, |s, ts| {
            with_bytes(s, |b| {
                let samples: Vec<i16> = b
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c))
                    .collect();
                for (n, frame) in samples.chunks_exact(channels).enumerate() {
                    let level = frame.iter().map(|&v| v as f64).sum::<f64>() / channels as f64;
                    let t = ts + n as i64 * 10_000_000 / rate.max(1);
                    let Ok(w) = usize::try_from(t.div_euclid(window)) else {
                        continue;
                    };
                    if peaks.len() <= w {
                        peaks.resize(w + 1, 0.0);
                    }
                    peaks[w] = peaks[w].max(level.abs() / 32768.0);
                }
            })?;
            Ok(true)
        })?;
        Ok(peaks)
    };
    run().map_err(hr_text)
}

/// The Goertzel core of `measure_tone_level` over interleaved 16-bit `samples`: the
/// median over whole 100 ms blocks (none: 0). A Hann window keeps loud sound a few
/// hundred Hz away from leaking into the bin. Public so tests can measure PCM another
/// decoder (ffmpeg) produced by the same rule.
pub fn tone_amplitude(samples: &[i16], channels: usize, rate: u32, hz: f64) -> f64 {
    let mut levels = tone_blocks(samples, channels, rate, hz, (rate / 10) as usize);
    if levels.is_empty() {
        return 0.0;
    }
    levels.sort_by(f64::total_cmp);
    levels[levels.len() / 2]
}

/// The Hann-windowed Goertzel level of `hz` in each whole block of `block` frames.
fn tone_blocks(samples: &[i16], channels: usize, rate: u32, hz: f64, block: usize) -> Vec<f64> {
    let frames: Vec<f64> = samples
        .chunks_exact(channels.max(1))
        .map(|f| f.iter().map(|&v| v as f64).sum::<f64>() / channels.max(1) as f64)
        .collect();
    if block == 0 || frames.len() < block {
        return Vec::new();
    }
    let window: Vec<f64> = (0..block)
        .map(|n| 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / block as f64).cos())
        .collect();
    let gain: f64 = window.iter().sum();
    let coeff = 2.0 * (std::f64::consts::TAU * hz / rate as f64).cos();
    frames
        .chunks_exact(block)
        .map(|b| {
            let (mut s1, mut s2) = (0.0, 0.0);
            for (x, w) in b.iter().zip(&window) {
                let s0 = x * w + coeff * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
            2.0 * power.sqrt() / gain / 32768.0
        })
        .collect()
}

/// Where a `hz` tone starts in interleaved 16-bit `samples`, in ms from the first one:
/// the Hann-windowed Goertzel level of `hz` over 10 ms, taken every 1 ms, and the place
/// between two steps where it first crosses half of its top level. Louder sound a few
/// hundred Hz away does not move it, so a quiet tone's start is found under a louder
/// one. The value is the window's start, so two captures of one sound compare by their
/// difference. With it comes that top level (0..1 of full scale): the caller checks it
/// against the level the tone should have, since other sound leaks a little into any
/// bin and has a "start" too. `None` when there is no level at all or it is at half its
/// top in the first window already. Public so a test can prove it on PCM it built.
pub fn tone_onset_ms(samples: &[i16], channels: usize, rate: u32, hz: f64) -> Option<(f64, f64)> {
    let channels = channels.max(1);
    let frames: Vec<f64> = samples
        .chunks_exact(channels)
        .map(|f| f.iter().map(|&v| v as f64).sum::<f64>() / channels as f64)
        .collect();
    let (block, hop) = ((rate / 100) as usize, (rate / 1000) as usize);
    if hop == 0 || frames.len() < block {
        return None;
    }
    let window: Vec<f64> = (0..block)
        .map(|n| 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / block as f64).cos())
        .collect();
    let gain: f64 = window.iter().sum();
    let coeff = 2.0 * (std::f64::consts::TAU * hz / rate as f64).cos();
    let levels: Vec<f64> = (0..=(frames.len() - block) / hop)
        .map(|k| {
            let (mut s1, mut s2) = (0.0, 0.0);
            for (x, w) in frames[k * hop..k * hop + block].iter().zip(&window) {
                let s0 = x * w + coeff * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
            2.0 * power.sqrt() / gain / 32768.0
        })
        .collect();
    let top = levels.iter().copied().fold(0.0, f64::max);
    if top <= 0.0 {
        return None;
    }
    let k = levels.iter().position(|l| *l >= top / 2.0)?;
    if k == 0 {
        return None;
    }
    let (a, b) = (levels[k - 1], levels[k]);
    Some(((k - 1) as f64 + (top / 2.0 - a) / (b - a), top))
}

/// `tone_onset_ms` of the `stream`-th audio stream (`trak` order), in decode order from
/// its first sample. Test instrumentation.
pub fn stream_tone_onset_ms(
    path: &Path,
    stream: usize,
    hz: f64,
) -> std::result::Result<Option<(f64, f64)>, String> {
    let run = || -> Result<Option<(f64, f64)>> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let index = audio_stream_index(&probe, stream as u32)?;
        drop(probe);
        let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        let reader = open_reader(path, index, Some(pcm))?;
        let (rate, channels) = unsafe {
            let t = reader.GetCurrentMediaType(index)?;
            (
                t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?,
                t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize,
            )
        };
        let mut samples = Vec::new();
        read_samples(&reader, index, |s, _| {
            with_bytes(s, |b| {
                samples.extend(b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)));
            })?;
            Ok(true)
        })?;
        Ok(tone_onset_ms(&samples, channels, rate, hz))
    };
    run().map_err(hr_text)
}

/// The level of `hz` (as `measure_tone_level` reads it) in each `window_ms` window of
/// the `stream`-th audio stream (`trak` order), in decode order from its first sample.
/// Test instrumentation.
pub fn stream_tone_windows(
    path: &Path,
    stream: usize,
    hz: f64,
    window_ms: u32,
) -> std::result::Result<Vec<f64>, String> {
    let run = || -> Result<Vec<f64>> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let index = audio_stream_index(&probe, stream as u32)?;
        drop(probe);
        let pcm = create_audio_type(&MFAudioFormat_PCM, 0, 0, 16, 0, 0)?;
        let reader = open_reader(path, index, Some(pcm))?;
        let (rate, channels) = unsafe {
            let t = reader.GetCurrentMediaType(index)?;
            (
                t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?,
                t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize,
            )
        };
        let mut samples = Vec::new();
        read_samples(&reader, index, |s, _| {
            with_bytes(s, |b| {
                samples.extend(b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)));
            })?;
            Ok(true)
        })?;
        let block = (rate as u64 * window_ms as u64 / 1000) as usize;
        Ok(tone_blocks(&samples, channels, rate, hz, block))
    };
    run().map_err(hr_text)
}

/// The fallback keyframe scan for files `mp4::read_info` can't index (fragmented
/// engine segments): reads the first video stream's compressed samples, never
/// decoding, and returns its end (the max of sample time + duration) and the times of
/// the samples flagged `MFSampleExtension_CleanPoint`, ascending.
pub fn scan_keyframes(path: &Path) -> std::result::Result<(i64, Vec<i64>), String> {
    let run = || -> Result<(i64, Vec<i64>)> {
        let reader = open_reader(path, FIRST_VIDEO, None)?;
        let (mut end, mut keys, mut read) = (0i64, Vec::new(), 0usize);
        let mut first = None;
        read_samples(&reader, FIRST_VIDEO, |s, ts| {
            first.get_or_insert(ts);
            end = end.max(ts + unsafe { s.GetSampleDuration() }.unwrap_or(0));
            if unsafe { s.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0 {
                keys.push(ts);
            }
            read += 1;
            Ok(true)
        })?;
        // Media Foundation flags a false clean point in fragmented files and mis-times
        // a fragment whose key is not its first sample; the fragments' own flags and
        // times win where they parse.
        if let Ok(k) = dejavu_core::mp4::fragment_keys_path(path) {
            if let (Some(t0), Some(f0)) = (first, k.frames.first())
                && read == k.frames.len()
            {
                // On the reader's timeline, through the first sample.
                let shift = t0 - f0.pts_100ns;
                let keys = k.keys_100ns.iter().map(|t| t + shift).collect();
                return Ok((k.end_100ns + shift, keys));
            }
            keys.retain(|&t| k.is_key(t, true));
            keys.extend(k.keys_100ns.iter().copied());
        }
        keys.sort_unstable();
        keys.dedup_by(|a, b| (*a - *b).abs() <= dejavu_core::mp4::KEY_MATCH_100NS);
        Ok((end, keys))
    };
    run().map_err(hr_text)
}

/// End of the first audio stream in 100 ns: the max of sample time + duration over
/// its native (undecoded) samples. A missing duration counts as 0. For tests and
/// diagnostics.
pub fn audio_duration_100ns(path: &Path) -> std::result::Result<i64, String> {
    let run = || -> Result<i64> {
        let reader = open_reader(path, FIRST_AUDIO, None)?;
        let mut end = 0i64;
        read_samples(&reader, FIRST_AUDIO, |s, ts| {
            end = end.max(ts + unsafe { s.GetSampleDuration() }.unwrap_or(0));
            Ok(true)
        })?;
        Ok(end)
    };
    run().map_err(hr_text)
}

/// The times of the first audio stream's native (undecoded) samples, in decode order.
/// For tests and diagnostics.
pub fn audio_sample_times(path: &Path) -> std::result::Result<Vec<i64>, String> {
    let run = || -> Result<Vec<i64>> {
        let reader = open_reader(path, FIRST_AUDIO, None)?;
        let mut times = Vec::new();
        read_samples(&reader, FIRST_AUDIO, |_, ts| {
            times.push(ts);
            Ok(true)
        })?;
        Ok(times)
    };
    run().map_err(hr_text)
}

/// The first video stream's native samples as Media Foundation's reader reports them:
/// `(time, clean point, bytes)` in decode order. For tests and diagnostics.
pub fn video_sample_times(path: &Path) -> std::result::Result<Vec<(i64, bool, u32)>, String> {
    let run = || -> Result<Vec<(i64, bool, u32)>> {
        let reader = open_reader(path, FIRST_VIDEO, None)?;
        let mut times = Vec::new();
        read_samples(&reader, FIRST_VIDEO, |s, ts| {
            let key = unsafe { s.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let size = unsafe { s.GetTotalLength() }.unwrap_or(0);
            times.push((ts, key, size));
            Ok(true)
        })?;
        Ok(times)
    };
    run().map_err(hr_text)
}

/// `audio_sample_times` of the `track`-th audio stream in `trak` order (0-based).
/// For tests and diagnostics.
pub fn audio_sample_times_track(path: &Path, track: u32) -> std::result::Result<Vec<i64>, String> {
    let run = || -> Result<Vec<i64>> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let stream = audio_stream_index(&probe, track)?;
        drop(probe);
        let reader = open_reader(path, stream, None)?;
        let mut times = Vec::new();
        read_samples(&reader, stream, |_, ts| {
            times.push(ts);
            Ok(true)
        })?;
        Ok(times)
    };
    run().map_err(hr_text)
}

/// `audio_duration_100ns` of the `track`-th audio stream in `trak` order (0-based).
/// For tests and diagnostics.
pub fn audio_duration_100ns_track(path: &Path, track: u32) -> std::result::Result<i64, String> {
    let run = || -> Result<i64> {
        ensure_started()?;
        let probe = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None)? };
        let stream = audio_stream_index(&probe, track)?;
        drop(probe);
        let reader = open_reader(path, stream, None)?;
        let mut end = 0i64;
        read_samples(&reader, stream, |s, ts| {
            end = end.max(ts + unsafe { s.GetSampleDuration() }.unwrap_or(0));
            Ok(true)
        })?;
        Ok(end)
    };
    run().map_err(hr_text)
}

/// The AAC frames of the stage 1 audio format (`AAC_RATE` Hz, stereo, 16-bit source,
/// 24000 B/s) that `silent_aac_payload` encodes.
const AAC_RATE: u32 = 48_000;
const AAC_FRAME: usize = 1024;

/// One steady-state AAC-LC access unit of digital silence in the stage 1 audio format,
/// encoded by the in-box AAC encoder MFT from 1 s of zero PCM. The first two output
/// frames carry the encoder's priming and are never used; the payload is a later frame
/// that the frame after it repeats byte for byte (a silent steady state). A save writes
/// copies of it where a segment lacks a track (stage 4 spike A, question 6).
pub fn silent_aac_payload() -> std::result::Result<Vec<u8>, String> {
    static CACHE: OnceLock<Vec<u8>> = OnceLock::new();
    if let Some(p) = CACHE.get() {
        return Ok(p.clone());
    }
    let payload = silent_aac_payload_uncached()?;
    Ok(CACHE.get_or_init(|| payload).clone())
}

fn silent_aac_payload_uncached() -> std::result::Result<Vec<u8>, String> {
    let frames = encode_silence(AAC_RATE as usize / AAC_FRAME + 1).map_err(hr_text)?;
    frames
        .windows(2)
        .skip(2)
        .find(|w| !w[0].is_empty() && w[0] == w[1])
        .map(|w| w[0].clone())
        .ok_or_else(|| format!("no steady silent AAC frame in {} frames", frames.len()))
}

/// Feeds `chunks` blocks of 1024 zero stereo frames through the AAC encoder MFT and
/// returns every access unit it produced, in order (drained at the end).
fn encode_silence(chunks: usize) -> Result<Vec<Vec<u8>>> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    ensure_started()?;
    unsafe {
        let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
        let pcm = create_audio_type(&MFAudioFormat_PCM, AAC_RATE, 2, 16, AAC_RATE * 4, 4)?;
        let aac = create_audio_type(&MFAudioFormat_AAC, AAC_RATE, 2, 16, 24_000, 0)?;
        mft.SetInputType(0, &pcm, 0)?;
        mft.SetOutputType(0, &aac, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        let info = mft.GetOutputStreamInfo(0)?;
        let provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let out_size = info.cbSize.max(8192);
        let mut out = Vec::new();
        let bytes = (AAC_FRAME * 4) as u32;
        let tick = |n: usize| (n as i64 * AAC_FRAME as i64 * 10_000_000) / AAC_RATE as i64;
        for n in 0..chunks {
            let buffer = MFCreateMemoryBuffer(bytes)?;
            let mut dest = std::ptr::null_mut();
            buffer.Lock(&mut dest, None, None)?;
            std::ptr::write_bytes(dest, 0, bytes as usize);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(tick(n))?;
            sample.SetSampleDuration(tick(n + 1) - tick(n))?;
            mft.ProcessInput(0, &sample, 0)?;
            drain_encoder(&mft, provides, out_size, &mut out)?;
        }
        mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        drain_encoder(&mft, provides, out_size, &mut out)?;
        Ok(out)
    }
}

/// Calls `ProcessOutput` until the encoder needs more input, appending each access
/// unit's bytes to `out`.
unsafe fn drain_encoder(
    mft: &IMFTransform,
    provides: bool,
    out_size: u32,
    out: &mut Vec<Vec<u8>>,
) -> Result<()> {
    loop {
        let sample = if provides {
            None
        } else {
            let s = unsafe { MFCreateSample()? };
            unsafe { s.AddBuffer(&MFCreateMemoryBuffer(out_size)?)? };
            Some(s)
        };
        let mut buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let hr = unsafe { mft.ProcessOutput(0, &mut buf, &mut status) };
        // Take ownership back so both references are released whatever happened.
        let [b] = buf;
        let sample = std::mem::ManuallyDrop::into_inner(b.pSample);
        drop(std::mem::ManuallyDrop::into_inner(b.pEvents));
        match hr {
            Ok(()) => {
                if let Some(s) = sample {
                    out.push(with_bytes(&s, |b| b.to_vec())?);
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::Foundation::{E_NOTIMPL, E_UNEXPECTED};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::core::{BOOL, OutRef, Ref, implement};

    /// A source reader whose every `ReadSample` returns `flags` and no sample. After
    /// `limit` calls it fails, so a loop that ignores the flags ends instead of hanging
    /// the test; `calls` shows how many reads the loop made.
    #[implement(IMFSourceReader)]
    pub(crate) struct FakeReader {
        pub flags: u32,
        pub limit: u32,
        pub calls: Arc<AtomicU32>,
    }

    #[allow(non_snake_case)]
    impl IMFSourceReader_Impl for FakeReader_Impl {
        fn GetStreamSelection(&self, _: u32) -> Result<BOOL> {
            Err(E_NOTIMPL.into())
        }
        fn SetStreamSelection(&self, _: u32, _: BOOL) -> Result<()> {
            Ok(())
        }
        fn GetNativeMediaType(&self, _: u32, _: u32) -> Result<IMFMediaType> {
            Err(E_NOTIMPL.into())
        }
        fn GetCurrentMediaType(&self, _: u32) -> Result<IMFMediaType> {
            Err(E_NOTIMPL.into())
        }
        fn SetCurrentMediaType(&self, _: u32, _: *const u32, _: Ref<IMFMediaType>) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn SetCurrentPosition(&self, _: *const GUID, _: *const PROPVARIANT) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn ReadSample(
            &self,
            stream: u32,
            _: u32,
            index: *mut u32,
            flags: *mut u32,
            time: *mut i64,
            _: OutRef<IMFSample>,
        ) -> Result<()> {
            if self.calls.fetch_add(1, Ordering::SeqCst) >= self.limit {
                return Err(E_UNEXPECTED.into());
            }
            unsafe {
                if !index.is_null() {
                    *index = stream;
                }
                if !flags.is_null() {
                    *flags = self.flags;
                }
                if !time.is_null() {
                    *time = 0;
                }
            }
            Ok(())
        }
        fn Flush(&self, _: u32) -> Result<()> {
            Ok(())
        }
        fn GetServiceForStream(
            &self,
            _: u32,
            _: *const GUID,
            _: *const GUID,
            _: *mut *mut core::ffi::c_void,
        ) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetPresentationAttribute(&self, _: u32, _: *const GUID) -> Result<PROPVARIANT> {
            Err(E_NOTIMPL.into())
        }
    }

    /// The reader and its call counter.
    pub(crate) fn fake(flags: u32) -> (IMFSourceReader, impl Fn() -> u32) {
        let calls = Arc::new(AtomicU32::new(0));
        let reader: IMFSourceReader = FakeReader {
            flags,
            limit: 100,
            calls: calls.clone(),
        }
        .into();
        (reader, move || calls.load(Ordering::SeqCst))
    }

    #[test]
    fn mf_dlls_present_here() {
        assert!(require_dlls(MF_DLLS).is_ok());
        assert!(ensure_started().is_ok());
    }

    #[test]
    fn missing_dll_is_an_error_not_a_crash() {
        let e = require_dlls(&["mfplat.dll", "dejavu-no-such-dll.dll"]).expect_err("missing dll");
        // HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND)
        assert_eq!(e.code().0 as u32, 0x8007_007E);
        let text = hr_text(e);
        assert!(text.contains("dejavu-no-such-dll.dll"), "{text}");
        assert!(text.contains("Media Feature Pack"), "{text}");
    }

    #[test]
    fn read_sample_reader_error_is_an_error() {
        let (reader, calls) = fake(READER_ERROR);
        let e = read_sample(&reader, FIRST_VIDEO).err().expect("error flag");
        assert_eq!(e.code(), windows::Win32::Foundation::E_FAIL);
        assert!(hr_text(e).contains("MF_SOURCE_READERF_ERROR"));
        assert_eq!(calls(), 1);
    }

    #[test]
    fn read_samples_stops_on_reader_error() {
        // Error with no sample and no EOS: the loop used to read again forever.
        let (reader, calls) = fake(READER_ERROR);
        let mut seen = 0;
        let r = read_samples(&reader, FIRST_AUDIO, |_, _| {
            seen += 1;
            Ok(true)
        });
        assert_eq!(
            r.err().map(|e| e.code()),
            Some(windows::Win32::Foundation::E_FAIL)
        );
        assert_eq!((calls(), seen), (1, 0));
    }

    fn tone(hz: f64, amplitude: f64, rate: u32, frames: usize, channels: usize) -> Vec<f64> {
        (0..frames)
            .flat_map(|n| {
                let v = (std::f64::consts::TAU * hz * n as f64 / rate as f64).sin() * amplitude;
                std::iter::repeat_n(v, channels)
            })
            .collect()
    }

    fn pcm(v: &[f64]) -> Vec<i16> {
        v.iter().map(|x| *x as i16).collect()
    }

    #[test]
    fn tone_amplitude_reads_a_pure_tone() {
        let s = pcm(&tone(440.0, 327.0, 48_000, 48_000, 2));
        let a = tone_amplitude(&s, 2, 48_000, 440.0);
        assert!((a - 327.0 / 32768.0).abs() < 0.0002, "{a}");
    }

    #[test]
    fn tone_amplitude_ignores_loud_sound_elsewhere() {
        // A tone 30 dB under a ~1 kHz signal and broadband noise still reads at its level.
        let quiet = tone(440.0, 327.0, 44_100, 44_100, 1);
        let loud = tone(997.0, 10_000.0, 44_100, 44_100, 1);
        let mut seed = 1u32;
        let mixed: Vec<f64> = quiet
            .iter()
            .zip(&loud)
            .map(|(q, l)| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                q + l + (seed >> 16) as f64 / 65_536.0 * 2000.0 - 1000.0
            })
            .collect();
        let a = tone_amplitude(&pcm(&mixed), 1, 44_100, 440.0);
        assert!((a - 327.0 / 32768.0).abs() < 0.001, "{a}");
        let loud_only = tone_amplitude(&pcm(&loud), 1, 44_100, 440.0);
        assert!(loud_only < 0.0001, "{loud_only}");
    }

    #[test]
    fn tone_onset_reads_a_known_offset_under_a_louder_tone() {
        // A 100 ms 660 Hz burst under a steady marked 1 kHz tone at twice its peak (the
        // gated quiet-member sounds), in two copies whose bursts sit a known distance
        // apart: the difference of the two onsets is that distance.
        let with_burst = |at: usize| -> Vec<i16> {
            (0..2 * 48_000usize)
                .flat_map(|n| {
                    let loud = crate::testutil::tone_sample(1000.0, 327.0, n as u64, true);
                    let burst = if (at..at + 4_800).contains(&n) {
                        crate::testutil::tone_sample(660.0, 163.5, n as u64, false)
                    } else {
                        0
                    };
                    [loud + burst; 2]
                })
                .collect()
        };
        let (base, top) = tone_onset_ms(&with_burst(48_000), 2, 48_000, 660.0).expect("an onset");
        // The window starts up to 10 ms before the burst does.
        assert!((990.0..=1000.0).contains(&base), "{base}");
        assert!((top - 163.5 / 32768.0).abs() < 0.0005, "{top}");
        for (frames, ms) in [
            (0usize, 0.0),
            (48, 1.0),
            (144, 3.0),
            (336, 7.0),
            (593, 12.35),
        ] {
            let (moved, _) = tone_onset_ms(&with_burst(48_000 + frames), 2, 48_000, 660.0).unwrap();
            assert!(
                (moved - base - ms).abs() < 0.25,
                "{ms} ms apart reads {}",
                moved - base
            );
        }
        // No burst: what the louder tone leaks into the bin is far under the burst.
        let loud: Vec<i16> = (0..48_000u64)
            .flat_map(|n| [crate::testutil::tone_sample(1000.0, 327.0, n, true); 2])
            .collect();
        let leak = tone_onset_ms(&loud, 2, 48_000, 660.0).map_or(0.0, |(_, top)| top);
        assert!(leak < top / 10.0, "{leak}");
        assert_eq!(tone_onset_ms(&[], 2, 48_000, 660.0), None);
        assert_eq!(tone_onset_ms(&[0; 4_800], 2, 48_000, 660.0), None);
    }

    #[test]
    fn tone_amplitude_ignores_short_bursts_at_the_tone() {
        // A notification or a voice crossing 440 Hz for 200 ms of a 2 s capture is not
        // the steady test tone.
        let mut s = vec![0.0; 2 * 48_000];
        let burst = tone(440.0, 10_000.0, 48_000, 9_600, 2);
        s[48_000..48_000 + burst.len()].copy_from_slice(&burst);
        let a = tone_amplitude(&pcm(&s), 2, 48_000, 440.0);
        assert!(a < 0.0001, "{a}");
    }

    #[test]
    fn tone_amplitude_of_silence_and_nothing_is_zero() {
        assert_eq!(tone_amplitude(&vec![0; 9600], 2, 48_000, 440.0), 0.0);
        assert_eq!(tone_amplitude(&[], 2, 48_000, 440.0), 0.0);
    }

    #[test]
    fn read_samples_ends_on_eos() {
        let (reader, calls) = fake(EOS);
        assert!(read_samples(&reader, FIRST_AUDIO, |_, _| Ok(true)).is_ok());
        assert_eq!(calls(), 1);
    }
}
