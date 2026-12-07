//! NVIDIA's encoder through the NVENC SDK, for 8-bit AV1 recording.
//!
//! Why not the AV1 Media Foundation encoder NVIDIA also ships: with driver 621.47 (RTX
//! 5070 Ti) that MFT writes every frame below 1920x1088 as an override of a 1920x1088
//! sequence, which Media Foundation itself cannot read back (`MF_E_BUFFERTOOSMALL`).
//! OBS, Sunshine and FFmpeg's `av1_nvenc` talk to NVENC directly and set the encode
//! size (and the maximum size) to the real one; this module does the same. The
//! recorder still writes the segment with Media Foundation's MP4 sink, in pass-through.
//!
//! The DLL (`nvEncodeAPI64.dll`, installed with the driver) is loaded at run time from
//! System32, never linked: a PC without an NVIDIA driver just has no NVENC.
//! One frame at a time: `encode` maps the input, encodes and waits (with a deadline) for
//! the frame's completion event on the calling thread. No B-frames and no lookahead, so
//! every input gives its output at once.

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    unsafe_op_in_unsafe_fn,
    clippy::all,
    clippy::pedantic
)]
#[rustfmt::skip]
pub mod sys;

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, s, w};

use sys::*;

/// `NVENCAPI_STRUCT_VERSION(ver)` of the 12.0 header.
const fn struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

const FUNCTION_LIST_VER: u32 = struct_version(2);
const OPEN_SESSION_VER: u32 = struct_version(1);
const PRESET_CONFIG_VER: u32 = struct_version(4) | (1 << 31);
const CONFIG_VER: u32 = struct_version(8) | (1 << 31);
const INITIALIZE_PARAMS_VER: u32 = struct_version(5) | (1 << 31);
const REGISTER_RESOURCE_VER: u32 = struct_version(4);
const MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);
const CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
const PIC_PARAMS_VER: u32 = struct_version(6) | (1 << 31);
const LOCK_BITSTREAM_VER: u32 = struct_version(2);
const SEQUENCE_PARAM_PAYLOAD_VER: u32 = struct_version(1);
const EVENT_PARAMS_VER: u32 = struct_version(1);

