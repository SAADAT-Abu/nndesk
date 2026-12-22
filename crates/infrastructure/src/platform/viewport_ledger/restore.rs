//! 单窗口还原：反向注入字号步数、漂移判定让权、恢复原矩形与最大化/最小化态。
//!
//! @author kongweiguang

use super::{
    backend::WindowFitBackend,
    model::{PlacedWindowRecord, exceeds_drift},
};

/// 单个窗口的还原结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// 已按原矩形/原最大化态还原。
    Restored,
    /// 用户手动改过窗口（或已被最大化），几何保持不动，仅撤销了注入的字号。
    SkippedUserOverridden,
    /// 窗口已关闭或句柄已被其他进程复用，无需还原。
    WindowGone,
    /// 后端操作失败，记录保留以便稍后重试。
    Failed(String),
}

impl RestoreOutcome {
    /// 该结论是否意味着记录可以从账本移除。
    pub fn is_settled(&self) -> bool {
        !matches!(self, Self::Failed(_))
    }
}

/// 还原单个窗口，不修改账本集合，只更新传入记录的字号步数。
///
/// 设计取舍：
/// - 先撤销字号再判定漂移，因为字号变化不影响窗口外框，且撤销后用户看到的是原字号；
/// - 撤销成功后立即把 `applied_zoom_steps` 清零，失败重试时不会重复反向注入；
/// - 实时已最大化视为用户接管（还原为参考实现的「漂移」语义），避免把用户刚最大化的窗口缩回去；
/// - 句柄的 `pid` 与记录不一致说明句柄被复用，直接视为窗口已消失，杜绝误移他人窗口。
pub(super) fn restore_record(
    backend: &dyn WindowFitBackend,
    record: &mut PlacedWindowRecord,
    drift_threshold: i32,
) -> RestoreOutcome {
    #[cfg(windows)]
    if let Some((created, class)) = &record.app_identity {
        let snapshot = crate::platform::query_host_session_snapshot();
        if snapshot.session_locked
            || snapshot.desktop != crate::platform::DesktopKind::InteractiveDefault
        {
            return RestoreOutcome::Failed(
                "The interactive desktop is temporarily unavailable".to_owned(),
            );
        }
        use nndesk_application::{NativeWindowHandle, WindowDiscoveryPort, WindowInstanceToken};
        let discovery = crate::platform::win_window_discovery::WinWindowDiscoveryAdapter::default();
        if !discovery.validate(&WindowInstanceToken {
            handle: NativeWindowHandle(record.window_id),
            pid: record.pid,
            process_create_time_100ns: *created,
            class_name: class.clone(),
        }) {
            return RestoreOutcome::WindowGone;
        }
    }
    let state = match backend.window_state(record.window_id) {
        Ok(Some(state)) if record.pid == 0 || state.pid == record.pid => state,
        Ok(_) => return RestoreOutcome::WindowGone,
        Err(error) => return RestoreOutcome::Failed(error.to_string()),
    };

    if record.applied_zoom_steps != 0 {
        if let Err(error) = backend.send_zoom_steps(record.window_id, -record.applied_zoom_steps) {
            return RestoreOutcome::Failed(error.to_string());
        }
        record.applied_zoom_steps = 0;
    }

    let overridden = record.user_overridden
        || (!state.minimized
            && (state.maximized || exceeds_drift(record, state.rect, drift_threshold)));
    if overridden {
        return RestoreOutcome::SkippedUserOverridden;
    }

    match restore_geometry(backend, record, state.minimized || state.maximized) {
        Ok(()) => RestoreOutcome::Restored,
        Err(error) => RestoreOutcome::Failed(error),
    }
}

/// 尊重原始小窗尺寸，仅防止无效账本向系统提交非正宽高。
fn restore_geometry(
    backend: &dyn WindowFitBackend,
    record: &PlacedWindowRecord,
    needs_normalize: bool,
) -> Result<(), String> {
    let stringify = |error: crate::error::InfraError| error.to_string();
    if needs_normalize {
        backend
            .restore_normal(record.window_id)
            .map_err(stringify)?;
    }
    if record.has_placed_geometry {
        let mut rect = record.original_rect;
        rect.width = rect.width.max(1);
        rect.height = rect.height.max(1);
        backend
            .set_rect(record.window_id, rect)
            .map_err(stringify)?;
    }
    if record.was_maximized {
        backend.set_maximized(record.window_id).map_err(stringify)?;
    } else if record.was_minimized {
        backend.set_minimized(record.window_id).map_err(stringify)?;
    }
    Ok(())
}
