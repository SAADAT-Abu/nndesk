//! Linux Wayland native screen capturer and XDG Desktop Portal (`RemoteDesktop` + `ScreenCast`)
//! combined session manager.
//!
//! Key root-cause designs:
//! - pure Rust `zbus 5` drives D-Bus, fully removing the GLib/GIO and GStreamer dependencies;
//! - **subscribes to the `org.freedesktop.portal.Request::Response` signal before making the D-Bus
//!   method call**, eliminating lost responses from the race;
//! - in the combined session `persist_mode = 2` and `restore_token` are passed strictly to
//!   `RemoteDesktop.SelectDevices`
//!   (not `ScreenCast.SelectSources`), fixing the stubborn problem of the system authorization
//!   prompt popping up on every reconnect;
//! - a new `restore_token` is saved to disk immediately with the `XDG_SESSION_DESKTOP` suffix, and
//!   on `no_streams` the old token is cleared automatically and one retry made;
//! - the `OwnedFd` returned by `OpenPipeWireRemote` is handed to
//!   `linux_pipewire_dl::PipeWireDlStream` for GStreamer-free capture.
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
/// XDG ScreenCast `cursor_mode`: do not composite the cursor into the video.
pub const CURSOR_MODE_HIDDEN: u32 = 1;
/// XDG ScreenCast `cursor_mode`: bake the cursor into the video.
pub const CURSOR_MODE_EMBEDDED: u32 = 2;
const DEVICE_TYPE_KEYBOARD: u32 = 1;
const DEVICE_TYPE_POINTER: u32 = 2;

const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PORTAL_START_TIMEOUT: Duration = Duration::from_secs(60);

static REQUEST_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);
static ACTIVE_PORTAL_SESSION: OnceLock<Mutex<Option<Arc<WaylandPortalSharedSession>>>> =
    OnceLock::new();

/// Metadata of a single PipeWire display stream parsed from the Portal `Start` response.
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
    /// Converts to the application layer's generic `DisplayInfo`.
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

/// XDG Desktop Portal session handle shared by the capture side and `WaylandPortalInjector`.
#[derive(Debug)]
pub struct WaylandPortalSharedSession {
    pub conn: Connection,
    pub session_path: OwnedObjectPath,
    pub remote_desktop_enabled: bool,
    /// The cursor mode accepted by `SelectSources` and actually used by the current PipeWire
    /// stream.
    pub cursor_capture_mode: CursorCaptureMode,
    /// Snapshot of the Portal options and capabilities negotiated for this session, avoiding
    /// pointless rebuilds and repeated authorization.
    pub cursor_mode_option: u32,
    pub available_cursor_modes: u32,
    pub streams: Vec<WaylandPortalStreamInfo>,
    pub xdg_current_desktop: Option<String>,
    pub kwin_version: Option<String>,
}

/// Returns the currently active shared Portal session with `RemoteDesktop` enabled (for
/// `WaylandPortalInjector` to reuse the same session).
pub fn active_wayland_portal_session() -> Option<Arc<WaylandPortalSharedSession>> {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    lock.lock().ok().and_then(|guard| guard.clone())
}

/// Updates the process-wide registry of the active shared Portal session.
fn set_active_wayland_portal_session(session: Option<Arc<WaylandPortalSharedSession>>) {
    let lock = ACTIVE_PORTAL_SESSION.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = session;
    }
}

/// Only clears the active session belonging to the current instance, so during hot replacement the
/// old instance's Drop does not delete the new session's registration.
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

/// Confirmation result of the Portal cursor option and the domain layer's real mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortalCursorModeSelection {
    pub option: u32,
    pub capture_mode: CursorCaptureMode,
}

/// Chooses a cursor mode that can be honestly reported from the Portal capability bitmask; metadata
/// is not parsed at present, so it never pretends to be Separate.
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
        // When the property is missing or an old Portal does not advertise the bitmask, the
        // existing Embedded behaviour is kept; a SelectSources failure errors out directly.
        _ => embedded(),
    }
}

/// Wayland XDG Desktop Portal + dynamically loaded PipeWire native screen capturer.
pub struct WaylandPortalCapturer {
    rt: tokio::runtime::Runtime,
    shared_session: Arc<WaylandPortalSharedSession>,
    pw_stream: PipeWireDlStream,
    pool: FrameBufferPool,
    selected_idx: usize,
}

