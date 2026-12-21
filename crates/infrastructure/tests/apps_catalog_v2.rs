//! 应用目录 V2（Windows `LocalSystem` 路径防落入 `systemprofile`、`.lnk` 目标解析、运行进程与窗口匹配、
//! macOS `InfoPlist.strings`/`InfoPlist.loctable` 英文名解析与运行态匹配）外置集成测试。
//!
//! 全部测试仅使用 `tempfile::tempdir()` 与构造假数据，绝不依赖宿主真实已安装应用或桌面窗口状态。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use nndesk_application::ports::system::{InstalledAppDescriptor, SleepInhibitPort};
use nndesk_infrastructure::platform::{
    mac_power::{self, app_names, app_running, apps},
    win_apps::{
        AppCatalogEntryV2Info, AppScanDirInputs, MAX_WINDOW_TITLES_PER_APP, WinProcessInfo,
        WinRunningSnapshot, WinWindowInfo, build_windows_v2_entries, decide_app_scan_dirs,
        decide_user_local_appdata, discover_apps_from_dirs, infer_windows_english_name,
        is_real_user_profile_sid, is_system_profile_path, lnk, match_windows_running_app,
        normalize_win_path,
    },
    win_session::ActiveConsoleUserDirs,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 构造最小 MS-SHLLINK 字节流（支持可选 IDList 与 ANSI/Unicode `LinkInfo`），用于离线单测 `.lnk` 解析。
fn build_synthetic_lnk(
    base_path: &str,
    suffix: &str,
    with_id_list: bool,
    unicode: bool,
) -> Vec<u8> {
    let mut out = vec![0u8; 0x4C];
    let put = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    put(&mut out, 0, 0x4C);
    put(&mut out, 0x14, 0x2 | u32::from(with_id_list));
    if with_id_list {
        out.extend_from_slice(&[0x04, 0x00, 0x02, 0x00, 0x00, 0x00]);
    }
    let header_size: u32 = if unicode { 0x24 } else { 0x1C };
    let mut info = vec![0u8; header_size as usize];
    let vol_off = info.len() as u32;
    info.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let base_off = info.len() as u32;
    info.extend_from_slice(base_path.as_bytes());
    info.push(0);
    let suffix_off = info.len() as u32;
    info.extend_from_slice(suffix.as_bytes());
    info.push(0);
    if unicode {
        let push_u16 = |buf: &mut Vec<u8>, s: &str| -> u32 {
            let off = buf.len() as u32;
            s.encode_utf16()
                .chain(std::iter::once(0))
                .for_each(|u| buf.extend_from_slice(&u.to_le_bytes()));
            off
        };
        let (u_base, u_suffix) = (push_u16(&mut info, base_path), push_u16(&mut info, suffix));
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
    out
}

/// 构造最小 `bplist00` 二进制流：顶层为语言到键值字典的嵌套结构。
fn build_synthetic_bplist(entries: &[(&str, Vec<(&str, &str)>)]) -> Vec<u8> {
    let mut buf = b"bplist00".to_vec();
    let mut offsets: Vec<usize> = Vec::new();
    let push_ascii = |buf: &mut Vec<u8>, offsets: &mut Vec<usize>, text: &str| -> u8 {
        let id = offsets.len() as u8;
        offsets.push(buf.len());
        if text.len() < 15 {
            buf.push(0x50 | (text.len() as u8));
        } else {
            buf.extend_from_slice(&[0x5F, 0x10, text.len() as u8]);
        }
        buf.extend_from_slice(text.as_bytes());
        id
    };
    let push_dict = |buf: &mut Vec<u8>, offsets: &mut Vec<usize>, pairs: &[(u8, u8)]| -> u8 {
        let id = offsets.len() as u8;
        offsets.push(buf.len());
        buf.push(0xD0 | (pairs.len() as u8));
        pairs.iter().for_each(|(k, _)| buf.push(*k));
        pairs.iter().for_each(|(_, v)| buf.push(*v));
        id
    };
    let top_pairs: Vec<(u8, u8)> = entries
        .iter()
        .map(|(lang, kvs)| {
            let l_id = push_ascii(&mut buf, &mut offsets, lang);
            let child: Vec<(u8, u8)> = kvs
                .iter()
                .map(|(k, v)| {
                    (
                        push_ascii(&mut buf, &mut offsets, k),
                        push_ascii(&mut buf, &mut offsets, v),
                    )
                })
                .collect();
            (l_id, push_dict(&mut buf, &mut offsets, &child))
        })
        .collect();
    let top_object = push_dict(&mut buf, &mut offsets, &top_pairs) as u64;
    let table_offset = buf.len() as u64;
    offsets
        .iter()
        .for_each(|off| buf.extend_from_slice(&(*off as u16).to_be_bytes()));
    let mut trailer = [0u8; 32];
    (trailer[6], trailer[7]) = (2, 1);
    trailer[8..16].copy_from_slice(&(offsets.len() as u64).to_be_bytes());
    trailer[16..24].copy_from_slice(&top_object.to_be_bytes());
    trailer[24..32].copy_from_slice(&table_offset.to_be_bytes());
    buf.extend_from_slice(&trailer);
    buf
}

/// 验证 `LocalSystem` 服务路径决策：优先活动控制台用户，绝不落入 `systemprofile`，无令牌时回退 SID+Public。
#[test]
fn windows_scan_dirs_reject_systemprofile_and_prefer_active_console_user() {
    let (a, b) = (
        r"C:\Windows\System32\config\systemprofile\AppData\Roaming",
        "C:/WINDOWS/System32/config/SystemProfile",
    );
    assert!(is_system_profile_path(Path::new(a)) && is_system_profile_path(Path::new(b)));
    assert!(!is_system_profile_path(Path::new(
        r"C:\Users\alice\Desktop"
    )));
    assert!(is_real_user_profile_sid(
        "S-1-5-21-3623811015-3361044348-30300820-1001"
    ));
    // Entra ID 云账户必须与本地账户一致地进入 Profile 兜底，否则 SID 谓词会互相矛盾。
    assert!(is_real_user_profile_sid(
        "S-1-12-1-24819283-99182736-11223344-1001"
    ));
    for sid in ["S-1-5-18", "S-1-5-19", "S-1-5-20"] {
        assert!(!is_real_user_profile_sid(sid));
    }

    let pb = PathBuf::from;
    let sys_roam = pb(r"C:\Windows\System32\config\systemprofile\AppData\Roaming");
    let sys_local = pb(r"C:\Windows\System32\config\systemprofile\AppData\Local");
    let sys_desk = pb(r"C:\Windows\System32\config\systemprofile\Desktop");

    let inputs = AppScanDirInputs {
        program_data: Some(pb(r"C:\ProgramData")),
        public_dir: Some(pb(r"C:\Users\Public")),
        console_user: Some(ActiveConsoleUserDirs {
            session_id: None,
            user_sid: None,
            profile: Some(pb(r"C:\Users\alice")),
            desktop: Some(pb(r"C:\Users\alice\Desktop")),
            downloads: None,
            documents: None,
            pictures: None,
            videos: None,
            music: None,
        }),
        process_appdata: Some(sys_roam),
        process_local_appdata: Some(sys_local),
        process_desktop: Some(sys_desk),
        expected_user_sid: Some("S-1-5-21-100-200-300-1001".to_owned()),
        profile_sid_entries: vec![
            ("S-1-5-21-1-2-3-1002".to_owned(), pb(r"C:\Users\bob")),
            (
                "S-1-5-21-100-200-300-1001".to_owned(),
                pb(r"C:\Users\alice"),
            ),
        ],
    };
    let dirs = decide_app_scan_dirs(&inputs);
    assert!(dirs.iter().all(|d| !is_system_profile_path(d)));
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
        decide_user_local_appdata(&inputs),
        Some(pb(r"C:\Users\alice\AppData\Local"))
    );

    let fallback = AppScanDirInputs {
        console_user: None,
        profile_sid_entries: vec![
            (
                "S-1-5-18".to_owned(),
                pb(r"C:\Windows\System32\config\systemprofile"),
            ),
            ("S-1-5-21-100-200-300-1001".to_owned(), pb(r"C:\Users\kong")),
        ],
        ..inputs
    };
    let fb_dirs = decide_app_scan_dirs(&fallback);
    assert!(fb_dirs.iter().all(|d| !is_system_profile_path(d)));
    assert_eq!(
        fb_dirs,
        [
            r"C:\Users\kong\AppData\Roaming\Microsoft\Windows\Start Menu\Programs",
            r"C:\Users\kong\Desktop",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs",
            r"C:\Users\Public\Desktop",
        ]
        .map(pb)
    );
    assert_eq!(
        decide_user_local_appdata(&fallback),
        Some(pb(r"C:\Users\kong\AppData\Local"))
    );
}

/// 验证 MS-SHLLINK `.lnk` 目标路径解析（ANSI、Unicode、含 IDList 与非法数据拒绝）。
#[test]
fn windows_lnk_parser_extracts_target_path_and_rejects_corrupt_bytes() {
    let ansi = build_synthetic_lnk(r"C:\Program Files\WeChat\WeChat.exe", "", false, false);
    assert_eq!(
        lnk::parse_lnk_target_path(&ansi).as_deref(),
        Some(r"C:\Program Files\WeChat\WeChat.exe")
    );
    let unicode = build_synthetic_lnk(r"C:\工具\微信\", "WeChat.exe", true, true);
    assert_eq!(
        lnk::parse_lnk_target_path(&unicode).as_deref(),
        Some(r"C:\工具\微信\WeChat.exe")
    );
    assert_eq!(lnk::parse_lnk_target_path(b"not-a-lnk"), None);
    let mut no_info = vec![0u8; 0x50];
    no_info[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
    assert_eq!(lnk::parse_lnk_target_path(&no_info), None);
}

/// 验证 Windows 运行进程与可见窗口匹配纯逻辑及完整 V2 组装（含英文名推断、跨渠道防误判与标题上限）。
#[test]
fn windows_running_match_and_v2_assembly() -> TestResult {
    assert_eq!(
        normalize_win_path(r" \\?\C:/Program Files/WeChat/WeChat.exe "),
        r"c:\program files\wechat\wechat.exe"
    );
    let wechat_exe = r"C:\Program Files\Tencent\WeChat\WeChat.exe";
    let win = |pid, title: &str, path: &str| WinWindowInfo {
        pid,
        title: title.to_owned(),
        image_path: path.to_owned(),
    };
    let proc = |pid, path: &str| WinProcessInfo {
        pid,
        image_path: path.to_owned(),
    };
    let mut windows = vec![
        win(101, "  微信  ", wechat_exe),
        win(101, "微信", wechat_exe),
        win(
            202,
            "无标题 - 记事本",
            r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11\Notepad\Notepad.exe",
        ),
        win(
            303,
            "Google Chrome",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ),
    ];
    for idx in 0..12 {
        windows.push(win(404, &format!("Window {idx}"), r"C:\Apps\Many\many.exe"));
    }
    let snapshot = WinRunningSnapshot {
        processes: vec![
            proc(101, wechat_exe),
            proc(505, r"C:\Apps\TrayOnly\tray.exe"),
            proc(606, r"C:\Users\alice\AppData\Local\Discord\Update.exe"),
        ],
        windows,
    };

    let check_match =
        |exe: &str, target: Option<&str>| match_windows_running_app(exe, target, &snapshot);
    assert_eq!(
        check_match(r"C:\Users\alice\Desktop\微信.lnk", Some(wechat_exe)),
        (true, vec!["微信".to_owned()])
    );
    assert_eq!(
        check_match(r"C:\Apps\TrayOnly\tray.exe", None),
        (true, Vec::new())
    );
    assert_eq!(
        check_match(r"C:\Windows\System32\notepad.exe", None),
        (true, vec!["无标题 - 记事本".to_owned()])
    );
    assert_eq!(
        check_match(
            r"C:\Program Files\Google\Chrome Beta\Application\chrome.exe",
            None
        ),
        (false, Vec::new())
    );
    assert_eq!(
        check_match(
            r"C:\Users\alice\Desktop\Slack.lnk",
            Some(r"C:\Users\alice\AppData\Local\Slack\Update.exe")
        ),
        (false, Vec::new())
    );
    let (many_running, many_titles) = check_match(r"C:\Apps\Many\many.exe", None);
    assert!(many_running && many_titles.len() == MAX_WINDOW_TITLES_PER_APP);

    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("微信.lnk"),
        build_synthetic_lnk(wechat_exe, "", false, false),
    )?;
    let discovered = discover_apps_from_dirs(
        &[dir.path().to_path_buf()],
        vec![InstalledAppDescriptor {
            name: "记事本".to_owned(),
            executable_path: r"C:\Windows\System32\notepad.exe".to_owned(),
            icon_key: Some("editor".to_owned()),
        }],
    );
    let entries: Vec<AppCatalogEntryV2Info> =
        build_windows_v2_entries(discovered, &lnk::read_lnk_target_path, &snapshot);
    for (name, eng, title) in [
        ("微信", Some("WeChat"), "微信"),
        ("记事本", Some("Notepad"), "无标题 - 记事本"),
    ] {
        let entry = entries
            .iter()
            .find(|e| e.name == name)
            .ok_or("missing app")?;
        assert_eq!(entry.english_name.as_deref(), eng);
        assert!(entry.is_running && entry.window_titles == vec![title.to_owned()]);
    }
    for (name, exe) in [
        ("某应用", r"C:\App\Update.exe"),
        ("Visual Studio Code", r"C:\VSCode\Code.exe"),
    ] {
        assert_eq!(infer_windows_english_name(name, Some(exe)), None);
    }
    Ok(())
}

/// 验证 macOS `InfoPlist.strings`（UTF-8/UTF-16）与 `InfoPlist.loctable`（bplist/XML）英文名解析。
#[test]
fn mac_info_plist_strings_and_loctable_english_name_parsing() -> TestResult {
    let utf8 = br#"/* comment */
        // line comment
        "CFBundleName" = "InternalWeChat";
        "CFBundleDisplayName" = "WeChat";"#;
    let mut utf16le = vec![0xFF, 0xFE];
    let mut utf16be = vec![0xFE, 0xFF];
    r#"CFBundleName = "Calculator";"#
        .encode_utf16()
        .for_each(|u| utf16le.extend_from_slice(&u.to_le_bytes()));
    r#""CFBundleDisplayName" = "Finder";"#
        .encode_utf16()
        .for_each(|u| utf16be.extend_from_slice(&u.to_be_bytes()));
    for (raw, want) in [
        (utf8.as_slice(), "WeChat"),
        (utf16le.as_slice(), "Calculator"),
        (utf16be.as_slice(), "Finder"),
    ] {
        assert_eq!(
            app_names::parse_info_plist_strings_name(raw).as_deref(),
            Some(want)
        );
    }

    let bplist = build_synthetic_bplist(&[
        ("zh_Hans", vec![("CFBundleDisplayName", "访达")]),
        (
            "en",
            vec![
                ("CFBundleName", "FinderCore"),
                ("CFBundleDisplayName", "System Settings"),
            ],
        ),
    ]);
    assert!(app_names::parse_bplist(&bplist).is_some());
    let xml = br#"<plist version="1.0"><dict><key>en</key><dict>
        <key>CFBundleDisplayName</key><string>Audio &amp; MIDI Setup</string>
    </dict></dict></plist>"#;
    assert_eq!(
        app_names::parse_loctable_english_name(&bplist).as_deref(),
        Some("System Settings")
    );
    assert_eq!(
        app_names::parse_loctable_english_name(xml).as_deref(),
        Some("Audio & MIDI Setup")
    );

    let root = tempfile::tempdir()?;
    for (rel, data, app, want) in [
        (
            "微信.app/Contents/Resources/en.lproj/InfoPlist.strings",
            utf8.as_slice(),
            "微信.app",
            "WeChat",
        ),
        (
            "系统设置.app/Contents/Resources/InfoPlist.loctable",
            bplist.as_slice(),
            "系统设置.app",
            "System Settings",
        ),
    ] {
        let p = root.path().join(rel);
        fs::create_dir_all(p.parent().ok_or("no parent")?)?;
        fs::write(&p, data)?;
        assert_eq!(
            app_names::read_app_english_name(&root.path().join(app)).as_deref(),
            Some(want)
        );
    }
    Ok(())
}

/// 验证 macOS 运行态快照解析、应用与窗口标题匹配、`.app` V2 组装及 `mac_power` 拆分导出兼容性。
#[test]
fn mac_running_snapshot_matching_v2_assembly_and_power_exports() -> TestResult {
    let jxa = r#"{"processes":[
        {"pid":501,"bundle_path":"/Applications/WeChat.app","command":"/Applications/WeChat.app/Contents/MacOS/WeChat"},
        {"pid":502,"bundle_path":"/Applications/Other.app","command":"/Applications/Other.app/Contents/MacOS/Other"}
    ],"windows":[
        {"pid":501,"name":"  WeChat  "},{"pid":501,"name":"WeChat"},
        {"pid":501,"name":"   "},{"pid":501,"name":"File Transfer"}
    ]}"#;
    let snap = app_running::parse_running_snapshot_json(jxa);
    assert_eq!(
        app_running::match_running_app("/Applications/WeChat.app", &snap),
        (true, vec!["WeChat".to_owned(), "File Transfer".to_owned()])
    );

    let ps_snap = app_running::MacRunningSnapshot {
        processes: app_running::parse_ps_output(
            "  701 /Applications/Notes.app/Contents/MacOS/Notes\n  702 /Applications/NotesHelper.app/Contents/MacOS/Helper\n",
        ),
        windows: (0..12)
            .map(|i| app_running::MacWindow {
                pid: 701,
                title: format!("Note {i}"),
            })
            .collect(),
    };
    let (notes_running, notes_titles) =
        app_running::match_running_app("/Applications/Notes.app", &ps_snap);
    assert!(notes_running && notes_titles.len() == app_running::MAX_WINDOW_TITLES_PER_APP);

    let dir = tempfile::tempdir()?;
    let app_wechat = dir.path().join("微信.app");
    let en_dir = app_wechat.join("Contents/Resources/en.lproj");
    fs::create_dir_all(&en_dir)?;
    fs::write(
        en_dir.join("InfoPlist.strings"),
        br#""CFBundleDisplayName" = "WeChat";"#,
    )?;
    fs::create_dir_all(dir.path().join("Safari.app"))?;
    let wechat_path = app_wechat.to_string_lossy().into_owned();
    let v2 = apps::build_mac_v2_entries(
        apps::scan_mac_app_dirs(&[dir.path().to_path_buf()]),
        &app_names::read_app_english_name,
        &app_running::MacRunningSnapshot {
            processes: vec![app_running::MacProcess {
                pid: 900,
                bundle_path: Some(wechat_path.clone()),
                command: format!("{wechat_path}/Contents/MacOS/WeChat"),
            }],
            windows: vec![app_running::MacWindow {
                pid: 900,
                title: "聊天窗口".to_owned(),
            }],
        },
    );
    let wechat = v2.iter().find(|e| e.name == "微信").ok_or("missing 微信")?;
    assert_eq!(wechat.english_name.as_deref(), Some("WeChat"));
    assert!(wechat.is_running && wechat.window_titles == vec!["聊天窗口".to_owned()]);
    let safari = v2
        .iter()
        .find(|e| e.name == "Safari")
        .ok_or("missing Safari")?;
    assert!(safari.english_name.is_none() && !safari.is_running && safari.window_titles.is_empty());

    assert_eq!(
        mac_power::MAC_ASSERTION_TYPE_DISPLAY_SLEEP,
        "PreventUserIdleDisplaySleep"
    );
    assert_eq!(
        mac_power::MAC_ASSERTION_TYPE_SYSTEM_SLEEP,
        "PreventUserIdleSystemSleep"
    );
    assert_eq!(
        mac_power::sanitize_mac_assertion_reason("   "),
        "NNDesk remote desktop session active"
    );
    assert!(!mac_power::MacSleepInhibitor::new().is_inhibited());
    let (_power, caps) = (
        mac_power::MacPowerControl::new(),
        mac_power::mac_host_capabilities(vec!["screen_recording".to_owned()]),
    );
    assert!(caps.supports_quick_launch && !caps.supports_privacy_screen);
    Ok(())
}
/// 专用目录与附着共用绝对可执行目标判定，Shell 入口和失效快捷方式不能误入。
#[cfg(windows)]
#[test]
fn standalone_catalog_rejects_unresolvable_targets() {
    use nndesk_infrastructure::platform::win_apps::standalone_target_path;
    assert!(standalone_target_path(r"C:\Windows\notepad.exe").is_some());
    for path in [
        "relative.exe",
        "shell:AppsFolder\\example",
        r"C:\missing\shortcut.lnk",
    ] {
        assert!(standalone_target_path(path).is_none());
    }
}

