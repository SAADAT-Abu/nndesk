//! Windows GPU real device verification submodule (mounted in `win_hevc_d3d11va_and_lifecycle.rs`):
//! covers exact MF 8-bit 4:2:0 `NV12` preference, 4-slot ring capture texture pool rotation, HLSL
//! `AYUV -> BGRA8` 1px red/blue thin line round trips,
//! encoder hot reconfiguration "tear down the old before building the new on the same device", and
//! native D3D11VA HEVC 4:2:0 / 4:4:4 RExt decoding with device loss recovery.
//!
//! @author kongweiguang

use nndesk_application::ports::media::{
    CapturedFrame, EncodedFrame, EncoderConfig, PixelFormat, VideoDecoder, VideoEncoder,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    D3d11AyuvToBgraConverter, D3d11Yuv444ShaderConverter, DecoderFactory, DecoderPixelFormat,
    GPU_COPY_TEXTURE_RING_SLOTS, GpuCopyTextureCache, MfHardwareDecoder, MfHardwareEncoder,
    NvencNativeEncoder, StreamFormatHint, WinD3d11vaHevcDecoder, choose_best_decoder_output_index,
    codec::{win_hevc_dpb::HevcParamSetStore, win_hevc_syntax::split_hevc_annex_b_nals},
    mf_enc_teardown_before_rebuild_count, nvenc_teardown_before_rebuild_count,
    probe_d3d11va_hevc_support, probe_local_codecs, probe_native_nvenc_capabilities,
    sniff_packet_stream_format,
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use windows::{
    Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_HARDWARE,
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
            ID3D11DeviceContext, ID3D11Texture2D,
        },
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
    },
    core::{HRESULT, Interface},
};

/// Builds an HEVC test compressed frame wrapper with a monotonic timestamp and the given keyframe
/// flag.
fn make_hevc_packet(seq: u64, is_key: bool, payload: Vec<u8>) -> EncodedFrame {
    let flags = FrameFlags::from_bits(if is_key { FrameFlags::KEY_FRAME } else { 0 }).unwrap();
    EncodedFrame {
        header: VideoFrameHeader::new(
            seq,
            seq * 16_666,
            0,
            WireVideoCodec::Hevc,
            flags,
            payload.len() as u32,
        )
        .with_encode_time_us(50),
        payload,
    }
}

/// Creates a hardware D3D11 test device supporting video acceleration (returning `None` to skip
/// gracefully without a hardware graphics card).
fn create_test_d3d11_device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut dev, mut ctx) = (None, None);
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    // SAFETY: test helper creating a hardware D3D11 device supporting video acceleration.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .ok()?;
    }
    Some((dev?, ctx?))
}

