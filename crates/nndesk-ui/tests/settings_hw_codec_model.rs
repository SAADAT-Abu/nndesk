//! 「设置 → 常规」硬件编解码加速状态呈现模型、服务/本机混合角色文案、结果提示与
//! 启动故障轻提示去重/过期及保存/同步状态条分离外置回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::px;
use nndesk_ui::{
    HardwareCodecMode, HardwareCodecStatusSnapshot, HardwareCodecTone, HostServiceStatusSnapshot,
    ThemeTokens,
    bridge::HardwareCodecSource,
    console::{
        CONSOLE_NOTICE_DURATION, ConsoleNotice, NoticeKind, SettingsSyncOperation,
        console_notice_should_expire,
        settings_hw_codec::{
            HardwareCodecBusyKind, can_reprobe_hardware_codecs, can_toggle_hardware_codec,
            config_sync_error_is_stale, describe_hardware_codec_outcome_notice,
            hardware_codec_fault_notice_key, hardware_codec_status_colors,
            settings_sync_error_cleared_by_operation, settings_sync_error_recovered,
            take_new_hardware_codec_fault_notice,
        },
        settings_view::{
            SettingsBannerTone, describe_settings_status_banner, resolve_last_settings_error,
        },
    },
    contrast_ratio, describe_hardware_codec_setting, startup_driver_fault_notice_text,
};

fn snapshot(
    mode: HardwareCodecMode,
    hw_encoder: bool,
    hw_decoder: bool,
) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode,
        hw_encoder,
        hw_decoder,
        ..HardwareCodecStatusSnapshot::default()
    }
}

fn host_service(running: bool, starting: bool, ipc_online: bool) -> HostServiceStatusSnapshot {
    HostServiceStatusSnapshot {
        supported: true,
        installed: true,
        running,
        delegated_active: true,
        ipc_online,
        starting,
        stopping: false,
        ipc_connection_failed: false,
        desired_config_revision: 0,
        synced_config_revision: 0,
    }
}

/// 验证全部 6 种硬件编解码运行态的文案、指示色调、开关禁用态与「重新检测」按钮可见性严格自洽。
#[test]
fn hardware_codec_setting_presentation_covers_all_modes_accurately() {
    // 1. 正常就绪（硬编 / 硬解）
    let active = snapshot(HardwareCodecMode::Active, true, true);
    let active_view = describe_hardware_codec_setting(&active, true, None);
    assert_eq!(active_view.status_label, "Ready");
    assert_eq!(active_view.tone, HardwareCodecTone::Success);
    assert_eq!(
        active_view.subtitle,
        "Uses GPU hardware acceleration to lower latency and CPU usage (hardware encode / hardware decode)"
    );
    assert!(active_view.switch_checked);
    assert!(!active_view.switch_disabled);
    assert!(!active_view.show_reprobe_button);
    assert_eq!(startup_driver_fault_notice_text(&active), None);

    // 2. 驱动异常自动保护降级（如 AMD amdxc64.dll 0xC0000094 整数除零）
    let mut fault = snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    fault.fault_code_hex = Some("0xC0000094".to_owned());
    fault.fault_reason =
        Some("硬件编解码探测异常退出：0xC0000094（显卡驱动整数除零异常）".to_owned());
    fault.freshly_tripped_fault = true;
    let fault_view = describe_hardware_codec_setting(&fault, true, None);
    assert_eq!(fault_view.status_label, "Downgraded for protection");
    assert_eq!(fault_view.tone, HardwareCodecTone::Warning);
    assert!(fault_view.subtitle.contains("0xC0000094"));
    assert!(fault_view.switch_checked);
    assert!(!fault_view.switch_disabled);
    assert!(
        fault_view.show_reprobe_button,
        "驱动保护降级态必须暴露一键「重新检测」入口以便更新驱动后恢复"
    );
    let notice = startup_driver_fault_notice_text(&fault).expect("首次熔断应生成启动轻提示");
    assert!(notice.contains("0xC0000094"));
    assert!(notice.contains("Settings → General"));

    // 历史同指纹复用熔断（非首次触发）不再反复打扰主界面通知条
    let mut reused_fault = fault;
    reused_fault.freshly_tripped_fault = false;
    assert_eq!(startup_driver_fault_notice_text(&reused_fault), None);

    // 3. 用户主动关闭
    let user_off = snapshot(HardwareCodecMode::DisabledByUser, false, false);
    let user_off_view = describe_hardware_codec_setting(&user_off, false, None);
    assert_eq!(user_off_view.status_label, "Software mode");
    assert_eq!(user_off_view.tone, HardwareCodecTone::Muted);
    assert!(!user_off_view.switch_checked);
    assert!(!user_off_view.switch_disabled);
    assert!(!user_off_view.show_reprobe_button);

    // 3b. 从软件模式切回开启后的后台检测态：开关立即保持 checked=true 绝不回弹闪烁，同时禁用防连点
    let reprobing_view =
        describe_hardware_codec_setting(&user_off, true, Some(HardwareCodecBusyKind::Reprobing));
    assert_eq!(reprobing_view.status_label, "Detecting…");
    assert_eq!(
        reprobing_view.subtitle,
        "Detecting hardware encoding capabilities of this computer and the background service…"
    );
    assert!(reprobing_view.switch_checked);
    assert!(reprobing_view.switch_disabled);
    assert!(
        !reprobing_view.show_reprobe_button,
        "检测中必须隐藏重复的重新检测按钮，避免出现两个「检测中…」"
    );
    assert!(!reprobing_view.subtitle.contains("Detecting…"));

    // 4. 外部环境变量或 CLI 强制禁用（开关必须置灰只读）
    let env_off = snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, false);
    let env_off_view = describe_hardware_codec_setting(&env_off, true, None);
    assert_eq!(env_off_view.status_label, "Disabled externally");
    assert!(!env_off_view.switch_checked);
    assert!(env_off_view.switch_disabled);
    assert!(!env_off_view.show_reprobe_button);

    // 5. 未检测到硬件编解码器
    let no_hw = snapshot(HardwareCodecMode::NoHardwareDetected, false, false);
    let no_hw_view = describe_hardware_codec_setting(&no_hw, true, None);
    assert_eq!(no_hw_view.status_label, "Software fallback");
    assert!(no_hw_view.show_reprobe_button);
}

