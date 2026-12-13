//! Wave 3B 握手前拒绝收敛与设备级在途传输状态判定测试子集。
//! @author kongweiguang

use super::*;

/// 模拟在握手阶段直接回发 `FileTransferFrame::Reject` 的 Plane 3 传输流，用于验证预注册任务绝不滞留 `Queued`。
struct MockRejectTransferStream {
    reject_reason: String,
    response: Mutex<Option<BulkFrame>>,
}

#[async_trait::async_trait]
impl BulkStream for MockRejectTransferStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let reply = match frame {
            BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest { transfer_id, .. })
            | BulkFrame::FileTransfer(FileTransferFrame::Offer { transfer_id, .. }) => {
                Some(BulkFrame::FileTransfer(FileTransferFrame::Reject {
                    transfer_id: *transfer_id,
                    reason: self.reject_reason.clone(),
                }))
            }
            _ => None,
        };
        *self.response.lock().unwrap_or_else(|p| p.into_inner()) = reply;
        Ok(())
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self
            .response
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take())
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 模拟远端拒绝握手（`Reject`）的轻量级 `PeerTransport`。
struct MockRejectTransferTransport {
    endpoint_id: EndpointIdentity,
    reject_reason: String,
}

#[async_trait::async_trait]
impl PeerTransport for MockRejectTransferTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint_id.clone()
    }

    /// 返回固定样本，避免链路状态变化影响会话断言。
    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            path_kind: TransportPathKind::DirectLan,
            rtt_ms: 1,
            packet_loss_pct: 0.0,
            tx_bitrate_kbps: 0,
            rx_bitrate_kbps: 0,
            remote_addr: None,
            p2p_upgrade_phase: Default::default(),
            p2p_diagnostics: String::new(),
        }
    }

    async fn send_control(&self, _message: &ControlMessage) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        match kind {
            BulkChannelKind::FileTransfer => Ok(Box::new(MockRejectTransferStream {
                reject_reason: self.reject_reason.clone(),
                response: Mutex::new(None),
            })),
            BulkChannelKind::FileBrowser => {
                Err(AppError::Transport("not a remote directory".to_owned()))
            }
            _ => Err(AppError::Transport("unsupported".to_owned())),
        }
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 回归测试：握手前远端 `FileTransferFrame::Reject` 必须将预注册 `Queued` 任务明确转入 `Failed` 并写入错误原因，
/// 同时验证 `spawn_uploads_to_dir` 选择文件夹时返回准确入队数且 `has_active_transfers_for_device` 精确判定在途状态。
#[tokio::test]
async fn pre_handshake_reject_transitions_queued_task_to_failed_and_dir_upload_returns_count() {
    let tmp = TempDir::new().expect("temp dir");
    let ep = EndpointIdentity::parse("wave5_reject_peer_0123456789abcdef").expect("ep");
    let dev_id = DeviceId::new();
    let handle = tokio::runtime::Handle::current();

    // 1. 远端下载握手收到 Reject（在 `on_task_update` 触发前返回 Err）：预注册任务必须落入 Failed，绝不卡在 Queued。
    let mgr_dl = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_dl = Arc::new(MockRejectTransferTransport {
        endpoint_id: ep.clone(),
        reject_reason: "远端拒绝读取受保护文件".to_owned(),
    });
    let dl_items = mgr_dl.spawn_downloads_to_dir(
        &handle,
        Arc::clone(&transport_dl) as Arc<dyn PeerTransport>,
        Some(dev_id),
        ep.as_str().to_owned(),
        vec!["/protected/secret.dat".to_owned()],
        tmp.path().join("dl_out").to_string_lossy().into_owned(),
    );
    assert_eq!(dl_items.len(), 1);
    assert_eq!(dl_items[0].task.state, TransferState::Queued);
    let dl_id = dl_items[0].task.id;

    let dl_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let task = mgr_dl
            .list_progress_items()
            .into_iter()
            .find(|item| item.task.id == dl_id)
            .expect("download task must remain tracked")
            .task;
        if task.state != TransferState::Queued {
            assert_eq!(
                task.state,
                TransferState::Failed,
                "握手前 Reject 必须使下载任务落入 Failed 而非卡在 Queued"
            );
            assert!(
                task.error_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("远端拒绝读取受保护文件")),
                "失败任务必须携带可读错误原因，实际：{:?}",
                task.error_message
            );
            break;
        }
        assert!(
            Instant::now() < dl_deadline,
            "预注册下载任务在 Reject 后永久滞留 Queued"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        !mgr_dl.has_active_transfers_for_device(dev_id),
        "任务进入 Failed 终态后，设备不应再被判定存在在途传输"
    );

    // 2. 远端上传握手收到 Reject：预注册上传任务必须同样落入 Failed 且携带错误信息。
    let upload_file = tmp.path().join("payload.bin");
    std::fs::write(&upload_file, b"wave5-upload-body").expect("write upload file");
    let mgr_ul = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_ul = Arc::new(MockRejectTransferTransport {
        endpoint_id: ep.clone(),
        reject_reason: "远端磁盘空间不足".to_owned(),
    });
    let ul_items = mgr_ul.spawn_uploads_to_dir(
        &handle,
        Arc::clone(&transport_ul) as Arc<dyn PeerTransport>,
        Some(dev_id),
        ep.as_str().to_owned(),
        vec![upload_file.to_string_lossy().into_owned()],
        "/remote/inbox".to_owned(),
    );
    assert_eq!(ul_items.len(), 1);
    let ul_id = ul_items[0].task.id;

    let ul_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let task = mgr_ul
            .list_progress_items()
            .into_iter()
            .find(|item| item.task.id == ul_id)
            .expect("upload task must remain tracked")
            .task;
        if task.state != TransferState::Queued {
            assert_eq!(task.state, TransferState::Failed);
            assert!(
                task.error_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("远端磁盘空间不足")),
                "上传 Reject 失败原因缺失：{:?}",
                task.error_message
            );
            break;
        }
        assert!(
            Instant::now() < ul_deadline,
            "预注册上传任务在 Reject 后永久滞留 Queued"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 3. 选择本地目录发起 `spawn_uploads_to_dir` 时必须立即返回 1 条目录入队项（而非 0 项）。
    let folder = tmp.path().join("selected_folder");
    std::fs::create_dir_all(&folder).expect("mkdir folder");
    let mgr_dir = TransferManager::new(Arc::new(FileTransferService::new()));
    let dir_items = mgr_dir.spawn_uploads_to_dir(
        &handle,
        Arc::clone(&transport_ul) as Arc<dyn PeerTransport>,
        Some(dev_id),
        ep.as_str().to_owned(),
        vec![folder.to_string_lossy().into_owned()],
        "/remote/inbox".to_owned(),
    );
    assert_eq!(
        dir_items.len(),
        1,
        "选择 1 个文件夹上传时必须返回 1 条初始入队记录，避免界面提示“已加入 0 项上传任务”"
    );
    assert_eq!(dir_items[0].task.file_name, "selected_folder");
}

