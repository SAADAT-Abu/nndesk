//! Windows DXGI HDR / WCG（scRGB FP16）→ SDR（sRGB BGRA8）归一化数学、色彩空间区分、
//! 动态状态迁移及降级故障分类回归测试（移植自 RustDesk PR #16033）。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_media::{
    DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW,
    HDR_OUTPUT_STATE_REFRESH_INTERVAL, HdrOutputState, HdrTonemapFailureKind,
    SRGB_LINEAR_THRESHOLD, evaluate_hdr_output_state_transition, hdr_tonemap_cbuffer_params,
    is_hdr10_dxgi_color_space, linear_scrgb_to_srgb_channel, sdr_white_level_to_inv_scale,
    should_mark_hdr_tonemap_unavailable, tonemap_scrgb_pixel_to_bgra8, wide_device_name_eq,
};

/// 验证 `DISPLAYCONFIG_SDR_WHITE_LEVEL`（1000 == 80 nits）到 `inv_sdr_white` 常量缓冲参数的换算精度与零值防呆。
#[test]
fn sdr_white_level_scaling_matches_displayconfig_units() {
    assert_eq!(DISPLAYCONFIG_SDR_WHITE_LEVEL_DEFAULT, 1000);
    assert_eq!(HDR_OUTPUT_STATE_REFRESH_INTERVAL.as_secs(), 1);

    // WCG（None）、异常零值（Some(0)）及 80 nits 基准（Some(1000)）均应保持 1.0。
    assert!((sdr_white_level_to_inv_scale(None) - 1.0).abs() < 1e-6);
    assert!((sdr_white_level_to_inv_scale(Some(0)) - 1.0).abs() < 1e-6);
    assert!((sdr_white_level_to_inv_scale(Some(1000)) - 1.0).abs() < 1e-6);

    // 200 nits = 2500 -> inv_sdr_white = 0.4；400 nits = 5000 -> inv_sdr_white = 0.2。
    assert!((sdr_white_level_to_inv_scale(Some(2500)) - 0.4).abs() < 1e-6);
    assert!((sdr_white_level_to_inv_scale(Some(5000)) - 0.2).abs() < 1e-6);

    let cbuf = hdr_tonemap_cbuffer_params(Some(2500));
    assert!((cbuf[0] - 0.4).abs() < 1e-6);
    assert_eq!([cbuf[1], cbuf[2], cbuf[3]], [0.0, 0.0, 0.0]);
}

/// 验证 scRGB → sRGB 传递函数、负值/超白钳位及 HDR 200 nits 桌面 SDR 中灰/白点 1:1 还原（消除泛白根因）。
#[test]
fn scrgb_to_srgb_normalization_restores_sdr_midgray_and_prevents_washout() {
    // 1. 负值 scRGB（广色域越界）必须安全钳位至 0.0，绝不能在 pow(_, 1/2.4) 产生 NaN。
    assert_eq!(linear_scrgb_to_srgb_channel(-0.25, 0.4), 0.0);
    assert_eq!(linear_scrgb_to_srgb_channel(0.0, 0.4), 0.0);

    // 2. 低亮度线性段（<= 0.0031308）严格遵循 12.92 * lin，且在分段阈值处连续。
    let lo = linear_scrgb_to_srgb_channel(0.001, 1.0);
    assert!((lo - 0.012_92).abs() < 1e-6);
    let at_thresh = linear_scrgb_to_srgb_channel(SRGB_LINEAR_THRESHOLD, 1.0);
    let above_thresh = linear_scrgb_to_srgb_channel(SRGB_LINEAR_THRESHOLD + 1e-6, 1.0);
    assert!((at_thresh - above_thresh).abs() < 1e-4);

    // 3. 典型 Windows HDR（SDR 亮度 200 nits => DISPLAYCONFIG_SDR_WHITE_LEVEL = 2500，scRGB 白点 = 2.5）：
    //    sRGB 0.5 中灰对应的线性亮度约为 0.214041，在 200 nits HDR 桌面上存储为 0.214041 * 2.5 = 0.535103。
    let sdr_midgray_linear = 0.214_041_f32;
    let hdr_200nit_midgray_scrgb = sdr_midgray_linear * 2.5;
    let bgra_fixed = tonemap_scrgb_pixel_to_bgra8(
        [
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
        ],
        Some(2500),
    );
    assert!(
        bgra_fixed[0].abs_diff(128) <= 1
            && bgra_fixed[1].abs_diff(128) <= 1
            && bgra_fixed[2].abs_diff(128) <= 1
            && bgra_fixed[3] == 0xFF,
        "200 nits HDR 桌面 SDR 中灰归一化后应还原为 ~128，实际 {bgra_fixed:?}"
    );

    // 对比未除以 SDR 白电平（模拟旧版直接裁切）时，同一像素会过曝至 ~193（画面泛白）。
    let bgra_unscaled = tonemap_scrgb_pixel_to_bgra8(
        [
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
            hdr_200nit_midgray_scrgb,
        ],
        None,
    );
    assert!(
        bgra_unscaled[0] >= 190,
        "未归一化时 200 nits 中灰应明显过曝（>=190），实际 {bgra_unscaled:?}"
    );

    // 4. SDR 白点（2.5）与 HDR 超白高光（6.0）均安全映射为 255，且验证 BGRA 通道顺序 [B, G, R, 255]。
    let bgra_primary = tonemap_scrgb_pixel_to_bgra8([2.5, 0.0, 6.0], Some(2500));
    assert_eq!(bgra_primary, [255, 0, 255, 255]);

    // 5. WCG（Advanced Color SDR，sdr_white_level = None）下 1.0 即参考白点，仅做 scRGB → sRGB 传递。
    let bgra_wcg = tonemap_scrgb_pixel_to_bgra8([1.0, sdr_midgray_linear, 0.0], None);
    assert_eq!(bgra_wcg[0], 0);
    assert!(bgra_wcg[1].abs_diff(128) <= 1);
    assert_eq!(bgra_wcg[2], 255);
    assert_eq!(bgra_wcg[3], 0xFF);
}

