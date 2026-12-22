//! 显式隔离验收模式（`NNDESK_ACCEPTANCE_MODE` + `NNDESK_CONFIG_ROOT`）本机回环被控端与预置数据子模块。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    DefaultHostAuthVerifier, FileTransferService, HostSessionConfig, HostSessionOrchestrator,
    ShutdownDeadline,
    ports::{
        media::{DisplayInfo, VirtualDisplayPort},
        storage::{DeviceRepository, ThemePreference},
        system::ClipboardPort,
        transport::{PeerAddress, TransportEndpoint as _},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, Device, DeviceOs, EndpointIdentity, StreamProfile, TrustRecord,
};
use nndesk_infrastructure::CONFIG_ROOT_ENV_VAR;
use nndesk_media::{
    CaptureFactory, FrameBufferPool, has_audio_capture_endpoint, has_audio_playback_endpoint,
    has_paired_virtual_mic_endpoint,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint, build_share_ticket};
use tracing::{info, warn};

use crate::{
    acceptance_capturer::AcceptanceDesktopCapturer,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::DesktopRuntime,
    shared_peer::{current_device_os, display_infos_to_descriptors, generate_pin_entropy},
};

const ACCEPTANCE_MODE_ENV_VAR: &str = "NNDESK_ACCEPTANCE_MODE";

/// 仅用于 `NNDESK_ACCEPTANCE_MODE=session-loopback` 隔离验收的独立本机被控对端句柄。
pub(super) struct AcceptanceLoopbackHost {
    endpoint: Arc<IrohTransportEndpoint>,
    service: Arc<HostRuntimeService>,
    pub(super) peer_addr: PeerAddress,
    pub(super) share_ticket: String,
    pub(super) pin: String,
}

