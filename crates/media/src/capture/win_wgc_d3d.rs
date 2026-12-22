//! WGC device bridging, four-slot VRAM leases and on-demand CPU readback.
//! @author kongweiguang

use super::win_wgc_popup::{aligned_size, clip};
use nndesk_application::DiscoveredWindowRect as Rect;
use std::sync::Arc;
use windows::{
    Graphics::{Capture::Direct3D11CaptureFrame, DirectX::Direct3D11::IDirect3DDevice, SizeInt32},
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                IDXGIDevice,
            },
        },
        System::WinRT::Direct3D11::{
            CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
        },
    },
    core::{Interface, Result},
};

/// The whole lease is kept until encoding finishes; copying only the raw texture pointer and then
/// releasing the slot is forbidden.
pub struct WgcGpuFrame {
    texture: Arc<ID3D11Texture2D>,
    pub width: u32,
    pub height: u32,
    pub capture_timestamp_us: u64,
}

impl WgcGpuFrame {
    /// Lent to a same-device encoder, and while the frame is held the ring buffer will not
    /// overwrite that slot.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

struct Slot {
    texture: Arc<ID3D11Texture2D>,
    view: ID3D11RenderTargetView,
}

pub(super) struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub runtime: IDirect3DDevice,
    slots: Vec<Slot>,
    next: usize,
    staging: Option<ID3D11Texture2D>,
    pub dimensions: (u32, u32),
}

impl Device {
    /// Prefers reusing the encode device; the free-threaded frame pool requires the immediate
    /// context to support multithread protection.
    pub fn new(shared: Option<&ID3D11Device>, size: SizeInt32) -> Result<Self> {
        unsafe {
            let device = if let Some(device) = shared {
                device.clone()
            } else {
                let mut created = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut created),
                    None,
                    None,
                )?;
                created.ok_or(E_FAIL)?
            };
            if device.GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED.0 != 0 {
                return Err(E_INVALIDARG.into());
            }
            let context = device.GetImmediateContext()?;
            let protection: ID3D11Multithread = context.cast()?;
            let _ = protection.SetMultithreadProtected(true);
            let runtime =
                CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let mut bridge = Self {
                device,
                context,
                runtime,
                slots: Vec::new(),
                next: 0,
                staging: None,
                dimensions: (0, 0),
            };
            bridge.resize(size)?;
            Ok(bridge)
        }
    }

    /// The old ring is only replaced after the new ring is fully created, and textures still held
    /// by the encoder survive independently.
    pub fn resize(&mut self, size: SizeInt32) -> Result<()> {
        let dimensions = aligned_size(size.Width, size.Height).ok_or(E_INVALIDARG)?;
        if self.dimensions == dimensions {
            return Ok(());
        }
        let mut slots = Vec::with_capacity(4);
        for _ in 0..4 {
            let texture = self.create_texture(dimensions, false)?;
            let mut view = None;
            unsafe {
                self.device
                    .CreateRenderTargetView(&texture, None, Some(&mut view))?;
            }
            slots.push(Slot {
                texture: Arc::new(texture),
                view: view.ok_or(E_FAIL)?,
            });
        }
        self.slots = slots;
        self.staging = None;
        self.dimensions = dimensions;
        self.next = 0;
        Ok(())
    }

    /// CPU read access is only given to staging textures, while the encode ring keeps DEFAULT with
    /// SRV/RTV bindings.
    fn create_texture(
        &self,
        (width, height): (u32, u32),
        staging: bool,
    ) -> Result<ID3D11Texture2D> {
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
            Usage: if staging {
                D3D11_USAGE_STAGING
            } else {
                D3D11_USAGE_DEFAULT
            },
            BindFlags: if staging {
                0
            } else {
                (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32
            },
            CPUAccessFlags: if staging {
                D3D11_CPU_ACCESS_READ.0 as u32
            } else {
                0
            },
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?;
        }
        texture.ok_or_else(|| E_FAIL.into())
    }

    /// The surface size during reconfiguration is not trusted; it is cleared first and only the
    /// valid region copied, skipping every busy slot.
    pub fn copy(
        &mut self,
        frame: &Direct3D11CaptureFrame,
        size: SizeInt32,
    ) -> Result<Option<WgcGpuFrame>> {
        let Some(index) = (0..4)
            .map(|step| (self.next + step) % 4)
            .find(|index| Arc::strong_count(&self.slots[*index].texture) == 1)
        else {
            return Ok(None);
        };
        let slot = &self.slots[index];
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let (width, height) = self.dimensions;
        unsafe {
            let source: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&mut desc);
            let region = D3D11_BOX {
                right: size.Width as u32,
                bottom: size.Height as u32,
                back: 1,
                ..Default::default()
            };
            if region.right > desc.Width.min(width)
                || region.bottom > desc.Height.min(height)
                || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            {
                return Err(E_INVALIDARG.into());
            }
            self.context.ClearRenderTargetView(&slot.view, &[0.0; 4]);
            self.context.CopySubresourceRegion(
                slot.texture.as_ref(),
                0,
                0,
                0,
                0,
                &source,
                0,
                Some(&region),
            );
        }
        self.next = (index + 1) % 4;
        Ok(Some(WgcGpuFrame {
            texture: slot.texture.clone(),
            width,
            height,
            capture_timestamp_us: timestamp(),
        }))
    }

    /// Only the clipped popup pixels are uploaded, without pulling the parent window back into
    /// system memory.
    pub fn overlay(&self, frame: &WgcGpuFrame, parent: Rect, popup: Rect, data: &[u8]) {
        let Some(patch) = clip(parent, popup) else {
            return;
        };
        if patch.offset + ((patch.height - 1) * patch.pitch + patch.width * 4) as usize > data.len()
        {
            return;
        }
        let region = D3D11_BOX {
            left: patch.left,
            top: patch.top,
            right: patch.left + patch.width,
            bottom: patch.top + patch.height,
            front: 0,
            back: 1,
        };
        unsafe {
            self.context.UpdateSubresource(
                frame.texture(),
                0,
                Some(&region),
                data[patch.offset..].as_ptr().cast(),
                patch.pitch,
                0,
            );
        }
    }

    /// Staging is only allocated when software encoding is requested; the mapped span may include
    /// driver padding.
    pub fn read(&mut self, frame: &WgcGpuFrame) -> Result<Vec<u8>> {
        if self.staging.is_none() {
            self.staging = Some(self.create_texture(self.dimensions, true)?);
        }
        let staging = self.staging.as_ref().ok_or(E_FAIL)?;
        let stride = (frame.width * 4) as usize;
        let mut data = vec![0; stride * frame.height as usize];
        unsafe {
            self.context.CopyResource(staging, frame.texture());
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let valid = !mapped.pData.is_null() && mapped.RowPitch >= frame.width * 4;
            if valid {
                for (line, row) in data.chunks_exact_mut(stride).enumerate() {
                    let source = mapped
                        .pData
                        .cast::<u8>()
                        .add(line * mapped.RowPitch as usize);
                    std::ptr::copy_nonoverlapping(source, row.as_mut_ptr(), stride);
                }
            }
            self.context.Unmap(staging, 0);
            if !valid {
                return Err(E_FAIL.into());
            }
        }
        Ok(data)
    }
}

/// Uses Unix microsecond timestamps, consistent with the existing media frames.
pub(super) fn timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}
