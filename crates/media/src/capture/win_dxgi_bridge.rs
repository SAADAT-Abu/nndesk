//! Windows DXGI 跨 GPU LUID 纹理桥接、`IDXGIOutput5::DuplicateOutput1` 优先握手
//! 与首帧 `WAIT_TIMEOUT` GDI 桌面初始快照合成辅助模块。
//!
//! 设计原因与物理定律约束：
//! 1. 严格遵守 D3D11 物理适配器定律：当采集适配器（如落于核显或 IddCx 间接显示驱动的虚拟屏）与硬件编码器适配器（如独显 NVENC）
//!    `AdapterLuid` 不同时，严禁将采集侧裸 `ID3D11Texture2D` 直接喂给编码器 `ID3D11Device`（否则必触发 `E_INVALIDARG` 崩溃或全黑屏）；
//!    本模块通过采集侧持久化 Staging Texture `Map` 直传编码侧 `UpdateSubresource` 一步上云至编码 GPU 显存，零额外堆拷贝；
//! 2. 启动、切屏或 `AccessLost` 重建瞬间若首帧即遇 `DXGI_ERROR_WAIT_TIMEOUT`，通过 GDI 桌面快照（安全桌面下回退中性深灰底帧）
//!    立即初始化 `still_cache`，确保任意静止时刻收到 `RequestIdr` 均能 `0ms` 产出带内联参数集的 IDR 关键帧。
//!
//! @author kongweiguang

use std::{mem::size_of, ptr};

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, DisplayInfo, PixelFormat},
};
use tracing::{debug, info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
            D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext,
            ID3D11Resource, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
            },
            IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutput6, IDXGIOutputDuplication,
        },
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SRCCOPY,
            SelectObject,
        },
    },
    core::Interface,
};

use crate::{
    capture::{win_dxgi_enum::now_unix_micros, win_dxgi_hdr::is_hdr_tonemap_unavailable},
    frame_pool::FrameBufferPool,
};

/// 具备 `IDXGIOutput6`（Win10 1703+）且 HDR 着色器可用时优先请求的格式列表（与微软官方示例及 RustDesk #16033 严格一致）：
/// 仅传入扫描输出合法格式 `[R16G16B16A16_FLOAT, B8G8R8A8_UNORM]`，避免 `_SRGB` 触发部分驱动 `E_INVALIDARG` 回退；
/// HDR / WCG 桌面将返回线性 scRGB `R16G16B16A16_FLOAT` 供 GPU 归一化，普通 SDR 桌面仍直接返回 BGRA8 零额外开销。
const PREFERRED_HDR_DUPLICATION_FORMATS: [DXGI_FORMAT; 2] =
    [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];

/// 纯 BGRA8 桌面复制回退格式列表（用于 HDR 归一化不可用或失败降级场景）。
const PREFERRED_BGRA_DUPLICATION_FORMATS: [DXGI_FORMAT; 2] =
    [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB];

/// 桌面复制握手失败详情：保留底层 `HRESULT` 以便上层区分瞬态息屏/桌面切换与不可恢复错误。
pub(crate) struct DxgiDuplicateFailure {
    pub(crate) error: AppError,
    pub(crate) hresult: Option<i32>,
}

/// 优先通过 `IDXGIOutput5::DuplicateOutput1` 请求 `[R16G16B16A16_FLOAT, B8G8R8A8_UNORM]`
/// （仅在系统支持 `IDXGIOutput6` 且进程级 HDR 归一化可用时启用 FP16，以便后续精确区分 HDR 与 WCG）；
/// 失败或不支持时平滑回退至纯 BGRA8 `DuplicateOutput1` 及标准 `IDXGIOutput1::DuplicateOutput`。
pub(crate) unsafe fn duplicate_output_prefer_v5(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, DxgiDuplicateFailure> {
    if !is_hdr_tonemap_unavailable()
        && output.cast::<IDXGIOutput6>().is_ok()
        && let Ok(output5) = output.cast::<IDXGIOutput5>()
    {
        // SAFETY: `device` 有效，传入含 FP16 与 BGRA8 的格式切片；SDR 桌面自动协商为 BGRA8，HDR/WCG 返回 FP16。
        match unsafe { output5.DuplicateOutput1(device, 0, &PREFERRED_HDR_DUPLICATION_FORMATS) } {
            Ok(dup) => {
                info!("已通过 IDXGIOutput5::DuplicateOutput1(FP16/BGRA8) 建立桌面复制会话");
                return Ok(dup);
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "HDR DuplicateOutput1(FP16) 握手失败，自动回退纯 BGRA8 桌面复制"
                );
            }
        }
    }
    // SAFETY: 遵循与调用方相同的 `output` / `device` 有效性前提。
    unsafe { duplicate_output_bgra_only(output, device) }
}

