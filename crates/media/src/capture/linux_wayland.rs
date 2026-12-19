//! Linux Wayland 原生采屏器与 XDG Desktop Portal (`RemoteDesktop` + `ScreenCast`) 联合会话管理器。
//!
//! 关键治本设计：
//! - 纯 Rust `zbus 5` 驱动 D-Bus，彻底消除 GLib/GIO 与 GStreamer 依赖；
//! - **先订阅 `org.freedesktop.portal.Request::Response` 信号再发起 D-Bus 方法调用**，根除竞态丢响应；
//! - 联合会话中严格把 `persist_mode = 2` 与 `restore_token` 传给 `RemoteDesktop.SelectDevices`
//!   （而非 `ScreenCast.SelectSources`），根治重连反复弹系统授权框的顽疾；
//! - 收到新 `restore_token` 立即按 `XDG_SESSION_DESKTOP` 分后缀落盘，遇 `no_streams` 自动清理旧令牌并重试一次；
//! - 将 `OpenPipeWireRemote` 返回的 `OwnedFd` 交由 `linux_pipewire_dl::PipeWireDlStream` 零 GStreamer 采集。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    fs,
    future::poll_fn,
    os::fd::OwnedFd,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, DisplayInfo, ScreenCapturer},
};
use nndesk_domain::CursorCaptureMode;
use tracing::{debug, info, warn};
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    export::{futures_core::Stream, serde::Serialize},
    zvariant::{
        Array, Dict, ObjectPath, OwnedFd as ZbusOwnedFd, OwnedObjectPath, OwnedValue, Structure,
        Value,
    },
};

use crate::{
    capture::{
        linux_pipewire_dl::PipeWireDlStream,
        linux_session::{
            LinuxSessionEnv, PORTAL_PERSIST_UNTIL_REVOKED, PortalRecoveryAction,
            PortalRestoreTokenStateMachine, PortalStartOutcome, desktop_env_contains,
            legacy_portal_restore_token_path, portal_restore_token_path, resolve_portal_token_dir,
        },
    },
    frame_pool::FrameBufferPool,
};

const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";

const SOURCE_TYPE_MONITOR: u32 = 1;
/// XDG ScreenCast `cursor_mode`：不在视频中合成光标。
pub const CURSOR_MODE_HIDDEN: u32 = 1;
/// XDG ScreenCast `cursor_mode`：将光标烘焙进视频。
pub const CURSOR_MODE_EMBEDDED: u32 = 2;
const DEVICE_TYPE_KEYBOARD: u32 = 1;
const DEVICE_TYPE_POINTER: u32 = 2;

const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PORTAL_START_TIMEOUT: Duration = Duration::from_secs(60);

static REQUEST_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);
static ACTIVE_PORTAL_SESSION: OnceLock<Mutex<Option<Arc<WaylandPortalSharedSession>>>> =
    OnceLock::new();

/// Portal `Start` 响应中解析出的单个 PipeWire 显示器流元数据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WaylandPortalStreamInfo {
    pub display_id: u16,
    pub pipewire_node_id: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub name: String,
}

impl WaylandPortalStreamInfo {
    /// 转换为应用层通用的 `DisplayInfo`。
    pub fn to_display_info(&self, is_primary: bool) -> DisplayInfo {
        DisplayInfo {
            id: self.display_id,
            name: self.name.clone(),
            model_name: crate::capture::normalize_monitor_model_name(&self.name),
            width: self.logical_width,
            height: self.logical_height,
            refresh_hz: 60,
            x: self.pos_x,
            y: self.pos_y,
            is_primary,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }
    }
}

/// 采屏端与 `WaylandPortalInjector` 共享的 XDG Desktop Portal 会话句柄。
#[derive(Debug)]
pub struct WaylandPortalSharedSession {
    pub conn: Connection,
    pub session_path: OwnedObjectPath,
    pub remote_desktop_enabled: bool,
    /// `SelectSources` 已接受且当前 PipeWire 流实际使用的光标形态。
    pub cursor_capture_mode: CursorCaptureMode,
    /// 本次会话协商时使用的 Portal 选项与能力快照，避免无效重建和重复授权。
    pub cursor_mode_option: u32,
    pub available_cursor_modes: u32,
    pub streams: Vec<WaylandPortalStreamInfo>,
    pub xdg_current_desktop: Option<String>,
    pub kwin_version: Option<String>,
}

