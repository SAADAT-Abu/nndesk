//! 宿主/查看方光标协调器：统一协商 epoch、帧门限、旧端降级与单光标渲染状态。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nndesk_domain::{
    CursorBackendCapabilities, CursorCaptureMode, CursorFallbackReason, CursorMode,
    CursorPresentation, CursorRenderDecision, HostCursorResolution, ViewerCursorDecisionInput,
    resolve_host_cursor_capture, resolve_viewer_cursor_decision,
};
use nndesk_protocol::{
    CursorBitmap, CursorPresentationUpdate, CursorShapeUpdate, CursorStateUpdate, CursorStreamScope,
};

use crate::ports::media::CursorObservation;

/// 已准备但尚未确认入队的光标更新；其中仅携带消息和提交回执，不修改协调器游标。
#[derive(Clone, Debug)]
pub struct PreparedCursorUpdate {
    modern: Option<CursorStateUpdate>,
    legacy: Option<CursorShapeUpdate>,
    epoch: u64,
    delivery_generation: u64,
    peer_supports_cursor_presentation: bool,
    next_sequence: Option<u64>,
    shape_id: u64,
    visible: bool,
    position: (u16, u16),
    observed_shape: Option<(u64, Arc<CursorBitmap>)>,
    receipt_id: u64,
}

impl PreparedCursorUpdate {
    /// 返回准备中的现代消息，供发布前检查而不推进发送状态。
    pub fn modern(&self) -> Option<&CursorStateUpdate> {
        self.modern.as_ref()
    }

    /// 返回准备中的旧版消息，供发布前检查而不推进发送状态。
    pub fn legacy(&self) -> Option<&CursorShapeUpdate> {
        self.legacy.as_ref()
    }

    /// 取出待入队消息；回执元数据保留，发送成功后仍须调用 `commit_state_update`。
    pub fn take_messages(&mut self) -> (Option<CursorStateUpdate>, Option<CursorShapeUpdate>) {
        (self.modern.take(), self.legacy.take())
    }
}

/// 单条宿主流的光标协商与发送去重状态。
#[derive(Debug)]
pub struct HostCursorCoordinator {
    stream: CursorStreamScope,
    epoch: u64,
    state_sequence: u64,
    delivery_generation: u64,
    requested_mode: CursorMode,
    backend_caps: CursorBackendCapabilities,
    privacy_active: bool,
    view_only: bool,
    peer_supports_cursor_presentation: bool,
    effective_capture_mode: CursorCaptureMode,
    effective_presentation: CursorPresentation,
    fallback_reason: Option<CursorFallbackReason>,
    last_sent_shape_id: Option<u64>,
    last_sent_visible: Option<bool>,
    last_sent_position: Option<(u16, u16)>,
    last_observed_shape: Option<(u64, Arc<CursorBitmap>)>,
    next_receipt_id: AtomicU64,
    latest_committed_receipt_id: u64,
}

impl Clone for HostCursorCoordinator {
    /// 克隆时复制协商与发送状态，但回执计数器独立，避免两个协调器互相消耗 ID。
    fn clone(&self) -> Self {
        Self {
            stream: self.stream.clone(),
            epoch: self.epoch,
            state_sequence: self.state_sequence,
            delivery_generation: self.delivery_generation,
            requested_mode: self.requested_mode,
            backend_caps: self.backend_caps,
            privacy_active: self.privacy_active,
            view_only: self.view_only,
            peer_supports_cursor_presentation: self.peer_supports_cursor_presentation,
            effective_capture_mode: self.effective_capture_mode,
            effective_presentation: self.effective_presentation,
            fallback_reason: self.fallback_reason,
            last_sent_shape_id: self.last_sent_shape_id,
            last_sent_visible: self.last_sent_visible,
            last_sent_position: self.last_sent_position,
            last_observed_shape: self.last_observed_shape.clone(),
            next_receipt_id: AtomicU64::new(self.next_receipt_id.load(Ordering::Relaxed)),
            latest_committed_receipt_id: self.latest_committed_receipt_id,
        }
    }
}

impl HostCursorCoordinator {
    /// 为一条媒体流创建协调器，初始呈现由后端能力纯函数推导。
    pub fn new(
        stream: CursorStreamScope,
        requested_mode: CursorMode,
        backend_caps: CursorBackendCapabilities,
        view_only: bool,
    ) -> Self {
        let initial = resolve_host_cursor_capture(requested_mode, view_only, backend_caps, false);
        Self {
            stream,
            epoch: 0,
            state_sequence: 0,
            delivery_generation: 0,
            requested_mode,
            backend_caps,
            privacy_active: false,
            view_only,
            peer_supports_cursor_presentation: false,
            effective_capture_mode: initial.capture_mode,
            effective_presentation: initial.presentation,
            fallback_reason: initial.fallback_reason,
            last_sent_shape_id: None,
            last_sent_visible: None,
            last_sent_position: None,
            last_observed_shape: None,
            next_receipt_id: AtomicU64::new(1),
            latest_committed_receipt_id: 0,
        }
    }