/// Generates a BGRA8 image of 1px alternating red/blue vertical stripes, for precisely checking
/// 4:4:4 colors do not bleed.
fn make_1px_stripes_bgra(width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut bgra = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            let (b, g, r) = if x % 2 == 0 {
                (20, 20, 240)
            } else {
                (240, 20, 20)
            };
            bgra[o..o + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    bgra
}

/// Copies the texture descriptor and replaces it with the given width and height.
fn desc_with_size(base: &D3D11_TEXTURE2D_DESC, w: u32, h: u32) -> D3D11_TEXTURE2D_DESC {
    let mut d = *base;
    (d.Width, d.Height) = (w, h);
    d
}

/// Verifies the MF decode output format is preferred strictly by the stream's real bit depth and
/// chroma, with 8-bit 4:2:0 skipping the first `P010` to hit `NV12`.
#[test]
fn mf_decoder_output_format_prefers_nv12_for_8bit_420_even_when_p010_enumerated_first() {
    let driver_order = [
        DecoderPixelFormat::P010,
        DecoderPixelFormat::Ayuv,
        DecoderPixelFormat::Nv12,
        DecoderPixelFormat::I420,
    ];
    assert_eq!(
        choose_best_decoder_output_index(
            &driver_order,
            StreamFormatHint {
                bit_depth: 8,
                chroma_format_idc: 1
            }
        ),
        Some(2),
        "8-bit 4:2:0 必须跳过排在首位的 P010 精确命中 NV12"
    );
    assert_eq!(
        choose_best_decoder_output_index(
            &driver_order,
            StreamFormatHint {
                bit_depth: 10,
                chroma_format_idc: 1
            }
        ),
        Some(0),
        "10-bit 4:2:0 必须命中 P010"
    );
    assert_eq!(
        choose_best_decoder_output_index(
            &driver_order,
            StreamFormatHint {
                bit_depth: 8,
                chroma_format_idc: 3
            }
        ),
        Some(1),
        "4:4:4 必须命中 AYUV"
    );
    if let Ok(mf_h264) = MfHardwareDecoder::new(VideoCodecKind::H264) {
        assert_eq!(mf_h264.negotiated_pixel_format(), DecoderPixelFormat::Nv12);
    }
}

/// Verifies non-aliasing rotation of the 4-slot ring GPU capture texture pool and the fidelity of
/// HLSL `BGRA -> AYUV -> BGRA` 1px thin line round trips.
#[test]
fn gpu_copy_texture_cache_rotates_4_distinct_slots_and_ayuv_hlsl_roundtrips_1px_stripes() {
    let Some((device, context)) = create_test_d3d11_device() else {
        return;
    };
    assert_eq!(GPU_COPY_TEXTURE_RING_SLOTS, 4);
    let mut ring = GpuCopyTextureCache::new();
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 128,
        Height: 128,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut ptrs = Vec::new();
    for _ in 0..4 {
        ptrs.push(ring.ensure(&device, &desc).unwrap().as_raw() as usize);
    }
    assert_eq!(ring.allocated_slot_count(), 4);
    for i in 0..4 {
        for j in (i + 1)..4 {
            assert_ne!(
                ptrs[i], ptrs[j],
                "4 槽环形纹理池任意两槽不得指向同一 D3D11 纹理"
            );
        }
    }
    assert_eq!(
        ring.ensure(&device, &desc).unwrap().as_raw() as usize,
        ptrs[0],
        "第 5 帧必须零分配回绕复用槽位 0"
    );

    let src_bgra = make_1px_stripes_bgra(64, 64);
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: src_bgra.as_ptr().cast(),
        SysMemPitch: 64 * 4,
        SysMemSlicePitch: 0,
    };
    let mut src_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(
                &desc_with_size(&desc, 64, 64),
                Some(&init),
                Some(&mut src_tex),
            )
            .unwrap();
    }
    let mut to_ayuv = D3d11Yuv444ShaderConverter::new(device.clone(), &context, 64, 64).unwrap();
    let ayuv_tex = to_ayuv
        .convert_bgra_to_ayuv(src_tex.as_ref().unwrap())
        .unwrap();
    let mut to_bgra = D3d11AyuvToBgraConverter::new(device, context).unwrap();
    let mut out_bgra = Vec::new();
    to_bgra
        .convert_ayuv_slice_to_bgra_into(&ayuv_tex, 0, 64, 64, &mut out_bgra)
        .unwrap();
    assert_eq!(out_bgra.len(), 64 * 64 * 4);
    assert!(
        out_bgra[2] > 225 && out_bgra[0] < 35,
        "偶数列纯红像素必须无损还原"
    );
    assert!(
        out_bgra[4] > 225 && out_bgra[6] < 35,
        "奇数列纯蓝像素必须无损还原"
    );
}

