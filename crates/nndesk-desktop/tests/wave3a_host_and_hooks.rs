//! Wave-3A 桌面内嵌被控端与 Windows 系统钩子单元测试：
//! 1. 验证 `classify_system_hook_key` 精确拦截系统组合键并严格放行 NNDesk 本地保留快捷键；
//! 2. 验证 `host_fs_browser` 目录遍历防穿越校验、真实目录枚举排序与安全建目录；
//! 3. 验证 `HostPowerSessionGuard` 脏标记选择性恢复、会前静音恢复及 `SetRestoreHostAudio` 开关；
//! 4. 验证 `host_file_transfer_io::resolve_upload_target_path` 指定目录落盘与穿越拦截。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, SECURITY_RESOURCE_PRIVACY_SCREEN, SecurityCommandTicket,
    clear_security_resource_ownership,
    ports::system::{HostPlatformCapabilities, HostPowerControlPort, RemotePowerAction},
    register_security_command, security_resource_has_owner, security_resource_owned_by,
    security_resource_recovery_pending_for_owner,
};
use nndesk_desktop::{
    host_control::HostPowerSessionGuard,
    host_file_transfer_io::resolve_upload_target_path,
    host_fs_browser::{create_directory_blocking, list_directory_blocking, list_roots_blocking},
    win_cursor_lock::new_pointer_lock_handle,
    win_key_hook::{
        HookPhysicalModifiers, build_hook_modifiers, build_non_modifier_release_events,
        classify_system_hook_key, register_session_keyboard_hook, resolve_intercepted_hook_events,
    },
    win_window_ops::scale_mini_window_size_for_dpi,
};
use nndesk_domain::{PrivacyScreenMode, SessionId};
use nndesk_protocol::{
    FileBrowserFrame, KeyState, ModifierFlags, ReliableInputEvent, RemoteFsEntryKind,
};
use tempfile::TempDir;

/// 记录全部系统控制恢复调用次数的测试替身，用于精确验证 `HostPowerSessionGuard` 脏标记逻辑。
/// 同一测试二进制内隐私屏为进程级全局单例，串行化相关守卫回归。
static PRIVACY_GUARD_TEST_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct RecordingPowerPort {
    unlock_input_calls: AtomicUsize,
    privacy_mode_calls: Mutex<Vec<PrivacyScreenMode>>,
    mute_calls: Mutex<Vec<bool>>,
    restore_audio_calls: AtomicUsize,
    restore_display_calls: AtomicUsize,
}