    /// 清空“已发送”标记而不回退序列号，能力或模式变化后首帧重新全量同步。
    fn reset_delivery_history(&mut self) {
        self.delivery_generation = self.delivery_generation.wrapping_add(1);
        self.last_sent_shape_id = None;
        self.last_sent_visible = None;
        self.last_sent_position = None;
    }

    /// 设置对端现代光标协议能力；切换能力时保留单调序列但强制下一帧快照。
    pub fn set_peer_supports_cursor_presentation(&mut self, supported: bool) {
        if self.peer_supports_cursor_presentation != supported {
            self.peer_supports_cursor_presentation = supported;
            self.reset_delivery_history();
        }
    }

    /// 热更新观看权限，并在下次提交前强制重新同步光标状态。
    pub fn set_view_only(&mut self, view_only: bool) {
        if self.view_only != view_only {
            self.view_only = view_only;
            self.reset_delivery_history();
        }
    }

    /// 按当前后端能力规划采集形态，不修改已提交状态。
    pub fn plan_capture_mode(
        &self,
        requested: CursorMode,
        privacy_active: bool,
    ) -> HostCursorResolution {
        resolve_host_cursor_capture(requested, self.view_only, self.backend_caps, privacy_active)
    }
}

/// 只保留实际采集形态对应的能力，确保提交结果描述真实后端而非计划后端。
fn capabilities_for_actual(mode: CursorCaptureMode) -> CursorBackendCapabilities {
    CursorBackendCapabilities {
        supports_embedded: mode == CursorCaptureMode::Embedded,
        supports_separate_shape: mode == CursorCaptureMode::Separate,
        supports_excluded: mode == CursorCaptureMode::Excluded,
    }
}

impl HostCursorCoordinator {
    /// 提交采集器真实形态并推进 epoch；仅现代对端返回呈现迁移消息。
    pub fn commit_capture_mode(
        &mut self,
        requested: CursorMode,
        actual_capture_mode: CursorCaptureMode,
        effective_from_frame_seq: u64,
        privacy_active: bool,
    ) -> Option<CursorPresentationUpdate> {
        let resolution = resolve_host_cursor_capture(
            requested,
            self.view_only,
            capabilities_for_actual(actual_capture_mode),
            privacy_active,
        );
        let transition_changed = self.requested_mode != requested
            || self.privacy_active != privacy_active
            || self.effective_capture_mode != actual_capture_mode
            || self.effective_presentation != resolution.presentation
            || self.fallback_reason != resolution.fallback_reason;
        if transition_changed {
            self.reset_delivery_history();
        }
        self.requested_mode = requested;
        self.privacy_active = privacy_active;
        self.effective_capture_mode = actual_capture_mode;
        self.effective_presentation = resolution.presentation;
        self.fallback_reason = resolution.fallback_reason;
        self.epoch = self.epoch.wrapping_add(1);

        self.peer_supports_cursor_presentation
            .then(|| CursorPresentationUpdate {
                stream: self.stream.clone(),
                epoch: self.epoch,
                requested_mode: requested,
                capture_mode: actual_capture_mode,
                effective_mode: resolution.presentation,
                effective_from_frame_seq,
                fallback_reason: resolution.fallback_reason,
            })
    }

    /// 将旧版可见性更新编码为空隐藏消息，或将缓存位图编码为完整形状。
    fn legacy_shape(
        shape_id: u64,
        visible: bool,
        shape: Option<&CursorBitmap>,
    ) -> Option<CursorShapeUpdate> {
        if !visible {
            return Some(CursorShapeUpdate {
                shape_id,
                visible: false,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba_pixels: Vec::new(),
            });
        }
        shape.map(|shape| CursorShapeUpdate {
            shape_id,
            visible: true,
            width: shape.width,
            height: shape.height,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
            rgba_pixels: shape.rgba_pixels.clone(),
        })
    }

