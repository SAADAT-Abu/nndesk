//! Pure standard library (no `cfg(windows)`) HEVC DXVA2 / D3D11VA hardware decode parameter structs
//! and packer:
//! maps `DXVA_PicParams_HEVC` (232B) from `dxva.h` exactly with `#[repr(C, packed(1))]`,
//! along with `DXVA_PicParams_HEVC_Rext` (253B, including the bit6/bit7 swap), `DXVA_Qmatrix_HEVC`
//! (1000B),
//! `DXVA_Slice_HEVC_Short` (10B) and Short Slice bitstream assembly with 128-byte trailing zero
//! padding.
//!
//! @author kongweiguang

use std::mem::size_of;

use nndesk_application::AppError;

use crate::codec::{
    win_hevc_dpb::{HevcPictureRefs, HevcRefSlot, HevcSliceHeader},
    win_hevc_syntax::{HevcPps, HevcScalingList, HevcSps, is_hevc_idr, is_hevc_irap, pack_bits},
};

/// `dxva.h` `DXVA_PicParams_HEVC` (strictly 232 bytes, packed with 1-byte alignment).
#[repr(C, packed(1))]
#[derive(Clone, Copy, Debug)]
pub struct DxvaPicParamsHevc {
    pub pic_width_in_min_cbs_y: u16,
    pub pic_height_in_min_cbs_y: u16,
    pub format_and_sequence_info_flags: u16,
    pub curr_pic: u8,
    pub sps_max_dec_pic_buffering_minus1: u8,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub num_short_term_ref_pic_sets: u8,
    pub num_long_term_ref_pics_sps: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub init_qp_minus26: i8,
    pub uc_num_delta_pocs_of_ref_rps_idx: u8,
    pub w_num_bits_for_short_term_rps_in_slice: u16,
    pub reserved_bits2: u16,
    pub dw_coding_param_tool_flags: u32,
    pub dw_coding_setting_picture_properties_flags: u32,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub diff_cu_qp_delta_depth: u8,
    pub pps_beta_offset_div2: i8,
    pub pps_tc_offset_div2: i8,
    pub log2_parallel_merge_level_minus2: u8,
    pub curr_pic_order_cnt_val: i32,
    pub ref_pic_list: [u8; 15],
    pub reserved_bits5: u8,
    pub pic_order_cnt_val_list: [i32; 15],
    pub ref_pic_set_st_curr_before: [u8; 8],
    pub ref_pic_set_st_curr_after: [u8; 8],
    pub ref_pic_set_lt_curr: [u8; 8],
    pub reserved_bits6: u16,
    pub reserved_bits7: u16,
    pub status_report_feedback_number: u32,
}

/// `dxva.h` `DXVA_PicParams_HEVC_Rext` (strictly 253 bytes; `dwRangeExtensionFlags` is actually a
/// `USHORT` in the C header).
#[repr(C, packed(1))]
#[derive(Clone, Copy, Debug)]
pub struct DxvaPicParamsHevcRext {
    pub base: DxvaPicParamsHevc,
    pub dw_range_extension_flags: u16,
    pub diff_cu_chroma_qp_offset_depth: u8,
    pub log2_sao_offset_scale_luma: u8,
    pub log2_sao_offset_scale_chroma: u8,
    pub log2_max_transform_skip_block_size_minus2: u8,
    pub cb_qp_offset_list: [i8; 6],
    pub cr_qp_offset_list: [i8; 6],
    pub chroma_qp_offset_list_len_minus1: u8,
    pub reserved_bits9: u16,
}

/// `dxva.h` `DXVA_Qmatrix_HEVC` (strictly 1000 bytes, up-right diagonal scan order).
#[repr(C, packed(1))]
#[derive(Clone, Copy, Debug)]
pub struct DxvaQmatrixHevc {
    pub lists_4x4: [[u8; 16]; 6],
    pub lists_8x8: [[u8; 64]; 6],
    pub lists_16x16: [[u8; 64]; 6],
    pub lists_32x32: [[u8; 64]; 2],
    pub dc_coefs_16x16: [u8; 6],
    pub dc_coefs_32x32: [u8; 2],
}