/// 返回当前活跃且启用了 `RemoteDesktop` 的共享 Portal 会话（供 `WaylandPortalInjector` 复用同一会话）。
pub fn active_wayland_portal_session() -> Option<Arc<WaylandPortalSharedSession>> {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    lock.lock().ok().and_then(|guard| guard.clone())
}

/// 更新进程内活跃的共享 Portal 会话注册表。
fn set_active_wayland_portal_session(session: Option<Arc<WaylandPortalSharedSession>>) {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = session;
    }
}

/// 只清理属于当前实例的活跃会话，避免热替换时旧实例 Drop 误删新会话注册。
fn clear_active_wayland_portal_session(session: &Arc<WaylandPortalSharedSession>) {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock()
        && guard
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, session))
    {
        *guard = None;
    }
}

/// Portal 光标选项与领域层真实形态的确认结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortalCursorModeSelection {
    pub option: u32,
    pub capture_mode: CursorCaptureMode,
}

/// 根据 Portal 能力位掩码选择可诚实报告的光标形态；当前不解析 metadata，因此绝不伪装 Separate。
pub fn resolve_portal_cursor_mode(
    requested: CursorCaptureMode,
    available_modes: u32,
) -> PortalCursorModeSelection {
    let hidden = || PortalCursorModeSelection {
        option: CURSOR_MODE_HIDDEN,
        capture_mode: CursorCaptureMode::Excluded,
    };
    let embedded = || PortalCursorModeSelection {
        option: CURSOR_MODE_EMBEDDED,
        capture_mode: CursorCaptureMode::Embedded,
    };
    match requested {
        CursorCaptureMode::Excluded if available_modes & CURSOR_MODE_HIDDEN != 0 => hidden(),
        CursorCaptureMode::Embedded if available_modes & CURSOR_MODE_EMBEDDED != 0 => embedded(),
        _ if available_modes & CURSOR_MODE_EMBEDDED != 0 => embedded(),
        _ if available_modes & CURSOR_MODE_HIDDEN != 0 => hidden(),
        // 属性缺失或旧 Portal 未通告位掩码时沿用既有 Embedded 行为；SelectSources 失败会直接报错。
        _ => embedded(),
    }
}

/// Wayland XDG Desktop Portal + 动态加载 PipeWire 原生屏幕采集器。
pub struct WaylandPortalCapturer {
    rt: tokio::runtime::Runtime,
    shared_session: Arc<WaylandPortalSharedSession>,
    pw_stream: PipeWireDlStream,
    pool: FrameBufferPool,
    selected_idx: usize,
}

