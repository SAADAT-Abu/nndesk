//! Windows DXGI HDR / WCG (`R16G16B16A16_FLOAT` scRGB) -> SDR (`B8G8R8A8_UNORM` sRGB) GPU
//! normalizing converter.
//!
//! Design, lifetime contract and implementation trade-offs:
//! 1. with Windows HDR on, DWM composites the desktop in linear scRGB (`R16G16B16A16_FLOAT`), and
//!    the SDR white point sits at the user's
//!    "SDR content brightness" (`DISPLAYCONFIG_SDR_WHITE_LEVEL`, e.g. 200 nits = scRGB 2.5) rather
//!    than `1.0`;
//!    the old `DuplicateOutput` / `DuplicateOutput1` that only request BGRA8 get highlight pixels
//!    >1.0 clipped directly by DXGI,
//!    making the picture washed out, overexposed and grey.
//! 2. lightweight fullscreen triangle `vs_4_0` / `ps_4_0` shaders are compiled through the unified
//!    safe `win_d3dcompiler` (loading `d3dcompiler_47.dll` only from System32),
//!    normalizing by the current output's `DISPLAYCONFIG_SDR_WHITE_LEVEL`, clamping to `[0, 1]`
//!    and applying the exact IEC 61966-2-1 sRGB OETF (the `pow` input has a `0.0031308` lower bound
//!    guard against cross-driver NaN at `0.0`);
//!    Win11 22H2+ advanced color SDR (WCG) is told apart precisely through
//!    `IDXGIOutput6::GetDesc1()`, without scaling the white point further.
//! 3. strictly follows the DXGI Desktop Duplication lifetime contract: the desktop surface returned
//!    by `AcquireNextFrame` or its SRV is never held strongly across `ReleaseFrame()`;
//!    a temporary `ID3D11ShaderResourceView` is created per frame on demand, and SRV/CB/RTV are
//!    unbound and released immediately after drawing.
//! 4. `IDXGIFactory1::IsCurrent()` and `DISPLAYCONFIG_SDR_WHITE_LEVEL` are checked periodically
//!    every second, dynamically tracking the user dragging
//!    the Windows HDR brightness slider or switching HDR / WCG state.
//!
//! @author kongweiguang

#[path = "win_dxgi_hdr_display.rs"]
mod display;

use std::{
    mem::size_of_val,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nndesk_application::AppError;
use tracing::{info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
            D3D11_BUFFER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
            ID3D11RenderTargetView, ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D,
            ID3D11VertexShader,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            IDXGIFactory1, IDXGIOutput, IDXGIOutput6,
        },
    },
    core::Interface,
};

use crate::{
    capture::hdr_policy::{
        HDR_OUTPUT_STATE_REFRESH_INTERVAL, HdrOutputState, HdrTonemapFailureKind,
        evaluate_hdr_output_state_transition, hdr_tonemap_cbuffer_params,
    },
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};
use display::{enumerate_output6, output_is_hdr, query_sdr_white_level};

/// Process-wide unavailable flag: once it is confirmed that this machine lacks `d3dcompiler_47.dll`
/// or HLSL compilation fails,
/// later DXGI capturers skip the FP16 request directly and fall back to the standard BGRA8 path,
/// avoiding repeated rebuild churn.
static HDR_TONEMAP_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// Fullscreen large triangle vertex shader (`vs_4_0` compatible with FL 10_0+, zero vertex
/// buffers).
const HLSL_HDR_FULLSCREEN_VS: &str = r#"
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
"#;

/// Linear scRGB (FP16) -> sRGB (BGRA8) pixel normalizing shader (`ps_4_0`):
/// 1:1 `Load` sampling avoids bilinear blur, normalizing by `inv_sdr_white` and clamping before
/// applying the IEC 61966-2-1 sRGB OETF;
/// the `pow` input is clamped to `>= 0.0031308` (the linear branch already covers `<= 0.0031308`),
/// mathematically equivalent while fully avoiding cross-driver NaN from `pow(0, y)`.
const HLSL_HDR_TO_SDR_PS: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { float inv_sdr_white; float3 pad; };
float4 main(float4 pos : SV_Position) : SV_Target {
    float3 lin = saturate(src.Load(int3(pos.xy, 0)).rgb * inv_sdr_white);
    float3 lo = lin * 12.92;
    float3 hi = 1.055 * pow(max(lin, 0.0031308), 1.0 / 2.4) - 0.055;
    return float4(lerp(hi, lo, step(lin, 0.0031308)), 1.0);
}
"#;

