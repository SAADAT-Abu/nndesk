//! Windows 电源与安全控制适配（`SystemControlAdapter`）零副作用集成测试：
//! 验证 5 类电源/安全动作派发、权限错误透传（绝不假成功）、`InputLockGuard` 与 `SessionSystemControlGuard`
//! 的 Drop 自动解锁与隐私屏唤醒兜底，全程使用可注入模拟后端，严禁触发真实宿主机锁屏/关机/重启/熄屏。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nndesk_application::{AppError, RemotePowerAction, ports::system::HostPowerControlPort};
use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::{
    InfraError, SystemControlAdapter, SystemControlBackend, build_windows_autostart_command,
    evaluate_windows_permissions, windows_host_capabilities,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 零副作用观测型系统控制后端，用于精确断言调用序列与故障透传而不影响宿主机。
#[derive(Default)]
struct RecordingSystemControlBackend {
    events: Mutex<Vec<String>>,
    host_muted: AtomicBool,
    fail_lock_input_enable: bool,
    fail_lock_input_disable: bool,
    fail_send_sas: bool,
    fail_shutdown: bool,
    fail_host_audio_mute: bool,
    reported_effective_mode: Option<PrivacyScreenMode>,
}

impl RecordingSystemControlBackend {
    fn record(&self, event: impl Into<String>) -> Result<(), InfraError> {
        let mut guard = self.events.lock().map_err(|_| InfraError::SystemControl {
            action: "mock_lock",
            reason: "测试记录锁已中毒".to_owned(),
        })?;
        guard.push(event.into());
        Ok(())
    }

    fn snapshot(&self) -> Result<Vec<String>, Box<dyn Error>> {
        let guard = self.events.lock().map_err(|_| "mock lock poisoned")?;
        Ok(guard.clone())
    }
}

impl SystemControlBackend for RecordingSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        self.record("lock_screen")
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        self.record("sign_out")
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        if self.fail_send_sas {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: "模拟非系统服务上下文缺少 SendSAS 权限".to_owned(),
            });
        }
        self.record("send_ctrl_alt_del")
    }

    fn restart(&self) -> Result<(), InfraError> {
        self.record("restart")
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        if self.fail_shutdown {
            return Err(InfraError::PermissionDenied {
                action: "shutdown",
                reason: "模拟缺少 SeShutdownPrivilege".to_owned(),
            });
        }
        self.record("shutdown")
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        if locked && self.fail_lock_input_enable {
            return Err(InfraError::PermissionDenied {
                action: "lock_remote_input",
                reason: "模拟 BlockInput 拒绝访问".to_owned(),
            });
        }
        if !locked && self.fail_lock_input_disable {
            return Err(InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "模拟解除输入锁失败".to_owned(),
            });
        }
        self.record(format!("input_locked:{locked}"))
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.record(format!("privacy_screen:{enabled}"))
    }

    fn effective_privacy_mode(&self, state_mode: PrivacyScreenMode) -> PrivacyScreenMode {
        self.reported_effective_mode.unwrap_or(state_mode)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        if self.fail_host_audio_mute {
            return Err(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "模拟平台不支持扬声器静音控制".to_owned(),
            });
        }
        let previous = self.host_muted.swap(muted, Ordering::SeqCst);
        self.record(format!("host_audio_muted:{muted}"))?;
        Ok(previous)
    }
}

