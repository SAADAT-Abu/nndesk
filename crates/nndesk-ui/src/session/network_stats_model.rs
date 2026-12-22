//! 远程会话顶栏信号格、网络详情浮层与右下角性能 HUD 共享的纯数据模型与格式化函数。
//!
//! 拆离自 `session/network_popover.rs` 以保持单文件 `<500` 行高内聚，零 GPUI 渲染依赖。
//!
//! @author kongweiguang

use nndesk_application::StreamNegotiation;
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, DeviceOs, P2pUpgradePhase, TelemetrySnapshot, TransportPathKind,
    VideoCodecKind,
};

use crate::session::telemetry_hud::{
    FrameDelaySeverity, classify_frame_delay_severity, compute_frame_delay_ms,
};

/// 顶栏信号强度语义等级（按真实路径、RTT 与丢包率统一判定）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalQualityTone {
    /// 正在建立传输路径。
    Connecting,
    /// 直连低延迟且无明显丢包（3 格）。
    Good,
    /// 中继路径、延迟偏高（`>= 45ms`）或轻度丢包（`>= 0.5%`）（2 格）。
    Fair,
    /// 高延迟（`>= 120ms`）或明显丢包（`>= 3.0%`）（1 格）。
    Poor,
}

/// 顶栏三格信号条与弹层头部共用的质量评估结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalQualitySummary {
    /// 点亮的信号格数（`0..=3`）。
    pub bars: u8,
    pub tone: SignalQualityTone,
}

/// 实时数值告警级别（用于丢包率等单指标着色）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetricSeverity {
    Normal,
    Warning,
    Critical,
}

/// 按真实传输路径、RTT 与丢包率计算信号格数（`0..=3`）与对应语义色调：
/// 杜绝直连高延迟或高丢包时格数降为 1 格却仍显示绿色健康态的误导现象。
pub fn evaluate_signal_quality(telemetry: &TelemetrySnapshot) -> SignalQualitySummary {
    if telemetry.path_kind == TransportPathKind::Connecting {
        return SignalQualitySummary {
            bars: 0,
            tone: SignalQualityTone::Connecting,
        };
    }
    if telemetry.packet_loss_pct >= 3.0 || telemetry.rtt_ms >= 120 {
        SignalQualitySummary {
            bars: 1,
            tone: SignalQualityTone::Poor,
        }
    } else if telemetry.path_kind == TransportPathKind::Relay
        || telemetry.packet_loss_pct >= 0.5
        || telemetry.rtt_ms >= 45
    {
        SignalQualitySummary {
            bars: 2,
            tone: SignalQualityTone::Fair,
        }
    } else {
        SignalQualitySummary {
            bars: 3,
            tone: SignalQualityTone::Good,
        }
    }
}

/// 智能格式化实时带宽占用：`< 1000 kbps` 展示 `Kbps`，`>= 1000 kbps` 展示 `Mbps`，
/// 避免静屏低码率被粗糙四舍五入为 `0.0 Mbps` 误导用户以为断流。
pub fn format_bandwidth_label(bitrate_kbps: u32) -> String {
    if bitrate_kbps < 1_000 {
        format!("{bitrate_kbps} Kbps")
    } else {
        format!("{:.1} Mbps", f64::from(bitrate_kbps) / 1_000.0)
    }
}

/// 格式化加密传输通道可读标签，诚实区分局域网直连、公网直连与加密中继。
pub const fn format_encrypted_channel_label(path_kind: TransportPathKind) -> &'static str {
    match path_kind {
        TransportPathKind::DirectLan => "UDP P2P (LAN)",
        TransportPathKind::DirectWan => "UDP P2P",
        TransportPathKind::Relay => "Encrypted relay (Relay)",
        TransportPathKind::Connecting => "Connecting…",
    }
}

/// 格式化单帧画面的真实分辨率标签（如 `3840×2160 (4K)` / `2560×1440 (2K)` / `1920×1080`）。
pub fn format_resolution_label(effective_res: (u32, u32), telemetry: &TelemetrySnapshot) -> String {
    let (w, h) = if telemetry.width > 0 && telemetry.height > 0 {
        (telemetry.width, telemetry.height)
    } else {
        effective_res
    };
    if w == 0 || h == 0 {
        "--".to_owned()
    } else if w >= 3840 && h >= 2160 {
        format!("{w}×{h} (4K)")
    } else if w == 2560 && h == 1440 {
        format!("{w}×{h} (2K)")
    } else {
        format!("{w}×{h}")
    }
}

