//! Windows helper module for pure VRAM zero-copy capture carriers, same-adapter LUID checks, D3D11
//! device construction
//! and the **4-slot ring GPU capture copy texture pool**.
//!
//! Design: upgrades the old single-slot `GpuCopyTextureCache` into a **4-slot ring GPU texture
//! pool** (`GPU_COPY_TEXTURE_RING_SLOTS = 4`),
//! fully removing tearing caused by the next frame's `CopyResource` overwriting in place while the
//! async hardware MFT (RTWorkQ) or still frame cache is still reading the previous frame's texture
//! in the background.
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

/// Depth of the DXGI VRAM capture copy ring texture pool (4 rotating slots, isolating capture
/// `CopyResource` from async encoder reads).
pub const GPU_COPY_TEXTURE_RING_SLOTS: usize = 4;

/// Pure VRAM zero-copy capture frame: holds an `ID3D11Texture2D` GPU texture directly, avoiding CPU
/// staging readback.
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

// SAFETY: the device owning `ID3D11Texture2D` has `SetMultithreadProtected(true)` on, so it can be
// handed over safely between capture and encode threads.
unsafe impl Send for GpuCapturedFrame {}

impl GpuCapturedFrame {
    /// Generates the lightweight cross-platform `FrameSurface::GpuHandle` descriptor.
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

/// DXGI VRAM zero-copy grab result.
#[derive(Clone, Debug)]
pub enum GpuCaptureOutcome {
    Frame(GpuCapturedFrame),
    Unchanged,
    AccessLost,
}

/// RAII guard of the device critical section; it degrades to a lock-free snapshot when the
/// interface is unavailable, and when present guarantees Enter/Leave are strictly paired.
struct D3d11MultithreadGuard(Option<ID3D11Multithread>);

impl D3d11MultithreadGuard {
    /// Enters the device critical section, so another encode thread cannot insert its own pipeline
    /// state between "save -> draw -> restore".
    fn enter(device: &ID3D11Device) -> Self {
        let multithread = device.cast::<ID3D11Multithread>().ok();
        if let Some(multithread) = &multithread {
            // SAFETY: D3D11's Enter is reentrant; this guard ensures every successful Enter has a
            // matching Leave.
            unsafe { multithread.Enter() };
        }
        Self(multithread)
    }
}

impl Drop for D3d11MultithreadGuard {
    /// Leaves the critical section whether the snapshot is restored normally or destroyed early, so
    /// error paths cannot block the encode thread forever.
    fn drop(&mut self) {
        if let Some(multithread) = &self.0 {
            // SAFETY: corresponds one-to-one with the Enter in `enter`, and Drop runs only once.
            unsafe { multithread.Leave() };
        }
    }
}

/// Snapshot of the non-resource pipeline state before and after rotation drawing.
///
/// Only the state this converter modifies is saved; SRV/CB/RTV are cleared explicitly by the
/// caller, so the shared context does not keep DWM or encoder resources.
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
    /// Saves the viewport, shaders (including class instances) and OM/RS/IA state inside the device
    /// critical section, with every COM reference the getters return held by RAII.
    pub(crate) fn capture(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Self {
        let multithread = D3d11MultithreadGuard::enter(device);
        // SAFETY: every getter is passed valid output pointers per the Windows signature; arrays
        // query their capacity before being written.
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

    /// Restores the pre-draw state as-is and leaves the critical section; it neither calls
    /// `ClearState` nor rebinds the resource slots the caller asked to clear.
    pub(crate) fn restore(&mut self, context: &ID3D11DeviceContext) {
        // SAFETY: the interfaces and arrays in the snapshot stay valid for the whole restore call,
        // with counts exactly matching capture time.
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

/// 4-slot ring pure VRAM `D3D11_USAGE_DEFAULT` capture copy texture pool.
pub struct GpuCopyTextureCache {
    slots: [Option<ID3D11Texture2D>; GPU_COPY_TEXTURE_RING_SLOTS],
    cursor: usize,
    device_raw: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl Default for GpuCopyTextureCache {
    /// Returns an empty ring VRAM texture pool with no slots allocated.
    fn default() -> Self {
        Self::new()
    }
}

impl GpuCopyTextureCache {
    /// Creates an empty 4-slot ring VRAM texture pool.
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

    /// Releases every slot texture and zeroes the cursor (for display switches, rebinding the
    /// shared device or `ACCESS_LOST`).
    pub fn reset(&mut self) {
        self.slots = [None, None, None, None];
        self.cursor = 0;
        self.device_raw = 0;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
    }

    /// Returns the number of ring texture slots actually allocated (`0..=4`, for external tests to
    /// check rotating allocation).
    pub fn allocated_slot_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Rotates to the next default VRAM texture slot matching the source desktop's
    /// size/format/device (4 consecutive calls return 4 non-aliasing textures).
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
        // SAFETY: `device` is valid, and `dst_desc` is a legal default VRAM texture description.
        unsafe {
            device
                .CreateTexture2D(&dst_desc, None, Some(&mut created))
                .map_err(|err| {
                    AppError::Media(format!(
                        "Failed to create the DXGI ring video memory texture: {err}"
                    ))
                })?;
        }
        let tex = created.ok_or_else(|| {
            AppError::Media("CreateTexture2D returned a null ring video memory texture".to_owned())
        })?;
        self.slots[slot_idx] = Some(tex.clone());
        Ok(tex)
    }

    /// Uploads CPU-rotated BGRA bytes into the current ring slot, keeping the same four-frame
    /// isolation semantics as GPU `CopyResource`.
    ///
    /// Only UNORM/UNORM_SRGB are accepted and `desc.Format` kept as-is; full validation happens
    /// before advancing the cursor, and the caller can reclaim the pooled bytes after the upload.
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
                "CPU upload only supports BGRA8, actual format {:?}",
                desc.Format
            )));
        }
        let row_bytes = (desc.Width as usize)
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("CPU upload BGRA row bytes overflowed".to_owned()))?;
        let stride = src_stride as usize;
        let required = (desc.Height as usize)
            .checked_sub(1)
            .and_then(|last_row| last_row.checked_mul(stride))
            .and_then(|bytes| bytes.checked_add(row_bytes))
            .ok_or_else(|| AppError::Media("Invalid CPU upload BGRA size".to_owned()))?;
        if desc.Width == 0 || desc.Height == 0 || stride < row_bytes || data.len() < required {
            return Err(AppError::Media(format!(
                "Invalid CPU upload BGRA buffer: {}x{}, stride={stride}, len={}, required={required}",
                desc.Width,
                desc.Height,
                data.len()
            )));
        }

        let texture = self.ensure(device, desc)?;
        // SAFETY: the memory layout has been validated, and the target is this device's current
        // ring slot; UpdateSubresource finishes consuming system memory synchronously.
        unsafe {
            let resource: ID3D11Resource = texture.cast().map_err(|err| {
                AppError::Media(format!(
                    "Converting the CPU upload target to Resource failed: {err}"
                ))
            })?;
            context.UpdateSubresource(&resource, 0, None, data.as_ptr().cast(), src_stride, 0);
        }
        Ok(texture)
    }
}

