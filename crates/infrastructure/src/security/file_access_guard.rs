//! 被控端文件访问安全边界验证器（P0-6 根因治本）。
//!
//! 安全红线：
//! 1. **绝对黑名单（任何会话与白名单均不可绕过）**：拉黑 NNDesk 自身全部 `DataDirLayout` 数据/配置/密钥/日志目录
//!    （含 `vault.toml`/`vault.key`/`devices.sqlite` 所在目录、`~/.nndesk*`、`%ProgramData%\nnDesk`）以及操作系统
//!    敏感目录（Windows `C:\Windows`、`WindowsApps`、`System Volume Information`、`systemprofile`；
//!    Unix/macOS `/etc`、`/private/etc`、`/System`、`/var/db`、`/proc`、`/sys`、`/dev`）；
//! 2. **防符号链接/目录联接越界**：读与列目录直接 `fs::canonicalize`，写入时沿最近已存在祖先做
//!    `fs::canonicalize` 并逐段校验仅含 `Component::Normal`（若目标已存在则直接规范化目标本身），杜绝
//!    通过用户目录内符号链接逃逸读写 `vault` 或系统文件；
//! 3. **`SYSTEM` 服务边界收敛**：Windows `nndesk-host`（`NT AUTHORITY\SYSTEM`）强制将允许范围收敛至
//!    当前活动控制台登录用户 Profile 目录及公共目录（或剪贴板显式 `RemoteFilesOffered` 白名单），未解析到
//!    登录用户时默认拒绝一切常规访问；
//! 4. **会话信任分级**：区分 `TrustedOwner`（同账号 `TrustedPeerKey` / 无人值守自控）与 `AssistPin`
//!    （临时 6 位 PIN 协助）；关闭「允许远程协助传输文件」时仅放行剪贴板显式 Offer 的非敏感文件下载。
//!
//! @author kongweiguang

#[path = "file_access_guard_paths.rs"]
mod paths;

use std::{
    collections::BTreeSet,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub use self::paths::{
    AuthorizedRootDirectory, canonical_compare_key, collect_restricted_root_directories,
    dir_modified_unix_secs, is_filesystem_root, is_path_within_root, normalize_display_path,
    resolve_authorized_root_directory,
};
use self::paths::{
    is_key_within_root, normalize_root_list, resolve_canonical_target, validate_raw_path_syntax,
};
#[cfg(feature = "desktop")]
use crate::platform::win_session::ActiveConsoleUserDirs;
use crate::{
    error::InfraError,
    paths::{DEV_DATA_DIR_NAME, DataDirLayout, RELEASE_DATA_DIR_NAME},
};

/// 剪贴板显式 Offer 文件白名单上限，防止异常批次无限增长内存。
pub const MAX_OFFERED_CLIPBOARD_FILES: usize = 512;

/// 活体控制台身份探针；测试可注入确定性身份变化，生产默认查询已验证的活动控制台用户。
pub type ConsoleIdentityProbe = Arc<dyn Fn() -> Option<(u32, String)> + Send + Sync>;

const CONSOLE_IDENTITY_MISMATCH_REASON: &str = "The current console session user switched or signed out. Reconnect the session before accessing files";

/// 被控端文件操作类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileAccessOperation {
    /// 列出目录内容（`ListDir`）。
    ListDir,
    /// 读取并下载文件（`DownloadRequest`）。
    ReadDownload,
    /// 写入并上传文件（`Offer` / `Chunk`）。
    WriteUpload,
}

/// 远控会话对文件系统的信任等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileSessionTrust {
    /// 同账号免密自控（`TrustedPeerKey`）或无人值守密码机主。
    TrustedOwner,
    /// 临时 6 位协助 PIN 访客。
    AssistPin,
}

/// 被控端文件访问边界策略配置。
#[derive(Clone, Debug)]
pub struct HostFileAccessPolicy {
    /// 绝对禁止访问的根目录清单（规范化前/后均支持），任何会话与白名单均不可绕过。
    pub forbidden_roots: Vec<PathBuf>,
    /// 可选允许根目录白名单；`Some(roots)` 表示必须落入其中至少一个根目录（用于 `SYSTEM` 服务态收敛）。
    pub allowed_roots: Option<Vec<PathBuf>>,
    /// 当前会话信任等级。
    pub session_trust: FileSessionTrust,
    /// 是否允许临时 PIN 协助会话执行常规文件浏览与传输。
    pub allow_assist_file_transfer: bool,
}

