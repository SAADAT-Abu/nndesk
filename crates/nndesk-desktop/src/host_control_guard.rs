//! 单会话系统安全守卫（`HostPowerSessionGuard`）、流档位钳制与虚拟屏阻塞控制消息拦截（`host_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN,
    StreamNegotiation, SystemControlKind, clear_security_resource_ownership,
    ports::system::HostPowerControlPort, revoke_security_commands_for_owner,
    security_resource_has_owner, security_resource_owned_by,
    security_resource_recovery_pending_for_owner,
};
use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};
use tracing::warn;

use super::{ControlRxContext, enqueue_system_control_ack};
use crate::host_control_os::{
    spawn_attach_virtual_display_op, spawn_detach_virtual_display_op, spawn_restore_displays_op,
    spawn_virtual_display_op,
};

/// 断开会话时还原物理显示器分辨率/DPI 与系统音频/防窥保护的阻塞超时上限（3s，留足物理屏刚从超级屏点亮后切回原始分辨率与 DPI 的时间）。
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

/// 单会话系统安全与音频覆盖守卫：按原子脏标记追踪本会话实际改动过的状态，断开或退出时仅精准还原被本会话修改过的项目。
#[derive(Clone)]
pub struct HostPowerSessionGuard {
    power: Arc<dyn HostPowerControlPort>,
    viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    privacy_screen_active: Arc<AtomicBool>,
    host_muted_touched: Arc<AtomicBool>,
    host_audio_muted: Arc<AtomicBool>,
    restore_host_audio_on_disconnect: Arc<AtomicBool>,
    display_mode_modified: Arc<AtomicBool>,
    input_locked_active: Arc<AtomicBool>,
    viewport_fit_touched: Arc<AtomicBool>,
    input_lock_owner: String,
}

impl HostPowerSessionGuard {
    /// 绑定跨平台 `HostPowerControlPort` 创建空白守卫。
    pub fn new(power: Arc<dyn HostPowerControlPort>) -> Self {
        Self {
            power,
            viewport_fit: None,
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            host_audio_muted: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
            viewport_fit_touched: Arc::new(AtomicBool::new(false)),
            input_lock_owner: "host-desktop-session".to_owned(),
        }
    }

    /// 绑定会话唯一标识，使物理输入锁释放仅撤销本会话持有引用而非影响其它会话。
    pub fn with_input_lock_owner(mut self, owner: impl Into<String>) -> Self {
        self.input_lock_owner = owner.into();
        self
    }

    /// 绑定跨进程共享 `HostViewportFitController`，以支持闪断 120s 宽限期与系统服务平滑托管移交。
    pub fn with_viewport_fit(
        mut self,
        ctrl: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    ) -> Self {
        self.viewport_fit = ctrl;
        self
    }

    /// 标记即将自重启移交系统服务托管（账本置 `handoff_pending: true`，旧进程退出不强制还原窗口）。
    pub fn begin_service_handoff(&self) {
        if let Some(ref vf) = self.viewport_fit {
            let _ = vf.begin_service_handoff(nndesk_infrastructure::OwnerKind::HostService, None);
        }
    }

    /// 取消未实际执行的系统服务托管移交标记。
    pub fn cancel_service_handoff(&self) {
        if let Some(ref vf) = self.viewport_fit {
            let _ = vf.cancel_service_handoff();
        }
    }

    pub fn mark_input_locked(&self, locked: bool) {
        self.input_locked_active.store(locked, Ordering::SeqCst);
    }

    pub fn mark_privacy_screen(&self, active: bool) {
        self.privacy_screen_active.store(active, Ordering::SeqCst);
    }

    pub fn mark_host_muted(&self, touched: bool) {
        self.host_muted_touched.store(touched, Ordering::SeqCst);
    }

    /// 在适配器调用前登记恢复责任；部分写入或回滚失败也必须进入断连恢复/丢弃路径。
    pub fn run_host_mute_operation(&self, muted: bool) -> Result<(), AppError> {
        self.mark_host_muted(true);
        self.power.set_host_audio_muted(muted)
    }

