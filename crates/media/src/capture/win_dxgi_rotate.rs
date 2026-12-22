//! Windows D3D11 DXGI desktop rotation converter.
//!
//! SRGB sources are first bit-copied into an owned texture of the same typeless group, rotated with
//! UNORM SRV/RTV into a TYPELESS target, then bit-copied back into a texture of the source format,
//! keeping both the bytes and `desc.Format` from drifting.
//! The per-frame SRV exists only during Draw, and SRV/CB/RTV are unbound with the other pipeline
//! state restored before returning; the converter only holds owned textures and never holds the DWM
//! surface across `ReleaseFrame`.
//!
//! @author kongweiguang

use std::{mem::size_of_val, sync::OnceLock};

use nndesk_application::AppError;
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D},
        Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
            D3D11_BUFFER_DESC, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0,
            D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SHADER_RESOURCE_VIEW_DESC,
            D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_RTV,
            D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
            ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
            ID3D11RenderTargetView, ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D,
            ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_SAMPLE_DESC,
        },
    },
    core::Interface,
};

use crate::{
    capture::{
        rotation::{DisplayRotation, rotated_dimensions},
        win_dxgi_gpu::D3d11DrawState,
    },
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};

/// Fullscreen triangle with zero vertex buffers, so rotation adds no extra vertex input state.
const HLSL_ROTATION_VS: &str = r#"
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
"#;

/// Nearest-neighbour reverse mapping equivalent per pixel to `map_dst_pixel_to_src`; `Load`
/// prevents the sampler from introducing interpolation or color conversion.
const HLSL_ROTATION_PS: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { uint mode; uint src_w; uint src_h; uint pad; };
float4 main(float4 pos : SV_Position) : SV_Target {
    uint2 dst = uint2(pos.xy);
    uint2 p;
    if (mode == 1) {
        p = uint2(dst.y, src_h - 1 - dst.x);
    } else if (mode == 2) {
        p = uint2(src_w - 1 - dst.x, src_h - 1 - dst.y);
    } else if (mode == 3) {
        p = uint2(src_w - 1 - dst.y, dst.x);
    } else {
        p = dst;
    }
    return src.Load(int3(p, 0));
}
"#;

static COMPILED_ROTATION_SHADERS: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

