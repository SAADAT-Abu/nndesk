//! 「设置 → 常规」硬件编解码加速状态呈现模型、服务/本机混合角色文案与启动故障轻提示去重外置回归测试。
//!
//! @author kongweiguang

use nndesk_ui::{
    HardwareCodecMode, HardwareCodecStatusSnapshot, HardwareCodecTone,
    bridge::HardwareCodecSource,
    console::settings_hw_codec::{
        hardware_codec_fault_notice_key, take_new_hardware_codec_fault_notice,
    },
    describe_hardware_codec_setting, startup_driver_fault_notice_text,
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

/// 验证全部 6 种硬件编解码运行态的文案、指示色调、开关禁用态与「重新检测」按钮可见性严格自洽。
#[test]
fn hardware_codec_setting_presentation_covers_all_modes_accurately() {
    // 1. 正常就绪（硬编 / 硬解）
    let active = snapshot(HardwareCodecMode::Active, true, true);
    let active_view = describe_hardware_codec_setting(&active, true, false);
    assert_eq!(active_view.status_label, "已就绪");
    assert_eq!(active_view.tone, HardwareCodecTone::Success);
    assert_eq!(
        active_view.subtitle,
        "使用 GPU 硬件加速降低延迟与 CPU 占用（硬编 / 硬解）"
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
    let fault_view = describe_hardware_codec_setting(&fault, true, false);
    assert_eq!(fault_view.status_label, "已保护降级");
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
    assert!(notice.contains("设置 → 常规"));

    // 历史同指纹复用熔断（非首次触发）不再反复打扰主界面通知条
    let mut reused_fault = fault;
    reused_fault.freshly_tripped_fault = false;
    assert_eq!(startup_driver_fault_notice_text(&reused_fault), None);

    // 3. 用户主动关闭
    let user_off = snapshot(HardwareCodecMode::DisabledByUser, false, false);
    let user_off_view = describe_hardware_codec_setting(&user_off, false, false);
    assert_eq!(user_off_view.status_label, "软件模式");
    assert_eq!(user_off_view.tone, HardwareCodecTone::Muted);
    assert!(!user_off_view.switch_checked);
    assert!(!user_off_view.switch_disabled);
    assert!(!user_off_view.show_reprobe_button);

    // 3b. 从软件模式切回开启后的后台重测态：开关立即保持 checked=true 绝不回弹闪烁，同时禁用防连点
    let reprobing_view = describe_hardware_codec_setting(&user_off, true, true);
    assert_eq!(reprobing_view.status_label, "检测中…");
    assert!(reprobing_view.switch_checked);
    assert!(reprobing_view.switch_disabled);
    assert!(reprobing_view.subtitle.contains("正在隔离检测"));

    // 4. 外部环境变量或 CLI 强制禁用（开关必须置灰只读）
    let env_off = snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, false);
    let env_off_view = describe_hardware_codec_setting(&env_off, true, false);
    assert_eq!(env_off_view.status_label, "外部禁用");
    assert!(!env_off_view.switch_checked);
    assert!(env_off_view.switch_disabled);
    assert!(!env_off_view.show_reprobe_button);

    // 5. 未检测到硬件编解码器
    let no_hw = snapshot(HardwareCodecMode::NoHardwareDetected, false, false);
    let no_hw_view = describe_hardware_codec_setting(&no_hw, true, false);
    assert_eq!(no_hw_view.status_label, "软件兜底");
    assert!(no_hw_view.show_reprobe_button);
}

/// 回归：临时探测失败/超时不得冒充驱动崩溃，仅诚实提示临时软件编解码并提供重新检测入口。
#[test]
fn transient_probe_failure_offers_retry_without_driver_crash_claim() {
    let mut transient = snapshot(HardwareCodecMode::ProbeUnavailable, false, false);
    transient.fault_reason = Some("硬件编解码探测在 15s 内未响应（疑似驱动初始化超时）".to_owned());
    let view = describe_hardware_codec_setting(&transient, true, false);
    assert_eq!(view.status_label, "检测未完成");
    assert_eq!(view.tone, HardwareCodecTone::Warning);
    assert!(view.switch_checked);
    assert!(!view.switch_disabled);
    assert!(view.show_reprobe_button);
    assert!(view.subtitle.contains("重新检测"));
    assert!(view.subtitle.contains("软件编解码"));
    assert!(!view.subtitle.contains("驱动异常"));
    assert!(!view.subtitle.contains("崩溃"));
    assert_eq!(
        startup_driver_fault_notice_text(&transient),
        None,
        "临时探测失败不得生成驱动崩溃启动轻提示"
    );

    // 用户主动关闭开关时，临时探测失败态不冒充外部锁定，仍允许按用户偏好保持关闭。
    let user_off_view = describe_hardware_codec_setting(&transient, false, false);
    assert!(!user_off_view.switch_checked);
    assert!(!user_off_view.switch_disabled);
    assert!(!user_off_view.show_reprobe_button);
}

#[test]
fn mixed_role_labels_and_retry_visibility_are_accurate() {
    let encoder_only = snapshot(HardwareCodecMode::Active, true, false);
    let view = describe_hardware_codec_setting(&encoder_only, true, false);
    assert_eq!(view.status_label, "部分加速");
    assert_eq!(view.tone, HardwareCodecTone::Success);
    assert_eq!(
        view.subtitle,
        "硬件编码可用，主控解码暂用软件回退（硬编 / 软解）"
    );
    assert!(!view.show_reprobe_button);

    let mut decoder_only_embedded = snapshot(HardwareCodecMode::Active, false, true);
    decoder_only_embedded.service_delegated = false;
    let embedded_view = describe_hardware_codec_setting(&decoder_only_embedded, true, false);
    assert_eq!(embedded_view.status_label, "部分加速");
    assert_eq!(embedded_view.subtitle, "仅本机硬件解码可用（软编 / 硬解）");
    assert!(
        embedded_view.show_reprobe_button,
        "仅本机硬解可用且用户启用硬编时必须提供重新检测入口"
    );
    let disabled_switch_view =
        describe_hardware_codec_setting(&decoder_only_embedded, false, false);
    assert!(!disabled_switch_view.show_reprobe_button);

    let mut decoder_only_delegated = snapshot(HardwareCodecMode::Active, false, true);
    decoder_only_delegated.service_delegated = true;
    decoder_only_delegated.service_connected = true;
    let delegated_view = describe_hardware_codec_setting(&decoder_only_delegated, true, false);
    assert_eq!(delegated_view.status_label, "部分加速");
    assert_eq!(
        delegated_view.subtitle,
        "后台服务暂用软件编码，本机硬件解码可用（软编 / 硬解）"
    );
    assert!(delegated_view.show_reprobe_button);
}

#[test]
fn service_connecting_state_suppresses_reprobe_and_shows_honest_sync_copy() {
    let mut status = snapshot(HardwareCodecMode::Active, false, true);
    status.service_delegated = true;
    status.service_connected = false;
    let view = describe_hardware_codec_setting(&status, true, false);
    assert_eq!(view.status_label, "服务连接中");
    assert_eq!(view.tone, HardwareCodecTone::Muted);
    assert_eq!(
        view.subtitle,
        "正在同步后台系统服务硬件能力，本机解码已就绪"
    );
    assert!(!view.show_reprobe_button);

    let mut no_decoder = snapshot(HardwareCodecMode::Active, false, false);
    no_decoder.service_delegated = true;
    no_decoder.service_connected = false;
    let view = describe_hardware_codec_setting(&no_decoder, true, false);
    assert_eq!(view.status_label, "服务连接中");
    assert!(view.subtitle.contains("正在连接后台系统服务"));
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

    let fault_view = describe_hardware_codec_setting(&service_fault, true, false);
    assert_eq!(fault_view.status_label, "已保护降级");
    assert_eq!(fault_view.tone, HardwareCodecTone::Warning);
    assert!(
        fault_view
            .subtitle
            .contains("后台系统服务检测到显卡驱动异常")
    );
    assert!(fault_view.subtitle.contains("0xC0000094"));
    assert!(fault_view.subtitle.contains("软编 / 硬解"));
    assert!(fault_view.show_reprobe_button);
    let notice = startup_driver_fault_notice_text(&service_fault)
        .expect("服务侧首次驱动故障必须触发启动轻提示");
    assert!(notice.contains("后台系统服务"));
    assert!(notice.contains("0xC0000094"));
    assert!(notice.contains("设置 → 常规"));

    let mut service_timeout = snapshot(HardwareCodecMode::ProbeUnavailable, false, true);
    service_timeout.source = HardwareCodecSource::HostService;
    service_timeout.service_delegated = true;
    service_timeout.service_connected = true;
    service_timeout.fault_reason = Some("硬件编解码探测在 15s 内未响应".to_owned());
    let timeout_view = describe_hardware_codec_setting(&service_timeout, true, false);
    assert_eq!(timeout_view.status_label, "检测未完成");
    assert_eq!(timeout_view.tone, HardwareCodecTone::Warning);
    assert!(timeout_view.subtitle.contains("后台系统服务"));
    assert!(timeout_view.subtitle.contains("软编 / 硬解"));
    assert!(timeout_view.subtitle.contains("重新检测"));
    assert!(!timeout_view.subtitle.contains("驱动异常"));
    assert!(!timeout_view.subtitle.contains("崩溃"));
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
    assert!(text.contains("后台系统服务"));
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
