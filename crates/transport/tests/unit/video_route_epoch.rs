//! 路由代次切换回归：队列 epoch 隔离、旧 IDR 废弃、阻塞发送操作即时中断与单一 IDR 回调。@author kongweiguang

use std::{
    future::Future,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::{
    Endpoint, RelayMode,
    endpoint::{QuicTransportConfig, VarInt, presets},
};
use nndesk_application::ports::transport::TransportEndpoint;
use nndesk_domain::stream::DisplayBudgetAssignment;
use nndesk_protocol::{FrameFlags, PROTOCOL_ALPN, VideoFrameHeader, WireVideoCodec};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    endpoint::{EndpointConfig, IrohTransportEndpoint},
    multiplexer_sidecar::{MediaRoute, RouteEpochOutcome, run_until_route_epoch},
    quic_adapter::QuicConn,
    ticket_addr::peer_address_to_endpoint_addr,
    video_display_hub::{IdrCallbackSlots, VideoSendHub},
    video_gop_stream::{
        ActiveGopStream, DrainingGopSlot, GopBudgetWaitCtx, GopPacingSample, GopStreamEstimator,
    },
    video_idr_demand::IdrNeededCallback,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig},
    video_sender::SenderSlotHooks,
    video_sender_recovery::{
        SenderDeferredOutcome, SenderFrameSelection, SenderRecoveryCoordinator,
    },
};

/// 建立一对仅绑定环回的真实 Iroh 连接并保留端点句柄直到测试结束。
async fn loopback_connections() -> (
    IrohTransportEndpoint,
    IrohTransportEndpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
) {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 host 端点");
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 viewer 端点");
    let host_addr = host_ep.local_peer_address().expect("host 地址");
    let endpoint_addr = peer_address_to_endpoint_addr(&host_addr, true).expect("转换端点地址");
    let host_raw = host_ep.current_endpoint().expect("host 底层端点");
    let viewer_raw = viewer_ep.current_endpoint().expect("viewer 底层端点");
    let accept = tokio::spawn(async move {
        let incoming = host_raw.accept().await.expect("接受入站连接");
        incoming.await.expect("完成入站握手")
    });
    let client = viewer_raw
        .connect(endpoint_addr, PROTOCOL_ALPN)
        .await
        .expect("发起环回连接");
    let server = accept.await.expect("接受任务未崩溃");
    (host_ep, viewer_ep, client, server)
}

/// 建立仅允许一条活跃 Uni-Stream 的真实环回连接，用于确定性地让下一次 `open_uni` 返回 Pending。
async fn loopback_connection_with_single_uni_stream() -> (
    Endpoint,
    Endpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
) {
    let transport_config = || {
        QuicTransportConfig::builder()
            .max_concurrent_uni_streams(VarInt::from_u32(1))
            .build()
    };
    let server_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .expect("配置 server 环回地址")
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .transport_config(transport_config())
        .bind()
        .await
        .expect("绑定单流 server 端点");
    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .expect("配置 client 环回地址")
        .transport_config(transport_config())
        .bind()
        .await
        .expect("绑定单流 client 端点");
    let server_addr = server_ep.addr();
    let accept = tokio::spawn(async move {
        let incoming = server_ep.accept().await.expect("接受入站连接");
        let connection = incoming.await.expect("完成入站握手");
        (server_ep, connection)
    });
    let client = client_ep
        .connect(server_addr, PROTOCOL_ALPN)
        .await
        .expect("发起单流环回连接");
    let (server_ep, server) = accept.await.expect("接受任务未崩溃");
    (server_ep, client_ep, client, server)
}

/// 构造测试用视频帧。
fn make_sized_frame(seq: u64, keyframe: bool, payload_len: usize, at: Instant) -> QueuedVideoFrame {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    let payload = Bytes::from(vec![0x33; payload_len]);
    let header = VideoFrameHeader::new(
        seq,
        seq.saturating_mul(16_666),
        0,
        WireVideoCodec::Hevc,
        flags,
        payload.len() as u32,
    );
    QueuedVideoFrame {
        header,
        payload,
        enqueued_at: at,
    }
}

/// 构造默认 128 字节载荷的测试帧。
fn make_frame(seq: u64, keyframe: bool, at: Instant) -> QueuedVideoFrame {
    make_sized_frame(seq, keyframe, 128, at)
}

/// 构造“修复 IDR 已出队、参考链与一次性恢复需求均已清零”的前置状态。
///
/// 设计原因：先由 hub 完成暂停/恢复并真正出队修复 IDR，再断言两项状态清零，
/// 避免后续 reset 断言把 hub 预置的断链误记到 `frame_is_keyframe` 分支上。
fn dequeued_repair_idr_without_demand(
    generation: u64,
    seq: u64,
    now: Instant,
) -> (Arc<StdMutex<VideoFrameBacklog>>, QueuedVideoFrame, bool) {
    assert!(seq > 0, "修复序号必须为正数");
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    assert!(backlog.push(make_frame(seq - 1, true, now), now).is_empty());
    backlog.on_hub_budget_pause(generation);
    backlog.on_hub_budget_resume(generation);
    assert!(backlog.push(make_frame(seq, true, now), now).is_empty());
    let outcome = backlog
        .dequeue_for_sender_if_generation(now, generation)
        .expect("修复 IDR 必须在当前代次出队");
    assert!(outcome.keyframe_repairs_chain);
    let (frame, keepalive) = outcome.frame.expect("已出队修复 IDR");
    let backlog = Arc::new(StdMutex::new(backlog));
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(!guard.is_reference_chain_broken());
        assert!(!guard.take_drop_idr_demand());
    }
    (backlog, frame, keepalive)
}

/// 构造可原子计数的 IDR 回调，供回归测试精确断言恢复请求次数。
fn counting_callback() -> (IdrNeededCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let callback: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (callback, count)
}

/// 构造测试用预算暂停状态，显式指定代次以还原 watch 合并前的真实发布序列。
fn budget_pause_state(generation: u64, paused: bool) -> BudgetPauseState {
    BudgetPauseState { generation, paused }
}

/// 让已经就绪的后续循环迭代充分执行，替代实时 `sleep` 窗口，避免调度延迟波动影响去重断言。
async fn yield_until_quiescent() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// 在 Future 首次 poll 返回 Pending 后发出屏障通知，确保测试在切换 epoch 前必定已经进入阻塞路径。
async fn notify_when_pending<F: Future>(entered: Arc<Notify>, future: F) -> F::Output {
    let mut future = Box::pin(future);
    let mut notified = false;
    std::future::poll_fn(move |cx| {
        let poll = future.as_mut().poll(cx);
        if poll.is_pending() && !notified {
            notified = true;
            entered.notify_one();
        }
        poll
    })
    .await
}

