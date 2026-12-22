//! 设备名称去 UUID/短哈希根因自愈、旧版 `file_receive_dir` 偏好向后兼容与画布拖放落点解析专项回归测试。
//!
//! @author kongweiguang

use std::{fs, path::Path, sync::Arc, time::Duration};

use chrono::Utc;
use nndesk_application::{
    ShutdownDeadline, clean_peer_display_name_for_os, default_device_display_name,
    is_placeholder_device_name,
    ports::{media::DisplayInfo, storage::DeviceRepository},
};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    host_file_transfer_io::{parse_drop_target_remote_path, resolve_upload_target_path},
    runtime::DesktopRuntime,
};
use nndesk_domain::{Device, DeviceOs, EndpointIdentity};
use nndesk_infrastructure::{DataDirLayout, normalized_drop_to_screen_point};

/// 验证各类占位名（默认名、Unicode/ASCII 截断短码、裸 64 位 hex EndpointId、标准 UUID 与友好系统默认名）
/// 均可被精准识别且绝不误判真实主机名或中文备注名。
#[test]
fn placeholder_device_name_covers_uuid_hex_and_friendly_fallbacks_without_false_positives() {
    let ep =
        EndpointIdentity::parse("16552bd50135aac388d605d476ceaee0b44bcd74345a18101e94c2807ad62ae7")
            .expect("valid endpoint");

    for placeholder in [
        "",
        "   ",
        "NNDesk-Host",
        "nndesk",
        "16552b…2ae7",
        "16552b...2ae7",
        ep.as_str(),
        "182b4aaf-f83a-4f0a-a33c-d4c70d6b4770",
        "Windows device",
        "macOS device",
        "Linux device",
        "Unnamed device",
        "Windows 设备",
        "macOS 设备",
        "Linux 设备",
        "未命名设备",
    ] {
        assert!(
            is_placeholder_device_name(placeholder),
            "应将 `{placeholder}` 判定为占位设备名"
        );
    }

    for real_name in [
        "KONGWEIGUANG",
        "DESKTOP-9A2F1BC",
        "bwy-bjb",
        "卧室渲染主机",
        "studio-mac-01",
    ] {
        assert!(
            !is_placeholder_device_name(real_name),
            "绝不能将真实设备名 `{real_name}` 误判为占位名"
        );
    }

    assert_eq!(
        clean_peer_display_name_for_os("16552b…2ae7", DeviceOs::Windows),
        default_device_display_name(DeviceOs::Windows)
    );
    assert_eq!(
        clean_peer_display_name_for_os("182b4aaf-f83a-4f0a-a33c-d4c70d6b4770", DeviceOs::MacOs),
        "macOS device"
    );
    assert_eq!(
        clean_peer_display_name_for_os("NNDesk-Host", DeviceOs::Linux),
        "Linux device"
    );
    assert_eq!(
        clean_peer_display_name_for_os("  办公室主力机  ", DeviceOs::Windows),
        "办公室主力机"
    );
}

/// 验证历史 SQLite 中遗留的 `16552b…2ae7` 截断哈希设备名会在启动/拉取设备列表时无感迁移为友好系统名，
/// 且后续收到真实 `HostInfo.host_name` 后继续自动自愈为真实计算机名。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_short_hash_device_name_migrates_to_friendly_label_and_heals_on_host_info() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(tmp.path()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");

    let peer_ep =
        EndpointIdentity::parse("16552bd50135aac388d605d476ceaee0b44bcd74345a18101e94c2807ad62ae7")
            .expect("peer ep");
    let legacy_dev = Device::new(
        peer_ep.short_label(),
        peer_ep.clone(),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("legacy device");
    let dev_id = legacy_dev.id;
    rt.device_repo
        .save_device(&legacy_dev)
        .await
        .expect("persist legacy device");

    let bridge = rt.ui_bridge();
    let devices = tokio::task::spawn_blocking({
        let b = Arc::clone(&bridge);
        move || b.devices()
    })
    .await
    .expect("join devices");
    assert_eq!(devices.len(), 1);
    assert_eq!(
        devices[0].name, "Windows device",
        "历史遗留的截断哈希名应自动迁愈为人类可读的系统默认名"
    );

    // 收到远端真实计算机名后，仍能从“Windows 设备”自动自愈为真实主机名。
    rt.heal_peer_device_name(
        peer_ep,
        Some(DeviceOs::Windows),
        "HOME-GAMING-PC".to_owned(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if rt
            .device_repo
            .get_device(dev_id)
            .await
            .expect("query healed")
            .is_some_and(|d| d.name == "HOME-GAMING-PC")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let healed = rt
        .device_repo
        .get_device(dev_id)
        .await
        .expect("query healed")
        .expect("device exists");
    assert_eq!(healed.name, "HOME-GAMING-PC");

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3)))
        .await
        .expect("shutdown runtime");
}