    /// 记录被控端物理扬声器当前是否已由本会话静音，并同步置脏以便断开时按策略恢复。
    pub fn set_host_audio_muted_state(&self, muted: bool) {
        self.host_audio_muted.store(muted, Ordering::SeqCst);
        self.host_muted_touched.store(true, Ordering::SeqCst);
    }

    /// 查询当前会话是否正处于「被控静音」状态（用于开启语音对讲时给出清晰提醒）。
    pub fn is_host_audio_muted(&self) -> bool {
        self.host_audio_muted.load(Ordering::SeqCst)
    }

    pub fn set_restore_host_audio_on_disconnect(&self, restore: bool) {
        self.restore_host_audio_on_disconnect
            .store(restore, Ordering::SeqCst);
    }

    pub fn mark_display_mode_modified(&self, modified: bool) {
        self.display_mode_modified.store(modified, Ordering::SeqCst);
    }

    /// 标记本会话已通过移动端视口就地自适应修改过远端活动窗口几何或字号。
    pub fn mark_viewport_fit_touched(&self) {
        self.viewport_fit_touched.store(true, Ordering::SeqCst);
    }

    /// 清除本会话的视口自适应脏标记而不触发窗口还原（用于同对端重连顶替旧会话时把账本移交给新会话继承）。
    pub fn suppress_viewport_restore_for_reconnect(&self) {
        self.viewport_fit_touched.store(false, Ordering::SeqCst);
    }

    /// 立即恢复本会话期间修改过的物理显示器分辨率与系统 DPI 缩放。
    pub fn restore_display_settings_now(&self) -> Result<(), AppError> {
        let res = self.power.restore_display_settings();
        if res.is_ok() {
            self.display_mode_modified.store(false, Ordering::SeqCst);
        }
        res
    }

