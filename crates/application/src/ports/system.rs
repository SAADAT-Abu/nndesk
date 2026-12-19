//! 操作系统外围交互端口 Trait：剪贴板、Wake-on-LAN、平台权限探针、宿主机电源控制、开机自启与防休眠。
//!
//! @author kongweiguang

use nndesk_domain::{PrivacyScreenMode, WakeOnLanConfig};
pub use nndesk_protocol::{
    AppCatalogEntryV2, ClipboardPayload, ControlMessage, DisplayModeDescriptor,
    HostPlatformCapabilities, InstalledAppDescriptor, MobileViewportFitParams, RemotePowerAction,
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// 标识使用启动入口而非易变的进程、标题或快捷方式目标，旧协议两端也能独立重建。
pub fn stable_app_id(path: &str) -> String {
    let normalized = path.trim().replace('/', "\\").to_lowercase();
    let identity = normalized
        .strip_prefix(r"\\?\unc\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| normalized.trim_start_matches(r"\\?\").to_owned());
    blake3::hash(identity.as_bytes()).to_hex()[..32].to_owned()
}

/// 应用层目录保留完整 V2 信息，稳定标识不依赖对端协议扩展。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAppCatalogEntry {
    pub app_id: String,
    pub name: String,
    pub english_name: Option<String>,
    pub executable_path: String,
    pub icon_key: Option<String>,
    pub is_running: bool,
    pub window_titles: Vec<String>,
}

impl From<AppCatalogEntryV2> for RemoteAppCatalogEntry {
    /// 兼容没有 app_id 的原始 V2 消息，完整保留窗口信息。
    fn from(app: AppCatalogEntryV2) -> Self {
        Self {
            app_id: stable_app_id(&app.executable_path),
            name: app.name,
            english_name: app.english_name,
            executable_path: app.executable_path,
            icon_key: app.icon_key,
            is_running: app.is_running,
            window_titles: app.window_titles,
        }
    }
}

impl From<InstalledAppDescriptor> for RemoteAppCatalogEntry {
    /// 旧端仅提供基础描述符，缺失运行信息时不伪造窗口。
    fn from(app: InstalledAppDescriptor) -> Self {
        AppCatalogEntryV2 {
            name: app.name,
            executable_path: app.executable_path,
            icon_key: app.icon_key,
            ..Default::default()
        }
        .into()
    }
}

impl From<RemoteAppCatalogEntry> for InstalledAppDescriptor {
    /// 降维仅用于旧界面的展示副本，不修改 V2 缓存。
    fn from(app: RemoteAppCatalogEntry) -> Self {
        Self {
            name: app.name,
            executable_path: app.executable_path,
            icon_key: app.icon_key,
        }
    }
}

/// 单项操作系统权限的授权状态（适配 macOS TCC、Linux Portal/uinput 与 Windows UIPI）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PermissionStatus {
    Granted,
    Denied,
    #[default]
    NotDetermined,
    Unsupported,
}

/// 宿主机跨平台权限巡检快照，供 UI 与被控端 `HostInfo` 如实通告缺失权限及引导文案。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlatformPermissionState {
    pub screen_capture: PermissionStatus,
    pub input_injection: PermissionStatus,
    pub audio_capture: PermissionStatus,
    pub missing_permissions: Vec<String>,
    pub guidance: Option<String>,
}

impl PlatformPermissionState {
    /// 判断被控端核心采屏与输入注入权限是否已全部就绪。
    pub fn is_ready_for_host(&self) -> bool {
        self.screen_capture == PermissionStatus::Granted
            && self.input_injection == PermissionStatus::Granted
            && self.missing_permissions.is_empty()
    }
}

/// 平台权限检测与系统设置跳转端口（由 `nndesk-infrastructure` 按 OS 实现）。
pub trait PlatformPermissionPort: Send + Sync {
    /// 非阻塞检测当前进程的采屏、键鼠注入与系统音频权限状态。
    fn check_permissions(&self) -> PlatformPermissionState;

