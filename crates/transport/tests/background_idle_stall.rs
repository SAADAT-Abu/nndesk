//! Regression tests against congestion collapse after long background idle, and Plane 0 bounded
//! FIFO atomic control sending:
//! 1. binds the production `default_congestion_controller_factory()` to verify `cwnd` has zero
//!    decay during idle low-rate keepalive,
//!    with no explicit low `pacing_rate` collapse like experimental BBRv3;
//! 2. verifies on real dual `IrohTransportEndpoint` loopback that clicks and a 400 KiB IDR after
//!    switching back from idle arrive quickly with zero Resets;
//! 3. verifies `IrohPeerTransport::try_enqueue_control` keeps strict FIFO order (preventing
//!    out-of-order UIPI state edges from getting stuck).
//!
//! @author kongweiguang

use std::{
    any::Any,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::{
    Endpoint,
    endpoint::{AckFrequencyConfig, QuicTransportConfig, VarInt, presets},
};
use nndesk_application::ports::transport::{PeerTransport, TransportEndpoint};
use nndesk_protocol::{
    ControlMessage, DatagramPacket, FrameFlags, KeyState, MouseButton, NormalizedCoord,
    ReliableInputEvent, SystemControlKind, VideoFrameHeader, WireVideoCodec,
};
use nndesk_transport::{
    EndpointConfig, IrohTransportEndpoint, VideoRecvEvent, default_congestion_controller_factory,
};
use noq_proto::{
    RttEstimator,
    congestion::{Controller, ControllerFactory, ControllerMetrics},
};

/// Separate observation slot of a single path controller, so the auxiliary path's initial window or
/// probe loss during `iroh` multipath probing cannot pollute the main path's statistics.
struct PathObservation {
    last_cwnd: AtomicU64,
    active_cwnd: AtomicU64,
    min_idle_cwnd: AtomicU64,
    min_idle_pacing: AtomicU64,
}

impl PathObservation {
    fn new() -> Self {
        Self {
            last_cwnd: AtomicU64::new(0),
            active_cwnd: AtomicU64::new(0),
            min_idle_cwnd: AtomicU64::new(u64::MAX),
            min_idle_pacing: AtomicU64::new(u64::MAX),
        }
    }
}

/// Observation wrapper: passes through the production congestion controller and samples the lowest
/// `cwnd` and explicit `pacing_rate` during idle.
struct ObservingController {
    inner: Box<dyn Controller>,
    slot: Arc<PathObservation>,
    observing_idle: Arc<AtomicBool>,
}

impl std::fmt::Debug for ObservingController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl ObservingController {
    fn record(&self) {
        let m = self.inner.metrics();
        self.slot
            .last_cwnd
            .store(m.congestion_window, Ordering::Relaxed);
        if self.observing_idle.load(Ordering::Acquire) {
            self.slot
                .min_idle_cwnd
                .fetch_min(m.congestion_window, Ordering::Relaxed);
            if let Some(rate) = m.pacing_rate {
                self.slot.min_idle_pacing.fetch_min(rate, Ordering::Relaxed);
            }
        }
    }
}

impl Controller for ObservingController {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        self.inner.on_sent(now, bytes, largest_pn);
        self.record();
    }
    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.inner.on_packet_sent(now, bytes, pn);
        self.record();
    }
    fn on_cwnd_limited(&mut self) {
        self.inner.on_cwnd_limited();
    }
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.inner.on_ack(now, sent, bytes, pn, app_limited, rtt);
        self.record();
    }
    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
        self.record();
    }
    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
        largest_lost_pn: u64,
    ) {
        self.inner.on_congestion_event(
            now,
            sent,
            is_persistent_congestion,
            is_ecn,
            lost_bytes,
            largest_lost_pn,
        );
        self.record();
    }
    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {
        self.inner.on_packet_lost(lost_bytes, pn, now);
        self.record();
    }
    fn on_spurious_congestion_event(&mut self) {
        self.inner.on_spurious_congestion_event();
        self.record();
    }
    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
        self.record();
    }
    fn on_ack_frequency_update(
        &mut self,
        ack_eliciting_threshold: u64,
        requested_max_ack_delay: Duration,
    ) {
        self.inner
            .on_ack_frequency_update(ack_eliciting_threshold, requested_max_ack_delay);
    }
    fn window(&self) -> u64 {
        self.inner.window()
    }
    fn metrics(&self) -> ControllerMetrics {
        self.inner.metrics()
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            inner: self.inner.clone_box(),
            slot: Arc::clone(&self.slot),
            observing_idle: Arc::clone(&self.observing_idle),
        })
    }
    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Observation factory wrapping the production `default_congestion_controller_factory()` (pinning
/// the production congestion control choice directly).
///
/// Design: each `ControllerFactory::build` allocates a separate `PathObservation`, isolating window
/// statistics of multipath or migrated paths;
/// `begin_idle_observation` freezes each path's current active `cwnd` before collecting the idle
/// minimum, fully removing auxiliary path probe interference.
struct ObservingProductionFactory {
    inner: Arc<dyn ControllerFactory + Send + Sync>,
    slots: Mutex<Vec<Arc<PathObservation>>>,
    observing_idle: Arc<AtomicBool>,
}

impl ObservingProductionFactory {
    fn wrap_production() -> Arc<Self> {
        Arc::new(Self {
            inner: default_congestion_controller_factory(),
            slots: Mutex::new(Vec::new()),
            observing_idle: Arc::new(AtomicBool::new(false)),
        })
    }

    fn begin_idle_observation(&self) -> u64 {
        let slots = self.slots.lock().expect("slots lock");
        let mut max_active = 0u64;
        for slot in slots.iter() {
            let cwnd = slot.last_cwnd.load(Ordering::Relaxed);
            slot.active_cwnd.store(cwnd, Ordering::Relaxed);
            max_active = max_active.max(cwnd);
        }
        self.observing_idle.store(true, Ordering::Release);
        max_active
    }

    fn primary_idle_summary(&self) -> (u64, u64, u64) {
        let slots = self.slots.lock().expect("slots lock");
        let primary = slots
            .iter()
            .max_by_key(|slot| slot.active_cwnd.load(Ordering::Relaxed))
            .expect("至少应存在一条活跃传输路径");
        let active = primary.active_cwnd.load(Ordering::Relaxed);
        let min_idle = primary.min_idle_cwnd.load(Ordering::Relaxed);
        let min_pacing = primary.min_idle_pacing.load(Ordering::Relaxed);
        (active, min_idle, min_pacing)
    }
}

impl ControllerFactory for ObservingProductionFactory {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        let inner = Arc::clone(&self.inner).build(now, current_mtu);
        let slot = Arc::new(PathObservation::new());
        slot.last_cwnd
            .store(inner.metrics().congestion_window, Ordering::Relaxed);
        self.slots
            .lock()
            .expect("slots lock")
            .push(Arc::clone(&slot));
        Box::new(ObservingController {
            inner,
            slot,
            observing_idle: Arc::clone(&self.observing_idle),
        })
    }
}

