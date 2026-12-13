//! 目录路径授权、进程树绑定和跨发现器的会话编号映射。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::system::stable_app_id;
use nndesk_infrastructure::platform::win_apps::{
    running::{collect_windows_running_snapshot, normalize_win_path},
    standalone_target_path,
};

const NOTEPAD_PACKAGE: &str = "Microsoft.WindowsNotepad_8wekyb3d8bbwe";

/// 仅系统目录入口可使用包身份特例，快捷方式不能继承该授权。
fn is_system_notepad_entry(app: &str, path: &str, system: &str) -> bool {
    path == system && app == stable_app_id(system)
}

/// 只有系统入口本身和经系统查询的微软包族都吻合时才允许不同镜像路径。
fn is_system_notepad_candidate(system_entry: bool, family: Option<&str>) -> bool {
    system_entry && family.is_some_and(|value| value.eq_ignore_ascii_case(NOTEPAD_PACKAGE))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LaunchDiscoveryDecision {
    Start,
    Attach,
    Reject,
}

/// 发现不确定时拒绝启动；重连只能附着已确认的合格窗口。
pub(super) fn launch_discovery_decision(
    has_main: bool,
    failed: bool,
    reattach: bool,
) -> LaunchDiscoveryDecision {
    if failed {
        LaunchDiscoveryDecision::Reject
    } else if has_main {
        LaunchDiscoveryDecision::Attach
    } else if reattach {
        LaunchDiscoveryDecision::Reject
    } else {
        LaunchDiscoveryDecision::Start
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetPackageFamilyName(
        process: windows_sys::Win32::Foundation::HANDLE,
        length: *mut u32,
        name: *mut u16,
    ) -> i32;
}

/// 直接向系统查询 System32 路径，不能信任环境变量或调用方路径。
fn system_notepad_path() -> Option<String> {
    #[cfg(windows)]
    {
        let mut buffer = [0u16; 32768];
        let size =
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if size == 0 || size >= buffer.len() {
            return None;
        }
        let directory = String::from_utf16(&buffer[..size]).ok()?;
        Some(normalize_win_path(&format!(
            "{}\\notepad.exe",
            directory.trim_end_matches('\\')
        )))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 同一进程句柄读取镜像、创建时间及所需包族，防止 PID 复用扩权。
fn verified_process(
    pid: u32,
    snapshot_image: &str,
    package: bool,
) -> Option<(u64, Option<String>)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME},
            System::Threading::{
                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        };
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut image = [0u16; 32768];
        let mut image_length = image.len() as u32;
        let image_ok =
            unsafe { QueryFullProcessImageNameW(handle, 0, image.as_mut_ptr(), &mut image_length) }
                != 0;
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let time_ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
                != 0;
        let mut family = [0u16; 256];
        let mut family_length = family.len() as u32;
        let family_status = if package {
            unsafe { GetPackageFamilyName(handle, &mut family_length, family.as_mut_ptr()) }
        } else {
            15700
        };
        unsafe {
            CloseHandle(handle);
        }
        if !image_ok || !time_ok {
            return None;
        }
        let actual = normalize_win_path(&String::from_utf16(&image[..image_length as usize]).ok()?);
        if actual != snapshot_image {
            return None;
        }
        let time = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        if time == 0 {
            return None;
        }
        let family = if family_status == 15700 {
            None
        } else if family_status == 0 && family_length > 0 && family_length as usize <= family.len()
        {
            Some(String::from_utf16(&family[..family_length as usize - 1]).ok()?)
        } else {
            return None;
        };
        Some((time, family))
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, snapshot_image, package);
        None
    }
}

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
    failed: HashSet<String>,
}

#[derive(Default)]
struct Root {
    adapter: Arc<WinWindowDiscoveryAdapter>,
    ids: BTreeMap<u64, u64>,
    attached: bool,
    process_create_time_100ns: u64,
}

/// 同 PID 不等于同进程，窗口令牌必须对应已验证的创建时间。
fn identity_matches(expected: Option<&u64>, actual: u64) -> bool {
    actual != 0 && expected == Some(&actual)
}

/// 同一进程实例保留首个入口归属，避免不同路径抢占既有窗口。
fn claim_process_owner(
    owners: &mut BTreeMap<(u32, u64), String>,
    pid: u32,
    time: u64,
    app: &str,
) -> bool {
    owners
        .entry((pid, time))
        .or_insert_with(|| app.to_owned())
        .as_str()
        == app
}

/// 首次启动要求主窗口，重连允许用户重新选择仍存活的非瞬态窗口。
fn eligible_window(window: &Window, app: &str, reattach: bool) -> bool {
    window.app_id == app
        && window.rect.width > 0
        && window.rect.height > 0
        && if reattach {
            window.kind != Kind::TransientPopup
        } else {
            window.kind == Kind::Main
        }
}

