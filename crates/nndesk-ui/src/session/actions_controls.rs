//! 远程桌面会话窗口的画质、自定义码率滑块、加密中转、音频/麦克风设备热切与挂起回执超时巡检命令。
//!
//! 全部能力敏感操作严格经由 `HostPlatformCapabilities` 门控并在挂起期间屏蔽重复点击，杜绝状态反转。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use nndesk_domain::{ChromaSubsampling, ColorDepth, StreamProfile, VideoCodecKind};

use crate::session::{
    RemoteSessionView, TopbarPopover,
    capabilities::{BannerTone, SYSTEM_CONTROL_ACK_TIMEOUT, SessionFeature},
    capture_policy::should_auto_unmute_on_volume_change,
    control_center::ControlCenterState,
    control_center_quality::BitrateChoice,
};

/// 切换紧凑小窗模式成功后统一关闭会遮挡 `520×340` 画布的弹层状态（控制中心与全部顶栏互斥弹层）。
///
/// 设计原因：进入 `520×340` 小窗模式若保留打开中的控制中心或顶栏弹层，浮层会覆盖近 90% 画面；
/// 抽离为无 GPUI `Context` 依赖的纯状态辅助函数，既由 `toggle_mini_window_mode` 调用，又便于外置回归测试确定性验证。
pub fn close_blocking_popovers_for_mini_mode(
    control_center: &mut ControlCenterState,
    active_topbar_popover: &mut Option<TopbarPopover>,
) {
    control_center.close_menu();
    *active_topbar_popover = None;
}

