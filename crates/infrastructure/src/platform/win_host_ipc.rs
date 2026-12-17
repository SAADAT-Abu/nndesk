//! Windows 系统服务被控端（`nndesk-host --worker`）与交互桌面端（`nnDesk.exe`）之间的极简控制面 IPC。
//!
//! 设计约束：
//! - 传输介质采用 Windows 命名管道 `\\.\pipe\nndesk-host-ctrl-v1` + 4 字节小端长度前缀 JSON 帧（单帧上限 256 KiB）；
//! - 严格只依赖 `nndesk-domain` 与 `nndesk-application` 端口类型，不引入 `nndesk-protocol` 以遵守 DDD 依赖边界；
//! - Win32 管道安全描述符、`FILE_FLAG_FIRST_PIPE_INSTANCE` 防抢注与双向进程令牌核验拆离至 `win_host_ipc_win.rs`。
//!
//! @author kongweiguang

#[cfg(windows)]
#[path = "win_host_ipc_win.rs"]
mod win_impl;

#[cfg(windows)]
pub use win_impl::{
    create_host_control_pipe_server, verify_host_control_pipe_client,
    verify_host_control_pipe_server,
};

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use nndesk_application::ports::transport::RelayPolicy;
use nndesk_domain::{AccessMode, AccessPolicy, DeviceOs, EndpointIdentity, SessionId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::InfraError;

/// Windows 系统服务被控端默认控制面命名管道路径。
pub const HOST_CONTROL_PIPE_NAME: &str = r"\\.\pipe\nndesk-host-ctrl-v1";

/// 控制面命名管道内核 DACL：仅放行 LocalSystem (`SY`)、本机管理员 (`BA`) 与本地交互会话 (`IU`)。
pub const HOST_CONTROL_PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)";

/// 单条控制面 JSON 帧的最大安全字节上限（256 KiB），防止畸形长度前缀触发 OOM。
pub const MAX_HOST_CONTROL_IPC_FRAME_BYTES: usize = 256 * 1024;

/// 远程协助鉴权模式跨进程 DTO，映射应用层 `AssistAuthMode`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAssistAuthModeDto {
    PinOnly,
    UnattendedOnly,
    Both,
}

/// 正在远控本机系统服务的入站主控端会话快照 DTO。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostIncomingControllerDto {
    pub session_id: SessionId,
    pub peer_endpoint: EndpointIdentity,
    pub client_name: String,
    pub client_os: DeviceOs,
    pub access_mode: AccessMode,
    pub same_account: bool,
    pub connected_secs: u64,
}

/// 系统服务被控端硬件编解码运行态跨进程分类，与媒体层护盾状态一一对应但零跨 crate 依赖。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostHardwareCodecModeDto {
    Active,
    SoftwareOnlyNoHardware,
    DisabledByUser,
    DisabledByEnvOrCli,
    DriverFaultFallback,
    ProbeUnavailable,
}

/// 系统服务被控端权威硬件编解码状态只读 DTO，供桌面端合并呈现并识别服务侧故障。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostHardwareCodecDto {
    pub mode: HostHardwareCodecModeDto,
    /// 用户持久化的「硬件编解码加速」开关偏好（来自服务侧 `host_runtime_prefs.json`）。
    pub user_enabled: bool,
    /// 服务侧当前是否实际允许并已启用硬件编码器（已叠加配置禁用、用户关闭与驱动熔断）。
    pub hw_encoder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_code_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_recorded_at_unix: Option<u64>,
    #[serde(default)]
    pub freshly_tripped_fault: bool,
}

/// 系统服务被控端运行状态完整只读快照（供桌面端 0ms 缓存渲染主控制台与被控胶囊）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostServiceSnapshot {
    pub endpoint_id: EndpointIdentity,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_connected: bool,
    #[serde(default)]
    pub observed_public_addrs: usize,
    #[serde(default)]
    pub relay_last_error: Option<String>,
    pub host_name: String,
    pub current_pin: String,
    pub allow_incoming: bool,
    pub allow_file_transfer: bool,
    pub identity_adopted: bool,
    #[serde(default)]
    pub incoming_controllers: Vec<HostIncomingControllerDto>,
    /// 服务侧权威硬件编解码状态；旧版服务缺失该字段时保持 `None` 由桌面端诚实降级提示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_codec: Option<HostHardwareCodecDto>,
}

/// 桌面端增量同步至系统服务被控端的配置补丁（所有字段均为 `Option`，未设置则保持服务侧现值）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostServiceConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_policy: Option<RelayPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_policy: Option<AccessPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_lan_discovery: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assist_auth_mode: Option<HostAssistAuthModeDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_file_transfer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_same_account: Option<bool>,
    /// `None` 表示不修改；`Some(None)` 表示清空无人值守密码；`Some(Some(b64))` 表示更新挑战密钥。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended_secret_b64: Option<Option<String>>,
    /// `None` 表示不修改；`Some(None)` 表示清空云端会话；`Some(Some(json))` 表示更新 `StoredHostAccountSession`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_session_json: Option<Option<String>>,
    /// `None` 表示不修改；`Some(val)` 表示更新首选虚拟显示器驱动标识。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_virtual_display: Option<Option<String>>,
    /// `None` 表示不修改；`Some(val)` 表示更新首选虚拟麦克风标识。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_virtual_audio: Option<Option<String>>,
    /// `None` 表示不修改；`Some(enabled)` 表示同步用户「硬件编解码加速」开关偏好。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_codec_enabled: Option<bool>,
    /// `None` 表示不修改；`Some(enabled)` 表示同步用户「断开远控后保留虚拟显示器」开关偏好。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_virtual_displays_on_disconnect: Option<bool>,
}

