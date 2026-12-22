//! 桌面端组合根窗口命令枚举、基础状态访问器与鉴权/主屏辅助推导（`runtime` 子模块）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, Weak, atomic::Ordering},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::{
    AppError, AssistAuthMode as AppAssistAuthMode, AuthMethod, is_placeholder_device_name,
    ports::{
        media::{DisplayInfo, VirtualDisplaySpec},
        storage::{AppSettings, DeviceRepository, SettingsStore, ThemePreference},
        transport::{LanDiscovery, TransportEndpoint},
    },
};
use nndesk_domain::{Device, DeviceId, DeviceOs, EndpointIdentity, SessionId};
use nndesk_ui::{AssistAuthMode as UiAssistAuthMode, UiAppBridge};
use tracing::warn;

use super::DesktopRuntime;
use crate::{
    device_hygiene::{extract_local_physical_unicast_ips, is_ghost_local_device},
    shared_peer::current_device_os,
    ui_bridge::DesktopUiBridge,
    viewer_session::LiveViewerSession,
};

/// 待按提交顺序串行落盘的核心设置任务；在 GUI 主线程同步入队以保证严格 FIFO 顺序。
pub(crate) struct PendingSettingsSave {
    pub(crate) draft: AppSettings,
    pub(crate) expected_revision: u64,
    pub(crate) prev_launch_on_startup: bool,
}

/// 判断本机是否应对外广播 mDNS：发现开关除了用于发现功能，还直接门控对外广播；关闭时只停止广播，
/// 已附着的被动发现会话继续保留。外部接入关闭或服务委派时也必须停止广播（隔离测试显式禁用整个网络发现的路径例外）。
pub const fn should_advertise_lan(
    enable_lan_discovery: bool,
    allow_incoming: bool,
    service_delegated: bool,
) -> bool {
    enable_lan_discovery && allow_incoming && !service_delegated
}

/// 冷启动时在 `attach_to_transport` 已建立的 `advertise = false` 被动会话上按需开启广播。
/// 禁止广播时直接返回，避免再次调用 `stop_advertising` 销毁并重建 mDNS 会话；热更新仍使用下方同步函数。
pub async fn initialize_lan_advertising(
    discovery: &dyn LanDiscovery,
    settings: &AppSettings,
    service_delegated: bool,
) -> Result<(), AppError> {
    if !should_advertise_lan(
        settings.enable_lan_discovery,
        settings.access_policy.allow_incoming,
        service_delegated,
    ) {
        return Ok(());
    }
    discovery
        .start_advertising(&settings.device_name, current_device_os())
        .await
}

/// 按统一策略启动或停止广播，并把底层失败返回给调用方记录，避免静默留下与设置相反的广播状态。
pub async fn sync_lan_advertising(
    discovery: &dyn LanDiscovery,
    device_name: &str,
    enable_lan_discovery: bool,
    allow_incoming: bool,
    service_delegated: bool,
) -> Result<(), AppError> {
    if should_advertise_lan(enable_lan_discovery, allow_incoming, service_delegated) {
        discovery
            .start_advertising(device_name, current_device_os())
            .await
    } else {
        discovery.stop_advertising().await
    }
}

/// `last_confirmed` 快照登记项：以弱引用绑定缓存实例，运行期销毁后可自动清理而不污染后续运行时。
struct ConfirmedSettingsEntry {
    cache: Weak<Mutex<AppSettings>>,
    settings: AppSettings,
}

/// 全局已确认落盘设置快照表；不侵入 `DesktopRuntime` 字段布局即可覆盖全部保存协调路径。
static CONFIRMED_SETTINGS: OnceLock<Mutex<Vec<ConfirmedSettingsEntry>>> = OnceLock::new();

/// 获取 `last_confirmed` 全局登记表（中毒时恢复内部锁，保证回滚路径永不因历史 panic 失效）。
fn confirmed_settings_registry() -> &'static Mutex<Vec<ConfirmedSettingsEntry>> {
    CONFIRMED_SETTINGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 集成测试专用的 GUI 乐观事务观察点；生产路径未安装时仅检查空观察点。
type GuiOptimisticTransactionHook = Arc<dyn Fn() + Send + Sync + 'static>;
static GUI_OPTIMISTIC_TRANSACTION_HOOK: OnceLock<Mutex<Option<GuiOptimisticTransactionHook>>> =
    OnceLock::new();