    /// 非破坏性准备状态更新；只有 Separate 采集具备可发布的可靠光标元数据。
    ///
    /// 重复调用会得到相同 sequence，未确认入队时不会推进任何 `last_sent_*` 或状态序列。
    pub fn prepare_state_update(
        &self,
        obs: &CursorObservation,
        force_snapshot: bool,
    ) -> Option<PreparedCursorUpdate> {
        if self.effective_capture_mode != CursorCaptureMode::Separate {
            return None;
        }
        let position = (obs.x_norm, obs.y_norm);
        let position_changed = self.last_sent_position != Some(position);
        let visibility_changed = self.last_sent_visible != Some(obs.visible);
        let shape_id_changed = self.last_sent_shape_id != Some(obs.shape_id);
        let observed_shape = obs
            .shape
            .as_ref()
            .map(|shape| (obs.shape_id, Arc::clone(shape)));
        let receipt = |modern, legacy, next_sequence| PreparedCursorUpdate {
            modern,
            legacy,
            epoch: self.epoch,
            delivery_generation: self.delivery_generation,
            peer_supports_cursor_presentation: self.peer_supports_cursor_presentation,
            next_sequence,
            shape_id: obs.shape_id,
            visible: obs.visible,
            position,
            observed_shape: observed_shape.clone(),
            receipt_id: self.next_receipt_id.fetch_add(1, Ordering::Relaxed),
        };

        if self.peer_supports_cursor_presentation {
            if !force_snapshot && !position_changed && !visibility_changed && !shape_id_changed {
                return None;
            }
            let sequence = self.state_sequence.wrapping_add(1);
            return Some(receipt(
                Some(CursorStateUpdate {
                    stream: self.stream.clone(),
                    epoch: self.epoch,
                    sequence,
                    visible: obs.visible,
                    x_norm: obs.x_norm,
                    y_norm: obs.y_norm,
                    shape_id: obs.shape_id,
                    shape: obs.shape.as_ref().map(|shape| (**shape).clone()),
                }),
                None,
                Some(sequence),
            ));
        }

        let shape_changed = obs.shape.is_some() && shape_id_changed;
        if !force_snapshot && !shape_changed && !visibility_changed {
            return None;
        }
        let shape = match (&obs.shape, &self.last_observed_shape) {
            (Some(shape), _) => Some(shape.as_ref()),
            (None, Some((shape_id, shape))) if *shape_id == obs.shape_id => Some(shape.as_ref()),
            _ => None,
        };
        let legacy = Self::legacy_shape(obs.shape_id, obs.visible, shape)?;
        Some(receipt(None, Some(legacy), None))
    }

    /// 在出站入队成功后按回执 ID 单调提交；过期 epoch/能力/代次及乱序旧回执都会被拒绝。
    pub fn commit_state_update(&mut self, receipt: &PreparedCursorUpdate) -> bool {
        if receipt.epoch != self.epoch
            || receipt.delivery_generation != self.delivery_generation
            || receipt.peer_supports_cursor_presentation != self.peer_supports_cursor_presentation
        {
            return false;
        }
        match receipt.receipt_id.cmp(&self.latest_committed_receipt_id) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Greater => {}
        }
        self.latest_committed_receipt_id = receipt.receipt_id;
        if let Some(sequence) = receipt.next_sequence {
            self.state_sequence = sequence;
        }
        self.last_sent_shape_id = Some(receipt.shape_id);
        self.last_sent_visible = Some(receipt.visible);
        self.last_sent_position = Some(receipt.position);
        if let Some((shape_id, shape)) = &receipt.observed_shape {
            self.last_observed_shape = Some((*shape_id, Arc::clone(shape)));
        }
        true
    }

    /// 兼容旧调用方：立即执行“准备 + 提交”；新发布器应改为成功入队后再提交回执。
    pub fn build_state_update(
        &mut self,
        obs: &CursorObservation,
        force_snapshot: bool,
    ) -> (Option<CursorStateUpdate>, Option<CursorShapeUpdate>) {
        let Some(mut prepared) = self.prepare_state_update(obs, force_snapshot) else {
            return (None, None);
        };
        let messages = prepared.take_messages();
        self.commit_state_update(&prepared);
        messages
    }
}

/// 查看方本地窗口与原生隐藏能力上下文；远端状态由协调器按显示器填充。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ViewerDecisionContext {
    pub is_streaming: bool,
    pub window_active: bool,
    pub pointer_in_video: bool,
    pub pointer_over_local_ui: bool,
    pub view_only: bool,
    pub requested_mode: CursorMode,
    pub native_hide_supported: bool,
    pub native_hide_failed: bool,
    pub pointer_lock_active: bool,
}

/// 尚未到帧边界的未来 epoch 光标状态，序列号独立于当前 confirmed 状态。
#[derive(Clone, Debug)]
struct PendingEpochCursorState {
    sequence: u64,
    visible: bool,
    position_norm: (u16, u16),
    shape_id: u64,
}

/// 单个显示器或应用流的已确认呈现、confirmed 光标状态及有界未来状态缓存。
#[derive(Clone, Debug)]
struct ViewerDisplayState {
    scope: CursorStreamScope,
    binding_generation: u64,
    confirmed_epoch: u64,
    confirmed_presentation_epoch: Option<u64>,
    confirmed_capture_mode: CursorCaptureMode,
    confirmed_presentation: CursorPresentation,
    has_legacy_cursor_evidence: bool,
    fallback_reason: Option<CursorFallbackReason>,
    pending_transitions: VecDeque<CursorPresentationUpdate>,
    last_presented_frame_seq: Option<u64>,
    confirmed_state_epoch: Option<u64>,
    confirmed_state_seq: u64,
    confirmed_visible: Option<bool>,
    confirmed_position_norm: Option<(u16, u16)>,
    confirmed_shape_id: Option<u64>,
    pending_epoch_states: BTreeMap<u64, PendingEpochCursorState>,
    shape_cache: BTreeMap<u64, Arc<CursorBitmap>>,
}

