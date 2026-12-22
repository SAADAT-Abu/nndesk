//! Pure standard library (cross-platform, no `cfg(windows)`) parsing of the HEVC quantization
//! matrix `HevcScalingList` and picture parameter set `HevcPps` (including the RExt 4:4:4
//! extension).
//!
//! @author kongweiguang

use nndesk_application::AppError;

use crate::codec::win_hevc_syntax::{BitReader, pack_bits, syntax_err, unescape_rbsp};

const DEFAULT_INTRA_64: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19, 20,
    21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
    29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
];
const DEFAULT_INTER_64: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20, 20,
    20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
    28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
];

/// HEVC quantization matrix (7.3.4, up-right diagonal scan order, aligned directly with
/// `DXVA_Qmatrix_HEVC`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HevcScalingList {
    pub lists: [[[u8; 64]; 6]; 4],
    pub dc_coefs: [[u8; 6]; 2],
}

impl HevcScalingList {
    /// Returns the spec default quantization matrix set (Table 7-5 / 7-6).
    pub fn defaults() -> Self {
        let mut s = Self {
            lists: [[[16; 64]; 6]; 4],
            dc_coefs: [[16; 6]; 2],
        };
        for size in 1..4 {
            for m in 0..6 {
                s.lists[size][m] = [DEFAULT_INTRA_64, DEFAULT_INTER_64][usize::from(m >= 3)];
            }
        }
        s
    }

    /// Parses `scaling_list_data()` (7.3.4).
    pub fn parse(r: &mut BitReader<'_>) -> Result<Self, AppError> {
        let mut s = Self::defaults();
        for size in 0..4 {
            let (step, coefs) = (
                if size == 3 { 3 } else { 1 },
                (16usize << (size * 2)).min(64),
            );
            let mut m = 0usize;
            while m < 6 {
                if !r.flag()? {
                    let delta = (r.ue_max(5)? as usize) * step;
                    if delta > m {
                        return Err(syntax_err("Invalid scaling_list prediction delta"));
                    } else if delta > 0 {
                        s.lists[size][m] = s.lists[size][m - delta];
                        if size > 1 {
                            s.dc_coefs[size - 2][m] = s.dc_coefs[size - 2][m - delta];
                        }
                    }
                } else {
                    let mut next = if size > 1 {
                        let dc = r.se_range(-7, 247)? + 8;
                        s.dc_coefs[size - 2][m] = dc as u8;
                        dc
                    } else {
                        8
                    };
                    for i in 0..coefs {
                        next = (next + r.se_range(-128, 127)? + 256).rem_euclid(256);
                        s.lists[size][m][i] = next as u8;
                    }
                }
                m += step;
            }
        }
        Ok(s)
    }
}

/// PPS Range Extension (7.3.2.3.2) extension fields.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HevcPpsRangeExt {
    pub log2_max_transform_skip_block_size_minus2: u8,
    pub cross_component_prediction_enabled: bool,
    pub chroma_qp_offset_list_enabled: bool,
    pub diff_cu_chroma_qp_offset_depth: u8,
    pub chroma_qp_offset_list_len_minus1: u8,
    pub cb_qp_offset_list: [i8; 6],
    pub cr_qp_offset_list: [i8; 6],
    pub log2_sao_offset_scales: [u8; 2],
}

impl HevcPpsRangeExt {
    /// Parses `pps_range_extension` (7.3.2.3.2), extracting the 4:4:4 cross-component prediction
    /// and chroma QP offset tables.
    fn parse(r: &mut BitReader<'_>, tskip: bool) -> Result<Self, AppError> {
        let mut ext = Self::default();
        if tskip {
            ext.log2_max_transform_skip_block_size_minus2 = r.ue_max(3)? as u8;
        }
        (
            ext.cross_component_prediction_enabled,
            ext.chroma_qp_offset_list_enabled,
        ) = (r.flag()?, r.flag()?);
        if ext.chroma_qp_offset_list_enabled {
            (
                ext.diff_cu_chroma_qp_offset_depth,
                ext.chroma_qp_offset_list_len_minus1,
            ) = (r.ue_max(3)? as u8, r.ue_max(5)? as u8);
            for i in 0..=ext.chroma_qp_offset_list_len_minus1 as usize {
                (ext.cb_qp_offset_list[i], ext.cr_qp_offset_list[i]) =
                    (r.se_range(-12, 12)? as i8, r.se_range(-12, 12)? as i8);
            }
        }
        ext.log2_sao_offset_scales = [r.ue_max(6)? as u8, r.ue_max(6)? as u8];
        Ok(ext)
    }
}

/// HEVC picture parameter set `PPS` (including Tiles / WPP / prepacked DXVA flag bits and the RExt
/// extension).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcPps {
    pub id: u8,
    pub sps_id: u8,
    pub num_ref_idx_default_active_minus1: [u8; 2],
    pub init_qp_minus26: i8,
    pub diff_cu_qp_delta_depth: u8,
    pub chroma_qp_offsets: [i8; 2],
    pub tile_dims_minus1: [u8; 2],
    pub column_width_minus1: Vec<u16>,
    pub row_height_minus1: Vec<u16>,
    pub deblock_offsets_div2: [i8; 2],
    pub scaling_list: Option<HevcScalingList>,
    pub log2_parallel_merge_level_minus2: u8,
    pub pps_tool_flags: u32,
    pub pps_pic_prop_flags: u32,
    pub range_ext: Option<HevcPpsRangeExt>,
}