impl WaylandPortalCapturer {
    /// Creates a Portal session with the conservative default `Excluded` from the host media
    /// config.
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_cursor_mode(display_id, pool, CursorCaptureMode::Excluded)
    }

    /// Sets up the Portal session for the requested mode, querying the real capability bitmask
    /// before `SelectSources`.
    pub fn new_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        cursor_capture_mode: CursorCaptureMode,
    ) -> Result<Self, AppError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the Wayland Portal Tokio runtime: {err}"
                ))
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

    /// Returns the real cursor mode confirmed for the current Portal stream.
    pub fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.shared_session.cursor_capture_mode
    }

    /// The Portal allows `SelectSources` only once per session, so a hot change across modes must
    /// rebuild the capture and input sessions.
    /// The original session is kept here and an explicit error returned, avoiding silently
    /// disconnecting the existing `WaylandPortalInjector` or falsely reporting the mode as applied.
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
            "The Wayland Portal cursor mode can only be negotiated when creating the session; use the factory entry with a mode to rebuild the capturer and input injector together"
                .to_owned(),
        ))
    }

    /// Returns the underlying Portal session handle shared with `WaylandPortalInjector`.
    pub fn shared_session(&self) -> Arc<WaylandPortalSharedSession> {
        Arc::clone(&self.shared_session)
    }

    /// Returns the `DisplayInfo` corresponding to the current established stream list.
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

    /// Returns the Portal/PipeWire backend diagnostic short label.
    fn backend_label(&self) -> Option<&'static str> {
        Some("PipeWire")
    }

    /// Returns the real cursor mode confirmed by `SelectSources`.
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        WaylandPortalCapturer::cursor_capture_mode(self)
    }

    /// The same mode is confirmed directly; a cross-mode request explicitly requires a full rebuild
    /// without disconnecting the existing input session.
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

// === XDG Desktop Portal D-Bus combined handshake implementation ===

/// Queries ScreenCast's `AvailableCursorModes` bitmask; when an old Portal does not expose the
/// property the caller uses a compatible default.
async fn query_available_cursor_modes(conn: &Connection) -> Result<u32, AppError> {
    let query = async {
        let proxy = Proxy::new(conn, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SCREENCAST_IFACE)
            .await
            .map_err(|err| {
                AppError::Media(format!(
                    "Failed to create the ScreenCast property proxy: {err}"
                ))
            })?;
        proxy
            .get_property::<u32>("AvailableCursorModes")
            .await
            .map_err(|err| AppError::Media(format!("Failed to query AvailableCursorModes: {err}")))
    };
    tokio::time::timeout(PORTAL_CALL_TIMEOUT, query)
        .await
        .map_err(|_| {
            AppError::Timeout("Querying the Portal cursor capability timed out".to_owned())
        })?
}

/// Sets up the full Portal session, returning the shared handle and the PipeWire `OwnedFd`, with
/// built-in automatic disk clearing and retry for an invalid `restore_token`.
async fn establish_portal_session(
    requested_cursor_mode: CursorCaptureMode,
) -> Result<(Arc<WaylandPortalSharedSession>, OwnedFd), AppError> {
    let conn = Connection::session().await.map_err(|err| {
        AppError::Media(format!("Failed to connect to the D-Bus session bus: {err}"))
    })?;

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
        "The XDG Desktop Portal still cannot establish a valid screen capture session after retrying the restore token".to_owned(),
    ))
}

/// Tries to create a combined `RemoteDesktop` + `ScreenCast` session:
/// `persist_mode = 2` and `restore_token` are passed strictly into `RemoteDesktop.SelectDevices`.
async fn open_combined_remote_desktop_session(
    conn: &Connection,
    restore_token: Option<&str>,
    cursor_mode: u32,
) -> Result<OwnedObjectPath, AppError> {
    let session_token = next_unique_token("nndesk_rd_sess");
    let session_path = call_create_session(conn, REMOTE_DESKTOP_IFACE, &session_token).await?;

    // 1. RemoteDesktop.SelectDevices (carrying persist_mode = 2 and restore_token).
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

    // 2. ScreenCast.SelectSources (persist_mode/restore_token are not passed again in combined
    //    session mode).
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

/// When the compositor does not support `RemoteDesktop`, falls back to creating a pure `ScreenCast`
/// session, persisting the token in `SelectSources`.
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

/// Calls `CreateSession` and extracts `session_handle` from `Request::Response`.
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
        AppError::Media(format!(
            "The {interface}.CreateSession response is missing session_handle"
        ))
    })?;
    let handle_str = extract_string_from_owned_value(handle_val).ok_or_else(|| {
        AppError::Media(format!(
            "{interface}.CreateSession returned an invalid session_handle type"
        ))
    })?;
    OwnedObjectPath::try_from(handle_str).map_err(|err| {
        AppError::Media(format!(
            "Failed to parse the Portal session_handle object path: {err}"
        ))
    })
}

/// Calls `Start` to start the session, parsing the stream list and a possibly updated
/// `restore_token`.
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

