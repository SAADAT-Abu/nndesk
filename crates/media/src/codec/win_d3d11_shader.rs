//! D3D11 HLSL shader-based pure VRAM BGRA8 -> AYUV (YUV 4:4:4) color space converter.
//!
//! Fills the hardware gap where `ID3D11VideoProcessor` cannot output YUV 4:4:4: compiles, through
//! the built-in system `d3dcompiler_47.dll`,
//! an unfiltered 1:1 sampling (`Texture2D.Load`) exact BT.709 matrix shader that outputs directly
//! to `DXGI_FORMAT_AYUV`
//! (an `R8G8B8A8_UINT` RTV), enabling real 4:4:4 sharp text zero-copy VRAM encoding with native
//! NVENC.
//!
//! @author kongweiguang

use std::sync::OnceLock;

use nndesk_application::AppError;
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D},
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RENDER_TARGET_VIEW_DESC,
            D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEX2D_SRV,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Device,
            ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_R8G8B8A8_UINT, DXGI_SAMPLE_DESC,
        },
    },
    core::Interface,
};

use crate::{
    codec::win_d3d11_vp::texture_belongs_to_device,
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};

/// Depth of the rotating output texture slots (the same as `D3d11VideoColorConverter`, preventing
/// async read races).
const OUTPUT_AYUV_RING_LEN: usize = 3;

/// Fullscreen triangle vertex shader (generates a clockwise large triangle covering clip space
/// directly from `SV_VertexID`, with zero vertex buffer cost).
const HLSL_FULLSCREEN_VS: &str = r#"
float4 main_vs(uint id : SV_VertexID) : SV_Position {
    float x = float((id << 1) & 2) * 2.0 - 1.0;
    float y = 1.0 - float(id & 2) * 2.0;
    return float4(x, y, 0.0, 1.0);
}
"#;

/// 1:1 pixel-exact BT.709 (limited range 16..235 / 16..240) BGRA8 -> AYUV (`[V, U, Y, 255]`) pixel
/// shader.
/// `Load` is used deliberately instead of bilinear `Sample`, so 1px red/blue thin lines and small
/// text edges never get chroma blur.
const HLSL_BGRA_TO_AYUV_BT709_LIMITED_PS: &str = r#"
Texture2D<float4> src_bgra : register(t0);

uint4 main_ps(float4 pos : SV_Position) : SV_Target {
    float3 rgb = src_bgra.Load(int3(pos.xy, 0)).rgb;
    float y_f = (0.18258588 * rgb.r + 0.61423059 * rgb.g + 0.06200706 * rgb.b) * 255.0 + 16.0;
    float u_f = (-0.10064373 * rgb.r - 0.33857195 * rgb.g + 0.43921569 * rgb.b) * 255.0 + 128.0;
    float v_f = (0.43921569 * rgb.r - 0.39894216 * rgb.g - 0.04027352 * rgb.b) * 255.0 + 128.0;
    uint y = (uint)clamp(floor(y_f + 0.5), 16.0, 235.0);
    uint u = (uint)clamp(floor(u_f + 0.5), 16.0, 240.0);
    uint v = (uint)clamp(floor(v_f + 0.5), 16.0, 240.0);
    return uint4(v, u, y, 255u);
}
"#;

/// Process-wide cache of the compiled VS/PS DXBC bytecode, avoiding repeated `D3DCompile` calls
/// when rebuilding converters.
static COMPILED_SHADERS: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

/// A single pooled AYUV output texture slot and its `R8G8B8A8_UINT` render target view.
struct AyuvOutputSlot {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
}

/// The cached previous input SRV (also holding the source texture strongly, fully preventing the
/// ABA problem of COM pointer reuse).
struct CachedInputSrv {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

/// D3D11 HLSL GPU color converter: performs BGRA8 -> AYUV (4:4:4) conversion in VRAM with zero CPU
/// copies.
pub struct D3d11Yuv444ShaderConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    width: u32,
    height: u32,
    ring: Vec<AyuvOutputSlot>,
    ring_cursor: usize,
    cached_srv: Option<CachedInputSrv>,
    srv_fallback_copy: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
}

// SAFETY: accessed exclusively by a single encode thread, and the owning `ID3D11Device` has
// multithread protection enabled.
unsafe impl Send for D3d11Yuv444ShaderConverter {}

