//! Windows native Media Foundation hardware low-latency video decoder (H.264 / HEVC):
//! supports synchronous and async hardware MFTs, picks the output subtype precisely by real bit
//! depth and chroma (8-bit 4:2:0 must take `NV12` to keep the GPU fast path),
//! dynamic renegotiation on `MF_E_TRANSFORM_STREAM_CHANGE`, and when it meets HEVC 4:4:4 RExt
//! (`chroma_format_idc == 3`)
//! a seamless hot switch to native `WinD3d11vaHevcDecoder` hardware decoding.
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::{debug, info, warn};
use windows::{
    Win32::Media::MediaFoundation::{
        CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFDXGIBuffer, IMFMediaBuffer,
        IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER,
    },
    core::Interface,
};

use crate::codec::{
    probe::CodecBackendKind,
    win_d3d11va_hevc::WinD3d11vaHevcDecoder,
    win_hevc_syntax::{NAL_PPS, NAL_SPS, NAL_VPS, hevc_nal_type, split_hevc_annex_b_nals},
    win_mf_common::{
        ActivatedMftGuard, AsyncMftEvents, MfRuntimeGuard, allocate_output_sample,
        create_memory_sample, find_hardware_mfts, query_output_stream_requirements,
        unlock_and_query_async,
    },
    win_mf_d3d::{
        DirectBgraOutputSpec, MfD3d11Context, StagingTextureCache, codec_api_set_bool,
        try_attach_d3d11_manager, try_convert_dxgi_nv12_direct_to_bgra,
    },
    win_mf_dec_format::{
        DecoderPixelFormat, DecoderScratchBuffers, OutputFormatInfo, StreamFormatHint,
        SurfaceExtractSpec, configure_decoder_input_type, convert_scratch_surface_to_bgra,
        extract_decoder_surface_to_scratch, preferred_decoder_output_order,
        select_decoder_output_type, sniff_packet_stream_format,
    },
};

const ASYNC_DECODE_EVENT_TIMEOUT_MS: u64 = 200;

/// Windows Media Foundation hardware video decoder (H.264 / HEVC, supporting a native D3D11VA hot
/// switch for HEVC 4:4:4).
/// The field declaration order strictly guarantees the event generator/MFT/activation
/// object/staging/D3D11 are released first, with `MFShutdown` called last.
pub struct MfHardwareDecoder {
    hevc_d3d11va_444: Option<WinD3d11vaHevcDecoder>,
    hevc_cached_param_nals: [Option<Vec<u8>>; 3],
    events: AsyncMftEvents,
    transform: IMFTransform,
    activate: IMFActivate,
    staging: StagingTextureCache,
    d3d11: Option<MfD3d11Context>,
    codec: VideoCodecKind,
    backend: CodecBackendKind,
    friendly_name: String,
    provides_output_samples: bool,
    output_sample_size: u32,
    output_format: OutputFormatInfo,
    stream_hint: StreamFormatHint,
    packets_fed_to_mft: u64,
    scratch: DecoderScratchBuffers,
    _runtime: MfRuntimeGuard,
}

// SAFETY: `MfHardwareDecoder` is used exclusively on a single dedicated decode OS thread, and
// COM/D3D11 have multithread protection enabled.
unsafe impl Send for MfHardwareDecoder {}

impl MfHardwareDecoder {
    /// Activates and initializes the local highest priority hardware MFT decoder (NVDEC / AMF / QSV
    /// / D3D11VA and so on).
    pub fn new(codec: VideoCodecKind) -> Result<Self, AppError> {
        let _probe_rt = MfRuntimeGuard::acquire()?;
        let candidates = find_hardware_mfts(codec, false)?;
        if candidates.is_empty() {
            return Err(AppError::Media(format!(
                "No Media Foundation hardware decoder supporting {codec:?} was detected on this computer"
            )));
        }
        let mut last_error = String::new();
        for cand in candidates {
            match Self::activate_candidate(
                cand.activate,
                codec,
                cand.descriptor.backend,
                cand.descriptor.friendly_name,
            ) {
                Ok(decoder) => return Ok(decoder),
                Err(err) => {
                    warn!("尝试激活硬件解码器候选失败：{err}");
                    last_error = err.to_string();
                }
            }
        }
        Err(AppError::Media(format!(
            "All {codec:?} hardware decoder candidates failed to initialize: {last_error}"
        )))
    }

