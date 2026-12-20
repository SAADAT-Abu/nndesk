//! 硬件编解码外部禁用文案与操作结果通知，按本机/后台角色独立呈现能力。
//!
//! @author kongweiguang

use crate::{
    bridge::{HardwareCodecMode, HardwareCodecSource, HardwareCodecStatusSnapshot},
    console::NoticeKind,
};

/// 识别外部禁用来源与健康侧能力，避免把单侧外部禁用误报成两侧全无能力。
pub(super) fn external_disable_subtitle(status: &HardwareCodecStatusSnapshot) -> &'static str {
    if status.mode == HardwareCodecMode::DisabledByPolicy {
        return match (
            status.service_delegated,
            status.source,
            status.hw_encoder,
            status.hw_decoder,
        ) {
            (true, HardwareCodecSource::HostService, _, true) => {
                "本机硬件解码可用，后台编码受策略禁用（只读）"
            }
            (true, HardwareCodecSource::HostService, _, false) => {
                "后台编码受策略禁用，当前使用软件编解码"
            }
            (true, HardwareCodecSource::Local, true, _) => {
                "本机解码受策略禁用，后台硬件编码可用（只读）"
            }
            (true, HardwareCodecSource::Both, _, _) => {
                "本机与后台系统服务均受策略禁用，当前使用软件编解码"
            }
            _ => "硬件编解码已受外部管理策略禁用，当前使用软件编解码",
        };
    }
    match (
        status.service_delegated,
        status.source,
        status.hw_encoder,
        status.hw_decoder,
    ) {
        (true, HardwareCodecSource::HostService, _, true) => {
            "后台系统服务已被外部禁用，本机硬件解码可用（只读）"
        }
        (true, HardwareCodecSource::HostService, _, false) => {
            "后台系统服务已被启动参数或环境变量禁用，当前使用软件编解码"
        }
        (true, HardwareCodecSource::Local, true, _) => {
            "本机已被启动参数或环境变量禁用，后台硬件编码可用（只读）"
        }
        (true, HardwareCodecSource::Both, _, _) => {
            "本机与后台系统服务均被外部禁用，当前使用软件编解码"
        }
        _ => "已由启动参数或环境变量（NNDESK_DISABLE_HW_CODEC）禁用，当前使用软件编解码",
    }
}

/// 平台不支持文案的单一来源，设置行与操作结果通知共用，避免两处角色描述漂移。
pub(super) fn platform_unsupported_subtitle(status: &HardwareCodecStatusSnapshot) -> &'static str {
    match (status.service_delegated, status.source, status.hw_decoder) {
        (true, HardwareCodecSource::HostService, true) => {
            "后台服务所在平台暂不支持硬件编码，本机硬件解码可用（软编 / 硬解）"
        }
        (true, HardwareCodecSource::HostService, false) => {
            "后台服务所在平台暂不支持硬件编码，当前使用软件编解码"
        }
        (true, HardwareCodecSource::Local, _) if status.hw_encoder => {
            "本机平台暂不支持硬件解码，后台硬件编码可用（硬编 / 软解）"
        }
        _ => "当前平台暂不支持硬件编解码，当前使用软件编解码",
    }
}

