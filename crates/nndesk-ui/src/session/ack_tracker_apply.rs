//! `SystemControlAckTracker::apply_ack` 的全量协议 `SystemControlKind` 真实回执提交分支。
//!
//! 拆离自 `session/ack_tracker.rs` 以保持单文件 `<500` 行高内聚，覆盖 v3 新增的多虚拟屏槽位、
//! 单连接多屏订阅、安全中转、音频端点切换与 4:4:4/HDR 硬件互斥通知。
//!
//! @author kongweiguang

use nndesk_application::{RemotePowerAction, SystemControlKind};
use nndesk_domain::PrivacyScreenMode;

use crate::{
    bridge::SystemControlAck,
    session::ack_tracker::{AckOutcome, BannerTone, SystemControlAckTracker},
};

impl SystemControlAckTracker {
    /// 挂载和独占屏共用回执类型。挂载确认后只等拓扑，重复回执或迟到的拔除结果不再改变本次等待。
    pub fn apply_ack(&mut self, ack: &SystemControlAck) -> AckOutcome {
        let custom_detail = ack
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match ack.action {
            SystemControlKind::PrivacyScreen => {
                let target = self.pending_privacy_screen.take().map(|op| op.target);
                let Some(committed) = target else {
                    // 无挂起请求的重复/迟到回执（无论成功或拒绝）一律静默忽略：
                    // 绝不靠当前状态反推目标而翻转已提交模式，也不重复刷错误横幅。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if ack.accepted {
                    self.commit_privacy_mode(committed);
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        match committed {
                            PrivacyScreenMode::Off => "防窥模式已关闭",
                            PrivacyScreenMode::BlackoutCurtain => "隐私黑屏已开启",
                            PrivacyScreenMode::MonitorPowerOff => "已关闭远端物理屏",
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端防窥模式操作失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换防窥模式".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::LockRemoteInput => {
                let target = self.pending_remote_input_lock.take().map(|op| op.target);
                let Some(committed) = target else {
                    // 无挂起请求的重复/迟到回执不得按当前态取反，静默忽略。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if ack.accepted {
                    self.remote_input_locked = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已锁定远端键鼠".to_owned()
                        } else {
                            "已解锁远端键鼠".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("锁定远端键鼠失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换键鼠锁定".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MuteHostAudio => {
                let target = self.pending_host_mute.take().map(|op| op.target);
                let Some(committed) = target else {
                    // 无挂起请求的重复/迟到回执不得翻转静音状态，静默忽略。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if ack.accepted {
                    self.host_muted = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已静音远端扬声器".to_owned()
                        } else {
                            "已恢复远端扬声器外放".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端静音切换失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换静音状态".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MicPassthrough => {
                let target = self.pending_mic_passthrough.take().map(|op| op.target);
                if ack.accepted {
                    if let Some(committed) = target {
                        self.mic_passthrough_enabled = committed;
                        if committed {
                            self.voice_intercom_enabled = false;
                            self.pending_voice_intercom = None;
                        }
                        let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            if committed {
                                "虚拟麦克风已开启".to_owned()
                            } else {
                                "虚拟麦克风已关闭".to_owned()
                            }
                        });
                        AckOutcome::simple(BannerTone::Success, msg)
                    } else {
                        // 无 pending 时收到后台关麦确认或迟到的成功回执：绝不盲翻转开关，
                        // 且在无附带 detail 时返回空串静默忽略，避免覆盖用户刚看到的掉麦/失败红色告警横幅
                        let msg = custom_detail.map(str::to_owned).unwrap_or_default();
                        AckOutcome::simple(BannerTone::Info, msg)
                    }
                } else if target.is_none() {
                    // 无 pending 的主动故障回执（如运行期本地 USB 麦拔出或上行中断）：强制归位关麦，避免开关永久卡死
                    self.mic_passthrough_enabled = false;
                    let msg = custom_detail
                        .map(|d| {
                            if d.contains("虚拟麦克风") {
                                d.to_owned()
                            } else {
                                format!("虚拟麦克风已中断：{d}")
                            }
                        })
                        .unwrap_or_else(|| "虚拟麦克风运行中断，已自动关闭".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("虚拟麦克风切换失败：{d}"))
                        .unwrap_or_else(|| "被控端未配置虚拟声卡或拒绝开启虚拟麦克风".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::VoiceIntercom => {
                let target = self.pending_voice_intercom.take().map(|op| op.target);
                if ack.accepted {
                    if let Some(committed) = target {
                        self.voice_intercom_enabled = committed;
                        if committed {
                            self.mic_passthrough_enabled = false;
                            self.pending_mic_passthrough = None;
                        }
                        let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            if committed {
                                "语音对讲已开启".to_owned()
                            } else {
                                "语音对讲已关闭".to_owned()
                            }
                        });
                        AckOutcome::simple(BannerTone::Success, msg)
                    } else {
                        // 无 pending 时收到后台关对讲确认或迟到的成功回执：绝不盲翻转开关，
                        // 且在无附带 detail 时返回空串静默忽略，避免覆盖用户刚看到的掉麦/失败红色告警横幅
                        let msg = custom_detail.map(str::to_owned).unwrap_or_default();
                        AckOutcome::simple(BannerTone::Info, msg)
                    }
                } else if target.is_none() {
                    // 无 pending 的主动故障回执（如运行期本地麦拔出或上行中断）：强制归位关对讲，避免开关永久卡死
                    self.voice_intercom_enabled = false;
                    let msg = custom_detail
                        .map(|d| {
                            if d.contains("语音对讲") {
                                d.to_owned()
                            } else {
                                format!("语音对讲已中断：{d}")
                            }
                        })
                        .unwrap_or_else(|| "语音对讲运行中断，已自动关闭".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("语音对讲切换失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝开启语音对讲".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::HardwareCodec => {
                let target = self.pending_hardware_codec.take().map(|op| op.target);
                let Some(committed) = target else {
                    // 无挂起请求的重复/迟到回执不得翻转编解码偏好，静默忽略。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if ack.accepted {
                    self.hardware_codec_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "本次会话已启用硬件编解码".to_owned()
                        } else {
                            "本次会话已切换为软件编解码".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("切换硬件编解码失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持切换硬件编解码".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::VirtualDisplay | SystemControlKind::AttachVirtualDisplay => {
                if self.pending_virtual_display.is_none()
                    || self.pending_attach.as_ref().is_some_and(|op| op.accepted)
                {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                if ack.accepted
                    && let Some(attach) = &mut self.pending_attach
                {
                    attach.accepted = true;
                    return AckOutcome {
                        tone: BannerTone::Info,
                        message: super::WAITING_FOR_VIRTUAL_TOPOLOGY.to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    };
                }
                self.clear_virtual_display();
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("虚拟显示器已启用").to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("启用虚拟屏失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝创建虚拟显示器".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DetachVirtualDisplay => {
                if self.pending_attach.is_some() || self.pending_virtual_display.is_none() {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                self.pending_virtual_display = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("已单独销毁选中的虚拟显示器"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("销毁虚拟显示器失败：{d}"))
                        .unwrap_or_else(|| "被控端未能销毁目标虚拟显示器".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::RestoreDisplays => {
                if self.pending_restore_displays.take().is_none() {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("已恢复物理显示器拓扑").to_owned(),
                        virtual_display_accepted: false,
                        displays_restored: true,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("恢复物理显示器失败：{d}"))
                        .unwrap_or_else(|| "被控端未能恢复物理显示器拓扑".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::SubscribeDisplay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "已订阅独立副屏画面流"
                } else {
                    "订阅副屏画面流失败"
                }),
            ),
            SystemControlKind::UnsubscribeDisplay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Info
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "副屏已合并回主窗口"
                } else {
                    "取消订阅副屏失败"
                }),
            ),
            SystemControlKind::DisplayMode => {
                self.pending_display_mode = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("远端显示器分辨率已切换"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("切换远端分辨率失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝切换目标分辨率".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DisplayScale => {
                self.pending_display_scale = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("远端显示器缩放比例已生效"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("修改远端缩放失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝修改缩放比例".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::ForceRelay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "加密中转策略已生效"
                } else {
                    "切换加密中转失败"
                }),
            ),
            SystemControlKind::SelectAudioOutputDevice => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "音频输出设备已切换"
                } else {
                    "切换音频输出设备失败"
                }),
            ),
            SystemControlKind::SelectAudioInputDevice => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "麦克风输入设备已切换"
                } else {
                    "切换麦克风输入设备失败"
                }),
            ),
            SystemControlKind::ColorFormatMutualExclusion => AckOutcome::simple(
                BannerTone::Info,
                custom_detail.unwrap_or("锐利 4:4:4 与 10-bit HDR 硬件互斥，已自动协调色彩位深"),
            ),
            SystemControlKind::LaunchApp => {
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("已在远端启动应用"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("远端启动应用失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝启动指定应用".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::InputElevationRequired
            | SystemControlKind::EnableHostService
            | SystemControlKind::HostServiceTakeover => self.apply_input_elevation_ack(ack, false),
            SystemControlKind::PowerAction(power) => {
                let action_label = match power {
                    RemotePowerAction::LockScreen => "远端锁屏",
                    RemotePowerAction::SignOut => "注销远端会话",
                    RemotePowerAction::Restart => "重启远端设备",
                    RemotePowerAction::Shutdown => "关闭远端设备",
                    RemotePowerAction::SendCtrlAltDel => "发送 Ctrl+Alt+Del",
                };
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("被控端已执行：{action_label}")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("{action_label}失败：{d}"))
                        .unwrap_or_else(|| format!("被控端拒绝执行：{action_label}"));
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
        }
    }

    /// 区分被动 UIPI 拦截/恢复探测与用户主动点击「启用高权限控制」触发的 `InputElevationRequired` 回执。
    ///
    /// 设计原因与约束：委托 `uipi_elevation_model::evaluate_input_elevation_outcome` 单一真值，
    /// 确保被动 `SendInput / UIPI` 阻断探测包无论何时到达均保持空消息静默，主动提权回执给出清晰中文反馈。
    pub fn apply_input_elevation_ack(
        &mut self,
        ack: &SystemControlAck,
        was_explicitly_requested: bool,
    ) -> AckOutcome {
        crate::session::uipi_elevation_model::evaluate_input_elevation_outcome(
            ack,
            was_explicitly_requested,
        )
    }
}