/// 回归：临时探测失败/超时不得冒充驱动崩溃，仅诚实提示临时软件编解码并提供重新检测入口。
#[test]
fn transient_probe_failure_offers_retry_without_driver_crash_claim() {
    let mut transient = snapshot(HardwareCodecMode::ProbeUnavailable, false, false);
    transient.fault_reason = Some("硬件编解码探测在 15s 内未响应（疑似驱动初始化超时）".to_owned());
    let view = describe_hardware_codec_setting(&transient, true, None);
    assert_eq!(view.status_label, "Detection not finished");
    assert_eq!(view.tone, HardwareCodecTone::Warning);
    assert!(view.switch_checked);
    assert!(!view.switch_disabled);
    assert!(view.show_reprobe_button);
    assert!(view.subtitle.contains("detect again"), "{}", view.subtitle);
    assert!(view.subtitle.contains("software encoding and decoding"));
    assert!(!view.subtitle.contains("driver fault"));
    assert!(!view.subtitle.contains("crash"));
    assert_eq!(
        startup_driver_fault_notice_text(&transient),
        None,
        "临时探测失败不得生成驱动崩溃启动轻提示"
    );

    // 用户主动关闭开关时，临时探测失败态不冒充外部锁定，仍允许按用户偏好保持关闭。
    let user_off_view = describe_hardware_codec_setting(&transient, false, None);
    assert!(!user_off_view.switch_checked);
    assert!(!user_off_view.switch_disabled);
    assert!(!user_off_view.show_reprobe_button);
}

#[test]
fn mixed_role_labels_and_retry_visibility_are_accurate() {
    let encoder_only = snapshot(HardwareCodecMode::Active, true, false);
    let view = describe_hardware_codec_setting(&encoder_only, true, None);
    assert_eq!(view.status_label, "Partial acceleration");
    assert_eq!(view.tone, HardwareCodecTone::Success);
    assert_eq!(
        view.subtitle,
        "Hardware encoding available; controller decoding falls back to software for now (hardware encode / software decode)"
    );
    assert!(!view.show_reprobe_button);

    let mut decoder_only_embedded = snapshot(HardwareCodecMode::Active, false, true);
    decoder_only_embedded.service_delegated = false;
    let embedded_view = describe_hardware_codec_setting(&decoder_only_embedded, true, None);
    assert_eq!(embedded_view.status_label, "Partial acceleration");
    assert_eq!(
        embedded_view.subtitle,
        "Only local hardware decoding is available (software encode / hardware decode)"
    );
    assert!(
        embedded_view.show_reprobe_button,
        "仅本机硬解可用且用户启用硬编时必须提供重新检测入口"
    );
    let disabled_switch_view = describe_hardware_codec_setting(&decoder_only_embedded, false, None);
    assert!(!disabled_switch_view.show_reprobe_button);

    let mut decoder_only_delegated = snapshot(HardwareCodecMode::Active, false, true);
    decoder_only_delegated.service_delegated = true;
    decoder_only_delegated.service_connected = true;
    let delegated_view = describe_hardware_codec_setting(&decoder_only_delegated, true, None);
    assert_eq!(delegated_view.status_label, "Partial acceleration");
    assert_eq!(
        delegated_view.subtitle,
        "The background service uses software encoding for now; local hardware decoding is available (software encode / hardware decode)"
    );
    assert!(delegated_view.show_reprobe_button);
}

