//! 目录路径授权、进程树绑定和跨发现器的会话编号映射。
//! @author kongweiguang

use super::*;
use nndesk_application::{
    WindowCaptureError as CaptureError, WindowInstanceToken, ports::system::stable_app_id,
};
use nndesk_infrastructure::platform::win_apps::{
    running::{normalize_win_path, try_collect_windows_running_snapshot},
    standalone_target_path,
};
use nndesk_media::input::win_window_input::Win32InputSystem;
use std::collections::HashMap;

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

/// 单次发现遗漏（隐藏、cloak、DWM/几何读取失败等）的宽限扫描次数；约 2 秒（250ms 周期）。
const DISCOVERY_MISS_GRACE_SCANS: u32 = 8;

/// 已跟踪窗口在本次扫描缺失时的生命周期决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MissingWindowDecision {
    /// 暂隐或枚举故障，保留逻辑归属与稳定编号。
    Retain { misses: u32 },
    /// 已确认原生实例失效或超过宽限，允许摘除并回收编号。
    Remove,
}

/// 区分瞬时不可见/枚举失败与确认关闭：实例令牌失效立即摘除，进程快照错误不累计遗漏，正常暂隐限次保留。
pub(super) fn decide_missing_window(
    still_valid: bool,
    enumeration_failed: bool,
    previous_misses: u32,
) -> MissingWindowDecision {
    if !still_valid {
        return MissingWindowDecision::Remove;
    }
    let misses = if enumeration_failed {
        previous_misses
    } else {
        previous_misses.saturating_add(1)
    };
    if misses <= DISCOVERY_MISS_GRACE_SCANS {
        MissingWindowDecision::Retain { misses }
    } else {
        MissingWindowDecision::Remove
    }
}

#[derive(Default)]
pub(super) struct Discovery {
    pub apps: BTreeMap<String, String>,
    roots: BTreeMap<(String, u32), Root>,
    window_ids: HashMap<(String, WindowInstanceToken), u64>,
    window_misses: HashMap<u64, u32>,
    next: u64,
    pub windows: BTreeMap<u64, (Window, Arc<dyn WindowDiscoveryPort>)>,
    pub selected: HashSet<u64>,
    selected_tokens: HashSet<(String, WindowInstanceToken)>,
    selected_roots: HashSet<u64>,
    selected_tree: HashSet<u64>,
    failed: HashSet<String>,
}

#[derive(Default)]
struct Root {
    adapter: Arc<WinWindowDiscoveryAdapter>,
    attached: bool,
    process_create_time_100ns: u64,
    window_tokens: HashSet<WindowInstanceToken>,
}