/// 纯函数：按真实角色能力（硬编/硬解、服务在线/旧版未知/离线）生成操作结果轻提示，绝不过度宣称完整就绪。
pub fn describe_hardware_codec_outcome_notice(
    status: &HardwareCodecStatusSnapshot,
) -> (NoticeKind, String) {
    if status.mode == HardwareCodecMode::PlatformUnsupported {
        return (
            NoticeKind::Info,
            platform_unsupported_subtitle(status).to_owned(),
        );
    }
    if status.service_delegated && !status.service_connected {
        return (
            NoticeKind::Info,
            "本机检测已完成，后台系统服务尚未连接".to_owned(),
        );
    }
    if status.service_delegated && status.service_legacy_no_codec_dto {
        let text = if status.hw_decoder {
            "后台系统服务版本无法报告硬件编码能力，本机硬件解码可用"
        } else {
            "后台系统服务版本无法报告硬件编码能力，本机暂用软件解码"
        };
        return (NoticeKind::Info, text.to_owned());
    }
    match status.mode {
        HardwareCodecMode::Active => match (status.hw_encoder, status.hw_decoder) {
            (true, true) => (NoticeKind::Success, "硬件编解码加速已就绪".to_owned()),
            (false, true) => (
                NoticeKind::Info,
                if status.service_delegated {
                    "硬件加速部分可用：后台暂用软件编码，本机硬件解码可用"
                } else {
                    "硬件加速部分可用：本机硬件解码可用，编码暂用软件"
                }
                .to_owned(),
            ),
            (true, false) => (
                NoticeKind::Info,
                if status.service_delegated {
                    "硬件加速部分可用：后台硬件编码可用，本机暂用软件解码"
                } else {
                    "硬件加速部分可用：硬件编码可用，本机暂用软件解码"
                }
                .to_owned(),
            ),
            (false, false) => (
                NoticeKind::Info,
                "未检测到可用 GPU 硬件编解码器，当前使用软件编解码".to_owned(),
            ),
        },
        HardwareCodecMode::DriverFaultFallback => {
            let code = status
                .fault_code_hex
                .as_deref()
                .map(|c| format!("（{c}）"))
                .unwrap_or_default();
            let text = match status.source {
                HardwareCodecSource::HostService => {
                    format!("后台系统服务检测到显卡驱动异常{code}，已切换软件编码防崩溃")
                }
                HardwareCodecSource::Both => {
                    format!("本机与后台系统服务均检测到显卡驱动异常{code}，已保持软件编解码防崩溃")
                }
                HardwareCodecSource::Local => {
                    format!("显卡驱动仍存在异常{code}，已保持软件编解码防崩溃")
                }
            };
            (NoticeKind::Error, text)
        }
        HardwareCodecMode::ProbeUnavailable => {
            let text = match status.source {
                HardwareCodecSource::HostService => {
                    "后台系统服务硬件编解码检测暂时未完成，当前暂用软件编码"
                }
                HardwareCodecSource::Both => {
                    "本机与后台系统服务硬件编解码检测暂时未完成，当前暂用软件编解码"
                }
                HardwareCodecSource::Local => {
                    "硬件编解码检测暂时未完成，当前暂用软件编解码，可稍后重新检测"
                }
            };
            (NoticeKind::Info, text.to_owned())
        }
        HardwareCodecMode::PlatformUnsupported => (
            NoticeKind::Info,
            platform_unsupported_subtitle(status).to_owned(),
        ),
        HardwareCodecMode::NoHardwareDetected => (
            NoticeKind::Info,
            "未检测到可用 GPU 硬件编解码器，当前使用软件编解码".to_owned(),
        ),
        HardwareCodecMode::DisabledByUser => {
            (NoticeKind::Info, "当前保持软件编解码模式".to_owned())
        }
        HardwareCodecMode::DisabledByPolicy => {
            let text = if status.service_delegated {
                match (status.source, status.hw_encoder, status.hw_decoder) {
                    (HardwareCodecSource::HostService, _, true) => {
                        "硬件加速部分受限：本机硬件解码可用，后台编码受策略禁用"
                    }
                    (HardwareCodecSource::Local, true, _) => {
                        "硬件加速部分受限：本机解码受策略禁用，后台硬件编码可用"
                    }
                    (HardwareCodecSource::Both, _, _) => {
                        "本机与后台系统服务均受策略禁用，当前使用软件编解码"
                    }
                    (HardwareCodecSource::HostService, _, false) => {
                        "后台编码受策略禁用，当前使用软件编解码"
                    }
                    _ => "硬件编解码已受外部管理策略禁用，当前使用软件编解码",
                }
            } else {
                "硬件编解码已受外部管理策略禁用，当前使用软件编解码"
            };
            (NoticeKind::Info, text.to_owned())
        }
        HardwareCodecMode::DisabledByEnvOrCli => {
            let text = if status.service_delegated {
                match (status.source, status.hw_encoder, status.hw_decoder) {
                    (HardwareCodecSource::HostService, _, true) => {
                        "硬件加速部分受限：后台系统服务已被外部禁用，本机硬件解码可用"
                    }
                    (HardwareCodecSource::Local, true, _) => {
                        "硬件加速部分受限：本机已被外部禁用，后台硬件编码可用"
                    }
                    (HardwareCodecSource::Both, _, _) => {
                        "本机与后台系统服务均已被外部禁用，当前使用软件编解码"
                    }
                    (HardwareCodecSource::HostService, _, false) => {
                        "后台系统服务已被外部禁用，当前使用软件编码"
                    }
                    _ => "硬件编解码加速已被启动参数或环境变量禁用，当前使用软件编解码",
                }
            } else {
                "硬件编解码加速已被启动参数或环境变量禁用，当前使用软件编解码"
            };
            (NoticeKind::Info, text.to_owned())
        }
    }
}
