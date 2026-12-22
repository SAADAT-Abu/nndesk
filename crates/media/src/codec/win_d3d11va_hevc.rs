//! Windows native D3D11VA HEVC (4:2:0 Main `NV12` + 4:4:4 RExt `AYUV`) hardware decoder with no
//! external extension dependency.
//!
//! Design: a clean Windows install does not preinstall the paid Microsoft Store "HEVC Video
//! Extensions", and GPU vendors (such as NVIDIA) do not ship
//! an HEVC decode MFT; even with a system HEVC MFT installed, some drivers go black or refuse input
//! under `chroma_format_idc == 3` (4:4:4).
//! This module drives the `ID3D11VideoDevice` + `ID3D11VideoContext` Short Slice hardware decode
//! pipeline directly, together with `D3d11AyuvToBgraConverter`,
//! automatic rebuilds on `DXGI_ERROR_DEVICE_REMOVED / RESET` and `take_idr_request()`, closing the
//! loop 1:1 between probing and decoding.
//!
//! @author kongweiguang

#[path = "win_d3d11va_hevc_pool.rs"]
mod pool;

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::warn;
use windows::{
    Win32::Graphics::Direct3D11::{
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Device, ID3D11DeviceContext,
        ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    },
    core::{HRESULT, Interface},
};

pub use crate::codec::win_hevc_dxva::{
    DxvaPicParamsHevc, DxvaPicParamsHevcRext, DxvaQmatrixHevc, DxvaSliceHevcShort,
    build_dxva_pic_params_main, build_dxva_pic_params_rext, build_dxva_qmatrix,
    pack_dxva_hevc_bitstream_and_slices,
};
use crate::{
    codec::{
        win_d3d11_ayuv_shader::D3d11AyuvToBgraConverter,
        win_hevc_dpb::{HevcDpb, HevcParamSetStore, HevcPictureRefs, HevcRefSlot, HevcSliceHeader},
        win_hevc_dxva::dxva_struct_bytes,
        win_hevc_syntax::{
            HevcScalingList, HevcSps, NAL_EOS, NAL_PPS, NAL_SPS, NAL_VPS, hevc_nal_type,
            is_hevc_idr, is_hevc_vcl_slice, split_hevc_annex_b_nals,
        },
    },
    color::{ColorSpace, Nv12Layout, nv12_planes_to_bgra_into_with_scratch},
};
pub use pool::{
    D3d11vaHevcProbe, PROFILE_HEVC_VLD_MAIN_444, check_decoder_profile_and_config,
    is_dxgi_device_lost_hresult, probe_d3d11va_hevc_support,
};
use pool::{
    D3dResult, DecoderSurfacePool, copy_stand_in_texture_slices, create_protected_video_device,
    d3d_err, ensure_nv12_staging, submit_dxva_frame_buffers,
};

struct PendingPicture<'a> {
    sh: HevcSliceHeader,
    slices: Vec<&'a [u8]>,
}

/// Native D3D11VA HEVC (4:2:0 `NV12` + 4:4:4 `AYUV`) hardware video decoder.
pub struct WinD3d11vaHevcDecoder {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    ayuv_converter: D3d11AyuvToBgraConverter,
    nv12_staging: Option<(u32, u32, ID3D11Texture2D)>,
    uv_scratch: Vec<u8>,
    params: HevcParamSetStore,
    dpb: HevcDpb,
    pool: Option<DecoderSurfacePool>,
    feedback_seq: u32,
    stand_in_count: u64,
    pending_idr_request: bool,
}

// SAFETY: the decoder is driven serially by a single viewer decode thread, and `ID3D11Multithread`
// protection was enabled on `ID3D11Device` at creation.
unsafe impl Send for WinD3d11vaHevcDecoder {}

impl WinD3d11vaHevcDecoder {
    /// Creates the native D3D11VA HEVC hardware decoder (the GPU must support HEVC Main 4:2:0 or
    /// Main 4:4:4).
    pub fn new() -> Result<Self, AppError> {
        let probe = probe_d3d11va_hevc_support();
        if !probe.main_nv12 && !probe.main_444_ayuv {
            return Err(AppError::Media(
                "This graphics card does not support D3D11VA HEVC hardware decoding".to_owned(),
            ));
        }
        Self::build_fresh(HevcParamSetStore::default())
    }