#[test]
fn service_connecting_state_suppresses_reprobe_and_shows_honest_sync_copy() {
    let mut status = snapshot(HardwareCodecMode::Active, false, true);
    status.service_delegated = true;
    status.service_connected = false;
    let view = describe_hardware_codec_setting(&status, true, None);
    assert_eq!(view.status_label, "Connecting to service");
    assert_eq!(view.tone, HardwareCodecTone::Muted);
    assert_eq!(
        view.subtitle,
        "Syncing the background system service hardware capabilities; local decoding is ready"
    );
    assert!(!view.show_reprobe_button);

    let mut no_decoder = snapshot(HardwareCodecMode::Active, false, false);
    no_decoder.service_delegated = true;
    no_decoder.service_connected = false;
    let view = describe_hardware_codec_setting(&no_decoder, true, None);
    assert_eq!(view.status_label, "Connecting to service");
    assert!(
        view.subtitle
            .contains("Connecting to the background system service")
    );
    assert!(!view.show_reprobe_button);
}

#[test]
fn service_driver_fault_and_timeout_wording_distinguishes_backend_from_local() {
    let mut service_fault = snapshot(HardwareCodecMode::DriverFaultFallback, false, true);
    service_fault.source = HardwareCodecSource::HostService;
    service_fault.service_delegated = true;
    service_fault.service_connected = true;
    service_fault.fault_code_hex = Some("0xC0000094".to_owned());
    service_fault.fault_reason = Some("驱动异常".to_owned());
    service_fault.fault_recorded_at_unix = Some(1_760_000_123);
    service_fault.freshly_tripped_fault = true;

    let fault_view = describe_hardware_codec_setting(&service_fault, true, None);
    assert_eq!(fault_view.status_label, "Downgraded for protection");
    assert_eq!(fault_view.tone, HardwareCodecTone::Warning);
    assert!(
        fault_view
            .subtitle
            .contains("background system service detected a graphics driver fault")
    );
    assert!(fault_view.subtitle.contains("0xC0000094"));
    assert!(
        fault_view
            .subtitle
            .contains("software encode / hardware decode"),
        "{}",
        fault_view.subtitle
    );
    assert!(fault_view.show_reprobe_button);
    let notice = startup_driver_fault_notice_text(&service_fault)
        .expect("服务侧首次驱动故障必须触发启动轻提示");
    assert!(notice.contains("background system service"));
    assert!(notice.contains("0xC0000094"));
    assert!(notice.contains("software encoding"));
    assert!(notice.contains("local hardware decoding is still available"));
    assert!(!notice.contains("software encoding and decoding"));
    assert!(notice.contains("Settings → General"));

    let mut service_timeout = snapshot(HardwareCodecMode::ProbeUnavailable, false, true);
    service_timeout.source = HardwareCodecSource::HostService;
    service_timeout.service_delegated = true;
    service_timeout.service_connected = true;
    service_timeout.fault_reason = Some("硬件编解码探测在 15s 内未响应".to_owned());
    let timeout_view = describe_hardware_codec_setting(&service_timeout, true, None);
    assert_eq!(timeout_view.status_label, "Detection not finished");
    assert_eq!(timeout_view.tone, HardwareCodecTone::Warning);
    assert!(
        timeout_view
            .subtitle
            .to_lowercase()
            .contains("background system service"),
        "{}",
        timeout_view.subtitle
    );
    assert!(
        timeout_view
            .subtitle
            .contains("software encode / hardware decode")
    );
    assert!(timeout_view.subtitle.contains("detect again"));
    assert!(!timeout_view.subtitle.contains("driver fault"));
    assert!(!timeout_view.subtitle.contains("crash"));
    assert!(timeout_view.show_reprobe_button);
    assert_eq!(startup_driver_fault_notice_text(&service_timeout), None);
}