    /// Returns the current decoder's hardware backend identifier.
    pub fn backend(&self) -> CodecBackendKind {
        self.backend
    }

    /// Returns the current decoder's MFT friendly name.
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// Returns the output pixel format currently negotiated by the MFT (for format preference tests
    /// to check).
    pub fn negotiated_pixel_format(&self) -> DecoderPixelFormat {
        self.output_format.pixel_format
    }

    /// Activates a single candidate hardware decode MFT, attaches the D3D11 manager and negotiates
    /// the output subtype by the initial format hint.
    fn activate_candidate(
        activate: IMFActivate,
        codec: VideoCodecKind,
        backend: CodecBackendKind,
        friendly_name: String,
    ) -> Result<Self, AppError> {
        let runtime = MfRuntimeGuard::acquire()?;
        // SAFETY: activates the hardware decode MFT, protected against leaks by `ActivatedMftGuard`
        // immediately.
        let transform: IMFTransform = unsafe {
            activate.ActivateObject().map_err(|err| {
                AppError::Media(format!("ActivateObject({friendly_name}) failed: {err}"))
            })?
        };
        let guard = ActivatedMftGuard::new(activate);
        let is_async = unlock_and_query_async(&transform)?;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let d3d11 = try_attach_d3d11_manager(&transform, backend);
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            let _ = codec_api_set_bool(&api, &CODECAPI_AVLowLatencyMode, true);
        }

        let initial_hint = StreamFormatHint::default();
        configure_decoder_input_type(&transform, codec)?;
        let output_format = select_decoder_output_type(&transform, initial_hint)?;
        let (provides_output_samples, output_sample_size) =
            query_output_stream_requirements(&transform)?;
        let events = AsyncMftEvents::new(&transform, is_async)?;

        // SAFETY: starts the decode stream.
        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        debug!(
            ?codec,
            ?backend,
            name = %friendly_name,
            pixel_format = ?output_format.pixel_format,
            "MF 硬件解码器启动完成"
        );

