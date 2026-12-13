//! Wave 3B 暂停恢复零死锁竞态与递归目录上传冲突保护测试子集。
//! @author kongweiguang

use super::*;

/// 确定性回归测试：在 `wait_if_paused` 回调 `on_task_update` 窗口内同步触发 `resume` 与 `cancel`，
/// 以及多线程高速 `pause -> resume` / `pause -> cancel` 竞态，验证先 `enable()` 后读状态彻底消除唤醒丢失死锁。
#[tokio::test]
async fn wait_if_paused_eliminates_lost_wakeup_on_resume_and_cancel_races() {
    // 1. 确定性复现原死锁窗口：在 `on_task_update(Paused)` 内部立即清除 paused 并 notify_waiters。
    {
        let mut task = make_in_progress_upload_task();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let notify = Arc::new(Notify::new());
        let paused_cb = Arc::clone(&paused);
        let notify_cb = Arc::clone(&notify);
        let mut updates = Vec::new();
        let mut on_update = |t: TransferTask| {
            updates.push(t.state);
            if t.state == TransferState::Paused {
                paused_cb.store(false, Ordering::Release);
                notify_cb.notify_waiters();
            }
        };

        tokio::time::timeout(
            Duration::from_secs(1),
            wait_if_paused(&mut task, &cancel_flag, &paused, &notify, &mut on_update),
        )
        .await
        .expect("pause -> resume 窗口竞态绝不能死锁");
        assert_eq!(task.state, TransferState::InProgress);
        assert_eq!(
            updates,
            vec![TransferState::Paused, TransferState::InProgress]
        );
    }

    // 2. 确定性复现 pause -> cancel 窗口竞态：在 `on_task_update(Paused)` 内部立即置位 cancel 并 notify_waiters。
    {
        let mut task = make_in_progress_upload_task();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let notify = Arc::new(Notify::new());
        let cancel_cb = Arc::clone(&cancel_flag);
        let paused_cb = Arc::clone(&paused);
        let notify_cb = Arc::clone(&notify);
        let mut on_update = |t: TransferTask| {
            if t.state == TransferState::Paused {
                cancel_cb.store(true, Ordering::Release);
                paused_cb.store(false, Ordering::Release);
                notify_cb.notify_waiters();
            }
        };

        tokio::time::timeout(
            Duration::from_secs(1),
            wait_if_paused(&mut task, &cancel_flag, &paused, &notify, &mut on_update),
        )
        .await
        .expect("pause -> cancel 窗口竞态绝不能死锁");
        assert!(cancel_flag.load(Ordering::Acquire));
    }

    // 3. 并发高速 pause -> resume 与 pause -> cancel 压力回归（64 轮）。
    for round in 0..64u32 {
        let mut task = make_in_progress_upload_task();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(true));
        let notify = Arc::new(Notify::new());
        let cancel_waker = Arc::clone(&cancel_flag);
        let paused_waker = Arc::clone(&paused);
        let notify_waker = Arc::clone(&notify);
        let trigger_cancel = round % 2 == 1;

        let waker = tokio::spawn(async move {
            tokio::task::yield_now().await;
            if trigger_cancel {
                cancel_waker.store(true, Ordering::Release);
            }
            paused_waker.store(false, Ordering::Release);
            notify_waker.notify_waiters();
        });

        let mut on_update = |_t: TransferTask| {};
        tokio::time::timeout(
            Duration::from_secs(2),
            wait_if_paused(&mut task, &cancel_flag, &paused, &notify, &mut on_update),
        )
        .await
        .expect("并发 pause -> resume/cancel 绝不能发生唤醒丢失死锁");
        waker.await.expect("waker join");
    }
}

/// 模拟单次文件浏览 RPC 批量流，按预设响应脚本回复 `CreateDir` / `ListDir`。
struct MockBrowserStream {
    response: Mutex<Option<FileBrowserFrame>>,
    create_dir_reply: FileBrowserFrame,
    list_dir_reply: FileBrowserFrame,
}

#[async_trait::async_trait]
impl BulkStream for MockBrowserStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        let reply = match frame {
            BulkFrame::FileBrowser(FileBrowserFrame::CreateDir { .. }) => {
                self.create_dir_reply.clone()
            }
            BulkFrame::FileBrowser(FileBrowserFrame::ListDir { .. }) => self.list_dir_reply.clone(),
            _ => FileBrowserFrame::OpResult {
                ok: false,
                path: String::new(),
                error: Some("unexpected frame".to_owned()),
            },
        };
        *self.response.lock().unwrap_or_else(|p| p.into_inner()) = Some(reply);
        Ok(())
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self
            .response
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .map(BulkFrame::FileBrowser))
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 用于验证递归目录上传建目录失败行为的轻量级模拟 `PeerTransport`。
struct MockUploadDirTransport {
    endpoint_id: EndpointIdentity,
    create_dir_reply: FileBrowserFrame,
    list_dir_reply: FileBrowserFrame,
    file_transfer_opens: AtomicUsize,
}