/// 路由代次切换必须清空旧 epoch 延迟关键帧、同步跳过标志，并在下一轮立即请求一次干净 IDR。
#[test]
fn route_epoch_reset_clears_deferred_keyframe_and_requests_fresh_idr() {
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let skip_flag = AtomicBool::new(false);
    let callback_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&callback_count);
    let on_idr_needed: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let mut recovery = SenderRecoveryCoordinator::new();
    let t0 = Instant::now();

    // 第一帧 IDR 写入后进入排空保护期。
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(guard.push(make_frame(1, true, t0), t0).is_empty());
    }
    let first = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (first_frame, first_keepalive) = first.frame.expect("首帧 IDR");
    match recovery.handle_dequeued_frame(
        &backlog,
        first_frame,
        first_keepalive,
        t0,
        &skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::Ready { .. } => {}
        other => panic!("首帧 IDR 应直接就绪: {other:?}"),
    }
    recovery.record_frame_write_success(&backlog, true, false, true, &skip_flag);
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );

    // 排空保护期间第二个 IDR 被延迟到 deferred 槽。
    let deferred_at = t0 + Duration::from_millis(10);
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(
            guard
                .push(make_frame(2, true, deferred_at), deferred_at)
                .is_empty()
        );
    }
    let second = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(deferred_at);
    let (second_frame, second_keepalive) = second.frame.expect("延迟关键帧");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            second_frame,
            second_keepalive,
            deferred_at,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Deferred
    ));
    assert!(recovery.has_deferred_keyframe());

    // 路由 epoch 切换：队列先做 epoch 隔离，再彻底重置恢复协调器。
    let reset_at = t0 + Duration::from_millis(20);
    backlog.lock().expect("backlog").reset_for_route_epoch(1);
    recovery.on_route_epoch_reset(reset_at, &skip_flag);
    assert!(
        !recovery.has_deferred_keyframe(),
        "旧 epoch 延迟关键帧必须被清空"
    );
    assert!(skip_flag.load(Ordering::Acquire));
    assert!(matches!(
        recovery.resolve_deferred_keyframe(&backlog, reset_at),
        SenderDeferredOutcome::Idle
    ));

    // 下一轮立即触发一次新链路干净 IDR 请求，且不产生重复即时回调。
    assert!(recovery.begin_cycle(&backlog, reset_at, &skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(!recovery.begin_cycle(&backlog, reset_at, &skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// 队列 epoch 隔离必须淘汰旧 epoch IDR、拒绝迟到旧帧，同时保留新 epoch 关键帧并维持严格修复序号。
#[test]
fn route_epoch_reset_evicts_old_idr_and_preserves_only_repairing_new_epoch_keyframe() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    let t0 = Instant::now();

    assert!(
        backlog
            .push_for_epoch(make_frame(2, true, t0), false, 0, t0)
            .is_empty()
    );
    assert!(backlog.has_pending_keyframe());

    backlog.reset_for_route_epoch(1);
    assert_eq!(backlog.route_epoch(), 1);
    assert!(backlog.is_empty(), "旧 epoch IDR 必须被精准淘汰");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(2));
    assert!(backlog.take_drop_idr_demand());

    // 单调保护：重复/倒退 reset 完全幂等；迟到旧 epoch 帧不得重新入队。
    backlog.reset_for_route_epoch(1);
    backlog.reset_for_route_epoch(0);
    assert_eq!(
        backlog.push_for_epoch(make_frame(4, true, t0), false, 0, t0),
        vec![4]
    );
    assert!(backlog.is_empty());

    // 新 epoch IDR-C 严格超过旧代次已见序号，必须能修复参考链。
    let new_idr = make_frame(3, true, t0);
    assert!(
        backlog
            .push_for_epoch(new_idr.clone(), false, 1, t0)
            .is_empty()
    );
    assert!(backlog.has_pending_keyframe());
    assert!(backlog.keyframe_repairs_reference_chain(&new_idr));
    let outcome = backlog.dequeue_for_sender(t0);
    assert!(!outcome.chain_broken);
    assert!(outcome.keyframe_repairs_chain);
    let (frame, _) = outcome.frame.expect("新 epoch IDR-C");
    assert_eq!(frame.header.frame_seq, 3);
    assert!(!backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), None);

    // 已经属于新 epoch 的 IDR 在 reset 时不得被误删。
    let mut preserved = VideoFrameBacklog::new(VideoQueueConfig::default());
    preserved.update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    assert!(
        preserved
            .push_for_epoch(make_frame(10, false, t0), false, 0, t0)
            .is_empty()
    );
    assert_eq!(
        preserved.push_for_epoch(make_frame(11, true, t0), false, 1, t0),
        vec![10],
        "新 IDR 入队时按既有语义替换旧待发帧"
    );
    preserved.reset_for_route_epoch(1);
    assert_eq!(preserved.len(), 1);
    let outcome = preserved.dequeue_for_sender(t0);
    let (frame, _) = outcome.frame.expect("保留的新 epoch IDR");
    assert_eq!(frame.header.frame_seq, 11);
}

/// 一次性断链通知被 `maintain_for_sender` 消费后，持续断链状态仍必须拒绝不够新的旧 IDR。
#[test]
fn persistent_break_rejects_old_idr_after_drop_notification_was_consumed() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    let t0 = Instant::now();

    assert!(backlog.push(make_frame(10, true, t0), t0).is_empty());
    for seq in 11..=15 {
        let _ = backlog.push(make_frame(seq, false, t0), t0);
    }
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(15));
    assert!(backlog.has_pending_keyframe());

    // 先消费一次性通知，模拟 maintain_for_sender 已经把 drop_broke_reference_chain 取走。
    let maintenance = backlog.maintain_for_sender(t0);
    assert!(maintenance.chain_broken);
    assert!(!backlog.take_drop_idr_demand());

    // 再出队旧 IDR(seq=10)：本次 dequeue 不再携带 chain_broken，但持续断链仍然存在。
    let outcome = backlog.dequeue_for_sender(t0);
    assert!(!outcome.chain_broken);
    assert!(!outcome.keyframe_repairs_chain);
    let (old_idr, old_keepalive) = outcome.frame.expect("旧 IDR 应被弹出以供裁决");
    assert_eq!(old_idr.header.frame_seq, 10);

    let backlog = Arc::new(StdMutex::new(backlog));
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();
    let selection = recovery.handle_dequeued_frame(
        &backlog,
        old_idr,
        old_keepalive,
        t0,
        &skip_flag,
        &on_idr_needed,
    );

    assert!(
        matches!(selection, SenderFrameSelection::SkippedDelta),
        "持续断链下不够新的 IDR 绝不能进入 Ready: {selection:?}"
    );
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining(),
        "被拒绝的旧 IDR 不得重新武装首帧排空保护"
    );
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(
        backlog.lock().expect("backlog").broken_after_seq(),
        Some(15)
    );
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(skip_flag.load(Ordering::Acquire));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// deferred IDR 暂存期间发生新丢帧后，释放前必须识别为过期并丢弃，同时维持 IDR 请求。
#[test]
fn deferred_idr_becomes_stale_when_new_loss_raises_break_threshold() {
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    backlog
        .lock()
        .expect("backlog")
        .update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    let t0 = Instant::now();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    // 首帧 IDR(seq=1) 写入后进入排空保护。
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(1, true, t0), t0)
            .is_empty()
    );
    let first = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (first_frame, first_keepalive) = first.frame.expect("首帧 IDR");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            first_frame,
            first_keepalive,
            t0,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Ready { .. }
    ));
    recovery.record_frame_write_success(&backlog, true, false, true, &skip_flag);
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );

    // 排空保护期间 IDR(seq=10) 被放入 deferred 槽。
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(10, true, t0), t0)
            .is_empty()
    );
    let second = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (deferred_frame, deferred_keepalive) = second.frame.expect("deferred IDR");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            deferred_frame,
            deferred_keepalive,
            t0,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Deferred
    ));
    assert!(recovery.has_deferred_keyframe());

    // 暂存期间 P 帧溢出，把修复阈值抬到 15；随后首帧排空结束。
    {
        let mut guard = backlog.lock().expect("backlog");
        for seq in 11..=15 {
            let _ = guard.push(make_frame(seq, false, t0), t0);
        }
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(15));
        guard.mark_first_idr_stream_drained();
    }

    let outcome = recovery.resolve_deferred_keyframe(&backlog, t0);
    assert!(
        matches!(outcome, SenderDeferredOutcome::Stale),
        "deferred IDR(seq=10) 已低于 broken_after_seq=15，必须判定为过期: {outcome:?}"
    );
    assert!(!recovery.has_deferred_keyframe());

    // 模拟 video_sender 的 Stale 分支：只维持恢复请求，不进入发送路径。
    recovery.maintain_idr_request_for_stale_keyframe(t0, &skip_flag, &on_idr_needed);
    assert!(skip_flag.load(Ordering::Acquire));
    assert!(recovery.idr_state().is_skipping_deltas());
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );
}