/// 验证 5 种 `RemotePowerAction` 全部精准派发至后端，且权限不足错误被如实转换为 `AppError::PermissionDenied`。
#[test]
fn system_control_dispatches_all_power_actions_and_propagates_errors() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    adapter.execute_power_action(RemotePowerAction::LockScreen)?;
    adapter.execute_power_action(RemotePowerAction::SignOut)?;
    adapter.execute_power_action(RemotePowerAction::SendCtrlAltDel)?;
    adapter.execute_power_action(RemotePowerAction::Restart)?;
    adapter.execute_power_action(RemotePowerAction::Shutdown)?;

    assert_eq!(
        backend.snapshot()?,
        vec![
            "lock_screen",
            "sign_out",
            "send_ctrl_alt_del",
            "restart",
            "shutdown",
        ]
    );

    // 验证权限不足时严禁假成功，必须透传强类型权限拒绝错误。
    let denied_backend = Arc::new(RecordingSystemControlBackend {
        fail_send_sas: true,
        fail_shutdown: true,
        ..Default::default()
    });
    let denied_adapter = SystemControlAdapter::with_backend(denied_backend);
    let sas_err = denied_adapter
        .send_ctrl_alt_del()
        .err()
        .ok_or("缺少 SendSAS 权限时必须报错")?;
    assert!(matches!(
        AppError::from(sas_err),
        AppError::PermissionDenied(_)
    ));

    let shutdown_err = denied_adapter
        .shutdown()
        .err()
        .ok_or("缺少 SeShutdownPrivilege 时必须报错")?;
    assert!(matches!(
        AppError::from(shutdown_err),
        AppError::PermissionDenied(_)
    ));
    Ok(())
}

/// 真熄屏回退必须如实上报后端实际生效模式，绝不把请求目标伪报为已关物理屏。
#[test]
fn fallback_privacy_mode_reports_actual_effective_mode_not_requested_target() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend {
        reported_effective_mode: Some(PrivacyScreenMode::BlackoutCurtain),
        ..Default::default()
    });
    let adapter = SystemControlAdapter::with_backend(backend);
    adapter.set_privacy_mode(PrivacyScreenMode::MonitorPowerOff)?;
    assert_eq!(
        adapter.privacy_screen_mode(),
        PrivacyScreenMode::BlackoutCurtain,
        "请求关物理屏但实际降级黑幕时必须上报真实生效模式"
    );
    assert!(adapter.is_privacy_screen_enabled());
    assert_eq!(
        adapter.effective_privacy_mode(),
        PrivacyScreenMode::BlackoutCurtain
    );
    Ok(())
}

/// 验证 `InputLockGuard` 在作用域结束时自动调用 `BlockInput(FALSE)` 解锁，且显式 `release()` 不重复解锁。
#[test]
fn input_lock_guard_auto_unlocks_on_drop_and_explicit_release() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    {
        let _guard = adapter.acquire_input_lock_guard()?;
        assert!(adapter.is_remote_input_locked());
    }
    assert!(!adapter.is_remote_input_locked());
    assert_eq!(
        backend.snapshot()?,
        vec!["input_locked:true", "input_locked:false"]
    );

    let guard = adapter.acquire_input_lock_guard()?;
    assert!(adapter.is_remote_input_locked());
    guard.release()?;
    assert!(!adapter.is_remote_input_locked());
    assert_eq!(
        backend.snapshot()?,
        vec![
            "input_locked:true",
            "input_locked:false",
            "input_locked:true",
            "input_locked:false",
        ]
    );

    // 加锁失败时不能标记已锁定，也不应创建守卫。
    let failing = Arc::new(RecordingSystemControlBackend {
        fail_lock_input_enable: true,
        ..Default::default()
    });
    let fail_adapter = SystemControlAdapter::with_backend(failing);
    assert!(fail_adapter.acquire_input_lock_guard().is_err());
    assert!(!fail_adapter.is_remote_input_locked());
    Ok(())
}

