//! Wave 1 Plane 0 非阻塞系统控制与断线按脏标记恢复测试子集。
//! @author kongweiguang

use super::*;

/// 在有界超时内等待满足条件的控制消息。
async fn wait_for_control<F, T>(
    transport: &Arc<dyn PeerTransport>,
    timeout: Duration,
    mut matcher: F,
) -> Result<T, Box<dyn Error>>
where
    F: FnMut(ControlMessage) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, transport.recv_control()).await {
            Ok(Ok(Some(msg))) => {
                if let Some(found) = matcher(msg) {
                    return Ok(found);
                }
            }
            Ok(Ok(None)) => return Err("控制流提前关闭".into()),
            Ok(Err(err)) => return Err(Box::new(err)),
            Err(_) => break,
        }
    }
    Err("等待预期控制消息超时".into())
}

/// 验证 Plane 0 非阻塞控制循环（1200ms 慢电源 OS 调用绝不阻塞 `Ping`/`InputReliable`）、
/// 分辨率/缩放/应用/防窥/音频策略控制闭环及断线按脏标记精准恢复。
#[tokio::test]
async fn non_blocking_control_loop_and_selective_disconnect_cleanup() -> TestResult {
    let tmp = TempDirGuard::new("ctrl")?;
    let layout = DataDirLayout::from_root(tmp.path().join("host-data"))?;
    let power = Arc::new(SlowMockPowerControl::new(Duration::from_millis(1_200)));
    let input_counter = Arc::new(AtomicUsize::new(0));

    let (host, viewer_ep, transport) = start_host_and_connect_viewer(
        layout,
        Arc::clone(&power) as Arc<dyn HostPowerControlPort>,
        Arc::clone(&input_counter),
        true,
    )
    .await?;

    // 1. 先发送阻塞 1200ms 的 PowerAction，再立刻发 Ping + InputReliable：
    //    Pong 必须在远小于 1200ms（< 400ms）内返回，且可靠输入立即可达！
    let started = Instant::now();
    transport
        .send_control(&ControlMessage::PowerAction(RemotePowerAction::LockScreen))
        .await?;
    transport
        .send_control(&ControlMessage::InputReliable(
            ReliableInputEvent::ReleaseAllModifiers,
        ))
        .await?;
    transport
        .send_control(&ControlMessage::Ping {
            seq: 77,
            client_ts_us: 123_456,
        })
        .await?;

    let pong_seq = wait_for_control(&transport, Duration::from_millis(500), |msg| match msg {
        ControlMessage::Pong { seq, .. } if seq == 77 => Some(seq),
        _ => None,
    })
    .await?;
    let pong_elapsed = started.elapsed();
    assert_eq!(pong_seq, 77);
    assert!(
        pong_elapsed < Duration::from_millis(500),
        "慢 OS 调用不得阻塞 Plane 0 Ping/Pong，实际耗时 {pong_elapsed:?}"
    );
    assert!(
        input_counter.load(Ordering::SeqCst) >= 1,
        "慢 OS 调用期间 InputReliable 必须实时注入"
    );

    // 稍后应收到异步完成后的 PowerAction SystemControlAck
    let power_ack = wait_for_control(&transport, Duration::from_secs(3), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::PowerAction(RemotePowerAction::LockScreen),
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(power_ack);

    // 2. 验证 ListDisplayModes / SetDisplayMode / SetDisplayScale / ListInstalledApps / LaunchRemoteApp / SetPrivacyMode。
    transport
        .send_control(&ControlMessage::ListDisplayModes { display_id: 0 })
        .await?;
    let modes = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::DisplayModesList {
            display_id: 0,
            modes,
        } => Some(modes),
        _ => None,
    })
    .await?;
    assert_eq!(modes.len(), 2);

    transport
        .send_control(&ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 144,
        })
        .await?;
    let mut got_mode_topo = false;
    let mut got_mode_ack = false;
    let mode_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < mode_deadline && (!got_mode_topo || !got_mode_ack) {
        let remain = mode_deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(remain, transport.recv_control()).await {
            match msg {
                ControlMessage::DisplayTopology(list)
                    if list.iter().any(|d| d.width == 2560 && d.height == 1440) =>
                {
                    got_mode_topo = true;
                }
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::DisplayMode,
                    accepted: true,
                    ..
                } => got_mode_ack = true,
                _ => {}
            }
        }
    }
    assert!(got_mode_topo && got_mode_ack);

    transport
        .send_control(&ControlMessage::SetDisplayScale {
            display_id: 0,
            scale_percent: 150,
        })
        .await?;
    let scale_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DisplayScale,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(scale_ack);

    transport
        .send_control(&ControlMessage::ListInstalledApps)
        .await?;
    let apps = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::InstalledAppsList { apps } => Some(apps),
        _ => None,
    })
    .await?;
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "Notepad");

    transport
        .send_control(&ControlMessage::LaunchRemoteApp {
            name: "Notepad".to_owned(),
            executable_path: "C:\\Windows\\notepad.exe".to_owned(),
            args: vec!["readme.txt".to_owned()],
        })
        .await?;
    let launch_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::LaunchApp,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(launch_ack);

    // 3. 开启防窥黑幕、关闭断线恢复宿主音频并静音宿主（不触碰键鼠锁定），验证断线按脏标记精准恢复。
    transport
        .send_control(&ControlMessage::SetPrivacyMode {
            mode: PrivacyScreenMode::BlackoutCurtain,
        })
        .await?;
    let priv_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::PrivacyScreen,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(priv_ack);

    transport
        .send_control(&ControlMessage::SetRestoreHostAudio {
            restore_on_disconnect: false,
        })
        .await?;
    transport
        .send_control(&ControlMessage::MuteHostAudio { muted: true })
        .await?;
    let mute_ack = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::MuteHostAudio,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(mute_ack);

    // 断开会话
    transport
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let cleanup_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < cleanup_deadline
        && (!power.privacy_off_called.load(Ordering::SeqCst)
            || !power.display_restore_called.load(Ordering::SeqCst))
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        power.privacy_off_called.load(Ordering::SeqCst),
        "触碰过防窥模式，断线必须调用 set_privacy_mode(Off)"
    );
    assert!(
        power.display_restore_called.load(Ordering::SeqCst),
        "修改过分辨率/缩放，断线必须调用 restore_display_settings()"
    );
    assert!(
        !power.audio_restore_called.load(Ordering::SeqCst),
        "restore_on_disconnect=false 时断线严禁恢复宿主音频：{:?}",
        power.snapshot()
    );
    assert!(
        !power.input_unlock_called.load(Ordering::SeqCst),
        "未触碰键鼠锁定时断线不应多余调用 set_input_locked(false)：{:?}",
        power.snapshot()
    );

    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}

