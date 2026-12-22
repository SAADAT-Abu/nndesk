//! 无头被控端单会话脏标记状态（`SessionControlState`）、退出精准恢复、剪贴板发送泵与阻塞显示指令拦截（`session_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN,
    StreamNegotiation, clear_security_resource_ownership,
    ports::system::{ClipboardPort, HostPowerControlPort},
    revoke_security_commands_for_owner, security_resource_has_owner, security_resource_owned_by,
    security_resource_recovery_pending_for_owner,
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_protocol::{ClipboardPayload, SystemControlKind};
use nndesk_transport::IrohPeerTransport;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{ControlContext, enqueue_system_control_ack};
use crate::session_control_os::{
    OS_CONTROL_OP_TIMEOUT, spawn_attach_virtual_display_op, spawn_detach_virtual_display_op,
    spawn_restore_displays_op, spawn_virtual_display_op,
};

const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(test)]
#[path = "../tests/units/clipboard_write_barrier.rs"]
mod barrier_tests;

/// 单会话系统控制副作用的原子脏标记与偏好状态。
pub(crate) struct SessionControlState {
    pub(crate) viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub(crate) privacy_screen_active: Arc<AtomicBool>,
    pub(crate) host_muted_touched: Arc<AtomicBool>,
    pub(crate) host_audio_muted: Arc<AtomicBool>,
    pub(crate) restore_host_audio_on_disconnect: Arc<AtomicBool>,
    pub(crate) display_mode_modified: Arc<AtomicBool>,
    pub(crate) input_locked_active: Arc<AtomicBool>,
    pub(crate) viewport_fit_touched: Arc<AtomicBool>,
    pub(crate) prefer_hardware_codec: Arc<AtomicBool>,
    pub(crate) saved_hw_format: Mutex<Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>>,
    /// 本会话在物理输入锁账本中的唯一持有者标识。
    pub(crate) input_lock_owner: String,
}

impl SessionControlState {
    pub(crate) fn new(prefer_hardware_encoder: bool) -> Self {
        Self {
            viewport_fit: None,
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            host_audio_muted: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
            viewport_fit_touched: Arc::new(AtomicBool::new(false)),
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hardware_encoder)),
            saved_hw_format: Mutex::new(None),
            input_lock_owner: "host-session".to_owned(),
        }
    }

    /// 在适配器调用前登记恢复责任，失败时也保留断连恢复或显式丢弃义务。
    pub(crate) fn run_host_mute_operation(
        &self,
        control: &dyn HostPowerControlPort,
        muted: bool,
    ) -> Result<(), AppError> {
        self.host_muted_touched.store(true, Ordering::SeqCst);
        control.set_host_audio_muted(muted)
    }

    /// 绑定会话唯一标识，使退出时只释放本会话持有的物理输入锁引用。
    pub(crate) fn with_input_lock_owner(mut self, owner: impl Into<String>) -> Self {
        self.input_lock_owner = owner.into();
        self
    }

    pub(crate) fn with_viewport_fit(
        mut self,
        ctrl: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    ) -> Self {
        self.viewport_fit = ctrl;
        self
    }
}

/// 当软编解码模式激活（`prefer_hw == false`）时，强制钳制流协商至软件编码器支持的 `H.264 + YUV420 + 8-bit`。
pub(crate) fn enforce_software_codec_clamp(clamped: &mut StreamNegotiation, prefer_hw: bool) {
    if prefer_hw {
        return;
    }
    if clamped.selected_codec != VideoCodecKind::H264 {
        clamped.selected_codec = VideoCodecKind::H264;
        push_unique_reason(
            &mut clamped.adjustment_reasons,
            "Hardware encoding is off, so software encoding mode switched to H.264 automatically",
        );
    }
    if clamped.chroma != ChromaSubsampling::Yuv420 {
        clamped.chroma = ChromaSubsampling::Yuv420;
        push_unique_reason(
            &mut clamped.adjustment_reasons,
            "Software codec mode only supports standard YUV 4:2:0 chroma; fell back automatically",
        );
    }
    if clamped.color_depth != ColorDepth::Bit8 {
        clamped.color_depth = ColorDepth::Bit8;
        push_unique_reason(
            &mut clamped.adjustment_reasons,
            "Software codec mode only supports SDR 8-bit depth; fell back automatically",
        );
    }
}

