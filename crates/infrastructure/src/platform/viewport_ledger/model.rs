//! 视口账本的纯数据模型：窗口矩形、落盘记录、所有权交接标记与时间/阈值配置。
//!
//! 所有类型均可 `serde` 序列化，账本文件即这些类型的 JSON 形态；时间一律为调用方注入的毫秒时间戳。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// 账本文件 schema 版本；读到更高版本时拒绝覆盖，避免降级破坏新版本写入的数据。
pub const LEDGER_SCHEMA_VERSION: u32 = 1;
/// Windows 物理像素下判定「用户手动改过窗口尺寸」的漂移阈值。
pub const WINDOWS_DRIFT_THRESHOLD: i32 = 36;
/// macOS 点（pt）下判定「用户手动改过窗口尺寸」的漂移阈值。
pub const MACOS_DRIFT_THRESHOLD: i32 = 28;
/// 切换目标窗口后，旧窗口延迟还原的防抖时长，避免来回切窗造成闪烁。
pub const SWITCH_RESTORE_DEBOUNCE_MS: u64 = 1_500;
/// 断网（控制端掉线）后的默认宽限期，期内重连则不还原。
pub const DEFAULT_DISCONNECT_GRACE_MS: u64 = 15_000;
/// 宽限期上限，防止上层传入超大值导致窗口长期无法还原。
pub const MAX_DISCONNECT_GRACE_MS: u64 = 120_000;
/// 宽限期不超过该值视为「立即还原」，与参考实现保持一致。
pub const IMMEDIATE_RESTORE_GRACE_MS: u64 = 50;
/// 服务态/用户态交接的默认有效期；超时未被接手则按崩溃残留自愈。
pub const DEFAULT_HANDOFF_TTL_MS: u64 = 10_000;
/// 字号步数下限（Ctrl+- 次数）。
pub const ZOOM_STEP_MIN: i32 = -4;
/// 字号步数上限（Ctrl++ 次数）。
pub const ZOOM_STEP_MAX: i32 = 8;

/// 屏幕坐标系下的窗口矩形（Windows 为物理像素，macOS 为全局点坐标，左上角为原点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl WindowRect {
    /// 构造矩形；不做符号校验，非法尺寸由各后端在落地前钳制。
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// 后端读到的窗口即时状态；`pid` 用于识别窗口句柄被系统复用给其他进程的情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowState {
    pub pid: u32,
    pub rect: WindowRect,
    pub maximized: bool,
    pub minimized: bool,
}

/// 账本持有者类型：用户态 Worker 与 Windows 服务态宿主互相交接。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnerKind {
    /// 登录用户会话内的 Worker 进程。
    UserWorker,
    /// Windows `LocalSystem` 服务态宿主（`HostServiceTakeover`）。
    HostService,
}

/// 账本持有者身份：`instance` 区分同类型的不同进程（如 pid 或启动 nonce）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerOwner {
    pub kind: OwnerKind,
    pub instance: String,
}

impl LedgerOwner {
    /// 构造持有者身份。
    pub fn new(kind: OwnerKind, instance: impl Into<String>) -> Self {
        Self {
            kind,
            instance: instance.into(),
        }
    }
}

/// 进行中的所有权交接标记：写入后旧持有者冻结，只允许 `to` 类型的新持有者接手。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffMark {
    pub from: LedgerOwner,
    pub to: OwnerKind,
    pub deadline_ms: u64,
}

/// 单个被原地改动窗口的 Write-Ahead 记录，字段语义对齐参考实现的 `PlacedWin32WindowRecord`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedWindowRecord {
    #[serde(default)]
    pub app_identity: Option<(u64, String)>,
    pub window_id: u64,
    pub pid: u32,
    /// 改动前的窗口矩形（若改动前是最大化/最小化，会在还原为普通态后刷新为普通态矩形）。
    pub original_rect: WindowRect,
    pub was_maximized: bool,
    pub was_minimized: bool,
    /// 已向窗口注入的字号步数（Ctrl++ 为正），还原时反向注入。
    pub applied_zoom_steps: i32,
    pub placed_width: i32,
    pub placed_height: i32,
    #[serde(default)]
    pub placed_x: i32,
    #[serde(default)]
    pub placed_y: i32,
    /// 旧账本没有坐标，不能把缺失误判为位于屏幕原点。
    #[serde(default)]
    pub has_placed_position: bool,
    /// 是否已经完成过一次尺寸落位；未落位时不做漂移判断。
    pub has_placed_geometry: bool,
    /// 用户手动改动窗口后置位，此后账本不再接管该窗口的几何。
    pub user_overridden: bool,
    pub recorded_at_ms: u64,
    pub updated_at_ms: u64,
}

/// 账本落盘形态：持有者 + epoch 用于交接防闪回，`records` 为空时文件会被删除。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerFile {
    pub schema_version: u32,
    pub owner: LedgerOwner,
    pub epoch: u64,
    pub handoff: Option<HandoffMark>,
    pub updated_at_ms: u64,
    pub records: Vec<PlacedWindowRecord>,
}

/// 账本时间与阈值配置；各值均可由上层按产品策略覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerConfig {
    pub drift_threshold: i32,
    pub switch_debounce_ms: u64,
    pub default_grace_ms: u64,
}

impl LedgerConfig {
    /// Windows 默认配置（漂移阈值 36px）。
    pub const fn for_windows() -> Self {
        Self {
            drift_threshold: WINDOWS_DRIFT_THRESHOLD,
            switch_debounce_ms: SWITCH_RESTORE_DEBOUNCE_MS,
            default_grace_ms: DEFAULT_DISCONNECT_GRACE_MS,
        }
    }

    /// macOS 默认配置（漂移阈值 28pt）。
    pub const fn for_macos() -> Self {
        Self {
            drift_threshold: MACOS_DRIFT_THRESHOLD,
            switch_debounce_ms: SWITCH_RESTORE_DEBOUNCE_MS,
            default_grace_ms: DEFAULT_DISCONNECT_GRACE_MS,
        }
    }

    /// 按编译目标选择默认配置：macOS 用 28pt，其余平台沿用 Windows 的 36px。
    pub const fn for_current_platform() -> Self {
        if cfg!(target_os = "macos") {
            Self::for_macos()
        } else {
            Self::for_windows()
        }
    }
}

/// 判断窗口当前尺寸相对账本记录的落位尺寸是否漂移超过阈值（说明用户手动调整过）。
///
/// 仅在已落位时有意义；阈值为严格大于，恰好等于阈值不算漂移，与参考实现一致。
/// 旧记录仍校验尺寸；新记录还尊重用户平移，负屏坐标用无符号差值防溢出。
pub fn exceeds_drift(record: &PlacedWindowRecord, live: WindowRect, threshold: i32) -> bool {
    let limit = threshold.max(0) as u32;
    record.has_placed_geometry
        && (live.width.abs_diff(record.placed_width) > limit
            || live.height.abs_diff(record.placed_height) > limit
            || (record.has_placed_position
                && (live.x.abs_diff(record.placed_x) > limit
                    || live.y.abs_diff(record.placed_y) > limit)))
}