/// 回归测试：`LiveViewerSession::clear_generation_caches` 清空跨代次显示器模式缓存与未消费控制回执队列。
#[tokio::test]
async fn viewer_session_clear_generation_caches_drops_stale_modes_and_acks() {
    let tmp = TempDir::new().expect("temp dir");
    let endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind loopback"),
    );
    let target_ep = EndpointIdentity::parse("wave5_reconnect_peer_0123456789abcdef").expect("ep");
    let req = ViewerConnectRequest {
        target: PeerAddress::from_endpoint(target_ep),
        device_id: None,
        access_mode: AccessMode::FullControl,
        profile: StreamProfile::balanced(),
        auth_method: AuthMethod::TemporaryPin,
        credential: b"123456".to_vec(),
        capabilities: CodecCapabilities::baseline(),
        client_name: "wave5-viewer".to_owned(),
        client_os: DeviceOs::Windows,
    };
    let session = LiveViewerSession::create(ViewerSessionInit {
        device_name: "reconnect-host".to_owned(),
        runtime: tokio::runtime::Handle::current(),
        endpoint: endpoint.clone() as Arc<dyn TransportEndpoint>,
        request: req,
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        diagnostics_dir: tmp.path().to_path_buf(),
        prefer_hardware_decoder: false,
        enable_audio_playback: false,
    })
    .expect("create session");

    session.update_display_modes(
        0,
        vec![DisplayModeDescriptor {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
        }],
    );
    session.push_system_control_ack(SystemControlAck {
        action: nndesk_application::SystemControlKind::DisplayScale,
        accepted: true,
        detail: Some("stale".to_owned()),
    });
    assert!(!session.available_display_modes(0).is_empty());
    assert!(session.has_pending_system_control_acks());

    session.clear_generation_caches();
    assert!(session.available_display_modes(0).is_empty());
    assert!(!session.has_pending_system_control_acks());

    let _ = endpoint
        .shutdown(Instant::now() + Duration::from_secs(2))
        .await;
}