impl WaylandPortalCapturer {
    /// 按宿主媒体配置的保守默认值 `Excluded` 创建 Portal 会话。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_cursor_mode(display_id, pool, CursorCaptureMode::Excluded)
    }

    /// 按请求形态建立 Portal 会话，并在 `SelectSources` 前查询真实能力位掩码。
    pub fn new_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        cursor_capture_mode: CursorCaptureMode,
    ) -> Result<Self, AppError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                AppError::Media(format!("创建 Wayland Portal Tokio 运行时失败：{err}"))
            })?;

        let (shared_session, pipewire_fd) =
            rt.block_on(establish_portal_session(cursor_capture_mode))?;
        let selected_idx = select_stream_index(&shared_session.streams, display_id);
        let stream_info = &shared_session.streams[selected_idx];

        let pw_stream = PipeWireDlStream::connect(
            pipewire_fd,
            stream_info.pipewire_node_id,
            stream_info.display_id,
            stream_info.logical_width,
            stream_info.logical_height,
            pool.clone(),
        )?;

        if shared_session.remote_desktop_enabled {
            set_active_wayland_portal_session(Some(Arc::clone(&shared_session)));
        }

        info!(
            stream_count = shared_session.streams.len(),
            selected_node = stream_info.pipewire_node_id,
            remote_desktop = shared_session.remote_desktop_enabled,
            "Linux Wayland Portal + PipeWire 屏幕采集器已就绪"
        );

        Ok(Self {
            rt,
            shared_session,
            pw_stream,
            pool,
            selected_idx,
        })
    }

    /// 返回当前 Portal 流已确认的真实光标形态。
    pub fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.shared_session.cursor_capture_mode
    }

    /// Portal 的 `SelectSources` 每会话仅允许一次，因此跨模式热改必须重建采集与输入会话。
    /// 此处保留原会话并明确报错，避免静默断开既有 `WaylandPortalInjector` 或谎报模式已生效。
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let selection =
            resolve_portal_cursor_mode(mode, self.shared_session.available_cursor_modes);
        if selection.option == self.shared_session.cursor_mode_option
            && selection.capture_mode == self.cursor_capture_mode()
        {
            return Ok(selection.capture_mode);
        }
        Err(AppError::InvalidState(
            "Wayland Portal 光标形态仅可在创建会话时协商；请使用带模式的工厂入口同步重建采集器与输入注入器"
                .to_owned(),
        ))
    }

    /// 返回与 `WaylandPortalInjector` 共享的底层 Portal 会话句柄。
    pub fn shared_session(&self) -> Arc<WaylandPortalSharedSession> {
        Arc::clone(&self.shared_session)
    }

    /// 返回当前已建立流列表对应的 `DisplayInfo`。
    fn build_display_infos(&self) -> Vec<DisplayInfo> {
        self.shared_session
            .streams
            .iter()
            .enumerate()
            .map(|(idx, s)| s.to_display_info(idx == 0))
            .collect()
    }
}

impl ScreenCapturer for WaylandPortalCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(self.build_display_infos())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        let new_idx = select_stream_index(&self.shared_session.streams, Some(display_id));
        if new_idx == self.selected_idx {
            return Ok(());
        }
        let target = &self.shared_session.streams[new_idx];
        let fd = self.rt.block_on(open_pipewire_remote_fd(
            &self.shared_session.conn,
            &self.shared_session.session_path,
        ))?;
        let next_stream = PipeWireDlStream::connect(
            fd,
            target.pipewire_node_id,
            target.display_id,
            target.logical_width,
            target.logical_height,
            self.pool.clone(),
        )?;
        self.pw_stream = next_stream;
        self.selected_idx = new_idx;
        Ok(())
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.pw_stream.capture_next(timeout_ms)
    }

    /// 返回 Portal/PipeWire 后端诊断短标签。
    fn backend_label(&self) -> Option<&'static str> {
        Some("PipeWire")
    }

    /// 返回 `SelectSources` 已确认的真实光标形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        WaylandPortalCapturer::cursor_capture_mode(self)
    }

    /// 同模式直接确认；跨模式请求明确要求整组重建，不断开既有输入会话。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        WaylandPortalCapturer::set_cursor_capture_mode(self, mode)
    }
}

impl Drop for WaylandPortalCapturer {
    fn drop(&mut self) {
        if self.shared_session.remote_desktop_enabled {
            clear_active_wayland_portal_session(&self.shared_session);
        }
        let conn = self.shared_session.conn.clone();
        let path = self.shared_session.session_path.clone();
        self.rt.block_on(async move {
            let _ = close_portal_session(&conn, &path).await;
        });
    }
}

// === XDG Desktop Portal D-Bus 联合握手实现 ===

/// 查询 ScreenCast 的 `AvailableCursorModes` 位掩码；旧 Portal 不暴露该属性时由调用方采用兼容默认值。
async fn query_available_cursor_modes(conn: &Connection) -> Result<u32, AppError> {
    let query = async {
        let proxy = Proxy::new(conn, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SCREENCAST_IFACE)
            .await
            .map_err(|err| AppError::Media(format!("创建 ScreenCast 属性代理失败：{err}")))?;
        proxy
            .get_property::<u32>("AvailableCursorModes")
            .await
            .map_err(|err| AppError::Media(format!("查询 AvailableCursorModes 失败：{err}")))
    };
    tokio::time::timeout(PORTAL_CALL_TIMEOUT, query)
        .await
        .map_err(|_| AppError::Timeout("查询 Portal 光标能力超时".to_owned()))?
}