/// 返回流Scope对应的查看方槽位与绑定代次；独立应用使用其唯一 `stream_slot`。
fn scope_identity(scope: &CursorStreamScope) -> (u16, u64) {
    match scope {
        CursorStreamScope::Display {
            display_id,
            binding_generation,
        } => (*display_id, *binding_generation),
        CursorStreamScope::AppWindow {
            stream_slot,
            generation,
            ..
        } => (*stream_slot, *generation),
    }
}

impl ViewerDisplayState {
    /// 创建空白流状态，任何旧 epoch、序列和形状都不得跨绑定继承。
    fn new(scope: CursorStreamScope) -> Self {
        let (_, binding_generation) = scope_identity(&scope);
        Self {
            scope,
            binding_generation,
            confirmed_epoch: 0,
            confirmed_presentation_epoch: None,
            confirmed_capture_mode: CursorCaptureMode::Excluded,
            confirmed_presentation: CursorPresentation::NativeLocal,
            has_legacy_cursor_evidence: false,
            fallback_reason: None,
            pending_transitions: VecDeque::new(),
            last_presented_frame_seq: None,
            confirmed_state_epoch: None,
            confirmed_state_seq: 0,
            confirmed_visible: None,
            confirmed_position_norm: None,
            confirmed_shape_id: None,
            pending_epoch_states: BTreeMap::new(),
            shape_cache: BTreeMap::new(),
        }
    }
}

impl ViewerDisplayState {
    /// 同代次能力刷新只作废旧 Ownership、形状与待提升证据，保留帧水位和旧 epoch 围栏。
    ///
    /// 保留 `confirmed_epoch` 可继续拒绝能力刷新前的迟到旧 epoch；保留帧水位则允许
    /// 已呈现帧之后到达的 presentation 在同一代次内立即提升，不会等待重复帧。
    fn invalidate_for_capability_refresh(&mut self) {
        self.confirmed_presentation_epoch = None;
        self.confirmed_capture_mode = CursorCaptureMode::Excluded;
        self.confirmed_presentation = CursorPresentation::NativeLocal;
        self.has_legacy_cursor_evidence = false;
        self.fallback_reason = None;
        self.pending_transitions.clear();
        self.confirmed_state_epoch = None;
        self.confirmed_state_seq = 0;
        self.confirmed_visible = None;
        self.confirmed_position_norm = None;
        self.confirmed_shape_id = None;
        self.pending_epoch_states.clear();
        self.shape_cache.clear();
    }
}

/// 查看方跨连接、跨显示器的光标状态协调器。
#[derive(Clone, Debug, Default)]
pub struct ViewerCursorCoordinator {
    connection_generation: u64,
    peer_supports_cursor_presentation: bool,
    legacy_backend_label: Option<String>,
    displays: BTreeMap<u16, ViewerDisplayState>,
}

/// 某次 presentation 真正提升为 confirmed 状态时返回的精确迁移，不等价于消息受理结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommittedCursorPresentation {
    pub display_id: u16,
    /// 与本次 promotion 原子绑定的连接代次和流绑定代次，供锁外回调拒绝迟到 reconcile。
    pub connection_generation: u64,
    pub stream_binding_generation: u64,
    pub epoch: u64,
    pub requested_mode: CursorMode,
    pub capture_mode: CursorCaptureMode,
    pub presentation: CursorPresentation,
}

/// 从同一份已确认显示状态原子读取的呈现身份，避免回调锁外混用旧缓存绑定代次。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfirmedCursorPresentationIdentity {
    pub connection_generation: u64,
    pub display_id: u16,
    pub stream_binding_generation: u64,
    pub epoch: u64,
}

/// 查看方形状缓存上限；超过时优先淘汰非当前形状，防止长期会话内存无界增长。
const MAX_CACHED_CURSOR_SHAPES: usize = 64;
/// 每个流保留的未来 epoch 数上限，避免异常对端强制无界缓存。
const MAX_PENDING_CURSOR_EPOCHS: usize = 16;

/// 将位图放入有界缓存，保护 confirmed 及各未来 epoch 最新形状，避免提升时缺纹理。
fn cache_shape(state: &mut ViewerDisplayState, shape_id: u64, shape: CursorBitmap) {
    if !state.shape_cache.contains_key(&shape_id)
        && state.shape_cache.len() >= MAX_CACHED_CURSOR_SHAPES
    {
        let evict = state
            .shape_cache
            .keys()
            .find(|&&candidate| {
                Some(candidate) != state.confirmed_shape_id
                    && !state
                        .pending_epoch_states
                        .values()
                        .any(|pending| pending.shape_id == candidate)
            })
            .copied();
        if let Some(evict) = evict {
            state.shape_cache.remove(&evict);
        }
    }
    state.shape_cache.insert(shape_id, Arc::new(shape));
}

