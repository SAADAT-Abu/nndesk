//! 窗口级意图；由组合根绑定当前代次，不允许 UI 另选桌面或请求关闭远程进程。
//! @author kongweiguang

use nndesk_application::{KeyState, ModifierFlags, MouseButton, NormalizedCoord};

use super::AppWindowQualityPreset;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppWindowInputEvent {
    Pointer {
        pos: NormalizedCoord,
    },
    Button {
        pos: NormalizedCoord,
        button: MouseButton,
        state: KeyState,
    },
    Wheel {
        pos: NormalizedCoord,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
    },
    Key {
        scancode: u32,
        hid_usage: Option<u16>,
        state: KeyState,
        modifiers: ModifierFlags,
    },
    Text {
        text: String,
    },
    ReleaseAllModifiers,
}

/// 回调只投递意图，真实状态由组合根异步回推，避免阻塞 GPUI 或伪造操作成功。
pub trait StandaloneAppWindowBridge: Send + Sync + 'static {
    /// 释放事件须经可靠通道映射为窗口 ReleaseAll，不能被普通输入门禁过滤。
    fn send_input(&self, event: AppWindowInputEvent);
    /// 单位为物理像素，预览可合并，最终提交不可丢弃。
    fn request_resize(&self, width: u32, height: u32, commit: bool);
    /// 只激活当前代理绑定的远端窗口。
    fn request_focus(&self);
    /// 仅请求当前绑定流立即输出关键帧，绝不触发焦点或激活流程。
    fn request_keyframe(&self);
    /// 最小化恢复不同于回滚原始尺寸。
    fn request_restore_window(&self);
    /// 由主机保存初始位置，客户端不猜测远端桌面坐标。
    fn request_restore_original_bounds(&self);
    /// 由组合根映射到实际编码策略。
    fn set_quality_preset(&self, preset: AppWindowQualityPreset);
    /// 双向剪贴板授权仅限本次会话。
    fn set_clipboard_enabled(&self, enabled: bool);
    /// 显式重试，不抢占已有桌面连接。
    fn reconnect(&self);
    /// 仅在用户确认后重新启动远端应用。
    fn relaunch(&self);
    /// 标题可重复，选择必须按窗口标识提交。
    fn select_candidate(&self, window_id: u64);
    /// 只取消在途启动，不终止已运行的程序。
    fn cancel_launch(&self);
    /// 回收本地代理并解绑，禁止发送关闭远程应用的请求。
    fn detach_and_close(&self);
}