fn make_observed_quic_config(
    factory: Arc<dyn ControllerFactory + Send + Sync>,
) -> QuicTransportConfig {
    let mut ack_freq = AckFrequencyConfig::default();
    ack_freq
        .ack_eliciting_threshold(VarInt::from_u32(1))
        .max_ack_delay(Some(Duration::from_millis(2)));
    QuicTransportConfig::builder()
        .congestion_controller_factory(factory)
        .initial_rtt(Duration::from_millis(30))
        .ack_frequency_config(Some(ack_freq))
        .keep_alive_interval(Duration::from_secs(5))
        .max_idle_timeout(Some(
            Duration::from_secs(20)
                .try_into()
                .expect("valid idle timeout"),
        ))
        .build()
}

/// Regression test 1: wraps the production `default_congestion_controller_factory()` directly,
/// asserting that after active streaming and low-rate idle keepalive, `cwnd` in both directions
/// does not decay and no BBRv3-style low `pacing_rate` collapse occurs.
#[tokio::test]
async fn production_congestion_controller_does_not_collapse_during_idle_keepalive()
-> Result<(), Box<dyn std::error::Error>> {
    let host_obs = ObservingProductionFactory::wrap_production();
    let viewer_obs = ObservingProductionFactory::wrap_production();

    let alpn = b"nndesk/prod-cc-idle-test";
    // Binds 127.0.0.1 loopback explicitly, so multi-NIC CI hosts (such as docker0/eth0 on Ubuntu
    // runners) cannot trigger unrelated auxiliary path probes and loss.
    let host_ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))?
        .alpns(vec![alpn.to_vec()])
        .transport_config(make_observed_quic_config(Arc::clone(&host_obs) as _))
        .bind()
        .await?;
    let viewer_ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))?
        .transport_config(make_observed_quic_config(Arc::clone(&viewer_obs) as _))
        .bind()
        .await?;

    let host_addr = host_ep.addr();
    let (v_res, h_res) = tokio::join!(viewer_ep.connect(host_addr, alpn), async {
        host_ep.accept().await.expect("incoming conn").await
    });
    let viewer = v_res?;
    let host = h_res?;

    let (mut v_send, mut v_recv) = viewer.open_bi().await?;
    v_send.write_all(b"hi").await?;
    let (mut h_send, mut h_recv) = host.accept_bi().await?;
    let mut tmp = [0u8; 2];
    h_recv.read_exact(&mut tmp).await?;

    let host_burst = vec![0xAAu8; 512 * 1024];
    let viewer_burst = vec![0xBBu8; 256 * 1024];
    let (r1, r2, r3, r4) = tokio::join!(
        h_send.write_all(&host_burst),
        async {
            let mut buf = vec![0u8; host_burst.len()];
            v_recv.read_exact(&mut buf).await
        },
        v_send.write_all(&viewer_burst),
        async {
            let mut buf = vec![0u8; viewer_burst.len()];
            h_recv.read_exact(&mut buf).await
        }
    );
    r1?;
    r2?;
    r3?;
    r4?;

    // One more lightweight two-way handshake, making sure the ACKs of the burst's tail packets have
    // all landed before freezing the active cwnd and entering the idle observation period.
    v_send.write_all(b"ok").await?;
    h_recv.read_exact(&mut tmp).await?;
    h_send.write_all(b"ok").await?;
    v_recv.read_exact(&mut tmp).await?;

    let active_host_cwnd = host_obs.begin_idle_observation();
    let active_viewer_cwnd = viewer_obs.begin_idle_observation();
    assert!(
        active_host_cwnd > 0 && active_viewer_cwnd > 0,
        "突发传输后双向主路径活跃 cwnd 应大于 0：active=({active_host_cwnd},{active_viewer_cwnd})"
    );

    let h_clone = host.clone();
    let v_clone = viewer.clone();
    let drain_h = tokio::spawn(async move {
        while let Ok(d) = h_clone.read_datagram().await {
            let _ = h_clone.send_datagram(d);
        }
    });
    let drain_v = tokio::spawn(async move { while v_clone.read_datagram().await.is_ok() {} });

    for _ in 0..6 {
        let _ = viewer.send_datagram(Bytes::from_static(&[1u8; 40]));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = h_send.write_all(&[2u8; 96]).await;
        let mut ka = [0u8; 96];
        let _ = v_recv.read_exact(&mut ka).await;
    }

    let (active_host_cwnd, min_host_cwnd, _) = host_obs.primary_idle_summary();
    let (active_viewer_cwnd, min_viewer_cwnd, min_viewer_pacing) =
        viewer_obs.primary_idle_summary();

    assert!(
        min_host_cwnd >= active_host_cwnd && min_viewer_cwnd >= active_viewer_cwnd,
        "生产拥塞控制器在静置保活期不得衰减 cwnd：active=({active_host_cwnd},{active_viewer_cwnd}), min_idle=({min_host_cwnd},{min_viewer_cwnd})"
    );
    assert!(
        min_viewer_pacing == u64::MAX || min_viewer_pacing >= 1_000_000,
        "生产拥塞控制器在静置保活期不得塌缩 pacing_rate：min_viewer_pacing={min_viewer_pacing}"
    );

    drain_h.abort();
    drain_v.abort();
    host_ep.close().await;
    viewer_ep.close().await;
    Ok(())
}

