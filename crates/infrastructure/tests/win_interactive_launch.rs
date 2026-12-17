//! Windows 交互式登录用户进程启动器与 `.lnk` / 环境块 / 锁屏态纯逻辑回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use nndesk_infrastructure::platform::{
    win_apps::{AppScanDirInputs, decide_app_scan_dirs, decide_user_local_appdata, lnk},
    win_session::{SessionLockState, parse_session_lock_state},
    win_user_process::{self, InteractiveTokenChoice, InteractiveUserContext},
};

type TestResult = Result<(), Box<dyn Error>>;

/// 构造带 LinkInfo 与可选 StringData 的最小 MS-SHLLINK 字节流。
fn build_lnk_with_string_data(
    target: &str,
    working_dir: Option<&str>,
    arguments: Option<&str>,
    unicode: bool,
) -> Vec<u8> {
    let mut flags = 0x2u32;
    if working_dir.is_some() {
        flags |= 0x10;
    }
    if arguments.is_some() {
        flags |= 0x20;
    }
    if unicode {
        flags |= 0x80;
    }
    let mut out = vec![0u8; 0x4C];
    let put = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    put(&mut out, 0, 0x4C);
    put(&mut out, 0x14, flags);
    let header_size = if unicode { 0x24 } else { 0x1C };
    let mut info = vec![0u8; header_size as usize];
    let vol_off = info.len() as u32;
    info.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let base_off = info.len() as u32;
    info.extend_from_slice(target.as_bytes());
    info.push(0);
    let suffix_off = info.len() as u32;
    info.push(0);
    if unicode {
        let push_u16 = |buf: &mut Vec<u8>, s: &str| -> u32 {
            let off = buf.len() as u32;
            s.encode_utf16()
                .chain(std::iter::once(0))
                .for_each(|u| buf.extend_from_slice(&u.to_le_bytes()));
            off
        };
        let (u_base, u_suffix) = (push_u16(&mut info, target), push_u16(&mut info, ""));
        put(&mut info, 28, u_base);
        put(&mut info, 32, u_suffix);
    }
    for (o, v) in [
        (0, info.len() as u32),
        (4, header_size),
        (8, 1),
        (12, vol_off),
        (16, base_off),
        (24, suffix_off),
    ] {
        put(&mut info, o, v);
    }
    out.extend_from_slice(&info);
    let append_string = |buf: &mut Vec<u8>, value: &str| {
        if unicode {
            let units: Vec<u16> = value.encode_utf16().collect();
            buf.extend_from_slice(&(units.len() as u16).to_le_bytes());
            units
                .iter()
                .for_each(|u| buf.extend_from_slice(&u.to_le_bytes()));
        } else {
            buf.extend_from_slice(&(value.len() as u16).to_le_bytes());
            buf.extend_from_slice(value.as_bytes());
        }
    };
    if let Some(dir) = working_dir {
        append_string(&mut out, dir);
    }
    if let Some(args) = arguments {
        append_string(&mut out, args);
    }
    out
}

/// 验证 WTS 锁屏态显式分类：查询失败/字段异常一律 `Unknown`，身份敏感启动必须拿到 `Unlocked`。
#[test]
fn session_lock_unknown_is_never_treated_as_unlocked_for_launch() {
    assert_eq!(parse_session_lock_state(1, 0), SessionLockState::Unlocked);
    assert_eq!(parse_session_lock_state(1, 1), SessionLockState::Locked);
    assert_eq!(parse_session_lock_state(0, 0), SessionLockState::Unknown);
    assert_eq!(parse_session_lock_state(1, 2), SessionLockState::Unknown);

    assert!(
        win_user_process::ensure_session_unlocked_for_launch(SessionLockState::Unlocked).is_ok()
    );
    let locked = win_user_process::ensure_session_unlocked_for_launch(SessionLockState::Locked)
        .expect_err("锁屏态必须拒绝启动");
    assert_eq!(
        locked.kind(),
        win_user_process::UserLaunchErrorKind::DesktopLocked
    );
    let unknown = win_user_process::ensure_session_unlocked_for_launch(SessionLockState::Unknown)
        .expect_err("未知锁屏态必须拒绝启动");
    assert_eq!(
        unknown.kind(),
        win_user_process::UserLaunchErrorKind::SessionLockUnknown
    );
}

