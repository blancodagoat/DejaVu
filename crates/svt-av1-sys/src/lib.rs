//! Raw FFI for SVT-AV1's encoder, built from the pinned `third_party/SVT-AV1` submodule and
//! linked statically (`/MT`).
//!
//! Every declaration is copied from the pinned tag's `Source/API/EbSvtAv1.h`, `EbSvtAv1Enc.h`,
//! `EbSvtAv1Formats.h` and `EbSvtAv1ErrorCodes.h`. C enums are plain integer aliases with
//! constants, so a value the library writes that Rust doesn't know is never undefined behaviour.
//! Struct layouts are checked against the C compiler by the layout test (`tests/svt.rs`), which
//! compares every `size_of` and `offset_of!` with `probe/layout.c`.
//!
//! The safe wrapper lives in `dejavu-win` (`svt.rs`).

#![allow(non_camel_case_types, non_upper_case_globals)]

use std::ffi::{c_char, c_int, c_void};

/// The pinned SVT-AV1 release tag. The startup log and About show it.
pub const SVT_TAG: &str = "v4.3.0";

/// Whether this build of SVT-AV1 has its x86 assembly (built with NASM). A C-only build is
/// several times slower.
pub const HAS_ASM: bool = option_env!("SVT_AV1_SYS_ASM").is_some();

// ---- EbSvtAv1.h ----

pub type EbAv1PictureType = u32;
pub const EB_AV1_INTER_PICTURE: EbAv1PictureType = 0;
pub const EB_AV1_ALT_REF_PICTURE: EbAv1PictureType = 1;
pub const EB_AV1_INTRA_ONLY_PICTURE: EbAv1PictureType = 2;
pub const EB_AV1_KEY_PICTURE: EbAv1PictureType = 3;
pub const EB_AV1_NON_REF_PICTURE: EbAv1PictureType = 4;
pub const EB_AV1_FW_KEY_PICTURE: EbAv1PictureType = 5;
pub const EB_AV1_SHOW_EXISTING_PICTURE: EbAv1PictureType = 6;
pub const EB_AV1_SWITCH_PICTURE: EbAv1PictureType = 7;
pub const EB_AV1_INVALID_PICTURE: EbAv1PictureType = 0xFF;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbBufferHeaderType {
    pub size: u32,
    pub p_buffer: *mut u8,
    pub n_filled_len: u32,
    pub n_alloc_len: u32,
    pub p_app_private: *mut c_void,
    pub wrapper_ptr: *mut c_void,
    pub n_tick_count: u32,
    pub dts: i64,
    pub pts: i64,
    pub temporal_layer_index: u8,
    pub qp: u32,
    pub avg_qp: u32,
    pub pic_type: EbAv1PictureType,
    pub luma_sse: u64,
    pub cr_sse: u64,
    pub cb_sse: u64,
    pub flags: u32,
    pub luma_ssim: f64,
    pub cr_ssim: f64,
    pub cb_ssim: f64,
    /// `struct SvtMetadataArray*`; opaque here.
    pub metadata: *mut c_void,
}

