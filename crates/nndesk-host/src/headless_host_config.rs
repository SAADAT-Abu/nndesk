//! 无头被控端配置模型、平台能力探测与 `HeadlessHostRuntime` 只读访问器（`headless_host` 子模块）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    AssistAuthMode, AudioEndpointPort, HostSessionOrchestrator,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort},
        system::{HostPowerControlPort, SleepInhibitPort},
        transport::TransportEndpoint,
    },
};
use nndesk_domain::EndpointIdentity;
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, MasterKeyProvider, NodeIdentityStore,
    SqliteDeviceRepository, SystemClipboardPort, SystemControlAdapter, TomlSettingsStore,
    UnattendedPasswordStore, create_sleep_inhibitor,
};
use nndesk_media::{
    IsolatedCodecProbeOutcome, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};

/// 可选编解码探测覆盖；生产为 `None`，测试/诊断可注入受控探针而复用相同发布流程。
pub type CodecProbeOverride =
    Arc<dyn Fn(bool) -> IsolatedCodecProbeOutcome + Send + Sync + 'static>;
use nndesk_protocol::HostPlatformCapabilities;
use nndesk_transport::IrohTransportEndpoint;
use tracing::warn;

use super::HeadlessHostRuntime;
use crate::{
    session_pumps::{CapturerFactoryFn, InjectorFactoryFn},
    shared_peer::generate_pin_entropy,
    terminal_ipc::RemoteTerminalBackend,
};

