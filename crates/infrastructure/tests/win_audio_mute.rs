//! Windows 宿主机音频端点基线、稳定身份切换、事务回滚与丢弃回归。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use nndesk_infrastructure::{
    HostAudioMuteBaseline, InfraError, SystemControlAdapter, SystemControlBackend,
    apply_host_mute_endpoints, dedup_host_audio_endpoints,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 零副作用后端：返回固定多端点基线并观测捕获/恢复/丢弃行为，验证端到端状态机。
struct EndpointAwareBackend {
    fail_restore: AtomicBool,
    fail_apply: AtomicBool,
    capture_calls: AtomicUsize,
    captured_mute: Mutex<Option<bool>>,
    applied_targets: Mutex<Vec<(Vec<String>, bool)>>,
    restored_baselines: Mutex<Vec<HostAudioMuteBaseline>>,
}

impl EndpointAwareBackend {
    fn new() -> Self {
        Self {
            fail_restore: AtomicBool::new(false),
            fail_apply: AtomicBool::new(false),
            capture_calls: AtomicUsize::new(0),
            captured_mute: Mutex::new(None),
            applied_targets: Mutex::new(Vec::new()),
            restored_baselines: Mutex::new(Vec::new()),
        }
    }

    fn restored(&self) -> Vec<HostAudioMuteBaseline> {
        self.restored_baselines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl SystemControlBackend for EndpointAwareBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_host_audio_muted(&self, _muted: bool) -> Result<bool, InfraError> {
        Err(InfraError::Unsupported {
            feature: "host_audio_mute",
            reason: "端点感知后端仅通过基线接口操作".to_owned(),
        })
    }

    fn capture_host_audio_mute_baseline(
        &self,
        muted: bool,
    ) -> Result<HostAudioMuteBaseline, InfraError> {
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        *self.captured_mute.lock().unwrap_or_else(|p| p.into_inner()) = Some(muted);
        Ok(HostAudioMuteBaseline::Endpoints(vec![
            ("console-endpoint".to_owned(), false),
            ("multimedia-endpoint".to_owned(), true),
        ]))
    }

    fn capture_host_audio_mute_baseline_read_only(
        &self,
    ) -> Result<Option<HostAudioMuteBaseline>, InfraError> {
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(HostAudioMuteBaseline::Endpoints(vec![
            ("console-endpoint".to_owned(), false),
            ("multimedia-endpoint".to_owned(), true),
        ])))
    }

    fn apply_host_audio_baseline_target(
        &self,
        baseline: &HostAudioMuteBaseline,
        muted: bool,
    ) -> Result<bool, InfraError> {
        let HostAudioMuteBaseline::Endpoints(endpoints) = baseline else {
            return Err(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "测试后端仅接受端点基线".to_owned(),
            });
        };
        self.applied_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((endpoints.iter().map(|(id, _)| id.clone()).collect(), muted));
        *self.captured_mute.lock().unwrap_or_else(|p| p.into_inner()) = Some(muted);
        if self.fail_apply.load(Ordering::SeqCst) {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "模拟端点部分写入后失败".to_owned(),
            });
        }
        Ok(endpoints
            .first()
            .map(|(_, original)| *original)
            .unwrap_or(false))
    }

    fn restore_host_audio_baseline(
        &self,
        baseline: &HostAudioMuteBaseline,
    ) -> Result<(), InfraError> {
        self.restored_baselines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(baseline.clone());
        if self.fail_restore.load(Ordering::SeqCst) {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "模拟按端点恢复失败".to_owned(),
            });
        }
        Ok(())
    }
}

/// 验证 Windows 多端点静音去重、第二端点失败时逆序回滚第一端点。
#[test]
fn win_host_mute_endpoints_dedup_and_rollback_on_second_write_failure() -> TestResult {
    let deduped = dedup_host_audio_endpoints(vec![
        ("console".to_owned(), false),
        ("multimedia".to_owned(), true),
        ("console".to_owned(), false),
    ]);
    assert_eq!(
        deduped,
        vec![
            ("console".to_owned(), false),
            ("multimedia".to_owned(), true),
        ]
    );

    let mut state = vec![
        ("console".to_owned(), false),
        ("multimedia".to_owned(), true),
    ];
    let mut writes: Vec<(String, bool)> = Vec::new();
    let result = apply_host_mute_endpoints(&deduped, true, |endpoint_id, target| {
        writes.push((endpoint_id.to_owned(), target));
        if endpoint_id == "multimedia" && target {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "simulated multimedia write failure".to_owned(),
            });
        }
        if let Some((_, muted)) = state.iter_mut().find(|(id, _)| id == endpoint_id) {
            *muted = target;
        }
        Ok(())
    });
    let err = result.expect_err("second endpoint failure must surface");
    assert!(err.to_string().contains("roll"), "err={err}");
    assert_eq!(
        writes,
        vec![
            ("console".to_owned(), true),
            ("multimedia".to_owned(), true),
            ("console".to_owned(), false),
        ]
    );
    // Console endpoint was rolled back to original false; multimedia was never changed.
    assert_eq!(
        state,
        vec![
            ("console".to_owned(), false),
            ("multimedia".to_owned(), true),
        ]
    );

    // Success path saves each endpoint's own original state.
    let mut all_writes = Vec::new();
    let baseline = apply_host_mute_endpoints(&deduped, true, |endpoint_id, target| {
        all_writes.push((endpoint_id.to_owned(), target));
        Ok(())
    })?;
    assert_eq!(
        baseline,
        HostAudioMuteBaseline::Endpoints(vec![
            ("console".to_owned(), false),
            ("multimedia".to_owned(), true),
        ])
    );
    assert_eq!(
        all_writes,
        vec![
            ("console".to_owned(), true),
            ("multimedia".to_owned(), true),
        ]
    );
    Ok(())
}

