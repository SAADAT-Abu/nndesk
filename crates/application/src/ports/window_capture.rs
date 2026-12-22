//! Host-local capability of a standalone app window; not serialized on the wire.
//! @author kongweiguang

use super::media::CapturedFrame;

/// Only allowed to come from local discovery results, never built from a window ID sent by the
/// peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NativeWindowHandle(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WindowInstanceToken {
    pub handle: NativeWindowHandle,
    pub pid: u32,
    pub process_create_time_100ns: u64,
    pub class_name: String,
}

impl WindowInstanceToken {
    /// An empty identity produced by a failed query is not treated as a legitimate instance that
    /// can be matched again.
    pub fn matches(&self, live: &Self) -> bool {
        self.handle.0 != 0
            && self.pid != 0
            && self.process_create_time_100ns != 0
            && !self.class_name.is_empty()
            && self == live
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveredWindowKind {
    Main,
    Secondary,
    ModalDialog,
    TransientPopup,
    /// Only ownerless overlays associated visually are allowed; they get no separate stream and no
    /// parent window input authorization.
    WeaklyAssociatedOverlay,
}

/// Frame and client area both use physical screen pixels, allowing negative coordinates on
/// secondary displays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredWindowRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredWindow {
    pub window_id: u64,
    pub parent_window_id: Option<u64>,
    pub token: WindowInstanceToken,
    pub app_id: String,
    pub title: String,
    pub kind: DiscoveredWindowKind,
    pub rect: DiscoveredWindowRect,
    pub client_rect: DiscoveredWindowRect,
    pub dpi_scale_percent: u16,
    pub minimized: bool,
    pub maximized: bool,
    pub focused: bool,
    pub z_order: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowCaptureTarget {
    pub token: WindowInstanceToken,
    pub include_owned_popups: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum WindowCaptureError {
    #[error("This platform does not support window capture")]
    Unsupported,
    #[error("The window instance is no longer valid")]
    InvalidTarget,
    #[error("Window operation failed: {0}")]
    Platform(String),
}

/// The default frame is CPU BGRA; adapters may reuse the same state machine to deliver device-local
/// textures.
#[derive(Debug)]
pub enum WindowCaptureOutcome<Frame = CapturedFrame> {
    Frame(Frame),
    Timeout,
    WindowMinimized,
    WindowClosed,
    AccessDeniedOrUac,
    NeedsRecreate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLifecycleEvent {
    Changed,
    Calibration,
}

pub trait WindowLifecycleSubscription: Send {
    /// Only notifies topology invalidation; consumers rediscover, avoiding trusting stale event
    /// handles.
    fn recv_timeout(
        &self,
        timeout_ms: u32,
    ) -> Result<Option<WindowLifecycleEvent>, WindowCaptureError>;
    /// After input, requests one short-delay scan, coalescing consecutive drag events.
    fn request_rescan(&self) -> Result<(), WindowCaptureError>;
    /// Explicit close may report a timeout to the composition root; repeated calls should be safe.
    fn shutdown(&mut self) -> Result<(), WindowCaptureError>;
}

pub trait WindowDiscoveryPort: Send + Sync {
    /// Only accepts locally determined app identifiers and process tree roots, never searching
    /// globally by title.
    fn enumerate(
        &self,
        app_id: &str,
        root_pid: u32,
    ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError>;
    /// Rereads the system identity every time, never proving liveness from an old discovery
    /// snapshot.
    fn validate(&self, token: &WindowInstanceToken) -> bool;
    /// Reads the minimized state live; unsupported platforms return `None`, and callers must not
    /// substitute a stale snapshot.
    fn is_minimized(&self, _token: &WindowInstanceToken) -> Option<bool> {
        None
    }
    /// Validates live whether a child window is still a strongly owned transient of the parent;
    /// refused by default, and platforms must implement it explicitly.
    fn validate_owned(&self, _parent: &WindowInstanceToken, _child: &WindowInstanceToken) -> bool {
        false
    }
    /// Delivers overlays that can be composited visually; whether input is allowed is validated
    /// independently and live by `validate_owned`.
    fn owned_popups(
        &self,
        parent: &WindowInstanceToken,
    ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError>;
    /// The subscription object owns the event source and stops occupying platform hooks once
    /// released.
    fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, WindowCaptureError>;
}

/// Created and destroyed on the dedicated capture thread, avoiding migrating platform graphics
/// contexts across threads.
pub trait WindowCapturer {
    /// A rebind revokes the old authorization first; after a failure, old target frames must no
    /// longer be delivered.
    fn attach(&mut self, target: WindowCaptureTarget) -> Result<(), WindowCaptureError>;
    /// With no new frame it only waits for the given budget; lifecycle changes and platform errors
    /// are expressed separately.
    fn capture_next(&mut self, timeout_ms: u32)
    -> Result<WindowCaptureOutcome, WindowCaptureError>;
    /// The encoder uses the padded physical size; there is no size when unbound.
    fn current_dimensions(&self) -> Option<(u32, u32)>;
    /// Hardware passthrough may only be chosen when the device-local path is available.
    fn supports_gpu_sharing(&self) -> bool;
    /// Releases the platform session early, allowing a later rebind.
    fn detach(&mut self);
}