/// 获取 GUI 乐观事务测试观察点登记表，中毒时同样恢复内部锁避免影响后续回归测试。
fn gui_optimistic_transaction_hook() -> &'static Mutex<Option<GuiOptimisticTransactionHook>> {
    GUI_OPTIMISTIC_TRANSACTION_HOOK.get_or_init(|| Mutex::new(None))
}

pub enum WindowCommand {
    Standalone(Box<crate::windowing::StandaloneCommand>),
    OpenSessionWindow {
        session: Arc<LiveViewerSession>,
    },
    OpenSecondaryDisplayWindow {
        session: Arc<LiveViewerSession>,
        display_id: u16,
    },
    CloseSecondaryDisplayWindow {
        session_id: SessionId,
        display_id: u16,
    },
    FocusSessionWindow {
        session_id: SessionId,
    },
    CloseSessionWindow {
        session_id: SessionId,
    },
    FocusConsoleWindow,
    OpenConsoleShortcutSettings,
    RefreshConsoleSnapshots,
    /// 后台配置同步的最终结果，携带本次 desired revision 供 UI 精确恢复错误。
    ConfigSyncResult {
        revision: u64,
        result: Result<(), String>,
    },
    /// 无人值守密码后台操作的最终结果；操作 ID 防止旧回执覆盖新输入。
    UnattendedPasswordResult {
        operation_id: u64,
        cleared: bool,
        result: Result<(), String>,
    },
    AppEditFailed(String),
    /// 后台异步保存核心设置落盘失败后，向主控制台报告回滚与真实失败原因。
    SettingsSaveFailed(String),
    RefreshTransferSnapshots,
    OpenFileTransferWindow {
        device_id: DeviceId,
    },
    OpenTerminalWindow {
        device_id: DeviceId,
    },
    OpenConsoleFileDrawer {
        device_id: Option<DeviceId>,
    },
    OpenConsolePortForwardDrawer {
        device_id: Option<DeviceId>,
    },
    RefreshAllThemes {
        preference: ThemePreference,
        reduce_motion: bool,
    },
    /// 在 GPUI 主线程同步操作系统光标显隐状态，防止后台线程 Drop 会话桥接时 Windows `ShowCursor` 跨线程失效。
    SyncSystemCursorVisibility,
    /// 入站远控会话数变化时同步桌面置顶「本机被控中」胶囊窗与主控制台被控视图。
    SyncIncomingHostState,
    /// 从桌面被控置顶胶囊点击「详情」唤醒主控制台并展开「本机被控中」面板。
    OpenBeingControlledConsole,
    /// Windows 低级键盘钩子捕获本地保留快捷键后，在 GPUI 主线程派发给对应会话窗口执行。
    SessionLocalShortcut {
        session_id: SessionId,
        secondary_display_id: Option<u16>,
        action: nndesk_ui::LocalShortcutAction,
    },
    QuitApplication,
}

/// 将 UI 层远程协助鉴权模式枚举映射为应用层 `HostSessionOrchestrator` 使用的 `AssistAuthMode`。
pub fn map_ui_assist_auth_mode(mode: UiAssistAuthMode) -> AppAssistAuthMode {
    match mode {
        UiAssistAuthMode::PinOnly => AppAssistAuthMode::TempPinOnly,
        UiAssistAuthMode::UnattendedOnly => AppAssistAuthMode::UnattendedOnly,
        UiAssistAuthMode::Both => AppAssistAuthMode::Both,
    }
}

/// 针对启动连接凭据推导首选与备选鉴权方式（6 位数字首选临时 PIN 并配置无人值守密码回退）。
pub fn resolve_launch_auth_strategy(
    credential: Option<&str>,
) -> (AuthMethod, Option<AuthMethod>, Vec<u8>) {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => (
            AuthMethod::TemporaryPin,
            Some(AuthMethod::UnattendedPassword),
            secret.as_bytes().to_vec(),
        ),
        Some(password) => (
            AuthMethod::UnattendedPassword,
            None,
            password.as_bytes().to_vec(),
        ),
        None => (AuthMethod::TrustedPeerKey, None, b"trusted-peer".to_vec()),
    }
}