/// 验证 `SessionSystemControlGuard` 退出时同时解除输入锁定与隐私黑屏、严格幂等，且单项失败不阻断其余恢复。
#[test]
fn session_control_guard_restores_input_lock_and_privacy_screen_resiliently() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    {
        let _guard = adapter.session_guard();
        adapter.set_remote_input_locked(true)?;
        adapter.set_privacy_screen(true)?;
        assert!(adapter.is_remote_input_locked());
        assert!(adapter.is_privacy_screen_enabled());
    }

    assert!(!adapter.is_remote_input_locked());
    assert!(!adapter.is_privacy_screen_enabled());
    assert_eq!(
        backend.snapshot()?,
        vec![
            "input_locked:true",
            "privacy_screen:true",
            "input_locked:false",
            "privacy_screen:false",
        ]
    );

    // 再次恢复严格幂等，不重复触发底层调用。
    adapter.restore_safe_defaults()?;
    assert_eq!(backend.snapshot()?.len(), 4);

    // 即使解锁键鼠失败，仍必须继续唤醒隐私黑屏，防止物理屏永久黑屏。
    let partial_backend = Arc::new(RecordingSystemControlBackend {
        fail_lock_input_disable: true,
        ..Default::default()
    });
    let partial_adapter = SystemControlAdapter::with_backend(partial_backend.clone());
    partial_adapter.set_remote_input_locked(true)?;
    partial_adapter.set_privacy_screen(true)?;
    let err = partial_adapter
        .restore_safe_defaults()
        .err()
        .ok_or("单项恢复失败时必须向上报告错误")?;
    assert!(matches!(AppError::from(err), AppError::Internal(_)));
    assert!(!partial_adapter.is_privacy_screen_enabled());
    assert_eq!(
        partial_backend.snapshot()?,
        vec![
            "input_locked:true",
            "privacy_screen:true",
            "privacy_screen:false",
        ]
    );
    Ok(())
}

/// 验证宿主机扬声器静音首次开启记住原态、重复调用幂等、手动关闭后恢复并清空接管状态。
#[test]
fn host_audio_mute_remembers_original_is_idempotent_and_unmutes_cleanly() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    // 首次开启静音：记住原本未静音（false）。
    assert!(!adapter.set_host_audio_muted(true)?);
    assert!(adapter.is_host_audio_muted());
    assert_eq!(adapter.original_host_audio_muted(), Some(false));
    assert!(backend.host_muted.load(Ordering::SeqCst));

    // 重复开启静音必须严格幂等：不触发多余后端调用，且绝不覆写已记录的原始状态。
    assert!(adapter.set_host_audio_muted(true)?);
    assert_eq!(adapter.original_host_audio_muted(), Some(false));
    assert_eq!(backend.snapshot()?, vec!["host_audio_muted:true"]);

    // 手动关闭静音：取消宿主机静音并清空原态记录。
    assert!(adapter.set_host_audio_muted(false)?);
    assert!(!adapter.is_host_audio_muted());
    assert_eq!(adapter.original_host_audio_muted(), None);
    assert!(!backend.host_muted.load(Ordering::SeqCst));

    // 重复关闭静音保持幂等，不触发多余底层调用。
    assert!(!adapter.set_host_audio_muted(false)?);
    assert_eq!(
        backend.snapshot()?,
        vec!["host_audio_muted:true", "host_audio_muted:false"]
    );

    // 后端不支持时必须如实透传 `Unsupported` 错误且不脏写状态。
    let unsupported_backend = Arc::new(RecordingSystemControlBackend {
        fail_host_audio_mute: true,
        ..Default::default()
    });
    let unsupported_adapter = SystemControlAdapter::with_backend(unsupported_backend);
    let err = unsupported_adapter
        .set_host_audio_muted(true)
        .err()
        .ok_or("不支持的后端必须返回错误")?;
    assert!(matches!(err, InfraError::Unsupported { .. }));
    assert!(!unsupported_adapter.is_host_audio_muted());
    assert_eq!(unsupported_adapter.original_host_audio_muted(), None);
    Ok(())
}

