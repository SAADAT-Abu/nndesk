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
    /// 后台服务被启动配置或外部管理策略禁用，区别于本机环境变量/CLI。
    DisabledByPolicy,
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
    /// 服务端所在平台暂不支持硬件编解码（采用可选布尔字段保持与旧版桌面端 JSON 向前/向后兼容）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_unsupported: Option<bool>,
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
    /// 最近一次完整配置同步的确认修订号；`Some(0)` 表示支持修订协议但尚未同步，
    /// `None` 表示旧版服务不支持该回读能力。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_revision: Option<u64>,
    /// 服务侧当前生效的外部验证模式；旧版服务缺失时保持 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assist_auth_mode: Option<HostAssistAuthModeDto>,
    /// 服务侧当前生效的「允许同账号控制本设备」开关；旧版服务缺失时保持 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_same_account: Option<bool>,
    /// 服务侧当前是否已配置固定无人值守密码；旧版服务缺失时保持 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended_password_configured: Option<bool>,
}

/// 配置补丁字段的显式三态模型：
///
/// - `Unchanged`：字段在 JSON 中完全省略，服务侧保持现值；
/// - `Clear`：字段显式编码为 `null`，服务侧清除对应持久化值与运行时状态；
/// - `Set(T)`：字段携带非空值，服务侧更新为该值。
///
/// 设计原因：旧版 `Option<Option<T>>` 配合普通 Serde 会把 `Some(None)` 序列化为 `null`，
/// 反序列化时又回读为外层 `None`，导致「清空」语义静默丢失（P0-04）。本枚举通过自定义
/// `Serialize`/`Deserialize` 精确区分「字段缺失」「显式 null」「携带值」三种线缆形态：
///
/// - 字段缺失 → 由字段级 `#[serde(default)]` 回退为 `Unchanged`；
/// - 显式 `null` → 精准解码为 `Clear`；
/// - 非空值 → 精准解码为 `Set(value)`。
///
/// 同时保持与旧版 JSON 向后兼容（旧版 `null` 解码为 `Clear`，旧版字符串解码为 `Set`）。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PatchValue<T> {
    /// 字段缺失：不修改服务侧现值（序列化时整字段省略）。
    #[default]
    Unchanged,
    /// 显式 `null`：清除服务侧对应持久化值与运行时状态。
    Clear,
    /// 携带非空值：更新服务侧为该值。
    Set(T),
}

impl<T> PatchValue<T> {
    /// 返回是否为「不修改」态，供 `skip_serializing_if` 省略字段。
    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }

    /// 返回是否为「清除」态。
    pub fn is_clear(&self) -> bool {
        matches!(self, Self::Clear)
    }

    /// 若为 `Set(value)` 则返回 `Some(&value)`，否则返回 `None`。
    pub fn as_set(&self) -> Option<&T> {
        match self {
            Self::Set(value) => Some(value),
            _ => None,
        }
    }

    /// consuming 版本：若为 `Set(value)` 则返回 `Some(value)`，否则返回 `None`。
    pub fn into_set(self) -> Option<T> {
        match self {
            Self::Set(value) => Some(value),
            _ => None,
        }
    }

    /// 将 `Option<T>` 转换为补丁值：`None` → `Clear`，`Some(v)` → `Set(v)`。
    /// 供调用方表达「明确清空或设置」语义（区别于 `Unchanged`）。
    pub fn from_clearable(option: Option<T>) -> Self {
        match option {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        }
    }
}

impl<T> From<Option<T>> for PatchValue<T> {
    /// 将 `Option<T>` 隐式转换为补丁值；调用方需显式区分 `Unchanged` 与 `Clear` 时请使用构造函数。
    fn from(option: Option<T>) -> Self {
        Self::from_clearable(option)
    }
}

/// 自定义序列化：`Unchanged` 理论上被字段级 `skip_serializing_if` 拦截不会进入此处；
/// `Clear` 编码为 JSON `null`；`Set(value)` 编码为值本身，确保线缆格式与旧版完全兼容。
impl<T: Serialize> Serialize for PatchValue<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

/// 自定义反序列化：JSON `null` 精准解码为 `Clear`，非空值解码为 `Set(value)`；
/// `Unchanged` 仅由字段缺失时的 `#[serde(default)]` 产生，绝不会从线缆数据解码出来，
/// 彻底杜绝旧版 `Some(None)` 序列化后回读丢失「清除」语义的 P0 缺陷。
impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchValue<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let option = Option::<T>::deserialize(deserializer)?;
        Ok(match option {
            None => Self::Clear,
            Some(value) => Self::Set(value),
        })
    }
}