/// `NV_ENC_CODEC_AV1_GUID`.
const CODEC_AV1: GUID = GUID {
    Data1: 0x0a35_2289,
    Data2: 0x0aa7,
    Data3: 0x4759,
    Data4: [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
};

/// `NV_ENC_PRESET_P4_GUID`: the middle preset, NVIDIA's default.
const PRESET_P4: GUID = GUID {
    Data1: 0x90a7_b826,
    Data2: 0xdf06,
    Data3: 0x4862,
    Data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
};

/// Longest wait for one encoded frame; well under the engine's 6 s op timeout. The
/// frame thread holds the sink lock while it waits, and a save waits on that lock.
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `NVENCAPI_MAJOR_VERSION << 4 | NVENCAPI_MINOR_VERSION`, the form
/// `NvEncodeAPIGetMaxSupportedVersion` reports.
const NEEDED_VERSION: u32 = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;

/// The loaded DLL and its function table, for the life of the process.
pub struct Api {
    fns: NV_ENCODE_API_FUNCTION_LIST,
    create: CreateInstance,
    _module: HMODULE,
}

type CreateInstance = unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;

impl Api {
    /// Asks the DLL for API 12.0 again before a session opens. Measured on driver
    /// 621.47 (2026-12-07): once one of NVIDIA's encoder MFTs ran in this process,
    /// opening a 12.0 session fails with NV_ENC_ERR_INVALID_VERSION until
    /// `NvEncodeAPICreateInstance` is called again; the DLL seems to keep its last
    /// caller's version process-wide. An MFT opening between this and the open could
    /// still win; the sink then records on the MFT, as with any refusal.
    fn reassert(&self) -> Result<(), String> {
        let mut fns = NV_ENCODE_API_FUNCTION_LIST {
            version: FUNCTION_LIST_VER,
            ..Default::default()
        };
        check(
            unsafe { (self.create)(&mut fns) },
            "NvEncodeAPICreateInstance",
        )
    }
}

// The table holds function pointers into a DLL that stays loaded for the process.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// The NVENC API, loaded once per process; `Err` says why there is none (no NVIDIA
/// driver, or one too old for API 12.0).
pub fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

fn load() -> Result<Api, String> {
    type MaxVersion = unsafe extern "C" fn(*mut u32) -> NVENCSTATUS;
    let module =
        unsafe { LoadLibraryExW(w!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|e| format!("no nvEncodeAPI64.dll ({})", e.message()))?;
    let max = unsafe { GetProcAddress(module, s!("NvEncodeAPIGetMaxSupportedVersion")) }
        .ok_or("nvEncodeAPI64.dll has no NvEncodeAPIGetMaxSupportedVersion")?;
    let create = unsafe { GetProcAddress(module, s!("NvEncodeAPICreateInstance")) }
        .ok_or("nvEncodeAPI64.dll has no NvEncodeAPICreateInstance")?;
    type Raw = unsafe extern "system" fn() -> isize;
    // The two exports have these signatures in nvEncodeAPI.h (NVENCAPI is __stdcall,
    // the only x64 convention).
    let (max, create) = unsafe {
        (
            std::mem::transmute::<Raw, MaxVersion>(max),
            std::mem::transmute::<Raw, CreateInstance>(create),
        )
    };
    let mut version = 0u32;
    check(
        unsafe { max(&mut version) },
        "NvEncodeAPIGetMaxSupportedVersion",
    )?;
    if version < NEEDED_VERSION {
        return Err(format!(
            "the driver's NVENC API is {}.{}, AV1 recording needs {}.{}",
            version >> 4,
            version & 0xf,
            NVENCAPI_MAJOR_VERSION,
            NVENCAPI_MINOR_VERSION
        ));
    }
    let mut fns = NV_ENCODE_API_FUNCTION_LIST {
        version: FUNCTION_LIST_VER,
        ..Default::default()
    };
    check(unsafe { create(&mut fns) }, "NvEncodeAPICreateInstance")?;
    Ok(Api {
        fns,
        create,
        _module: module,
    })
}

fn check(status: NVENCSTATUS, what: &str) -> Result<(), String> {
    if status == _NVENCSTATUS::NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(format!("{what} failed: NVENC status {status}"))
    }
}

/// Calls the table entry `$f`, which the driver always fills; a missing one is an error.
macro_rules! call {
    ($api:expr, $f:ident, $($arg:expr),* $(,)?) => {
        match $api.fns.$f {
            Some(f) => check(unsafe { f($($arg),*) }, stringify!($f)),
            None => Err(format!("NVENC has no {}", stringify!($f))),
        }
    };
}

/// One encoded frame: a temporal unit in low-overhead OBU format.
#[derive(Debug)]
pub struct Packet {
    pub data: Vec<u8>,
    /// A key frame (IDR): a sync sample in the MP4.
    pub key: bool,
}

/// Settings of one AV1 session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av1Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Constant bitrate in bits per second (`bitrate_for(quality)`, as the MFT path
    /// really encodes on NVIDIA, where quality mode is not taken).
    pub bitrate: u32,
}

/// An 8-bit AV1 session on one D3D11 device, with one registered B8G8R8A8 input
/// texture of the encode size. The caller copies each frame into `input()` and calls
/// `encode`; one thread at a time (the sink's lock).
pub struct Av1Encoder {
    api: &'static Api,
    encoder: *mut c_void,
    input: ID3D11Texture2D,
    /// The session's device, held for the session's life (NVENC keeps the raw pointer).
    /// Declared after `input`; `Drop` destroys the session before either goes.
    _device: ID3D11Device,
    registered: NV_ENC_REGISTERED_PTR,
    /// The input texture is NV12, not B8G8R8A8.
    nv12: bool,
    /// Signalled when a frame is encoded (async mode), so the wait has a deadline;
    /// registered with the session once `registered_event` is set.
    event: HANDLE,
    registered_event: bool,
    /// A frame missed its deadline: the session's state is unknown, every later
    /// `encode` fails (the engine rebuilds and opens a new one).
    stuck: bool,
    bitstream: NV_ENC_OUTPUT_PTR,
    settings: Av1Settings,
    sequence_header: Vec<u8>,
    frame: u32,
}

// The session is used under the sink's lock, one thread at a time; NVENC sessions are
// not tied to the thread that opened them.
unsafe impl Send for Av1Encoder {}

impl Av1Encoder {
    /// Opens a session on `device` at exactly `settings.width`x`settings.height`, the
    /// maximum size too, so the sequence header says what every frame is.
    pub fn open(device: &ID3D11Device, settings: Av1Settings) -> Result<Av1Encoder, String> {
        Self::open_as(device, settings, false)
    }

    /// `open` with an NV12 input texture instead of B8G8R8A8: the frame is already YUV
    /// (BT.709 video range), so NVENC converts nothing. The test fixtures use it.
    pub fn open_nv12(device: &ID3D11Device, settings: Av1Settings) -> Result<Av1Encoder, String> {
        Self::open_as(device, settings, true)
    }