/// `dxva.h` `DXVA_Slice_HEVC_Short` (strictly 10 bytes).
#[repr(C, packed(1))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DxvaSliceHevcShort {
    pub bs_nal_unit_data_location: u32,
    pub slice_bytes_in_buffer: u32,
    pub bad_slice_chopping: u16,
}

const _: () = assert!(size_of::<DxvaPicParamsHevc>() == 232);
const _: () = assert!(size_of::<DxvaPicParamsHevcRext>() == 253);
const _: () = assert!(size_of::<DxvaQmatrixHevc>() == 1000);
const _: () = assert!(size_of::<DxvaSliceHevcShort>() == 10);

/// Maps any POD DXVA struct zero-copy into a read-only byte slice for submission to
/// `GetDecoderBuffer`.
#[cfg(all(feature = "desktop", windows))]
pub(crate) fn dxva_struct_bytes<T: Copy>(value: &T) -> &[u8] {
    // SAFETY: every DXVA struct in this module is a `#[repr(C, packed(1))]` POD with no padding
    // bytes.
    unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) }
}

/// Builds the 232B `DxvaPicParamsHevc` from the current picture's SPS / PPS / Slice Header / DPB
/// reference set.
pub fn build_dxva_pic_params_main(
    sps: &HevcSps,
    pps: &HevcPps,
    sh: &HevcSliceHeader,
    dpb_refs: &[HevcRefSlot],
    pic_refs: &HevcPictureRefs,
    curr_surface: usize,
    feedback_number: u32,
) -> DxvaPicParamsHevc {
    // SAFETY: the all-POD struct is zero-initialized before assigning each field, ensuring every
    // `reserved_*` stays 0.
    let mut pp: DxvaPicParamsHevc = unsafe { std::mem::zeroed() };
    let h = sps.cb_tb_hierarchy;
    pp.pic_width_in_min_cbs_y = (sps.coded_width >> h[0]) as u16;
    pp.pic_height_in_min_cbs_y = (sps.coded_height >> h[0]) as u16;
    pp.format_and_sequence_info_flags = pack_bits(&[
        (u32::from(sps.chroma_format_idc), 0),
        (u32::from(sps.separate_colour_plane), 2),
        (u32::from(sps.bit_depth_luma.saturating_sub(8)), 3),
        (u32::from(sps.bit_depth_chroma.saturating_sub(8)), 6),
        (u32::from(sps.log2_max_poc_lsb.saturating_sub(4)), 9),
    ]) as u16;
    pp.curr_pic = curr_surface as u8;
    pp.sps_max_dec_pic_buffering_minus1 = sps.max_dec_pic_buffering.saturating_sub(1);
    pp.log2_min_luma_coding_block_size_minus3 = h[0].saturating_sub(3);
    pp.log2_diff_max_min_luma_coding_block_size = h[1];
    pp.log2_min_transform_block_size_minus2 = h[2].saturating_sub(2);
    pp.log2_diff_max_min_transform_block_size = h[3];
    pp.max_transform_hierarchy_depth_inter = h[4];
    pp.max_transform_hierarchy_depth_intra = h[5];
    pp.num_short_term_ref_pic_sets = sps.st_rps.len() as u8;
    pp.num_long_term_ref_pics_sps = sps.lt_ref_pics.len() as u8;
    pp.num_ref_idx_l0_default_active_minus1 = pps.num_ref_idx_default_active_minus1[0];
    pp.num_ref_idx_l1_default_active_minus1 = pps.num_ref_idx_default_active_minus1[1];
    pp.init_qp_minus26 = pps.init_qp_minus26;
    pp.uc_num_delta_pocs_of_ref_rps_idx = sh.st_rps_ref_num_delta_pocs;
    pp.w_num_bits_for_short_term_rps_in_slice = sh.st_rps_bits;
    pp.dw_coding_param_tool_flags = sps.sps_tool_flags | pps.pps_tool_flags;

    let irap = is_hevc_irap(sh.nal_type);
    let idr = is_hevc_idr(sh.nal_type);
    pp.dw_coding_setting_picture_properties_flags = pps.pps_pic_prop_flags
        | pack_bits(&[
            (u32::from(irap), 16),
            (u32::from(idr), 17),
            (u32::from(irap), 18),
        ]);
    pp.pps_cb_qp_offset = pps.chroma_qp_offsets[0];
    pp.pps_cr_qp_offset = pps.chroma_qp_offsets[1];

    if pps.tiles_enabled() {
        pp.num_tile_columns_minus1 = pps.tile_dims_minus1[0];
        pp.num_tile_rows_minus1 = pps.tile_dims_minus1[1];
        let uniform = ((pps.pps_pic_prop_flags >> 9) & 1) != 0;
        if !uniform {
            let (ctb_w, ctb_h) = sps.size_in_ctbs();
            let (mut cols, mut rows) = ([0u16; 19], [0u16; 21]);
            fill_tile_sizes(&mut cols, &pps.column_width_minus1, ctb_w);
            fill_tile_sizes(&mut rows, &pps.row_height_minus1, ctb_h);
            pp.column_width_minus1 = cols;
            pp.row_height_minus1 = rows;
        }
    }
    pp.diff_cu_qp_delta_depth = pps.diff_cu_qp_delta_depth;
    pp.pps_beta_offset_div2 = pps.deblock_offsets_div2[0];
    pp.pps_tc_offset_div2 = pps.deblock_offsets_div2[1];
    pp.log2_parallel_merge_level_minus2 = pps.log2_parallel_merge_level_minus2;
    pp.curr_pic_order_cnt_val = pic_refs.poc;

    let (mut ref_list, mut poc_list) = ([0xFFu8; 15], [0i32; 15]);
    for (i, slot) in dpb_refs.iter().enumerate().take(15) {
        ref_list[i] = (slot.surface_idx as u8) | ((slot.is_long_term as u8) << 7);
        poc_list[i] = slot.poc;
    }
    pp.ref_pic_list = ref_list;
    pp.pic_order_cnt_val_list = poc_list;
    pp.ref_pic_set_st_curr_before = pack_rps_indices(&pic_refs.st_curr_before);
    pp.ref_pic_set_st_curr_after = pack_rps_indices(&pic_refs.st_curr_after);
    pp.ref_pic_set_lt_curr = pack_rps_indices(&pic_refs.lt_curr);
    pp.status_report_feedback_number = feedback_number.max(1);
    pp
}

