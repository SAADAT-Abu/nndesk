//! 独立远程桌面会话窗口的命令桥接契约：解耦 `RemoteSessionView` 与 `nndesk-desktop` 运行时。
//!
//! 全部新增扩展能力（多虚拟屏槽位增删、单连接多屏分窗/合并、活跃端口映射计数、安全中转连接、
//! 本地播放/麦克风设备列表与选择、跳转快捷键设置）均提供安全默认实现，保证组合根与测试向后兼容。
//!
//! @author kongweiguang

use nndesk_application::{
    CursorBitmap, DisplayModeDescriptor, IdrReason, LinkDiagReport, MacKeyMapping,
    ModifierMappingPolicy, PeerNetEnvSnapshot, ReliableInputEvent, RemotePowerAction,
    ports::media::VirtualDisplaySpec,
};
use std::sync::{Arc, Mutex};

use nndesk_domain::{
    CursorCaptureMode, CursorFallbackReason, CursorPresentation, PrivacyScreenMode, StreamProfile,
};
use uuid::Uuid;

use super::{OfferedRemoteFilesSummary, PortForwardRuleView, SystemControlAck};
use crate::{AckOutcome, SystemControlAckTracker, TrackedSystemControlAck};

/// 查看方单显示器光标状态快照：由桌面端 `LiveViewerSession` 的 `ViewerCursorCoordinator`
/// 聚合后通过桥接推送给 UI 层，替换旧有的会话级 `latest_cursor_shape`，
/// 实现按显示器、按连接代次隔离的单光标渲染裁决。
#[derive(Clone, Debug, Default)]
pub struct ViewerCursorSnapshot {
    /// 已确认的采集形态（现代协议确认值或旧后端推断值）。
    pub capture_mode: CursorCaptureMode,
    /// 已确认的呈现方式。
    pub confirmed_presentation: CursorPresentation,
    /// 同 epoch 的远端光标可见性；未知时为 `None`。
    pub remote_visible: Option<bool>,
    /// 同 epoch 的远端归一化坐标（`0..=65535`）。
    pub remote_position_norm: Option<(u16, u16)>,
    /// 同 epoch 的当前光标位图；无有效形状时为 `None`。
    pub active_shape: Option<Arc<CursorBitmap>>,
    /// 当前呈现降级原因。
    pub fallback_reason: Option<CursorFallbackReason>,
    /// 协调器当前连接代次，供 UI 核对异步回调归属。
    pub generation: u64,
}

/// 控制中心「声音 / 外设」子菜单展示的音频输出（扬声器）或输入（麦克风）设备摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceItem {
    /// 设备唯一标识符（`""` 或 `"default"` 代表跟随系统默认设备）。
    pub id: String,
    /// 面向用户展示的可读设备名称。
    pub name: String,
    /// 是否为操作系统当前默认音频端点。
    pub is_default: bool,
}

impl AudioDeviceItem {
    /// 构造默认的「跟随系统默认设备」选项。
    pub fn system_default(label: impl Into<String>) -> Self {
        Self {
            id: String::new(),
            name: label.into(),
            is_default: true,
        }
    }
}

/// 独立远程桌面会话窗口的命令桥接接口，面向 `ViewerSessionOrchestrator` 与媒体管线解耦。
pub trait SessionCommandBridge: Send + Sync {
    /// 通过 Plane 0 可靠流发送按键、鼠标点击、滚轮、Unicode 文本或修饰键释放。
    fn send_reliable_input(&self, event: ReliableInputEvent) -> Result<(), String>;

    /// 通过 Plane 1 Datagram 发送桌面模式绝对归一化鼠标移动。
    fn send_mouse_move(&self, display_id: u16, x_norm: u16, y_norm: u16) -> Result<(), String>;

    /// 通过 Plane 1 Datagram 发送游戏锁鼠模式相对鼠标位移。
    fn send_mouse_relative(&self, dx: i16, dy: i16) -> Result<(), String>;

    /// 立即向远端发送 `ReleaseAllModifiers` 防止任何修饰键卡死。
    fn release_all_modifiers(&self) -> Result<(), String>;