    fn open_as(
        device: &ID3D11Device,
        settings: Av1Settings,
        nv12: bool,
    ) -> Result<Av1Encoder, String> {
        let api = api()?;
        if settings.width < 16 || settings.height < 16 || settings.fps == 0 {
            return Err(format!(
                "NVENC AV1 does not take {}x{} at {} fps",
                settings.width, settings.height, settings.fps
            ));
        }
        let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: OPEN_SESSION_VER,
            deviceType: _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
            device: device.as_raw(),
            apiVersion: NVENCAPI_VERSION,
            ..Default::default()
        };
        // Before the session, so nothing can fail between opening it and `Drop` owning it.
        if nv12 && (!settings.width.is_multiple_of(2) || !settings.height.is_multiple_of(2)) {
            return Err(format!(
                "NV12 needs an even size, not {}x{}",
                settings.width, settings.height
            ));
        }
        let format = if nv12 {
            DXGI_FORMAT_NV12
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        let input = texture(device, settings.width, settings.height, format)?;
        api.reassert()?;
        let mut encoder: *mut c_void = std::ptr::null_mut();
        if let Err(e) = call!(api, nvEncOpenEncodeSessionEx, &mut open, &mut encoder) {
            // The header: a failed open must still be destroyed (a session-cap refusal
            // would otherwise leak driver state on every engine rebuild).
            if !encoder.is_null() {
                let _ = call!(api, nvEncDestroyEncoder, encoder);
            }
            return Err(e);
        }
        // From here on `Drop` destroys what was made, a half-built session included.
        let mut enc = Av1Encoder {
            api,
            encoder,
            input,
            _device: device.clone(),
            nv12,
            registered: std::ptr::null_mut(),
            event: HANDLE::default(),
            registered_event: false,
            stuck: false,
            bitstream: std::ptr::null_mut(),
            settings,
            sequence_header: Vec::new(),
            frame: 0,
        };
        enc.initialize()?;
        Ok(enc)
    }

    fn initialize(&mut self) -> Result<(), String> {
        let api = self.api;
        let s = self.settings;
        let mut count = 0u32;
        call!(api, nvEncGetEncodeGUIDCount, self.encoder, &mut count)?;
        let mut guids = vec![GUID::default(); count as usize];
        let mut got = 0u32;
        call!(
            api,
            nvEncGetEncodeGUIDs,
            self.encoder,
            guids.as_mut_ptr(),
            count,
            &mut got
        )?;
        guids.truncate(got as usize);
        if !guids.iter().any(|g| same_guid(g, &CODEC_AV1)) {
            return Err("this GPU's NVENC has no AV1".into());
        }

        let mut preset = NV_ENC_PRESET_CONFIG {
            version: PRESET_CONFIG_VER,
            presetCfg: NV_ENC_CONFIG {
                version: CONFIG_VER,
                ..Default::default()
            },
            ..Default::default()
        };
        call!(
            api,
            nvEncGetEncodePresetConfigEx,
            self.encoder,
            CODEC_AV1,
            PRESET_P4,
            NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY,
            &mut preset
        )?;
        let mut config = preset.presetCfg;
        config.version = CONFIG_VER;
        // Keys only when asked (`force_idr`): at every segment's start and by the
        // recorder's KeyClock, at least once a second.
        config.gopLength = NVENC_INFINITE_GOPLENGTH;
        // No B-frames: frames come out in the order they go in.
        config.frameIntervalP = 1;
        let rc = &mut config.rcParams;
        rc.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
        rc.averageBitRate = s.bitrate;
        rc.maxBitRate = s.bitrate;
        rc.lookaheadDepth = 0;
        rc.set_enableLookahead(0);
        let av1 = unsafe { &mut config.encodeCodecConfig.av1Config };
        av1.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        // A sequence header in front of every key frame, as the MFT writes: any
        // fragment a reader starts at is decodable.
        av1.set_repeatSeqHdr(1);
        av1.set_disableSeqHdr(0);
        av1.set_outputAnnexBFormat(0);
        av1.set_chromaFormatIDC(1);
        av1.set_inputPixelBitDepthMinus8(0);
        av1.set_pixelBitDepthMinus8(0);
        // BT.709, video range: the tags the MFT path writes (`try_set_colour_tags`).
        av1.colorPrimaries = _NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
        av1.transferCharacteristics =
            _NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
        av1.matrixCoefficients = _NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
        av1.colorRange = 0;

        let mut init = NV_ENC_INITIALIZE_PARAMS {
            version: INITIALIZE_PARAMS_VER,
            encodeGUID: CODEC_AV1,
            presetGUID: PRESET_P4,
            encodeWidth: s.width,
            encodeHeight: s.height,
            darWidth: s.width,
            darHeight: s.height,
            frameRateNum: s.fps,
            frameRateDen: 1,
            // Async: each frame signals `event`, which `encode` waits on with a deadline.
            // (A non-blocking bitstream lock in sync mode fails with
            // NV_ENC_ERR_OUT_OF_MEMORY on driver 621.47.)
            enableEncodeAsync: 1,
            enablePTD: 1,
            encodeConfig: &mut config,
            // The cause of the MFT's unreadable small AV1: a larger maximum makes the
            // sequence header say the maximum and every frame an override.
            maxEncodeWidth: s.width,
            maxEncodeHeight: s.height,
            tuningInfo: NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY,
            bufferFormat: self.buffer_format(),
            ..Default::default()
        };
        self.event = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("NVENC completion event: {}", e.message()))?;
        let mut event = NV_ENC_EVENT_PARAMS {
            version: EVENT_PARAMS_VER,
            completionEvent: self.event.0,
            ..Default::default()
        };
        call!(api, nvEncInitializeEncoder, self.encoder, &mut init)?;
        call!(api, nvEncRegisterAsyncEvent, self.encoder, &mut event)?;
        self.registered_event = true;

