//! 顶栏按需「更新」快捷图标与右下角轻量非阻塞更新浮层（`UpdatePanelUiState`）外置回归测试：
//! 锁死自动弹出、“稍后”收起保留顶栏图标、点击顶栏图标再次唤出、后台下载进度不误弹、
//! 下载就绪自动复弹、「设置 → 关于」防双卡片重叠及更高版本解除旧抑制等完整交互闭环。
//!
//! @author kongweiguang

use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::EndpointIdentity;
use nndesk_ui::{
    InMemoryUiBridge, UiAppBridge, UpdatePanelUiState, UpdatePhase, UpdateStatusSnapshot,
};

/// 构造指定版本的 `UpdatePhase::Available` 已配置快照。
fn available_snapshot(version: &str) -> UpdateStatusSnapshot {
    let mut snap = UpdateStatusSnapshot::configured_idle("0.1.8");
    snap.phase = UpdatePhase::Available {
        version: version.to_owned(),
        release_tag: format!("v{version}"),
        notes: "- 新增顶栏按需更新图标\n- 支持常驻后台定时静默检查".to_owned(),
        published_at: "2026-12-08".to_owned(),
        size_bytes: 25 * 1024 * 1024,
    };
    snap
}

#[test]
fn update_panel_auto_opens_on_available_keeps_titlebar_icon_on_dismiss_and_reopens_from_titlebar() {
    let idle = UpdateStatusSnapshot::configured_idle("0.1.8");
    let mut panel = UpdatePanelUiState::from_initial_snapshot(&idle, false);
    assert!(!idle.has_titlebar_indicator());
    assert!(!panel.is_open());

    // 后台静默检测到 0.1.9：顶栏图标亮起，右下角浮层自动展开。
    let avail_019 = available_snapshot("0.1.9");
    panel.sync_with_snapshot(&avail_019, false);
    assert!(avail_019.has_titlebar_indicator());
    assert!(panel.is_open());

    // 用户点击“稍后”收起浮层：浮层隐藏，但顶栏更新图标依然常亮，且周期快照刷新绝不重复弹窗。
    panel.dismiss(&avail_019);
    assert!(!panel.is_open());
    assert!(avail_019.has_titlebar_indicator());
    panel.sync_with_snapshot(&avail_019, false);
    assert!(
        !panel.is_open(),
        "同一版本点过“稍后”后，后续常规快照刷新不得再次弹开浮层"
    );

    // 用户主动点击顶栏“更新”图标：立即重新唤出浮层；再次点击可切换收起。
    panel.toggle_from_titlebar(&avail_019);
    assert!(panel.is_open());
    panel.toggle_from_titlebar(&avail_019);
    assert!(!panel.is_open());

    // 后续发布了更高的 0.1.10：自动解除 0.1.9 的旧抑制令牌并重新弹出提醒。
    let avail_0110 = available_snapshot("0.1.10");
    panel.sync_with_snapshot(&avail_0110, false);
    assert!(panel.is_open());
}

#[test]
fn background_downloading_stays_quiet_across_progress_ticks_then_reopens_when_ready_to_install() {
    let avail = available_snapshot("0.1.9");
    let mut panel = UpdatePanelUiState::from_initial_snapshot(&avail, false);
    assert!(panel.is_open());

    // 用户在浮层点击“下载更新”进入 Downloading：已打开的浮层原地保持展开展示进度条。
    let mut downloading = UpdateStatusSnapshot::configured_idle("0.1.8");
    downloading.phase = UpdatePhase::Downloading {
        version: "0.1.9".to_owned(),
        received_bytes: 5 * 1024 * 1024,
        total_bytes: 25 * 1024 * 1024,
    };
    panel.sync_with_snapshot(&downloading, false);
    assert!(panel.is_open());

    // 用户点击“后台下载”收起浮层：后续字节进度推进到 80% 时浮层必须保持静默收起，顶栏提示正常推进。
    panel.dismiss(&downloading);
    assert!(!panel.is_open());

    downloading.phase = UpdatePhase::Downloading {
        version: "0.1.9".to_owned(),
        received_bytes: 20 * 1024 * 1024,
        total_bytes: 25 * 1024 * 1024,
    };
    panel.sync_with_snapshot(&downloading, false);
    assert!(
        !panel.is_open(),
        "后台下载字节进度刷新不得重新弹开已收起浮层"
    );
    assert_eq!(
        downloading.titlebar_tooltip().as_deref(),
        Some("Downloading update v0.1.9 (80%)")
    );

    // 下载与 SHA-256 校验完成切入 ReadyToInstall：自动重新浮出提醒用户“重启并安装”。
    let mut ready = UpdateStatusSnapshot::configured_idle("0.1.8");
    ready.phase = UpdatePhase::ReadyToInstall {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: "已验签就绪".to_owned(),
    };
    panel.sync_with_snapshot(&ready, false);
    assert!(panel.is_open(), "下载完成进入待安装态时应自动浮出提醒");
}

/// 验证停留在「设置 → 关于」完整页时记录阶段抑制，切回其他页不重复弹窗但仍可手动点开顶栏图标。
#[test]
fn viewing_settings_about_tab_suppresses_duplicate_floating_panel_auto_open() {
    let avail = available_snapshot("0.1.9");
    let mut panel = UpdatePanelUiState::default();

    // 当前正停留在「设置 → 关于」完整更新卡片页时，不自动叠弹右下角小浮层且登记已阅抑制令牌。
    panel.sync_with_snapshot(&avail, true);
    assert!(!panel.is_open());
    assert!(avail.has_titlebar_indicator());
    assert_eq!(panel.dismissed_token(), Some("available:v0.1.9"));

    // 离开「设置 → 关于」回到设备页后，相同版本不再突兀弹出打扰用户。
    panel.sync_with_snapshot(&avail, false);
    assert!(!panel.is_open());

    // 点击顶栏更新图标随时可手动展开。
    panel.toggle_from_titlebar(&avail);
    assert!(panel.is_open());
}

