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
                "Local hardware decoding available; background encoding is disabled by policy (read-only)"
            }
            (true, HardwareCodecSource::HostService, _, false) => {
                "Background encoding is disabled by policy; software encoding is in use"
            }
            (true, HardwareCodecSource::Local, true, _) => {
                "Local decoding is disabled by policy; background hardware encoding is available (read-only)"
            }
            (true, HardwareCodecSource::Both, _, _) => {
                "Both this computer and the background system service are disabled by policy; software encoding is in use"
            }
            _ => {
                "Hardware encoding is disabled by an external management policy; software encoding is in use"
            }
        };
    }
    match (
        status.service_delegated,
        status.source,
        status.hw_encoder,
        status.hw_decoder,
    ) {
        (true, HardwareCodecSource::HostService, _, true) => {
            "The background system service has been disabled externally; local hardware decoding is available (read-only)"
        }
        (true, HardwareCodecSource::HostService, _, false) => {
            "The background system service has been disabled by a launch argument or environment variable; software encoding is in use"
        }
        (true, HardwareCodecSource::Local, true, _) => {
            "This computer has been disabled by a launch argument or environment variable; background hardware encoding is available (read-only)"
        }
        (true, HardwareCodecSource::Both, _, _) => {
            "Both this computer and the background system service are disabled externally; software encoding is in use"
        }
        _ => {
            "Disabled by a launch argument or environment variable (NNDESK_DISABLE_HW_CODEC); software encoding is in use"
        }
    }
}

/// 平台不支持文案的单一来源，设置行与操作结果通知共用，避免两处角色描述漂移。
pub(super) fn platform_unsupported_subtitle(status: &HardwareCodecStatusSnapshot) -> &'static str {
    match (status.service_delegated, status.source, status.hw_decoder) {
        (true, HardwareCodecSource::HostService, true) => {
            "The background service platform does not support hardware encoding yet; local hardware decoding is available (software encode / hardware decode)"
        }
        (true, HardwareCodecSource::HostService, false) => {
            "The background service platform does not support hardware encoding yet; software encoding is in use"
        }
        (true, HardwareCodecSource::Local, _) if status.hw_encoder => {
            "This platform does not support hardware decoding yet; background hardware encoding is available (hardware encode / software decode)"
        }
        _ => "This platform does not support hardware encoding yet; software encoding is in use",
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
            "Local detection finished; the background system service is not connected yet"
                .to_owned(),
        );
    }
    if status.service_delegated && status.service_legacy_no_codec_dto {
        let text = if status.hw_decoder {
            "The background system service version cannot report hardware encoding capability; local hardware decoding is available"
        } else {
            "The background system service version cannot report hardware encoding capability; software decoding is used locally for now"
        };
        return (NoticeKind::Info, text.to_owned());
    }
    match status.mode {
        HardwareCodecMode::Active => match (status.hw_encoder, status.hw_decoder) {
            (true, true) => (NoticeKind::Success, "Hardware encoding acceleration ready".to_owned()),
            (false, true) => (
                NoticeKind::Info,
                if status.service_delegated {
                    "Hardware acceleration partly available: the background uses software encoding for now, local hardware decoding is available"
                } else {
                    "Hardware acceleration partly available: local hardware decoding is available, encoding uses software for now"
                }
                .to_owned(),
            ),
            (true, false) => (
                NoticeKind::Info,
                if status.service_delegated {
                    "Hardware acceleration partly available: background hardware encoding is available, software decoding is used locally for now"
                } else {
                    "Hardware acceleration partly available: hardware encoding is available, software decoding is used locally for now"
                }
                .to_owned(),
            ),
            (false, false) => (
                NoticeKind::Info,
                "No usable GPU hardware codec detected; software encoding is in use".to_owned(),
            ),
        },
        HardwareCodecMode::DriverFaultFallback => {
            let code = status
                .fault_code_hex
                .as_deref()
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            let text = match status.source {
                HardwareCodecSource::HostService => {
                    format!("The background system service detected a graphics driver fault{code}; switched to software encoding to prevent crashes")
                }
                HardwareCodecSource::Both => {
                    format!("Both this computer and the background system service detected a graphics driver fault{code}; software encoding is kept to prevent crashes")
                }
                HardwareCodecSource::Local => {
                    format!("The graphics driver still has a fault{code}; software encoding is kept to prevent crashes")
                }
            };
            (NoticeKind::Error, text)
        }
        HardwareCodecMode::ProbeUnavailable => {
            let text = match status.source {
                HardwareCodecSource::HostService => {
                    "Hardware encoding detection by the background system service has not finished yet; software encoding is used for now"
                }
                HardwareCodecSource::Both => {
                    "Hardware encoding detection by this computer and the background system service has not finished yet; software encoding is used for now"
                }
                HardwareCodecSource::Local => {
                    "Hardware encoding detection has not finished yet; software encoding is used for now. You can detect again later"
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
            "No usable GPU hardware codec detected; software encoding is in use".to_owned(),
        ),
        HardwareCodecMode::DisabledByUser => {
            (NoticeKind::Info, "Staying in software encoding mode".to_owned())
        }
        HardwareCodecMode::DisabledByPolicy => {
            let text = if status.service_delegated {
                match (status.source, status.hw_encoder, status.hw_decoder) {
                    (HardwareCodecSource::HostService, _, true) => {
                        "Hardware acceleration partly limited: local hardware decoding is available, background encoding is disabled by policy"
                    }
                    (HardwareCodecSource::Local, true, _) => {
                        "Hardware acceleration partly limited: local decoding is disabled by policy, background hardware encoding is available"
                    }
                    (HardwareCodecSource::Both, _, _) => {
                        "Both this computer and the background system service are disabled by policy; software encoding is in use"
                    }
                    (HardwareCodecSource::HostService, _, false) => {
                        "Background encoding is disabled by policy; software encoding is in use"
                    }
                    _ => "Hardware encoding is disabled by an external management policy; software encoding is in use",
                }
            } else {
                "Hardware encoding is disabled by an external management policy; software encoding is in use"
            };
            (NoticeKind::Info, text.to_owned())
        }
        HardwareCodecMode::DisabledByEnvOrCli => {
            let text = if status.service_delegated {
                match (status.source, status.hw_encoder, status.hw_decoder) {
                    (HardwareCodecSource::HostService, _, true) => {
                        "Hardware acceleration partly limited: the background system service has been disabled externally, local hardware decoding is available"
                    }
                    (HardwareCodecSource::Local, true, _) => {
                        "Hardware acceleration partly limited: this computer has been disabled externally, background hardware encoding is available"
                    }
                    (HardwareCodecSource::Both, _, _) => {
                        "Both this computer and the background system service have been disabled externally; software encoding is in use"
                    }
                    (HardwareCodecSource::HostService, _, false) => {
                        "The background system service has been disabled externally; software encoding is in use"
                    }
                    _ => "Hardware encoding acceleration has been disabled by a launch argument or environment variable; software encoding is in use",
                }
            } else {
                "Hardware encoding acceleration has been disabled by a launch argument or environment variable; software encoding is in use"
            };
            (NoticeKind::Info, text.to_owned())
        }
    }
}