/// 包路径仅用于拒绝潜在重复入口，绝不能据此授予窗口权限。
fn is_packaged_notepad_path(path: &str) -> bool {
    let mut parts = path.rsplit('\\');
    parts.next() == Some("notepad.exe")
        && parts.next() == Some("notepad")
        && parts.next().is_some_and(|package| {
            package.starts_with("microsoft.windowsnotepad_") && package.ends_with("_8wekyb3d8bbwe")
        })
        && parts.next() == Some("windowsapps")
}

/// 系统目录无法查询时保守拒绝可能与包入口冲突的记事本路径。
fn duplicate_image_with_system(
    apps: &BTreeMap<String, String>,
    app: &str,
    image: &str,
    system: Option<&str>,
) -> bool {
    let is_system =
        |path: &str| system.map_or_else(|| path.ends_with("\\notepad.exe"), |value| path == value);
    apps.iter().any(|(other, path)| {
        other != app
            && (path == image
                || (is_system(path) && is_packaged_notepad_path(image))
                || (is_system(image) && is_packaged_notepad_path(path)))
    })
}

/// 未启动前也排斥系统入口与同一应用包，防止并发启动许可。
pub(super) fn duplicate_image(apps: &BTreeMap<String, String>, app: &str, image: &str) -> bool {
    duplicate_image_with_system(apps, app, image, system_notepad_path().as_deref())
}

impl Discovery {
    /// 仅允许完整镜像路径或经系统验证的记事本包，禁止按标题或任意 PID 授权。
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
        let system_notepad = system_notepad_path();
        let mut failed = HashSet::new();
        let mut allowed = BTreeMap::new();
        let mut owners = BTreeMap::new();
        for attached in [true, false] {
            for ((app, pid), root) in &self.roots {
                if root.attached == attached && root.process_create_time_100ns != 0 {
                    claim_process_owner(&mut owners, *pid, root.process_create_time_100ns, app);
                }
            }
        }
        let mut candidates = Vec::new();
        for (app, path) in &self.apps {
            let system_entry = system_notepad
                .as_ref()
                .is_some_and(|system| is_system_notepad_entry(app, path, system));
            if cfg!(windows)
                && system_notepad.is_none()
                && path.rsplit('\\').next() == Some("notepad.exe")
            {
                failed.insert(app.clone());
            }
            for (&pid, image) in &images {
                let package = system_entry
                    && image != path
                    && image.rsplit('\\').next() == Some("notepad.exe");
                if image != path && !package {
                    continue;
                }
                match verified_process(pid, image, package) {
                    Some((time, family))
                        if !package
                            || is_system_notepad_candidate(system_entry, family.as_deref()) =>
                    {
                        if claim_process_owner(&mut owners, pid, time, app) {
                            candidates.push((app.clone(), pid, time));
                        } else {
                            failed.insert(app.clone());
                        }
                    }
                    Some(_) => {}
                    None => {
                        failed.insert(app.clone());
                    }
                }
            }
        }
        for (app, pid, time) in candidates {
            if failed.contains(&app)
                && !self
                    .roots
                    .get(&(app.clone(), pid))
                    .is_some_and(|root| root.process_create_time_100ns == time)
            {
                continue;
            }
            allowed.insert((app.clone(), pid), time);
            let root = self.roots.entry((app, pid)).or_default();
            if root.process_create_time_100ns != time {
                *root = Root {
                    process_create_time_100ns: time,
                    ..Root::default()
                };
            }
        }
        let mut next = BTreeMap::new();
        let mut seen = HashSet::new();
        self.roots.retain(|(app, pid), root| {
            if !identity_matches(
                allowed.get(&(app.clone(), *pid)),
                root.process_create_time_100ns,
            ) {
                return false;
            }
            let windows = match root.adapter.enumerate(app, *pid) {
                Ok(windows) => windows,
                Err(error) => {
                    failed.insert(app.clone());
                    if matches!(error, nndesk_application::WindowCaptureError::InvalidTarget) {
                        return false;
                    }
                    tracing::warn!(%error,"应用窗口发现失败");
                    return true;
                }
            };
            let app_windows: HashSet<_> = windows
                .iter()
                .filter(|window| {
                    identity_matches(
                        allowed.get(&(app.clone(), window.token.pid)),
                        window.token.process_create_time_100ns,
                    )
                })
                .map(|window| window.window_id)
                .collect();
            let mut live = Vec::new();
            for window in windows {
                let verified = allowed.get(&(app.clone(), window.token.pid));
                if (window.token.pid == *pid || verified.is_some())
                    && !identity_matches(verified, window.token.process_create_time_100ns)
                {
                    continue;
                }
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
        self.failed = failed;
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

    /// 后台进程不阻止启动；重连按用户可选择的窗口范围检查。
    pub fn running(&self, app: &str, reattach: bool) -> bool {
        self.windows
            .values()
            .any(|(window, _)| eligible_window(window, app, reattach))
    }

    /// 窗口枚举或包身份读取失败时，不能把未知状态视为没有窗口。
    pub fn discovery_failed(&self, app: &str) -> bool {
        self.failed.contains(app)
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
) -> Option<(String, String, String)> {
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
    let image = standalone_target_path(&path)?;
    Some((entry.name, path, image))
}