#[test]
fn startup_and_first_snapshot_fault_notice_deduplicates_same_fault_event() {
    let mut status = snapshot(HardwareCodecMode::DriverFaultFallback, false, true);
    status.source = HardwareCodecSource::HostService;
    status.service_delegated = true;
    status.service_connected = true;
    status.fault_code_hex = Some("0xC0000094".to_owned());
    status.fault_recorded_at_unix = Some(1_760_000_123);
    status.freshly_tripped_fault = true;

    let (key, text) =
        take_new_hardware_codec_fault_notice(&status, None).expect("首次故障应生成一次轻提示");
    assert_eq!(
        key,
        hardware_codec_fault_notice_key(&status),
        "去重键必须由模式/来源/记录时间/故障码组成"
    );
    assert!(text.contains("background system service"), "{}", text);
    assert!(
        take_new_hardware_codec_fault_notice(&status, Some(&key)).is_none(),
        "同一故障在后续 1s 轮询中绝不可重复弹轻提示"
    );

    let mut freshly_arrived = status.clone();
    freshly_arrived.fault_recorded_at_unix = Some(1_760_000_999);
    let (new_key, _) = take_new_hardware_codec_fault_notice(&freshly_arrived, Some(&key))
        .expect("新的故障事件必须再次提示一次");
    assert_ne!(new_key, key);

    let mut historical = status;
    historical.freshly_tripped_fault = false;
    assert!(
        take_new_hardware_codec_fault_notice(&historical, None).is_none(),
        "复用历史熔断记录不得产生启动轻提示刷屏"
    );
}

#[test]
fn legacy_online_service_is_unknown_instead_of_connecting() {
    let mut legacy = snapshot(HardwareCodecMode::Active, false, true);
    legacy.service_delegated = true;
    legacy.service_connected = true;
    legacy.service_legacy_no_codec_dto = true;
    let view = describe_hardware_codec_setting(&legacy, true, None);
    assert_eq!(view.status_label, "Status unknown");
    assert_ne!(view.status_label, "Connecting to service");
    assert_eq!(view.tone, HardwareCodecTone::Muted);
    assert!(
        view.subtitle
            .contains("the current service version cannot report hardware encoding capability"),
        "旧版在线服务必须诚实说明无法报告硬件编码能力：{}",
        view.subtitle
    );
    assert!(!view.switch_disabled);
    assert!(!view.show_reprobe_button);

    let (kind, text) = describe_hardware_codec_outcome_notice(&legacy);
    assert_eq!(kind, NoticeKind::Info);
    assert!(text.contains("cannot report hardware encoding capability"));
    assert!(!text.contains("Ready"));
}

#[test]
fn role_aware_outcome_notices_reserve_full_ready_for_both_roles() {
    let full = snapshot(HardwareCodecMode::Active, true, true);
    let (kind, text) = describe_hardware_codec_outcome_notice(&full);
    assert_eq!(kind, NoticeKind::Success);
    assert_eq!(text, "Hardware encoding acceleration ready");

    let mut encoder_only = snapshot(HardwareCodecMode::Active, false, true);
    encoder_only.service_delegated = true;
    encoder_only.service_connected = true;
    let (kind, text) = describe_hardware_codec_outcome_notice(&encoder_only);
    assert_eq!(kind, NoticeKind::Info);
    assert!(text.contains("Hardware acceleration partly available"));
    assert!(text.contains("the background uses software encoding for now"));
    assert!(text.contains("ocal hardware decoding"));
    assert!(!text.contains("Hardware encoding acceleration ready"));

    let mut decoder_only = snapshot(HardwareCodecMode::Active, true, false);
    decoder_only.service_delegated = true;
    decoder_only.service_connected = true;
    let (_, text) = describe_hardware_codec_outcome_notice(&decoder_only);
    assert!(text.contains("background hardware encoding is available"));
    assert!(text.contains("software decoding is used locally for now"));
    assert!(!text.contains("Hardware encoding acceleration ready"));

    let mut offline = snapshot(HardwareCodecMode::Active, false, true);
    offline.service_delegated = true;
    offline.service_connected = false;
    let (kind, text) = describe_hardware_codec_outcome_notice(&offline);
    assert_eq!(kind, NoticeKind::Info);
    assert_eq!(
        text,
        "Local detection finished; the background system service is not connected yet"
    );
}