/// Checks whether the externally supplied shared `ID3D11Device` has the same `AdapterLuid` as the
/// target `IDXGIAdapter1`.
pub(crate) fn device_matches_adapter(
    device: &ID3D11Device,
    target_adapter: &IDXGIAdapter1,
) -> bool {
    // SAFETY: only queries read-only descriptors of the DXGI device and adapter to compare
    // `AdapterLuid`.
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

/// Description of the DXGI capture-side `D3D11CreateDevice` flag degradation tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct D3d11CaptureDeviceTier {
    pub label: &'static str,
    pub flags_bits: u32,
    pub requires_video_support: bool,
    pub requires_bgra_support: bool,
}

/// Builds the metadata of a single DXGI capture device creation flag degradation tier.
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

/// Returns the three-tier degradation list for DXGI capture device creation.
pub const fn d3d11_capture_device_creation_tiers() -> &'static [D3d11CaptureDeviceTier] {
    &CAPTURE_DEVICE_TIERS
}

/// Returns the sequence of D3D11 feature level values the DXGI capture device can degrade through.
pub const fn d3d11_capture_feature_level_values() -> &'static [i32] {
    &[0xB100, 0xB000, 0xA100, 0xA000, 0x9300, 0x9100]
}

/// Builds a DXGI Desktop Duplication initialization failure record carrying an optional HRESULT.
fn dup_fail(hresult: Option<i32>, msg: impl Into<String>) -> DxgiDuplicateFailure {
    DxgiDuplicateFailure {
        hresult,
        error: AppError::Media(msg.into()),
    }
}

/// Creates a multithread-protected separate D3D11 capture device on the given DXGI adapter through
/// three flag tiers + the full feature level ladder.
pub(crate) unsafe fn create_adapter_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), DxgiDuplicateFailure> {
    let mut last_failure = None;
    for (idx, tier) in CAPTURE_DEVICE_TIERS.iter().enumerate() {
        let (mut device, mut context, mut fl) = (None, None, D3D_FEATURE_LEVEL::default());
        // SAFETY: passes a valid `IDXGIAdapter1` and a read-only feature level slice to probe the
        // most compatible device combination.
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
                let device = device.ok_or_else(|| dup_fail(None, "No D3D11Device was returned"))?;
                let context =
                    context.ok_or_else(|| dup_fail(None, "No D3D11DeviceContext was returned"))?;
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
                    format!("D3D11CreateDevice failed: {err}"),
                ));
            }
        }
    }
    Err(last_failure.unwrap_or_else(|| dup_fail(None, "None of the D3D11 downgrade tiers matched")))
}
