//! 桌面端 Plane 3 虚拟文件按需拉流（零 `%TEMP%` 落盘）、扩展能力握手与视口自适应守卫回归测试。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use nndesk_application::{
    AppCatalogEntryV2, AppError, AuthMethod, BulkChannelKind, ControlMessage,
    DisplayModeDescriptor, HostPlatformCapabilities, InstalledAppDescriptor,
    MobileViewportFitOutcome, RemotePowerAction,
    ports::{
        system::HostPowerControlPort,
        transport::{BulkStream, IncomingVideoFrame, PeerConnectionStats, PeerTransport},
    },
};
use nndesk_desktop::{
    host_control::HostPowerSessionGuard,
    host_file_security::build_desktop_file_access_guard,
    host_net_diag::{
        HOST_EXT_FEATURE_BITS, build_host_peer_capabilities_ext,
        default_platform_capture_backend_label, interactive_app_desktop, read_local_net_env_fast,
    },
    viewer_virtual_files::{Plane3VirtualFileChunkSource, build_virtual_descriptors},
};
use nndesk_domain::{EndpointIdentity, PrivacyScreenMode, TransferId};
use nndesk_infrastructure::{
    FileAccessOperation,
    platform::virtual_file_source::{
        DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, VirtualFileChunkSource, VirtualFileError,
    },
};
use nndesk_protocol::{
    BulkFrame, DatagramPacket, FEAT_APPS_CATALOG_V2, FEAT_DIAG_PROBE, FEAT_MOBILE_VIEWPORT_FIT,
    FEAT_REMOTE_FILE_OFFER, FEAT_STANDALONE_APP, FEAT_STANDALONE_APP_CATALOG,
    FEAT_STANDALONE_INPUT_EPOCH, FEAT_STANDALONE_LIVE_PREVIEW, FEAT_WEBRTC_SIGNAL,
    FileTransferFrame, MobileViewportFitParams, OfferedRemoteFile, PeerCapabilitiesExtInfo,
    VideoFrameHeader,
};

struct MockFileBulkStream {
    remote_data: Vec<u8>,
    corrupt_complete_hash: bool,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
    rx_queue: Mutex<VecDeque<BulkFrame>>,
    closed: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl BulkStream for MockFileBulkStream {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.sent_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(frame.clone());
        match frame {
            BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest {
                transfer_id,
                resume_offset,
                ..
            }) => {
                let mut q = self.rx_queue.lock().unwrap_or_else(|p| p.into_inner());
                q.push_back(BulkFrame::FileTransfer(FileTransferFrame::Offer {
                    transfer_id: *transfer_id,
                    file_name: "report.bin".to_owned(),
                    remote_path: "C:/remote/report.bin".to_owned(),
                    total_bytes: self.remote_data.len() as u64,
                    chunk_size: DEFAULT_VIRTUAL_FILE_CHUNK_BYTES as u32,
                    blake3_hash: [0u8; 32],
                }));
                let _ = resume_offset;
            }
            BulkFrame::FileTransfer(FileTransferFrame::Accept {
                transfer_id,
                resume_offset,
            }) => {
                let mut q = self.rx_queue.lock().unwrap_or_else(|p| p.into_inner());
                let mut pos = (*resume_offset as usize).min(self.remote_data.len());
                while pos < self.remote_data.len() {
                    let end = (pos + DEFAULT_VIRTUAL_FILE_CHUNK_BYTES).min(self.remote_data.len());
                    q.push_back(BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                        transfer_id: *transfer_id,
                        offset: pos as u64,
                        data: self.remote_data[pos..end].to_vec(),
                    }));
                    pos = end;
                }
                let mut hash = *blake3::hash(&self.remote_data).as_bytes();
                if self.corrupt_complete_hash {
                    hash[0] ^= 0xFF;
                }
                q.push_back(BulkFrame::FileTransfer(FileTransferFrame::Complete {
                    transfer_id: *transfer_id,
                    blake3_hash: hash,
                }));
            }
            _ => {}
        }
        Ok(())
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self
            .rx_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front())
    }

    async fn close(&self) -> Result<(), AppError> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

