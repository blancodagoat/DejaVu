//! SVT-AV1 smoke test and struct layout check. CPU only, not gated (about a second).
//! `speed_1080p` is gated (`--ignored`): it is CPU-heavy and measures throughput.

use std::ffi::CStr;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::time::Instant;

use svt_av1_sys::*;

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;

/// Reads one leb128 value; returns (value, bytes used).
fn leb128(b: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, byte) in b.iter().take(8).enumerate() {
        v |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// Walks a buffer as a sequence of sized OBUs and returns their types. Fails on a set forbidden
/// bit, a missing size field, a reserved type, or an OBU that runs past the end.
fn obu_types(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let mut types = Vec::new();
    while !b.is_empty() {
        let h = b[0];
        if h & 0x80 != 0 {
            return Err(format!("forbidden bit set in OBU header {h:#04x}"));
        }
        let ty = (h >> 3) & 0x0f;
        let ext = (h >> 2) & 1 == 1;
        let has_size = (h >> 1) & 1 == 1;
        if !has_size {
            return Err(format!("OBU type {ty} without obu_has_size_field"));
        }
        let mut at = 1 + usize::from(ext);
        let (size, n) = leb128(b.get(at..).unwrap_or(&[])).ok_or("bad leb128 size")?;
        at += n;
        let end = at + size as usize;
        if end > b.len() {
            return Err(format!(
                "OBU type {ty} of {size} bytes runs past the buffer"
            ));
        }
        if !matches!(ty, 1..=8 | 15) {
            return Err(format!("reserved OBU type {ty}"));
        }
        types.push(ty);
        b = &b[end..];
    }
    Ok(types)
}

/// One I420 frame of the moving-square pattern: grey (or, with `detail`, a panning noise texture)
/// with a 32x32 white square that moves 4 px right and 2 px down per frame.
struct Frame {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

fn square_frame(w: usize, h: usize, n: usize, detail: bool) -> Frame {
    let mut y = vec![96u8; w * h];
    if detail {
        // A hashed texture that pans 3 px per frame: far harder to code than flat grey.
        for row in 0..h {
            for col in 0..w {
                let x = (col + n * 3) as u32;
                let mut v = x.wrapping_mul(0x9E37_79B9) ^ (row as u32).wrapping_mul(0x85EB_CA6B);
                v ^= v >> 15;
                y[row * w + col] = 40 + (v % 160) as u8;
            }
        }
    }
    let (sx, sy) = ((n * 4) % (w - 32), (n * 2) % (h - 32));
    for row in sy..sy + 32 {
        y[row * w + sx..row * w + sx + 32].fill(235);
    }
    Frame {
        y,
        u: vec![128; w * h / 4],
        v: vec![128; w * h / 4],
    }
}

struct Encoded {
    header: Vec<u8>,
    /// (data, pic_type, flags)
    packets: Vec<(Vec<u8>, EbAv1PictureType, u32)>,
}

struct Knobs {
    w: u32,
    h: u32,
    frames: usize,
    preset: i8,
    crf: u32,
    keyint: i32,
    lp: u32,
    detail: bool,
}

/// Pulls packets until the queue is empty (`done = 0`) or EOS; returns whether EOS came.
///
/// # Safety
/// `handle` is an initialised encoder.
unsafe fn drain(
    handle: *mut EbComponentType,
    done: u8,
    packets: &mut Vec<(Vec<u8>, u32, u32)>,
) -> bool {
    loop {
        let mut pkt: *mut EbBufferHeaderType = ptr::null_mut();
        let r = unsafe { svt_av1_enc_get_packet(handle, &mut pkt, done) };
        if r == EB_NoErrorEmptyQueue {
            return false;
        }
        assert_eq!(r, EB_ErrorNone, "get_packet failed");
        let p = unsafe { &*pkt };
        assert_eq!(p.flags & EB_BUFFERFLAG_ERROR_MASK, 0, "packet error flags");
        let eos = p.flags & EB_BUFFERFLAG_EOS != 0;
        if p.n_filled_len > 0 {
            let data = unsafe { std::slice::from_raw_parts(p.p_buffer, p.n_filled_len as usize) };
            packets.push((data.to_vec(), p.pic_type, p.flags));
        }
        unsafe { svt_av1_enc_release_out_buffer(&mut pkt) };
        if eos {
            return true;
        }
    }
}

/// Encodes `k.frames` frames of the pattern and drains every packet.
fn encode(k: &Knobs) -> Encoded {
    let (w, h) = (k.w, k.h);
    unsafe {
        let mut handle: *mut EbComponentType = ptr::null_mut();
        let mut cfg = EbSvtAv1EncConfiguration::zeroed();
        assert_eq!(svt_av1_enc_init_handle(&mut handle, &mut cfg), EB_ErrorNone);
        assert!(!handle.is_null());
        cfg.enc_mode = k.preset;
        cfg.source_width = w;
        cfg.source_height = h;
        cfg.frame_rate_numerator = 30;
        cfg.frame_rate_denominator = 1;
        cfg.encoder_bit_depth = 8;
        cfg.rate_control_mode = SVT_AV1_RC_MODE_CQP_OR_CRF;
        cfg.qp = k.crf;
        cfg.intra_period_length = k.keyint;
        cfg.level_of_parallelism = k.lp;
        assert_eq!(svt_av1_enc_set_parameter(handle, &mut cfg), EB_ErrorNone);
        assert_eq!(svt_av1_enc_init(handle), EB_ErrorNone);

        let mut hdr: *mut EbBufferHeaderType = ptr::null_mut();
        assert_eq!(svt_av1_enc_stream_header(handle, &mut hdr), EB_ErrorNone);
        let header =
            std::slice::from_raw_parts((*hdr).p_buffer, (*hdr).n_filled_len as usize).to_vec();
        assert_eq!(svt_av1_enc_stream_header_release(hdr), EB_ErrorNone);

        let mut packets = Vec::new();
        for n in 0..k.frames {
            let mut f = square_frame(w as usize, h as usize, n, k.detail);
            let mut io = EbSvtIOFormat {
                luma: f.y.as_mut_ptr(),
                cb: f.u.as_mut_ptr(),
                cr: f.v.as_mut_ptr(),
                y_stride: w,
                cb_stride: w / 2,
                cr_stride: w / 2,
            };
            let mut input = EbBufferHeaderType::zeroed();
            input.p_buffer = (&raw mut io).cast();
            input.n_filled_len = w * h * 3 / 2;
            input.pts = n as i64;
            input.pic_type = EB_AV1_INVALID_PICTURE;
            // SVT copies the picture into its own buffers during send_picture.
            assert_eq!(svt_av1_enc_send_picture(handle, &mut input), EB_ErrorNone);
            drain(handle, 0, &mut packets);
        }
        let mut eos = EbBufferHeaderType::zeroed();
        eos.flags = EB_BUFFERFLAG_EOS;
        eos.pic_type = EB_AV1_INVALID_PICTURE;
        assert_eq!(svt_av1_enc_send_picture(handle, &mut eos), EB_ErrorNone);
        while !drain(handle, 1, &mut packets) {}

        assert_eq!(svt_av1_enc_deinit(handle), EB_ErrorNone);
        assert_eq!(svt_av1_enc_deinit_handle(handle), EB_ErrorNone);
        Encoded { header, packets }
    }
}

#[test]
fn version_is_the_pinned_tag() {
    let v = unsafe { CStr::from_ptr(svt_av1_get_version()) }
        .to_string_lossy()
        .into_owned();
    println!("svt_av1_get_version = {v}, asm = {HAS_ASM}");
    assert!(v.starts_with(SVT_TAG), "{v} is not {SVT_TAG}");
    let manifest = include_str!("../Cargo.toml");
    assert!(
        manifest.contains(&format!("tag = \"{SVT_TAG}\"")),
        "Cargo.toml metadata tag"
    );
}

#[test]
fn encodes_320x192() {
    let e = encode(&Knobs {
        w: 320,
        h: 192,
        frames: 30,
        preset: 8,
        crf: 35,
        keyint: 29,
        lp: 1,
        detail: false,
    });
    assert!(!e.header.is_empty());
    let types = obu_types(&e.header).expect("stream header parses");
    assert_eq!(
        types[0], OBU_SEQUENCE_HEADER,
        "stream header starts with a sequence header"
    );

    assert!(
        e.packets.len() >= 30,
        "{} packets for 30 frames",
        e.packets.len()
    );
    assert_eq!(
        e.packets[0].1, EB_AV1_KEY_PICTURE,
        "first packet is a key frame"
    );
    let mut with_td = 0;
    for (i, (data, _, _)) in e.packets.iter().enumerate() {
        let t = obu_types(data).unwrap_or_else(|err| panic!("packet {i}: {err}"));
        if t.first() == Some(&OBU_TEMPORAL_DELIMITER) {
            with_td += 1;
        }
    }
    println!(
        "{} packets, {} start with a temporal delimiter, {} bytes total",
        e.packets.len(),
        with_td,
        e.packets.iter().map(|p| p.0.len()).sum::<usize>()
    );
}

/// The Rust declarations, as `(struct, field, value)` with `field` empty for `size_of`.
fn rust_layout() -> Vec<(&'static str, &'static str, usize)> {
    macro_rules! size {
        ($t:ident) => {
            (stringify!($t), "", size_of::<$t>())
        };
    }
    macro_rules! field {
        ($t:ident, $f:ident) => {
            (stringify!($t), stringify!($f), offset_of!($t, $f))
        };
    }
    vec![
        size!(EbComponentType),
        field!(EbComponentType, size),
        field!(EbComponentType, p_component_private),
        field!(EbComponentType, p_application_private),
        size!(EbBufferHeaderType),
        field!(EbBufferHeaderType, size),
        field!(EbBufferHeaderType, p_buffer),
        field!(EbBufferHeaderType, n_filled_len),
        field!(EbBufferHeaderType, n_alloc_len),
        field!(EbBufferHeaderType, p_app_private),
        field!(EbBufferHeaderType, wrapper_ptr),
        field!(EbBufferHeaderType, n_tick_count),
        field!(EbBufferHeaderType, dts),
        field!(EbBufferHeaderType, pts),
        field!(EbBufferHeaderType, temporal_layer_index),
        field!(EbBufferHeaderType, qp),
        field!(EbBufferHeaderType, avg_qp),
        field!(EbBufferHeaderType, pic_type),
        field!(EbBufferHeaderType, luma_sse),
        field!(EbBufferHeaderType, cr_sse),
        field!(EbBufferHeaderType, cb_sse),
        field!(EbBufferHeaderType, flags),
        field!(EbBufferHeaderType, luma_ssim),
        field!(EbBufferHeaderType, cr_ssim),
        field!(EbBufferHeaderType, cb_ssim),
        field!(EbBufferHeaderType, metadata),
        size!(EbSvtIOFormat),
        field!(EbSvtIOFormat, luma),
        field!(EbSvtIOFormat, cb),
        field!(EbSvtIOFormat, cr),
        field!(EbSvtIOFormat, y_stride),
        field!(EbSvtIOFormat, cr_stride),
        field!(EbSvtIOFormat, cb_stride),
        size!(SvtAv1FixedBuf),
        field!(SvtAv1FixedBuf, buf),
        field!(SvtAv1FixedBuf, sz),
        size!(SvtAv1FrameScaleEvts),
        field!(SvtAv1FrameScaleEvts, evt_num),
        field!(SvtAv1FrameScaleEvts, start_frame_nums),
        field!(SvtAv1FrameScaleEvts, resize_kf_denoms),
        field!(SvtAv1FrameScaleEvts, resize_denoms),
        size!(SvtAv1SFramePositions),
        field!(SvtAv1SFramePositions, sframe_num),
        field!(SvtAv1SFramePositions, sframe_posis),
        field!(SvtAv1SFramePositions, sframe_qp_num),
        field!(SvtAv1SFramePositions, sframe_qps),
        field!(SvtAv1SFramePositions, sframe_qp_offsets),
        size!(EbContentLightLevel),
        field!(EbContentLightLevel, max_cll),
        field!(EbContentLightLevel, max_fall),
        size!(EbSvtAv1ChromaPoints),
        field!(EbSvtAv1ChromaPoints, x),
        field!(EbSvtAv1ChromaPoints, y),
        size!(EbSvtAv1MasteringDisplayInfo),
        field!(EbSvtAv1MasteringDisplayInfo, r),
        field!(EbSvtAv1MasteringDisplayInfo, g),
        field!(EbSvtAv1MasteringDisplayInfo, b),
        field!(EbSvtAv1MasteringDisplayInfo, white_point),
        field!(EbSvtAv1MasteringDisplayInfo, max_luma),
        field!(EbSvtAv1MasteringDisplayInfo, min_luma),
        size!(EbSvtAv1EncConfiguration),
        field!(EbSvtAv1EncConfiguration, enc_mode),
        field!(EbSvtAv1EncConfiguration, intra_period_length),
        field!(EbSvtAv1EncConfiguration, intra_refresh_type),
        field!(EbSvtAv1EncConfiguration, hierarchical_levels),
        field!(EbSvtAv1EncConfiguration, pred_structure),
        field!(EbSvtAv1EncConfiguration, source_width),
        field!(EbSvtAv1EncConfiguration, source_height),
        field!(EbSvtAv1EncConfiguration, forced_max_frame_width),
        field!(EbSvtAv1EncConfiguration, forced_max_frame_height),
        field!(EbSvtAv1EncConfiguration, frame_rate_numerator),
        field!(EbSvtAv1EncConfiguration, frame_rate_denominator),
        field!(EbSvtAv1EncConfiguration, encoder_bit_depth),
        field!(EbSvtAv1EncConfiguration, encoder_color_format),
        field!(EbSvtAv1EncConfiguration, profile),
        field!(EbSvtAv1EncConfiguration, tier),
        field!(EbSvtAv1EncConfiguration, level),
        field!(EbSvtAv1EncConfiguration, color_primaries),
        field!(EbSvtAv1EncConfiguration, transfer_characteristics),
        field!(EbSvtAv1EncConfiguration, matrix_coefficients),
        field!(EbSvtAv1EncConfiguration, color_range),
        field!(EbSvtAv1EncConfiguration, mastering_display),
        field!(EbSvtAv1EncConfiguration, content_light_level),
        field!(EbSvtAv1EncConfiguration, chroma_sample_position),
        field!(EbSvtAv1EncConfiguration, rate_control_mode),
        field!(EbSvtAv1EncConfiguration, qp),
        field!(EbSvtAv1EncConfiguration, use_qp_file),
        field!(EbSvtAv1EncConfiguration, target_bit_rate),
        field!(EbSvtAv1EncConfiguration, max_bit_rate),
        field!(EbSvtAv1EncConfiguration, max_qp_allowed),
        field!(EbSvtAv1EncConfiguration, min_qp_allowed),
        field!(EbSvtAv1EncConfiguration, vbr_min_section_pct),
        field!(EbSvtAv1EncConfiguration, vbr_max_section_pct),
        field!(EbSvtAv1EncConfiguration, under_shoot_pct),
        field!(EbSvtAv1EncConfiguration, over_shoot_pct),
        field!(EbSvtAv1EncConfiguration, mbr_over_shoot_pct),
        field!(EbSvtAv1EncConfiguration, starting_buffer_level_ms),
        field!(EbSvtAv1EncConfiguration, optimal_buffer_level_ms),
        field!(EbSvtAv1EncConfiguration, maximum_buffer_size_ms),
        field!(EbSvtAv1EncConfiguration, rc_stats_buffer),
        field!(EbSvtAv1EncConfiguration, pass),
        field!(EbSvtAv1EncConfiguration, use_fixed_qindex_offsets),
        field!(EbSvtAv1EncConfiguration, qindex_offsets),
        field!(EbSvtAv1EncConfiguration, key_frame_chroma_qindex_offset),
        field!(EbSvtAv1EncConfiguration, key_frame_qindex_offset),
        field!(EbSvtAv1EncConfiguration, chroma_qindex_offsets),
        field!(EbSvtAv1EncConfiguration, luma_y_dc_qindex_offset),
        field!(EbSvtAv1EncConfiguration, chroma_u_dc_qindex_offset),
        field!(EbSvtAv1EncConfiguration, chroma_u_ac_qindex_offset),
        field!(EbSvtAv1EncConfiguration, chroma_v_dc_qindex_offset),
        field!(EbSvtAv1EncConfiguration, chroma_v_ac_qindex_offset),
        field!(EbSvtAv1EncConfiguration, enable_dlf_flag),
        field!(EbSvtAv1EncConfiguration, film_grain_denoise_strength),
        field!(EbSvtAv1EncConfiguration, film_grain_denoise_apply),
        field!(EbSvtAv1EncConfiguration, cdef_level),
        field!(EbSvtAv1EncConfiguration, enable_restoration_filtering),
        field!(EbSvtAv1EncConfiguration, enable_mfmv),
        field!(EbSvtAv1EncConfiguration, scene_change_detection),
        field!(EbSvtAv1EncConfiguration, tile_columns),
        field!(EbSvtAv1EncConfiguration, tile_rows),
        field!(EbSvtAv1EncConfiguration, look_ahead_distance),
        field!(EbSvtAv1EncConfiguration, recode_loop),
        field!(EbSvtAv1EncConfiguration, screen_content_mode),
        field!(EbSvtAv1EncConfiguration, aq_mode),
        field!(EbSvtAv1EncConfiguration, enable_tf),
        field!(EbSvtAv1EncConfiguration, enable_overlays),
        field!(EbSvtAv1EncConfiguration, tune),
        field!(EbSvtAv1EncConfiguration, superres_mode),
        field!(EbSvtAv1EncConfiguration, superres_denom),
        field!(EbSvtAv1EncConfiguration, superres_kf_denom),
        field!(EbSvtAv1EncConfiguration, superres_qthres),
        field!(EbSvtAv1EncConfiguration, superres_kf_qthres),
        field!(EbSvtAv1EncConfiguration, superres_auto_search_type),
        field!(EbSvtAv1EncConfiguration, fast_decode),
        field!(EbSvtAv1EncConfiguration, sframe_dist),
        field!(EbSvtAv1EncConfiguration, sframe_mode),
        field!(EbSvtAv1EncConfiguration, level_of_parallelism),
        field!(EbSvtAv1EncConfiguration, use_cpu_flags),
        field!(EbSvtAv1EncConfiguration, stat_report),
        field!(EbSvtAv1EncConfiguration, recon_enabled),
        field!(EbSvtAv1EncConfiguration, force_key_frames),
        field!(EbSvtAv1EncConfiguration, multiply_keyint),
        field!(EbSvtAv1EncConfiguration, resize_mode),
        field!(EbSvtAv1EncConfiguration, resize_denom),
        field!(EbSvtAv1EncConfiguration, resize_kf_denom),
        field!(EbSvtAv1EncConfiguration, enable_qm),
        field!(EbSvtAv1EncConfiguration, min_qm_level),
        field!(EbSvtAv1EncConfiguration, max_qm_level),
        field!(EbSvtAv1EncConfiguration, gop_constraint_rc),
        field!(EbSvtAv1EncConfiguration, lambda_scale_factors),
        field!(EbSvtAv1EncConfiguration, enable_dg),
        field!(EbSvtAv1EncConfiguration, startup_mg_size),
        field!(EbSvtAv1EncConfiguration, startup_qp_offset),
        field!(EbSvtAv1EncConfiguration, frame_scale_evts),
        field!(EbSvtAv1EncConfiguration, enable_roi_map),
        field!(EbSvtAv1EncConfiguration, tf_strength),
        field!(EbSvtAv1EncConfiguration, fgs_table),
        field!(EbSvtAv1EncConfiguration, enable_variance_boost),
        field!(EbSvtAv1EncConfiguration, variance_boost_strength),
        field!(EbSvtAv1EncConfiguration, variance_octile),
        field!(EbSvtAv1EncConfiguration, sharpness),
        field!(EbSvtAv1EncConfiguration, variance_boost_curve),
        field!(EbSvtAv1EncConfiguration, luminance_qp_bias),
        field!(EbSvtAv1EncConfiguration, lossless),
        field!(EbSvtAv1EncConfiguration, avif),
        field!(EbSvtAv1EncConfiguration, min_chroma_qm_level),
        field!(EbSvtAv1EncConfiguration, max_chroma_qm_level),
        field!(EbSvtAv1EncConfiguration, rtc),
        field!(EbSvtAv1EncConfiguration, qp_scale_compress_strength),
        field!(EbSvtAv1EncConfiguration, sframe_posi),
        field!(EbSvtAv1EncConfiguration, sframe_qp),
        field!(EbSvtAv1EncConfiguration, sframe_qp_offset),
        field!(EbSvtAv1EncConfiguration, adaptive_film_grain),
        field!(EbSvtAv1EncConfiguration, max_tx_size),
        field!(EbSvtAv1EncConfiguration, extended_crf_qindex_offset),
        field!(EbSvtAv1EncConfiguration, ac_bias),
        field!(EbSvtAv1EncConfiguration, hbd_mds),
        field!(EbSvtAv1EncConfiguration, enable_tf_key),
        field!(EbSvtAv1EncConfiguration, max_intra_bitrate_pct),
        field!(EbSvtAv1EncConfiguration, max_inter_bitrate_pct),
        field!(EbSvtAv1EncConfiguration, enable_intrabc),
        field!(EbSvtAv1EncConfiguration, max_managed_refs),
        field!(EbSvtAv1EncConfiguration, max_hierarchical_levels),
        field!(
            EbSvtAv1EncConfiguration,
            max_allowed_consecutive_frames_skips
        ),
        field!(EbSvtAv1EncConfiguration, fast_decode_user_opts),
        field!(EbSvtAv1EncConfiguration, padding),
    ]
}

#[test]
fn layout_matches_the_pinned_headers() {
    let c = svt_av1_sys::layout::entries();
    let rust = rust_layout();
    let mut bad = Vec::new();
    for (t, f, v) in &rust {
        match c.iter().find(|(ct, cf, _)| ct == t && cf == f) {
            Some((_, _, cv)) if cv == v => {}
            Some((_, _, cv)) => bad.push(format!("{t}.{f}: C {cv}, Rust {v}")),
            None => bad.push(format!("{t}.{f}: not in probe/layout.c")),
        }
    }
    for (ct, cf, _) in &c {
        if !rust.iter().any(|(t, f, _)| t == ct && f == cf) {
            bad.push(format!(
                "{ct}.{cf}: in probe/layout.c but not checked in Rust"
            ));
        }
    }
    assert!(bad.is_empty(), "layout drift:\n{}", bad.join("\n"));
    assert_eq!(c.len(), rust.len());
}

/// Throughput at 1080p, preset 4, CRF 32 (plan Task 1 step 4). CPU-heavy: take the GPU lock.
/// `SVT_LP` overrides the parallelism level (1 to 6; the default, half the logical CPUs, is
/// capped at 6 by the library). The flat pattern is trivial to code, so its fps is an upper
/// bound; `SVT_PATTERN=detail` gives a harder one.
#[test]
#[ignore]
fn speed_1080p() {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2) as u32;
    let lp = std::env::var("SVT_LP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or((logical / 2).max(1));
    // SVT_PATTERN=detail swaps the flat background for a panning noise texture.
    let detail = std::env::var("SVT_PATTERN").as_deref() == Ok("detail");
    let frames = 120;
    let t = Instant::now();
    let e = encode(&Knobs {
        w: 1920,
        h: 1080,
        frames,
        preset: 4,
        crf: 32,
        keyint: 119,
        lp,
        detail,
    });
    let secs = t.elapsed().as_secs_f64();
    let fps = frames as f64 / secs;
    println!(
        "1080p p4 crf32 lp={lp} asm={HAS_ASM} detail={detail}: {frames} frames in {secs:.2} s = {fps:.1} fps, {} bytes",
        e.packets.iter().map(|p| p.0.len()).sum::<usize>()
    );
    assert!(e.packets.len() >= frames);
    if HAS_ASM {
        assert!(fps >= 17.0, "{fps:.1} fps is below the 17 fps gate");
    }
}