/// 按当前操作系统与启用模块构建真实宿主机平台能力声明：
/// - `supports_mic_passthrough` 严格要求存在同家族成对虚拟声卡（绝不以物理扬声器冒充）；
/// - `supports_voice_intercom` 独立反映本机扬声器语音对讲外放能力。
pub fn detect_host_platform_capabilities(
    supports_virtual_display: bool,
    supports_system_audio: bool,
    supports_clipboard: bool,
) -> HostPlatformCapabilities {
    let mic_ok = has_paired_virtual_mic_endpoint();
    let intercom_ok = has_audio_playback_endpoint();
    #[cfg(target_os = "windows")]
    {
        HostPlatformCapabilities {
            supports_privacy_screen: true,
            supports_lock_input: true,
            supports_host_mute: true,
            supports_virtual_display,
            supports_ctrl_alt_del: true,
            supports_system_audio,
            supports_clipboard,
            supports_mic_passthrough: mic_ok,
            supports_voice_intercom: intercom_ok,
            supports_display_mode_switch: true,
            supports_display_scale_switch: true,
            supports_quick_launch: true,
            supports_remote_terminal: true,
            missing_permissions: Vec::new(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = supports_virtual_display;
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: true,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio,
            supports_clipboard,
            supports_mic_passthrough: mic_ok,
            supports_voice_intercom: intercom_ok,
            supports_remote_terminal: true,
            ..HostPlatformCapabilities::default()
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = supports_virtual_display;
        HostPlatformCapabilities {
            supports_privacy_screen: false,
            supports_lock_input: false,
            supports_host_mute: true,
            supports_virtual_display: false,
            supports_ctrl_alt_del: false,
            supports_system_audio,
            supports_clipboard,
            supports_mic_passthrough: mic_ok,
            supports_voice_intercom: intercom_ok,
            supports_remote_terminal: true,
            ..HostPlatformCapabilities::default()
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (
            supports_virtual_display,
            supports_system_audio,
            mic_ok,
            intercom_ok,
        );
        HostPlatformCapabilities {
            supports_clipboard,
            ..HostPlatformCapabilities::default()
        }
    }
}

/// 根据显式覆盖、访问策略与 Vault 无人值守密钥加载结果推导生效的 `AssistAuthMode`。
pub fn resolve_assist_auth_mode(
    explicit: Option<AssistAuthMode>,
    allow_unattended: bool,
    has_unattended_secret: bool,
) -> AssistAuthMode {
    if let Some(mode) = explicit {
        return mode;
    }
    if allow_unattended && has_unattended_secret {
        AssistAuthMode::Both
    } else {
        AssistAuthMode::TempPinOnly
    }
}

/// 无头被控端运行装配选项。
#[derive(Clone)]
pub struct HeadlessHostConfig {
    pub layout: DataDirLayout,
    pub loopback_only: bool,
    pub prefer_hardware_encoder: bool,
    pub prefer_vram_zero_copy: bool,
    pub enable_audio_capture: bool,
    pub allow_file_transfer: bool,
    pub follow_input_desktop: bool,
    pub assist_auth_mode: Option<AssistAuthMode>,
    pub platform_capabilities_override: Option<HostPlatformCapabilities>,
    pub displays_override: Option<Vec<DisplayInfo>>,
    pub master_key_provider: Option<Arc<dyn MasterKeyProvider>>,
    pub virtual_display: Option<Arc<dyn VirtualDisplayPort>>,
    pub system_virtual_display: Option<Arc<nndesk_infrastructure::SystemVirtualDisplayPort>>,
    pub audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub sleep_inhibitor: Option<Arc<dyn SleepInhibitPort>>,
    pub terminal_backend: RemoteTerminalBackend,
    pub clipboard: Option<Arc<SystemClipboardPort>>,
    pub system_control: Option<SystemControlAdapter>,
    pub power_control_override: Option<Arc<dyn HostPowerControlPort>>,
    pub capturer_factory: Option<CapturerFactoryFn>,
    pub injector_factory: Option<InjectorFactoryFn>,
    /// 可选编码器候选构造覆盖（仅测试/诊断注入使用，生产必须为 `None`）。
    pub encoder_override: Option<nndesk_media::EncoderSelectionOverride>,
    /// 可选编解码探测覆盖（仅测试/诊断注入使用，生产必须为 `None`）。
    pub codec_probe_override: Option<CodecProbeOverride>,
}

impl HeadlessHostConfig {
    pub fn production(layout: DataDirLayout, loopback_only: bool) -> Self {
        Self {
            layout,
            loopback_only,
            prefer_hardware_encoder: true,
            prefer_vram_zero_copy: cfg!(any(windows, target_os = "macos")),
            enable_audio_capture: true,
            allow_file_transfer: true,
            follow_input_desktop: false,
            assist_auth_mode: None,
            platform_capabilities_override: None,
            displays_override: None,
            master_key_provider: None,
            virtual_display: None,
            system_virtual_display: None,
            audio_endpoint: None,
            sleep_inhibitor: (!loopback_only).then(create_sleep_inhibitor),
            terminal_backend: RemoteTerminalBackend::default(),
            clipboard: None,
            system_control: None,
            power_control_override: None,
            capturer_factory: None,
            injector_factory: None,
            encoder_override: None,
            codec_probe_override: None,
        }
    }
}

impl HeadlessHostRuntime {
    pub fn local_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint.local_endpoint_id()
    }

    pub fn layout(&self) -> &DataDirLayout {
        &self.layout
    }

    pub fn initial_pin(&self) -> &str {
        &self.initial_pin
    }

    pub fn unattended_secret_loaded(&self) -> bool {
        self.unattended_secret_loaded
    }

    pub fn assist_auth_mode(&self) -> AssistAuthMode {
        self.orchestrator.assist_auth_mode()
    }

    pub fn platform_capabilities(&self) -> HostPlatformCapabilities {
        self.orchestrator.platform_capabilities()
    }

    pub fn endpoint(&self) -> &Arc<IrohTransportEndpoint> {
        &self.endpoint
    }

    pub fn device_repo(&self) -> &Arc<SqliteDeviceRepository> {
        &self.device_repo
    }

    pub fn settings_store(&self) -> &Arc<TomlSettingsStore> {
        &self.settings_store
    }

    pub fn vault(&self) -> &Arc<EncryptedSecretVault> {
        &self.vault
    }

    pub fn identity_store(&self) -> &NodeIdentityStore {
        &self.identity_store
    }

    pub fn password_store(&self) -> &UnattendedPasswordStore {
        &self.password_store
    }

    pub fn virtual_display(&self) -> &Arc<dyn VirtualDisplayPort> {
        &self.virtual_display
    }

    /// 读取运行时首选虚拟显示驱动，`None` 表示已恢复自动选择。
    pub fn preferred_virtual_display(&self) -> Option<String> {
        self.system_virtual_display
            .as_ref()
            .and_then(|display| display.preferred_driver())
    }

    /// 读取运行时首选虚拟麦克风，`None` 表示已恢复自动选择。
    pub fn preferred_virtual_audio(&self) -> Option<String> {
        self.preferred_virtual_mic
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn orchestrator(&self) -> &Arc<HostSessionOrchestrator> {
        &self.orchestrator
    }

    pub async fn active_session_count(&self) -> usize {
        self.active_sessions.lock().await.len()
    }

    /// 随活跃远控连接数自动开启或释放宿主机防休眠与防息屏句柄。
    pub(super) fn sync_sleep_inhibition(&self, active_count: usize) {
        let Some(ref inhibitor) = self.sleep_inhibitor else {
            return;
        };
        let want = active_count > 0;
        if inhibitor.is_inhibited() == want {
            return;
        }
        let reason = if want {
            "nnDesk keeps the host awake with the screen on during active remote sessions"
        } else {
            "All nnDesk remote sessions have disconnected"
        };
        if let Err(err) = inhibitor.set_inhibited(want, reason) {
            warn!(
                want,
                "Failed to sync the headless host sleep prevention state: {err}"
            );
        }
    }
}

/// 启动临时 PIN 自动续期任务（输入桌面跟随已下沉至各专用采集/输入/剪贴板线程内部，避免在随机 Tokio 池线程空切桌面）。
pub(super) fn spawn_maintenance_tasks(
    runtime: &tokio::runtime::Handle,
    host: &Arc<HeadlessHostRuntime>,
    _follow_input_desktop: bool,
) {
    let pin_orch = Arc::clone(&host.orchestrator);
    let pin_cancel = host.cancel.clone();
    runtime.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = pin_cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Ok(entropy) = generate_pin_entropy() {
                        let _ = pin_orch.ensure_fresh_temporary_pin(entropy, Utc::now());
                    }
                }
            }
        }
    });
}

pub(super) fn format_peer_ticket_summary(endpoint: &IrohTransportEndpoint) -> String {
    match endpoint.local_peer_address() {
        Ok(addr) => {
            let relay = addr.relay_url.as_deref().unwrap_or("none");
            format!(
                "node={} relay={} direct_addrs={}",
                addr.endpoint_id.short_label(),
                relay,
                addr.direct_addrs.len()
            )
        }
        Err(err) => format!(
            "node={} addr_unavailable=({err})",
            endpoint.local_endpoint_id().short_label()
        ),
    }
}