#[test]
fn asymmetric_external_disable_and_offline_local_disable_remain_readonly() {
    // 后台系统服务外部禁用但本机硬解健康：保留健康侧能力说明并保持开关只读
    let mut service_disabled = snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, true);
    service_disabled.service_delegated = true;
    service_disabled.service_connected = true;
    service_disabled.source = HardwareCodecSource::HostService;
    let view = describe_hardware_codec_setting(&service_disabled, true, None);
    assert_eq!(view.status_label, "Disabled externally");
    assert!(!view.switch_checked);
    assert!(view.switch_disabled);
    assert!(
        view.subtitle.contains("background system service"),
        "{}",
        view.subtitle
    );
    assert!(view.subtitle.contains("ocal hardware decoding"));
    let (_, notice) = describe_hardware_codec_outcome_notice(&service_disabled);
    assert!(notice.contains("isabled"));
    assert!(notice.contains("background system service"));
    assert!(notice.contains("ocal hardware decoding"));

    // 服务离线时本机外部禁用仍必须保持只读，绝不误报为「服务连接中」且允许开关开启
    let mut local_disabled_offline = snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, false);
    local_disabled_offline.service_delegated = true;
    local_disabled_offline.service_connected = false;
    local_disabled_offline.source = HardwareCodecSource::Local;
    let view = describe_hardware_codec_setting(&local_disabled_offline, true, None);
    assert_eq!(view.status_label, "Disabled externally");
    assert!(!view.switch_checked);
    assert!(view.switch_disabled);
    assert_ne!(view.status_label, "Connecting to service");
}

#[test]
fn mixed_local_driver_fault_and_service_timeout_preserve_crash_evidence() {
    let mut mixed = snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    mixed.service_delegated = true;
    mixed.service_connected = true;
    mixed.source = HardwareCodecSource::Both;
    mixed.fault_code_hex = Some("0xC0000005".to_owned());
    mixed.freshly_tripped_fault = true;
    let view = describe_hardware_codec_setting(&mixed, true, None);
    assert_eq!(view.status_label, "Downgraded for protection");
    assert_eq!(view.tone, HardwareCodecTone::Warning);
    assert!(view.show_reprobe_button);
    assert!(view.subtitle.contains("0xC0000005"));
    assert!(
        view.subtitle
            .contains("this computer and the background system service")
    );

    let (kind, text) = describe_hardware_codec_outcome_notice(&mixed);
    assert_eq!(kind, NoticeKind::Error);
    assert!(text.contains("0xC0000005"));
    assert!(text.contains("graphics driver fault"));
    assert!(!text.contains("Ready"));
}

#[test]
fn busy_states_use_distinct_labels_without_duplicate_detecting() {
    let base = snapshot(HardwareCodecMode::Active, true, true);

    let enabling =
        describe_hardware_codec_setting(&base, true, Some(HardwareCodecBusyKind::Enabling));
    assert_eq!(enabling.status_label, "Enabling…");
    assert_eq!(
        enabling.subtitle,
        "Enabling hardware encoding acceleration and syncing the background service…"
    );
    assert!(enabling.switch_disabled);
    assert!(!enabling.show_reprobe_button);

    let disabling =
        describe_hardware_codec_setting(&base, false, Some(HardwareCodecBusyKind::Disabling));
    assert_eq!(disabling.status_label, "Turning off…");
    assert_eq!(
        disabling.subtitle,
        "Turning off hardware encoding acceleration and syncing the background service…"
    );
    assert!(disabling.switch_disabled);
    assert!(!disabling.show_reprobe_button);

    let reprobing =
        describe_hardware_codec_setting(&base, true, Some(HardwareCodecBusyKind::Reprobing));
    assert_eq!(reprobing.status_label, "Detecting…");
    assert_eq!(
        reprobing.subtitle,
        "Detecting hardware encoding capabilities of this computer and the background service…"
    );
    assert!(reprobing.switch_disabled);
    assert!(
        !reprobing.show_reprobe_button,
        "重测忙碌态必须隐藏重复的重新检测按钮"
    );
    assert!(!reprobing.subtitle.contains("Detecting…"));
}

#[test]
fn startup_toast_expiration_and_save_vs_sync_banner_are_separated() {
    assert_eq!(CONSOLE_NOTICE_DURATION, Duration::from_millis(2800));

    let first = ConsoleNotice {
        generation: 1,
        kind: NoticeKind::Info,
        text: "启动驱动故障提示".to_owned(),
    };
    assert!(console_notice_should_expire(Some(&first), 1));
    let newer = ConsoleNotice {
        generation: 2,
        kind: NoticeKind::Info,
        text: "后续提示".to_owned(),
    };
    assert!(
        !console_notice_should_expire(Some(&newer), 1),
        "旧启动定时器不得误清后续新代次提示"
    );
    assert!(!console_notice_should_expire(None, 1));

    let save_banner = describe_settings_status_banner(Some("磁盘只读"), None, None, 3);
    assert_eq!(save_banner.tone, SettingsBannerTone::Danger);
    assert_eq!(save_banner.text, "Auto save failed (draft kept): 磁盘只读");

    let sync_banner = describe_settings_status_banner(
        None,
        Some("已保存本机设置，但同步后台系统服务硬件编解码开关失败：超时"),
        Some("Preferences saved automatically"),
        4,
    );
    assert_eq!(sync_banner.tone, SettingsBannerTone::Warning);
    assert!(sync_banner.text.starts_with("已保存本机设置，但"));
    assert!(
        !sync_banner.text.contains("Auto save failed"),
        "本地保存已成功时同步错误不得前置自动保存失败文案"
    );
    assert!(!sync_banner.text.contains("draft kept"));

    let note_banner =
        describe_settings_status_banner(None, None, Some("Preferences saved automatically"), 5);
    assert_eq!(note_banner.tone, SettingsBannerTone::Success);
    assert_eq!(note_banner.text, "Preferences saved automatically");

    let default_banner = describe_settings_status_banner(None, None, None, 7);
    assert_eq!(default_banner.tone, SettingsBannerTone::Subtle);
    assert!(default_banner.text.contains("#7"));
}