/// 验证 `list_directory_blocking` 拒绝任何包含 `Component::ParentDir`（`..`）的路径，与桌面端行为严格对齐。
#[test]
fn list_dir_rejects_parent_dir_traversal() {
    for bad_path in ["..", "../secret", "C:\\Windows\\..\\System32", "foo/bar/.."] {
        match list_directory_blocking(bad_path) {
            FileBrowserFrame::DirListing {
                entries,
                parent,
                error,
                ..
            } => {
                assert!(entries.is_empty(), "{bad_path:?} 不得列出目录项");
                assert_eq!(parent, None);
                assert!(
                    error.as_deref().is_some_and(|msg| msg.contains("..")),
                    "{bad_path:?} 应返回包含 `..` 提示的错误，实际：{error:?}"
                );
            }
            other => panic!("预期返回 DirListing 错误帧，实际：{other:?}"),
        }
    }
}

/// 验证 `RestoreDisplays` 会同时还原物理分辨率/DPI 缩放并清除脏标记（断线不重复恢复），
/// 以及失败的 OS 控制调用绝不会提前污染脏标记从而误触发断线恢复。
#[tokio::test]
async fn restore_displays_restores_physical_settings_and_failed_ops_skip_dirty_flags() -> TestResult
{
    // 1. 验证 RestoreDisplays：修改分辨率后显式发送 RestoreDisplays，
    //    应立即调用 restore_display_settings()、广播 DisplayTopology、回发成功 Ack，并清零脏标记。
    let tmp_restore = TempDirGuard::new("restore-disp")?;
    let layout_restore = DataDirLayout::from_root(tmp_restore.path().join("host-data"))?;
    let power_ok = Arc::new(SlowMockPowerControl::new(Duration::ZERO));
    let (host_ok, viewer_ep_ok, transport_ok) = start_host_and_connect_viewer(
        layout_restore,
        Arc::clone(&power_ok) as Arc<dyn HostPowerControlPort>,
        Arc::new(AtomicUsize::new(0)),
        true,
    )
    .await?;

    transport_ok
        .send_control(&ControlMessage::SetDisplayMode {
            display_id: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 144,
        })
        .await?;
    let mode_ack = wait_for_control(&transport_ok, Duration::from_secs(2), |msg| match msg {
        ControlMessage::SystemControlAck {
            action: SystemControlKind::DisplayMode,
            accepted,
            ..
        } => Some(accepted),
        _ => None,
    })
    .await?;
    assert!(mode_ack);

    transport_ok
        .send_control(&ControlMessage::RestoreDisplays)
        .await?;
    let mut got_restore_topo = false;
    let mut got_restore_ack = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (!got_restore_topo || !got_restore_ack) {
        let remain = deadline.saturating_duration_since(Instant::now());
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(remain, transport_ok.recv_control()).await {
            match msg {
                ControlMessage::DisplayTopology(list)
                    if list.iter().any(|d| d.width == 1920 && d.height == 1080) =>
                {
                    got_restore_topo = true;
                }
                ControlMessage::SystemControlAck {
                    action: SystemControlKind::RestoreDisplays,
                    accepted: true,
                    ..
                } => got_restore_ack = true,
                _ => {}
            }
        }
    }
    assert!(got_restore_topo && got_restore_ack);
    assert_eq!(
        power_ok.display_restore_count.load(Ordering::SeqCst),
        1,
        "RestoreDisplays 必须立即调用一次 restore_display_settings()"
    );

    transport_ok
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let _ = transport_ok
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep_ok
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host_ok
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    assert_eq!(
        power_ok.display_restore_count.load(Ordering::SeqCst),
        1,
        "RestoreDisplays 清除 display_mode_modified 后，断线不应重复调用 restore_display_settings()"
    );

    // 2. 非音频失败不置脏；静音失败可能已保留适配器基线，必须保守进入恢复路径。
    let tmp_fail = TempDirGuard::new("fail-dirty")?;
    let layout_fail = DataDirLayout::from_root(tmp_fail.path().join("host-data"))?;
    let power_fail = Arc::new(SlowMockPowerControl::failing());
    let (host_fail, viewer_ep_fail, transport_fail) = start_host_and_connect_viewer(
        layout_fail,
        Arc::clone(&power_fail) as Arc<dyn HostPowerControlPort>,
        Arc::new(AtomicUsize::new(0)),
        true,
    )
    .await?;

    let failing_cmds = [
        (
            ControlMessage::LockRemoteInput { locked: true },
            SystemControlKind::LockRemoteInput,
        ),
        (
            ControlMessage::SetPrivacyMode {
                mode: PrivacyScreenMode::BlackoutCurtain,
            },
            SystemControlKind::PrivacyScreen,
        ),
        (
            ControlMessage::PrivacyScreen { enabled: true },
            SystemControlKind::PrivacyScreen,
        ),
        (
            ControlMessage::MuteHostAudio { muted: true },
            SystemControlKind::MuteHostAudio,
        ),
        (
            ControlMessage::SetDisplayMode {
                display_id: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            },
            SystemControlKind::DisplayMode,
        ),
        (
            ControlMessage::SetDisplayScale {
                display_id: 0,
                scale_percent: 150,
            },
            SystemControlKind::DisplayScale,
        ),
    ];

    for (cmd, expected_kind) in failing_cmds {
        transport_fail.send_control(&cmd).await?;
        let accepted = wait_for_control(&transport_fail, Duration::from_secs(2), |msg| match msg {
            ControlMessage::SystemControlAck {
                action, accepted, ..
            } if action == expected_kind => Some(accepted),
            _ => None,
        })
        .await?;
        assert!(!accepted, "{expected_kind:?} 模拟失败应回发 accepted=false");
    }

    transport_fail
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let _ = transport_fail
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep_fail
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host_fail
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;

    assert!(
        !power_fail.input_unlock_called.load(Ordering::SeqCst),
        "LockRemoteInput 失败后断线不应误调用 set_input_locked(false)"
    );
    assert!(
        !power_fail.privacy_off_called.load(Ordering::SeqCst),
        "PrivacyScreen/SetPrivacyMode 失败后断线不应误调用 set_privacy_mode(Off)"
    );
    assert!(
        power_fail.audio_restore_called.load(Ordering::SeqCst),
        "MuteHostAudio 失败但适配器可能保留基线，断线必须调用 restore_host_audio_state()"
    );
    assert!(
        !power_fail.audio_discard_called.load(Ordering::SeqCst),
        "默认 restore_on_disconnect=true 时不得改走丢弃路径"
    );
    assert!(
        !power_fail.display_restore_called.load(Ordering::SeqCst),
        "SetDisplayMode/SetDisplayScale 失败后断线不应误调用 restore_display_settings()"
    );
    Ok(())
}

