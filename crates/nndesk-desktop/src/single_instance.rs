//! 桌面端跨平台单实例保护与已有窗口唤醒模块（`SingleInstanceGuard`）：
//! - 以规范化数据目录 `DataDirLayout::root()` 的 `blake3` 摘要作为实例作用域键：同一用户同一配置目录严格单实例，
//!   不同用户或显式设置 `NNDESK_CONFIG_ROOT` 的隔离验收/E2E 实例互不干扰；
//! - 借助 `single_instance_lock` 持有操作系统内核自动回收排他锁（Windows `Local\` 互斥体 / Unix `flock`），防僵尸锁；
//! - 主实例绑定 `127.0.0.1:0` 并以 128-bit 随机令牌原子落盘 `.ipc` 端点；次实例先校验并交接前台激活权，再唤醒已有主控制台；
//! - 内部用显式 `WakeupLifecycle` 状态机（`Starting` -> `Ready` -> `ShuttingDown`）单锁保护，彻底消除启动/退出竞态及 Winsock TCP RST。
//!
//! @author kongweiguang

#[path = "single_instance_lock.rs"]
mod lock;

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;
use tracing::{info, warn};

use crate::runtime::WindowCommand;
use lock::{
    OsInstanceLock, grant_foreground_activation_permission, open_private_write_file,
    try_acquire_os_lock,
};

const IPC_FILE_NAME: &str = "nndesk-desktop.instance.ipc";
const CMD_FOCUS_PREFIX: &str = "FOCUS ";
const REPLY_OK: &str = "OK";
const REPLY_SHUTTING_DOWN: &str = "SHUTTING_DOWN";
const MAX_IPC_LINE_BYTES: usize = 256;

/// 默认等待已有实例响应或完成退出的最大宽限（略大于 `SHUTDOWN_BUDGET` 的 6 秒）。
pub const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(7);
const RETRY_INTERVAL: Duration = Duration::from_millis(50);
const SHUTDOWN_RETRY_INTERVAL: Duration = Duration::from_millis(80);
const IPC_IO_TIMEOUT: Duration = Duration::from_millis(400);

/// 单实例探测与接管结果。
#[derive(Debug)]
pub enum SingleInstanceOutcome {
    /// 当前进程赢得单实例锁，成为唯一主实例；需在整个进程生命周期内持有此守卫。
    Primary(SingleInstanceGuard),
    /// 已有主实例在运行并已成功收到前置窗口唤醒请求，当前重复进程应立即安静退出。
    ActivatedExisting { primary_pid: u32 },
    /// 已有主实例持有锁，但在有界宽限内既未响应唤醒也未释放锁；调用方应记录告警并退出，避免双实例破坏数据。
    AlreadyRunningUnreachable,
}

/// 可跨线程克隆的单实例退出前信号句柄，供 GPUI 事件循环在执行 `cx.quit()` 前抢先标记 `ShuttingDown`。
#[derive(Clone, Debug)]
pub struct SingleInstanceShutdownHandle(Arc<ListenerSharedState>);

impl SingleInstanceShutdownHandle {
    /// 立即将单实例 IPC 状态机切换至 `ShuttingDown`，确保自重启新进程自动等待旧实例退出而绝不误判“已唤醒”。
    pub fn begin_shutdown(&self) {
        let mut guard = self
            .0
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = WakeupLifecycle::ShuttingDown;
    }
}

/// 主实例生命周期 RAII 守卫：持有内核级单实例锁与本机唤醒监听线程。
#[derive(Debug)]
pub struct SingleInstanceGuard {
    ipc_path: PathBuf,
    listen_addr: SocketAddr,
    token: String,
    state: Arc<ListenerSharedState>,
    listener_thread: Option<JoinHandle<()>>,
    // 必须位于结构体最末位（晚于监听线程与 `.ipc` 清理释放），确保退出交接无竞态。
    _os_lock: OsInstanceLock,
}

#[derive(Debug)]
struct ListenerSharedState {
    stop: AtomicBool,
    lifecycle: Mutex<WakeupLifecycle>,
}