/// 验证 `IDXGIOutput6::GetDesc1().ColorSpace` 对 HDR10（G2084/P2020）与 WCG/SDR（G22/P709）的精确区分。
#[test]
fn hdr_vs_wcg_dxgi_color_space_classification() {
    assert!(is_hdr10_dxgi_color_space(
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020_RAW
    ));
    assert!(!is_hdr10_dxgi_color_space(0)); // DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 (SDR/WCG)
    assert!(!is_hdr10_dxgi_color_space(1)); // DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
}

/// 验证动态刷新 HDR 状态与 SDR 亮度滑块时的状态机迁移及瞬态查询失败容错（不闪烁回退 80 nits）。
#[test]
fn hdr_output_state_transitions_track_slider_and_tolerate_transient_reads() {
    let hdr_200 = HdrOutputState {
        is_hdr: true,
        sdr_white_level: Some(2500),
    };

    // 状态无变化时不触发常量缓冲更新。
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, Some(true), Some(2500)),
        None
    );

    // 瞬态无法读取白电平或 GetDesc1 失败时保留既有白电平，避免画面闪烁。
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, Some(true), None),
        None
    );
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, None, Some(2500)),
        None
    );

    // 拖动 Windows SDR 亮度滑块（200 nits -> 240 nits）立即产生更新。
    assert_eq!(
        evaluate_hdr_output_state_transition(hdr_200, Some(true), Some(3000)),
        Some(HdrOutputState {
            is_hdr: true,
            sdr_white_level: Some(3000),
        })
    );

    // 从 HDR 动态切换至 WCG（非 HDR FP16）时，强制清空 sdr_white_level 为 None（按 1.0 处理）。
    let wcg_state = evaluate_hdr_output_state_transition(hdr_200, Some(false), Some(2500))
        .expect("HDR -> WCG 切换必须更新状态");
    assert_eq!(
        wcg_state,
        HdrOutputState {
            is_hdr: false,
            sdr_white_level: None,
        }
    );

    // 从 WCG 动态开启 HDR 时恢复应用 SDR 白电平。
    assert_eq!(
        evaluate_hdr_output_state_transition(wcg_state, Some(true), Some(2500)),
        Some(hdr_200)
    );
}

/// 验证永久性故障（缺 `d3dcompiler_47.dll`/编译失败）与设备级故障的隔离策略。
#[test]
fn failure_classification_separates_permanent_from_device_scoped() {
    assert!(should_mark_hdr_tonemap_unavailable(
        HdrTonemapFailureKind::Permanent
    ));
    assert!(!should_mark_hdr_tonemap_unavailable(
        HdrTonemapFailureKind::DeviceScoped
    ));
}