/// 70 kbps 单屏中继目标的大 IDR 预算必须按 64 kbps 编码器底线估算，显著高于 350 kbps 口径且仍受 8s 上限约束。
#[test]
fn large_keyframe_budget_uses_encoder_min_bitrate_floor_and_stays_capped() {
    let t0 = Instant::now();
    let large_idr = make_sized_frame(1, true, 256 * 1024, t0);
    let budget_for = |target_kbps: u32| {
        let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
        backlog.update_link_state(
            Duration::from_millis(50),
            nndesk_domain::TransportPathKind::Relay,
        );
        backlog.update_target_bitrate(target_kbps);
        // 标记首帧已交付，避免 6s 首帧慢链路地板掩盖 large_keyframe_size_budget 的差异。
        backlog.begin_first_idr_stream_drain();
        backlog.mark_first_idr_stream_drained();
        backlog.frame_budget(&large_idr)
    };

    let at_70_kbps = budget_for(70);
    let at_350_kbps = budget_for(350);
    assert_eq!(
        at_70_kbps,
        Duration::from_secs(8),
        "70 kbps 口径应显著抬高估算并命中 MAX_KEYFRAME_BUDGET 上限"
    );
    assert!(
        at_350_kbps < at_70_kbps,
        "70 kbps 估算必须显著大于 350 kbps 口径: 70={at_70_kbps:?}, 350={at_350_kbps:?}"
    );
    assert!(
        at_70_kbps.saturating_sub(at_350_kbps) >= Duration::from_secs(1),
        "码率口径差异必须真实影响序列化耗时: 70={at_70_kbps:?}, 350={at_350_kbps:?}"
    );
    assert!(
        at_70_kbps <= Duration::from_secs(8),
        "大关键帧总超时必须保持有界"
    );
}

/// 真实异步阻塞的打开流、发送预算等待与受守卫写入必须在路由 epoch 变化时立即被 watch 信号打断。
#[tokio::test]
async fn route_epoch_change_interrupts_blocked_open_budget_wait_and_guarded_write() {
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let base_epoch = route.snapshot().0;

    // 独立验证 wait_epoch_change：首次 poll 注册监听后发布新代次应立即唤醒。
    let waiter_entered = Arc::new(Notify::new());
    let waiter = {
        let route = route.clone();
        let entered = Arc::clone(&waiter_entered);
        tokio::spawn(async move {
            notify_when_pending(entered, route.wait_epoch_change(base_epoch)).await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), waiter_entered.notified())
        .await
        .expect("wait_epoch_change 必须先进入监听");
    let first_epoch = route.publish(QuicConn::Iroh(client.clone()));
    assert_eq!(first_epoch, base_epoch + 1);
    tokio::time::timeout(Duration::from_millis(200), waiter)
        .await
        .expect("wait_epoch_change 应及时唤醒")
        .expect("等待任务未崩溃");

    // 三个阻塞任务共同等待当前 epoch 再被同一次 publish 打断。
    let blocking_epoch = route.snapshot().0;

    // 1) 模拟阻塞的 open_uni Future（永不完成）。
    let open_entered = Arc::new(Notify::new());
    let open_task = {
        let route = route.clone();
        let entered = Arc::clone(&open_entered);
        tokio::spawn(async move {
            matches!(
                notify_when_pending(
                    entered,
                    run_until_route_epoch(&route, blocking_epoch, std::future::pending::<()>()),
                )
                .await,
                RouteEpochOutcome::RouteChanged
            )
        })
    };

    // 2) 模拟真实 wait_for_gop_send_budget 长期等待：速率极低且持续超额，只能靠 epoch 信号退出。
    let budget_entered = Arc::new(Notify::new());
    let budget_task = {
        let route = route.clone();
        let entered = Arc::clone(&budget_entered);
        tokio::spawn(async move {
            let start = Instant::now();
            let mut estimator = GopStreamEstimator::new(start);
            estimator.record_written(8 * 1024 * 1024, false, start, 1);
            let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let mut sample = || GopPacingSample {
                slot_bps: 1,
                budget_bytes: 4_096,
                route_changed: false,
                strict_relay_pacing: true,
            };
            let ctx = GopBudgetWaitCtx {
                estimator: &mut estimator,
                frame_bytes: 1_024,
                enqueued_at: start,
                budget: Duration::from_secs(10),
                backlog: &backlog,
                bp_handle: None,
                preempt_notify: &preempt,
                shutdown: &shutdown,
                sample_pacing: &mut sample,
            };
            matches!(
                notify_when_pending(
                    entered,
                    run_until_route_epoch(&route, blocking_epoch, wait_for_gop_send_budget(ctx)),
                )
                .await,
                RouteEpochOutcome::RouteChanged
            )
        })
    };

    // 3) 模拟真实 execute_guarded_video_write 阻塞写入（长预算 10s 且写 Future 永不完成）。
    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            matches!(
                notify_when_pending(
                    entered,
                    run_until_route_epoch(
                        &route,
                        blocking_epoch,
                        execute_guarded_video_write(write_fut, guard, |_| false),
                    ),
                )
                .await,
                RouteEpochOutcome::RouteChanged
            )
        })
    };

    for entered in [&open_entered, &budget_entered, &write_entered] {
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("阻塞 Future 必须先进入 Pending 屏障");
    }

    let switched_at = Instant::now();
    let second_epoch = route.publish(QuicConn::Iroh(client));
    assert_eq!(second_epoch, blocking_epoch + 1);

    for (name, task) in [
        ("open_uni", open_task),
        ("gop_budget_wait", budget_task),
        ("guarded_write", write_task),
    ] {
        let interrupted = tokio::time::timeout(Duration::from_millis(300), task)
            .await
            .expect("epoch 变化应在 300ms 内打断阻塞操作")
            .expect("阻塞任务未崩溃");
        assert!(interrupted, "{name} 阻塞操作必须以 RouteChanged 退出");
    }
    assert!(
        switched_at.elapsed() < Duration::from_millis(250),
        "epoch 切换后应立即返回而不是等待超时轮询"
    );
}