/// 仅请求 BGRA8 格式建立桌面复制会话（优先 `DuplicateOutput1`，不支持时回退 `IDXGIOutput1::DuplicateOutput`），
/// 供 HDR 归一化不可用或运行期降级时复用。
pub(crate) unsafe fn duplicate_output_bgra_only(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, DxgiDuplicateFailure> {
    if let Ok(output5) = output.cast::<IDXGIOutput5>() {
        // SAFETY: `device` 有效，仅请求 BGRA8 格式与旧版行为一致。
        if let Ok(dup) =
            unsafe { output5.DuplicateOutput1(device, 0, &PREFERRED_BGRA_DUPLICATION_FORMATS) }
        {
            debug!("已通过 IDXGIOutput5::DuplicateOutput1(BGRA8) 建立桌面复制会话");
            return Ok(dup);
        }
    }
    let output1: IDXGIOutput1 = output.cast().map_err(|err| DxgiDuplicateFailure {
        hresult: Some(err.code().0),
        error: AppError::Media(format!("查询 IDXGIOutput1 失败：{err}")),
    })?;
    // SAFETY: 回退标准 DXGI 1.2 `DuplicateOutput`。
    unsafe {
        output1
            .DuplicateOutput(device)
            .map_err(|err| DxgiDuplicateFailure {
                hresult: Some(err.code().0),
                error: AppError::Media(format!("DuplicateOutput 失败：{err}")),
            })
    }
}

/// 跨物理 GPU 适配器（不同 `AdapterLuid`）显存上传桥接缓存：
/// 维护编码侧 `ID3D11Device` 专属的持久化 `D3D11_USAGE_DEFAULT` 纹理，杜绝跨设备裸传纹理导致黑屏或崩溃。
pub(crate) struct CrossAdapterTextureBridge {
    textures: super::win_dxgi_gpu::GpuCopyTextureCache,
}

#[cfg(test)]
#[path = "../../tests/unit/bridge_ring.rs"]
mod bridge_tests;

impl CrossAdapterTextureBridge {
    /// 与同卡路径共用四槽缓存，避免覆盖异步编码和静帧缓存仍在引用的上一帧。
    pub(crate) fn new() -> Self {
        Self {
            textures: super::win_dxgi_gpu::GpuCopyTextureCache::new(),
        }
    }

    /// 设备解绑时同步清空所有槽位及游标。
    pub(crate) fn reset(&mut self) {
        self.textures.reset();
    }

    /// 将采集侧 GPU 的 `desktop_tex` 经采集侧持久化 `staging_tex` CPU 只读映射后，
    /// 直接通过 `UpdateSubresource` DMA 上传至 `encoder_device` 所属的 GPU 默认纹理并返回。
    pub(crate) fn transfer_via_staging(
        &mut self,
        capture_ctx: &ID3D11DeviceContext,
        desktop_tex: &ID3D11Texture2D,
        staging_tex: &ID3D11Texture2D,
        src_desc: &D3D11_TEXTURE2D_DESC,
        encoder_device: &ID3D11Device,
    ) -> Result<ID3D11Texture2D, AppError> {
        let enc_tex = self.ensure_encoder_texture(encoder_device, src_desc)?;
        let min_row_bytes = (src_desc.Width as usize) * 4;

        // SAFETY:
        // 1. `desktop_tex` 与 `staging_tex` 同属采集器 `ID3D11Device`，执行设备内 `CopyResource` + `Map`；
        // 2. `enc_tex` 属于 `encoder_device`，通过 `encoder_device` 的 ImmediateContext 调用 `UpdateSubresource`
        //    从已锁定的系统内存指针跨适配器安全上传，完成后立即 `Unmap` 采集侧 staging 纹理。
        unsafe {
            let staging_res: ID3D11Resource = staging_tex.cast().map_err(|err| {
                AppError::Media(format!("staging 转换 ID3D11Resource 失败：{err}"))
            })?;
            let desktop_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
            })?;
            let enc_dst_res: ID3D11Resource = enc_tex.cast().map_err(|err| {
                AppError::Media(format!("跨适配器目标纹理转换 ID3D11Resource 失败：{err}"))
            })?;

            capture_ctx.CopyResource(&staging_res, &desktop_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            capture_ctx
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| {
                    AppError::Media(format!("跨适配器映射采集 staging 纹理失败：{err}"))
                })?;

            if mapped.pData.is_null() || (mapped.RowPitch as usize) < min_row_bytes {
                capture_ctx.Unmap(&staging_res, 0);
                return Err(AppError::Media(format!(
                    "跨适配器 staging 映射步长异常：null={}, pitch={}, min={min_row_bytes}",
                    mapped.pData.is_null(),
                    mapped.RowPitch
                )));
            }

            let enc_ctx = match encoder_device.GetImmediateContext() {
                Ok(ctx) => ctx,
                Err(err) => {
                    capture_ctx.Unmap(&staging_res, 0);
                    return Err(AppError::Media(format!(
                        "获取编码设备 ImmediateContext 失败：{err}"
                    )));
                }
            };
            enc_ctx.UpdateSubresource(&enc_dst_res, 0, None, mapped.pData, mapped.RowPitch, 0);
            capture_ctx.Unmap(&staging_res, 0);
        }

        Ok(enc_tex)
    }

    /// 将已经旋转的 CPU BGRA 字节直接上传至编码侧四槽环，避免落回单张共享纹理或二次读回。
    pub(crate) fn upload_rotated_bgra(
        &mut self,
        encoder_device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
        data: &[u8],
        src_stride: u32,
    ) -> Result<ID3D11Texture2D, AppError> {
        // SAFETY: 编码设备由调用方保证有效，立即上下文仅用于本次同步上传。
        let encoder_context = unsafe { encoder_device.GetImmediateContext() }
            .map_err(|err| AppError::Media(format!("获取编码设备 CPU 上传上下文失败：{err}")))?;
        self.textures
            .upload_bgra(encoder_device, &encoder_context, desc, data, src_stride)
    }

    /// 编码侧只接收单层纹理，不继承采集设备的共享标志；设备或格式变化由环池统一失效。
    fn ensure_encoder_texture(
        &mut self,
        encoder_device: &ID3D11Device,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let dst_desc = D3D11_TEXTURE2D_DESC {
            Width: src_desc.Width,
            Height: src_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        self.textures.ensure(encoder_device, &dst_desc)
    }
}