/// 唤醒投递的显式单向状态机：由同一把互斥锁保护，杜绝退出瞬间误把唤醒缓冲当成“启动中”。
#[derive(Debug)]
enum WakeupLifecycle {
    Starting { pending_focus: bool },
    Ready(Sender<WindowCommand>),
    ShuttingDown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IpcEndpointRecord {
    pid: u32,
    port: u16,
    token: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WakeupAttempt {
    Activated { primary_pid: u32 },
    PrimaryShuttingDown,
    Unavailable,
}

impl SingleInstanceGuard {
    /// 以默认超时尝试获取指定数据目录的单实例锁；若已有实例运行则自动唤醒其主控制台窗口。
    pub fn acquire_or_activate(data_root: &Path) -> io::Result<SingleInstanceOutcome> {
        Self::acquire_or_activate_with_timeout(data_root, DEFAULT_ACQUIRE_TIMEOUT)
    }

    /// 以显式超时尝试获取指定数据目录的单实例锁（供生产入口与快速确定性集成测试复用）。
    pub fn acquire_or_activate_with_timeout(
        data_root: &Path,
        timeout: Duration,
    ) -> io::Result<SingleInstanceOutcome> {
        fs::create_dir_all(data_root)?;
        let scope_key = instance_scope_key(data_root);
        let ipc_path = data_root.join(IPC_FILE_NAME);
        let deadline = Instant::now() + timeout;

        loop {
            if let Some(os_lock) = try_acquire_os_lock(data_root, &scope_key)? {
                return Self::start_as_primary(os_lock, ipc_path)
                    .map(SingleInstanceOutcome::Primary);
            }

            match try_wake_existing_instance(&ipc_path) {
                WakeupAttempt::Activated { primary_pid } => {
                    return Ok(SingleInstanceOutcome::ActivatedExisting { primary_pid });
                }
                WakeupAttempt::PrimaryShuttingDown => {
                    if Instant::now() >= deadline {
                        return Ok(SingleInstanceOutcome::AlreadyRunningUnreachable);
                    }
                    thread::sleep(SHUTDOWN_RETRY_INTERVAL);
                }
                WakeupAttempt::Unavailable => {
                    if Instant::now() >= deadline {
                        return Ok(SingleInstanceOutcome::AlreadyRunningUnreachable);
                    }
                    thread::sleep(RETRY_INTERVAL);
                }
            }
        }
    }

    /// 绑定 GPUI 窗口命令通道，并立即回放启动阶段尚未就绪时缓冲的早期唤醒请求。
    pub fn attach_window_command_sender(&self, sender: Sender<WindowCommand>) {
        let should_focus = {
            let mut guard = self
                .state
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*guard {
                WakeupLifecycle::Starting { pending_focus } => {
                    let pending = *pending_focus;
                    *guard = WakeupLifecycle::Ready(sender.clone());
                    pending
                }
                WakeupLifecycle::Ready(_) => {
                    *guard = WakeupLifecycle::Ready(sender.clone());
                    false
                }
                WakeupLifecycle::ShuttingDown => false,
            }
        };
        if should_focus {
            let _ = sender.send(WindowCommand::FocusConsoleWindow);
        }
    }

    /// 标记主实例已离开事件循环并进入优雅回收阶段：此后收到合法令牌探测时回复 `SHUTTING_DOWN`，
    /// 让刚点击重启的新进程自动等待旧实例彻底收尾后无缝接管，而非误判已激活并消失。
    pub fn begin_shutdown(&self) {
        self.shutdown_handle().begin_shutdown();
    }

    /// 获取可传入窗口事件循环的轻量退出前信号句柄。
    pub fn shutdown_handle(&self) -> SingleInstanceShutdownHandle {
        SingleInstanceShutdownHandle(Arc::clone(&self.state))
    }

    /// 返回当前主实例本机唤醒监听端口（供诊断日志与集成测试校验）。
    pub fn listen_port(&self) -> u16 {
        self.listen_addr.port()
    }

    /// 作为唯一主实例启动本机回环唤醒监听并原子落盘 `.ipc` 端点记录。
    fn start_as_primary(os_lock: OsInstanceLock, ipc_path: PathBuf) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        let listen_addr = listener.local_addr()?;
        let token = generate_ipc_token()?;
        let record = IpcEndpointRecord {
            pid: std::process::id(),
            port: listen_addr.port(),
            token: token.clone(),
        };
        write_ipc_record_atomically(&ipc_path, &record)?;

        let state = Arc::new(ListenerSharedState {
            stop: AtomicBool::new(false),
            lifecycle: Mutex::new(WakeupLifecycle::Starting {
                pending_focus: false,
            }),
        });
        let thread_state = Arc::clone(&state);
        let expected_token = token.clone();
        let listener_thread = thread::Builder::new()
            .name("nndesk-single-instance".to_owned())
            .spawn(move || {
                run_wakeup_listener(listener, expected_token, thread_state);
            })?;

        Ok(Self {
            ipc_path,
            listen_addr,
            token,
            state,
            listener_thread: Some(listener_thread),
            _os_lock: os_lock,
        })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.state.stop.store(true, Ordering::SeqCst);

        // 发起一次极短本地自连以立即唤醒阻塞中的 `TcpListener::accept()`，零轮询延迟回收线程。
        let _ = TcpStream::connect_timeout(&self.listen_addr, Duration::from_millis(120));
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }

        // 仅当 `.ipc` 文件仍属于当前实例令牌时才清理，绝不误删继任实例刚写入的端点。
        if let Some(current) = read_ipc_record(&self.ipc_path)
            && current.token == self.token
        {
            let _ = fs::remove_file(&self.ipc_path);
        }
    }
}