struct MockPeerTransport {
    remote_data: Vec<u8>,
    corrupt_complete_hash: bool,
    sent_frames: Arc<Mutex<Vec<BulkFrame>>>,
    closed: Arc<AtomicBool>,
    opened_streams: AtomicUsize,
}

#[async_trait::async_trait]
impl PeerTransport for MockPeerTransport {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("a".repeat(64)).expect("valid endpoint")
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
    async fn send_video_frame(&self, _h: &VideoFrameHeader, _p: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }
    async fn open_bulk_stream(
        &self,
        kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        assert_eq!(kind, BulkChannelKind::FileTransfer);
        self.opened_streams.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(MockFileBulkStream {
            remote_data: self.remote_data.clone(),
            corrupt_complete_hash: self.corrupt_complete_hash,
            sent_frames: Arc::clone(&self.sent_frames),
            rx_queue: Mutex::new(VecDeque::new()),
            closed: Arc::clone(&self.closed),
        }))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats {
            remote_addr: Some(Ipv4Addr::LOCALHOST.to_string()),
            ..PeerConnectionStats::default()
        }
    }

    async fn close(&self, _reason: &str, _deadline: std::time::Instant) -> Result<(), AppError> {
        Ok(())
    }
}

#[test]
fn plane3_virtual_file_source_streams_64kib_chunks_and_propagates_cancel_without_temp_files() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    // 1. 构造 150 KiB 测试字节（跨越 3 个 64 KiB 分块）并在单个 Plane 3 子流内顺序拉完
    let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
    let sent_frames = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let transport = Arc::new(MockPeerTransport {
        remote_data: payload.clone(),
        corrupt_complete_hash: false,
        sent_frames: Arc::clone(&sent_frames),
        closed: Arc::clone(&closed),
        opened_streams: AtomicUsize::new(0),
    });

    let t_for_provider: Arc<dyn PeerTransport> = transport.clone();
    let source = Plane3VirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&t_for_provider))),
        vec![OfferedRemoteFile {
            file_name: "report.bin".to_owned(),
            remote_path: "C:/remote/report.bin".to_owned(),
            size_bytes: payload.len() as u64,
        }],
    );

    let mut reconstructed = Vec::new();
    let mut offset = 0_u64;
    loop {
        let chunk = source
            .read_chunk(0, offset, 32 * 1024)
            .expect("read_chunk must succeed");
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as u64;
        reconstructed.extend_from_slice(&chunk);
    }
    assert_eq!(reconstructed, payload);
    assert_eq!(transport.opened_streams.load(Ordering::Relaxed), 1);

    // 2. 验证中途取消：读取首块后触发 `cancel(0)`，后续读取立即返回 `Cancelled` 且上游收到 `FileTransferFrame::Cancel`
    let sent_cancel = Arc::new(Mutex::new(Vec::new()));
    let closed_cancel = Arc::new(AtomicBool::new(false));
    let transport2: Arc<dyn PeerTransport> = Arc::new(MockPeerTransport {
        remote_data: payload.clone(),
        corrupt_complete_hash: false,
        sent_frames: Arc::clone(&sent_cancel),
        closed: Arc::clone(&closed_cancel),
        opened_streams: AtomicUsize::new(0),
    });
    let source2 = Plane3VirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&transport2))),
        vec![OfferedRemoteFile {
            file_name: "report.bin".to_owned(),
            remote_path: "C:/remote/report.bin".to_owned(),
            size_bytes: payload.len() as u64,
        }],
    );
    let first = source2.read_chunk(0, 0, 16 * 1024).expect("first slice");
    assert_eq!(first.len(), 16 * 1024);
    source2.cancel(0);
    assert_eq!(
        source2.read_chunk(0, 16 * 1024, 16 * 1024),
        Err(VirtualFileError::Cancelled { file_index: 0 })
    );
    rt.block_on(async {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    });
    assert!(closed_cancel.load(Ordering::Acquire));
    assert!(
        sent_cancel
            .lock()
            .unwrap()
            .iter()
            .any(|f| matches!(f, BulkFrame::FileTransfer(FileTransferFrame::Cancel { .. }))),
        "取消虚拟文件拉流必须向被控端发送 FileTransferFrame::Cancel"
    );
    let _ = TransferId::default();
}

