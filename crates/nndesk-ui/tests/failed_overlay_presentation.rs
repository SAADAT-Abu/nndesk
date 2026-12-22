//! 远程会话连接失败覆盖层的分层可读文案、排障建议分类与诊断复制文本回归测试。
//!
//! @author kongweiguang

use nndesk_ui::session::{
    build_failed_card_copy_text, build_failed_card_presentation, classify_failed_card_guidance,
};

/// 回归测试：针对 Issue #2 旧版被控端透传的裸 `D3D11CreateDevice (0x887A0004)` 双重前缀报错，
/// 前端必须自动提炼清晰中文主因、给出针对性排查建议，并将干净的技术详情下沉至次级等宽行；
/// 而连接新版被控端（已格式化中文建议）时绝不再重复生成冗余等宽技术块。
#[test]
fn failed_card_presentation_refines_issue2_d3d11_unsupported_error() {
    let raw = "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)";
    let model = build_failed_card_presentation(raw);

    assert!(
        model
            .summary
            .contains("does not support hardware desktop capture")
    );
    assert!(model.summary.contains("0x887A0004"));
    assert!(!model.summary.contains("媒体管线错误："));
    assert!(!model.summary.contains("The specified device"));

    let guidance = model.guidance.expect("必须提供针对 0x887A0004 的排查建议");
    assert!(guidance.contains("automatic capture downgrade"));

    let detail = model
        .technical_detail
        .expect("旧版裸英文 COM 报错应保留精简技术详情供进阶排障");
    assert!(detail.starts_with("D3D11CreateDevice 失败"));
    assert!(!detail.contains("被控端媒体管线启动失败："));

    let friendly_new_host =
        "被控端图形环境或显卡驱动不支持硬件桌面采集（0x887A0004），请检查被控端显卡驱动后重试";
    let clean_model = build_failed_card_presentation(friendly_new_host);
    assert!(clean_model.summary.contains("0x887A0004"));
    assert!(clean_model.guidance.is_some());
    assert!(
        clean_model.technical_detail.is_none(),
        "新版被控端已润色的中文说明不得重复塞入等宽技术块：{clean_model:?}"
    );
}

/// 验证锁屏安全桌面（`0x80070005`）、无活跃显示器、UIPI 高权限与鉴权失败分类准确且文案清晰。
#[test]
fn failed_card_guidance_covers_lock_screen_headless_uipi_and_auth() {
    let lock = build_failed_card_presentation(
        "被控端媒体管线启动失败：媒体管线错误：DuplicateOutput 失败 (0x80070005)",
    );
    assert!(lock.summary.contains("denied by the system"));
    assert!(lock.summary.contains("0x80070005"));
    assert!(
        lock.guidance
            .is_some_and(|g| g.contains("Background system service"))
    );
    assert!(
        lock.technical_detail
            .as_deref()
            .is_some_and(|d| d.contains("DuplicateOutput"))
    );

    let friendly_lock = build_failed_card_presentation(
        "被控端屏幕采集被系统拒绝访问（0x80070005）：远端可能正处于息屏锁屏，请启用「后台系统服务」后重试",
    );
    assert!(
        friendly_lock.technical_detail.is_none(),
        "新版中文锁屏提示不应产生冗余等宽重复块"
    );

    assert!(
        classify_failed_card_guidance("被控端当前未检测到可用显示输出")
            .is_some_and(|g| g.contains("virtual display"))
    );
    assert!(
        classify_failed_card_guidance("SendInput 被管理员高权限窗口 UIPI 拦截")
            .is_some_and(|g| g.contains("Background system service"))
    );
    assert!(
        classify_failed_card_guidance("鉴权失败：临时 PIN 验证码错误")
            .is_some_and(|g| g.contains("start the connection again from the console"))
    );
}