impl HostPowerControlPort for RecordingPowerPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), AppError> {
        self.privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(mode);
        Ok(())
    }

    fn set_input_locked(&self, locked: bool) -> Result<(), AppError> {
        if !locked {
            self.unlock_input_calls.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<(), AppError> {
        self.mute_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(muted);
        Ok(())
    }

    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        self.restore_audio_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn restore_display_settings(&self) -> Result<(), AppError> {
        self.restore_display_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 同时验证保留动作分类与钩子放行，防止普通键默认放行掩盖动作表漏项。
#[test]
fn classify_system_hook_key_intercepts_os_combos_and_preserves_local_shortcuts() {
    // 1. 系统级热键必须被拦截并映射为正确 HID Usage ID。
    assert_eq!(
        classify_system_hook_key(0x5B, false, false, false),
        Some(0xE3)
    ); // LWin
    assert_eq!(
        classify_system_hook_key(0x5C, false, false, false),
        Some(0xE7)
    ); // RWin
    assert_eq!(
        classify_system_hook_key(0x09, false, true, false),
        Some(0x2B)
    ); // Alt+Tab
    assert_eq!(
        classify_system_hook_key(0x09, false, true, true),
        Some(0x2B)
    ); // Alt+Shift+Tab
    assert_eq!(
        classify_system_hook_key(0x1B, false, true, false),
        Some(0x29)
    ); // Alt+Esc
    assert_eq!(
        classify_system_hook_key(0x1B, true, false, false),
        Some(0x29)
    ); // Ctrl+Esc
    assert_eq!(
        classify_system_hook_key(0x1B, true, false, true),
        Some(0x29)
    ); // Ctrl+Shift+Esc
    assert_eq!(
        classify_system_hook_key(0x73, false, true, false),
        Some(0x3D)
    ); // Alt+F4
    assert_eq!(
        classify_system_hook_key(0x2C, false, false, false),
        Some(0x46)
    ); // PrintScreen

    // 2. NNDesk 本地保留控制快捷键（Ctrl+Alt+<Key>）必须返回 None 交由 GPUI 处理。
    let local_reserved = [
        0x46, // F
        0x7A, // F11
        0x0D, // Enter
        0x54, // T
        0x13, // Pause
        0x4D, // M
        0x47, // G
        0x48, // H
        0x25, // Left
        0x27, // Right
        0x55, // U
        0x23, // End
        0x2E, // Delete
        0x08, // Backspace
        0xDB, // [
        0xDD, // ]
    ];
    for vk in local_reserved {
        assert!(nndesk_desktop::win_key_hook::is_local_reserved_ctrl_alt_vk(
            vk
        ));
        assert_eq!(
            classify_system_hook_key(vk, true, true, false),
            None,
            "Ctrl+Alt+0x{vk:02X} 必须放行给 NNDesk 本地快捷键"
        );
    }

    // 3. 普通按键与非系统修饰组合必须放行。
    assert_eq!(classify_system_hook_key(0x09, false, false, false), None); // plain Tab
    assert_eq!(classify_system_hook_key(0x1B, false, false, false), None); // plain Esc
    assert_eq!(classify_system_hook_key(0x73, false, false, false), None); // plain F4
    assert_eq!(classify_system_hook_key(0x43, true, false, false), None); // Ctrl+C
    assert_eq!(classify_system_hook_key(0x41, false, true, false), None); // Alt+A
}

/// 验证钩子句柄与指针锁句柄的注册、状态更新与 Drop 生命周期安全无 panic。
#[test]
fn hook_and_pointer_lock_handles_lifecycle_is_safe() {
    let hook = register_session_keyboard_hook(SessionId::new(), Arc::new(|_| {}));
    hook.update_state(true, true);
    hook.update_state(false, true);
    drop(hook);

    let lock = new_pointer_lock_handle();
    lock.set_active(false);
    drop(lock);
}

/// 验证远端文件浏览器拒绝路径穿越并正确执行目录创建与“目录优先+字典序”列表。
#[test]
fn host_fs_browser_rejects_traversal_and_lists_sorted_entries() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path();

    // 1. 拒绝含 `..` 路径穿越的目录列表与建目录请求。
    let traversal_list = list_directory_blocking(&format!("{}\\..\\secret", root.display()));
    match traversal_list {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(entries.is_empty());
            assert!(error.is_some(), "包含 .. 的目录枚举必须返回明确错误");
        }
        other => panic!("期望 DirListing 错误帧，收到 {other:?}"),
    }

    for bad_name in ["..", "../escape", "sub/dir", "CON", "evil:ads", "trail."] {
        match create_directory_blocking(&root.to_string_lossy(), bad_name) {
            FileBrowserFrame::OpResult { ok, error, .. } => {
                assert!(!ok && error.is_some(), "非法目录名 {bad_name} 必须被拒绝");
            }
            other => panic!("期望 OpResult 拒绝帧，收到 {other:?}"),
        }
    }

    // 2. 正常新建目录与文件后验证排序规则（目录优先于普通文件，同类按名称不区分大小写排序）。
    match create_directory_blocking(&root.to_string_lossy(), "zeta_dir") {
        FileBrowserFrame::OpResult { ok, error, .. } => {
            assert!(ok && error.is_none(), "正常目录名创建应成功");
        }
        other => panic!("期望 OpResult 成功帧，收到 {other:?}"),
    }
    std::fs::create_dir(root.join("AlphaDir")).expect("mkdir alpha");
    std::fs::write(root.join("b.txt"), b"hello").expect("write b");
    std::fs::write(root.join("a.txt"), b"hi").expect("write a");

    match list_directory_blocking(&root.to_string_lossy()) {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(error.is_none());
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, vec!["AlphaDir", "zeta_dir", "a.txt", "b.txt"]);
            assert_eq!(entries[0].kind, RemoteFsEntryKind::Directory);
            assert_eq!(entries[1].kind, RemoteFsEntryKind::Directory);
            assert_eq!(entries[2].kind, RemoteFsEntryKind::File);
            assert_eq!(entries[2].size_bytes, 2);
            assert_eq!(entries[3].size_bytes, 5);
        }
        other => panic!("期望 DirListing 成功帧，收到 {other:?}"),
    }

    // 3. 根目录枚举应至少返回本机盘符或系统根目录。
    match list_roots_blocking() {
        FileBrowserFrame::DirListing { entries, error, .. } => {
            assert!(error.is_none());
            assert!(!entries.is_empty(), "list_roots_blocking 应返回可用根目录");
        }
        other => panic!("期望 DirListing 根列表，收到 {other:?}"),
    }
}