/// Verifies the probe and hardware decode closed loop, the encoder tearing down the old before
/// reusing the device to rebuild, D3D11VA HEVC 4:2:0/4:4:4 loopback and device loss self-healing.
#[test]
fn d3d11va_hevc_420_444_loopback_device_lost_recovery_and_encoder_teardown_order() {
    let va_probe = probe_d3d11va_hevc_support();
    let report = probe_local_codecs();
    if va_probe.main_nv12 {
        assert!(
            report
                .viewer_capabilities()
                .supported_codecs
                .contains(&VideoCodecKind::Hevc)
        );
    }
    if va_probe.main_444_ayuv {
        assert!(report.viewer_capabilities().supports_yuv444);
    }

    let base_cfg = EncoderConfig {
        width: 320,
        height: 240,
        target_fps: 60,
        bitrate_kbps: 8_000,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    };
    if let Ok(mut mf_enc) = MfHardwareEncoder::new(VideoCodecKind::H264, base_cfg.clone()) {
        let dev0 = mf_enc.d3d11_device().map(|d| d.as_raw() as usize);
        let c0 = mf_enc_teardown_before_rebuild_count();
        let mut next = base_cfg.clone();
        (next.width, next.height) = (640, 360);
        mf_enc.reconfigure(&next).unwrap();
        assert!(mf_enc_teardown_before_rebuild_count() > c0);
        if dev0.is_some() {
            assert_eq!(mf_enc.d3d11_device().map(|d| d.as_raw() as usize), dev0);
        }
    }

    let Some(nv_caps) = probe_native_nvenc_capabilities() else {
        return;
    };
    if !nv_caps.supports_hevc || !va_probe.main_nv12 {
        return;
    }

    let mut nv_enc = NvencNativeEncoder::new(VideoCodecKind::Hevc, base_cfg.clone()).unwrap();
    let nv_dev0 = nv_enc.d3d11_device().as_raw() as usize;
    let nv_c0 = nvenc_teardown_before_rebuild_count();
    let mut cfg_256 = base_cfg;
    (cfg_256.width, cfg_256.height) = (256, 256);
    nv_enc.reconfigure(&cfg_256).unwrap();
    assert_eq!(
        nv_enc.d3d11_device().as_raw() as usize,
        nv_dev0,
        "NVENC 热重建必须复用同一 ID3D11Device"
    );
    assert_eq!(nvenc_teardown_before_rebuild_count(), nv_c0 + 1);

    let frame = CapturedFrame {
        display_id: 0,
        width: 256,
        height: 256,
        stride: 256 * 4,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1_000,
        dirty_rects: vec![],
        data: make_1px_stripes_bgra(256, 256),
        cursor: None,
    };
    let (mut pkt_idr, mut pkt_p) = (Vec::new(), Vec::new());
    assert!(nv_enc.encode(&frame, &mut pkt_idr).unwrap().is_keyframe);
    let mut frame2 = frame.clone();
    frame2.capture_timestamp_us = 17_000;
    let _ = nv_enc.encode(&frame2, &mut pkt_p).unwrap();

    let mut store = HevcParamSetStore::default();
    for nal in split_hevc_annex_b_nals(&pkt_idr) {
        store.insert_nal(nal).unwrap();
    }
    let mut va_dec = WinD3d11vaHevcDecoder::new().unwrap();
    let dec0 = va_dec
        .decode(&make_hevc_packet(1, true, pkt_idr.clone()))
        .unwrap()
        .unwrap();
    assert_eq!((dec0.width, dec0.height), (256, 256));
    let dec1 = va_dec
        .decode(&make_hevc_packet(2, false, pkt_p.clone()))
        .unwrap()
        .unwrap();
    assert_eq!((dec1.width, dec1.height), (256, 256));

    assert!(
        va_dec
            .handle_device_lost_hresult(HRESULT(0x887A_0005u32 as i32))
            .unwrap()
    );
    assert!(va_dec.take_idr_request());
    assert!(va_dec.decode(&make_hevc_packet(3, false, pkt_p)).is_err());
    assert!(va_dec.take_idr_request());
    let recovered = va_dec
        .decode(&make_hevc_packet(4, true, pkt_idr))
        .unwrap()
        .unwrap();
    assert_eq!((recovered.width, recovered.height), (256, 256));

    if nv_caps.hevc_yuv444 && va_probe.main_444_ayuv {
        let mut cfg_444 = cfg_256;
        cfg_444.bitrate_kbps = 35_000;
        cfg_444.chroma = ChromaSubsampling::Yuv444;
        nv_enc.reconfigure(&cfg_444).unwrap();
        let mut pkt_444 = Vec::new();
        assert!(nv_enc.encode(&frame, &mut pkt_444).unwrap().is_chroma_444);
        assert_eq!(
            sniff_packet_stream_format(VideoCodecKind::Hevc, &pkt_444),
            Some(StreamFormatHint {
                bit_depth: 8,
                chroma_format_idc: 3
            })
        );

        let enc_pkt = make_hevc_packet(10, true, pkt_444);
        let mut va_444 = WinD3d11vaHevcDecoder::new_444().unwrap();
        let out_va = va_444.decode(&enc_pkt).unwrap().unwrap();
        let (_, mut factory_dec) = DecoderFactory::create(VideoCodecKind::Hevc, true).unwrap();
        let out_fac = factory_dec.decode(&enc_pkt).unwrap().unwrap();
        for out in [&out_va, &out_fac] {
            let row_mid = (128 * 256 + 64) * 4;
            let (eb, er) = (
                i32::from(out.data[row_mid]),
                i32::from(out.data[row_mid + 2]),
            );
            let (ob, or_) = (
                i32::from(out.data[row_mid + 4]),
                i32::from(out.data[row_mid + 6]),
            );
            assert!(
                er - eb > 140 && ob - or_ > 140,
                "HEVC 4:4:4 1px 红蓝边界必须清晰锐利"
            );
        }
    }
}