/// 验证适配器精确保存并按端点恢复各自基线，恢复失败保留基线，丢弃后 `Drop/restore_safe_defaults` 不会再反向恢复。
#[test]
fn win_adapter_restores_per_endpoint_baseline_and_discards_when_requested() -> TestResult {
    let backend = Arc::new(EndpointAwareBackend::new());
    let adapter = SystemControlAdapter::with_backend(backend.clone());
    assert!(!adapter.set_host_audio_muted(true)?);
    assert_eq!(*backend.captured_mute.lock().unwrap(), Some(true));
    assert_eq!(adapter.original_host_audio_muted(), Some(false));

    // 手动取消、再次静音都必须复用首次端点身份，不能重新捕获可能已经变化的默认设备。
    adapter.set_host_audio_muted(false)?;
    assert_eq!(adapter.original_host_audio_muted(), Some(false));
    adapter.set_host_audio_muted(true)?;
    assert_eq!(backend.capture_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *backend.applied_targets.lock().unwrap(),
        vec![
            (
                vec![
                    "console-endpoint".to_owned(),
                    "multimedia-endpoint".to_owned()
                ],
                true
            ),
            (
                vec![
                    "console-endpoint".to_owned(),
                    "multimedia-endpoint".to_owned()
                ],
                false
            ),
            (
                vec![
                    "console-endpoint".to_owned(),
                    "multimedia-endpoint".to_owned()
                ],
                true
            ),
        ]
    );

    // Restore failure retains saved baseline for retry.
    backend.fail_restore.store(true, Ordering::SeqCst);
    assert!(adapter.restore_host_audio_state().is_err());
    assert_eq!(adapter.original_host_audio_muted(), Some(false));
    backend.fail_restore.store(false, Ordering::SeqCst);
    adapter.restore_host_audio_state()?;
    assert_eq!(adapter.original_host_audio_muted(), None);
    assert_eq!(
        backend.restored(),
        vec![
            HostAudioMuteBaseline::Endpoints(vec![
                ("console-endpoint".to_owned(), false),
                ("multimedia-endpoint".to_owned(), true),
            ]),
            HostAudioMuteBaseline::Endpoints(vec![
                ("console-endpoint".to_owned(), false),
                ("multimedia-endpoint".to_owned(), true),
            ]),
        ]
    );
    // Second restore is idempotent and does not touch backend again.
    adapter.restore_host_audio_state()?;
    assert_eq!(backend.restored().len(), 2);

    // Discard releases baseline so restore_safe_defaults/Drop never unmutes deliberately kept mute.
    let discard_backend = Arc::new(EndpointAwareBackend::new());
    let discard_adapter = SystemControlAdapter::with_backend(discard_backend.clone());
    assert!(!discard_adapter.set_host_audio_muted(true)?);
    discard_adapter.discard_saved_audio_state()?;
    assert_eq!(discard_adapter.original_host_audio_muted(), None);
    discard_adapter.restore_safe_defaults()?;
    assert!(
        discard_backend.restored().is_empty(),
        "discarded baseline must not be restored by safe-defaults/Drop"
    );
    Ok(())
}

/// 回归：首次端点写入失败后必须保留脏恢复基线，重试不能按 active 状态短路或重新捕获默认设备。
#[test]
fn win_failed_first_apply_retains_baseline_and_retries_same_endpoints() -> TestResult {
    let backend = Arc::new(EndpointAwareBackend::new());
    backend.fail_apply.store(true, Ordering::SeqCst);
    let adapter = SystemControlAdapter::with_backend(backend.clone());
    assert!(adapter.set_host_audio_muted(true).is_err());
    assert_eq!(adapter.original_host_audio_muted(), Some(false));
    assert_eq!(backend.capture_calls.load(Ordering::SeqCst), 1);

    backend.fail_apply.store(false, Ordering::SeqCst);
    assert!(!adapter.set_host_audio_muted(true)?);
    assert_eq!(backend.capture_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend
            .applied_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(_, muted)| *muted)
            .collect::<Vec<_>>(),
        vec![true, true]
    );
    adapter.restore_host_audio_state()?;
    assert_eq!(adapter.original_host_audio_muted(), None);
    Ok(())
}