/// 除虚拟文件名安全外，逐项校验仅限 Windows 交互桌面的独立应用与目录能力，防止环境差异掩盖其余位的增减。
#[test]
fn virtual_descriptors_filter_unsafe_names_and_host_ext_declares_all_features() {
    let (descs, valid) = build_virtual_descriptors(vec![
        OfferedRemoteFile {
            file_name: "../evil.exe".to_owned(),
            remote_path: "/tmp/evil.exe".to_owned(),
            size_bytes: 10,
        },
        OfferedRemoteFile {
            file_name: "CON.txt".to_owned(),
            remote_path: "C:/CON.txt".to_owned(),
            size_bytes: 10,
        },
        OfferedRemoteFile {
            file_name: "design-spec.pdf".to_owned(),
            remote_path: "C:/docs/design-spec.pdf".to_owned(),
            size_bytes: 4096,
        },
    ]);
    assert_eq!(descs.len(), 2);
    assert_eq!(valid.len(), 2);
    assert_eq!(descs[0].name, "_CON.txt");
    assert_eq!(valid[0].remote_path, "C:/CON.txt");
    assert_eq!(descs[1].name, "design-spec.pdf");
    assert_eq!(valid[1].remote_path, "C:/docs/design-spec.pdf");

    let msg = build_host_peer_capabilities_ext(false, default_platform_capture_backend_label());
    let ext = PeerCapabilitiesExtInfo::from_message(&msg).expect("PeerCapabilitiesExt");
    let interactive = cfg!(windows) && interactive_app_desktop();
    assert_eq!(ext.supports(FEAT_STANDALONE_APP), interactive);
    assert_eq!(ext.supports(FEAT_STANDALONE_APP_CATALOG), interactive);
    assert_eq!(ext.supports(FEAT_STANDALONE_LIVE_PREVIEW), interactive);
    assert_eq!(ext.supports(FEAT_STANDALONE_INPUT_EPOCH), interactive);
    assert_eq!(
        ext.feature_bits
            | FEAT_STANDALONE_APP
            | FEAT_STANDALONE_APP_CATALOG
            | FEAT_STANDALONE_LIVE_PREVIEW
            | FEAT_STANDALONE_INPUT_EPOCH,
        HOST_EXT_FEATURE_BITS
    );
    assert!(ext.supports(FEAT_DIAG_PROBE));
    assert!(ext.supports(FEAT_REMOTE_FILE_OFFER));
    assert!(ext.supports(FEAT_MOBILE_VIEWPORT_FIT));
    assert!(ext.supports(FEAT_APPS_CATALOG_V2));
    assert!(ext.supports(FEAT_WEBRTC_SIGNAL));
    assert!(!ext.hw_encode);
    assert!(!ext.capture_backend.is_empty());

    let _fast_env = read_local_net_env_fast(None);
}

struct RecordingPowerPort {
    force_restored: AtomicBool,
}

impl HostPowerControlPort for RecordingPowerPort {
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }
    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn set_privacy_mode(&self, _mode: PrivacyScreenMode) -> Result<(), AppError> {
        Ok(())
    }
    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Ok(())
    }
    fn restore_host_audio_state(&self) -> Result<(), AppError> {
        Ok(())
    }
    fn list_display_modes(&self, _display_id: u16) -> Result<Vec<DisplayModeDescriptor>, AppError> {
        Ok(Vec::new())
    }
    fn set_display_mode(
        &self,
        _display_id: u16,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }
    fn set_display_scale(&self, _display_id: u16, _scale_percent: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn restore_display_settings(&self) -> Result<(), AppError> {
        Ok(())
    }
    fn list_installed_apps(&self) -> Result<Vec<InstalledAppDescriptor>, AppError> {
        Ok(Vec::new())
    }
    fn list_apps_catalog_v2(&self) -> Result<Vec<AppCatalogEntryV2>, AppError> {
        Ok(Vec::new())
    }
    fn apply_mobile_viewport_fit(
        &self,
        params: MobileViewportFitParams,
    ) -> Result<MobileViewportFitOutcome, AppError> {
        if params.force_restore_all {
            self.force_restored.store(true, Ordering::Release);
        }
        Ok(MobileViewportFitOutcome::default())
    }
    fn launch_remote_app(
        &self,
        _name: &str,
        _executable_path: &str,
        _args: &[String],
    ) -> Result<(), AppError> {
        Ok(())
    }
}

