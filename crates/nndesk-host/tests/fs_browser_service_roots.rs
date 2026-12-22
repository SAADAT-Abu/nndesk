//! Windows 服务态文件浏览器根枚举的确定性回归测试（不依赖真实 SCM 或多用户登录）。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use nndesk_host::fs_browser::{
    create_directory_with_guard_blocking, list_directory_with_guard_blocking,
    list_roots_with_guard_blocking,
};
use nndesk_infrastructure::{
    ActiveConsoleUserDirs, ConsoleIdentityProbe, FileSessionTrust, HostFileAccessGuard,
    HostFileAccessPolicy, canonical_compare_key,
};
use nndesk_protocol::{FileBrowserFrame, RemoteFsEntry, RemoteFsEntryKind};

const TEST_SID: &str = "S-1-5-21-111-222-333-1001";
type TestResult = Result<(), Box<dyn Error>>;

/// 构造带确定性会话身份的完整目录快照，避免新增字段在测试中被隐式遗漏。
fn console_dirs(profile: PathBuf) -> ActiveConsoleUserDirs {
    ActiveConsoleUserDirs {
        session_id: Some(1),
        user_sid: Some(TEST_SID.to_owned()),
        profile: Some(profile),
        desktop: None,
        downloads: None,
        documents: None,
        pictures: None,
        videos: None,
        music: None,
    }
}

/// 返回始终有效的活体身份探针，测试可在此后替换为序列探针模拟枚举中途漂移。
fn fixed_identity_probe() -> ConsoleIdentityProbe {
    Arc::new(|| Some((1, TEST_SID.to_owned())))
}

/// 构造显式允许根的受限 Guard；快照只提供展示候选，不会擅自扩展允许根。
fn restricted_guard(
    allowed_roots: Vec<PathBuf>,
    user_dirs: ActiveConsoleUserDirs,
) -> HostFileAccessGuard {
    HostFileAccessGuard::with_policy(HostFileAccessPolicy {
        forbidden_roots: Vec::new(),
        allowed_roots: Some(allowed_roots),
        session_trust: FileSessionTrust::TrustedOwner,
        allow_assist_file_transfer: true,
    })
    .with_system_user_dirs(user_dirs)
    .with_console_identity_probe(fixed_identity_probe())
}

/// 拆出根列表或目录列表的条目和错误，其他协议帧直接判定为测试失败。
fn into_listing(frame: FileBrowserFrame) -> (Vec<RemoteFsEntry>, Option<String>) {
    match frame {
        FileBrowserFrame::DirListing { entries, error, .. } => (entries, error),
        other => panic!("expected DirListing, got {other:?}"),
    }
}

/// 服务态快捷目录全部越界时，仍展示已授权存在的 Profile/Public，且 canonical 去重、无盘符和扩展前缀。
#[test]
fn service_roots_fall_back_to_authorized_profile_and_public() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let public = temp.path().join("Public");
    let outside = temp.path().join("redirected");
    fs::create_dir_all(&profile)?;
    fs::create_dir_all(&public)?;
    let outside_dirs: Vec<_> = [
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Videos",
        "Music",
    ]
    .into_iter()
    .map(|name| outside.join(name))
    .collect();
    for dir in &outside_dirs {
        fs::create_dir_all(dir)?;
    }

    let mut user_dirs = console_dirs(profile.clone());
    user_dirs.desktop = Some(outside_dirs[0].clone());
    user_dirs.documents = Some(outside_dirs[1].clone());
    user_dirs.downloads = Some(outside_dirs[2].clone());
    user_dirs.pictures = Some(outside_dirs[3].clone());
    user_dirs.videos = Some(outside_dirs[4].clone());
    user_dirs.music = Some(outside_dirs[5].clone());

    let canonical_profile = fs::canonicalize(&profile)?;
    let canonical_public = fs::canonicalize(&public)?;
    #[cfg(windows)]
    let allowed = vec![
        canonical_profile.clone(),
        canonical_public.clone(),
        canonical_profile.clone(),
        PathBuf::from(canonical_profile.to_string_lossy().to_uppercase()),
    ];
    #[cfg(not(windows))]
    let allowed = vec![
        canonical_profile.clone(),
        canonical_public.clone(),
        canonical_profile.clone(),
    ];
    let guard = restricted_guard(allowed, user_dirs);
    let (entries, error) = into_listing(list_roots_with_guard_blocking(Some(&guard)));

    assert_eq!(error, None);
    assert_eq!(entries.len(), 2, "应按 canonical 路径大小写不敏感去重");
    assert_eq!(entries[0].name, "Home");
    assert_eq!(entries[1].name, "Public");
    assert_eq!(
        canonical_compare_key(Path::new(&entries[0].path)),
        canonical_compare_key(&canonical_profile)
    );
    assert_eq!(
        canonical_compare_key(Path::new(&entries[1].path)),
        canonical_compare_key(&canonical_public)
    );
    assert!(
        entries.iter().all(|entry| {
            entry.kind == RemoteFsEntryKind::Directory && !entry.path.starts_with(r"\\?\")
        }),
        "服务态不得返回盘符或 Windows 扩展前缀：{entries:?}"
    );
    Ok(())
}

