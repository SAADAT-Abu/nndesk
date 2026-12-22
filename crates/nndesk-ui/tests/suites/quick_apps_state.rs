//! 选择器投影、配额和事务失败回归。@author kongweiguang

use super::*;
use chrono::Utc;
use nndesk_domain::{DeviceOs, EndpointIdentity};

/// 使用真实领域设备，确保默认页签来自持久化模型。
fn device() -> Device {
    Device::new(
        "Remote",
        EndpointIdentity::parse("test-remote-12345678").unwrap(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .unwrap()
}

/// 保留英文别名和窗口元数据，避免只测试基础名称。
fn entry(name: &str) -> RemoteAppCatalogEntry {
    let path = format!("C:/Apps/{name}.exe");
    RemoteAppCatalogEntry {
        app_id: stable_app_id(&path),
        name: name.into(),
        executable_path: path,
        english_name: None,
        icon_key: None,
        is_running: false,
        window_titles: vec![],
    }
}

/// 输入查询只改变可见投影，回车批量保存仍覆盖隐藏的勾选。
#[test]
fn multilingual_filter_and_selection_survive_search_refresh_and_failed_save() {
    let mut picker = Picker::new(&device());
    let mut chat = entry("微信");
    chat.english_name = Some("WeChat".into());
    chat.window_titles.push("项目讨论".into());
    picker.loaded(Ok(vec![chat.clone(), entry("Music")]), "");
    picker.toggle(0);
    for query in ["微信", "weixin", "wx", "wEchAt", "讨论"] {
        picker.filter(query);
        assert_eq!(picker.visible, [0], "{query}");
    }
    picker.filter("Music");
    picker.toggle(0);
    picker.filter("没有匹配");
    assert!(picker.visible.is_empty());
    assert_eq!(picker.batch().len(), 2);
    assert_eq!(picker.remaining(), MAX_QUICK_LAUNCH_APPS - 2);
    picker.loaded(Err("Connection failed".into()), "");
    assert_eq!(picker.selected.len(), 2);
    picker.loaded(Ok(vec![entry("Music"), chat]), "");
    picker.saving = true;
    picker.toggle(0);
    assert!(!picker.finish(Err("写入失败".into())));
    assert_eq!(picker.save_error.as_deref(), Some("写入失败"));
    assert!(!picker.saving);
    assert_eq!(picker.batch().len(), 2);
    assert!(picker.finish(Ok(device())));
}

/// 同一目录项在另一模式仍可选，历史路径大小写和斜杠差异不产生重复。
#[test]
fn current_mode_only_excludes_existing_paths_and_enforces_quota() {
    let mut device = device();
    let mut picker = Picker::new(&device);
    assert_eq!(picker.mode, QuickAppLaunchMode::DesktopQuick);
    let catalog: Vec<_> = (0..26).map(|index| entry(&format!("app{index}"))).collect();
    picker.loaded(Ok(catalog.clone()), "");
    for index in 0..26 {
        picker.toggle(index);
    }
    assert_eq!(picker.selected.len(), 24);
    picker.toggle(1);
    picker.toggle(25);
    assert_eq!(picker.selected.len(), 24);
    device.quick_apps = picker.batch();
    device.quick_apps[0].app_id = None;
    device.quick_apps[0].executable_path = r"c:\apps\APP0.EXE".into();
    let mut full = Picker::new(&device);
    full.loaded(Ok(catalog.clone()), "");
    assert_eq!(full.visible.len(), 2);
    full.toggle(0);
    assert!(full.selected.is_empty());
    device.quick_apps.pop();
    let mut last = Picker::new(&device);
    last.loaded(Ok(catalog.clone()), "");
    last.toggle(0);
    last.toggle(1);
    assert_eq!(last.selected.len(), 1);
    assert_eq!(last.remaining(), 0);
    last.toggle(0);
    assert_eq!(last.remaining(), 1);
    device.last_app_tab = QuickAppLaunchMode::StandaloneApp;
    let mut other = Picker::new(&device);
    other.loaded(Ok(catalog), "");
    assert_eq!(other.visible.len(), 26);
    other.toggle(0);
    let item = other.batch().pop().unwrap();
    assert_ne!(item.id, device.quick_apps[0].id);
    assert_eq!(item.launch_mode, QuickAppLaunchMode::StandaloneApp);
    assert!(item.app_id.is_some());
}