impl D3d11Yuv444ShaderConverter {
    /// Compiles and creates the BGRA8 -> AYUV (BT.709 limited range) GPU shader converter on the
    /// given `ID3D11Device`.
    pub fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self, AppError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(AppError::Media(format!(
                "The D3D11 YUV444 shader requires a positive even resolution, actual {width}x{height}"
            )));
        }
        let (vs_bytes, ps_bytes) = compiled_ayuv_shader_bytecode()?;

        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: `vs_bytes` and `ps_bytes` are both valid DXBC bytecode produced by `D3DCompile`.
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| {
                    AppError::Media(format!("CreateVertexShader(AYUV) failed: {err}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| AppError::Media(format!("CreatePixelShader(AYUV) failed: {err}")))?;
        }
        let vertex_shader = vertex_shader.ok_or_else(|| {
            AppError::Media("CreateVertexShader returned a null handle".to_owned())
        })?;
        let pixel_shader = pixel_shader.ok_or_else(|| {
            AppError::Media("CreatePixelShader returned a null handle".to_owned())
        })?;

        let mut ring = Vec::with_capacity(OUTPUT_AYUV_RING_LEN);
        for _ in 0..OUTPUT_AYUV_RING_LEN {
            let texture = create_ayuv_render_target_texture(&device, width, height)?;
            let rtv = create_ayuv_rtv(&device, &texture)?;
            ring.push(AyuvOutputSlot { texture, rtv });
        }

        Ok(Self {
            device,
            context: context.clone(),
            vertex_shader,
            pixel_shader,
            width,
            height,
            ring,
            ring_cursor: 0,
            cached_srv: None,
            srv_fallback_copy: None,
        })
    }

    /// Checks whether the converter size matches the target resolution.
    pub fn matches(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    /// Converts a same-device BGRA8 texture in VRAM into a `DXGI_FORMAT_AYUV` texture and returns
    /// the GPU texture handle from the rotating ring.
    pub fn convert_bgra_to_ayuv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        let slot_idx = self.ring_cursor;
        self.ring_cursor = (self.ring_cursor + 1) % self.ring.len();
        let target_rtv = self.ring[slot_idx].rtv.clone();
        let target_tex = self.ring[slot_idx].texture.clone();
        self.convert_bgra_into_rtv(src_bgra, &target_rtv)?;
        Ok(target_tex)
    }

    /// Renders a same-device BGRA8 texture directly into an externally pre-registered
    /// `DXGI_FORMAT_AYUV` target RTV (zero extra `CopyResource`).
    pub fn convert_bgra_into_rtv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        target_rtv: &ID3D11RenderTargetView,
    ) -> Result<(), AppError> {
        if !texture_belongs_to_device(src_bgra, &self.device) {
            return Err(AppError::Media(
                "The input texture does not belong to the D3D11 device of the current YUV444 shader".to_owned(),
            ));
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_bgra` is a valid COM texture.
        unsafe { src_bgra.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "The YUV444 shader input format {:?} is not BGRA8",
                desc.Format
            )));
        }
        if desc.Width != self.width || desc.Height != self.height {
            return Err(AppError::Media(format!(
                "The YUV444 shader input size ({}x{}) does not match the config ({}x{})",
                desc.Width, desc.Height, self.width, self.height
            )));
        }

        let srv = self.resolve_input_srv(src_bgra, &desc)?;
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.width as f32,
            Height: self.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: binds the fullscreen triangle pipeline on the owning immediate context and draws
        // 3 vertices, then immediately unbinds SRV/RTV to prevent resource alias conflicts.
        unsafe {
            let rtvs = [Some(target_rtv.clone())];
            let srvs = [Some(srv)];
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];

            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.RSSetState(None);
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetDepthStencilState(None, 0);
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            self.context.OMSetRenderTargets(Some(&null_rtvs), None);
            self.context.Flush();
        }
        Ok(())
    }

    /// Gets an `ID3D11ShaderResourceView` for the input BGRA8 texture; if the source texture lacks
    /// the `SHADER_RESOURCE` bind flag it is mirrored transparently in VRAM.
    fn resolve_input_srv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11ShaderResourceView, AppError> {
        let has_srv_bind = (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) != 0;
        if !has_srv_bind {
            if self.srv_fallback_copy.is_none() {
                let copy_desc = D3D11_TEXTURE2D_DESC {
                    Width: self.width,
                    Height: self.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                // SAFETY: creates an internal same-size VRAM texture with the SRV binding.
                unsafe {
                    self.device
                        .CreateTexture2D(&copy_desc, None, Some(&mut tex))
                        .map_err(|err| {
                            AppError::Media(format!(
                                "Failed to create the SRV helper texture: {err}"
                            ))
                        })?;
                }
                let tex = tex.ok_or_else(|| {
                    AppError::Media("The SRV helper texture returned a null handle".to_owned())
                })?;
                let srv = create_bgra_srv(&self.device, &tex)?;
                self.srv_fallback_copy = Some((tex, srv));
            }
            if let Some((copy_tex, srv)) = &self.srv_fallback_copy {
                // SAFETY: same-device VRAM `CopyResource`.
                unsafe {
                    let dst: ID3D11Resource = copy_tex.cast().map_err(|err| {
                        AppError::Media(format!("Converting copy_tex to Resource failed: {err}"))
                    })?;
                    let src: ID3D11Resource = src_bgra.cast().map_err(|err| {
                        AppError::Media(format!("Converting src_bgra to Resource failed: {err}"))
                    })?;
                    self.context.CopyResource(&dst, &src);
                }
                return Ok(srv.clone());
            }
        }

        let raw_ptr = src_bgra.as_raw() as usize;
        if let Some(cached) = &self.cached_srv
            && cached.source_raw == raw_ptr
        {
            return Ok(cached.srv.clone());
        }
        let srv = create_bgra_srv(&self.device, src_bgra)?;
        self.cached_srv = Some(CachedInputSrv {
            source_raw: raw_ptr,
            _source_texture: src_bgra.clone(),
            srv: srv.clone(),
        });
        Ok(srv)
    }
}

/// Creates a default VRAM `DXGI_FORMAT_AYUV` texture usable for native NVENC registration and
/// shader render output.
pub fn create_ayuv_render_target_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, AppError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_AYUV,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut created = None;
    // SAFETY: standard `DXGI_FORMAT_AYUV` VRAM texture creation.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut created))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the DXGI_FORMAT_AYUV texture: {err}"
                ))
            })?;
    }
    created
        .ok_or_else(|| AppError::Media("CreateTexture2D(AYUV) returned a null handle".to_owned()))
}

/// Creates a `DXGI_FORMAT_R8G8B8A8_UINT` view for a `DXGI_FORMAT_AYUV` texture (for the pixel
/// shader to output `uint4(v,u,y,255)`).
pub fn create_ayuv_rtv(
    device: &ID3D11Device,
    ayuv_texture: &ID3D11Texture2D,
) -> Result<ID3D11RenderTargetView, AppError> {
    let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UINT,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    let mut rtv = None;
    // SAFETY: `DXGI_FORMAT_AYUV` allows creating an RTV with the compatible 32-bit view
    // `DXGI_FORMAT_R8G8B8A8_UINT`.
    unsafe {
        let res: ID3D11Resource = ayuv_texture.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting the AYUV texture to Resource failed: {err}"
            ))
        })?;
        device
            .CreateRenderTargetView(&res, Some(&rtv_desc), Some(&mut rtv))
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the AYUV R8G8B8A8_UINT RTV: {err}"
                ))
            })?;
    }
    rtv.ok_or_else(|| {
        AppError::Media("CreateRenderTargetView(AYUV) returned a null handle".to_owned())
    })
}

/// Creates a 2D `ID3D11ShaderResourceView` for a BGRA8 texture.
fn create_bgra_srv(
    device: &ID3D11Device,
    bgra_texture: &ID3D11Texture2D,
) -> Result<ID3D11ShaderResourceView, AppError> {
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    // SAFETY: creates a non-sRGB linear value SRV for a valid BGRA8 texture (keeping the raw 0..255
    // sRGB byte values for the BT.709 matrix conversion).
    unsafe {
        let res: ID3D11Resource = bgra_texture.cast().map_err(|err| {
            AppError::Media(format!(
                "Converting the BGRA texture to Resource failed: {err}"
            ))
        })?;
        device
            .CreateShaderResourceView(&res, Some(&srv_desc), Some(&mut srv))
            .map_err(|err| AppError::Media(format!("CreateShaderResourceView failed: {err}")))?;
    }
    srv.ok_or_else(|| AppError::Media("CreateShaderResourceView returned a null handle".to_owned()))
}

/// Gets (and caches) the compiled fullscreen VS and BT.709 BGRA->AYUV PS DXBC bytecode.
fn compiled_ayuv_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    let cached = COMPILED_SHADERS.get_or_init(|| {
        let vs = compile_hlsl(HLSL_FULLSCREEN_VS, c"main_vs", c"vs_5_0")?;
        let ps = compile_hlsl(HLSL_BGRA_TO_AYUV_BT709_LIMITED_PS, c"main_ps", c"ps_5_0")?;
        Ok((vs, ps))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(AppError::Media(msg.clone())),
    }
}