/// 计算数据目录对应的规范化单实例作用域摘要（16 位小写十六进制 `blake3` 前缀）。
///
/// 设计约束：
/// - 若目录已存在则先 `canonicalize` 解析符号链接与相对段，并剥离 Windows `\\?\` 扩展前缀；
/// - Windows 路径大小写不敏感且分隔符可能混用，统一小写并规范分隔符，避免同目录算出两个不同锁名。
pub fn instance_scope_key(data_root: &Path) -> String {
    let canonical = fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf());
    let mut normalized = canonical.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        if let Some(stripped) = normalized.strip_prefix(r"\\?\UNC\") {
            normalized = format!(r"\\{stripped}");
        } else if let Some(stripped) = normalized.strip_prefix(r"\\?\") {
            normalized = stripped.to_owned();
        }
        normalized = normalized.replace('/', "\\").to_ascii_lowercase();
        while normalized.len() > 3 && normalized.ends_with('\\') {
            normalized.pop();
        }
    }
    #[cfg(not(windows))]
    {
        while normalized.len() > 1 && normalized.ends_with('/') {
            normalized.pop();
        }
    }

    let hash = blake3::hash(normalized.as_bytes()).to_hex();
    hash[..16].to_owned()
}

/// 生成 128-bit 加密随机十六进制令牌，隔离本机无关进程或跨站请求伪造唤醒消息。
fn generate_ipc_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| io::Error::other(format!("Failed to generate the wake-up token: {err}")))?;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// 原子写入 `<pid> <port> <token>\n` 至 `.ipc` 端点文件，防止并发次实例读到半截内容。
fn write_ipc_record_atomically(ipc_path: &Path, record: &IpcEndpointRecord) -> io::Result<()> {
    let file_name = ipc_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(IPC_FILE_NAME);
    let tmp_path =
        ipc_path.with_file_name(format!("{file_name}.tmp.{}.{}", record.pid, record.port));
    let payload = format!("{} {} {}\n", record.pid, record.port, record.token);

    let mut file = open_private_write_file(&tmp_path)?;
    file.write_all(payload.as_bytes())?;
    file.flush()?;
    drop(file);

    if fs::rename(&tmp_path, ipc_path).is_err() {
        let _ = fs::remove_file(ipc_path);
        if let Err(retry_err) = fs::rename(&tmp_path, ipc_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(retry_err);
        }
    }
    Ok(())
}

