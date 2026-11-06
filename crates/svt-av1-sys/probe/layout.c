/* Struct layout probe for svt-av1-sys.
 *
 * Compiled against the pinned SVT-AV1 headers. The Rust FFI declares the same structs by hand;
 * a test compares every sizeof and offsetof below with Rust's size_of / offset_of, so any drift
 * from the pinned headers fails `cargo test` instead of silently corrupting encoder settings.
 *
 * The list covers every struct the FFI declares and every one of their fields. Keep it in step
 * with the `layout_list!` table in tests/svt.rs. */
#include <stddef.h>

#include "EbSvtAv1Enc.h"

typedef struct SvtLayoutEntry {
    const char* type_name; /* struct name */
    const char* field;     /* field name, or "" for the struct's sizeof */
    size_t      value;     /* sizeof or offsetof */
} SvtLayoutEntry;

#define S(T, N) {N, "", sizeof(T)},
#define F(T, N, f) {N, #f, offsetof(T, f)},

#define SVT_LAYOUT_LIST \
    S(EbComponentType, "EbComponentType") \
    F(EbComponentType, "EbComponentType", size) \
    F(EbComponentType, "EbComponentType", p_component_private) \
    F(EbComponentType, "EbComponentType", p_application_private) \
    S(EbBufferHeaderType, "EbBufferHeaderType") \
    F(EbBufferHeaderType, "EbBufferHeaderType", size) \
    F(EbBufferHeaderType, "EbBufferHeaderType", p_buffer) \
    F(EbBufferHeaderType, "EbBufferHeaderType", n_filled_len) \
    F(EbBufferHeaderType, "EbBufferHeaderType", n_alloc_len) \
    F(EbBufferHeaderType, "EbBufferHeaderType", p_app_private) \
    F(EbBufferHeaderType, "EbBufferHeaderType", wrapper_ptr) \
    F(EbBufferHeaderType, "EbBufferHeaderType", n_tick_count) \
    F(EbBufferHeaderType, "EbBufferHeaderType", dts) \
    F(EbBufferHeaderType, "EbBufferHeaderType", pts) \
    F(EbBufferHeaderType, "EbBufferHeaderType", temporal_layer_index) \
    F(EbBufferHeaderType, "EbBufferHeaderType", qp) \
    F(EbBufferHeaderType, "EbBufferHeaderType", avg_qp) \
    F(EbBufferHeaderType, "EbBufferHeaderType", pic_type) \
    F(EbBufferHeaderType, "EbBufferHeaderType", luma_sse) \
    F(EbBufferHeaderType, "EbBufferHeaderType", cr_sse) \
    F(EbBufferHeaderType, "EbBufferHeaderType", cb_sse) \
    F(EbBufferHeaderType, "EbBufferHeaderType", flags) \
    F(EbBufferHeaderType, "EbBufferHeaderType", luma_ssim) \
    F(EbBufferHeaderType, "EbBufferHeaderType", cr_ssim) \
    F(EbBufferHeaderType, "EbBufferHeaderType", cb_ssim) \
    F(EbBufferHeaderType, "EbBufferHeaderType", metadata) \
    S(EbSvtIOFormat, "EbSvtIOFormat") \
    F(EbSvtIOFormat, "EbSvtIOFormat", luma) \
    F(EbSvtIOFormat, "EbSvtIOFormat", cb) \
    F(EbSvtIOFormat, "EbSvtIOFormat", cr) \
    F(EbSvtIOFormat, "EbSvtIOFormat", y_stride) \
    F(EbSvtIOFormat, "EbSvtIOFormat", cr_stride) \
    F(EbSvtIOFormat, "EbSvtIOFormat", cb_stride) \
    S(SvtAv1FixedBuf, "SvtAv1FixedBuf") \
    F(SvtAv1FixedBuf, "SvtAv1FixedBuf", buf) \
    F(SvtAv1FixedBuf, "SvtAv1FixedBuf", sz) \
    S(SvtAv1FrameScaleEvts, "SvtAv1FrameScaleEvts") \
    F(SvtAv1FrameScaleEvts, "SvtAv1FrameScaleEvts", evt_num) \
    F(SvtAv1FrameScaleEvts, "SvtAv1FrameScaleEvts", start_frame_nums) \
    F(SvtAv1FrameScaleEvts, "SvtAv1FrameScaleEvts", resize_kf_denoms) \
    F(SvtAv1FrameScaleEvts, "SvtAv1FrameScaleEvts", resize_denoms) \
    S(SvtAv1SFramePositions, "SvtAv1SFramePositions") \
    F(SvtAv1SFramePositions, "SvtAv1SFramePositions", sframe_num) \
    F(SvtAv1SFramePositions, "SvtAv1SFramePositions", sframe_posis) \
    F(SvtAv1SFramePositions, "SvtAv1SFramePositions", sframe_qp_num) \
    F(SvtAv1SFramePositions, "SvtAv1SFramePositions", sframe_qps) \
    F(SvtAv1SFramePositions, "SvtAv1SFramePositions", sframe_qp_offsets) \
    S(struct EbContentLightLevel, "EbContentLightLevel") \
    F(struct EbContentLightLevel, "EbContentLightLevel", max_cll) \
    F(struct EbContentLightLevel, "EbContentLightLevel", max_fall) \
    S(struct EbSvtAv1ChromaPoints, "EbSvtAv1ChromaPoints") \
    F(struct EbSvtAv1ChromaPoints, "EbSvtAv1ChromaPoints", x) \
    F(struct EbSvtAv1ChromaPoints, "EbSvtAv1ChromaPoints", y) \
    S(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo") \
    F(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo", r) \
    F(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo", g) \
    F(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo", b) \
    F(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo", white_point) \
    F(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo", max_luma) \
    F(struct EbSvtAv1MasteringDisplayInfo, "EbSvtAv1MasteringDisplayInfo", min_luma) \
    S(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration") \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enc_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", intra_period_length) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", intra_refresh_type) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", hierarchical_levels) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", pred_structure) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", source_width) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", source_height) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", forced_max_frame_width) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", forced_max_frame_height) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", frame_rate_numerator) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", frame_rate_denominator) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", encoder_bit_depth) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", encoder_color_format) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", profile) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", tier) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", color_primaries) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", transfer_characteristics) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", matrix_coefficients) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", color_range) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", mastering_display) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", content_light_level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", chroma_sample_position) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", rate_control_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", qp) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", use_qp_file) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", target_bit_rate) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_bit_rate) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_qp_allowed) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", min_qp_allowed) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", vbr_min_section_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", vbr_max_section_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", under_shoot_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", over_shoot_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", mbr_over_shoot_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", starting_buffer_level_ms) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", optimal_buffer_level_ms) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", maximum_buffer_size_ms) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", rc_stats_buffer) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", pass) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", use_fixed_qindex_offsets) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", qindex_offsets) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", key_frame_chroma_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", key_frame_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", chroma_qindex_offsets) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", luma_y_dc_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", chroma_u_dc_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", chroma_u_ac_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", chroma_v_dc_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", chroma_v_ac_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_dlf_flag) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", film_grain_denoise_strength) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", film_grain_denoise_apply) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", cdef_level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_restoration_filtering) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_mfmv) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", scene_change_detection) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", tile_columns) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", tile_rows) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", look_ahead_distance) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", recode_loop) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", screen_content_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", aq_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_tf) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_overlays) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", tune) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", superres_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", superres_denom) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", superres_kf_denom) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", superres_qthres) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", superres_kf_qthres) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", superres_auto_search_type) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", fast_decode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", sframe_dist) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", sframe_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", level_of_parallelism) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", use_cpu_flags) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", stat_report) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", recon_enabled) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", force_key_frames) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", multiply_keyint) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", resize_mode) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", resize_denom) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", resize_kf_denom) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_qm) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", min_qm_level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_qm_level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", gop_constraint_rc) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", lambda_scale_factors) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_dg) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", startup_mg_size) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", startup_qp_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", frame_scale_evts) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_roi_map) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", tf_strength) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", fgs_table) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_variance_boost) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", variance_boost_strength) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", variance_octile) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", sharpness) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", variance_boost_curve) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", luminance_qp_bias) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", lossless) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", avif) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", min_chroma_qm_level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_chroma_qm_level) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", rtc) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", qp_scale_compress_strength) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", sframe_posi) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", sframe_qp) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", sframe_qp_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", adaptive_film_grain) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_tx_size) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", extended_crf_qindex_offset) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", ac_bias) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", hbd_mds) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_tf_key) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_intra_bitrate_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_inter_bitrate_pct) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", enable_intrabc) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_managed_refs) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_hierarchical_levels) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", max_allowed_consecutive_frames_skips) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", fast_decode_user_opts) \
    F(EbSvtAv1EncConfiguration, "EbSvtAv1EncConfiguration", padding)

const SvtLayoutEntry svt_layout[] = {SVT_LAYOUT_LIST};
const size_t         svt_layout_len = sizeof(svt_layout) / sizeof(svt_layout[0]);