/// 失败静音即使已保留适配器基线，断连也必须按策略恢复或显式丢弃，桌面与无头路径保持对称。
#[tokio::test]
async fn failed_mute_with_retained_baseline_restores_or_discards_on_disconnect() -> TestResult {
    for restore_enabled in [true, false] {
        let tmp = TempDirGuard::new(if restore_enabled {
            "failed-mute-restore"
        } else {
            "failed-mute-discard"
        })?;
        let layout = DataDirLayout::from_root(tmp.path().join("host-data"))?;
        let power = Arc::new(SlowMockPowerControl::failing());
        let (host, viewer_ep, transport) = start_host_and_connect_viewer(
            layout,
            Arc::clone(&power) as Arc<dyn HostPowerControlPort>,
            Arc::new(AtomicUsize::new(0)),
            true,
        )
        .await?;

        if !restore_enabled {
            transport
                .send_control(&ControlMessage::SetRestoreHostAudio {
                    restore_on_disconnect: false,
                })
                .await?;
        }
        transport
            .send_control(&ControlMessage::MuteHostAudio { muted: true })
            .await?;
        let accepted = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
            ControlMessage::SystemControlAck {
                action: SystemControlKind::MuteHostAudio,
                accepted,
                ..
            } => Some(accepted),
            _ => None,
        })
        .await?;
        assert!(!accepted, "模拟部分写入失败必须回发 accepted=false");
        assert!(power.audio_baseline_retained.load(Ordering::SeqCst));

        transport
            .send_control(&ControlMessage::SessionClosing {
                reason: "done".to_owned(),
            })
            .await?;
        let _ = transport
            .close("done", Instant::now() + Duration::from_secs(2))
            .await;

        let cleanup_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < cleanup_deadline {
            let cleaned = if restore_enabled {
                power.audio_restore_called.load(Ordering::SeqCst)
            } else {
                power.audio_discard_called.load(Ordering::SeqCst)
            };
            if cleaned {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = viewer_ep
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
        host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
            .await?;
        assert_eq!(
            power.audio_restore_called.load(Ordering::SeqCst),
            restore_enabled,
            "restore_enabled={restore_enabled}: 恢复调用策略错误"
        );
        assert_eq!(
            power.audio_discard_called.load(Ordering::SeqCst),
            !restore_enabled,
            "restore_enabled={restore_enabled}: 丢弃调用策略错误"
        );
    }
    Ok(())
}