fn push_unique_reason(reasons: &mut Vec<String>, reason: &str) {
    if !reasons.iter().any(|existing| existing == reason) {
        reasons.push(reason.to_owned());
    }
}

/// 拦截会触发底层虚拟屏驱动阻塞调用的消息，直接下沉至独立异步任务以保证 Plane 0 零阻塞。
pub(super) fn try_intercept_blocking_display_msg(
    ctx: &Arc<ControlContext>,
    msg: &ControlMessage,
) -> bool {
    match msg {
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        } => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("View-only sessions cannot change the remote display topology".to_owned()),
                );
            } else {
                spawn_virtual_display_op(
                    Arc::clone(ctx),
                    *width,
                    *height,
                    *refresh_hz,
                    *make_primary,
                );
            }
            true
        }
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        } => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("View-only sessions cannot mount remote virtual displays".to_owned()),
                );
            } else {
                spawn_attach_virtual_display_op(
                    Arc::clone(ctx),
                    *slot,
                    *width,
                    *height,
                    *refresh_hz,
                    *mode,
                );
            }
            true
        }
        ControlMessage::DetachVirtualDisplay { display_id } => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::DetachVirtualDisplay,
                    false,
                    Some("View-only sessions cannot unmount remote virtual displays".to_owned()),
                );
            } else {
                spawn_detach_virtual_display_op(Arc::clone(ctx), *display_id);
            }
            true
        }
        ControlMessage::RestoreDisplays => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::RestoreDisplays,
                    false,
                    Some(
                        "View-only sessions cannot restore the remote display topology".to_owned(),
                    ),
                );
            } else {
                spawn_restore_displays_op(Arc::clone(ctx));
            }
            true
        }
        _ => false,
    }
}

/// 无头被控端剪贴板变化轮询发送泵参数包。
pub(crate) struct ClipboardTxArgs {
    pub peer: Arc<IrohPeerTransport>,
    pub webrtc_slot: crate::host_ext_handlers::WebRtcSessionSlot,
    pub file_guard: Arc<nndesk_infrastructure::HostFileAccessGuard>,
    pub virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    pub session_id: nndesk_domain::SessionId,
    pub allow_file_transfer: bool,
    pub clipboard: Arc<SystemClipboardPort>,
    pub clipboard_sync_enabled: Arc<AtomicBool>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub clipboard_outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub clip_gate: Option<Arc<crate::session_pumps::clip_bulk::ClipGate>>,
    pub cancel: CancellationToken,
}

