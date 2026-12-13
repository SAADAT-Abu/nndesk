//! Wave 1A 无头被控端真实 TCP 端口转发与 64 KiB 流式文件接收测试子集。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::transport::BulkStream;

/// 每个阶段共享固定预算，分片到达不续期，超时和底层错误都带阶段名返回。
async fn stage<Output, Failure: std::fmt::Display>(
    name: &str,
    operation: impl Future<Output = Result<Output, Failure>>,
) -> Result<Output, String> {
    tokio::time::timeout(Duration::from_secs(15), operation)
        .await
        .map_err(|_| format!("{name} 超时（15 秒）"))?
        .map_err(|err| format!("{name} 失败：{err}"))
}

/// 由父任务持有连接和临时目录，子任务断言失败时仍逐项关闭，保留原始失败和全部清理错误。
/// 在握手前创建默认下载目录，让文件守卫能同时登记临时路径别名及其规范路径。
#[tokio::test]
async fn headless_host_real_tcp_port_forward_and_streaming_file_transfer() -> TestResult {
    let tmp = TempDirGuard::new("bulk")?;
    let layout = DataDirLayout::from_root(tmp.path().to_path_buf())?;
    let downloads = layout.root().join("downloads");
    fs::create_dir_all(&downloads)?;
    let master_key = Arc::new(MemoryMasterKeyProvider::with_key([0x22u8; 32]));
    let vdisp = Arc::new(MockVirtualDisplay::default());
    let injector_log = Arc::new(Mutex::new(Vec::new()));
    let sys_adapter =
        SystemControlAdapter::with_backend(Arc::new(ConfigurableSystemControlBackend::new(false)));

    let host = stage(
        "启动回环被控端",
        HeadlessHostRuntime::start(
            &tokio::runtime::Handle::current(),
            build_test_host_config(
                layout,
                master_key,
                vdisp,
                sys_adapter,
                injector_log,
                None,
                None,
            ),
        ),
    )
    .await?;
    let mut endpoint = None;
    let mut active = None;
    let result: TestResult = async {
        let viewer = Arc::new(
            stage(
                "绑定回环主控端",
                IrohTransportEndpoint::bind(EndpointConfig::loopback()),
            )
            .await?,
        );
        endpoint = Some(Arc::clone(&viewer));
        let (transport, granted) = connect_tools(&host, viewer).await?;
        active = Some(Arc::clone(&transport));
        tokio::spawn(async move {
            assert_eq!(granted, AccessMode::FullControl, "工具会话授权");
            check_port_forward(&*transport).await?;
            stage(
                "300 KB 分块上传及落盘",
                check_upload(&*transport, &downloads),
            )
            .await?;
            stage("篡改摘要拒绝", check_corruption(&*transport, &downloads)).await?;
            stage("穿越文件名拒绝", check_escape(&*transport)).await
        })
        .await??;
        Ok(())
    }
    .await;

    let mut failures = Vec::new();
    if let Err(err) = result {
        failures.push(err.to_string());
    }
    if let Some(transport) = active
        && let Err(err) = stage(
            "关闭工具连接",
            transport.close("done", Instant::now() + Duration::from_secs(2)),
        )
        .await
    {
        failures.push(err);
    }
    if let Some(viewer) = endpoint
        && let Err(err) = stage(
            "关闭主控端",
            viewer.shutdown(Instant::now() + Duration::from_secs(2)),
        )
        .await
    {
        failures.push(err);
    }
    if let Err(err) = stage(
        "关闭被控端",
        host.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5))),
    )
    .await
    {
        failures.push(err);
    }
    if !failures.is_empty() {
        return Err(failures.join("；").into());
    }
    Ok(())
}

