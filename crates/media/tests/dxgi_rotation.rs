//! Regression tests for DXGI portrait rotation math, dirty rects, cursor coordinates and Windows
//! WARP GPU.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::ports::media::DirtyRect;
use nndesk_media::capture::{
    cursor::{
        CursorVisibilityCheckInput, pointer_origin_to_hotspot,
        resolve_cursor_visibility_with_os_check,
    },
    rotation::{
        DisplayRotation, map_dst_pixel_to_src, resolve_dxgi_rotation, rotate_bgra_cpu,
        rotate_dirty_rect, rotated_dimensions,
    },
};

const ROTATIONS: [DisplayRotation; 4] = [
    DisplayRotation::Identity,
    DisplayRotation::Rotate90,
    DisplayRotation::Rotate180,
    DisplayRotation::Rotate270,
];

/// A separate test-only forward mapping; it deliberately does not call the production inverse
/// mapping, so a shared error in both implementations cannot give a false green.
fn forward_pixel(x: u32, y: u32, width: u32, height: u32, rotation: DisplayRotation) -> (u32, u32) {
    match rotation {
        DisplayRotation::Identity => (x, y),
        DisplayRotation::Rotate90 => (height - 1 - y, x),
        DisplayRotation::Rotate180 => (width - 1 - x, height - 1 - y),
        DisplayRotation::Rotate270 => (y, width - 1 - x),
    }
}

/// Builds a source image with unique four-byte pixels and non-zero stride padding.
fn patterned_source(width: u32, height: u32, stride: usize) -> Vec<u8> {
    let mut bytes = vec![0xCD; stride * height as usize];
    for y in 0..height {
        for x in 0..width {
            let index = y * width + x;
            let pixel = [
                index as u8,
                (x * 31 + y) as u8,
                (y * 47 + x) as u8,
                255 - index as u8,
            ];
            let start = y as usize * stride + x as usize * 4;
            bytes[start..start + 4].copy_from_slice(&pixel);
        }
    }
    bytes
}

/// Verifies the authoritative value, the UNSPECIFIED fallback, the inconsistency diagnostic marker
/// and the unknown enum rejection boundary.
#[test]
fn dxgi_rotation_resolution_covers_fallback_mismatch_and_unknown_values() {
    assert_eq!(
        resolve_dxgi_rotation(0, 0),
        Ok((DisplayRotation::Identity, false))
    );
    assert_eq!(
        resolve_dxgi_rotation(1, 0),
        Ok((DisplayRotation::Identity, false))
    );
    assert_eq!(
        resolve_dxgi_rotation(0, 2),
        Ok((DisplayRotation::Rotate90, false))
    );
    assert_eq!(
        resolve_dxgi_rotation(0, 3),
        Ok((DisplayRotation::Rotate180, false))
    );
    assert_eq!(
        resolve_dxgi_rotation(0, 4),
        Ok((DisplayRotation::Rotate270, false))
    );
    assert_eq!(
        resolve_dxgi_rotation(2, 2),
        Ok((DisplayRotation::Rotate90, false))
    );
    assert_eq!(
        resolve_dxgi_rotation(4, 2),
        Ok((DisplayRotation::Rotate270, true))
    );
    assert_eq!(
        resolve_dxgi_rotation(2, 0),
        Ok((DisplayRotation::Rotate90, false))
    );
    assert_eq!(resolve_dxgi_rotation(-1, 1), Err(-1));
    assert_eq!(resolve_dxgi_rotation(1, 5), Err(5));
    assert_eq!(resolve_dxgi_rotation(0, i32::MAX), Err(i32::MAX));
}

