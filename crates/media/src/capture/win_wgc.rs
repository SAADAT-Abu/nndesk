//! Only host-authorized single-window capture, holding no desktop capture capability.
//! @author kongweiguang

mod session;
pub use super::win_wgc_d3d::WgcGpuFrame;
use super::{
    win_wgc_d3d::{Device, timestamp},
    win_wgc_popup::{aligned_size, composite, native::*},
};
use nndesk_application::{
    WindowCaptureError as Error, WindowCaptureOutcome as Outcome, WindowCaptureTarget,
    WindowCapturer, WindowDiscoveryPort, WindowInstanceToken,
    ports::media::{CapturedFrame, PixelFormat},
};
use session::Session;
use std::sync::Arc;
use windows::Win32::{
    Foundation::E_ACCESSDENIED,
    Graphics::Direct3D11::ID3D11Device,
    UI::WindowsAndMessaging::{IsIconic, IsWindow},
};

pub struct WinWgcWindowCapturer {
    discovery: Arc<dyn WindowDiscoveryPort>,
    shared: Option<ID3D11Device>,
    target: Option<WindowCaptureTarget>,
    session: Option<Session>,
    printed_size: Option<(u32, u32)>,
}

impl WinWgcWindowCapturer {
    /// The discoverer shares the same app snapshot with the host, injected by the composition root
    /// rather than through a cross-adapter dependency.
    pub fn new(discovery: Arc<dyn WindowDiscoveryPort>, shared: Option<ID3D11Device>) -> Self {
        Self {
            discovery,
            shared,
            target: None,
            session: None,
            printed_size: None,
        }
    }

    /// Identity verification is independent of backend choice, and a stale instance must never
    /// trigger a retried print.
    fn valid(&self, token: &WindowInstanceToken) -> bool {
        token.matches(token)
            && self.discovery.validate(token)
            && unsafe { IsWindow(Some(hwnd(token))) }.as_bool()
    }

    /// The hardware path returns a lease rather than a raw pointer, and the caller should release
    /// it once encoding finishes.
    pub fn capture_next_gpu(&mut self, timeout_ms: u32) -> Result<Outcome<WgcGpuFrame>, Error> {
        let target = self.target.as_ref().ok_or(Error::InvalidTarget)?;
        let token = &target.token;
        if !self.valid(token) || self.session.as_ref().is_some_and(Session::closed) {
            return Ok(Outcome::WindowClosed);
        }
        if unsafe { IsIconic(hwnd(token)) }.as_bool() {
            return Ok(Outcome::WindowMinimized);
        }
        let session = self.session.as_mut().ok_or(Error::Unsupported)?;
        let result = session.next(self.discovery.as_ref(), token, timeout_ms);
        if session.closed() {
            return Ok(Outcome::WindowClosed);
        }
        if unsafe { IsIconic(hwnd(token)) }.as_bool() {
            return Ok(Outcome::WindowMinimized);
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) if error.code() == E_ACCESSDENIED => Outcome::AccessDeniedOrUac,
            Err(error) => {
                tracing::warn!(%error, "窗口设备或帧池需重建");
                Outcome::NeedsRecreate
            }
        };
        if let Outcome::Frame(frame) = &outcome
            && target.include_owned_popups
        {
            let Some(mut parent) = bounds(token, true) else {
                return Ok(Outcome::WindowClosed);
            };
            parent.width = session.size.Width;
            parent.height = session.size.Height;
            overlays(self.discovery.as_ref(), target, parent, |rect, data| {
                session.device.overlay(frame, parent, rect, data);
            })?;
        }
        if session.closed() || !self.discovery.validate(token) {
            return Ok(Outcome::WindowClosed);
        }
        Ok(outcome)
    }

    /// After an initialization failure the only path is printing the original HWND; neither the
    /// target nor popups may read desktop pixels.
    fn printed(&mut self) -> Result<Outcome, Error> {
        let target = self.target.as_ref().ok_or(Error::InvalidTarget)?;
        let token = &target.token;
        if !self.valid(token) {
            return Ok(Outcome::WindowClosed);
        }
        if unsafe { IsIconic(hwnd(token)) }.as_bool() {
            return Ok(Outcome::WindowMinimized);
        }
        let Some((rect, mut data)) = print(self.discovery.as_ref(), token) else {
            return Ok(if self.valid(token) {
                Outcome::AccessDeniedOrUac
            } else {
                Outcome::WindowClosed
            });
        };
        overlays(self.discovery.as_ref(), target, rect, |area, pixels| {
            composite(rect, &mut data, area, pixels);
        })?;
        if !self.valid(token) {
            return Ok(Outcome::WindowClosed);
        }
        self.printed_size = aligned_size(rect.width, rect.height);
        let (width, height) = self.printed_size.ok_or(Error::InvalidTarget)?;
        Ok(cpu_frame(width, height, timestamp(), data))
    }
}

