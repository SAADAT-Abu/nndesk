//! 桌面端首选虚拟显示器与虚拟麦克风驱动偏好原子持久化、归一化与旧版 JSON 向后兼容外置集成测试。
//!
//! @author kongweiguang

use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager, ui_bridge::build_service_config_patch_for_ui_preferences,
};
use nndesk_infrastructure::{HostAssistAuthModeDto, PatchValue};
use nndesk_ui::{AssistAuthMode, UiExtraPreferences};

/// 验证首选驱动偏好可跨重载持久化、自动将 `"auto"` 与空白归一化为 `None`，且兼容缺失新字段的旧版 `ui_preferences.json`。
#[test]
fn desktop_prefs_persists_normalizes_and_migrates_driver_preferences() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. 模拟旧版 ui_preferences.json（无 preferred_virtual_* 字段）平滑反序列化为 None（自动选择）
    let legacy_json = r#"{
        "prevent_sleep": false,
        "clipboard_assist_auto_detect": true,
        "allow_same_account_control": true,
        "assist_auth_mode": "pin_only",
        "allow_assist_file_transfer": true,
        "mac_win": "command",
        "mac_alt": "option",
        "mac_ctrl": "control",
        "server_url": ""
    }"#;
    std::fs::write(dir.path().join("ui_preferences.json"), legacy_json).expect("write legacy");
    let migrated = DesktopPrefsManager::load_with_isolation(dir.path(), true).ui_preferences();
    assert_eq!(migrated.preferred_virtual_display_driver, None);
    assert_eq!(migrated.preferred_virtual_audio_driver, None);
    assert!(
        migrated.hardware_codec_enabled,
        "旧版 ui_preferences.json 缺失 hardware_codec_enabled 时应平滑默认开启"
    );
    assert!(
        !migrated.keep_virtual_displays_on_disconnect,
        "旧版 ui_preferences.json 缺失 keep_virtual_displays_on_disconnect 时应平滑默认关闭"
    );

    // 2. 保存显式首选虚拟屏与虚拟声卡偏好并重载校验
    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    let prefs = UiExtraPreferences {
        preferred_virtual_display_driver: Some("parsec_vdd".to_owned()),
        preferred_virtual_audio_driver: Some("{td-c}".to_owned()),
        ..Default::default()
    };
    mgr.save_ui_preferences(prefs).expect("save prefs ok");

    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true).ui_preferences();
    assert_eq!(
        reloaded.preferred_virtual_display_driver.as_deref(),
        Some("parsec_vdd")
    );
    assert_eq!(
        reloaded.preferred_virtual_audio_driver.as_deref(),
        Some("{td-c}")
    );

    // 3. 保存 "auto" 与空白字符串自动归一化为 None（自动选择）
    let auto_prefs = UiExtraPreferences {
        preferred_virtual_display_driver: Some("auto".to_owned()),
        preferred_virtual_audio_driver: Some("   ".to_owned()),
        ..reloaded
    };
    mgr.save_ui_preferences(auto_prefs)
        .expect("save auto prefs ok");
    let reloaded_auto = DesktopPrefsManager::load_with_isolation(dir.path(), true).ui_preferences();
    assert_eq!(reloaded_auto.preferred_virtual_display_driver, None);
    assert_eq!(reloaded_auto.preferred_virtual_audio_driver, None);

    // 4. 保存 hardware_codec_enabled = false 与 keep_virtual_displays_on_disconnect = true 并重载验证不回退
    let sw_only_prefs = UiExtraPreferences {
        hardware_codec_enabled: false,
        keep_virtual_displays_on_disconnect: true,
        ..reloaded_auto
    };
    mgr.save_ui_preferences(sw_only_prefs)
        .expect("save hardware_codec_enabled = false");
    let reloaded_sw = DesktopPrefsManager::load_with_isolation(dir.path(), true).ui_preferences();
    assert!(!reloaded_sw.hardware_codec_enabled);
    assert!(reloaded_sw.keep_virtual_displays_on_disconnect);
}

/// 验证在途硬件编解码开关已落盘时，普通偏好保存即使基于旧 UI 快照也不会回退该开关。
#[test]
fn unrelated_preference_save_preserves_in_flight_hardware_codec_toggle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    let stale_ui_snapshot = mgr.ui_preferences();
    assert!(stale_ui_snapshot.hardware_codec_enabled);

    // 模拟后台硬件开关先落盘为关闭，此时 UI 仍持有旧快照（hardware_codec_enabled = true）。
    let toggled = mgr
        .set_hardware_codec_enabled(false)
        .expect("persist hardware toggle");
    assert!(!toggled.hardware_codec_enabled);

    // 用户随后切换无关偏好（防止电脑休眠），普通保存必须保留权威硬件开关值。
    let mut unrelated = stale_ui_snapshot;
    unrelated.prevent_sleep = true;
    let applied = mgr
        .update_ui_preferences_preserving_hardware_codec(unrelated)
        .expect("save unrelated pref");
    assert!(applied.prevent_sleep);
    assert!(
        !applied.hardware_codec_enabled,
        "普通偏好保存必须保留在途硬件开关的最新持久化值"
    );
    let current = mgr.ui_preferences();
    assert!(current.prevent_sleep);
    assert!(!current.hardware_codec_enabled);

    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true).ui_preferences();
    assert!(reloaded.prevent_sleep);
    assert!(
        !reloaded.hardware_codec_enabled,
        "重载磁盘后硬件开关不得被旧 UI 快照回退"
    );
}

#[test]
fn single_ui_preference_save_builds_one_complete_service_patch() {
    let previous = UiExtraPreferences::default();
    let applied = UiExtraPreferences {
        assist_auth_mode: AssistAuthMode::Both,
        allow_assist_file_transfer: false,
        allow_same_account_control: false,
        preferred_virtual_display_driver: Some("mtt_vdd".to_owned()),
        preferred_virtual_audio_driver: Some("virtual-mic".to_owned()),
        keep_virtual_displays_on_disconnect: true,
        ..previous.clone()
    };
    let patch = build_service_config_patch_for_ui_preferences(&previous, &applied);
    assert_eq!(patch.assist_auth_mode, Some(HostAssistAuthModeDto::Both));
    assert_eq!(patch.allow_file_transfer, Some(false));
    assert_eq!(patch.allow_same_account, Some(false));
    assert_eq!(
        patch.preferred_virtual_display,
        PatchValue::Set("mtt_vdd".to_owned())
    );
    assert_eq!(
        patch.preferred_virtual_audio,
        PatchValue::Set("virtual-mic".to_owned())
    );
    assert_eq!(patch.keep_virtual_displays_on_disconnect, Some(true));

    let unchanged = build_service_config_patch_for_ui_preferences(&applied, &applied);
    assert_eq!(unchanged.keep_virtual_displays_on_disconnect, None);
}