/// Builds a top/bottom color block image at a non-128-aligned resolution (top half pure red, bottom
/// half pure blue), verifying the NV12 `aligned_h * RowPitch` UV offset has no vertical
/// misalignment.
fn make_red_top_blue_bottom_bgra(width: u32, height: u32) -> Vec<u8> {
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    let split_y = height / 2;
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            if y < split_y {
                bgra[off] = 20;
                bgra[off + 1] = 20;
                bgra[off + 2] = 235;
            } else {
                bgra[off] = 235;
                bgra[off + 1] = 20;
                bgra[off + 2] = 20;
            }
            bgra[off + 3] = 255;
        }
    }
    bgra
}

/// Verifies the native D3D11VA HEVC real device closed loop at a non-128-aligned resolution
/// (`320x180`, `coded_h=184`, `aligned=384x256`)
/// has zero misalignment for 4:2:0 (`NV12` UV stride offset and cropping) and 4:4:4 (`AYUV`
/// cropping and 1px red/blue thin line fidelity).
#[test]
fn gpu_d3d11va_hevc_non_128_aligned_resolution_420_and_444_loopback() {
    let va_probe = probe_d3d11va_hevc_support();
    let Some(nv_caps) = probe_native_nvenc_capabilities() else {
        return;
    };
    if !(va_probe.main_nv12 && nv_caps.supports_hevc) {
        return;
    }

    let (w, h) = (320u32, 180u32);
    let cfg_420 = EncoderConfig {
        width: w,
        height: h,
        target_fps: 60,
        bitrate_kbps: 8_000,
        color_depth: ColorDepth::Bit8,
        chroma: ChromaSubsampling::Yuv420,
        intra_refresh: false,
    };
    let mut nv_enc = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg_420.clone()).unwrap();
    let frame_420 = CapturedFrame {
        display_id: 0,
        width: w,
        height: h,
        stride: w * 4,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1_000,
        dirty_rects: vec![],
        data: make_red_top_blue_bottom_bgra(w, h),
        cursor: None,
    };
    let mut pkt_420 = Vec::new();
    assert!(nv_enc.encode(&frame_420, &mut pkt_420).unwrap().is_keyframe);

    let mut va_420 = WinD3d11vaHevcDecoder::new().unwrap();
    let dec_420 = va_420
        .decode(&make_hevc_packet(1, true, pkt_420))
        .unwrap()
        .unwrap();
    assert_eq!(
        (dec_420.width, dec_420.height, dec_420.stride),
        (w, h, w * 4)
    );
    let top_off = ((30 * w + w / 2) * 4) as usize;
    let bot_off = ((150 * w + w / 2) * 4) as usize;
    assert!(
        i32::from(dec_420.data[top_off + 2]) - i32::from(dec_420.data[top_off]) > 140,
        "320x180 HEVC 4:2:0 上半区必须保持纯红（验证 NV12 UV 偏移未错位）"
    );
    assert!(
        i32::from(dec_420.data[bot_off]) - i32::from(dec_420.data[bot_off + 2]) > 140,
        "320x180 HEVC 4:2:0 下半区必须保持纯蓝（验证 aligned_h=256 的 UV 平面偏移精准）"
    );

    if nv_caps.hevc_yuv444 && va_probe.main_444_ayuv {
        let mut cfg_444 = cfg_420;
        cfg_444.bitrate_kbps = 35_000;
        cfg_444.chroma = ChromaSubsampling::Yuv444;
        nv_enc.reconfigure(&cfg_444).unwrap();
        let frame_444 = CapturedFrame {
            display_id: 0,
            width: w,
            height: h,
            stride: w * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 17_000,
            dirty_rects: vec![],
            data: make_1px_stripes_bgra(w, h),
            cursor: None,
        };
        let mut pkt_444 = Vec::new();
        assert!(
            nv_enc
                .encode(&frame_444, &mut pkt_444)
                .unwrap()
                .is_chroma_444
        );

        let mut va_444 = WinD3d11vaHevcDecoder::new_444().unwrap();
        let dec_444 = va_444
            .decode(&make_hevc_packet(2, true, pkt_444))
            .unwrap()
            .unwrap();
        assert_eq!(
            (dec_444.width, dec_444.height, dec_444.stride),
            (w, h, w * 4)
        );
        for sample_y in [30usize, 150usize] {
            let off = (sample_y * (w as usize) + 64) * 4;
            let (eb, er) = (
                i32::from(dec_444.data[off]),
                i32::from(dec_444.data[off + 2]),
            );
            let (ob, or_) = (
                i32::from(dec_444.data[off + 4]),
                i32::from(dec_444.data[off + 6]),
            );
            assert!(
                er - eb > 140 && ob - or_ > 140,
                "320x180 HEVC 4:4:4 AYUV 裁剪与 HLSL 转换在 y={sample_y} 必须保持 1px 红蓝锐利"
            );
        }
    }
}