/// 生成 250ms 周期的被控端本地剪贴板增量轮询发送泵：
/// - 对端声明 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 时经 `VirtualClipboardShelf`（1.5s 枚举预算）下发 `ClipboardVirtualFilesOffer`；
/// - 旧对端仅声明 `FEAT_REMOTE_FILE_OFFER` 时自动沿用既有 `RemoteFilesOffered` 顶层普通文件兼容路径。
pub(crate) fn spawn_clipboard_tx_task(args: ClipboardTxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        let mut last_polled_seq: Option<u64> = None;
        // 出站去重绑定远端覆写代次：`A → B → A` 的第二次 `A` 必须重新发送。
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        let mut next_offer_id = 1_u64;

        loop {
            tokio::select! {
                _ = args.cancel.cancelled() => break,
                _ = interval.tick() => {
                    if !args.clipboard_sync_enabled.load(Ordering::SeqCst) {
                        continue;
                    }
                    if !args.orchestrator.owns_clipboard_sync(args.session_id) {
                        continue;
                    }
                    let epoch = args.clip_gate.as_ref().and_then(|gate| gate.token());
                    if args.clip_gate.is_some() && epoch.is_none() { continue; }
                    let seq_before = args.clipboard.change_sequence();
                    if seq_before.is_some() && seq_before == last_polled_seq {
                        continue;
                    }
                    if args.allow_file_transfer
                        && let Some(peer_caps) = args.orchestrator.peer_capabilities_ext(args.session_id)
                    {
                        if peer_caps.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE) {
                            let sc = Arc::clone(&args.clipboard);
                            let fg = Arc::clone(&args.file_guard);
                            let shelf = Arc::clone(&args.virtual_clip_shelf);
                            let caps = peer_caps.clone();
                            let gate = args.clip_gate.clone();
                            let offer_epoch = epoch.clone();
                            if let Ok(Some(offer_msg)) = tokio::task::spawn_blocking(move || {
                                if let (Some(gate), Some(token)) = (gate, offer_epoch) {
                                    gate.with_epoch(&token, || crate::session_vclip_bridge::collect_virtual_clipboard_tree_offer(&sc, &fg, &shelf, &caps)).flatten()
                                } else {
                                    crate::session_vclip_bridge::collect_virtual_clipboard_tree_offer(&sc, &fg, &shelf, &caps)
                                }
                            })
                            .await
                            {
                                if epoch.as_ref().is_some_and(|token| token.is_cancelled()) {
                                    args.virtual_clip_shelf.clear_and_withdraw();
                                    args.file_guard.clear_clipboard_offered_files();
                                    continue;
                                }
                                if args
                                    .webrtc_slot
                                    .send_control_prefer_p2p(&args.peer, &offer_msg)
                                    .await
                                    .is_err()
                                {
                                    // 瞬时拥塞/超时不得让剪贴板同步永久停摆。
                                    tracing::warn!("Sending the host clipboard file offer failed; keep polling and retry on the next tick");
                                }
                                last_polled_seq = seq_before;
                                continue;
                            }
                        } else if peer_caps.supports(nndesk_protocol::FEAT_REMOTE_FILE_OFFER) {
                            let sc = Arc::clone(&args.clipboard);
                            let fg = Arc::clone(&args.file_guard);
                            if let Ok(Some(files)) = tokio::task::spawn_blocking(move || {
                                crate::host_net_diag::collect_offered_clipboard_files(&sc, Some(&fg))
                            })
                            .await
                            {
                                if epoch.as_ref().is_some_and(|token| token.is_cancelled()) { continue; }
                                let offer_id = next_offer_id;
                                next_offer_id = next_offer_id.saturating_add(1);
                                if args
                                    .webrtc_slot
                                    .send_control_prefer_p2p(
                                        &args.peer,
                                        &ControlMessage::RemoteFilesOffered { offer_id, files },
                                    )
                                    .await
                                    .is_err()
                                {
                                    tracing::warn!("Sending the host regular file offer failed; keep polling and retry on the next tick");
                                    continue;
                                }
                                last_polled_seq = seq_before;
                                continue;
                            }
                        }
                    }
                    match args.clipboard.read().await {
                        Ok(Some(payload)) => {
                            if epoch.as_ref().is_some_and(|token| token.is_cancelled()) { continue; }
                            args.file_guard.clear_clipboard_offered_files();
                            let _ = args.virtual_clip_shelf.clear_and_withdraw();
                            let mut hasher = blake3::Hasher::new();
                            match &payload {
                                ClipboardPayload::Text(text) => {
                                    hasher.update(b"T:");
                                    hasher.update(text.as_bytes());
                                }
                                ClipboardPayload::ImagePng(png) => {
                                    hasher.update(b"I:");
                                    hasher.update(png);
                                }
                            }
                            let digest = Some(hasher.finalize());
                            if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload)
                            {
                                tracing::warn!(
                                    bytes = nndesk_application::clipboard_payload_len(&payload),
                                    "The host clipboard payload exceeds the single frame budget; skipping sync this round"
                                );
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if digest.is_some_and(|digest| {
                                args.clipboard_outbound.is_duplicate(last_sent, digest)
                            }) {
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if args.webrtc_slot
                                .send_control_prefer_p2p(&args.peer, &ControlMessage::ClipboardUpdate(payload))
                                .await
                                .is_err()
                            {
                                tracing::warn!("Failed to send the host clipboard update; keeping the poll to retry next tick");
                                continue;
                            }
                            if let Some(digest) = digest {
                                last_sent = Some((args.clipboard_outbound.generation(), digest));
                            }
                            last_polled_seq = seq_before;
                        }
                        Ok(None) => {
                            last_polled_seq = seq_before;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    })
}

/// 无头被控端单槽最新优先异步剪贴板写入器：
/// - 串行落盘最新剪贴板载荷，避免突发更新乱序与无界 `tokio::spawn`；
/// - 绑定会话 `cancel` 与单次写入超时，会话断开后绝不写入残留远端数据；
/// - 逐序列记录写盘结局，失败/超时绝不冒充已应用（否则粘贴会读到旧内容）。
#[derive(Clone, Default)]
pub(crate) struct HostLatestClipboardWriter {
    latest: Arc<Mutex<Option<(u64, ClipboardPayload)>>>,
    notify: Arc<Notify>,
    submitted_seq: Arc<AtomicU64>,
    applied_seq: Arc<AtomicU64>,
    settled: Arc<Mutex<Option<(u64, bool)>>>,
    idle: Arc<Notify>,
}

/// 单次粘贴前屏障的权威写盘结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostClipboardWriteOutcome {
    /// 调用时刻之前没有待写载荷，或所有待写载荷已成功落盘。
    Applied,
    /// 待写载荷写入失败或超时，此时注入粘贴必然读到旧内容。
    Failed,
    /// 会话已取消/换代，调用方不得再注入任何输入。
    Cancelled,
}

impl HostLatestClipboardWriter {
    /// 非阻塞提交最新主控端剪贴板载荷（覆盖尚未写入的陈旧值）。
    pub(crate) fn submit(&self, payload: ClipboardPayload) {
        let seq = self.submitted_seq.fetch_add(1, Ordering::AcqRel) + 1;
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, payload));
        self.notify.notify_one();
    }

    /// 等待调用时刻之前已提交的剪贴板写入完全落盘。
    ///
    /// 设计约束：取消必须立即返回 `Cancelled`，不得靠 300ms 超时兜底；等待结束后调用方还要
    /// 再复核一次取消状态，确保断开的会话不会被注入迟到按键。
    pub(crate) async fn wait_idle(&self, cancel: &CancellationToken) -> HostClipboardWriteOutcome {
        let target = self.submitted_seq.load(Ordering::Acquire);
        loop {
            if cancel.is_cancelled() {
                return HostClipboardWriteOutcome::Cancelled;
            }
            if self.applied_seq.load(Ordering::Acquire) >= target {
                return HostClipboardWriteOutcome::Applied;
            }
            if self
                .settled
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some_and(|(seq, applied)| seq >= target && !applied)
            {
                return HostClipboardWriteOutcome::Failed;
            }
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.applied_seq.load(Ordering::Acquire) >= target {
                return HostClipboardWriteOutcome::Applied;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return HostClipboardWriteOutcome::Cancelled,
                _ = notified => {}
            }
        }
    }

    /// 启动唯一受 `cancel` 约束的有界串行剪贴板写入协程。
    pub(crate) fn spawn_worker(
        &self,
        clip: Arc<SystemClipboardPort>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let latest = Arc::clone(&self.latest);
        let notify = Arc::clone(&self.notify);
        let applied = Arc::clone(&self.applied_seq);
        let settled = Arc::clone(&self.settled);
        let idle = Arc::clone(&self.idle);
        let token = nndesk_infrastructure::ClipboardWriteToken::acquire();
        tokio::spawn(async move {
            loop {
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let item = latest.lock().unwrap_or_else(|p| p.into_inner()).take();
                let Some((seq, payload)) = item else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                };
                if cancel.is_cancelled() {
                    break;
                }
                let outcome = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    result = tokio::time::timeout(
                        OS_CONTROL_OP_TIMEOUT,
                        clip.write_fenced(&payload, token.id()),
                    ) => result,
                };
                let applied_now = match outcome {
                    Ok(Ok(applied_now)) => applied_now,
                    Ok(Err(error)) => {
                        warn!(sequence = seq, %error, "Writing the host system clipboard failed; paste will use the old content");
                        false
                    }
                    Err(_) => {
                        warn!(
                            sequence = seq,
                            timeout_ms = OS_CONTROL_OP_TIMEOUT.as_millis(),
                            "Writing the host system clipboard timed out; paste will use the old content"
                        );
                        false
                    }
                };
                if applied_now {
                    applied.fetch_max(seq, Ordering::AcqRel);
                }
                *settled.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, applied_now));
                idle.notify_waiters();
                if !applied_now
                    && !nndesk_infrastructure::clipboard_write_token_is_active(token.id())
                {
                    break;
                }
            }
            idle.notify_waiters();
        })
    }
}