#[test]
fn settings_sync_error_recovery_requires_failed_revision_to_be_covered() {
    let mut status = host_service(true, false, true);
    status.desired_config_revision = 7;
    status.synced_config_revision = 6;
    assert!(
        !settings_sync_error_recovered(&status, 7),
        "仅服务连通且硬编模式正常，不得清除尚未收敛的设置错误"
    );

    status.synced_config_revision = 7;
    assert!(settings_sync_error_recovered(&status, 7));
    assert!(
        !settings_sync_error_recovered(&status, 8),
        "旧 revision 不得清除更新操作的错误"
    );

    status.desired_config_revision = 8;
    assert!(
        !settings_sync_error_recovered(&status, 7),
        "存在更新的 desired 尚未确认时，不得提前清除旧错误"
    );
    status.synced_config_revision = 8;
    assert!(settings_sync_error_recovered(&status, 7));
    assert!(settings_sync_error_recovered(&status, 8));

    status.ipc_online = false;
    assert!(!settings_sync_error_recovered(&status, 8));
    assert!(!settings_sync_error_recovered(&status, 0));
}

#[test]
fn policy_and_local_fault_role_matrix_keep_capability_wording_independent() {
    let mut policy = snapshot(HardwareCodecMode::DisabledByPolicy, false, true);
    policy.service_delegated = true;
    policy.service_connected = true;
    policy.source = HardwareCodecSource::HostService;
    let row = describe_hardware_codec_setting(&policy, true, None);
    assert_eq!(row.status_label, "Disabled by policy");
    assert!(row.subtitle.contains("ocal hardware decoding"));
    assert!(
        row.subtitle
            .contains("background encoding is disabled by policy")
    );
    assert!(
        !row.subtitle
            .contains("Both this computer and the background system service")
    );
    let (_, notice) = describe_hardware_codec_outcome_notice(&policy);
    assert!(notice.contains("ocal hardware decoding"));
    assert!(notice.contains("background encoding is disabled by policy"));

    let mut local_fault = snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    local_fault.service_delegated = true;
    local_fault.service_connected = true;
    local_fault.source = HardwareCodecSource::Local;
    let row = describe_hardware_codec_setting(&local_fault, true, None);
    assert!(
        row.subtitle
            .contains("This computer detected a graphics driver fault")
    );
    assert!(
        row.subtitle
            .contains("background encoding is unavailable for now")
    );
    assert!(
        !row.subtitle
            .contains("Both this computer and the background system service detected")
    );
}

#[test]
fn operation_success_never_clears_unrelated_settings_sync_errors() {
    let mut status = host_service(true, false, true);
    status.desired_config_revision = 8;
    status.synced_config_revision = 8;
    let config_error = Some(SettingsSyncOperation::ConfigRevision(7));

    assert!(
        !settings_sync_error_cleared_by_operation(
            config_error,
            SettingsSyncOperation::ReprobeHardwareCodecs,
            &status,
        ),
        "硬编重测成功不得清除普通配置同步错误"
    );
    assert!(
        !settings_sync_error_cleared_by_operation(
            Some(SettingsSyncOperation::ReprobeHardwareCodecs),
            SettingsSyncOperation::ConfigRevision(8),
            &status,
        ),
        "配置成功不得清除独立的硬编重测错误"
    );
    assert!(settings_sync_error_cleared_by_operation(
        config_error,
        SettingsSyncOperation::RetryHostService,
        &status,
    ));
    assert!(settings_sync_error_cleared_by_operation(
        Some(SettingsSyncOperation::ReprobeHardwareCodecs),
        SettingsSyncOperation::ReprobeHardwareCodecs,
        &status,
    ));

    status.synced_config_revision = 7;
    assert!(
        !settings_sync_error_cleared_by_operation(
            config_error,
            SettingsSyncOperation::RetryHostService,
            &status,
        ),
        "存在更新的 desired 未确认时，重试成功也不得提前清错"
    );
}