/// 联合回归：阻塞写入被 epoch 切换打断的同时，旧 epoch IDR-B 被队列隔离淘汰，新 epoch IDR-C 保留并可修复链。
#[tokio::test]
async fn pending_old_epoch_idr_evicted_while_blocked_write_interrupted_and_new_epoch_idr_preserved()
{
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let blocking_epoch = route.snapshot().0;

    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let backlog = Arc::clone(&backlog);
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            notify_when_pending(
                entered,
                run_until_route_epoch(
                    &route,
                    blocking_epoch,
                    execute_guarded_video_write(write_fut, guard, |_| false),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), write_entered.notified())
        .await
        .expect("写入必须先进入阻塞屏障");

    // 阻塞期间旧 epoch IDR-B 入队，随后 route 切换同时执行队列隔离。
    let t0 = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push_for_epoch(make_frame(2, true, t0), false, blocking_epoch, t0)
            .is_empty()
    );
    let new_epoch = route.publish(QuicConn::Iroh(client));
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.reset_for_route_epoch(new_epoch);
        assert!(guard.is_empty(), "旧 epoch IDR-B 必须被淘汰");
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(2));
        assert!(guard.take_drop_idr_demand());
    }

    let outcome = tokio::time::timeout(Duration::from_millis(300), write_task)
        .await
        .expect("epoch 变化必须立即打断阻塞写入")
        .expect("写入任务未崩溃");
    assert!(matches!(outcome, RouteEpochOutcome::RouteChanged));

    // 新 epoch IDR-C 入队后必须保留，且严格超过旧代次修复阈值。
    let new_idr = make_frame(3, true, Instant::now());
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push_for_epoch(new_idr.clone(), false, new_epoch, Instant::now())
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(Instant::now());
    assert!(outcome.keyframe_repairs_chain);
    assert!(!outcome.chain_broken);
    let (frame, _) = outcome.frame.expect("新 epoch IDR-C 必须保留");
    assert_eq!(frame.header.frame_seq, 3);
}