/// 抓取目标显示器当前桌面的初始 BGRA8 快照（供首帧遇 `DXGI_ERROR_WAIT_TIMEOUT` 时立即写入静帧缓存）：
/// 优先通过 GDI `BitBlt` 读取真实静止桌面图像；若处于安全桌面等无法访问 GDI 的上下文，则生成同分辨率深灰兜底帧。
pub(crate) fn capture_gdi_desktop_snapshot_bgra(
    info: &DisplayInfo,
    pool: &FrameBufferPool,
) -> CapturedFrame {
    let width = (info.width & !1).max(2);
    let height = (info.height & !1).max(2);
    let row_bytes = (width as usize) * 4;
    let total_bytes = row_bytes * (height as usize);
    let mut pooled = pool.acquire_sized(total_bytes);
    let dst = pooled.as_vec_mut();

    let copied = try_bitblt_desktop_rect(info.x, info.y, width, height, dst);
    if !copied {
        for px in dst.as_chunks_mut::<4>().0 {
            *px = [24, 26, 30, 255];
        }
    }

    CapturedFrame {
        display_id: info.id,
        width,
        height,
        stride: row_bytes as u32,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros(),
        dirty_rects: Vec::new(),
        data: pooled.into_vec(),
        cursor: None,
    }
}

/// 将内存中的 BGRA8 `CapturedFrame` 一次性上传为目标 `ID3D11Device` 上的默认显存纹理。
pub(crate) fn upload_bgra_frame_to_d3d11_texture(
    device: &ID3D11Device,
    frame: &CapturedFrame,
) -> Result<ID3D11Texture2D, AppError> {
    let min_bytes = (frame.stride as usize).saturating_mul(frame.height as usize);
    if frame.width == 0 || frame.height == 0 || frame.data.len() < min_bytes {
        return Err(AppError::Media(
            "初始桌面快照帧尺寸或字节长度不足".to_owned(),
        ));
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: frame.width,
        Height: frame.height,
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
        pSysMem: frame.data.as_ptr().cast(),
        SysMemPitch: frame.stride,
        SysMemSlicePitch: 0,
    };
    let mut created = None;
    // SAFETY: `frame.data` 在 `CreateTexture2D` 调用期间存活且字节数 `>= stride * height`。
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&init), Some(&mut created))
            .map_err(|err| AppError::Media(format!("上传初始桌面快照至 D3D11 纹理失败：{err}")))?;
    }
    created.ok_or_else(|| AppError::Media("CreateTexture2D 返回空快照纹理".to_owned()))
}