/// Subscribes to `org.freedesktop.portal.Request::Response` before making the D-Bus call, fully
/// removing the signal race.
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
        .map_err(|err| AppError::Media(format!("Failed to build the D-Bus sender rule: {err}")))?
        .interface(PORTAL_REQUEST_IFACE)
        .map_err(|err| AppError::Media(format!("Failed to build the D-Bus interface rule: {err}")))?
        .member("Response")
        .map_err(|err| AppError::Media(format!("Failed to build the D-Bus member rule: {err}")))?
        .path(request_path.as_str())
        .map_err(|err| AppError::Media(format!("Failed to build the D-Bus path rule: {err}")))?
        .build();

    // Key ordering: the MatchRule subscription must complete before the method call is sent,
    // guaranteeing a zero race window.
    let mut signal_stream = MessageStream::for_match_rule(rule, conn, Some(4))
        .await
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to subscribe to the Portal Request::Response signal: {err}"
            ))
        })?;

    let reply = conn
        .call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(interface),
            method,
            &body,
        )
        .await
        .map_err(|err| AppError::Media(format!("Calling {interface}.{method} failed: {err}")))?;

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
                "Timed out waiting for the Portal Response of {interface}.{method} ({} seconds)",
                timeout.as_secs()
            ))
        })?
        .ok_or_else(|| {
            AppError::Media(format!(
                "The {interface}.{method} response signal stream closed early"
            ))
        })?
        .map_err(|err| {
            AppError::Media(format!(
                "Failed to read the {interface}.{method} response message: {err}"
            ))
        })?;

    let (response_code, results): (u32, HashMap<String, OwnedValue>) =
        response_msg.body().deserialize().map_err(|err| {
            AppError::Media(format!(
                "Failed to deserialize the {interface}.{method} response: {err}"
            ))
        })?;

    match response_code {
        0 => Ok(results),
        1 => Err(AppError::PermissionDenied(format!(
            "The user cancelled the {interface}.{method} authorization in the system dialog"
        ))),
        other => Err(AppError::Media(format!(
            "{interface}.{method} returned an abnormal status code: {other}"
        ))),
    }
}

/// Calls `ScreenCast.OpenPipeWireRemote` to get the PipeWire `OwnedFd` bound to the current Portal
/// session.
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
            AppError::Media(format!(
                "Calling ScreenCast.OpenPipeWireRemote failed: {err}"
            ))
        })?;

    let zfd: ZbusOwnedFd = reply.body().deserialize().map_err(|err| {
        AppError::Media(format!(
            "Failed to parse the fd returned by OpenPipeWireRemote: {err}"
        ))
    })?;
    Ok(OwnedFd::from(zfd))
}

/// Explicitly closes the Portal session, releasing the compositor-side recording state and remote
/// desktop control permission.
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
    .map_err(|err| AppError::Media(format!("Failed to close the Portal session: {err}")))?;
    Ok(())
}

/// Probes the version of the running KWin through `org.kde.KWin.supportInformation` (for scroll
/// multiplier adaptation).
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

// === Helper functions ===

/// Predicts the `Request` object path from the current D-Bus unique name and `handle_token` per the
/// XDG Portal spec.
fn build_predicted_request_path(conn: &Connection, handle_token: &str) -> Result<String, AppError> {
    let unique = conn.unique_name().ok_or_else(|| {
        AppError::Media("The D-Bus connection has no unique_name assigned yet".to_owned())
    })?;
    let sender = unique.as_str().trim_start_matches(':').replace('.', "_");
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
}

/// Generates a Portal token that increases monotonically within the process and is unlikely to
/// collide across processes.
fn next_unique_token(prefix: &str) -> String {
    let seq = REQUEST_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

/// Parses `streams: a(ua{sv})` from the `Start` response dictionary, sorting stably by display
/// coordinates `(pos_x, pos_y)`.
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

/// Parses the `(i32, i32)` struct for a given key from a D-Bus `a{sv}` dictionary (such as `size`
/// or `position`).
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

/// Extracts a string from an `OwnedValue` (compatible with `String` and `ObjectPath`).
fn extract_string_from_owned_value(val: &OwnedValue) -> Option<String> {
    if let Ok(s) = <&str>::try_from(val) {
        return Some(s.to_owned());
    }
    <&ObjectPath<'_>>::try_from(val)
        .ok()
        .map(|p| p.as_str().to_owned())
}

/// Resolves the on-disk path of this session's Portal `restore_token`, migrating the old unsuffixed
/// file smoothly on first upgrade.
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

/// Reads the saved `restore_token` from disk.
fn load_restore_token_from_disk(path: &std::path::Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Persists the new `restore_token` to disk with minimal `0o600` permissions.
fn save_restore_token_to_disk(path: &std::path::Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, token)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Chooses the target PipeWire stream index by display ID, falling back to stream 0 when there is
/// no match.
fn select_stream_index(streams: &[WaylandPortalStreamInfo], display_id: Option<u16>) -> usize {
    if let Some(id) = display_id
        && let Some(idx) = streams.iter().position(|s| s.display_id == id)
    {
        return idx;
    }
    0
}
