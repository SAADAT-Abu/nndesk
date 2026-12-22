//! Pure standard library (cross-platform, no `cfg(windows)`) HEVC / H.265 bitstream syntax parser:
//! reuses the `annex_b` start code scan, implementing RBSP emulation prevention byte removal, VPS /
//! SPS / PPS (including Range Extension 4:4:4)
//! and quantization matrix `HevcScalingList` parsing, and re-exports the parameter set store,
//! short-term reference picture set and Slice Header parsing entries.
//!
//! @author kongweiguang

#[path = "win_hevc_pps.rs"]
mod pps;

use nndesk_application::AppError;

use crate::codec::annex_b::iter_annex_b_nals;
pub use crate::codec::win_hevc_dpb::{
    HevcLongTermRef, HevcParamSetStore, HevcShortTermRps, HevcSliceHeader, parse_short_term_rps,
};
pub use pps::{HevcPps, HevcPpsRangeExt, HevcScalingList};

pub const NAL_IDR_W_RADL: u8 = 19;
pub const NAL_IDR_N_LP: u8 = 20;
pub const NAL_CRA_NUT: u8 = 21;
pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_EOS: u8 = 36;

/// Builds an HEVC syntax parsing `AppError::Media` error with a context description.
pub(crate) fn syntax_err(msg: impl Into<String>) -> AppError {
    AppError::Media(msg.into())
}

/// Packs several boolean or small integer fields into a 32-bit DXVA bitfield from a list of
/// `(value, bit offset)`.
pub(crate) fn pack_bits(pairs: &[(u32, u8)]) -> u32 {
    pairs.iter().fold(0, |acc, &(v, shift)| acc | (v << shift))
}

/// Extracts `nal_unit_type` from the 2-byte HEVC NAL header (checking `forbidden_zero_bit == 0`).
pub const fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 {
        None
    } else {
        Some((nal[0] >> 1) & 0x3F)
    }
}

/// Returns whether an HEVC NAL type is an IRAP key access frame (`16..=23`).
pub const fn is_hevc_irap(t: u8) -> bool {
    t >= 16 && t <= 23
}

/// Returns whether an HEVC NAL type is an IDR keyframe (`19 | 20`).
pub const fn is_hevc_idr(t: u8) -> bool {
    t == NAL_IDR_W_RADL || t == NAL_IDR_N_LP
}

/// Returns whether an HEVC NAL type is a defined VCL slice (`0..=9` or `16..=21`).
pub const fn is_hevc_vcl_slice(t: u8) -> bool {
    t <= 9 || (t >= 16 && t <= 21)
}

/// Reuses `annex_b::iter_annex_b_nals` to scan start codes, stripping each NAL's trailing
/// `trailing_zero_8bits`.
pub fn split_hevc_annex_b_nals(annex_b: &[u8]) -> Vec<&[u8]> {
    iter_annex_b_nals(annex_b)
        .into_iter()
        .filter_map(|n| {
            let end = n.body.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            (end >= 2).then(|| &n.body[..end])
        })
        .collect()
}