impl RemoteSessionView {
    /// 启动一次 8 秒后触发的挂起 Ack 超时巡检，确保静态画面无帧刷新时超时告警仍可按期弹出。
    pub(crate) fn schedule_pending_ack_timeout_check(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SYSTEM_CONTROL_ACK_TIMEOUT + Duration::from_millis(50))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.expire_stale_pending_acks(cx);
            });
        })
        .detach();
    }

    /// 由回执状态机按各自期限清理挂起请求，其他控制超时不能取消正在等待拓扑的挂载。
    /// 若虚拟麦克风或语音对讲超时，同步通知底层重置 `mic_requested` / `voice_intercom_requested`。
    pub(crate) fn expire_stale_pending_acks(&mut self, cx: &mut Context<Self>) {
        let before = self.control_ack_snapshot();
        if !before.has_any_pending() {
            return;
        }
        let had_pending_mic = before.pending_mic_passthrough.is_some();
        let had_pending_intercom = before.pending_voice_intercom.is_some();
        let had_pending_virtual = before.pending_virtual_display.is_some();
        let (expired, after) = self.with_control_ack(|ack| {
            let expired = ack.expire_stale_pending(Instant::now());
            (expired, ack.clone())
        });
        if expired.is_empty() {
            return;
        }
        let voice_timed_out = (had_pending_mic && after.pending_mic_passthrough.is_none())
            || (had_pending_intercom && after.pending_voice_intercom.is_none());
        if voice_timed_out {
            self.bridge.clear_pending_voice_requests();
        }
        if had_pending_virtual && after.pending_virtual_display.is_none() {
            self.pending_virtual_display_preset = None;
        }
        for outcome in expired {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        }
    }

    /// 热更新串流配置并在成功后展示指定提示文案。
    pub(crate) fn apply_profile_with_note(
        &mut self,
        profile: StreamProfile,
        success_note: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let cursor_changed = self.snapshot.profile.cursor_mode != profile.cursor_mode;
        match self.bridge.update_profile(profile.clone()) {
            Ok(()) => {
                self.snapshot.profile = profile;
                if cursor_changed {
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                }
                self.show_banner_note(success_note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 显式切换码率档位并更新 `bitrate_choice` 与 `custom_bitrate_enabled`；仅在桥接成功提交后落库状态，防止 UI 与底层分裂。
    pub(crate) fn select_bitrate_choice(
        &mut self,
        choice: BitrateChoice,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut next = self.snapshot.profile.clone();
        choice.apply_to_profile(&mut next);
        let note = match choice {
            BitrateChoice::Auto => "Bitrate policy: auto adaptive".to_owned(),
            BitrateChoice::Preset(kbps) => format!("Bitrate policy: {} Mbps", kbps / 1_000),
            BitrateChoice::Custom(kbps) => format!("Custom bitrate applied: {} Mbps", kbps / 1_000),
        };
        let cursor_changed = self.snapshot.profile.cursor_mode != next.cursor_mode;
        match self.bridge.update_profile(next.clone()) {
            Ok(()) => {
                self.bitrate_choice = choice;
                self.custom_bitrate_enabled = matches!(choice, BitrateChoice::Custom(_));
                self.custom_bitrate_preview_mbps = choice.display_mbps();
                self.snapshot.profile = next;
                if cursor_changed {
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                }
                self.show_banner_note(note, cx);
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 切换「启用自定义码率」开关：仅在 `bridge.update_profile` 成功后才提交 `custom_bitrate_enabled` 与滑块值，
    /// 开启时按当前滑块预览值下发，关闭时平滑回到「自动」档位。
    pub(crate) fn toggle_custom_bitrate_mode(
        &mut self,
        enabled: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let mbps = self.custom_bitrate_preview_mbps.clamp(
            BitrateChoice::MIN_CUSTOM_MBPS,
            BitrateChoice::MAX_CUSTOM_MBPS,
        );
        let target = if enabled {
            BitrateChoice::Custom(mbps * 1_000)
        } else {
            BitrateChoice::Auto
        };
        if self.select_bitrate_choice(target, cx)
            && let Some(window) = window
        {
            let synced_mbps = self.bitrate_choice.display_mbps() as f32;
            self.custom_bitrate_slider.update(cx, |s, cx| {
                s.set_value(synced_mbps, window, cx);
            });
        }
    }

    /// 切换本次远控会话的「优先加密中转」开关。
    pub(crate) fn toggle_force_relay(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.force_relay_pending.is_some() {
            return;
        }
        match self.bridge.set_force_relay(enabled) {
            Ok(()) => {
                self.force_relay_enabled = enabled;
                self.force_relay_pending = Some(enabled);
                self.show_banner_note(
                    if enabled {
                        "Switching to the encrypted relay…"
                    } else {
                        "Restoring direct-first mode…"
                    },
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 一键切换高刷游戏模式（`StreamProfile::high_refresh_game()` / 恢复先前配置）：
    /// 进入与退出均同步回显自定义码率滑块，且退出时仅在 `bridge.update_profile` 成功后才消费 `pre_game_profile`。
    pub(crate) fn toggle_game_mode(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if !self.game_mode_active {
            let prev = (self.snapshot.profile.clone(), self.bitrate_choice);
            let mut game = StreamProfile::high_refresh_game();
            if !self.control_ack_snapshot().hardware_codec_enabled {
                game.preferred_codec = VideoCodecKind::H264;
                game.chroma = ChromaSubsampling::Yuv420;
                game.color_depth = ColorDepth::Bit8;
            }
            match self.bridge.update_profile(game.clone()) {
                Ok(()) => {
                    self.pre_game_profile = Some(prev);
                    self.game_mode_active = true;
                    let game_choice = BitrateChoice::Custom(game.max_bitrate_kbps);
                    self.bitrate_choice = game_choice;
                    self.custom_bitrate_enabled = true;
                    self.custom_bitrate_preview_mbps = game_choice.display_mbps();
                    self.snapshot.profile = game;
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                    if let Some(window) = window {
                        let mbps = self.custom_bitrate_preview_mbps as f32;
                        self.custom_bitrate_slider.update(cx, |s, cx| {
                            s.set_value(mbps, window, cx);
                        });
                        self.sync_os_input_hooks(window);
                    }
                    self.show_banner_note(
                        "High refresh game mode enabled (144 fps · relative mouse lock for games)",
                        cx,
                    );
                }
                Err(err) => self.show_error_banner(err, cx),
            }
        } else {
            let (restored_profile, restored_bitrate) = self
                .pre_game_profile
                .clone()
                .unwrap_or_else(|| (StreamProfile::balanced(), BitrateChoice::Auto));
            match self.bridge.update_profile(restored_profile.clone()) {
                Ok(()) => {
                    self.pre_game_profile = None;
                    self.game_mode_active = false;
                    self.bitrate_choice = restored_bitrate;
                    self.custom_bitrate_enabled =
                        matches!(restored_bitrate, BitrateChoice::Custom(_));
                    self.custom_bitrate_preview_mbps = restored_bitrate.display_mbps();
                    self.snapshot.profile = restored_profile;
                    self.input_bridge.reset_relative_anchor();
                    self.sync_local_cursor_visibility();
                    if let Some(window) = window {
                        let mbps = self.custom_bitrate_preview_mbps as f32;
                        self.custom_bitrate_slider.update(cx, |s, cx| {
                            s.set_value(mbps, window, cx);
                        });
                        self.sync_os_input_hooks(window);
                    }
                    self.show_banner_note(
                        "Exited high refresh game mode; normal streaming config restored",
                        cx,
                    );
                }
                Err(err) => self.show_error_banner(err, cx),
            }
        }
    }

    /// 切换本次远控会话的硬件编解码开关。
    pub(crate) fn toggle_hardware_codec(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.control_ack_snapshot().pending_hardware_codec.is_some() {
            return;
        }
        match self.bridge.set_hardware_codec(enabled) {
            Ok(()) => {
                let note = self.with_control_ack(|ack| ack.begin_hardware_codec(enabled));
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 快捷切换远端声音接收开关。
    pub(crate) fn toggle_remote_audio(&mut self, cx: &mut Context<Self>) {
        let next = !self.snapshot.profile.audio_enabled;
        self.set_remote_audio_enabled(next, cx);
    }

    /// 显式设置远端声音接收开关。
    pub(crate) fn set_remote_audio_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let decision = self.feature_capability(SessionFeature::SystemAudio);
        if !decision.enabled {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    "System audio capture is not ready on the remote".to_owned()
                }),
                cx,
            );
            return;
        }
        let mut next = self.snapshot.profile.clone();
        next.audio_enabled = enabled;
        self.apply_profile_with_note(
            next,
            if enabled {
                "Playing host audio"
            } else {
                "Local playback muted"
            },
            cx,
        );
    }

    /// 实时调节控制端播放远端系统声音的音量（`0.0..=1.0`）；
    /// 静音态下拖动滑块且值 `> 0` 时自动解除静音并恢复远端声音播放，符合桌面系统直觉。
    pub(crate) fn set_audio_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        let clamped = volume.clamp(0.0, 1.0);
        match self.bridge.set_audio_volume(clamped) {
            Ok(()) => {
                self.audio_volume = clamped;
                if clamped > 0.0 {
                    self.last_nonzero_volume = clamped;
                }
                let audio_supported = self.feature_capability(SessionFeature::SystemAudio).enabled;
                if should_auto_unmute_on_volume_change(
                    self.snapshot.profile.audio_enabled,
                    clamped,
                    audio_supported,
                ) {
                    let mut next = self.snapshot.profile.clone();
                    next.audio_enabled = true;
                    if self.bridge.update_profile(next.clone()).is_ok() {
                        self.snapshot.profile = next;
                    }
                }
                cx.notify();
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 响应声音子菜单内扬声器快捷按钮点击，并在恢复音量时同步 `SliderState`。
    pub(crate) fn toggle_audio_mute_quick(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let audio_enabled = self.snapshot.profile.audio_enabled;
        let vol_pct = (self.audio_volume * 100.0).round().clamp(0.0, 100.0) as u8;
        let restored = if self.last_nonzero_volume > 0.0 {
            self.last_nonzero_volume.clamp(0.01, 1.0)
        } else {
            0.5
        };

        if audio_enabled && vol_pct == 0 {
            self.set_audio_volume(restored, cx);
            if let Some(window) = window {
                self.volume_slider.update(cx, |s, cx| {
                    s.set_value((restored * 100.0).round(), window, cx);
                });
            }
        } else if !audio_enabled && vol_pct == 0 {
            self.set_remote_audio_enabled(true, cx);
            if self.snapshot.profile.audio_enabled {
                self.set_audio_volume(restored, cx);
                if let Some(window) = window {
                    self.volume_slider.update(cx, |s, cx| {
                        s.set_value((restored * 100.0).round(), window, cx);
                    });
                }
            }
        } else {
            if audio_enabled && self.audio_volume > 0.0 {
                self.last_nonzero_volume = self.audio_volume;
            }
            self.toggle_remote_audio(cx);
        }
    }

    /// 热切换本地音频播放输出声卡设备。
    pub(crate) fn select_audio_output_device(
        &mut self,
        device_id: Option<String>,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.select_audio_output_device(device_id.clone()) {
            Ok(()) => {
                self.selected_output_device = device_id;
                self.show_banner_note(format!("Playback output device switched to: {label}"), cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 热切换本地麦克风采集输入设备。
    pub(crate) fn select_audio_input_device(
        &mut self,
        device_id: Option<String>,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.select_audio_input_device(device_id.clone()) {
            Ok(()) => {
                self.selected_input_device = device_id;
                self.show_banner_note(format!("Microphone input device switched to: {label}"), cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换本地麦克风向远端虚拟麦克风透传（与语音对讲互斥，任一通道等待回执期间禁止连点反转；已开启时始终允许关闭）。
    pub(crate) fn toggle_mic_passthrough(&mut self, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_mic_passthrough.is_some()
            || control_ack.pending_voice_intercom.is_some()
        {
            return;
        }
        let next = !control_ack.mic_passthrough_enabled;
        if next {
            let decision = self.feature_capability(SessionFeature::MicPassthrough);
            if !decision.enabled {
                self.show_error_banner(
                    decision.disabled_reason.unwrap_or_else(|| {
                        "The host has no virtual microphone sound card configured. Configure it in “Settings → Drivers” on the host".to_owned()
                    }),
                    cx,
                );
                return;
            }
        }
        match self.bridge.set_mic_passthrough(next) {
            Ok(()) => {
                let note = self.with_control_ack(|ack| ack.begin_mic_passthrough(next));
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 切换通过被控端扬声器实时对话的语音对讲模式（与虚拟麦克风互斥，绝不静默误切；已开启时始终允许关闭）。
    pub(crate) fn toggle_voice_intercom(&mut self, cx: &mut Context<Self>) {
        let control_ack = self.control_ack_snapshot();
        if control_ack.pending_voice_intercom.is_some()
            || control_ack.pending_mic_passthrough.is_some()
        {
            return;
        }
        let next = !control_ack.voice_intercom_enabled;
        if next {
            let decision = self.feature_capability(SessionFeature::VoiceIntercom);
            if !decision.enabled {
                self.show_error_banner(
                    decision.disabled_reason.unwrap_or_else(|| {
                        "The host detected no usable speaker output device, so voice chat is not supported".to_owned()
                    }),
                    cx,
                );
                return;
            }
        }
        match self.bridge.set_voice_intercom(next) {
            Ok(()) => {
                let note = self.with_control_ack(|ack| ack.begin_voice_intercom(next));
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(BannerTone::Info, note, cx);
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }
}
