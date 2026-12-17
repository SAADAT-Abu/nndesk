//! 独立应用观看端纯状态归约：软暂停保活、硬屏障拆流、代次与焦点归并。
//!
//! 设计原因：将跨消息的状态判据与副作用分离，确保协议排序边界可被独立测试且不依赖
//! 网络、解码器或 GPUI 事件循环。@author kongweiguang

use nndesk_domain::SessionId;
use nndesk_protocol::{AppWindowPauseReason as Pause, RemoteAppWindowDescriptor};
use nndesk_ui::{
    AppWindowControlState as Control, AppWindowInputBlock as Block,
    StandaloneAppWindowSnapshot as Snapshot, StandaloneAppWindowStatus as Status,
};

/// 本地等待宿主激活确认的最长时间，超时后回退到可恢复软阻塞而不永久卡在激活态。
pub(crate) const ACTIVATION_FALLBACK_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(800);

/// 每次连接只保留一个待确认激活目标，新目标显式覆盖旧目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingActivation {
    pub shell: SessionId,
    pub window_id: u64,
    pub generation: u64,
    pub deadline: std::time::Instant,
}

/// 软暂停只撤销输入资格，不解除视频绑定或销毁解码资源。
pub(crate) const fn is_soft_pause(reason: Pause) -> bool {
    matches!(reason, Pause::Occluded | Pause::FocusLost)
}

/// 线缆暂停原因到 UI 显示原因的逐项映射，保持语义完整不误报安全桌面。
pub(crate) const fn ui_pause_reason(reason: Pause) -> nndesk_ui::AppWindowPauseReason {
    match reason {
        Pause::Minimized => nndesk_ui::AppWindowPauseReason::Minimized,
        Pause::Occluded => nndesk_ui::AppWindowPauseReason::Occluded,
        Pause::FocusLost => nndesk_ui::AppWindowPauseReason::FocusLost,
        Pause::UacOrSecureDesktop => nndesk_ui::AppWindowPauseReason::UacOrSecureDesktop,
        Pause::Locked => nndesk_ui::AppWindowPauseReason::Locked,
        Pause::BudgetSuspended => nndesk_ui::AppWindowPauseReason::BudgetSuspended,
        Pause::CaptureError => nndesk_ui::AppWindowPauseReason::CaptureError,
    }
}

/// 软暂停的有线原因映射到独立输入阻塞类别；重复激活仍遮挡时升级为持久遮挡提示。
pub(crate) const fn soft_block(reason: Pause, activation_failed: bool) -> Block {
    match reason {
        Pause::Occluded if activation_failed => Block::ObstructionPersistent,
        Pause::Occluded => Block::Occluded,
        _ => Block::FocusLost,
    }
}

/// 软暂停落入快照时保持 Streaming 与绑定不动；仅更新控制状态。
pub(crate) fn apply_soft_pause(
    snapshot: &mut Snapshot,
    generation: u64,
    reason: Pause,
    activation_failed: bool,
) -> bool {
    if snapshot.generation != generation || !is_soft_pause(reason) {
        return false;
    }
    snapshot.control_state = Control::Blocked(soft_block(reason, activation_failed));
    true
}

/// 将目录快照中的远端焦点归并进控制状态：
/// - 已授权焦点会清理激活/软阻塞态；
/// - 未聚焦时保留已有软阻塞，避免标题或遥测更新误清遮挡提示；
/// - 激活进行中不被同窗未聚焦目录刷新重置。
pub(crate) fn reconcile_catalog_control(
    snapshot: &mut Snapshot,
    item: &RemoteAppWindowDescriptor,
    generation_matches: bool,
    activation_pending: bool,
) {
    if !generation_matches {
        return;
    }
    if item.focused {
        snapshot.control_state = Control::Ready;
        return;
    }
    match snapshot.control_state {
        Control::Blocked(_) => {}
        Control::Activating if activation_pending => {}
        _ => snapshot.control_state = Control::Background,
    }
}

/// 只有代次不倒退的目录项才允许覆盖当前快照控制态。
pub(crate) const fn generation_not_older(current: u64, incoming: u64) -> bool {
    incoming >= current
}

/// 硬暂停后的 PausedBlocked 目录必须保留具体安全原因，不能被通用捕获错误覆盖。
pub(crate) fn hard_pause_reason(
    remembered: Option<(u64, Pause)>,
    generation: u64,
) -> nndesk_ui::AppWindowPauseReason {
    match remembered {
        Some((remembered_generation, reason)) if remembered_generation == generation => {
            ui_pause_reason(reason)
        }
        _ => nndesk_ui::AppWindowPauseReason::CaptureError,
    }
}

/// 观看端发送输入前的最终资格：软暂停/硬暂停期间丢弃排队事件，但清理释放始终放行。
pub(crate) fn input_allowed(snapshot: &Snapshot, slot_present: bool, release_all: bool) -> bool {
    release_all
        || (snapshot.status == Status::Streaming
            && slot_present
            && snapshot.control_state == Control::Ready)
}

/// 只有当前仍在流式且处于激活态的快照才应回退为软失焦阻塞。
pub(crate) fn expire_activation_control(snapshot: &mut Snapshot, generation: u64) -> bool {
    if snapshot.generation == generation && snapshot.control_state == Control::Activating {
        snapshot.control_state = Control::Blocked(Block::FocusLost);
        return true;
    }
    false
}