    /// Creates a D3D11VA HEVC 4:4:4 decoder whose `DXVA_ModeHEVC_VLD_Main_444` capability has been
    /// checked explicitly.
    pub fn new_444() -> Result<Self, AppError> {
        if !probe_d3d11va_hevc_support().main_444_ayuv {
            return Err(AppError::Media(
                "This graphics card does not support DXVA_ModeHEVC_VLD_Main_444 (AYUV) hardware decoding".to_owned(),
            ));
        }
        Self::build_fresh(HevcParamSetStore::default())
    }

    /// Creates a brand-new multithread-protected D3D11 video device and `AYUV -> BGRA8` GPU
    /// converter, inheriting the parameter set store.
    fn build_fresh(params: HevcParamSetStore) -> Result<Self, AppError> {
        let (device, context, video_device, video_context) = create_protected_video_device()?;
        let ayuv_converter = D3d11AyuvToBgraConverter::new(device.clone(), context.clone())?;
        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            ayuv_converter,
            nv12_staging: None,
            uv_scratch: Vec::new(),
            params,
            dpb: HevcDpb::new(),
            pool: None,
            feedback_seq: 0,
            stand_in_count: 0,
            pending_idr_request: false,
        })
    }

    /// Pre-injects cached `VPS / SPS / PPS` NAL units (so `MfHardwareDecoder` inherits parameter
    /// sets seamlessly when it meets a hot-switched 4:4:4 SPS).
    pub fn ingest_parameter_set_nal(&mut self, nal: &[u8]) -> Result<(), AppError> {
        self.params.insert_nal(nal)
    }

    /// Returns the raw COM pointer address of the currently bound underlying `ID3D11Device` (for
    /// device-lost automatic rebuild tests to check).
    pub fn device_raw_ptr(&self) -> usize {
        self.device.as_raw() as usize
    }

    /// Queries the current removal reason `HRESULT` of the underlying `ID3D11Device` (returns
    /// `S_OK` when the device is healthy).
    fn device_removed_hresult(&self) -> HRESULT {
        // SAFETY: a read-only query of the D3D11 device's current removal reason.
        unsafe { self.device.GetDeviceRemovedReason() }
            .err()
            .map_or(HRESULT(0), |e| e.code())
    }

    /// Checks the given D3D11/DXGI `HRESULT`: if it is a device lost/reset, rebuilds the D3D11
    /// device immediately and sets `pending_idr_request`.
    pub fn handle_device_lost_hresult(&mut self, hr: HRESULT) -> Result<bool, AppError> {
        if !is_dxgi_device_lost_hresult(hr) {
            return Ok(false);
        }
        let reason = self.device_removed_hresult();
        warn!(
            "D3D11VA HEVC 检测到显卡设备重置/移除（hr={hr:?}, reason={reason:?}），自动重建设备并请求 IDR"
        );
        self.pool = None;
        self.nv12_staging = None;
        self.dpb.clear();
        self.pending_idr_request = true;
        let (device, context, video_device, video_context) = create_protected_video_device()?;
        self.ayuv_converter = D3d11AyuvToBgraConverter::new(device.clone(), context.clone())?;
        self.device = device;
        self.context = context;
        self.video_device = video_device;
        self.video_context = video_context;
        Ok(true)
    }

    /// Parses a whole Annex-B HEVC access unit, updating parameter sets, submitting DXVA hardware
    /// decoding and reading back the final `BGRA8` image in turn.
    fn decode_access_unit(
        &mut self,
        packet: &EncodedFrame,
        started: Instant,
        dst_bgra: &mut Vec<u8>,
    ) -> D3dResult<Option<DecodedFrame>> {
        let mut last_surface: Option<(usize, u32, u32, u8)> = None;
        let mut pending: Option<PendingPicture<'_>> = None;
        for nal in split_hevc_annex_b_nals(&packet.payload) {
            let Some(t) = hevc_nal_type(nal) else {
                continue;
            };
            if is_hevc_vcl_slice(t) {
                if nal.len() < 3 {
                    continue;
                }
                if (nal[2] & 0x80) != 0 {
                    if let Some(pic) = pending.take() {
                        last_surface = self.decode_one_picture(pic)?.or(last_surface);
                    }
                    let sh = HevcSliceHeader::parse(nal, &self.params).map_err(|e| (e, None))?;
                    pending = Some(PendingPicture {
                        sh,
                        slices: vec![nal],
                    });
                } else if let Some(pic) = pending.as_mut() {
                    pic.slices.push(nal);
                } else {
                    self.pending_idr_request = true;
                    return Err((
                        AppError::Media(
                            "Received an HEVC slice missing the first-segment flag".to_owned(),
                        ),
                        None,
                    ));
                }
            } else if matches!(t, NAL_VPS | NAL_SPS | NAL_PPS) {
                self.params.insert_nal(nal).map_err(|e| (e, None))?;
            } else if t == NAL_EOS {
                if let Some(pic) = pending.take() {
                    last_surface = self.decode_one_picture(pic)?.or(last_surface);
                }
                self.dpb.mark_end_of_sequence();
            }
        }
        if let Some(pic) = pending.take() {
            last_surface = self.decode_one_picture(pic)?.or(last_surface);
        }
        let Some((surface_idx, width, height, chroma_idc)) = last_surface else {
            return Ok(None);
        };
        self.readback_decoded_surface(surface_idx, width, height, chroma_idc, dst_bgra)?;
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra8,
            data: std::mem::take(dst_bgra),
        }))
    }

    /// Runs DPB reference resolution, DXVA buffer submission and DPB commit for a single HEVC
    /// picture whose slices have been aggregated.
    fn decode_one_picture(
        &mut self,
        pic: PendingPicture<'_>,
    ) -> D3dResult<Option<(usize, u32, u32, u8)>> {
        let pps = self.params.pps(pic.sh.pps_id).map_err(|e| (e, None))?;
        let sps = self.params.sps(pps.sps_id).map_err(|e| (e, None))?;
        if !matches!(sps.chroma_format_idc, 1 | 3)
            || sps.bit_depth_luma != 8
            || sps.bit_depth_chroma != 8
        {
            let msg = format!(
                "D3D11VA HEVC only supports 8-bit 4:2:0 or 4:4:4, actual chroma={}, depth={}",
                sps.chroma_format_idc, sps.bit_depth_luma
            );
            return Err((AppError::Media(msg), None));
        }
        self.ensure_pool(&sps)?;
        let pool_len = self.pool.as_ref().expect("pool ensured").views.len();
        let mut alloc_stand_in = |refs: &[HevcRefSlot]| {
            (0..pool_len).find(|&idx| !refs.iter().any(|r| r.surface_idx == idx))
        };
        let pic_refs = match self.dpb.begin_picture(&pic.sh, &sps, &mut alloc_stand_in) {
            Ok(Some(refs)) => refs,
            Ok(None) => return Ok(None),
            Err(err) => {
                self.pending_idr_request = true;
                return Err((err, None));
            }
        };
        if !pic_refs.stand_in_indices.is_empty() {
            self.populate_stand_in_surfaces(&pic_refs);
        }
        let surface_idx = self.acquire_free_surface().map_err(|e| (e, None))?;
        self.feedback_seq = self.feedback_seq.wrapping_add(1).max(1);
        let base_pp = build_dxva_pic_params_main(
            &sps,
            &pps,
            &pic.sh,
            self.dpb.refs(),
            &pic_refs,
            surface_idx,
            self.feedback_seq,
        );
        let qm = sps.scaling_list_enabled().then(|| {
            let sl = pps.scaling_list.as_ref().or(sps.scaling_list.as_ref());
            build_dxva_qmatrix(&sl.cloned().unwrap_or_else(HevcScalingList::defaults))
        });
        let pool_ref = self.pool.as_ref().expect("pool ensured");
        let rext_storage;
        let pp_bytes = if sps.chroma_format_idc == 3 {
            rext_storage = build_dxva_pic_params_rext(base_pp, &sps, &pps);
            dxva_struct_bytes(&rext_storage)
        } else {
            dxva_struct_bytes(&base_pp)
        };
        submit_dxva_frame_buffers(
            &self.video_context,
            pool_ref,
            surface_idx,
            pp_bytes,
            qm.as_ref(),
            &pic.slices,
        )?;
        self.dpb
            .commit_decoded_picture(surface_idx, pic_refs.poc)
            .map_err(|e| (e, None))?;
        Ok(pic.sh.pic_output.then_some((
            surface_idx,
            sps.display_width,
            sps.display_height,
            sps.chroma_format_idc,
        )))
    }

    /// Lazily creates or rebuilds the DXVA decoder and texture array pool by the current SPS
    /// resolution and chroma format.
    fn ensure_pool(&mut self, sps: &HevcSps) -> D3dResult<()> {
        let count = usize::from(sps.max_dec_pic_buffering) + 4;
        let key = (
            sps.coded_width,
            sps.coded_height,
            count,
            sps.chroma_format_idc,
        );
        if self.pool.as_ref().is_some_and(|p| p.key == key) {
            return Ok(());
        }
        self.pool = None;
        self.dpb.clear_refs();
        self.pool = Some(DecoderSurfacePool::create(
            &self.device,
            &self.video_device,
            sps,
            count,
            key,
        )?);
        Ok(())
    }

    /// Copies the latest valid reference frame content in VRAM into the stand-in reference slot,
    /// preventing uninitialized VRAM from causing macroblock corruption.
    fn populate_stand_in_surfaces(&mut self, pic_refs: &HevcPictureRefs) {
        if let Some(pool) = self.pool.as_ref()
            && let Some((_, src_slot)) = self
                .dpb
                .refs()
                .iter()
                .enumerate()
                .filter(|(i, _)| !pic_refs.stand_in_indices.contains(i))
                .max_by_key(|(_, r)| r.poc)
        {
            let refs = self.dpb.refs();
            let dst_slices = pic_refs
                .stand_in_indices
                .iter()
                .map(|&idx| refs[idx].surface_idx as u32);
            copy_stand_in_texture_slices(
                &self.context,
                &pool.texture,
                src_slot.surface_idx as u32,
                dst_slices,
            );
        }
        self.stand_in_count += pic_refs.stand_in_indices.len() as u64;
    }

    /// Rotates through the decode texture array pool to request a free surface index not currently
    /// referenced by the DPB.
    fn acquire_free_surface(&mut self) -> Result<usize, AppError> {
        let pool = self
            .pool
            .as_mut()
            .ok_or_else(|| AppError::Media("The decode surface pool is not ready".to_owned()))?;
        let n = pool.views.len();
        for offset in 0..n {
            let idx = (pool.next_cursor + offset) % n;
            if !self.dpb.is_surface_referenced(idx) {
                pool.next_cursor = (idx + 1) % n;
                return Ok(idx);
            }
        }
        Err(AppError::Media(format!(
            "The D3D11VA surface pool is exhausted ({n} slots)"
        )))
    }

    /// Reads back the just decoded surface slice as `BGRA8` (4:4:4 through the HLSL GPU shader,
    /// 4:2:0 through NV12 staging).
    fn readback_decoded_surface(
        &mut self,
        surface_idx: usize,
        width: u32,
        height: u32,
        chroma_idc: u8,
        dst_bgra: &mut Vec<u8>,
    ) -> D3dResult<()> {
        let (tex, aligned_w, aligned_h) = {
            let p = self.pool.as_ref().expect("pool ensured");
            (p.texture.clone(), p.aligned_width, p.aligned_height)
        };
        if chroma_idc == 3 {
            return self
                .ayuv_converter
                .convert_ayuv_slice_to_bgra_into(&tex, surface_idx as u32, width, height, dst_bgra)
                .map_err(|e| {
                    let hr = self.device_removed_hresult();
                    (e, is_dxgi_device_lost_hresult(hr).then_some(hr))
                });
        }
        let (even_w, even_h, bgra_stride) = ((width & !1).max(2), (height & !1).max(2), width * 4);
        dst_bgra.resize((bgra_stride as usize) * (height as usize), 0);
        let staging =
            ensure_nv12_staging(&self.device, &mut self.nv12_staging, aligned_w, aligned_h)?;
        // SAFETY: copies the decode array slice into single-layer NV12 staging, maps it and
        // converts directly to BGRA8 with SIMD and no intermediate copy, then `Unmap`s immediately.
        unsafe {
            let src_res: ID3D11Resource = tex.cast().map_err(|e| d3d_err("tex cast", e))?;
            let dst_res: ID3D11Resource = staging.cast().map_err(|e| d3d_err("stg cast", e))?;
            self.context.CopySubresourceRegion(
                &dst_res,
                0,
                0,
                0,
                0,
                &src_res,
                surface_idx as u32,
                None,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| d3d_err("Map(NV12 Staging)", e))?;
            let pitch = mapped.RowPitch as usize;
            let res = if mapped.pData.is_null() || pitch < even_w as usize {
                Err(AppError::Media("Invalid NV12 staging mapping".to_owned()))
            } else {
                Nv12Layout::with_strides(even_w, even_h, mapped.RowPitch, mapped.RowPitch).and_then(
                    |l| {
                        let base = mapped.pData.cast::<u8>();
                        let y = std::slice::from_raw_parts(base, l.y_len);
                        let uv_ptr = base.add((aligned_h as usize) * pitch);
                        let uv = std::slice::from_raw_parts(uv_ptr, l.uv_len);
                        nv12_planes_to_bgra_into_with_scratch(
                            y,
                            uv,
                            l,
                            ColorSpace::Bt709Limited,
                            bgra_stride,
                            &mut self.uv_scratch,
                            dst_bgra,
                        )
                    },
                )
            };
            self.context.Unmap(&dst_res, 0);
            res.map_err(|e| (e, None))
        }
    }
}