/// 预算暂停必须完整打断阻塞写入并清理旧 GOP/deferred/IDR 状态；恢复后旧 P 帧仍被跳过，
/// 只有新的干净 IDR 修复参考链后，后续增量才允许恢复发送。
#[tokio::test]
async fn blocked_write_and_deferred_idr_interrupted_on_budget_pause_then_resumed_requires_idr() {
    let (_host_ep, _viewer_ep, client, server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let route_epoch = route.snapshot().0;
    let mut send = client.open_uni().await.expect("打开旧 GOP Uni-Stream");
    send.write_all(&[0x5a]).await.expect("触发旧 GOP 建流");
    let mut server_recv = server.accept_uni().await.expect("接受旧 GOP Uni-Stream");
    let mut initial = [0u8; 1];
    server_recv
        .read_exact(&mut initial)
        .await
        .expect("读取旧 GOP 首字节");
    assert_eq!(initial, [0x5a]);
    let mut active_gop = Some(ActiveGopStream::new(send, Instant::now()));
    let mut draining_gop = DrainingGopSlot::new();

    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let t0 = Instant::now();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    // 构造“首帧排空保护 + deferred IDR(seq=10) + 待发旧 P 帧(seq=11)”的暂停前状态。
    backlog
        .lock()
        .expect("backlog")
        .begin_first_idr_stream_drain();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(10, true, t0), t0)
            .is_empty()
    );
    let deferred = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (deferred_frame, deferred_keepalive) = deferred.frame.expect("deferred IDR");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            deferred_frame,
            deferred_keepalive,
            t0,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Deferred
    ));
    assert!(recovery.has_deferred_keyframe());
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(11, false, t0), t0)
            .is_empty()
    );

    // 用真实守卫写入 Future 模拟旧 GOP 阻塞写，并通过 notify_when_pending 确保已进入 Pending。
    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(0, false));
    let mut operation_pause_rx = pause_rx.clone();
    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let write_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &write_backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            notify_when_pending(
                entered,
                run_until_sender_interrupt(
                    &route,
                    route_epoch,
                    &mut operation_pause_rx,
                    0,
                    execute_guarded_video_write(write_fut, guard, |_| false),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), write_entered.notified())
        .await
        .expect("阻塞写入必须先进入 Pending 屏障");

    pause_tx
        .send(budget_pause_state(1, true))
        .expect("发布预算暂停");
    let outcome = tokio::time::timeout(Duration::from_millis(300), write_task)
        .await
        .expect("预算暂停必须立即打断阻塞写入")
        .expect("写入任务未崩溃");
    assert!(matches!(outcome, SenderOperationOutcome::BudgetPaused));

    cleanup_budget_pause(
        (&mut active_gop, &mut draining_gop),
        &backlog,
        &mut recovery,
        &skip_flag,
        None,
        VarInt::from_u32(VIDEO_RESET_ERROR_CODE),
        1,
    );
    assert!(active_gop.is_none(), "旧活跃 GOP 必须被取走并 reset");
    assert!(backlog.lock().expect("backlog").is_empty());
    assert!(!recovery.has_deferred_keyframe());
    assert!(!skip_flag.load(Ordering::Acquire));
    assert_eq!(callback_count.load(Ordering::SeqCst), 0);

    // 对端必须观察到旧流被 0x1002 reset，而不是继续等待半帧数据。
    let mut byte = [0u8; 1];
    let read_result =
        tokio::time::timeout(Duration::from_secs(1), server_recv.read_exact(&mut byte))
            .await
            .expect("读取 reset 后的旧 GOP");
    assert!(
        matches!(
            read_result,
            Err(iroh::endpoint::ReadExactError::ReadError(
                iroh::endpoint::ReadError::Reset(_)
            ))
        ),
        "旧 GOP 必须以 Reset 结束: {read_result:?}"
    );

    // 暂停期间即使误走一轮门控也不允许 IDR 回调。
    assert!(!recovery.begin_cycle(&backlog, Instant::now(), &skip_flag, &on_idr_needed,));
    yield_until_quiescent().await;
    assert_eq!(callback_count.load(Ordering::SeqCst), 0);

    // 模拟编码端未同步暂停、恢复前迟到一帧旧 P；恢复时仍必须强制干净 IDR。
    let late_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(11, false, late_at), late_at)
            .is_empty()
    );
    pause_tx
        .send(budget_pause_state(1, false))
        .expect("发布预算恢复");
    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, Instant::now());
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(
        backlog.lock().expect("backlog").broken_after_seq(),
        Some(11)
    );
    assert!(recovery.begin_cycle(&backlog, Instant::now(), &skip_flag, &on_idr_needed,));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    // 恢复后的旧 P 帧必须被跳过，不能占用发送路径。
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(Instant::now());
    let (old_delta, old_keepalive) = outcome.frame.expect("恢复前的旧 P 帧");
    assert!(!old_delta.is_keyframe());
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            old_delta,
            old_keepalive,
            Instant::now(),
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::SkippedDelta
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    // 新 IDR(seq=12) 严格超过修复阈值，出队后才允许解除跳过状态。
    let repair_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(12, true, repair_at), repair_at)
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(repair_at);
    assert!(outcome.keyframe_repairs_chain);
    let (repair_idr, repair_keepalive) = outcome.frame.expect("恢复 IDR");
    match recovery.handle_dequeued_frame(
        &backlog,
        repair_idr,
        repair_keepalive,
        repair_at,
        &skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::Ready {
            keyframe_repairs_chain,
            ..
        } => assert!(keyframe_repairs_chain),
        other => panic!("干净 IDR 必须修复参考链并进入发送路径: {other:?}"),
    }
    recovery.record_frame_write_success(&backlog, true, false, true, &skip_flag);
    assert!(!skip_flag.load(Ordering::Acquire));

    // 参考链修复后，后续增量恢复正常发送选择。
    let delta_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(13, false, delta_at), delta_at)
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(delta_at);
    let (delta, delta_keepalive) = outcome.frame.expect("修复后的增量帧");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            delta,
            delta_keepalive,
            delta_at,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Ready { .. }
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// 实际发送协程在暂停时必须清空积压并静默等待，恢复后只触发一次 IDR 请求，并在干净 IDR 写出后恢复增量。
#[tokio::test]
async fn budget_pause_actual_sender_is_silent_then_resume_requests_clean_idr() {
    let (_host_ep, _viewer_ep, client, server) = loopback_connections().await;
    let _server_reader = tokio::spawn(async move {
        if let Ok(mut recv) = server.accept_uni().await {
            let mut byte = [0u8; 1];
            let _ = recv.read_exact(&mut byte).await;
        }
    });

    let route = MediaRoute::new(client);
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let video_notify = Arc::new(Notify::new());
    let skip_flag = Arc::new(AtomicBool::new(false));
    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(1, true));
    let requests = Arc::new(AtomicUsize::new(0));
    let callback_notify = Arc::new(Notify::new());
    let counter = Arc::clone(&requests);
    let notify = Arc::clone(&callback_notify);
    let on_idr_needed: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        notify.notify_one();
    });

    // 发送协程启动前就暂停，并预置旧积压；队列被清空即可确定性确认 pause 清理已经完成。
    let t0 = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(19, false, t0), t0)
            .is_empty()
    );
    let shutdown = CancellationToken::new();
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::clone(&skip_flag),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
        budget_pause_rx: pause_rx,
    };
    let task = tokio::spawn(run_video_sender_with_slot(
        route,
        Arc::clone(&backlog),
        Arc::clone(&video_notify),
        Arc::new(Notify::new()),
        on_idr_needed,
        hooks,
        shutdown.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !backlog.lock().expect("backlog").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("暂停清理必须清空旧积压");

    // 暂停期间迟到的旧 P 帧不得被发送，也不得产生 IDR 回调。
    let late_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(20, false, late_at), late_at)
            .is_empty()
    );
    video_notify.notify_one();
    yield_until_quiescent().await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_eq!(backlog.lock().expect("backlog").len(), 1);

    let callback = callback_notify.notified();
    tokio::pin!(callback);
    callback.as_mut().enable();
    pause_tx
        .send(budget_pause_state(1, false))
        .expect("恢复预算");
    tokio::time::timeout(Duration::from_secs(2), callback)
        .await
        .expect("恢复后必须立即请求一次干净 IDR");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // 旧 P 帧被跳过且队列排空，但参考链仍保持断链等待修复。
    tokio::time::timeout(Duration::from_secs(2), async {
        while !backlog.lock().expect("backlog").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("恢复后的旧 P 帧必须被跳过");
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());

    // 新 IDR 修复参考链并真正写出后，共享跳过标志解除，且没有额外 IDR 回调。
    let repair_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(21, true, repair_at), repair_at)
            .is_empty()
    );
    video_notify.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let sent = backlog.lock().expect("backlog").metrics().sent_frames;
            if sent >= 1 && !skip_flag.load(Ordering::Acquire) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("干净 IDR 必须修复参考链并完成写出");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("发送协程应响应取消")
        .expect("发送任务未崩溃");
}

/// 单元场景直接 `route.publish`（不经过 SidecarMux::switch）时，发送循环必须自行完成队列 epoch 隔离，
/// 并且仍然只触发一次 IDR 回调。
#[tokio::test]
async fn direct_route_publish_without_switch_still_isolates_backlog_and_fires_once() {
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let t0 = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push_for_epoch(make_frame(2, true, t0), false, 0, t0)
            .is_empty()
    );

    // 直接发布新代次，不调用 switch、不预清队列、不主动 wake。
    let new_epoch = route.publish(QuicConn::Iroh(client));
    assert_eq!(new_epoch, 1);

    let requests = Arc::new(AtomicUsize::new(0));
    let notified = Arc::new(Notify::new());
    let counter = Arc::clone(&requests);
    let callback_notify = Arc::clone(&notified);
    let on_idr_needed: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        callback_notify.notify_one();
    });
    let callback = notified.notified();
    tokio::pin!(callback);
    callback.as_mut().enable();

    let shutdown = CancellationToken::new();
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
        budget_pause_rx: tokio::sync::watch::channel(budget_pause_state(0, false)).1,
    };
    let task = tokio::spawn(run_video_sender_with_slot(
        route,
        Arc::clone(&backlog),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        on_idr_needed,
        hooks,
        shutdown.clone(),
    ));

    tokio::time::timeout(Duration::from_secs(2), callback)
        .await
        .expect("发送循环必须自行感知 route.publish 并触发一次 IDR");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    {
        let guard = backlog.lock().expect("backlog");
        assert!(guard.is_empty(), "发送循环必须淘汰旧 epoch IDR-B");
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(2));
    }
    yield_until_quiescent().await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "没有 SidecarMux::switch 的直接 publish 也不得双发"
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("发送循环应响应取消")
        .expect("发送任务未崩溃");
}