/// 依据服务端 `AuthChallenge.methods` 清单与用户输入凭据智能选择匹配鉴权方式。
pub fn select_auth_method_for_challenge(
    credential: Option<&str>,
    allowed_methods: &[AuthMethod],
) -> Option<AuthMethod> {
    match credential.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) if secret.len() == 6 && secret.bytes().all(|b| b.is_ascii_digit()) => {
            if allowed_methods.contains(&AuthMethod::TemporaryPin) {
                Some(AuthMethod::TemporaryPin)
            } else if allowed_methods.contains(&AuthMethod::UnattendedPassword) {
                Some(AuthMethod::UnattendedPassword)
            } else {
                None
            }
        }
        Some(_) => allowed_methods
            .contains(&AuthMethod::UnattendedPassword)
            .then_some(AuthMethod::UnattendedPassword),
        None => allowed_methods
            .contains(&AuthMethod::TrustedPeerKey)
            .then_some(AuthMethod::TrustedPeerKey),
    }
}

/// 从本机已探测显示器列表中提取主屏物理分辨率与刷新率，供超级屏「跟随当前显示屏」使用。
pub fn primary_local_display_spec(displays: &[DisplayInfo]) -> Option<VirtualDisplaySpec> {
    let primary = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())?;
    if primary.width == 0 || primary.height == 0 {
        return None;
    }
    Some(VirtualDisplaySpec::super_screen(
        primary.width,
        primary.height,
        primary.refresh_hz.max(30),
    ))
}

