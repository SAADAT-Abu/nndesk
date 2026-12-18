//! 桌面端扩展偏好、最近协助记录、按设备端口映射规则持久化与跨平台系统集成（开机自启 + 防休眠）：
//! - 扩展偏好（`ui_preferences.json`）、最近连接（`recent_assist.json`）与端口映射规则（`port_forward_rules.json`）
//!   均采用同目录原子临时文件重命名落盘；
//! - 开机自启与防休眠统一委托 `nndesk_infrastructure::{create_auto_start, create_sleep_inhibitor}` 跨平台端口，
//!   并在失败时向 UI 真实回报错误，杜绝静默吞错或非 Windows 假成功；
//! - 隔离测试环境（`isolated = true` 或设置 `NNDESK_CONFIG_ROOT`）绝不改写宿主机真实注册表/LaunchAgent/电源状态。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{
    ShareTicket,
    ports::system::{AutoStartPort, SleepInhibitPort},
};
use nndesk_domain::{DeviceId, EndpointIdentity, PortMappingRule};
use nndesk_infrastructure::{CONFIG_ROOT_ENV_VAR, create_auto_start, create_sleep_inhibitor};
use nndesk_ui::{AssistAuthMode, MacKeyMapping, MacModifierTarget, UiExtraPreferences};
use serde::{Deserialize, Serialize};
use tracing::warn;

const UI_PREFS_FILE: &str = "ui_preferences.json";
const RECENT_ASSIST_FILE: &str = "recent_assist.json";
const PORT_FORWARD_RULES_FILE: &str = "port_forward_rules.json";
const MAX_RECENT_ASSIST: usize = 6;
const SLEEP_INHIBIT_REASON: &str = "nnDesk 远程协助防休眠保护";

/// 按设备 ID 持久化落盘的单条端口映射规则条目（重启后恢复规则清单，监听态按需手动/连接后启用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersistedPortForwardRule {
    pub device_id: Option<DeviceId>,
    pub rule: PortMappingRule,
}

/// 默认布尔真值，供 `PersistedUiPrefs` 旧版缺字段兼容反序列化复用。
fn default_true() -> bool {
    true
}

/// 默认 macOS Win 键映射序列化值（与 `MacKeyMapping::default().win_key` 一致）。
fn default_mac_win() -> String {
    "command".to_owned()
}

/// 默认 macOS Alt 键映射序列化值（与 `MacKeyMapping::default().alt_key` 一致）。
fn default_mac_alt() -> String {
    "option".to_owned()
}

