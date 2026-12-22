//! D3D11 HLSL shader-based `DXGI_FORMAT_AYUV` (HEVC 4:4:4 RExt hardware decode output) -> `BGRA8`
//! color conversion and reusable readback.
//!
//! Design: some GPU drivers' `ID3D11VideoProcessor` does not accept `DXGI_FORMAT_AYUV` as input, or
//! quietly downsamples to
//! 4:2:0 first and upsamples again, blurring 1px colored text edges, and `D3D11_BIND_DECODER`
//! decode texture arrays cannot attach `SHADER_RESOURCE` directly.
//! This module copies the target slice into a single `AYUV` SRV texture in VRAM through a cropping
//! `CopySubresourceRegion`, then renders with a `Texture2D.Load`
//! exact BT.709 inverse matrix shader into `BGRA8`, reading back through a reused staging buffer
//! into the caller's frame pool `Vec<u8>`.
//!
//! @author kongweiguang

use std::sync::OnceLock;

use nndesk_application::AppError;
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D},
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
            D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SHADER_RESOURCE_VIEW_DESC,
            D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11Device,
            ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UINT,
            DXGI_SAMPLE_DESC,
        },
    },
    core::Interface,
};

use crate::{
    codec::win_d3d11_vp::texture_belongs_to_device,
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};

const HLSL_FULLSCREEN_VS: &str = r#"
float4 main_vs(uint id : SV_VertexID) : SV_Position {
    float x = float((id << 1) & 2) * 2.0 - 1.0;
    float y = 1.0 - float(id & 2) * 2.0;
    return float4(x, y, 0.0, 1.0);
}
"#;

/// 1:1 pixel-exact BT.709 limited range (Y: 16..235, Cb/Cr: 16..240) AYUV (`[V, U, Y, A]`) -> BGRA8
/// inverse matrix shader.
const HLSL_AYUV_TO_BGRA_BT709_PS: &str = r#"
Texture2D<uint4> src_ayuv : register(t0);

float4 main_ps(float4 pos : SV_Position) : SV_Target {
    uint4 ayuv = src_ayuv.Load(int3(pos.xy, 0));
    float y = (float(ayuv.z) - 16.0) * (1.0 / 219.0);
    float u = (float(ayuv.y) - 128.0) * (1.0 / 224.0);
    float v = (float(ayuv.x) - 128.0) * (1.0 / 224.0);
    float r = saturate(y + 1.57480000 * v);
    float g = saturate(y - 0.18732427 * u - 0.46812427 * v);
    float b = saturate(y + 1.85560000 * u);
    return float4(r, g, b, 1.0);
}
"#;

/// Process-wide cache of the fullscreen vertex shader and `AYUV -> BGRA8` pixel shader DXBC
/// bytecode pair.
static COMPILED_AYUV_TO_BGRA: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

struct AyuvReadbackSurfaces {
    width: u32,
    height: u32,
    ayuv_srv_tex: ID3D11Texture2D,
    ayuv_srv: ID3D11ShaderResourceView,
    bgra_rtv_tex: ID3D11Texture2D,
    bgra_rtv: ID3D11RenderTargetView,
    bgra_staging_tex: ID3D11Texture2D,
}

/// D3D11 HLSL `AYUV -> BGRA8` GPU conversion and staging readback reusable buffer pool.
pub struct D3d11AyuvToBgraConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    surfaces: Option<AyuvReadbackSurfaces>,
}

// SAFETY: only called serially by the owning decode thread, and the associated `ID3D11Device` has
// `ID3D11Multithread` protection on.
unsafe impl Send for D3d11AyuvToBgraConverter {}