impl DesktopRuntime {
    /// 取出原生窗口命令接收端。
    pub fn take_window_command_receiver(&self) -> Option<Receiver<WindowCommand>> {
        self.window_cmd_rx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 克隆原生窗口命令发送端。
    pub fn window_command_sender(&self) -> Sender<WindowCommand> {
        self.window_cmd_tx.clone()
    }

    /// 判断当前桌面端是否处于 Windows 后台系统服务委派模式。
    pub fn is_service_delegated(&self) -> bool {
        self.service_host.is_some()
    }

    /// 返回本机对外作为被控端使用的有效 `EndpointIdentity`（委派模式返回系统服务 `H`，单进程模式返回本进程 `V`）。
    pub fn effective_host_endpoint_id(&self) -> EndpointIdentity {
        self.service_host
            .as_ref()
            .map(|svc| svc.endpoint_id())
            .unwrap_or_else(|| self.endpoint.local_endpoint_id())
    }

    /// 判断指定 `EndpointIdentity` 是否归属本机自身（涵盖桌面主控端 `V` 与委派系统服务被控端 `H`）。
    pub fn is_local_self_endpoint(&self, ep: &EndpointIdentity) -> bool {
        *ep == self.endpoint.local_endpoint_id()
            || self
                .service_host
                .as_ref()
                .is_some_and(|svc| svc.endpoint_id() == *ep)
    }

    /// 0ms 读取当前全部正在远控/观看本机的活跃入站主控会话（委派模式读取系统服务快照，否则读取内置宿主）。
    pub fn incoming_controller_snapshots(&self) -> Vec<nndesk_ui::IncomingControllerSession> {
        if let Some(ref svc) = self.service_host {
            return svc.incoming_controllers();
        }
        self.host_service.incoming_controller_snapshots()
    }

    /// 构造注入 `MainConsoleView` 的真实 `UiAppBridge` 句柄。
    pub fn ui_bridge(self: &Arc<Self>) -> Arc<dyn UiAppBridge> {
        DesktopUiBridge::new(Arc::clone(self))
    }

    /// 返回当前已缓存的最新应用设置快照。
    pub fn cached_settings(&self) -> AppSettings {
        self.cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 安装或清除 GUI 乐观事务测试观察点；仅供集成测试确定性编排并发回滚，生产调用不安装时为空操作。
    #[doc(hidden)]
    pub fn set_gui_optimistic_transaction_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        *gui_optimistic_transaction_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// 在 GUI 乐观事务的修订检查后执行已安装的测试观察点；先克隆再调用，避免观察点回调时死锁登记表。
    pub(crate) fn run_gui_optimistic_transaction_hook_for_test(&self) {
        let hook = gui_optimistic_transaction_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 首次进入保存流程前以当前缓存补齐 `last_confirmed` 基线；
    /// 设计约束：必须发生在任何乐观覆盖之前，否则首笔保存失败时会把未落盘草稿误当权威快照。
    pub(crate) fn ensure_confirmed_settings_baseline(&self) {
        let current = self
            .cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let cache = Arc::downgrade(&self.cached_settings);
        let cache_ptr = cache.as_ptr();
        let mut registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry.retain(|entry| entry.cache.strong_count() > 0);
        if !registry
            .iter()
            .any(|entry| entry.cache.as_ptr() == cache_ptr)
        {
            registry.push(ConfirmedSettingsEntry {
                cache,
                settings: current,
            });
        }
    }

    /// 读取该运行时最近一次确认落盘的完整设置快照；供写盘与重读双失败时执行确定性全量回滚。
    #[doc(hidden)]
    pub fn last_confirmed_settings(&self) -> AppSettings {
        self.ensure_confirmed_settings_baseline();
        let cache_ptr = Arc::as_ptr(&self.cached_settings);
        let registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry
            .iter()
            .find(|entry| entry.cache.as_ptr() == cache_ptr && entry.cache.strong_count() > 0)
            .map(|entry| entry.settings.clone())
            .unwrap_or_else(|| {
                self.cached_settings
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            })
    }

    /// 仅在磁盘持久化或权威重读真正成功后推进 `last_confirmed`；
    /// 普通落盘回执受修订单调约束保护，权威重读/回滚则 `force` 全量替换以避免外部降版后快照永久漂移。
    fn record_confirmed_settings(&self, settings: &AppSettings, force: bool) {
        let cache = Arc::downgrade(&self.cached_settings);
        let cache_ptr = cache.as_ptr();
        let mut registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry.retain(|entry| entry.cache.strong_count() > 0);
        if let Some(entry) = registry
            .iter_mut()
            .find(|entry| entry.cache.as_ptr() == cache_ptr)
        {
            if force || settings.revision >= entry.settings.revision {
                entry.settings = settings.clone();
            }
        } else {
            registry.push(ConfirmedSettingsEntry {
                cache,
                settings: settings.clone(),
            });
        }
    }

    /// 原子更新内存缓存与已确认快照；仅用于磁盘权威状态已确认的提交或恢复路径。
    /// 与 GUI 乐观事务统一采用 queue -> cached -> registry 锁序，避免确认写入穿插进乐观事务。
    pub fn update_cached_settings(&self, settings: AppSettings) {
        let _queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            *self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = settings.clone();
        }
        self.record_confirmed_settings(&settings, true);
    }

    /// 仅在已落盘设置修订不低于当前缓存修订时回写内存缓存，防止旧异步任务覆盖新乐观状态；
    /// 同时无条件推进 `last_confirmed`（调用方保证 `saved` 已成功落盘），使后续失败回滚锚定真实磁盘状态。
    pub(crate) fn update_cached_settings_if_not_stale(&self, saved: &AppSettings) {
        let _queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let mut cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if saved.revision >= cached.revision {
                *cached = saved.clone();
            }
        }
        self.record_confirmed_settings(saved, false);
    }

    /// 供账号自动中继等已落盘写入方使用：仅当修订严格新于缓存时回写，避免覆盖更新的乐观草稿；
    /// 无论缓存是否因修订方向跳过，都按成功落盘回执推进 `last_confirmed`（旧回执不会因修订单调而回退快照）。
    pub fn update_cached_settings_if_newer(&self, saved: &AppSettings) {
        let _queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let mut cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if saved.revision > cached.revision {
                *cached = saved.clone();
            }
        }
        self.record_confirmed_settings(saved, false);
    }

    /// 提交账号通告中继已落盘的设置，避免并发 GUI 自启乐观草稿污染 `last_confirmed`。
    /// 锁序固定为 `settings_save_queue -> cached_settings -> confirmed_settings_registry`；
    /// 自启字段仅取已确认基线，且队列非空时不覆盖仍在飞行的 GUI 草稿。
    pub(crate) fn commit_advertised_relay_settings(&self, mut saved: AppSettings) {
        let queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut cached = self
            .cached_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cache_ptr = Arc::as_ptr(&self.cached_settings);
        let mut registry = confirmed_settings_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        registry.retain(|entry| entry.cache.strong_count() > 0);

        let confirmed_launch_on_startup = registry
            .iter()
            .find(|entry| entry.cache.as_ptr() == cache_ptr)
            .map(|entry| entry.settings.launch_on_startup)
            .unwrap_or(cached.launch_on_startup);
        saved.launch_on_startup = confirmed_launch_on_startup;

        if let Some(entry) = registry
            .iter_mut()
            .find(|entry| entry.cache.as_ptr() == cache_ptr)
        {
            if saved.revision >= entry.settings.revision {
                entry.settings = saved.clone();
            }
        } else {
            registry.push(ConfirmedSettingsEntry {
                cache: Arc::downgrade(&self.cached_settings),
                settings: saved.clone(),
            });
        }

        if queue.is_empty() && saved.revision >= cached.revision {
            *cached = saved;
        }
    }