/// `SidecarMux::switch` 与发送循环 epoch reset 必须只产生一次 IDR 回调，绝不再双发。
#[tokio::test]
async fn sidecar_switch_and_sender_epoch_reset_fire_idr_exactly_once() {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 host 端点");
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 viewer 端点");
    let host_addr = host_ep.local_peer_address().expect("host 地址");
    let deadline = Instant::now() + Duration::from_secs(5);
    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res.expect("viewer 建链");
    let host = host_res.expect("host 接受建链");

    let requests = Arc::new(AtomicUsize::new(0));
    let notified = Arc::new(Notify::new());
    let counter = Arc::clone(&requests);
    let callback_notify = Arc::clone(&notified);
    host.set_on_display_idr_needed(Arc::new(move |_display_id| {
        counter.fetch_add(1, Ordering::SeqCst);
        callback_notify.notify_one();
    }));

    // 创建一个活跃显示槽位；正常入队不应触发 IDR 回调。
    let _ = host
        .video_hub
        .enqueue(make_frame(1, false, Instant::now()), false);

    let callback = notified.notified();
    tokio::pin!(callback);
    callback.as_mut().enable();
    let epoch = host.mux.switch(QuicConn::Iroh(host.conn.clone()));
    assert_eq!(epoch, 1);

    tokio::time::timeout(Duration::from_secs(2), callback)
        .await
        .expect("发送循环 epoch reset 必须触发一次 IDR 回调");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // 让已就绪的后续迭代执行后仍必须只有一次，证明 switch 不再与 sender 各自 fire。
    yield_until_quiescent().await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "SidecarMux::switch 与 sender epoch reset 不得重复触发 IDR 回调"
    );

    drop(host);
    drop(viewer);
    let shutdown_at = Instant::now() + Duration::from_secs(2);
    let _ = host_ep.shutdown(shutdown_at).await;
    let _ = viewer_ep.shutdown(shutdown_at).await;
}

/// 构造指定显示器的测试帧，显式覆盖通用构造器的默认 display_id=0，避免高 ID 主屏场景误测 0 号屏。
fn make_display_frame(display_id: u16, seq: u64, keyframe: bool, at: Instant) -> QueuedVideoFrame {
    let mut frame = make_frame(seq, keyframe, at);
    frame.header.display_id = display_id;
    frame
}

/// 权威拓扑必须覆盖副屏先到导致的旧主屏误判，并同时约束既有及新建发送槽位。
/// 未登记屏幕必须保持暂停，直到后续权威快照显式接纳。
#[tokio::test]
async fn authoritative_display_budget_keeps_high_id_primary_active_even_if_secondary_arrived_first()
{
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let hub = VideoSendHub::new(
        MediaRoute::new(client),
        VideoQueueConfig::default(),
        CancellationToken::new(),
        IdrCallbackSlots::default(),
    );

    // 副屏 0 先到会让旧兜底逻辑误选它为主屏；随后按 0、4、1、2、3 的非排序顺序到达。
    for (index, display_id) in [0, 4, 1, 2, 3].into_iter().enumerate() {
        let seq = index as u64 + 1;
        let evicted = hub.enqueue(
            make_display_frame(display_id, seq, true, Instant::now()),
            false,
        );
        assert!(evicted.is_empty(), "初始槽位 {display_id} 不应无故丢帧");
    }
    hub.set_target_bitrate_kbps(256);

    let assignment = DisplayBudgetAssignment {
        total_bitrate_kbps: 256,
        primary_display_id: 4,
        active_display_ids: vec![4, 0, 1, 2],
        paused_display_ids: vec![3],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&assignment);
    assert_eq!(hub.target_bitrate_kbps(), 256);

    let primary_seq = 40;
    let primary_evicted = hub.enqueue(
        make_display_frame(4, primary_seq, true, Instant::now()),
        false,
    );
    assert!(
        !primary_evicted.contains(&primary_seq),
        "真实高 ID 主屏必须解除旧兜底误暂停并允许入队"
    );

    let paused_seq = 30;
    let paused_evicted = hub.enqueue(
        make_display_frame(3, paused_seq, true, Instant::now()),
        false,
    );
    assert_eq!(
        paused_evicted,
        vec![paused_seq],
        "权威 paused_display_ids 中的显示器必须拒绝新帧"
    );

    // 暂停名单中的显示器即使在快照下发后才重建槽位，也不得以默认 active 状态漏入首帧。
    assert!(hub.release_display(3));
    let recreated_paused_seq = 31;
    let recreated_evicted = hub.enqueue(
        make_display_frame(3, recreated_paused_seq, true, Instant::now()),
        false,
    );
    assert_eq!(recreated_evicted, vec![recreated_paused_seq]);

    // 快照外未登记的新屏幕必须初始暂停，不能借“不在 paused 列表”绕过四屏预算上限。
    let arriving_seq = 50;
    let arriving_evicted = hub.enqueue(
        make_display_frame(5, arriving_seq, true, Instant::now()),
        false,
    );
    assert_eq!(arriving_evicted, vec![arriving_seq]);

    // 只有后续权威快照显式把 5 纳入 active_display_ids，才允许恢复入队。
    let admitted_assignment = DisplayBudgetAssignment {
        total_bitrate_kbps: 320,
        primary_display_id: 4,
        active_display_ids: vec![4, 0, 1, 2, 5],
        paused_display_ids: vec![3],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&admitted_assignment);
    let admitted_seq = 51;
    let admitted_evicted = hub.enqueue(
        make_display_frame(5, admitted_seq, true, Instant::now()),
        false,
    );
    assert!(!admitted_evicted.contains(&admitted_seq));

    hub.abort_all();
}