impl AcceptanceLoopbackHost {
    /// 拉起独立回环被控端供验收模式真实建链与推流，并在窗口退出后有界回收。
    pub(super) fn start(desktop_runtime: &DesktopRuntime) -> Option<Self> {
        let rt = desktop_runtime.runtime_handle.clone();
        let viewer_local_ep = desktop_runtime.endpoint.local_endpoint_id();
        let codec_caps = desktop_runtime.codec_report().host_capabilities();
        let displays = desktop_runtime.displays.clone();
        let download_dir = desktop_runtime.layout.root().join("acceptance-downloads");
        let vdisp_port: Arc<dyn VirtualDisplayPort> = desktop_runtime.virtual_display.clone();
        let power_control = Arc::clone(&desktop_runtime.power_control);
        let permission_checker = Arc::clone(&desktop_runtime.permission_checker);
        let clip_port: Option<Arc<dyn ClipboardPort>> = Some(desktop_runtime.clipboard.clone());
        let terminal_port = Arc::clone(&desktop_runtime.terminal_port);
        rt.block_on(rt.spawn(async move {
            let dxgi_probe_err = tokio::task::spawn_blocking(|| {
                let pool = FrameBufferPool::new(1, 16 * 1024 * 1024);
                CaptureFactory::create(Some(0), pool)
                    .err()
                    .map(|err| err.to_string())
            })
            .await
            .ok()
            .flatten();
            let use_synthetic_fallback = dxgi_probe_err.is_some();
            if let Some(err) = &dxgi_probe_err {
                warn!("DXGI desktop capture is restricted in acceptance loopback mode; switching to a 1280×720 simulated dynamic desktop frame source: {err}");
            }
            let effective_displays = if use_synthetic_fallback {
                vec![AcceptanceDesktopCapturer::display_info(1280, 720)]
            } else {
                displays
            };

            let endpoint = Arc::new(
                IrohTransportEndpoint::bind(EndpointConfig::loopback())
                    .await
                    .ok()?,
            );
            let peer_addr = endpoint.local_peer_address().ok()?;
            let host_config = HostSessionConfig {
                host_name: "nndesk-loopback-host".to_owned(),
                host_os: current_device_os(),
                capabilities: codec_caps,
                displays: display_infos_to_descriptors(&effective_displays),
                default_profile: StreamProfile::balanced(),
            };
            let mut access_policy = AccessPolicy::default();
            access_policy.trusted_peers.push(TrustRecord {
                peer_endpoint: viewer_local_ep,
                display_name: "nnDesk Loopback Viewer".to_owned(),
                granted_mode: AccessMode::FullControl,
                trusted_at: Utc::now(),
                expires_at: None,
                revoked: false,
            });
            let orchestrator = Arc::new(
                HostSessionOrchestrator::new(
                    access_policy,
                    host_config,
                    Arc::new(DefaultHostAuthVerifier),
                    Some(vdisp_port),
                )
                .ok()?,
            );
            let mut platform_caps = power_control.capabilities();
            platform_caps.supports_system_audio = has_audio_capture_endpoint();
            // 对齐桌面组合根：严格拆分同家族成对虚拟声卡直通能力与物理扬声器语音对讲能力。
            platform_caps.supports_mic_passthrough = has_paired_virtual_mic_endpoint();
            platform_caps.supports_voice_intercom = has_audio_playback_endpoint();
            platform_caps.supports_clipboard = true;
            platform_caps.supports_remote_terminal = true;
            if platform_caps.missing_permissions.is_empty() {
                platform_caps.missing_permissions =
                    permission_checker.check_permissions().missing_permissions;
            }
            orchestrator.set_platform_capabilities(platform_caps);

            let pin = orchestrator
                .rotate_temporary_pin(generate_pin_entropy().ok()?, Utc::now(), 1800, false)
                .ok()?
                .code()
                .to_owned();
            let mut deps = HostRuntimeDeps::production_with_power_control(
                Arc::clone(&endpoint),
                orchestrator,
                Arc::new(FileTransferService::new()),
                clip_port,
                effective_displays,
                download_dir,
                power_control,
            );
            deps.terminal_port = Some(terminal_port);
            if use_synthetic_fallback {
                deps.prefer_vram_zero_copy = false;
                deps.enable_audio_capture = false;
                deps.use_paired_capture_and_input = false;
                deps.capturer_builder =
                    Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(1280, 720))));
            }
            let service = HostRuntimeService::start(&tokio::runtime::Handle::current(), deps);
            let share_ticket = build_share_ticket(
                peer_addr.clone(),
                Some("nndesk-loopback-host".to_owned()),
                Some(current_device_os()),
            )
            .ok()?;
            Some(Self {
                endpoint,
                service,
                peer_addr,
                share_ticket,
                pin,
            })
        }))
        .ok()
        .flatten()
    }

    /// 验收窗口退出后有界关闭临时回环被控端。
    pub(super) fn shutdown(self, runtime: &tokio::runtime::Handle) {
        let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(3));
        let _ = runtime.block_on(runtime.spawn(async move {
            let _ = self.service.shutdown(deadline).await;
            let _ = self.endpoint.shutdown(deadline.as_instant()).await;
        }));
    }
}