struct PendingWindow {
    window: Window,
    parent_local: Option<u64>,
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
            !matches!(
                window.kind,
                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
            )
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
    ///
    /// 设计原因：窗口编号与附着归属按已验证的原生窗口令牌持久保存，不随临时返回窗口的根进程变化而迁移；
    /// 进程快照失败直接保留既有所有权，短期枚举失败/遗漏按宽限保留，只有确认实例失效或超过宽限才摘除。
    pub fn scan(&mut self) {
        if self.apps.is_empty() {
            return;
        }
        let snapshot = match try_collect_windows_running_snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "Enumerating the system process snapshot failed; keeping the existing window ownership");
                return;
            }
        };
        let images: BTreeMap<_, _> = snapshot
            .processes
            .iter()
            .map(|process| (process.pid, normalize_win_path(&process.image_path)))
            .collect();
        let system_notepad = system_notepad_path();
        let mut failed_evidence = HashSet::new();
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
                failed_evidence.insert(app.clone());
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
                            failed_evidence.insert(app.clone());
                        }
                    }
                    Some(_) => {}
                    None => {
                        // 短生命周期 Electron 辅助进程校验失败不能毒化同应用健康主窗口。
                        failed_evidence.insert(app.clone());
                    }
                }
            }
        }
        for (app, pid, time) in candidates {
            allowed.insert((app.clone(), pid), time);
            let root = self.roots.entry((app, pid)).or_default();
            if root.process_create_time_100ns != time {
                *root = Root {
                    process_create_time_100ns: time,
                    ..Root::default()
                };
            }
        }
        self.roots.retain(|(app, pid), root| {
            identity_matches(
                allowed.get(&(app.clone(), *pid)),
                root.process_create_time_100ns,
            )
        });

        let mut next = BTreeMap::new();
        let mut seen_tokens: HashSet<(String, WindowInstanceToken)> = HashSet::new();
        let mut enum_errors = HashSet::new();
        let mut pending_roots = Vec::new();
        let root_keys: Vec<_> = allowed.keys().cloned().collect();
        for (app, pid) in root_keys {
            let Some(root) = self.roots.get_mut(&(app.clone(), pid)) else {
                continue;
            };
            let adapter = Arc::clone(&root.adapter);
            let windows = match adapter.enumerate(&app, pid) {
                Ok(windows) => windows,
                Err(CaptureError::InvalidTarget) => {
                    root.window_tokens.clear();
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, app = %app, pid, "App window discovery failed; keeping the existing ownership");
                    enum_errors.insert(app.clone());
                    continue;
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
            let mut local_tokens = HashMap::new();
            let mut pending = Vec::new();
            let mut root_tokens = HashSet::new();
            for mut window in windows {
                let verified = allowed.get(&(app.clone(), window.token.pid));
                if (window.token.pid == pid || verified.is_some())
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
                if !adapter.validate(&window.token) {
                    continue;
                }
                local_tokens.insert(window.window_id, window.token.clone());
                root_tokens.insert(window.token.clone());
                let parent_local = window.parent_window_id;
                window.app_id = app.clone();
                pending.push(PendingWindow {
                    window,
                    parent_local,
                });
            }
            if !pending.iter().any(|item| item.window.kind == Kind::Main)
                && let Some(main) = pending.iter_mut().find(|item| {
                    item.window.kind == Kind::Secondary && item.window.token.pid == pid
                })
            {
                main.window.kind = Kind::Main;
            }
            root.window_tokens = root_tokens.clone();
            if root.attached {
                for token in root_tokens {
                    self.selected_tokens.insert((app.clone(), token));
                }
            }
            let typed_adapter: Arc<dyn WindowDiscoveryPort> = adapter;
            pending_roots.push((app, typed_adapter, local_tokens, pending));
        }

        for (app, adapter, local_tokens, pending) in pending_roots {
            let mut local_to_global = HashMap::with_capacity(pending.len());
            for item in &pending {
                let token = local_tokens
                    .get(&item.window.window_id)
                    .cloned()
                    .unwrap_or_else(|| item.window.token.clone());
                let key = (app.clone(), token);
                let global = if let Some(&id) = self.window_ids.get(&key) {
                    id
                } else {
                    self.next = self.next.saturating_add(1);
                    let id = self.next;
                    self.window_ids.insert(key, id);
                    id
                };
                local_to_global.insert(item.window.window_id, global);
            }
            for mut item in pending {
                let global = local_to_global[&item.window.window_id];
                let key = (app.clone(), item.window.token.clone());
                if !seen_tokens.insert(key) {
                    continue;
                }
                item.window.window_id = global;
                item.window.parent_window_id = item
                    .parent_local
                    .and_then(|local| local_to_global.get(&local).copied())
                    .filter(|parent| *parent != global);
                self.window_misses.remove(&global);
                next.insert(global, (item.window, adapter.clone()));
            }
        }

        let old_windows = std::mem::take(&mut self.windows);
        for (id, (window, adapter)) in old_windows {
            if next.contains_key(&id) {
                continue;
            }
            let key = (window.app_id.clone(), window.token.clone());
            let still_valid = adapter.validate(&window.token);
            let previous_misses = self.window_misses.get(&id).copied().unwrap_or(0);
            match decide_missing_window(
                still_valid,
                enum_errors.contains(&window.app_id),
                previous_misses,
            ) {
                MissingWindowDecision::Retain { misses } => {
                    if misses != previous_misses {
                        self.window_misses.insert(id, misses);
                    }
                    next.insert(id, (window, adapter));
                }
                MissingWindowDecision::Remove => {
                    self.window_misses.remove(&id);
                    self.window_ids.remove(&key);
                }
            }
        }
        // 父窗口可能属于被剔除的瞬态实例，最终快照中不保留悬空父子编号。
        let live_ids: HashSet<u64> = next.keys().copied().collect();
        for (window, _) in next.values_mut() {
            if window
                .parent_window_id
                .is_some_and(|parent| !live_ids.contains(&parent))
            {
                window.parent_window_id = None;
            }
        }

        let live_tokens: HashSet<_> = next
            .values()
            .map(|(window, _)| (window.app_id.clone(), window.token.clone()))
            .collect();
        self.selected_tokens.retain(|key| live_tokens.contains(key));
        let mut selected = HashSet::new();
        for (id, (window, _)) in &next {
            if self
                .selected_tokens
                .contains(&(window.app_id.clone(), window.token.clone()))
            {
                selected.insert(*id);
            }
        }
        self.selected_roots.retain(|id| next.contains_key(id));
        let edges = next
            .iter()
            .map(|(id, (window, _))| (*id, window.parent_window_id))
            .collect::<Vec<_>>();
        self.selected_tree = selected_descendants(&self.selected_roots, &edges);
        selected.extend(self.selected_tree.iter().copied());
        self.selected = selected;

        let app_has_windows: HashSet<_> = next
            .values()
            .map(|(window, _)| window.app_id.clone())
            .collect();
        let mut failed = HashSet::new();
        for (app, path) in &self.apps {
            if cfg!(windows)
                && system_notepad.is_none()
                && path.rsplit('\\').next() == Some("notepad.exe")
            {
                failed.insert(app.clone());
            }
        }
        for app in failed_evidence.into_iter().chain(enum_errors) {
            if !app_has_windows.contains(&app) {
                failed.insert(app);
            }
        }
        self.windows = next;
        self.failed = failed;
    }

    /// 多实例选择只授予选中进程树，其他候选不进入视频目录；授权落在稳定逻辑窗口令牌上，不绑死临时根进程。
    pub fn attach(&mut self, id: u64) {
        let Some((window, _)) = self.windows.get(&id) else {
            return;
        };
        let app = window.app_id.clone();
        let token = window.token.clone();
        let mut selected = Vec::new();
        for ((root_app, _), root) in self.roots.iter_mut() {
            if *root_app == app && root.window_tokens.contains(&token) {
                root.attached = true;
                selected.extend(
                    root.window_tokens
                        .iter()
                        .cloned()
                        .map(|item| (app.clone(), item)),
                );
            }
        }
        self.selected_tokens.extend(selected);
        self.selected_tokens.insert((app, token));
        self.selected.insert(id);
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

    /// 应用级逻辑状态：当前是否只有唯一可交互已验证窗口且无竞争实例，供重连单候选自动恢复判定。
    pub fn single_instance(&self, app: &str) -> bool {
        let mut count = 0usize;
        for (window, _) in self.windows.values() {
            if window.app_id != app
                || matches!(
                    window.kind,
                    Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
                )
            {
                continue;
            }
            count += 1;
            if count > 1 {
                return false;
            }
        }
        count == 1
    }

    /// 只有强归属瞬态进入候选白名单；模态、弱浮层和无关兄弟窗口一律排除。
    pub fn input(&self, id: u64, cancel: &CancellationToken) -> Option<InputTarget> {
        let revoke = cancel.clone();
        let (window, discovery) = self.windows.get(&id)?;
        let owned = self
            .windows
            .iter()
            .filter(|(_, (child, _))| {
                child.parent_window_id == Some(id)
                    && match child.kind {
                        Kind::TransientPopup => child.token.pid == window.token.pid,
                        Kind::Main
                        | Kind::Secondary
                        | Kind::ModalDialog
                        | Kind::WeaklyAssociatedOverlay => false,
                    }
            })
            .map(|(_, (child, _))| child.token.clone())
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
            system: Arc::new(Win32InputSystem),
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
        .map_err(|error| tracing::warn!(%error,"The app directory is unavailable"))
        .ok()?
        .into_iter()
        .find(|entry| stable_app_id(&entry.executable_path) == app)?;
    let path = entry.executable_path;
    let image = standalone_target_path(&path)?;
    Some((entry.name, path, image))
}
