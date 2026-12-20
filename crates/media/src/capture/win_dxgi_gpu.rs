//! Windows DXGI 纯显存（VRAM）零拷贝采集载体、同适配器 LUID 校验、D3D11 设备构造
//! 与 **4 槽环形 GPU 采集拷贝纹理池** 辅助模块。
//!
//! 设计原因：将旧单槽 `GpuCopyTextureCache` 升级为 **4 槽环形 GPU 纹理池**（`GPU_COPY_TEXTURE_RING_SLOTS = 4`），
//! 彻底消除异步硬件 MFT（RTWorkQ）或静帧缓存仍在后台读取上一帧纹理期间被下一帧 `CopyResource` 原地覆写引起的花屏撕裂。
//!
//! @author kongweiguang

#[path = "win_dxgi_meta.rs"]
mod meta;

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DirtyRect, PixelFormat},
};
use tracing::debug;
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_9_1,
            D3D_FEATURE_LEVEL_9_3, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY,
        },
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, D3D11CreateDevice,
            ID3D11BlendState, ID3D11ClassInstance, ID3D11DepthStencilState, ID3D11Device,
            ID3D11DeviceContext, ID3D11InputLayout, ID3D11Multithread, ID3D11PixelShader,
            ID3D11RasterizerState, ID3D11Resource, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_UNKNOWN,
            },
            IDXGIAdapter1, IDXGIDevice,
        },
    },
    core::Interface,
};

use crate::{
    capture::win_dxgi_bridge::DxgiDuplicateFailure,
    frame_pool::{FrameSurface, GpuSurfaceBackend},
};
pub(crate) use meta::DxgiMetadataExtractor;

/// DXGI 显存采集拷贝环形纹理池深度（4 槽轮转，隔离采集 `CopyResource` 与异步编码器读取）。
pub const GPU_COPY_TEXTURE_RING_SLOTS: usize = 4;

/// 纯显存（VRAM）零拷贝采集帧：直接持有 `ID3D11Texture2D` GPU 纹理，免除 CPU staging 读回。
#[derive(Clone, Debug)]
pub struct GpuCapturedFrame {
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub texture: ID3D11Texture2D,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub cursor: Option<CursorInfo>,
}

// SAFETY: `ID3D11Texture2D` 所属设备已开启 `SetMultithreadProtected(true)`，可在采集与编码线程间安全移交。
unsafe impl Send for GpuCapturedFrame {}

impl GpuCapturedFrame {
    /// 生成跨平台 `FrameSurface::GpuHandle` 轻量化描述符。
    pub fn as_frame_surface_descriptor(&self) -> FrameSurface {
        FrameSurface::GpuHandle {
            backend: GpuSurfaceBackend::D3D11Texture2D,
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8,
            shared_handle: self.texture.as_raw() as usize as u64,
        }
    }
}

/// DXGI 显存零拷贝抓取结果。
#[derive(Clone, Debug)]
pub enum GpuCaptureOutcome {
    Frame(GpuCapturedFrame),
    Unchanged,
    AccessLost,
}

/// 设备临界区 RAII 守卫；接口不可用时退化为无锁快照，存在时保证 Enter/Leave 严格配对。
struct D3d11MultithreadGuard(Option<ID3D11Multithread>);

impl D3d11MultithreadGuard {
    /// 进入设备临界区，避免另一编码线程在“保存→绘制→恢复”之间插入自己的管线状态。
    fn enter(device: &ID3D11Device) -> Self {
        let multithread = device.cast::<ID3D11Multithread>().ok();
        if let Some(multithread) = &multithread {
            // SAFETY: D3D11 的 Enter 可重入；本守卫确保每个成功 Enter 都有对应 Leave。
            unsafe { multithread.Enter() };
        }
        Self(multithread)
    }
}

impl Drop for D3d11MultithreadGuard {
    /// 快照正常恢复或提前销毁时都离开临界区，避免错误路径永久阻塞编码线程。
    fn drop(&mut self) {
        if let Some(multithread) = &self.0 {
            // SAFETY: 与 `enter` 中的 Enter 一一对应，且 Drop 只执行一次。
            unsafe { multithread.Leave() };
        }
    }
}