/// Strips HEVC RBSP emulation prevention bytes `0x03` (`00 00 03 -> 00 00`), up to `max_bytes`.
pub fn unescape_rbsp(payload: &[u8], max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len().min(max_bytes));
    let mut zeros = 0u32;
    for &b in payload {
        if out.len() >= max_bytes {
            break;
        }
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Big-endian bit order RBSP bitstream reader (supporting fixed-length unsigned integers and
/// `ue(v)` / `se(v)` Exp-Golomb decoding).
pub struct BitReader<'a> {
    buf: &'a [u8],
    pub pos: usize,
}

impl<'a> BitReader<'a> {
    /// Creates a bit reader pointing at an unescaped RBSP buffer.
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Reads a 1-bit boolean flag.
    pub fn flag(&mut self) -> Result<bool, AppError> {
        Ok(self.bits(1)? != 0)
    }

    /// Reads an `n`-bit (`0..=32`) unsigned integer.
    pub fn bits(&mut self, n: u32) -> Result<u32, AppError> {
        let mut v = 0u32;
        for _ in 0..n {
            let Some(&b) = self.buf.get(self.pos >> 3) else {
                return Err(syntax_err("RBSP truncated"));
            };
            v = (v << 1) | u32::from((b >> (7 - (self.pos & 7))) & 1);
            self.pos += 1;
        }
        Ok(v)
    }

    /// Skips `n` bits, checking the buffer bounds.
    pub fn skip(&mut self, n: usize) -> Result<(), AppError> {
        let next = self
            .pos
            .checked_add(n)
            .ok_or_else(|| syntax_err("Bit overflow"))?;
        (next <= self.buf.len().saturating_mul(8))
            .then(|| self.pos = next)
            .ok_or_else(|| syntax_err("RBSP out of range"))
    }

    /// Decodes an unsigned Exp-Golomb code `ue(v)` no larger than `max` (pass `u32::MAX` for no
    /// upper bound).
    pub fn ue_max(&mut self, max: u32) -> Result<u32, AppError> {
        let mut zeros = 0u32;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err(syntax_err("ue leading zeros exceed the limit"));
            }
        }
        let v = if zeros == 0 {
            0
        } else {
            ((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)).min(u64::from(u32::MAX)) as u32
        };
        (v <= max)
            .then_some(v)
            .ok_or_else(|| syntax_err("ue exceeds the limit"))
    }

    /// Decodes a signed Exp-Golomb code `se(v)` within the closed range `[min, max]`.
    pub fn se_range(&mut self, min: i32, max: i32) -> Result<i32, AppError> {
        let k = i64::from(self.ue_max(u32::MAX)?);
        let v = (if (k & 1) == 1 { (k + 1) / 2 } else { -(k / 2) }) as i32;
        (v >= min && v <= max)
            .then_some(v)
            .ok_or_else(|| syntax_err("se exceeds the limit"))
    }

    /// Reads a 1-bit switch flag, and if set skips the given fixed number of bits and some `ue(v)`
    /// syntax elements.
    fn skip_if_flag(&mut self, bits: usize, ues: usize) -> Result<bool, AppError> {
        let on = self.flag()?;
        if on {
            self.skip(bits)?;
            for _ in 0..ues {
                let _ = self.ue_max(u32::MAX)?;
            }
        }
        Ok(on)
    }
}

/// Summary of the HEVC video parameter set `VPS`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcVps {
    pub id: u8,
    pub max_sub_layers_minus1: u8,
    pub profile_idc: u8,
}

impl HevcVps {
    /// Parses a complete VPS NAL (including the 2-byte NAL header).
    pub fn parse(nal: &[u8]) -> Result<Self, AppError> {
        let rb = unescape_rbsp(
            nal.get(2..).ok_or_else(|| syntax_err("VPS too short"))?,
            512,
        );
        let mut r = BitReader::new(&rb);
        let id = r.bits(4)? as u8;
        r.skip(8)?;
        let max_sub = r.bits(3)? as u8;
        if max_sub > 6 {
            return Err(syntax_err("Invalid VPS max_sub"));
        }
        r.skip(17)?;
        Ok(Self {
            id,
            max_sub_layers_minus1: max_sub,
            profile_idc: parse_ptl(&mut r, max_sub as usize)?,
        })
    }
}

/// The 9 syntax flag bits of the SPS Range Extension (RExt 4:4:4 extension, 7.3.2.2.2), stored as
/// bits 0..=8 in syntax order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HevcSpsRangeExt {
    pub sps_flags: u16,
}

impl HevcSpsRangeExt {
    /// Reads the 9 `sps_range_extension()` flag bits in syntax order.
    pub fn parse(r: &mut BitReader<'_>) -> Result<Self, AppError> {
        let mut sps_flags = 0u16;
        for bit in 0..9 {
            sps_flags |= u16::from(r.flag()?) << bit;
        }
        Ok(Self { sps_flags })
    }

    /// Returns whether the given syntax bit (`0..=8`) is set (6=`high_precision_offsets`,
    /// 7=`persistent_rice_adaptation`).
    pub const fn bit(self, idx: u8) -> bool {
        ((self.sps_flags >> idx) & 1) != 0
    }

    /// Converts to the low 9 bits of `dxva.h` `DXVA_PicParams_HEVC_Rext::dwRangeExtensionFlags`
    /// (swapping bit 6 and bit 7 exactly).
    pub const fn to_dxva_low9_flags(self) -> u16 {
        let keep = self.sps_flags & 0b1_0011_1111;
        keep | (((self.sps_flags >> 7) & 1) << 6) | (((self.sps_flags >> 6) & 1) << 7)
    }
}

