//! macOS native VideoToolbox hardware low-latency video decoder (H.264 / HEVC, supporting 4:2:0
//! `NV12`, 4:4:4 `444v` and 10-bit `P010`):
//! dynamically extracts Annex-B parameter sets to build `CMVideoFormatDescription`, converts VCL
//! NALs to 4-byte AVCC/HVCC for decoding,
//! supports native HEVC 4:4:4 RExt `444v` hardware decoding (falling back gracefully to
//! `32BGRA`/`420v` when unsupported) and reuses `mac_vt_ffi_pixel` to convert to `BGRA8`,
//! with an integrated `kVTInvalidSessionErr (-12903)` sleep recovery and 250ms IDR throttling state
//! machine.
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

use std::{ffi::c_void, ptr, time::Instant};

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{info, warn};

use crate::codec::{
    annex_b::ParameterSetCache,
    mac_vt_ffi::{
        CfDictBuilder, CfRef, CfTypeRef, CmTime, CvPixelBufferRef, K_CF_ALLOCATOR_DEFAULT,
        K_CF_BOOLEAN_TRUE, K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY,
        K_CV_PIXEL_BUFFER_LOCK_READ_ONLY, K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY,
        K_CV_PIXEL_FORMAT_TYPE_32BGRA, K_CV_PIXEL_FORMAT_TYPE_420V, K_CV_PIXEL_FORMAT_TYPE_444V,
        K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO, K_VT_DEC_SPEC_ENABLE_HW, K_VT_DEC_SPEC_REQUIRE_HW,
        K_VT_DECOMP_PROP_REAL_TIME, OsStatus, VtDecodeScratchBuffers,
        VtDecompressionOutputCallbackRecord, VtDecompressionSessionRef, cf_release,
        convert_decoded_pixel_buffer_to_bgra, cv_pixel_buffer_lock_base_address,
        cv_pixel_buffer_unlock_base_address,
        mac_vt_sample::{build_avcc_sample_buffer, build_video_format_description},
        vt_codec_type, vt_decompression_session_create, vt_decompression_session_decode_frame,
        vt_decompression_session_invalidate, vt_decompression_session_wait_for_asynchronous_frames,
        vt_is_hardware_decode_supported, vt_set_property,
    },
    mac_vt_policy::VtDecodeRecoveryState,
};

/// `VTDecompressionSessionRef` RAII guard: strictly waits for async frames to finish first, then
/// `Invalidate`, and finally `CFRelease`.
struct VtDecompressionSessionGuard {
    raw: VtDecompressionSessionRef,
}