/// 默认 macOS Ctrl 键映射序列化值（与 `MacKeyMapping::default().ctrl_key` 一致）。
fn default_mac_ctrl() -> String {
    "control".to_owned()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedUiPrefs {
    #[serde(default)]
    prevent_sleep: bool,
    #[serde(default = "default_true")]
    clipboard_assist_auto_detect: bool,
    #[serde(default = "default_true")]
    allow_same_account_control: bool,
    #[serde(default)]
    assist_auth_mode: Option<String>,
    #[serde(default = "default_true")]
    allow_assist_file_transfer: bool,
    #[serde(default = "default_mac_win")]
    mac_win: String,
    #[serde(default = "default_mac_alt")]
    mac_alt: String,
    #[serde(default = "default_mac_ctrl")]
    mac_ctrl: String,
    #[serde(default)]
    server_url: String,
    #[serde(default)]
    preferred_virtual_display_driver: Option<String>,
    #[serde(default)]
    preferred_virtual_audio_driver: Option<String>,
    #[serde(default = "default_true")]
    hardware_codec_enabled: bool,
    #[serde(default)]
    keep_virtual_displays_on_disconnect: bool,
}

impl From<&UiExtraPreferences> for PersistedUiPrefs {
    fn from(prefs: &UiExtraPreferences) -> Self {
        Self {
            prevent_sleep: prefs.prevent_sleep,
            clipboard_assist_auto_detect: prefs.clipboard_assist_auto_detect,
            allow_same_account_control: prefs.allow_same_account_control,
            assist_auth_mode: Some(
                match prefs.assist_auth_mode {
                    AssistAuthMode::PinOnly => "pin_only",
                    AssistAuthMode::UnattendedOnly => "unattended_only",
                    AssistAuthMode::Both => "both",
                }
                .to_owned(),
            ),
            allow_assist_file_transfer: prefs.allow_assist_file_transfer,
            mac_win: mac_target_to_str(prefs.mac_key_mapping.win_key).to_owned(),
            mac_alt: mac_target_to_str(prefs.mac_key_mapping.alt_key).to_owned(),
            mac_ctrl: mac_target_to_str(prefs.mac_key_mapping.ctrl_key).to_owned(),
            server_url: prefs.server_url.clone(),
            preferred_virtual_display_driver: normalize_driver_pref(
                prefs.preferred_virtual_display_driver.as_deref(),
            ),
            preferred_virtual_audio_driver: normalize_driver_pref(
                prefs.preferred_virtual_audio_driver.as_deref(),
            ),
            hardware_codec_enabled: prefs.hardware_codec_enabled,
            keep_virtual_displays_on_disconnect: prefs.keep_virtual_displays_on_disconnect,
        }
    }
}

impl From<PersistedUiPrefs> for UiExtraPreferences {
    fn from(raw: PersistedUiPrefs) -> Self {
        Self {
            prevent_sleep: raw.prevent_sleep,
            clipboard_assist_auto_detect: raw.clipboard_assist_auto_detect,
            allow_same_account_control: raw.allow_same_account_control,
            assist_auth_mode: match raw.assist_auth_mode.as_deref().map(str::trim) {
                Some("unattended_only") => AssistAuthMode::UnattendedOnly,
                Some("both") => AssistAuthMode::Both,
                _ => AssistAuthMode::PinOnly,
            },
            allow_assist_file_transfer: raw.allow_assist_file_transfer,
            mac_key_mapping: MacKeyMapping {
                win_key: str_to_mac_target(&raw.mac_win, MacModifierTarget::Command),
                alt_key: str_to_mac_target(&raw.mac_alt, MacModifierTarget::Option),
                ctrl_key: str_to_mac_target(&raw.mac_ctrl, MacModifierTarget::Control),
            },
            server_url: raw.server_url,
            preferred_virtual_display_driver: normalize_driver_pref(
                raw.preferred_virtual_display_driver.as_deref(),
            ),
            preferred_virtual_audio_driver: normalize_driver_pref(
                raw.preferred_virtual_audio_driver.as_deref(),
            ),
            hardware_codec_enabled: raw.hardware_codec_enabled,
            keep_virtual_displays_on_disconnect: raw.keep_virtual_displays_on_disconnect,
        }
    }
}

/// 归一化驱动偏好标识：去除首尾空白并将空串或 `"auto"` 折叠为 `None`（自动选择）。
fn normalize_driver_pref(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
        .map(str::to_owned)
}

/// 桌面端扩展偏好、最近协助记录、端口映射规则与跨平台系统集成状态管理器。
pub struct DesktopPrefsManager {
    root_dir: PathBuf,
    skip_os_side_effects: bool,
    auto_start: Mutex<Arc<dyn AutoStartPort>>,
    allow_auto_start_in_test: AtomicBool,
    sleep_inhibitor: Arc<dyn SleepInhibitPort>,
    has_explicit_ui_prefs: AtomicBool,
    has_explicit_assist_auth_mode: AtomicBool,
    /// 串行化全部界面偏好读改写（普通偏好保存与硬件编解码开关并发时互不覆盖）。
    prefs_mutation: Mutex<()>,
    prefs: Mutex<UiExtraPreferences>,
    recent_targets: Mutex<Vec<String>>,
    port_forward_rules: Mutex<Vec<PersistedPortForwardRule>>,
    sleep_prevented: Mutex<bool>,
}

impl DesktopPrefsManager {
    /// 从数据根目录加载持久化扩展偏好、最近协助记录与端口映射规则，并按偏好应用防休眠状态。
    pub fn load(root_dir: &Path) -> Self {
        Self::load_with_isolation(root_dir, false)
    }

    /// 按指定隔离标记加载偏好管理器：`isolated = true` 或设置 `NNDESK_CONFIG_ROOT` 时跳过真实系统自启与电源 API 写入。
    pub fn load_with_isolation(root_dir: &Path, isolated: bool) -> Self {
        Self::load_with_ports(
            root_dir,
            isolated,
            create_auto_start(),
            create_sleep_inhibitor(),
        )
    }

    /// 允许测试注入观测型 `AutoStartPort` 与 `SleepInhibitPort`，以确定性验证错误透传与生命周期释放。
    pub fn load_with_ports(
        root_dir: &Path,
        isolated: bool,
        auto_start: Arc<dyn AutoStartPort>,
        sleep_inhibitor: Arc<dyn SleepInhibitPort>,
    ) -> Self {
        let loaded_ui_prefs = read_json::<PersistedUiPrefs>(&root_dir.join(UI_PREFS_FILE));
        let has_explicit_ui_prefs = loaded_ui_prefs.is_some();
        let has_explicit_assist_auth_mode = loaded_ui_prefs
            .as_ref()
            .and_then(|raw| raw.assist_auth_mode.as_deref())
            .is_some_and(|raw| !raw.trim().is_empty());
        let prefs = loaded_ui_prefs
            .map(UiExtraPreferences::from)
            .unwrap_or_default();
        let recent = deduplicate_recent_assist_targets(
            read_json::<Vec<String>>(&root_dir.join(RECENT_ASSIST_FILE)).unwrap_or_default(),
        );
        let persisted_rules =
            read_json::<Vec<PersistedPortForwardRule>>(&root_dir.join(PORT_FORWARD_RULES_FILE))
                .unwrap_or_default();
        let mgr = Self {
            root_dir: root_dir.to_path_buf(),
            skip_os_side_effects: isolated || is_isolated_config_root(),
            auto_start: Mutex::new(auto_start),
            allow_auto_start_in_test: AtomicBool::new(false),
            sleep_inhibitor,
            has_explicit_ui_prefs: AtomicBool::new(has_explicit_ui_prefs),
            has_explicit_assist_auth_mode: AtomicBool::new(has_explicit_assist_auth_mode),
            prefs_mutation: Mutex::new(()),
            prefs: Mutex::new(prefs.clone()),
            recent_targets: Mutex::new(recent),
            port_forward_rules: Mutex::new(persisted_rules),
            sleep_prevented: Mutex::new(false),
        };
        if prefs.prevent_sleep
            && let Err(err) = mgr.apply_prevent_sleep(true)
        {
            warn!("启动时应用防休眠状态失败：{err}");
        }
        mgr
    }

    /// 读取当前扩展界面偏好快照。
    pub fn ui_preferences(&self) -> UiExtraPreferences {
        self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 返回用户是否已显式持久化保存过 `ui_preferences.json`（用于区分显式 `PinOnly` 与首次默认状态）。
    pub fn has_explicit_ui_preferences(&self) -> bool {
        self.has_explicit_ui_prefs.load(Ordering::Acquire)
    }

    /// 返回用户是否已显式选择或持久化保存过 `assist_auth_mode`（区分旧配置文件缺字段与显式 `PinOnly`）。
    pub fn has_explicit_assist_auth_mode(&self) -> bool {
        self.has_explicit_assist_auth_mode.load(Ordering::Acquire)
    }

    /// 冷启动时将推导出的有效远程协助鉴权模式同步至内存偏好快照（不落盘、不改显式标记），保证 UI 展示与实际生效一致。
    pub fn set_startup_derived_auth_mode(&self, mode: AssistAuthMode) {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .assist_auth_mode = mode;
    }

    /// 持有专用偏好变更锁时落盘并投影防休眠状态；调用方必须已持有 `prefs_mutation`。
    fn persist_ui_preferences_locked(
        &self,
        next: &UiExtraPreferences,
        mark_explicit_auth_mode: bool,
    ) -> Result<(), String> {
        self.apply_prevent_sleep(next.prevent_sleep)?;
        let mut persisted = PersistedUiPrefs::from(next);
        if !mark_explicit_auth_mode && !self.has_explicit_assist_auth_mode.load(Ordering::Acquire) {
            persisted.assist_auth_mode = None;
        }
        write_json_atomic(&self.root_dir.join(UI_PREFS_FILE), &persisted)?;
        self.has_explicit_ui_prefs.store(true, Ordering::Release);
        if mark_explicit_auth_mode {
            self.has_explicit_assist_auth_mode
                .store(true, Ordering::Release);
        }
        *self.prefs.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
        Ok(())
    }

    /// 原子保存扩展界面偏好并立即投影防休眠状态（底层防休眠调用失败时真实回报错误）。
    pub fn save_ui_preferences(&self, mut next: UiExtraPreferences) -> Result<(), String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        next.preferred_virtual_display_driver =
            normalize_driver_pref(next.preferred_virtual_display_driver.as_deref());
        next.preferred_virtual_audio_driver =
            normalize_driver_pref(next.preferred_virtual_audio_driver.as_deref());
        self.persist_ui_preferences_locked(&next, true)
    }

    /// 在专用变更锁内原子执行「读当前快照 → 局部修改 → 保留既有硬编/规范化 → 落盘」，避免并发保存丢弃彼此更新。
    ///
    /// 设计约束：仅当回调实际修改了 `assist_auth_mode` 时才置位显式鉴权标记，
    /// 避免在仅调整其他字段（或只改无关偏好）时把冷启动推导模式固化为显式选择。
    pub fn update_ui_preferences_with(
        &self,
        mutator: impl FnOnce(&mut UiExtraPreferences),
    ) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut next = prev.clone();
        let authoritative_hardware_codec = next.hardware_codec_enabled;
        mutator(&mut next);
        next.hardware_codec_enabled = authoritative_hardware_codec;
        next.preferred_virtual_display_driver =
            normalize_driver_pref(next.preferred_virtual_display_driver.as_deref());
        next.preferred_virtual_audio_driver =
            normalize_driver_pref(next.preferred_virtual_audio_driver.as_deref());
        let mark_explicit_auth_mode = prev.assist_auth_mode != next.assist_auth_mode;
        self.persist_ui_preferences_locked(&next, mark_explicit_auth_mode)?;
        Ok(next)
    }

    /// 在专用变更锁内原子执行「读当前快照 → 局部修改 → 落盘」，避免并发保存丢弃彼此更新。
    pub fn update_ui_preferences(
        &self,
        mutate: impl FnOnce(&mut UiExtraPreferences),
    ) -> Result<UiExtraPreferences, String> {
        self.update_ui_preferences_with(mutate)
    }

    /// 保存普通界面偏好但强制保留磁盘上的权威 `hardware_codec_enabled` 字段。
    ///
    /// 设计原因：硬件编解码开关由 `set_hardware_codec_enabled` 独立协调持久化，
    /// 普通偏好（如防休眠）保存时即使持有旧 UI 快照，也绝不能把在途硬件开关回退覆盖；
    /// 同时仅在 `assist_auth_mode` 确实较当前生效值变化时才置位显式鉴权标记。
    pub fn update_ui_preferences_preserving_hardware_codec(
        &self,
        next: UiExtraPreferences,
    ) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut merged = next;
        merged.hardware_codec_enabled = prev.hardware_codec_enabled;
        merged.preferred_virtual_display_driver =
            normalize_driver_pref(merged.preferred_virtual_display_driver.as_deref());
        merged.preferred_virtual_audio_driver =
            normalize_driver_pref(merged.preferred_virtual_audio_driver.as_deref());
        let mark_explicit_auth_mode = prev.assist_auth_mode != merged.assist_auth_mode;
        self.persist_ui_preferences_locked(&merged, mark_explicit_auth_mode)?;
        Ok(merged)
    }

    /// 在专用变更锁内原子切换硬件编解码开关偏好，未变化时不重复落盘。
    pub fn set_hardware_codec_enabled(&self, enabled: bool) -> Result<UiExtraPreferences, String> {
        let _guard = self
            .prefs_mutation
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = self.prefs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if next.hardware_codec_enabled == enabled {
            return Ok(next);
        }
        next.hardware_codec_enabled = enabled;
        self.persist_ui_preferences_locked(&next, false)?;
        Ok(next)
    }

    /// 解析未显式指定目录时的默认文件接收落盘目录：
    /// - 隔离/测试模式落于 `root_dir/downloads`，严禁污染宿主机真实桌面；
    /// - 正式桌面模式优先用户真实桌面（拖入文件立即可见），其次系统「下载」目录，最后兜底 `root_dir/downloads`。
    pub fn resolve_download_dir(&self) -> PathBuf {
        let fallback = self.root_dir.join("downloads");
        if self.skip_os_side_effects || is_isolated_config_root() {
            return fallback;
        }
        nndesk_infrastructure::resolve_system_default_drop_dir(&fallback)
    }

    /// 读取持久化保存的最近协助目标列表。
    pub fn recent_assist_targets(&self) -> Vec<String> {
        self.recent_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子保存最近协助目标列表（自动去空、按对端 `EndpointIdentity` 保序去重并限长）。
    pub fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        let cleaned = deduplicate_recent_assist_targets(targets);
        write_json_atomic(&self.root_dir.join(RECENT_ASSIST_FILE), &cleaned)?;
        *self
            .recent_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = cleaned;
        Ok(())
    }

    /// 读取持久化保存的端口映射规则清单（按设备 ID 关联，重启后自动恢复）。
    pub fn persisted_port_forward_rules(&self) -> Vec<PersistedPortForwardRule> {
        self.port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 新增或更新指定设备的端口映射规则并立即原子落盘。
    pub fn upsert_port_forward_rule(
        &self,
        device_id: Option<DeviceId>,
        rule: PortMappingRule,
    ) -> Result<(), String> {
        let mut guard = self
            .port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        if let Some(existing) = next.iter_mut().find(|item| item.rule.id == rule.id) {
            if device_id.is_some() {
                existing.device_id = device_id;
            }
            existing.rule = rule;
        } else {
            next.push(PersistedPortForwardRule { device_id, rule });
        }
        write_json_atomic(&self.root_dir.join(PORT_FORWARD_RULES_FILE), &next)?;
        *guard = next;
        Ok(())
    }

    /// 从持久化清单中移除指定端口映射规则并立即原子落盘。
    pub fn remove_port_forward_rule(&self, rule_id: uuid::Uuid) -> Result<(), String> {
        let mut guard = self
            .port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        let before = next.len();
        next.retain(|item| item.rule.id != rule_id);
        if next.len() != before {
            write_json_atomic(&self.root_dir.join(PORT_FORWARD_RULES_FILE), &next)?;
            *guard = next;
        }
        Ok(())
    }

    /// 仅限集成测试注入可控 `AutoStartPort`，在隔离环境下确定性验证自启写入失败时的修订号回滚行为。
    #[doc(hidden)]
    pub fn set_auto_start_for_test(&self, auto_start: Arc<dyn AutoStartPort>) {
        *self.auto_start.lock().unwrap_or_else(|p| p.into_inner()) = auto_start;
        self.allow_auto_start_in_test.store(true, Ordering::Release);
    }

    /// 只读查询当前操作系统开机自启实际状态；隔离模式下跳过真实系统查询并返回错误，供启动对账使用。
    pub fn is_auto_start_enabled(&self) -> Result<bool, String> {
        if !self.allow_auto_start_in_test.load(Ordering::Acquire)
            && (self.skip_os_side_effects || is_isolated_config_root())
        {
            return Err("隔离测试环境跳过读取宿主机开机自启状态".to_owned());
        }
        let auto_start = Arc::clone(&self.auto_start.lock().unwrap_or_else(|p| p.into_inner()));
        auto_start.is_enabled().map_err(|err| err.to_string())
    }

    /// 将「开机自动启动」开关同步至跨平台 `AutoStartPort`（Windows Registry / macOS LaunchAgent / Linux XDG Autostart），
    /// 隔离测试模式跳过宿主机写入，正式环境失败时如实返回可读错误。
    pub fn apply_auto_start(&self, enabled: bool) -> Result<(), String> {
        if !self.allow_auto_start_in_test.load(Ordering::Acquire)
            && (self.skip_os_side_effects || is_isolated_config_root())
        {
            return Ok(());
        }
        let auto_start = Arc::clone(&self.auto_start.lock().unwrap_or_else(|p| p.into_inner()));
        auto_start
            .set_enabled(enabled)
            .map_err(|err| err.to_string())
    }

    /// 调用跨平台 `SleepInhibitPort` 实时开关防休眠/防息屏，并在退出时自动释放抑制句柄。
    pub fn apply_prevent_sleep(&self, enabled: bool) -> Result<(), String> {
        let mut active = self
            .sleep_prevented
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if *active == enabled {
            return Ok(());
        }
        if !(self.skip_os_side_effects || is_isolated_config_root()) {
            self.sleep_inhibitor
                .set_inhibited(enabled, SLEEP_INHIBIT_REASON)
                .map_err(|err| err.to_string())?;
        }
        *active = enabled;
        Ok(())
    }

    /// 退出应用时强制复位系统防休眠状态。
    pub fn reset_sleep_state(&self) {
        let _ = self.apply_prevent_sleep(false);
    }
}