/// 桌面端增量同步至系统服务被控端的配置补丁。
/// 普通字段仍为 `Option<T>`（`None` = 不修改）；可清空字段使用 `PatchValue<T>` 显式三态。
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
    /// 三态：`Unchanged` 省略字段；`Clear` 显式 `null` 清空无人值守密码；`Set(b64)` 更新挑战密钥。
    #[serde(default, skip_serializing_if = "PatchValue::is_unchanged")]
    pub unattended_secret_b64: PatchValue<String>,
    /// 三态：`Unchanged` 省略字段；`Clear` 显式 `null` 清空云端会话；`Set(json)` 更新会话。
    #[serde(default, skip_serializing_if = "PatchValue::is_unchanged")]
    pub account_session_json: PatchValue<String>,
    /// 三态：`Unchanged` 省略字段；`Clear` 显式 `null` 恢复自动虚拟显示驱动；`Set(id)` 指定驱动。
    #[serde(default, skip_serializing_if = "PatchValue::is_unchanged")]
    pub preferred_virtual_display: PatchValue<String>,
    /// 三态：`Unchanged` 省略字段；`Clear` 显式 `null` 恢复自动虚拟声卡驱动；`Set(id)` 指定驱动。
    #[serde(default, skip_serializing_if = "PatchValue::is_unchanged")]
    pub preferred_virtual_audio: PatchValue<String>,
    /// `None` 表示不修改；`Some(enabled)` 表示同步用户「硬件编解码加速」开关偏好。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_codec_enabled: Option<bool>,
    /// `None` 表示不修改；`Some(enabled)` 表示同步用户「断开远控后保留虚拟显示器」开关偏好。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_virtual_displays_on_disconnect: Option<bool>,
    /// 完整配置同步的单调修订号；普通增量补丁保持 `None`，服务端只接受不回退的修订。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_revision: Option<u64>,
}

impl HostServiceConfigPatch {
    /// 版本化同步是否包含全部非加密 Vault 配置字段；局部补丁不得占用或推进全局配置 revision。
    ///
    /// 设计约束：桌面端启动若遇到本地 Vault 临时读取异常，`unattended_secret_b64` 与
    /// `account_session_json` 必须保持 `PatchValue::Unchanged`（绝不折叠为 `Clear` 抹除
    /// 服务端有效凭据），同时不得阻塞其余完整配置字段的正常版本化收敛。
    pub fn is_complete_config_snapshot(&self) -> bool {
        self.device_name.is_some()
            && self.relay_policy.is_some()
            && self.access_policy.is_some()
            && self.enable_lan_discovery.is_some()
            && self.assist_auth_mode.is_some()
            && self.allow_file_transfer.is_some()
            && self.allow_same_account.is_some()
            && !self.preferred_virtual_display.is_unchanged()
            && !self.preferred_virtual_audio.is_unchanged()
            && self.hardware_codec_enabled.is_some()
            && self.keep_virtual_displays_on_disconnect.is_some()
    }

    /// 将新版 `PatchValue::Clear`（JSON `null`）转换为 v0.1.29 旧版服务可识别的空串清除语义（`Set("")`）。
    ///
    /// 设计原因：v0.1.29 服务端使用 `Option<Option<String>>` 反序列化 `HostServiceConfigPatch`，
    /// JSON `null` 会被 `serde` 折叠为外层 `None` 直接跳过，导致清除无人值守密码、云端会话或恢复自动驱动出现假成功；
    /// 而 JSON `""`（`Some(Some(""))`）在旧版服务各对应字段中均会走明确清除/归一化为自动分支。
    pub fn into_legacy_clear_compatible(mut self) -> Self {
        if self.unattended_secret_b64.is_clear() {
            self.unattended_secret_b64 = PatchValue::Set(String::new());
        }
        if self.account_session_json.is_clear() {
            self.account_session_json = PatchValue::Set(String::new());
        }
        if self.preferred_virtual_display.is_clear() {
            self.preferred_virtual_display = PatchValue::Set(String::new());
        }
        if self.preferred_virtual_audio.is_clear() {
            self.preferred_virtual_audio = PatchValue::Set(String::new());
        }
        self
    }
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
    AwaitHardwareCodecProbe,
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
            reason: format!("Failed to decode the control plane Base64 payload: {err}"),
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
        reason: format!("Failed to derive the node EndpointIdentity: {err}"),
    })
}

/// 将控制面消息编码为 `[u32_le len][json bytes]` 帧并校验安全长度上限。
pub fn encode_host_ipc_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, InfraError> {
    let payload = serde_json::to_vec(msg).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("Failed to serialize the control plane message: {err}"),
    })?;
    if payload.is_empty() || payload.len() > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "The control plane frame length is out of the safe range: {} bytes (limit {} bytes)",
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
            reason: "The control plane frame is shorter than the 4-byte frame header".to_owned(),
        });
    }
    let len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("Invalid control plane frame length: {len}"),
        });
    }
    if framed.len() != 4 + len {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "Control plane frame payload length mismatch: declared {len} bytes, actual {} bytes",
                framed.len().saturating_sub(4)
            ),
        });
    }
    serde_json::from_slice(&framed[4..]).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("Failed to deserialize the control plane message: {err}"),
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
        .map_err(|err| InfraError::storage_io("Writing the control plane named pipe frame", err))?;
    writer
        .flush()
        .await
        .map_err(|err| InfraError::storage_io("Flushing the control plane named pipe buffer", err))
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
        Err(err) => {
            return Err(InfraError::storage_io(
                "Reading the control plane named pipe frame length",
                err,
            ));
        }
    };
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("Invalid control plane frame length: {len}"),
        });
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(|err| {
        InfraError::storage_io("Reading the control plane named pipe payload", err)
    })?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|err| InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("Failed to deserialize the control plane message: {err}"),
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
            reason: "This platform does not support the Windows background system service control plane named pipe".to_owned(),
        })
    }
}