#[async_trait::async_trait]
impl PeerTransport for MockUploadDirTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        self.endpoint_id.clone()
    }

    /// 文件传输测试使用固定路径，排除后台升级的影响。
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
            BulkChannelKind::FileBrowser => Ok(Box::new(MockBrowserStream {
                response: Mutex::new(None),
                create_dir_reply: self.create_dir_reply.clone(),
                list_dir_reply: self.list_dir_reply.clone(),
            })),
            BulkChannelKind::FileTransfer => {
                self.file_transfer_opens.fetch_add(1, Ordering::SeqCst);
                Err(AppError::Transport("mock transfer stream stop".to_owned()))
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

/// 回归测试：递归目录上传当远端 `CreateDir` 失败（或同名文件冲突）时，绝不继续上传文件覆盖远端路径，
/// 并向 `TransferManager` 写入明确失败记录；仅当已存在且经 `ListDir` 确认为目录时才继续上传。
#[tokio::test]
async fn recursive_dir_upload_aborts_on_create_dir_failure_and_allows_verified_existing_dir() {
    let tmp = TempDir::new().expect("temp dir");
    let local_folder = tmp.path().join("project_docs");
    std::fs::create_dir_all(&local_folder).expect("mkdir local_folder");
    std::fs::write(local_folder.join("a.txt"), b"alpha").expect("write a.txt");
    std::fs::write(local_folder.join("b.txt"), b"beta").expect("write b.txt");
    let ep = EndpointIdentity::parse("wave4_dir_upload_peer_0123456789abcdef").expect("ep");

    // 场景 1：CreateDir 返回权限拒绝 -> 必须返回 Err、记录 Failed 任务且打开 0 条文件上传流。
    let mgr_denied = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_denied = Arc::new(MockUploadDirTransport {
        endpoint_id: ep.clone(),
        create_dir_reply: FileBrowserFrame::OpResult {
            ok: false,
            path: "/remote/project_docs".to_owned(),
            error: Some("权限不足：禁止创建目录".to_owned()),
        },
        list_dir_reply: FileBrowserFrame::DirListing {
            path: "/remote/project_docs".to_owned(),
            parent: Some("/remote".to_owned()),
            entries: Vec::new(),
            error: Some("不存在".to_owned()),
        },
        file_transfer_opens: AtomicUsize::new(0),
    });
    let res = mgr_denied
        .upload_directory_recursive(
            Arc::clone(&transport_denied) as Arc<dyn PeerTransport>,
            None,
            ep.as_str().to_owned(),
            local_folder.clone(),
            "/remote".to_owned(),
        )
        .await;
    assert!(res.is_err(), "CreateDir 权限拒绝时必须向上传播错误");
    assert_eq!(
        transport_denied.file_transfer_opens.load(Ordering::SeqCst),
        0,
        "CreateDir 失败时严禁继续上传文件导致静默覆盖"
    );
    let items = mgr_denied.list_progress_items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].task.state, TransferState::Failed);

    // 场景 2：CreateDir 返回已存在但 ListDir 失败（存在同名普通文件）-> 必须拦截，打开 0 条文件上传流。
    let mgr_collision = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_collision = Arc::new(MockUploadDirTransport {
        endpoint_id: ep.clone(),
        create_dir_reply: FileBrowserFrame::OpResult {
            ok: false,
            path: "/remote/project_docs".to_owned(),
            error: Some("创建文件夹失败：File exists (os error 17)".to_owned()),
        },
        list_dir_reply: FileBrowserFrame::DirListing {
            path: "/remote/project_docs".to_owned(),
            parent: Some("/remote".to_owned()),
            entries: Vec::new(),
            error: Some("目标并非目录".to_owned()),
        },
        file_transfer_opens: AtomicUsize::new(0),
    });
    let res_collision = mgr_collision
        .upload_directory_recursive(
            Arc::clone(&transport_collision) as Arc<dyn PeerTransport>,
            None,
            ep.as_str().to_owned(),
            local_folder.clone(),
            "/remote".to_owned(),
        )
        .await;
    assert!(res_collision.is_err(), "同名普通文件冲突时必须中止上传");
    assert_eq!(
        transport_collision
            .file_transfer_opens
            .load(Ordering::SeqCst),
        0
    );

    // 场景 3：CreateDir 返回已存在且 ListDir 确认为合法目录 -> 允许继续上传内部 2 个文件。
    let mgr_existing = TransferManager::new(Arc::new(FileTransferService::new()));
    let transport_existing = Arc::new(MockUploadDirTransport {
        endpoint_id: ep.clone(),
        create_dir_reply: FileBrowserFrame::OpResult {
            ok: false,
            path: "/remote/project_docs".to_owned(),
            error: Some(
                "创建文件夹失败：当文件已存在时，无法创建该文件。 (os error 183)".to_owned(),
            ),
        },
        list_dir_reply: FileBrowserFrame::DirListing {
            path: "/remote/project_docs".to_owned(),
            parent: Some("/remote".to_owned()),
            entries: Vec::new(),
            error: None,
        },
        file_transfer_opens: AtomicUsize::new(0),
    });
    let res_existing = mgr_existing
        .upload_directory_recursive(
            Arc::clone(&transport_existing) as Arc<dyn PeerTransport>,
            None,
            ep.as_str().to_owned(),
            local_folder,
            "/remote".to_owned(),
        )
        .await;
    assert!(res_existing.is_ok(), "远端目录已存在且可读时应继续上传");
    assert_eq!(
        transport_existing
            .file_transfer_opens
            .load(Ordering::SeqCst),
        2,
        "验证已存在目录后应为目录内 2 个文件各自发起上传"
    );
}
