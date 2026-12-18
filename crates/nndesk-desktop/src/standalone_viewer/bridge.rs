//! 窗口回调只投递用户意图，由单写者校验连接和窗口代次。
//! @author kongweiguang

use nndesk_domain::{QuickLaunchApp, SessionId};
use nndesk_protocol::RemoteAppWindowCommand;
use nndesk_ui::{AppWindowInputEvent, AppWindowQualityPreset, StandaloneAppWindowBridge};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

/// 输入所有权身份独立于视频 Ticket；普通 Catalog→Bound 重绑期间可以没有新 Ticket。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InputContinuity {
    pub connection_generation: u64,
    pub window_id: u64,
    pub input_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Ticket {
    pub connection_generation: u64,
    pub window_id: u64,
    pub generation: u64,
    pub stream_slot: Option<u16>,
    pub input_epoch: u64,
}

pub(crate) enum Intent {
    Launch(QuickLaunchApp),
    Input {
        shell: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        event: AppWindowInputEvent,
        /// 粘贴触发键：串行写者必须先在同一控制流上完成剪贴板抢同步，再发送本次输入。
        pre_paste: bool,
    },
    Command(SessionId, Option<Ticket>, RemoteAppWindowCommand),
    RequestIdr(SessionId, Option<Ticket>),
    Quality(SessionId, AppWindowQualityPreset),
    Clipboard(bool),
    Reconnect(SessionId),
    Relaunch(SessionId),
    Select(SessionId, Option<u64>, u64),
    Cancel(SessionId),
    Detach(SessionId),
}

pub(crate) struct Bridge {
    pub shell_id: SessionId,
    pub sender: UnboundedSender<Intent>,
    pub ticket: Option<Ticket>,
    pub continuity: Option<InputContinuity>,
    pub candidate_request: Option<u64>,
}

impl Bridge {
    /// 回调只持有发送端，窗口关闭不会延长设备连接的生命周期。
    pub fn new(
        shell_id: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        candidate_request: Option<u64>,
        sender: UnboundedSender<Intent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            shell_id,
            ticket,
            continuity,
            candidate_request,
            sender,
        })
    }
}

impl StandaloneAppWindowBridge for Bridge {
    /// 可靠输入保持原始事件顺序，真实绑定由消费端在发送前重新检查。
    /// 粘贴触发键在此标记，由串行写者在发送 `AppWindowInput(V Pressed)` 前先完成抢同步。
    fn send_input(&self, event: AppWindowInputEvent) {
        let _ = self.sender.send(Intent::Input {
            shell: self.shell_id,
            ticket: self.ticket,
            continuity: self.continuity,
            pre_paste: is_paste_input(&event),
            event,
        });
    }
    /// 预览和最终提交沿同一队列，最终尺寸不能被合并丢失。
    fn request_resize(&self, width: u32, height: u32, commit: bool) {
        let _ = self.sender.send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::Resize {
                width,
                height,
                commit,
            },
        ));
    }
    /// 焦点请求在宿主验证窗口归属后才允许激活。
    fn request_focus(&self) {
        let _ = self.sender.send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::Focus,
        ));
    }
    /// 首帧重试只请求当前绑定关键帧，不触发激活或换代。
    fn request_keyframe(&self) {
        let _ = self
            .sender
            .send(Intent::RequestIdr(self.shell_id, self.ticket));
    }
    /// 最小化恢复与原始尺寸恢复使用不同协议命令。
    fn request_restore_window(&self) {
        let _ = self.sender.send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::Restore,
        ));
    }
    /// 原始位置由宿主账本持有，客户端不自行猜测坐标。
    fn request_restore_original_bounds(&self) {
        let _ = self.sender.send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::RestoreOriginalBounds,
        ));
    }
    /// 画质策略在会话层统一修改，避免多个窗口分别创建连接。
    fn set_quality_preset(&self, preset: AppWindowQualityPreset) {
        let _ = self.sender.send(Intent::Quality(self.shell_id, preset));
    }
    /// 剪贴板开关为设备连接级共享状态。
    fn set_clipboard_enabled(&self, enabled: bool) {
        let _ = self.sender.send(Intent::Clipboard(enabled));
    }
    /// 用户显式重试也通过单写者串行，避免并发拨号。
    fn reconnect(&self) {
        let _ = self.sender.send(Intent::Reconnect(self.shell_id));
    }
    /// 明确的重新打开操作允许按普通启动流程执行。
    fn relaunch(&self) {
        let _ = self.sender.send(Intent::Relaunch(self.shell_id));
    }
    /// 候选编号只在本次连接有效，消息消费者还需检查当前请求。
    fn select_candidate(&self, window_id: u64) {
        let _ = self.sender.send(Intent::Select(
            self.shell_id,
            self.candidate_request,
            window_id,
        ));
    }
    /// 取消只撤销请求，不能终止远端已经创建的进程。
    fn cancel_launch(&self) {
        let _ = self.sender.send(Intent::Cancel(self.shell_id));
    }
    /// 用户关闭只解绑窗口，并在最后一个壳释放时回收连接。
    fn detach_and_close(&self) {
        let _ = self.sender.send(Intent::Detach(self.shell_id));
    }
}

/// 判断单应用输入是否为粘贴组合键按下（`Ctrl+V` / `Cmd+V`），与桌面钩子保持同一识别口径。
///
/// 设计原因：RemoteApp 的钩子与 GPUI 两条路径都经此处入队，集中识别才能保证两者行为一致。
pub(crate) fn is_paste_input(event: &AppWindowInputEvent) -> bool {
    const HID_KEY_V: u16 = 0x19;
    matches!(
        event,
        AppWindowInputEvent::Key {
            hid_usage: Some(hid),
            state: nndesk_protocol::KeyState::Pressed,
            modifiers,
            ..
        } if *hid == HID_KEY_V
            && (modifiers.contains(nndesk_protocol::ModifierFlags::CTRL)
                || modifiers.contains(nndesk_protocol::ModifierFlags::META))
    )
}

/// 枚举逐项转换，避免意外将释放事件映射成普通按键。
pub(crate) fn wire_input(event: AppWindowInputEvent) -> nndesk_protocol::AppWindowInputEvent {
    use nndesk_protocol::AppWindowInputEvent as Wire;
    match event {
        AppWindowInputEvent::Pointer { pos } => Wire::Pointer { pos },
        AppWindowInputEvent::Button { pos, button, state } => Wire::Button { pos, button, state },
        AppWindowInputEvent::Wheel {
            pos,
            delta_x,
            delta_y,
            high_resolution,
        } => Wire::Wheel {
            pos,
            delta_x,
            delta_y,
            high_resolution,
        },
        AppWindowInputEvent::Key {
            scancode,
            hid_usage,
            state,
            modifiers,
        } => Wire::Key {
            scancode,
            hid_usage,
            state,
            modifiers,
        },
        AppWindowInputEvent::Text { text } => Wire::Text { text },
        AppWindowInputEvent::ReleaseAllModifiers => Wire::ReleaseAll,
    }
}