/// Regression test 2: on real dual `IrohTransportEndpoint` loopback, verifies that clicks and a 400
/// KiB IDR after switching back from idle keepalive arrive quickly with zero Resets.
#[tokio::test]
async fn production_endpoint_click_and_large_idr_stay_fast_after_idle_keepalive()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = Arc::new(viewer_res?);
    let host = Arc::new(host_res?);

    let active_payload = vec![0x5Au8; 64 * 1024];
    let mut seq = 1u64;
    let viewer_rx_active = Arc::clone(&viewer);
    let drain_active = tokio::spawn(async move {
        let mut count = 0usize;
        while count < 10 {
            match tokio::time::timeout(Duration::from_secs(5), viewer_rx_active.recv_video_event())
                .await
            {
                Ok(Ok(Some(_))) => count += 1,
                _ => break,
            }
        }
        count
    });
    for i in 0..10u64 {
        let flags = if i == 0 {
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT)
        } else {
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
        };
        let header = VideoFrameHeader::new(
            seq,
            seq * 16_000,
            0,
            WireVideoCodec::Hevc,
            flags,
            active_payload.len() as u32,
        );
        seq += 1;
        host.try_enqueue_video_frame_owned(header, Bytes::from(active_payload.clone()), false)?;
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
    assert!(drain_active.await? >= 1, "活跃期应正常收到视频帧");

    let stop_idle = tokio_util::sync::CancellationToken::new();
    let (h_dg, v_dg, v_vid) = (Arc::clone(&host), Arc::clone(&viewer), Arc::clone(&viewer));
    let (s1, s2, s3) = (stop_idle.clone(), stop_idle.clone(), stop_idle.clone());
    let t_pong = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = s1.cancelled() => break,
                res = h_dg.recv_datagram() => {
                    if let Ok(Some(DatagramPacket::TelemetryPing { seq, client_ts_us })) = res {
                        let _ = h_dg.send_datagram(&DatagramPacket::TelemetryPong {
                            seq, client_ts_us, host_rx_us: client_ts_us, host_encode_us: 1000,
                        }).await;
                    } else { break; }
                }
            }
        }
    });
    let t_v_dg = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = s2.cancelled() => break,
                res = v_dg.recv_datagram() => if res.is_err() { break; }
            }
        }
    });
    let t_v_vid = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = s3.cancelled() => break,
                ev = v_vid.recv_video_event() => if !matches!(ev, Ok(Some(_))) { break; }
            }
        }
    });

    let keepalive_payload = vec![0x11u8; 96];
    for i in 0..5u64 {
        let _ = viewer
            .send_datagram(&DatagramPacket::TelemetryPing {
                seq: 100 + i,
                client_ts_us: (100 + i) * 500_000,
            })
            .await;
        if i % 2 == 0 {
            let header = VideoFrameHeader::new(
                seq,
                seq * 750_000,
                0,
                WireVideoCodec::Hevc,
                FrameFlags::empty()
                    .with(FrameFlags::STILL_KEEPALIVE)
                    .with(FrameFlags::END_OF_ACCESS_UNIT),
                keepalive_payload.len() as u32,
            );
            seq += 1;
            let _ = host.try_enqueue_video_frame_owned(
                header,
                Bytes::from(keepalive_payload.clone()),
                true,
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    stop_idle.cancel();
    let _ = tokio::join!(t_pong, t_v_dg, t_v_vid);

    let click_start = Instant::now();
    for i in 0..5u16 {
        let click = ControlMessage::InputReliable(ReliableInputEvent::MouseButton {
            button: MouseButton::Left,
            state: if i % 2 == 0 {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            display_id: 0,
            pos: Some(NormalizedCoord { x: 32768, y: 32768 }),
        });
        viewer.send_control(&click).await?;
    }
    for _ in 0..5 {
        let msg = tokio::time::timeout(Duration::from_secs(2), host.recv_control()).await??;
        assert!(matches!(msg, Some(ControlMessage::InputReliable(_))));
    }
    assert!(click_start.elapsed() < Duration::from_millis(500));

    let idr_payload = vec![0xCCu8; 400 * 1024];
    let idr_seq = seq;
    let idr_header = VideoFrameHeader::new(
        idr_seq,
        idr_seq * 16_000,
        0,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        idr_payload.len() as u32,
    );
    let idr_start = Instant::now();
    host.try_enqueue_video_frame_owned(idr_header, Bytes::from(idr_payload), false)?;

    let mut got_idr = false;
    let idr_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < idr_deadline {
        let remain = idr_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remain, viewer.recv_video_event()).await {
            Ok(Ok(Some(VideoRecvEvent::Frame(f)))) if f.header.frame_seq == idr_seq => {
                got_idr = true;
                break;
            }
            Ok(Ok(Some(_))) => continue,
            _ => break,
        }
    }
    let metrics = host.video_queue_metrics();
    assert!(
        got_idr && idr_start.elapsed() < Duration::from_millis(500),
        "静置切回后 400 KiB IDR 应在 500ms 内送达且无 Reset，实际 got={got_idr}, elapsed={:?}, metrics={metrics:?}",
        idr_start.elapsed()
    );
    assert_eq!(metrics.reset_in_flight_streams, 0);

    host_ep
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    Ok(())
}

/// Regression test 3: verifies that `IrohPeerTransport::try_enqueue_control` keeps strict FIFO
/// order under rapid consecutive state edge switches,
/// so concurrent reordering of `InputElevationRequired(accepted=false)` and `(accepted=true)` can
/// never leave the UI stuck in the UAC warning state forever.
#[tokio::test]
async fn try_enqueue_control_preserves_strict_fifo_order_for_state_edges()
-> Result<(), Box<dyn std::error::Error>> {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback()).await?;
    let host_addr = host_ep.local_peer_address()?;
    let deadline = Instant::now() + Duration::from_secs(10);

    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res?;
    let host = host_res?;

    let expected: Vec<bool> = (0..16).map(|i| i % 2 == 1).collect();
    for &accepted in &expected {
        assert!(
            host.try_enqueue_control(ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted,
                detail: None,
            }),
            "控制队列未满时 try_enqueue_control 必须成功入队"
        );
    }

    let mut observed = Vec::with_capacity(expected.len());
    for _ in 0..expected.len() {
        let msg = tokio::time::timeout(Duration::from_secs(2), viewer.recv_control()).await??;
        match msg {
            Some(ControlMessage::SystemControlAck {
                action: SystemControlKind::InputElevationRequired,
                accepted,
                ..
            }) => observed.push(accepted),
            other => panic!("预期有序收到 InputElevationRequired Ack，实际收到：{other:?}"),
        }
    }
    assert_eq!(
        observed, expected,
        "UIPI 状态边沿必须严格 FIFO 保序，严禁旧 false 反超新 true"
    );

    host_ep
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    viewer_ep
        .shutdown(Instant::now() + Duration::from_secs(5))
        .await?;
    Ok(())
}