/// 验证 `SessionSystemControlGuard::drop()` 自动将宿主机恢复至连接前原始静音态（涵盖原本未静音与原本已静音两种场景）。
#[test]
fn host_audio_mute_drop_guard_restores_original_state_on_exit() -> TestResult {
    // 场景 1：连接前宿主机未静音（false），会话开启静音后直接断开 -> 自动解除静音，绝不永久静音。
    let unmuted_backend = Arc::new(RecordingSystemControlBackend::default());
    let unmuted_adapter = SystemControlAdapter::with_backend(unmuted_backend.clone());
    {
        let _guard = unmuted_adapter.session_guard();
        assert!(!unmuted_adapter.set_host_audio_muted(true)?);
        assert!(unmuted_adapter.set_host_audio_muted(true)?);
        assert!(unmuted_backend.host_muted.load(Ordering::SeqCst));
    }
    assert!(!unmuted_backend.host_muted.load(Ordering::SeqCst));
    assert!(!unmuted_adapter.is_host_audio_muted());
    assert_eq!(unmuted_adapter.original_host_audio_muted(), None);
    assert_eq!(
        unmuted_backend.snapshot()?,
        vec!["host_audio_muted:true", "host_audio_muted:false"]
    );
    // 二次恢复严格幂等。
    unmuted_adapter.restore_safe_defaults()?;
    assert_eq!(unmuted_backend.snapshot()?.len(), 2);

    // 场景 2：连接前宿主机本就静音（true），会话接管后即使中途取消静音，退出时仍自动恢复原静音态（true）。
    let premuted_backend = Arc::new(RecordingSystemControlBackend {
        host_muted: AtomicBool::new(true),
        ..Default::default()
    });
    let premuted_adapter = SystemControlAdapter::with_backend(premuted_backend.clone());
    {
        let _guard = premuted_adapter.session_guard();
        assert!(premuted_adapter.set_host_audio_muted(true)?);
        assert_eq!(premuted_adapter.original_host_audio_muted(), Some(true));
        assert!(premuted_adapter.set_host_audio_muted(false)?);
        assert!(!premuted_backend.host_muted.load(Ordering::SeqCst));
    }
    assert!(premuted_backend.host_muted.load(Ordering::SeqCst));
    assert!(!premuted_adapter.is_host_audio_muted());
    assert_eq!(premuted_adapter.original_host_audio_muted(), None);
    assert_eq!(
        premuted_backend.snapshot()?,
        vec![
            "host_audio_muted:true",
            "host_audio_muted:false",
            "host_audio_muted:true",
        ]
    );
    Ok(())
}

/// 验证即使其他安全项恢复失败，`restore_safe_defaults()` 仍强制还原宿主机原始静音态。
#[test]
fn restore_safe_defaults_still_restores_host_audio_mute_on_partial_failure() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend {
        fail_lock_input_disable: true,
        ..Default::default()
    });
    let adapter = SystemControlAdapter::with_backend(backend.clone());
    adapter.set_remote_input_locked(true)?;
    adapter.set_privacy_screen(true)?;
    adapter.set_host_audio_muted(true)?;

    let err = adapter
        .restore_safe_defaults()
        .err()
        .ok_or("输入锁解锁失败时应汇总报错")?;
    assert!(matches!(AppError::from(err), AppError::Internal(_)));
    assert!(!backend.host_muted.load(Ordering::SeqCst));
    assert!(!adapter.is_host_audio_muted());
    assert_eq!(adapter.original_host_audio_muted(), None);
    assert!(!adapter.is_privacy_screen_enabled());
    Ok(())
}