/// 验证 `DisableHostService` 同步错误与其他设置/服务操作严格隔离，互不误清。
#[test]
fn disable_host_service_sync_error_is_isolated_from_unrelated_operations() {
    let mut status = host_service(true, false, true);
    status.desired_config_revision = 8;
    status.synced_config_revision = 8;

    for unrelated_error in [
        SettingsSyncOperation::ConfigRevision(7),
        SettingsSyncOperation::EnableHostService,
        SettingsSyncOperation::RetryHostService,
        SettingsSyncOperation::ReprobeHardwareCodecs,
    ] {
        assert!(
            !settings_sync_error_cleared_by_operation(
                Some(unrelated_error),
                SettingsSyncOperation::DisableHostService,
                &status,
            ),
            "停用服务成功不得误清无关操作 {unrelated_error:?} 的错误"
        );
    }

    assert!(settings_sync_error_cleared_by_operation(
        Some(SettingsSyncOperation::DisableHostService),
        SettingsSyncOperation::DisableHostService,
        &status,
    ));

    for other_success in [
        SettingsSyncOperation::ConfigRevision(8),
        SettingsSyncOperation::EnableHostService,
        SettingsSyncOperation::RetryHostService,
        SettingsSyncOperation::ReprobeHardwareCodecs,
    ] {
        assert!(
            !settings_sync_error_cleared_by_operation(
                Some(SettingsSyncOperation::DisableHostService),
                other_success,
                &status,
            ),
            "其他操作 {other_success:?} 成功不得误清停用服务的同步错误"
        );
    }
}

#[test]
fn converged_revision_filters_stale_async_error_receipts() {
    let mut status = host_service(true, false, true);
    status.synced_config_revision = 7;
    assert!(config_sync_error_is_stale(&status, 7));
    assert!(config_sync_error_is_stale(&status, 6));
    assert!(!config_sync_error_is_stale(&status, 8));
    assert!(!config_sync_error_is_stale(&status, 0));
}

#[test]
fn role_aware_startup_driver_fault_notice_and_wcag_contrast_stay_accurate() {
    // 1. 后台服务故障且本机硬解不可用 -> 提示仅切换软件编码（非软件编解码）
    let mut service_only_sw = snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    service_only_sw.service_delegated = true;
    service_only_sw.service_connected = true;
    service_only_sw.source = HardwareCodecSource::HostService;
    service_only_sw.fault_code_hex = Some("0xC0000094".to_owned());
    service_only_sw.freshly_tripped_fault = true;
    let msg = startup_driver_fault_notice_text(&service_only_sw).expect("应生成轻提示");
    assert!(msg.contains("background system service"), "{}", msg);
    assert!(msg.contains("software encoding"));
    assert!(!msg.contains("local hardware decoding is still available"));
    assert!(!msg.contains("software encoding and decoding"));

    // 2. 双侧同时故障且均回退软件 -> 诚实提示软件编解码
    let mut both_sw = service_only_sw.clone();
    both_sw.source = HardwareCodecSource::Both;
    let both_msg = startup_driver_fault_notice_text(&both_sw).expect("应生成轻提示");
    assert!(both_msg.contains("this computer and the background system service"));
    assert!(both_msg.contains("software encoding and decoding"));

    // 3. 本机解码故障但后台硬件编码可用 -> 诚实提示后台硬件编码仍可用
    let mut local_fault_hw_enc = snapshot(HardwareCodecMode::DriverFaultFallback, true, false);
    local_fault_hw_enc.service_delegated = true;
    local_fault_hw_enc.service_connected = true;
    local_fault_hw_enc.source = HardwareCodecSource::Local;
    local_fault_hw_enc.freshly_tripped_fault = true;
    let local_msg = startup_driver_fault_notice_text(&local_fault_hw_enc).expect("应生成轻提示");
    assert!(local_msg.contains("ocal decoding"));
    assert!(local_msg.contains("background hardware encoding is still available"));
    assert!(!local_msg.contains("software encoding and decoding"));

    // 4. 浅/深主题下硬件编解码各语义色调文字均满足 WCAG AA（>= 4.5:1）对比度
    for dark in [false, true] {
        let theme = ThemeTokens::from_dark(dark, px(16.0));
        for tone in [
            HardwareCodecTone::Success,
            HardwareCodecTone::Warning,
            HardwareCodecTone::Muted,
        ] {
            let (_dot, text) = hardware_codec_status_colors(tone, theme);
            let ratio = contrast_ratio(text, theme.surface_subtle);
            assert!(
                ratio >= 4.5,
                "dark={dark} tone={tone:?} contrast={ratio:.2} must meet WCAG AA 4.5:1"
            );
        }
    }
}

