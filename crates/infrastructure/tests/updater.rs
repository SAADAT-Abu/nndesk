//! 应用内签名自更新基础设施外置回归测试：覆盖 Ed25519 信封验签、三平台安装版清单策略、
//! 流式下载 SHA-256 校验、安装形态探测、PE/ELF 预检、升级协调脚本与陈旧残留清理。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use nndesk_infrastructure::updater::{
    ALLOWED_DOWNLOAD_URL_PREFIX, CurrentInstallKind, PreparedUpdatePayload, SignedEnvelopeV1,
    UpdateArchiveFormat, UpdateManifestV1, UpdatePlatformAsset, WINDOWS_INNO_APP_MUTEX,
    cleanup_stale_update_files, decode_windows_registry_dir, detect_linux_install_kind,
    detect_macos_install_kind, detect_windows_install_kind, download_and_verify_archive,
    fetch_signed_manifest, open_url_in_browser, parse_and_validate_manifest,
    parse_and_verify_envelope, prepare_update_payload, render_windows_installer_script,
    resolve_macos_app_bundle_path, unix_relaunch_wait_script, verifying_key_from_base64,
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// 构造确定性测试 Ed25519 密钥对，绝不依赖系统随机数波动。
fn test_signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

/// 将指定载荷字节按 `SignedEnvelopeV1` 协议签名封装为 JSON 字节流。
fn sign_payload_envelope(key: &SigningKey, payload_bytes: &[u8]) -> Vec<u8> {
    let signature = key.sign(payload_bytes);
    let envelope = SignedEnvelopeV1 {
        schema_version: 1,
        algorithm: "Ed25519".to_owned(),
        payload: STANDARD.encode(payload_bytes),
        signature: STANDARD.encode(signature.to_bytes()),
    };
    serde_json::to_vec(&envelope).expect("serialize envelope")
}

/// 计算字节切片的 64 位小写 SHA-256 十六进制摘要。
fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 构造合法的四平台原生安装版测试更新清单（Inno setup.exe / macOS arm64 & x86_64 .app.tar.gz / Linux .AppImage）。
fn sample_manifest(version: &str, paused: bool, prefix: &str, artifact_bytes: &[u8]) -> Vec<u8> {
    let tag = format!("v{version}");
    let digest = sha256_hex(artifact_bytes);
    let size = artifact_bytes.len() as u64;
    let mut platforms = BTreeMap::new();
    platforms.insert(
        "windows-x86_64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-windows-x86_64-setup.exe"),
            sha256: digest.clone(),
            size,
            archive_format: "windows-setup-exe".to_owned(),
        },
    );
    platforms.insert(
        "macos-aarch64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-macos-aarch64.app.tar.gz"),
            sha256: digest.clone(),
            size,
            archive_format: "macos-app-tar-gz".to_owned(),
        },
    );
    platforms.insert(
        "macos-x86_64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-macos-x86_64.app.tar.gz"),
            sha256: digest.clone(),
            size,
            archive_format: "macos-app-tar-gz".to_owned(),
        },
    );
    platforms.insert(
        "linux-x86_64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/{tag}/nnDesk-{tag}-linux-x86_64.AppImage"),
            sha256: digest,
            size,
            archive_format: "linux-app-image".to_owned(),
        },
    );

    let manifest = UpdateManifestV1 {
        schema_version: 1,
        app: "nndesk".to_owned(),
        version: version.to_owned(),
        release_tag: tag,
        published_at: "2026-12-05T10:00:00Z".to_owned(),
        notes: "升级为四平台原生可升级安装包".to_owned(),
        paused,
        platforms,
    };
    serde_json::to_vec(&manifest).expect("serialize manifest")
}