/// 建立完整 Portal 会话并返回共享句柄与 PipeWire `OwnedFd`，内置失效 `restore_token` 自动清盘重试。
async fn establish_portal_session(
    requested_cursor_mode: CursorCaptureMode,
) -> Result<(Arc<WaylandPortalSharedSession>, OwnedFd), AppError> {
    let conn = Connection::session()
        .await
        .map_err(|err| AppError::Media(format!("连接 D-Bus Session 总线失败：{err}")))?;

    let env = LinuxSessionEnv::from_process();
    let token_path = resolve_token_file_path(&env);
    let initial_token = token_path.as_deref().and_then(load_restore_token_from_disk);
    let mut token_sm = PortalRestoreTokenStateMachine::new(initial_token);

    let kwin_version = if desktop_env_contains(env.xdg_current_desktop.as_deref(), "KDE") {
        query_kwin_version(&conn).await
    } else {
        None
    };
    let available_cursor_modes = match query_available_cursor_modes(&conn).await {
        Ok(modes) => modes,
        Err(err) => {
            warn!("读取 Portal 光标能力失败，按既有 Embedded 兼容路径协商：{err}");
            CURSOR_MODE_EMBEDDED
        }
    };
    let cursor_selection =
        resolve_portal_cursor_mode(requested_cursor_mode, available_cursor_modes);

    for attempt in 0..2 {
        let token_for_attempt = token_sm.current_token().map(str::to_owned);
        let (session_path, remote_desktop_enabled) = match open_combined_remote_desktop_session(
            &conn,
            token_for_attempt.as_deref(),
            cursor_selection.option,
        )
        .await
        {
            Ok(path) => (path, true),
            Err(err) => {
                warn!("RemoteDesktop 联合会话创建失败，回退至纯 ScreenCast 会话：{err}");
                let path = open_screencast_only_session(
                    &conn,
                    token_for_attempt.as_deref(),
                    cursor_selection.option,
                )
                .await?;
                (path, false)
            }
        };

        let start_iface = if remote_desktop_enabled {
            REMOTE_DESKTOP_IFACE
        } else {
            SCREENCAST_IFACE
        };

        let (outcome, streams) = start_portal_session(&conn, start_iface, &session_path).await;
        match token_sm.on_start_outcome(outcome) {
            PortalRecoveryAction::Ready { persist_token } => {
                if let Some(new_tok) = persist_token
                    && let Some(path) = token_path.as_deref()
                {
                    if let Err(err) = save_restore_token_to_disk(path, &new_tok) {
                        warn!(
                            path = %path.display(),
                            "保存 Portal restore_token 到磁盘失败：{err}"
                        );
                    } else {
                        info!(path = %path.display(), "已持久化最新 Portal restore_token");
                    }
                }
                let pw_fd = open_pipewire_remote_fd(&conn, &session_path).await?;
                let shared = Arc::new(WaylandPortalSharedSession {
                    conn,
                    session_path,
                    remote_desktop_enabled,
                    cursor_capture_mode: cursor_selection.capture_mode,
                    cursor_mode_option: cursor_selection.option,
                    available_cursor_modes,
                    streams,
                    xdg_current_desktop: env.xdg_current_desktop,
                    kwin_version,
                });
                return Ok((shared, pw_fd));
            }
            PortalRecoveryAction::ClearTokenAndRetryOnce => {
                warn!(
                    attempt,
                    "Portal 使用旧 restore_token 返回空流（no_streams），自动清除旧令牌并无令牌重试一次"
                );
                if let Some(path) = token_path.as_deref() {
                    let _ = fs::remove_file(path);
                }
                let _ = close_portal_session(&conn, &session_path).await;
                continue;
            }
            PortalRecoveryAction::Abort(reason) => {
                let _ = close_portal_session(&conn, &session_path).await;
                return Err(AppError::Media(reason));
            }
        }
    }

    Err(AppError::Media(
        "XDG Desktop Portal 恢复令牌重试后仍无法建立有效采屏会话".to_owned(),
    ))
}

