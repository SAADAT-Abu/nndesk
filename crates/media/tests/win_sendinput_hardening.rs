//! Windows `SendInput` 硬化回归测试：
//! 覆盖自注入 `NNDESK_INJECTED_EXTRA_INFO` 标识、专用零窗口线程 `nndesk-win-input` 懒启动与优雅回收、
//! 200ms 主动桌面跟随与 `SendInput == 0` 即刻重同步重试、UTF-16 代理对不断帧、
//! `Pause`/`PrintScreen`/`ScrollLock` 虚拟键与 `MapVirtualKeyW` `wVk + wScan` 双填充、
//! 以及命中窗口 + 前台焦点窗口双路防闪烁 UIPI 判定。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_media::input::NNDESK_INJECTED_EXTRA_INFO;

/// 验证跨平台自注入标识魔数精确等于 `"NNDS"` (`0x4E4E_4453`)，供低级键鼠钩子防环回共享。
#[test]
fn injected_extra_info_constant_matches_nnds_magic() {
    assert_eq!(NNDESK_INJECTED_EXTRA_INFO, 0x4E4E_4453);
    assert_eq!((NNDESK_INJECTED_EXTRA_INFO as u32).to_be_bytes(), *b"NNDS");
}

#[cfg(windows)]
mod windows_hardening_tests {
    use std::{
        cell::Cell,
        time::{Duration, Instant},
    };