impl Drop for VtDecompressionSessionGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: follows the Apple VideoToolbox decode session destruction order.
            unsafe {
                vt_decompression_session_wait_for_asynchronous_frames(self.raw);
                vt_decompression_session_invalidate(self.raw);
                cf_release(self.raw as CfTypeRef);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// Single-frame synchronous decode callback result slot (heap-stable allocation held exclusively by
/// `MacVtDecoder`, with a lifetime strictly longer than `VTDecompressionSession`).
struct DecodeCallbackSlot {
    status: OsStatus,
    width: u32,
    height: u32,
    bgra_out: Vec<u8>,
    convert_error: Option<AppError>,
    scratch: VtDecodeScratchBuffers,
    delivered: bool,
}

impl DecodeCallbackSlot {
    /// Builds a reusable heap-stable decode result slot.
    fn new() -> Self {
        Self {
            status: 0,
            width: 0,
            height: 0,
            bgra_out: Vec::new(),
            convert_error: None,
            scratch: VtDecodeScratchBuffers::default(),
            delivered: false,
        }
    }

    /// Clears the state flags before each frame is decoded, keeping the capacity of `bgra_out` and
    /// each plane conversion scratch buffer.
    fn prepare_for_frame(&mut self) {
        self.status = 0;
        self.width = 0;
        self.height = 0;
        self.convert_error = None;
        self.delivered = false;
    }
}

/// macOS VideoToolbox hardware video decoder (supporting hardware decoding of H.264 / HEVC 4:2:0,
/// 4:4:4 and 10-bit P010).
pub struct MacVtDecoder {
    /// Field order invariant: `session` must be dropped before `decode_slot`, so the result slot is
    /// only released after callbacks have fully stopped.
    session: Option<VtDecompressionSessionGuard>,
    format_desc: Option<CfRef>,
    codec: VideoCodecKind,
    current_hdr10: bool,
    current_chroma_444: bool,
    param_cache: ParameterSetCache,
    recovery: VtDecodeRecoveryState,
    pending_idr_request: bool,
    avcc_scratch: Vec<u8>,
    decode_slot: Box<DecodeCallbackSlot>,
}

// SAFETY: `MacVtDecoder` is operated exclusively by a single dedicated decode thread, and output
// callbacks complete on the same calling thread or inside the drain barrier.
unsafe impl Send for MacVtDecoder {}

impl MacVtDecoder {
    /// Creates the macOS VideoToolbox hardware decoder, checking local hardware decode support
    /// first.
    pub fn new(codec: VideoCodecKind) -> Result<Self, AppError> {
        let Some(codec_type) = vt_codec_type(codec) else {
            return Err(AppError::Media(format!(
                "The macOS VideoToolbox hardware decoder does not support {codec:?}"
            )));
        };
        // SAFETY: `VTIsHardwareDecodeSupported` is a thread-safe pure query C API.
        let supported = unsafe { vt_is_hardware_decode_supported(codec_type) != 0 };
        if !supported {
            return Err(AppError::Media(format!(
                "This macOS device does not support {codec:?} VideoToolbox hardware decoding"
            )));
        }
        Ok(Self {
            session: None,
            format_desc: None,
            codec,
            current_hdr10: false,
            current_chroma_444: false,
            param_cache: ParameterSetCache::new(),
            recovery: VtDecodeRecoveryState::new(),
            pending_idr_request: false,
            avcc_scratch: Vec::with_capacity(256 * 1024),
            decode_slot: Box::new(DecodeCallbackSlot::new()),
        })
    }

    /// Returns the human-readable display name of the hardware decode backend.
    pub fn friendly_name(&self) -> &'static str {
        match self.codec {
            VideoCodecKind::H264 => "Apple VideoToolbox H.264 Hardware Decoder",
            VideoCodecKind::Hevc => "Apple VideoToolbox HEVC Hardware Decoder",
            VideoCodecKind::Av1 => "Apple VideoToolbox AV1",
        }
    }

    /// Consumes one upstream IDR request flag protected by the 250ms throttle.
    pub fn take_idr_request(&mut self) -> bool {
        std::mem::take(&mut self.pending_idr_request)
    }

    /// Rebuilds `VTDecompressionSession` by the current parameter sets, HDR10 and 4:4:4 chroma
    /// flags (4:4:4 prefers requesting `444v`, falling back to `32BGRA`/`420v` when unsupported).
    fn recreate_session(&mut self, is_hdr10: bool, is_chroma_444: bool) -> Result<(), AppError> {
        self.session = None;
        self.format_desc = None;

        let fmt = build_video_format_description(self.codec, &self.param_cache)?;
        let use_p010 = is_hdr10 && self.codec == VideoCodecKind::Hevc;
        let candidates: &[u32] = if use_p010 {
            &[K_CV_PIXEL_FORMAT_TYPE_P010_VIDEO]
        } else if is_chroma_444 {
            &[
                K_CV_PIXEL_FORMAT_TYPE_444V,
                K_CV_PIXEL_FORMAT_TYPE_32BGRA,
                K_CV_PIXEL_FORMAT_TYPE_420V,
            ]
        } else {
            &[K_CV_PIXEL_FORMAT_TYPE_420V]
        };

        let mut last_status: OsStatus = -1;
        let mut created_session: VtDecompressionSessionRef = ptr::null_mut();
        let mut selected_format: u32 = K_CV_PIXEL_FORMAT_TYPE_420V;

        for &pixel_format in candidates {
            let io_surface = CfDictBuilder::new(0)?;
            let mut dest_attrs = CfDictBuilder::new(2)?;
            let mut decoder_spec = CfDictBuilder::new(2)?;
            // SAFETY: read-only system static string constants.
            unsafe {
                dest_attrs.set_i32(K_CV_PIXEL_BUFFER_PIXEL_FORMAT_TYPE_KEY, pixel_format as i32)?;
                dest_attrs.set_raw(
                    K_CV_PIXEL_BUFFER_IO_SURFACE_PROPERTIES_KEY,
                    io_surface.as_dict(),
                );
                decoder_spec.set_bool(K_VT_DEC_SPEC_ENABLE_HW, true);
                decoder_spec.set_bool(K_VT_DEC_SPEC_REQUIRE_HW, true);
            }
            drop(io_surface);

            let callback_record = VtDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(vt_decode_output_callback),
                decompression_output_ref_con: ptr::null_mut(),
            };
            let mut raw_session: VtDecompressionSessionRef = ptr::null_mut();
            // SAFETY: the parameter dictionary and format description are valid during the call.
            let status = unsafe {
                vt_decompression_session_create(
                    K_CF_ALLOCATOR_DEFAULT,
                    fmt.as_ptr(),
                    decoder_spec.as_dict(),
                    dest_attrs.as_dict(),
                    &callback_record,
                    &mut raw_session,
                )
            };
            if status == 0 && !raw_session.is_null() {
                created_session = raw_session;
                selected_format = pixel_format;
                break;
            }
            last_status = status;
        }

        if created_session.is_null() {
            return Err(AppError::Media(format!(
                "VTDecompressionSessionCreate failed: OSStatus={last_status}, hdr10={is_hdr10}, 444={is_chroma_444}"
            )));
        }

        // SAFETY: system static keys are read-only.
        unsafe {
            let rt_st = vt_set_property(
                created_session,
                K_VT_DECOMP_PROP_REAL_TIME,
                K_CF_BOOLEAN_TRUE,
            );
            if rt_st != 0 {
                warn!(status = rt_st, "VideoToolbox 解码会话拒绝 RealTime 属性");
            }
        }

        self.format_desc = Some(fmt);
        self.session = Some(VtDecompressionSessionGuard {
            raw: created_session,
        });
        self.current_hdr10 = is_hdr10;
        self.current_chroma_444 = is_chroma_444;
        info!(
            codec = ?self.codec,
            hdr10 = is_hdr10,
            chroma_444 = is_chroma_444,
            out_fourcc = format_args!("0x{selected_format:08X}"),
            "Apple VideoToolbox 硬件解码会话就绪"
        );
        Ok(())
    }

    /// Handles decode failures uniformly (including `-12903` sleep invalidation and rebuilding the
    /// session when consecutive errors exceed the threshold + 250ms IDR throttling).
    fn handle_decode_failure(&mut self, os_status: OsStatus, now: Instant) {
        let action = self.recovery.on_decode_error(os_status, now);
        if action.should_recreate_session {
            warn!(
                codec = ?self.codec,
                os_status,
                recreates = self.recovery.session_recreate_count(),
                "VideoToolbox 解码会话触发重建（含 kVTInvalidSessionErr -12903 休眠恢复）"
            );
            if self.param_cache.has_complete_sets(self.codec) {
                if let Err(err) = self.recreate_session(self.current_hdr10, self.current_chroma_444)
                {
                    warn!("重建 VideoToolbox 解码会话失败：{err}");
                }
            } else {
                self.session = None;
                self.format_desc = None;
            }
        }
        if action.should_request_idr {
            self.pending_idr_request = true;
        }
    }

    /// Decodes a single frame, reusing the caller's `dst_bgra` buffer and the internal plane
    /// scratch buffers.
    fn decode_with_bgra_buffer(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        let now = Instant::now();
        let flags = packet.header.frame_flags().unwrap_or_default();
        let is_hdr10 = flags.is_hdr10();
        let is_chroma_444 = !is_hdr10 && flags.is_chroma_444();

        self.avcc_scratch.clear();
        let update = self.param_cache.extract_and_strip_to_avcc(
            self.codec,
            &packet.payload,
            &mut self.avcc_scratch,
        )?;

        if (update.changed
            || self.session.is_none()
            || self.current_hdr10 != is_hdr10
            || self.current_chroma_444 != is_chroma_444)
            && update.complete
            && let Err(err) = self.recreate_session(is_hdr10, is_chroma_444)
        {
            warn!("创建/重建 VideoToolbox 解码会话失败，等待下一个 IDR：{err}");
            self.handle_decode_failure(-1, now);
            return Ok(None);
        }

        let is_idr = flags.is_key_frame() || update.summary.has_idr;
        if self.session.is_none() || self.format_desc.is_none() {
            if self.recovery.try_request_idr(now) {
                self.pending_idr_request = true;
            }
            return Ok(None);
        }
        if update.vcl_nal_count == 0 || self.avcc_scratch.is_empty() {
            return Ok(None);
        }

        let (accept, req_idr) = self.recovery.gate_incoming_frame(is_idr, now);
        if !accept {
            if req_idr {
                self.pending_idr_request = true;
            }
            return Ok(None);
        }

        let sample_buffer = build_avcc_sample_buffer(
            &self.avcc_scratch,
            self.format_desc
                .as_ref()
                .ok_or_else(|| AppError::Media("Missing CMVideoFormatDescription".to_owned()))?
                .as_ptr(),
        )?;
        let session_raw = self
            .session
            .as_ref()
            .ok_or_else(|| AppError::Media("Missing VTDecompressionSession".to_owned()))?
            .raw;

        std::mem::swap(&mut self.decode_slot.bgra_out, dst_bgra);
        self.decode_slot.prepare_for_frame();
        let slot_ptr = (&raw mut *self.decode_slot).cast::<c_void>();

        let mut info_flags: u32 = 0;
        // SAFETY: `decode_slot` is heap-stable with a lifetime longer than `session`, and the async
        // fallback branch synchronizes immediately with `WaitForAsynchronousFrames`.
        let decode_status = unsafe {
            let st = vt_decompression_session_decode_frame(
                session_raw,
                sample_buffer.as_mut_ptr(),
                0,
                slot_ptr,
                &mut info_flags,
            );
            if st == 0 && !self.decode_slot.delivered {
                let _ = vt_decompression_session_wait_for_asynchronous_frames(session_raw);
            }
            st
        };
        drop(sample_buffer);

        let slot_status = self.decode_slot.status;
        let slot_width = self.decode_slot.width;
        let slot_height = self.decode_slot.height;
        let slot_convert_error = self.decode_slot.convert_error.take();
        let slot_delivered = self.decode_slot.delivered;

        if decode_status != 0 || slot_status != 0 {
            std::mem::swap(&mut self.decode_slot.bgra_out, dst_bgra);
            let err_code = if decode_status != 0 {
                decode_status
            } else {
                slot_status
            };
            self.handle_decode_failure(err_code, Instant::now());
            return Ok(None);
        }
        if let Some(err) = slot_convert_error {
            std::mem::swap(&mut self.decode_slot.bgra_out, dst_bgra);
            return Err(err);
        }
        if !slot_delivered || slot_width == 0 || slot_height == 0 {
            std::mem::swap(&mut self.decode_slot.bgra_out, dst_bgra);
            return Ok(None);
        }

        let slot_bgra_out = std::mem::take(&mut self.decode_slot.bgra_out);
        self.recovery.on_decode_success();
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: now.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width: slot_width,
            height: slot_height,
            stride: slot_width.saturating_mul(4),
            pixel_format: PixelFormat::Bgra8,
            data: slot_bgra_out,
        }))
    }
}