#[test]
fn host_power_session_guard_restores_mobile_viewport_fit_on_disconnect_when_touched() {
    let port = Arc::new(RecordingPowerPort {
        force_restored: AtomicBool::new(false),
    });
    let guard = HostPowerSessionGuard::new(port.clone());
    assert!(!guard.has_pending_restore());

    guard.mark_viewport_fit_touched();
    assert!(guard.has_pending_restore());

    guard.restore_safe_defaults();
    assert!(port.force_restored.load(Ordering::Acquire));
    assert!(!guard.has_pending_restore());
}

#[test]
fn plane3_virtual_file_source_rejects_corrupted_blake3_hash_at_eof() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let payload = vec![0x42_u8; 40 * 1024];
    let transport: Arc<dyn PeerTransport> = Arc::new(MockPeerTransport {
        remote_data: payload.clone(),
        corrupt_complete_hash: true,
        sent_frames: Arc::new(Mutex::new(Vec::new())),
        closed: Arc::new(AtomicBool::new(false)),
        opened_streams: AtomicUsize::new(0),
    });
    let source = Plane3VirtualFileChunkSource::new(
        rt.handle().clone(),
        Arc::new(move || Some(Arc::clone(&transport))),
        vec![OfferedRemoteFile {
            file_name: "report.bin".to_owned(),
            remote_path: "C:/remote/report.bin".to_owned(),
            size_bytes: payload.len() as u64,
        }],
    );
    let err = source
        .read_chunk(0, 0, 64 * 1024)
        .expect_err("尾包 BLAKE3 摘要不匹配必须拒绝落盘并返回 RemoteIo 错误");
    assert!(matches!(err, VirtualFileError::RemoteIo { .. }));
}

#[test]
fn desktop_file_access_guard_blocks_vault_and_enforces_assist_pin_clipboard_whitelist() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config_root = temp.path().join("nndesk-cfg");
    let downloads = config_root.join("downloads");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&downloads).expect("create downloads");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let vault_file = config_root.join("vault.toml");
    let ok_download = downloads.join("ok.txt");
    let offered_doc = workspace.join("shared.pdf");
    std::fs::write(&vault_file, b"secret-seed").expect("write vault");
    std::fs::write(&ok_download, b"hello").expect("write ok");
    std::fs::write(&offered_doc, b"pdf-bytes").expect("write doc");

    let owner_guard = build_desktop_file_access_guard(
        Some(&config_root),
        &downloads,
        AuthMethod::TrustedPeerKey,
        false,
    );
    assert!(
        owner_guard
            .authorize(&vault_file, FileAccessOperation::ReadDownload)
            .is_err(),
        "即使同账号机主也严禁通过文件通道读取 vault.toml"
    );
    assert!(
        owner_guard
            .authorize(&ok_download, FileAccessOperation::ReadDownload)
            .is_ok()
    );
    assert!(
        owner_guard
            .authorize(&offered_doc, FileAccessOperation::ReadDownload)
            .is_ok()
    );

    let assist_guard = build_desktop_file_access_guard(
        Some(&config_root),
        &downloads,
        AuthMethod::TemporaryPin,
        false,
    );
    assert!(
        assist_guard
            .authorize(&offered_doc, FileAccessOperation::ReadDownload)
            .is_err(),
        "临时 PIN 协助会话未经被控端主动复制 Offer 不得任意拉取宿主机文件"
    );
    assist_guard.replace_clipboard_offered_files(std::slice::from_ref(&offered_doc));
    assert!(
        assist_guard
            .authorize(&offered_doc, FileAccessOperation::ReadDownload)
            .is_ok(),
        "被控端主动复制进剪贴板的文件允许临时协助主控端直粘拉取"
    );
    assist_guard.clear_clipboard_offered_files();
    assert!(
        assist_guard
            .authorize(&offered_doc, FileAccessOperation::ReadDownload)
            .is_err(),
        "剪贴板切换为普通文本后旧文件白名单必须立即失效"
    );
}