    use nndesk_application::AppError;
    use nndesk_media::input::{
        NNDESK_INJECTED_EXTRA_INFO,
        win_sendinput::{
            DF_ALLOWOTHERACCOUNTHOOK_FLAG, DesktopSyncThrottle, GENERIC_ALL_DESKTOP_ACCESS,
            INPUT_DESKTOP_SYNC_INTERVAL, ResolvedWinKey, SECURITY_MANDATORY_HIGH_RID,
            SECURITY_MANDATORY_MEDIUM_RID, SECURITY_MANDATORY_SYSTEM_RID, TargetPrivilegeProbe,
            UipiTargetProbe, VK_PAUSE_CODE, VK_SCROLL_CODE, VK_SNAPSHOT_CODE,
            WIN_INPUT_WORKER_THREAD_NAME, WinKeyAction, WinProcessPrivilege, WinSendInputInjector,
            WinSendInputWorker, build_keyboard_input, build_mouse_input, check_dual_uipi_targets,
            is_dual_uipi_blocked, plan_unicode_text_inputs, resolve_win_key,
            run_input_batch_with_desktop_follow, run_input_slice_with_desktop_follow,
            scancode_to_virtual_key, win_key_action_to_input,
        },
    };
    use nndesk_protocol::hid::usage;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
        KEYEVENTF_SCANCODE, MOUSEEVENTF_MOVE, VIRTUAL_KEY,
    };

    /// 从已知为键盘类型的 `INPUT` 中安全提取 `KEYBDINPUT` 载荷。
    fn extract_ki(input: INPUT) -> KEYBDINPUT {
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        // SAFETY: 上方已断言 `r#type == INPUT_KEYBOARD`，读取 `ki` 分支安全。
        unsafe { input.Anonymous.ki }
    }

    /// 验证键盘与鼠标 `INPUT` 构造器统一写入 `dwExtraInfo = NNDESK_INJECTED_EXTRA_INFO`。
    #[test]
    fn build_keyboard_and_mouse_inputs_stamp_injected_extra_info() {
        let ki = extract_ki(build_keyboard_input(
            VIRTUAL_KEY(0x41),
            0x1E,
            KEYEVENTF_SCANCODE,
        ));
        assert_eq!(ki.dwExtraInfo, NNDESK_INJECTED_EXTRA_INFO);

        let mouse = build_mouse_input(10, -5, 0, MOUSEEVENTF_MOVE);
        assert_eq!(mouse.r#type, INPUT_MOUSE);
        // SAFETY: `mouse.r#type == INPUT_MOUSE`，读取 `mi` 联合体分支安全有效。
        let mi = unsafe { mouse.Anonymous.mi };
        assert_eq!(mi.dwExtraInfo, NNDESK_INJECTED_EXTRA_INFO);
    }

    /// 验证 UTF-16 Unicode 注入规划：BMP 单码元成对按下抬起，Emoji 与扩展汉字代理对连续按下后再逆序抬起，绝不在中间插入 KEYUP。
    #[test]
    fn unicode_surrogate_pairs_emit_contiguous_keydown_before_keyup() {
        assert!(plan_unicode_text_inputs("").is_empty());
        assert_eq!(
            plan_unicode_text_inputs("A中"),
            vec![
                (0x0041, true),
                (0x0041, false),
                (0x4E2D, true),
                (0x4E2D, false),
            ]
        );
        // Emoji '🚀' (U+1F680 -> high 0xD83D, low 0xDE80)
        assert_eq!(
            plan_unicode_text_inputs("🚀"),
            vec![
                (0xD83D, true),
                (0xDE80, true),
                (0xDE80, false),
                (0xD83D, false),
            ]
        );
        // CJK 扩展 B '𠀀' (U+20000 -> high 0xD840, low 0xDC00) 与混合文本
        assert_eq!(
            plan_unicode_text_inputs("中🚀𠀀!"),
            vec![
                (0x4E2D, true),
                (0x4E2D, false),
                (0xD83D, true),
                (0xDE80, true),
                (0xDE80, false),
                (0xD83D, false),
                (0xD840, true),
                (0xDC00, true),
                (0xDC00, false),
                (0xD840, false),
                (0x0021, true),
                (0x0021, false),
            ]
        );
    }

    /// 验证 `Pause`、`PrintScreen`、`ScrollLock` 均精准路由至 `VirtualKey` 路径并正确设置 `extended` 标志。
    #[test]
    fn special_system_keys_route_through_virtual_key_fallbacks() {
        let pause = resolve_win_key(0, Some(usage::PAUSE));
        assert_eq!(
            pause,
            Some(ResolvedWinKey::VirtualKey {
                vk: VK_PAUSE_CODE,
                extended: false,
            })
        );
        let prtsc = resolve_win_key(0, Some(usage::PRINT_SCREEN));
        assert_eq!(
            prtsc,
            Some(ResolvedWinKey::VirtualKey {
                vk: VK_SNAPSHOT_CODE,
                extended: true,
            })
        );
        let scroll = resolve_win_key(0, Some(usage::SCROLL_LOCK));
        assert_eq!(
            scroll,
            Some(ResolvedWinKey::VirtualKey {
                vk: VK_SCROLL_CODE,
                extended: false,
            })
        );

        let ki_down = extract_ki(win_key_action_to_input(WinKeyAction {
            key: prtsc.expect("PrintScreen must resolve"),
            pressed: true,
        }));
        assert_eq!(ki_down.wVk, VIRTUAL_KEY(0x2C));
        assert_eq!(ki_down.wScan, 0);
        assert!(ki_down.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(!ki_down.dwFlags.contains(KEYEVENTF_SCANCODE));
        assert_eq!(ki_down.dwExtraInfo, NNDESK_INJECTED_EXTRA_INFO);

        let ki_scroll_up = extract_ki(win_key_action_to_input(WinKeyAction {
            key: scroll.expect("ScrollLock must resolve"),
            pressed: false,
        }));
        assert_eq!(ki_scroll_up.wVk, VIRTUAL_KEY(0x91));
        assert_eq!(ki_scroll_up.wScan, 0);
        assert!(ki_scroll_up.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(!ki_scroll_up.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(!ki_scroll_up.dwFlags.contains(KEYEVENTF_SCANCODE));
    }

    /// 验证 CapsLock 保持扫描码注入契约：解析为 `0x3A` 非扩展扫描码，
    /// 按下/抬起均携带 `KEYEVENTF_SCANCODE`、`wVk = VK_CAPITAL (0x14)` 与自注入魔数。
    #[test]
    fn capslock_resolves_to_scancode_and_encodes_paired_press_release() {
        let resolved =
            resolve_win_key(0x3A, Some(usage::CAPS_LOCK)).expect("CapsLock 必须解析为可注入键位");
        assert_eq!(
            resolved,
            ResolvedWinKey::Scancode {
                code: 0x3A,
                extended: false,
            }
        );

        let down = extract_ki(win_key_action_to_input(WinKeyAction {
            key: resolved,
            pressed: true,
        }));
        assert_eq!(down.wVk, VIRTUAL_KEY(0x14));
        assert_eq!(down.wScan, 0x3A);
        assert!(down.dwFlags.contains(KEYEVENTF_SCANCODE));
        assert!(!down.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(!down.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert_eq!(down.dwExtraInfo, NNDESK_INJECTED_EXTRA_INFO);

        let up = extract_ki(win_key_action_to_input(WinKeyAction {
            key: resolved,
            pressed: false,
        }));
        assert_eq!(up.wVk, VIRTUAL_KEY(0x14));
        assert_eq!(up.wScan, 0x3A);
        assert!(up.dwFlags.contains(KEYEVENTF_SCANCODE));
        assert!(up.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(!up.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert_eq!(up.dwExtraInfo, NNDESK_INJECTED_EXTRA_INFO);
    }

    /// 验证扫描码路径通过 `MapVirtualKeyW(..., MAPVK_VSC_TO_VK_EX)` 同步填入 `wVk` 并保留 `wScan + KEYEVENTF_SCANCODE`。
    #[test]
    fn scancode_path_populates_both_wvk_and_wscan_with_extended_support() {
        let expected_a_vk = scancode_to_virtual_key(0x1E, false);
        assert_ne!(expected_a_vk, VIRTUAL_KEY(0));
        let ki_a = extract_ki(win_key_action_to_input(WinKeyAction {
            key: ResolvedWinKey::Scancode {
                code: 0x1E,
                extended: false,
            },
            pressed: true,
        }));
        assert_eq!(ki_a.wVk, expected_a_vk);
        assert_eq!(ki_a.wScan, 0x1E);
        assert!(ki_a.dwFlags.contains(KEYEVENTF_SCANCODE));
        assert!(!ki_a.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert_eq!(ki_a.dwExtraInfo, NNDESK_INJECTED_EXTRA_INFO);

        // 左右修饰键区分：LCtrl (0x1D, false) -> 0xA2，RCtrl (0x1D, true) -> 0xA3。
        let ki_lctrl = extract_ki(win_key_action_to_input(WinKeyAction {
            key: ResolvedWinKey::Scancode {
                code: 0x1D,
                extended: false,
            },
            pressed: true,
        }));
        let ki_rctrl = extract_ki(win_key_action_to_input(WinKeyAction {
            key: ResolvedWinKey::Scancode {
                code: 0x1D,
                extended: true,
            },
            pressed: false,
        }));
        assert_eq!(ki_lctrl.wVk, VIRTUAL_KEY(0xA2));
        assert_eq!(ki_lctrl.wScan, 0x1D);
        assert_eq!(ki_rctrl.wVk, VIRTUAL_KEY(0xA3));
        assert_eq!(ki_rctrl.wScan, 0x1D);
        assert!(
            ki_rctrl
                .dwFlags
                .contains(KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP)
        );

        // 扩展方向键：Left Arrow (0x4B, true) -> VK_LEFT (0x25)。
        let ki_left = extract_ki(win_key_action_to_input(WinKeyAction {
            key: ResolvedWinKey::Scancode {
                code: 0x4B,
                extended: true,
            },
            pressed: true,
        }));
        assert_eq!(ki_left.wVk, VIRTUAL_KEY(0x25));
        assert_eq!(ki_left.wScan, 0x4B);
        assert!(
            ki_left
                .dwFlags
                .contains(KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY)
        );

        // 未映射扫描码（0xFF）回退保持 `VIRTUAL_KEY(0)` 且保留 `wScan`。
        let ki_unmapped = extract_ki(win_key_action_to_input(WinKeyAction {
            key: ResolvedWinKey::Scancode {
                code: 0xFF,
                extended: false,
            },
            pressed: true,
        }));
        assert_eq!(ki_unmapped.wVk, VIRTUAL_KEY(0));
        assert_eq!(ki_unmapped.wScan, 0xFF);
    }

    /// 验证 200ms 桌面跟随节流状态机与 `SendInput == 0` 无视节流立即重同步重试机制。
    #[test]
    fn desktop_sync_throttle_follows_200ms_cadence_and_retries_immediately_on_zero_sent() {
        assert_eq!(DF_ALLOWOTHERACCOUNTHOOK_FLAG, 0x0001);
        assert_eq!(GENERIC_ALL_DESKTOP_ACCESS, 0x1000_0000);
        assert_eq!(INPUT_DESKTOP_SYNC_INTERVAL, Duration::from_millis(200));

        let mut throttle = DesktopSyncThrottle::default();
        let t0 = Instant::now();
        let sync_calls = Cell::new(0usize);
        let send_calls = Cell::new(0usize);

        let bump_sync = || {
            sync_calls.set(sync_calls.get() + 1);
            true
        };
        let bump_send_ok = || {
            send_calls.set(send_calls.get() + 1);
            1u32
        };

        // 1. 首次提交主动同步一次；200ms 节流窗口内（50ms、199ms）零额外同步；满 200ms 自动触发第 2 次同步。
        run_input_batch_with_desktop_follow(&mut throttle, t0, bump_sync, bump_send_ok)
            .expect("首帧注入应成功");
        assert_eq!((sync_calls.get(), send_calls.get()), (1, 1));

        for offset_ms in [50_u64, 199_u64] {
            run_input_batch_with_desktop_follow(
                &mut throttle,
                t0 + Duration::from_millis(offset_ms),
                bump_sync,
                bump_send_ok,
            )
            .expect("窗口内注入应成功");
        }
        assert_eq!((sync_calls.get(), send_calls.get()), (1, 3));

        run_input_batch_with_desktop_follow(
            &mut throttle,
            t0 + Duration::from_millis(200),
            bump_sync,
            bump_send_ok,
        )
        .expect("满 200ms 周期注入应成功");
        assert_eq!((sync_calls.get(), send_calls.get()), (2, 4));

        // 2. 冷却期内（t0 + 250ms）首次 SendInput 返回 0：无视节流立即重同步并重试一次自愈成功。
        let attempt = Cell::new(0usize);
        run_input_batch_with_desktop_follow(
            &mut throttle,
            t0 + Duration::from_millis(250),
            bump_sync,
            || {
                send_calls.set(send_calls.get() + 1);
                let cur = attempt.get();
                attempt.set(cur + 1);
                u32::from(cur > 0)
            },
        )
        .expect("重同步桌面后重试应自愈成功");
        assert_eq!((sync_calls.get(), send_calls.get()), (3, 6));

        // 3. 首次与重同步重试均返回 0 时精确上报 PermissionDenied。
        let denied = run_input_batch_with_desktop_follow(
            &mut throttle,
            t0 + Duration::from_millis(300),
            || {
                sync_calls.set(sync_calls.get() + 1);
                false
            },
            || {
                send_calls.set(send_calls.get() + 1);
                0
            },
        );
        assert!(matches!(denied, Err(AppError::PermissionDenied(_))));
        assert_eq!((sync_calls.get(), send_calls.get()), (4, 8));
    }

    /// 验证专用零窗口输入线程 `nndesk-win-input` 按需懒启动、线程隔离复用与 `Drop` 毫秒级优雅回收。
    #[test]
    fn dedicated_zero_window_worker_spawns_lazily_and_joins_cleanly_on_drop() {
        let caller_tid = std::thread::current().id();
        let injector = WinSendInputInjector::with_worker(
            Vec::new(),
            std::sync::Arc::new(WinSendInputWorker::new()),
        );
        assert!(!injector.worker().is_spawned());

        injector
            .worker()
            .dispatch_inputs(Vec::new())
            .expect("空输入批次应直接成功");
        assert!(!injector.worker().is_spawned());

        let probe1 = injector
            .worker()
            .probe_worker_thread()
            .expect("应成功拉起并探测专用输入线程");
        assert!(injector.worker().is_spawned());
        assert_ne!(probe1.thread_id, caller_tid);
        assert_eq!(
            probe1.thread_name.as_deref(),
            Some(WIN_INPUT_WORKER_THREAD_NAME)
        );

        let probe2 = injector
            .worker()
            .probe_worker_thread()
            .expect("二次探测应复用同一专用线程");
        assert_eq!(probe1.thread_id, probe2.thread_id);
        drop(injector);

        for _ in 0..4 {
            let worker = WinSendInputWorker::new();
            let probe = worker.probe_worker_thread().expect("工作线程应正常响应");
            assert_ne!(probe.thread_id, caller_tid);
            drop(worker);
        }
    }

    /// 验证命中窗口 + 前台焦点窗口双路防闪烁 UIPI 检测：
    /// 前台为高完整性任务管理器时，即便鼠标滑出窗口边缘落到普通桌面壁纸上，仍持续报告 UIPI 拦截不闪烁。
    #[test]
    fn dual_uipi_point_and_foreground_probe_eliminates_banner_flicker() {
        let medium = WinProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
            ui_access: false,
        };
        let medium_uiaccess = WinProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
            ui_access: true,
        };
        let high = WinProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_HIGH_RID,
            ui_access: false,
        };
        let system = WinProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_SYSTEM_RID,
            ui_access: false,
        };

        assert!(is_dual_uipi_blocked(
            medium,
            TargetPrivilegeProbe::Resolved(medium),
            TargetPrivilegeProbe::Resolved(high),
        ));
        assert!(is_dual_uipi_blocked(
            medium,
            TargetPrivilegeProbe::Resolved(high),
            TargetPrivilegeProbe::Resolved(medium),
        ));
        assert!(is_dual_uipi_blocked(
            medium,
            TargetPrivilegeProbe::Unavailable,
            TargetPrivilegeProbe::AccessDenied,
        ));
        assert!(!is_dual_uipi_blocked(
            medium,
            TargetPrivilegeProbe::Resolved(medium),
            TargetPrivilegeProbe::Resolved(medium),
        ));
        assert!(
            check_dual_uipi_targets(
                medium,
                TargetPrivilegeProbe::Resolved(medium),
                TargetPrivilegeProbe::Resolved(high),
            )
            .is_err()
        );
        assert!(!is_dual_uipi_blocked(
            system,
            TargetPrivilegeProbe::Resolved(high),
            TargetPrivilegeProbe::AccessDenied,
        ));
        assert!(!is_dual_uipi_blocked(
            medium_uiaccess,
            TargetPrivilegeProbe::Resolved(high),
            TargetPrivilegeProbe::Resolved(high),
        ));

        // 驱动 `UipiTargetProbe` 模拟真实鼠标滑出任务管理器边缘场景（带 PID 缓存命中验证）。
        let (self_pid, explorer_pid, taskmgr_pid) = (10u32, 100u32, 200u32);
        let probe_calls = Cell::new(0usize);
        let mut detector = UipiTargetProbe::new();
        let fake_os_probe = |pid: u32| -> TargetPrivilegeProbe {
            probe_calls.set(probe_calls.get() + 1);
            match pid {
                100 => TargetPrivilegeProbe::Resolved(medium),
                200 => TargetPrivilegeProbe::Resolved(high),
                _ => TargetPrivilegeProbe::Unavailable,
            }
        };

        // 阶段 A：前台与光标均为任务管理器 -> 拦截。
        assert!(matches!(
            detector.check_dual_pids_with(
                self_pid,
                medium,
                Some(taskmgr_pid),
                Some(taskmgr_pid),
                fake_os_probe,
            ),
            Err(AppError::PermissionDenied(_))
        ));
        assert_eq!(probe_calls.get(), 1);

        // 阶段 B：前台仍为任务管理器，鼠标滑出 1px 到桌面壁纸 -> 继续拦截不闪烁！
        assert!(matches!(
            detector.check_dual_pids_with(
                self_pid,
                medium,
                Some(explorer_pid),
                Some(taskmgr_pid),
                fake_os_probe,
            ),
            Err(AppError::PermissionDenied(_))
        ));
        assert_eq!(probe_calls.get(), 2);

        // 阶段 C：桌面成为前台且鼠标在桌面 -> 恢复 `Ok(())`，且双 PID 均命中缓存零新调用。
        assert!(
            detector
                .check_dual_pids_with(
                    self_pid,
                    medium,
                    Some(explorer_pid),
                    Some(explorer_pid),
                    fake_os_probe,
                )
                .is_ok()
        );
        assert_eq!(probe_calls.get(), 2);

        // 阶段 D：SYSTEM 或 uiAccess=true 进程调用双路检测零探针直通 `Ok(())`。
        let sys_calls = Cell::new(0usize);
        for privileged in [system, medium_uiaccess] {
            assert!(
                detector
                    .check_dual_pids_with(self_pid, privileged, Some(999), Some(888), |_| {
                        sys_calls.set(sys_calls.get() + 1);
                        TargetPrivilegeProbe::AccessDenied
                    })
                    .is_ok()
            );
        }
        assert_eq!(sys_calls.get(), 0);
    }

    /// 验证部分 `SendInput` 注入严格推进剩余切片偏移、绝不重复发前缀也不静默丢失尾部抬起事件，且失败同步遵守 50ms 冷却防风暴。
    #[test]
    fn partial_sendinput_advances_offset_without_dropping_tail_and_throttles_failed_sync() {
        let mut throttle = DesktopSyncThrottle::default();
        let t0 = Instant::now();
        let mut seen_offsets = Vec::new();
        let mut step = 0usize;
        let mut sync_calls = 0usize;

        // 模拟 6 元素批次（如修饰键抬起或代理对序列）：第 1 步送出 2 项 -> 第 2 步遇切桌面返回 0 -> 重同步后送出 3 项 -> 第 3 步送出最后 1 项。
        let res = run_input_slice_with_desktop_follow(
            &mut throttle,
            t0,
            6,
            || {
                sync_calls += 1;
                true
            },
            |offset| {
                seen_offsets.push(offset);
                step += 1;
                match step {
                    1 => 2,
                    2 => 0,
                    3 => 3,
                    4 => 1,
                    _ => unreachable!("6 元素送完后不应再次调用 SendInput"),
                }
            },
        );
        assert!(res.is_ok(), "部分注入补齐剩余切片后应返回 Ok");
        assert_eq!(seen_offsets, vec![0, 2, 2, 5]);
        assert_eq!(sync_calls, 2, "首帧主动同步 + 遇 0 立即重同步各 1 次");

        // 若尾段重同步后仍持续返回 0，必须明确返回 PermissionDenied，绝不能误判成功吞掉尾段。
        let mut tail_throttle = DesktopSyncThrottle::default();
        let mut tail_step = 0usize;
        let denied = run_input_slice_with_desktop_follow(
            &mut tail_throttle,
            t0,
            4,
            || true,
            |offset| {
                tail_step += 1;
                if tail_step == 1 {
                    assert_eq!(offset, 0);
                    1
                } else {
                    assert_eq!(offset, 1);
                    0
                }
            },
        );
        assert!(matches!(denied, Err(AppError::PermissionDenied(_))));

        // 当 `OpenInputDesktop` 本身失败（如非 SYSTEM 面对 UAC 安全桌面）时，50ms 内高频鼠标事件不得重复触发 `sync_desktop`。
        let mut fail_throttle = DesktopSyncThrottle::default();
        let mut fail_syncs = 0usize;
        let _ = run_input_slice_with_desktop_follow(
            &mut fail_throttle,
            t0,
            1,
            || {
                fail_syncs += 1;
                false
            },
            |_| 0,
        );
        assert_eq!(
            fail_syncs, 1,
            "首次主动同步已失败，同毫秒重试不得再刷一次 OpenInputDesktop"
        );

        let _ = run_input_slice_with_desktop_follow(
            &mut fail_throttle,
            t0 + Duration::from_millis(10),
            1,
            || {
                fail_syncs += 1;
                false
            },
            |_| 0,
        );
        assert_eq!(
            fail_syncs, 1,
            "50ms 失败冷却窗口内应跳过重复 OpenInputDesktop"
        );

        let _ = run_input_slice_with_desktop_follow(
            &mut fail_throttle,
            t0 + Duration::from_millis(55),
            1,
            || {
                fail_syncs += 1;
                false
            },
            |_| 0,
        );
        assert_eq!(fail_syncs, 2, "满 50ms 冷却后恢复探测桌面退出 UAC");
    }

    /// 真机验证专用输入线程高频重复执行 `probe_worker_thread`（含输入桌面同步）时内核句柄数保持平稳，绝不泄漏 `HDESK`。
    #[test]
    fn repeated_worker_desktop_sync_does_not_leak_kernel_handles() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessHandleCount(h_process: isize, pdw_handle_count: *mut u32) -> i32;
        }
        let query_handles = || -> u32 {
            let mut count = 0u32;
            // SAFETY: 查询当前进程内核句柄总数，纯只读诊断 API。
            let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
            assert_ne!(ok, 0);
            count
        };

        let worker = WinSendInputWorker::new();
        let _ = worker.probe_worker_thread().expect("预热专用输入线程");
        let before = query_handles();
        for _ in 0..80 {
            let probe = worker.probe_worker_thread().expect("重复探测输入桌面");
            assert!(probe.desktop_sync_attempted_ok);
        }
        let after = query_handles();
        assert!(
            after <= before + 8,
            "重复 80 次桌面同步后句柄不应线性泄漏（before={before}, after={after}）"
        );
    }
}