    /// 检查当前守卫是否存在需要执行 OS 清理的脏状态（含全局真实资源账本，不依赖局部布尔）。
    pub fn has_pending_restore(&self) -> bool {
        let owner = &self.input_lock_owner;
        let privacy_owned_by_self =
            security_resource_owned_by(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
        let privacy_owned_by_other =
            security_resource_has_owner(SECURITY_RESOURCE_PRIVACY_SCREEN) && !privacy_owned_by_self;
        let input_owned_by_self = security_resource_owned_by(owner, SECURITY_RESOURCE_INPUT_LOCK);
        let input_owned_by_other =
            security_resource_has_owner(SECURITY_RESOURCE_INPUT_LOCK) && !input_owned_by_self;
        let input_owner_work = self.power.input_lock_held_for_owner(owner)
            || self.power.input_lock_recovery_pending_for_owner(owner)
            || security_resource_recovery_pending_for_owner(owner, SECURITY_RESOURCE_INPUT_LOCK);
        (self.input_locked_active.load(Ordering::SeqCst)
            && (!input_owned_by_other || input_owner_work))
            || (self.privacy_screen_active.load(Ordering::SeqCst)
                && !privacy_owned_by_other
                && !security_resource_has_owner(SECURITY_RESOURCE_PRIVACY_SCREEN)
                || privacy_owned_by_self)
            || security_resource_recovery_pending_for_owner(owner, SECURITY_RESOURCE_PRIVACY_SCREEN)
            || (self.host_muted_touched.load(Ordering::SeqCst)
                && self.restore_host_audio_on_disconnect.load(Ordering::SeqCst))
            || self.display_mode_modified.load(Ordering::SeqCst)
            || self.viewport_fit_touched.load(Ordering::SeqCst)
            || input_owned_by_self
            || input_owner_work
    }

    /// 按断开语义恢复由本会话修改过的系统状态：
    /// - `active_client_exit == true`（主动挂断或宿主退出）：立即还原活动窗口视口账本；
    /// - `active_client_exit == false`（网络闪断）：交由 `HostViewportFitController` 启动 120s 宽限期防抖。
    pub fn restore_for_disconnect(&self, active_client_exit: bool) {
        // 断线恢复必须先撤销本会话 owner 下所有待决安全命令，阻止排队/迟到任务继续生效。
        let revoked = revoke_security_commands_for_owner(&self.input_lock_owner);
        if revoked > 0 {
            warn!(
                owner = %self.input_lock_owner,
                revoked,
                "Session disconnect revoked the pending privacy screen/physical input lock command tokens"
            );
        }
        let owner = &self.input_lock_owner;
        let input_owned_by_self = security_resource_owned_by(owner, SECURITY_RESOURCE_INPUT_LOCK);
        let input_owned_by_other =
            security_resource_has_owner(SECURITY_RESOURCE_INPUT_LOCK) && !input_owned_by_self;
        let still_owner_in_service = self.power.input_lock_held_for_owner(owner);
        let input_recovery_self =
            security_resource_recovery_pending_for_owner(owner, SECURITY_RESOURCE_INPUT_LOCK)
                || self.power.input_lock_recovery_pending_for_owner(owner);
        let unlock_needed =
            if input_owned_by_other && !still_owner_in_service && !input_recovery_self {
                self.input_locked_active.store(false, Ordering::SeqCst);
                false
            } else {
                self.input_locked_active.load(Ordering::SeqCst)
                    || input_owned_by_self
                    || input_recovery_self
                    || still_owner_in_service
            };
        if unlock_needed {
            let previous = self.input_locked_active.swap(false, Ordering::SeqCst);
            if let Err(err) = self
                .power
                .set_input_locked_for_owner(false, &self.input_lock_owner)
            {
                if previous
                    || security_resource_recovery_pending_for_owner(
                        owner,
                        SECURITY_RESOURCE_INPUT_LOCK,
                    )
                    || self.power.input_lock_recovery_pending_for_owner(owner)
                {
                    self.input_locked_active.store(true, Ordering::SeqCst);
                }
                warn!(
                    "Failed to release the physical input lock on session exit; keeping the retry marker: {err}"
                );
            } else if !self.power.input_lock_recovery_pending_for_owner(owner) {
                clear_security_resource_ownership(owner, SECURITY_RESOURCE_INPUT_LOCK);
            }
        }
        let privacy_owned_by_self =
            security_resource_owned_by(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
        let privacy_owned_by_other =
            security_resource_has_owner(SECURITY_RESOURCE_PRIVACY_SCREEN) && !privacy_owned_by_self;
        if privacy_owned_by_other {
            // 进程级隐私屏已被新会话接管：仅清理本会话陈旧标记/恢复责任，绝不发送 Off 覆盖新状态。
            self.privacy_screen_active.store(false, Ordering::SeqCst);
            clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
        }
        let restore_privacy = !privacy_owned_by_other
            && (self.privacy_screen_active.load(Ordering::SeqCst)
                || privacy_owned_by_self
                || security_resource_recovery_pending_for_owner(
                    owner,
                    SECURITY_RESOURCE_PRIVACY_SCREEN,
                ));
        if restore_privacy {
            match self.power.release_privacy_for_owner(owner) {
                Ok(()) => {
                    self.privacy_screen_active.store(false, Ordering::SeqCst);
                    clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
                }
                Err(err) => {
                    self.privacy_screen_active.store(true, Ordering::SeqCst);
                    warn!(
                        "Failed to restore privacy mode on session exit; keeping the retry marker: {err}"
                    );
                }
            }
        }
        // 先原子领取脏标记，避免并发清理重复恢复；失败时再放回，成功时不清除期间新产生的标记。
        let host_muted_touched = self.host_muted_touched.swap(false, Ordering::SeqCst);
        if self.restore_host_audio_on_disconnect.load(Ordering::SeqCst) {
            if host_muted_touched {
                match self.power.restore_host_audio_state() {
                    Ok(()) => {
                        // 若恢复期间又有新静音请求置脏，不得用旧恢复结果覆盖新状态。
                        if !self.host_muted_touched.load(Ordering::SeqCst) {
                            self.host_audio_muted.store(false, Ordering::SeqCst);
                        }
                    }
                    Err(err) => {
                        self.host_muted_touched.store(true, Ordering::SeqCst);
                        warn!(
                            "Failed to restore the host audio mute state on session exit; keeping the retry marker: {err}"
                        );
                    }
                }
            }
        } else if host_muted_touched {
            match self.power.discard_saved_audio_state() {
                Ok(()) => {
                    // 放弃基线不代表设备已取消静音，必须保留真实静音状态供 UI 与后续会话判断。
                }
                Err(err) => {
                    self.host_muted_touched.store(true, Ordering::SeqCst);
                    warn!(
                        "Failed to discard the host audio restore baseline on session exit; keeping the retry marker: {err}"
                    );
                }
            }
        }
        if self.display_mode_modified.swap(false, Ordering::SeqCst) {
            let _ = self.power.restore_display_settings();
        }
        if self.viewport_fit_touched.swap(false, Ordering::SeqCst) {
            if let Some(ref vf) = self.viewport_fit {
                let _ = vf.on_session_disconnected(active_client_exit, None);
            } else if active_client_exit {
                let _ = self.power.apply_mobile_viewport_fit(
                    nndesk_protocol::MobileViewportFitParams {
                        force_restore_all: true,
                        ..Default::default()
                    },
                );
            }
        }
    }

    /// 按原子脏标记幂等立即恢复由本会话修改过的全部系统状态。
    pub fn restore_safe_defaults(&self) {
        self.restore_for_disconnect(true);
    }
}

/// 在阻塞线程池中有界执行 `HostPowerSessionGuard::restore_for_disconnect`。
/// 不再因局部布尔 `has_pending_restore()==false` 提前返回，必须结合全局真实资源账本兜底恢复。
pub(crate) async fn restore_power_guard_bounded(
    guard: HostPowerSessionGuard,
    active_client_exit: bool,
) {
    let task =
        tokio::task::spawn_blocking(move || guard.restore_for_disconnect(active_client_exit));
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!("The task restoring system security controls on session exit failed: {err}")
        }
        Err(_) => warn!("Restoring system security controls on session exit timed out (3s)"),
    }
}

