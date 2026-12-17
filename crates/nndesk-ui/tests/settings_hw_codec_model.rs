//! 「设置 → 常规」硬件编解码加速状态呈现模型与启动驱动异常轻提示外置回归测试。
//!
//! @author kongweiguang

use nndesk_ui::{
    HardwareCodecMode, HardwareCodecStatusSnapshot, HardwareCodecTone,
    describe_hardware_codec_setting, startup_driver_fault_notice_text,
};

/// 验证全部 5 种硬件编解码运行态的文案、指示色调、开关禁用态与「重新检测」按钮可见性严格自洽。
#[test]
fn hardware_codec_setting_presentation_covers_all_modes_accurately() {
    // 1. 正常就绪（硬编 / 硬解）
    let active = HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::Active,
        hw_encoder: true,
        hw_decoder: true,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
    };
    let active_view = describe_hardware_codec_setting(&active, true, false);
    assert_eq!(active_view.status_label, "已就绪");
    assert_eq!(active_view.tone, HardwareCodecTone::Success);
    assert!(active_view.subtitle.contains("硬编 / 硬解"));
    assert!(active_view.switch_checked);
    assert!(!active_view.switch_disabled);
    assert!(!active_view.show_reprobe_button);
    assert_eq!(startup_driver_fault_notice_text(&active), None);

    // 2. 驱动异常自动保护降级（如 AMD amdxc64.dll 0xC0000094 整数除零）
    let fault = HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::DriverFaultFallback,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: Some("0xC0000094".to_owned()),
        fault_reason: Some("硬件编解码探测异常退出：0xC0000094（显卡驱动整数除零异常）".to_owned()),
        freshly_tripped_fault: true,
    };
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
    let user_off = HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::DisabledByUser,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
    };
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
    let env_off = HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::DisabledByEnvOrCli,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
    };
    let env_off_view = describe_hardware_codec_setting(&env_off, true, false);
    assert_eq!(env_off_view.status_label, "外部禁用");
    assert!(!env_off_view.switch_checked);
    assert!(env_off_view.switch_disabled);
    assert!(!env_off_view.show_reprobe_button);

    // 5. 未检测到硬件编解码器
    let no_hw = HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::NoHardwareDetected,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
    };
    let no_hw_view = describe_hardware_codec_setting(&no_hw, true, false);
    assert_eq!(no_hw_view.status_label, "软件兜底");
    assert!(no_hw_view.show_reprobe_button);
}

/// 回归：临时探测失败/超时不得冒充驱动崩溃，仅诚实提示临时软件编解码并提供重新检测入口。
#[test]
fn transient_probe_failure_offers_retry_without_driver_crash_claim() {
    let transient = HardwareCodecStatusSnapshot {
        mode: HardwareCodecMode::ProbeUnavailable,
        hw_encoder: false,
        hw_decoder: false,
        fault_code_hex: None,
        fault_reason: Some("硬件编解码探测在 15s 内未响应（疑似驱动初始化超时）".to_owned()),
        freshly_tripped_fault: false,
    };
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