impl HevcPps {
    /// Parses a complete PPS NAL (including the 2-byte NAL header).
    pub fn parse(nal: &[u8]) -> Result<Self, AppError> {
        let rb = unescape_rbsp(
            nal.get(2..).ok_or_else(|| syntax_err("PPS too short"))?,
            usize::MAX,
        );
        let (mut r, mut p) = (BitReader::new(&rb), Self::default());
        (p.id, p.sps_id) = (r.ue_max(63)? as u8, r.ue_max(15)? as u8);
        let (dep_sl, out_fl, extra_bits) = (r.flag()?, r.flag()?, r.bits(3)?);
        let (sign_hide, cabac_init) = (r.flag()?, r.flag()?);
        p.pps_tool_flags = pack_bits(&[
            (u32::from(dep_sl), 20),
            (u32::from(out_fl), 21),
            (extra_bits, 22),
            (u32::from(sign_hide), 25),
            (u32::from(cabac_init), 26),
        ]);
        p.num_ref_idx_default_active_minus1 = [r.ue_max(14)? as u8, r.ue_max(14)? as u8];
        p.init_qp_minus26 = r.se_range(-62, 25)? as i8;
        let (cip, tskip, cu_qp) = (r.flag()?, r.flag()?, r.flag()?);
        if cu_qp {
            p.diff_cu_qp_delta_depth = r.ue_max(3)? as u8;
        }
        p.chroma_qp_offsets = [r.se_range(-12, 12)? as i8, r.se_range(-12, 12)? as i8];
        let (sl_chr_qp, wp, wbp, tq_byp) = (r.flag()?, r.flag()?, r.flag()?, r.flag()?);
        let (tiles, wpp) = (r.flag()?, r.flag()?);
        let (mut uniform, mut lf_tiles) = (true, true);
        if tiles {
            p.tile_dims_minus1 = [r.ue_max(19)? as u8, r.ue_max(21)? as u8];
            uniform = r.flag()?;
            if !uniform {
                for _ in 0..p.tile_dims_minus1[0] {
                    p.column_width_minus1.push(r.ue_max(4096)? as u16);
                }
                for _ in 0..p.tile_dims_minus1[1] {
                    p.row_height_minus1.push(r.ue_max(4096)? as u16);
                }
            }
            lf_tiles = r.flag()?;
        }
        let lf_slices = r.flag()?;
        let (mut dblk_ovr, mut dblk_dis) = (false, false);
        if r.flag()? {
            (dblk_ovr, dblk_dis) = (r.flag()?, r.flag()?);
            if !dblk_dis {
                p.deblock_offsets_div2 = [r.se_range(-6, 6)? as i8, r.se_range(-6, 6)? as i8];
            }
        }
        if r.flag()? {
            p.scaling_list = Some(HevcScalingList::parse(&mut r)?);
        }
        let lists_mod = r.flag()?;
        p.log2_parallel_merge_level_minus2 = r.ue_max(4)? as u8;
        let sh_ext = r.flag()?;
        p.pps_pic_prop_flags = pack_bits(&[
            (u32::from(cip), 0),
            (u32::from(tskip), 1),
            (u32::from(cu_qp), 2),
            (u32::from(sl_chr_qp), 3),
            (u32::from(wp), 4),
            (u32::from(wbp), 5),
            (u32::from(tq_byp), 6),
            (u32::from(tiles), 7),
            (u32::from(wpp), 8),
            (u32::from(uniform), 9),
            (u32::from(tiles && lf_tiles), 10),
            (u32::from(lf_slices), 11),
            (u32::from(dblk_ovr), 12),
            (u32::from(dblk_dis), 13),
            (u32::from(lists_mod), 14),
            (u32::from(sh_ext), 15),
        ]);
        if r.flag()? {
            let rext = r.flag()?;
            r.skip(7)?;
            if rext {
                p.range_ext = Some(HevcPpsRangeExt::parse(&mut r, tskip)?);
            }
        }
        Ok(p)
    }

    /// Whether dependent slice segments are allowed.
    pub const fn dependent_slice_segments_enabled(&self) -> bool {
        ((self.pps_tool_flags >> 20) & 1) != 0
    }

    /// Whether `pic_output_flag` is present in the slice header.
    pub const fn output_flag_present(&self) -> bool {
        ((self.pps_tool_flags >> 21) & 1) != 0
    }

    /// Number of extra reserved bits in the slice header `num_extra_slice_header_bits`.
    pub const fn num_extra_slice_header_bits(&self) -> u8 {
        ((self.pps_tool_flags >> 22) & 0x7) as u8
    }

    /// Whether Tiles partitioning is enabled.
    pub const fn tiles_enabled(&self) -> bool {
        ((self.pps_pic_prop_flags >> 7) & 1) != 0
    }
}
