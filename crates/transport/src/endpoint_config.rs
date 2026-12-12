//! `IrohTransportEndpoint` 启动配置与链式构造器定义模块。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_application::ports::transport::RelayPolicy;

use crate::{endpoint_builder::CustomRelayHint, video_queue::VideoQueueConfig};

const DEFAULT_ONLINE_TIMEOUT: Duration = Duration::from_secs(4);

/// 构造 `IrohTransportEndpoint` 所需的启动参数。
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub oob_timing: crate::p2p_upgrade_actor::OobUpgradeTimingConfig,
    pub secret_key: Option<[u8; 32]>,
    pub relay_policy: RelayPolicy,
    pub custom_relay_hint: CustomRelayHint,
    pub proxy_url: Option<String>,
    pub accept_incoming: bool,
    pub accept_standalone_app: bool,
    pub enable_mdns: bool,
    pub online_timeout: Duration,
    pub strict_online_check: bool,
    pub enable_domestic_stun_probe: bool,
    pub bind_loopback_only: bool,
    pub force_relay: bool,
    pub video_queue: VideoQueueConfig,
}

impl Default for EndpointConfig {
    /// 组合根确认交互环境后才打开应用 ALPN，避免服务进程隐式接受。
    fn default() -> Self {
        Self {
            secret_key: None,
            oob_timing: Default::default(),
            relay_policy: RelayPolicy::DefaultN0,
            custom_relay_hint: CustomRelayHint::default(),
            proxy_url: None,
            accept_incoming: true,
            accept_standalone_app: false,
            enable_mdns: true,
            online_timeout: DEFAULT_ONLINE_TIMEOUT,
            strict_online_check: false,
            enable_domestic_stun_probe: true,
            bind_loopback_only: false,
            force_relay: false,
            video_queue: VideoQueueConfig::default(),
        }
    }
}

impl EndpointConfig {
    /// 构造禁用公网中继且仅绑定本机环回接口的轻量配置，避免测试接触公网 N0。
    pub fn loopback() -> Self {
        Self {
            secret_key: None,
            relay_policy: RelayPolicy::Disabled,
            oob_timing: Default::default(),
            custom_relay_hint: CustomRelayHint::default(),
            proxy_url: None,
            accept_incoming: true,
            accept_standalone_app: false,
            enable_mdns: false,
            online_timeout: Duration::ZERO,
            strict_online_check: false,
            enable_domestic_stun_probe: false,
            bind_loopback_only: true,
            force_relay: false,
            video_queue: VideoQueueConfig::default(),
        }
    }

    /// 指定 32 字节持久 Ed25519 私钥种子。
    pub fn with_secret_key(mut self, key_bytes: [u8; 32]) -> Self {
        self.secret_key = Some(key_bytes);
        self
    }

    /// 指定启动时的三态中继策略。
    pub fn with_relay_policy(mut self, policy: RelayPolicy) -> Self {
        self.relay_policy = policy;
        self
    }

    /// 指定自定义中继的 QUIC QAD 端口与额外信任证书提示。
    pub fn with_custom_relay_hint(mut self, hint: CustomRelayHint) -> Self {
        self.custom_relay_hint = hint;
        self
    }

    /// 指定显式 HTTP/HTTPS 代理地址。
    pub fn with_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    /// 控制是否启用局域网 mDNS 地址发现。
    pub fn with_mdns(mut self, enabled: bool) -> Self {
        self.enable_mdns = enabled;
        self
    }

    /// 指定启动阶段等待 Home Relay 上线的预算上限。
    pub fn with_online_timeout(mut self, timeout: Duration) -> Self {
        self.online_timeout = timeout;
        self
    }

    /// 指定等待 Home Relay 上线超时时是否严格报错中止绑定。
    pub fn with_strict_online_check(mut self, strict: bool) -> Self {
        self.strict_online_check = strict;
        self
    }

    /// 控制 `DefaultN0` 与 `Custom` 自建中继模式下是否执行国内 STUN 端口映射预探测。
    pub fn with_domestic_stun_probe(mut self, enabled: bool) -> Self {
        self.enable_domestic_stun_probe = enabled;
        self
    }

    /// 控制默认出站拨号是否开启强制安全中转（仅走 `TransportAddr::Relay` 并禁用连接级打洞切换）。
    pub fn with_force_relay(mut self, force_relay: bool) -> Self {
        self.force_relay = force_relay;
        self
    }

    /// 指定视频发送队列容量与超时参数。
    pub fn with_video_queue(mut self, video_queue: VideoQueueConfig) -> Self {
        self.video_queue = video_queue;
        self
    }
}
