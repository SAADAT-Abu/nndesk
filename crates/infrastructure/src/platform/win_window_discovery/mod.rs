//! 每个应用分享会话独占一个发现器，采集线程只读已校准的弹窗归属。
//! @author kongweiguang

pub mod classify;
#[cfg(windows)]
mod enumerate;
#[cfg(windows)]
mod events;

use nndesk_application::{
    DiscoveredWindow, WindowCaptureError as Error, WindowDiscoveryPort, WindowInstanceToken,
    WindowLifecycleSubscription,
};

#[derive(Default)]
pub struct WinWindowDiscoveryAdapter {
    #[cfg(windows)]
    state: std::sync::Mutex<Snapshot>,
}

#[cfg(windows)]
#[derive(Default)]
struct Snapshot {
    root: Option<(String, u32, u64, String)>,
    index: classify::WindowIndex,
    windows: Vec<DiscoveredWindow>,
}

#[cfg(windows)]
impl WindowDiscoveryPort for WinWindowDiscoveryAdapter {
    /// 发现与编号串行提交，避免迟到的旧快照覆盖最新的父子关系。
    fn enumerate(&self, app_id: &str, root_pid: u32) -> Result<Vec<DiscoveredWindow>, Error> {
        if root_pid == 0 || app_id.is_empty() {
            return Err(Error::InvalidTarget);
        }
        let mut state = self.state.lock().map_err(platform_error)?;
        let Some((created, image)) = enumerate::process_identity(root_pid) else {
            state.windows.clear();
            return Err(Error::InvalidTarget);
        };
        let root = (app_id.to_owned(), root_pid, created, image);
        if state.root.as_ref().is_some_and(|bound| *bound != root) {
            state.windows.clear();
            return Err(Error::InvalidTarget);
        }
        let mut candidates = enumerate::scan(app_id, root_pid)?;
        candidates.retain(|(window, _)| window.token.process_create_time_100ns >= created);
        state.root = Some(root);
        state.windows = state.index.reconcile(candidates, root_pid);
        Ok(state.windows.clone())
    }

    /// 重新读取包括 UWP 子进程在内的实际身份，不能验证时拒绝使用。
    fn validate(&self, token: &WindowInstanceToken) -> bool {
        enumerate::identity(token.handle).is_some_and(|live| token.matches(&live))
    }

    /// 恢复判定使用实时 `IsIconic`，不复用可能已经反转的发现快照。
    fn is_minimized(&self, token: &WindowInstanceToken) -> Option<bool> {
        enumerate::is_minimized(token.handle).filter(|_| self.validate(token))
    }

    /// 输入授权必须实时重新验证强归属，不能只信任发现时的 owned 集合。
    fn validate_owned(&self, parent: &WindowInstanceToken, child: &WindowInstanceToken) -> bool {
        enumerate::validate_owned(parent, child)
    }

    /// 订阅方每次收到变更后刷新快照，避免每帧都遍历全系统进程。
    fn owned_popups(&self, parent: &WindowInstanceToken) -> Result<Vec<DiscoveredWindow>, Error> {
        let state = self.state.lock().map_err(platform_error)?;
        let Some(target) = state
            .windows
            .iter()
            .find(|window| parent.matches(&window.token))
        else {
            return Ok(Vec::new());
        };
        Ok(state
            .windows
            .iter()
            .filter(|window| {
                matches!(
                    window.kind,
                    nndesk_application::DiscoveredWindowKind::TransientPopup
                        | nndesk_application::DiscoveredWindowKind::WeaklyAssociatedOverlay
                ) && window.parent_window_id == Some(target.window_id)
                    && window.app_id == target.app_id
                    && window.token.pid == parent.pid
                    && !window.minimized
            })
            .cloned()
            .collect())
    }

    /// 每次订阅独占消息队列，关闭一个会话不会误停其他会话。
    fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, Error> {
        events::subscribe()
    }
}

#[cfg(windows)]
/// 保留系统诊断，不将平台错误误报为空窗口列表。
fn platform_error(error: impl std::fmt::Display) -> Error {
    Error::Platform(error.to_string())
}

#[cfg(not(windows))]
impl WindowDiscoveryPort for WinWindowDiscoveryAdapter {
    /// 非 Windows 平台没有可授权的原生实例。
    fn enumerate(&self, _: &str, _: u32) -> Result<Vec<DiscoveredWindow>, Error> {
        Err(Error::Unsupported)
    }
    /// 不支持的平台一律拒绝句柄。
    fn validate(&self, _: &WindowInstanceToken) -> bool {
        false
    }
    /// 禁止借其他平台桌面模拟弹窗。
    fn owned_popups(&self, _: &WindowInstanceToken) -> Result<Vec<DiscoveredWindow>, Error> {
        Err(Error::Unsupported)
    }
    /// 不创建不会产生事件的后台线程。
    fn subscribe(&self) -> Result<Box<dyn WindowLifecycleSubscription>, Error> {
        Err(Error::Unsupported)
    }
}