/// 采集侧 CPU 可读 `D3D11_USAGE_STAGING` 持久化纹理缓存。
pub(crate) struct StagingTextureCache {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl StagingTextureCache {
    pub(crate) fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.texture = None;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    pub(crate) fn ensure(
        &mut self,
        device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.texture
            && self.width == desc.Width
            && self.height == desc.Height
            && self.format == desc.Format
        {
            return Ok(existing.clone());
        }
        let mut sdesc = *desc;
        sdesc.Usage = D3D11_USAGE_STAGING;
        sdesc.BindFlags = 0;
        sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        sdesc.MiscFlags = 0;
        sdesc.MipLevels = 1;
        sdesc.ArraySize = 1;
        let mut texture = None;
        // SAFETY: `device` 有效，`sdesc` 字段合法。
        unsafe {
            device
                .CreateTexture2D(&sdesc, None, Some(&mut texture))
                .map_err(|err| AppError::Media(format!("创建 DXGI staging 纹理失败：{err}")))?;
        }
        let tex = texture
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空 staging 纹理".to_owned()))?;
        self.texture = Some(tex.clone());
        self.width = desc.Width;
        self.height = desc.Height;
        self.format = desc.Format;
        Ok(tex)
    }
}

/// 将采集设备侧的 `desktop_tex` 经 `staging` 拷贝映射读回至 `FrameBufferPool` 池化缓冲，返回 `(stride, bgra_vec)`。
pub(crate) unsafe fn readback_desktop_via_staging(
    context: &ID3D11DeviceContext,
    desktop_tex: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    desc: &D3D11_TEXTURE2D_DESC,
    pool: &FrameBufferPool,
) -> Result<(u32, Vec<u8>), AppError> {
    // SAFETY: 同设备 GPU -> staging 拷贝并在逐行读取后立即 Unmap。
    unsafe {
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|err| AppError::Media(format!("staging 转换 ID3D11Resource 失败：{err}")))?;
        let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
            AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
        })?;
        context.CopyResource(&dst_res, &src_res);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| AppError::Media(format!("映射 staging 纹理失败：{err}")))?;

        let row_bytes = (desc.Width as usize) * 4;
        let total_bytes = row_bytes * (desc.Height as usize);
        let src_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData.cast::<u8>();
        if src_base.is_null() || src_pitch < row_bytes {
            context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "DXGI staging 纹理映射无效：null={}, row_pitch={src_pitch}, min={row_bytes}",
                src_base.is_null()
            )));
        }
        let mut pooled = pool.acquire_sized(total_bytes);
        let dst_slice = pooled.as_vec_mut();
        if src_pitch == row_bytes {
            ptr::copy_nonoverlapping(src_base, dst_slice.as_mut_ptr(), total_bytes);
        } else {
            for row in 0..desc.Height as usize {
                ptr::copy_nonoverlapping(
                    src_base.add(row * src_pitch),
                    dst_slice.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
        }
        context.Unmap(&dst_res, 0);
        Ok((row_bytes as u32, pooled.into_vec()))
    }
}

/// 使用 Win32 GDI 从虚拟桌面 `(src_x, src_y)` 拷贝 `width × height` 的 32bpp 顶向下 BGRA 像素。
fn try_bitblt_desktop_rect(
    src_x: i32,
    src_y: i32,
    width: u32,
    height: u32,
    dst_bgra: &mut [u8],
) -> bool {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if dst_bgra.len() < expected {
        return false;
    }

    // SAFETY: 标准 GDI 屏幕 DC -> 内存兼容 DC -> 顶向下 32 位 DIBSection 拷贝，所有 GDI 句柄成对释放。
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut core::ffi::c_void = ptr::null_mut();
        let dib_res = CreateDIBSection(
            Some(screen_dc),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        );
        let Ok(dib) = dib_res else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        };
        if dib.is_invalid() || bits_ptr.is_null() {
            if !dib.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }

        let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
        let blt_ok = BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            Some(screen_dc),
            src_x,
            src_y,
            SRCCOPY,
        )
        .is_ok();

        if blt_ok {
            ptr::copy_nonoverlapping(bits_ptr.cast::<u8>(), dst_bgra.as_mut_ptr(), expected);
            for px in dst_bgra[..expected].as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
        }

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        blt_ok
    }
}
