//! 跨平台宿主机音频静音事务回归：macOS 通道回滚、Windows 端点身份与 Linux 稳定 sink 解析。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    AlsaMuteBaseline, HostMuteSupportMode, InfraError, LinuxAudioBackend, LinuxAudioBaseline,
    MacAudioBaseline, MacAudioTransactionStatus, MacChannelValue, apply_mac_mute_targets,
    apply_mac_mute_transaction, decide_host_mute_support, is_valid_core_audio_device_uid,
    parse_amixer_mute_baseline, parse_pactl_muted_output, parse_stream_configuration_channel_count,
    parse_wpctl_inspect_id, parse_wpctl_muted_output, restore_mac_audio_baseline,
    restore_mac_audio_transaction, should_reprobe_mac_default_after_set_failure,
};

/// Linux 后端必须保存可解析的稳定 sink 身份，不能把默认别名或宽松子串当作基线。
#[test]
fn linux_audio_baseline_parsers_require_stable_identity_and_exact_mute_fields() {
    assert_eq!(
        parse_wpctl_muted_output("Volume: 0.45 [MUTED]\n"),
        Some(true)
    );
    assert_eq!(parse_wpctl_muted_output("Volume: 0.80"), Some(false));
    assert_eq!(parse_wpctl_muted_output("unexpected"), None);
    assert_eq!(
        parse_wpctl_inspect_id(
            "interface: \"Node\"\nid 42, type PipeWire:Interface:Node\nobject: \"speaker\"\n"
        ),
        Some("42".to_owned())
    );
    assert_eq!(
        parse_wpctl_inspect_id("interface: \"Node\"\nid: 42\nobject: \"speaker\"\n"),
        Some("42".to_owned())
    );
    assert_eq!(
        parse_wpctl_inspect_id("* id\t77, type PipeWire:Interface:Node"),
        Some("77".to_owned())
    );
    assert_eq!(parse_wpctl_inspect_id("id: @DEFAULT_AUDIO_SINK@"), None);
    assert_eq!(
        parse_wpctl_inspect_id("id 42x, type PipeWire:Interface:Node"),
        None
    );
    assert_eq!(parse_wpctl_inspect_id("object: \"speaker\""), None);
    assert_eq!(parse_pactl_muted_output("Mute: yes\n"), Some(true));
    assert_eq!(parse_pactl_muted_output("Mute: no"), Some(false));
    assert_eq!(parse_pactl_muted_output("invalid"), None);
    assert_eq!(parse_pactl_muted_output("Description: no audio"), None);
    assert_eq!(parse_pactl_muted_output("Mute: perhaps"), None);

    let alsa_uniform = "Simple mixer control 'Master',0\n  Front Left: Playback 87 [100%] [36.00dB] [on]\n  Front Right: Playback 87 [100%] [36.00dB] [on]\n";
    let alsa_mixed = "Simple mixer control 'Master',0\n  Front Left: Playback 87 [100%] [36.00dB] [on]\n  Front Right: Playback 87 [100%] [36.00dB] [off]\n";
    assert_eq!(
        parse_amixer_mute_baseline(alsa_uniform),
        AlsaMuteBaseline::Uniform(false)
    );
    assert_eq!(
        parse_amixer_mute_baseline(alsa_mixed),
        AlsaMuteBaseline::Mixed
    );
    assert_eq!(
        parse_amixer_mute_baseline(
            "Simple mixer control 'Master',0\n  Front Left: Playback 87 [100%] [on]\n  Front Right: Playback 87 [100%]\n"
        ),
        AlsaMuteBaseline::Invalid,
        "an unreadable channel must invalidate the whole baseline before mutation"
    );
    assert_eq!(
        parse_amixer_mute_baseline("Front Left: Playback [on] [off]"),
        AlsaMuteBaseline::Invalid
    );
    assert_eq!(
        parse_amixer_mute_baseline("Master [on]"),
        AlsaMuteBaseline::Invalid
    );
}