/// 只通过注入后端验证能力和端口契约，避免生产工厂注册的全局回调污染模拟场景。
#[test]
fn windows_ports_capabilities_and_mock_dispatch() -> TestResult {
    let std_caps = windows_host_capabilities(false, false);
    assert!(std_caps.supports_privacy_screen);
    assert!(std_caps.supports_host_mute);
    assert!(!std_caps.supports_lock_input);
    assert!(!std_caps.supports_ctrl_alt_del);
    assert!(!std_caps.supports_virtual_display);

    let admin_caps = windows_host_capabilities(true, true);
    assert!(admin_caps.supports_lock_input);
    assert!(admin_caps.supports_ctrl_alt_del);
    assert!(admin_caps.supports_virtual_display);

    let std_perms = evaluate_windows_permissions(false);
    assert!(std_perms.is_ready_for_host());
    assert!(std_perms.guidance.is_some());
    let admin_perms = evaluate_windows_permissions(true);
    assert!(admin_perms.is_ready_for_host());
    assert!(admin_perms.guidance.is_none());

    let cmd = build_windows_autostart_command(
        Path::new(r"C:\Program Files\NNDesk\nndesk-desktop.exe"),
        &[
            "--minimized".to_owned(),
            "--profile".to_owned(),
            "my work".to_owned(),
        ],
    )?;
    assert_eq!(
        cmd,
        "\"C:\\Program Files\\NNDesk\\nndesk-desktop.exe\" --minimized --profile \"my work\""
    );

    let backend = Arc::new(RecordingSystemControlBackend::default());
    let port: Arc<dyn HostPowerControlPort> =
        Arc::new(SystemControlAdapter::with_backend(backend.clone()));
    port.execute_power_action(RemotePowerAction::LockScreen)?;
    port.set_privacy_screen(true)?;
    port.set_input_locked(true)?;
    port.set_host_audio_muted(true)?;
    assert_eq!(
        backend.snapshot()?,
        vec![
            "lock_screen",
            "privacy_screen:true",
            "input_locked:true",
            "host_audio_muted:true",
        ]
    );

    Ok(())
}

/// 验证 Windows `SoftwareSASGeneration` 策略规划：
/// - 缺失或为 `0` 时最小权限启用位 0（`1`，允许系统服务调用 `SendSAS(FALSE)`）；
/// - 已为 `1` 或 `3` 时返回 `None` 零冗余写入且绝不降级已有 `3`；
/// - 当前为 `2`（仅允许轻松访问应用）时提升为 `3`，保留既有授权；
/// - 越界损坏值必须收敛到合法最小权限 `1`，不能按位合并或因位 0 已置位而漏修。
#[test]
fn software_sas_generation_policy_enables_service_bit_idempotently_without_downgrading() {
    use nndesk_infrastructure::platform::win_power::{
        SOFTWARE_SAS_ALLOW_ALL, SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS, SOFTWARE_SAS_ALLOW_SERVICES,
        SOFTWARE_SAS_GENERATION_VALUE, WINDOWS_POLICIES_SYSTEM_SUBKEY,
        plan_software_sas_generation_update,
    };

    assert_eq!(
        WINDOWS_POLICIES_SYSTEM_SUBKEY,
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"
    );
    assert_eq!(SOFTWARE_SAS_GENERATION_VALUE, "SoftwareSASGeneration");
    assert_eq!(SOFTWARE_SAS_ALLOW_SERVICES, 1);
    assert_eq!(SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS, 2);
    assert_eq!(SOFTWARE_SAS_ALLOW_ALL, 3);

    assert_eq!(
        plan_software_sas_generation_update(None),
        Some(SOFTWARE_SAS_ALLOW_SERVICES)
    );
    assert_eq!(
        plan_software_sas_generation_update(Some(0)),
        Some(SOFTWARE_SAS_ALLOW_SERVICES)
    );
    assert_eq!(
        plan_software_sas_generation_update(Some(SOFTWARE_SAS_ALLOW_EASE_OF_ACCESS)),
        Some(SOFTWARE_SAS_ALLOW_ALL)
    );
    assert_eq!(
        plan_software_sas_generation_update(Some(SOFTWARE_SAS_ALLOW_SERVICES)),
        None
    );
    assert_eq!(
        plan_software_sas_generation_update(Some(SOFTWARE_SAS_ALLOW_ALL)),
        None
    );
    for invalid in [4, 5, u32::MAX] {
        assert_eq!(
            plan_software_sas_generation_update(Some(invalid)),
            Some(SOFTWARE_SAS_ALLOW_SERVICES),
            "损坏策略 {invalid} 必须自愈为合法的服务授权值"
        );
    }
}