/// 首次开启系统服务时的平滑身份移交载荷（保留老用户原 `EndpointId`、云端绑定与全部安全策略）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostServiceAdoptPayload {
    /// 原始 32 字节 Ed25519 节点种子的无填充 Base64 编码。
    pub node_seed_b64: String,
    /// 随同身份一并迁移的配置与账号会话补丁。
    #[serde(default)]
    pub config: HostServiceConfigPatch,
}

/// 桌面端发往系统服务被控端的控制面单次请求枚举。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostServiceRequest {
    GetSnapshot,
    AdoptAndSync(HostServiceAdoptPayload),
    UpdateConfig(HostServiceConfigPatch),
    RotatePin,
    KickSession { session_id: SessionId },
    KickAllSessions,
    RefreshDriversAndBroadcast,
    ReprobeHardwareCodecs,
    ClearCloudSession,
}

/// 系统服务被控端返回的控制面单次响应枚举。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HostServiceResponse {
    /// 使用 `Box` 避免大快照撑大整个枚举（serde JSON 线缆格式保持完全不变）。
    Snapshot(Box<HostServiceSnapshot>),
    PinRotated {
        pin: String,
    },
    AdoptedRestarting,
    Ok,
    Error {
        message: String,
    },
}

/// 将敏感二进制载荷编码为无填充标准 Base64 供控制面 JSON 传输。
pub fn encode_host_secret_b64(bytes: &[u8]) -> String {
    STANDARD_NO_PAD.encode(bytes)
}

/// 解码控制面 JSON 中的无填充标准 Base64 敏感载荷。
pub fn decode_host_secret_b64(encoded: &str) -> Result<Vec<u8>, InfraError> {
    STANDARD_NO_PAD
        .decode(encoded.trim())
        .map_err(|err| InfraError::InvalidInput {
            field: "secret_b64",
            reason: format!("控制面 Base64 载荷解码失败：{err}"),
        })
}

/// 由 32 字节 Ed25519 种子确定性推导其公开 `EndpointIdentity`（与 Iroh `SecretKey::public()` 字节完全一致）。
pub fn endpoint_id_from_ed25519_seed(seed: &[u8; 32]) -> Result<EndpointIdentity, InfraError> {
    let verifying = ed25519_dalek::SigningKey::from_bytes(seed).verifying_key();
    let mut hex = String::with_capacity(64);
    for byte in verifying.to_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    EndpointIdentity::parse(hex).map_err(|err| InfraError::InvalidInput {
        field: "ed25519_seed",
        reason: format!("推导节点 EndpointIdentity 失败：{err}"),
    })
}

/// 将控制面消息编码为 `[u32_le len][json bytes]` 帧并校验安全长度上限。
pub fn encode_host_ipc_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, InfraError> {
    let payload = serde_json::to_vec(msg).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("序列化控制面消息失败：{err}"),
    })?;
    if payload.is_empty() || payload.len() > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "控制面帧长度超出安全范围：{} 字节（上限 {} 字节）",
                payload.len(),
                MAX_HOST_CONTROL_IPC_FRAME_BYTES
            ),
        });
    }
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从带 4 字节长度前缀的字节切片中解码单条控制面消息（供单元测试与校验复用）。
pub fn decode_host_ipc_frame<T: DeserializeOwned>(framed: &[u8]) -> Result<T, InfraError> {
    if framed.len() < 4 {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: "控制面帧长度不足 4 字节帧头".to_owned(),
        });
    }
    let len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("非法控制面帧长度：{len}"),
        });
    }
    if framed.len() != 4 + len {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "控制面帧载荷长度不匹配：声明 {len} 字节，实际 {} 字节",
                framed.len().saturating_sub(4)
            ),
        });
    }
    serde_json::from_slice(&framed[4..]).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("反序列化控制面消息失败：{err}"),
    })
}

/// 异步写入一条带 4 字节长度前缀的控制面 JSON 帧并刷新管道缓冲。
pub async fn write_host_ipc_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), InfraError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let framed = encode_host_ipc_frame(msg)?;
    writer
        .write_all(&framed)
        .await
        .map_err(|err| InfraError::storage_io("写入控制面命名管道帧", err))?;
    writer
        .flush()
        .await
        .map_err(|err| InfraError::storage_io("刷新控制面命名管道缓冲", err))
}

/// 异步读取一条带 4 字节长度前缀的控制面 JSON 帧；遇到正常 EOF 时返回 `Ok(None)`。
pub async fn read_host_ipc_frame<R, T>(reader: &mut R) -> Result<Option<T>, InfraError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let len = match reader.read_u32_le().await {
        Ok(n) => n as usize,
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取控制面命名管道帧长", err)),
    };
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("非法控制面帧长度：{len}"),
        });
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|err| InfraError::storage_io("读取控制面命名管道载荷", err))?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|err| InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("反序列化控制面消息失败：{err}"),
        })
}

/// 向系统服务控制面命名管道发送单条请求并在给定超时内等待完整响应（含服务端身份核验与 `ERROR_PIPE_BUSY` 短重试）。
pub async fn send_host_control_request(
    pipe_name: &str,
    request: &HostServiceRequest,
    timeout: Duration,
) -> Result<HostServiceResponse, InfraError> {
    #[cfg(windows)]
    {
        win_impl::send_host_control_request_win(pipe_name, request, timeout).await
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, request, timeout);
        Err(InfraError::Unsupported {
            feature: "send_host_control_request",
            reason: "当前平台不支持 Windows 后台系统服务控制面命名管道".to_owned(),
        })
    }
}