/// 验证已连接会话中显式防窥模式 `BlackoutCurtain -> Off`、`MonitorPowerOff -> Off`
/// 以及旧版布尔 `true -> false` 都能立即完成开启与恢复，无需等待会话断开清理。
#[tokio::test]
async fn connected_session_privacy_modes_restore_off_immediately_without_disconnect() -> TestResult
{
    let tmp = TempDirGuard::new("privacy-off-connected")?;
    let layout = DataDirLayout::from_root(tmp.path().join("host-data"))?;
    let power = Arc::new(SlowMockPowerControl::new(Duration::ZERO));
    let (host, viewer_ep, transport) = start_host_and_connect_viewer(
        layout,
        Arc::clone(&power) as Arc<dyn HostPowerControlPort>,
        Arc::new(AtomicUsize::new(0)),
        false,
    )
    .await?;

    let commands = [
        ControlMessage::SetPrivacyMode {
            mode: PrivacyScreenMode::BlackoutCurtain,
        },
        ControlMessage::SetPrivacyMode {
            mode: PrivacyScreenMode::Off,
        },
        ControlMessage::SetPrivacyMode {
            mode: PrivacyScreenMode::MonitorPowerOff,
        },
        ControlMessage::SetPrivacyMode {
            mode: PrivacyScreenMode::Off,
        },
        ControlMessage::PrivacyScreen { enabled: true },
        ControlMessage::PrivacyScreen { enabled: false },
    ];
    for command in commands {
        transport.send_control(&command).await?;
        let accepted = wait_for_control(&transport, Duration::from_secs(2), |msg| match msg {
            ControlMessage::SystemControlAck {
                action: SystemControlKind::PrivacyScreen,
                accepted,
                ..
            } => Some(accepted),
            _ => None,
        })
        .await?;
        assert!(accepted, "已连接会话防窥切换必须成功：{command:?}");
    }

    // 在主动断线前核对被控端已按顺序收到两次显式 Off 与旧版布尔关闭。
    let expected = vec![
        "privacy_mode:BlackoutCurtain",
        "privacy_mode:Off",
        "privacy_mode:MonitorPowerOff",
        "privacy_mode:Off",
        "privacy_screen:true",
        "privacy_screen:false",
    ];
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let observed: Vec<String> = power
            .snapshot()
            .into_iter()
            .filter(|entry| {
                entry.starts_with("privacy_mode:") || entry.starts_with("privacy_screen:")
            })
            .collect();
        if observed.len() >= expected.len() {
            assert_eq!(observed, expected, "连接中防窥模式恢复序列必须精确匹配");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待被控端记录连接中防窥恢复事件超时：{observed:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        host.active_session_count().await > 0,
        "断言发生在断线前，被控端会话必须仍处于活跃状态"
    );

    transport
        .send_control(&ControlMessage::SessionClosing {
            reason: "done".to_owned(),
        })
        .await?;
    let _ = transport
        .close("done", Instant::now() + Duration::from_secs(2))
        .await;
    let _ = viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
    host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await?;
    Ok(())
}