/// 验证 `HostPowerSessionGuard` 严格按脏标记选择性恢复、尊重会前静音恢复及 `SetRestoreHostAudio` 开关。
#[test]
fn host_power_session_guard_restores_only_dirty_flags_and_respects_audio_policy() {
    let _serial = PRIVACY_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // 1. 干净会话断开时严禁调用任何 OS 恢复接口。
    let port_clean = Arc::new(RecordingPowerPort::default());
    let guard_clean =
        HostPowerSessionGuard::new(Arc::clone(&port_clean) as Arc<dyn HostPowerControlPort>);
    assert!(!guard_clean.has_pending_restore());
    guard_clean.restore_safe_defaults();
    assert_eq!(port_clean.unlock_input_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port_clean.restore_audio_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port_clean.restore_display_calls.load(Ordering::SeqCst), 0);
    assert!(
        port_clean
            .privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );

    // 2. 触碰过隐私屏、输入锁、宿主机静音与分辨率时，仅恢复脏项且使用 `restore_host_audio_state()`；重复调用幂等。
    let port_dirty = Arc::new(RecordingPowerPort::default());
    let guard_dirty =
        HostPowerSessionGuard::new(Arc::clone(&port_dirty) as Arc<dyn HostPowerControlPort>);
    guard_dirty.mark_privacy_screen(true);
    guard_dirty.mark_input_locked(true);
    guard_dirty.mark_host_muted(true);
    guard_dirty.mark_display_mode_modified(true);
    assert!(guard_dirty.has_pending_restore());

    guard_dirty.restore_safe_defaults();
    guard_dirty.restore_safe_defaults(); // 幂等重入校验
    assert!(!guard_dirty.has_pending_restore());
    assert_eq!(port_dirty.unlock_input_calls.load(Ordering::SeqCst), 1);
    assert_eq!(port_dirty.restore_audio_calls.load(Ordering::SeqCst), 1);
    assert_eq!(port_dirty.restore_display_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *port_dirty
            .privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner()),
        vec![PrivacyScreenMode::Off]
    );
    assert!(
        port_dirty
            .mute_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "恢复宿主机音频必须调用 restore_host_audio_state，而非硬编码 set_host_audio_muted(false)"
    );

    // 3. 当用户关闭 `restore_host_audio_on_disconnect` 时，断开会话不得恢复宿主音频静音状态。
    let port_keep_mute = Arc::new(RecordingPowerPort::default());
    let guard_keep =
        HostPowerSessionGuard::new(Arc::clone(&port_keep_mute) as Arc<dyn HostPowerControlPort>);
    guard_keep.mark_host_muted(true);
    guard_keep.set_restore_host_audio_on_disconnect(false);
    assert!(!guard_keep.has_pending_restore());
    guard_keep.restore_safe_defaults();
    assert_eq!(port_keep_mute.restore_audio_calls.load(Ordering::SeqCst), 0);

    // 4. `RestoreDisplays` 路径显式调用 `restore_display_settings_now()` 时必须立即还原物理分辨率/DPI 并清空脏位。
    let port_restore_now = Arc::new(RecordingPowerPort::default());
    let guard_restore_now =
        HostPowerSessionGuard::new(Arc::clone(&port_restore_now) as Arc<dyn HostPowerControlPort>);
    guard_restore_now.mark_display_mode_modified(true);
    assert!(guard_restore_now.has_pending_restore());
    guard_restore_now
        .restore_display_settings_now()
        .expect("restore_display_settings_now should succeed");
    assert_eq!(
        port_restore_now
            .restore_display_calls
            .load(Ordering::SeqCst),
        1
    );
    assert!(
        !guard_restore_now.has_pending_restore(),
        "立即恢复显示设置后应清除 display_mode_modified 脏标记"
    );
    guard_restore_now.restore_safe_defaults();
    assert_eq!(
        port_restore_now
            .restore_display_calls
            .load(Ordering::SeqCst),
        1,
        "后续断开清理不得重复还原已恢复的显示设置"
    );
}

/// 验证钩子停用或销毁前生成的补偿释放事件仅包含非修饰键（Tab/Esc/F4/PrintScreen）并过滤 Win 等修饰键。
#[test]
fn win_key_hook_builds_release_events_for_held_non_modifier_keys_only() {
    let held = [
        (0x5B, 0xE3), // LWin (modifier -> filtered)
        (0x5C, 0xE7), // RWin (modifier -> filtered)
        (0x09, 0x2B), // Tab
        (0x1B, 0x29), // Esc
        (0x73, 0x3D), // F4
        (0x2C, 0x46), // PrintScreen
    ];
    let events = build_non_modifier_release_events(&held);
    let expected: Vec<ReliableInputEvent> = [0x2B, 0x29, 0x3D, 0x46]
        .into_iter()
        .map(|hid| ReliableInputEvent::Key {
            scancode: 0,
            hid_usage: Some(hid),
            state: KeyState::Released,
            modifiers: ModifierFlags::default(),
        })
        .collect();
    assert_eq!(events, expected);
}

