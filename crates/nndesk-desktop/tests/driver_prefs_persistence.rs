//! 桌面端首选虚拟显示器与虚拟麦克风驱动偏好原子持久化、归一化与旧版 JSON 向后兼容外置集成测试。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::{
    AssistAuthMode as AppAssistAuthMode, ShutdownDeadline,
    ports::storage::{AppSettings, SecretVault, SettingsStore},
};
use nndesk_desktop::{
    desktop_prefs::DesktopPrefsManager,
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY},
    ui_bridge::build_service_config_patch_for_ui_preferences,
};
use nndesk_domain::AccessPolicy;
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, HostAssistAuthModeDto, LocalSealedKeyFileProvider,
    PatchValue, TomlSettingsStore,
};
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

/// DEFECT-01 回归：只含部分字段的旧版 `ui_preferences.json`（缺失 `prevent_sleep` /
/// `allow_same_account_control` 等字段，但显式包含 `"assist_auth_mode": "both"` 或
/// `"unattended_only"`）经 `DesktopPrefsManager::load_with_isolation` 加载后，
/// 必须完整保留 `assist_auth_mode` 且缺失字段回落到默认值，不得被静默丢弃并重置为 `PinOnly`。
#[test]
fn partial_legacy_ui_preferences_preserves_assist_auth_mode_and_defaults_missing_fields() {
    // 1. 仅包含 assist_auth_mode = "both" 的最小旧版 JSON
    let dir_both = tempfile::tempdir().expect("tempdir both");
    std::fs::write(
        dir_both.path().join("ui_preferences.json"),
        r#"{ "assist_auth_mode": "both" }"#,
    )
    .expect("write partial both prefs");

    let mgr_both = DesktopPrefsManager::load_with_isolation(dir_both.path(), true);
    assert!(
        mgr_both.has_explicit_ui_preferences(),
        "部分字段旧版 ui_preferences.json 也应识别为已有显式配置"
    );
    let prefs_both = mgr_both.ui_preferences();
    assert_eq!(prefs_both.assist_auth_mode, AssistAuthMode::Both);
    assert_eq!(
        prefs_both,
        UiExtraPreferences {
            assist_auth_mode: AssistAuthMode::Both,
            ..UiExtraPreferences::default()
        }
    );

    // 2. 缺失 prevent_sleep / allow_same_account_control 等字段但包含 "unattended_only" 的旧版 JSON
    let dir_unattended = tempfile::tempdir().expect("tempdir unattended");
    std::fs::write(
        dir_unattended.path().join("ui_preferences.json"),
        r#"{
            "assist_auth_mode": "unattended_only",
            "server_url": "https://relay.example.com"
        }"#,
    )
    .expect("write partial unattended prefs");

    let mgr_unattended = DesktopPrefsManager::load_with_isolation(dir_unattended.path(), true);
    assert!(mgr_unattended.has_explicit_ui_preferences());
    let prefs_unattended = mgr_unattended.ui_preferences();
    assert_eq!(
        prefs_unattended.assist_auth_mode,
        AssistAuthMode::UnattendedOnly
    );
    assert!(!prefs_unattended.prevent_sleep);
    assert!(prefs_unattended.allow_same_account_control);
    assert!(prefs_unattended.clipboard_assist_auto_detect);
    assert!(prefs_unattended.allow_assist_file_transfer);
    assert!(prefs_unattended.hardware_codec_enabled);
    assert!(!prefs_unattended.keep_virtual_displays_on_disconnect);
    assert_eq!(
        prefs_unattended,
        UiExtraPreferences {
            assist_auth_mode: AssistAuthMode::UnattendedOnly,
            server_url: "https://relay.example.com".to_owned(),
            ..UiExtraPreferences::default()
        }
    );
}

