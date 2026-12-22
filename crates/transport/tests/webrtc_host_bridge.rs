//! End-to-end integration tests of the optional `webrtc-host` `str0m` Sans-IO P2P bridge:
//! RFC 3758 PR-SCTP (`ordered = false, maxRetransmits = 0`) + 15KiB fragment reassembly,
//! per-display P-frame lock self-healing on fragment loss,
//! the 1.8s initial frame hold, the 2.5s unobtrusive soft fallback and real ICE RTT sampling.
//!
//! @author kongweiguang

#![cfg(feature = "webrtc-host")]

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nndesk_domain::TransferId;
use nndesk_protocol::{
    BulkChannelKind, BulkFrame, ControlMessage, DatagramPacket, FileTransferFrame,
    RemoteTerminalFrame, WEBRTC_MAX_CHUNK_PAYLOAD, WebRtcChannelKind, WebRtcReassembler,
    WebRtcSignalKind, decode_control_frame, decode_webrtc_bulk_mux, encode_control_frame,
    encode_webrtc_bulk_mux, split_webrtc_message,
};
use nndesk_transport::{
    VideoChunkFeedOutcome, WEBRTC_INITIAL_VIDEO_HOLD, WebRtcHostBridge, WebRtcHostBridgeConfig,
    WebRtcInboundEvent, WebRtcVideoRxGate, add_standard_offer_channels,
    media_pr_sctp_channel_config,
};
use str0m::{
    Candidate, Event, Input, Output, Rtc,
    change::SdpAnswer,
    channel::ChannelId,
    net::{Protocol, Receive},
};
use tokio::{net::UdpSocket, sync::mpsc};
use uuid::Uuid;

#[path = "support/webrtc_fixtures.rs"]
mod fixtures;
#[path = "support/webrtc_lifecycle.rs"]
mod lifecycle;
use fixtures::{expect_fallback, make_video_header};