    /// 切换当前活跃远端显示器。
    fn switch_display(&self, display_id: u16) -> Result<(), String>;

    /// 请求远端创建或激活虚拟显示器（超级屏）。
    fn request_virtual_display(&self, spec: VirtualDisplaySpec) -> Result<(), String>;

    /// 按槽位（`0..3`）在远端新建一块扩展虚拟显示器（默认回退 `request_virtual_display` 保兼容）。
    fn attach_virtual_display(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<(), String> {
        self.request_virtual_display(VirtualDisplaySpec::extend(
            slot,
            width,
            height,
            refresh_hz.clamp(30, 360) as u16,
        ))
    }

    /// 单独销毁远端指定 `display_id` 的虚拟显示器（默认回退 `restore_physical_displays` 保兼容）。
    fn detach_virtual_display(&self, _display_id: u16) -> Result<(), String> {
        self.restore_physical_displays()
    }

    /// 还原远端物理显示器拓扑并关闭全部虚拟屏。
    fn restore_physical_displays(&self) -> Result<(), String>;

    /// 将指定 `display_id` 从主会话窗口拆分为共享同一底层连接的独立副屏窗口。
    fn detach_display_window(&self, _display_id: u16) -> Result<(), String> {
        Err("This host does not support splitting displays into separate windows yet".to_owned())
    }

    /// 将指定 `display_id` 的独立副屏窗口关闭并合并回主远控窗口。
    fn merge_display_window(&self, _display_id: u16) -> Result<(), String> {
        Err("No separate secondary display window to merge was found".to_owned())
    }

    /// 返回当前已拆分为独立副屏窗口的远端 `display_id` 列表。
    fn detached_display_ids(&self) -> Vec<u16> {
        Vec::new()
    }

    /// 判断当前会话窗口自身是否为拆出的独立副屏窗口（关闭副屏窗口仅取消订阅，不断主连接）。
    fn is_secondary_display_window(&self) -> bool {
        false
    }

    /// 返回当前设备/会话正在运行的活跃端口映射隧道数量，供顶栏展示 `🔗 N` 胶囊角标。
    fn active_port_forward_count(&self) -> usize {
        0
    }

    /// 读取当前会话归属设备的端口映射规则列表（供会话窗居中端口映射弹框原地展示与管理）。
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        Vec::new()
    }

    /// 检查本地 `127.0.0.1:<local_port>` 是否空闲可绑定。
    fn is_local_port_available(&self, local_port: u16) -> bool {
        if local_port < 1024 {
            return false;
        }
        !self
            .port_forward_rules()
            .iter()
            .any(|item| item.rule.bind_port == local_port && item.rule.enabled)
    }

    /// 基于偏好端口推荐一个当前未冲突的本地非特权端口。
    fn recommend_available_local_port(&self, preferred: u16) -> u16 {
        super::types::recommend_nonprivileged_port(preferred, |p| self.is_local_port_available(p))
    }

    /// 在当前远控会话内新增并立即启用一条 TCP 端口映射规则。
    fn add_port_forward_rule(
        &self,
        _name: Option<String>,
        _local_port: u16,
        _remote_host: String,
        _remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        Err(
            "This session does not have the embedded port forwarding management service yet"
                .to_owned(),
        )
    }

    /// 在当前远控会话内启停指定端口映射规则。
    fn toggle_port_forward_rule(
        &self,
        _rule_id: Uuid,
        _enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        Err(
            "This session does not have the embedded port forwarding management service yet"
                .to_owned(),
        )
    }

    /// 在当前远控会话内停止并删除指定端口映射规则。
    fn remove_port_forward_rule(&self, _rule_id: Uuid) -> Result<(), String> {
        Err(
            "This session does not have the embedded port forwarding management service yet"
                .to_owned(),
        )
    }

    /// 将文本复制到本地系统剪贴板（供会话内端口映射弹框一键复制本地入口地址）。
    fn copy_to_clipboard(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }

    /// 在推流中热更新串流画质、帧率、编码器与外设策略。
    fn update_profile(&self, profile: StreamProfile) -> Result<(), String>;

    /// 允许支持带外升级的会话受理一次即时重试，旧桥保持兼容。
    fn trigger_p2p_upgrade(&self) -> bool {
        false
    }

    /// 仅针对本次远控会话开启或关闭强制安全中转连接（画面卡顿时可提升跨网弱网流畅度）。
    fn set_force_relay(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    /// 读取当前会话是否已显式开启「使用安全中转连接」。
    fn is_force_relay_enabled(&self) -> bool {
        false
    }

    /// 异步桥按次交付策略切换错误，同步桥没有待处理回执。
    fn take_force_relay_error(&self) -> Option<String> {
        None
    }

    /// 异步桥按次交付手动重连早期失败原因（如尚未推进阶段/代次即被拒绝），
    /// 供 UI 立即清除在途按钮态并向用户展示错误；同步桥默认无待处理失败。
    fn take_reconnect_error(&self) -> Option<String> {
        None
    }

    /// 请求远端立即编码并发送 IDR 关键帧。
    fn request_idr(&self, reason: IdrReason) -> Result<(), String>;

    /// 开关被控端防窥隐私黑屏。
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), String>;

    /// 开关锁定被控端本地物理键鼠输入。
    fn set_lock_remote_input(&self, locked: bool) -> Result<(), String>;

    /// 开关被控端物理扬声器静音。
    fn set_host_muted(&self, muted: bool) -> Result<(), String>;

    /// 开关本地麦克风向远端虚拟麦克风透传（供远端会议、游戏等软件收音）。
    fn set_mic_passthrough(&self, enabled: bool) -> Result<(), String>;

    /// 开关本地麦克风通过被控端物理扬声器实时语音对讲（与虚拟麦克风互斥）。
    fn set_voice_intercom(&self, _enabled: bool) -> Result<(), String> {
        Err("This session does not support voice chat".to_owned())
    }

    /// 通知底层会话运行时清理超时失效的语音通道挂起请求位（`mic_requested` / `voice_intercom_requested`），
    /// 避免 8 秒 Ack 超时后迟到的旧回执意外拉起本地麦克风采集。
    fn clear_pending_voice_requests(&self) {}

    /// 开关当前远程桌面会话窗口置顶；平台不支持时返回可读错误，绝不伪造成功态。
    fn set_always_on_top(&self, enabled: bool) -> Result<(), String>;

    /// 向远端发送安全组合键或电源操作（`Ctrl+Alt+Del`、锁屏、重启等）。
    fn send_power_action(&self, action: RemotePowerAction) -> Result<(), String>;

    /// 截取当前远端桌面画面并写入剪贴板或保存路径，返回可读提示文本。
    fn capture_screenshot(&self) -> Result<String, String>;

    /// 导出本次会话网络与编解码诊断日志，返回导出结果摘要。
    fn export_diagnostics(&self) -> Result<String, String>;

    /// 通过 Plane 3 低优先级通道上传拖拽到画布的本地文件（无显式坐标的兼容入口）。
    fn upload_dropped_files(&self, paths: Vec<String>) -> Result<(), String>;

    /// 通过 Plane 3 低优先级通道上传拖拽到画布指定归一化落点 `(display_id, x_norm, y_norm)` 的本地文件，
    /// 供被控端探测光标下方桌面/资源管理器文件夹实现“拖到哪放哪”。
    fn upload_dropped_files_at(
        &self,
        paths: Vec<String>,
        _drop_target: Option<(u16, u16, u16)>,
    ) -> Result<(), String> {
        self.upload_dropped_files(paths)
    }

    /// 打开或切换文件传输窗口/抽屉。
    fn open_file_transfer(&self) -> Result<(), String>;

    /// 打开端口映射窗口或管理抽屉。
    fn open_port_forward(&self) -> Result<(), String>;

    /// 打开独立远程终端窗口（绑定同一会话连接复用）。
    fn open_remote_terminal(&self) -> Result<(), String> {
        Err("The session channel is not ready for a separate remote terminal window".to_owned())
    }