/// 回归：缺少 `assist_auth_mode` 字段的旧版 `ui_preferences.json` 加载后
/// `has_explicit_assist_auth_mode()` 必须为 `false`，且冷启动推导在已配置无人值守密钥时保留 `Both`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_ui_preferences_without_assist_auth_mode_preserves_explicit_flag_false_and_derives_both()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_json = r#"{
        "prevent_sleep": true,
        "allow_same_account_control": false,
        "server_url": "https://relay.legacy.example"
    }"#;
    std::fs::write(dir.path().join("ui_preferences.json"), legacy_json).expect("write legacy");

    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert!(mgr.has_explicit_ui_preferences());
    assert!(
        !mgr.has_explicit_assist_auth_mode(),
        "缺失 assist_auth_mode 字段的旧版配置不得被误判为已显式选择鉴权模式"
    );
    assert_eq!(
        mgr.ui_preferences().assist_auth_mode,
        AssistAuthMode::PinOnly
    );

    // 仅调整硬件编解码开关等无关偏好后，仍应保持未显式选择鉴权模式。
    mgr.set_hardware_codec_enabled(false)
        .expect("toggle hardware codec");
    let reloaded = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    assert!(!reloaded.has_explicit_assist_auth_mode());

    // 准备带无人值守密码与 allow_unattended = true 的隔离运行根目录，验证冷启动推导为 Both。
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let settings_store = TomlSettingsStore::from_layout(&layout);
    let settings = AppSettings {
        access_policy: AccessPolicy {
            allow_unattended: true,
            ..AccessPolicy::default()
        },
        ..AppSettings::default()
    };
    settings_store
        .save_if_revision_matches(&settings, 0)
        .await
        .expect("seed settings with allow_unattended = true");

    let vault = EncryptedSecretVault::new(
        layout.vault_path(),
        Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        )),
    );
    vault
        .store_secret(
            UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
            b"legacy-unattended-secret",
        )
        .await
        .expect("seed unattended secret in vault");

    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    assert!(
        !rt.prefs.has_explicit_assist_auth_mode(),
        "启动推导不得伪造或写回显式 assist_auth_mode 标记"
    );
    assert_eq!(
        rt.prefs.ui_preferences().assist_auth_mode,
        AssistAuthMode::Both,
        "缺失显式 assist_auth_mode 且存在无人值守密码时，启动推导必须保留 Both"
    );
    assert_eq!(
        rt.host_orchestrator.assist_auth_mode(),
        AppAssistAuthMode::Both,
        "host_orchestrator 鉴权模式必须同步推导为 Both"
    );

    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}

/// 回归：通过 `update_ui_preferences_preserving_hardware_codec` 与 `update_ui_preferences_with`
/// 保存防休眠等无关偏好时，绝不能将未修改的推导 `assist_auth_mode` 误标记为显式用户选择。
#[test]
fn unrelated_ui_prefs_updates_preserve_non_explicit_assist_auth_mode_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_json = r#"{
        "prevent_sleep": false,
        "allow_same_account_control": true
    }"#;
    std::fs::write(dir.path().join("ui_preferences.json"), legacy_json).expect("write legacy");

    let mgr = DesktopPrefsManager::load_with_isolation(dir.path(), true);
    mgr.set_startup_derived_auth_mode(AssistAuthMode::Both);
    assert!(!mgr.has_explicit_assist_auth_mode());

    let mut unrelated = mgr.ui_preferences();
    unrelated.prevent_sleep = true;
    mgr.update_ui_preferences_preserving_hardware_codec(unrelated)
        .expect("preserving hw codec update");
    assert!(
        !mgr.has_explicit_assist_auth_mode(),
        "只改防休眠时不得伪造显式 assist_auth_mode 标记"
    );

    mgr.update_ui_preferences_with(|prefs| {
        prefs.allow_same_account_control = false;
    })
    .expect("with unrelated update");
    assert!(
        !mgr.has_explicit_assist_auth_mode(),
        "未改动 assist_auth_mode 的 update_ui_preferences_with 仍应保留非显式标记"
    );

    mgr.update_ui_preferences_with(|prefs| {
        prefs.assist_auth_mode = AssistAuthMode::PinOnly;
    })
    .expect("with explicit mode change");
    assert!(
        mgr.has_explicit_assist_auth_mode(),
        "真实修改 assist_auth_mode 后才应置位显式标记"
    );
}
