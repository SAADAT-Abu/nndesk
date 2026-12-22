//! 主控制台「虚拟外设与驱动」桥接实现（`ui_bridge` 子模块）：
//! - 将基础设施层只读 `DriverHealthReport` 映射为 UI 层 `PeripheralDriverSnapshot`；
//! - 在刷新与驱动安装/启用完成后实时回写本机 `host_orchestrator` 的 `HostPlatformCapabilities`，
//!   让用户装完虚拟屏或虚拟声卡后无需重启应用即可立即生效；
//! - 严格校验外部驱动下载链接仅允许 `https://` 并复用受控浏览器打开入口。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    DriverHealthReport, DriverSetupAction, MTT_VDD_OFFICIAL_URL, VB_CABLE_OFFICIAL_URL,
    VirtualAudioDriverHealth, VirtualAudioFamily, VirtualDisplayDriverHealth,
    launch_elevated_host_driver_setup, probe_driver_health, updater::open_url_in_browser,
};
use nndesk_media::{
    has_audio_capture_endpoint, has_audio_playback_endpoint, has_paired_virtual_mic_endpoint,
};
use nndesk_protocol::HostPlatformCapabilities;
use nndesk_ui::{
    DriverChoiceOption, DriverReadiness, PeripheralDriverSnapshot, VirtualAudioDriverSummary,
    VirtualDisplayDriverSummary,
};

use super::DesktopUiBridge;

/// 纯函数：将底层 `DriverHealthReport` 按自动选择偏好映射为设置页展示所需的 `PeripheralDriverSnapshot`。
pub fn map_driver_health_to_snapshot(report: &DriverHealthReport) -> PeripheralDriverSnapshot {
    map_driver_health_to_snapshot_with_prefs(report, None, None)
}