/// 回归：macOS 静音能力探测决策、多通道写入失败回滚与精确基线恢复状态机（跨平台可测）。
#[test]
fn mac_mute_probe_decision_and_channel_transaction_rollback_are_deterministic() {
    assert_eq!(
        decide_host_mute_support(true, true),
        HostMuteSupportMode::NativeMute
    );
    assert_eq!(
        decide_host_mute_support(false, true),
        HostMuteSupportMode::VolumeScalarFallback
    );
    assert_eq!(
        decide_host_mute_support(false, false),
        HostMuteSupportMode::Unsupported
    );
    assert!(HostMuteSupportMode::NativeMute.supports_host_mute());
    assert!(HostMuteSupportMode::VolumeScalarFallback.supports_host_mute());
    assert!(!HostMuteSupportMode::Unsupported.supports_host_mute());

    // Native mute: second channel write fails -> first channel must be rolled back to baseline.
    let baseline = MacAudioBaseline {
        device_uid: "BuiltInSpeaker".to_owned(),
        device_name: "MacBook Speakers".to_owned(),
        mode: HostMuteSupportMode::NativeMute,
        elements: vec![
            (1, MacChannelValue::Mute(false)),
            (2, MacChannelValue::Mute(false)),
            (3, MacChannelValue::Mute(true)),
        ],
    };
    let mut writes: Vec<(u32, MacChannelValue)> = Vec::new();
    let mut channel_state: Vec<(u32, MacChannelValue)> = baseline.elements.clone();
    let result = apply_mac_mute_targets(&baseline, true, |element, value| {
        writes.push((element, value));
        if element == 2 && value == MacChannelValue::Mute(true) {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "element 2 rejects write".to_owned(),
            });
        }
        if let Some(slot) = channel_state.iter_mut().find(|(id, _)| *id == element) {
            slot.1 = value;
        }
        Ok(())
    });
    let err = result.expect_err("second channel failure must surface");
    assert!(err.to_string().contains("roll"), "err={err}");
    // Write order: channel 1 target mute, channel 2 failed, roll back channel 2 then channel 1.
    assert_eq!(
        writes,
        vec![
            (1, MacChannelValue::Mute(true)),
            (2, MacChannelValue::Mute(true)),
            (2, MacChannelValue::Mute(false)),
            (1, MacChannelValue::Mute(false)),
        ]
    );
    assert_eq!(
        channel_state
            .iter()
            .find(|(id, _)| *id == 1)
            .map(|(_, value)| *value),
        Some(MacChannelValue::Mute(false))
    );
    // Pre-existing muted channel was never touched because rollback aborted before channel 3.
    assert_eq!(
        channel_state
            .iter()
            .find(|(id, _)| *id == 3)
            .map(|(_, value)| *value),
        Some(MacChannelValue::Mute(true))
    );
    assert!(!baseline.can_clear_after_unmute());

    // Volume scalar fallback: mute writes 0.0; unmute restores exact baseline scalar.
    let scalar_baseline = MacAudioBaseline {
        device_uid: "UsbDac".to_owned(),
        device_name: "USB DAC".to_owned(),
        mode: HostMuteSupportMode::VolumeScalarFallback,
        elements: vec![
            (1, MacChannelValue::VolumeScalar(0.8)),
            (2, MacChannelValue::VolumeScalar(0.4)),
        ],
    };
    let mut scalar_writes = Vec::new();
    apply_mac_mute_targets(&scalar_baseline, true, |element, value| {
        scalar_writes.push((element, value));
        Ok(())
    })
    .expect("scalar mute succeeds");
    assert_eq!(
        scalar_writes,
        vec![
            (1, MacChannelValue::VolumeScalar(0.0)),
            (2, MacChannelValue::VolumeScalar(0.0)),
        ]
    );
    scalar_writes.clear();
    apply_mac_mute_targets(&scalar_baseline, false, |element, value| {
        scalar_writes.push((element, value));
        Ok(())
    })
    .expect("scalar unmute succeeds");
    assert_eq!(scalar_writes, scalar_baseline.elements);
    assert!(scalar_baseline.can_clear_after_unmute());

    // Full baseline restore writes original per-channel values, continuing after one failure.
    let mut restore_writes = Vec::new();
    let restore_err = restore_mac_audio_baseline(&baseline, |element, value| {
        restore_writes.push((element, value));
        if element == 1 {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "simulated restore failure".to_owned(),
            });
        }
        Ok(())
    })
    .expect_err("partial restore failure must be reported");
    assert!(restore_err.to_string().contains("restore"));
    assert_eq!(restore_writes.len(), 3);
    assert_eq!(restore_writes[0], (1, MacChannelValue::Mute(false)));
    assert_eq!(restore_writes[1], (2, MacChannelValue::Mute(false)));
    assert_eq!(restore_writes[2], (3, MacChannelValue::Mute(true)));

    // Linux baseline records exact backend + sink identity for deterministic restore.
    let linux_baseline = LinuxAudioBaseline {
        backend: LinuxAudioBackend::Pactl,
        sink: "alsa_output.pci.analog-stereo".to_owned(),
        original_muted: true,
    };
    assert_eq!(linux_baseline.sink, "alsa_output.pci.analog-stereo");
    assert!(linux_baseline.original_muted);
}