        Ok(Self {
            hevc_d3d11va_444: None,
            hevc_cached_param_nals: [None, None, None],
            events,
            transform,
            activate: guard.into_inner(),
            staging: StagingTextureCache::new(),
            d3d11,
            codec,
            backend,
            friendly_name,
            provides_output_samples,
            output_sample_size,
            output_format,
            stream_hint: initial_hint,
            packets_fed_to_mft: 0,
            scratch: DecoderScratchBuffers::default(),
            _runtime: runtime,
        })
    }

    /// Sniffs the inbound SPS bit depth and chroma, caching HEVC parameter sets and hot switching
    /// seamlessly to native HEVC 4:4:4 hardware decoding or correcting the output subtype as
    /// needed.
    fn update_stream_format_routing(&mut self, annex_b: &[u8]) -> Result<(), AppError> {
        if self.codec == VideoCodecKind::Hevc {
            for nal in split_hevc_annex_b_nals(annex_b) {
                if let Some(idx) = match hevc_nal_type(nal) {
                    Some(NAL_VPS) => Some(0),
                    Some(NAL_SPS) => Some(1),
                    Some(NAL_PPS) => Some(2),
                    _ => None,
                } {
                    self.hevc_cached_param_nals[idx] = Some(nal.to_vec());
                }
            }
        }
        let Some(new_hint) = sniff_packet_stream_format(self.codec, annex_b) else {
            return Ok(());
        };
        let was_444 = self.codec == VideoCodecKind::Hevc && self.stream_hint.chroma_format_idc == 3;
        let now_444 = self.codec == VideoCodecKind::Hevc && new_hint.chroma_format_idc == 3;
        self.stream_hint = new_hint;
        if now_444 {
            if self.hevc_d3d11va_444.is_none() {
                info!("检测到 HEVC 4:4:4 RExt SPS，无缝切换至原生 WinD3d11vaHevcDecoder 硬解");
                let mut va_dec = WinD3d11vaHevcDecoder::new_444()?;
                for nal in self.hevc_cached_param_nals.iter().flatten() {
                    let _ = va_dec.ingest_parameter_set_nal(nal);
                }
                self.hevc_d3d11va_444 = Some(va_dec);
            }
            return Ok(());
        }
        if was_444 {
            self.hevc_d3d11va_444 = None;
            self.flush_mft_only();
        }
        let wanted = preferred_decoder_output_order(self.stream_hint)[0];
        if self.packets_fed_to_mft == 0
            && self.output_format.pixel_format != wanted
            && let Ok(fmt) = select_decoder_output_type(&self.transform, self.stream_hint)
        {
            self.output_format = fmt;
            if let Ok((provides, size)) = query_output_stream_requirements(&self.transform) {
                (self.provides_output_samples, self.output_sample_size) = (provides, size);
            }
        }
        Ok(())
    }

    /// Wraps a single compressed packet as an `IMFSample` and delivers it to input stream 0 of the
    /// hardware decode MFT.
    fn feed_packet(&mut self, packet: &EncodedFrame) -> Result<(), AppError> {
        let timestamp_100ns = (packet.header.capture_timestamp_us as i64).saturating_mul(10);
        let sample = create_memory_sample(&packet.payload, timestamp_100ns, 166_667)?;
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_DECODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 && self.events.wait_for_event_until(deadline)? {}
        }
        // SAFETY: sends the sample into input stream 0; the async `need_input` count is only
        // decremented after it is accepted.
        let res = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        let accepted = match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                let _ = self.poll_decoded_sample()?;
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF decoder ProcessInput failed: {e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF decoder ProcessInput failed: {err}"
            ))),
        };
        if accepted.is_ok() {
            self.packets_fed_to_mft += 1;
            if self.events.is_async() {
                self.events.need_input = self.events.need_input.saturating_sub(1);
            }
        }
        accepted
    }

    /// Polls the hardware decode MFT for output samples, handling async event tokens and
    /// `STREAM_CHANGE` output renegotiation automatically.
    fn poll_decoded_sample(&mut self) -> Result<Option<IMFSample>, AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_DECODE_EVENT_TIMEOUT_MS);
            while self.events.have_output == 0
                && self.events.need_input == 0
                && self.events.wait_for_event_until(deadline)?
            {}
            if self.events.have_output == 0 {
                return Ok(None);
            }
            self.events.have_output -= 1;
        }

        for _ in 0..4 {
            let preallocated = (!self.provides_output_samples)
                .then(|| allocate_output_sample(self.output_sample_size.max(1920 * 1080 * 4)))
                .transpose()?;
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(preallocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: takes over the `ManuallyDrop` fields immediately to release the COM
            // references.
            let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };

            match res {
                Ok(()) => return Ok(sample),
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output_format =
                        select_decoder_output_type(&self.transform, self.stream_hint)?;
                    debug!(
                        pixel_format = ?self.output_format.pixel_format,
                        width = self.output_format.display_width,
                        height = self.output_format.display_height,
                        "MF 硬件解码器 STREAM_CHANGE 按真实位深重协商完成"
                    );
                    let (provides, size) = query_output_stream_requirements(&self.transform)?;
                    self.provides_output_samples = provides;
                    self.output_sample_size = size;
                }
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "MF hardware decoder ProcessOutput failed: {err}"
                    )));
                }
            }
        }
        Ok(None)
    }

    /// Writes the decode output `IMFSample` into the target `BGRA8` buffer, preferring the DXGI
    /// NV12 direct conversion or the staging surface conversion path.
    fn sample_to_bgra_frame(
        &mut self,
        sample: &IMFSample,
        packet: &EncodedFrame,
        started: Instant,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<DecodedFrame, AppError> {
        let fmt = self.output_format;
        let (width, height) = (fmt.display_width & !1, fmt.display_height & !1);
        let coded_h = fmt.coded_height.max(height);
        if width == 0 || height == 0 {
            return Err(AppError::Media(
                "The hardware decoder has not provided a valid output resolution yet".to_owned(),
            ));
        }
        // SAFETY: reads the first buffer of the sample.
        let buffer: IMFMediaBuffer = unsafe {
            sample.GetBufferByIndex(0).map_err(|err| {
                AppError::Media(format!("Failed to get the decode output buffer: {err}"))
            })?
        };
        let bgra_stride = width * 4;
        let target_len = (bgra_stride as usize) * (height as usize);
        if dst_bgra.capacity() == 0 {
            *dst_bgra = vec![0u8; target_len];
        } else if dst_bgra.len() != target_len {
            dst_bgra.resize(target_len, 0);
        }

        let out_spec = DirectBgraOutputSpec {
            width,
            height,
            bgra_stride,
        };
        let direct_converted = buffer
            .cast::<IMFDXGIBuffer>()
            .ok()
            .zip(self.d3d11.as_ref())
            .is_some_and(|(dxgi_buf, d3d)| {
                try_convert_dxgi_nv12_direct_to_bgra(
                    d3d,
                    &mut self.staging,
                    &dxgi_buf,
                    out_spec,
                    &mut self.scratch.uv,
                    dst_bgra,
                )
                .unwrap_or(false)
            });
        if !direct_converted {
            let layout = extract_decoder_surface_to_scratch(
                &buffer,
                self.d3d11.as_ref(),
                &mut self.staging,
                SurfaceExtractSpec {
                    output_format: self.output_format,
                    width,
                    height,
                    coded_h,
                },
                &mut self.scratch.surface,
            )?;
            convert_scratch_surface_to_bgra(layout, out_spec, &mut self.scratch, dst_bgra)?;
        }

        Ok(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            stride: bgra_stride,
            pixel_format: PixelFormat::Bgra8,
            data: std::mem::take(dst_bgra),
        })
    }

    /// Only flushes the reference frames inside the underlying MF MFT and clears the async event
    /// counts.
    fn flush_mft_only(&mut self) {
        // SAFETY: flushes the MFT and syncs the async event tokens.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        if self.events.is_async() {
            let _ = self.events.drain_nonblocking();
        }
        self.events.need_input = 0;
        self.events.have_output = 0;
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        if self.events.is_async() {
            let _ = self.events.drain_nonblocking();
        }
    }
}