impl EbBufferHeaderType {
    /// An all-zero header with `size` set, as the C API expects before use.
    pub fn zeroed() -> Self {
        // SAFETY: every field is an integer, float or raw pointer, for which all-zero is valid.
        let mut h: Self = unsafe { std::mem::zeroed() };
        h.size = std::mem::size_of::<Self>() as u32;
        h
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct EbComponentType {
    pub size: u32,
    pub p_component_private: *mut c_void,
    pub p_application_private: *mut c_void,
}

pub type EbErrorType = i32;
pub const EB_ErrorNone: EbErrorType = 0;
pub const EB_DecUnsupportedBitstream: EbErrorType = 0x4000_1000;
pub const EB_DecNoOutputPicture: EbErrorType = 0x4000_1004;
pub const EB_DecDecodingError: EbErrorType = 0x4000_1008;
pub const EB_Corrupt_Frame: EbErrorType = 0x4000_100C;
pub const EB_ErrorInsufficientResources: EbErrorType = 0x8000_1000_u32 as i32;
pub const EB_ErrorUndefined: EbErrorType = 0x8000_1001_u32 as i32;
pub const EB_ErrorInvalidComponent: EbErrorType = 0x8000_1004_u32 as i32;
pub const EB_ErrorBadParameter: EbErrorType = 0x8000_1005_u32 as i32;
pub const EB_ErrorDestroyThreadFailed: EbErrorType = 0x8000_2012_u32 as i32;
pub const EB_ErrorSemaphoreUnresponsive: EbErrorType = 0x8000_2021_u32 as i32;
pub const EB_ErrorDestroySemaphoreFailed: EbErrorType = 0x8000_2022_u32 as i32;
pub const EB_ErrorCreateMutexFailed: EbErrorType = 0x8000_2030_u32 as i32;
pub const EB_ErrorMutexUnresponsive: EbErrorType = 0x8000_2031_u32 as i32;
pub const EB_ErrorDestroyMutexFailed: EbErrorType = 0x8000_2032_u32 as i32;
pub const EB_NoErrorEmptyQueue: EbErrorType = 0x8000_2033_u32 as i32;
pub const EB_NoErrorFifoShutdown: EbErrorType = 0x8000_2034_u32 as i32;
pub const EB_NoErrorFrameSkipped: EbErrorType = 0x8000_2035_u32 as i32;
pub const EB_ErrorMax: EbErrorType = 0x7FFF_FFFF;

pub type EbAv1SeqProfile = u32;
pub const MAIN_PROFILE: EbAv1SeqProfile = 0;
pub const HIGH_PROFILE: EbAv1SeqProfile = 1;
pub const PROFESSIONAL_PROFILE: EbAv1SeqProfile = 2;

/// One input picture: plane pointers and strides (in pixels).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbSvtIOFormat {
    pub luma: *mut u8,
    pub cb: *mut u8,
    pub cr: *mut u8,
    pub y_stride: u32,
    pub cr_stride: u32,
    pub cb_stride: u32,
}

pub type EbCpuFlags = u64;

// ---- EbSvtAv1Formats.h ----

pub type EbColorPrimaries = u32;
pub const EB_CICP_CP_BT_709: EbColorPrimaries = 1;
pub const EB_CICP_CP_UNSPECIFIED: EbColorPrimaries = 2;
pub const EB_CICP_CP_BT_601: EbColorPrimaries = 6;
pub const EB_CICP_CP_BT_2020: EbColorPrimaries = 9;

pub type EbTransferCharacteristics = u32;
pub const EB_CICP_TC_BT_709: EbTransferCharacteristics = 1;
pub const EB_CICP_TC_UNSPECIFIED: EbTransferCharacteristics = 2;
pub const EB_CICP_TC_BT_601: EbTransferCharacteristics = 6;
pub const EB_CICP_TC_SRGB: EbTransferCharacteristics = 13;
pub const EB_CICP_TC_SMPTE_2084: EbTransferCharacteristics = 16;

pub type EbMatrixCoefficients = u32;
pub const EB_CICP_MC_IDENTITY: EbMatrixCoefficients = 0;
pub const EB_CICP_MC_BT_709: EbMatrixCoefficients = 1;
pub const EB_CICP_MC_UNSPECIFIED: EbMatrixCoefficients = 2;
pub const EB_CICP_MC_BT_601: EbMatrixCoefficients = 6;
pub const EB_CICP_MC_BT_2020_NCL: EbMatrixCoefficients = 9;

pub type EbColorRange = u32;
pub const EB_CR_STUDIO_RANGE: EbColorRange = 0;
pub const EB_CR_FULL_RANGE: EbColorRange = 1;

pub type EbBitDepth = u32;
pub const EB_EIGHT_BIT: EbBitDepth = 8;
pub const EB_TEN_BIT: EbBitDepth = 10;

pub type EbColorFormat = u32;
pub const EB_YUV400: EbColorFormat = 0;
pub const EB_YUV420: EbColorFormat = 1;
pub const EB_YUV422: EbColorFormat = 2;
pub const EB_YUV444: EbColorFormat = 3;

pub type EbChromaSamplePosition = u32;
pub const EB_CSP_UNKNOWN: EbChromaSamplePosition = 0;
pub const EB_CSP_VERTICAL: EbChromaSamplePosition = 1;
pub const EB_CSP_COLOCATED: EbChromaSamplePosition = 2;

// ---- EbSvtAv1Enc.h ----

pub const EB_BUFFERFLAG_EOS: u32 = 0x0000_0001;
pub const EB_BUFFERFLAG_SHOW_EXT: u32 = 0x0000_0002;
pub const EB_BUFFERFLAG_HAS_TD: u32 = 0x0000_0004;
pub const EB_BUFFERFLAG_IS_ALT_REF: u32 = 0x0000_0008;
pub const EB_BUFFERFLAG_ERROR_MASK: u32 = 0xFFFF_FFF0;

pub type PredStructure = u32;
pub const ALL_INTRA: PredStructure = 0;
pub const LOW_DELAY: PredStructure = 1;
pub const RANDOM_ACCESS: PredStructure = 2;

pub type SvtAv1IntraRefreshType = u32;
pub const SVT_AV1_FWDKF_REFRESH: SvtAv1IntraRefreshType = 1;
pub const SVT_AV1_KF_REFRESH: SvtAv1IntraRefreshType = 2;

pub type EbSFrameMode = u32;

/// `SvtAv1RcMode`; the config field itself is a `u8`.
pub const SVT_AV1_RC_MODE_CQP_OR_CRF: u8 = 0;
pub const SVT_AV1_RC_MODE_VBR: u8 = 1;
pub const SVT_AV1_RC_MODE_CBR: u8 = 2;

/// `SVT_AV1_FRAME_UPDATE_TYPES`, the length of `lambda_scale_factors`.
pub const SVT_AV1_FRAME_UPDATE_TYPES: usize = 7;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbContentLightLevel {
    pub max_cll: u16,
    pub max_fall: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbSvtAv1ChromaPoints {
    pub x: u16,
    pub y: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbSvtAv1MasteringDisplayInfo {
    pub r: EbSvtAv1ChromaPoints,
    pub g: EbSvtAv1ChromaPoints,
    pub b: EbSvtAv1ChromaPoints,
    pub white_point: EbSvtAv1ChromaPoints,
    pub max_luma: u32,
    pub min_luma: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SvtAv1FixedBuf {
    pub buf: *mut c_void,
    pub sz: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SvtAv1FrameScaleEvts {
    pub evt_num: u32,
    pub start_frame_nums: *mut u64,
    pub resize_kf_denoms: *mut u32,
    pub resize_denoms: *mut u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SvtAv1SFramePositions {
    pub sframe_num: u32,
    pub sframe_posis: *mut u64,
    pub sframe_qp_num: u32,
    pub sframe_qps: *mut u8,
    pub sframe_qp_offsets: *mut i8,
}

/// Length of the reserved tail of `EbSvtAv1EncConfiguration`, as the pinned header computes it:
/// `128 - sizeof(PredStructure) + sizeof(uint8_t) - sizeof(int) - sizeof(bool)
///  - 2 * sizeof(uint32_t) - sizeof(bool) - 4 * sizeof(uint8_t)`.
pub const ENC_CONFIG_PADDING: usize = 128 - 4 + 1 - 4 - 1 - 8 - 1 - 4;

/// The encoder configuration. `svt_av1_enc_init_handle` fills it with defaults; change only the
/// fields you need and pass it to `svt_av1_enc_set_parameter`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EbSvtAv1EncConfiguration {
    pub enc_mode: i8,
    pub intra_period_length: i32,
    pub intra_refresh_type: SvtAv1IntraRefreshType,
    pub hierarchical_levels: u32,
    pub pred_structure: PredStructure,
    pub source_width: u32,
    pub source_height: u32,
    pub forced_max_frame_width: u32,
    pub forced_max_frame_height: u32,
    pub frame_rate_numerator: u32,
    pub frame_rate_denominator: u32,
    pub encoder_bit_depth: u32,
    pub encoder_color_format: EbColorFormat,
    pub profile: EbAv1SeqProfile,
    pub tier: u32,
    pub level: u32,
    pub color_primaries: EbColorPrimaries,
    pub transfer_characteristics: EbTransferCharacteristics,
    pub matrix_coefficients: EbMatrixCoefficients,
    pub color_range: EbColorRange,
    pub mastering_display: EbSvtAv1MasteringDisplayInfo,
    pub content_light_level: EbContentLightLevel,
    pub chroma_sample_position: EbChromaSamplePosition,
    pub rate_control_mode: u8,
    pub qp: u32,
    pub use_qp_file: bool,
    pub target_bit_rate: u32,
    pub max_bit_rate: u32,
    pub max_qp_allowed: u32,
    pub min_qp_allowed: u32,
    pub vbr_min_section_pct: u32,
    pub vbr_max_section_pct: u32,
    pub under_shoot_pct: u32,
    pub over_shoot_pct: u32,
    pub mbr_over_shoot_pct: u32,
    pub starting_buffer_level_ms: i64,
    pub optimal_buffer_level_ms: i64,
    pub maximum_buffer_size_ms: i64,
    pub rc_stats_buffer: SvtAv1FixedBuf,
    pub pass: c_int,
    pub use_fixed_qindex_offsets: u8,
    pub qindex_offsets: [i32; 6],
    pub key_frame_chroma_qindex_offset: i32,
    pub key_frame_qindex_offset: i32,
    pub chroma_qindex_offsets: [i32; 6],
    pub luma_y_dc_qindex_offset: i32,
    pub chroma_u_dc_qindex_offset: i32,
    pub chroma_u_ac_qindex_offset: i32,
    pub chroma_v_dc_qindex_offset: i32,
    pub chroma_v_ac_qindex_offset: i32,
    pub enable_dlf_flag: u8,
    pub film_grain_denoise_strength: u32,
    pub film_grain_denoise_apply: u8,
    pub cdef_level: c_int,
    pub enable_restoration_filtering: c_int,
    pub enable_mfmv: c_int,
    pub scene_change_detection: u32,
    pub tile_columns: i32,
    pub tile_rows: i32,
    pub look_ahead_distance: u32,
    pub recode_loop: u32,
    pub screen_content_mode: u32,
    pub aq_mode: u8,
    pub enable_tf: u8,
    pub enable_overlays: bool,
    pub tune: u8,
    pub superres_mode: u8,
    pub superres_denom: u8,
    pub superres_kf_denom: u8,
    pub superres_qthres: u8,
    pub superres_kf_qthres: u8,
    pub superres_auto_search_type: u8,
    pub fast_decode: u8,
    pub sframe_dist: i32,
    pub sframe_mode: EbSFrameMode,
    /// Levels 1 to 6 (0 = chosen from the core count), not a thread count.
    pub level_of_parallelism: u32,
    pub use_cpu_flags: EbCpuFlags,
    pub stat_report: u32,
    pub recon_enabled: bool,
    pub force_key_frames: bool,
    pub multiply_keyint: bool,
    pub resize_mode: u8,
    pub resize_denom: u8,
    pub resize_kf_denom: u8,
    pub enable_qm: bool,
    pub min_qm_level: u8,
    pub max_qm_level: u8,
    pub gop_constraint_rc: bool,
    pub lambda_scale_factors: [i32; SVT_AV1_FRAME_UPDATE_TYPES],
    pub enable_dg: bool,
    pub startup_mg_size: u8,
    pub startup_qp_offset: i8,
    pub frame_scale_evts: SvtAv1FrameScaleEvts,
    pub enable_roi_map: bool,
    pub tf_strength: u8,
    /// `AomFilmGrain*`; opaque here.
    pub fgs_table: *mut c_void,
    pub enable_variance_boost: bool,
    pub variance_boost_strength: u8,
    pub variance_octile: u8,
    pub sharpness: i8,
    pub variance_boost_curve: u8,
    pub luminance_qp_bias: u8,
    pub lossless: bool,
    pub avif: bool,
    pub min_chroma_qm_level: u8,
    pub max_chroma_qm_level: u8,
    pub rtc: bool,
    pub qp_scale_compress_strength: u8,
    pub sframe_posi: SvtAv1SFramePositions,
    pub sframe_qp: u8,
    pub sframe_qp_offset: i8,
    pub adaptive_film_grain: bool,
    pub max_tx_size: u8,
    pub extended_crf_qindex_offset: u8,
    pub ac_bias: f64,
    pub hbd_mds: c_int,
    pub enable_tf_key: bool,
    pub max_intra_bitrate_pct: u32,
    pub max_inter_bitrate_pct: u32,
    pub enable_intrabc: bool,
    pub max_managed_refs: u8,
    pub max_hierarchical_levels: u8,
    pub max_allowed_consecutive_frames_skips: u8,
    pub fast_decode_user_opts: u8,
    pub padding: [u8; ENC_CONFIG_PADDING],
}

impl EbSvtAv1EncConfiguration {
    /// An all-zero configuration, to hand to `svt_av1_enc_init_handle`, which overwrites it with
    /// the library defaults.
    pub fn zeroed() -> Self {
        // SAFETY: every field is an integer, bool, float, raw pointer or an array or struct of
        // those, for which all-zero is valid.
        unsafe { std::mem::zeroed() }
    }
}

// Linked by build.rs (`static=SvtAv1Enc`).
unsafe extern "C" {
    pub fn svt_av1_get_version() -> *const c_char;

    pub fn svt_av1_enc_init_handle(
        p_handle: *mut *mut EbComponentType,
        config_ptr: *mut EbSvtAv1EncConfiguration,
    ) -> EbErrorType;

    pub fn svt_av1_enc_set_parameter(
        svt_enc_component: *mut EbComponentType,
        p_component_parameter_structure: *mut EbSvtAv1EncConfiguration,
    ) -> EbErrorType;

    pub fn svt_av1_enc_init(svt_enc_component: *mut EbComponentType) -> EbErrorType;

    pub fn svt_av1_enc_stream_header(
        svt_enc_component: *mut EbComponentType,
        output_stream_ptr: *mut *mut EbBufferHeaderType,
    ) -> EbErrorType;

    pub fn svt_av1_enc_stream_header_release(
        stream_header_ptr: *mut EbBufferHeaderType,
    ) -> EbErrorType;

    pub fn svt_av1_enc_send_picture(
        svt_enc_component: *mut EbComponentType,
        p_buffer: *mut EbBufferHeaderType,
    ) -> EbErrorType;

    /// With `pic_send_done = 1` (after the EOS buffer was sent) it blocks until a packet is
    /// ready; with 0 it returns `EB_NoErrorEmptyQueue` when none is.
    pub fn svt_av1_enc_get_packet(
        svt_enc_component: *mut EbComponentType,
        p_buffer: *mut *mut EbBufferHeaderType,
        pic_send_done: u8,
    ) -> EbErrorType;

    pub fn svt_av1_enc_release_out_buffer(p_buffer: *mut *mut EbBufferHeaderType);

    pub fn svt_av1_enc_deinit(svt_enc_component: *mut EbComponentType) -> EbErrorType;

    pub fn svt_av1_enc_deinit_handle(svt_enc_component: *mut EbComponentType) -> EbErrorType;
}

/// The C side of the layout check (`probe/layout.c`). Test support only.
#[doc(hidden)]
pub mod layout {
    use std::ffi::{CStr, c_char};

    #[repr(C)]
    struct SvtLayoutEntry {
        type_name: *const c_char,
        field: *const c_char,
        value: usize,
    }

    unsafe extern "C" {
        static svt_layout: [SvtLayoutEntry; 0];
        static svt_layout_len: usize;
    }

    /// Every `(struct, field, value)` the C compiler reports; `field` is empty for `sizeof`.
    pub fn entries() -> Vec<(String, String, usize)> {
        // SAFETY: `svt_layout` is a const array of `svt_layout_len` entries whose strings are
        // NUL-terminated literals, defined in probe/layout.c and never written.
        unsafe {
            let base = (&raw const svt_layout).cast::<SvtLayoutEntry>();
            std::slice::from_raw_parts(base, svt_layout_len)
                .iter()
                .map(|e| {
                    (
                        CStr::from_ptr(e.type_name).to_string_lossy().into_owned(),
                        CStr::from_ptr(e.field).to_string_lossy().into_owned(),
                        e.value,
                    )
                })
                .collect()
        }
    }
}