impl VideoDecoder for WinD3d11vaHevcDecoder {
    /// Returns the fixed protocol type `VideoCodecKind::Hevc`.
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::Hevc
    }

    /// Marks the native D3D11VA HEVC decoder as a hardware accelerated implementation.
    fn is_hardware(&self) -> bool {
        true
    }

    /// Decodes a single HEVC compressed packet and returns a newly allocated `BGRA8` frame.
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_into(packet, &mut bgra)
    }

    /// Decodes a single HEVC compressed packet reusing the `dst_bgra` output buffer; on device loss
    /// it rebuilds automatically and tries to recover the IDR in place.
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        let started = Instant::now();
        match self.decode_access_unit(packet, started, dst_bgra) {
            Ok(frame) => Ok(frame),
            Err((err, maybe_hr)) => {
                let dev_hr = maybe_hr.unwrap_or_else(|| self.device_removed_hresult());
                if self.handle_device_lost_hresult(dev_hr)? {
                    let has_idr = split_hevc_annex_b_nals(&packet.payload)
                        .into_iter()
                        .filter_map(hevc_nal_type)
                        .any(is_hevc_idr);
                    if has_idr
                        && let Ok(recovered) = self.decode_access_unit(packet, started, dst_bgra)
                    {
                        self.pending_idr_request = false;
                        return Ok(recovered);
                    }
                }
                Err(err)
            }
        }
    }

    /// Clears the HEVC DPB reference frame table and waits for the next IRAP keyframe to re-anchor.
    fn flush(&mut self) {
        self.dpb.clear();
    }

    /// Atomically takes and clears the flag for the IDR keyframe recovery request to send to the
    /// remote.
    fn take_idr_request(&mut self) -> bool {
        std::mem::replace(&mut self.pending_idr_request, false)
    }
}