/// 原子提交呈现及同 epoch 光标状态；没有对应未来状态时清空旧 epoch，绝不沿用到新画面。
fn commit_presentation(state: &mut ViewerDisplayState, update: &CursorPresentationUpdate) {
    let previous_epoch = state.confirmed_epoch;
    let new_epoch = update.epoch;
    state.confirmed_epoch = new_epoch;
    state.confirmed_presentation_epoch = Some(new_epoch);
    state.confirmed_capture_mode = update.capture_mode;
    state.confirmed_presentation = update.effective_mode;
    state.fallback_reason = update.fallback_reason;

    // 同 epoch 的重复呈现通知只更新呈现元数据，不能清掉已经确认的光标状态。
    if new_epoch == previous_epoch {
        state
            .pending_epoch_states
            .retain(|epoch, _| *epoch > new_epoch);
        return;
    }

    if let Some(pending) = state.pending_epoch_states.remove(&new_epoch) {
        state.confirmed_state_epoch = Some(new_epoch);
        state.confirmed_state_seq = pending.sequence;
        state.confirmed_visible = Some(pending.visible);
        state.confirmed_position_norm = Some(pending.position_norm);
        state.confirmed_shape_id = Some(pending.shape_id);
    } else {
        state.confirmed_state_epoch = None;
        state.confirmed_state_seq = 0;
        state.confirmed_visible = None;
        state.confirmed_position_norm = None;
        state.confirmed_shape_id = None;
    }
    state
        .pending_epoch_states
        .retain(|epoch, _| *epoch > new_epoch);
}

/// 合并调用方观察到的帧号与协调器内部水位，并把较新的 Some 值持久化到同一 display 锁内。
fn merge_presented_frame(state: &mut ViewerDisplayState, presented: Option<u64>) -> u64 {
    if let Some(sequence) = presented {
        state.last_presented_frame_seq = Some(
            state
                .last_presented_frame_seq
                .map_or(sequence, |current| current.max(sequence)),
        );
    }
    state.last_presented_frame_seq.unwrap_or(0)
}

/// 在当前权威帧水位下提交到期迁移中 epoch 最高者，并返回这次真实提交的精确内容。
fn promote_eligible_transitions(
    state: &mut ViewerDisplayState,
    presented_frame_seq: u64,
    connection_generation: u64,
) -> Option<CommittedCursorPresentation> {
    state
        .pending_transitions
        .retain(|pending| pending.epoch >= state.confirmed_epoch);
    let next = state
        .pending_transitions
        .iter()
        .filter(|pending| pending.effective_from_frame_seq <= presented_frame_seq)
        .max_by_key(|pending| pending.epoch)
        .cloned();
    let update = next?;
    let transition = CommittedCursorPresentation {
        display_id: scope_identity(&update.stream).0,
        connection_generation,
        stream_binding_generation: state.binding_generation,
        epoch: update.epoch,
        requested_mode: update.requested_mode,
        capture_mode: update.capture_mode,
        presentation: update.effective_mode,
    };
    let epoch = update.epoch;
    commit_presentation(state, &update);
    state
        .pending_transitions
        .retain(|pending| pending.epoch > epoch);
    Some(transition)
}

impl ViewerCursorCoordinator {
    /// 创建空查看方协调器，等价于 `Default`。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前连接代次，供调用方核对异步回调归属。
    pub fn connection_generation(&self) -> u64 {
        self.connection_generation
    }

    /// 重连时原子清空能力、后端标签、全部流状态、未来 epoch 与形状缓存，等待全新握手。
    pub fn reset_for_connection(&mut self, connection_generation: u64) {
        self.connection_generation = connection_generation;
        self.peer_supports_cursor_presentation = false;
        self.legacy_backend_label = None;
        self.displays.clear();
    }

    /// 同代次刷新能力时作废旧 Ownership/形状/pending 证据，但逐显示器保留已呈现帧水位。
    ///
    /// 只有 `reset_for_connection` 才清空整个 map；能力消息晚于首帧到达不得让到期迁移永久待提升。
    pub fn set_peer_capabilities(
        &mut self,
        supports_cursor_presentation: bool,
        backend_label: Option<&str>,
    ) {
        let label = backend_label.map(str::to_owned);
        if self.peer_supports_cursor_presentation != supports_cursor_presentation
            || self.legacy_backend_label != label
        {
            self.peer_supports_cursor_presentation = supports_cursor_presentation;
            self.legacy_backend_label = label;
            for state in self.displays.values_mut() {
                state.invalidate_for_capability_refresh();
            }
        }
    }

    /// 推断旧端采集形态，未知标签保守返回 `Excluded`。
    fn legacy_capture_mode(&self) -> CursorCaptureMode {
        self.legacy_backend_label
            .as_deref()
            .and_then(CursorBackendCapabilities::legacy_capture_mode_for_backend)
            .unwrap_or(CursorCaptureMode::Excluded)
    }

