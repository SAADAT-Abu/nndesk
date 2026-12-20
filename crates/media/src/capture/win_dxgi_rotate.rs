//! Windows D3D11 DXGI 桌面旋转转换器。
//!
//! SRGB 源先位拷贝到同 typeless 组的自有纹理，以 UNORM SRV/RTV 旋转到 TYPELESS 目标，再位拷贝回同源格式纹理，同时保证字节和 `desc.Format` 不漂移。
//! 每帧 SRV 仅在 Draw 期间存在，返回前解绑 SRV/CB/RTV 并恢复其他管线状态；转换器只持有自有纹理，绝不跨 `ReleaseFrame` 持有 DWM 表面。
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

/// 零顶点缓冲全屏三角形，避免旋转引入额外顶点输入状态。
const HLSL_ROTATION_VS: &str = r#"
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
"#;

/// 与 `map_dst_pixel_to_src` 逐像素等价的最近邻反向映射；`Load` 禁止采样器引入插值或色彩转换。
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

/// 返回缓存的旋转 VS/PS DXBC，供外置 WARP 测试直接验证真实编译产物。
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

/// 可复用的 D3D11 旋转管线；内部目标纹理不得直接交给异步编码器或静帧缓存。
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
    /// 在采集设备上创建旋转着色器和 16 字节常量缓冲；编译失败由调用方透明切入 CPU 路径。
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, AppError> {
        let (vs_bytes, ps_bytes) = dxgi_rotation_shader_bytecode()?;
        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: DXBC 来自受信任的 System32 编译器，设备句柄由调用方保证有效。
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| AppError::Media(format!("CreateVertexShader(旋转) 失败：{err}")))?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| AppError::Media(format!("CreatePixelShader(旋转) 失败：{err}")))?;
        }
        let vertex_shader = vertex_shader
            .ok_or_else(|| AppError::Media("CreateVertexShader(旋转) 返回空句柄".to_owned()))?;
        let pixel_shader = pixel_shader
            .ok_or_else(|| AppError::Media("CreatePixelShader(旋转) 返回空句柄".to_owned()))?;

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
        // SAFETY: 初始数据至少 16 字节且在 CreateBuffer 调用期间保持有效。
        unsafe {
            device
                .CreateBuffer(&buffer_desc, Some(&init_data), Some(&mut params_buffer))
                .map_err(|err| AppError::Media(format!("CreateBuffer(旋转参数) 失败：{err}")))?;
        }
        let params_buffer = params_buffer
            .ok_or_else(|| AppError::Media("CreateBuffer(旋转参数) 返回空句柄".to_owned()))?;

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

    /// 将 BGRA8 源纹理旋转为自有的同格式目标纹理，并返回可供后续环形缓存拷贝的描述。
    ///
    /// Identity 直接借用源纹理且不触碰上下文；非 Identity 会解绑资源槽并恢复其余绘制状态。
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
                "DXGI 旋转仅支持 BGRA8，实际格式 {:?}",
                desc.Format
            )));
        }
        if rotation == DisplayRotation::Identity {
            return Ok((source.clone(), *desc));
        }
        if desc.Width == 0 || desc.Height == 0 || desc.MipLevels != 1 || desc.ArraySize != 1 {
            return Err(AppError::Media(
                "DXGI 旋转仅支持非零单层单 Mip 桌面纹理".to_owned(),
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
            None => return Err(AppError::Media("DXGI 旋转目标纹理缺失".to_owned())),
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

        // SAFETY: 常量更新失败发生在状态捕获前；Draw 后先清空资源槽，再恢复其他状态，全程不调用 ClearState。
        unsafe {
            let params_res: ID3D11Resource = self
                .params_buffer
                .cast()
                .map_err(|err| AppError::Media(format!("旋转常量缓冲转换 Resource 失败：{err}")))?;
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

            // TYPELESS 渲染目标不能直接冒充 SRGB 资源；同组位拷贝到类型化输出可同时保住字节与格式。
            if let Some(output) = srgb_output {
                let dst: ID3D11Resource = output.cast().map_err(|err| {
                    AppError::Media(format!("SRGB 输出纹理转换 Resource 失败：{err}"))
                })?;
                let src: ID3D11Resource = target_tex.cast().map_err(|err| {
                    AppError::Media(format!("旋转目标纹理转换 Resource 失败：{err}"))
                })?;
                self.context.CopyResource(&dst, &src);
                target_tex = output;
            }
        }

        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: 返回纹理为转换器刚绘制完成的自有单层纹理，格式与输入严格一致。
        unsafe { target_tex.GetDesc(&mut out_desc) };
        Ok((target_tex, out_desc))
    }

    /// 按目标尺寸和源格式重建渲染目标；SRGB 使用 TYPELESS 纹理配 UNORM RTV，避免伽马往返。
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
        let texture = self.create_texture(&desc, "旋转目标")?;
        let rtv_desc =
            (format == DXGI_FORMAT_B8G8R8A8_TYPELESS).then_some(D3D11_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            });
        let mut rtv = None;
        // SAFETY: TYPELESS 目标显式使用 UNORM RTV；普通 UNORM 目标使用默认同格式视图。
        unsafe {
            let resource: ID3D11Resource = texture
                .cast()
                .map_err(|err| AppError::Media(format!("旋转目标转换 Resource 失败：{err}")))?;
            self.device
                .CreateRenderTargetView(
                    &resource,
                    rtv_desc.as_ref().map(|view| view as *const _),
                    Some(&mut rtv),
                )
                .map_err(|err| {
                    AppError::Media(format!("CreateRenderTargetView(旋转) 失败：{err}"))
                })?;
        }
        let rtv = rtv
            .ok_or_else(|| AppError::Media("CreateRenderTargetView(旋转) 返回空句柄".to_owned()))?;
        self.target = Some(OutputTarget {
            texture,
            rtv,
            width,
            height,
            format,
        });
        Ok((width, height))
    }

    /// 创建调用方自有纹理但不改转换器状态，失败时旧缓存保持可重试且不会返回半初始化对象。
    fn create_texture(
        &self,
        desc: &D3D11_TEXTURE2D_DESC,
        label: &str,
    ) -> Result<ID3D11Texture2D, AppError> {
        let mut texture = None;
        // SAFETY: 描述由各缓存构造为合法单层纹理，返回对象立即移交 RAII。
        unsafe {
            self.device
                .CreateTexture2D(desc, None, Some(&mut texture))
                .map_err(|err| AppError::Media(format!("CreateTexture2D({label}) 失败：{err}")))?;
        }
        texture.ok_or_else(|| AppError::Media(format!("CreateTexture2D({label}) 返回空句柄")))
    }

    /// 确保 SRGB 最终输出为类型化同源格式纹理；它只保存自有像素，不持有 DWM 源表面。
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
        let texture = self.create_texture(&desc, "SRGB 输出")?;
        self.srgb_output = Some(texture.clone());
        self.srgb_output_width = width;
        self.srgb_output_height = height;
        Ok(texture)
    }

    /// 创建当帧临时 UNORM SRV；SRGB 源先位拷贝到转换器自有的 TYPELESS 纹理再建立视图。
    fn create_source_srv(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11ShaderResourceView, AppError> {
        let mut view_desc = None;
        let byte_source = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
            let copy = self.ensure_srgb_byte_copy(desc)?;
            // SAFETY: 源与自有 TYPELESS目标同属 BGRA8 typeless 组、尺寸和采样描述一致，CopyResource 只搬运字节。
            unsafe {
                let src_res: ID3D11Resource = source.cast().map_err(|err| {
                    AppError::Media(format!("SRGB 源纹理转换 Resource 失败：{err}"))
                })?;
                let dst_res: ID3D11Resource = copy.cast().map_err(|err| {
                    AppError::Media(format!("SRGB 中间纹理转换 Resource 失败：{err}"))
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

        let resource: ID3D11Resource = byte_source
            .cast()
            .map_err(|err| AppError::Media(format!("旋转源纹理转换 Resource 失败：{err}")))?;
        let mut srv = None;
        // SAFETY: 视图描述仅在调用期间使用；临时 SRV 由调用方在 Draw 后解绑并释放。
        unsafe {
            self.device
                .CreateShaderResourceView(
                    &resource,
                    view_desc.as_ref().map(|view| view as *const _),
                    Some(&mut srv),
                )
                .map_err(|err| {
                    AppError::Media(format!("CreateShaderResourceView(旋转) 失败：{err}"))
                })?;
        }
        srv.ok_or_else(|| AppError::Media("CreateShaderResourceView(旋转) 返回空句柄".to_owned()))
    }

    /// 确保 SRGB 字节中转纹理与源尺寸一致；它不是 DWM 表面，可以安全跨帧复用。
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
        let texture = self.create_texture(&desc, "SRGB 字节中转")?;
        self.srgb_byte_copy = Some(texture.clone());
        self.srgb_copy_width = src_desc.Width;
        self.srgb_copy_height = src_desc.Height;
        Ok(texture)
    }
}

/// 将领域枚举映射为 HLSL 分支值，保持 CPU/GPU 两套坐标契约可肉眼交叉核对。
const fn rotation_mode(rotation: DisplayRotation) -> u32 {
    match rotation {
        DisplayRotation::Identity => 0,
        DisplayRotation::Rotate90 => 1,
        DisplayRotation::Rotate180 => 2,
        DisplayRotation::Rotate270 => 3,
    }
}