/// 线程安全的被控端文件访问安全边界验证器（支持动态刷新剪贴板显式 Offer 文件白名单）。
#[derive(Clone)]
pub struct HostFileAccessGuard {
    forbidden_keys: Vec<String>,
    config_root_keys: Vec<String>,
    config_listable_keys: Vec<String>,
    config_download_keys: Vec<String>,
    allowed_roots: Option<Vec<PathBuf>>,
    allowed_keys: Option<Vec<String>>,
    /// 构造期固化的用户目录快照；根枚举不得重新解析并混入其他用户的目录。
    #[cfg(feature = "desktop")]
    system_user_dirs: Option<ActiveConsoleUserDirs>,
    bound_console_identity: Option<(u32, String)>,
    console_identity_probe: Option<ConsoleIdentityProbe>,
    session_trust: FileSessionTrust,
    allow_assist_file_transfer: bool,
    dynamic_assist_toggle: Option<Arc<AtomicBool>>,
    offered_files: Arc<Mutex<BTreeSet<String>>>,
}

impl fmt::Debug for HostFileAccessGuard {
    /// 避免派生 Debug 意外把用户 SID、会话身份或探针实现打入日志。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostFileAccessGuard")
            .field("session_trust", &self.session_trust)
            .field(
                "has_bound_console_identity",
                &self.bound_console_identity.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl HostFileAccessGuard {
    /// 使用显式策略构造验证器（全平台零副作用，便于集成测试隔离验证全部边界）。
    pub fn with_policy(policy: HostFileAccessPolicy) -> Self {
        let forbidden_keys = normalize_root_list(&policy.forbidden_roots);
        let allowed_keys = policy.allowed_roots.as_deref().map(normalize_root_list);
        Self {
            forbidden_keys,
            config_root_keys: Vec::new(),
            config_listable_keys: Vec::new(),
            config_download_keys: Vec::new(),
            allowed_roots: policy.allowed_roots,
            allowed_keys,
            #[cfg(feature = "desktop")]
            system_user_dirs: None,
            bound_console_identity: None,
            console_identity_probe: None,
            session_trust: policy.session_trust,
            allow_assist_file_transfer: policy.allow_assist_file_transfer,
            dynamic_assist_toggle: None,
            offered_files: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    /// 按当前宿主机真实运行环境构造默认安全边界验证器：
    /// - 自动收集当前 `config_root`、全部已知 NNDesk 数据目录及操作系统敏感目录入黑名单；
    /// - `SYSTEM` 服务态只采集同一次已验证控制台身份对应的 Profile 与校验后的 `%PUBLIC%`，
    ///   无有效交互用户时允许根为空并默认拒绝，绝不回退到 `dirs::home_dir()` 或调用方下载目录。
    pub fn for_current_host(
        config_root: &Path,
        is_system_service: bool,
        session_trust: FileSessionTrust,
        allow_assist_file_transfer: bool,
    ) -> Self {
        if is_system_service {
            #[cfg(feature = "desktop")]
            {
                let system_user_dirs =
                    crate::platform::win_session::resolve_active_console_user_known_dirs();
                let public_dir = std::env::var_os("PUBLIC").map(PathBuf::from);
                return Self::for_system_service_with_snapshot(
                    config_root,
                    session_trust,
                    allow_assist_file_transfer,
                    system_user_dirs,
                    public_dir,
                );
            }
            #[cfg(not(feature = "desktop"))]
            {
                return Self::with_policy(HostFileAccessPolicy {
                    forbidden_roots: collect_default_forbidden_roots(config_root),
                    allowed_roots: Some(Vec::new()),
                    session_trust,
                    allow_assist_file_transfer,
                });
            }
        }
        Self::with_policy(HostFileAccessPolicy {
            forbidden_roots: collect_default_forbidden_roots(config_root),
            allowed_roots: None,
            session_trust,
            allow_assist_file_transfer,
        })
    }

    /// 使用显式控制台快照构造 `SYSTEM` 服务策略，是生产构造与确定性回归测试共用的唯一允许根规则。
    ///
    /// 快照中的 Profile 和 `public_dir` 都必须重新通过语法、 canonical、目录类型、盘符根及绝对黑名单校验；
    /// 快照仅固化展示候选，不会绕过上述允许根边界。
    #[cfg(feature = "desktop")]
    pub fn for_system_service_with_snapshot(
        config_root: &Path,
        session_trust: FileSessionTrust,
        allow_assist_file_transfer: bool,
        system_user_dirs: Option<ActiveConsoleUserDirs>,
        public_dir: Option<PathBuf>,
    ) -> Self {
        let forbidden_roots = collect_default_forbidden_roots(config_root);
        let forbidden_keys = normalize_root_list(&forbidden_roots);
        let allowed_roots = collect_system_service_allowed_roots(
            system_user_dirs.as_ref(),
            public_dir.as_deref(),
            &forbidden_keys,
        );
        let guard = Self::with_policy(HostFileAccessPolicy {
            forbidden_roots,
            allowed_roots: Some(allowed_roots),
            session_trust,
            allow_assist_file_transfer,
        });
        match system_user_dirs {
            Some(dirs) => guard.with_system_user_dirs(dirs),
            None => guard,
        }
    }

    /// 返回受限模式下（如 Windows `SYSTEM` 服务态）允许浏览的根目录集合；非受限模式返回 `None`。
    pub fn allowed_roots(&self) -> Option<&[PathBuf]> {
        self.allowed_roots.as_deref()
    }

    /// 返回构造期固化的活动控制台用户目录快照，供根枚举只读消费。
    #[cfg(feature = "desktop")]
    pub fn system_user_dirs(&self) -> Option<&ActiveConsoleUserDirs> {
        self.system_user_dirs.as_ref()
    }

    /// 附加构造期用户目录快照，并从同一快照绑定身份；该方法不扩展任何允许根。
    #[cfg(feature = "desktop")]
    pub fn with_system_user_dirs(mut self, dirs: ActiveConsoleUserDirs) -> Self {
        if self.bound_console_identity.is_none() {
            self.bound_console_identity = match (dirs.session_id, dirs.user_sid.as_deref()) {
                (Some(session_id), Some(user_sid)) => Some((session_id, user_sid.to_owned())),
                _ => None,
            };
        }
        if self.bound_console_identity.is_some() && self.console_identity_probe.is_none() {
            self.console_identity_probe = Some(default_console_identity_probe());
        }
        self.system_user_dirs = Some(dirs);
        self
    }

    /// 绑定构造时已验证的控制台身份；未显式注入探针时使用生产活体查询。
    pub fn with_console_identity_binding(
        mut self,
        session_id: u32,
        user_sid: impl Into<String>,
    ) -> Self {
        self.bound_console_identity = Some((session_id, user_sid.into()));
        if self.console_identity_probe.is_none() {
            self.console_identity_probe = Some(default_console_identity_probe());
        }
        self
    }

    /// 注入确定性活体身份探针，仅供测试模拟注销、换用户或会话漂移，不改变允许根。
    pub fn with_console_identity_probe(mut self, probe: ConsoleIdentityProbe) -> Self {
        self.console_identity_probe = Some(probe);
        self
    }

    /// 在文件系统 I/O 和 Offer 白名单放行前核验活体身份，任何未知或漂移都 fail closed。
    pub fn verify_console_identity(&self) -> Result<(), InfraError> {
        let Some((expected_session_id, expected_user_sid)) = &self.bound_console_identity else {
            return Ok(());
        };
        let identity_matches = self
            .console_identity_probe
            .as_ref()
            .and_then(|probe| probe())
            .is_some_and(|(session_id, user_sid)| {
                session_id == *expected_session_id
                    && user_sid.eq_ignore_ascii_case(expected_user_sid)
            });
        if identity_matches {
            Ok(())
        } else {
            Err(InfraError::PermissionDenied {
                action: "file_access_identity",
                reason: CONSOLE_IDENTITY_MISMATCH_REASON.to_owned(),
            })
        }
    }

    /// 判断错误是否为控制台身份失效，供文件浏览器整次中止而非返回旧用户的部分条目。
    pub fn is_identity_mismatch_error(err: &InfraError) -> bool {
        matches!(
            err,
            InfraError::PermissionDenied {
                action: "file_access_identity",
                ..
            }
        )
    }

    /// 将文件访问错误转换为最终用户文案，保留可操作原因但不暴露内部 action 或枚举名。
    pub fn format_error_for_user(err: &InfraError) -> String {
        match err {
            InfraError::PermissionDenied { reason, .. } => reason.clone(),
            _ => err.to_string(),
        }
    }

    /// 仅豁免默认下载子目录；服务数据根合并保护且绝不豁免系统敏感路径。
    pub fn with_config_download_exception(mut self, root: &Path, download: &Path) -> Self {
        self.config_root_keys = normalize_root_list(&[root.to_path_buf()]);
        self.config_listable_keys = self.config_root_keys.clone();
        let default_download_keys = normalize_root_list(&[root.join("downloads")]);
        self.config_download_keys = normalize_root_list(&[download.to_path_buf()])
            .into_iter()
            .filter(|download_key| {
                default_download_keys.contains(download_key)
                    && self.config_root_keys.iter().any(|root_key| {
                        download_key != root_key && is_key_within_root(download_key, root_key)
                    })
            })
            .collect();
        #[cfg(windows)]
        if let Some(program_data) = std::env::var_os("ProgramData") {
            let parent = PathBuf::from(program_data).join("nnDesk");
            let parent_keys = normalize_root_list(&[parent]);
            let applicable: Vec<_> = parent_keys
                .into_iter()
                .filter(|parent_key| {
                    self.config_listable_keys
                        .iter()
                        .any(|root_key| is_key_within_root(root_key, parent_key))
                })
                .collect();
            self.forbidden_keys.retain(|key| !applicable.contains(key));
            self.config_root_keys.extend(applicable);
        }
        self
    }

    /// 校验当前会话是否获准枚举被控端根目录（替代脆弱的 `dirs::home_dir()` 探测，避免 `SYSTEM` 进程
    /// 因 `systemprofile` 命中绝对黑名单导致首屏文件列表误报权限不足）。
    pub fn check_list_roots_permitted(&self) -> Result<(), InfraError> {
        self.verify_console_identity()?;
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "This temporary assistance session has no file transfer permission; only files explicitly shared through the clipboard can be downloaded"
                    .to_owned(),
            });
        }
        if self
            .allowed_keys
            .as_ref()
            .is_some_and(|keys| keys.is_empty())
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "The system service could not resolve the active console user's directories; browsing the file system is not allowed yet".to_owned(),
            });
        }
        Ok(())
    }

    /// 登记本轮被控端用户剪贴板复制后通过 `RemoteFilesOffered` 显式授权下载的文件路径集合。
    ///
    /// 约束：自动规范化并剔除落入绝对黑名单或不存在的路径，返回实际获准进入白名单的规范路径列表。
    pub fn replace_clipboard_offered_files(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        // Offer 登记同样不得在身份失效后触碰路径；同时清理旧白名单，避免身份恢复时重放陈旧授权。
        if self.verify_console_identity().is_err() {
            self.clear_clipboard_offered_files();
            return Vec::new();
        }
        let mut accepted_paths = Vec::new();
        let mut accepted_keys = BTreeSet::new();
        for raw in paths.iter().take(MAX_OFFERED_CLIPBOARD_FILES) {
            if validate_raw_path_syntax(raw).is_err() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(raw) else {
                continue;
            };
            let key = canonical_compare_key(&canonical);
            if self.is_forbidden_key(&key) {
                continue;
            }
            if accepted_keys.insert(key) {
                accepted_paths.push(canonical);
            }
        }
        if let Ok(mut guard) = self.offered_files.lock() {
            *guard = accepted_keys;
        }
        accepted_paths
    }

    /// 清空剪贴板显式 Offer 文件白名单（当剪贴板被新文本/图片覆盖或会话断开时调用）。
    pub fn clear_clipboard_offered_files(&self) {
        if let Ok(mut guard) = self.offered_files.lock() {
            guard.clear();
        }
    }

    /// 判断给定路径规范化后是否命中剪贴板显式 Offer 白名单。
    pub fn is_offered_clipboard_file(&self, path: &Path) -> bool {
        // 查询 Offer 也先完成纯语法和活体身份校验，避免 UNC/设备路径在身份失效时触发系统 I/O。
        if validate_raw_path_syntax(path).is_err() || self.verify_console_identity().is_err() {
            return false;
        }
        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };
        let key = canonical_compare_key(&canonical);
        !self.is_forbidden_key(&key)
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|set| set.contains(&key))
    }

    /// 绑定运行期动态可变的协助文件传输开关（被控端在设置中切换后对活跃 `AssistPin` 会话立即生效）。
    pub fn with_dynamic_assist_toggle(mut self, toggle: Arc<AtomicBool>) -> Self {
        self.dynamic_assist_toggle = Some(toggle);
        self
    }

    /// 查询当前临时协助会话是否允许常规文件传输。
    fn is_assist_transfer_allowed(&self) -> bool {
        self.dynamic_assist_toggle
            .as_ref()
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(self.allow_assist_file_transfer)
    }

    /// 校验并授权一次文件浏览、下载或上传操作；通过后返回规范化的绝对路径，拒绝则返回明确权限错误。
    ///
    /// 安全顺序约束：
    /// 1. 在触碰任何文件系统调用（`fs::canonicalize` / `symlink_metadata`）之前，先执行纯语法层拦截
    ///    （拒绝 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、驱动器相对路径及 NTFS ADS），
    ///    紧随其后核验活体控制台身份，再对未授权 `AssistPin` 会话提前拒绝，彻底杜绝 Windows SMB/NTLM 外泄；
    /// 2. 再解析规范路径并按「绝对黑名单 → 剪贴板显式 Offer 白名单 → 协助文件开关 → SYSTEM 活动用户根目录」校验。
    pub fn authorize(
        &self,
        raw_path: &Path,
        operation: FileAccessOperation,
    ) -> Result<PathBuf, InfraError> {
        if raw_path.as_os_str().is_empty() {
            return Err(InfraError::invalid_input(
                "path",
                "The file path cannot be empty",
            ));
        }
        validate_raw_path_syntax(raw_path)?;
        self.verify_console_identity()?;

        // 0. 未开启文件传输权限的临时协助会话：对 ListDir/WriteUpload 或无剪贴板 Offer 时的 ReadDownload
        //    在触碰文件系统前直接拒绝，杜绝无权对端探测本机路径存在性或触发系统 I/O。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            let may_match_offer = operation == FileAccessOperation::ReadDownload
                && self
                    .offered_files
                    .lock()
                    .ok()
                    .is_some_and(|set| !set.is_empty());
            if !may_match_offer {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason: "This temporary assistance session has no file transfer permission; only files explicitly shared through the clipboard can be downloaded"
                        .to_owned(),
                });
            }
        }

        let canonical = resolve_canonical_target(raw_path, operation)?;
        let key = canonical_compare_key(&canonical);

        // 1. 绝对黑名单：严禁读取或篡改 NNDesk 自身凭据/密钥目录及操作系统敏感目录。
        if self.is_forbidden_key(&key)
            && !(operation == FileAccessOperation::ListDir
                && self.config_listable_keys.contains(&key)
                && !self.is_always_forbidden_key(&key))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "The target path is in the NNDesk config key area or a sensitive system directory; access is blocked".to_owned(),
            });
        }

        // 2. 剪贴板显式 Offer 白名单（仅限下载，且绝不绕过上方绝对黑名单）。
        if operation == FileAccessOperation::ReadDownload
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|set| set.contains(&key))
        {
            return Ok(canonical);
        }

        // 3. 临时 PIN 协助会话文件传输开关门禁（支持运行期热切换动态生效）。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "This temporary assistance session has no file transfer permission; only files explicitly shared through the clipboard can be downloaded"
                    .to_owned(),
            });
        }

        // 4. Windows `SYSTEM` 服务边界收敛：必须位于当前活动控制台登录用户允许根目录内。
        if let Some(allowed) = &self.allowed_keys
            && !allowed.iter().any(|root| is_key_within_root(&key, root))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "The system service only allows access to the active console user's directories or files explicitly shared through the clipboard"
                    .to_owned(),
            });
        }

        Ok(canonical)
    }

    /// 判断规范化路径键是否命中黑名单或 Windows `systemprofile`。
    fn is_forbidden_key(&self, key: &str) -> bool {
        self.is_always_forbidden_key(key)
            || (self
                .config_root_keys
                .iter()
                .any(|root| is_key_within_root(key, root))
                && !self
                    .config_download_keys
                    .iter()
                    .any(|root| is_key_within_root(key, root)))
    }

    /// 操作系统与其他配置根禁止访问，不受下载目录例外影响。
    fn is_always_forbidden_key(&self, key: &str) -> bool {
        if key.contains("/systemprofile/") || key.ends_with("/systemprofile") {
            return true;
        }
        self.forbidden_keys
            .iter()
            .any(|root| is_key_within_root(key, root))
    }
}

