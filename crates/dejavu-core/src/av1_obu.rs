//! AV1 low-overhead bitstream (OBU) helpers for the MP4 writer: the walk over sized OBUs,
//! the strip the ISO BMFF AV1 binding requires, and the sequence header fields `av1C`
//! carries.

/// `OBU_SEQUENCE_HEADER`.
pub const OBU_SEQUENCE_HEADER: u8 = 1;
/// `OBU_TEMPORAL_DELIMITER`: never stored in an MP4 sample.
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
/// `OBU_PADDING`: never stored in an MP4 sample.
pub const OBU_PADDING: u8 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObuError {
    /// An OBU header, size or payload runs past the end of the packet.
    Truncated,
    /// An OBU without `obu_has_size_field`: the MP4 binding needs every OBU sized.
    NoSizeField,
    /// The forbidden bit is set, or a LEB128 size is longer than 8 bytes.
    Invalid,
}

impl std::fmt::Display for ObuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ObuError::Truncated => "truncated OBU",
            ObuError::NoSizeField => "OBU without a size field",
            ObuError::Invalid => "invalid OBU header",
        })
    }
}

impl std::error::Error for ObuError {}

/// One OBU of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obu<'a> {
    pub kind: u8,
    /// The whole OBU: header, extension, size field and payload.
    pub bytes: &'a [u8],
    pub payload: &'a [u8],
}

/// An unsigned LEB128 at the start of `b`: `(value, bytes used)`.
pub fn leb128(b: &[u8]) -> Result<(u64, usize), ObuError> {
    let mut v = 0u64;
    for i in 0..8 {
        let byte = *b.get(i).ok_or(ObuError::Truncated)?;
        v |= ((byte & 0x7f) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    Err(ObuError::Invalid)
}

/// Every OBU of `packet`, in order. Each must carry `obu_has_size_field`.
pub fn obus(packet: &[u8]) -> Result<Vec<Obu<'_>>, ObuError> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < packet.len() {
        let h = packet[at];
        if h & 0x80 != 0 {
            return Err(ObuError::Invalid);
        }
        let kind = (h >> 3) & 0x0f;
        let ext = h & 0x04 != 0;
        if h & 0x02 == 0 {
            return Err(ObuError::NoSizeField);
        }
        let size_at = at + 1 + ext as usize;
        if size_at > packet.len() {
            return Err(ObuError::Truncated);
        }
        let (size, n) = leb128(&packet[size_at..])?;
        let start = size_at + n;
        let end = usize::try_from(size)
            .ok()
            .and_then(|s| start.checked_add(s))
            .filter(|&e| e <= packet.len())
            .ok_or(ObuError::Truncated)?;
        out.push(Obu {
            kind,
            bytes: &packet[at..end],
            payload: &packet[start..end],
        });
        at = end;
    }
    Ok(out)
}

/// `packet` without its temporal delimiter and padding OBUs, as an MP4 sample must be.
pub fn strip_for_mp4(packet: &[u8]) -> Result<Vec<u8>, ObuError> {
    let mut out = Vec::with_capacity(packet.len());
    for o in obus(packet)? {
        if o.kind != OBU_TEMPORAL_DELIMITER && o.kind != OBU_PADDING {
            out.extend_from_slice(o.bytes);
        }
    }
    Ok(out)
}

/// The sequence header fields `av1C` and the colour tags need.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SequenceHeader {
    pub seq_profile: u8,
    pub seq_level_idx_0: u8,
    pub seq_tier_0: bool,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub mono_chrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    /// `(color_primaries, transfer_characteristics, matrix_coefficients)` when coded.
    pub colour_description: Option<(u8, u8, u8)>,
    pub full_range: bool,
    pub max_width: u32,
    pub max_height: u32,
}

impl SequenceHeader {
    pub fn bit_depth(&self) -> u8 {
        match (self.high_bitdepth, self.twelve_bit) {
            (true, true) => 12,
            (true, false) => 10,
            _ => 8,
        }
    }
}