/// 快照 Profile 含冗余 `.` 路径别名时，仍须经 Guard 授权规范化后准确标为用户主目录。
#[test]
fn service_roots_recognize_profile_through_dot_path_alias() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    fs::create_dir_all(&profile)?;
    let raw_profile = profile.join(".");
    let canonical_profile = fs::canonicalize(&profile)?;
    let guard = restricted_guard(vec![canonical_profile.clone()], console_dirs(raw_profile));

    let (entries, error) = into_listing(list_roots_with_guard_blocking(Some(&guard)));
    assert_eq!(error, None);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "Home");
    assert_eq!(
        canonical_compare_key(Path::new(&entries[0].path)),
        canonical_compare_key(&canonical_profile)
    );
    Ok(())
}

/// 快照中的真实图片/视频目录正常展示；即使磁盘存在 Music 目录，缺失快照字段也绝不臆造。
#[test]
fn service_roots_use_only_real_known_folder_snapshot_fields() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let pictures = profile.join("Pictures");
    let videos = profile.join("Videos");
    let unreported_music = profile.join("Music");
    for dir in [&profile, &pictures, &videos, &unreported_music] {
        fs::create_dir_all(dir)?;
    }
    let mut user_dirs = console_dirs(profile.clone());
    user_dirs.pictures = Some(pictures);
    user_dirs.videos = Some(videos);
    user_dirs.music = None;
    let guard = restricted_guard(vec![fs::canonicalize(&profile)?], user_dirs);

    let (entries, error) = into_listing(list_roots_with_guard_blocking(Some(&guard)));
    assert_eq!(error, None);
    let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["Pictures", "Videos", "Home"]);
    assert!(!names.contains(&"Music"));
    assert!(entries.iter().all(|entry| !entry.path.starts_with(r"\\?\")));
    Ok(())
}

/// 所有允许根均不存在时返回明确错误且零文件系统副作用，绝不创建目录或返回空成功。
#[test]
fn service_roots_missing_everything_returns_error_without_creating_dirs() -> TestResult {
    let temp = tempfile::tempdir()?;
    let missing_profile = temp.path().join("missing-profile");
    let missing_public = temp.path().join("missing-public");
    let missing_downloads = missing_profile.join("Downloads");
    let mut user_dirs = console_dirs(missing_profile.clone());
    user_dirs.downloads = Some(missing_downloads.clone());
    let guard = restricted_guard(
        vec![missing_profile.clone(), missing_public.clone()],
        user_dirs,
    );

    let (entries, error) = into_listing(list_roots_with_guard_blocking(Some(&guard)));
    assert!(entries.is_empty());
    assert!(error.is_some_and(|message| message.contains("authorized root directory")));
    assert!(!missing_profile.exists());
    assert!(!missing_public.exists());
    assert!(!missing_downloads.exists());
    Ok(())
}

/// 枚举中途身份变为未知时立即整次中止，绝不返回已经拼装的旧用户部分条目。
#[test]
fn service_roots_identity_change_mid_enumeration_aborts_entire_listing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let desktop = profile.join("Desktop");
    let documents = profile.join("Documents");
    for dir in [&profile, &desktop, &documents] {
        fs::create_dir_all(dir)?;
    }
    let mut user_dirs = console_dirs(profile.clone());
    user_dirs.desktop = Some(desktop);
    user_dirs.documents = Some(documents);

    // 第 1 次是根枚举前置校验，第 2 次解析 Profile 授权规范化键，第 3 次允许桌面进入已收集条目，
    // 第 4 次在 Documents 阶段模拟用户注销。
    let calls = Arc::new(AtomicUsize::new(0));
    let probe_calls = Arc::clone(&calls);
    let probe: ConsoleIdentityProbe = Arc::new(move || {
        let call = probe_calls.fetch_add(1, Ordering::SeqCst) + 1;
        (call < 4).then(|| (1, TEST_SID.to_owned()))
    });
    let guard = restricted_guard(vec![fs::canonicalize(&profile)?], user_dirs)
        .with_console_identity_probe(probe);
    let (entries, error) = into_listing(list_roots_with_guard_blocking(Some(&guard)));

    assert!(entries.is_empty(), "不得返回部分旧用户条目：{entries:?}");
    let message = error.expect("身份漂移必须返回错误");
    assert!(message.contains("user switched or signed out"));
    assert!(!message.contains("file_access_identity"));
    assert!(!message.contains("S-1-"));
    assert!(calls.load(Ordering::SeqCst) >= 4);
    Ok(())
}

/// 新建目录也必须在探测父目录前验证身份，错误文案不得暴露内部 action。
#[test]
fn create_directory_verifies_identity_before_parent_io() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    fs::create_dir_all(&profile)?;
    let missing_parent = profile.join("missing");
    let probe: ConsoleIdentityProbe = Arc::new(|| None);
    let guard = restricted_guard(vec![fs::canonicalize(&profile)?], console_dirs(profile))
        .with_console_identity_probe(probe);

    let frame = create_directory_with_guard_blocking(
        &missing_parent.to_string_lossy(),
        "child",
        Some(&guard),
    );
    match frame {
        FileBrowserFrame::OpResult { ok, error, .. } => {
            assert!(!ok);
            let message = error.expect("身份失效必须返回错误");
            assert!(message.contains("user switched or signed out"));
            assert!(!message.contains("The target parent directory does not exist"));
            assert!(!message.contains("file_access_identity"));
        }
        other => panic!("expected OpResult, got {other:?}"),
    }
    assert!(!missing_parent.exists());
    Ok(())
}