    /// 打开主控制台「设置 → 键盘」快捷键配置页。
    fn open_shortcut_settings(&self) -> Result<(), String> {
        Ok(())
    }

    /// 触发一次有界重连流程。
    fn reconnect(&self) -> Result<(), String>;

    /// 触发有界优雅断开，回收所有远端与本地资源。
    fn disconnect(&self, reason: &str) -> Result<(), String>;

    /// 原子执行断开会话（可选先向远端发送锁屏指令再断开），消除前端串行调用竞态。
    fn disconnect_with_auto_lock(&self, lock_before_disconnect: bool) -> Result<(), String> {
        if lock_before_disconnect {
            let _ = self.send_power_action(RemotePowerAction::LockScreen);
        }
        self.disconnect(if lock_before_disconnect {
            "User disconnected the session and locked the screen automatically"
        } else {
            "User exited remote control"
        })
    }

    /// 返回本机当前物理主屏规格，供超级屏「跟随当前显示屏」读取真实分辨率与刷新率。
    fn local_display_spec(&self) -> Option<VirtualDisplaySpec> {
        None
    }

    /// 读取当前生效的跨平台 macOS 修饰键映射偏好。
    fn mac_key_mapping(&self) -> MacKeyMapping {
        MacKeyMapping::default()
    }

    /// 返回当前平台是否支持可靠隐藏本地系统光标（避免不支持隐藏的平台出现双光标）。
    ///
    /// Linux 下仅 X11 会话支持（通过 XFixes 隐藏指针），Wayland 因无全局光标隐藏 API 诚实返回 `false`。
    fn supports_local_cursor_hiding(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        {
            true
        }
        #[cfg(target_os = "linux")]
        {
            std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }

    /// 通知桌面宿主在启用自定义 0ms 远端硬件光标叠加时隐藏/恢复本地系统光标。
    ///
    /// 返回操作系统是否确认接受本次可见性请求：`false` 表示隐藏失败（或平台不支持），
    /// 调用方必须据此置位 `native_hide_failed`，绝不在隐藏未确认时绘制自定义叠加光标。
    fn set_local_cursor_hidden(&self, _hidden: bool) -> bool {
        true
    }

    /// 返回最近一次原生光标隐藏是否已确认失败；已知失败时 UI 绝不绘制自定义叠加，
    /// 彻底杜绝「本地原生光标 + 自定义叠加光标」双光标共存。
    fn native_hide_failed(&self) -> bool {
        false
    }

    /// 轮询指定显示器的最新光标状态快照（采集形态、确认呈现、远端可见性、
    /// 归一化坐标、当前位图、降级原因与连接代次），供 UI 层计算唯一渲染决策。
    /// 旧桥或测试桩返回 `None`，UI 按全默认快照回退到原生本地指针。
    fn poll_viewer_cursor_snapshot(&self, _display_id: u16) -> Option<ViewerCursorSnapshot> {
        None
    }

    /// 拉取自上次刷新以来收到的 `ControlMessage::SystemControlAck` 队列。
    fn poll_system_control_acks(&self) -> Vec<SystemControlAck> {
        Vec::new()
    }

    /// 拉取自上次刷新以来收到的带序号系统控制回执（新端专用，旧桥默认无）。
    fn poll_tracked_system_control_acks(&self) -> Vec<TrackedSystemControlAck> {
        Vec::new()
    }

    /// 拉取会话唯一消费安全回执后产生的不可变反馈结果，供各窗口独立展示不重复提交状态。
    fn poll_security_control_feedback(&self) -> Vec<AckOutcome> {
        Vec::new()
    }

    /// 返回会话级共享安全确认状态机；旧桥或测试桩返回 `None` 由视图自建本地状态。
    fn shared_control_ack_tracker(&self) -> Option<Arc<Mutex<SystemControlAckTracker>>> {
        None
    }

    /// 对端是否支持带序号系统控制请求与真实生效模式回执。
    fn supports_tracked_system_control(&self) -> bool {
        false
    }

    /// 发送带请求序号的防窥模式请求；默认回退旧协议方法以兼容测试桩与旧实现。
    fn set_privacy_mode_request(
        &self,
        mode: PrivacyScreenMode,
        _request_seq: Option<u64>,
    ) -> Result<(), String> {
        self.set_privacy_mode(mode)
    }

    /// 发送带请求序号的物理键鼠锁定请求；默认回退旧协议方法以兼容测试桩与旧实现。
    fn set_lock_remote_input_request(
        &self,
        locked: bool,
        _request_seq: Option<u64>,
    ) -> Result<(), String> {
        self.set_lock_remote_input(locked)
    }

    /// 精细切换被控端防窥模式（关闭 / 防捕获黑幕 / 关闭物理显示器）。
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), String> {
        self.set_privacy_screen(mode != PrivacyScreenMode::Off)
    }