/// Cross-checks the four rotations, asymmetric sizes and arbitrary source/target strides with the
/// separate forward mapping.
#[test]
fn cpu_rotation_matches_independent_forward_mapping_with_padded_strides() {
    for (width, height) in [(3, 2), (5, 3)] {
        let src_stride = width as usize * 4 + 12;
        let src = patterned_source(width, height, src_stride);
        for rotation in ROTATIONS {
            let (dst_width, dst_height) = rotated_dimensions(width, height, rotation);
            assert_eq!(
                (dst_width, dst_height),
                match rotation {
                    DisplayRotation::Identity | DisplayRotation::Rotate180 => (width, height),
                    DisplayRotation::Rotate90 | DisplayRotation::Rotate270 => (height, width),
                }
            );
            let dst_stride = dst_width as usize * 4 + 20;
            let mut expected = vec![0xA5; dst_stride * dst_height as usize];
            for src_y in 0..height {
                for src_x in 0..width {
                    let (dst_x, dst_y) = forward_pixel(src_x, src_y, width, height, rotation);
                    assert_eq!(
                        map_dst_pixel_to_src(dst_x, dst_y, width, height, rotation),
                        (src_x, src_y)
                    );
                    let src_start = src_y as usize * src_stride + src_x as usize * 4;
                    let dst_start = dst_y as usize * dst_stride + dst_x as usize * 4;
                    expected[dst_start..dst_start + 4]
                        .copy_from_slice(&src[src_start..src_start + 4]);
                }
            }

            let mut actual = vec![0xA5; dst_stride * dst_height as usize];
            assert_eq!(
                rotate_bgra_cpu(
                    &src,
                    src_stride,
                    width,
                    height,
                    rotation,
                    &mut actual,
                    dst_stride,
                )
                .expect("valid padded rotation"),
                (dst_width, dst_height)
            );
            assert_eq!(actual, expected, "{width}x{height} {rotation:?}");
        }
    }
}

/// Verifies illegal sizes, strides and buffers are rejected before writing, avoiding partial
/// corruption of the target frame.
#[test]
fn cpu_rotation_rejects_invalid_geometry_without_writing_destination() {
    let src = patterned_source(3, 2, 16);
    let mut dst = [0x7Bu8; 128];
    assert!(rotate_bgra_cpu(&src, 16, 0, 2, DisplayRotation::Rotate90, &mut dst, 8).is_err());
    assert!(rotate_bgra_cpu(&src, 11, 3, 2, DisplayRotation::Rotate90, &mut dst, 8).is_err());
    assert!(rotate_bgra_cpu(&src, 16, 3, 2, DisplayRotation::Rotate90, &mut dst, 7).is_err());
    assert!(rotate_bgra_cpu(&src[..20], 16, 3, 2, DisplayRotation::Rotate90, &mut dst, 8).is_err());
    assert!(rotate_bgra_cpu(&src, 16, 3, 2, DisplayRotation::Rotate90, &mut dst[..8], 8).is_err());
    assert_eq!(dst, [0x7B; 128]);
}

/// Verifies half-open dirty rect clipping, empty rects, out-of-bounds and single-pixel boundaries
/// at odd sizes.
#[test]
fn dirty_rect_rotation_clips_half_open_rects_and_preserves_odd_boundaries() {
    let rect = DirtyRect {
        x: 1,
        y: 0,
        width: 3,
        height: 2,
    };
    assert_eq!(
        rotate_dirty_rect(rect, 5, 3, DisplayRotation::Identity),
        Some(rect)
    );
    assert_eq!(
        rotate_dirty_rect(rect, 5, 3, DisplayRotation::Rotate90),
        Some(DirtyRect {
            x: 1,
            y: 1,
            width: 2,
            height: 3
        })
    );
    assert_eq!(
        rotate_dirty_rect(rect, 5, 3, DisplayRotation::Rotate180),
        Some(DirtyRect {
            x: 1,
            y: 1,
            width: 3,
            height: 2
        })
    );
    assert_eq!(
        rotate_dirty_rect(rect, 5, 3, DisplayRotation::Rotate270),
        Some(DirtyRect {
            x: 0,
            y: 1,
            width: 2,
            height: 3
        })
    );

    let full = DirtyRect {
        x: 0,
        y: 0,
        width: 5,
        height: 3,
    };
    assert_eq!(
        rotate_dirty_rect(full, 5, 3, DisplayRotation::Rotate90),
        Some(DirtyRect {
            x: 0,
            y: 0,
            width: 3,
            height: 5
        })
    );
    assert_eq!(
        rotate_dirty_rect(full, 5, 3, DisplayRotation::Rotate270),
        Some(DirtyRect {
            x: 0,
            y: 0,
            width: 3,
            height: 5
        })
    );
    let corner = DirtyRect {
        x: 4,
        y: 2,
        width: 10,
        height: 10,
    };
    assert_eq!(
        rotate_dirty_rect(corner, 5, 3, DisplayRotation::Rotate90),
        Some(DirtyRect {
            x: 0,
            y: 4,
            width: 1,
            height: 1
        })
    );
    assert_eq!(
        rotate_dirty_rect(corner, 5, 3, DisplayRotation::Rotate270),
        Some(DirtyRect {
            x: 2,
            y: 0,
            width: 1,
            height: 1
        })
    );
    assert_eq!(
        rotate_dirty_rect(
            DirtyRect {
                x: 8,
                y: 0,
                width: 2,
                height: 2
            },
            5,
            3,
            DisplayRotation::Rotate90
        ),
        None
    );
    assert_eq!(
        rotate_dirty_rect(
            DirtyRect {
                x: 1,
                y: 1,
                width: 0,
                height: 2
            },
            5,
            3,
            DisplayRotation::Identity
        ),
        None
    );
    assert_eq!(
        rotate_dirty_rect(
            DirtyRect {
                x: u32::MAX - 1,
                y: 0,
                width: 10,
                height: 1
            },
            5,
            3,
            DisplayRotation::Rotate180
        ),
        None
    );
}

