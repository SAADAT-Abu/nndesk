//! Windows 交互式登录用户进程启动器与 `.lnk` / 环境块 / 锁屏态纯逻辑回归测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};
// 探测时限与交互上下文只在 Windows 用例里使用，其他平台不引入以免 unused import。
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use nndesk_infrastructure::platform::win_user_process::InteractiveUserContext;
use nndesk_infrastructure::platform::{
    win_apps::{AppScanDirInputs, decide_app_scan_dirs, decide_user_local_appdata, lnk},
    win_session::{SessionLockState, parse_session_lock_state},
    win_user_process::{self, InteractiveTokenChoice},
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
///
/// 关键回归：Windows SDK `WTS_SESSIONSTATE_LOCK = 0`（已锁定）、`WTS_SESSIONSTATE_UNLOCK = 1`（已解锁），
/// 两者语义与数值方向完全相反——写反会让解锁的桌面被当成锁屏而拒绝启动一切用户应用。
#[test]
fn session_lock_unknown_is_never_treated_as_unlocked_for_launch() {
    assert_eq!(parse_session_lock_state(1, 0), SessionLockState::Locked);
    assert_eq!(parse_session_lock_state(1, 1), SessionLockState::Unlocked);
    assert_eq!(parse_session_lock_state(0, 0), SessionLockState::Unknown);
    assert_eq!(parse_session_lock_state(0, 1), SessionLockState::Unknown);
    assert_eq!(parse_session_lock_state(1, 2), SessionLockState::Unknown);
    // `WTS_SESSIONSTATE_UNKNOWN`（`0xFFFFFFFF`）必须保持 Unknown，绝不能被当成任何一种确定态。
    assert_eq!(parse_session_lock_state(1, -1), SessionLockState::Unknown);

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

    // 提升类型不可读时必须 fail-closed，绝不允许“无法排除高完整性身份”却直接启动。
    let unknown_elevation = win_user_process::choose_interactive_user_token(
        win_user_process::UserElevationType::Unknown,
        sid,
        None,
        None,
        2,
        None,
    )
    .expect_err("未知提升类型必须 fail-closed");
    assert_eq!(
        unknown_elevation.kind(),
        win_user_process::UserLaunchErrorKind::ElevationUnknown
    );

    // Entra ID 用户 SID 必须与本地账户一样被接受，否则身份校验会与 Profile 兜底给出相反结论。
    assert!(win_user_process::is_interactive_user_sid(
        "S-1-12-1-24819283-99182736-11223344-1001"
    ));
    assert!(!win_user_process::is_interactive_user_sid("S-1-5-18"));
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

/// 验证工作目录决议优先级：快捷方式目录 → 可执行文件父目录 → 用户 Profile，绝不落入系统服务目录；
/// 同时验证过期 `Start in`（不存在/相对路径）不会让一个完好的可执行文件启动失败。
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
    let temp = tempfile::tempdir()?;
    let live_dir = temp.path().join("工作 Project");
    fs::create_dir_all(&live_dir)?;
    let exe = temp.path().join("Demo App").join("demo.exe");
    fs::create_dir_all(exe.parent().ok_or("exe parent")?)?;

    assert_eq!(
        win_user_process::resolve_user_working_directory(Some(&live_dir), &exe, &env)?,
        live_dir
    );
    // 过期快捷方式目录（磁盘上不存在）必须回退到可执行文件父目录，而不是让进程创建失败。
    assert_eq!(
        win_user_process::resolve_user_working_directory(
            Some(Path::new(r"C:\Removed\Old Start In")),
            &exe,
            &env
        )?,
        temp.path().join("Demo App")
    );
    // 相对路径的工作目录同样不可信：`CreateProcessAsUserW` 会相对服务工作目录解析它。
    assert_eq!(
        win_user_process::resolve_user_working_directory(
            Some(Path::new("relative dir")),
            &exe,
            &env
        )?,
        temp.path().join("Demo App")
    );
    assert_eq!(
        win_user_process::resolve_user_working_directory(
            Some(Path::new(r"C:\Windows\System32")),
            &exe,
            &env
        )?,
        temp.path().join("Demo App")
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

/// 验证命令行/壳层激活转义规则：CRT 参数按 `CommandLineToArgvW` 语义转义，
/// 而 `cmd.exe /c` 尾部保持解释器原始文本（绝不出现 `\"` 双重转义）。
#[test]
fn command_line_quoting_and_shell_activation_quote_safely() -> TestResult {
    let args = vec![
        "plain".to_owned(),
        "with space".to_owned(),
        "中文 参数".to_owned(),
        r#"quote"inside"#.to_owned(),
        r"C:\trailing\slash\".to_owned(),
    ];
    let cmd = nndesk_infrastructure::build_worker_command_line(
        Path::new(r"C:\Program Files\My App\app.exe"),
        &args,
    )?;
    assert!(cmd.starts_with(r#""C:\Program Files\My App\app.exe""#));
    assert!(cmd.contains(r#""with space""#));
    assert!(cmd.contains(r#""中文 参数""#));
    assert!(cmd.contains(r#""quote\"inside""#));

    // 参数片段解析必须以占位可执行文件 token 前缀解析后丢弃 argv[0]，否则首个参数会被按 argv[0] 规则拆坏。
    let fragment = r#""first arg" "C:\Program Files\x.exe" plain"#;
    assert_eq!(
        win_user_process::split_windows_command_line(fragment),
        vec![
            "first arg".to_owned(),
            r"C:\Program Files\x.exe".to_owned(),
            "plain".to_owned()
        ]
    );
    // 完整命令行同样解析为「可执行文件 + 参数」，证明两套转义规则互不污染。
    let parsed = win_user_process::split_windows_command_line(&cmd);
    assert_eq!(
        parsed.first().map(String::as_str),
        Some(r"C:\Program Files\My App\app.exe")
    );
    assert_eq!(&parsed[1..], args.as_slice());

    let command_line = win_user_process::build_shell_activation_command_line(
        r"C:\Windows\System32\cmd.exe",
        r"C:\My Apps\Demo.lnk",
        &["arg one".to_owned(), "plain".to_owned()],
        Some(Path::new(r"C:\Work\Dir With Space")),
    )?;
    // `/c` 尾部由命令解释器自行解析：只能是原始引号，出现 `\"` 就说明又走了 CRT 转义。
    assert!(
        !command_line.contains(r#"\""#),
        "实际命令行：{command_line}"
    );
    let expected = format!(
        r#""{}" /d /s /c "start "" /D "{}" "{}" "arg one" plain""#,
        r"C:\Windows\System32\cmd.exe", r"C:\Work\Dir With Space", r"C:\My Apps\Demo.lnk",
    );
    assert_eq!(command_line, expected);
    let tail = command_line
        .split_once(" /d /s /c ")
        .map(|(_, tail)| tail)
        .ok_or("缺少 /c 尾部")?;
    assert!(
        tail.starts_with('"') && tail.ends_with('"'),
        "`/s` 需要最外层成对引号才能精确剥离：{tail}"
    );
    assert_eq!(
        &tail[1..tail.len() - 1],
        r#"start "" /D "C:\Work\Dir With Space" "C:\My Apps\Demo.lnk" "arg one" plain"#
    );
    // `cmd.exe` 开关绝不能多余加引号，否则子进程会把 `"/c"` 当成命令字面量而不是开关。
    assert!(command_line.contains(" /c "), "实际命令行：{command_line}");

    // 命令解释器无法安全表达的字符必须拒绝，绝不能拼出“看似正确、实际指向别处”的目标。
    for bad_target in [
        r#"C:\Apps\bad"quote.lnk"#,
        r"C:\Apps\%TEMP%\x.lnk",
        "C:\\Apps\\line\nbreak.lnk",
    ] {
        assert!(
            win_user_process::build_shell_activation_command_line(
                r"C:\Windows\System32\cmd.exe",
                bad_target,
                &[],
                None,
            )
            .is_err(),
            "必须拒绝含引号/百分号/控制符的目标：{bad_target}"
        );
    }

    // 绝对路径必须按 Windows 规则判定，不能因 CI 宿主是 Linux/macOS 而误拒或误收。
    for bad_comspec in [
        "",
        "cmd.exe",
        r"C:Windows\System32\cmd.exe",
        r"C:foo",
        r"\Windows\System32\cmd.exe",
        r"\\server",
    ] {
        assert!(
            win_user_process::build_shell_activation_command_line(
                bad_comspec,
                r"C:\My Apps\Demo.lnk",
                &[],
                None,
            )
            .is_err(),
            "必须拒绝非 Windows 绝对路径的 ComSpec：{bad_comspec}"
        );
    }
    for valid_comspec in [r"C:\foo", r"\\server\share\cmd.exe"] {
        assert!(
            win_user_process::build_shell_activation_command_line(
                valid_comspec,
                r"C:\My Apps\Demo.lnk",
                &[],
                None,
            )
            .is_ok(),
            "Windows 绝对路径必须保持可接受：{valid_comspec}"
        );
    }
    Ok(())
}

/// 验证纯 Rust 解析器与公开入口共同覆盖 CRT 引号、反斜杠、Unicode 和空参数规则。
///
/// Windows 上 `split_windows_command_line` 走真实 `CommandLineToArgvW`，因此同一组断言也直接交叉验证两种实现；
/// 非 Windows 上则锁定公开入口不得退化为空白分割。
#[test]
fn windows_command_line_parser_matches_crt_argument_rules() {
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        (" \t ", &[]),
        ("\"\"", &[""]),
        ("\"\"\"\"", &["\""]),
        (
            r#""first arg" "C:\Program Files\x.exe" plain"#,
            &["first arg", r"C:\Program Files\x.exe", "plain"],
        ),
        (r#""中文 参数" 测试"#, &["中文 参数", "测试"]),
        (r"\\server\share\x.exe", &[r"\\server\share\x.exe"]),
        (r#""quote\"inside" plain"#, &[r#"quote"inside"#, "plain"]),
        (r#""a""b" plain"#, &[r#"a"b plain"#]),
        (r#""a\\\"b""#, &[r#"a\"b"#]),
        (r#""C:\trailing\\""#, &[r#"C:\trailing\"#]),
        (r#"C:\plain\"#, &[r#"C:\plain\"#]),
        ("\"\" \"x\" \"\"", &["", "x", ""]),
        (" \t\"first arg\" \t", &["first arg"]),
        ("\"unterminated ", &["unterminated "]),
        ("\u{3000}", &["\u{3000}"]),
        ("one\ntwo", &["one\ntwo"]),
    ];

    for &(command_line, expected) in cases {
        let expected: Vec<String> = expected.iter().map(|value| (*value).to_owned()).collect();
        assert_eq!(
            win_user_process::parse_windows_command_line_args(command_line),
            expected,
            "纯 Rust CRT 解析失败：{command_line}"
        );
        assert_eq!(
            win_user_process::split_windows_command_line(command_line),
            expected,
            "公开命令行解析入口与 CRT 预期不一致：{command_line}"
        );
    }

    #[cfg(windows)]
    {
        // 穷举短命令行可覆盖引号与反斜杠组合的状态边界，避免手选样例遗漏 parity 漂移。
        let alphabet = ['a', ' ', '\t', '"', '\\'];
        for len in 0..=5u32 {
            for mut case in 0..alphabet.len().pow(len) {
                let mut command_line = String::with_capacity(len as usize);
                for _ in 0..len {
                    let digit = case % alphabet.len();
                    case /= alphabet.len();
                    command_line.push(alphabet[digit]);
                }
                assert_eq!(
                    win_user_process::parse_windows_command_line_args(&command_line),
                    win_user_process::split_windows_command_line(&command_line),
                    "纯 Rust 解析器与 CommandLineToArgvW 不一致：{command_line:?}"
                );
            }
        }
    }
}

/// 真机回归：带空格与 Unicode 的工作目录 + 带空格/元字符参数必须真正被命令解释器正确执行。
///
/// 验证方式：用 `cmd.exe /d /s /c start` 实际拉起一个新的 `cmd.exe`，
/// 由它把标记文件写进 `/D` 指定的工作目录（相对路径）——只有最终命令行被正确解析才会出现。
#[cfg(windows)]
#[test]
fn shell_activation_runs_target_in_dir_with_spaces_and_unicode() -> TestResult {
    if nndesk_infrastructure::platform::win_session::current_process_non_system_user_sid().is_none()
    {
        // 服务/SYSTEM 测试执行环境没有交互桌面上下文，由服务端真机验证覆盖。
        return Ok(());
    }
    let context = InteractiveUserContext::resolve(None, None)?;
    let temp = tempfile::tempdir()?;
    let work_dir = temp.path().join("工作 目录 With Space");
    fs::create_dir_all(&work_dir)?;
    let comspec = context
        .environment()
        .get("ComSpec")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(r"C:\Windows\System32\cmd.exe")
        .to_owned();

    // 参数自身含空格与 `>`：只有参数边界保持完整，新 cmd 才会把它当作重定向命令。
    let args = vec!["/c".to_owned(), "> marker.txt echo ok".to_owned()];
    let launched = context.launch_shell_activation(&comspec, &args, Some(&work_dir))?;

    let marker = work_dir.join("marker.txt");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        marker.is_file(),
        "壳层激活未能把标记文件写进 /D 工作目录（cmd pid={}）",
        launched.pid()
    );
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
