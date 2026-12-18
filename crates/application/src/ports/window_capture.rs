//! 单应用窗口的宿主本地能力，不参与线缆序列化。
//! @author kongweiguang

use super::media::CapturedFrame;

/// 只允许来自本机发现结果，禁止用对端传入的窗口编号构造。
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
    /// 不把查询失败产生的空身份当成可重复匹配的合法实例。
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
    /// 仅允许视觉关联的无 Owner 浮层，不获得独立流或父窗输入授权。
    WeaklyAssociatedOverlay,
}

/// 外框与客户区统一使用屏幕物理像素，允许副屏负坐标。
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
    #[error("当前平台不支持窗口采集")]
    Unsupported,
    #[error("窗口实例已失效")]
    InvalidTarget,
    #[error("窗口操作失败：{0}")]
    Platform(String),
}

/// 默认帧为 CPU BGRA；适配器可复用相同状态机交付设备本地纹理。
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
    /// 只通知拓扑失效，消费者重新发现，避免信任陈旧的事件句柄。
    fn recv_timeout(
        &self,
        timeout_ms: u32,
    ) -> Result<Option<WindowLifecycleEvent>, WindowCaptureError>;
    /// 输入发生后请求一次短延迟扫描，合并连续拖拽事件。
    fn request_rescan(&self) -> Result<(), WindowCaptureError>;
    /// 显式关闭可向组合根报告超时；重复调用应安全。
    fn shutdown(&mut self) -> Result<(), WindowCaptureError>;
}

pub trait WindowDiscoveryPort: Send + Sync {
    /// 只接受本地确定的应用标识与进程树根，不按标题全局搜索。
    fn enumerate(
        &self,
        app_id: &str,
        root_pid: u32,
    ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError>;
    /// 每次重新读取系统身份，不以旧的发现快照证明存活。
    fn validate(&self, token: &WindowInstanceToken) -> bool;
    /// 实时读取最小化状态；不支持的平台返回 `None`，调用方不得用陈旧快照代替。
    fn is_minimized(&self, _token: &WindowInstanceToken) -> Option<bool> {
        None
    }
    /// 实时校验子窗口是否仍是父窗口的强归属瞬态；默认拒绝，平台必须显式实现。
    fn validate_owned(&self, _parent: &WindowInstanceToken, _child: &WindowInstanceToken) -> bool {
        false
    }
    /// 交付可视觉合成的浮层；是否允许输入由 `validate_owned` 独立实时校验。
    fn owned_popups(
        &self,
        parent: &WindowInstanceToken,
    ) -> Result<Vec<DiscoveredWindow>, WindowCaptureError>;
    /// 订阅对象拥有事件源，释放后不再占用平台钩子。
    fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, WindowCaptureError>;
}

/// 在专属采集线程创建与销毁，避免跨线程迁移平台图形上下文。
pub trait WindowCapturer {
    /// 重新绑定先撤销旧授权，失败后不得继续交付旧目标画面。
    fn attach(&mut self, target: WindowCaptureTarget) -> Result<(), WindowCaptureError>;
    /// 无新帧时只等待给定预算，生命周期变化与平台错误分开表达。
    fn capture_next(&mut self, timeout_ms: u32)
    -> Result<WindowCaptureOutcome, WindowCaptureError>;
    /// 编码器使用补齐后的物理尺寸，未绑定时无尺寸。
    fn current_dimensions(&self) -> Option<(u32, u32)>;
    /// 仅设备本地路径可用时才允许选择硬件直通。
    fn supports_gpu_sharing(&self) -> bool;
    /// 提前释放平台会话，允许随后重新绑定。
    fn detach(&mut self);
}