/// 尝试创建 `RemoteDesktop` + `ScreenCast` 联合会话：
/// `persist_mode = 2` 与 `restore_token` 严格传入 `RemoteDesktop.SelectDevices`。
async fn open_combined_remote_desktop_session(
    conn: &Connection,
    restore_token: Option<&str>,
    cursor_mode: u32,
) -> Result<OwnedObjectPath, AppError> {
    let session_token = next_unique_token("nndesk_rd_sess");
    let session_path = call_create_session(conn, REMOTE_DESKTOP_IFACE, &session_token).await?;

    // 1. RemoteDesktop.SelectDevices（携带 persist_mode = 2 与 restore_token）。
    let dev_token = next_unique_token("nndesk_rd_dev");
    let mut dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
    dev_opts.insert("handle_token", Value::from(dev_token.as_str()));
    dev_opts.insert(
        "types",
        Value::from(DEVICE_TYPE_KEYBOARD | DEVICE_TYPE_POINTER),
    );
    dev_opts.insert("persist_mode", Value::from(PORTAL_PERSIST_UNTIL_REVOKED));
    if let Some(tok) = restore_token {
        dev_opts.insert("restore_token", Value::from(tok));
    }
    if let Err(err) = call_portal_request(
        conn,
        REMOTE_DESKTOP_IFACE,
        "SelectDevices",
        &dev_token,
        (&session_path, dev_opts),
        PORTAL_CALL_TIMEOUT,
    )
    .await
    {
        let _ = close_portal_session(conn, &session_path).await;
        return Err(err);
    }

    // 2. ScreenCast.SelectSources（联合会话模式下不重复传 persist_mode/restore_token）。
    let src_token = next_unique_token("nndesk_sc_src");
    let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
    src_opts.insert("handle_token", Value::from(src_token.as_str()));
    src_opts.insert("types", Value::from(SOURCE_TYPE_MONITOR));
    src_opts.insert("cursor_mode", Value::from(cursor_mode));
    src_opts.insert("multiple", Value::from(true));
    if let Err(err) = call_portal_request(
        conn,
        SCREENCAST_IFACE,
        "SelectSources",
        &src_token,
        (&session_path, src_opts),
        PORTAL_CALL_TIMEOUT,
    )
    .await
    {
        let _ = close_portal_session(conn, &session_path).await;
        return Err(err);
    }

    Ok(session_path)
}

/// 当合成器不支持 `RemoteDesktop` 时回退创建纯 `ScreenCast` 会话，并在 `SelectSources` 中持久化令牌。
async fn open_screencast_only_session(
    conn: &Connection,
    restore_token: Option<&str>,
    cursor_mode: u32,
) -> Result<OwnedObjectPath, AppError> {
    let session_token = next_unique_token("nndesk_sc_sess");
    let session_path = call_create_session(conn, SCREENCAST_IFACE, &session_token).await?;

    let src_token = next_unique_token("nndesk_sc_only_src");
    let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
    src_opts.insert("handle_token", Value::from(src_token.as_str()));
    src_opts.insert("types", Value::from(SOURCE_TYPE_MONITOR));
    src_opts.insert("cursor_mode", Value::from(cursor_mode));
    src_opts.insert("multiple", Value::from(true));
    src_opts.insert("persist_mode", Value::from(PORTAL_PERSIST_UNTIL_REVOKED));
    if let Some(tok) = restore_token {
        src_opts.insert("restore_token", Value::from(tok));
    }

    if let Err(err) = call_portal_request(
        conn,
        SCREENCAST_IFACE,
        "SelectSources",
        &src_token,
        (&session_path, src_opts),
        PORTAL_CALL_TIMEOUT,
    )
    .await
    {
        let _ = close_portal_session(conn, &session_path).await;
        return Err(err);
    }
    Ok(session_path)
}