/// 综合被控端 `PeerCapabilitiesExt` 权威上报、协商编码标准与本地解码器真实运行态推导「编解码器」标签（如 `硬编 / 硬解`）。
///
/// 设计依据：
/// - 新版被控端握手后通过 `PeerCapabilitiesExt` 权威上报 `telemetry.host_hw_encode: Some(bool)`，彻底消除靠中文文案猜测软硬编的盲区；
/// - 仅当连接未发送 `PeerCapabilitiesExt` 的旧版对端（`host_hw_encode == None`）时，才回退既有兼容推导。
pub fn format_codec_accel_label(
    telemetry: &TelemetrySnapshot,
    negotiated: Option<&StreamNegotiation>,
    hardware_codec_enabled: bool,
) -> &'static str {
    let encoder_hw = if let Some(authoritative_hw) = telemetry.host_hw_encode {
        authoritative_hw
    } else {
        let codec = telemetry
            .codec
            .or_else(|| negotiated.map(|n| n.selected_codec));
        let negotiated_sw_fallback = negotiated.is_some_and(|n| {
            n.adjustment_reasons.iter().any(|r| {
                r.contains("软编")
                    || r.contains("软件编码")
                    || r.contains("OpenH264")
                    || r.to_ascii_lowercase().contains("software encod")
            })
        });
        match codec {
            Some(VideoCodecKind::Hevc | VideoCodecKind::Av1) => true,
            Some(VideoCodecKind::H264) => hardware_codec_enabled && !negotiated_sw_fallback,
            None => hardware_codec_enabled,
        }
    };
    let decoder_hw = telemetry.hw_accelerated;
    match (encoder_hw, decoder_hw) {
        (true, true) => "HW encode / HW decode",
        (true, false) => "HW encode / SW decode",
        (false, true) => "SW encode / HW decode",
        (false, false) => "SW encode / SW decode",
    }
}

/// 格式化编码模式与色彩深度摘要（如 `H.265 (HEVC) · 4:4:4`、`H.265 (HEVC) · HDR10`、`H.264`、`AV1`）。
pub fn format_codec_mode_label(
    telemetry: &TelemetrySnapshot,
    negotiated: Option<&StreamNegotiation>,
) -> String {
    let base = match telemetry
        .codec
        .or_else(|| negotiated.map(|n| n.selected_codec))
    {
        Some(VideoCodecKind::Hevc) => "H.265 (HEVC)",
        Some(VideoCodecKind::H264) => "H.264",
        Some(VideoCodecKind::Av1) => "AV1",
        None => "Auto negotiate",
    };
    let actual_codec = telemetry
        .codec
        .or_else(|| negotiated.map(|n| n.selected_codec));
    let chroma = telemetry.chroma.or_else(|| {
        negotiated.map(|n| {
            if Some(n.selected_codec) == actual_codec {
                n.chroma
            } else {
                ChromaSubsampling::Yuv420
            }
        })
    });
    let is_hdr10 = telemetry.color_depth.map_or_else(
        || {
            negotiated.is_some_and(|n| {
                n.color_depth == ColorDepth::Bit10 && Some(n.selected_codec) == actual_codec
            })
        },
        |depth| depth == ColorDepth::Bit10,
    );
    match (chroma == Some(ChromaSubsampling::Yuv444), is_hdr10) {
        (true, true) => format!("{base} · 4:4:4 · HDR10"),
        (true, false) => format!("{base} · 4:4:4"),
        (false, true) => format!("{base} · HDR10"),
        (false, false) => base.to_owned(),
    }
}

/// 按被控端平台返回默认采集管线简称（旧版对端未上报 `PeerCapabilitiesExt.capture_backend` 时的兼容回退）。
pub const fn format_capture_method_label(remote_os: Option<DeviceOs>) -> &'static str {
    match remote_os {
        Some(DeviceOs::Windows) => "DXGI",
        Some(DeviceOs::MacOs) => "SCK",
        Some(DeviceOs::Linux) => "PipeWire / X11",
        Some(DeviceOs::Unknown) | None => "--",
    }
}