/// 收集默认绝对黑名单根目录：当前 `config_root`、NNDesk 已知配置根目录及平台系统敏感目录。
pub fn collect_default_forbidden_roots(config_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![config_root.to_path_buf()];
    if let Ok(default_layout) = DataDirLayout::resolve_default() {
        roots.push(default_layout.root().to_path_buf());
    }
    if let Ok(svc_layout) = DataDirLayout::resolve_windows_service_default() {
        roots.push(svc_layout.root().to_path_buf());
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(RELEASE_DATA_DIR_NAME));
        roots.push(home.join(DEV_DATA_DIR_NAME));
    }
    if let Some(appdata) = dirs::config_dir() {
        roots.push(appdata.join("nnDesk"));
    }
    if let Some(local_data) = dirs::data_local_dir() {
        roots.push(local_data.join("nnDesk"));
    }
    #[cfg(windows)]
    {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let sys_drive = std::env::var_os("SystemDrive")
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "C:".to_owned());
        roots.push(sys_root);
        roots.push(PathBuf::from(format!(
            r"{sys_drive}\System Volume Information"
        )));
        roots.push(PathBuf::from(format!(r"{sys_drive}\Recovery")));
        roots.push(PathBuf::from(format!(
            r"{sys_drive}\Program Files\WindowsApps"
        )));
        if let Some(prog_data) = std::env::var_os("ProgramData") {
            roots.push(PathBuf::from(prog_data).join("nnDesk"));
        }
    }
    #[cfg(not(windows))]
    {
        for sensitive in [
            "/etc",
            "/private/etc",
            "/System",
            "/var/db",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
        ] {
            roots.push(PathBuf::from(sensitive));
        }
    }
    roots
}