/// 回归测试：设置错误提示统一按「本地保存错误 > 后台同步错误」优先级读取，避免回滚分支丢失异步错误。
#[test]
fn resolve_last_settings_error_prefers_save_error_then_sync_error() {
    assert_eq!(
        resolve_last_settings_error(Some("本地保存失败"), Some("后台同步失败")),
        Some("本地保存失败")
    );
    assert_eq!(
        resolve_last_settings_error(None, Some("后台同步失败")),
        Some("后台同步失败")
    );
    assert_eq!(resolve_last_settings_error(None, None), None);
}

/// 验证平台不支持文案、角色分叉及只读开关状态。
#[test]
fn platform_unsupported_presentation_is_readonly_and_role_aware() {
    let local = snapshot(HardwareCodecMode::PlatformUnsupported, false, false);
    let local_view = describe_hardware_codec_setting(&local, true, None);
    assert_eq!(
        local_view.status_label,
        "Not supported on this platform yet"
    );
    assert_eq!(
        local_view.subtitle,
        "This platform does not support hardware encoding yet; software encoding is in use"
    );
    assert_eq!(local_view.tone, HardwareCodecTone::Muted);
    assert!(local_view.switch_checked);
    assert!(local_view.switch_disabled);
    assert!(!local_view.show_reprobe_button);

    let user_off_view = describe_hardware_codec_setting(&local, false, None);
    assert!(!user_off_view.switch_checked);
    assert!(user_off_view.switch_disabled);
    let busy_view =
        describe_hardware_codec_setting(&local, true, Some(HardwareCodecBusyKind::Reprobing));
    assert_eq!(busy_view.status_label, "Not supported on this platform yet");
    assert!(!busy_view.show_reprobe_button);

    let mut service_decoder = snapshot(HardwareCodecMode::PlatformUnsupported, false, true);
    service_decoder.service_delegated = true;
    service_decoder.service_connected = true;
    service_decoder.source = HardwareCodecSource::HostService;
    let service_decoder_view = describe_hardware_codec_setting(&service_decoder, true, None);
    assert_eq!(
        service_decoder_view.subtitle,
        "The background service platform does not support hardware encoding yet; local hardware decoding is available (software encode / hardware decode)"
    );

    let mut service_software = snapshot(HardwareCodecMode::PlatformUnsupported, false, false);
    service_software.service_delegated = true;
    service_software.service_connected = true;
    service_software.source = HardwareCodecSource::HostService;
    let service_software_view = describe_hardware_codec_setting(&service_software, true, None);
    assert_eq!(
        service_software_view.subtitle,
        "The background service platform does not support hardware encoding yet; software encoding is in use"
    );

    let mut local_with_service_encoder =
        snapshot(HardwareCodecMode::PlatformUnsupported, true, false);
    local_with_service_encoder.service_delegated = true;
    local_with_service_encoder.service_connected = true;
    local_with_service_encoder.source = HardwareCodecSource::Local;
    let local_encoder_view =
        describe_hardware_codec_setting(&local_with_service_encoder, true, None);
    assert_eq!(
        local_encoder_view.subtitle,
        "This platform does not support hardware decoding yet; background hardware encoding is available (hardware encode / software decode)"
    );

    for status in [
        &local,
        &service_decoder,
        &service_software,
        &local_with_service_encoder,
    ] {
        let (kind, text) = describe_hardware_codec_outcome_notice(status);
        assert_eq!(kind, NoticeKind::Info);
        assert_eq!(
            text,
            describe_hardware_codec_setting(status, true, None).subtitle
        );
    }
}

/// 验证平台不支持时开关和重测动作均被纯守卫拒绝。
#[test]
fn platform_unsupported_action_guards_reject_toggle_and_reprobe() {
    let unsupported = snapshot(HardwareCodecMode::PlatformUnsupported, false, false);
    assert!(!can_toggle_hardware_codec(&unsupported));
    assert!(!can_reprobe_hardware_codecs(&unsupported));

    let active = snapshot(HardwareCodecMode::Active, true, true);
    assert!(can_toggle_hardware_codec(&active));
    assert!(can_reprobe_hardware_codecs(&active));
    let external = snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, false);
    assert!(!can_toggle_hardware_codec(&external));
    assert!(!can_reprobe_hardware_codecs(&external));
}