/// 调用 `CreateSession` 并从 `Request::Response` 中提取 `session_handle`。
async fn call_create_session(
    conn: &Connection,
    interface: &str,
    session_token: &str,
) -> Result<OwnedObjectPath, AppError> {
    let req_token = next_unique_token("nndesk_create");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(req_token.as_str()));
    opts.insert("session_handle_token", Value::from(session_token));

    let results = call_portal_request(
        conn,
        interface,
        "CreateSession",
        &req_token,
        (opts,),
        PORTAL_CALL_TIMEOUT,
    )
    .await?;

    let handle_val = results.get("session_handle").ok_or_else(|| {
        AppError::Media(format!("{interface}.CreateSession 响应缺少 session_handle"))
    })?;
    let handle_str = extract_string_from_owned_value(handle_val).ok_or_else(|| {
        AppError::Media(format!(
            "{interface}.CreateSession 返回非法 session_handle 类型"
        ))
    })?;
    OwnedObjectPath::try_from(handle_str)
        .map_err(|err| AppError::Media(format!("解析 Portal session_handle 对象路径失败：{err}")))
}

/// 调用 `Start` 启动会话，解析流列表与可能更新的 `restore_token`。
async fn start_portal_session(
    conn: &Connection,
    interface: &str,
    session_path: &OwnedObjectPath,
) -> (PortalStartOutcome, Vec<WaylandPortalStreamInfo>) {
    let req_token = next_unique_token("nndesk_start");
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("handle_token", Value::from(req_token.as_str()));

    let results = match call_portal_request(
        conn,
        interface,
        "Start",
        &req_token,
        (session_path, "", opts),
        PORTAL_START_TIMEOUT,
    )
    .await
    {
        Ok(dict) => dict,
        Err(err) => return (PortalStartOutcome::Failed(err.to_string()), Vec::new()),
    };

    let streams = parse_portal_streams(&results);
    if streams.is_empty() {
        return (PortalStartOutcome::NoStreams, Vec::new());
    }

    let new_token = results
        .get("restore_token")
        .and_then(extract_string_from_owned_value);
    (PortalStartOutcome::Success { new_token }, streams)
}

/// 先订阅 `org.freedesktop.portal.Request::Response` 再发起 D-Bus 调用，彻底消除信号竞态。
async fn call_portal_request<B>(
    conn: &Connection,
    interface: &str,
    method: &str,
    handle_token: &str,
    body: B,
    timeout: Duration,
) -> Result<HashMap<String, OwnedValue>, AppError>
where
    B: Serialize + zbus::zvariant::DynamicType,
{
    let request_path = build_predicted_request_path(conn, handle_token)?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL_BUS_NAME)
        .map_err(|err| AppError::Media(format!("构造 D-Bus sender 规则失败：{err}")))?
        .interface(PORTAL_REQUEST_IFACE)
        .map_err(|err| AppError::Media(format!("构造 D-Bus interface 规则失败：{err}")))?
        .member("Response")
        .map_err(|err| AppError::Media(format!("构造 D-Bus member 规则失败：{err}")))?
        .path(request_path.as_str())
        .map_err(|err| AppError::Media(format!("构造 D-Bus path 规则失败：{err}")))?
        .build();

    // 关键顺序：必须在发出方法调用之前完成 MatchRule 订阅，确保零竞态窗口。
    let mut signal_stream = MessageStream::for_match_rule(rule, conn, Some(4))
        .await
        .map_err(|err| AppError::Media(format!("订阅 Portal Request::Response 信号失败：{err}")))?;

    let reply = conn
        .call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(interface),
            method,
            &body,
        )
        .await
        .map_err(|err| AppError::Media(format!("调用 {interface}.{method} 失败：{err}")))?;

    if let Ok(actual_path) = reply.body().deserialize::<OwnedObjectPath>()
        && actual_path.as_str() != request_path
    {
        debug!(
            predicted = request_path,
            actual = actual_path.as_str(),
            "Portal 返回的 Request 路径与预测值不同"
        );
    }

    let next_signal = poll_fn(|cx| Pin::new(&mut signal_stream).poll_next(cx));
    let response_msg = tokio::time::timeout(timeout, next_signal)
        .await
        .map_err(|_| {
            AppError::Media(format!(
                "等待 {interface}.{method} 的 Portal Response 超时（{} 秒）",
                timeout.as_secs()
            ))
        })?
        .ok_or_else(|| AppError::Media(format!("{interface}.{method} 响应信号流提前关闭")))?
        .map_err(|err| AppError::Media(format!("读取 {interface}.{method} 响应消息失败：{err}")))?;

    let (response_code, results): (u32, HashMap<String, OwnedValue>) = response_msg
        .body()
        .deserialize()
        .map_err(|err| AppError::Media(format!("反序列化 {interface}.{method} 响应失败：{err}")))?;

    match response_code {
        0 => Ok(results),
        1 => Err(AppError::PermissionDenied(format!(
            "用户在系统弹窗中取消了 {interface}.{method} 授权"
        ))),
        other => Err(AppError::Media(format!(
            "{interface}.{method} 返回异常状态码：{other}"
        ))),
    }
}