/// HEVC sequence parameter set `SPS` (including the conformance crop window, prepacked
/// `sps_tool_flags` and the RExt 4:4:4 extension).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcSps {
    pub id: u8,
    pub vps_id: u8,
    pub profile_idc: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_max_poc_lsb: u8,
    pub max_dec_pic_buffering: u8,
    pub max_num_reorder: u8,
    /// `[log2_min_cb, log2_diff_max_min_cb, log2_min_tb, log2_diff_max_min_tb, max_th_inter, max_th_intra]`.
    pub cb_tb_hierarchy: [u8; 6],
    pub scaling_list: Option<HevcScalingList>,
    pub st_rps: Vec<HevcShortTermRps>,
    pub lt_ref_pics: Vec<(u32, bool)>,
    pub sps_tool_flags: u32,
    pub range_ext: Option<HevcSpsRangeExt>,
}

impl HevcSps {
    /// Parses a complete SPS NAL (including the 2-byte NAL header).
    pub fn parse(nal: &[u8]) -> Result<Self, AppError> {
        let rb = unescape_rbsp(
            nal.get(2..).ok_or_else(|| syntax_err("SPS too short"))?,
            usize::MAX,
        );
        let (mut r, mut s) = (
            BitReader::new(&rb),
            Self {
                max_dec_pic_buffering: 1,
                ..Default::default()
            },
        );
        s.vps_id = r.bits(4)? as u8;
        let max_sub = r.bits(3)? as usize;
        if max_sub > 6 {
            return Err(syntax_err("Invalid SPS max_sub"));
        }
        r.skip(1)?;
        (s.profile_idc, s.id, s.chroma_format_idc) = (
            parse_ptl(&mut r, max_sub)?,
            r.ue_max(15)? as u8,
            r.ue_max(3)? as u8,
        );
        s.separate_colour_plane = s.chroma_format_idc == 3 && r.flag()?;
        (s.coded_width, s.coded_height) = (r.ue_max(16888)?, r.ue_max(16888)?);
        (s.display_width, s.display_height) = (s.coded_width, s.coded_height);
        if r.flag()? {
            let (cw_u, ch_u) = (
                r.ue_max(16888)? + r.ue_max(16888)?,
                r.ue_max(16888)? + r.ue_max(16888)?,
            );
            let (sw, sh) = (
                1 + u32::from(matches!(s.chroma_format_idc, 1 | 2)),
                1 + u32::from(s.chroma_format_idc == 1),
            );
            if sw * cw_u < s.coded_width && sh * ch_u < s.coded_height {
                (s.display_width, s.display_height) =
                    (s.coded_width - sw * cw_u, s.coded_height - sh * ch_u);
            }
        }
        (s.bit_depth_luma, s.bit_depth_chroma) = (r.ue_max(8)? as u8 + 8, r.ue_max(8)? as u8 + 8);
        s.log2_max_poc_lsb = r.ue_max(12)? as u8 + 4;
        for _ in (if r.flag()? { 0 } else { max_sub })..=max_sub {
            (s.max_dec_pic_buffering, s.max_num_reorder) =
                (r.ue_max(15)? as u8 + 1, r.ue_max(15)? as u8);
            let _ = r.ue_max(u32::MAX)?;
        }
        s.cb_tb_hierarchy = [
            r.ue_max(3)? as u8 + 3,
            r.ue_max(3)? as u8,
            r.ue_max(3)? as u8 + 2,
            r.ue_max(3)? as u8,
            r.ue_max(4)? as u8,
            r.ue_max(4)? as u8,
        ];
        let sl_on = r.flag()?;
        if sl_on && r.flag()? {
            s.scaling_list = Some(HevcScalingList::parse(&mut r)?);
        }
        let (amp, sao, pcm_on) = (r.flag()?, r.flag()?, r.flag()?);
        let pcm_bits = if pcm_on {
            pack_bits(&[
                (r.bits(4)?, 4),
                (r.bits(4)?, 8),
                (r.ue_max(2)?, 12),
                (r.ue_max(3)?, 14),
                (u32::from(r.flag()?), 16),
            ])
        } else {
            0
        };
        for i in 0..r.ue_max(64)? as usize {
            s.st_rps
                .push(parse_short_term_rps(&mut r, i, &s.st_rps, false)?.0);
        }
        let lt_on = r.flag()?;
        if lt_on {
            for _ in 0..r.ue_max(32)? {
                s.lt_ref_pics
                    .push((r.bits(u32::from(s.log2_max_poc_lsb))?, r.flag()?));
            }
        }
        let (tmvp, strong) = (r.flag()?, r.flag()?);
        s.sps_tool_flags = pcm_bits
            | pack_bits(&[
                (u32::from(sl_on), 0),
                (u32::from(amp), 1),
                (u32::from(sao), 2),
                (u32::from(pcm_on), 3),
                (u32::from(lt_on), 17),
                (u32::from(tmvp), 18),
                (u32::from(strong), 19),
            ]);
        if r.flag()? {
            skip_vui(&mut r, max_sub)?;
        }
        if r.flag()? {
            let rext = r.flag()?;
            r.skip(7)?;
            if rext {
                s.range_ext = Some(HevcSpsRangeExt::parse(&mut r)?);
            }
        }
        let align_mask = (1u32 << s.cb_tb_hierarchy[0]) - 1;
        if s.coded_width == 0
            || s.coded_height == 0
            || ((s.coded_width | s.coded_height) & align_mask) != 0
        {
            return Err(syntax_err("Invalid HEVC SPS picture size"));
        }
        Ok(s)
    }