/// Verifies that `nndesk-media` PR-SCTP is configured as `ordered = false, maxRetransmits = 0`,
/// and that when one display loses a fragment `WebRtcVideoRxGate` locks only the later P-frames of
/// that `display_id` and requests a per-display IDR,
/// while the other display's P-frames keep displaying with zero blocking, unlocking and healing
/// automatically after a new IDR arrives.
#[test]
fn pr_sctp_channel_config_and_per_display_dropped_chunk_pframe_lock_self_heal() {
    let media_cfg = media_pr_sctp_channel_config();
    assert!(!media_cfg.ordered, "nndesk-media MUST set ordered = false");
    assert_eq!(
        media_cfg.reliability,
        str0m::channel::Reliability::MaxRetransmits { retransmits: 0 },
        "nndesk-media MUST enforce RFC 3758 maxRetransmits = 0"
    );

    let mut gate = WebRtcVideoRxGate::new();
    let make_wire = |display_id: u16, seq: u64, key: bool, len: usize| -> Vec<u8> {
        let hdr = make_video_header(display_id, seq, key, len);
        let mut wire = hdr.to_bytes().expect("hdr").to_vec();
        wire.extend(vec![0x5a; len]);
        wire
    };

    for (disp, msg_id) in [(0_u16, 1_u32), (1_u16, 2_u32)] {
        let wire = make_wire(disp, 1, true, 1024);
        let chunks = split_webrtc_message(WebRtcChannelKind::Video, msg_id, &wire).expect("sp");
        let out = gate.feed_chunk(&chunks[0]).expect("feed idr");
        assert!(matches!(out, VideoChunkFeedOutcome::Frame { .. }));
    }

    // Secondary display 1's 3-fragment large P-frame loses the middle fragment 1, and the next
    // P-frame arriving right after triggers missing fragment detection.
    let p_multi_disp1 = make_wire(1, 2, false, WEBRTC_MAX_CHUNK_PAYLOAD * 2 + 500);
    let chunks_lost =
        split_webrtc_message(WebRtcChannelKind::Video, 10, &p_multi_disp1).expect("3 chunks");
    assert_eq!(chunks_lost.len(), 3);
    let _ = gate.feed_chunk(&chunks_lost[0]).expect("chunk 0");

    let p_next_disp1 = make_wire(1, 3, false, 800);
    let chunks_next_disp1 =
        split_webrtc_message(WebRtcChannelKind::Video, 11, &p_next_disp1).expect("1 chunk");
    match gate
        .feed_chunk(&chunks_next_disp1[0])
        .expect("detect gap on display 1")
    {
        VideoChunkFeedOutcome::BufferedOrLocked { request_idr_for } => {
            assert_eq!(
                request_idr_for,
                Some(1),
                "gap on display 1 must request IDR strictly for display 1"
            );
        }
        other => panic!("display 1 P-frame after dropped chunk must be locked: {other:?}"),
    }
    assert!(gate.is_display_locked(1));
    assert!(!gate.is_display_locked(0));

    // Primary display 0's regular P-frames are completely unaffected by secondary display 1's lock.
    let p_disp0 = make_wire(0, 2, false, 900);
    let chunks_disp0 =
        split_webrtc_message(WebRtcChannelKind::Video, 12, &p_disp0).expect("disp0 chunk");
    match gate.feed_chunk(&chunks_disp0[0]).expect("disp0 pass") {
        VideoChunkFeedOutcome::Frame { frame, .. } => {
            assert_eq!(frame.header.display_id, 0);
            assert_eq!(frame.header.frame_seq, 2);
        }
        other => panic!("display 0 P-frame must never be blocked: {other:?}"),
    }

    // Secondary display 1 unlocks and recovers immediately after receiving a brand-new
    // multi-fragment IDR.
    let idr_disp1 = make_wire(1, 4, true, WEBRTC_MAX_CHUNK_PAYLOAD * 2 + 200);
    let idr_chunks =
        split_webrtc_message(WebRtcChannelKind::Video, 13, &idr_disp1).expect("idr chunks");
    for (idx, ch) in idr_chunks.iter().enumerate() {
        let res = gate.feed_chunk(ch).expect("feed recovery idr");
        if idx + 1 < idr_chunks.len() {
            assert!(matches!(
                res,
                VideoChunkFeedOutcome::BufferedOrLocked { .. }
            ));
        } else {
            assert!(matches!(res, VideoChunkFeedOutcome::Frame { .. }));
        }
    }
    assert!(!gate.is_display_locked(1));
}

/// Shortens both deadlines to verify the separate lifecycle; after the hard timeout the signalling
/// channel close confirms the task exited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_host_bridge_enforces_1800ms_initial_hold_and_emits_soft_fallback() {
    let mut offerer = Rtc::builder().build(Instant::now());
    let browser_sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let cand = Candidate::host(browser_sock.local_addr().expect("addr"), "udp").expect("cand");
    offerer.add_local_candidate(cand);
    let mut change = offerer.sdp_api();
    let _ = add_standard_offer_channels(&mut change);
    let (offer, _pending) = change.apply().expect("offer");

    let (sig_tx, mut sig_rx) = mpsc::channel(16);
    let (in_tx, mut in_rx) = mpsc::channel(16);
    let cfg = WebRtcHostBridgeConfig {
        enable_stun: false,
        initial_hold_duration: WEBRTC_INITIAL_VIDEO_HOLD,
        soft_fallback_timeout: Duration::from_millis(180),
        hard_negotiation_timeout: Duration::from_secs(2),
        command_queue_capacity: 16,
    };
    let (bridge, _answer_sdp) = WebRtcHostBridge::accept_offer(
        &offer.to_sdp_string(),
        sig_tx,
        in_tx,
        Arc::new(|_| {}),
        cfg,
    )
    .await
    .expect("accept offer");

    let first_sig = sig_rx.recv().await.expect("answer signal");
    assert!(matches!(
        first_sig,
        ControlMessage::WebRtcSignal {
            kind: WebRtcSignalKind::Answer,
            ..
        }
    ));
    let base = Instant::now();
    assert!(bridge.should_hold_relay_video_at(base + Duration::from_millis(500)));
    assert!(!bridge.should_hold_relay_video_at(base + Duration::from_millis(1_850)));

    expect_fallback(&mut sig_rx, "soft_timeout").await;
    let inbound_evt = tokio::time::timeout(Duration::from_secs(2), in_rx.recv())
        .await
        .expect("inbound fallback timeout")
        .expect("inbound event");
    assert!(matches!(
        inbound_evt,
        WebRtcInboundEvent::FallbackToRelay { .. }
    ));
    assert!(bridge.is_soft_fallback_active());
    assert!(!bridge.should_hold_relay_video());
    assert!(bridge.is_alive());
    expect_fallback(&mut sig_rx, "hard_timeout").await;
    assert!(!bridge.is_alive());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), sig_rx.recv())
            .await
            .unwrap()
            .is_none()
    );
}