impl D3d11AyuvToBgraConverter {
    /// Compiles/loads the cached `AYUV -> BGRA8` shader objects on the given D3D11 device
    /// (intermediate textures are allocated lazily at the actual frame size and reused).
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, AppError> {
        let (vs_bytes, ps_bytes) = compiled_shader_bytecode()?;
        let (mut vs, mut ps) = (None, None);
        // SAFETY: `vs_bytes` and `ps_bytes` are both valid DXBC bytecode produced by `D3DCompile`.
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .map_err(|e| {
                    AppError::Media(format!("CreateVertexShader(AYUV->BGRA) failed: {e}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .map_err(|e| {
                    AppError::Media(format!("CreatePixelShader(AYUV->BGRA) failed: {e}"))
                })?;
        }
        Ok(Self {
            device,
            context,
            vertex_shader: vs
                .ok_or_else(|| AppError::Media("VS returned a null handle".to_owned()))?,
            pixel_shader: ps
                .ok_or_else(|| AppError::Media("PS returned a null handle".to_owned()))?,
            surfaces: None,
        })
    }

    /// Renders the top-left `width x height` region of a `DXGI_FORMAT_AYUV` texture (or the given
    /// `array_slice` of a decode texture array) into a BGRA8 GPU texture.
    pub fn render_ayuv_slice_to_bgra_texture(
        &mut self,
        src_ayuv: &ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, AppError> {
        if width == 0 || height == 0 {
            return Err(AppError::Media(
                "The AYUV->BGRA target size cannot be 0".to_owned(),
            ));
        }
        if !texture_belongs_to_device(src_ayuv, &self.device) {
            return Err(AppError::Media(
                "The input AYUV texture does not belong to the current D3D11 device".to_owned(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_ayuv` is a valid COM texture handle.
        unsafe { src_ayuv.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_AYUV {
            return Err(AppError::Media(format!(
                "The input texture format {:?} is not DXGI_FORMAT_AYUV",
                desc.Format
            )));
        }
        if array_slice >= desc.ArraySize || width > desc.Width || height > desc.Height {
            return Err(AppError::Media(format!(
                "AYUV slice crop out of bounds: slice={array_slice}/{} box={width}x{height}/{}x{}",
                desc.ArraySize, desc.Width, desc.Height
            )));
        }
        self.ensure_surfaces(width, height)?;
        let s = self.surfaces.as_ref().expect("surfaces ensured");
        let subresource = array_slice.saturating_mul(desc.MipLevels.max(1));
        let crop_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: same-device VRAM crop copy of the decode array slice, then a fullscreen triangle
        // draw, unbinding SRV/RTV immediately to avoid resource conflicts.
        unsafe {
            let src_res: ID3D11Resource = src_ayuv.cast().map_err(|e| {
                AppError::Media(format!(
                    "Converting the AYUV source to Resource failed: {e}"
                ))
            })?;
            let dst_srv_res: ID3D11Resource = s.ayuv_srv_tex.cast().map_err(|e| {
                AppError::Media(format!(
                    "Converting the AYUV SRV texture to Resource failed: {e}"
                ))
            })?;
            self.context.CopySubresourceRegion(
                &dst_srv_res,
                0,
                0,
                0,
                0,
                &src_res,
                subresource,
                Some(&crop_box),
            );

            let rtvs = [Some(s.bgra_rtv.clone())];
            let srvs = [Some(s.ayuv_srv.clone())];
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
        }
        Ok(s.bgra_rtv_tex.clone())
    }

    /// Converts a `DXGI_FORMAT_AYUV` decode surface and reads it back through the reused staging
    /// buffer into `dst_bgra` (keeping the caller's pooled capacity).
    pub fn convert_ayuv_slice_to_bgra_into(
        &mut self,
        src_ayuv: &ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        let bgra_gpu =
            self.render_ayuv_slice_to_bgra_texture(src_ayuv, array_slice, width, height)?;
        let staging = self
            .surfaces
            .as_ref()
            .expect("surfaces ensured")
            .bgra_staging_tex
            .clone();
        let row_bytes = (width as usize) * 4;
        let total_bytes = row_bytes * (height as usize);
        dst_bgra.resize(total_bytes, 0);

        // SAFETY: copies the rendered `BGRA8` texture into the staging buffer on the same device
        // and synchronously `Map`s it, copying into `dst_bgra` row by row with the row pitch.
        unsafe {
            let src_res: ID3D11Resource = bgra_gpu.cast().map_err(|e| {
                AppError::Media(format!("Converting the BGRA RTV to Resource failed: {e}"))
            })?;
            let stg_res: ID3D11Resource = staging.cast().map_err(|e| {
                AppError::Media(format!(
                    "Converting the BGRA staging to Resource failed: {e}"
                ))
            })?;
            self.context.CopyResource(&stg_res, &src_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| AppError::Media(format!("Map(AYUV->BGRA Staging) failed: {e}")))?;
            let base = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            let copy_res = if base.is_null() || pitch < row_bytes {
                Err(AppError::Media(format!(
                    "Invalid staging mapping pitch={pitch} < {row_bytes}"
                )))
            } else {
                for y in 0..height as usize {
                    let src_row = std::slice::from_raw_parts(base.add(y * pitch), row_bytes);
                    dst_bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
                }
                Ok(())
            };
            self.context.Unmap(&stg_res, 0);
            copy_res
        }
    }

    /// Lazily allocates or reuses the intermediate AYUV SRV, BGRA RTV and CPU-readable staging
    /// texture at the target frame resolution.
    fn ensure_surfaces(&mut self, width: u32, height: u32) -> Result<(), AppError> {
        if self
            .surfaces
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height)
        {
            return Ok(());
        }
        let sample = DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        };
        let ayuv_srv_tex = create_tex2d(
            &self.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_AYUV,
                SampleDesc: sample,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )?;
        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UINT,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut ayuv_srv = None;
        // SAFETY: `DXGI_FORMAT_AYUV` supports reading the raw `[V, U, Y, A]` bytes through a
        // compatible `DXGI_FORMAT_R8G8B8A8_UINT` view.
        unsafe {
            let res: ID3D11Resource = ayuv_srv_tex.cast().map_err(|e| {
                AppError::Media(format!("Converting the AYUV SRV to Resource failed: {e}"))
            })?;
            self.device
                .CreateShaderResourceView(&res, Some(&srv_desc), Some(&mut ayuv_srv))
                .map_err(|e| {
                    AppError::Media(format!("CreateShaderResourceView(AYUV) failed: {e}"))
                })?;
        }
        let bgra_rtv_tex = create_tex2d(
            &self.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )?;
        let mut bgra_rtv = None;
        // SAFETY: creates a default 2D RTV for a `DXGI_FORMAT_B8G8R8A8_UNORM` texture.
        unsafe {
            let res: ID3D11Resource = bgra_rtv_tex.cast().map_err(|e| {
                AppError::Media(format!("Converting the BGRA RTV to Resource failed: {e}"))
            })?;
            self.device
                .CreateRenderTargetView(&res, None, Some(&mut bgra_rtv))
                .map_err(|e| {
                    AppError::Media(format!("CreateRenderTargetView(BGRA) failed: {e}"))
                })?;
        }
        let bgra_staging_tex = create_tex2d(
            &self.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
        )?;
        self.surfaces = Some(AyuvReadbackSurfaces {
            width,
            height,
            ayuv_srv_tex,
            ayuv_srv: ayuv_srv
                .ok_or_else(|| AppError::Media("The AYUV SRV is empty".to_owned()))?,
            bgra_rtv_tex,
            bgra_rtv: bgra_rtv
                .ok_or_else(|| AppError::Media("The BGRA RTV is empty".to_owned()))?,
            bgra_staging_tex,
        });
        Ok(())
    }
}

/// Creates a single 2D texture on the D3D11 device from the given descriptor and returns a
/// uniformly wrapped error.
fn create_tex2d(
    device: &ID3D11Device,
    desc: D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, AppError> {
    let mut out = None;
    // SAFETY: creates a 2D texture from a valid `D3D11_TEXTURE2D_DESC`.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut out))
            .map_err(|e| {
                AppError::Media(format!("CreateTexture2D({:?}) failed: {e}", desc.Format))
            })?;
    }
    out.ok_or_else(|| AppError::Media("CreateTexture2D returned a null handle".to_owned()))
}

/// Compiles once in process through the unified safe `win_d3dcompiler` and caches the fullscreen VS
/// and BT.709 `AYUV -> BGRA8` PS bytecode.
fn compiled_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    let cached = COMPILED_AYUV_TO_BGRA.get_or_init(|| {
        Ok((
            compile_hlsl(HLSL_FULLSCREEN_VS, c"main_vs", c"vs_5_0")?,
            compile_hlsl(HLSL_AYUV_TO_BGRA_BT709_PS, c"main_ps", c"ps_5_0")?,
        ))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(AppError::Media(msg.clone())),
    }
}
