//! 光标最新状态邮箱：位置更新可合并，形状与可见性脏标记在消费者确认前不得丢失。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

use crossbeam_channel::Sender;
use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, CursorObservation, ScreenCapturer, normalize_cursor_coord},
};
use nndesk_domain::CursorCaptureMode;
use nndesk_protocol::CursorBitmap;
use tokio::sync::{Notify, watch};

use crate::input::CursorStateTracker;

pub use crate::pipeline::cursor_boundary_feed::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary,
};

/// 将领域枚举编码进确认原子，未知值统一按最保守的 `Excluded` 处理。
const fn cursor_capture_mode_from_u8(value: u8) -> CursorCaptureMode {
    match value {
        0 => CursorCaptureMode::Embedded,
        1 => CursorCaptureMode::Separate,
        _ => CursorCaptureMode::Excluded,
    }
}

/// 将领域枚举转换为稳定的原子存储值，禁止依赖 Rust 枚举默认判别式。
const fn cursor_capture_mode_to_u8(mode: CursorCaptureMode) -> u8 {
    match mode {
        CursorCaptureMode::Embedded => 0,
        CursorCaptureMode::Separate => 1,
        CursorCaptureMode::Excluded => 2,
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingCursorBoundary {
    revision: u64,
    capture_mode: CursorCaptureMode,
}

/// 将采集代次与最终编码投递连接起来，避免用编码前的预估帧序号冒充迁移边界。
pub(crate) struct CursorBoundaryPublisher {
    sender: watch::Sender<CursorCaptureBoundary>,
    feed_sender: CursorBoundaryFeedSender,
    pending: Mutex<Option<PendingCursorBoundary>>,
}

impl CursorBoundaryPublisher {
    /// 初始边界固定为 revision 0、首个 runner 帧序号 1；后续边界只由真实编码产物推进。
    fn new(initial: CursorCaptureMode) -> Self {
        let initial_boundary = CursorCaptureBoundary {
            revision: 0,
            capture_mode: initial,
            first_runner_frame_seq: 1,
        };
        let (sender, _) = watch::channel(initial_boundary);
        let (feed_sender, _) = CursorBoundaryFeed::new_pair(initial_boundary);
        Self {
            sender,
            feed_sender,
            pending: Mutex::new(None),
        }
    }

    /// 启动握手只确认后端真实形态，不制造运行期迁移边界。
    fn initialize(&self, mode: CursorCaptureMode) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let initial = CursorCaptureBoundary {
            revision: 0,
            capture_mode: mode,
            first_runner_frame_seq: 1,
        };
        self.feed_sender.reset_latest(initial);
        self.sender.send_replace(initial);
    }

    /// 记录最新迁移；快速连续迁移只保留最新 epoch，旧 epoch 产物永远无法发布旧边界。
    fn expect_transition(&self, revision: u64, capture_mode: CursorCaptureMode) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(PendingCursorBoundary {
            revision,
            capture_mode,
        });
    }

    /// 在编码帧实际进入输出队列前发布其真实帧序号；队列满时由调用方跳过本次发布。
    pub(crate) fn publish_encoded(&self, cursor_capture_epoch: u64, frame_seq: u64) {
        let boundary = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            let Some(next) = *pending else {
                return;
            };
            if cursor_capture_epoch != next.revision {
                return;
            }
            *pending = None;
            CursorCaptureBoundary {
                revision: next.revision,
                capture_mode: next.capture_mode,
                first_runner_frame_seq: frame_seq.max(1),
            }
        };
        // FIFO 写入与 watch 兼容发布都发生在 encoded_tx.try_send 之前，视频接收后可同步排空。
        self.feed_sender.send_boundary(boundary);
        self.sender.send_replace(boundary);
    }

    fn receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.sender.subscribe()
    }

    fn feed(&self) -> CursorBoundaryFeed {
        self.feed_sender.feed()
    }
}

/// 采集线程与控制面共享的真实模式及单调 `cursor_capture_epoch`。
pub(crate) struct CursorModeControl {
    effective_mode: AtomicU8,
    /// 旧宿主迁移用的预编码暂存序号；新边界必须改用 FIFO feed 中的真实投递序号。
    effective_frame_seq: AtomicU64,
    revision: AtomicU64,
    commit_lock: Mutex<()>,
    boundary: CursorBoundaryPublisher,
}