/// 根据原始请求档位与双方能力求交后的 `StreamNegotiation` 生成钳制后的有效 `StreamProfile`。
pub(crate) fn build_clamped_stream_profile(
    requested: &StreamProfile,
    clamped: &StreamNegotiation,
) -> StreamProfile {
    let mut effective = requested.clone();
    effective.preferred_codec = clamped.selected_codec;
    effective.chroma = clamped.chroma;
    effective.color_depth = clamped.color_depth;
    effective.target_fps = clamped.target_fps.clamp(1, 240);
    effective.audio_enabled = clamped.audio_enabled;
    let init_kbps = clamped.initial_bitrate_kbps.max(256);
    effective.min_bitrate_kbps = requested.min_bitrate_kbps.min(init_kbps).max(256);
    effective.max_bitrate_kbps = requested
        .max_bitrate_kbps
        .max(init_kbps)
        .max(effective.min_bitrate_kbps);
    effective
}

/// 当用户显式关闭“使用硬件编解码”（`prefer_hw == false`）时，将流协商结果强制钳制至软件编解码器支持的 `H.264 + YUV420 + 8-bit`，并记录清晰中文原因。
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

/// 拦截会触发底层虚拟屏驱动阻塞调用的消息，直接下沉至独立后台任务以保证 Plane 0 零阻塞。
pub(super) fn try_intercept_blocking_display_msg(
    ctx: &Arc<ControlRxContext>,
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
                    &ctx.peer_ctrl,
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
                    &ctx.peer_ctrl,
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
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::VirtualDisplay,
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
                    &ctx.peer_ctrl,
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