    /// 同步「断开会话后自动锁屏」标记至运行时。
    fn set_lock_on_disconnect(&self, _enabled: bool) {}

    /// 同步「远控结束后恢复被控端声音设置」策略至被控端。
    fn set_restore_host_audio(&self, _restore_on_disconnect: bool) -> Result<(), String> {
        Ok(())
    }

    /// 实时调节控制端播放远端系统声音的音量（`0.0..=1.0`）。
    fn set_audio_volume(&self, _volume: f32) -> Result<(), String> {
        Ok(())
    }

    /// 读取当前控制端音频播放音量（`0.0..=1.0`）。
    fn audio_volume(&self) -> f32 {
        1.0
    }

    /// 列出本地可用的音频播放输出设备（默认包含「跟随系统默认扬声器」）。
    fn audio_output_devices(&self) -> Vec<AudioDeviceItem> {
        vec![AudioDeviceItem::system_default(
            "System default output device",
        )]
    }

    /// 返回当前选中的本地音频输出设备 ID（`None` 或空串表示跟随系统默认）。
    fn selected_audio_output_device(&self) -> Option<String> {
        None
    }

    /// 切换本地播放远端声音的输出声卡设备（`None` 表示恢复跟随系统默认）。
    fn select_audio_output_device(&self, _device_id: Option<String>) -> Result<(), String> {
        Ok(())
    }

    /// 列出本地可用的麦克风采集输入设备（默认包含「系统默认麦克风」）。
    fn audio_input_devices(&self) -> Vec<AudioDeviceItem> {
        vec![AudioDeviceItem::system_default("System default microphone")]
    }

    /// 返回当前选中的本地麦克风输入设备 ID（`None` 或空串表示跟随系统默认）。
    fn selected_audio_input_device(&self) -> Option<String> {
        None
    }

    /// 切换本地麦克风透传使用的采集设备（`None` 表示恢复跟随系统默认）。
    fn select_audio_input_device(&self, _device_id: Option<String>) -> Result<(), String> {
        Ok(())
    }