    /// 校验并准备流状态；低代次或相同代次的不同 Scope 一律拒绝。
    fn prepare_display(&mut self, scope: &CursorStreamScope) -> Option<&mut ViewerDisplayState> {
        let (display_id, generation) = scope_identity(scope);
        let replace = match self.displays.get(&display_id) {
            None => true,
            Some(state) if generation < state.binding_generation => return None,
            Some(state) if generation > state.binding_generation => true,
            Some(state) if &state.scope != scope => return None,
            Some(_) => false,
        };
        if replace {
            // 同连接内重绑不得丢失 UI 已呈现的帧水位；只有显式清理或重连才清零。
            let last_presented_frame_seq = self
                .displays
                .get(&display_id)
                .and_then(|state| state.last_presented_frame_seq);
            let mut new_state = ViewerDisplayState::new(scope.clone());
            new_state.last_presented_frame_seq = last_presented_frame_seq;
            self.displays.insert(display_id, new_state);
        }
        self.displays.get_mut(&display_id)
    }

    /// 受理 presentation，并仅在当前调用真实提交迁移时返回该迁移的精确内容。
    ///
    /// 返回 `(accepted, committed_transition)`；仅排队等待未来帧时为 `(true, None)`。
    /// 调用方传 `None` 时完全依赖协调器内帧水位，消除跨 mutex 的 presented-frame lost wakeup。
    pub fn on_presentation_changed_committed(
        &mut self,
        update: CursorPresentationUpdate,
        presented_frame_seq: Option<u64>,
    ) -> (bool, Option<CommittedCursorPresentation>) {
        let connection_generation = self.connection_generation;
        let Some(state) = self.prepare_display(&update.stream) else {
            return (false, None);
        };
        let effective_presented = merge_presented_frame(state, presented_frame_seq);
        if update.epoch < state.confirmed_epoch {
            return (false, None);
        }
        let epoch = update.epoch;
        state
            .pending_transitions
            .retain(|pending| pending.epoch != epoch);
        state.pending_transitions.push_back(update);
        let committed =
            promote_eligible_transitions(state, effective_presented, connection_generation);
        (true, committed)
    }

    /// 兼容旧调用方的受理结果包装；需要区分排队与提交的调用方应使用 `.._committed`。
    pub fn on_presentation_changed(
        &mut self,
        update: CursorPresentationUpdate,
        presented_frame_seq: Option<u64>,
    ) -> bool {
        self.on_presentation_changed_committed(update, presented_frame_seq)
            .0
    }

    /// 兼容旧调用方：显式帧号仍会与内部最大值合并后走同一条无竞态路径。
    pub fn on_presentation_update(
        &mut self,
        update: CursorPresentationUpdate,
        current_presented_frame_seq: u64,
    ) -> bool {
        self.on_presentation_changed(update, Some(current_presented_frame_seq))
    }

    /// 单调推进帧水位，仅在本次帧呈现真实提升了 pending migration 时返回精确迁移。
    pub fn on_frame_presented_committed(
        &mut self,
        display_id: u16,
        presented_frame_seq: u64,
    ) -> Option<CommittedCursorPresentation> {
        let connection_generation = self.connection_generation;
        let state = self.displays.entry(display_id).or_insert_with(|| {
            ViewerDisplayState::new(CursorStreamScope::Display {
                display_id,
                binding_generation: 0,
            })
        });
        let effective_presented = merge_presented_frame(state, Some(presented_frame_seq));
        promote_eligible_transitions(state, effective_presented, connection_generation)
    }

    /// 兼容旧调用方的布尔包装；帧号即使没有迁移可提升也会照常持久化。
    pub fn on_frame_presented(&mut self, display_id: u16, presented_frame_seq: u64) -> bool {
        self.on_frame_presented_committed(display_id, presented_frame_seq)
            .is_some()
    }

