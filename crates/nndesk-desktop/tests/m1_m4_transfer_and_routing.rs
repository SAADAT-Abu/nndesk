//! M1/M4 文件传输零预读 0ms `Offer` + 真实 `file.seek()` 断点续传 + 尾包增量 BLAKE3、
//! 一次性远程协助 `effective_device_id()` 防串台、免桌面视频流轻量 Plane 0+3 会话、
//! 以及按设备隔离端口映射与断线重连无缝热替换底层连接集成测试。
//!
//! @author kongweiguang

mod common;

use std::{
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::Utc;
use common::{CountingInjector, RecordingSystemControl, h264_software_caps};
use nndesk_application::{
    AppError, BulkChannelKind, DefaultHostAuthVerifier, FileTransferService, HostSessionConfig,
    HostSessionOrchestrator, PersistentTerminalPort, ShutdownDeadline, TerminalOutputChunk,
    ViewerConnectRequest, ViewerSessionOrchestrator,
    ports::transport::{BulkStream, TransportEndpoint},
};
use nndesk_desktop::{
    file_browser_client::remote_list_roots,
    host_file_transfer_io::send_file_for_download_request,
    host_service::{HostRuntimeDeps, HostRuntimeService},
    port_forward_runtime::{ForwardOwnerContext, PortForwardRuntime},
    shared_peer::current_device_os,
    transfer_manager::{TransferFlowControl, download_file_streaming_controlled},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{
    AccessMode, AccessPolicy, DeviceId, PortForwardDirection, PortMappingRule, PortProtocol,
    SessionId, StreamProfile, TerminalSessionInfo, TransferId,
};
use nndesk_infrastructure::SystemControlAdapter;
use nndesk_protocol::{
    AuthMethod, BulkFrame, CodecCapabilities, FileTransferFrame, RemoteTerminalFrame,
};
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

struct DuplexBulk {
    tx: mpsc::UnboundedSender<BulkFrame>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<BulkFrame>>,
}

#[async_trait]
impl BulkStream for DuplexBulk {
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(frame.clone())
            .map_err(|_| AppError::Transport("closed".into()))
    }

    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self.rx.lock().await.recv().await)
    }

    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

fn make_duplex_bulk() -> (DuplexBulk, DuplexBulk) {
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    (
        DuplexBulk {
            tx: a_tx,
            rx: tokio::sync::Mutex::new(a_rx),
        },
        DuplexBulk {
            tx: b_tx,
            rx: tokio::sync::Mutex::new(b_rx),
        },
    )
}

#[derive(Default)]
struct MiniTerminalPort;

impl PersistentTerminalPort for MiniTerminalPort {
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError> {
        Ok(Vec::new())
    }

    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, AppError> {
        Ok(TerminalSessionInfo {
            session_id,
            name,
            shell: shell.unwrap_or_else(|| "pwsh".into()),
            rows,
            cols,
            created_at_unix_secs: 1_700_000_000,
            alive: true,
        })
    }

    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError> {
        Ok((
            TerminalSessionInfo {
                session_id: session_id.to_owned(),
                name: "终端 1".into(),
                shell: "pwsh".into(),
                rows,
                cols,
                created_at_unix_secs: 1_700_000_000,
                alive: true,
            },
            b"ready> ".to_vec(),
        ))
    }

    fn rename_session(&self, _session_id: &str, _new_name: String) -> Result<(), AppError> {
        Ok(())
    }

    fn write_stdin(&self, _session_id: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }

    fn resize_session(&self, _session_id: &str, _rows: u16, _cols: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn drain_output(&self, session_id: &str) -> Result<Vec<TerminalOutputChunk>, AppError> {
        Ok(vec![TerminalOutputChunk::Stdout {
            session_id: session_id.to_owned(),
            is_replay: false,
            data: b"pong\r\n".to_vec(),
        }])
    }

    fn kill_session(&self, _session_id: &str) -> Result<(), AppError> {
        Ok(())
    }

    fn kill_all_sessions(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 验证 `send_file_for_download_request` 与 `download_file_streaming_controlled`：
/// 1) `Offer.blake3_hash == [0u8; 32]`（0ms 零预读立即发 Offer）；
/// 2) 传入非零 `requested_resume_offset` 时真正调用 `file.seek()` 跳过已下载前缀，首块 `Chunk.offset == 131_072`；
/// 3) 尾包 `Complete.blake3_hash` 携带完整文件真实 BLAKE3，续传拼装后字节与全文哈希 100% 匹配。
#[tokio::test]
async fn zero_preread_download_executes_real_file_seek_resume_and_tail_blake3() {
    let temp = TempDir::new().expect("temp");
    let total_len = 320 * 1024usize;
    let resume_offset = 128 * 1024u64;
    let source_bytes: Vec<u8> = (0..total_len)
        .map(|i| ((i.wrapping_mul(73) ^ (i >> 4)) & 0xFF) as u8)
        .collect();
    let full_hash = *blake3::hash(&source_bytes).as_bytes();

    let remote_file = temp.path().join("big-archive.tar");
    tokio::fs::write(&remote_file, &source_bytes)
        .await
        .expect("write source");

    // 1. 直接协议级验证 Offer 零预读与首块 Chunk 真实 seek 偏移。
    let (viewer_raw, host_raw) = make_duplex_bulk();
    let tid = TransferId::new();
    let remote_path_str = remote_file.to_string_lossy().into_owned();
    let cancel = CancellationToken::new();
    let host_task = tokio::spawn(async move {
        send_file_for_download_request(&host_raw, tid, remote_path_str, resume_offset, cancel).await
    });

    match viewer_raw.recv_frame().await.expect("recv offer") {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Offer { blake3_hash, .. })) => {
            assert_eq!(blake3_hash, [0u8; 32], "0ms Offer 严禁预读全盘计算哈希");
        }
        other => panic!("expected Offer, got {other:?}"),
    }
    viewer_raw
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Accept {
            transfer_id: tid,
            resume_offset,
        }))
        .await
        .expect("send accept");

    match viewer_raw.recv_frame().await.expect("recv first chunk") {
        Some(BulkFrame::FileTransfer(FileTransferFrame::Chunk { offset, .. })) => {
            assert_eq!(
                offset, resume_offset,
                "必须执行真实 file.seek 从断点偏移首包发送"
            );
        }
        other => panic!("expected first Chunk at resume_offset, got {other:?}"),
    }
    let mut tail_hash = [0u8; 32];
    while let Some(frame) = viewer_raw.recv_frame().await.expect("recv stream") {
        if let BulkFrame::FileTransfer(FileTransferFrame::Complete { blake3_hash, .. }) = frame {
            tail_hash = blake3_hash;
            break;
        }
    }
    assert_eq!(
        tail_hash, full_hash,
        "尾包 Complete 必须携带全量文件真实 BLAKE3"
    );
    viewer_raw
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Ack {
            transfer_id: tid,
            next_offset: total_len as u64,
        }))
        .await
        .expect("send ack");
    host_task.await.expect("join").expect("host download ok");

    // 2. 验证主控端 `download_file_streaming_controlled` 识别本地 `.{tid}.nndesk.part` 断点续传拼装并强校验全文 BLAKE3。
    let dl_dir = temp.path().join("viewer-dl");
    tokio::fs::create_dir_all(&dl_dir).await.expect("mkdir");
    let resume_tid = TransferId::new();
    let part_file = dl_dir.join(format!(".{}.nndesk.part", resume_tid.0));
    tokio::fs::write(&part_file, &source_bytes[..resume_offset as usize])
        .await
        .expect("write part");

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let host_orch = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "dl-resume-host".into(),
                host_os: current_device_os(),
                capabilities: h264_software_caps(),
                displays: Vec::new(),
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("orch"),
    );
    let pin = host_orch
        .rotate_temporary_pin([1, 3, 5, 7, 2, 4, 6, 8], Utc::now(), 300, false)
        .expect("pin")
        .code()
        .to_owned();
    let h_dl = temp.path().join("host-in");
    let h_dl_res = h_dl.clone();
    let host_svc = HostRuntimeService::start(
        &tokio::runtime::Handle::current(),
        HostRuntimeDeps {
            endpoint: Arc::clone(&host_ep),
            orchestrator: Arc::clone(&host_orch),
            file_transfer: Arc::new(FileTransferService::new()),
            clipboard: None,
            system_control: Arc::new(SystemControlAdapter::with_backend(Arc::new(
                RecordingSystemControl::default(),
            ))),
            audio_endpoint: None,
            sleep_inhibitor: None,
            terminal_port: Some(Arc::new(MiniTerminalPort)),
            displays: Vec::new(),
            download_dir: h_dl,
            download_dir_resolver: Arc::new(move || h_dl_res.clone()),
            allow_file_transfer: Arc::new(AtomicBool::new(true)),
            prefer_hardware_encoder: false,
            prefer_vram_zero_copy: false,
            enable_audio_capture: false,
            use_paired_capture_and_input: false,
            capturer_builder: Arc::new(|_, _| Err(AppError::Media("video-free".into()))),
            injector_builder: Arc::new(|_| {
                Ok(Box::new(CountingInjector::new(Arc::new(
                    std::sync::Mutex::new(0),
                ))))
            }),
            on_sessions_changed: None,
            encoder_override: None,
        },
    );

    // 使用免视频轻量 Plane 0+3 能力集（`supported_codecs = []`）建链！
    let host_addr = host_ep.local_peer_address().expect("addr");
    let viewer_orch = ViewerSessionOrchestrator::new(
        Arc::clone(&viewer_ep) as Arc<dyn TransportEndpoint>,
        host_addr.endpoint_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer orch");
    viewer_orch
        .connect(
            ViewerConnectRequest {
                target: host_addr,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.into_bytes(),
                capabilities: CodecCapabilities {
                    supported_codecs: Vec::new(),
                    ..h264_software_caps()
                },
                client_name: "plane03-viewer".into(),
                client_os: current_device_os(),
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        )
        .await
        .expect("video-free connect");
    let transport = viewer_orch.active_transport().expect("transport");

    // 免视频流轻量会话同时支持文件浏览、断点续传下载与持久化终端！
    let roots = remote_list_roots(&*transport).await.expect("list roots");
    assert!(!roots.entries.is_empty());

    let dl_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await
        .expect("open dl stream");
    let ctrl = TransferFlowControl::default();
    let final_task = download_file_streaming_controlled(
        &*dl_stream,
        &remote_file.to_string_lossy(),
        &dl_dir,
        Some(resume_tid),
        &ctrl,
        |_| {},
    )
    .await
    .expect("resume download");
    let assembled = tokio::fs::read(&final_task.local_path)
        .await
        .expect("read final");
    assert_eq!(assembled.len(), source_bytes.len());
    assert_eq!(*blake3::hash(&assembled).as_bytes(), full_hash);

    let term_stream = transport
        .open_bulk_stream(BulkChannelKind::RemoteTerminal)
        .await
        .expect("open terminal stream");
    term_stream
        .send_frame(&BulkFrame::RemoteTerminal(RemoteTerminalFrame::Open {
            session_id: "desk-term-1".into(),
            name: "终端 1".into(),
            shell: None,
            rows: 24,
            cols: 80,
        }))
        .await
        .expect("send open");
    let first_reply = tokio::time::timeout(Duration::from_secs(2), term_stream.recv_frame())
        .await
        .expect("timeout")
        .expect("recv")
        .expect("frame");
    assert!(matches!(
        first_reply,
        BulkFrame::RemoteTerminal(RemoteTerminalFrame::SessionsListed { .. })
    ));

    let stop = ShutdownDeadline::from_timeout(Duration::from_secs(3));
    let _ = viewer_orch.disconnect("done", stop).await;
    host_svc.shutdown(stop).await.expect("shutdown host");
    viewer_ep
        .shutdown(stop.as_instant())
        .await
        .expect("viewer ep");
    host_ep.shutdown(stop.as_instant()).await.expect("host ep");
}

#[path = "suites/m1_m4_assist_and_port_forward.rs"]
mod m1_m4_assist_and_port_forward;