/// 优先读取被控端 `PeerCapabilitiesExt` 上报的真实采集后端（如 `DXGI` / `WGC` / `SCK` / `PipeWire` / `X11`），
/// 未上报或为空串时回退平台默认采集标签。
pub fn resolve_capture_method_label(
    telemetry: &TelemetrySnapshot,
    remote_os: Option<DeviceOs>,
) -> String {
    telemetry
        .capture_backend
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format_capture_method_label(remote_os).to_owned())
}

/// 格式化本机（控制端）操作系统与架构标签（纯编译期架构常量组合，零不安全 FFI 与平台耦合）。
pub fn format_local_os_label_for(os: DeviceOs, arch: &str) -> String {
    let arch_suffix = match (os, arch) {
        (DeviceOs::MacOs, "x86_64") => "Intel",
        (DeviceOs::MacOs, "aarch64") => "Apple Silicon",
        (_, "x86_64") => "64-bit",
        (_, "aarch64") => "ARM64",
        (_, "x86") => "32-bit",
        (_, other) => other,
    };
    let os_name = match os {
        DeviceOs::Windows => "Windows",
        DeviceOs::MacOs => "macOS",
        DeviceOs::Linux => "Linux",
        DeviceOs::Unknown => "Desktop",
    };
    format!("{os_name} {arch_suffix}")
}

/// 格式化被控端系统可读标签。
pub const fn format_remote_os_label(remote_os: Option<DeviceOs>) -> &'static str {
    match remote_os {
        Some(DeviceOs::Windows) => "Windows",
        Some(DeviceOs::MacOs) => "macOS",
        Some(DeviceOs::Linux) => "Linux",
        Some(DeviceOs::Unknown) | None => "--",
    }
}

/// 构造顶栏信号格悬停精炼提示文本（弹层收起时显示）。
pub fn build_signal_trigger_tooltip(telemetry: &TelemetrySnapshot) -> String {
    let channel = format_encrypted_channel_label(telemetry.path_kind);
    if telemetry.path_kind == TransportPathKind::Connecting {
        format!("{channel} · click to view network and video details")
    } else {
        format!(
            "{channel} · latency {} ms · loss {:.1}% (click for details)",
            telemetry.rtt_ms,
            telemetry.packet_loss_pct.max(0.0)
        )
    }
}

/// 手动直连入口的状态与操作文案由同一阶段派生，避免探测期间重复发起。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct P2pUpgradeActionModel {
    pub status_text: &'static str,
    pub button_label: &'static str,
    pub button_disabled: bool,
    /// 由最近一轮脱敏遥测诊断提炼的单短语，避免向界面透传地址或冗长底层错误。
    pub diagnostic: &'static str,
}

/// 将遥测末尾的脱敏诊断压缩为稳定短语；无法归类时保持空，不伪造失败原因。
fn concise_p2p_diagnostic(raw: &str) -> &'static str {
    let tail = raw.rsplit(" · ").next().unwrap_or(raw).trim();
    let lower = tail.to_ascii_lowercase();
    if tail.is_empty()
        || tail == "原生路径"
        || tail == "P2P 升级路径"
        || lower == "native path"
        || lower == "p2p upgrade path"
    {
        return "";
    }
    let has = |zh: &[&str], en: &[&str]| {
        zh.iter().any(|k| tail.contains(k)) || en.iter().any(|k| lower.contains(k))
    };
    if has(&["撤销", "强制中继"], &["revoked", "forced relay"]) {
        "Policy revoked"
    } else if has(&["超时"], &["timed out", "timeout"]) {
        "This probe round timed out"
    } else if has(&["信令", "无效"], &["signaling", "invalid"]) {
        "Invalid candidates or signaling"
    } else if has(&["维护", "继续"], &["maintenance", "continu"]) {
        "Background maintenance recheck"
    } else if has(&["传输"], &["transport"]) {
        "Transport verification failed"
    } else if has(&["取消"], &["cancel"]) {
        "This round was cancelled"
    } else if has(&["探测", "握手"], &["probe", "probing", "handshake"]) {
        "Probing the peer"
    } else {
        ""
    }
}