/// Builds the 253B RExt 4:4:4 `DxvaPicParamsHevcRext` on top of the 232B `DxvaPicParamsHevc`
/// (including the bit6/bit7 swap).
pub fn build_dxva_pic_params_rext(
    base: DxvaPicParamsHevc,
    sps: &HevcSps,
    pps: &HevcPps,
) -> DxvaPicParamsHevcRext {
    // SAFETY: the POD struct is zero-initialized before writing the base struct and RExt extension
    // fields.
    let mut ext: DxvaPicParamsHevcRext = unsafe { std::mem::zeroed() };
    ext.base = base;
    let mut flags = sps.range_ext.map_or(0u16, |sr| sr.to_dxva_low9_flags());
    if let Some(pr) = &pps.range_ext {
        flags |= (u16::from(pr.cross_component_prediction_enabled) << 9)
            | (u16::from(pr.chroma_qp_offset_list_enabled) << 10);
        ext.diff_cu_chroma_qp_offset_depth = pr.diff_cu_chroma_qp_offset_depth;
        ext.log2_sao_offset_scale_luma = pr.log2_sao_offset_scales[0];
        ext.log2_sao_offset_scale_chroma = pr.log2_sao_offset_scales[1];
        ext.log2_max_transform_skip_block_size_minus2 =
            pr.log2_max_transform_skip_block_size_minus2;
        ext.cb_qp_offset_list = pr.cb_qp_offset_list;
        ext.cr_qp_offset_list = pr.cr_qp_offset_list;
        ext.chroma_qp_offset_list_len_minus1 = pr.chroma_qp_offset_list_len_minus1;
    }
    ext.dw_range_extension_flags = flags;
    ext
}