/// 调用 `ScreenCast.OpenPipeWireRemote` 获取与当前 Portal 会话绑定的 PipeWire `OwnedFd`。
async fn open_pipewire_remote_fd(
    conn: &Connection,
    session_path: &OwnedObjectPath,
) -> Result<OwnedFd, AppError> {
    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(SCREENCAST_IFACE),
            "OpenPipeWireRemote",
            &(session_path, empty_opts),
        )
        .await
        .map_err(|err| {
            AppError::Media(format!("调用 ScreenCast.OpenPipeWireRemote 失败：{err}"))
        })?;

    let zfd: ZbusOwnedFd = reply
        .body()
        .deserialize()
        .map_err(|err| AppError::Media(format!("解析 OpenPipeWireRemote 返回 fd 失败：{err}")))?;
    Ok(OwnedFd::from(zfd))
}

/// 显式关闭 Portal 会话，释放合成器侧录制状态与远程桌面控制权限。
async fn close_portal_session(
    conn: &Connection,
    session_path: &OwnedObjectPath,
) -> Result<(), AppError> {
    conn.call_method(
        Some(PORTAL_BUS_NAME),
        session_path.as_str(),
        Some(PORTAL_SESSION_IFACE),
        "Close",
        &(),
    )
    .await
    .map_err(|err| AppError::Media(format!("关闭 Portal 会话失败：{err}")))?;
    Ok(())
}