impl CursorModeControl {
    /// 以请求值初始化共享状态；采集器真实值在启动握手完成前再确认一次。
    pub(crate) fn new(initial: CursorCaptureMode) -> Self {
        Self {
            effective_mode: AtomicU8::new(cursor_capture_mode_to_u8(initial)),
            effective_frame_seq: AtomicU64::new(1),
            revision: AtomicU64::new(0),
            commit_lock: Mutex::new(()),
            boundary: CursorBoundaryPublisher::new(initial),
        }
    }

    /// 无锁读取最近确认的真实采集形态。
    pub(crate) fn mode(&self) -> CursorCaptureMode {
        cursor_capture_mode_from_u8(self.effective_mode.load(Ordering::Acquire))
    }

    /// 当前 epoch 同时作为公开边界 revision，失败命令和无变化命令均不推进它。
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// 完成启动握手，将兼容 watch 与 FIFO latest 纠正为后端真实形态而保持 revision 0。
    pub(crate) fn initialize(&self, mode: CursorCaptureMode, effective_frame_seq: u64) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.effective_mode
            .store(cursor_capture_mode_to_u8(mode), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        self.revision.store(0, Ordering::Release);
        self.boundary.initialize(mode);
    }

    /// 提交控制命令的真实回落值；实际形态变化或请求被后端回落都递增 epoch。
    /// 后一种情况即使新旧枚举同为 `Excluded`，也代表采集表示已经历一次后端迁移。
    pub(crate) fn commit_command(
        &self,
        requested: CursorCaptureMode,
        actual: CursorCaptureMode,
        effective_frame_seq: u64,
    ) -> (CursorCaptureMode, u64) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        let previous = self.mode();
        let representation_changed = previous != actual || requested != actual;
        self.effective_mode
            .store(cursor_capture_mode_to_u8(actual), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        let revision = if representation_changed {
            self.revision
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1)
        } else {
            self.revision()
        };
        if representation_changed {
            self.boundary.expect_transition(revision, actual);
        }
        (previous, revision)
    }

    /// 后端回落或 SCK 恢复即使目标枚举相同也必须递增 epoch，因为采集表示已经重新确认。
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn commit_forced_transition(
        &self,
        mode: CursorCaptureMode,
        effective_frame_seq: u64,
    ) -> u64 {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.effective_mode
            .store(cursor_capture_mode_to_u8(mode), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        let revision = self
            .revision
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        self.boundary.expect_transition(revision, mode);
        revision
    }

    /// 锁定最终编码投递临界区，并确认样本仍属于当前 epoch。
    /// 与模式提交共用同一把短锁，避免 macOS 异步回调在检查后、发送前被新迁移追平。
    pub(crate) fn lock_epoch(&self, cursor_capture_epoch: u64) -> Option<MutexGuard<'_, ()>> {
        let guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.revision() == cursor_capture_epoch {
            Some(guard)
        } else {
            None
        }
    }

    pub(crate) fn boundary(&self) -> &CursorBoundaryPublisher {
        &self.boundary
    }

    pub(crate) fn boundary_receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.boundary.receiver()
    }

    pub(crate) fn boundary_feed(&self) -> CursorBoundaryFeed {
        self.boundary.feed()
    }

    /// 在提交短锁内读取平台已应用的 `(revision, mode)`，避免快速反转读到撕裂状态。
    pub(crate) fn applied_state(&self) -> (u64, CursorCaptureMode) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        (self.revision(), self.mode())
    }

    /// 兼容旧宿主的预编码暂存序号；呈现迁移不得用它替代 `CursorCaptureBoundary`。
    pub(crate) fn effective_frame_seq(&self) -> u64 {
        self.effective_frame_seq.load(Ordering::Acquire)
    }
}

/// 在采集线程内应用模式；失败直接返回结构化错误，不污染其他命令的确认状态。
/// 返回 `(旧真实模式, 新真实模式, 新 epoch)`，调用方据此清缓存并等待新 epoch 真实帧。
pub(crate) fn apply_cursor_capture_mode(
    capturer: &mut dyn ScreenCapturer,
    tracker: &mut CursorStateTracker,
    mailbox: &CursorMailbox,
    control: &CursorModeControl,
    requested: CursorCaptureMode,
    effective_frame_seq: u64,
) -> Result<(CursorCaptureMode, CursorCaptureMode, u64), AppError> {
    let actual = capturer.set_cursor_capture_mode(requested)?;
    let (previous, revision) = control.commit_command(requested, actual, effective_frame_seq);
    if actual != previous || requested != actual {
        tracker.reset();
        mailbox.reset();
    }
    Ok((previous, actual, revision))
}