/// 纯函数：结合用户选定的首选虚拟屏与首选虚拟声卡标识，将 `DriverHealthReport` 映射为 `PeripheralDriverSnapshot`。
///
/// 设计取舍：
/// - 完整透传 `available_display_drivers` 与 `available_audio_drivers`，让「设置 → 驱动」下拉框直观展示本机全部可用驱动；
/// - 即使已复用第三方驱动（如 UU/ToDesk）处于 `Ready` 态，仍保留官方下载入口与未激活的 Steam WHQL 启用能力，
///   用户可随时安装/切换到官方推荐驱动；
/// - 若用户曾指定的首选驱动当前已卸载或离线，自动平滑回退到首选可用驱动并在详情中如实提示，绝不阻塞使用。
pub fn map_driver_health_to_snapshot_with_prefs(
    report: &DriverHealthReport,
    preferred_display: Option<&str>,
    preferred_audio: Option<&str>,
) -> PeripheralDriverSnapshot {
    let pref_display = normalize_selector(preferred_display);
    let pref_audio = normalize_selector(preferred_audio);

    let display_options: Vec<DriverChoiceOption> = report
        .available_display_drivers
        .iter()
        .map(|entry| DriverChoiceOption {
            id: entry.id.clone(),
            label: entry.display_name.clone(),
            detail: entry.detail.clone().unwrap_or_else(|| {
                if entry.ready {
                    "Ready".to_owned()
                } else {
                    "Permission limited · needs repair".to_owned()
                }
            }),
            ready: entry.ready,
        })
        .collect();

    let virtual_display = match &report.virtual_display {
        VirtualDisplayDriverHealth::Ready { driver_name } => {
            let matched_option = pref_display.and_then(|sel| {
                display_options.iter().find(|opt| {
                    opt.id.eq_ignore_ascii_case(sel) || opt.label.eq_ignore_ascii_case(sel)
                })
            });
            let (effective_label, detail) = match matched_option {
                Some(chosen) if chosen.ready => (
                    chosen.label.clone(),
                    format!("In effect · {}", chosen.label),
                ),
                Some(_) => (
                    driver_name.clone(),
                    format!(
                        "The previously selected driver has limited permissions; fell back automatically · {driver_name}"
                    ),
                ),
                None if pref_display.is_some() => (
                    driver_name.clone(),
                    format!(
                        "The previously selected driver is unavailable; fell back automatically · {driver_name}"
                    ),
                ),
                None => (driver_name.clone(), format!("Ready · {driver_name}")),
            };
            VirtualDisplayDriverSummary {
                readiness: DriverReadiness::Ready,
                driver_label: effective_label,
                detail,
                can_install_bundled: report.bundled_vdd_available,
                download_url: Some(MTT_VDD_OFFICIAL_URL.to_owned()),
                available_drivers: display_options,
                managed_vdd_installed: report.managed_vdd_installed,
            }
        }
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name,
            detail,
        } => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: driver_name.clone(),
            detail: detail.clone(),
            can_install_bundled: report.bundled_vdd_available,
            download_url: Some(MTT_VDD_OFFICIAL_URL.to_owned()),
            available_drivers: display_options,
            managed_vdd_installed: report.managed_vdd_installed,
        },
        VirtualDisplayDriverHealth::NotInstalled => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: if report.bundled_vdd_available {
                "Not installed · install the built-in virtual display driver with one click to enable super displays and headless remote control".to_owned()
            } else {
                "Not installed · install it to use super displays and headless remote control"
                    .to_owned()
            },
            can_install_bundled: report.bundled_vdd_available,
            download_url: Some(MTT_VDD_OFFICIAL_URL.to_owned()),
            available_drivers: display_options,
            managed_vdd_installed: report.managed_vdd_installed,
        },
        VirtualDisplayDriverHealth::UnsupportedPlatform { detail } => VirtualDisplayDriverSummary {
            readiness: DriverReadiness::Unsupported,
            driver_label: String::new(),
            detail: detail.clone(),
            can_install_bundled: false,
            download_url: None,
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        },
    };

    let audio_options: Vec<DriverChoiceOption> = report
        .available_audio_drivers
        .iter()
        .map(|route| DriverChoiceOption {
            id: route.capture_device_id.clone(),
            label: format_audio_driver_option_label(route.family, &route.capture_device_name),
            detail: format!(
                "Inject {} → record {}",
                route.render_device_name, route.capture_device_name
            ),
            ready: true,
        })
        .collect();
    let has_steam_ready = report
        .available_audio_drivers
        .iter()
        .any(|route| route.family == VirtualAudioFamily::SteamStreaming);

    let virtual_audio = match &report.virtual_audio {
        VirtualAudioDriverHealth::Ready {
            family_name,
            capture_device_name,
            ..
        } => {
            let selected_route = pref_audio.and_then(|sel| {
                let stripped_sel = strip_audio_host_prefix(sel);
                report.available_audio_drivers.iter().find(|route| {
                    let cap_id = strip_audio_host_prefix(&route.capture_device_id);
                    let ren_id = strip_audio_host_prefix(&route.render_device_id);
                    route.capture_device_id.eq_ignore_ascii_case(sel)
                        || cap_id.eq_ignore_ascii_case(stripped_sel)
                        || route.capture_device_name.eq_ignore_ascii_case(sel)
                        || route.render_device_id.eq_ignore_ascii_case(sel)
                        || ren_id.eq_ignore_ascii_case(stripped_sel)
                        || route.render_device_name.eq_ignore_ascii_case(sel)
                })
            });
            let (effective_label, detail) = if let Some(route) = selected_route {
                (
                    route.family.display_name().to_owned(),
                    format!(
                        "In effect · {} ({})",
                        route.family.display_name(),
                        route.capture_device_name
                    ),
                )
            } else if pref_audio.is_some() {
                (
                    family_name.clone(),
                    format!("The previously selected sound card is offline; fell back automatically · {family_name} ({capture_device_name})"),
                )
            } else {
                (
                    family_name.clone(),
                    format!("Ready · {family_name} ({capture_device_name})"),
                )
            };
            VirtualAudioDriverSummary {
                readiness: DriverReadiness::Ready,
                driver_label: effective_label,
                detail,
                can_enable_steam_audio: report.steam_audio_available && !has_steam_ready,
                vb_cable_url: Some(VB_CABLE_OFFICIAL_URL.to_owned()),
                available_drivers: audio_options,
            }
        }
        VirtualAudioDriverHealth::SteamDriverAvailable { .. } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::ActionAvailable,
            driver_label: "Steam virtual sound card".to_owned(),
            detail: "Steam driver detected on this computer · the virtual sound card can be enabled with one click".to_owned(),
            can_enable_steam_audio: true,
            vb_cable_url: Some(VB_CABLE_OFFICIAL_URL.to_owned()),
            available_drivers: audio_options,
        },
        VirtualAudioDriverHealth::NotConfigured { download_url } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: String::new(),
            detail: "Not configured · speaker-only voice chat available".to_owned(),
            can_enable_steam_audio: report.steam_audio_available,
            vb_cable_url: Some(download_url.clone())
                .filter(|url| !url.trim().is_empty())
                .or_else(|| Some(VB_CABLE_OFFICIAL_URL.to_owned())),
            available_drivers: audio_options,
        },
        VirtualAudioDriverHealth::UnsupportedPlatform { detail } => VirtualAudioDriverSummary {
            readiness: DriverReadiness::Unsupported,
            driver_label: String::new(),
            detail: detail.clone(),
            can_enable_steam_audio: false,
            vb_cable_url: None,
            available_drivers: Vec::new(),
        },
    };

    PeripheralDriverSnapshot {
        virtual_display,
        virtual_audio,
        busy_action: None,
        last_error: None,
    }
}