    /// 当前 epoch 直接更新 confirmed 状态；未来 epoch 只进入有界待提升表，绝不覆盖当前画面。
    pub fn on_cursor_state(&mut self, update: CursorStateUpdate) -> bool {
        if update.validate().is_err() {
            return false;
        }
        let Some(state) = self.prepare_display(&update.stream) else {
            return false;
        };
        if update.epoch < state.confirmed_epoch {
            return false;
        }

        if update.epoch == state.confirmed_epoch {
            if state.confirmed_state_epoch == Some(update.epoch)
                && update.sequence <= state.confirmed_state_seq
            {
                return false;
            }
            state.confirmed_state_epoch = Some(update.epoch);
            state.confirmed_state_seq = update.sequence;
            state.confirmed_visible = Some(update.visible);
            state.confirmed_position_norm = Some((update.x_norm, update.y_norm));
            state.confirmed_shape_id = Some(update.shape_id);
            if let Some(shape) = update.shape {
                cache_shape(state, update.shape_id, shape);
            }
            return true;
        }

        if let Some(pending) = state.pending_epoch_states.get(&update.epoch)
            && update.sequence <= pending.sequence
        {
            return false;
        }
        if !state.pending_epoch_states.contains_key(&update.epoch)
            && state.pending_epoch_states.len() >= MAX_PENDING_CURSOR_EPOCHS
        {
            // 保留最接近当前 epoch 的 16 个未来状态，拒绝更远的溢出 epoch。
            let Some((&farthest_epoch, _)) = state.pending_epoch_states.iter().next_back() else {
                return false;
            };
            if update.epoch > farthest_epoch {
                return false;
            }
            state.pending_epoch_states.remove(&farthest_epoch);
        }
        state.pending_epoch_states.insert(
            update.epoch,
            PendingEpochCursorState {
                sequence: update.sequence,
                visible: update.visible,
                position_norm: (update.x_norm, update.y_norm),
                shape_id: update.shape_id,
            },
        );
        if let Some(shape) = update.shape {
            cache_shape(state, update.shape_id, shape);
        }
        true
    }

    /// 处理旧端形状消息；现代协议已协商时拒绝混入，避免双 Ownership。
    pub fn on_legacy_cursor_shape(&mut self, display_id: u16, shape: CursorShapeUpdate) -> bool {
        if self.peer_supports_cursor_presentation || shape.validate().is_err() {
            return false;
        }
        let scope = CursorStreamScope::Display {
            display_id,
            binding_generation: 0,
        };
        let legacy_capture_mode = self.legacy_capture_mode();
        let Some(state) = self.prepare_display(&scope) else {
            return false;
        };
        state.has_legacy_cursor_evidence = true;
        state.confirmed_capture_mode = legacy_capture_mode;
        state.confirmed_presentation = match state.confirmed_capture_mode {
            CursorCaptureMode::Embedded => CursorPresentation::EmbeddedVideo,
            CursorCaptureMode::Separate => CursorPresentation::LocalOverlay,
            CursorCaptureMode::Excluded => CursorPresentation::NativeLocal,
        };
        let CursorShapeUpdate {
            shape_id,
            visible,
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba_pixels,
        } = shape;
        state.confirmed_state_epoch = Some(state.confirmed_epoch);
        state.confirmed_state_seq = 0;
        state.confirmed_visible = Some(visible);
        state.confirmed_position_norm = None;
        state.confirmed_shape_id = (width > 0 && height > 0).then_some(shape_id);
        state.pending_epoch_states.clear();
        if width > 0 && height > 0 {
            cache_shape(
                state,
                shape_id,
                CursorBitmap {
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba_pixels,
                },
            );
        } else {
            state.confirmed_shape_id = None;
            state.shape_cache.remove(&shape_id);
        }
        true
    }

    /// 移除指定显示器的全部迁移、位置、可见性与形状缓存。
    pub fn clear_display(&mut self, display_id: u16) {
        self.displays.remove(&display_id);
    }

    /// 返回已确认采集形态；尚无现代呈现提交或旧版证据时始终使用协商后的旧后端推断。
    pub fn effective_capture_mode(&self, display_id: u16) -> CursorCaptureMode {
        self.displays.get(&display_id).map_or_else(
            || self.legacy_capture_mode(),
            |state| {
                if state.confirmed_presentation_epoch.is_none() && !state.has_legacy_cursor_evidence
                {
                    self.legacy_capture_mode()
                } else {
                    state.confirmed_capture_mode
                }
            },
        )
    }

    /// 返回首个及后续现代 CursorPresentationUpdate 的实际提交 epoch，默认占位状态为 `None`。
    pub fn confirmed_presentation_epoch(&self, display_id: u16) -> Option<u64> {
        self.displays
            .get(&display_id)
            .and_then(|state| state.confirmed_presentation_epoch)
    }

    /// 同一锁内从单个 display state 原子读取已确认呈现身份；未确认或不存在时返回 `None`。
    ///
    /// 约束：调用方不得把 `confirmed_presentation_epoch()` 与独立缓存的绑定代次拼成下限，
    /// 因为新绑定提交早于协调器回调时会导致 epoch 与旧 binding_generation 错配。
    pub fn confirmed_presentation_identity(
        &self,
        display_id: u16,
    ) -> Option<ConfirmedCursorPresentationIdentity> {
        let state = self.displays.get(&display_id)?;
        let epoch = state.confirmed_presentation_epoch?;
        Some(ConfirmedCursorPresentationIdentity {
            connection_generation: self.connection_generation,
            display_id,
            stream_binding_generation: state.binding_generation,
            epoch,
        })
    }

    /// 返回已确认呈现方式，供 UI 展示真实降级状态。
    pub fn confirmed_presentation(&self, display_id: u16) -> CursorPresentation {
        self.displays
            .get(&display_id)
            .map_or(CursorPresentation::NativeLocal, |state| {
                state.confirmed_presentation
            })
    }