/// 通过 `org.kde.KWin.supportInformation` 探测当前运行中的 KWin 版本号（供滚轮倍率适配）。
async fn query_kwin_version(conn: &Connection) -> Option<String> {
    let reply = tokio::time::timeout(
        Duration::from_secs(2),
        conn.call_method(
            Some("org.kde.KWin"),
            "/KWin",
            Some("org.kde.KWin"),
            "supportInformation",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let info: String = reply.body().deserialize().ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("KWin version:"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

// === 辅助工具函数 ===

/// 按 XDG Portal 规范由当前 D-Bus 唯一名和 `handle_token` 预测 `Request` 对象路径。
fn build_predicted_request_path(conn: &Connection, handle_token: &str) -> Result<String, AppError> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| AppError::Media("D-Bus 连接尚未分配 unique_name".to_owned()))?;
    let sender = unique.as_str().trim_start_matches(':').replace('.', "_");
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
}

/// 生成进程内单调递增且跨进程不易碰撞的 Portal token。
fn next_unique_token(prefix: &str) -> String {
    let seq = REQUEST_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

/// 从 `Start` 响应字典解析 `streams: a(ua{sv})` 并按显示器坐标 `(pos_x, pos_y)` 稳定排序。
fn parse_portal_streams(results: &HashMap<String, OwnedValue>) -> Vec<WaylandPortalStreamInfo> {
    let Some(raw_streams) = results.get("streams") else {
        return Vec::new();
    };
    let Ok(arr) = <&Array<'_>>::try_from(raw_streams) else {
        return Vec::new();
    };

    let mut streams = Vec::with_capacity(arr.len());
    for elem in arr.iter() {
        let Ok(entry_struct) = <&Structure<'_>>::try_from(elem) else {
            continue;
        };
        let fields = entry_struct.fields();
        if fields.len() < 2 {
            continue;
        }
        let Ok(node_id) = u32::try_from(&fields[0]) else {
            continue;
        };
        let props_dict = <&Dict<'_, '_>>::try_from(&fields[1]).ok();
        let (width, height) = props_dict
            .and_then(|d| extract_i32_pair_from_dict(d, "size"))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .map(|(w, h)| (w as u32, h as u32))
            .unwrap_or((1920, 1080));
        let (pos_x, pos_y) = props_dict
            .and_then(|d| extract_i32_pair_from_dict(d, "position"))
            .unwrap_or((0, 0));
        let name = format!("Wayland-PW-{node_id} ({width}x{height})");
        streams.push(WaylandPortalStreamInfo {
            display_id: 0,
            pipewire_node_id: node_id,
            logical_width: width,
            logical_height: height,
            pos_x,
            pos_y,
            name,
        });
    }

    streams.sort_by(|a, b| a.pos_x.cmp(&b.pos_x).then_with(|| a.pos_y.cmp(&b.pos_y)));
    for (idx, item) in streams.iter_mut().enumerate() {
        item.display_id = u16::try_from(idx).unwrap_or(u16::MAX);
    }
    streams
}

/// 从 D-Bus `a{sv}` 字典中解析指定键对应的 `(i32, i32)` 结构（如 `size` 或 `position`）。
fn extract_i32_pair_from_dict(dict: &Dict<'_, '_>, target_key: &str) -> Option<(i32, i32)> {
    for (k, v) in dict.iter() {
        let Ok(key_str) = <&str>::try_from(k) else {
            continue;
        };
        if key_str != target_key {
            continue;
        }
        let inner = match v {
            Value::Value(boxed) => boxed.as_ref(),
            other => other,
        };
        if let Value::Structure(pair) = inner {
            let fields = pair.fields();
            if fields.len() >= 2 {
                let first = i32::try_from(&fields[0]).ok()?;
                let second = i32::try_from(&fields[1]).ok()?;
                return Some((first, second));
            }
        }
    }
    None
}

/// 从 `OwnedValue` 提取字符串（兼容 `String` 与 `ObjectPath`）。
fn extract_string_from_owned_value(val: &OwnedValue) -> Option<String> {
    if let Ok(s) = <&str>::try_from(val) {
        return Some(s.to_owned());
    }
    <&ObjectPath<'_>>::try_from(val)
        .ok()
        .map(|p| p.as_str().to_owned())
}

/// 解析本会话对应的 Portal `restore_token` 落盘路径，并在首次升级时平滑迁移旧版无后缀文件。
fn resolve_token_file_path(env: &LinuxSessionEnv) -> Option<PathBuf> {
    let xdg_data_home = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    let base_dir = resolve_portal_token_dir(xdg_data_home.as_deref(), home.as_deref())?;
    let suffixed = portal_restore_token_path(&base_dir, env.xdg_session_desktop.as_deref());
    let legacy = legacy_portal_restore_token_path(&base_dir);
    if !suffixed.exists() && legacy.exists() {
        let _ = fs::rename(&legacy, &suffixed);
    }
    Some(suffixed)
}

/// 从磁盘读取保存的 `restore_token`。
fn load_restore_token_from_disk(path: &std::path::Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// 将新 `restore_token` 以 `0o600` 最小权限持久化到磁盘。
fn save_restore_token_to_disk(path: &std::path::Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, token)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// 按显示器 ID 选择目标 PipeWire 流索引，未命中时回退第 0 个流。
fn select_stream_index(streams: &[WaylandPortalStreamInfo], display_id: Option<u16>) -> usize {
    if let Some(id) = display_id
        && let Some(idx) = streams.iter().position(|s| s.display_id == id)
    {
        return idx;
    }
    0
}