/// Full two-sided `str0m` Offerer <-> `WebRtcHostBridge` UDP loopback end-to-end check:
/// covers `UpgradeReady`, real ICE RTT sampling, `nndesk-ctrl` control frames, >68KiB
/// multi-fragment video frames and audio datagrams, and two-way `nndesk-bulk` 64KiB file chunks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_host_bridge_end_to_end_ctrl_pr_sctp_chunked_video_and_bulk_roundtrip() {
    let browser_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("browser udp"));
    let browser_addr: SocketAddr = browser_sock.local_addr().expect("addr");

    let mut browser_rtc = Rtc::builder()
        .set_stats_interval(Some(Duration::from_millis(100)))
        .build(Instant::now());
    browser_rtc.add_local_candidate(Candidate::host(browser_addr, "udp").expect("cand"));
    let mut change = browser_rtc.sdp_api();
    let (b_ctrl, b_media, b_bulk) = add_standard_offer_channels(&mut change);
    let (offer, pending) = change.apply().expect("build offer");

    let (sig_tx, mut sig_rx) = mpsc::channel(32);
    let (in_tx, mut in_rx) = mpsc::channel(32);
    let (idr, mut idrs) = mpsc::unbounded_channel();
    let (bridge, answer_sdp) = WebRtcHostBridge::accept_offer(
        &offer.to_sdp_string(),
        sig_tx,
        in_tx,
        Arc::new(move |display| idr.send(display).unwrap()),
        WebRtcHostBridgeConfig {
            enable_stun: false,
            soft_fallback_timeout: Duration::from_millis(100),
            ..WebRtcHostBridgeConfig::default()
        },
    )
    .await
    .expect("accept offer");

    let _answer = sig_rx.recv().await.expect("answer");
    expect_fallback(&mut sig_rx, "soft_timeout").await;
    assert!(matches!(
        in_rx.recv().await,
        Some(WebRtcInboundEvent::FallbackToRelay { .. })
    ));
    assert!(bridge.is_alive() && !bridge.should_hold_relay_video());
    for display in [0, 1] {
        assert!(
            !bridge
                .try_send_video_frame(&make_video_header(display, 1, false, 1), &[1])
                .unwrap()
        );
    }

    browser_rtc
        .sdp_api()
        .accept_answer(
            pending,
            SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer"),
        )
        .expect("accept answer");

    let browser_rx_frames: Arc<Mutex<Vec<(u16, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let browser_rx_bulk: Arc<Mutex<Vec<(BulkChannelKind, u32, BulkFrame)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let browser_frames_clone = Arc::clone(&browser_rx_frames);
    let browser_bulk_clone = Arc::clone(&browser_rx_bulk);
    let sock_driver = Arc::clone(&browser_sock);

    let driver = tokio::spawn(async move {
        let mut open_set = HashMap::<ChannelId, bool>::new();
        let mut ctrl_r = WebRtcReassembler::default();
        let mut media_gate = WebRtcVideoRxGate::new();
        let mut bulk_r = WebRtcReassembler::default();
        let mut sent_initial = false;
        let mut msg_seq = 100_u32;
        let mut buf = vec![0u8; 2048];

        loop {
            let timeout = loop {
                match browser_rtc.poll_output().expect("browser poll") {
                    Output::Timeout(t) => break t,
                    Output::Transmit(tx) => {
                        let _ = sock_driver.send_to(&tx.contents, tx.destination).await;
                    }
                    Output::Event(Event::ChannelOpen(cid, _)) => {
                        open_set.insert(cid, true);
                    }
                    Output::Event(Event::ChannelData(cd)) => {
                        if cd.id == b_ctrl {
                            if let Ok(Some((WebRtcChannelKind::Control, framed))) =
                                ctrl_r.push(&cd.data)
                                && let Ok(ControlMessage::Ping { seq, client_ts_us }) =
                                    decode_control_frame(&framed)
                            {
                                let pong = encode_control_frame(&ControlMessage::Pong {
                                    seq,
                                    client_ts_us,
                                    host_rx_us: client_ts_us + 1500,
                                })
                                .expect("pong");
                                let chunks = split_webrtc_message(
                                    WebRtcChannelKind::Control,
                                    msg_seq,
                                    &pong,
                                )
                                .expect("chunks");
                                msg_seq += 1;
                                if let Some(mut ch) = browser_rtc.channel(b_ctrl) {
                                    for c in &chunks {
                                        let _ = ch.write(true, c);
                                    }
                                }
                            }
                        } else if cd.id == b_media {
                            if let Ok(VideoChunkFeedOutcome::Frame { frame, .. }) =
                                media_gate.feed_chunk(&cd.data)
                            {
                                browser_frames_clone
                                    .lock()
                                    .expect("lock")
                                    .push((frame.header.display_id, frame.payload.len()));
                            }
                        } else if cd.id == b_bulk
                            && let Ok(Some((WebRtcChannelKind::Bulk, mux))) = bulk_r.push(&cd.data)
                            && let Ok(decoded) = decode_webrtc_bulk_mux(&mux)
                        {
                            browser_bulk_clone.lock().expect("lock").push(decoded);
                        }
                    }
                    Output::Event(_) => {}
                }
            };

            if !sent_initial
                && open_set.contains_key(&b_ctrl)
                && open_set.contains_key(&b_media)
                && open_set.contains_key(&b_bulk)
            {
                sent_initial = true;
                let unsub =
                    encode_control_frame(&ControlMessage::UnsubscribeDisplay { display_id: 1 })
                        .expect("ctrl");
                for c in split_webrtc_message(WebRtcChannelKind::Control, 1, &unsub).expect("c") {
                    let _ = browser_rtc.channel(b_ctrl).expect("ch").write(true, &c);
                }
                let mux = encode_webrtc_bulk_mux(
                    BulkChannelKind::RemoteTerminal,
                    1,
                    &BulkFrame::RemoteTerminal(RemoteTerminalFrame::Resize {
                        session_id: "term-1".to_owned(),
                        rows: 40,
                        cols: 120,
                    }),
                )
                .expect("mux");
                for c in split_webrtc_message(WebRtcChannelKind::Bulk, 2, &mux).expect("b") {
                    let _ = browser_rtc.channel(b_bulk).expect("ch").write(true, &c);
                }
            }

            let wait = timeout
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(1), Duration::from_millis(30));
            tokio::select! {
                Ok((n, src)) = sock_driver.recv_from(&mut buf) => {
                    if let Ok(r) = Receive::new(Protocol::Udp, src, browser_addr, &buf[..n]) {
                        let _ = browser_rtc.handle_input(Input::Receive(Instant::now(), r));
                    }
                }
                _ = tokio::time::sleep(wait) => {
                    let _ = browser_rtc.handle_input(Input::Timeout(Instant::now()));
                }
            }
        }
    });

    let ready = tokio::time::timeout(Duration::from_secs(5), sig_rx.recv())
        .await
        .expect("upgrade timeout")
        .expect("upgrade msg");
    assert!(matches!(
        ready,
        ControlMessage::WebRtcSignal {
            kind: WebRtcSignalKind::UpgradeReady,
            ..
        }
    ));
    assert!(bridge.is_p2p_upgraded());
    assert!(!bridge.is_soft_fallback_active());
    for display in [0, 1] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), idrs.recv())
                .await
                .unwrap(),
            Some(display)
        );
    }
    assert!(!bridge.should_hold_relay_video());

    let mut got_ctrl = false;
    let mut got_bulk = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(3), in_rx.recv())
            .await
            .expect("inbound timeout")
            .expect("inbound")
        {
            WebRtcInboundEvent::Control(ControlMessage::UnsubscribeDisplay { display_id: 1 }) => {
                got_ctrl = true;
            }
            WebRtcInboundEvent::Bulk {
                kind: BulkChannelKind::RemoteTerminal,
                stream_id: 1,
                frame:
                    BulkFrame::RemoteTerminal(RemoteTerminalFrame::Resize {
                        rows: 40,
                        cols: 120,
                        ..
                    }),
            } => {
                got_bulk = true;
            }
            other => panic!("unexpected inbound event: {other:?}"),
        }
    }
    assert!(got_ctrl && got_bulk);

    let big_payload = vec![0x7e_u8; 68 * 1024];
    let hdr = make_video_header(1, 1, true, big_payload.len());
    assert!(
        bridge
            .try_send_video_frame(&hdr, &big_payload)
            .expect("send video")
    );
    assert!(
        bridge
            .try_send_datagram(&DatagramPacket::OpusAudio {
                seq: 1,
                timestamp_us: 20_000,
                channels: 2,
                frame_ms: 20,
                payload: vec![1, 2, 3, 4],
            })
            .await
            .expect("send audio")
    );
    let host_sid = bridge.allocate_host_bulk_stream_id();
    assert_eq!(host_sid, 2);
    // Pushes 96 x 64 KiB = 6.144 MiB back to back through send_bulk_frame().await (beyond the 4 MiB
    // SCTP buffer cap),
    // verifying lossless ChannelBufferedAmountLow end-to-end async backpressure transfer with zero
    // chunk drops and zero reordering!
    let total_bulk_chunks: usize = 96;
    let mut observed_tx = false;
    for idx in 0..total_bulk_chunks {
        let offset = (idx * 64 * 1024) as u64;
        let fill = (idx & 0xff) as u8;
        assert!(
            bridge
                .send_bulk_frame(
                    BulkChannelKind::FileTransfer,
                    host_sid,
                    &BulkFrame::FileTransfer(FileTransferFrame::Chunk {
                        transfer_id: TransferId(Uuid::nil()),
                        offset,
                        data: vec![fill; 64 * 1024],
                    }),
                )
                .await
                .expect("send backpressured 64KiB bulk chunk")
        );
        observed_tx |= bridge.stats_with_jitter().unwrap().0.tx_bitrate_kbps > 0;
    }

    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        let v_ok = !browser_rx_frames.lock().expect("lock").is_empty();
        let b_ok = browser_rx_bulk.lock().expect("lock").len() == total_bulk_chunks;
        observed_tx |= bridge.stats_with_jitter().unwrap().0.tx_bitrate_kbps > 0;
        if v_ok && b_ok && observed_tx && bridge.rtt_ms() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        *browser_rx_frames.lock().expect("lock"),
        vec![(1_u16, 68 * 1024)]
    );
    {
        let received_bulk = browser_rx_bulk.lock().expect("lock");
        assert_eq!(received_bulk.len(), total_bulk_chunks);
        for (idx, (kind, sid, frame)) in received_bulk.iter().enumerate() {
            assert_eq!((*kind, *sid), (BulkChannelKind::FileTransfer, host_sid));
            match frame {
                BulkFrame::FileTransfer(FileTransferFrame::Chunk { offset, data, .. }) => {
                    assert_eq!(*offset, (idx * 64 * 1024) as u64);
                    assert_eq!(data.len(), 64 * 1024);
                    assert_eq!(data[0], (idx & 0xff) as u8);
                }
                other => panic!("unexpected bulk frame at {idx}: {other:?}"),
            }
        }
    }
    assert!(bridge.rtt_ms() >= 1);
    let (live_stats, _jitter) = bridge.stats_with_jitter().expect("live stats");
    assert_eq!(live_stats.rtt_ms, bridge.rtt_ms());
    assert!(observed_tx);
    assert!(live_stats.remote_addr.is_some());

    bridge.shutdown();
    driver.abort();
}