/// 旋转绘制前后的非资源管线状态快照。
///
/// 只保存本转换器会修改的状态；SRV/CB/RTV 由调用方显式清空，避免共享上下文残留 DWM 或编码器资源。
pub(crate) struct D3d11DrawState {
    multithread: Option<D3d11MultithreadGuard>,
    blend_state: Option<ID3D11BlendState>,
    blend_factor: [f32; 4],
    sample_mask: u32,
    depth_state: Option<ID3D11DepthStencilState>,
    stencil_ref: u32,
    rasterizer_state: Option<ID3D11RasterizerState>,
    viewports: Vec<D3D11_VIEWPORT>,
    input_layout: Option<ID3D11InputLayout>,
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vertex_shader: Option<ID3D11VertexShader>,
    vertex_classes: Vec<Option<ID3D11ClassInstance>>,
    pixel_shader: Option<ID3D11PixelShader>,
    pixel_classes: Vec<Option<ID3D11ClassInstance>>,
}

impl D3d11DrawState {
    /// 在设备临界区内保存视口、着色器（含 class instances）及 OM/RS/IA 状态，getter 返回的 COM 引用均由 RAII 持有。
    pub(crate) fn capture(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Self {
        let multithread = D3d11MultithreadGuard::enter(device);
        // SAFETY: 所有 getter 均按 Windows 签名传入有效输出指针；数组先查询容量再写入。
        unsafe {
            let mut blend_state = None;
            let mut blend_factor = [0.0; 4];
            let mut sample_mask = 0;
            context.OMGetBlendState(
                Some(&mut blend_state),
                Some(&mut blend_factor),
                Some(&mut sample_mask),
            );
            let mut depth_state = None;
            let mut stencil_ref = 0;
            context.OMGetDepthStencilState(Some(&mut depth_state), Some(&mut stencil_ref));
            let rasterizer_state = context.RSGetState().ok();

            let mut viewport_count = 0;
            context.RSGetViewports(&mut viewport_count, None);
            let mut viewports = vec![D3D11_VIEWPORT::default(); viewport_count as usize];
            if viewport_count != 0 {
                context.RSGetViewports(&mut viewport_count, Some(viewports.as_mut_ptr()));
            }
            viewports.truncate(viewport_count as usize);

            let input_layout = context.IAGetInputLayout().ok();
            let topology = context.IAGetPrimitiveTopology();

            let mut vs_probe = None;
            let mut vs_count = 0;
            context.VSGetShader(&mut vs_probe, None, Some(&mut vs_count));
            let mut vertex_classes = vec![None; vs_count as usize];
            let mut vertex_shader = None;
            context.VSGetShader(
                &mut vertex_shader,
                (!vertex_classes.is_empty()).then_some(vertex_classes.as_mut_ptr()),
                Some(&mut vs_count),
            );
            vertex_classes.truncate(vs_count as usize);
            drop(vs_probe);

            let mut ps_probe = None;
            let mut ps_count = 0;
            context.PSGetShader(&mut ps_probe, None, Some(&mut ps_count));
            let mut pixel_classes = vec![None; ps_count as usize];
            let mut pixel_shader = None;
            context.PSGetShader(
                &mut pixel_shader,
                (!pixel_classes.is_empty()).then_some(pixel_classes.as_mut_ptr()),
                Some(&mut ps_count),
            );
            pixel_classes.truncate(ps_count as usize);
            drop(ps_probe);

            Self {
                multithread: Some(multithread),
                blend_state,
                blend_factor,
                sample_mask,
                depth_state,
                stencil_ref,
                rasterizer_state,
                viewports,
                input_layout,
                topology,
                vertex_shader,
                vertex_classes,
                pixel_shader,
                pixel_classes,
            }
        }
    }

    /// 原样恢复绘制前状态并离开临界区；不调用 `ClearState`，也不重新绑定调用方要求清空的资源槽。
    pub(crate) fn restore(&mut self, context: &ID3D11DeviceContext) {
        // SAFETY: 快照中的接口和数组在整个 restore 调用期间有效，数量与 capture 时完全一致。
        unsafe {
            context.OMSetBlendState(
                self.blend_state.as_ref(),
                Some(&self.blend_factor),
                self.sample_mask,
            );
            context.OMSetDepthStencilState(self.depth_state.as_ref(), self.stencil_ref);
            context.RSSetState(self.rasterizer_state.as_ref());
            context.RSSetViewports(Some(self.viewports.as_slice()));
            context.IASetInputLayout(self.input_layout.as_ref());
            context.IASetPrimitiveTopology(self.topology);
            context.VSSetShader(
                self.vertex_shader.as_ref(),
                Some(self.vertex_classes.as_slice()),
            );
            context.PSSetShader(
                self.pixel_shader.as_ref(),
                Some(self.pixel_classes.as_slice()),
            );
        }
        drop(self.multithread.take());
    }
}

/// 4 槽环形纯显存 `D3D11_USAGE_DEFAULT` 采集拷贝纹理池。
pub struct GpuCopyTextureCache {
    slots: [Option<ID3D11Texture2D>; GPU_COPY_TEXTURE_RING_SLOTS],
    cursor: usize,
    device_raw: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl Default for GpuCopyTextureCache {
    /// 返回未分配槽位的空环形显存纹理池。
    fn default() -> Self {
        Self::new()
    }
}

impl GpuCopyTextureCache {
    /// 创建空的 4 槽环形显存纹理池。
    pub const fn new() -> Self {
        Self {
            slots: [None, None, None, None],
            cursor: 0,
            device_raw: 0,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }

    /// 释放全部槽位纹理并归零游标（用于切屏、重绑共享设备或 `ACCESS_LOST`）。
    pub fn reset(&mut self) {
        self.slots = [None, None, None, None];
        self.cursor = 0;
        self.device_raw = 0;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    /// 返回当前已实际分配的环形纹理槽位数（`0..=4`，供外置测试核验轮转分配）。
    pub fn allocated_slot_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// 轮转获取下一个与源桌面尺寸/格式/设备匹配的默认显存纹理槽位（连续 4 次调用返回 4 张互不别名纹理）。
    pub fn ensure(
        &mut self,
        device: &ID3D11Device,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let dev_raw = device.as_raw() as usize;
        if self.device_raw != dev_raw
            || self.width != src_desc.Width
            || self.height != src_desc.Height
            || self.format != src_desc.Format
        {
            self.reset();
            self.device_raw = dev_raw;
            self.width = src_desc.Width;
            self.height = src_desc.Height;
            self.format = src_desc.Format;
        }
        let slot_idx = self.cursor;
        self.cursor = (self.cursor + 1) % GPU_COPY_TEXTURE_RING_SLOTS;
        if let Some(existing) = &self.slots[slot_idx] {
            return Ok(existing.clone());
        }

        let mut dst_desc = *src_desc;
        dst_desc.Usage = D3D11_USAGE_DEFAULT;
        dst_desc.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
        dst_desc.CPUAccessFlags = 0;
        dst_desc.MiscFlags = 0;
        dst_desc.MipLevels = 1;
        dst_desc.ArraySize = 1;

        let mut created = None;
        // SAFETY: `device` 有效，`dst_desc` 为合法默认显存纹理描述。
        unsafe {
            device
                .CreateTexture2D(&dst_desc, None, Some(&mut created))
                .map_err(|err| AppError::Media(format!("创建 DXGI 环形显存纹理失败：{err}")))?;
        }
        let tex = created
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空环形显存纹理".to_owned()))?;
        self.slots[slot_idx] = Some(tex.clone());
        Ok(tex)
    }

    /// 将 CPU 旋转后的 BGRA 字节上传到当前环形槽，保留与 GPU `CopyResource` 相同的四帧隔离语义。
    ///
    /// 仅接受 UNORM/UNORM_SRGB 并原样保留 `desc.Format`；先完整校验再推进游标，上传后调用方即可回收池化字节。
    pub fn upload_bgra(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        desc: &D3D11_TEXTURE2D_DESC,
        data: &[u8],
        src_stride: u32,
    ) -> Result<ID3D11Texture2D, AppError> {
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "CPU 上传仅支持 BGRA8，实际格式 {:?}",
                desc.Format
            )));
        }
        let row_bytes = (desc.Width as usize)
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("CPU 上传 BGRA 行字节溢出".to_owned()))?;
        let stride = src_stride as usize;
        let required = (desc.Height as usize)
            .checked_sub(1)
            .and_then(|last_row| last_row.checked_mul(stride))
            .and_then(|bytes| bytes.checked_add(row_bytes))
            .ok_or_else(|| AppError::Media("CPU 上传 BGRA 尺寸无效".to_owned()))?;
        if desc.Width == 0 || desc.Height == 0 || stride < row_bytes || data.len() < required {
            return Err(AppError::Media(format!(
                "CPU 上传 BGRA 缓冲无效：{}x{}, stride={stride}, len={}, required={required}",
                desc.Width,
                desc.Height,
                data.len()
            )));
        }