/// Process-wide cache of the compiled (VS, PS) DXBC bytecode, so rebuilding capturers has zero
/// repeated compilation cost.
static COMPILED_HDR_SHADERS: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

/// Queries the process-wide permanent HDR normalization unavailable flag.
pub(crate) fn is_hdr_tonemap_unavailable() -> bool {
    HDR_TONEMAP_UNAVAILABLE.load(Ordering::Relaxed)
}

/// Sets the process-wide permanent HDR normalization unavailable flag (called only on `Permanent`
/// failures).
pub(crate) fn mark_hdr_tonemap_unavailable() {
    HDR_TONEMAP_UNAVAILABLE.store(true, Ordering::Relaxed);
}

/// HDR normalization pipeline error: carries a failure scope classification deciding whether to
/// disable FP16 capture permanently.
pub(crate) struct HdrTonemapError {
    pub(crate) kind: HdrTonemapFailureKind,
    pub(crate) error: AppError,
}

impl HdrTonemapError {
    /// Builds a process-wide permanent unrecoverable error (such as a missing `d3dcompiler_47.dll`
    /// or HLSL compilation failure).
    fn permanent(msg: impl Into<String>) -> Self {
        Self {
            kind: HdrTonemapFailureKind::Permanent,
            error: AppError::Media(msg.into()),
        }
    }

    /// Builds a device-level error that can fall back (such as D3D11 texture/view/constant buffer
    /// creation failure).
    fn device_scoped(msg: impl Into<String>) -> Self {
        Self {
            kind: HdrTonemapFailureKind::DeviceScoped,
            error: AppError::Media(msg.into()),
        }
    }
}

/// The allocated output BGRA8 render target texture and its RTV.
struct OutputTarget {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
}

/// Windows DXGI scRGB FP16 -> sRGB BGRA8 GPU normalizing converter.
pub(crate) struct DxgiHdrToSdrConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    params_buffer: ID3D11Buffer,
    target: Option<OutputTarget>,
    device_name: [u16; 32],
    factory: Option<IDXGIFactory1>,
    output6: Option<IDXGIOutput6>,
    state: HdrOutputState,
    queried_at: Instant,
}