    /// 仅针对本次会话切换硬件编解码偏好。
    fn set_hardware_codec(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    /// 请求被控端枚举指定显示器支持的物理分辨率与刷新率列表。
    fn request_display_modes(&self, _display_id: u16) -> Result<(), String> {
        Ok(())
    }

    /// 读取已缓存的指定远端显示器可选分辨率列表。
    fn available_display_modes(&self, _display_id: u16) -> Vec<DisplayModeDescriptor> {
        Vec::new()
    }

    /// 动态调整被控端指定显示器的分辨率与刷新率。
    fn set_display_mode(
        &self,
        _display_id: u16,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<(), String> {
        Err(
            "The session channel does not support changing the remote resolution dynamically"
                .to_owned(),
        )
    }

    /// 动态调整被控端指定显示器的系统 DPI 缩放比例（如 100/125/150/175/200）。
    fn set_display_scale(&self, _display_id: u16, _scale_percent: u16) -> Result<(), String> {
        Err("The session channel does not support changing the remote scaling".to_owned())
    }

    /// 同步系统级快捷键捕获钩子状态。
    fn set_keyboard_hook_state(&self, _canvas_active: bool, _capture_system_combos: bool) {}

    /// 同步低级键盘钩子捕获路径使用的修饰键映射策略（与 `InputBridge::modifier_policy` 同源）。
    ///
    /// 设计原因：钩子先于 GPUI 拿到物理按键，只有共享同一份 `ModifierMappingPolicy`，
    /// Windows 主控访问 macOS 时的 `Ctrl↔Command` 才对钩子捕获的快捷键与粘贴判定同样生效。
    fn set_hook_modifier_policy(&self, _policy: ModifierMappingPolicy) {}

    /// 同步游戏相对锁鼠 OS 指针限制/居中状态。
    fn set_pointer_lock_active(&self, _active: bool) {}

    /// 调节当前远程桌面会话窗口不透明度（`0.4..=1.0`，用于小窗模式半透明悬浮）。
    fn set_window_opacity(&self, _opacity: f32) -> Result<(), String> {
        Ok(())
    }

    /// 切换小窗模式（紧凑悬浮窗 + 自动置顶），恢复时还原先前尺寸。
    fn set_mini_window_mode(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    /// 请求被控端安装或启用高权限系统服务以突破 UIPI / 安全桌面输入拦截。
    ///
    /// 设计原因与取舍：提供带可读错误提示的默认实现，使非 Windows 平台、内存测试桩及尚未覆盖该能力的桥接器保持零编译中断，同时绝不伪造成功态。
    fn request_input_elevation(&self) -> Result<(), String> {
        Err("This platform does not support requesting remote service elevation".to_owned())
    }

    /// 读取本机当前网络环境快照（供会话顶栏链路诊断折叠区合成零等待基线）。
    fn local_net_env_snapshot(&self) -> PeerNetEnvSnapshot {
        PeerNetEnvSnapshot::default()
    }

    /// 返回当前会话关联的自建服务器与中继地址列表，供生成精确的 `DIRECT` + `fake-ip-filter` 代理规则。
    fn diagnostic_direct_endpoints(&self) -> Vec<String> {
        Vec::new()
    }

    /// 在当前远控会话上执行 1.5s 无感双向突发链路诊断并返回 `LinkDiagReport`（在后台线程调用）。
    fn run_link_diagnostics(&self) -> Result<LinkDiagReport, String> {
        Err("The session channel does not have the seamless link diagnostics probe yet".to_owned())
    }

    /// 在向远端透传 `Ctrl+V` / `Cmd+V` 前执行 `<= 80ms` 微超时本地剪贴板抢同步（序列号未变时 0ms 立即返回）。
    fn pre_paste_clipboard_sync(&self) {}

    /// 读取当前会话缓存的被控端 `RemoteFilesOffered` 文件供给轻量摘要（无活跃文件供给时返回 `None`）。
    fn offered_remote_files_summary(&self) -> Option<OfferedRemoteFilesSummary> {
        None
    }

    /// 当前会话是否持有被控端通过 `RemoteFilesOffered` 通告的可按需拉取远端文件。
    fn has_offered_remote_files(&self) -> bool {
        self.offered_remote_files_summary().is_some()
    }

    /// 在独立 STA 线程非阻塞启动 Windows 原生 `DoDragDrop` 虚拟文件流式拖出（绝不阻塞 GPUI 主线程）。
    fn begin_virtual_file_drag_out(&self) -> Result<(), String> {
        Err("This platform does not support dragging out native virtual files. Click “Save to Downloads”".to_owned())
    }

    /// 兼容旧签名的虚拟文件拖出入口。
    fn begin_edge_file_drag_out(&self) -> Result<(), String> {
        self.begin_virtual_file_drag_out()
    }

    /// 用户显式点击「保存至下载」后，将当前远端剪贴板供给文件流式保存至本机下载目录并返回完成摘要（在后台线程调用）。
    fn save_offered_remote_files(&self) -> Result<String, String> {
        Err(
            "This session does not support streaming saves of remote clipboard files yet"
                .to_owned(),
        )
    }
}
