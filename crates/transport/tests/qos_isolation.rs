//! Real four-plane QUIC QoS isolation stress test: Plane 3 fully loaded with 32 MiB of heavy
//! traffic concurrently with Plane 0 control, Plane 1 datagrams and Plane 2 60fps video.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::ports::transport::{PeerTransport, TransportEndpoint};
use nndesk_domain::TransferId;
use nndesk_protocol::{
    BulkChannelKind, BulkFrame, ControlMessage, DatagramPacket, FileTransferFrame, FrameFlags,
    KeyState, ModifierFlags, ReliableInputEvent, VideoFrameHeader, WireVideoCodec,
    bulk::compute_blake3,
};
use nndesk_transport::{BULK_WRITE_SLICE_BYTES, EndpointConfig, IrohTransportEndpoint};
use uuid::Uuid;

const BULK_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const BULK_CHUNK_BYTES: usize = 256 * 1024;
const VIDEO_DELTA_BYTES: usize = 24 * 1024;
const VIDEO_KEYFRAME_BYTES: usize = 48 * 1024;

/// Computes a percentile value (milliseconds) of an ascending slice, used to report measured
/// P50/P95 control plane latency.
fn percentile_ms(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Fully loaded four-plane QoS isolation stress test with real dual Iroh Endpoints:
/// - Plane 3 keeps pushing a 32 MiB file stream at full speed and checks BLAKE3 integrity on the
///   receiver;
/// - Plane 0 does a Ping/Pong round trip and a reliable key press every 10ms, measuring P50/P95/Max
///   latency;
/// - Plane 1 sends mouse move datagrams at high frequency every 5ms;
/// - Plane 2 keeps pushing video frames at a 60fps beat (including periodic IDR keyframes);
/// verifies that heavy Plane 3 traffic never starves Planes 0/1/2, and that all streams and
/// connections are reclaimed cleanly within bounded deadlines.
#[tokio::test]
async fn plane3_heavy_file_transfer_preserves_control_datagram_and_video_qos()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(BULK_WRITE_SLICE_BYTES, 16 * 1024);

    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let connect_deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, connect_deadline),
        host_ep.accept_peer()
    );
    let viewer = Arc::new(viewer_res?);
    let host = Arc::new(host_res?);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let bulk_done = Arc::new(AtomicBool::new(false));

    // Generates a 32 MiB deterministic large file and precomputes the expected BLAKE3 digest.
    let mut bulk_data = vec![0u8; BULK_TOTAL_BYTES];
    for (idx, byte) in bulk_data.iter_mut().enumerate() {
        *byte = ((idx.wrapping_mul(31) ^ (idx >> 8)) & 0xFF) as u8;
    }
    let expected_hash = compute_blake3(&bulk_data);
    let transfer_id = TransferId(Uuid::new_v4());

    // First open the Plane 3 bulk file substream and pair both ends.
    let (bulk_client_res, bulk_host_res) = tokio::join!(
        viewer.open_bulk_stream(BulkChannelKind::FileTransfer),
        host.accept_bulk_stream()
    );
    let bulk_client = bulk_client_res?;
    let (accepted_kind, bulk_host) = bulk_host_res?.ok_or("未接受到 Plane 3 文件批量子流")?;
    assert_eq!(accepted_kind, BulkChannelKind::FileTransfer);

    // 1) Host Plane 0 control echo task: replies Pong immediately on Ping, and counts reliable key
    //    press events.
    let host_ctrl = Arc::clone(&host);
    let key_events_rx = Arc::new(AtomicU64::new(0));
    let key_events_rx_task = Arc::clone(&key_events_rx);
    let host_ctrl_task = tokio::spawn(async move {
        while let Ok(Some(msg)) = host_ctrl.recv_control().await {
            match msg {
                ControlMessage::Ping { seq, client_ts_us } => {
                    if host_ctrl
                        .send_control(&ControlMessage::Pong {
                            seq,
                            client_ts_us,
                            host_rx_us: client_ts_us,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                ControlMessage::InputReliable(_) => {
                    key_events_rx_task.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
    });

    // 2) Host Plane 1 datagram receive statistics task.
    let host_dgram = Arc::clone(&host);
    let dgram_rx_count = Arc::new(AtomicU64::new(0));
    let dgram_rx_task_counter = Arc::clone(&dgram_rx_count);
    let host_dgram_task = tokio::spawn(async move {
        while let Ok(Some(pkt)) = host_dgram.recv_datagram().await {
            if matches!(pkt, DatagramPacket::MouseMove { .. }) {
                dgram_rx_task_counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    // 3) Viewer Plane 2 video frame receive statistics task.
    let viewer_video = Arc::clone(&viewer);
    let video_rx_frames = Arc::new(AtomicU64::new(0));
    let video_rx_bytes = Arc::new(AtomicU64::new(0));
    let video_rx_frames_task = Arc::clone(&video_rx_frames);
    let video_rx_bytes_task = Arc::clone(&video_rx_bytes);
    let viewer_video_task = tokio::spawn(async move {
        while let Ok(Some(frame)) = viewer_video.recv_video_frame().await {
            video_rx_frames_task.fetch_add(1, Ordering::Relaxed);
            video_rx_bytes_task.fetch_add(frame.payload.len() as u64, Ordering::Relaxed);
        }
    });

    // 4) Host Plane 2 continuous 60fps video push task.
    let host_video = Arc::clone(&host);
    let stop_video = Arc::clone(&stop_flag);
    let video_tx_frames = Arc::new(AtomicU64::new(0));
    let video_tx_frames_task = Arc::clone(&video_tx_frames);
    let host_video_task = tokio::spawn(async move {
        let delta_payload = vec![0x33u8; VIDEO_DELTA_BYTES];
        let keyframe_payload = vec![0x77u8; VIDEO_KEYFRAME_BYTES];
        let mut interval = tokio::time::interval(Duration::from_micros(16_667));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut seq = 1u64;
        while !stop_video.load(Ordering::Relaxed) {
            interval.tick().await;
            let is_kf = seq == 1 || seq.is_multiple_of(30);
            let payload = if is_kf {
                &keyframe_payload
            } else {
                &delta_payload
            };
            let flags = if is_kf {
                FrameFlags::empty()
                    .with(FrameFlags::KEY_FRAME)
                    .with(FrameFlags::END_OF_ACCESS_UNIT)
            } else {
                FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
            };
            let header = VideoFrameHeader::new(
                seq,
                seq * 16_667,
                0,
                WireVideoCodec::Hevc,
                flags,
                payload.len() as u32,
            );
            if host_video.send_video_frame(&header, payload).await.is_err() {
                break;
            }
            video_tx_frames_task.fetch_add(1, Ordering::Relaxed);
            seq += 1;
        }
    });

    // 5) Viewer Plane 1 high-frequency mouse move datagram task.
    let viewer_dgram = Arc::clone(&viewer);
    let stop_dgram = Arc::clone(&stop_flag);
    let viewer_dgram_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut seq = 1u32;
        while !stop_dgram.load(Ordering::Relaxed) {
            interval.tick().await;
            let pkt = DatagramPacket::MouseMove {
                seq,
                display_id: 0,
                x_norm: (seq % 65535) as u16,
                y_norm: ((seq * 3) % 65535) as u16,
            };
            if viewer_dgram.send_datagram(&pkt).await.is_err() {
                break;
            }
            seq = seq.wrapping_add(1);
        }
    });

    // 6) Viewer Plane 0 control plane latency sampling task (lasting at least until the 32 MiB
    //    transfer completes and >= 25 samples are taken).
    let viewer_ctrl = Arc::clone(&viewer);
    let bulk_done_for_ctrl = Arc::clone(&bulk_done);
    let viewer_ctrl_task = tokio::spawn(async move {
        let mut rtts_ms = Vec::new();
        let mut seq = 1u64;
        loop {
            if bulk_done_for_ctrl.load(Ordering::Acquire) && rtts_ms.len() >= 25 {
                break;
            }
            let started = Instant::now();
            let key_event = ControlMessage::InputReliable(ReliableInputEvent::Key {
                scancode: 0x1E,
                hid_usage: Some(0x04),
                state: if seq.is_multiple_of(2) {
                    KeyState::Released
                } else {
                    KeyState::Pressed
                },
                modifiers: ModifierFlags::default(),
            });
            viewer_ctrl.send_control(&key_event).await?;
            viewer_ctrl
                .send_control(&ControlMessage::Ping {
                    seq,
                    client_ts_us: seq * 10_000,
                })
                .await?;
            let reply = tokio::time::timeout(Duration::from_secs(3), viewer_ctrl.recv_control())
                .await
                .map_err(|_| {
                    nndesk_application::AppError::Timeout("Plane 0 Ping 超时".to_owned())
                })??;
            match reply {
                Some(ControlMessage::Pong { seq: got_seq, .. }) if got_seq == seq => {
                    rtts_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                }
                other => {
                    return Err(nndesk_application::AppError::Transport(format!(
                        "Plane 0 控制面收到非预期回包：{other:?}"
                    )));
                }
            }
            seq += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<Vec<f64>, nndesk_application::AppError>(rtts_ms)
    });

    // 7) Plane 3 full-speed 32 MiB file send/receive concurrent task.
    let bulk_start = Instant::now();
    let bulk_recv_task = tokio::spawn(async move {
        let mut hasher = blake3::Hasher::new();
        let mut total_rx = 0usize;
        let mut completed_hash = None;
        while let Some(frame) = bulk_host.recv_frame().await? {
            match frame {
                BulkFrame::FileTransfer(FileTransferFrame::Offer { .. }) => {}
                BulkFrame::FileTransfer(FileTransferFrame::Chunk { data, .. }) => {
                    hasher.update(&data);
                    total_rx += data.len();
                }
                BulkFrame::FileTransfer(FileTransferFrame::Complete { blake3_hash, .. }) => {
                    completed_hash = Some(blake3_hash);
                    break;
                }
                other => {
                    return Err(nndesk_application::AppError::Transport(format!(
                        "Plane 3 收到非预期文件帧：{other:?}"
                    )));
                }
            }
        }
        let actual_hash = *hasher.finalize().as_bytes();
        Ok::<(usize, [u8; 32], Option<[u8; 32]>), nndesk_application::AppError>((
            total_rx,
            actual_hash,
            completed_hash,
        ))
    });

    bulk_client
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Offer {
            transfer_id,
            file_name: "stress-32m.bin".to_owned(),
            remote_path: "C:\\temp\\stress-32m.bin".to_owned(),
            total_bytes: BULK_TOTAL_BYTES as u64,
            chunk_size: BULK_CHUNK_BYTES as u32,
            blake3_hash: expected_hash,
        }))
        .await?;
    for (idx, chunk) in bulk_data.chunks(BULK_CHUNK_BYTES).enumerate() {
        bulk_client
            .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                transfer_id,
                offset: (idx * BULK_CHUNK_BYTES) as u64,
                data: chunk.to_vec(),
            }))
            .await?;
    }
    bulk_client
        .send_frame(&BulkFrame::FileTransfer(FileTransferFrame::Complete {
            transfer_id,
            blake3_hash: expected_hash,
        }))
        .await?;
    bulk_client.close().await?;

    let (total_rx, actual_hash, completed_hash) =
        tokio::time::timeout(Duration::from_secs(30), bulk_recv_task).await???;
    let bulk_elapsed = bulk_start.elapsed();
    bulk_done.store(true, Ordering::Release);

    let mut ctrl_rtts = tokio::time::timeout(Duration::from_secs(10), viewer_ctrl_task).await???;
    stop_flag.store(true, Ordering::Relaxed);

    let _ = host_video_task.await;
    let _ = viewer_dgram_task.await;

    ctrl_rtts.sort_by(f64::total_cmp);
    let ctrl_p50_ms = percentile_ms(&ctrl_rtts, 0.50);
    let ctrl_p95_ms = percentile_ms(&ctrl_rtts, 0.95);
    let ctrl_max_ms = ctrl_rtts.last().copied().unwrap_or(0.0);

    let total_elapsed_secs = bulk_start.elapsed().as_secs_f64().max(0.001);
    let bulk_mbps =
        (BULK_TOTAL_BYTES as f64 * 8.0 / 1_000_000.0) / bulk_elapsed.as_secs_f64().max(0.001);
    let v_tx = video_tx_frames.load(Ordering::Relaxed);
    let v_rx = video_rx_frames.load(Ordering::Relaxed);
    let v_bytes = video_rx_bytes.load(Ordering::Relaxed);
    let video_mbps = (v_bytes as f64 * 8.0 / 1_000_000.0) / total_elapsed_secs;
    let dgram_rx = dgram_rx_count.load(Ordering::Relaxed);
    let keys_rx = key_events_rx.load(Ordering::Relaxed);
    let video_metrics = host.video_queue_metrics();

    println!(
        "QOS_ISOLATION_METRICS bulk_mib=32 bulk_elapsed_ms={:.1} bulk_mbps={:.1} ctrl_samples={} ctrl_p50_ms={:.2} ctrl_p95_ms={:.2} ctrl_max_ms={:.2} keys_rx={} dgram_rx={} video_tx={} video_rx={} video_mbps={:.2} video_send_drops={}",
        bulk_elapsed.as_secs_f64() * 1000.0,
        bulk_mbps,
        ctrl_rtts.len(),
        ctrl_p50_ms,
        ctrl_p95_ms,
        ctrl_max_ms,
        keys_rx,
        dgram_rx,
        v_tx,
        v_rx,
        video_mbps,
        video_metrics.total_send_drops(),
    );

    assert_eq!(total_rx, BULK_TOTAL_BYTES);
    assert_eq!(actual_hash, expected_hash);
    assert_eq!(completed_hash, Some(expected_hash));
    assert!(
        ctrl_rtts.len() >= 25,
        "Plane 0 控制面应完成足够采样，实际 {}",
        ctrl_rtts.len()
    );
    assert!(
        ctrl_p95_ms < 80.0,
        "Plane 3 满载 32 MiB 期间 Plane 0 控制面 P95 延迟不应劣化：p95={ctrl_p95_ms:.2}ms"
    );
    assert!(
        keys_rx >= 25,
        "Plane 0 可靠按键事件未完整送达：keys_rx={keys_rx}"
    );
    assert!(
        dgram_rx >= 10,
        "Plane 1 鼠标 Datagram 在满载期间不应被饿死：dgram_rx={dgram_rx}"
    );
    assert!(
        v_rx >= 10,
        "Plane 2 60fps 视频帧在满载期间不应被饿死：video_rx={v_rx}"
    );

    // Closes connections and background tasks within a bound, verifying no zombie tasks remain.
    let close_deadline = Instant::now() + Duration::from_secs(5);
    viewer.close("qos test complete", close_deadline).await?;
    host.close("qos test complete", close_deadline).await?;
    let _ = tokio::time::timeout(Duration::from_secs(2), host_ctrl_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), host_dgram_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), viewer_video_task).await;
    viewer_ep.shutdown(close_deadline).await?;
    host_ep.shutdown(close_deadline).await?;
    Ok(())
}