/// hub 恢复后、sender 尚未处理合并 generation 前到达的修复 IDR 必须保留，且水印不能被新帧抬高。
#[tokio::test(flavor = "current_thread")]
async fn early_resume_idr_arriving_before_sender_wakes_is_accepted_not_dropped() {
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let hub = VideoSendHub::new(
        MediaRoute::new(client),
        VideoQueueConfig::default(),
        CancellationToken::new(),
        IdrCallbackSlots::default(),
    );
    let initial = DisplayBudgetAssignment {
        total_bitrate_kbps: 128,
        primary_display_id: 0,
        active_display_ids: vec![0, 1],
        paused_display_ids: Vec::new(),
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&initial);

    // 当前单线程 runtime 在首次 await 前不会运行 sender，因此可确定性构造合并代次。
    let at = Instant::now() + Duration::from_secs(30);
    assert!(
        hub.enqueue(make_display_frame(1, 100, true, at), false)
            .is_empty()
    );
    let paused = DisplayBudgetAssignment {
        total_bitrate_kbps: 64,
        primary_display_id: 0,
        active_display_ids: vec![0],
        paused_display_ids: vec![1],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 0,
    };
    hub.apply_display_budget(&paused);
    // 让 sender 先完成第一代暂停清理并进入恢复等待，后续再制造第二代合并变化。
    yield_until_quiescent().await;
    let resumed = DisplayBudgetAssignment {
        total_bitrate_kbps: 128,
        primary_display_id: 0,
        active_display_ids: vec![0, 1],
        paused_display_ids: Vec::new(),
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&resumed);
    // 等待期间再完成一轮暂停/恢复；最终 watch 值是 false、generation=2，早期帧必须仍受保护。
    hub.apply_display_budget(&paused);
    hub.apply_display_budget(&resumed);

    // hub 已把修复阈值固定在 100；101 与 102 必须在 sender 处理最新 generation 前进入队列。
    assert!(
        hub.enqueue(make_display_frame(1, 101, true, at), false)
            .is_empty()
    );
    assert!(
        hub.enqueue(make_display_frame(1, 102, false, at), false)
            .is_empty()
    );
    assert_eq!(hub.display_metrics(1).expect("副屏槽位").enqueued_frames, 3);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if hub.display_metrics(1).expect("副屏槽位").sent_frames >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("延迟 generation 清理不得删除提前到达的 IDR(101) 与 P(102)");

    let metrics = hub.display_metrics(1).expect("副屏槽位");
    assert_eq!(metrics.dropped_backlog_frames, 0);
    assert!(
        hub.skipping_displays().is_empty(),
        "IDR(101) 必须修复参考链并解除增量跳过状态"
    );
    hub.abort_all();
}

/// watch 合并后的 `暂停 → 恢复` 仍必须立即 reset 半帧旧流，并清理旧 deferred/pending。
#[tokio::test(flavor = "current_thread")]
async fn fast_pause_then_resume_generation_still_resets_half_written_gop_and_deferred() {
    let (_host_ep, _viewer_ep, client, server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let route_epoch = route.snapshot().0;
    let mut send = client.open_uni().await.expect("打开旧 GOP Uni-Stream");
    send.write_all(&[0x5a]).await.expect("触发旧 GOP 建流");
    let mut server_recv = server.accept_uni().await.expect("接受旧 GOP Uni-Stream");
    let mut initial = [0u8; 1];
    server_recv
        .read_exact(&mut initial)
        .await
        .expect("读取旧 GOP 首字节");
    assert_eq!(initial, [0x5a]);
    let mut active_gop = Some(ActiveGopStream::new(send, Instant::now()));
    let mut draining_gop = DrainingGopSlot::new();

    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let t0 = Instant::now();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();
    backlog
        .lock()
        .expect("backlog")
        .begin_first_idr_stream_drain();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(10, true, t0), t0)
            .is_empty()
    );
    let deferred = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (deferred_frame, deferred_keepalive) = deferred.frame.expect("deferred IDR");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            deferred_frame,
            deferred_keepalive,
            t0,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Deferred
    ));
    assert!(recovery.has_deferred_keyframe());
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(11, false, t0), t0)
            .is_empty()
    );

    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(0, false));
    let mut operation_pause_rx = pause_rx.clone();
    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let write_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &write_backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            notify_when_pending(
                entered,
                run_until_sender_interrupt(
                    &route,
                    route_epoch,
                    &mut operation_pause_rx,
                    0,
                    execute_guarded_video_write(write_fut, guard, |_| false),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), write_entered.notified())
        .await
        .expect("阻塞写入必须先进入 Pending 屏障");

    // 同一任务内连续发布且不 await，接收方只可能观察到最终 false，但 generation 已前进到 1。
    pause_tx
        .send(budget_pause_state(1, true))
        .expect("发布预算暂停");
    pause_tx
        .send(budget_pause_state(1, false))
        .expect("立即发布预算恢复");
    let merged = *pause_rx.borrow();
    assert!(!merged.paused);
    assert_eq!(merged.generation, 1);

    let outcome = tokio::time::timeout(Duration::from_millis(300), write_task)
        .await
        .expect("generation 必须打断已经合并恢复的阻塞写入")
        .expect("写入任务未崩溃");
    assert!(matches!(outcome, SenderOperationOutcome::BudgetPaused));

    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, true);
    assert!(active_gop.is_none(), "半帧旧 GOP 必须立即取走并 reset");
    cleanup_budget_pause(
        (&mut active_gop, &mut draining_gop),
        &backlog,
        &mut recovery,
        &skip_flag,
        None,
        reset_code,
        1,
    );
    assert!(backlog.lock().expect("backlog").is_empty());
    assert!(!recovery.has_deferred_keyframe());

    let mut byte = [0u8; 1];
    let read_result =
        tokio::time::timeout(Duration::from_secs(1), server_recv.read_exact(&mut byte))
            .await
            .expect("读取 reset 后的旧 GOP");
    assert!(
        matches!(
            read_result,
            Err(iroh::endpoint::ReadExactError::ReadError(
                iroh::endpoint::ReadError::Reset(_)
            ))
        ),
        "合并恢复不得放过半帧旧流: {read_result:?}"
    );

    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, Instant::now());
    let guard = backlog.lock().expect("backlog");
    assert!(guard.is_reference_chain_broken());
    assert_eq!(guard.broken_after_seq(), Some(11));
    drop(guard);
    assert!(recovery.begin_cycle(&backlog, Instant::now(), &skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// 旧代次不得出队新恢复 IDR；open_uni 尚未建流时中断关键帧也必须保留恢复需求。
#[test]
fn stale_generation_loop_cannot_dequeue_new_generation_resume_idr_nor_lose_recovery_on_open_uni_abort()
 {
    let now = Instant::now();

    // 场景 A：generation=0 的旧循环在 hub 已发布 generation=1 后尝试出队。
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    assert!(backlog.push(make_frame(100, true, now), now).is_empty());
    backlog.on_hub_budget_pause(1);
    backlog.on_hub_budget_resume(1);
    assert!(backlog.push(make_frame(101, true, now), now).is_empty());

    assert!(
        backlog.dequeue_for_sender_if_generation(now, 0).is_none(),
        "旧 generation 不得弹出新代次 IDR"
    );
    assert_eq!(backlog.len(), 1, "失败的代次检查不得消耗队列帧");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(100));
    let outcome = backlog
        .dequeue_for_sender_if_generation(now, 1)
        .expect("新 generation 必须能够出队");
    assert!(outcome.keyframe_repairs_chain);
    let (frame, _) = outcome.frame.expect("新代次 IDR 必须保留");
    assert_eq!(frame.header.frame_seq, 101);

    // 场景 B：修复 IDR 已出队且参考链/需求均清零，open_uni 尚未创建 active_gop。
    let (backlog, frame, keepalive) = dequeued_repair_idr_without_demand(1, 100, now);
    let mut recovery = SenderRecoveryCoordinator::new();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    assert!(matches!(
        recovery
            .handle_dequeued_frame(&backlog, frame, keepalive, now, &skip_flag, &on_idr_needed,),
        SenderFrameSelection::Ready {
            keyframe_repairs_chain: true,
            ..
        }
    ));
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(!guard.is_reference_chain_broken());
        assert!(!guard.take_drop_idr_demand());
    }

    let mut active_gop = None;
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    // 精确模拟 open_uni 前的 BudgetPaused：没有活跃流，但当前帧是关键帧。
    reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, true);
    assert!(active_gop.is_none());
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(
            guard.take_drop_idr_demand(),
            "仅 frame_is_keyframe 分支就必须重新建立恢复需求"
        );
        // take 断言会消费一次性标志；恢复现场后继续走真实 cleanup/prepare，验证参考链与回调。
        guard.mark_budget_pause_reset();
    }

    let mut draining_gop = DrainingGopSlot::new();
    cleanup_budget_pause(
        (&mut active_gop, &mut draining_gop),
        &backlog,
        &mut recovery,
        &skip_flag,
        None,
        reset_code,
        1,
    );
    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, now);
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert!(
        recovery.begin_cycle(&backlog, now, &skip_flag, &on_idr_needed),
        "open_uni 前中断的修复 IDR 必须保留恢复需求"
    );
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(101, true, now), now)
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender_if_generation(now, 1)
        .expect("恢复后的新周期必须出队");
    assert!(outcome.keyframe_repairs_chain);
    let (frame, keepalive) = outcome.frame.expect("恢复 IDR(101)");
    assert!(matches!(
        recovery
            .handle_dequeued_frame(&backlog, frame, keepalive, now, &skip_flag, &on_idr_needed,),
        SenderFrameSelection::Ready {
            keyframe_repairs_chain: true,
            ..
        }
    ));
}