impl Drop for DesktopPrefsManager {
    fn drop(&mut self) {
        self.reset_sleep_state();
    }
}

/// 检测当前进程是否处于 `NNDESK_CONFIG_ROOT` 隔离环境，隔离时绝不改写宿主机真实自启项或电源状态。
fn is_isolated_config_root() -> bool {
    std::env::var_os(CONFIG_ROOT_ENV_VAR)
        .map(|val| !val.is_empty())
        .unwrap_or(false)
}

fn mac_target_to_str(target: MacModifierTarget) -> &'static str {
    match target {
        MacModifierTarget::Command => "command",
        MacModifierTarget::Option => "option",
        MacModifierTarget::Control => "control",
    }
}

fn str_to_mac_target(raw: &str, fallback: MacModifierTarget) -> MacModifierTarget {
    match raw {
        "command" => MacModifierTarget::Command,
        "option" => MacModifierTarget::Option,
        "control" => MacModifierTarget::Control,
        _ => fallback,
    }
}

/// 按解析后的对端 `EndpointIdentity` 保序去重最近协助目标（保留首条最新记录，最多 `MAX_RECENT_ASSIST` 条），
/// 防止同一台设备因重启后动态端口变化产生多枚外观完全相同的 `nnd1:` 芯片。
pub fn deduplicate_recent_assist_targets(targets: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(targets.len().min(MAX_RECENT_ASSIST));
    for raw in targets {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonical_assist_target_key(trimmed);
        if seen.insert(key) {
            out.push(trimmed.to_owned());
            if out.len() >= MAX_RECENT_ASSIST {
                break;
            }
        }
    }
    out
}

fn canonical_assist_target_key(trimmed: &str) -> String {
    let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
    if let Ok(ticket) = ShareTicket::decode(token) {
        return ticket.address.endpoint_id.as_str().to_owned();
    }
    if let Ok(endpoint_id) = EndpointIdentity::parse(token) {
        return endpoint_id.as_str().to_owned();
    }
    trimmed.to_owned()
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建偏好存储目录失败：{err}"))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|err| format!("序列化偏好失败：{err}"))?;
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes).map_err(|err| format!("写入偏好临时文件失败：{err}"))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换偏好文件失败：{err}"));
    }
    Ok(())
}