    /// 主动触发系统权限申请流程（如 macOS 录屏/辅助功能弹窗），返回最新状态。
    fn request_missing_permissions(&self) -> Result<PlatformPermissionState, AppError>;

    /// 打开对应权限的系统设置面板，方便用户手动授权（默认空实现）。
    fn open_permission_settings(&self, _permission: &str) -> Result<(), AppError> {
        Ok(())
    }
}

/// 被控端宿主机电源、隐私屏、输入锁定与外放静音控制端口。
pub trait HostPowerControlPort: Send + Sync {
    /// 声明当前宿主平台真实支持的系统控制能力与缺失权限，杜绝假开关。
    fn capabilities(&self) -> HostPlatformCapabilities;

    /// 执行锁屏、注销、重启、关机或发送安全组合键动作。
    fn execute_power_action(&self, action: RemotePowerAction) -> Result<(), AppError>;

    /// 开关被控端隐私黑屏保护。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), AppError>;

    /// 开关被控端本地键鼠物理输入锁定。
    fn set_input_locked(&self, locked: bool) -> Result<(), AppError>;

    /// 按会话归属切换物理键鼠锁定，默认委托无所属接口保持既有实现兼容。
    fn set_input_locked_for_owner(&self, locked: bool, _owner: &str) -> Result<(), AppError> {
        self.set_input_locked(locked)
    }

    /// 带显式代次票据的归属物理输入锁切换：平台真正产生 OS 副作用前必须调用 `ticket.check()`。
    fn set_input_locked_for_owner_with_ticket(
        &self,
        locked: bool,
        owner: &str,
        ticket: &crate::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        self.set_input_locked_for_owner(locked, owner)
    }

    /// 无条件解除全部物理键鼠锁定责任（紧急退出与进程退出兜底）。
    fn force_release_input_lock(&self) -> Result<(), AppError> {
        self.set_input_locked(false)
    }

    /// 返回底层实际生效的隐私屏模式（用于真实状态回传而非盲信请求目标）。
    fn effective_privacy_mode(&self) -> PrivacyScreenMode {
        PrivacyScreenMode::Off
    }

    /// 返回隐私屏资源是否仍处于待恢复状态（开启超时、撤权或恢复失败）。
    fn privacy_recovery_pending(&self) -> bool {
        false
    }

    /// 返回物理键鼠锁当前是否仍实际持有。
    fn input_lock_held(&self) -> bool {
        false
    }

    /// 返回指定会话 owner 是否仍实际持有物理键鼠锁（默认回退全局查询以兼容旧实现）。
    fn input_lock_held_for_owner(&self, _owner: &str) -> bool {
        self.input_lock_held()
    }

    /// 返回物理输入锁是否处于未确认解除/恢复失败状态。
    fn input_lock_recovery_pending(&self) -> bool {
        false
    }

    /// 返回指定会话 owner 自身是否仍有输入锁解除失败待恢复责任（默认回退全局查询以兼容旧实现）。
    fn input_lock_recovery_pending_for_owner(&self, _owner: &str) -> bool {
        self.input_lock_recovery_pending()
    }

    /// 按实际资源账本兜底清理仍残留的隐私屏与物理输入锁（忽略会话层布尔标记）。
    fn reconcile_security_resources(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// 开关被控端物理扬声器静音（不影响主控端收听静音）。
    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError>;

    /// 精细切换被控端防窥模式（默认回退至 `set_privacy_screen` 以兼容现有实现与测试替身）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.set_privacy_screen(mode != PrivacyScreenMode::Off)
    }

    /// 带显式代次票据的防窥模式切换，平台副作用前校验当前代次。
    fn set_privacy_mode_with_ticket(
        &self,
        mode: PrivacyScreenMode,
        ticket: &crate::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        self.set_privacy_mode(mode)
    }

    /// 带显式代次票据的旧式开关兼容入口，平台副作用前校验当前代次。
    fn set_privacy_screen_with_ticket(
        &self,
        enabled: bool,
        ticket: &crate::SecurityCommandTicket,
    ) -> Result<(), AppError> {
        ticket.check()?;
        self.set_privacy_screen(enabled)
    }