/// 生产环境默认活体身份探针；裁剪构建没有 Windows 会话模块时始终返回未知身份。
#[cfg(feature = "desktop")]
fn default_console_identity_probe() -> ConsoleIdentityProbe {
    Arc::new(crate::platform::win_session::resolve_active_console_user_identity)
}

/// 裁剪构建无法证明控制台身份，因此绑定身份后必须保持 fail closed。
#[cfg(not(feature = "desktop"))]
fn default_console_identity_probe() -> ConsoleIdentityProbe {
    Arc::new(|| None)
}

/// 从已验证用户快照构建唯一的服务态允许根规则：有效 Profile 优先，PUBLIC 仅在其存在时可追加。
#[cfg(feature = "desktop")]
fn collect_system_service_allowed_roots(
    user_dirs: Option<&ActiveConsoleUserDirs>,
    public_dir: Option<&Path>,
    forbidden_keys: &[String],
) -> Vec<PathBuf> {
    let Some(profile) = user_dirs
        .and_then(|dirs| dirs.profile.as_deref())
        .and_then(|path| validate_system_service_allowed_root(path, forbidden_keys))
    else {
        return Vec::new();
    };
    let mut allowed = vec![profile];
    if let Some(public) =
        public_dir.and_then(|path| validate_system_service_allowed_root(path, forbidden_keys))
        && canonical_compare_key(&allowed[0]) != canonical_compare_key(&public)
    {
        allowed.push(public);
    }
    allowed
}

/// 校验单个服务态允许根，任何一环失败都丢弃候选，绝不盲信快照或 `%PUBLIC%` 环境变量。
#[cfg(feature = "desktop")]
fn validate_system_service_allowed_root(
    raw_path: &Path,
    forbidden_keys: &[String],
) -> Option<PathBuf> {
    if raw_path.as_os_str().is_empty() || raw_path.to_string_lossy().trim().is_empty() {
        return None;
    }
    validate_raw_path_syntax(raw_path).ok()?;
    let canonical = fs::canonicalize(raw_path).ok()?;
    if !canonical.is_dir() || is_filesystem_root(&canonical) {
        return None;
    }
    let key = canonical_compare_key(&canonical);
    let hits_forbidden = key.contains("/systemprofile/")
        || key.ends_with("/systemprofile")
        || forbidden_keys
            .iter()
            .any(|root| is_key_within_root(&key, root));
    (!hits_forbidden).then_some(canonical)
}