/// Returns the cached rotation VS/PS DXBC, for external WARP tests to verify the real compiled
/// output directly.
pub fn dxgi_rotation_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    let cached = COMPILED_ROTATION_SHADERS.get_or_init(|| {
        let vs = compile_hlsl(HLSL_ROTATION_VS, c"main", c"vs_4_0")?;
        let ps = compile_hlsl(HLSL_ROTATION_PS, c"main", c"ps_4_0")?;
        Ok((vs, ps))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(error) => Err(AppError::Media(error.clone())),
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RotationParams {
    mode: u32,
    src_width: u32,
    src_height: u32,
    pad: u32,
}

struct OutputTarget {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

/// Reusable D3D11 rotation pipeline; its internal target texture must never be handed directly to
/// the async encoder or still frame cache.
pub struct DxgiRotationConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    params_buffer: ID3D11Buffer,
    target: Option<OutputTarget>,
    srgb_byte_copy: Option<ID3D11Texture2D>,
    srgb_copy_width: u32,
    srgb_copy_height: u32,
    srgb_output: Option<ID3D11Texture2D>,
    srgb_output_width: u32,
    srgb_output_height: u32,
}

impl DxgiRotationConverter {
    /// Creates the rotation shaders and a 16-byte constant buffer on the capture device;
    /// compilation failure lets the caller switch transparently to the CPU path.
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, AppError> {
        let (vs_bytes, ps_bytes) = dxgi_rotation_shader_bytecode()?;
        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: the DXBC comes from the trusted System32 compiler, and the caller guarantees the
        // device handle is valid.
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| {
                    AppError::Media(format!("CreateVertexShader(rotation) failed: {err}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| {
                    AppError::Media(format!("CreatePixelShader(rotation) failed: {err}"))
                })?;
        }
        let vertex_shader = vertex_shader.ok_or_else(|| {
            AppError::Media("CreateVertexShader(rotation) returned a null handle".to_owned())
        })?;
        let pixel_shader = pixel_shader.ok_or_else(|| {
            AppError::Media("CreatePixelShader(rotation) returned a null handle".to_owned())
        })?;

        let init_params = RotationParams::default();
        let buffer_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&init_params) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&init_params as *const RotationParams).cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut params_buffer = None;
        // SAFETY: the initial data is at least 16 bytes and stays valid during the CreateBuffer
        // call.
        unsafe {
            device
                .CreateBuffer(&buffer_desc, Some(&init_data), Some(&mut params_buffer))
                .map_err(|err| {
                    AppError::Media(format!("CreateBuffer(rotation params) failed: {err}"))
                })?;
        }
        let params_buffer = params_buffer.ok_or_else(|| {
            AppError::Media("CreateBuffer(rotation params) returned a null handle".to_owned())
        })?;

        Ok(Self {
            device,
            context,
            vertex_shader,
            pixel_shader,
            params_buffer,
            target: None,
            srgb_byte_copy: None,
            srgb_copy_width: 0,
            srgb_copy_height: 0,
            srgb_output: None,
            srgb_output_width: 0,
            srgb_output_height: 0,
        })
    }

    /// Rotates a BGRA8 source texture into an owned target texture of the same format, returning a
    /// description usable for the later ring cache copy.
    ///
    /// Identity borrows the source texture directly without touching the context; non-Identity
    /// unbinds resource slots and restores the rest of the draw state.
    pub fn rotate(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
        rotation: DisplayRotation,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), AppError> {
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "DXGI rotation only supports BGRA8, actual format {:?}",
                desc.Format
            )));
        }
        if rotation == DisplayRotation::Identity {
            return Ok((source.clone(), *desc));
        }
        if desc.Width == 0 || desc.Height == 0 || desc.MipLevels != 1 || desc.ArraySize != 1 {
            return Err(AppError::Media(
                "DXGI rotation only supports non-zero single-layer single-mip desktop textures"
                    .to_owned(),
            ));
        }

        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
            self.srgb_output = None;
        }
        let (width, height) = self.ensure_target(desc, rotation)?;
        let srgb_output = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
            Some(self.ensure_srgb_output(width, height)?)
        } else {
            None
        };
        let srv = self.create_source_srv(source, desc)?;
        let (mut target_tex, target_rtv) = match &self.target {
            Some(target) => (target.texture.clone(), target.rtv.clone()),
            None => {
                return Err(AppError::Media(
                    "The DXGI rotation target texture is missing".to_owned(),
                ));
            }
        };
        let params = RotationParams {
            mode: rotation_mode(rotation),
            src_width: desc.Width,
            src_height: desc.Height,
            pad: 0,
        };
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: a failed constant update happens before state capture; after Draw the resource
        // slots are cleared first, then the rest restored, never calling ClearState.
        unsafe {
            let params_res: ID3D11Resource = self.params_buffer.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the rotation constant buffer to Resource failed: {err}"
                ))
            })?;
            self.context.UpdateSubresource(
                &params_res,
                0,
                None,
                (&params as *const RotationParams).cast(),
                0,
                0,
            );
            let mut draw_state = D3d11DrawState::capture(&self.device, &self.context);
            let rtvs = [Some(target_rtv)];
            let srvs = [Some(srv)];
            let cbs = [Some(self.params_buffer.clone())];
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            let null_cbs: [Option<ID3D11Buffer>; 1] = [None];

            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetDepthStencilState(None, 0);
            self.context.RSSetState(None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context.PSSetConstantBuffers(0, Some(&cbs));
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            self.context.PSSetConstantBuffers(0, Some(&null_cbs));
            self.context.OMSetRenderTargets(Some(&null_rtvs), None);
            draw_state.restore(&self.context);

            // A TYPELESS render target cannot pose directly as an SRGB resource; a same-group bit
            // copy into a typed output keeps both the bytes and the format.
            if let Some(output) = srgb_output {
                let dst: ID3D11Resource = output.cast().map_err(|err| {
                    AppError::Media(format!(
                        "Converting the SRGB output texture to Resource failed: {err}"
                    ))
                })?;
                let src: ID3D11Resource = target_tex.cast().map_err(|err| {
                    AppError::Media(format!(
                        "Converting the rotation target texture to Resource failed: {err}"
                    ))
                })?;
                self.context.CopyResource(&dst, &src);
                target_tex = output;
            }
        }

        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the returned texture is an owned single-layer texture the converter has just
        // finished drawing, with a format strictly identical to the input.
        unsafe { target_tex.GetDesc(&mut out_desc) };
        Ok((target_tex, out_desc))
    }

    /// Rebuilds the render target by target size and source format; SRGB uses a TYPELESS texture
    /// with a UNORM RTV, avoiding a gamma round trip.
    fn ensure_target(
        &mut self,
        src_desc: &D3D11_TEXTURE2D_DESC,
        rotation: DisplayRotation,
    ) -> Result<(u32, u32), AppError> {
        let (width, height) = rotated_dimensions(src_desc.Width, src_desc.Height, rotation);
        let format = if src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
            DXGI_FORMAT_B8G8R8A8_TYPELESS
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        if let Some(target) = &self.target
            && target.width == width
            && target.height == height
            && target.format == format
        {
            return Ok((width, height));
        }
        let desc = D3D11_TEXTURE2D_DESC {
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
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let texture = self.create_texture(&desc, "rotation target")?;
        let rtv_desc =
            (format == DXGI_FORMAT_B8G8R8A8_TYPELESS).then_some(D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            });
        let mut rtv = None;
        // SAFETY: the TYPELESS target explicitly uses a UNORM RTV; an ordinary UNORM target uses
        // the default same-format view.
        unsafe {
            let resource: ID3D11Resource = texture.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the rotation target to Resource failed: {err}"
                ))
            })?;
            self.device
                .CreateRenderTargetView(
                    &resource,
                    rtv_desc.as_ref().map(|view| view as *const _),
                    Some(&mut rtv),
                )
                .map_err(|err| {
                    AppError::Media(format!("CreateRenderTargetView(rotation) failed: {err}"))
                })?;
        }
        let rtv = rtv.ok_or_else(|| {
            AppError::Media("CreateRenderTargetView(rotation) returned a null handle".to_owned())
        })?;
        self.target = Some(OutputTarget {
            texture,
            rtv,
            width,
            height,
            format,
        });
        Ok((width, height))
    }

    /// Creates a caller-owned texture without changing converter state; on failure the old cache
    /// stays retryable and no half-initialized object is returned.
    fn create_texture(
        &self,
        desc: &D3D11_TEXTURE2D_DESC,
        label: &str,
    ) -> Result<ID3D11Texture2D, AppError> {
        let mut texture = None;
        // SAFETY: each cache builds the description as a legal single-layer texture, and the
        // returned object is handed to RAII immediately.
        unsafe {
            self.device
                .CreateTexture2D(desc, None, Some(&mut texture))
                .map_err(|err| {
                    AppError::Media(format!("CreateTexture2D({label}) failed: {err}"))
                })?;
        }
        texture.ok_or_else(|| {
            AppError::Media(format!("CreateTexture2D({label}) returned a null handle"))
        })
    }

    /// Ensures the final SRGB output is a typed texture of the source format; it only stores owned
    /// pixels and does not hold the DWM source surface.
    fn ensure_srgb_output(&mut self, width: u32, height: u32) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.srgb_output
            && self.srgb_output_width == width
            && self.srgb_output_height == height
        {
            return Ok(existing.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let texture = self.create_texture(&desc, "SRGB output")?;
        self.srgb_output = Some(texture.clone());
        self.srgb_output_width = width;
        self.srgb_output_height = height;
        Ok(texture)
    }

    /// Creates the current frame's temporary UNORM SRV; SRGB sources are first bit-copied into a
    /// converter-owned TYPELESS texture before creating the view.
    fn create_source_srv(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11ShaderResourceView, AppError> {
        let mut view_desc = None;
        let byte_source = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
            let copy = self.ensure_srgb_byte_copy(desc)?;
            // SAFETY: the source and the owned TYPELESS target both belong to the BGRA8 typeless
            // group with the same size and sample description, so CopyResource only moves bytes.
            unsafe {
                let src_res: ID3D11Resource = source.cast().map_err(|err| {
                    AppError::Media(format!(
                        "Converting the SRGB source texture to Resource failed: {err}"
                    ))
                })?;
                let dst_res: ID3D11Resource = copy.cast().map_err(|err| {
                    AppError::Media(format!(
                        "Converting the SRGB intermediate texture to Resource failed: {err}"
                    ))
                })?;
                self.context.CopyResource(&dst_res, &src_res);
            }
            view_desc = Some(D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            });
            copy
        } else {
            self.srgb_byte_copy = None;
            source.clone()
        };

        let resource: ID3D11Resource = byte_source.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting the rotation source texture to Resource failed: {err}"
            ))
        })?;
        let mut srv = None;
        // SAFETY: the view description is only used during the call; the temporary SRV is unbound
        // and released by the caller after Draw.
        unsafe {
            self.device
                .CreateShaderResourceView(
                    &resource,
                    view_desc.as_ref().map(|view| view as *const _),
                    Some(&mut srv),
                )
                .map_err(|err| {
                    AppError::Media(format!("CreateShaderResourceView(rotation) failed: {err}"))
                })?;
        }
        srv.ok_or_else(|| {
            AppError::Media("CreateShaderResourceView(rotation) returned a null handle".to_owned())
        })
    }

    /// Ensures the SRGB byte staging texture matches the source size; it is not a DWM surface and
    /// can safely be reused across frames.
    fn ensure_srgb_byte_copy(
        &mut self,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.srgb_byte_copy
            && self.srgb_copy_width == src_desc.Width
            && self.srgb_copy_height == src_desc.Height
        {
            return Ok(existing.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: src_desc.Width,
            Height: src_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_TYPELESS,
            SampleDesc: src_desc.SampleDesc,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let texture = self.create_texture(&desc, "SRGB byte relay")?;
        self.srgb_byte_copy = Some(texture.clone());
        self.srgb_copy_width = src_desc.Width;
        self.srgb_copy_height = src_desc.Height;
        Ok(texture)
    }
}

/// Maps the domain enum to HLSL branch values, keeping the CPU and GPU coordinate contracts easy to
/// cross-check by eye.
const fn rotation_mode(rotation: DisplayRotation) -> u32 {
    match rotation {
        DisplayRotation::Identity => 0,
        DisplayRotation::Rotate90 => 1,
        DisplayRotation::Rotate180 => 2,
        DisplayRotation::Rotate270 => 3,
    }
}