/// 归一化驱动选择器字符串，忽略空串、`"auto"` 及 `"default"`。
fn normalize_selector(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| {
        !value.is_empty()
            && !value.eq_ignore_ascii_case("auto")
            && !value.eq_ignore_ascii_case("default")
    })
}

/// 剥离 `cpal` 端点 ID 可能携带的宿主前缀，与 Windows COM 裸 Endpoint ID 精确对齐。
fn strip_audio_host_prefix(selector: &str) -> &str {
    for prefix in ["wasapi:", "coreaudio:", "alsa:", "pipewire:", "jack:"] {
        if let Some(rest) = selector
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .and_then(|_| selector.get(prefix.len()..))
        {
            return rest.trim();
        }
    }
    selector
}

/// 将虚拟声卡家族与完整 Windows 端点友好名压缩为下拉框内清晰无截断的短标签（保留多通道区分度）。
fn format_audio_driver_option_label(
    family: VirtualAudioFamily,
    capture_device_name: &str,
) -> String {
    let short_family = match family {
        VirtualAudioFamily::Nndesk => "NNDesk",
        VirtualAudioFamily::VbCable => "VB-Cable",
        VirtualAudioFamily::SteamStreaming => "Steam",
        VirtualAudioFamily::Voicemeeter => "VoiceMeeter",
        VirtualAudioFamily::UuRemote => "UU Remote",
        VirtualAudioFamily::ToDesk => "ToDesk",
        VirtualAudioFamily::GenericVirtual => "Virtual sound card",
    };
    let trimmed = capture_device_name.trim();
    if trimmed.is_empty() {
        return family.display_name().to_owned();
    }
    let prefix_part = trimmed
        .split_once('(')
        .map(|(head, _)| head.trim())
        .filter(|head| !head.is_empty());
    let is_generic_head = |head: &str| {
        let lower = head.to_lowercase();
        matches!(
            lower.as_str(),
            "microphone"
                | "mic"
                | "line"
                | "line in"
                | "audio"
                | "input"
                | "output"
                | "麦克风"
                | "麦克风阵列"
                | "线路"
                | "线路输入"
        )
    };
    if let Some(head) = prefix_part
        && !is_generic_head(head)
    {
        if head
            .to_lowercase()
            .starts_with(&short_family.to_lowercase())
        {
            return head.to_owned();
        }
        return format!("{short_family} · {head}");
    }
    if trimmed
        .to_lowercase()
        .starts_with(&short_family.to_lowercase())
    {
        trimmed.to_owned()
    } else {
        format!("{short_family} · {trimmed}")
    }
}

/// 纯函数：将最新驱动健康探测结果实时同步至宿主机 `HostPlatformCapabilities`，确保免重启即刻生效。
///
/// 设计原因：冷启动与手动刷新驱动共用同一套纯映射，同时更新虚拟屏、虚拟麦、语音对讲与系统音频环回能力位，
/// 消除冷启动 `PermissionRestricted` 漂移与无头主机刚启用虚拟声卡后系统音频位滞后。
pub fn sync_host_capabilities_from_driver_report(
    caps: &mut HostPlatformCapabilities,
    report: &DriverHealthReport,
    media_paired_virtual_mic_ready: bool,
    has_playback_endpoint: bool,
    has_capture_endpoint: bool,
) {
    caps.supports_virtual_display = matches!(
        report.virtual_display,
        VirtualDisplayDriverHealth::Ready { .. }
    );
    caps.supports_mic_passthrough =
        matches!(report.virtual_audio, VirtualAudioDriverHealth::Ready { .. })
            || media_paired_virtual_mic_ready;
    caps.supports_voice_intercom = has_playback_endpoint;
    caps.supports_system_audio = has_capture_endpoint;
}

