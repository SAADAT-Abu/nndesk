//! 硬件编解码开关、重测异步动作与操作级错误恢复。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::Context;

pub use crate::console::settings_hw_codec::{
    can_reprobe_hardware_codecs, can_toggle_hardware_codec,
};
use crate::{
    bridge::HardwareCodecStatusSnapshot,
    console::{
        MainConsoleView, NoticeKind, SettingsSyncOperation,
        settings_hw_codec::{self, HardwareCodecBusyKind},
    },
};

impl MainConsoleView {
    /// 协调切换「硬件编解码加速」全局开关：后台落盘偏好、本机安全切换、串行等待服务同步并据实提示。
    pub(crate) fn toggle_hardware_codec_async(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !can_toggle_hardware_codec(&self.hardware_codec_status)
            || self.hardware_codec_busy.is_some()
        {
            return;
        }
        self.hardware_codec_busy = Some(if enabled {
            HardwareCodecBusyKind::Enabling
        } else {
            HardwareCodecBusyKind::Disabling
        });
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.set_hardware_codec_enabled(enabled) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.hardware_codec_busy = None;
                // 偏好已由桥接持久化（即使服务 IPC 失败也保留用户意图），始终以落盘快照回显。
                view.ui_prefs = view.bridge.ui_preferences();
                view.hardware_codec_status = view.bridge.hardware_codec_status();
                match res {
                    Ok(status) => {
                        view.hardware_codec_status = status.clone();
                        view.settings_save_error = None;
                        view.recover_settings_sync_error_if_converged();
                        view.settings_status_note = Some("Preferences saved automatically".to_owned());
                        if enabled {
                            view.show_hardware_codec_outcome_notice(&status, cx);
                        } else {
                            view.show_notice(
                                NoticeKind::Info,
                                "Hardware codec acceleration disabled; new sessions will use OpenH264 software encoding",
                                cx,
                            );
                        }
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        if let Some(revision) = err.config_revision {
                            view.settings_save_error = None;
                            view.set_settings_sync_error_for_revision(
                                revision,
                                err.message.clone(),
                            );
                        } else {
                            // 本机落盘失败不冒充服务 revision 错误，也不清除已有的同步错误。
                            view.settings_save_error = Some(err.message.clone());
                        }
                        view.show_notice(NoticeKind::Error, err.message, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 按权威状态角色与时真实提示结果，绝不对部分加速/旧版服务/离线服务宣称完整就绪。
    fn show_hardware_codec_outcome_notice(
        &mut self,
        status: &HardwareCodecStatusSnapshot,
        cx: &mut Context<Self>,
    ) {
        let (kind, text) = settings_hw_codec::describe_hardware_codec_outcome_notice(status);
        self.show_notice(kind, text, cx);
    }

    /// 在后台线程触发强制跨进程硬件编解码重新检测，完成后更新设置状态并给出明确中文反馈。
    pub(crate) fn reprobe_hardware_codecs_async(&mut self, cx: &mut Context<Self>) {
        if !can_reprobe_hardware_codecs(&self.hardware_codec_status)
            || self.hardware_codec_busy.is_some()
        {
            return;
        }
        self.hardware_codec_busy = Some(HardwareCodecBusyKind::Reprobing);
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.reprobe_hardware_codecs() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.hardware_codec_busy = None;
                // 即使服务侧重测失败，也先同步已刷新的本机权威状态。
                view.hardware_codec_status = view.bridge.hardware_codec_status();
                match res {
                    Ok(status) => {
                        view.hardware_codec_status = status.clone();
                        view.settings_save_error = None;
                        view.complete_settings_sync_operation(
                            SettingsSyncOperation::ReprobeHardwareCodecs,
                        );
                        view.settings_status_note =
                            Some("Hardware codec capabilities detected again".to_owned());
                        view.show_hardware_codec_outcome_notice(&status, cx);
                    }
                    Err(err) => {
                        view.settings_status_note = None;
                        view.set_settings_sync_error_for_operation(
                            err.clone(),
                            SettingsSyncOperation::ReprobeHardwareCodecs,
                        );
                        view.show_notice(
                            NoticeKind::Error,
                            format!("Failed to detect hardware codecs again: {err}"),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
