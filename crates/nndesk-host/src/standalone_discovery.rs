//! 目录路径授权、进程树绑定和跨发现器的会话编号映射。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::system::stable_app_id;
use nndesk_infrastructure::platform::win_apps::{
    lnk::read_lnk_target_path,
    running::{collect_windows_running_snapshot, normalize_win_path},
};
use std::path::Path;

#[cfg(test)]
#[path = "../tests/suites/standalone_discovery.rs"]
mod tests;

/// 只沿归属边向下扩展已授权根节点，避免重连时包含祖先或同级窗口。
fn selected_descendants(roots: &HashSet<u64>, edges: &[(u64, Option<u64>)]) -> HashSet<u64> {
    let mut selected = roots.clone();
    loop {
        let before = selected.len();
        for (id, parent) in edges {
            if parent.is_some_and(|parent| selected.contains(&parent)) {
                selected.insert(*id);
            }
        }
        if selected.len() == before {
            return selected;
        }
    }
}

#[derive(Default)]
pub(super) struct Discovery {
    pub apps: BTreeMap<String, String>,
    roots: BTreeMap<(String, u32), Root>,
    next: u64,
    pub windows: BTreeMap<u64, (Window, Arc<dyn WindowDiscoveryPort>)>,
    pub selected: HashSet<u64>,
    selected_roots: HashSet<u64>,
    selected_tree: HashSet<u64>,
}

#[derive(Default)]
struct Root {
    adapter: Arc<WinWindowDiscoveryAdapter>,
    ids: BTreeMap<u64, u64>,
    attached: bool,
}

impl Discovery {
    /// 只匹配目录解析出的完整镜像路径，禁止标题、文件名或任意线缆 PID 匹配。
    pub fn scan(&mut self) {
        if self.apps.is_empty() {
            return;
        }
        let snapshot = collect_windows_running_snapshot();
        let images: BTreeMap<_, _> = snapshot
            .processes
            .iter()
            .map(|process| (process.pid, normalize_win_path(&process.image_path)))
            .collect();
        for (app, path) in &self.apps {
            for (&pid, image) in &images {
                if image == path {
                    self.roots.entry((app.clone(), pid)).or_default();
                }
            }
        }
        let mut next = BTreeMap::new();
        let mut seen = HashSet::new();
        self.roots.retain(|(app, pid), root| {
            let windows = match root.adapter.enumerate(app, *pid) {
                Ok(windows) => windows,
                Err(nndesk_application::WindowCaptureError::InvalidTarget) => return false,
                Err(error) => {
                    tracing::warn!(%error,"应用窗口发现失败");
                    return true;
                }
            };
            let app_windows: HashSet<_> = windows
                .iter()
                .filter(|window| {
                    window.token.pid == *pid || images.get(&window.token.pid) == self.apps.get(app)
                })
                .map(|window| window.window_id)
                .collect();
            let mut live = Vec::new();
            for window in windows {
                if !app_windows.contains(&window.window_id)
                    && !(window.kind == Kind::ModalDialog
                        && window
                            .parent_window_id
                            .is_some_and(|owner| app_windows.contains(&owner)))
                {
                    continue;
                }
                if !root.adapter.validate(&window.token) || !seen.insert(window.token.clone()) {
                    continue;
                }
                root.ids.entry(window.window_id).or_insert_with(|| {
                    self.next += 1;
                    self.next
                });
                live.push(window);
            }
            if !live.iter().any(|window| window.kind == Kind::Main)
                && let Some(main) = live
                    .iter_mut()
                    .find(|window| window.kind == Kind::Secondary && window.token.pid == *pid)
            {
                main.kind = Kind::Main;
            }
            let mut ids = HashSet::new();
            for mut window in live {
                ids.insert(window.window_id);
                window.window_id = root.ids[&window.window_id];
                window.parent_window_id = window
                    .parent_window_id
                    .and_then(|parent| root.ids.get(&parent).copied());
                if root.attached {
                    self.selected.insert(window.window_id);
                }
                let adapter: Arc<dyn WindowDiscoveryPort> = root.adapter.clone();
                next.insert(window.window_id, (window, adapter));
            }
            root.ids.retain(|local, _| ids.contains(local));
            true
        });
        for id in self.selected_tree.drain() {
            if !self
                .roots
                .values()
                .any(|root| root.attached && root.ids.values().any(|value| *value == id))
            {
                self.selected.remove(&id);
            }
        }
        self.selected.retain(|id| next.contains_key(id));
        self.selected_roots.retain(|id| next.contains_key(id));
        let edges = next
            .iter()
            .map(|(id, (window, _))| (*id, window.parent_window_id))
            .collect::<Vec<_>>();
        self.selected_tree = selected_descendants(&self.selected_roots, &edges);
        self.selected.extend(self.selected_tree.iter().copied());
        self.windows = next;
    }

    /// 多实例选择只授予选中进程树，其他候选不进入视频目录。
    pub fn attach(&mut self, id: u64) {
        for root in self.roots.values_mut() {
            if root.ids.values().any(|candidate| *candidate == id) {
                root.attached = true;
                self.selected.extend(root.ids.values().copied());
            }
        }
    }

    /// 重连只恢复用户确认的窗口及后代，避免重新暴露已关闭的祖先窗口。
    pub fn attach_window_tree(&mut self, id: u64) {
        if self.windows.contains_key(&id) {
            self.selected_roots.insert(id);
            self.selected.insert(id);
        }
    }

    /// 运行态目录为提示；必须有精确路径匹配的实例才允许绑定。
    pub fn running(&self, app: &str) -> bool {
        self.roots.keys().any(|(name, _)| name == app)
    }

    /// 模态框和弹出层只能通过发现器的归属关系进入点击白名单。
    pub fn input(&self, id: u64, cancel: &CancellationToken) -> Option<InputTarget> {
        let revoke = cancel.clone();
        let (window, discovery) = self.windows.get(&id)?;
        let owned = self
            .windows
            .values()
            .filter(|(child, _)| {
                child.parent_window_id == Some(id)
                    && (child.kind == Kind::ModalDialog
                        || (child.kind == Kind::TransientPopup
                            && child.token.pid == window.token.pid))
            })
            .map(|(child, _)| child.token.clone())
            .collect();
        Some(InputTarget {
            window: window.clone(),
            discovery: discovery.clone(),
            owned,
            desktop: Arc::new(move || {
                if revoke.is_cancelled() {
                    Err(Pause::FocusLost)
                } else {
                    desktop()
                }
            }),
        })
    }
}

/// 目录项与稳定标识必须同时一致，启动时仅使用宿主返回的路径和名称。
pub(super) fn resolve(
    app: &str,
    path: &str,
    system: &dyn HostPowerControlPort,
) -> Option<(String, String, String, bool)> {
    if stable_app_id(path) != app {
        return None;
    }
    let entry = system
        .list_apps_catalog_v2()
        .map_err(|error| tracing::warn!(%error,"应用目录不可用"))
        .ok()?
        .into_iter()
        .find(|entry| stable_app_id(&entry.executable_path) == app)?;
    let path = entry.executable_path;
    let image = read_lnk_target_path(Path::new(&path)).unwrap_or_else(|| path.clone());
    let image = normalize_win_path(&image);
    if !image.ends_with(".exe") || !Path::new(&image).is_absolute() {
        return None;
    }
    Some((entry.name, path, image, entry.is_running))
}