/// 与生产工具连接一样清空视频能力，保留真实临时 PIN 鉴权和批量流，避免启动无人消费的编码桥。
async fn connect_tools(
    host: &HeadlessHostRuntime,
    viewer: Arc<IrohTransportEndpoint>,
) -> Result<(Arc<dyn PeerTransport>, AccessMode), Box<dyn Error>> {
    let mut profile = StreamProfile::balanced();
    profile.audio_enabled = false;
    profile.clipboard_sync = false;
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs.clear();

    let viewer_orch = ViewerSessionOrchestrator::new(
        viewer,
        host.local_endpoint_id(),
        None,
        AccessMode::FullControl,
        profile.clone(),
    )?;
    let session = stage(
        "临时 PIN 工具会话握手",
        viewer_orch.connect(
            ViewerConnectRequest {
                target: host.endpoint().local_peer_address()?,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile,
                auth_method: AuthMethod::TemporaryPin,
                credential: host.initial_pin().as_bytes().to_vec(),
                capabilities: caps,
                client_name: "Bulk-Viewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(10)),
        ),
    )
    .await?;
    let transport = viewer_orch
        .active_transport()
        .ok_or("建链后必须持有活跃传输句柄")?;

    Ok((transport, session.access_mode))
}

/// 回显与隧道在同一任务内并发，隧道操作各自限时，完成后才单独计时等待回显端 EOF。
/// 任一侧出错或断言失败都会释放另一侧的套接字，正常 EOF 先到也要等隧道完成校验。
async fn check_port_forward(transport: &dyn PeerTransport) -> Result<(), String> {
    let listener = stage("监听 TCP 回环", TcpListener::bind("127.0.0.1:0")).await?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("读取回环端口：{err}"))?
        .port();
    let echo = async {
        let (mut socket, _) = listener.accept().await?;
        let mut buffer = [0u8; 4096];
        loop {
            let count = socket.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<(), std::io::Error>(());
            }
            socket.write_all(&buffer[..count]).await?;
        }
    };
    let tunnel = check_tunnel(transport, port);
    tokio::pin!(echo, tunnel);
    tokio::select! {
        result = &mut tunnel => {
            result?;
            stage("等待 TCP 回显端 EOF", echo).await
        }
        result = &mut echo => {
            result.map_err(|err| format!("TCP 回显服务失败：{err}"))?;
            tunnel.await
        }
    }
}

/// 通过真实服务端确认目标已连接，再分别限定两批载荷的往返时间。
async fn check_tunnel(transport: &dyn PeerTransport, echo_port: u16) -> Result<(), String> {
    let pf_stream = stage(
        "打开端口转发流",
        transport.open_bulk_stream(BulkChannelKind::PortForward),
    )
    .await?;
    let stream_id = 42u64;
    stage(
        "发送 TCP Open",
        pf_stream.send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
            stream_id,
            rule_id: Uuid::new_v4(),
            protocol: PortProtocol::Tcp,
            target_host: "127.0.0.1".to_owned(),
            target_port: echo_port,
        })),
    )
    .await?;
    let ack = stage("接收 TCP OpenAck", pf_stream.recv_frame()).await?;
    assert_eq!(
        ack,
        Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
            stream_id,
            accepted: true,
            reason: None,
        }))
    );

    stage(
        "TCP 短消息回环",
        check_echo(&*pf_stream, stream_id, b"nndesk-real-tcp-tunnel-ping-1"),
    )
    .await?;
    stage(
        "TCP 20000 字节回环",
        check_echo(&*pf_stream, stream_id, &[0xAB; 20_000]),
    )
    .await?;
    stage(
        "发送 TCP Close",
        pf_stream.send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
            stream_id,
            reason: Some("done".to_owned()),
        })),
    )
    .await?;
    stage("关闭端口转发流", pf_stream.close()).await
}

/// TCP 没有消息边界，短包也可能分片；每帧必须属于同一流，整批比较同时拒绝多余字节。
async fn check_echo(
    stream: &dyn BulkStream,
    stream_id: u64,
    expected: &[u8],
) -> Result<(), AppError> {
    stream
        .send_frame(&BulkFrame::PortForward(PortForwardFrame::Data {
            stream_id,
            payload: expected.to_vec(),
        }))
        .await?;
    let mut received = Vec::with_capacity(expected.len());
    while received.len() < expected.len() {
        match stream.recv_frame().await? {
            Some(BulkFrame::PortForward(PortForwardFrame::Data {
                stream_id: id,
                payload,
            })) if id == stream_id && !payload.is_empty() => {
                received.extend_from_slice(&payload);
            }
            other => {
                return Err(AppError::Transport(format!(
                    "端口转发回环收到非预期帧：{other:?}"
                )));
            }
        }
    }
    assert_eq!(received, expected, "TCP 回环 {} 字节", expected.len());
    Ok(())
}

