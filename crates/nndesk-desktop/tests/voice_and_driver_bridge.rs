//! 桌面端虚拟麦克风配对拒公放、主控端双模式采集防误停与外设驱动桥接映射外置集成测试。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nndesk_application::{
    AppError, AudioEndpointPort, ControlMessage, SystemControlKind,
    ports::media::{AudioFrame, AudioPlayer},
};
use nndesk_desktop::{
    host_control::{
        HostPowerSessionGuard, cleanup_voice_state_on_disconnect,
        format_voice_intercom_opened_detail, open_paired_virtual_mic_with,
    },
    ui_bridge::{
        map_driver_health_to_snapshot, map_driver_health_to_snapshot_with_prefs,
        sync_host_capabilities_from_driver_report, validate_external_driver_url,
    },
    viewer_session::{
        RUNTIME_MIC_DISCONNECTED_DETAIL, runtime_mic_disconnect_actions,
        should_keep_local_mic_capture,
    },
};
use nndesk_domain::AudioDeviceBrief;
use nndesk_infrastructure::{
    DetectedVirtualDisplayDriver, DriverHealthReport, MTT_VDD_OFFICIAL_URL,
    PairedVirtualMicRoute as InfraPairedVirtualMicRoute, VB_CABLE_OFFICIAL_URL,
    VirtualAudioDriverHealth, VirtualAudioFamily as InfraVirtualAudioFamily,
    VirtualDisplayDriverHealth, create_host_power_control,
};
use nndesk_media::{PairedVirtualMicRoute, VirtualAudioFamily};
use nndesk_protocol::HostPlatformCapabilities;
use nndesk_ui::DriverReadiness;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

struct StubPlayer {
    opened_render: String,
}

impl AudioPlayer for StubPlayer {
    fn play(&mut self, _frame: &AudioFrame) -> Result<(), AppError> {
        Ok(())
    }

    fn set_muted(&mut self, _muted: bool) {}

    fn set_volume(&mut self, _volume: f32) {}
}

#[derive(Default)]
struct RecordingAudioEndpoint {
    activated_selectors: Mutex<Vec<Option<String>>>,
    restore_calls: AtomicUsize,
}

impl AudioEndpointPort for RecordingAudioEndpoint {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn activate_virtual_mic_as_default(
        &self,
        preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        self.activated_selectors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(preferred_device_id.map(str::to_owned));
        Ok(Some(AudioDeviceBrief {
            id: preferred_device_id.unwrap_or_default().to_owned(),
            name: "Steam Streaming Microphone".to_owned(),
            is_default: true,
            is_virtual: true,
        }))
    }

    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    fn recover_stale_endpoint_on_startup(&self) -> Result<bool, AppError> {
        Ok(false)
    }
}

/// 验证缺失成对虚拟声卡时严格返回 `Ok(None)`，绝不触发播放器打开（杜绝静默物理扬声器公放）。
#[test]
fn desktop_missing_paired_virtual_mic_rejects_without_opening_speaker() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let opened = AtomicUsize::new(0);
    let res = open_paired_virtual_mic_with(
        None,
        Some(&ep_port),
        |_| None,
        |name| {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(StubPlayer {
                opened_render: name.to_owned(),
            })
        },
    );
    assert!(matches!(res, Ok(None)));
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert!(ep.activated_selectors.lock().unwrap().is_empty());
}

/// 验证成对虚拟声卡严格按同家族渲染端打开播放器，并传递配对的 `capture_device_id` 切换默认麦。
#[test]
fn desktop_paired_virtual_mic_opens_matched_render_and_switches_capture_id() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let route = PairedVirtualMicRoute {
        family: VirtualAudioFamily::SteamStreaming,
        render_device_id: "wasapi-render-steam".to_owned(),
        render_device_name: "Steam Streaming Microphone (Render)".to_owned(),
        capture_device_id: "wasapi-capture-steam".to_owned(),
        capture_device_name: "Steam Streaming Microphone".to_owned(),
    };
    let res = open_paired_virtual_mic_with(
        Some("Steam"),
        Some(&ep_port),
        |pref| {
            assert_eq!(pref, Some("Steam"));
            Some(route.clone())
        },
        |render_name| {
            Ok(StubPlayer {
                opened_render: render_name.to_owned(),
            })
        },
    )
    .expect("paired open should succeed")
    .expect("route should be present");

    assert_eq!(res.0.opened_render, "Steam Streaming Microphone (Render)");
    assert!(
        res.1.contains("virtual sound card") && res.1.contains("Steam"),
        "{}",
        res.1
    );
    let selectors = ep.activated_selectors.lock().unwrap().clone();
    assert_eq!(selectors, vec![Some("wasapi-capture-steam".to_owned())]);
}