/// 验证令牌选择：拆分管理员提升令牌改用同用户同会话受限关联令牌，身份漂移或系统账户拒绝。
#[test]
fn token_selection_prefers_linked_limited_and_rejects_identity_drift() {
    let sid = "S-1-5-21-111-222-333-1001";
    assert_eq!(
        win_user_process::choose_interactive_user_token(
            win_user_process::UserElevationType::Full,
            sid,
            Some(sid),
            Some(2),
            2,
            Some(sid),
        ),
        Ok(InteractiveTokenChoice::UseLinkedLimited)
    );
    assert_eq!(
        win_user_process::choose_interactive_user_token(
            win_user_process::UserElevationType::Limited,
            sid,
            None,
            None,
            2,
            None,
        ),
        Ok(InteractiveTokenChoice::UseDirect)
    );
    assert_eq!(
        win_user_process::choose_interactive_user_token(
            win_user_process::UserElevationType::Default,
            sid,
            None,
            None,
            2,
            None,
        ),
        Ok(InteractiveTokenChoice::UseDirect)
    );

    let missing_linked = win_user_process::choose_interactive_user_token(
        win_user_process::UserElevationType::Full,
        sid,
        None,
        None,
        2,
        None,
    )
    .expect_err("提升令牌缺少关联受限令牌必须拒绝");
    assert_eq!(
        missing_linked.kind(),
        win_user_process::UserLaunchErrorKind::ElevationRequired
    );

    let wrong_session = win_user_process::choose_interactive_user_token(
        win_user_process::UserElevationType::Full,
        sid,
        Some(sid),
        Some(9),
        2,
        None,
    )
    .expect_err("关联令牌会话漂移必须拒绝");
    assert_eq!(
        wrong_session.kind(),
        win_user_process::UserLaunchErrorKind::IdentityMismatch
    );

    let system_sid = win_user_process::choose_interactive_user_token(
        win_user_process::UserElevationType::Default,
        "S-1-5-18",
        None,
        None,
        2,
        None,
    )
    .expect_err("SYSTEM SID 绝不能作为普通交互用户启动");
    assert_eq!(
        system_sid.kind(),
        win_user_process::UserLaunchErrorKind::UserTokenUnavailable
    );

    let expected_mismatch = win_user_process::choose_interactive_user_token(
        win_user_process::UserElevationType::Limited,
        sid,
        None,
        None,
        2,
        Some("S-1-5-21-111-222-333-1002"),
    )
    .expect_err("预期 SID 不一致必须拒绝");
    assert_eq!(
        expected_mismatch.kind(),
        win_user_process::UserLaunchErrorKind::IdentityMismatch
    );
}

/// 验证用户环境块解析/校验：拒绝 `systemprofile` 漂移并正确展开 `%VAR%` 模板。
#[test]
fn user_environment_block_rejects_systemprofile_and_expands_variables() {
    let raw = [
        "USERPROFILE=C:\\Users\\alice\0",
        "APPDATA=C:\\Users\\alice\\AppData\\Roaming\0",
        "LOCALAPPDATA=C:\\Users\\alice\\AppData\\Local\0",
        "TEMP=C:\\Users\\alice\\AppData\\Local\\Temp\0",
        "TMP=C:\\Users\\alice\\AppData\\Local\\Temp\0",
        "USERNAME=alice\0\0",
    ]
    .concat()
    .encode_utf16()
    .collect::<Vec<_>>();
    let env = win_user_process::UserEnvironmentSnapshot::parse_unicode_block(&raw);
    assert_eq!(env.get("userprofile"), Some(r"C:\Users\alice"));
    assert_eq!(
        env.expand_template(r"%USERPROFILE%\AppData\Roaming"),
        r"C:\Users\alice\AppData\Roaming"
    );
    assert_eq!(env.expand_template(r"%UNKNOWN%\x"), r"%UNKNOWN%\x");
    assert!(win_user_process::validate_user_environment(&env).is_ok());

    let bad = win_user_process::UserEnvironmentSnapshot::from_entries(vec![
        (
            "USERPROFILE".to_owned(),
            r"C:\Windows\System32\config\systemprofile".to_owned(),
        ),
        (
            "APPDATA".to_owned(),
            r"C:\Users\alice\AppData\Roaming".to_owned(),
        ),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Users\alice\AppData\Local".to_owned(),
        ),
    ]);
    let err =
        win_user_process::validate_user_environment(&bad).expect_err("必须拒绝 systemprofile");
    assert_eq!(
        err.kind(),
        win_user_process::UserLaunchErrorKind::UserEnvironmentUnavailable
    );

    let missing_appdata = win_user_process::UserEnvironmentSnapshot::from_entries(vec![
        ("USERPROFILE".to_owned(), r"C:\Users\alice".to_owned()),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Users\alice\AppData\Local".to_owned(),
        ),
    ]);
    assert!(win_user_process::validate_user_environment(&missing_appdata).is_err());
}