impl VideoDecoder for MfHardwareDecoder {
    /// Returns the video codec protocol type of the current decoder.
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// Marks the current decoder as using the hardware acceleration path.
    fn is_hardware(&self) -> bool {
        true
    }

    /// Decodes a single compressed packet and returns a newly allocated `BGRA8` frame.
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_into(packet, &mut bgra)
    }

    /// Decodes a single compressed packet reusing the `dst_bgra` output pixel buffer; HEVC 4:4:4 is
    /// dispatched automatically to native D3D11VA.
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        self.update_stream_format_routing(&packet.payload)?;
        if let Some(va_dec) = self.hevc_d3d11va_444.as_mut() {
            return va_dec.decode_into(packet, dst_bgra);
        }
        if self.codec == VideoCodecKind::Hevc && self.stream_hint.chroma_format_idc == 3 {
            return Err(AppError::Media(
                "The native HEVC 4:4:4 D3D11VA hot switch is not ready; blocked a mismatched 4:4:4 frame from entering the 4:2:0 MFT".to_owned(),
            ));
        }
        let started = Instant::now();
        self.feed_packet(packet)?;
        let Some(sample) = self.poll_decoded_sample()? else {
            return Ok(None);
        };
        let frame = self.sample_to_bgra_frame(&sample, packet, started, dst_bgra)?;
        Ok(Some(frame))
    }

    /// Flushes the active native 4:4:4 D3D11VA (if any) and the underlying MF MFT.
    fn flush(&mut self) {
        if let Some(va_dec) = self.hevc_d3d11va_444.as_mut() {
            va_dec.flush();
        }
        self.flush_mft_only();
    }

    /// Forwards the IDR recovery request the internal native D3D11VA reports after a device-lost
    /// rebuild.
    fn take_idr_request(&mut self) -> bool {
        self.hevc_d3d11va_444
            .as_mut()
            .is_some_and(VideoDecoder::take_idr_request)
    }
}

impl Drop for MfHardwareDecoder {
    /// Flushes and shuts down the MFT activation object before exit, so the underlying hardware
    /// instance is released immediately.
    fn drop(&mut self) {
        // SAFETY: flushes and shuts down the activation object before exit to release the decoder
        // hardware instance immediately.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