#[test]
fn signed_envelope_verifies_valid_signature_and_rejects_tampering() {
    let signing_key = test_signing_key(7);
    let pub_b64 = STANDARD.encode(signing_key.verifying_key().to_bytes());
    let verifying_key = verifying_key_from_base64(&pub_b64).expect("parse pubkey");

    let payload = br#"{"schema_version":1,"app":"nndesk"}"#;
    let raw_envelope = sign_payload_envelope(&signing_key, payload);
    let verified = parse_and_verify_envelope(&raw_envelope, &verifying_key).expect("verify ok");
    assert_eq!(verified.raw_payload.as_ref(), payload);

    // 篡改载荷必须被 Ed25519 验签拒绝。
    let mut tampered: SignedEnvelopeV1 = serde_json::from_slice(&raw_envelope).unwrap();
    tampered.payload = STANDARD.encode(br#"{"schema_version":1,"app":"evil"}"#);
    let tampered_bytes = serde_json::to_vec(&tampered).unwrap();
    assert!(parse_and_verify_envelope(&tampered_bytes, &verifying_key).is_err());

    // 更换公钥必须验签失败。
    let wrong_key = test_signing_key(9).verifying_key();
    assert!(parse_and_verify_envelope(&raw_envelope, &wrong_key).is_err());
}

#[test]
fn manifest_policy_enforces_semver_pause_formats_and_url_allowlist() {
    let artifact = b"MZ-dummy-installer-content";
    let prefix = ALLOWED_DOWNLOAD_URL_PREFIX.trim_end_matches('/');

    // 四平台原生安装版格式均通过校验。
    let newer = sample_manifest("0.2.0", false, prefix, artifact);
    let win = parse_and_validate_manifest(&newer, "0.1.1", "windows-x86_64", prefix)
        .expect("valid win manifest")
        .expect("should offer 0.2.0");
    assert_eq!(win.version, "0.2.0");
    assert_eq!(win.archive_format, UpdateArchiveFormat::WindowsSetupExe);

    let mac = parse_and_validate_manifest(&newer, "0.1.1", "macos-aarch64", prefix)
        .expect("valid mac manifest")
        .expect("should offer 0.2.0");
    assert_eq!(mac.archive_format, UpdateArchiveFormat::MacosAppTarGz);

    let mac_x64 = parse_and_validate_manifest(&newer, "0.1.1", "macos-x86_64", prefix)
        .expect("valid mac intel manifest")
        .expect("should offer 0.2.0");
    assert_eq!(mac_x64.archive_format, UpdateArchiveFormat::MacosAppTarGz);

    let linux = parse_and_validate_manifest(&newer, "0.1.1", "linux-x86_64", prefix)
        .expect("valid linux manifest")
        .expect("should offer 0.2.0");
    assert_eq!(linux.archive_format, UpdateArchiveFormat::LinuxAppImage);

    // 同版本或旧版本返回 None（不触发降级或重复升级）。
    assert!(
        parse_and_validate_manifest(&newer, "0.2.0", "windows-x86_64", prefix)
            .expect("same version ok")
            .is_none()
    );
    assert!(
        parse_and_validate_manifest(&newer, "0.3.0", "windows-x86_64", prefix)
            .expect("older version ok")
            .is_none()
    );

    // paused=true 必须静默不推送。
    let paused = sample_manifest("0.2.0", true, prefix, artifact);
    assert!(
        parse_and_validate_manifest(&paused, "0.1.1", "windows-x86_64", prefix)
            .expect("paused ok")
            .is_none()
    );

    // 非官方域名下载地址必须被拒绝。
    let evil = sample_manifest("0.2.0", false, "https://evil.example.com/dl", artifact);
    assert!(parse_and_validate_manifest(&evil, "0.1.1", "windows-x86_64", prefix).is_err());

    // 跨平台错配格式（如 Windows 声明 linux-app-image）必须被拒绝。
    let mut mismatch: UpdateManifestV1 = serde_json::from_slice(&newer).unwrap();
    mismatch
        .platforms
        .get_mut("windows-x86_64")
        .unwrap()
        .archive_format = "linux-app-image".to_owned();
    let mismatch_bytes = serde_json::to_vec(&mismatch).unwrap();
    assert!(
        parse_and_validate_manifest(&mismatch_bytes, "0.1.1", "windows-x86_64", prefix).is_err()
    );

    // Windows 端已彻底废弃便携 .zip 更新包，清单若声明 zip 必须被拒绝。
    let mut legacy_zip: UpdateManifestV1 = serde_json::from_slice(&newer).unwrap();
    legacy_zip
        .platforms
        .get_mut("windows-x86_64")
        .unwrap()
        .archive_format = "zip".to_owned();
    let legacy_zip_bytes = serde_json::to_vec(&legacy_zip).unwrap();
    assert!(
        parse_and_validate_manifest(&legacy_zip_bytes, "0.1.1", "windows-x86_64", prefix).is_err()
    );
}

#[test]
fn install_kind_detection_handles_windows_inno_macos_bundle_and_linux_deb_vs_appimage() {
    let temp = tempfile::tempdir().expect("tempdir");

    // 0) 校验全局互斥体名称与 nndesk.iss 严格一致。
    assert_eq!(WINDOWS_INNO_APP_MUTEX, r"Global\nnDesk_Running_Mutex");

    // 1) Windows 系统级管理员 Inno 安装（HKLM）识别为 WindowsInnoMachine，且允许应用内提权升级。
    let machine_dir = temp.path().join("Program Files").join("nnDesk");
    fs::create_dir_all(&machine_dir).unwrap();
    let machine_exe = machine_dir.join("nnDesk.exe");
    fs::write(&machine_exe, b"MZ").unwrap();
    let detected_machine = detect_windows_install_kind(&machine_exe, Some(&machine_dir), None);
    assert!(matches!(
        detected_machine,
        CurrentInstallKind::WindowsInnoMachine { .. }
    ));
    assert!(detected_machine.can_self_install());

    // 历史每用户 Inno 安装（HKCU）识别为 WindowsInnoLegacyUser，支持应用内提权迁移至管理员安装版。
    let legacy_user_dir = temp
        .path()
        .join("LocalAppData")
        .join("Programs")
        .join("nnDesk");
    fs::create_dir_all(&legacy_user_dir).unwrap();
    let legacy_user_exe = legacy_user_dir.join("nnDesk.exe");
    fs::write(&legacy_user_exe, b"MZ").unwrap();
    let detected_legacy =
        detect_windows_install_kind(&legacy_user_exe, Some(&machine_dir), Some(&legacy_user_dir));
    assert!(matches!(
        detected_legacy,
        CurrentInstallKind::WindowsInnoLegacyUser { .. }
    ));
    assert!(detected_legacy.can_self_install());

    // 同时存在 HKLM 与 HKCU 指向同一路径时，优先判定为正式管理员安装态 WindowsInnoMachine。
    let detected_prefer_machine =
        detect_windows_install_kind(&machine_exe, Some(&machine_dir), Some(&machine_dir));
    assert!(matches!(
        detected_prefer_machine,
        CurrentInstallKind::WindowsInnoMachine { .. }
    ));

    // Windows 开发目录或未安装便携副本必须返回 ManualOnly，彻底废弃 Windows Portable 自替换。
    let dev_dir = temp.path().join("target").join("debug");
    fs::create_dir_all(&dev_dir).unwrap();
    let dev_exe = dev_dir.join("nndesk-desktop.exe");
    fs::write(&dev_exe, b"MZ").unwrap();
    let detected_dev =
        detect_windows_install_kind(&dev_exe, Some(&machine_dir), Some(&legacy_user_dir));
    assert!(matches!(
        detected_dev,
        CurrentInstallKind::ManualOnly { .. }
    ));
    assert!(!detected_dev.can_self_install());
    assert!(
        detected_dev
            .manual_update_reason()
            .is_some_and(|reason| reason.contains("official installer"))
    );

    // UTF-16LE 注册表字符串解码（带引号与 NUL 终止符）。
    let quoted: Vec<u16> = "\"C:\\Program Files\\nnDesk\\\"\0".encode_utf16().collect();
    assert_eq!(
        decode_windows_registry_dir(&quoted),
        Some(Path::new(r"C:\Program Files\nnDesk\").to_path_buf())
    );
    let broken_quote: Vec<u16> = "\"C:\\broken\0".encode_utf16().collect();
    assert_eq!(decode_windows_registry_dir(&broken_quote), None);

    // 2) macOS .app Bundle 路径解析与可写目录判定。
    let mac_bundle = temp.path().join("Apps").join("nnDesk.app");
    let mac_exe = mac_bundle.join("Contents").join("MacOS").join("nnDesk");
    fs::create_dir_all(mac_exe.parent().unwrap()).unwrap();
    fs::write(&mac_exe, b"macho").unwrap();
    assert_eq!(
        resolve_macos_app_bundle_path(&mac_exe),
        Some(mac_bundle.clone())
    );
    assert_eq!(
        detect_macos_install_kind(&mac_exe),
        CurrentInstallKind::MacosAppBundle {
            bundle_path: mac_bundle
        }
    );

    // 3) Linux AppImage 与系统包管理器（/usr/bin/nndesk）区分。
    let appimage_file = temp.path().join("nnDesk-v0.1.1-linux-x86_64.AppImage");
    fs::write(&appimage_file, b"\x7fELF").unwrap();
    assert_eq!(
        detect_linux_install_kind(
            Path::new("/tmp/.mount_nnDesk/usr/bin/nndesk"),
            Some(&appimage_file)
        ),
        CurrentInstallKind::LinuxAppImage {
            appimage_path: appimage_file
        }
    );
    let deb_kind = detect_linux_install_kind(Path::new("/usr/bin/nndesk"), None);
    assert!(!deb_kind.can_self_install());
    assert!(
        deb_kind
            .manual_update_reason()
            .is_some_and(|reason| reason.contains("DEB"))
    );
}

#[test]
fn prepare_payload_validates_pe_and_elf_magic_headers_and_renders_installer_script() {
    let temp = tempfile::tempdir().expect("tempdir");
    let prefix = ALLOWED_DOWNLOAD_URL_PREFIX.trim_end_matches('/');

    // Windows PE 魔数通过，非 PE 内容拒绝。
    let valid_pe = b"MZ\x90\x00fake-inno-setup";
    let win_manifest = sample_manifest("0.2.0", false, prefix, valid_pe);
    let win_release = parse_and_validate_manifest(&win_manifest, "0.1.1", "windows-x86_64", prefix)
        .unwrap()
        .unwrap();
    let win_file = temp.path().join("setup.exe");
    fs::write(&win_file, valid_pe).unwrap();
    let prepared = prepare_update_payload(&win_file, &win_release, temp.path()).expect("valid PE");
    assert!(matches!(
        prepared,
        PreparedUpdatePayload::WindowsInstaller { .. }
    ));

    let bad_pe_file = temp.path().join("bad-setup.exe");
    fs::write(&bad_pe_file, b"<html>not-an-exe</html>").unwrap();
    assert!(prepare_update_payload(&bad_pe_file, &win_release, temp.path()).is_err());

    // Linux AppImage ELF 魔数校验。
    let valid_elf = b"\x7fELF\x02\x01\x01\x00fake-appimage";
    let linux_manifest = sample_manifest("0.2.0", false, prefix, valid_elf);
    let linux_release =
        parse_and_validate_manifest(&linux_manifest, "0.1.1", "linux-x86_64", prefix)
            .unwrap()
            .unwrap();
    let elf_file = temp.path().join("nnDesk.AppImage");
    fs::write(&elf_file, valid_elf).unwrap();
    let prepared_linux =
        prepare_update_payload(&elf_file, &linux_release, temp.path()).expect("valid ELF");
    assert!(matches!(
        prepared_linux,
        PreparedUpdatePayload::LinuxAppImage { .. }
    ));

    // Windows 管理员安装态：显式经 ProcessStartInfo(UseShellExecute=true, Verb='runas') 由 appinfo 唤起真实 UAC
    // 并移除 /RELAUNCH，全部路径经 UTF-8 Base64 安全解码防引号/弯引号注入，成功后按 4 级优先级带工作目录以普通用户令牌重启 nnDesk.exe。
    let machine_script = render_windows_installer_script(
        4242,
        Path::new(r"C:\tmp\setup.exe"),
        Path::new(r"C:\tmp\staging"),
        Path::new(r"C:\Program Files\nnDesk\nnDesk.exe"),
        Some(Path::new(r"C:\Program Files\nnDesk\")),
        Some(Path::new(r"C:\tmp\updates\last-install.log")),
    );
    assert!(machine_script.contains("$psi.UseShellExecute = $true"));
    assert!(machine_script.contains("$psi.Verb = 'runas'"));
    assert!(machine_script.contains("[System.Diagnostics.Process]::Start($psi)"));
    assert!(machine_script.contains("'/SILENT'"));
    assert!(!machine_script.contains("'/VERYSILENT'"));
    assert!(machine_script.contains("'/SUPPRESSMSGBOXES'"));
    assert!(machine_script.contains("'/NORESTART'"));
    assert!(machine_script.contains("'/SP-'"));
    assert!(machine_script.contains("'/CLOSEAPPLICATIONS'"));
    assert!(!machine_script.contains("'/RELAUNCH'"));
    assert!(machine_script.contains("Decode-Utf8Base64"));
    assert!(machine_script.contains("Remove-Item -LiteralPath $installLog"));
    assert!(machine_script.contains("$proc.WaitForExit()"));
    assert!(machine_script.contains("return $proc.ExitCode"));
    assert!(
        machine_script.contains("Start-Process -FilePath $relaunchExe -WorkingDirectory $workDir")
    );
    assert!(
        machine_script
            .contains("Start-Process -FilePath $fallbackExe -WorkingDirectory $fallbackDir")
    );

    // 历史每用户安装迁移态：同样使用 ProcessStartInfo(runas) 且不带 /RELAUNCH、不传 /DIR 以便迁入默认 Program Files\nnDesk。
    let legacy_migrate_script = render_windows_installer_script(
        4242,
        Path::new(r"C:\tmp\setup.exe"),
        Path::new(r"C:\tmp\staging"),
        Path::new(r"C:\Users\demo\AppData\Local\Programs\nnDesk\nnDesk.exe"),
        None,
        None,
    );
    assert!(legacy_migrate_script.contains("$psi.Verb = 'runas'"));
    assert!(legacy_migrate_script.contains("'/SILENT'"));
    assert!(!legacy_migrate_script.contains("'/RELAUNCH'"));
    assert!(legacy_migrate_script.contains("$proc.WaitForExit()"));
    assert!(legacy_migrate_script.contains("$installDir = ''"));
    assert!(!legacy_migrate_script.contains("$installLog ="));
    assert!(
        legacy_migrate_script
            .contains("Start-Process -FilePath $relaunchExe -WorkingDirectory $workDir")
    );
    assert!(
        legacy_migrate_script
            .contains("Start-Process -FilePath $fallbackExe -WorkingDirectory $fallbackDir")
    );

    // Unix 脱离等待重启脚本必须先等待旧 PID 退出再以位置参数 $2 启动新版，杜绝新旧并发竞态与路径注入。
    let mac_relaunch = unix_relaunch_wait_script(true);
    assert!(mac_relaunch.contains("kill -0 \"$1\""));
    assert!(mac_relaunch.contains("exec open -n \"$2\""));
    let linux_relaunch = unix_relaunch_wait_script(false);
    assert!(linux_relaunch.contains("kill -0 \"$1\""));
    assert!(linux_relaunch.contains("exec \"$2\""));
}

#[test]
fn prepare_macos_app_tar_gz_validates_bundle_structure_and_rejects_incomplete_bundle() {
    let temp = tempfile::tempdir().expect("tempdir");
    let prefix = ALLOWED_DOWNLOAD_URL_PREFIX.trim_end_matches('/');

    // 构造合法的 nnDesk.app 目录（含主程序与 nndesk-host）并打包为 .app.tar.gz。
    let good_src = temp.path().join("good-src");
    let good_app = good_src.join("nnDesk.app");
    fs::create_dir_all(good_app.join("Contents/MacOS")).unwrap();
    fs::write(good_app.join("Contents/Info.plist"), b"<plist/>").unwrap();
    fs::write(good_app.join("Contents/MacOS/nnDesk"), b"macho").unwrap();
    fs::write(good_app.join("Contents/MacOS/nndesk-host"), b"macho-host").unwrap();
    let good_tar = temp.path().join("good.app.tar.gz");
    let status = std::process::Command::new("tar")
        .args(["-czf"])
        .arg(&good_tar)
        .args(["-C"])
        .arg(&good_src)
        .arg("nnDesk.app")
        .status()
        .expect("invoke tar");
    assert!(status.success(), "tar create good.app.tar.gz must succeed");

    let good_bytes = fs::read(&good_tar).unwrap();
    let mac_manifest = sample_manifest("0.2.0", false, prefix, &good_bytes);
    let mac_release = parse_and_validate_manifest(&mac_manifest, "0.1.1", "macos-aarch64", prefix)
        .unwrap()
        .unwrap();
    let staging = temp.path().join("staging-good");
    fs::create_dir_all(&staging).unwrap();
    let prepared =
        prepare_update_payload(&good_tar, &mac_release, &staging).expect("valid macOS app tar.gz");
    assert!(matches!(
        prepared,
        PreparedUpdatePayload::MacosAppBundle { .. }
    ));

    let mac_x64_release =
        parse_and_validate_manifest(&mac_manifest, "0.1.1", "macos-x86_64", prefix)
            .unwrap()
            .unwrap();
    let staging_x64 = temp.path().join("staging-good-x64");
    fs::create_dir_all(&staging_x64).unwrap();
    let prepared_x64 = prepare_update_payload(&good_tar, &mac_x64_release, &staging_x64)
        .expect("valid macOS Intel app tar.gz");
    assert!(matches!(
        prepared_x64,
        PreparedUpdatePayload::MacosAppBundle { .. }
    ));

    // 构造缺少 Info.plist 的残缺 nnDesk.app，必须被预检拒绝。
    let bad_src = temp.path().join("bad-src");
    let bad_app = bad_src.join("nnDesk.app");
    fs::create_dir_all(bad_app.join("Contents/MacOS")).unwrap();
    fs::write(bad_app.join("Contents/MacOS/nnDesk"), b"macho").unwrap();
    let bad_tar = temp.path().join("bad.app.tar.gz");
    let bad_status = std::process::Command::new("tar")
        .args(["-czf"])
        .arg(&bad_tar)
        .args(["-C"])
        .arg(&bad_src)
        .arg("nnDesk.app")
        .status()
        .expect("invoke tar");
    assert!(bad_status.success());

    let bad_staging = temp.path().join("staging-bad");
    fs::create_dir_all(&bad_staging).unwrap();
    assert!(prepare_update_payload(&bad_tar, &mac_release, &bad_staging).is_err());
}

#[cfg(windows)]
#[test]
fn windows_app_mutex_guard_creates_and_releases_named_kernel_mutex() {
    use nndesk_infrastructure::updater::acquire_windows_named_mutex;

    let unique_name = format!("Global\\nnDesk_Test_Mutex_{}", uuid::Uuid::new_v4());
    let guard = acquire_windows_named_mutex(&unique_name).expect("create global named mutex");
    // 同一进程持有期间再次打开同名全局互斥体应成功返回有效句柄，Drop 后无泄漏。
    let second = acquire_windows_named_mutex(&unique_name).expect("reopen existing global mutex");
    drop(second);
    drop(guard);
}

#[cfg(windows)]
#[test]
fn windows_rejects_portable_binary_self_replacement() {
    use nndesk_infrastructure::updater::{
        ExtractedUpdatePayload, apply_extracted_update_and_relaunch,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let exe = temp.path().join("nnDesk.exe");
    fs::write(&exe, b"MZ").unwrap();
    let payload = ExtractedUpdatePayload {
        version: "0.2.0".to_owned(),
        release_tag: "v0.2.0".to_owned(),
        staging_dir: temp.path().join("staging"),
        desktop_binary: temp.path().join("new.exe"),
        host_binary: None,
    };
    let err = apply_extracted_update_and_relaunch(&payload, &exe, temp.path())
        .expect_err("Windows must reject portable binary self replacement");
    assert!(err.to_string().contains("administrator installer"));
}

/// 返回一个确定已退出的短生命周期子进程 PID，避免 Windows 更新协调脚本阻塞等待测试进程。
#[cfg(windows)]
fn exited_windows_child_pid() -> u32 {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/C", "exit", "0"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn short-lived cmd");
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// 在限定超时内轮询等待文件系统副作用落盘，用于校验真实 Windows PowerShell 协调脚本行为。
#[cfg(windows)]
fn wait_until_condition(timeout: std::time::Duration, predicate: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    predicate()
}

/// 为生成的生产 PowerShell 协调脚本前置无弹窗提权执行与重启拦截桩，在真实 PowerShell 5.1 中验证
/// 提权调用参数与普通用户重启路径，同时杜绝自动化 CI 弹出系统安全桌面 UAC 阻塞测试。
#[cfg(windows)]
fn instrument_script_without_uac_modal(
    production_script: &str,
    runas_record_path: &Path,
    relaunch_record_path: &Path,
) -> String {
    let runas_rec = runas_record_path.to_string_lossy().replace('\'', "''");
    let relaunch_rec = relaunch_record_path.to_string_lossy().replace('\'', "''");
    format!(
        r#"function Invoke-NnDeskElevatedSetup {{
    param([string]$FilePath, [string]$Arguments)
    Set-Content -LiteralPath '{runas_rec}' -Value "RunAs|$FilePath" -Encoding UTF8
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $p.WaitForExit()
    $code = $p.ExitCode
    $p.Dispose()
    return $code
}}
function Start-Process {{
    param([string]$FilePath, [string]$Verb, [string]$WorkingDirectory, [string[]]$ArgumentList, [switch]$Wait, [switch]$PassThru)
    Set-Content -LiteralPath '{relaunch_rec}' -Value "$Verb|$FilePath" -Encoding UTF8
    if ($FilePath.EndsWith('.cmd')) {{
        Microsoft.PowerShell.Management\Start-Process -FilePath $FilePath -WindowStyle Hidden -Wait | Out-Null
    }}
}}
{production_script}"#
    )
}

#[cfg(windows)]
#[test]
fn windows_installer_helper_executes_script_with_unicode_paths_and_cleans_up() {
    use std::time::Duration;

    use nndesk_infrastructure::updater::spawn_windows_powershell_apply_script;

    let temp = tempfile::tempdir().expect("tempdir");
    let unicode_root = temp.path().join("更新 测试");
    let updates_root = unicode_root.join("updates");
    let staging_dir = updates_root.join("staging").join("0.1.4-run");
    let install_dir = unicode_root.join("Program Files").join("nnDesk");
    fs::create_dir_all(&staging_dir).unwrap();
    fs::create_dir_all(&install_dir).unwrap();

    let args_marker = temp.path().join("installer-args.txt");
    let runas_marker = temp.path().join("runas-call.txt");
    let relaunch_marker = temp.path().join("relaunch-call.txt");
    let fallback_marker = temp.path().join("fallback-ran.txt");
    let fake_setup = staging_dir.join("fake-setup.cmd");
    let fake_fallback = install_dir.join("fallback.cmd");
    let installed_exe = install_dir.join("nnDesk.exe");
    fs::write(&installed_exe, b"MZ-new").unwrap();

    fs::write(
        &fake_setup,
        format!(
            "@echo off\r\nchcp 65001 >nul\r\necho %* > \"{}\"\r\nexit /b 0\r\n",
            args_marker.display()
        ),
    )
    .unwrap();
    fs::write(
        &fake_fallback,
        format!(
            "@echo off\r\nchcp 65001 >nul\r\necho fallback > \"{}\"\r\nexit /b 0\r\n",
            fallback_marker.display()
        ),
    )
    .unwrap();

    let install_log = updates_root.join("last-install.log");
    fs::write(&install_log, "stale log from previous failed run").unwrap();
    let target_pid = exited_windows_child_pid();
    let prod_script = render_windows_installer_script(
        target_pid,
        &fake_setup,
        &staging_dir,
        &fake_fallback,
        Some(&install_dir),
        Some(&install_log),
    );
    let instrumented =
        instrument_script_without_uac_modal(&prod_script, &runas_marker, &relaunch_marker);

    let mut child = spawn_windows_powershell_apply_script(&updates_root, target_pid, &instrumented)
        .expect("spawn installer helper");
    let status = child.wait().expect("wait helper powershell");
    assert!(status.success(), "helper powershell should exit 0");

    assert!(
        wait_until_condition(Duration::from_secs(5), || args_marker.is_file()),
        "协调脚本必须真实执行并拉起安装程序（不能因 DETACHED_PROCESS 静默跳过）"
    );
    let runas_call = fs::read_to_string(&runas_marker).expect("read runas call");
    assert!(
        runas_call
            .trim_start_matches('\u{feff}')
            .starts_with("RunAs|"),
        "必须通过 -Verb RunAs 启动安装器，实际={runas_call}"
    );
    let captured_args = fs::read_to_string(&args_marker).expect("read installer args");
    assert!(captured_args.contains("/SILENT"), "args={captured_args}");
    assert!(!captured_args.contains("/RELAUNCH"), "args={captured_args}");
    assert!(
        captured_args.contains(&format!("/DIR=\"{}\"", install_dir.display())),
        "含空格与中文的安装目录必须完整传入 /DIR，实际={captured_args}"
    );
    assert!(
        captured_args.contains(&format!("/LOG=\"{}\"", install_log.display())),
        "必须向安装器传入 /LOG 诊断日志路径，实际={captured_args}"
    );
    let relaunch_call = fs::read_to_string(&relaunch_marker).expect("read relaunch call");
    assert_eq!(
        relaunch_call.trim_start_matches('\u{feff}').trim(),
        format!("|{}", installed_exe.display()),
        "成功后必须以非提权普通用户态重启 $installDir\\nnDesk.exe"
    );
    assert!(
        !fallback_marker.exists(),
        "安装程序返回 0 且已定位到新版 nnDesk.exe 时绝不能误触发 fallback"
    );
    assert!(
        wait_until_condition(Duration::from_secs(3), || !install_log.exists()),
        "安装成功（退出码 0）后必须清理 last-install.log"
    );
    assert!(
        wait_until_condition(Duration::from_secs(3), || !staging_dir.exists()),
        "安装协调结束后必须清理 staging 目录"
    );
    let leftover_scripts: Vec<_> = fs::read_dir(updates_root.join("apply"))
        .expect("read apply dir")
        .flatten()
        .collect();
    assert!(
        leftover_scripts.is_empty(),
        "安装协调结束后必须删除临时 .ps1 脚本，残留={leftover_scripts:?}"
    );
}

#[cfg(windows)]
#[test]
fn windows_installer_helper_relaunches_fallback_when_installer_fails() {
    use std::time::Duration;

    use nndesk_infrastructure::updater::{
        spawn_windows_powershell_apply_script, take_last_update_failure_notice,
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let unicode_root = temp.path().join("回退 测试");
    let updates_root = unicode_root.join("updates");
    let staging_dir = updates_root.join("staging").join("0.1.4-fail");
    let install_dir = unicode_root.join("Program Files").join("nnDesk");
    fs::create_dir_all(&staging_dir).unwrap();
    fs::create_dir_all(&install_dir).unwrap();

    let runas_marker = temp.path().join("runas-fail.txt");
    let relaunch_marker = temp.path().join("relaunch-fail.txt");
    let fallback_marker = temp.path().join("fallback-after-fail.txt");
    let fake_setup = staging_dir.join("fake-fail-setup.cmd");
    let fake_fallback = install_dir.join("fallback.cmd");

    let install_log = updates_root.join("last-install.log");
    fs::write(&install_log, "stale previous log").unwrap();
    fs::write(&fake_setup, "@echo off\r\nexit /b 5\r\n").unwrap();
    fs::write(
        &fake_fallback,
        format!(
            "@echo off\r\nchcp 65001 >nul\r\necho recovered > \"{}\"\r\nexit /b 0\r\n",
            fallback_marker.display()
        ),
    )
    .unwrap();

    let target_pid = exited_windows_child_pid();
    let prod_script = render_windows_installer_script(
        target_pid,
        &fake_setup,
        &staging_dir,
        &fake_fallback,
        Some(&install_dir),
        Some(&install_log),
    );
    let instrumented =
        instrument_script_without_uac_modal(&prod_script, &runas_marker, &relaunch_marker);

    let mut child = spawn_windows_powershell_apply_script(&updates_root, target_pid, &instrumented)
        .expect("spawn installer helper");
    let status = child.wait().expect("wait helper powershell");
    assert!(status.success());

    assert!(
        wait_until_condition(Duration::from_secs(5), || fallback_marker.is_file()),
        "安装程序失败/取消（非零退出码）时必须自动拉起 fallback 恢复应用"
    );
    let log_content =
        fs::read_to_string(&install_log).expect("安装失败且未产出 Inno 日志时必须写入退出码摘要");
    assert!(
        !log_content.contains("stale previous log") && log_content.contains("code 5"),
        "启动前必须清理旧日志并在失败时记录本次退出码，实际={log_content}"
    );
    let failure_notice = take_last_update_failure_notice(&updates_root)
        .expect("失败后必须写出可一次性读取的 last-update-error.txt");
    assert!(failure_notice.contains('5'), "notice={failure_notice}");
    assert!(take_last_update_failure_notice(&updates_root).is_none());
    assert!(
        wait_until_condition(Duration::from_secs(3), || !staging_dir.exists()),
        "失败回退后同样必须清理 staging 目录"
    );
    let leftover_scripts: Vec<_> = fs::read_dir(updates_root.join("apply"))
        .expect("read apply dir")
        .flatten()
        .collect();
    assert!(
        leftover_scripts.is_empty(),
        "失败回退后同样必须删除临时 .ps1 脚本，残留={leftover_scripts:?}"
    );
}

#[tokio::test]
async fn fetch_download_and_cleanup_verifies_sha256_progress_cancellation_and_stale_recovery() {
    let signing_key = test_signing_key(42);
    let verifying_key = signing_key.verifying_key();
    let mut installer_payload = vec![0x5Au8; 16 * 1024];
    installer_payload[0] = b'M';
    installer_payload[1] = b'Z';

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind local");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let manifest_payload = sample_manifest(
        "0.2.0",
        false,
        &format!("{base_url}/releases/download"),
        &installer_payload,
    );
    let envelope_bytes = sign_payload_envelope(&signing_key, &manifest_payload);

    let server_envelope = envelope_bytes.clone();
    let server_archive = installer_payload.clone();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let env_body = server_envelope.clone();
            let bin_body = server_archive.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                let n = socket.read(&mut req_buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let body = if req.contains("manifest.json") {
                    env_body
                } else {
                    bin_body
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build test client");
    let release = fetch_signed_manifest(
        &client,
        &format!("{base_url}/manifest.json"),
        &verifying_key,
        "0.1.1",
        "windows-x86_64",
        &format!("{base_url}/releases/download"),
    )
    .await
    .expect("fetch manifest")
    .expect("has update");

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cancel = Arc::new(AtomicBool::new(false));
    let mut last_received = 0u64;
    let (staging_dir, artifact_path) = download_and_verify_archive(
        &client,
        &release,
        temp_dir.path(),
        Arc::clone(&cancel),
        |received, total| {
            assert_eq!(total, installer_payload.len() as u64);
            last_received = received;
        },
    )
    .await
    .expect("download and verify");
    assert_eq!(last_received, installer_payload.len() as u64);
    assert!(artifact_path.is_file());
    assert!(
        artifact_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("-windows-x86_64-setup.exe"))
    );
    assert!(staging_dir.is_dir());

    let prepared = prepare_update_payload(&artifact_path, &release, &staging_dir)
        .expect("prepare windows installer");
    assert!(matches!(
        prepared,
        PreparedUpdatePayload::WindowsInstaller { .. }
    ));

    // 预置取消标志必须立即中止且不残留暂存目录。
    let canceled = Arc::new(AtomicBool::new(true));
    assert!(
        download_and_verify_archive(&client, &release, temp_dir.path(), canceled, |_, _| {},)
            .await
            .is_err()
    );

    // 验证陈旧 .old 备份、Windows .stale/*.old 热替换残留、macOS .app.old 目录与暂存目录清理。
    let fake_exe = temp_dir.path().join("nnDesk.exe");
    let fake_old = temp_dir.path().join("nnDesk.exe.old");
    fs::write(&fake_exe, b"new").unwrap();
    fs::write(&fake_old, b"old").unwrap();
    let stale_dir = temp_dir.path().join(".stale");
    fs::create_dir_all(&stale_dir).unwrap();
    fs::write(stale_dir.join("nndesk-host-20261205.exe.old"), b"old-host").unwrap();

    let mac_bundle = temp_dir.path().join("mac").join("nnDesk.app");
    let mac_exe = mac_bundle.join("Contents").join("MacOS").join("nnDesk");
    fs::create_dir_all(mac_exe.parent().unwrap()).unwrap();
    fs::write(&mac_exe, b"new-mac").unwrap();
    let mac_old = temp_dir.path().join("mac").join("nnDesk.app.old");
    fs::create_dir_all(&mac_old).unwrap();
    fs::write(mac_old.join("stale.txt"), b"old").unwrap();

    let updates_root = temp_dir.path().join("updates");
    fs::create_dir_all(updates_root.join("staging/old-run")).unwrap();
    fs::create_dir_all(updates_root.join("apply")).unwrap();

    cleanup_stale_update_files(&updates_root, Some(&fake_exe));
    cleanup_stale_update_files(&updates_root, Some(&mac_exe));

    assert!(fake_exe.exists());
    assert!(!fake_old.exists());
    assert!(!stale_dir.exists());
    assert!(mac_bundle.exists());
    assert!(!mac_old.exists());
    assert!(!updates_root.join("staging").exists());
    assert!(!updates_root.join("apply").exists());

    assert!(
        open_url_in_browser("http://example.com").is_err(),
        "必须拒绝非 HTTPS 链接"
    );
    assert!(
        open_url_in_browser("https://example.com/a\0b").is_err(),
        "必须拒绝包含 NUL 控制字符的链接"
    );
    assert!(
        open_url_in_browser("https://example.com/a\nb").is_err(),
        "必须拒绝包含换行控制字符的链接"
    );

    server.abort();
    assert!(!cancel.load(Ordering::Acquire));
}

/// 在非 macOS 主机也锁定重试上限、诊断与退出码，避免 runner 的瞬态占用被静默吞掉。
#[test]
fn macos_dmg_commands_retry_with_bounded_backoff_and_preserve_diagnostics() {
    for (script, function, command) in [
        (
            include_str!("../../../scripts/package-macos-dmg.sh"),
            "create_dmg",
            "hdiutil create",
        ),
        (
            include_str!("../../../scripts/smoke-macos-dmg.sh"),
            "attach_dmg",
            "hdiutil attach",
        ),
    ] {
        let script = script.replace("\r\n", "\n");
        let (before, after) = script
            .split_once(&format!("{function}() {{\n"))
            .expect("独立的 hdiutil 重试函数");
        let (body, rest) = after.split_once("\n}\n").expect("重试函数结束");
        let code = body.lines().map(str::trim).collect::<Vec<_>>().join("\n");
        assert!(!before.contains(command), "hdiutil 必须通过重试函数调用");
        assert!(!rest.contains(command), "不能绕过有界重试");
        assert!(rest.lines().any(|line| line.trim() == function));
        assert!(body.contains("for attempt in 1 2 3 4 5; do"));
        assert!(code.contains("if [[ $attempt -lt 5 ]]; then\nsleep $((attempt * 2))\nfi"));
        assert!(body.contains(&format!("if output=\"$({command} ")));
        assert!(body.contains("2>&1)\"; then\n            return 0"));
        assert!(body.contains("status=$?"));
        assert!(body.contains("\"$output\" >&2"), "失败时必须输出完整诊断");
        assert!(body.trim_end().ends_with("return \"$status\""));
        for line in script.lines().filter(|line| line.contains(command)) {
            assert!(!line.contains("-quiet"), "不能隐藏 hdiutil 错误: {line}");
        }
    }
}

/// 锁定残片清理位于每次创建之前，并让失败退出也触发 stage 清理，防止污染下一次打包。
#[test]
fn macos_dmg_packaging_cleans_partial_images_and_stage_on_exit() {
    let script = include_str!("../../../scripts/package-macos-dmg.sh").replace("\r\n", "\n");
    let body = script
        .split_once("create_dmg() {\n")
        .expect("创建重试函数")
        .1
        .split_once("\n}\n")
        .unwrap()
        .0;
    let retry = body.find("for attempt in 1 2 3 4 5; do").unwrap();
    let cleanup = body.find("rm -f \"$DMG_OUTPUT\"").expect("清理残片");
    let create = body.find("hdiutil create").unwrap();
    assert!(retry < cleanup && cleanup < create);
    let trap = script
        .find("trap 'rm -rf \"$STAGE\"' EXIT")
        .expect("退出时清理 stage");
    assert!(trap < script.find("mkdir -p \"$APP_DIR").unwrap());
}

/// 半挂载与正常卸载失败均需强制卸载，避免 diskimages-helper 占用延续到重试或作业结束。
#[test]
fn macos_dmg_smoke_forces_detach_after_attach_failure_and_during_cleanup() {
    let script = include_str!("../../../scripts/smoke-macos-dmg.sh").replace("\r\n", "\n");
    let attach = script
        .split_once("attach_dmg() {\n")
        .expect("挂载重试函数")
        .1
        .split_once("\n}\n")
        .unwrap()
        .0;
    let detach = attach
        .find("hdiutil detach \"$MOUNT\" -force >/dev/null 2>&1 || true")
        .expect("清理半挂载");
    assert!(attach.find("status=$?").unwrap() < detach);
    assert!(detach < attach.find("sleep $((attempt * 2))").unwrap());
    let cleanup = script
        .split_once("cleanup() {\n")
        .expect("退出清理函数")
        .1
        .split_once("\n}\n")
        .unwrap()
        .0;
    assert!(cleanup.contains(
        "hdiutil detach \"$MOUNT\" >/dev/null 2>&1 ||\n        hdiutil detach \"$MOUNT\" -force >/dev/null 2>&1 || true"
    ));
    assert!(script.contains("trap cleanup EXIT"));
}

/// 回归锁死 Inno Setup 脚本 `resources/windows/nndesk.iss` 中 `GetDateTimeString` 参数类型：
/// Inno Setup 的 `DateSeparator` 与 `TimeSeparator` 为 `Char` 而非 `String`，
/// 传空串 `''` 在覆盖升级 `nndesk-host.exe` 被锁时会于 `Preparing to Install` 阶段触发 `Runtime error: Type Mismatch.`。
#[test]
fn inno_setup_script_passes_char_nul_to_get_date_time_string() {
    let iss_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/windows/nndesk.iss");
    let script = fs::read_to_string(&iss_path).expect("read resources/windows/nndesk.iss");

    assert!(
        script.contains("GetDateTimeString('yyyymmddhhnnss', #0, #0)"),
        "nndesk.iss 必须使用 NUL 字符 #0 作为 GetDateTimeString 的无分隔符 Char 参数"
    );
    for (idx, line) in script.lines().enumerate() {
        let code = line.split("//").next().unwrap_or(line);
        if code.contains("GetDateTimeString(") {
            assert!(
                !code.contains(", ''"),
                "resources/windows/nndesk.iss 第 {} 行向 GetDateTimeString 的 Char 参数传入了空串 '': {line}",
                idx + 1
            );
        }
    }
}

/// 安装器会在可取消的占用扫描阶段多次求值 Check；锁定纯谓词与 ssInstall 内停服、清理、替换的顺序，
/// 避免取消升级损坏现有服务二进制，也避免正常升级无谓留下 .stale 文件。
#[test]
fn inno_setup_defers_host_binary_changes_until_install_after_service_stop() {
    let script = include_str!("../../../resources/windows/nndesk.iss");
    let code = script
        .lines()
        .map(|line| line.split("//").next().unwrap_or(line).trim())
        .filter(|line| !line.starts_with(';'))
        .collect::<Vec<_>>()
        .join("\n");
    let setup = code
        .split_once("[Setup]")
        .expect("Setup section")
        .1
        .split_once("[Languages]")
        .expect("end of Setup section")
        .0;
    assert!(
        setup
            .lines()
            .any(|line| line == "CloseApplicationsFilter={#MyAppExeName}"),
        "Restart Manager 应只负责主客户端，宿主服务由安装生命周期显式停服"
    );

    let files = code
        .split_once("[Files]")
        .expect("Files section")
        .1
        .split_once("[Icons]")
        .expect("end of Files section")
        .0;
    let host_entry = files
        .lines()
        .find(|line| line.contains("{#MyHostExeName}"))
        .expect("host binary entry");
    assert!(host_entry.contains("Check: ShouldInstallHostBinary"));
    assert!(!code.contains("Check: PrepareHostBinaryForInstall"));
    assert!(code.contains("SkipHostBinaryInstall: Boolean;"));

    let predicate = code
        .split_once("function ShouldInstallHostBinary(): Boolean;")
        .expect("pure host predicate")
        .1
        .split_once("end;")
        .expect("end of host predicate")
        .0;
    assert_eq!(
        predicate.split_whitespace().collect::<Vec<_>>(),
        ["begin", "Result", ":=", "not", "SkipHostBinaryInstall;"],
        "Check 必须只读取跳过标志，不能执行任何文件变更"
    );

    let install = code
        .split_once("procedure CurStepChanged(CurStep: TSetupStep);")
        .expect("install lifecycle callback")
        .1
        .split_once("if CurStep = ssInstall then")
        .expect("ssInstall branch")
        .1
        .split_once("end;")
        .expect("end of ssInstall branch")
        .0;
    let stop = install
        .find("StopHostServiceIfRunning(WasHostServiceRunning)")
        .expect("stop host service");
    let cleanup = install
        .find("CleanupLegacyPerUserInstall();")
        .expect("cleanup legacy install");
    let prepare = install
        .find("SkipHostBinaryInstall := not PrepareHostBinaryForInstall();")
        .expect("prepare host binary and retain failure result");
    assert!(stop < cleanup && cleanup < prepare);
    assert_eq!(
        code.matches("PrepareHostBinaryForInstall()").count(),
        2,
        "破坏性准备函数只能在 ssInstall 调用一次，禁止在预扫描或其他回调中调用"
    );
}

/// 验证四平台清单独立摘要与严格字段校验：防止 macOS Intel 与 Apple Silicon 串包，
/// 并锁死未知字段、错误格式与缺失平台均会被拒绝。
#[test]
fn four_platform_manifest_keeps_macos_arches_distinct_and_rejects_invalid_entries() {
    let prefix = ALLOWED_DOWNLOAD_URL_PREFIX.trim_end_matches('/');
    let arm_bytes = b"macos-arm64-distinct-bundle";
    let x64_bytes = b"macos-x86_64-distinct-bundle-payload";

    let mut manifest: UpdateManifestV1 =
        serde_json::from_slice(&sample_manifest("0.2.0", false, prefix, arm_bytes)).unwrap();
    manifest.platforms.insert(
        "macos-x86_64".to_owned(),
        UpdatePlatformAsset {
            url: format!("{prefix}/v0.2.0/nnDesk-v0.2.0-macos-x86_64.app.tar.gz"),
            sha256: sha256_hex(x64_bytes),
            size: x64_bytes.len() as u64,
            archive_format: "macos-app-tar-gz".to_owned(),
        },
    );
    let raw = serde_json::to_vec(&manifest).unwrap();

    for key in [
        "windows-x86_64",
        "macos-aarch64",
        "macos-x86_64",
        "linux-x86_64",
    ] {
        parse_and_validate_manifest(&raw, "0.1.38", key, prefix)
            .unwrap_or_else(|err| panic!("platform {key} failed to parse: {err}"))
            .unwrap_or_else(|| panic!("platform {key} should return update"));
    }

    let arm = parse_and_validate_manifest(&raw, "0.1.38", "macos-aarch64", prefix)
        .unwrap()
        .unwrap();
    let x64 = parse_and_validate_manifest(&raw, "0.1.38", "macos-x86_64", prefix)
        .unwrap()
        .unwrap();
    assert_ne!(arm.sha256, x64.sha256);
    assert_ne!(arm.size_bytes, x64.size_bytes);
    assert_ne!(arm.download_url, x64.download_url);
    assert_eq!(x64.sha256, sha256_hex(x64_bytes));
    assert_eq!(x64.size_bytes, x64_bytes.len() as u64);

    // 错误格式必须被拒绝。
    let mut wrong_fmt = manifest.clone();
    wrong_fmt
        .platforms
        .get_mut("macos-x86_64")
        .unwrap()
        .archive_format = "windows-setup-exe".to_owned();
    let wrong_fmt_bytes = serde_json::to_vec(&wrong_fmt).unwrap();
    assert!(
        parse_and_validate_manifest(&wrong_fmt_bytes, "0.1.38", "macos-x86_64", prefix).is_err()
    );

    // 缺失目标平台必须返回错误。
    let mut missing = manifest;
    missing.platforms.remove("macos-x86_64");
    let missing_bytes = serde_json::to_vec(&missing).unwrap();
    assert!(parse_and_validate_manifest(&missing_bytes, "0.1.38", "macos-x86_64", prefix).is_err());

    // 顶层与资产内未知字段仍必须被 `deny_unknown_fields` 拒绝。
    let mut unknown_top: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    unknown_top["unexpected"] = serde_json::json!(true);
    let unknown_top_bytes = serde_json::to_vec(&unknown_top).unwrap();
    assert!(
        parse_and_validate_manifest(&unknown_top_bytes, "0.1.38", "macos-x86_64", prefix).is_err()
    );

    let mut unknown_asset: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    unknown_asset["platforms"]["macos-x86_64"]["extra"] = serde_json::json!("bad");
    let unknown_asset_bytes = serde_json::to_vec(&unknown_asset).unwrap();
    assert!(
        parse_and_validate_manifest(&unknown_asset_bytes, "0.1.38", "macos-x86_64", prefix)
            .is_err()
    );
}

/// 静态锁死 macOS 打包脚本的双目标映射、架构校验、显式 target 不回退及 inside-out ad-hoc 签名边界。
#[test]
fn macos_dmg_packaging_validates_targets_archs_and_signs_inside_out() {
    let script = include_str!("../../../scripts/package-macos-dmg.sh").replace("\r\n", "\n");
    let code_lines: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let code = code_lines.join("\n");

    assert!(code.contains("aarch64-apple-darwin)"));
    assert!(code.contains("PLATFORM_KEY=\"macos-aarch64\""));
    assert!(code.contains("EXPECTED_ARCH=\"arm64\""));
    assert!(code.contains("x86_64-apple-darwin)"));
    assert!(code.contains("PLATFORM_KEY=\"macos-x86_64\""));
    assert!(code.contains("EXPECTED_ARCH=\"x86_64\""));
    assert!(code.contains("unsupported macOS target triple:"));
    assert!(code.contains(
        "if [[ \"$EXPLICIT_TARGET\" -eq 0 && ! -f \"$RELEASE_DIR/nndesk-desktop\" && -f \"$ROOT/target/release/nndesk-desktop\" ]]; then"
    ));

    assert!(code.contains("lipo -archs \"$bin_path\""));
    assert!(code.contains("verify_binary_arch \"$DESKTOP_BIN\""));
    assert!(code.contains("verify_binary_arch \"$HOST_BIN\""));

    let sign_lines: Vec<&str> = code_lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("codesign ") && line.contains("--sign -"))
        .collect();
    assert_eq!(
        sign_lines,
        vec![
            "codesign --force --sign - \"$APP_DIR/Contents/MacOS/nndesk-host\"",
            "codesign --force --sign - \"$APP_DIR\"",
        ],
        "必须按 inside-out 顺序仅签 host 再签 bundle，且签名命令禁止带 --deep 或 -r"
    );
    for sign_cmd in &sign_lines {
        assert!(!sign_cmd.contains("--deep"));
        assert!(!sign_cmd.contains(" -r ") && !sign_cmd.contains(" -r="));
    }

    let verify_host = code
        .find("codesign --verify --strict \"$APP_DIR/Contents/MacOS/nndesk-host\"")
        .expect("host strict verify");
    let verify_bundle = code
        .find("codesign --verify --deep --strict \"$APP_DIR\"")
        .expect("bundle deep strict verify");
    let sign_bundle = code
        .find("codesign --force --sign - \"$APP_DIR\"")
        .expect("bundle sign");
    assert!(sign_bundle < verify_host && verify_host < verify_bundle);
}

/// 静态锁死 macOS smoke 脚本共用 `verify_app_bundle()` 校验 DMG 与归档双路径，
/// 并强制比对 Bundle ID、最低系统版本与目标单架构。
#[test]
fn macos_dmg_smoke_reuses_verify_app_bundle_for_dmg_and_archive() {
    let script = include_str!("../../../scripts/smoke-macos-dmg.sh").replace("\r\n", "\n");
    let (_, after_fn) = script
        .split_once("verify_app_bundle() {\n")
        .expect("shared verify_app_bundle function");
    let (fn_body, rest) = after_fn
        .split_once("\n}\n")
        .expect("end of verify_app_bundle");

    for required in [
        "CFBundleIdentifier",
        "com.kongweiguang.nndesk",
        "LSMinimumSystemVersion",
        "13.0",
        "lipo -archs",
        "nnDesk",
        "nndesk-host",
        "codesign --verify --strict \"$app/Contents/MacOS/nndesk-host\"",
        "codesign --verify --deep --strict \"$app\"",
        "--version",
    ] {
        assert!(
            fn_body.contains(required),
            "verify_app_bundle missing check: {required}"
        );
    }

    assert!(rest.contains("verify_app_bundle \"$MOUNT/nnDesk.app\""));
    assert!(rest.contains("verify_app_bundle \"$EXTRACT/nnDesk.app\""));
    assert!(script.contains("arm64|x86_64)"));
    assert!(script.contains("*macos-aarch64*)"));
    assert!(script.contains("*macos-x86_64*)"));
}