    /// 断线时签发绑定 owner 的条件释放票据，经平台串行锁与真正 OS 关闭前的再次校验原子释放隐私屏；
    /// 仅当其他 owner 已真正提交 OS 副作用接管当前归属时拒绝旧票据并幂等跳过，未提交注册不得阻断释放。
    fn release_privacy_for_owner(&self, owner: &str) -> Result<(), AppError> {
        let ticket = crate::SecurityCommandTicket::conditional_privacy_release(owner);
        match self.set_privacy_mode_with_ticket(PrivacyScreenMode::Off, &ticket) {
            Ok(()) => Ok(()),
            Err(_) if ticket.is_conditional_privacy_release_skipped() => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// 断开会话时恢复被控端会前扬声器静音状态（若会前本就静音则保持静音，而非盲目取消静音）。
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.set_host_audio_muted(false)
    }

    /// 用户选择「断开后不恢复远端声音设置」时，显式放弃已保存的音频基线快照，
    /// 防止平台适配器 `Drop` 安全兜底反向取消用户刻意保留的静音态（默认无快照实现为空操作）。
    fn discard_saved_audio_state(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// 查询被控端指定显示器支持的可选分辨率与刷新率档位。
    fn list_display_modes(&self, _display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(Vec::new())
    }

    /// 调整被控端指定显示器的分辨率与刷新率（断开时应可恢复）。
    fn set_display_mode(
        &self,
        _display_id: u16,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "当前平台暂不支持动态切换显示器分辨率".to_owned(),
        ))
    }

    /// 调整被控端指定显示器的系统 DPI 缩放比例（如 100/125/150/175/200）。
    fn set_display_scale(&self, _display_id: u16, _scale_percent: u16) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "当前平台暂不支持远程修改系统缩放比例".to_owned(),
        ))
    }

    /// 恢复本次会话期间修改过的物理显示器分辨率或缩放比例。
    fn restore_display_settings(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// 枚举被控端已安装的常用桌面应用列表，供控制端“快速启动”挑选。
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(Vec::new())
    }

    /// 图标按需提取，未实现的平台不在目录枚举中生成占位图片。
    fn extract_app_icon_png(&self, _executable_path: &str) -> Result<Option<Vec<u8>>, AppError> {
        Ok(None)
    }

    /// 在被控端当前交互桌面启动指定的快速启动应用。
    fn launch_remote_app(
        &self,
        _name: &str,
        _executable_path: &str,
        _args: &[String],
    ) -> Result<(), AppError> {
        Err(AppError::InvalidState(
            "当前平台暂不支持远程快速启动应用".to_owned(),
        ))
    }

    /// 枚举增强应用目录 V2（含英文名、运行态与可见顶层窗口标题）；默认回退转换 `list_installed_apps` 以保持既有实现零破坏兼容。
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Ok(self
            .list_installed_apps()?
            .into_iter()
            .map(|app| AppCatalogEntryV2 {
                name: app.name,
                english_name: None,
                executable_path: app.executable_path,
                icon_key: app.icon_key,
                is_running: false,
                window_titles: Vec::new(),
            })
            .collect())
    }

    /// 仅具备同一启动校验规则的平台可提供独立目录，默认拒绝以免误宣告兼容。
    fn list_standalone_apps(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Err(AppError::InvalidState("当前平台不支持单应用目录".into()))
    }

    /// 执行或还原移动端画布活动窗口就地自适应（默认返回未启用，由具备 Write-Ahead 窗口账本的桌面平台覆写）。
    fn apply_mobile_viewport_fit(
        &self,
        _params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        Ok(MobileViewportFitOutcome {
            active: false,
            user_overridden: false,
            detail: Some("当前被控端平台暂不支持活动窗口就地自适应".to_owned()),
        })
    }
}

/// 被控端执行活动窗口就地自适应的结果回执值对象。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MobileViewportFitOutcome {
    pub active: bool,
    pub user_overridden: bool,
    pub detail: Option<String>,
}