/// display_id carries no local handle; the protocol layer maps window_id separately per session.
fn cpu_frame(width: u32, height: u32, capture_timestamp_us: u64, data: Vec<u8>) -> Outcome {
    Outcome::Frame(CapturedFrame {
        display_id: 0,
        width,
        height,
        stride: width * 4,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us,
        data,
        dirty_rects: Vec::new(),
        cursor: None,
    })
}

impl WindowCapturer for WinWgcWindowCapturer {
    /// Rebinding revokes the old target first, and an initialization failure keeps only the
    /// single-window print capability for the verified target.
    fn attach(&mut self, target: WindowCaptureTarget) -> Result<(), Error> {
        self.detach();
        let token = &target.token;
        if !self.valid(token) {
            return Err(Error::InvalidTarget);
        }
        let session = Session::open(self.discovery.as_ref(), token, self.shared.as_ref());
        if !self.valid(token) {
            return Err(Error::InvalidTarget);
        }
        match session {
            Ok(active) => self.session = Some(active),
            Err(error) => {
                tracing::debug!(%error, "WGC 初始化失败，仅允许目标窗口自行绘制");
                self.printed_size =
                    bounds(token, false).and_then(|rect| aligned_size(rect.width, rect.height));
            }
        }
        self.target = Some(target);
        Ok(())
    }

    /// Software encoding and VRAM encoding share the same composite result, and runtime device
    /// errors must not change the capture target.
    fn capture_next(&mut self, timeout_ms: u32) -> Result<Outcome, Error> {
        if self.session.is_none() {
            return self.printed();
        }
        Ok(match self.capture_next_gpu(timeout_ms)? {
            Outcome::Frame(frame) => {
                let session = self.session.as_mut().ok_or(Error::InvalidTarget)?;
                let data = session
                    .device
                    .read(&frame)
                    .map_err(|error| Error::Platform(error.to_string()))?;
                cpu_frame(frame.width, frame.height, frame.capture_timestamp_us, data)
            }
            Outcome::WindowMinimized => Outcome::WindowMinimized,
            Outcome::WindowClosed => Outcome::WindowClosed,
            Outcome::Timeout => Outcome::Timeout,
            Outcome::AccessDeniedOrUac => Outcome::AccessDeniedOrUac,
            Outcome::NeedsRecreate => Outcome::NeedsRecreate,
        })
    }

    /// The new size is only published after the frame pool reconfiguration finishes, so the encoder
    /// cannot switch early.
    fn current_dimensions(&self) -> Option<(u32, u32)> {
        self.session
            .as_ref()
            .map(|session| session.device.dimensions)
            .or(self.printed_size)
    }

    /// Single-window printing does not claim a VRAM sharing capability.
    fn supports_gpu_sharing(&self) -> bool {
        self.session.is_some()
    }

    /// Releases the session and event callbacks, also clearing the old target's fallback state.
    fn detach(&mut self) {
        self.session = None;
        self.target = None;
        self.printed_size = None;
    }
}