impl P2pUpgradeActionModel {
    /// 只为允许升级的中继提供操作；阶段可能滞后于真实路径，因此先检查路径和用户设置。
    pub fn for_path(
        telemetry: &TelemetrySnapshot,
        force_relay: bool,
        optimistic_probing: bool,
    ) -> Option<Self> {
        if force_relay || telemetry.path_kind != TransportPathKind::Relay {
            return None;
        }
        let (status_text, button_label, button_disabled) = match telemetry.p2p_upgrade_phase {
            P2pUpgradePhase::Unavailable => return None,
            _ if optimistic_probing => ("Traversing in background…", "Traversing…", true),
            P2pUpgradePhase::Probing => ("Traversing in background…", "Traversing…", true),
            P2pUpgradePhase::Cooldown => (
                "Retrying background maintenance",
                "Try switching to P2P",
                false,
            ),
            P2pUpgradePhase::Idle | P2pUpgradePhase::UpgradedDirect => (
                "Direct connection not established",
                "Try switching to P2P",
                false,
            ),
        };
        Some(Self {
            status_text,
            button_label,
            button_disabled,
            diagnostic: concise_p2p_diagnostic(&telemetry.p2p_diagnostics),
        })
    }
}

/// 顶栏「网络与画面详情」浮层的纯只读展示模型，无 GPUI 依赖以便外置回归测试完整验证。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkPopoverModel {
    pub signal: SignalQualitySummary,
    pub rtt_label: String,
    pub frame_delay_label: String,
    pub frame_delay_severity: FrameDelaySeverity,
    pub fps_label: String,
    pub bandwidth_label: String,
    pub loss_label: String,
    pub loss_severity: MetricSeverity,
    pub channel_label: &'static str,
    pub channel_is_relay: bool,
    pub p2p_upgrade_action: Option<P2pUpgradeActionModel>,
    channel_phase_suffix: &'static str,
    pub remote_addr_row_label: &'static str,
    pub remote_ip_label: String,
    pub local_ip_label: String,
    pub client_version_label: String,
    pub local_os_label: String,
    pub remote_os_label: &'static str,
    pub resolution_label: String,
    pub codec_accel_label: &'static str,
    pub codec_mode_label: String,
    pub capture_method_label: String,
}

/// 构造 `NetworkPopoverModel` 的结构化只读输入包，避免长参数列表并保持调用点自解释。
#[derive(Clone, Copy, Debug)]
pub struct NetworkPopoverInput<'a> {
    pub telemetry: &'a TelemetrySnapshot,
    pub force_relay: bool,
    pub negotiated: Option<&'a StreamNegotiation>,
    pub effective_res: (u32, u32),
    pub remote_os: Option<DeviceOs>,
    pub hardware_codec_enabled: bool,
    pub local_os: DeviceOs,
    pub local_arch: &'a str,
    pub client_version: &'a str,
}

impl NetworkPopoverModel {
    /// 从同一份遥测和策略生成操作入口与诊断摘要，避免迟到的阶段覆盖当前路径。
    pub fn build(input: NetworkPopoverInput<'_>) -> Self {
        Self::build_with_pending(input, false)
    }

    /// 当前窗口受理手动操作后立即锁定按钮，不等待下一次遥测。
    pub(super) fn build_with_pending(
        input: NetworkPopoverInput<'_>,
        optimistic_probing: bool,
    ) -> Self {
        let NetworkPopoverInput {
            telemetry,
            force_relay,
            negotiated,
            effective_res,
            remote_os,
            hardware_codec_enabled,
            local_os,
            local_arch,
            client_version,
        } = input;
        let signal = evaluate_signal_quality(telemetry);
        let is_connecting = telemetry.path_kind == TransportPathKind::Connecting;
        let rtt_label = if is_connecting {
            "--".to_owned()
        } else {
            format!("{} ms", telemetry.rtt_ms)
        };
        let frame_ms = compute_frame_delay_ms(telemetry);
        let frame_delay_severity = if is_connecting {
            FrameDelaySeverity::Normal
        } else {
            classify_frame_delay_severity(frame_ms)
        };
        let loss_pct = telemetry.packet_loss_pct.max(0.0);
        let loss_severity = if is_connecting {
            MetricSeverity::Normal
        } else if loss_pct >= 5.0 {
            MetricSeverity::Critical
        } else if loss_pct >= 2.0 {
            MetricSeverity::Warning
        } else {
            MetricSeverity::Normal
        };
        let clean_ip = |opt: &Option<String>| {
            opt.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "--".to_owned())
        };
        let version_trimmed = client_version.trim().trim_start_matches('v');
        let client_version_label = if version_trimmed.is_empty() {
            "--".to_owned()
        } else {
            format!("v{version_trimmed}")
        };
        let channel_is_relay = telemetry.path_kind == TransportPathKind::Relay;

