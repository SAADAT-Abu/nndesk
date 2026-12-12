//! 两种启动模式的领域不变量。@author kongweiguang

use chrono::Utc;
use nndesk_domain::{
    Device, DeviceOs, EndpointIdentity,
    QuickAppLaunchMode::{DesktopQuick, StandaloneApp},
    QuickLaunchApp,
};
use uuid::Uuid;

/// 克隆到另一页时应保留软件标识而非行号；同页重复添加按路径或标识更新原位。
#[test]
fn app_identity_and_row_identity_are_distinct() {
    let now = Utc::now();
    let mut device = Device::new(
        "测试",
        EndpointIdentity::parse("dual-apps").unwrap(),
        DeviceOs::Windows,
        now,
    )
    .unwrap();
    let mut app = QuickLaunchApp {
        id: Uuid::new_v4(),
        name: "工具".into(),
        executable_path: "C:/app.exe".into(),
        app_id: Some("Editor".into()),
        launch_mode: DesktopQuick,
        args: vec![],
        icon_key: None,
    };
    let desktop = device.upsert_quick_app(app.clone(), now).unwrap();
    app.launch_mode = StandaloneApp;
    let standalone = device.upsert_quick_app(app.clone(), now).unwrap();
    assert_ne!(desktop, standalone);
    app.id = Uuid::new_v4();
    app.executable_path = "D:/new.exe".into();
    assert_eq!(
        device.upsert_quick_app(app.clone(), now).unwrap(),
        standalone
    );
    app.app_id = None;
    app.executable_path = r"d:\NEW.EXE".into();
    assert_eq!(device.upsert_quick_app(app, now).unwrap(), standalone);
    assert_eq!(device.quick_apps.len(), 2);
    let before = device.clone();
    assert!(
        device
            .reorder_quick_apps_for_mode(StandaloneApp, &[desktop], now)
            .is_err()
    );
    assert_eq!(device, before);
    assert!(device.remove_quick_app(standalone, now));
    assert_eq!(device.quick_apps[0].id, desktop);
}