/// Converts `HevcScalingList` into the 1000B `DxvaQmatrixHevc`.
pub fn build_dxva_qmatrix(sl: &HevcScalingList) -> DxvaQmatrixHevc {
    // SAFETY: the all-byte-array POD struct is zero-initialized before filling each matrix.
    let mut q: DxvaQmatrixHevc = unsafe { std::mem::zeroed() };
    for m in 0..6 {
        q.lists_4x4[m].copy_from_slice(&sl.lists[0][m][..16]);
        q.lists_8x8[m] = sl.lists[1][m];
        q.lists_16x16[m] = sl.lists[2][m];
        q.dc_coefs_16x16[m] = sl.dc_coefs[0][m];
    }
    for m in 0..2 {
        q.lists_32x32[m] = sl.lists[3][m * 3];
        q.dc_coefs_32x32[m] = sl.dc_coefs[1][m * 3];
    }
    q
}

/// Assembles every VCL Slice NAL of a frame into `dst_buf` with the 3-byte start code `[0, 0, 1]`,
/// zero-padding the tail to 128-byte alignment.
pub fn pack_dxva_hevc_bitstream_and_slices(
    slices: &[&[u8]],
    dst_buf: &mut [u8],
) -> Result<(usize, Vec<DxvaSliceHevcShort>), AppError> {
    if slices.is_empty() {
        return Err(AppError::Media(
            "The HEVC frame contains no VCL slice".to_owned(),
        ));
    }
    let raw_total: usize = slices.iter().map(|s| s.len() + 3).sum();
    let pad = (128 - (raw_total % 128)) % 128;
    let aligned_total = raw_total + pad;
    if aligned_total > dst_buf.len() {
        return Err(AppError::Media(format!(
            "The D3D11VA bitstream buffer is insufficient: needs {aligned_total}B, limit {}B",
            dst_buf.len()
        )));
    }
    let mut ctl = Vec::with_capacity(slices.len());
    let mut off = 0usize;
    for s in slices {
        dst_buf[off..off + 3].copy_from_slice(&[0, 0, 1]);
        dst_buf[off + 3..off + 3 + s.len()].copy_from_slice(s);
        let len = s.len() + 3;
        ctl.push(DxvaSliceHevcShort {
            bs_nal_unit_data_location: off as u32,
            slice_bytes_in_buffer: len as u32,
            bad_slice_chopping: 0,
        });
        off += len;
    }
    dst_buf[off..off + pad].fill(0);
    off += pad;
    if let Some(last) = ctl.last_mut() {
        let cur = last.slice_bytes_in_buffer;
        last.slice_bytes_in_buffer = cur + (pad as u32);
    }
    Ok((off, ctl))
}

/// Fills the PPS non-uniform tile width/height arrays into the fixed DXVA arrays, completing the
/// size of the last implicit tile automatically.
fn fill_tile_sizes(dst: &mut [u16], coded: &[u16], total_ctbs: u32) {
    let mut used = 0u32;
    for (d, &c) in dst.iter_mut().zip(coded.iter()) {
        *d = c;
        used += u32::from(c) + 1;
    }
    if let Some(last) = dst.get_mut(coded.len()) {
        *last = total_ctbs.saturating_sub(used).saturating_sub(1) as u16;
    }
}

/// Packs the `RefPicList` slot index sequence of the reference set into an 8-byte DXVA array
/// (unused slots filled with `0xFF`).
fn pack_rps_indices(indices: &[usize]) -> [u8; 8] {
    let mut out = [0xFFu8; 8];
    for (dst, &idx) in out.iter_mut().zip(indices.iter()) {
        *dst = idx as u8;
    }
    out
}