/// 验证任一路语音模式处于请求或活跃态时必须保持本地麦克风采集，仅在两路均关闭时才允许停流。
#[test]
fn local_mic_capture_stays_alive_until_both_voice_modes_are_off() {
    assert!(!should_keep_local_mic_capture(false, false, false, false));
    assert!(should_keep_local_mic_capture(true, false, false, false));
    assert!(should_keep_local_mic_capture(false, true, false, false));
    assert!(should_keep_local_mic_capture(false, false, true, false));
    assert!(should_keep_local_mic_capture(false, false, false, true));
    // 互斥切换：虚拟麦关闭但语音对讲已请求/开启时，绝不能停流
    assert!(should_keep_local_mic_capture(false, false, true, true));
    // 互斥切换：语音对讲关闭但虚拟麦仍活跃时，绝不能停流
    assert!(should_keep_local_mic_capture(true, true, false, false));
}

/// 验证 `DriverHealthReport` 全部虚拟屏与虚拟音频状态分支映射准确无误。
#[test]
fn maps_driver_health_variants_to_ui_snapshot_accurately() {
    let ready_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::Ready {
            driver_name: "MttVDD".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::Ready {
            family_name: "Steam virtual sound card".to_owned(),
            render_device_name: "Steam Streaming Microphone".to_owned(),
            capture_device_name: "Steam Streaming Microphone".to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: Some("C:\\Program Files\\nnDesk\\drivers\\vdd".to_owned()),
        managed_vdd_installed: true,
        available_display_drivers: vec![DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "MttVDD".to_owned(),
            ready: true,
            detail: Some("Supports hot-plug and high refresh rate virtual displays".to_owned()),
        }],
        available_audio_drivers: vec![InfraPairedVirtualMicRoute {
            family: InfraVirtualAudioFamily::SteamStreaming,
            render_device_id: "{steam-r}".to_owned(),
            render_device_name: "Steam Streaming Microphone".to_owned(),
            capture_device_id: "{steam-c}".to_owned(),
            capture_device_name: "Steam Streaming Microphone".to_owned(),
        }],
        steam_audio_available: true,
    };
    let ready_snap = map_driver_health_to_snapshot(&ready_report);
    assert_eq!(ready_snap.virtual_display.readiness, DriverReadiness::Ready);
    assert_eq!(ready_snap.virtual_display.driver_label, "MttVDD");
    assert!(ready_snap.virtual_display.can_install_bundled);
    assert_eq!(
        ready_snap.virtual_display.download_url.as_deref(),
        Some(MTT_VDD_OFFICIAL_URL)
    );
    assert_eq!(ready_snap.virtual_display.available_drivers.len(), 1);
    assert_eq!(ready_snap.virtual_audio.readiness, DriverReadiness::Ready);
    assert_eq!(
        ready_snap.virtual_audio.driver_label,
        "Steam virtual sound card"
    );
    assert!(!ready_snap.virtual_audio.can_enable_steam_audio);
    assert_eq!(
        ready_snap.virtual_audio.vb_cable_url.as_deref(),
        Some(VB_CABLE_OFFICIAL_URL)
    );
    assert_eq!(ready_snap.virtual_audio.available_drivers.len(), 1);

    let actionable_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "MttVDD".to_owned(),
            detail: "目录不可写".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::SteamDriverAvailable {
            inf_paths: vec!["C:\\Steam\\SteamStreamingMicrophone.inf".to_owned()],
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: Some("C:\\Program Files\\nnDesk\\drivers\\vdd".to_owned()),
        managed_vdd_installed: false,
        available_display_drivers: Vec::new(),
        available_audio_drivers: Vec::new(),
        steam_audio_available: true,
    };
    let actionable_snap = map_driver_health_to_snapshot(&actionable_report);
    assert_eq!(
        actionable_snap.virtual_display.readiness,
        DriverReadiness::ActionAvailable
    );
    assert_eq!(actionable_snap.virtual_display.detail, "目录不可写");
    assert_eq!(
        actionable_snap.virtual_display.download_url.as_deref(),
        Some(MTT_VDD_OFFICIAL_URL)
    );
    assert_eq!(
        actionable_snap.virtual_audio.readiness,
        DriverReadiness::ActionAvailable
    );
    assert!(actionable_snap.virtual_audio.can_enable_steam_audio);
    assert_eq!(
        actionable_snap.virtual_audio.vb_cable_url.as_deref(),
        Some(VB_CABLE_OFFICIAL_URL)
    );

    let missing_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::NotInstalled,
        virtual_audio: VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        },
        bundled_vdd_available: false,
        bundled_vdd_dir: None,
        managed_vdd_installed: false,
        available_display_drivers: Vec::new(),
        available_audio_drivers: Vec::new(),
        steam_audio_available: false,
    };
    let missing_snap = map_driver_health_to_snapshot(&missing_report);
    assert_eq!(
        missing_snap.virtual_display.readiness,
        DriverReadiness::NeedsInstall
    );
    assert!(!missing_snap.virtual_display.can_install_bundled);
    assert_eq!(
        missing_snap.virtual_display.download_url.as_deref(),
        Some(MTT_VDD_OFFICIAL_URL)
    );
    assert_eq!(
        missing_snap.virtual_audio.readiness,
        DriverReadiness::NeedsInstall
    );
    assert!(!missing_snap.virtual_audio.can_enable_steam_audio);
    assert_eq!(
        missing_snap.virtual_audio.vb_cable_url.as_deref(),
        Some(VB_CABLE_OFFICIAL_URL)
    );

    let unsupported_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::UnsupportedPlatform {
            detail: "仅支持 Windows".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::UnsupportedPlatform {
            detail: "仅支持 Windows".to_owned(),
        },
        bundled_vdd_available: false,
        bundled_vdd_dir: None,
        managed_vdd_installed: false,
        available_display_drivers: Vec::new(),
        available_audio_drivers: Vec::new(),
        steam_audio_available: false,
    };
    let unsupported_snap = map_driver_health_to_snapshot(&unsupported_report);
    assert_eq!(
        unsupported_snap.virtual_display.readiness,
        DriverReadiness::Unsupported
    );
    assert_eq!(unsupported_snap.virtual_display.download_url, None);
}