/// 仅当 `NNDESK_CONFIG_ROOT` 显式隔离数据目录时才允许读取 `NNDESK_ACCEPTANCE_MODE`。
pub(super) fn resolve_isolated_acceptance_mode() -> Option<String> {
    let isolated_root = std::env::var_os(CONFIG_ROOT_ENV_VAR)
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !isolated_root {
        return None;
    }
    std::env::var(ACCEPTANCE_MODE_ENV_VAR)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

impl DesktopRuntime {
    /// 严格仅当 `NNDESK_CONFIG_ROOT` 非空且 `NNDESK_ACCEPTANCE_MODE` 为 `"e2e-host"` 或 `"session-loopback"` 时，
    /// 探测本机 `CaptureFactory::create(Some(0), ...)` 是否受沙箱会话 `0x80070005` 限制；
    /// 若报错则回退填充 `1920×1080` 拟真显示器描述并返回 `true`，未开启双环境变量时零行为变化。
    pub(crate) fn probe_acceptance_host_capture_fallback(
        displays: Vec<DisplayInfo>,
    ) -> (Vec<DisplayInfo>, bool) {
        let allow_fallback = matches!(
            resolve_isolated_acceptance_mode().as_deref(),
            Some("e2e-host" | "session-loopback")
        );
        if !allow_fallback {
            return (displays, false);
        }
        let pool = FrameBufferPool::new(1, 16 * 1024 * 1024);
        match CaptureFactory::create(Some(0), pool) {
            Ok(_) => (displays, false),
            Err(err) => {
                warn!(
                    "DXGI desktop capture is restricted in isolated acceptance mode; the controller/host services switch to a 1920×1080 simulated dynamic desktop frame source: {err}"
                );
                (
                    vec![AcceptanceDesktopCapturer::display_info(1920, 1080)],
                    true,
                )
            }
        }
    }
}

impl HostRuntimeDeps {
    /// 当隔离验收模式检测到 DXGI 采集受限时，将主被控采集源切至 `AcceptanceDesktopCapturer(1920, 1080)`，
    /// 100% 保留真实 `IrohTransportEndpoint`、`AccountSyncManager`、硬/软编码器、快速启动、ConPTY 与端口映射。
    pub(crate) fn apply_acceptance_capturer_fallback(&mut self, enabled: bool) {
        if !enabled {
            return;
        }
        self.prefer_vram_zero_copy = false;
        self.enable_audio_capture = false;
        self.use_paired_capture_and_input = false;
        self.capturer_builder =
            Arc::new(|_, _| Ok(Box::new(AcceptanceDesktopCapturer::new(1920, 1080))));
    }
}

/// 在显式隔离验收目录下预置浅/深主题偏好与示例设备条目（绝不将示例设备指向本机自身 `EndpointId`）。
pub(super) fn prepare_acceptance_fixture(
    desktop_runtime: &Arc<DesktopRuntime>,
    mode: &str,
    loopback_host: Option<&AcceptanceLoopbackHost>,
) {
    if mode == "e2e-host" {
        info!(
            acceptance_mode = mode,
            "Isolated E2E real host mode ready (skipping demo device preset)"
        );
        return;
    }
    let target_theme = match mode {
        "console-light" => Some(ThemePreference::Light),
        "console-dark" => Some(ThemePreference::Dark),
        _ => None,
    };
    if let Some(theme) = target_theme {
        let current = desktop_runtime.ui_bridge().settings();
        let mut updated = current.clone();
        updated.theme = theme;
        let _ = desktop_runtime
            .ui_bridge()
            .save_settings(updated, current.revision);
    }

    if desktop_runtime.cached_devices().is_empty() {
        let now = Utc::now();
        let (target_ep, target_addrs) = match loopback_host {
            Some(host) => (
                host.peer_addr.endpoint_id.clone(),
                host.peer_addr.direct_addrs.clone(),
            ),
            None => (
                EndpointIdentity::parse("nndesk_demo_online_win_fedcba9876543210")
                    .unwrap_or_else(|_| desktop_runtime.endpoint.local_endpoint_id()),
                vec!["127.0.0.1:0".to_owned()],
            ),
        };
        let mut seeded = Vec::new();
        if let Ok(mut local_dev) = Device::new("bwy-bjb", target_ep, DeviceOs::Windows, now) {
            local_dev.favorite = true;
            local_dev.mark_online(target_addrs, now);
            let _ = desktop_runtime
                .runtime_handle
                .block_on(DeviceRepository::save_device(
                    &*desktop_runtime.device_repo,
                    &local_dev,
                ));
            seeded.push(local_dev);
        }
        if let Ok(offline_ep) = EndpointIdentity::parse("nndesk_demo_offline_mac_0123456789abcdef")
            && let Ok(offline_dev) = Device::new("studio-mac", offline_ep, DeviceOs::MacOs, now)
        {
            let _ = desktop_runtime
                .runtime_handle
                .block_on(DeviceRepository::save_device(
                    &*desktop_runtime.device_repo,
                    &offline_dev,
                ));
            seeded.push(offline_dev);
        }
        if !seeded.is_empty() {
            desktop_runtime.set_cached_devices(seeded);
        }
    }
    info!(
        acceptance_mode = mode,
        "Isolated acceptance mode data preset finished"
    );
}