/// 严格校验外部驱动下载链接：仅放行非空、无空白或控制字符的安全 `https://` URL，拒绝 `http://`、`file://` 等协议。
pub fn validate_external_driver_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with("https://")
        || trimmed.len() <= "https://".len()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("Only secure official HTTPS driver page links may be opened".to_owned());
    }
    Ok(trimmed)
}

impl DesktopUiBridge {
    /// 0ms 读取内存缓存的虚拟外设与驱动健康快照（供 GPUI 主线程高频刷新使用）。
    pub(super) fn peripheral_driver_snapshot_impl(&self) -> PeripheralDriverSnapshot {
        self.runtime
            .cached_peripheral_drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 主动探测本机虚拟外设驱动健康状态、更新缓存并实时同步本机 `host_orchestrator` 能力位。
    pub(super) fn refresh_peripheral_drivers_impl(
        &self,
    ) -> Result<PeripheralDriverSnapshot, String> {
        let report = probe_driver_health();
        let prefs = self.runtime.prefs.ui_preferences();
        let snapshot = map_driver_health_to_snapshot_with_prefs(
            &report,
            prefs.preferred_virtual_display_driver.as_deref(),
            prefs.preferred_virtual_audio_driver.as_deref(),
        );
        *self
            .runtime
            .cached_driver_report
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(report.clone());
        *self
            .runtime
            .cached_peripheral_drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = snapshot.clone();

        let mut caps = self.runtime.host_orchestrator.platform_capabilities();
        sync_host_capabilities_from_driver_report(
            &mut caps,
            &report,
            has_paired_virtual_mic_endpoint(),
            has_audio_playback_endpoint(),
            has_audio_capture_endpoint(),
        );
        self.runtime
            .host_orchestrator
            .set_platform_capabilities(caps);
        if let Some(ref svc) = self.runtime.service_host {
            svc.refresh_drivers_and_broadcast_async();
        } else {
            let host_service = std::sync::Arc::clone(&self.runtime.host_service);
            self.runtime.runtime_handle.spawn(async move {
                let _ = host_service.broadcast_host_info().await;
            });
        }
        Ok(snapshot)
    }

    /// 通过受控 UAC 提权执行 `nndesk-host.exe --setup-vdd` 安装/修复随包虚拟屏驱动，并实时刷新能力位。
    pub(super) fn install_virtual_display_driver_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::SetupVdd)
            .map_err(|err| format!("Failed to install the virtual display driver: {err}"))?;
        let snapshot = self.refresh_peripheral_drivers_impl()?;
        if snapshot.virtual_display.readiness == DriverReadiness::Ready {
            let label = snapshot.virtual_display.driver_label.trim();
            if label.is_empty() {
                Ok(
                    "The virtual display driver is installed and ready to use without a restart"
                        .to_owned(),
                )
            } else {
                Ok(format!(
                    "Virtual display driver ready: {label} (usable without a restart)"
                ))
            }
        } else {
            Ok("Virtual display driver installation ran. If the system is still initializing, click refresh later".to_owned())
        }
    }

    /// 通过受控 UAC 提权执行 `nndesk-host.exe --setup-steam-audio` 启用本机 Steam 虚拟声卡，并实时刷新能力位。
    pub(super) fn enable_steam_virtual_audio_impl(&self) -> Result<String, String> {
        launch_elevated_host_driver_setup(DriverSetupAction::SetupSteamAudio)
            .map_err(|err| format!("Failed to enable the Steam virtual sound card: {err}"))?;
        let snapshot = self.refresh_peripheral_drivers_impl()?;
        if snapshot.virtual_audio.readiness == DriverReadiness::Ready {
            let label = snapshot.virtual_audio.driver_label.trim();
            if label.is_empty() {
                Ok("The Steam virtual sound card is enabled and ready; the virtual microphone works without a restart".to_owned())
            } else {
                Ok(format!(
                    "Steam virtual sound card ready: {label} (the virtual microphone works without a restart)"
                ))
            }
        } else {
            Ok("Enabling the Steam virtual sound card ran. If the audio endpoint is not ready yet, click refresh later".to_owned())
        }
    }

    /// 安全校验 `https://` 协议后使用系统默认浏览器打开外部驱动官方下载页。
    pub(super) fn open_external_driver_url_impl(&self, url: &str) -> Result<(), String> {
        let safe_url = validate_external_driver_url(url)?;
        open_url_in_browser(safe_url)
            .map_err(|err| format!("Failed to open the external driver page: {err}"))
    }
}