/// 验证错误态浮层点击「重试检查」期间维持展开不蒸发，检查结果已是最新时收起并抛出一次性成功提示，
/// 以及同错不重弹、新错复弹闭环。
#[test]
fn update_panel_manual_retry_stays_open_during_checking_and_notifies_on_up_to_date() {
    let mut err_snap = UpdateStatusSnapshot::configured_idle("0.1.8");
    err_snap.phase = UpdatePhase::Error {
        message: "用户取消了 UAC 管理员提权确认（退出码 1223）".to_owned(),
    };
    let mut panel = UpdatePanelUiState::from_initial_snapshot(&err_snap, false);
    assert!(panel.is_open(), "启动错误态必须自动浮出展示原因");

    // 1. 点击「重试检查」切入 Checking：浮层保持展开不瞬间蒸发。
    panel.begin_manual_check_from_panel();
    let mut checking = UpdateStatusSnapshot::configured_idle("0.1.8");
    checking.phase = UpdatePhase::Checking;
    panel.sync_with_snapshot(&checking, false);
    assert!(panel.is_open());
    assert!(panel.is_manual_check_in_progress());

    // 2. 检查结果为已是最新：自动收起浮层并抛出一次性成功提示标记。
    let mut up_to_date = UpdateStatusSnapshot::configured_idle("0.1.8");
    up_to_date.phase = UpdatePhase::UpToDate {
        checked_at: "12:00:00".to_owned(),
    };
    panel.sync_with_snapshot(&up_to_date, false);
    assert!(!panel.is_open());
    assert!(!panel.is_manual_check_in_progress());
    assert!(panel.take_up_to_date_notice());
    assert!(
        !panel.take_up_to_date_notice(),
        "成功提示标记必须一次性消费"
    );

    // 3. 收起旧错误后同错不重复弹窗，但出现新错误文案时自动复弹。
    panel.sync_with_snapshot(&err_snap, false);
    assert!(panel.is_open());
    panel.dismiss(&err_snap);
    assert!(!panel.is_open());
    panel.sync_with_snapshot(&err_snap, false);
    assert!(!panel.is_open(), "同一错误文案在用户关闭后不得反复弹窗");

    let mut new_err = UpdateStatusSnapshot::configured_idle("0.1.8");
    new_err.phase = UpdatePhase::Error {
        message: "下载更新校验失败".to_owned(),
    };
    panel.sync_with_snapshot(&new_err, false);
    assert!(panel.is_open(), "新错误文案必须自动浮出提醒");
}

/// 验证内存桥接驱动下载、取消、重启安装与只读包管理器手动发布页回退闭环。
#[test]
fn in_memory_bridge_drives_download_cancel_install_and_manual_release_fallback() {
    let local = EndpointIdentity::parse("nnd1localupd01").expect("valid local");
    let bridge = InMemoryUiBridge::new(local, Vec::new(), Vec::new(), AppSettings::default());

    bridge.set_update_status(available_snapshot("0.1.9"));
    bridge.download_update().expect("start download");
    assert!(matches!(
        bridge.update_status().phase,
        UpdatePhase::Downloading { ref version, .. } if version == "0.1.9"
    ));

    bridge.cancel_update_download().expect("cancel download");
    assert!(matches!(
        bridge.update_status().phase,
        UpdatePhase::Available { ref version, .. } if version == "0.1.9"
    ));

    let mut ready = UpdateStatusSnapshot::configured_idle("0.1.8");
    ready.phase = UpdatePhase::ReadyToInstall {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: String::new(),
    };
    bridge.set_update_status(ready);
    bridge
        .install_update_and_restart()
        .expect("install and restart");
    assert_eq!(bridge.install_restart_count(), 1);
    assert!(matches!(
        bridge.update_status().phase,
        UpdatePhase::Installing { ref version } if version == "0.1.9"
    ));

    // 只读/包管理器手动升级形态：禁止应用内覆盖下载，支持打开官方发布页。
    let mut manual =
        UpdateStatusSnapshot::configured_manual_only("0.1.8", "Linux deb 包请前往发布页下载更新");
    manual.phase = UpdatePhase::Available {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: String::new(),
        published_at: String::new(),
        size_bytes: 1024,
    };
    bridge.set_update_status(manual);
    assert!(bridge.download_update().is_err());
    bridge.open_releases_page().expect("open releases");
    assert_eq!(bridge.opened_releases_count(), 1);
}

/// 回归测试：`configured == false` 时 `has_actionable_update()` 与 `has_titlebar_indicator()` 必须同时返回 `false`。
#[test]
fn unconfigured_update_snapshot_gates_actionable_update_and_titlebar_indicator() {
    let mut unconfigured = UpdateStatusSnapshot::unavailable("0.1.8", "未配置更新公钥");
    unconfigured.phase = UpdatePhase::Available {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: "测试".to_owned(),
        published_at: "2026-12-09".to_owned(),
        size_bytes: 1024,
    };
    assert!(!unconfigured.has_actionable_update());
    assert!(!unconfigured.has_titlebar_indicator());

    unconfigured.phase = UpdatePhase::ReadyToInstall {
        version: "0.1.9".to_owned(),
        release_tag: "v0.1.9".to_owned(),
        notes: String::new(),
    };
    assert!(!unconfigured.has_actionable_update());
    assert!(!unconfigured.has_titlebar_indicator());

    let configured_avail = available_snapshot("0.1.9");
    assert!(configured_avail.has_actionable_update());
    assert!(configured_avail.has_titlebar_indicator());
}