    /// 以单一原子回滚事务清空建立在失败草稿之上的全部后代修订、还原缓存与 `last_confirmed`，
    /// 并确定性重投影被控编排器策略、设备名与主题；持有队列锁可阻止 GUI 线程在回滚中途继续入队。
    fn restore_confirmed_settings_transaction(&self, confirmed: AppSettings) {
        let mut queue = self
            .settings_save_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.restore_confirmed_settings_transaction_locked(confirmed, &mut queue);
    }

    /// 尝试在不等待队列锁的情况下执行完整回滚；仅供集成测试验证 GUI 事务是否连续持有队列锁。
    #[doc(hidden)]
    pub fn try_restore_confirmed_settings_for_test(&self, confirmed: AppSettings) -> bool {
        let mut queue = match self.settings_save_queue.try_lock() {
            Ok(queue) => queue,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return false,
        };
        self.restore_confirmed_settings_transaction_locked(confirmed, &mut queue);
        true
    }

    /// 已持有 `settings_save_queue` 时执行回滚的共享实现，保证普通失败路径与测试编排完全一致。
    fn restore_confirmed_settings_transaction_locked(
        &self,
        confirmed: AppSettings,
        queue: &mut VecDeque<PendingSettingsSave>,
    ) {
        queue.clear();
        {
            let mut cached = self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *cached = confirmed.clone();
        }
        self.record_confirmed_settings(&confirmed, true);
        self.host_orchestrator
            .update_host_name(&confirmed.device_name);
        if let Err(err) = self
            .account_sync
            .update_base_policy_and_name_with_service_sync(
                confirmed.access_policy.clone(),
                confirmed.device_name.clone(),
                false,
            )
        {
            warn!(
                "Failed to roll back the host policy and device name after a settings save failure: {err}"
            );
        }
        self.notify_theme_changed(confirmed.theme, confirmed.reduce_motion);
    }

    /// 获取串行落盘锁并按 FIFO 顺序排空全部待落盘设置；用于 GUI 异步落盘任务及测试显式等待。
    pub async fn wait_for_settings_saves_idle(&self) {
        let _save_guard = self.settings_save_lock.lock().await;
        self.drain_settings_save_queue_locked().await;
    }