impl VideoDecoder for MacVtDecoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_with_bgra_buffer(packet, &mut bgra)
    }

    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        self.decode_with_bgra_buffer(packet, dst_bgra)
    }

    fn flush(&mut self) {
        self.session = None;
        self.format_desc = None;
        self.param_cache.clear();
        self.recovery.reset();
        self.pending_idr_request = false;
    }

    fn take_idr_request(&mut self) -> bool {
        Self::take_idr_request(self)
    }
}

/// VideoToolbox decode output callback: locks the `CVPixelBuffer` read-only and converts it to
/// `BGRA8`.
unsafe extern "C" fn vt_decode_output_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    _info_flags: u32,
    image_buffer: CvPixelBufferRef,
    _presentation_timestamp: CmTime,
    _presentation_duration: CmTime,
) {
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: `source_frame_ref_con` points at the heap-stable address of
    // `MacVtDecoder::decode_slot`.
    let slot = unsafe { &mut *source_frame_ref_con.cast::<DecodeCallbackSlot>() };
    slot.status = status;
    if status != 0 || image_buffer.is_null() {
        return;
    }

    // SAFETY: locked read-only and unlocked in a pair after the conversion.
    let lock_st = unsafe {
        cv_pixel_buffer_lock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY)
    };
    if lock_st != 0 {
        slot.convert_error = Some(AppError::Media(format!(
            "Failed to lock the decode CVPixelBuffer: status={lock_st}"
        )));
        return;
    }

    // SAFETY: the valid `image_buffer` was successfully locked read-only above.
    let conv = unsafe {
        convert_decoded_pixel_buffer_to_bgra(image_buffer, &mut slot.scratch, &mut slot.bgra_out)
    };

    // SAFETY: unlocks in a pair with `cv_pixel_buffer_lock_base_address` above.
    unsafe { cv_pixel_buffer_unlock_base_address(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };

    match conv {
        Ok((w, h)) => {
            slot.width = w;
            slot.height = h;
            slot.delivered = true;
        }
        Err(err) => slot.convert_error = Some(err),
    }
}
