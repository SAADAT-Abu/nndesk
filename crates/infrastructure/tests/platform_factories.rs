//! 真实平台工厂会安装进程级回调，单独运行以隔离模拟后端测试。
//! @author kongweiguang

use nndesk_infrastructure::{
    create_auto_start, create_host_power_control, create_permission_checker, create_sleep_inhibitor,
};

/// 只探测系统能力和短期防休眠租约，不修改自启动、权限或电源配置。
#[test]
fn platform_factories_and_sleep_inhibitor_lifecycle() -> Result<(), Box<dyn std::error::Error>> {
    let power_ctrl = create_host_power_control();
    let _caps = power_ctrl.capabilities();
    let _auto_start = create_auto_start();
    let sleep = create_sleep_inhibitor();
    let checker = create_permission_checker();
    let perms = checker.check_permissions();

    #[cfg(windows)]
    {
        assert!(perms.is_ready_for_host());
        assert!(!sleep.is_inhibited());
        sleep.set_inhibited(true, "unit-test")?;
        assert!(sleep.is_inhibited());
        sleep.set_inhibited(true, "unit-test")?;
        assert!(sleep.is_inhibited());
        sleep.set_inhibited(false, "unit-test")?;
        assert!(!sleep.is_inhibited());
    }
    #[cfg(not(windows))]
    {
        let _ = (sleep, perms);
    }
    Ok(())
}