        let texture = self.ensure(device, desc)?;
        // SAFETY: 内存布局已校验，目标为本设备当前环形槽；UpdateSubresource 同步完成系统内存消耗。
        unsafe {
            let resource: ID3D11Resource = texture
                .cast()
                .map_err(|err| AppError::Media(format!("CPU 上传目标转换 Resource 失败：{err}")))?;
            context.UpdateSubresource(&resource, 0, None, data.as_ptr().cast(), src_stride, 0);
        }
        Ok(texture)
    }
}

/// 核验外部传入的共享 `ID3D11Device` 是否与目标 `IDXGIAdapter1` 具有相同 `AdapterLuid`。
pub(crate) fn device_matches_adapter(
    device: &ID3D11Device,
    target_adapter: &IDXGIAdapter1,
) -> bool {
    // SAFETY: 仅查询 DXGI 设备与适配器的只读描述符并比对 `AdapterLuid`。
    unsafe {
        let (Ok(target_desc), Ok(dxgi_dev)) =
            (target_adapter.GetDesc1(), device.cast::<IDXGIDevice>())
        else {
            return false;
        };
        let Ok(dev_desc) = dxgi_dev.GetAdapter().and_then(|a| a.GetDesc()) else {
            return false;
        };
        dev_desc.AdapterLuid.LowPart == target_desc.AdapterLuid.LowPart
            && dev_desc.AdapterLuid.HighPart == target_desc.AdapterLuid.HighPart
    }
}