/// 验证新版与旧版「未启用所选鉴权方式」错误都给出可执行中文引导，且主文案不泄漏枚举名。
#[test]
fn unavailable_auth_method_guidance_is_actionable_and_localized() {
    let trusted = build_failed_card_presentation("被控端未启用所选鉴权方式：受信任设备免密接入");
    assert!(
        trusted.guidance.is_some_and(|guidance| {
            guidance.contains("has not added this computer as a trusted device")
                && guidance.contains("Exit to the console")
                && guidance.contains("temporary PIN or unattended password")
        }),
        "受信任设备分支必须告诉用户如何改用外部凭据：{trusted:?}"
    );

    let legacy = build_failed_card_presentation(
        "被控端未启用所选鉴权方式：TrustedPeerKey（旧版 TemporaryPin / UnattendedPassword）",
    );
    assert!(!legacy.summary.contains("TrustedPeerKey"));
    assert!(!legacy.summary.contains("TemporaryPin"));
    assert!(!legacy.summary.contains("UnattendedPassword"));
    assert!(
        legacy
            .summary
            .contains("Trusted device passwordless access")
    );
    assert!(legacy.summary.contains("Temporary PIN"));
    assert!(legacy.summary.contains("Unattended password"));
    assert!(
        legacy
            .guidance
            .is_some_and(|guidance| guidance.contains("trusted device")),
        "旧版枚举文本也必须进入受信任设备专属引导：{legacy:?}"
    );

    for marker_only in ["Trusted device passwordless access", "TrustedPeerKey"] {
        assert!(
            classify_failed_card_guidance(marker_only)
                .is_some_and(|guidance| guidance.contains("Exit to the console")),
            "即使旧版只保留标记也必须给出可操作引导：{marker_only}"
        );
    }

    let other = build_failed_card_presentation("被控端未启用所选鉴权方式：临时验证码");
    assert!(
        other.guidance.is_some_and(|guidance| {
            guidance.contains(
                "confirm whether the peer enabled the temporary PIN or the unattended password",
            ) && !guidance.contains("has not added this computer as a trusted device")
        }),
        "其他未启用方式不得误报为信任关系问题：{other:?}"
    );
}

/// 验证一键复制诊断文本包含状态、目标主机与剥离冗余前缀后的完整错误详情。
#[test]
fn failed_card_copy_text_is_structured_and_clean() {
    let copied = build_failed_card_copy_text(
        "Connection failed",
        "OFFICE-PC",
        "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败 (0x887A0004)",
    );
    assert!(copied.contains("Status: Connection failed"), "{}", copied);
    assert!(copied.contains("Target host: OFFICE-PC"));
    assert!(copied.contains("Details: D3D11CreateDevice 失败 (0x887A0004)"));
    assert!(!copied.contains("媒体管线错误："));
    assert!(!copied.contains("Media pipeline error"));
}

/// Regression test: hosts running the English build send English failure reasons, and the
/// guidance classifier must map them to the same advice as the legacy Chinese reasons.
#[test]
fn english_host_failure_reasons_map_to_the_same_guidance_as_chinese_ones() {
    let pairs = [
        (
            "The host has not enabled the selected authentication method: Temporary PIN",
            "被控端未启用所选鉴权方式：临时验证码",
        ),
        (
            "The host detected no usable display output (it may be screen-off or have no display). Light up the remote screen or enable a virtual display on the host and retry",
            "被控端当前未检测到可用显示输出",
        ),
        (
            "No active DXGI display output available",
            "无可用活跃 DXGI 显示输出",
        ),
        (
            "The host has not enabled the selected authentication method: Trusted device passwordless access",
            "被控端未启用所选鉴权方式：受信任设备免密接入",
        ),
    ];
    for (english, chinese) in pairs {
        let english_guidance = classify_failed_card_guidance(english);
        assert!(english_guidance.is_some(), "no guidance for {english:?}");
        assert_eq!(
            english_guidance,
            classify_failed_card_guidance(chinese),
            "English and Chinese reasons must share guidance: {english:?}"
        );
    }
}