/// 读取并严格解析 `.ipc` 端点记录（格式异常或端口为 0 时返回 `None`）。
fn read_ipc_record(ipc_path: &Path) -> Option<IpcEndpointRecord> {
    let raw = fs::read_to_string(ipc_path).ok()?;
    let mut parts = raw.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let port = parts.next()?.parse::<u16>().ok()?;
    let token = parts.next()?.to_owned();
    if pid == 0 || port == 0 || token.len() < 16 || parts.next().is_some() {
        return None;
    }
    Some(IpcEndpointRecord { pid, port, token })
}

/// 主实例唤醒监听循环：必须先读完并校验请求令牌再回复，避免 Winsock 在接收缓冲非空时关闭连接触发 TCP RST 冲掉 `SHUTTING_DOWN`。
fn run_wakeup_listener(
    listener: TcpListener,
    expected_token: String,
    state: Arc<ListenerSharedState>,
) {
    for incoming in listener.incoming() {
        if state.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut stream) = incoming else {
            if state.stop.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        if state.stop.load(Ordering::SeqCst) {
            break;
        }

        let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

        let Some(line) = read_bounded_line(&stream) else {
            continue;
        };
        let Some(provided_token) = line.trim().strip_prefix(CMD_FOCUS_PREFIX) else {
            continue;
        };
        if !constant_time_eq(provided_token.as_bytes(), expected_token.as_bytes()) {
            warn!("Ignoring a local single instance wake-up request with an invalid token");
            continue;
        }

        let reply = if dispatch_focus_request(&state) {
            REPLY_OK
        } else {
            REPLY_SHUTTING_DOWN
        };
        let _ = writeln!(stream, "{reply}");
        let _ = stream.flush();
    }
}

/// 在单锁状态机内原子处理唤醒请求：返回 `true` 表示已投递或已缓冲，返回 `false` 表示主实例已进入退出阶段。
fn dispatch_focus_request(state: &ListenerSharedState) -> bool {
    let mut guard = state
        .lifecycle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match &mut *guard {
        WakeupLifecycle::Starting { pending_focus } => {
            *pending_focus = true;
            true
        }
        WakeupLifecycle::Ready(tx) => {
            if tx.send(WindowCommand::FocusConsoleWindow).is_ok() {
                true
            } else {
                // 若 GPUI 接收端已先于 `begin_shutdown()` 销毁，自动收敛至 `ShuttingDown`，绝不谎报 `OK`。
                *guard = WakeupLifecycle::ShuttingDown;
                false
            }
        }
        WakeupLifecycle::ShuttingDown => false,
    }
}

/// 次实例尝试连接已有主实例并请求前置其主控制台窗口。
fn try_wake_existing_instance(ipc_path: &Path) -> WakeupAttempt {
    let Some(record) = read_ipc_record(ipc_path) else {
        return WakeupAttempt::Unavailable;
    };
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), record.port);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, IPC_IO_TIMEOUT) else {
        return WakeupAttempt::Unavailable;
    };
    let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

    // Windows 下须在主实例调用 `SetForegroundWindow` 之前由当前刚启动的次实例交接前台激活权，
    // 否则系统前台锁会拦截后台主实例弹窗，仅闪烁任务栏图标而不真正前置。
    grant_foreground_activation_permission(record.pid);

    if writeln!(stream, "{CMD_FOCUS_PREFIX}{}", record.token).is_err() || stream.flush().is_err() {
        return WakeupAttempt::Unavailable;
    }

    match read_bounded_line(&stream).as_deref().map(str::trim) {
        Some(REPLY_OK) => {
            info!(
                primary_pid = record.pid,
                "Woke the running nnDesk main console window through the single instance local IPC"
            );
            WakeupAttempt::Activated {
                primary_pid: record.pid,
            }
        }
        Some(REPLY_SHUTTING_DOWN) => WakeupAttempt::PrimaryShuttingDown,
        _ => WakeupAttempt::Unavailable,
    }
}

/// 从 TCP 流安全读取不超过 `MAX_IPC_LINE_BYTES` 的单行文本，防止异常载荷耗尽内存。
fn read_bounded_line(stream: &TcpStream) -> Option<String> {
    let mut reader = BufReader::new(stream.take(MAX_IPC_LINE_BYTES as u64));
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).ok()?;
    (bytes > 0).then_some(line)
}

/// 常量时间字节串相等校验，避免唤醒令牌时序侧信道。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