/// 保留真实 64 KiB 分块发送和磁盘全量比对，避免只凭传输计数判定成功。
async fn check_upload(transport: &dyn PeerTransport, downloads: &Path) -> Result<(), AppError> {
    let payload: Vec<u8> = (0..300_000usize)
        .map(|i| ((i.wrapping_mul(37) + 11) & 0xFF) as u8)
        .collect();
    let ft_svc = FileTransferService::new();
    let ft_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let completed = ft_svc
        .send_bytes(
            &*ft_stream,
            "streaming-300k.bin".to_owned(),
            "local.bin".to_owned(),
            "streaming-300k.bin".to_owned(),
            &payload,
            Some(64 * 1024),
        )
        .await?;
    assert_eq!(
        completed.transferred_bytes,
        payload.len() as u64,
        "上传字节计数"
    );
    ft_stream.close().await?;

    let saved_path = downloads.join("streaming-300k.bin");
    let saved_bytes = tokio::fs::read(&saved_path)
        .await
        .map_err(|err| AppError::Storage(err.to_string()))?;
    assert_eq!(saved_bytes, payload, "下载目录落盘内容");
    Ok(())
}

/// 先确认服务端接受上传，再验证错误摘要触发拒绝且不发布文件，防止权限拒绝造成假阳性。
async fn check_corruption(transport: &dyn PeerTransport, downloads: &Path) -> Result<(), AppError> {
    let bad_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let bad_id = nndesk_domain::TransferId::new();
    let bad_data = b"corrupted-payload".to_vec();
    let wrong_hash = [0xEEu8; 32];
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: bad_id,
            file_name: "corrupted.bin".to_owned(),
            remote_path: "corrupted.bin".to_owned(),
            total_bytes: bad_data.len() as u64,
            chunk_size: 64 * 1024,
            blake3_hash: wrong_hash,
        }))
        .await?;
    let acceptance = bad_stream.recv_frame().await?;
    assert!(
        matches!(
            acceptance,
            Some(BulkFrame::FileTransfer(FileTransferFrame::Accept { transfer_id, .. })) if transfer_id == bad_id
        ),
        "篡改摘要用例应先接受上传：{acceptance:?}"
    );
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
            transfer_id: bad_id,
            offset: 0,
            data: bad_data,
        }))
        .await?;
    bad_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id: bad_id,
            blake3_hash: wrong_hash,
        }))
        .await?;
    let rejection = bad_stream.recv_frame().await?;
    assert!(
        matches!(
            rejection,
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { transfer_id, .. })) if transfer_id == bad_id
        ),
        "完成上传后应拒绝错误摘要：{rejection:?}"
    );
    assert_eq!(
        bad_stream.recv_frame().await?,
        None,
        "拒绝后服务端应清理临时文件并结束流"
    );
    assert!(!downloads.join("corrupted.bin").exists());
    bad_stream.close().await
}

/// 首帧必须直接拒绝当前穿越请求，不能接受后再以传输失败代替路径校验。
async fn check_escape(transport: &dyn PeerTransport) -> Result<(), AppError> {
    let escape_stream = transport
        .open_bulk_stream(BulkChannelKind::FileTransfer)
        .await?;
    let esc_id = nndesk_domain::TransferId::new();
    escape_stream
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id: esc_id,
            file_name: "../evil.txt".to_owned(),
            remote_path: "../evil.txt".to_owned(),
            total_bytes: 4,
            chunk_size: 64 * 1024,
            blake3_hash: compute_blake3(b"evil"),
        }))
        .await?;
    let rejection = escape_stream.recv_frame().await?;
    assert!(
        matches!(
            rejection,
            Some(BulkFrame::FileTransfer(FileTransferFrame::Reject { transfer_id, .. })) if transfer_id == esc_id
        ),
        "穿越文件名应在接受前被拒绝：{rejection:?}"
    );
    escape_stream.close().await
}