/// 真实 `Poll::Pending` 的 `open_uni` 被预算暂停打断后，未写出关键帧必须重新触发 IDR 回调。
#[tokio::test(flavor = "current_thread")]
async fn pending_open_uni_budget_pause_restores_unwritten_idr_demand() {
    let (_server_ep, _client_ep, client, server) =
        loopback_connection_with_single_uni_stream().await;
    let mut first_send = client.open_uni().await.expect("占用唯一 Uni-Stream");
    first_send
        .write_all(&[0x5a])
        .await
        .expect("激活第一条 Uni-Stream");
    let mut first_recv = server.accept_uni().await.expect("接受第一条 Uni-Stream");
    let mut initial = [0u8; 1];
    first_recv
        .read_exact(&mut initial)
        .await
        .expect("读取第一条 Uni-Stream");
    assert_eq!(initial, [0x5a]);

    let now = Instant::now();
    let (backlog, frame, keepalive) = dequeued_repair_idr_without_demand(1, 101, now);
    let mut recovery = SenderRecoveryCoordinator::new();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    assert!(matches!(
        recovery
            .handle_dequeued_frame(&backlog, frame, keepalive, now, &skip_flag, &on_idr_needed,),
        SenderFrameSelection::Ready {
            keyframe_repairs_chain: true,
            ..
        }
    ));

    let mut active_gop = None;
    let route = MediaRoute::new(client.clone());
    let route_epoch = route.snapshot().0;
    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(1, false));
    let mut operation_pause_rx = pause_rx.clone();
    let open_entered = Arc::new(Notify::new());
    let open_task = {
        let route = route.clone();
        let client = client.clone();
        let entered = Arc::clone(&open_entered);
        tokio::spawn(async move {
            notify_when_pending(
                entered,
                run_until_sender_interrupt(
                    &route,
                    route_epoch,
                    &mut operation_pause_rx,
                    1,
                    client.open_uni(),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), open_entered.notified())
        .await
        .expect("真实 open_uni 必须先返回 Poll::Pending");
    assert!(active_gop.is_none());
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(!guard.is_reference_chain_broken());
        assert!(!guard.take_drop_idr_demand());
    }

    pause_tx
        .send(budget_pause_state(2, true))
        .expect("发布预算暂停");
    let outcome = tokio::time::timeout(Duration::from_millis(300), open_task)
        .await
        .expect("BudgetPaused 必须打断 Pending 的 open_uni")
        .expect("open_uni 任务未崩溃");
    assert!(matches!(outcome, SenderOperationOutcome::BudgetPaused));

    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, true);
    assert!(active_gop.is_none());
    pause_tx
        .send(budget_pause_state(2, false))
        .expect("发布新代次恢复");

    // 不经过会独立造水印的完整清理，直接验证 reset 需求驱动真实 prepare 与回调。
    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, now);
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert!(
        recovery.begin_cycle(&backlog, now, &skip_flag, &on_idr_needed),
        "未写出的修复 IDR 必须在恢复时重新触发 IDR 回调"
    );
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// stale gen1 清理不得消费 gen2 的恢复标记，也不得清空 gen2 的 IDR/P 帧。
#[test]
fn stale_gen1_cleanup_cannot_consume_gen2_resume_marker_or_wipe_gen2_frames() {
    let now = Instant::now();
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    assert!(backlog.push(make_frame(100, true, now), now).is_empty());

    // 1) sender 读到 gen1 暂停；2) hub 完成 gen1 恢复。
    backlog.on_hub_budget_pause(1);
    backlog.on_hub_budget_resume(1);
    // 3) hub 进入 gen2 暂停；4) hub 完成 gen2 恢复并接纳 IDR(201)/P(202)。
    backlog.on_hub_budget_pause(2);
    backlog.on_hub_budget_resume(2);
    assert!(backlog.push(make_frame(201, true, now), now).is_empty());
    assert!(backlog.push(make_frame(202, false, now), now).is_empty());
    assert_eq!(backlog.len(), 2);

    // 5) stale gen1 清理必须完全无副作用。
    backlog.cleanup_budget_pause_for_generation(1);
    assert_eq!(backlog.len(), 2, "stale gen1 不得删除 gen2 帧");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(100));

    // 6) gen2 清理才能消费自己的标记；若 gen1 已误消费，这里会退化成全清并暴露问题。
    backlog.cleanup_budget_pause_for_generation(2);
    assert_eq!(backlog.len(), 2, "gen2 清理必须保留恢复期 IDR/P");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(100));

    let first = backlog
        .dequeue_for_sender_if_generation(now, 2)
        .expect("gen2 IDR 必须仍可出队");
    assert!(first.keyframe_repairs_chain);
    let (frame, _) = first.frame.expect("IDR(201)");
    assert_eq!(frame.header.frame_seq, 201);
    assert_eq!(backlog.len(), 1, "P(202) 不得被任何一代清理误删");
    let second = backlog
        .dequeue_for_sender_if_generation(now, 2)
        .expect("gen2 P 帧必须仍可出队");
    let (frame, _) = second.frame.expect("P(202)");
    assert_eq!(frame.header.frame_seq, 202);
    assert!(!frame.is_keyframe());
}