/// 邮箱内互斥保护的最新状态；位图只在尚未交付时附着到增量，避免位置更新重复传输像素。
#[derive(Debug, Default)]
struct CursorMailboxState {
    latest: Option<CursorObservation>,
    cached_shape: Option<(u64, Arc<CursorBitmap>)>,
    delivered_shape_id: Option<u64>,
    delivered_visibility: Option<bool>,
    pending_shape_change: bool,
    pending_visibility_change: bool,
    publish_seq: u64,
    delivered_seq: u64,
}

/// 跨采集线程与异步宿主泵共享的锁安全光标最新状态邮箱。
///
/// 位置更新只保留最新槽；形状和可见性分别保留脏标记，旧版有界通道即使满也不会影响此邮箱。
#[derive(Debug)]
pub struct CursorMailbox {
    state: Mutex<CursorMailboxState>,
    notify: Arc<Notify>,
}

impl Default for CursorMailbox {
    /// 创建带异步唤醒器的空邮箱。
    fn default() -> Self {
        Self::new()
    }
}

impl CursorMailbox {
    /// 创建空邮箱；`Notify` 使用单个许可保存唤醒，避免消费者尚未 await 时丢失通知。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CursorMailboxState::default()),
            notify: Arc::new(Notify::new()),
        }
    }

    /// 恢复互斥锁中毒状态，媒体热路径不因调用方 panic 而永久拒绝服务。
    fn lock_state(&self) -> MutexGuard<'_, CursorMailboxState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 发布最新观察并返回单调发布序号；形状与可见性脏标记在 `take_pending` 前持续保留。
    pub fn publish(&self, observation: CursorObservation) -> u64 {
        let seq = {
            let mut state = self.lock_state();
            state.publish_seq = state.publish_seq.saturating_add(1);
            let seq = state.publish_seq;
            let previous = state.latest.take();
            let previous_shape_id = previous.as_ref().map_or(0, |obs| obs.shape_id);
            let mut merged = observation;
            let has_explicit_shape = merged.shape.is_some();
            let has_shape_identity = has_explicit_shape || merged.shape_id != 0;

            if has_explicit_shape {
                let shape_id = merged.shape_id;
                if let Some(shape) = &merged.shape {
                    state.cached_shape = Some((shape_id, Arc::clone(shape)));
                }
            } else if merged.shape_id == 0 {
                // 旧 `CursorInfo` 的纯位置更新没有 shape_id，0 在此处仅表示“沿用当前身份”。
                merged.shape_id = previous_shape_id;
            }

            if has_shape_identity && state.delivered_shape_id != Some(merged.shape_id) {
                state.pending_shape_change = true;
            }
            if state.delivered_visibility != Some(merged.visible) {
                state.pending_visibility_change = true;
            }

            // 不在最新槽提前附着缓存位图；只有待交付形状或 handshake snapshot 才展开像素。
            if !has_explicit_shape {
                merged.shape = None;
            }
            state.latest = Some(merged);
            seq
        };
        self.notify.notify_one();
        seq
    }

    /// 将旧版 `CursorInfo` 归一化后发布，供三条宿主管线统一入口使用。
    pub fn publish_cursor_info(
        &self,
        info: CursorInfo,
        frame_width: u32,
        frame_height: u32,
        capture_mode: CursorCaptureMode,
    ) -> u64 {
        self.publish(cursor_observation_from_info(
            info,
            frame_width,
            frame_height,
            Some(capture_mode),
        ))
    }

    /// 取出并确认最新脏状态；未交付的最新形状会附带完整位图，位置帧则不重复附带已交付形状。
    pub fn take_pending(&self) -> Option<CursorObservation> {
        let mut state = self.lock_state();
        // 位图尚未就绪只影响形状附着，不得让同一 publish_seq 被重复消耗。
        if state.publish_seq <= state.delivered_seq {
            return None;
        }
        let mut observation = state.latest.clone()?;
        let shape_undelivered = state.delivered_shape_id != Some(observation.shape_id)
            && (observation.shape.is_some() || observation.shape_id != 0);
        if state.pending_shape_change || shape_undelivered {
            if observation.shape.is_none()
                && let Some((shape_id, shape)) = &state.cached_shape
                && *shape_id == observation.shape_id
            {
                observation.shape = Some(Arc::clone(shape));
            }
            if observation.shape.is_some() {
                // 没有位图时只交付身份变化，脏标记继续保留，避免把未交付形状误记为已确认。
                state.delivered_shape_id = Some(observation.shape_id);
                state.pending_shape_change = false;
            }
        } else {
            observation.shape = None;
        }
        state.delivered_visibility = Some(observation.visible);
        state.pending_visibility_change = false;
        state.delivered_seq = state.publish_seq;
        if let Some(latest) = &mut state.latest {
            latest.shape = None;
        }
        Some(observation)
    }

    /// 返回包含缓存位图的完整当前状态，供首次握手、重连或运行器替换使用，不改变确认游标。
    pub fn snapshot(&self) -> Option<CursorObservation> {
        let state = self.lock_state();
        let mut observation = state.latest.clone()?;
        if let Some((shape_id, shape)) = &state.cached_shape
            && *shape_id == observation.shape_id
        {
            observation.shape = Some(Arc::clone(shape));
        }
        Some(observation)
    }

    /// 清空旧显示器或旧后端状态；序号保持单调并推进一次，唤醒等待者重新建立快照。
    pub fn reset(&self) {
        {
            let mut state = self.lock_state();
            state.latest = None;
            state.cached_shape = None;
            state.delivered_shape_id = None;
            state.delivered_visibility = None;
            state.pending_shape_change = false;
            state.pending_visibility_change = false;
            state.publish_seq = state.publish_seq.saturating_add(1);
            state.delivered_seq = state.publish_seq;
        }
        self.notify.notify_one();
    }

    /// 返回最新发布序号，供异步消费者作为等待游标。
    pub fn publish_seq(&self) -> u64 {
        self.lock_state().publish_seq
    }

    /// 返回最近一次成功消耗的发布序号；未就绪位图不阻塞后续新发布。
    pub fn delivered_seq(&self) -> u64 {
        self.lock_state().delivered_seq
    }

    /// 兼容旧调用方的确认序号别名，语义与 `delivered_seq` 完全一致。
    pub fn acked_seq(&self) -> u64 {
        self.delivered_seq()
    }

    /// 查询是否存在尚未交付的形状变化。
    pub fn has_pending_shape_change(&self) -> bool {
        self.lock_state().pending_shape_change
    }

    /// 查询是否存在尚未交付的可见性变化。
    pub fn has_pending_visibility_change(&self) -> bool {
        self.lock_state().pending_visibility_change
    }

    /// 克隆异步唤醒器，供需要自定义 select 的宿主泵使用。
    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// 等待发布序号离开 `observed_seq`；每次唤醒后重新读锁内序号，合并唤醒不会造成状态丢失。
    pub async fn wait_for_update(&self, observed_seq: u64) {
        loop {
            let notified = self.notify.notified();
            if self.publish_seq() != observed_seq {
                return;
            }
            notified.await;
        }
    }
}