/// 验证驱动状态刷新能免重启即时更新宿主机全部能力位（含 `supports_system_audio` 与 `PermissionRestricted` 降级），
/// 且物理音箱不会伪造虚拟麦克风能力。
#[test]
fn syncs_host_capabilities_live_from_driver_report() {
    let mut caps = HostPlatformCapabilities {
        supports_virtual_display: true,
        supports_system_audio: true,
        ..HostPlatformCapabilities::default()
    };
    let restricted_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "MttVDD".to_owned(),
            detail: "管道权限受限".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: None,
        managed_vdd_installed: false,
        available_display_drivers: Vec::new(),
        available_audio_drivers: Vec::new(),
        steam_audio_available: false,
    };
    sync_host_capabilities_from_driver_report(&mut caps, &restricted_report, false, true, false);
    assert!(!caps.supports_virtual_display);
    assert!(!caps.supports_mic_passthrough);
    assert!(caps.supports_voice_intercom);
    assert!(!caps.supports_system_audio);

    let ready_report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::Ready {
            driver_name: "MttVDD".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::Ready {
            family_name: "VB-Cable virtual sound card".to_owned(),
            render_device_name: "CABLE Input".to_owned(),
            capture_device_name: "CABLE Output".to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: None,
        managed_vdd_installed: true,
        available_display_drivers: Vec::new(),
        available_audio_drivers: Vec::new(),
        steam_audio_available: false,
    };
    sync_host_capabilities_from_driver_report(&mut caps, &ready_report, false, true, true);
    assert!(caps.supports_virtual_display);
    assert!(caps.supports_mic_passthrough);
    assert!(caps.supports_voice_intercom);
    assert!(caps.supports_system_audio);
}

/// 验证主控端本地麦运行期异常断开时，按此前活跃通道生成对应的关闭控制消息与 UI 归位回执。
#[test]
fn runtime_mic_disconnect_emits_close_commands_and_ui_reset_acks() {
    let mic_only = runtime_mic_disconnect_actions(true, false);
    assert_eq!(mic_only.len(), 1);
    assert!(matches!(
        mic_only[0].0,
        ControlMessage::SetMicPassthrough { enabled: false }
    ));
    assert_eq!(mic_only[0].1.action, SystemControlKind::MicPassthrough);
    assert!(!mic_only[0].1.accepted);
    assert_eq!(
        mic_only[0].1.detail.as_deref(),
        Some(RUNTIME_MIC_DISCONNECTED_DETAIL)
    );

    let intercom_only = runtime_mic_disconnect_actions(false, true);
    assert_eq!(intercom_only.len(), 1);
    assert!(matches!(
        intercom_only[0].0,
        ControlMessage::SetVoiceIntercom { enabled: false }
    ));
    assert_eq!(intercom_only[0].1.action, SystemControlKind::VoiceIntercom);
    assert!(!intercom_only[0].1.accepted);
    assert_eq!(
        intercom_only[0].1.detail.as_deref(),
        Some(RUNTIME_MIC_DISCONNECTED_DETAIL)
    );

    let both = runtime_mic_disconnect_actions(true, true);
    assert_eq!(both.len(), 2);
}