/// 验证移除 `file_receive_dir` 后，旧版包含该字段的 `ui_preferences.json` 仍可零报错加载，
/// 且隔离模式下 `resolve_download_dir` 严格约束在数据根目录下不触碰宿主机桌面。
#[test]
fn legacy_ui_preferences_with_file_receive_dir_loads_cleanly_and_isolates_download_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let legacy_json = r#"{
        "prevent_sleep": true,
        "clipboard_assist_auto_detect": false,
        "file_receive_dir": "Downloads/nnDesk",
        "allow_same_account_control": false,
        "assist_auth_mode": "both",
        "allow_assist_file_transfer": true,
        "mac_win": "command",
        "mac_alt": "option",
        "mac_ctrl": "control",
        "server_url": "http://127.0.0.1:21116"
    }"#;
    fs::write(tmp.path().join("ui_preferences.json"), legacy_json).expect("write legacy json");

    let mgr = DesktopPrefsManager::load_with_isolation(tmp.path(), true);
    let prefs = mgr.ui_preferences();
    assert!(prefs.prevent_sleep);
    assert!(!prefs.clipboard_assist_auto_detect);
    assert!(!prefs.allow_same_account_control);
    assert_eq!(prefs.server_url, "http://127.0.0.1:21116");
    assert_eq!(mgr.resolve_download_dir(), tmp.path().join("downloads"));
}

/// 验证画布拖放落点 `/@drop/{display_id}/{x_norm}/{y_norm}` 标记解析、多显示器坐标换算与路径穿越防护。
#[test]
fn drop_target_marker_and_multimonitor_screen_point_mapping_are_accurate() {
    assert_eq!(
        parse_drop_target_remote_path("/@drop/1/32768/16384"),
        Some((1, 32768, 16384))
    );
    assert_eq!(
        parse_drop_target_remote_path("/@drop/0/0/65535/report.pdf"),
        Some((0, 0, 65535))
    );
    assert_eq!(parse_drop_target_remote_path("/incoming/demo.txt"), None);
    assert_eq!(parse_drop_target_remote_path("/@drop/bad/0/0"), None);

    let displays = vec![
        DisplayInfo {
            id: 0,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            is_primary: true,
            ..DisplayInfo::default()
        },
        DisplayInfo {
            id: 1,
            x: -1920,
            y: 120,
            width: 1920,
            height: 1080,
            is_primary: false,
            ..DisplayInfo::default()
        },
    ];

    assert_eq!(
        normalized_drop_to_screen_point(&displays, 0, 0, 0),
        Some((0, 0))
    );
    assert_eq!(
        normalized_drop_to_screen_point(&displays, 0, 65535, 65535),
        Some((2559, 1439))
    );
    assert_eq!(
        normalized_drop_to_screen_point(&displays, 1, 0, 0),
        Some((-1920, 120))
    );
    assert_eq!(
        normalized_drop_to_screen_point(&displays, 1, 65535, 65535),
        Some((-1, 1199))
    );

    let fallback = Path::new("/tmp/nndesk-drop-fallback");
    let (dir, dest) =
        resolve_upload_target_path("/@drop/0/100/200", "demo.txt", fallback).expect("resolve drop");
    assert_eq!(dir, fallback);
    assert_eq!(dest, fallback.join("demo.txt"));

    // 拖入嵌套文件夹时，`/@rel/{sub}` 应保留完整相对子目录结构，并严厉拒绝 `..` / 保留设备名穿越。
    let (nested_dir, nested_dest) =
        resolve_upload_target_path("/@drop/0/100/200/@rel/project/src", "main.rs", fallback)
            .expect("resolve nested drop dir");
    assert_eq!(nested_dir, fallback.join("project").join("src"));
    assert_eq!(
        nested_dest,
        fallback.join("project").join("src").join("main.rs")
    );
    assert!(
        resolve_upload_target_path("/@drop/0/100/200/@rel/../escape", "demo.txt", fallback)
            .is_err(),
        "/@rel/ 相对子目录中的 `..` 路径穿越必须被拦截"
    );
    assert!(
        resolve_upload_target_path("/incoming/@rel/CON/sub", "demo.txt", fallback).is_err(),
        "/@rel/ 相对子目录中的 Windows 保留设备名必须被拦截"
    );
    assert!(
        resolve_upload_target_path("../escape", "demo.txt", fallback).is_err(),
        "包含相对回溯组件的路径必须被拦截"
    );
}