/// Verifies the cursor hotspot is not transformed twice by frame rotation in portrait mode with a
/// negative origin.
#[test]
fn rotated_portrait_monitor_keeps_negative_origin_cursor_and_hotspot_upright() {
    let hotspot = pointer_origin_to_hotspot((10, 20), (7, 13));
    assert_eq!(hotspot, (17, 33));
    let resolved = resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
        mouse_updated: true,
        dxgi_visible: true,
        dxgi_pos: hotspot,
        os_cursor: Some((true, -1423, 33)),
        display_origin: (-1440, 0),
        display_size: (1440, 2560),
        prev_visible: false,
        prev_pos: (0, 0),
    });
    assert_eq!(resolved, Some((true, (17, 33))));

    let left_display = resolve_cursor_visibility_with_os_check(CursorVisibilityCheckInput {
        mouse_updated: false,
        dxgi_visible: true,
        dxgi_pos: hotspot,
        os_cursor: Some((true, -1441, 33)),
        display_origin: (-1440, 0),
        display_size: (1440, 2560),
        prev_visible: true,
        prev_pos: hotspot,
    });
    assert_eq!(left_display, Some((false, hotspot)));
}

#[cfg(windows)]
mod windows_tests {
    use super::*;
    use nndesk_media::{
        GpuCopyTextureCache,
        capture::{
            win_dxgi_hdr::hdr_tonemap_shader_bytecode,
            win_dxgi_rotate::{DxgiRotationConverter, dxgi_rotation_shader_bytecode},
        },
        hdr_tonemap_cbuffer_params,
    };
    use windows::{
        Win32::Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_WARP, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            },
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_BLEND_DESC, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_BACK, D3D11_FILL_SOLID,
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_SDK_VERSION,
                D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                D3D11_USAGE_STAGING, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer, ID3D11Device,
                ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Resource,
                ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            Dxgi::Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
            },
        },
        core::Interface,
    };

    /// Creates a headless WARP device, so the test does not depend on a physical GPU or a real
    /// desktop session.
    fn warp() -> (ID3D11Device, ID3D11DeviceContext) {
        let (mut device, mut context) = (None, None);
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
            .expect("create WARP device");
        }
        (device.expect("device"), context.expect("context"))
    }

    /// Builds a single-layer single-sample BGRA texture description.
    fn texture_desc(width: u32, height: u32, format: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        }
    }

    /// Creates the source texture with an upload stride, covering the constraint that D3D11 row
    /// padding does not change valid pixels.
    fn create_bgra(
        device: &ID3D11Device,
        data: &[u8],
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        stride: u32,
    ) -> ID3D11Texture2D {
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: stride,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe {
            device
                .CreateTexture2D(
                    &texture_desc(width, height, format),
                    Some(&init),
                    Some(&mut texture),
                )
                .expect("create source texture");
        }
        texture.expect("source texture")
    }

    /// Reads any test texture back as compact bytes, removing the staging `RowPitch` padding row by
    /// row.
    fn readback(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
    ) -> (D3D11_TEXTURE2D_DESC, Vec<u8>) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let bytes_per_pixel = match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => 4,
            _ => panic!("unexpected test format {:?}", desc.Format),
        };
        let mut staging_desc = desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;
        let mut staging = None;
        unsafe {
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .expect("create staging texture");
        }
        let staging = staging.expect("staging texture");
        unsafe {
            let src: ID3D11Resource = texture.cast().expect("source resource");
            let dst: ID3D11Resource = staging.cast().expect("staging resource");
            context.CopyResource(&dst, &src);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map staging texture");
            let row_bytes = desc.Width as usize * bytes_per_pixel;
            assert!(!mapped.pData.is_null() && mapped.RowPitch as usize >= row_bytes);
            let mut bytes = Vec::with_capacity(row_bytes * desc.Height as usize);
            for row in 0..desc.Height as usize {
                let start = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize);
                bytes.extend_from_slice(std::slice::from_raw_parts(start, row_bytes));
            }
            context.Unmap(&dst, 0);
            (desc, bytes)
        }
    }

    /// Verifies the converter leaves no per-frame resource bound in the immediate context.
    fn assert_unbound(context: &ID3D11DeviceContext) {
        unsafe {
            let mut srvs = [None::<ID3D11ShaderResourceView>];
            let mut cbs = [None::<ID3D11Buffer>];
            let mut rtvs = [None::<ID3D11RenderTargetView>];
            context.PSGetShaderResources(0, Some(&mut srvs));
            context.PSGetConstantBuffers(0, Some(&mut cbs));
            context.OMGetRenderTargets(Some(&mut rtvs), None);
            assert!(srvs[0].is_none() && cbs[0].is_none() && rtvs[0].is_none());
        }
    }

    /// Every texture in the four slots must keep its own frame; checking only the allocation count
    /// would miss in-place overwrites.
    fn assert_ring(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        textures: &[ID3D11Texture2D],
        expected: &[Vec<u8>],
    ) {
        assert_eq!(textures.len(), 4);
        assert_eq!(expected.len(), 4);
        for (index, (texture, expected)) in textures.iter().zip(expected).enumerate() {
            assert!(
                !textures[..index].contains(texture),
                "ring slot alias at {index}"
            );
            let (_, actual) = readback(device, context, texture);
            assert_eq!(&actual, expected, "ring pixel mismatch at {index}");
        }
    }

    /// Verifies the real D3D11 WARP UNORM output equals the CPU per pixel, with every per-frame
    /// resource unbound.
    #[test]
    fn warp_unorm_rotation_matches_cpu_and_unbinds_every_frame() {
        let (device, context) = warp();
        let (vs, ps) = dxgi_rotation_shader_bytecode().expect("compile rotation shaders");
        assert!(!vs.is_empty() && !ps.is_empty());
        let mut converter =
            DxgiRotationConverter::new(device.clone(), context.clone()).expect("converter");
        let (width, height, src_stride) = (5, 3, 5 * 4 + 12);
        let source_bytes = patterned_source(width, height, src_stride as usize);
        let source = create_bgra(
            &device,
            &source_bytes,
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            src_stride,
        );
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut source_desc) };

        for rotation in [
            DisplayRotation::Rotate90,
            DisplayRotation::Rotate180,
            DisplayRotation::Rotate270,
        ] {
            let (dst_width, dst_height) = rotated_dimensions(width, height, rotation);
            let mut expected = vec![0; dst_width as usize * dst_height as usize * 4];
            rotate_bgra_cpu(
                &source_bytes,
                src_stride as usize,
                width,
                height,
                rotation,
                &mut expected,
                dst_width as usize * 4,
            )
            .expect("CPU reference");
            let (rotated, desc) = converter
                .rotate(&source, &source_desc, rotation)
                .expect("GPU rotation");
            assert_eq!((desc.Width, desc.Height), (dst_width, dst_height));
            assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
            assert_unbound(&context);
            let (_, actual) = readback(&device, &context, &rotated);
            assert_eq!(actual, expected, "{rotation:?}");
        }
    }

    /// Injects an oversized target size, verifying a CreateTexture2D failure does not pollute the
    /// old cache and later valid frames can still reuse the converter correctly.
    #[test]
    fn warp_rotation_recovers_after_target_creation_failure() {
        let (device, context) = warp();
        let mut converter =
            DxgiRotationConverter::new(device.clone(), context.clone()).expect("converter");
        let source_bytes = patterned_source(2, 1, 8);
        let source = create_bgra(&device, &source_bytes, 2, 1, DXGI_FORMAT_B8G8R8A8_UNORM, 8);
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut source_desc) };
        converter
            .rotate(&source, &source_desc, DisplayRotation::Rotate90)
            .expect("initial valid frame");

        let mut invalid_desc = source_desc;
        invalid_desc.Height = u32::MAX;
        assert!(
            converter
                .rotate(&source, &invalid_desc, DisplayRotation::Rotate90)
                .is_err()
        );
        assert_unbound(&context);

        let (rotated, desc) = converter
            .rotate(&source, &source_desc, DisplayRotation::Rotate90)
            .expect("valid frame after creation failure");
        assert_eq!((desc.Width, desc.Height), (1, 2));
        let (_, actual) = readback(&device, &context, &rotated);
        let mut expected = vec![0; 8];
        rotate_bgra_cpu(
            &source_bytes,
            8,
            2,
            1,
            DisplayRotation::Rotate90,
            &mut expected,
            4,
        )
        .expect("CPU reference");
        assert_eq!(actual, expected);
        assert_unbound(&context);
    }

    /// Uses a 0..=255 full byte ramp to prove the TYPELESS staging has no gamma drift and keeps the
    /// original SRGB format.
    #[test]
    fn warp_srgb_rotation_preserves_every_byte_without_gamma_roundtrip() {
        let (device, context) = warp();
        let mut converter =
            DxgiRotationConverter::new(device.clone(), context.clone()).expect("converter");
        let (width, height) = (32, 8);
        let mut source_bytes = vec![0; width as usize * height as usize * 4];
        for index in 0..=255usize {
            source_bytes[index * 4..index * 4 + 4].copy_from_slice(&[
                index as u8,
                255 - index as u8,
                (index * 37) as u8,
                (index as u8) ^ 0xA5,
            ]);
        }
        let source = create_bgra(
            &device,
            &source_bytes,
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            width * 4,
        );
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut source_desc) };

        for rotation in [
            DisplayRotation::Rotate90,
            DisplayRotation::Rotate180,
            DisplayRotation::Rotate270,
        ] {
            let (dst_width, dst_height) = rotated_dimensions(width, height, rotation);
            let mut expected = vec![0; source_bytes.len()];
            rotate_bgra_cpu(
                &source_bytes,
                width as usize * 4,
                width,
                height,
                rotation,
                &mut expected,
                dst_width as usize * 4,
            )
            .expect("CPU reference");
            let (rotated, desc) = converter
                .rotate(&source, &source_desc, rotation)
                .expect("GPU sRGB rotation");
            assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB);
            assert_eq!((desc.Width, desc.Height), (dst_width, dst_height));
            assert_unbound(&context);
            let (_, actual) = readback(&device, &context, &rotated);
            assert_eq!(actual, expected, "sRGB byte drift on {rotation:?}");
        }
    }

    /// Presets non-default shared context state, verifying rotation only borrows the pipeline and
    /// returns it exactly before returning, rather than ClearState or a leftover viewport.
    #[test]
    fn warp_rotation_restores_preexisting_pipeline_state() {
        let (device, context) = warp();
        let mut converter =
            DxgiRotationConverter::new(device.clone(), context.clone()).expect("converter");
        let (vs_bytes, ps_bytes) = dxgi_rotation_shader_bytecode().expect("rotation shaders");
        let viewports = [
            D3D11_VIEWPORT {
                TopLeftX: 3.0,
                TopLeftY: 5.0,
                Width: 640.0,
                Height: 480.0,
                MinDepth: 0.25,
                MaxDepth: 0.75,
            },
            D3D11_VIEWPORT {
                TopLeftX: 7.0,
                TopLeftY: 11.0,
                Width: 320.0,
                Height: 200.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            },
        ];
        let blend_factor = [0.1, 0.2, 0.3, 0.4];
        let sample_mask = 0x1234_5678;
        let stencil_ref = 37;

        unsafe {
            let (mut vs, mut ps, mut blend, mut rasterizer, mut input_layout) =
                (None, None, None, None, None);
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .expect("preexisting VS");
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .expect("preexisting PS");
            device
                .CreateBlendState(&D3D11_BLEND_DESC::default(), Some(&mut blend))
                .expect("preexisting blend state");
            let rasterizer_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_BACK,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            device
                .CreateRasterizerState(&rasterizer_desc, Some(&mut rasterizer))
                .expect("preexisting rasterizer state");
            device
                .CreateInputLayout(&[], vs_bytes, Some(&mut input_layout))
                .expect("preexisting empty input layout");
            let vs = vs.expect("VS");
            let ps = ps.expect("PS");
            let blend = blend.expect("blend");
            let rasterizer = rasterizer.expect("rasterizer");
            let input_layout = input_layout.expect("input layout");

            context.OMSetBlendState(Some(&blend), Some(&blend_factor), sample_mask);
            context.OMSetDepthStencilState(None, stencil_ref);
            context.RSSetState(Some(&rasterizer));
            context.RSSetViewports(Some(&viewports));
            context.IASetInputLayout(Some(&input_layout));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(Some(&vs), None);
            context.PSSetShader(Some(&ps), None);

            let source_bytes = patterned_source(2, 1, 8);
            let source = create_bgra(&device, &source_bytes, 2, 1, DXGI_FORMAT_B8G8R8A8_UNORM, 8);
            let mut source_desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&mut source_desc);
            let (rotated, _) = converter
                .rotate(&source, &source_desc, DisplayRotation::Rotate90)
                .expect("rotation with occupied pipeline");
            let (_, actual) = readback(&device, &context, &rotated);
            let mut expected = vec![0; 8];
            rotate_bgra_cpu(
                &source_bytes,
                8,
                2,
                1,
                DisplayRotation::Rotate90,
                &mut expected,
                4,
            )
            .expect("CPU reference");
            assert_eq!(actual, expected);

            let mut actual_blend = None;
            let mut actual_factor = [0.0; 4];
            let mut actual_mask = 0;
            context.OMGetBlendState(
                Some(&mut actual_blend),
                Some(&mut actual_factor),
                Some(&mut actual_mask),
            );
            assert_eq!(actual_blend, Some(blend));
            assert_eq!(actual_factor, blend_factor);
            assert_eq!(actual_mask, sample_mask);
            let mut actual_depth = None;
            let mut actual_stencil = 0;
            context.OMGetDepthStencilState(Some(&mut actual_depth), Some(&mut actual_stencil));
            assert!(actual_depth.is_none());
            assert_eq!(actual_stencil, stencil_ref);
            assert_eq!(context.RSGetState().ok(), Some(rasterizer));
            assert_eq!(context.IAGetInputLayout().ok(), Some(input_layout));
            assert_eq!(
                context.IAGetPrimitiveTopology(),
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP
            );

            let mut viewport_count = 0;
            context.RSGetViewports(&mut viewport_count, None);
            let mut actual_viewports = vec![D3D11_VIEWPORT::default(); viewport_count as usize];
            context.RSGetViewports(&mut viewport_count, Some(actual_viewports.as_mut_ptr()));
            assert_eq!(actual_viewports, viewports);
            let (mut actual_vs, mut actual_ps) = (None, None);
            context.VSGetShader(&mut actual_vs, None, None);
            context.PSGetShader(&mut actual_ps, None, None);
            assert_eq!(actual_vs, Some(vs));
            assert_eq!(actual_ps, Some(ps));
        }
        assert_unbound(&context);
    }

    /// Verifies FP16 HDR tonemapping chained with rotation still outputs the correct upright sRGB
    /// orientation and size.
    #[test]
    fn warp_hdr_tonemap_then_rotation_produces_upright_srgb() {
        let (device, context) = warp();
        let (vs_bytes, ps_bytes) = hdr_tonemap_shader_bytecode().expect("compile HDR shaders");
        // Two scRGB primaries: R=(1,0,0) and B=(0,0,1), with half 1.0 = 0x3c00.
        let pixels = [[0x3c00, 0, 0, 0x3c00], [0, 0, 0x3c00, 0x3c00]];
        let src_desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..texture_desc(2, 1, DXGI_FORMAT_R16G16B16A16_FLOAT)
        };
        let src_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: 16,
            SysMemSlicePitch: 0,
        };
        let params = hdr_tonemap_cbuffer_params(None);
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of_val(&params) as u32,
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

        let (tonemapped, tonemapped_desc, tonemapped_bytes) = unsafe {
            let (mut vs, mut ps, mut cb, mut src, mut dst, mut srv, mut rtv) =
                (None, None, None, None, None, None, None);
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .expect("HDR VS");
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .expect("HDR PS");
            device
                .CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut cb))
                .expect("HDR CB");
            device
                .CreateTexture2D(&src_desc, Some(&src_init), Some(&mut src))
                .expect("FP16 source");
            device
                .CreateTexture2D(
                    &texture_desc(2, 1, DXGI_FORMAT_B8G8R8A8_UNORM),
                    None,
                    Some(&mut dst),
                )
                .expect("SDR target");
            let src = src.expect("FP16 source");
            let dst = dst.expect("SDR target");
            let src_res: ID3D11Resource = src.cast().expect("FP16 resource");
            let dst_res: ID3D11Resource = dst.cast().expect("SDR resource");
            device
                .CreateShaderResourceView(&src_res, None, Some(&mut srv))
                .expect("HDR SRV");
            device
                .CreateRenderTargetView(&dst_res, None, Some(&mut rtv))
                .expect("HDR RTV");
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 2.0,
                Height: 1.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            context.OMSetRenderTargets(Some(&[rtv]), None);
            context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            context.OMSetDepthStencilState(None, 0);
            context.RSSetState(None);
            context.RSSetViewports(Some(&[vp]));
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&vs.expect("HDR VS"), None);
            context.PSSetShader(&ps.expect("HDR PS"), None);
            context.PSSetConstantBuffers(0, Some(&[cb]));
            context.PSSetShaderResources(0, Some(&[srv]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None::<ID3D11ShaderResourceView>]));
            context.PSSetConstantBuffers(0, Some(&[None::<ID3D11Buffer>]));
            context.OMSetRenderTargets(Some(&[None::<ID3D11RenderTargetView>]), None);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            dst.GetDesc(&mut desc);
            let (_, bytes) = readback(&device, &context, &dst);
            (dst, desc, bytes)
        };
        assert_unbound(&context);
        assert_eq!(
            tonemapped_bytes,
            [0, 0, 255, 255, 255, 0, 0, 255],
            "HDR tonemap reference pixels"
        );

        let mut converter =
            DxgiRotationConverter::new(device.clone(), context.clone()).expect("converter");
        let (rotated, desc) = converter
            .rotate(&tonemapped, &tonemapped_desc, DisplayRotation::Rotate90)
            .expect("rotate tonemapped HDR frame");
        assert_eq!((desc.Width, desc.Height), (1, 2));
        let (_, actual) = readback(&device, &context, &rotated);
        let mut expected = vec![0; 8];
        rotate_bgra_cpu(
            &tonemapped_bytes,
            8,
            2,
            1,
            DisplayRotation::Rotate90,
            &mut expected,
            4,
        )
        .expect("CPU chained reference");
        assert_eq!(actual, expected);
        assert_eq!(actual, [0, 0, 255, 255, 255, 0, 0, 255]);
        assert_unbound(&context);
    }

    /// Verifies that for both BGRA formats the four ring copies after GPU rotation do not alias,
    /// keep the format and do not overwrite earlier frames.
    #[test]
    fn warp_gpu_rotation_ring_keeps_four_distinct_exact_frames() {
        let (device, context) = warp();
        for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB] {
            let mut converter =
                DxgiRotationConverter::new(device.clone(), context.clone()).expect("converter");
            let mut cache = GpuCopyTextureCache::new();
            let mut textures = Vec::new();
            let mut expected_frames = Vec::new();
            for frame in 0..4u8 {
                let mut source_bytes = patterned_source(3, 2, 12);
                for pixel in source_bytes.as_chunks_mut::<4>().0 {
                    pixel[0] = pixel[0].wrapping_add(frame);
                }
                let source = create_bgra(&device, &source_bytes, 3, 2, format, 12);
                let mut source_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { source.GetDesc(&mut source_desc) };
                let (rotated, desc) = converter
                    .rotate(&source, &source_desc, DisplayRotation::Rotate90)
                    .expect("GPU ring rotation");
                assert_eq!(desc.Format, format);
                let slot = cache.ensure(&device, &desc).expect("GPU ring slot");
                unsafe {
                    let src: ID3D11Resource = rotated.cast().expect("rotated resource");
                    let dst: ID3D11Resource = slot.cast().expect("ring resource");
                    context.CopyResource(&dst, &src);
                }
                let mut expected = vec![0; 24];
                rotate_bgra_cpu(
                    &source_bytes,
                    12,
                    3,
                    2,
                    DisplayRotation::Rotate90,
                    &mut expected,
                    8,
                )
                .expect("CPU ring reference");
                textures.push(slot);
                expected_frames.push(expected);
            }
            assert_eq!(cache.allocated_slot_count(), 4);
            assert_ring(&device, &context, &textures, &expected_frames);
        }
    }

    /// Verifies the CPU fallback also keeps UNORM/UNORM_SRGB and four-slot isolation, and that
    /// illegal input does not advance the ring cursor.
    #[test]
    fn warp_cpu_fallback_upload_ring_keeps_four_distinct_exact_frames() {
        let (device, context) = warp();
        for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB] {
            let mut cache = GpuCopyTextureCache::new();
            let mut textures = Vec::new();
            let mut expected_frames = Vec::new();
            for frame in 0..4u8 {
                let mut source_bytes = patterned_source(3, 2, 12);
                for pixel in source_bytes.as_chunks_mut::<4>().0 {
                    pixel[0] = pixel[0].wrapping_add(frame);
                }
                let mut expected = vec![0; 24];
                rotate_bgra_cpu(
                    &source_bytes,
                    12,
                    3,
                    2,
                    DisplayRotation::Rotate90,
                    &mut expected,
                    8,
                )
                .expect("CPU fallback rotation");
                let desc = texture_desc(2, 3, format);
                let slot = cache
                    .upload_bgra(&device, &context, &desc, &expected, 8)
                    .expect("CPU fallback ring upload");
                let mut actual_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { slot.GetDesc(&mut actual_desc) };
                assert_eq!(actual_desc.Format, format);
                textures.push(slot);
                expected_frames.push(expected);
            }
            assert_eq!(cache.allocated_slot_count(), 4);
            assert_ring(&device, &context, &textures, &expected_frames);
        }

        let mut cache = GpuCopyTextureCache::new();
        let invalid_format = texture_desc(2, 3, DXGI_FORMAT_R16G16B16A16_FLOAT);
        assert!(
            cache
                .upload_bgra(&device, &context, &invalid_format, &[0; 24], 8)
                .is_err()
        );
        let valid_format = texture_desc(2, 3, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert!(
            cache
                .upload_bgra(&device, &context, &valid_format, &[0; 4], 8)
                .is_err()
        );
        assert_eq!(cache.allocated_slot_count(), 0);
    }
}