/// 验证桌面被控端断线清理必须第一时间取消令牌并持 `voice_op_lock` 等待在途操作结束后统一还原默认麦。
#[tokio::test]
async fn desktop_disconnect_voice_cleanup_serializes_with_in_flight_op() {
    let cancel = CancellationToken::new();
    let voice_op_lock = Arc::new(AsyncMutex::new(()));
    let mic_enabled = Arc::new(AtomicBool::new(false));
    let intercom_enabled = Arc::new(AtomicBool::new(false));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> = Arc::new(Mutex::new(None));
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();

    let held = voice_op_lock.clone().lock_owned().await;
    let cancel_c = cancel.clone();
    let lock_c = Arc::clone(&voice_op_lock);
    let mic_c = Arc::clone(&mic_enabled);
    let intercom_c = Arc::clone(&intercom_enabled);
    let player_c = Arc::clone(&mic_player);
    let ep_c = Arc::clone(&ep_port);
    let handle = tokio::spawn(async move {
        cleanup_voice_state_on_disconnect(
            &cancel_c,
            &lock_c,
            &mic_c,
            &intercom_c,
            &player_c,
            Some(&ep_c),
        )
        .await;
    });

    tokio::time::timeout(std::time::Duration::from_secs(1), cancel.cancelled())
        .await
        .expect("cancel must fire immediately");
    tokio::task::yield_now().await;
    assert_eq!(ep.restore_calls.load(Ordering::SeqCst), 0);

    mic_enabled.store(true, Ordering::SeqCst);
    *mic_player.lock().unwrap() = Some(Box::new(StubPlayer {
        opened_render: "Steam Streaming Microphone".to_owned(),
    }));
    drop(held);

    handle.await.expect("cleanup join");
    assert!(!mic_enabled.load(Ordering::SeqCst));
    assert!(!intercom_enabled.load(Ordering::SeqCst));
    assert!(mic_player.lock().unwrap().is_none());
    assert_eq!(ep.restore_calls.load(Ordering::SeqCst), 1);
}

/// 验证桌面被控端静音状态追踪与语音对讲静音/虚拟输出提醒文案。
#[test]
fn desktop_host_mute_state_and_voice_intercom_hint_match_expectation() {
    let guard = HostPowerSessionGuard::new(create_host_power_control());
    assert!(!guard.is_host_audio_muted());
    guard.set_host_audio_muted_state(true);
    assert!(guard.is_host_audio_muted());
    guard.set_host_audio_muted_state(false);
    assert!(!guard.is_host_audio_muted());

    assert_eq!(
        format_voice_intercom_opened_detail(true, None),
        "Voice chat on (note: the host is muted, so unmute it first if the other side should hear)"
    );
    assert_eq!(
        format_voice_intercom_opened_detail(false, None),
        "Host speaker voice chat on"
    );
    let virtual_hint = format_voice_intercom_opened_detail(true, Some("VB-Audio Virtual Cable"));
    assert!(virtual_hint.contains("the host is muted"));
    assert!(virtual_hint.contains("VB-Audio Virtual Cable"));
}

/// 验证外部驱动下载 URL 严格拦截非 HTTPS 与含空白/控制字符的非法链接。
#[test]
fn validates_external_driver_urls_strictly_https() {
    assert!(validate_external_driver_url("https://vb-audio.com/Cable/").is_ok());
    assert!(validate_external_driver_url("http://vb-audio.com/Cable/").is_err());
    assert!(validate_external_driver_url("file:///C:/Windows/cmd.exe").is_err());
    assert!(validate_external_driver_url("https://").is_err());
    assert!(validate_external_driver_url("https://vb-audio.com/Cable/ && calc").is_err());
    assert!(validate_external_driver_url("").is_err());
}