/// 将旧版像素坐标与可选形状转换为协议层归一化观察；空尺寸隐藏更新保留 shape_id 但不构造位图。
pub fn cursor_observation_from_info(
    info: CursorInfo,
    frame_width: u32,
    frame_height: u32,
    capture_mode: Option<CursorCaptureMode>,
) -> CursorObservation {
    let (shape_id, shape) = match info.shape_update {
        Some(update) if update.width > 0 && update.height > 0 => {
            let shape_id = update.shape_id;
            let shape = Arc::new(CursorBitmap {
                width: update.width,
                height: update.height,
                hotspot_x: update.hotspot_x,
                hotspot_y: update.hotspot_y,
                rgba_pixels: update.rgba_pixels,
            });
            (shape_id, Some(shape))
        }
        Some(update) => (update.shape_id, None),
        None => (0, None),
    };
    CursorObservation {
        x_norm: normalize_cursor_coord(info.x, frame_width),
        y_norm: normalize_cursor_coord(info.y, frame_height),
        visible: info.visible,
        shape_id,
        shape,
        capture_mode,
    }
}

/// 先写入无损最新状态邮箱、再尝试旧版有界通道，确保背压只影响兼容通道而不丢失形状或可见性脏标记。
pub(crate) fn dispatch_cursor_observation(
    mailbox: &CursorMailbox,
    tracker: &mut CursorStateTracker,
    legacy_tx: &Sender<CursorInfo>,
    info: CursorInfo,
    frame_width: u32,
    frame_height: u32,
    capture_mode: CursorCaptureMode,
) {
    mailbox.publish_cursor_info(info.clone(), frame_width, frame_height, capture_mode);
    if let Some(delta) = tracker.filter_delta(info) {
        let _ = legacy_tx.try_send(delta);
    }
}
