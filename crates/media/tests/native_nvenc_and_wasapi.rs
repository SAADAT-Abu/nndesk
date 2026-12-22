//! Wave 5 real device verification and regression tests:
//! 1. the 1px red/blue thin line sharpness precision and 300-frame P50/P95 performance of the D3D11
//!    HLSL GPU BGRA8 -> AYUV (4:4:4) shader;
//! 2. RTX 5080 native NVENC DirectX 11 real 4:4:4 (including bitstream-level verification of H.264
//!    SPS `profile_idc=244 / chroma_format_idc=3`)
//!    and 10-bit HDR (P010) VRAM zero-copy encoding with hot bitrate changes;
//! 3. regressions for the Windows WASAPI default device change listener (`IMMNotificationClient`),
//!    the device invalidation hot rebind state machine and bounded exit.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant},
};

use nndesk_media::AudioHotRebindTracker;

/// Verifies every state transition of the audio hot rebind state machine across device
/// invalidation, default device switches, no-device backoff and recovery.
#[test]
fn audio_hot_rebind_state_machine_handles_invalidation_backoff_and_recovery() {
    let epoch = Arc::new(AtomicU64::new(0));
    let backoff = Duration::from_millis(200);
    let mut tracker = AudioHotRebindTracker::new(Arc::clone(&epoch), backoff);
    let t0 = Instant::now();

    assert!(
        !tracker.should_attempt_rebind(false, t0),
        "初始稳态无变更且流正常时不应触发重绑"
    );

    // 1. Simulates the underlying WASAPI reporting device invalidation
    //    (AUDCLNT_E_DEVICE_INVALIDATED).
    tracker.mark_invalidated();
    assert!(tracker.should_attempt_rebind(false, t0));
    tracker.record_rebind_success(t0);
    assert_eq!(tracker.rebind_count(), 1);
    assert_eq!(tracker.consecutive_failures(), 0);
    assert!(!tracker.should_attempt_rebind(false, t0));

    // 2. Simulates the user plugging/unplugging headphones switching the default output device
    //    (generation increments), which should be debounced within the backoff period.
    tracker.bump_epoch();
    assert!(
        !tracker.should_attempt_rebind(false, t0 + Duration::from_millis(50)),
        "退避窗口内不得高频忙等重建"
    );
    let t1 = t0 + Duration::from_millis(250);
    assert!(tracker.should_attempt_rebind(false, t1));

    // 3. Simulates unplugging every speaker causing one rebind failure, recovering successfully
    //    after reconnecting past the backoff window.
    tracker.record_rebind_failure(t1);
    assert_eq!(tracker.consecutive_failures(), 1);
    assert!(!tracker.should_attempt_rebind(true, t1 + Duration::from_millis(100)));
    let t2 = t1 + Duration::from_millis(260);
    assert!(tracker.should_attempt_rebind(true, t2));
    tracker.record_rebind_success(t2);
    assert_eq!(tracker.rebind_count(), 2);
    assert_eq!(tracker.consecutive_failures(), 0);
    assert!(!tracker.should_attempt_rebind(false, t2 + Duration::from_millis(10)));
}

#[cfg(windows)]
mod win_wave5_tests {
    use super::*;

    use nndesk_application::ports::media::{
        AudioCapturer, AudioPlayer, CapturedFrame, EncodedFrame, EncoderConfig, PixelFormat,
        VideoEncoder,
    };
    use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
    use nndesk_media::{
        CpalAudioCapturer, CpalAudioPlayer, D3d11Yuv444ShaderConverter, DecoderFactory,
        NvencNativeEncoder, WasapiDefaultDeviceWatcher, build_pcm_audio_frame,
        is_native_nvenc_dll_available, is_wasapi_device_invalidated_error, probe_local_codecs,
        probe_native_nvenc_capabilities,
    };
    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
    use windows::{
        Win32::{
            Graphics::{
                Direct3D::{
                    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                },
                Direct3D11::{
                    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
                    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                    ID3D11Resource, ID3D11Texture2D,
                },
                Dxgi::{
                    Common::{
                        DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_P010,
                        DXGI_SAMPLE_DESC,
                    },
                    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                    IDXGIFactory1,
                },
            },
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        },
        core::Interface,
    };

    /// Computes the `pct` percentile of a microsecond sample slice.
    fn percentile_us(samples: &mut [u64], pct: usize) -> u64 {
        if samples.is_empty() {
            return 0;
        }
        samples.sort_unstable();
        samples[((samples.len() - 1) * pct) / 100]
    }