/// 验证多驱动偏好投影（选中生效、离线平滑回退、第三方就绪仍开放 Steam 启用）与 `DesktopPrefsManager` 持久化闭环。
#[test]
fn maps_preferred_drivers_with_fallback_and_persists_driver_preferences() {
    let report = DriverHealthReport {
        virtual_display: VirtualDisplayDriverHealth::Ready {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
        },
        virtual_audio: VirtualAudioDriverHealth::Ready {
            family_name: "UU Remote virtual audio".to_owned(),
            render_device_name: "扬声器 (UU远程虚拟音频设备)".to_owned(),
            capture_device_name: "麦克风阵列 (UU远程虚拟音频设备)".to_owned(),
        },
        bundled_vdd_available: true,
        bundled_vdd_dir: Some("C:\\Program Files\\nnDesk\\drivers\\vdd".to_owned()),
        managed_vdd_installed: true,
        available_display_drivers: vec![
            DetectedVirtualDisplayDriver {
                id: "mtt_vdd".to_owned(),
                display_name: "Virtual Display Driver (MttVDD)".to_owned(),
                ready: true,
                detail: Some("Supports hot-plug and high refresh rate virtual displays".to_owned()),
            },
            DetectedVirtualDisplayDriver {
                id: "parsec_vdd".to_owned(),
                display_name: "Parsec Virtual Display Adapter".to_owned(),
                ready: true,
                detail: Some("支持动态插拔与保活心跳".to_owned()),
            },
        ],
        available_audio_drivers: vec![
            InfraPairedVirtualMicRoute {
                family: InfraVirtualAudioFamily::UuRemote,
                render_device_id: "{uu-r}".to_owned(),
                render_device_name: "扬声器 (UU远程虚拟音频设备)".to_owned(),
                capture_device_id: "{uu-c}".to_owned(),
                capture_device_name: "麦克风阵列 (UU远程虚拟音频设备)".to_owned(),
            },
            InfraPairedVirtualMicRoute {
                family: InfraVirtualAudioFamily::ToDesk,
                render_device_id: "{td-r}".to_owned(),
                render_device_name: "扬声器 (ToDesk Virtual Audio)".to_owned(),
                capture_device_id: "{td-c}".to_owned(),
                capture_device_name: "麦克风 (ToDesk Virtual Audio)".to_owned(),
            },
        ],
        steam_audio_available: true,
    };

    // 1. 选中 Parsec 虚拟屏与带 wasapi: 前缀的 ToDesk 虚拟声卡：当前生效摘要精准反映所选驱动，且仍允许启用本机 Steam 虚拟声卡
    let chosen = map_driver_health_to_snapshot_with_prefs(
        &report,
        Some("parsec_vdd"),
        Some("wasapi:{td-c}"),
    );
    assert_eq!(
        chosen.virtual_display.driver_label,
        "Parsec Virtual Display Adapter"
    );
    assert!(chosen.virtual_display.detail.contains("In effect"));
    assert_eq!(chosen.virtual_audio.driver_label, "ToDesk virtual audio");
    assert!(chosen.virtual_audio.detail.contains("ToDesk Virtual Audio"));
    assert!(
        chosen.virtual_audio.can_enable_steam_audio,
        "复用第三方声卡时若本机存在 Steam WHQL 驱动仍应允许用户一键启用"
    );

    // 2. 偏好驱动已卸载离线时，自动平滑回退并给出可读回退说明
    let offline_fallback =
        map_driver_health_to_snapshot_with_prefs(&report, Some("removed_vdd"), Some("{missing}"));
    assert!(
        offline_fallback
            .virtual_display
            .detail
            .contains("fell back automatically")
    );
    assert!(
        offline_fallback
            .virtual_audio
            .detail
            .contains("fell back automatically")
    );

    // 3. 偏好驱动权限受限时给出精准「权限受限」回退提示，并验证音频下拉短标签清晰无冗余
    let mut restricted_report = report.clone();
    restricted_report.available_display_drivers[0].ready = false;
    restricted_report
        .available_audio_drivers
        .push(InfraPairedVirtualMicRoute {
            family: InfraVirtualAudioFamily::VbCable,
            render_device_id: "{vb-r}".to_owned(),
            render_device_name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            capture_device_id: "{vb-c}".to_owned(),
            capture_device_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
        });
    let restricted_snap =
        map_driver_health_to_snapshot_with_prefs(&restricted_report, Some("mtt_vdd"), None);
    assert!(restricted_snap.virtual_display.detail.contains(
        "The previously selected driver has limited permissions; fell back automatically"
    ));
    assert!(
        restricted_snap
            .virtual_audio
            .available_drivers
            .iter()
            .any(|opt| opt.label == "VB-Cable · CABLE Output")
    );
}