/// 验证工作目录决议优先级：快捷方式目录 → 可执行文件父目录 → 用户 Profile，绝不落入系统服务目录。
#[test]
fn working_directory_prefers_shortcut_then_executable_parent_then_profile() -> TestResult {
    let env = win_user_process::UserEnvironmentSnapshot::from_entries(vec![
        ("USERPROFILE".to_owned(), r"C:\Users\alice".to_owned()),
        (
            "APPDATA".to_owned(),
            r"C:\Users\alice\AppData\Roaming".to_owned(),
        ),
        (
            "LOCALAPPDATA".to_owned(),
            r"C:\Users\alice\AppData\Local".to_owned(),
        ),
    ]);
    let exe = Path::new(r"C:\Program Files\Demo\demo.exe");
    assert_eq!(
        win_user_process::resolve_user_working_directory(
            Some(Path::new(r"C:\Work\Project")),
            exe,
            &env
        )?,
        PathBuf::from(r"C:\Work\Project")
    );
    assert_eq!(
        win_user_process::resolve_user_working_directory(
            Some(Path::new(r"C:\Windows\System32")),
            exe,
            &env
        )?,
        PathBuf::from(r"C:\Program Files\Demo")
    );
    assert_eq!(
        win_user_process::resolve_user_working_directory(
            None,
            Path::new(r"C:\Windows\System32\notepad.exe"),
            &env
        )?,
        PathBuf::from(r"C:\Users\alice")
    );
    let bad_env = win_user_process::UserEnvironmentSnapshot::from_entries(vec![(
        "USERPROFILE".to_owned(),
        r"C:\Windows\System32\config\systemprofile".to_owned(),
    )]);
    assert!(
        win_user_process::resolve_user_working_directory(
            None,
            Path::new(r"C:\Windows\System32\cmd.exe"),
            &bad_env
        )
        .is_err()
    );
    Ok(())
}