/// 注入粘贴前等待已提交剪贴板写入落盘，并在等待后复核会话取消状态。
///
/// 返回 `false` 表示会话已取消，调用方必须停止注入后续任何输入（含已排队的粘贴按键）。
pub(crate) async fn barrier_host_clipboard_before_paste(
    writer: &HostLatestClipboardWriter,
    cancel: &CancellationToken,
    budget: Duration,
) -> bool {
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => HostClipboardWriteOutcome::Cancelled,
        outcome = writer.wait_idle(cancel) => outcome,
        _ = tokio::time::sleep(budget) => {
            warn!(budget_ms = budget.as_millis(), "Timed out waiting for the clipboard write to land; continuing to inject the paste keys");
            HostClipboardWriteOutcome::Failed
        }
    };
    match outcome {
        HostClipboardWriteOutcome::Applied => !cancel.is_cancelled(),
        HostClipboardWriteOutcome::Failed => {
            warn!(
                "The clipboard write before paste did not succeed; the target app may paste old content"
            );
            !cancel.is_cancelled()
        }
        HostClipboardWriteOutcome::Cancelled => false,
    }
}

/// 按本会话原子脏标记在阻塞线程池中有界恢复宿主机安全交互态。
pub(crate) async fn restore_system_control_bounded(
    control: Arc<dyn HostPowerControlPort>,
    state: Arc<SessionControlState>,
    active_client_exit: bool,
) {
    let revoked = revoke_security_commands_for_owner(&state.input_lock_owner);
    if revoked > 0 {
        warn!(
            owner = %state.input_lock_owner,
            revoked,
            "Session disconnect revoked the pending privacy screen/physical input lock command tokens"
        );
    }
    let owner = state.input_lock_owner.clone();
    let privacy_owned_by_self =
        security_resource_owned_by(&owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    let privacy_owned_by_other =
        security_resource_has_owner(SECURITY_RESOURCE_PRIVACY_SCREEN) && !privacy_owned_by_self;
    if privacy_owned_by_other {
        // 隐私屏为进程级单例，已被新会话接管时旧会话释放不得发送 Off 覆盖新状态。
        state.privacy_screen_active.store(false, Ordering::SeqCst);
        clear_security_resource_ownership(&owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    }
    let restore_privacy = !privacy_owned_by_other
        && (state.privacy_screen_active.load(Ordering::SeqCst)
            || privacy_owned_by_self
            || security_resource_recovery_pending_for_owner(
                &owner,
                SECURITY_RESOURCE_PRIVACY_SCREEN,
            ));
    let restore_audio_enabled = state
        .restore_host_audio_on_disconnect
        .load(Ordering::SeqCst);
    // 原子领取音频脏标记，失败时放回；成功时不覆盖清理期间新产生的脏标记。
    let host_muted_touched = state.host_muted_touched.swap(false, Ordering::SeqCst);
    let restore_audio = host_muted_touched && restore_audio_enabled;
    let discard_audio = host_muted_touched && !restore_audio_enabled;
    let input_owned_by_self = security_resource_owned_by(&owner, SECURITY_RESOURCE_INPUT_LOCK);
    let input_owned_by_other =
        security_resource_has_owner(SECURITY_RESOURCE_INPUT_LOCK) && !input_owned_by_self;
    let still_owner_in_service = control.input_lock_held_for_owner(&owner);
    let input_recovery_self =
        security_resource_recovery_pending_for_owner(&owner, SECURITY_RESOURCE_INPUT_LOCK)
            || control.input_lock_recovery_pending_for_owner(&owner);
    let unlock_input = if input_owned_by_other && !still_owner_in_service && !input_recovery_self {
        // 物理锁归属也已由新会话接管：旧会话不再发送解锁，避免误触新会话责任。
        state.input_locked_active.store(false, Ordering::SeqCst);
        false
    } else {
        state.input_locked_active.load(Ordering::SeqCst)
            || input_owned_by_self
            || input_recovery_self
            || still_owner_in_service
    };
    let restore_display = state.display_mode_modified.swap(false, Ordering::SeqCst);
    let restore_viewport = state.viewport_fit_touched.swap(false, Ordering::SeqCst);

    if !restore_privacy
        && !restore_audio
        && !discard_audio
        && !unlock_input
        && !restore_display
        && !restore_viewport
    {
        return;
    }

    let task = tokio::task::spawn_blocking(move || {
        if unlock_input {
            match control.set_input_locked_for_owner(false, &owner) {
                Ok(()) => {
                    if !control.input_lock_recovery_pending_for_owner(&owner) {
                        state.input_locked_active.store(false, Ordering::SeqCst);
                        clear_security_resource_ownership(&owner, SECURITY_RESOURCE_INPUT_LOCK);
                    }
                }
                Err(err) => {
                    state.input_locked_active.store(true, Ordering::SeqCst);
                    warn!(
                        "Failed to release the physical input lock on session exit; keeping the retry marker: {err}"
                    );
                }
            }
        }
        if restore_privacy {
            match control.release_privacy_for_owner(&owner) {
                Ok(()) => {
                    state.privacy_screen_active.store(false, Ordering::SeqCst);
                    clear_security_resource_ownership(&owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
                }
                Err(err) => {
                    state.privacy_screen_active.store(true, Ordering::SeqCst);
                    warn!(
                        "Failed to restore privacy mode on session exit; keeping the retry marker: {err}"
                    );
                }
            }
        }
        if restore_audio {
            match control.restore_host_audio_state() {
                Ok(()) => {
                    // 恢复期间的新静音请求已重新置脏，旧结果不得覆盖它。
                    if !state.host_muted_touched.load(Ordering::SeqCst) {
                        state.host_audio_muted.store(false, Ordering::SeqCst);
                    }
                }
                Err(err) => {
                    state.host_muted_touched.store(true, Ordering::SeqCst);
                    warn!(
                        "Failed to restore the host audio mute state on session exit; keeping the retry marker: {err}"
                    );
                }
            }
        }
        if discard_audio {
            match control.discard_saved_audio_state() {
                Ok(()) => {
                    // 仅丢弃恢复基线，不改写设备真实静音态。
                }
                Err(err) => {
                    state.host_muted_touched.store(true, Ordering::SeqCst);
                    warn!(
                        "Failed to discard the host audio restore baseline on session exit; keeping the retry marker: {err}"
                    );
                }
            }
        }
        if restore_display {
            let _ = control.restore_display_settings();
        }
        if restore_viewport {
            if let Some(ref vf) = state.viewport_fit {
                let _ = vf.on_session_disconnected(active_client_exit, None);
            } else if active_client_exit {
                let _ =
                    control.apply_mobile_viewport_fit(nndesk_protocol::MobileViewportFitParams {
                        force_restore_all: true,
                        ..Default::default()
                    });
            }
        }
    });
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!("The task restoring system security controls on session exit failed: {err}")
        }
        Err(_) => warn!("Restoring system security controls on session exit timed out (3s)"),
    }
}