    /// Whether `scaling_list_enabled_flag` is enabled.
    pub const fn scaling_list_enabled(&self) -> bool {
        (self.sps_tool_flags & 1) != 0
    }

    /// Whether long-term reference frames are present (`long_term_ref_pics_present_flag`).
    pub const fn long_term_refs_present(&self) -> bool {
        ((self.sps_tool_flags >> 17) & 1) != 0
    }

    /// Returns the picture size rounded up to CTBs `(width_in_ctbs, height_in_ctbs)`.
    pub const fn size_in_ctbs(&self) -> (u32, u32) {
        let shift = (self.cb_tb_hierarchy[0] + self.cb_tb_hierarchy[1]) as u32;
        let m = (1u32 << shift) - 1;
        (
            (self.coded_width + m) >> shift,
            (self.coded_height + m) >> shift,
        )
    }
}

/// Parses HEVC `profile_tier_level` (7.3.3) and returns `general_profile_idc`.
pub(crate) fn parse_ptl(r: &mut BitReader<'_>, max_sub: usize) -> Result<u8, AppError> {
    r.skip(3)?;
    let profile = r.bits(5)? as u8;
    r.skip(88)?;
    let mut sub = [(false, false); 8];
    for slot in sub.iter_mut().take(max_sub) {
        *slot = (r.flag()?, r.flag()?);
    }
    if max_sub > 0 {
        r.skip(2 * (8 - max_sub))?;
    }
    for &(pp, lp) in sub.iter().take(max_sub) {
        r.skip((if pp { 88 } else { 0 }) + (if lp { 8 } else { 0 }))?;
    }
    Ok(profile)
}

/// Skips `vui_parameters` completely per ITU-T H.265 E.2.1, so the later `sps_extension_flag` can
/// be located accurately.
fn skip_vui(r: &mut BitReader<'_>, max_sub: usize) -> Result<(), AppError> {
    if r.flag()? && r.bits(8)? == 255 {
        r.skip(32)?;
    }
    r.skip_if_flag(1, 0)?;
    if r.skip_if_flag(4, 0)? {
        r.skip_if_flag(24, 0)?;
    }
    r.skip_if_flag(0, 2)?;
    r.skip(3)?;
    r.skip_if_flag(0, 4)?;
    if r.skip_if_flag(64, 0)? {
        r.skip_if_flag(0, 1)?;
        if r.flag()? {
            let (nal_hrd, vcl_hrd) = (r.flag()?, r.flag()?);
            let sub_pic = (nal_hrd || vcl_hrd) && {
                let sp = r.flag()?;
                r.skip(if sp { 46 } else { 23 })?;
                sp
            };
            for _ in 0..=max_sub {
                let low = if r.flag()? || r.flag()? {
                    r.ue_max(u32::MAX).map(|_| false)?
                } else {
                    r.flag()?
                };
                let cpb = if low { 0 } else { r.ue_max(31)? as usize };
                for _ in 0..(usize::from(nal_hrd) + usize::from(vcl_hrd)) * (cpb + 1) {
                    for _ in 0..if sub_pic { 4 } else { 2 } {
                        let _ = r.ue_max(u32::MAX)?;
                    }
                    r.skip(1)?;
                }
            }
        }
    }
    r.skip_if_flag(3, 5).map(|_| ())
}