/// MSB-first bit reader over an OBU payload.
struct Bits<'a> {
    b: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn f(&mut self, n: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.b.get(self.at / 8)?;
            let bit = (byte >> (7 - (self.at % 8))) & 1;
            v = (v << 1) | bit as u64;
            self.at += 1;
        }
        Some(v)
    }
    fn flag(&mut self) -> Option<bool> {
        self.f(1).map(|v| v == 1)
    }
    fn uvlc(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros >= 32 {
                return None;
            }
        }
        Some(self.f(zeros)? + (1u64 << zeros) - 1)
    }
}

/// Parses a `sequence_header_obu` payload (AV1 spec 5.5) up to `color_config`.
pub fn parse_sequence_header(payload: &[u8]) -> Option<SequenceHeader> {
    let mut r = Bits { b: payload, at: 0 };
    let mut sh = SequenceHeader {
        seq_profile: r.f(3)? as u8,
        ..SequenceHeader::default()
    };
    let _still_picture = r.flag()?;
    let reduced = r.flag()?;
    if reduced {
        sh.seq_level_idx_0 = r.f(5)? as u8;
    } else {
        let mut decoder_model_info = false;
        let mut buffer_delay_length = 0u32;
        if r.flag()? {
            // timing_info
            r.f(32)?;
            r.f(32)?;
            if r.flag()? {
                r.uvlc()?;
            }
            decoder_model_info = r.flag()?;
            if decoder_model_info {
                buffer_delay_length = r.f(5)? as u32 + 1;
                r.f(32)?;
                r.f(5)?;
                r.f(5)?;
            }
        }
        let initial_display_delay = r.flag()?;
        let ops = r.f(5)? + 1;
        for i in 0..ops {
            r.f(12)?; // operating_point_idc
            let level = r.f(5)? as u8;
            let tier = level > 7 && r.flag()?;
            if i == 0 {
                sh.seq_level_idx_0 = level;
                sh.seq_tier_0 = tier;
            }
            if decoder_model_info && r.flag()? {
                r.f(buffer_delay_length)?;
                r.f(buffer_delay_length)?;
                r.f(1)?;
            }
            if initial_display_delay && r.flag()? {
                r.f(4)?;
            }
        }
    }
    let wbits = r.f(4)? as u32 + 1;
    let hbits = r.f(4)? as u32 + 1;
    sh.max_width = r.f(wbits)? as u32 + 1;
    sh.max_height = r.f(hbits)? as u32 + 1;
    if !reduced && r.flag()? {
        // frame_id_numbers_present_flag
        r.f(4)?;
        r.f(3)?;
    }
    r.f(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if !reduced {
        r.f(4)?; // interintra, masked, warped motion, dual filter
        let order_hint = r.flag()?;
        if order_hint {
            r.f(2)?; // jnt_comp, ref_frame_mvs
        }
        let force_screen_content_tools = if r.flag()? { 2 } else { r.f(1)? };
        if force_screen_content_tools > 0 && !r.flag()? {
            r.f(1)?; // seq_force_integer_mv
        }
        if order_hint {
            r.f(3)?;
        }
    }
    r.f(3)?; // superres, cdef, restoration
    // color_config
    sh.high_bitdepth = r.flag()?;
    if sh.seq_profile == 2 && sh.high_bitdepth {
        sh.twelve_bit = r.flag()?;
    }
    sh.mono_chrome = sh.seq_profile != 1 && r.flag()?;
    let (mut cp, mut tc, mut mc) = (2u8, 2u8, 2u8);
    if r.flag()? {
        cp = r.f(8)? as u8;
        tc = r.f(8)? as u8;
        mc = r.f(8)? as u8;
        sh.colour_description = Some((cp, tc, mc));
    }
    if sh.mono_chrome {
        sh.full_range = r.flag()?;
        sh.subsampling_x = true;
        sh.subsampling_y = true;
    } else if cp == 1 && tc == 13 && mc == 0 {
        sh.full_range = true;
    } else {
        sh.full_range = r.flag()?;
        match sh.seq_profile {
            0 => (sh.subsampling_x, sh.subsampling_y) = (true, true),
            1 => {}
            _ if sh.twelve_bit => {
                sh.subsampling_x = r.flag()?;
                sh.subsampling_y = sh.subsampling_x && r.flag()?;
            }
            _ => sh.subsampling_x = true,
        }
        if sh.subsampling_x && sh.subsampling_y {
            sh.chroma_sample_position = r.f(2)? as u8;
        }
    }
    Some(sh)
}

/// The first sequence header OBU in `packet`: the parsed fields and the whole OBU.
pub fn find_sequence_header(packet: &[u8]) -> Option<(SequenceHeader, &[u8])> {
    let o = obus(packet)
        .ok()?
        .into_iter()
        .find(|o| o.kind == OBU_SEQUENCE_HEADER)?;
    Some((parse_sequence_header(o.payload)?, o.bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporal delimiter and the 1080p 8-bit 4:2:0 sequence header SVT-AV1 wrote for
    /// a 1920x1080 60 fps encode (level 4.1, main tier).
    pub(crate) const TD_SH: [u8; 15] = [
        0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x4a, 0xab, 0xbf, 0xc3, 0x71, 0x2b, 0xe4, 0x01,
    ];

    #[test]
    fn parses_the_svt_sequence_header() {
        let (sh, obu) = find_sequence_header(&TD_SH).unwrap();
        assert_eq!(obu, &TD_SH[2..]);
        assert_eq!(sh.seq_profile, 0);
        assert_eq!(sh.seq_level_idx_0, 9);
        assert!(!sh.seq_tier_0);
        assert_eq!(sh.bit_depth(), 8);
        assert!(!sh.mono_chrome);
        assert!(sh.subsampling_x && sh.subsampling_y);
        assert_eq!((sh.max_width, sh.max_height), (1920, 1080));
    }

    #[test]
    fn strip_drops_delimiters_and_padding() {
        let sh = &TD_SH[2..];
        let frame = [0x32, 0x03, 1, 2, 3]; // OBU_FRAME, 3 bytes
        let padding = [0x7a, 0x02, 0, 0]; // OBU_PADDING, 2 bytes
        let mut p = TD_SH[..2].to_vec();
        p.extend_from_slice(sh);
        p.extend_from_slice(&frame);
        let mut want = sh.to_vec();
        want.extend_from_slice(&frame);
        assert_eq!(strip_for_mp4(&p).unwrap(), want);
        p.extend_from_slice(&padding);
        assert_eq!(strip_for_mp4(&p).unwrap(), want);
        // An extension byte is kept with its OBU.
        let ext = [0x36, 0x08, 0x01, 9];
        assert_eq!(strip_for_mp4(&ext).unwrap(), ext.to_vec());
    }

    #[test]
    fn strip_rejects_bad_packets() {
        // A LEB128 size whose continuation byte is missing.
        assert_eq!(strip_for_mp4(&[0x32, 0x80]), Err(ObuError::Truncated));
        // A size past the end.
        assert_eq!(strip_for_mp4(&[0x32, 0x05, 1]), Err(ObuError::Truncated));
        // No size field.
        assert_eq!(strip_for_mp4(&[0x30, 1, 2]), Err(ObuError::NoSizeField));
        // Forbidden bit, and a 9-byte LEB128.
        assert_eq!(strip_for_mp4(&[0x92, 0x00]), Err(ObuError::Invalid));
        assert_eq!(
            strip_for_mp4(&[0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0]),
            Err(ObuError::Invalid)
        );
        assert_eq!(strip_for_mp4(&[]).unwrap(), Vec::<u8>::new());
        assert_eq!(leb128(&[0xe5, 0x8e, 0x26]).unwrap(), (624_485, 3));
        // Nothing panics on any prefix or flip.
        for n in 0..TD_SH.len() {
            let _ = strip_for_mp4(&TD_SH[..n]);
            let _ = find_sequence_header(&TD_SH[..n]);
        }
        for i in 0..TD_SH.len() {
            for bit in 0..8 {
                let mut g = TD_SH;
                g[i] ^= 1 << bit;
                let _ = find_sequence_header(&g);
            }
        }
    }
}