/// 验证命令行/壳层激活参数转义规则继承 `CommandLineToArgvW` 语义。
#[test]
fn command_line_quoting_and_shell_activation_quote_safely() -> TestResult {
    let cmd = nndesk_infrastructure::build_worker_command_line(
        Path::new(r"C:\Program Files\My App\app.exe"),
        &[
            "plain".to_owned(),
            "with space".to_owned(),
            "中文 参数".to_owned(),
            r#"quote"inside"#.to_owned(),
            r"C:\trailing\slash\".to_owned(),
        ],
    )?;
    assert!(cmd.starts_with(r#""C:\Program Files\My App\app.exe""#));
    assert!(cmd.contains(r#""with space""#));
    assert!(cmd.contains(r#""中文 参数""#));
    assert!(cmd.contains(r#""quote\"inside""#));
    let parsed = win_user_process::split_windows_command_line(&cmd);
    assert_eq!(parsed[0], r"C:\Program Files\My App\app.exe");
    assert_eq!(parsed[1], "plain");
    assert_eq!(parsed[2], "with space");
    assert_eq!(parsed[3], "中文 参数");
    assert_eq!(parsed[4], r#"quote"inside"#);
    assert_eq!(parsed[5], r"C:\trailing\slash\");

    let shell_args = win_user_process::build_shell_activation_args(
        r"C:\Apps\Demo App\demo.exe",
        &["arg one".to_owned(), "plain".to_owned()],
        Some(Path::new(r"C:\Work\Dir With Space")),
    );
    assert_eq!(shell_args[3], "start");
    assert_eq!(shell_args[4], "");
    assert!(shell_args.contains(&"/D".to_owned()));
    assert!(shell_args.contains(&r#""C:\Work\Dir With Space""#.to_owned()));
    assert!(shell_args.contains(&r#""C:\Apps\Demo App\demo.exe""#.to_owned()));
    assert!(shell_args.contains(&r#""arg one""#.to_owned()));
    Ok(())
}

/// 验证 `.lnk` 扩展解析能补齐工作目录/参数并支持 Unicode StringData。
#[test]
fn lnk_parser_resolves_target_arguments_and_working_directory() -> TestResult {
    let ansi = build_lnk_with_string_data(
        r"C:\Apps\Demo\demo.exe",
        Some(r"C:\Work\Project"),
        Some(r#"--profile "C:\Users\alice\Profile" -n"#),
        false,
    );
    let parsed = lnk::parse_lnk(&ansi).ok_or("ANSI lnk parse")?;
    assert_eq!(
        parsed.target_path.as_deref(),
        Some(r"C:\Apps\Demo\demo.exe")
    );
    assert_eq!(
        parsed.working_directory.as_deref(),
        Some(r"C:\Work\Project")
    );
    assert_eq!(
        parsed.arguments.as_deref(),
        Some(r#"--profile "C:\Users\alice\Profile" -n"#)
    );

    let unicode = build_lnk_with_string_data(
        r"C:\工具\微信\WeChat.exe",
        Some(r"C:\用户\工作"),
        Some("--name 微信"),
        true,
    );
    let parsed = lnk::parse_lnk(&unicode).ok_or("Unicode lnk parse")?;
    assert_eq!(
        parsed.target_path.as_deref(),
        Some(r"C:\工具\微信\WeChat.exe")
    );
    assert_eq!(parsed.working_directory.as_deref(), Some(r"C:\用户\工作"));
    assert_eq!(parsed.arguments.as_deref(), Some("--name 微信"));

    let temp = tempfile::tempdir()?;
    let file = temp.path().join("demo.lnk");
    fs::write(&file, &ansi)?;
    assert_eq!(
        lnk::read_lnk(&file)
            .and_then(|p| p.working_directory)
            .as_deref(),
        Some(r"C:\Work\Project")
    );
    Ok(())
}

/// 验证 ProfileList 兜底只命中已核实预期用户 SID，绝不漂移到其他本机用户或 SYSTEM 目录。
#[test]
fn catalog_profile_fallback_is_limited_to_expected_user() {
    let pb = PathBuf::from;
    let base = AppScanDirInputs {
        program_data: Some(pb(r"C:\ProgramData")),
        public_dir: Some(pb(r"C:\Users\Public")),
        expected_user_sid: Some("S-1-5-21-100-200-300-1001".to_owned()),
        profile_sid_entries: vec![
            ("S-1-5-21-100-200-300-1002".to_owned(), pb(r"C:\Users\bob")),
            (
                "S-1-5-21-100-200-300-1001".to_owned(),
                pb(r"C:\Users\alice"),
            ),
        ],
        ..Default::default()
    };
    let dirs = decide_app_scan_dirs(&base);
    assert_eq!(
        dirs,
        [
            r"C:\Users\alice\AppData\Roaming\Microsoft\Windows\Start Menu\Programs",
            r"C:\Users\alice\Desktop",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs",
            r"C:\Users\Public\Desktop",
        ]
        .map(pb)
    );
    assert_eq!(
        decide_user_local_appdata(&base),
        Some(pb(r"C:\Users\alice\AppData\Local"))
    );

    let mut unknown_expected = base.clone();
    unknown_expected.expected_user_sid = None;
    let dirs = decide_app_scan_dirs(&unknown_expected);
    assert_eq!(
        dirs,
        [
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs",
            r"C:\Users\Public\Desktop",
        ]
        .map(pb)
    );
    assert_eq!(decide_user_local_appdata(&unknown_expected), None);
}

/// Windows 实际启动探针：以当前交互用户环境块创建子进程并验证其环境变量不是 `systemprofile`。
#[cfg(windows)]
#[test]
fn interactive_launch_probe_child_receives_real_user_environment() -> TestResult {
    if nndesk_infrastructure::platform::win_session::current_process_non_system_user_sid().is_none()
    {
        // 服务/SYSTEM 测试执行环境不满足普通桌面上下文，由服务端真机验证覆盖。
        return Ok(());
    }
    let context = InteractiveUserContext::resolve(None, None)?;
    let temp = tempfile::tempdir()?;
    let script = temp.path().join("probe.cmd");
    let output = temp.path().join("probe.txt");
    let expected_profile = context
        .environment()
        .get("USERPROFILE")
        .ok_or("probe context missing USERPROFILE")?
        .to_owned();
    fs::write(
        &script,
        format!(
            "@echo off\r\necho USERPROFILE=%USERPROFILE%>\"{}\"\r\necho APPDATA=%APPDATA%>>\"{}\"\r\necho LOCALAPPDATA=%LOCALAPPDATA%>>\"{}\"\r\necho TEMP=%TEMP%>>\"{}\"\r\necho TMP=%TMP%>>\"{}\"\r\necho USERNAME=%USERNAME%>>\"{}\"\r\necho CWD=%CD%>>\"{}\"\r\n",
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
        ),
    )?;
    let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
    let args = vec![
        "/d".to_owned(),
        "/c".to_owned(),
        script.to_string_lossy().into_owned(),
    ];
    let launched = context.launch(cmd_exe, &args, Some(temp.path()), true, true)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    while !output.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        output.is_file(),
        "交互用户子进程未在超时内写出环境探针（pid={}）",
        launched.pid()
    );
    let report = fs::read_to_string(&output)?;
    let lower = report.to_ascii_lowercase();
    assert!(
        !lower.contains("systemprofile"),
        "子进程环境落入 systemprofile：{report}"
    );
    assert!(
        report.contains(&format!("USERPROFILE={expected_profile}")),
        "USERPROFILE 未继承真实用户环境：{report}"
    );
    assert!(
        report.to_ascii_lowercase().contains("appdata=c:\\users\\"),
        "APPDATA 未指向真实用户目录：{report}"
    );
    assert!(
        lower.contains(&format!(
            "cwd={}",
            temp.path().to_string_lossy().to_ascii_lowercase()
        )) || report.contains(&format!("CWD={}", temp.path().display())),
        "子进程工作目录未采用显式用户目录：{report}"
    );
    Ok(())
}
