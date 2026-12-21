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

    assert!(model.summary.contains("不支持硬件桌面采集"));
    assert!(model.summary.contains("0x887A0004"));
    assert!(!model.summary.contains("媒体管线错误："));
    assert!(!model.summary.contains("The specified device"));

    let guidance = model.guidance.expect("必须提供针对 0x887A0004 的排查建议");
    assert!(guidance.contains("自动降级"));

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
    assert!(lock.summary.contains("拒绝访问"));
    assert!(lock.summary.contains("0x80070005"));
    assert!(lock.guidance.is_some_and(|g| g.contains("后台系统服务")));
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
            .is_some_and(|g| g.contains("虚拟显示器"))
    );
    assert!(
        classify_failed_card_guidance("SendInput 被管理员高权限窗口 UIPI 拦截")
            .is_some_and(|g| g.contains("后台系统服务"))
    );
    assert!(
        classify_failed_card_guidance("鉴权失败：临时 PIN 验证码错误")
            .is_some_and(|g| g.contains("主控台重新发起连接"))
    );
}

/// 验证新版与旧版「未启用所选鉴权方式」错误都给出可执行中文引导，且主文案不泄漏枚举名。
#[test]
fn unavailable_auth_method_guidance_is_actionable_and_localized() {
    let trusted = build_failed_card_presentation("被控端未启用所选鉴权方式：受信任设备免密接入");
    assert!(
        trusted.guidance.is_some_and(|guidance| {
            guidance.contains("尚未将本机列入受信任设备")
                && guidance.contains("退出返回主控台")
                && guidance.contains("临时验证码或无人值守密码")
        }),
        "受信任设备分支必须告诉用户如何改用外部凭据：{trusted:?}"
    );

    let legacy = build_failed_card_presentation(
        "被控端未启用所选鉴权方式：TrustedPeerKey（旧版 TemporaryPin / UnattendedPassword）",
    );
    assert!(!legacy.summary.contains("TrustedPeerKey"));
    assert!(!legacy.summary.contains("TemporaryPin"));
    assert!(!legacy.summary.contains("UnattendedPassword"));
    assert!(legacy.summary.contains("受信任设备免密接入"));
    assert!(legacy.summary.contains("临时验证码"));
    assert!(legacy.summary.contains("无人值守密码"));
    assert!(
        legacy
            .guidance
            .is_some_and(|guidance| guidance.contains("受信任设备")),
        "旧版枚举文本也必须进入受信任设备专属引导：{legacy:?}"
    );

    for marker_only in ["受信任设备免密接入", "TrustedPeerKey"] {
        assert!(
            classify_failed_card_guidance(marker_only)
                .is_some_and(|guidance| guidance.contains("退出返回主控台")),
            "即使旧版只保留标记也必须给出可操作引导：{marker_only}"
        );
    }

    let other = build_failed_card_presentation("被控端未启用所选鉴权方式：临时验证码");
    assert!(
        other.guidance.is_some_and(|guidance| {
            guidance.contains("确认对端启用的是临时验证码还是无人值守密码")
                && !guidance.contains("尚未将本机列入受信任设备")
        }),
        "其他未启用方式不得误报为信任关系问题：{other:?}"
    );
}

/// 验证一键复制诊断文本包含状态、目标主机与剥离冗余前缀后的完整错误详情。
#[test]
fn failed_card_copy_text_is_structured_and_clean() {
    let copied = build_failed_card_copy_text(
        "连接失败",
        "OFFICE-PC",
        "被控端媒体管线启动失败：媒体管线错误：D3D11CreateDevice 失败 (0x887A0004)",
    );
    assert!(copied.contains("状态：连接失败"));
    assert!(copied.contains("目标主机：OFFICE-PC"));
    assert!(copied.contains("详情：D3D11CreateDevice 失败 (0x887A0004)"));
    assert!(!copied.contains("媒体管线错误："));
}