/// 发现阶段必须与启动器用同一套交互用户环境展开 `%VAR%`：
/// 否则 `%LOCALAPPDATA%\Programs\...\app.exe` 这类快捷方式会在目录枚举后被误判为不可附着。
#[cfg(windows)]
#[test]
fn standalone_target_path_expands_interactive_user_environment() -> TestResult {
    use nndesk_infrastructure::platform::{
        win_apps::standalone_target_path, win_session::current_process_non_system_user_sid,
        win_user_process::InteractiveUserContext,
    };

    if current_process_non_system_user_sid().is_none() {
        // 服务/SYSTEM 测试执行环境没有可解析的交互用户上下文，由服务端真机验证覆盖。
        return Ok(());
    }
    let local_app_data = InteractiveUserContext::resolve(None, None)?
        .environment()
        .get("LOCALAPPDATA")
        .ok_or("用户环境缺少 LOCALAPPDATA")?
        .to_owned();
    let temp = tempfile::tempdir()?;
    let lnk = temp.path().join("环境变量 快捷方式.lnk");
    fs::write(
        &lnk,
        build_synthetic_lnk(r"%LOCALAPPDATA%\Programs\Demo\", "demo.exe", false, true),
    )?;
    let resolved =
        standalone_target_path(lnk.to_str().ok_or("lnk path")?).ok_or("快捷方式目标未展开")?;
    assert!(
        resolved.ends_with(r"\programs\demo\demo.exe"),
        "展开结果异常：{resolved}"
    );
    assert!(
        resolved.starts_with(&local_app_data.to_ascii_lowercase()),
        "未使用交互用户 LOCALAPPDATA（{local_app_data}）：{resolved}"
    );
    Ok(())
}