/// 验证上传目标路径解析尊重显式目标目录并拦截含 `..` 的路径穿越。
#[test]
fn resolve_upload_target_path_respects_explicit_dir_and_blocks_traversal() {
    let temp = TempDir::new().expect("temp dir");
    let default_dir = temp.path().join("default");
    let custom_dir = temp.path().join("custom_target");
    std::fs::create_dir_all(&default_dir).expect("mkdir default");
    std::fs::create_dir_all(&custom_dir).expect("mkdir custom");

    let (dir, file) =
        resolve_upload_target_path(&custom_dir.to_string_lossy(), "report.pdf", &default_dir)
            .expect("explicit target dir");
    assert_eq!(dir, custom_dir);
    assert_eq!(file, custom_dir.join("report.pdf"));

    let (fallback_dir, fallback_file) =
        resolve_upload_target_path("/incoming/report.pdf", "report.pdf", &default_dir)
            .expect("legacy incoming fallback");
    assert_eq!(fallback_dir, default_dir);
    assert_eq!(fallback_file, default_dir.join("report.pdf"));

    assert!(
        resolve_upload_target_path("../escape/report.pdf", "report.pdf", &default_dir).is_err(),
        "含 .. 的上传路径必须被拒绝"
    );
}

/// A→B 隐私屏接管回归：旧会话断线守卫不得用 Off 覆盖已由新会话持有的全局单例隐私屏。
#[test]
fn stale_owner_disconnect_guard_does_not_release_new_owner_privacy_screen() {
    let _serial = PRIVACY_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let owner_a = "wave3a-guard-takeover-a";
    let owner_b = "wave3a-guard-takeover-b";
    let credential_b = register_security_command(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let ticket_b = SecurityCommandTicket::effect(&credential_b);
    ticket_b.check().expect("新 owner 凭证票据应有效");
    ticket_b.record_outcome(true);
    credential_b.mark_finished();
    assert!(security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));

    let port = Arc::new(RecordingPowerPort::default());
    let guard_a = HostPowerSessionGuard::new(Arc::clone(&port) as Arc<dyn HostPowerControlPort>)
        .with_input_lock_owner(owner_a);
    guard_a.mark_privacy_screen(true);
    guard_a.restore_for_disconnect(true);
    assert!(
        port.privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "旧 owner 断线不得向已被新会话接管的隐私屏发送 Off"
    );
    assert!(security_resource_owned_by(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    clear_security_resource_ownership(owner_b, SECURITY_RESOURCE_PRIVACY_SCREEN);
}

/// A 已开启 → B 仅注册未提交 → A 断线释放 → B 撤销：幕布必须已释放且无残留归属/恢复责任。
#[test]
fn uncommitted_new_owner_does_not_block_stale_owner_disconnect_privacy_release() {
    let _serial = PRIVACY_GUARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let owner_a = "wave3a-guard-uncommitted-a";
    let owner_b = "wave3a-guard-uncommitted-b";
    let credential_a = register_security_command(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let ticket_a = SecurityCommandTicket::effect(&credential_a);
    ticket_a.record_outcome(true);
    credential_a.mark_finished();

    let credential_b = register_security_command(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN,
        Duration::from_secs(5),
    );
    let port = Arc::new(RecordingPowerPort::default());
    let guard_a = HostPowerSessionGuard::new(Arc::clone(&port) as Arc<dyn HostPowerControlPort>)
        .with_input_lock_owner(owner_a);
    guard_a.mark_privacy_screen(true);
    guard_a.restore_for_disconnect(true);
    assert_eq!(
        *port
            .privacy_mode_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner()),
        vec![PrivacyScreenMode::Off],
        "未提交的新 owner 不得阻断旧 owner 断线发送 Off 释放幕布"
    );
    let _ = credential_b.cancel("B 仅注册未提交后撤销");
    credential_b.mark_finished();
    assert!(!security_resource_has_owner(
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    assert!(!security_resource_recovery_pending_for_owner(
        owner_a,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
    assert!(!security_resource_recovery_pending_for_owner(
        owner_b,
        SECURITY_RESOURCE_PRIVACY_SCREEN
    ));
}

#[path = "suites/wave3a_key_hook_cases.rs"]
mod wave3a_key_hook_cases;