    /// Builds a high sharpness test image of 1px alternating red/blue vertical lines (even pixels
    /// pure red R=240,G=20,B=20, odd pixels pure blue R=20,G=20,B=240),
    /// which 4:2:0 chroma subsampling blurs into gray purple, while only real 4:4:4 keeps the
    /// red/blue boundaries losslessly per pixel.
    fn make_1px_red_blue_stripes_bgra(width: u32, height: u32) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                if x % 2 == 0 {
                    // Pure red BGRA=(20, 20, 240, 255)
                    bgra[off] = 20;
                    bgra[off + 1] = 20;
                    bgra[off + 2] = 240;
                    bgra[off + 3] = 255;
                } else {
                    // Pure blue BGRA=(240, 20, 20, 255)
                    bgra[off] = 240;
                    bgra[off + 1] = 20;
                    bgra[off + 2] = 20;
                    bgra[off + 3] = 255;
                }
            }
        }
        bgra
    }

    /// Creates a BGRA8 GPU texture with initial pixels on the given D3D11 device.
    fn create_bgra_gpu_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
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
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: the length of `bgra` satisfies `width * height * 4`.
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("创建 BGRA GPU 纹理成功");
        }
        tex.expect("BGRA 纹理非空")
    }

    /// Locates the first SPS NAL unit (type 7) in an H.264 Annex-B bitstream, parsing `profile_idc`
    /// and `chroma_format_idc`.
    fn parse_h264_sps_profile_and_chroma(annex_b: &[u8]) -> Option<(u8, u32)> {
        let mut i = 0usize;
        while i + 4 < annex_b.len() {
            let start_len = if annex_b[i..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if annex_b[i..].starts_with(&[0, 0, 1]) {
                3
            } else {
                i += 1;
                continue;
            };
            let nal_start = i + start_len;
            if nal_start >= annex_b.len() {
                break;
            }
            let nal_type = annex_b[nal_start] & 0x1F;
            let mut nal_end = annex_b.len();
            let mut j = nal_start + 1;
            while j + 3 <= annex_b.len() {
                if annex_b[j..].starts_with(&[0, 0, 1]) || annex_b[j..].starts_with(&[0, 0, 0, 1]) {
                    nal_end = j;
                    break;
                }
                j += 1;
            }
            if nal_type == 7 && nal_end > nal_start + 4 {
                // Removes emulation prevention bytes 0x03 to get the RBSP; the SPS header is in
                // order profile_idc(8), constraint(8), level_idc(8), seq_param_set_id(ue),
                // chroma_format_idc(ue)
                let raw = &annex_b[nal_start + 1..nal_end];
                let mut rbsp = Vec::with_capacity(raw.len());
                let mut k = 0usize;
                while k < raw.len() {
                    if k + 2 < raw.len() && raw[k] == 0 && raw[k + 1] == 0 && raw[k + 2] == 3 {
                        rbsp.push(0);
                        rbsp.push(0);
                        k += 3;
                    } else {
                        rbsp.push(raw[k]);
                        k += 1;
                    }
                }
                if rbsp.len() < 4 {
                    return None;
                }
                let profile_idc = rbsp[0];
                let mut bit_pos = 24usize; // 跳过 profile_idc + constraint_flags + level_idc
                let _sps_id = read_ue_golomb(&rbsp, &mut bit_pos)?;
                let chroma_format_idc = if matches!(
                    profile_idc,
                    100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
                ) {
                    read_ue_golomb(&rbsp, &mut bit_pos)?
                } else {
                    1
                };
                return Some((profile_idc, chroma_format_idc));
            }
            i = nal_end;
        }
        None
    }

    /// Reads an unsigned Exp-Golomb code `ue(v)`.
    fn read_ue_golomb(rbsp: &[u8], bit_pos: &mut usize) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while read_bit(rbsp, bit_pos)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        let mut suffix = 0u32;
        for _ in 0..leading_zeros {
            suffix = (suffix << 1) | u32::from(read_bit(rbsp, bit_pos)?);
        }
        Some(((1u32 << leading_zeros) - 1) + suffix)
    }

    /// Reads 1 bit from a byte slice in big-endian bit order.
    fn read_bit(bytes: &[u8], bit_pos: &mut usize) -> Option<u8> {
        let byte_idx = *bit_pos / 8;
        let bit_idx = 7 - (*bit_pos % 8);
        let b = *bytes.get(byte_idx)?;
        *bit_pos += 1;
        Some((b >> bit_idx) & 1)
    }

    /// Enumerates physical DXGI hardware adapters and tries to create a D3D11 device supporting
    /// video processing.
    /// Returns `None` on CI VMs without a physical GPU (only the Microsoft Basic Render Driver),
    /// avoiding false hardware shader assertion failures on software renderers while keeping 100%
    /// strict checks on real devices.
    fn try_create_hardware_d3d11_device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        // SAFETY: read-only enumeration of physical adapters through DXGI, creating a hardware
        // D3D11 device supporting BGRA and video processing.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut idx = 0u32;
            loop {
                let adapter = match factory.EnumAdapters1(idx) {
                    Ok(adapter) => adapter,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                idx += 1;
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                    continue;
                }
                let mut dev = None;
                let mut ctx = None;
                if D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
                .is_ok()
                    && let (Some(device), Some(context)) = (dev, ctx)
                {
                    return Some((device, context));
                }
            }
        }
        None
    }

    /// 300-frame 1080p D3D11 HLSL BGRA8 -> AYUV (4:4:4) shader performance and per-pixel precision
    /// verification of 1px red/blue vertical lines.
    #[test]
    fn d3d11_hlsl_bgra_to_ayuv_shader_1px_crisp_accuracy_and_perf() {
        let width = 1920u32;
        let height = 1080u32;
        let Some((device, context)) = try_create_hardware_d3d11_device() else {
            eprintln!(
                "skip: 当前环境无物理 DXGI 硬件适配器或不支持 D3D11 视频设备，跳过 HLSL BGRA->AYUV 着色器精度与性能测试"
            );
            return;
        };

        let stripes = make_1px_red_blue_stripes_bgra(width, height);
        let src_tex = create_bgra_gpu_texture(&device, width, height, &stripes);
        let mut shader = D3d11Yuv444ShaderConverter::new(device.clone(), &context, width, height)
            .expect("编译并初始化 D3D11 HLSL AYUV 着色器成功");

        let mut times_us = Vec::with_capacity(300);
        let mut last_tex = None;
        for _ in 0..300 {
            let t0 = Instant::now();
            let out_tex = shader
                .convert_bgra_to_ayuv(&src_tex)
                .expect("HLSL BGRA->AYUV 显存转换成功");
            times_us.push(t0.elapsed().as_micros() as u64);
            last_tex = Some(out_tex);
        }

        let p50 = percentile_us(&mut times_us, 50);
        let p95 = percentile_us(&mut times_us, 95);
        println!("[PERF] 1080p D3D11 HLSL BGRA->AYUV 4:4:4 (300 frames): P50={p50}us P95={p95}us");

        // Reads back the AYUV texture and checks per pixel that 16 consecutive alternating 1px
        // red/blue pixels on row 540 have no chroma blur.
        let ayuv_tex = last_tex.expect("存在末帧 AYUV 纹理");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: reads back the AYUV staging texture to check the per-pixel `[V, U, Y, 255]`
        // values.
        unsafe {
            ayuv_tex.GetDesc(&mut desc);
            assert_eq!(desc.Format, DXGI_FORMAT_AYUV);
            let mut stg_desc = desc;
            stg_desc.Usage = D3D11_USAGE_STAGING;
            stg_desc.BindFlags = 0;
            stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut stg = None;
            device
                .CreateTexture2D(&stg_desc, None, Some(&mut stg))
                .expect("创建 AYUV staging 成功");
            let stg = stg.expect("staging 非空");
            let dst: ID3D11Resource = stg.cast().expect("stg -> res");
            let src: ID3D11Resource = ayuv_tex.cast().expect("ayuv -> res");
            context.CopyResource(&dst, &src);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("映射 AYUV staging 成功");
            let base = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            let row = base.add(540 * pitch);
            for x in 100..116usize {
                let v = *row.add(x * 4);
                let u = *row.add(x * 4 + 1);
                let y = *row.add(x * 4 + 2);
                let a = *row.add(x * 4 + 3);
                assert_eq!(a, 255, "AYUV alpha 通道应恒为 255");
                if x % 2 == 0 {
                    // Red pixel: BT.709 expects Y~72, U~100, V~222
                    assert!(
                        v >= 200 && u <= 115 && (60..=90).contains(&y),
                        "偶数 1px 红线像素 x={x} 发生色度发糊或偏色：Y={y}, U={u}, V={v}"
                    );
                } else {
                    // Blue pixel: BT.709 expects Y~46, U~222, V~114
                    assert!(
                        u >= 200 && v <= 125 && (32..=62).contains(&y),
                        "奇数 1px 蓝线像素 x={x} 发生色度发糊或偏色：Y={y}, U={u}, V={v}"
                    );
                }
            }
            context.Unmap(&dst, 0);
        }
    }

    /// Verifies RTX 5080 native NVENC real 4:4:4 (H.264 SPS bitstream-level check + HEVC FREXT),
    /// 10-bit HDR (P010)
    /// pure VRAM zero-copy encode performance and hot bitrate changes.
    #[test]
    fn native_nvenc_true_444_h264_hevc_and_10bit_hdr_vram_benchmark() {
        if !is_native_nvenc_dll_available() {
            eprintln!(
                "skip: 当前环境未检测到 nvEncodeAPI64.dll（无 NVIDIA 显卡驱动），跳过原生 NVENC 4:4:4 / 10-bit 基准测试"
            );
            return;
        }
        let Some(caps) = probe_native_nvenc_capabilities() else {
            eprintln!(
                "skip: 当前环境无可用 NVIDIA NVENC 硬件编码会话，跳过原生 NVENC 4:4:4 / 10-bit 基准测试"
            );
            return;
        };
        println!("[NVENC-NATIVE] Capabilities: {caps:?}");
        assert!(caps.supports_h264 && caps.supports_hevc);
        assert!(
            caps.h264_yuv444 && caps.hevc_yuv444,
            "RTX 5080 应支持真 4:4:4 编码"
        );
        assert!(caps.hevc_10bit, "RTX 5080 应支持 HEVC 10-bit HDR 编码");

        // Regression check: the role capabilities of probe_local_codecs() must faithfully reflect
        // the local encode and decode capabilities.
        let report = probe_local_codecs();
        let host_caps = report.host_capabilities();
        let viewer_caps = report.viewer_capabilities();
        println!("[CAPS] host={host_caps:?}");
        println!("[CAPS] viewer={viewer_caps:?}");
        assert!(
            host_caps.supports_yuv444 && host_caps.supports_hdr10,
            "RTX 5080 被控端能力声明应如实开启 supports_yuv444 & supports_hdr10，实际 {host_caps:?}"
        );
        assert!(
            viewer_caps.supports_hdr10,
            "本机 Windows HEVCVideoExtension 支持 P010 输出，viewer_capabilities().supports_hdr10 应为 true"
        );

        let width = 1920u32;
        let height = 1080u32;
        let stripes = make_1px_red_blue_stripes_bgra(width, height);

        // 1. Native NVENC H.264 real 4:4:4 (pure VRAM HLSL AYUV -> NVENC)
        let cfg_h264_444 = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 30_000,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        };
        let mut h264_444 = NvencNativeEncoder::new(VideoCodecKind::H264, cfg_h264_444.clone())
            .expect("初始化原生 NVENC H.264 4:4:4 成功");
        assert_eq!(h264_444.negotiated_format().dxgi_format, DXGI_FORMAT_AYUV);
        assert!(h264_444.negotiated_format().is_chroma_444());

        let gpu_stripes_h264 =
            create_bgra_gpu_texture(h264_444.d3d11_device(), width, height, &stripes);
        let mut out = Vec::with_capacity(512 * 1024);
        let mut h264_times = Vec::with_capacity(120);
        for i in 0..120u64 {
            let t0 = Instant::now();
            let meta = h264_444
                .encode_d3d11_texture(&gpu_stripes_h264, i * 16_666, &mut out)
                .expect("原生 NVENC H.264 4:4:4 编码成功");
            h264_times.push(t0.elapsed().as_micros() as u64);
            assert!(meta.is_chroma_444, "必须如实上报 is_chroma_444 = true");
            assert!(!out.is_empty());
            if i == 0 {
                assert!(meta.is_keyframe, "首帧必须为 IDR");
                let (profile_idc, chroma_idc) = parse_h264_sps_profile_and_chroma(&out)
                    .expect("首帧 Annex-B 必须携带合法 H.264 SPS");
                assert_eq!(
                    profile_idc, 244,
                    "H.264 4:4:4 真实码流 SPS profile_idc 必须为 244 (High 4:4:4 Predictive)"
                );
                assert_eq!(
                    chroma_idc, 3,
                    "H.264 4:4:4 真实码流 SPS chroma_format_idc 必须为 3 (YUV 4:4:4)"
                );
            }
        }
        // Hot bitrate change regression: encodes successfully right away without changing the D3D11
        // device pointer.
        let dev_before = h264_444.d3d11_device().as_raw() as usize;
        let mut lower_bitrate = cfg_h264_444;
        lower_bitrate.bitrate_kbps = 18_000;
        h264_444
            .reconfigure(&lower_bitrate)
            .expect("原生 NVENC 热改码率成功");
        assert_eq!(dev_before, h264_444.d3d11_device().as_raw() as usize);
        let reconf_meta = h264_444
            .encode_d3d11_texture(&gpu_stripes_h264, 2_000_000, &mut out)
            .expect("热改码率后编码成功");
        assert!(reconf_meta.is_chroma_444 && !out.is_empty());

        let h264_p50 = percentile_us(&mut h264_times, 50);
        let h264_p95 = percentile_us(&mut h264_times, 95);

        // 2. Native NVENC HEVC real 4:4:4 (pure VRAM HLSL AYUV -> NVENC FREXT)
        let cfg_hevc_444 = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 30_000,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        };
        let mut hevc_444 = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg_hevc_444)
            .expect("初始化原生 NVENC HEVC 4:4:4 成功");
        assert_eq!(hevc_444.negotiated_format().dxgi_format, DXGI_FORMAT_AYUV);
        let gpu_stripes_hevc =
            create_bgra_gpu_texture(hevc_444.d3d11_device(), width, height, &stripes);
        let mut hevc_444_times = Vec::with_capacity(120);
        for i in 0..120u64 {
            let t0 = Instant::now();
            let meta = hevc_444
                .encode_d3d11_texture(&gpu_stripes_hevc, i * 16_666, &mut out)
                .expect("原生 NVENC HEVC 4:4:4 编码成功");
            hevc_444_times.push(t0.elapsed().as_micros() as u64);
            assert!(meta.is_chroma_444 && !out.is_empty());
        }
        let hevc_444_p50 = percentile_us(&mut hevc_444_times, 50);
        let hevc_444_p95 = percentile_us(&mut hevc_444_times, 95);

        // 3. Native NVENC HEVC 10-bit HDR (pure VRAM VideoProcessor P010 -> NVENC Main10)
        let cfg_hevc_10bit = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 25_000,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            intra_refresh: false,
        };
        let mut hevc_10bit = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg_hevc_10bit)
            .expect("初始化原生 NVENC HEVC 10-bit 成功");
        assert_eq!(hevc_10bit.negotiated_format().dxgi_format, DXGI_FORMAT_P010);
        assert!(hevc_10bit.negotiated_format().is_hdr10());
        let gpu_stripes_10 =
            create_bgra_gpu_texture(hevc_10bit.d3d11_device(), width, height, &stripes);
        let mut hevc_10_times = Vec::with_capacity(120);
        for i in 0..120u64 {
            let t0 = Instant::now();
            let meta = hevc_10bit
                .encode_d3d11_texture(&gpu_stripes_10, i * 16_666, &mut out)
                .expect("原生 NVENC HEVC 10-bit 编码成功");
            hevc_10_times.push(t0.elapsed().as_micros() as u64);
            assert!(meta.is_hdr10 && !out.is_empty());
        }
        let hevc_10_p50 = percentile_us(&mut hevc_10_times, 50);
        let hevc_10_p95 = percentile_us(&mut hevc_10_times, 95);

        println!(
            "[PERF] 1080p Native NVENC VRAM Zero-Copy (120 frames): H264-444 P50={h264_p50}us P95={h264_p95}us | HEVC-444 P50={hevc_444_p50}us P95={hevc_444_p95}us | HEVC-10bit P50={hevc_10_p50}us P95={hevc_10_p95}us"
        );
    }

    /// Builds a high contrast BGRA8 test image with pure blue on the left / pure red on the right
    /// (for real end-to-end color verification of 10-bit P010 and 4:4:4 decoding).
    fn make_left_blue_right_red_bgra(width: u32, height: u32) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                if x < w / 2 {
                    bgra[off..off + 4].copy_from_slice(&[235, 30, 20, 255]); // 纯蓝
                } else {
                    bgra[off..off + 4].copy_from_slice(&[20, 25, 235, 255]); // 纯红
                }
            }
        }
        bgra
    }

    /// Real device end-to-end regression test: Native NVENC HEVC 10-bit (`P010`) encode ->
    /// `MfHardwareDecoder` (`P010 -> BGRA8`) decode,
    /// verifying the real pixel precision of blue left and red right, and measuring HEVC/H.264
    /// 4:4:4 hardware decode availability so decode capability is not overstated.
    #[test]
    fn native_nvenc_hevc_10bit_p010_to_mf_decoder_bgra_loopback() {
        if !is_native_nvenc_dll_available() {
            eprintln!(
                "skip: 当前环境未检测到 nvEncodeAPI64.dll（无 NVIDIA 显卡驱动），跳过原生 NVENC HEVC 10-bit/4:4:4 解码环回测试"
            );
            return;
        }
        let Some(nv_caps) = probe_native_nvenc_capabilities() else {
            eprintln!(
                "skip: 当前环境无可用 NVIDIA NVENC 硬件编码会话，跳过原生 NVENC HEVC 10-bit/4:4:4 解码环回测试"
            );
            return;
        };
        if !nv_caps.supports_hevc || !nv_caps.hevc_10bit || !nv_caps.hevc_yuv444 {
            eprintln!(
                "skip: 当前 NVIDIA GPU 不具备完整 HEVC 10-bit/4:4:4 原生 NVENC 能力（{nv_caps:?}），跳过解码环回测试"
            );
            return;
        }
        let report = probe_local_codecs();
        let has_hevc_hw_dec = report
            .best_decoder(VideoCodecKind::Hevc)
            .is_some_and(|d| d.is_hardware);
        if !has_hevc_hw_dec || !report.viewer_capabilities().supports_hdr10 {
            eprintln!(
                "skip: 当前环境缺少支持 10-bit P010 的 Windows HEVC 硬件解码器（HEVCVideoExtension），跳过 HEVC 10-bit/4:4:4 解码环回测试"
            );
            return;
        }

        let width = 1280u32;
        let height = 720u32;
        let bgra = make_left_blue_right_red_bgra(width, height);

        let cfg = EncoderConfig {
            width,
            height,
            target_fps: 60,
            bitrate_kbps: 18_000,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            intra_refresh: false,
        };
        let mut encoder = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg)
            .expect("初始化原生 NVENC HEVC 10-bit 编码器成功");
        assert_eq!(encoder.negotiated_format().dxgi_format, DXGI_FORMAT_P010);
        assert!(encoder.negotiated_format().is_hdr10());

        let (_dec_backend, mut decoder) = DecoderFactory::create(VideoCodecKind::Hevc, true)
            .expect("创建 Windows MF HEVC 硬件解码器成功");
        assert!(decoder.is_hardware());

        let gpu_tex = create_bgra_gpu_texture(encoder.d3d11_device(), width, height, &bgra);
        let mut bitstream = Vec::with_capacity(256 * 1024);
        let mut decoded_frame = None;
        for seq in 0..16u64 {
            if seq == 0 {
                encoder.request_keyframe();
            }
            let meta = encoder
                .encode_d3d11_texture(&gpu_tex, seq * 16_666, &mut bitstream)
                .expect("原生 NVENC HEVC 10-bit 编码成功");
            assert!(meta.is_hdr10 && !bitstream.is_empty());

            let packet = EncodedFrame {
                header: VideoFrameHeader {
                    frame_seq: seq,
                    capture_timestamp_us: seq * 16_666,
                    codec: WireVideoCodec::from_domain(VideoCodecKind::Hevc) as u8,
                    flags: if meta.is_keyframe {
                        FrameFlags::KEY_FRAME | FrameFlags::HDR10
                    } else {
                        FrameFlags::HDR10
                    },
                    display_id: 0,
                    payload_len: bitstream.len() as u32,
                    encode_time_us: meta.encode_time_us,
                },
                payload: bitstream.clone(),
            };
            if let Some(frame) = decoder
                .decode(&packet)
                .expect("MF 硬件解码器解码 HEVC 10-bit P010 不得失败")
            {
                decoded_frame = Some(frame);
                if seq >= 4 {
                    break;
                }
            }
        }

        let frame = decoded_frame.expect("16 帧 HEVC 10-bit 码流必须产出至少一帧解码画面");
        assert_eq!(frame.width, width);
        assert_eq!(frame.height, height);
        assert_eq!(frame.pixel_format, PixelFormat::Bgra8);

        let mid_y = (height as usize) / 2;
        let left_x = (width as usize) / 4;
        let right_x = ((width as usize) * 3) / 4;
        let left_off = mid_y * (frame.stride as usize) + left_x * 4;
        let right_off = mid_y * (frame.stride as usize) + right_x * 4;
        let (lb, lg, lr) = (
            frame.data[left_off],
            frame.data[left_off + 1],
            frame.data[left_off + 2],
        );
        let (rb, rg, rr) = (
            frame.data[right_off],
            frame.data[right_off + 1],
            frame.data[right_off + 2],
        );
        println!("[10-BIT P010 E2E] left(blue)=({lb},{lg},{lr}) right(red)=({rb},{rg},{rr})");
        assert!(
            lb > lr.saturating_add(120) && lb > lg.saturating_add(120),
            "10-bit P010 解码左半区应为纯蓝，实际 BGR=({lb},{lg},{lr})"
        );
        assert!(
            rr > rb.saturating_add(120) && rr > rg.saturating_add(120),
            "10-bit P010 解码右半区应为纯红，实际 BGR=({rb},{rg},{rr})"
        );

        // Also verifies whether real device HEVC 4:4:4 decoding keeps 1px alternating red/blue thin
        // lines free of chroma blur, and the real behavior of H.264 4:4:4
        println!(
            "[DEC-FMT] HEVC={:?}, H264={:?}",
            nndesk_media::codec::win_mf_tuning::probe_hardware_decoder_format_support(
                VideoCodecKind::Hevc
            ),
            nndesk_media::codec::win_mf_tuning::probe_hardware_decoder_format_support(
                VideoCodecKind::H264
            )
        );
        {
            let cfg_444 = EncoderConfig {
                width: 640,
                height: 360,
                target_fps: 60,
                bitrate_kbps: 20_000,
                chroma: ChromaSubsampling::Yuv444,
                color_depth: ColorDepth::Bit8,
                intra_refresh: false,
            };
            let mut enc = NvencNativeEncoder::new(VideoCodecKind::Hevc, cfg_444).expect("hevc 444");
            let (_b, mut dec) =
                DecoderFactory::create(VideoCodecKind::Hevc, true).expect("hevc dec");
            let stripes = make_1px_red_blue_stripes_bgra(640, 360);
            let tex = create_bgra_gpu_texture(enc.d3d11_device(), 640, 360, &stripes);
            let mut bs = Vec::new();
            let mut decoded_444 = None;
            for seq in 0..8u64 {
                if seq == 0 {
                    enc.request_keyframe();
                }
                let meta = enc
                    .encode_d3d11_texture(&tex, seq * 16_666, &mut bs)
                    .expect("4:4:4 encode");
                let pkt = EncodedFrame {
                    header: VideoFrameHeader {
                        frame_seq: seq,
                        capture_timestamp_us: seq * 16_666,
                        codec: WireVideoCodec::from_domain(VideoCodecKind::Hevc) as u8,
                        flags: if meta.is_keyframe {
                            FrameFlags::KEY_FRAME | FrameFlags::CHROMA_444
                        } else {
                            FrameFlags::CHROMA_444
                        },
                        display_id: 0,
                        payload_len: bs.len() as u32,
                        encode_time_us: meta.encode_time_us,
                    },
                    payload: bs.clone(),
                };
                if let Some(f) = dec.decode(&pkt).expect("HEVC 4:4:4 decode") {
                    decoded_444 = Some(f);
                    if seq >= 2 {
                        break;
                    }
                }
            }
            let f = decoded_444.expect("HEVC 4:4:4 必须成功解码出帧");
            assert_eq!(f.width, 640);
            assert_eq!(f.height, 360);
            assert_eq!(f.pixel_format, PixelFormat::Bgra8);
            let y = 180usize;
            for x in 100..116usize {
                let o = y * (f.stride as usize) + x * 4;
                let (b, g, r) = (f.data[o], f.data[o + 1], f.data[o + 2]);
                if x % 2 == 0 {
                    assert!(
                        r > b.saturating_add(160) && r > g.saturating_add(160),
                        "HEVC 4:4:4 1px 偶数红线 x={x} 不得色度发糊，实际 BGR=({b},{g},{r})"
                    );
                } else {
                    assert!(
                        b > r.saturating_add(160) && b > g.saturating_add(160),
                        "HEVC 4:4:4 1px 奇数蓝线 x={x} 不得色度发糊，实际 BGR=({b},{g},{r})"
                    );
                }
            }
        }
    }

    /// Regression test: `NvencNativeEncoder::encode` must return an error rather than read out of
    /// bounds for an illegal BGRA8 `stride` and truncated short buffers.
    #[test]
    fn native_nvenc_rejects_invalid_bgra_stride_and_truncated_buffer() {
        if !is_native_nvenc_dll_available()
            || probe_native_nvenc_capabilities().is_none_or(|caps| !caps.supports_h264)
        {
            eprintln!(
                "skip: 当前环境无可用 NVIDIA NVENC H.264 硬件编码器，跳过原生 NVENC 非法步长与截断缓冲校验测试"
            );
            return;
        }

        let cfg = EncoderConfig {
            width: 320,
            height: 180,
            target_fps: 60,
            bitrate_kbps: 2_000,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            intra_refresh: false,
        };
        let mut encoder = NvencNativeEncoder::new(VideoCodecKind::H264, cfg)
            .expect("初始化原生 NVENC H.264 成功");
        let mut out = Vec::new();

        // 1. Illegal stride (smaller than width * 4 = 1280)
        let bad_stride_frame = CapturedFrame {
            display_id: 0,
            width: 320,
            height: 180,
            stride: 640,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1,
            dirty_rects: Vec::new(),
            data: vec![0u8; 320 * 180 * 4],
            cursor: None,
        };
        assert!(
            encoder.encode(&bad_stride_frame, &mut out).is_err(),
            "stride < width * 4 必须被明确拒绝"
        );

        // 2. Truncated short buffer (total bytes less than (height - 1) * stride + width * 4)
        let truncated_frame = CapturedFrame {
            display_id: 0,
            width: 320,
            height: 180,
            stride: 320 * 4,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 2,
            dirty_rects: Vec::new(),
            data: vec![0u8; 320 * 100 * 4],
            cursor: None,
        };
        assert!(
            encoder.encode(&truncated_frame, &mut out).is_err(),
            "截断的 BGRA8 缓冲必须被明确拒绝"
        );
    }

    /// Verifies the lifecycle safety of Windows WASAPI `IMMNotificationClient` on a separate
    /// managed MTA thread:
    /// it does not pollute the caller's STA apartment, supports creating on one thread and handing
    /// over to another for safe drop and unregistration, and the audio hot rebind exits boundedly.
    #[test]
    fn wasapi_notification_watcher_lifecycle_and_audio_hot_rebind_smoke() {
        assert!(is_wasapi_device_invalidated_error("HRESULT 0x88890004"));
        assert!(is_wasapi_device_invalidated_error(
            "AUDCLNT_E_DEVICE_INVALIDATED"
        ));
        assert!(!is_wasapi_device_invalidated_error(
            "temporary buffer underrun"
        ));

        // Regression test: creates the listener on an STA thread (without polluting the STA), then
        // hands it to another separate thread to drop and unregister.
        let sta_handle = std::thread::spawn(|| {
            // SAFETY: the separate test thread is explicitly initialized as STA, simulating the
            // apartment environment of the GPUI UI main thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            assert!(hr.is_ok(), "测试线程初始化 STA 成功：{hr:?}");
            let watcher = WasapiDefaultDeviceWatcher::new_render_watcher()
                .expect("在 STA 线程上创建独立 MTA WASAPI 监听器应成功且不冲突");
            assert_eq!(watcher.epoch(), 0);
            // SAFETY: released in a pair with the STA initialization above.
            unsafe { CoUninitialize() };
            watcher
        });
        let moved_watcher = sta_handle.join().expect("STA 创建线程正常返回");
        let drop_handle = std::thread::spawn(move || {
            drop(moved_watcher);
        });
        drop_handle
            .join()
            .expect("跨线程析构 WASAPI 监听器正常完成");

        // 8 consecutive rounds of registration and drop/unregistration, verifying zero COM
        // reference count anomalies or thread leaks.
        for _ in 0..8 {
            let watcher = WasapiDefaultDeviceWatcher::new_render_watcher()
                .expect("注册 Windows WASAPI 默认设备监听器成功");
            assert_eq!(watcher.epoch(), 0);
            drop(watcher);
        }

        // If the current host has active audio endpoints, measures the hot rebind trigger and
        // bounded drop reclamation of the capturer and player.
        if let Ok(mut capturer) = CpalAudioCapturer::new_system_loopback() {
            capturer.trigger_device_rebind();
            let _ = capturer.capture_next(20);
            assert!(
                capturer.rebind_count() >= 1,
                "触发默认设备变更后音频采集器应完成一次热重绑"
            );
            drop(capturer);
        }

        if let Ok(mut player) = CpalAudioPlayer::new() {
            player.set_muted(true);
            player.set_volume(0.42);
            player.trigger_device_rebind();
            let silent = vec![0.0f32; 480];
            let frame = build_pcm_audio_frame(1, 0, 2, 5, &silent);
            player.play(&frame).expect("热重绑后播放静音帧成功");
            assert!(
                player.rebind_count() >= 1,
                "触发默认设备变更后音频播放器应完成一次热重绑"
            );
            drop(player);
        }
    }

    /// Regression test: the default NVENC main interactive preset switches to single pass
    /// `P3 + ULTRA_LOW_LATENCY + MULTI_PASS_DISABLED`,
    /// removing the per-frame encode latency introduced by two-pass quarter resolution preanalysis.
    #[test]
    fn primary_nvenc_profile_uses_single_pass_ultra_low_latency_p3() {
        use nndesk_media::codec::{
            win_nvenc_config::{NvencTuningProfile, resolve_nvenc_tuning_params},
            win_nvenc_ffi::{
                NV_ENC_MULTI_PASS_DISABLED, NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P3_GUID,
                NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            },
        };

        let (preset, tuning, multi_pass) =
            resolve_nvenc_tuning_params(NvencTuningProfile::PrimarySharpLowLatency);
        assert_eq!(preset, NV_ENC_PRESET_P3_GUID);
        assert_eq!(tuning, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);
        assert_eq!(multi_pass, NV_ENC_MULTI_PASS_DISABLED);

        let (compat_preset, compat_tuning, compat_multi_pass) =
            resolve_nvenc_tuning_params(NvencTuningProfile::UniversalCompatUltraLowLatency);
        assert_eq!(compat_preset, NV_ENC_PRESET_P1_GUID);
        assert_eq!(compat_tuning, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);
        assert_eq!(compat_multi_pass, NV_ENC_MULTI_PASS_DISABLED);
    }
}