const D3D11_CAPTURE_FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 6] = [
    D3D_FEATURE_LEVEL_11_1,
    D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_9_3,
    D3D_FEATURE_LEVEL_9_1,
];

/// DXGI 采集侧 `D3D11CreateDevice` 标志降级梯队描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct D3d11CaptureDeviceTier {
    pub label: &'static str,
    pub flags_bits: u32,
    pub requires_video_support: bool,
    pub requires_bgra_support: bool,
}

/// 构造单条 DXGI 采集设备创建标志降级梯队元数据。
const fn make_tier(
    label: &'static str,
    flags_bits: u32,
    vid: bool,
    bgra: bool,
) -> D3d11CaptureDeviceTier {
    D3d11CaptureDeviceTier {
        label,
        flags_bits,
        requires_video_support: vid,
        requires_bgra_support: bgra,
    }
}

const CAPTURE_DEVICE_TIERS: [D3d11CaptureDeviceTier; 3] = [
    make_tier(
        "BGRA+VIDEO",
        D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0,
        true,
        true,
    ),
    make_tier("BGRA", D3D11_CREATE_DEVICE_BGRA_SUPPORT.0, false, true),
    make_tier("DEFAULT", 0, false, false),
];

/// 返回 DXGI 采集设备创建的三级降级梯队列表。
pub const fn d3d11_capture_device_creation_tiers() -> &'static [D3d11CaptureDeviceTier] {
    &CAPTURE_DEVICE_TIERS
}

/// 返回 DXGI 采集设备支持降级的 D3D11 特性级别数值序列。
pub const fn d3d11_capture_feature_level_values() -> &'static [i32] {
    &[0xB100, 0xB000, 0xA100, 0xA000, 0x9300, 0x9100]
}

/// 构造携带可选 HRESULT 的 DXGI Desktop Duplication 初始化失败记录。
fn dup_fail(hresult: Option<i32>, msg: impl Into<String>) -> DxgiDuplicateFailure {
    DxgiDuplicateFailure {
        hresult,
        error: AppError::Media(msg.into()),
    }
}

/// 在指定 DXGI 适配器上按三级标志 + 完整特性级别梯队创建多线程保护的独立 D3D11 采集设备。
pub(crate) unsafe fn create_adapter_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), DxgiDuplicateFailure> {
    let mut last_failure = None;
    for (idx, tier) in CAPTURE_DEVICE_TIERS.iter().enumerate() {
        let (mut device, mut context, mut fl) = (None, None, D3D_FEATURE_LEVEL::default());
        // SAFETY: 传入有效 `IDXGIAdapter1` 与只读特性级别切片探测最兼容设备组合。
        let res = unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_FLAG(tier.flags_bits),
                Some(&D3D11_CAPTURE_FEATURE_LEVELS),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut fl),
                Some(&mut context),
            )
        };
        match res {
            Ok(()) => {
                let device = device.ok_or_else(|| dup_fail(None, "未返回 D3D11Device"))?;
                let context = context.ok_or_else(|| dup_fail(None, "未返回 D3D11DeviceContext"))?;
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = unsafe { mt.SetMultithreadProtected(true) };
                }
                if idx > 0 {
                    debug!(tier = tier.label, fl = fl.0, "DXGI 采集设备已降级创建成功");
                }
                return Ok((device, context));
            }
            Err(err) => {
                last_failure = Some(dup_fail(
                    Some(err.code().0),
                    format!("D3D11CreateDevice 失败：{err}"),
                ));
            }
        }
    }
    Err(last_failure.unwrap_or_else(|| dup_fail(None, "所有 D3D11 降级梯队均未命中")))
}