/// 普通空子目录仍是空成功，不能与 ListRoots 的空授权结果错误语义混淆。
#[test]
fn ordinary_empty_directory_remains_empty_success() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let empty = profile.join("empty");
    fs::create_dir_all(&empty)?;
    let guard = restricted_guard(vec![fs::canonicalize(&profile)?], console_dirs(profile));

    let (entries, error) = into_listing(list_directory_with_guard_blocking(
        &empty.to_string_lossy(),
        Some(&guard),
    ));
    assert!(entries.is_empty());
    assert_eq!(error, None);
    Ok(())
}

/// 即使测试 Guard 误配盘符根，服务受限态也不枚举 C:/D:，也不把盘符根作为目录入口返回。
#[cfg(windows)]
#[test]
fn service_roots_never_enumerate_misconfigured_drive_roots() -> TestResult {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    fs::create_dir_all(&profile)?;
    let canonical_profile = fs::canonicalize(&profile)?;
    let guard = restricted_guard(
        vec![
            canonical_profile.clone(),
            PathBuf::from(r"C:\"),
            PathBuf::from(r"D:\"),
        ],
        console_dirs(profile),
    );

    let (entries, error) = into_listing(list_roots_with_guard_blocking(Some(&guard)));
    assert_eq!(error, None);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        canonical_compare_key(Path::new(&entries[0].path)),
        canonical_compare_key(&canonical_profile)
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry.kind != RemoteFsEntryKind::Drive)
    );
    Ok(())
}