    /// 仅返回 confirmed epoch 的形状，未来或旧 epoch 状态不得提前渲染。
    pub fn current_shape(&self, display_id: u16) -> Option<Arc<CursorBitmap>> {
        self.displays.get(&display_id).and_then(|state| {
            if state.confirmed_state_epoch != Some(state.confirmed_epoch) {
                return None;
            }
            let shape_id = state.confirmed_shape_id?;
            state.shape_cache.get(&shape_id).cloned()
        })
    }

    /// 仅在 confirmed bitmap 真实存在时返回配对 shape_id，避免移动端缓存出现像素/ID错配。
    pub fn confirmed_shape_id(&self, display_id: u16) -> Option<u64> {
        self.displays.get(&display_id).and_then(|state| {
            if state.confirmed_state_epoch != Some(state.confirmed_epoch) {
                return None;
            }
            let shape_id = state.confirmed_shape_id?;
            state
                .shape_cache
                .contains_key(&shape_id)
                .then_some(shape_id)
        })
    }

    /// 返回 confirmed epoch 的远端可见性；未知或未确认时为 `None`。
    pub fn remote_visibility(&self, display_id: u16) -> Option<bool> {
        self.displays.get(&display_id).and_then(|state| {
            (state.confirmed_state_epoch == Some(state.confirmed_epoch))
                .then_some(state.confirmed_visible)
                .flatten()
        })
    }

    /// 返回 confirmed epoch 的远端归一化坐标。
    pub fn remote_position_norm(&self, display_id: u16) -> Option<(u16, u16)> {
        self.displays.get(&display_id).and_then(|state| {
            (state.confirmed_state_epoch == Some(state.confirmed_epoch))
                .then_some(state.confirmed_position_norm)
                .flatten()
        })
    }

    /// 返回当前呈现降级原因。
    pub fn fallback_reason(&self, display_id: u16) -> Option<CursorFallbackReason> {
        self.displays
            .get(&display_id)
            .and_then(|state| state.fallback_reason)
    }

    /// 合并本地上下文与 confirmed 远端状态；已确认 Hidden/RemoteOverlay 不被乐观 requested_mode 覆盖。
    pub fn decide(&self, display_id: u16, input: ViewerDecisionContext) -> CursorRenderDecision {
        let capture_mode = self.effective_capture_mode(display_id);
        let confirmed_presentation = self.confirmed_presentation(display_id);
        let remote_visible = self.remote_visibility(display_id);
        let remote_position = self.remote_position_norm(display_id);
        let has_active_shape = self.current_shape(display_id).is_some();
        let decision_input = ViewerCursorDecisionInput {
            is_streaming: input.is_streaming,
            window_active: input.window_active,
            pointer_in_video: input.pointer_in_video,
            pointer_over_local_ui: input.pointer_over_local_ui,
            view_only: input.view_only,
            requested_mode: input.requested_mode,
            effective_capture_mode: capture_mode,
            remote_cursor_visible: remote_visible,
            has_active_shape,
            remote_position_norm: remote_position,
            native_hide_supported: input.native_hide_supported,
            native_hide_failed: input.native_hide_failed,
            pointer_lock_active: input.pointer_lock_active,
        };
        let native = CursorRenderDecision {
            presentation: CursorPresentation::NativeLocal,
            hide_native: false,
            overlay: None,
        };
        let outside_full_control_canvas =
            !input.view_only && !input.pointer_in_video && !input.pointer_lock_active;
        if !input.is_streaming
            || !input.window_active
            || input.pointer_over_local_ui
            || outside_full_control_canvas
            || input.pointer_lock_active
            || (capture_mode == CursorCaptureMode::Separate && remote_visible == Some(false))
        {
            return resolve_viewer_cursor_decision(decision_input);
        }

        match confirmed_presentation {
            CursorPresentation::Hidden => {
                return CursorRenderDecision {
                    presentation: CursorPresentation::Hidden,
                    hide_native: if input.view_only {
                        false
                    } else {
                        input.native_hide_supported
                    },
                    overlay: None,
                };
            }
            CursorPresentation::RemoteOverlay if capture_mode == CursorCaptureMode::Separate => {
                // view-only 的观察叠加由领域层统一裁决，原生导航指针始终保留。
                if input.view_only {
                    return resolve_viewer_cursor_decision(decision_input);
                }
                if has_active_shape
                    && let Some((x_norm, y_norm)) = remote_position
                    && input.native_hide_supported
                    && !input.native_hide_failed
                {
                    return CursorRenderDecision {
                        presentation: CursorPresentation::RemoteOverlay,
                        hide_native: true,
                        overlay: Some(nndesk_domain::CursorOverlayPlacement::RemoteNormalized {
                            x_norm,
                            y_norm,
                        }),
                    };
                }
                return native;
            }
            _ => {}
        }
        resolve_viewer_cursor_decision(decision_input)
    }
}