        let mut register = NV_ENC_REGISTER_RESOURCE {
            version: REGISTER_RESOURCE_VER,
            resourceType: _NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
            width: s.width,
            height: s.height,
            pitch: 0,
            resourceToRegister: self.input.as_raw(),
            bufferFormat: self.buffer_format(),
            bufferUsage: _NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE,
            ..Default::default()
        };
        call!(api, nvEncRegisterResource, self.encoder, &mut register)?;
        self.registered = register.registeredResource;

        let mut out = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        call!(api, nvEncCreateBitstreamBuffer, self.encoder, &mut out)?;
        self.bitstream = out.bitstreamBuffer;

        let mut buf = vec![0u8; 1024];
        let mut size = 0u32;
        let mut payload = NV_ENC_SEQUENCE_PARAM_PAYLOAD {
            version: SEQUENCE_PARAM_PAYLOAD_VER,
            inBufferSize: buf.len() as u32,
            spsppsBuffer: buf.as_mut_ptr().cast(),
            outSPSPPSPayloadSize: &mut size,
            ..Default::default()
        };
        call!(api, nvEncGetSequenceParams, self.encoder, &mut payload)?;
        buf.truncate(size as usize);
        self.sequence_header = buf;
        Ok(())
    }

    fn buffer_format(&self) -> NV_ENC_BUFFER_FORMAT {
        if self.nv12 {
            _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12
        } else {
            _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB
        }
    }

    /// The texture (encode size; B8G8R8A8, or NV12 from `open_nv12`) the next `encode`
    /// reads.
    pub fn input(&self) -> &ID3D11Texture2D {
        &self.input
    }

    pub fn settings(&self) -> Av1Settings {
        self.settings
    }

    /// The session's sequence header OBU(s), as NVENC reports them: what `av1C` and
    /// the MP4 sink's media type carry.
    pub fn sequence_header(&self) -> &[u8] {
        &self.sequence_header
    }

    /// Encodes what `input()` holds now. `force_idr`: this frame is a key frame (with
    /// a sequence header in front). `time` is any increasing stamp in 100 ns units.
    pub fn encode(&mut self, force_idr: bool, time: i64) -> Result<Packet, String> {
        if self.stuck {
            return Err("NVENC session stuck after a missed frame".into());
        }
        let api = self.api;
        let mut map = NV_ENC_MAP_INPUT_RESOURCE {
            version: MAP_INPUT_RESOURCE_VER,
            registeredResource: self.registered,
            ..Default::default()
        };
        call!(api, nvEncMapInputResource, self.encoder, &mut map)?;
        let result = self.encode_mapped(map.mappedResource, map.mappedBufferFmt, force_idr, time);
        let unmapped = call!(
            api,
            nvEncUnmapInputResource,
            self.encoder,
            map.mappedResource
        );
        let packet = result?;
        unmapped?;
        Ok(packet)
    }

    fn encode_mapped(
        &mut self,
        mapped: NV_ENC_INPUT_PTR,
        format: NV_ENC_BUFFER_FORMAT,
        force_idr: bool,
        time: i64,
    ) -> Result<Packet, String> {
        let api = self.api;
        let s = self.settings;
        let flags = if force_idr {
            _NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR
                | _NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
        } else {
            0
        };
        let mut pic = NV_ENC_PIC_PARAMS {
            version: PIC_PARAMS_VER,
            inputWidth: s.width,
            inputHeight: s.height,
            inputPitch: 0,
            encodePicFlags: flags as u32,
            frameIdx: self.frame,
            inputTimeStamp: time.max(0) as u64,
            inputBuffer: mapped,
            outputBitstream: self.bitstream,
            bufferFmt: format,
            pictureStruct: _NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME,
            completionEvent: self.event.0,
            ..Default::default()
        };
        call!(api, nvEncEncodePicture, self.encoder, &mut pic)?;
        self.frame = self.frame.wrapping_add(1);
        let waited = unsafe { WaitForSingleObject(self.event, LOCK_TIMEOUT.as_millis() as u32) };
        if waited != WAIT_OBJECT_0 {
            self.stuck = true;
            return Err(format!(
                "NVENC frame not done within {} ms",
                LOCK_TIMEOUT.as_millis()
            ));
        }
        let lock = self.lock_bitstream()?;
        let data = if lock.bitstreamBufferPtr.is_null() || lock.bitstreamSizeInBytes == 0 {
            Vec::new()
        } else {
            unsafe {
                std::slice::from_raw_parts(
                    lock.bitstreamBufferPtr.cast::<u8>(),
                    lock.bitstreamSizeInBytes as usize,
                )
            }
            .to_vec()
        };
        // Only an IDR is a random-access point; an intra-only frame is not.
        let key = lock.pictureType == _NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR;
        call!(api, nvEncUnlockBitstream, self.encoder, self.bitstream)?;
        if data.is_empty() {
            return Err("NVENC returned an empty frame".into());
        }
        Ok(Packet { data, key })
    }

    /// Locks the output of a frame whose completion event fired: it is done, so the
    /// lock does not wait.
    fn lock_bitstream(&mut self) -> Result<NV_ENC_LOCK_BITSTREAM, String> {
        let mut lock = NV_ENC_LOCK_BITSTREAM {
            version: LOCK_BITSTREAM_VER,
            outputBitstream: self.bitstream,
            ..Default::default()
        };
        call!(self.api, nvEncLockBitstream, self.encoder, &mut lock)?;
        Ok(lock)
    }
}