impl DxgiHdrToSdrConverter {
    /// Initializes the scRGB -> sRGB shader pipeline and initial SDR white level state on the given
    /// `ID3D11Device` and target output.
    pub(crate) fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output: &IDXGIOutput,
        device_name: [u16; 32],
    ) -> Result<Self, HdrTonemapError> {
        let (vs_bytes, ps_bytes) = compiled_hdr_shader_bytecode()?;

        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: `vs_bytes` and `ps_bytes` are both valid DXBC bytecode produced by `D3DCompile`.
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreateVertexShader(HDR) failed: {err}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreatePixelShader(HDR) failed: {err}"))
                })?;
        }
        let vertex_shader = vertex_shader.ok_or_else(|| {
            HdrTonemapError::device_scoped("CreateVertexShader(HDR) returned a null handle")
        })?;
        let pixel_shader = pixel_shader.ok_or_else(|| {
            HdrTonemapError::device_scoped("CreatePixelShader(HDR) returned a null handle")
        })?;

        // Prefers enumerating the latest `IDXGIOutput6` by GDI device name through a new factory;
        // on a miss it falls back to the capturer's existing output (factory set to None so the
        // next refresh rescans).
        let (factory, output6) = match enumerate_output6(&device_name) {
            Some((f, o6)) => (Some(f), Some(o6)),
            None => (None, output.cast::<IDXGIOutput6>().ok()),
        };

        // FP16 is only requested when the system has `IDXGIOutput6`, so if the description is not
        // readable yet it conservatively initializes along the HDR path.
        let is_hdr = output6.as_ref().and_then(output_is_hdr).unwrap_or(true);
        let sdr_white_level = if is_hdr {
            query_sdr_white_level(&device_name)
        } else {
            None
        };
        if is_hdr && sdr_white_level.is_none() {
            warn!(
                "检测到 HDR 输出但暂无法读取 DISPLAYCONFIG_SDR_WHITE_LEVEL（需 Windows 10 1709+），暂按 80 nits (1.0) 处理"
            );
        }

        let init_params = hdr_tonemap_cbuffer_params(sdr_white_level);
        let buf_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&init_params) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: init_params.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut params_buffer = None;
        // SAFETY: `init_params` is a 16-byte aligned array whose lifetime covers the `CreateBuffer`
        // call.
        unsafe {
            device
                .CreateBuffer(&buf_desc, Some(&init_data), Some(&mut params_buffer))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateBuffer(HDR Params) failed: {err}"
                    ))
                })?;
        }
        let params_buffer = params_buffer.ok_or_else(|| {
            HdrTonemapError::device_scoped("CreateBuffer(HDR Params) returned a null handle")
        })?;

        info!(
            is_hdr,
            sdr_white_level = ?sdr_white_level,
            "DXGI scRGB HDR/WCG → sRGB 归一化着色器已就绪"
        );

        Ok(Self {
            device,
            context,
            vertex_shader,
            pixel_shader,
            params_buffer,
            target: None,
            device_name,
            factory,
            output6,
            state: HdrOutputState {
                is_hdr,
                sdr_white_level,
            },
            queried_at: Instant::now(),
        })
    }

    /// Renders the input `R16G16B16A16_FLOAT` desktop texture normalized into the internally held
    /// `B8G8R8A8_UNORM` texture,
    /// returning that output texture handle and its latest `D3D11_TEXTURE2D_DESC` (valid until the
    /// next `convert` call).
    ///
    /// Constraint: the input SRV lives only temporarily during this `Draw` call and is unbound and
    /// released before returning, never holding the DWM surface across `ReleaseFrame()`.
    pub(crate) fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), HdrTonemapError> {
        self.refresh_output_state();
        self.ensure_target(desc.Width, desc.Height)?;
        let srv = self.create_source_srv(source)?;
        let (target_tex, target_rtv, width, height) = match &self.target {
            Some(t) => (t.texture.clone(), t.rtv.clone(), t.width, t.height),
            None => {
                return Err(HdrTonemapError::device_scoped(
                    "The HDR normalization output target texture is missing",
                ));
            }
        };

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: binds the fullscreen triangle normalizing shader and draws 3 vertices, then
        // immediately unbinds SRV/CB/RTV symmetrically,
        // ensuring no binding references remain when the DXGI frame is returned or for later
        // same-context `CopyResource` / hardware encoder use.
        unsafe {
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
        }

        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `target_tex` is a valid `B8G8R8A8_UNORM` texture this method has just finished
        // rendering.
        unsafe { target_tex.GetDesc(&mut out_desc) };
        Ok((target_tex, out_desc))
    }

    /// Ensures the internal `B8G8R8A8_UNORM` render target texture and RTV match the source frame
    /// resolution exactly.
    fn ensure_target(&mut self, width: u32, height: u32) -> Result<(), HdrTonemapError> {
        if let Some(existing) = &self.target
            && existing.width == width
            && existing.height == height
        {
            return Ok(());
        }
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
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        let mut rtv = None;
        // SAFETY: `self.device` is valid; creates a standard same-device BGRA8 render target and
        // RTV.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateTexture2D(HDR BGRA8 Target) failed: {err}"
                    ))
                })?;
            let tex = texture.ok_or_else(|| {
                HdrTonemapError::device_scoped(
                    "CreateTexture2D(HDR BGRA8 Target) returned a null handle",
                )
            })?;
            let res: ID3D11Resource = tex.cast().map_err(|err| {
                HdrTonemapError::device_scoped(format!(
                    "Converting the HDR target texture to Resource failed: {err}"
                ))
            })?;
            self.device
                .CreateRenderTargetView(&res, None, Some(&mut rtv))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateRenderTargetView(HDR Target) failed: {err}"
                    ))
                })?;
            let rtv = rtv.ok_or_else(|| {
                HdrTonemapError::device_scoped(
                    "CreateRenderTargetView(HDR Target) returned a null handle",
                )
            })?;
            self.target = Some(OutputTarget {
                texture: tex,
                rtv,
                width,
                height,
            });
        }
        Ok(())
    }

    /// Creates a short-lived `ID3D11ShaderResourceView` for the current frame's input
    /// `R16G16B16A16_FLOAT` desktop texture,
    /// released right after use to avoid holding the DWM desktop surface strongly across
    /// `IDXGIOutputDuplication::ReleaseFrame()`.
    fn create_source_srv(
        &self,
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, HdrTonemapError> {
        let mut srv = None;
        // SAFETY: `source` is the current frame's valid DXGI desktop texture, and the default
        // description inherits its `R16G16B16A16_FLOAT` format.
        unsafe {
            let res: ID3D11Resource = source.cast().map_err(|err| {
                HdrTonemapError::device_scoped(format!(
                    "Converting the HDR source texture to Resource failed: {err}"
                ))
            })?;
            self.device
                .CreateShaderResourceView(&res, None, Some(&mut srv))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateShaderResourceView(HDR Source) failed: {err}"
                    ))
                })?;
        }
        srv.ok_or_else(|| {
            HdrTonemapError::device_scoped(
                "CreateShaderResourceView(HDR Source) returned a null handle",
            )
        })
    }

    /// Refreshes the display output's advanced color state and `DISPLAYCONFIG_SDR_WHITE_LEVEL` once
    /// a second:
    /// when `IDXGIFactory1::IsCurrent()` becomes stale it rebuilds the factory and looks up
    /// `IDXGIOutput6` by GDI name again,
    /// to catch HDR being toggled dynamically, WCG <-> HDR switches and dragging the Windows SDR
    /// brightness slider.
    fn refresh_output_state(&mut self) {
        if self.queried_at.elapsed() < HDR_OUTPUT_STATE_REFRESH_INTERVAL {
            return;
        }
        self.queried_at = Instant::now();

        let factory_stale = self
            .factory
            .as_ref()
            .is_none_or(|f| unsafe { !f.IsCurrent().as_bool() });
        if factory_stale {
            if let Some((factory, output6)) = enumerate_output6(&self.device_name) {
                self.factory = Some(factory);
                self.output6 = Some(output6);
            } else {
                self.factory = None;
            }
        }

        let queried_is_hdr = self.output6.as_ref().and_then(output_is_hdr);
        let effective_is_hdr = queried_is_hdr.unwrap_or(self.state.is_hdr);
        let queried_level = if effective_is_hdr {
            query_sdr_white_level(&self.device_name)
        } else {
            None
        };

        let Some(next_state) =
            evaluate_hdr_output_state_transition(self.state, queried_is_hdr, queried_level)
        else {
            return;
        };

        info!(
            prev_hdr = self.state.is_hdr,
            next_hdr = next_state.is_hdr,
            prev_white_level = ?self.state.sdr_white_level,
            next_white_level = ?next_state.sdr_white_level,
            "DXGI 输出 HDR/SDR 白电平状态发生变化，已更新归一化着色器常量"
        );
        if next_state.is_hdr && next_state.sdr_white_level.is_none() {
            warn!("HDR 输出但暂无法读取 SDR 白电平，暂按 80 nits (1.0) 处理直至恢复");
        }
        self.state = next_state;

        let params = hdr_tonemap_cbuffer_params(next_state.sdr_white_level);
        // SAFETY: `self.params_buffer` is a 16-byte `D3D11_USAGE_DEFAULT` constant buffer.
        unsafe {
            if let Ok(res) = self.params_buffer.cast::<ID3D11Resource>() {
                self.context
                    .UpdateSubresource(&res, 0, None, params.as_ptr().cast(), 0, 0);
            }
        }
    }
}

/// Exports the compiled HDR normalization (VS, PS) DXBC bytecode, for external D3D11/WARP
/// regression tests to verify HLSL compilation and pixel output end to end.
pub fn hdr_tonemap_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    compiled_hdr_shader_bytecode().map_err(|err| err.error)
}

/// Gets (and caches) the compiled HDR normalization fullscreen VS and PS DXBC bytecode.
fn compiled_hdr_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), HdrTonemapError> {
    let cached = COMPILED_HDR_SHADERS.get_or_init(|| {
        let vs = compile_hlsl(HLSL_HDR_FULLSCREEN_VS, c"main", c"vs_4_0")?;
        let ps = compile_hlsl(HLSL_HDR_TO_SDR_PS, c"main", c"ps_4_0")?;
        Ok((vs, ps))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(HdrTonemapError::permanent(msg.clone())),
    }
}