impl MobileViewportFitOutcome {
    /// 转换为线缆回执 `ControlMessage::MobileViewportFitAck`。
    pub fn into_ack_message(self) -> ControlMessage {
        ControlMessage::MobileViewportFitAck {
            active: self.active,
            user_overridden: self.user_overridden,
            detail: self.detail,
        }
    }
}

/// 极简平台输入锁线程执行端口：由组合根把 `SendInput` 专用输入线程能力注入物理输入锁服务，
/// 确保 Win32 `BlockInput(TRUE/FALSE)` 与 `SendInput` 始终在同一 OS 线程执行。
pub trait PlatformInputLockExecutor: Send + Sync {
    /// 在专用输入线程上同步执行一个闭包并返回结果。
    fn execute_on_input_thread(
        &self,
        task: Box<dyn FnOnce() -> Result<(), AppError> + Send>,
    ) -> Result<(), AppError>;
}

/// 开机自启配置端口（Windows Registry/Task、macOS LaunchAgent、Linux XDG Autostart / systemd）。
pub trait AutoStartPort: Send + Sync {
    /// 查询当前是否已启用随系统登录自动启动。
    fn is_enabled(&self) -> Result<bool, AppError>;

    /// 开启或关闭随系统登录自动启动。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError>;
}

/// 防系统休眠 / 锁屏抑制端口（Windows `SetThreadExecutionState`、macOS `IOPMAssertion`、Linux `org.freedesktop.ScreenSaver`）。
pub trait SleepInhibitPort: Send + Sync {
    /// 设置是否抑制宿主机自动休眠与息屏，并附带可供操作系统展示的中文/可读原因。
    fn set_inhibited(&self, inhibited: bool, reason: &str) -> Result<(), AppError>;

    /// 返回当前是否处于防休眠抑制状态。
    fn is_inhibited(&self) -> bool;
}

/// 系统剪贴板读写端口（由 `nndesk-infrastructure` 通过 `arboard` 实现）。
#[async_trait::async_trait]
pub trait ClipboardPort: Send + Sync {
    /// 查询底层操作系统剪贴板单调变更序列号（Windows `GetClipboardSequenceNumber` /
    /// macOS `NSPasteboard.changeCount`）；返回 `None` 表示当前平台或测试后端不支持序列号快路径。
    ///
    /// 设计原因：由每个并发会话轮询泵各自持有 `last_polled_seq`，避免在共享单实例 `ClipboardPort` 内
    /// 全局消费序列号导致先触发的会话饿死其余并发会话的剪贴板同步。
    fn change_sequence(&self) -> Option<u64> {
        None
    }

    /// 读取本机当前剪贴板文本或 PNG 图像（仅执行共享远端回环抑制，不做共享本地去重以免饿死多会话），
    /// 无支持内容或命中远端回环时返回 `Ok(None)`。
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError>;

    /// 面向单消费者轮询的增量读取：优先依据操作系统剪贴板序列号在无变更时直接返回 `Ok(None)`；
    /// 多会话并发共享同一实例时应结合 `change_sequence()` 与 `read()` 在各会话循环内独立维护游标。
    async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        self.read().await
    }

    /// 将远端同步的剪贴板内容写入本机剪贴板。
    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError>;

    /// 在指定写盘令牌栅栏下写入本机剪贴板；返回 `false` 表示会话已退役而主动放弃。
    ///
    /// 设计原因：阻塞式 OS 剪贴板写无法被异步取消中断，已取消会话的迟到写入不得覆盖新会话内容。
    /// 默认实现不启用栅栏，仅平台层（`SystemClipboardPort`）真正具备令牌能力时覆写。
    async fn write_fenced(&self, payload: &ClipboardPayload, token: u64) -> Result<bool, AppError> {
        let _ = token;
        self.write(payload).await.map(|()| true)
    }
}

/// 局域网魔术包（Wake-on-LAN）发送端口。
#[async_trait::async_trait]
pub trait WakeOnLanPort: Send + Sync {
    /// 校验配置并向目标广播地址发送 102 字节 WoL 魔术包。
    async fn send_magic_packet(&self, config: &WakeOnLanConfig) -> Result<(), AppError>;
}
