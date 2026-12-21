//! 验证默认下载目录不会扩大配置文件访问范围。
//! @author kongweiguang

use nndesk_application::AuthMethod;
use nndesk_host::host_file_security::build_headless_file_access_guard;
use nndesk_infrastructure::{FileAccessOperation, canonical_compare_key};

/// 在独立进程覆盖服务数据根，避免修改并行测试的共享环境。
#[cfg(windows)]
#[test]
fn service_data_parent_preserves_security_boundary() {
    if let Some(base) = std::env::var_os("NNDESK_GUARD_TEST_BASE") {
        let base = std::path::PathBuf::from(base);
        let parent = base.join("nnDesk");
        let root = parent.join("host");
        let downloads = root.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        for name in ["logs", "terminal_helpers"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let guard = build_headless_file_access_guard(
            Some(&root),
            &downloads,
            false,
            AuthMethod::TrustedPeerKey,
            true,
        );
        let safe = downloads.join("safe.txt");
        std::fs::write(&safe, b"safe").unwrap();
        assert!(
            guard
                .authorize(&safe, FileAccessOperation::ReadDownload)
                .is_ok()
        );
        assert!(
            guard
                .authorize(&downloads.join("new.txt"), FileAccessOperation::WriteUpload)
                .is_ok()
        );
        assert!(
            guard
                .authorize(&downloads, FileAccessOperation::ListDir)
                .is_ok()
        );
        for path in [
            parent.join("other-secret"),
            root.join("devices.sqlite.v2.bak"),
            root.join(".tmp-snapshot"),
            root.join("logs"),
            root.join("terminal_helpers"),
        ] {
            assert!(
                guard
                    .authorize(&path, FileAccessOperation::WriteUpload)
                    .is_err(),
                "{}",
                path.display()
            );
        }
        for name in ["logs", "terminal_helpers"] {
            let sensitive = root.join(name);
            let restricted = build_headless_file_access_guard(
                Some(&root),
                &sensitive,
                false,
                AuthMethod::TrustedPeerKey,
                true,
            );
            assert!(
                restricted
                    .authorize(&sensitive, FileAccessOperation::ListDir)
                    .is_err()
            );
        }
        let windows = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert!(
            guard
                .authorize(&windows, FileAccessOperation::ListDir)
                .is_err()
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "service_data_parent_preserves_security_boundary",
            "--nocapture",
        ])
        .env("ProgramData", temp.path())
        .env("NNDESK_GUARD_TEST_BASE", temp.path())
        .status()
        .unwrap();
    assert!(result.success());
}

/// 未知未来配置与迁移快照均不可读取或作为剪贴板分享。
#[test]
fn nested_downloads_do_not_expose_config_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("config");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let guard = build_headless_file_access_guard(
        Some(&root),
        &downloads,
        false,
        AuthMethod::TrustedPeerKey,
        true,
    );
    for name in [
        "devices.sqlite.v2.bak",
        "devices.sqlite.v2.bak-wal",
        "future-secret",
        ".tmp-snapshot",
    ] {
        let path = root.join(name);
        std::fs::write(&path, b"secret").unwrap();
        assert!(
            guard
                .authorize(&path, FileAccessOperation::ReadDownload)
                .is_err(),
            "{name}"
        );
        assert!(
            guard
                .authorize(&path, FileAccessOperation::WriteUpload)
                .is_err(),
            "{name}"
        );
        assert!(
            guard.replace_clipboard_offered_files(&[path]).is_empty(),
            "{name}"
        );
    }
    let safe = downloads.join("safe.txt");
    std::fs::write(&safe, b"safe").unwrap();
    assert!(
        guard
            .authorize(&safe, FileAccessOperation::ReadDownload)
            .is_ok()
    );
    assert!(
        guard
            .authorize(&downloads.join("new.txt"), FileAccessOperation::WriteUpload)
            .is_ok()
    );
    assert!(guard.authorize(&root, FileAccessOperation::ListDir).is_ok());
    let same = build_headless_file_access_guard(
        Some(&root),
        &root,
        false,
        AuthMethod::TrustedPeerKey,
        true,
    );
    assert!(
        same.authorize(
            &root.join("future-secret"),
            FileAccessOperation::ReadDownload
        )
        .is_err()
    );
}

/// 服务态工厂不得把 config_root/downloads 单独固化为允许根或配置下载例外。
#[test]
fn system_service_config_downloads_never_become_allowed_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("config");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let safe = downloads.join("safe.txt");
    std::fs::write(&safe, b"safe").unwrap();
    let guard = build_headless_file_access_guard(
        Some(&root),
        &downloads,
        true,
        AuthMethod::TrustedPeerKey,
        true,
    );

    let allowed = guard
        .allowed_roots()
        .expect("system service must always use restricted roots");
    let download_key = canonical_compare_key(&downloads);
    assert!(
        !allowed
            .iter()
            .any(|root| canonical_compare_key(root) == download_key),
        "调用方下载目录不得单独进入服务态允许根"
    );
    assert!(
        guard
            .authorize(&downloads, FileAccessOperation::ListDir)
            .is_err()
    );
    assert!(
        guard
            .authorize(&safe, FileAccessOperation::ReadDownload)
            .is_err()
    );
    if allowed.is_empty() {
        assert!(guard.check_list_roots_permitted().is_err());
    }
}