impl Drop for Av1Encoder {
    fn drop(&mut self) {
        let api = self.api;
        if !self.bitstream.is_null() {
            let _ = call!(
                api,
                nvEncDestroyBitstreamBuffer,
                self.encoder,
                self.bitstream
            );
        }
        if !self.registered.is_null() {
            let _ = call!(api, nvEncUnregisterResource, self.encoder, self.registered);
        }
        if self.registered_event {
            let mut event = NV_ENC_EVENT_PARAMS {
                version: EVENT_PARAMS_VER,
                completionEvent: self.event.0,
                ..Default::default()
            };
            let _ = call!(api, nvEncUnregisterAsyncEvent, self.encoder, &mut event);
        }
        if !self.encoder.is_null() {
            let _ = call!(api, nvEncDestroyEncoder, self.encoder);
        }
        if !self.event.is_invalid() {
            let _ = unsafe { CloseHandle(self.event) };
        }
    }
}

fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.Data1 == b.Data1 && a.Data2 == b.Data2 && a.Data3 == b.Data3 && a.Data4 == b.Data4
}

/// The input texture: B8G8R8A8 (NVENC's ARGB, byte order B, G, R, A) or NV12, the
/// encode size, a render target as NVENC's D3D11 input wants.
fn texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .map_err(|e| format!("NVENC input texture: {}", e.message()))?;
    tex.ok_or_else(|| "NVENC input texture: none".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_versions_match_the_12_0_header() {
        // NVENCAPI_STRUCT_VERSION(ver) = 12 | ver << 16 | 7 << 28.
        assert_eq!(struct_version(1), 0x7001_000c);
        assert_eq!(FUNCTION_LIST_VER, 0x7002_000c);
        assert_eq!(INITIALIZE_PARAMS_VER, 0xf005_000c);
        assert_eq!(CONFIG_VER, 0xf008_000c);
        assert_eq!(PIC_PARAMS_VER, 0xf006_000c);
        assert_eq!(NEEDED_VERSION, 0xc0);
    }

    #[test]
    fn guid_compare() {
        assert!(same_guid(&CODEC_AV1, &CODEC_AV1));
        assert!(!same_guid(&CODEC_AV1, &PRESET_P4));
    }
}