    /// 在持有 `settings_save_lock` 时按提交先后依次落盘设置；
    /// 先同步 OS 开机自启再写入 `settings.toml`（失败不占掉下一笔 revision），
    /// 若任意步骤失败则原子清空过期队列、恢复本次修改过的 OS 自启（未修改时绝不碰 OS 自启），
    /// 并优先从磁盘权威配置自愈；磁盘重读也失败时按 `last_confirmed` 全量还原缓存与运行期投影。
    pub(crate) async fn drain_settings_save_queue_locked(&self) {
        loop {
            let job = {
                self.settings_save_queue
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pop_front()
            };
            let Some(job) = job else {
                break;
            };
            let auto_start_changed = job.prev_launch_on_startup != job.draft.launch_on_startup;
            let mut auto_start_applied = false;
            let persist_res: Result<AppSettings, String> = async {
                if auto_start_changed {
                    let prefs = Arc::clone(&self.prefs);
                    let target_auto = job.draft.launch_on_startup;
                    tokio::task::spawn_blocking(move || prefs.apply_auto_start(target_auto))
                        .await
                        .map_err(|err| format!("The background task writing start-at-login failed: {err}"))??;
                    auto_start_applied = true;
                }
                match self
                    .settings_store
                    .save_if_revision_matches(&job.draft, job.expected_revision)
                    .await
                {
                    Ok(saved) => Ok(saved),
                    Err(err) => {
                        if auto_start_applied {
                            let prefs = Arc::clone(&self.prefs);
                            let prev_auto = job.prev_launch_on_startup;
                            if let Err(rollback_err) = tokio::task::spawn_blocking(move || {
                                prefs.apply_auto_start(prev_auto)
                            })
                            .await
                            .map_err(|e| format!("The background task rolling back start-at-login failed: {e}"))
                            .and_then(|r| r)
                            {
                                warn!("Failed to roll back the start-at-login state after the settings write failed: {rollback_err}");
                            }
                        }
                        Err(err.to_string())
                    }
                }
            }
            .await;

            match persist_res {
                Ok(saved) => {
                    self.update_cached_settings_if_not_stale(&saved);
                    self.host_orchestrator.update_host_name(&saved.device_name);
                    let relay_hint = self
                        .account_sync
                        .nat_discovery_hint_for(&saved.relay_policy);
                    if let Err(err) = self
                        .endpoint
                        .apply_relay_policy_with_hint(saved.relay_policy.clone(), relay_hint)
                        .await
                    {
                        warn!("Failed to apply the custom relay policy asynchronously: {err}");
                    }
                    if let Some(ref svc) = self.service_host {
                        svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                            device_name: Some(saved.device_name.clone()),
                            relay_policy: Some(saved.relay_policy.clone()),
                            access_policy: Some(saved.access_policy.clone()),
                            enable_lan_discovery: Some(saved.enable_lan_discovery),
                            ..nndesk_infrastructure::HostServiceConfigPatch::default()
                        });
                    } else if let Some(mdns) = &self.lan_discovery
                        && let Err(err) = sync_lan_advertising(
                            mdns.as_ref(),
                            &saved.device_name,
                            saved.enable_lan_discovery,
                            saved.access_policy.allow_incoming,
                            false,
                        )
                        .await
                    {
                        warn!(
                            "Failed to update the LAN mDNS broadcast state after saving settings in the background: {err}"
                        );
                    }
                    let _ = self
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
                Err(err) => {
                    warn!("Failed to save settings asynchronously in the background: {err}");
                    let user_err = err.clone();
                    match self.settings_store.load().await {
                        Ok(mut authoritative) => {
                            if !self.isolated_env
                                && let Ok(actual) = self.prefs.is_auto_start_enabled()
                            {
                                authoritative.launch_on_startup = actual;
                            }
                            self.restore_confirmed_settings_transaction(authoritative);
                        }
                        Err(load_err) => {
                            warn!(
                                "Failed to reread the authoritative config from disk after the settings save failed: {load_err}"
                            );
                            let confirmed = self.last_confirmed_settings();
                            self.restore_confirmed_settings_transaction(confirmed);
                        }
                    }
                    let _ = self
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                    let _ = self
                        .window_cmd_tx
                        .send(WindowCommand::SettingsSaveFailed(user_err));
                }
            }
        }
    }

    /// 动态更新被控端远程协助文件传输开关。
    pub fn set_allow_file_transfer(&self, allow: bool) {
        self.allow_file_transfer.store(allow, Ordering::Relaxed);
    }

    /// 热更新首选驱动并独立异步同步服务，供既有单字段调用方使用。
    pub fn apply_preferred_drivers(
        &self,
        preferred_display: Option<String>,
        preferred_audio: Option<String>,
    ) {
        self.apply_preferred_drivers_with_service_sync(preferred_display, preferred_audio, true);
    }

    /// 热更新宿主机默认首选驱动；完整偏好保存可禁用内部推送以合并为单次配置提交。
    pub(crate) fn apply_preferred_drivers_with_service_sync(
        &self,
        preferred_display: Option<String>,
        preferred_audio: Option<String>,
        push_to_service: bool,
    ) {
        self.virtual_display
            .set_preferred_driver(preferred_display.clone());
        self.host_service
            .set_preferred_virtual_mic(preferred_audio.clone());
        if push_to_service && let Some(ref svc) = self.service_host {
            svc.push_config_async(nndesk_infrastructure::HostServiceConfigPatch {
                preferred_virtual_display: nndesk_infrastructure::PatchValue::from_clearable(
                    preferred_display.clone(),
                ),
                preferred_virtual_audio: nndesk_infrastructure::PatchValue::from_clearable(
                    preferred_audio.clone(),
                ),
                ..nndesk_infrastructure::HostServiceConfigPatch::default()
            });
        }
        if let Some(report) = self
            .cached_driver_report
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            let projected = crate::ui_bridge::map_driver_health_to_snapshot_with_prefs(
                &report,
                preferred_display.as_deref(),
                preferred_audio.as_deref(),
            );
            *self
                .cached_peripheral_drivers
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = projected;
        }
    }

    /// 通知全部已打开的 GPUI 窗口立即同步最新浅/深/跟随系统主题。
    pub fn notify_theme_changed(&self, preference: ThemePreference, reduce_motion: bool) {
        let _ = self.window_cmd_tx.send(WindowCommand::RefreshAllThemes {
            preference,
            reduce_motion,
        });
    }

    /// 读取内存缓存的最新合并设备列表（GPUI 主线程 0ms 无阻塞读取）。
    pub fn cached_devices(&self) -> Vec<Device> {
        self.cached_devices
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 过滤掉与本机 `EndpointIdentity` 相同的记录以及高置信度本机旧密钥幽灵记录，
    /// 并仅从本地 SQLite 异步清理残留条目（绝不向云端发起删除请求，彻底杜绝跨局域网同网段误伤）。
    pub(crate) fn filter_out_self_devices(&self, devices: Vec<Device>) -> Vec<Device> {
        let effective_host_id = self.effective_host_endpoint_id();
        let local_os = current_device_os();
        let local_name = self.cached_settings().device_name;
        let local_ips = self
            .endpoint
            .local_peer_address()
            .map(|addr| extract_local_physical_unicast_ips(&addr.direct_addrs))
            .unwrap_or_default();

        let mut kept = Vec::with_capacity(devices.len());
        let mut stale_self_ids = Vec::new();
        let mut ghost_ids = Vec::new();
        let mut sanitized_legacy = Vec::new();
        for mut dev in devices {
            if self.is_local_self_endpoint(&dev.endpoint_id) {
                stale_self_ids.push(dev.id);
                continue;
            }
            if is_ghost_local_device(&dev, &effective_host_id, local_os, &local_name, &local_ips) {
                ghost_ids.push(dev.id);
                continue;
            }
            let cleaned = nndesk_application::clean_peer_display_name_for_os(&dev.name, dev.os);
            if dev.name != cleaned {
                dev.name = cleaned;
                sanitized_legacy.push(dev.clone());
            }
            kept.push(dev);
        }

        if !stale_self_ids.is_empty() || !ghost_ids.is_empty() || !sanitized_legacy.is_empty() {
            let repo = Arc::clone(&self.device_repo);
            self.runtime_handle.spawn(async move {
                for id in stale_self_ids {
                    let _ = repo.delete_device(id).await;
                }
                for id in ghost_ids {
                    let _ = repo.delete_device(id).await;
                }
                for dev in sanitized_legacy {
                    if let Err(err) = repo.save_device_details(&dev).await {
                        tracing::warn!("Failed to save the device name: {err}");
                    }
                }
            });
        }
        kept
    }

    /// 收到远端 `HostInfo.host_name` 后自动自愈会话标题与 SQLite/云端占位设备名（绝不覆盖用户手动设置的自定义名）。
    pub fn heal_peer_device_name(
        self: &Arc<Self>,
        peer_endpoint: EndpointIdentity,
        peer_os: Option<DeviceOs>,
        real_host_name: String,
    ) {
        let trimmed = real_host_name.trim();
        if is_placeholder_device_name(trimmed) {
            return;
        }
        let clean: String = trimmed.chars().take(64).collect();

        let matching_sessions: Vec<Arc<LiveViewerSession>> = self
            .viewer_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|s| {
                let snap = s.snapshot();
                !snap.phase.is_terminal() && snap.target_endpoint == peer_endpoint
            })
            .cloned()
            .collect();
        for session in matching_sessions {
            let cur = session.device_name();
            if (is_placeholder_device_name(&cur) || cur == peer_endpoint.short_label())
                && session.update_device_name(clean.clone())
            {
                session.notify_all_session_windows();
            }
        }

        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            if let Ok(Some(mut dev)) = rt.device_repo.find_by_endpoint(&peer_endpoint).await
                && is_placeholder_device_name(&dev.name)
                && dev.rename(clean.clone(), chrono::Utc::now()).is_ok()
            {
                if let Some(os) = peer_os {
                    dev.os = os;
                }
                if rt.device_repo.save_device_details(&dev).await.is_ok() {
                    if let Ok(fresh) = rt.directory.list_merged_devices().await {
                        rt.set_cached_devices(fresh);
                    }
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                    rt.account_sync.sync_device_patch_best_effort(
                        peer_endpoint.as_str().to_owned(),
                        Some(clean),
                        None,
                    );
                }
            }
        });
    }

    /// 用最新合并设备列表原子刷新内存缓存（自动剔除本机自身节点）并更新时间水位。
    pub fn set_cached_devices(&self, devices: Vec<Device>) {
        let filtered = self.filter_out_self_devices(devices);
        *self
            .cached_devices
            .write()
            .unwrap_or_else(|p| p.into_inner()) = filtered;
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    /// 异步从 SQLite + mDNS 合并刷新设备缓存并在变化时唤醒主控制台。
    pub fn trigger_background_devices_refresh(self: &Arc<Self>) {
        let should_refresh = self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
            >= Duration::from_millis(450);
        if !should_refresh {
            return;
        }
        *self
            .devices_refreshed_at
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Instant::now();
        let rt = Arc::clone(self);
        self.runtime_handle.spawn(async move {
            let _guard = rt.app_edit_lock.lock().await;
            if let Ok(raw_fresh) = rt.directory.list_merged_devices().await {
                let fresh = rt.filter_out_self_devices(raw_fresh);
                let changed = {
                    let prev = rt.cached_devices.read().unwrap_or_else(|p| p.into_inner());
                    *prev != fresh
                };
                *rt.cached_devices.write().unwrap_or_else(|p| p.into_inner()) = fresh;
                if changed {
                    let _ = rt
                        .window_cmd_tx
                        .send(WindowCommand::RefreshConsoleSnapshots);
                }
            }
        });
    }

    /// 查找指定设备主键对应的设备记录（优先读取内存缓存，无阻塞零 `block_on`）。
    pub fn resolve_device_record(&self, device_id: DeviceId) -> Option<Device> {
        if let Some(dev) = self
            .cached_devices()
            .into_iter()
            .find(|dev| dev.id == device_id)
        {
            return Some(dev);
        }
        // 若为一次性远程协助会话（无持久化 Device），合成临时描述以供文件传输/终端窗口正常展示标题与目标端点。
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            let snap = session.snapshot();
            if let Ok(temp_dev) = Device::new(
                session.device_name(),
                snap.target_endpoint,
                snap.remote_os.unwrap_or_else(current_device_os),
                chrono::Utc::now(),
            ) {
                return Some(Device {
                    id: device_id,
                    ..temp_dev
                });
            }
        }
        None
    }

    /// 按设备主键或一次性远程协助会话解析窗口展示名称。
    pub fn resolve_device_display_name(&self, device_id: DeviceId) -> String {
        if let Some(session) = self.find_viewer_session_for_effective_device(device_id) {
            return session.device_name();
        }
        self.resolve_device_record(device_id)
            .map(|dev| dev.name)
            .unwrap_or_else(|| "Remote device".to_owned())
    }

    /// 标记指定设备的独立持久化远程终端窗口已打开（引用计数持有轻量 Plane 0+3 连接）。
    pub fn mark_terminal_window_open(&self, device_id: DeviceId) {
        self.active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device_id);
    }

    /// 标记指定设备的独立持久化远程终端窗口已关闭，并在无其余消费者时立即回收空闲轻量连接。
    pub fn mark_terminal_window_closed(&self, device_id: DeviceId) {
        self.active_terminal_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device_id);
        self.reclaim_idle_file_transport(device_id);
    }

    /// 标记指定设备的独立双栏文件传输窗口已打开（引用计数持有轻量 Plane 0+3 连接）。
    pub fn mark_transfer_window_open(&self, device_id: DeviceId) {
        self.active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device_id);
    }

    /// 标记指定设备的独立双栏文件传输窗口已关闭，并在无其余消费者时立即回收空闲轻量连接。
    pub fn mark_transfer_window_closed(&self, device_id: DeviceId) {
        self.active_transfer_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&device_id);
        self.reclaim_idle_file_transport(device_id);
    }

    /// 返回当前缓存的独立轻量 Plane 0+3 连接数量。
    pub fn cached_file_transport_count(&self) -> usize {
        self.file_transports
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}