        Self {
            signal,
            rtt_label,
            frame_delay_label: if is_connecting {
                "--".to_owned()
            } else {
                format!("{frame_ms:.1} ms")
            },
            frame_delay_severity,
            fps_label: if is_connecting {
                "--".to_owned()
            } else {
                format!("{:.0} fps", telemetry.fps.max(0.0))
            },
            bandwidth_label: if is_connecting {
                "--".to_owned()
            } else {
                format_bandwidth_label(telemetry.bitrate_kbps)
            },
            loss_label: if is_connecting {
                "--".to_owned()
            } else {
                format!("{loss_pct:.1}%")
            },
            loss_severity,
            channel_label: format_encrypted_channel_label(telemetry.path_kind),
            channel_is_relay,
            p2p_upgrade_action: P2pUpgradeActionModel::for_path(
                telemetry,
                force_relay,
                optimistic_probing,
            ),
            channel_phase_suffix: match (telemetry.path_kind, telemetry.p2p_upgrade_phase) {
                (TransportPathKind::Relay, P2pUpgradePhase::Probing) if !force_relay => {
                    " · traversing"
                }
                (
                    TransportPathKind::DirectLan | TransportPathKind::DirectWan,
                    P2pUpgradePhase::UpgradedDirect,
                ) => " · upgraded to direct",
                _ => "",
            },
            remote_addr_row_label: if channel_is_relay {
                "Relay node: "
            } else {
                "Host IP: "
            },
            remote_ip_label: clean_ip(&telemetry.remote_addr),
            local_ip_label: clean_ip(&telemetry.local_addr),
            client_version_label,
            local_os_label: format_local_os_label_for(local_os, local_arch),
            remote_os_label: format_remote_os_label(remote_os),
            resolution_label: format_resolution_label(effective_res, telemetry),
            codec_accel_label: if is_connecting {
                "--"
            } else {
                format_codec_accel_label(telemetry, negotiated, hardware_codec_enabled)
            },
            codec_mode_label: format_codec_mode_label(telemetry, negotiated),
            capture_method_label: resolve_capture_method_label(telemetry, remote_os),
        }
    }

    /// 生成便于粘贴反馈或排查网络问题的结构化单段纯文本摘要（一键复制功能单一真值）。
    pub fn format_copy_summary(&self) -> String {
        let mut summary = format!(
            "Network latency: {} | Frame latency: {} | Frame rate: {} | Bandwidth: {} | Packet loss: {}\nEncrypted channel: {}{} | {}{} | Controller IP: {}\nClient version: {} | Controller OS: {} | Host OS: {}\nVideo resolution: {} | Codec: {} | Encoding mode: {} | Capture method: {}",
            self.rtt_label,
            self.frame_delay_label,
            self.fps_label,
            self.bandwidth_label,
            self.loss_label,
            self.channel_label,
            self.channel_phase_suffix,
            self.remote_addr_row_label,
            self.remote_ip_label,
            self.local_ip_label,
            self.client_version_label,
            self.local_os_label,
            self.remote_os_label,
            self.resolution_label,
            self.codec_accel_label,
            self.codec_mode_label,
            self.capture_method_label,
        );
        // 仅在有可读诊断时追加一行，保持复制文本既有格式与长度预算。
        if let Some(diagnostic) = self
            .p2p_upgrade_action
            .as_ref()
            .map(|action| action.diagnostic)
            .filter(|diagnostic| !diagnostic.is_empty())
        {
            summary.push_str("\nP2P probe diagnostics: ");
            summary.push_str(diagnostic);
        }
        summary
    }
}