/// 验证 UTF-16 GDI 设备名比较拒绝全零空串误匹配，并精确匹配 NUL 截断后的合法设备名。
#[test]
fn wide_device_name_comparison_rejects_empty_and_matches_nul_terminated() {
    let empty_a = [0u16; 32];
    let empty_b = [0u16; 32];
    assert!(!wide_device_name_eq(&empty_a, &empty_b));

    let mut disp1_a = [0u16; 32];
    let mut disp1_b = [0xFFFFu16; 32];
    for (idx, ch) in r"\\.\DISPLAY1".encode_utf16().enumerate() {
        disp1_a[idx] = ch;
        disp1_b[idx] = ch;
    }
    disp1_b[r"\\.\DISPLAY1".len()] = 0;
    assert!(wide_device_name_eq(&disp1_a, &disp1_b));

    let mut disp2 = [0u16; 32];
    for (idx, ch) in r"\\.\DISPLAY2".encode_utf16().enumerate() {
        disp2[idx] = ch;
    }
    assert!(!wide_device_name_eq(&disp1_a, &disp2));
}

/// Windows WARP D3D11 端到端回归测试：
/// 实测从 System32 动态编译 HDR 归一化 VS/PS 着色器并在真实 D3D11 管线上渲染 FP16 scRGB 像素
/// （覆盖纯黑 `0.0` 防 `pow(0)` NaN、负值钳位、200 nits SDR 中灰 1:1 还原及超白高光钳位）。
#[cfg(windows)]
#[test]
fn windows_warp_d3d11_hdr_tonemap_shader_renders_exact_srgb_without_nan() {
    use std::mem::size_of_val;

    use windows::{
        Win32::Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST},
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
                D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                D3D11_USAGE_STAGING, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer,
                ID3D11RenderTargetView, ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            Dxgi::Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
            },
        },
        core::Interface,
    };

    /// 将常规有限 `f32` 精确编码为 IEEE 754 binary16（半精度浮点）位模式。
    fn f32_to_f16(val: f32) -> u16 {
        let bits = val.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xFF) as i32;
        let mant = bits & 0x007F_FFFF;
        if exp == 0 {
            return sign;
        }
        let half_exp = exp - 127 + 15;
        if half_exp <= 0 {
            return sign;
        }
        if half_exp >= 31 {
            return sign | 0x7C00;
        }
        sign | ((half_exp as u16) << 10) | ((mant >> 13) as u16)
    }

    let (vs_bytes, ps_bytes) = nndesk_media::capture::win_dxgi_hdr::hdr_tonemap_shader_bytecode()
        .expect("System32 d3dcompiler_47.dll 应成功编译 HDR 归一化着色器");
    assert!(!vs_bytes.is_empty() && !ps_bytes.is_empty());

    let (mut device, mut context) = (None, None);
    // SAFETY: 使用 Windows 内置 WARP 软件光栅化设备进行确定性无头 D3D11 管线测试。
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .expect("创建 D3D11 WARP 测试设备失败");
    }
    let device = device.expect("WARP device");
    let context = context.expect("WARP context");

    let midgray_200nit = 0.214_041_f32 * 2.5;
    // 4 个测试像素：[纯黑 0.0], [负值 -0.5], [200 nits 中灰], [R=2.5, G=0.0, B=6.0 超白]
    let pixels_f16: [[u16; 4]; 4] = [
        [
            f32_to_f16(0.0),
            f32_to_f16(0.0),
            f32_to_f16(0.0),
            f32_to_f16(1.0),
        ],
        [
            f32_to_f16(-0.5),
            f32_to_f16(-0.2),
            f32_to_f16(0.0),
            f32_to_f16(1.0),
        ],
        [
            f32_to_f16(midgray_200nit),
            f32_to_f16(midgray_200nit),
            f32_to_f16(midgray_200nit),
            f32_to_f16(1.0),
        ],
        [
            f32_to_f16(2.5),
            f32_to_f16(0.0),
            f32_to_f16(6.0),
            f32_to_f16(1.0),
        ],
    ];

    let sample = DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
    };
    let src_desc = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: sample,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let src_init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels_f16.as_ptr().cast(),
        SysMemPitch: size_of_val(&pixels_f16) as u32,
        SysMemSlicePitch: 0,
    };
    let dst_desc = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: sample,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..dst_desc
    };
    let params = hdr_tonemap_cbuffer_params(Some(2500));
    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of_val(&params) as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let cb_init = D3D11_SUBRESOURCE_DATA {
        pSysMem: params.as_ptr().cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };

    let mut out_pixels = [[0u8; 4]; 4];
    // SAFETY: 标准 WARP 设备上执行一次 4×1 全屏三角形着色器渲染并同步读回验证像素值。
    unsafe {
        let (mut vs, mut ps, mut cb) = (None, None, None);
        device
            .CreateVertexShader(vs_bytes, None, Some(&mut vs))
            .expect("CreateVertexShader");
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps))
            .expect("CreatePixelShader");
        device
            .CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cb))
            .expect("CreateBuffer");

        let (mut src_tex, mut dst_tex, mut stg_tex) = (None, None, None);
        device
            .CreateTexture2D(&src_desc, Some(&src_init), Some(&mut src_tex))
            .expect("CreateTexture2D(src)");
        device
            .CreateTexture2D(&dst_desc, None, Some(&mut dst_tex))
            .expect("CreateTexture2D(dst)");
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut stg_tex))
            .expect("CreateTexture2D(staging)");

        let src_tex: ID3D11Texture2D = src_tex.expect("src");
        let dst_tex: ID3D11Texture2D = dst_tex.expect("dst");
        let stg_tex: ID3D11Texture2D = stg_tex.expect("staging");

        let (mut srv, mut rtv) = (None, None);
        device
            .CreateShaderResourceView(
                &src_tex.cast::<ID3D11Resource>().unwrap(),
                None,
                Some(&mut srv),
            )
            .expect("CreateSRV");
        device
            .CreateRenderTargetView(
                &dst_tex.cast::<ID3D11Resource>().unwrap(),
                None,
                Some(&mut rtv),
            )
            .expect("CreateRTV");

        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 4.0,
            Height: 1.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
        let null_cbs: [Option<ID3D11Buffer>; 1] = [None];
        let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];

        context.OMSetRenderTargets(Some(&[rtv]), None);
        context.OMSetBlendState(None, None, 0xFFFF_FFFF);
        context.OMSetDepthStencilState(None, 0);
        context.RSSetState(None);
        context.RSSetViewports(Some(&[vp]));
        context.IASetInputLayout(None);
        context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context.VSSetShader(&vs.expect("vs"), None);
        context.PSSetShader(&ps.expect("ps"), None);
        context.PSSetConstantBuffers(0, Some(&[cb]));
        context.PSSetShaderResources(0, Some(&[srv]));
        context.Draw(3, 0);
        context.PSSetShaderResources(0, Some(&null_srvs));
        context.PSSetConstantBuffers(0, Some(&null_cbs));
        context.OMSetRenderTargets(Some(&null_rtvs), None);

        let stg_res: ID3D11Resource = stg_tex.cast().unwrap();
        let dst_res: ID3D11Resource = dst_tex.cast().unwrap();
        context.CopyResource(&stg_res, &dst_res);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("Map staging");
        let row = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 16);
        for (i, dst) in out_pixels.iter_mut().enumerate() {
            dst.copy_from_slice(&row[i * 4..(i + 1) * 4]);
        }
        context.Unmap(&stg_res, 0);
    }

    assert_eq!(out_pixels[0], [0, 0, 0, 255], "纯黑像素不应产生 NaN 或噪点");
    assert_eq!(out_pixels[1], [0, 0, 0, 255], "负值 scRGB 应钳位为纯黑");
    assert!(
        out_pixels[2][0].abs_diff(128) <= 2
            && out_pixels[2][1].abs_diff(128) <= 2
            && out_pixels[2][2].abs_diff(128) <= 2
            && out_pixels[2][3] == 255,
        "200 nits 中灰在 GPU 着色器下应还原为 ~128，实际 {:?}",
        out_pixels[2]
    );
    assert_eq!(
        out_pixels[3],
        [255, 0, 255, 255],
        "R=2.5 / G=0.0 / B=6.0 应映射为 BGRA [255, 0, 255, 255]"
    );
}