/// 回归：取消静音失败必须回滚到本次事务前的当前值，不能误用更早的会话基线。
#[test]
fn mac_unmute_and_restore_roll_back_to_the_pre_transaction_snapshot() {
    let session_baseline = MacAudioBaseline {
        device_uid: "BuiltInSpeaker".to_owned(),
        device_name: "MacBook Speakers".to_owned(),
        mode: HostMuteSupportMode::NativeMute,
        elements: vec![
            (1, MacChannelValue::Mute(false)),
            (2, MacChannelValue::Mute(false)),
        ],
    };
    let current = MacAudioBaseline {
        elements: vec![
            (1, MacChannelValue::Mute(true)),
            (2, MacChannelValue::Mute(true)),
        ],
        ..session_baseline.clone()
    };
    let mut state = current.elements.clone();
    let mut writes = Vec::new();
    let result =
        apply_mac_mute_transaction(&session_baseline, &current, false, |element, value| {
            writes.push((element, value));
            if element == 2 && value == MacChannelValue::Mute(false) {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "simulated unmute failure".to_owned(),
                });
            }
            if let Some(slot) = state.iter_mut().find(|(id, _)| *id == element) {
                slot.1 = value;
            }
            Ok(())
        });
    assert!(result.is_err());
    assert_eq!(
        writes,
        vec![
            (1, MacChannelValue::Mute(false)),
            (2, MacChannelValue::Mute(false)),
            (2, MacChannelValue::Mute(true)),
            (1, MacChannelValue::Mute(true)),
        ],
        "failed unmute must restore the current muted snapshot, not session_baseline"
    );
    assert_eq!(state, current.elements);

    let mut restore_writes = Vec::new();
    let restore_result =
        restore_mac_audio_transaction(&session_baseline, &current, |element, value| {
            restore_writes.push((element, value));
            if element == 2 && value == MacChannelValue::Mute(false) {
                return Err(InfraError::SystemControl {
                    action: "host_audio_mute",
                    reason: "simulated restore failure".to_owned(),
                });
            }
            Ok(())
        });
    assert!(restore_result.is_err());
    assert_eq!(
        restore_writes,
        vec![
            (1, MacChannelValue::Mute(false)),
            (2, MacChannelValue::Mute(false)),
            (2, MacChannelValue::Mute(true)),
            (1, MacChannelValue::Mute(true)),
        ]
    );
}

/// 回归： vanished UID 只允许在零写入时重新探测；已解析或已写入的事务必须保留恢复责任。
#[test]
fn mac_transaction_status_distinguishes_reprobe_from_pending_recovery() {
    let vanished = MacAudioTransactionStatus::default();
    assert!(vanished.should_reprobe_default_device());
    let resolved = MacAudioTransactionStatus {
        device_resolved: true,
        write_started: false,
    };
    assert!(!resolved.should_reprobe_default_device());
    let written = MacAudioTransactionStatus {
        device_resolved: true,
        write_started: true,
    };
    assert!(!written.should_reprobe_default_device());
    assert!(should_reprobe_mac_default_after_set_failure(
        resolved, false
    ));
    assert!(!should_reprobe_mac_default_after_set_failure(
        resolved, true
    ));
    assert!(should_reprobe_mac_default_after_set_failure(vanished, true));
    assert!(!should_reprobe_mac_default_after_set_failure(
        written, false
    ));
    assert!(!is_valid_core_audio_device_uid(""));
    assert!(!is_valid_core_audio_device_uid("  \n"));
    assert!(!is_valid_core_audio_device_uid("bad\0uid"));
    assert!(is_valid_core_audio_device_uid("BuiltInSpeaker"));
}

/// 回归：AudioBufferList 必须按实际 io_size 验证完整 span，空 UID 不能通过能力探测。
#[test]
fn stream_configuration_parser_uses_actual_io_size_and_rejects_truncation() {
    let offset = 4usize;
    let stride = 8usize;
    let mut bytes = vec![0u8; 64];
    bytes[0..4].copy_from_slice(&2u32.to_ne_bytes());
    bytes[4..8].copy_from_slice(&2u32.to_ne_bytes());
    bytes[12..16].copy_from_slice(&1u32.to_ne_bytes());
    assert_eq!(
        parse_stream_configuration_channel_count(&bytes, 20, offset, stride).ok(),
        Some(3)
    );
    assert!(
        parse_stream_configuration_channel_count(&bytes, 12, offset, stride).is_err(),
        "a short io_size must fail even when the allocation contains zero-filled tail bytes"
    );
    assert!(parse_stream_configuration_channel_count(&bytes, 65, offset, stride).is_err());
    assert!(parse_stream_configuration_channel_count(&bytes, 20, 4, 0).is_err());
}
