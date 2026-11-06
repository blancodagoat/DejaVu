//! A safe wrapper around the statically linked SVT-AV1 encoder: 8-bit I420 in, AV1
//! temporal units out.
//!
//! The encoder copies each picture on `send`, so a `Frame` is only borrowed. Packets come
//! out in presentation order (hidden alt-ref frames travel inside the next shown frame's
//! temporal unit), one per frame, so an MP4 needs no `ctts`.

use std::ptr;

use svt_av1_sys::*;

/// The SVT-AV1 release linked in, for About.
pub use svt_av1_sys::SVT_TAG;

pub use dejavu_core::mp4::Colour;

use crate::frames::Frame;

/// The highest `level_of_parallelism` SVT-AV1 4.x accepts.
pub const MAX_PARALLELISM: u32 = 6;

/// BT.709 limited range: what a source without `colr` gets, since the recordings that
/// lack the tag are the same pixels as the ones that carry it.
pub const BT709_LIMITED: Colour = Colour {
    primaries: 1,
    transfer: 1,
    matrix: 1,
    full_range: false,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rc {
    /// Constant rate factor: `qp`.
    Crf(u8),
    /// Variable bitrate, in kbit/s.
    Vbr { kbps: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SvtParams {
    pub width: u32,
    pub height: u32,
    /// The nominal frame rate, for rate control only; packets keep the source pts.
    pub fps_num: u32,
    pub fps_den: u32,
    pub preset: u8,
    pub rc: Rc,
    /// Frames from one key frame to the next (closed GOP).
    pub keyint_frames: u32,
    pub threads: u32,
    pub colour: Colour,
}

/// One temporal unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub data: Vec<u8>,
    /// The pts the frame was sent with (100 ns for the shrink).
    pub pts: i64,
    pub key: bool,
}

pub struct SvtEncoder {
    handle: *mut EbComponentType,
    header: Vec<u8>,
    width: u32,
    height: u32,
    /// `svt_av1_enc_init` succeeded, so `svt_av1_enc_deinit` is owed.
    inited: bool,
}

// The handle is only used through `&mut self` (or `&self` for the header copy), and SVT
// allows its API to be called from any one thread at a time.
unsafe impl Send for SvtEncoder {}

fn check(func: &str, r: EbErrorType) -> Result<(), String> {
    if r == EB_ErrorNone {
        Ok(())
    } else {
        Err(format!("SVT-AV1 {func}: 0x{:08X}", r as u32))
    }
}

impl SvtEncoder {
    pub fn new(p: &SvtParams) -> Result<SvtEncoder, String> {
        if p.width == 0 || p.height == 0 || p.fps_num == 0 || p.fps_den == 0 {
            return Err("SVT-AV1: bad frame size or rate".into());
        }
        let mut enc = SvtEncoder {
            handle: ptr::null_mut(),
            header: Vec::new(),
            width: p.width,
            height: p.height,
            inited: false,
        };
        let mut cfg = EbSvtAv1EncConfiguration::zeroed();
        unsafe {
            check(
                "svt_av1_enc_init_handle",
                svt_av1_enc_init_handle(&mut enc.handle, &mut cfg),
            )?;
        }
        if enc.handle.is_null() {
            return Err("SVT-AV1 svt_av1_enc_init_handle: null handle".into());
        }
        cfg.enc_mode = p.preset as i8;
        cfg.source_width = p.width;
        cfg.source_height = p.height;
        cfg.frame_rate_numerator = p.fps_num;
        cfg.frame_rate_denominator = p.fps_den;
        cfg.encoder_bit_depth = 8;
        cfg.encoder_color_format = EB_YUV420;
        match p.rc {
            Rc::Crf(crf) => {
                cfg.rate_control_mode = SVT_AV1_RC_MODE_CQP_OR_CRF;
                cfg.qp = crf as u32;
            }
            Rc::Vbr { kbps } => {
                cfg.rate_control_mode = SVT_AV1_RC_MODE_VBR;
                cfg.target_bit_rate = kbps.saturating_mul(1000);
            }
        }
        cfg.intra_period_length = p.keyint_frames.max(1) as i32 - 1;
        cfg.intra_refresh_type = SVT_AV1_KF_REFRESH;
        // SVT 4 has no thread count: `level_of_parallelism` is a level from 1 (fewest
        // threads) to 6, and 0 is "all cores". The thread budget maps onto it, capped.
        cfg.level_of_parallelism = p.threads.clamp(1, MAX_PARALLELISM);
        cfg.color_primaries = p.colour.primaries as u32;
        cfg.transfer_characteristics = p.colour.transfer as u32;
        cfg.matrix_coefficients = p.colour.matrix as u32;
        cfg.color_range = if p.colour.full_range {
            EB_CR_FULL_RANGE
        } else {
            EB_CR_STUDIO_RANGE
        };
        unsafe {
            check(
                "svt_av1_enc_set_parameter",
                svt_av1_enc_set_parameter(enc.handle, &mut cfg),
            )?;
            check("svt_av1_enc_init", svt_av1_enc_init(enc.handle))?;
            enc.inited = true;
            let mut hdr: *mut EbBufferHeaderType = ptr::null_mut();
            check(
                "svt_av1_enc_stream_header",
                svt_av1_enc_stream_header(enc.handle, &mut hdr),
            )?;
            if hdr.is_null() {
                return Err("SVT-AV1 svt_av1_enc_stream_header: null buffer".into());
            }
            let h = &*hdr;
            if !h.p_buffer.is_null() {
                enc.header =
                    std::slice::from_raw_parts(h.p_buffer, h.n_filled_len as usize).to_vec();
            }
            check(
                "svt_av1_enc_stream_header_release",
                svt_av1_enc_stream_header_release(hdr),
            )?;
        }
        if enc.header.is_empty() {
            return Err("SVT-AV1 svt_av1_enc_stream_header: empty".into());
        }
        Ok(enc)
    }

    /// The OBUs of the stream header (a sequence header), for `av1C`.
    pub fn sequence_header(&self) -> &[u8] {
        &self.header
    }

    /// Sends one picture and returns the packets that are ready.
    pub fn send(&mut self, f: &Frame) -> Result<Vec<Packet>, String> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if f.width != self.width
            || f.height != self.height
            || f.y.len() != w * h
            || f.u.len() != cw * ch
            || f.v.len() != cw * ch
        {
            return Err(format!(
                "SVT-AV1: a {}x{} frame for a {w}x{h} encoder",
                f.width, f.height
            ));
        }
        // SVT copies the picture inside `send_picture` and never writes to it.
        let mut io = EbSvtIOFormat {
            luma: f.y.as_ptr().cast_mut(),
            cb: f.u.as_ptr().cast_mut(),
            cr: f.v.as_ptr().cast_mut(),
            y_stride: w as u32,
            cb_stride: cw as u32,
            cr_stride: cw as u32,
        };
        let mut input = EbBufferHeaderType::zeroed();
        input.p_buffer = (&raw mut io).cast();
        input.n_filled_len = (w * h + 2 * cw * ch) as u32;
        input.pts = f.pts_100ns;
        input.pic_type = EB_AV1_INVALID_PICTURE;
        unsafe {
            check(
                "svt_av1_enc_send_picture",
                svt_av1_enc_send_picture(self.handle, &mut input),
            )?;
        }
        let mut out = Vec::new();
        self.drain(false, &mut out)?;
        Ok(out)
    }

    /// Signals the end of the stream and returns every packet still in flight.
    pub fn finish(mut self) -> Result<Vec<Packet>, String> {
        let mut eos = EbBufferHeaderType::zeroed();
        eos.flags = EB_BUFFERFLAG_EOS;
        eos.pic_type = EB_AV1_INVALID_PICTURE;
        unsafe {
            check(
                "svt_av1_enc_send_picture",
                svt_av1_enc_send_picture(self.handle, &mut eos),
            )?;
        }
        let mut out = Vec::new();
        while !self.drain(true, &mut out)? {}
        Ok(out)
    }

    /// Takes the ready packets; with `done` it blocks for each one. True at end of stream.
    fn drain(&mut self, done: bool, out: &mut Vec<Packet>) -> Result<bool, String> {
        loop {
            let mut pkt: *mut EbBufferHeaderType = ptr::null_mut();
            let r = unsafe { svt_av1_enc_get_packet(self.handle, &mut pkt, done as u8) };
            if r == EB_NoErrorEmptyQueue {
                return Ok(false);
            }
            check("svt_av1_enc_get_packet", r)?;
            if pkt.is_null() {
                return Err("SVT-AV1 svt_av1_enc_get_packet: null packet".into());
            }
            let (flags, eos) = unsafe {
                let p = &*pkt;
                if p.n_filled_len > 0 && !p.p_buffer.is_null() {
                    out.push(Packet {
                        data: std::slice::from_raw_parts(p.p_buffer, p.n_filled_len as usize)
                            .to_vec(),
                        pts: p.pts,
                        key: p.pic_type == EB_AV1_KEY_PICTURE,
                    });
                }
                (p.flags, p.flags & EB_BUFFERFLAG_EOS != 0)
            };
            unsafe { svt_av1_enc_release_out_buffer(&mut pkt) };
            if flags & EB_BUFFERFLAG_ERROR_MASK != 0 {
                return Err(format!(
                    "SVT-AV1 svt_av1_enc_get_packet: flags 0x{flags:08X}"
                ));
            }
            if eos {
                return Ok(true);
            }
        }
    }
}

impl Drop for SvtEncoder {
    /// Tears the encoder down; errors are ignored, never a panic.
    fn drop(&mut self) {
        if self.handle.is_null() {
            return;
        }
        unsafe {
            if self.inited {
                let _ = svt_av1_enc_deinit(self.handle);
            }
            let _ = svt_av1_enc_deinit_handle(self.handle);
        }
        self.handle = ptr::null_mut();
    }
}

/// The linked SVT-AV1 version string, for the log.
pub fn version() -> String {
    // SAFETY: `svt_av1_get_version` returns a pointer to a static NUL-terminated string
    // (or null), valid for the life of the process.
    unsafe {
        let p = svt_av1_get_version();
        if p.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}
