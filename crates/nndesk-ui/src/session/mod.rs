//! 独立远程桌面会话窗口根视图：整合 36px 超薄多屏顶栏、DPI 校正 GPU 视频画布、0ms 硬件光标叠加、
//! USB HID 键鼠桥接、Apple HIG 现代分段面板式控制中心、连续滑块、双列遥测 HUD 与生命周期覆盖层。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use gpui_kit::{
    AnyWindowHandle, Bounds, Context, Entity, FocusHandle, Pixels, Subscription, Task, Window,
    component::{
        input::{InputEvent, InputState},
        slider::{SliderEvent, SliderScale, SliderState},
    },
    prelude::*,
};
use nndesk_application::{
    IdrReason, RemotePowerAction, ViewerSessionSnapshot, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::{AccessMode, CursorMode, StreamProfile};

use crate::{
    bridge::{AudioDeviceItem, PortForwardRuleView, SessionCommandBridge, ViewerCursorSnapshot},
    session::{
        capabilities::{BannerTone, SystemControlAckTracker},
        control_center::ControlCenterState,
        control_center_quality::resolve_bitrate_slider_event,
        fullscreen_hud::FullscreenHudState,
        input_bridge::InputBridge,
        lifecycle::resolve_window_local_display_spec,
        video_canvas::{CursorOverlayStore, ScaleMode, VideoFrameStore},
    },
};

mod ack_tracker;
mod actions;
mod actions_controls;
mod actions_diagnostics;
mod actions_display;
mod actions_input;
mod actions_security;
pub mod capabilities;
pub mod capture_policy;
pub mod control_center;
mod control_center_audio;
pub mod control_center_display;
mod control_center_kit;
pub mod control_center_quality;
mod control_center_security;
mod control_center_tools;
pub mod cursor_presentation;
pub mod display_resolution_model;
pub mod fullscreen_hud;
pub mod input_bridge;
mod lifecycle;
pub mod network_popover;
mod overlays;
pub mod paste_and_drag_out;
pub mod path_feedback;
mod port_forward_modal;
mod render;
pub mod security_popover;
pub mod telemetry_hud;
pub mod topbar;
mod topbar_popovers;
mod topbar_tabs;
pub mod uipi_elevation_model;
pub mod video_canvas;

pub use actions::{
    RECONNECT_UI_GUARD_TIMEOUT, RECONNECT_UI_TIMEOUT_MESSAGE, apply_reconnect_bridge_feedback,
    should_finish_reconnect_guard,
};
pub use actions_controls::close_blocking_popovers_for_mini_mode;
pub use actions_display::find_next_available_virtual_slot;
pub use control_center::{
    CONTROL_CENTER_PANEL_MIN_WIDTH_PX, CONTROL_CENTER_PANEL_WIDTH_PX, ControlCenterPanelGeometry,
    ControlCenterTab, compute_control_center_panel_geometry,
};
pub use control_center_display::{MINI_OPACITY_STEPS, is_flyout_resolution_selected};
pub use control_center_quality::{
    BitrateChoice, SOFTWARE_CODEC_LIMIT_NOTE, guard_software_codec_profile_change,
    resolve_bitrate_slider_event as evaluate_bitrate_slider_event, resolve_chroma_hdr_transition,
};
pub use control_center_security::{
    HostAudioSwitchGate, evaluate_host_audio_switch_gates,
    evaluate_host_audio_switch_gates_with_confirmation, format_privacy_mode_hint,
    restore_host_audio_switch_disabled,
};
pub use display_resolution_model::{
    DisplayResolutionMode, OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX, PendingResolutionTransition,
    ResolutionMenuSelectionState, VIRTUAL_DISPLAY_PRESET_MODES, VirtualDisplayFooterActions,
    begin_resolution_transition, build_clean_resolution_candidates, build_display_switcher_labels,
    commit_resolution_transition, derive_effective_display_resolution_mode,
    format_clean_resolution_label, resolve_baseline_resolution, resolve_resolution_menu_selection,
    resolve_virtual_display_footer_actions, rollback_resolution_transition,
    rollback_resolution_transition_if_expired, sync_baseline_display_resolutions,
};
pub use lifecycle::{collect_unseen_adjustment_reasons, should_clear_frame_store_for_snapshot};
pub use network_popover::{
    MetricSeverity, NetworkPopoverInput, NetworkPopoverModel, SignalQualitySummary,
    SignalQualityTone, evaluate_signal_quality, format_bandwidth_label,
    format_capture_method_label, format_codec_accel_label, format_codec_mode_label,
    format_encrypted_channel_label, format_local_os_label_for, resolve_capture_method_label,
};
pub use overlays::{
    FailedCardPresentation, UIPI_ELEVATION_ACTION_LABEL, UIPI_WARNING_BANNER_COPY,
    WAITING_FIRST_FRAME_CALM_COPY, WAITING_FIRST_FRAME_COPY, WAITING_FIRST_FRAME_DELAYED_AFTER,
    WAITING_FIRST_FRAME_DISCONNECT_REASON, WAITING_FIRST_FRAME_GUIDANCE, WAITING_RECONNECT_LABEL,
    WAITING_RECONNECT_PENDING_LABEL, WAITING_REFRESH_COOLDOWN,
    WAITING_REQUEST_ELEVATION_PENDING_LABEL, WAITING_REQUEST_FRAME_LABEL,
    WAITING_REQUEST_FRAME_PENDING_LABEL, WaitingFrameOverlayModel, WaitingFrameRecoveryAction,
    WaitingFrameStage, WaitingOverlayKeyAction, build_failed_card_copy_text,
    build_failed_card_presentation, classify_failed_card_guidance,
    dispatch_waiting_frame_recovery_action, format_offered_files_bar_title,
    resolve_waiting_overlay_key_action, should_reset_waiting_refresh_cooldown,
    should_show_waiting_frame_elevation_button,
};
pub use render::resolve_escape_disconnect_reason;
pub use security_popover::{SecurityStatusLevel, SecurityStatusSummary, resolve_security_status};
pub use topbar::{
    ResolvedDisplayLabel, TopbarLayoutPolicy, compute_topbar_layout_policy,
    estimate_topbar_left_tabs_budget_px, reconcile_virtual_display_slots, resolve_display_labels,
};
pub use uipi_elevation_model::{
    INPUT_ELEVATION_REQUEST_TIMEOUT, InputElevationRequestTracker,
    evaluate_input_elevation_outcome, is_passive_uipi_block_probe, is_passive_uipi_recovery_probe,
    should_show_uac_warning_bar_for_phase,
};

/// 顶栏弹出层（安全卡片、虚拟屏选择器、页签右键菜单）的 `deferred` 绘制优先级，严格高于基础画布与遥测 HUD。
pub const DEFERRED_PRIORITY_TOPBAR_POPOVER: usize = 10;
/// 控制中心一级主菜单的 `deferred` 绘制优先级。
pub const DEFERRED_PRIORITY_CC_MAIN: usize = 20;
/// 控制中心二级级联子菜单的 `deferred` 绘制优先级（叠在一级主菜单之上）。
pub const DEFERRED_PRIORITY_CC_SUBMENU: usize = 21;
/// 控制中心三级飞出面板的 `deferred` 绘制优先级（叠在二级子菜单之上）。
pub const DEFERRED_PRIORITY_CC_FLYOUT: usize = 22;
/// 危险电源操作二次确认模态遮罩的 `deferred` 绘制优先级。
pub const DEFERRED_PRIORITY_MODAL: usize = 30;
/// 窗口底部状态/置灰引导 Toast 的最高 `deferred` 绘制优先级，确保菜单展开时点击置灰项提示始终置顶可见。
pub const DEFERRED_PRIORITY_TOAST: usize = 40;

pub use display_resolution_model::ResolutionPreset;

/// 远程会话顶栏单一互斥弹出层状态：在类型层面保证任意时刻至多一个顶栏浮层展开，
/// 彻底根治多布尔字段分散维护导致的漏清、浮层重叠及切换页签/进入全屏后画布输入锁死缺陷。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TopbarPopover {
    /// 显示器切换与独占虚拟屏/扩展虚拟屏选择器。
    DisplayPicker,
    /// 顶栏安全盾牌「安全状态」快捷防护卡片。
    Security,
    /// 顶栏信号格「网络与画面详情」诊断浮层。
    NetworkStats,
    /// 指定 `display_id` 的多屏页签右键上下文菜单。
    TabContext(u16),
}

/// 独立远程桌面会话根视图，面向 `SessionCommandBridge` 解耦且不持有传输或编解码句柄。
pub struct RemoteSessionView {
    pub(crate) bridge: Arc<dyn SessionCommandBridge>,
    pub(crate) device_name: String,
    pub(crate) snapshot: ViewerSessionSnapshot,
    pub(crate) frame_store: VideoFrameStore,
    pub(crate) cursor_overlay: CursorOverlayStore,
    pub(crate) local_pointer_canvas: Option<(f32, f32)>,
    /// 本视图当前是否持有桥接层的原生光标隐藏声明（P2-01）。
    /// 与 `local_cursor_restore_pending` 分离，确保挂起的恢复重试不会阻止
    /// 重新切回隐藏需求时建立新的真实声明。
    pub(crate) local_cursor_hidden_claimed: bool,
    /// OS 恢复显示失败、桥接仍有挂起重试等待确认（P2-01）。
    pub(crate) local_cursor_restore_pending: bool,
    /// 桥接轮询到的最新每显示器光标状态快照，替换旧有的会话级 `latest_cursor_shape`。
    pub(crate) cursor_snapshot: ViewerCursorSnapshot,
    /// 上次应用到 `cursor_overlay` 的位图标识，用于内容去重避免每帧重复上传 GPU 纹理。
    pub(crate) cursor_overlay_shape_key: u64,
    /// 本地原生光标隐藏是否已确认失败（由桥接上报），已知失败时绝不绘制自定义叠加。
    pub(crate) native_hide_failed: bool,
    /// 最近一次计算出的权威渲染决策，供绘制与原生光标同步共用同一真值。
    pub(crate) last_cursor_decision: nndesk_application::CursorRenderDecision,
    /// OS 窗口真实激活态（由 `observe_window_activation` 回调同步），
    /// 与需要 FullControl 的 `last_hook_state.canvas_active` 解耦，
    /// 确保 view-only 会话也能正确渲染宿主权威 RemoteOverlay。
    pub(crate) window_active: bool,
    pub(crate) window_scale_factor: f32,
    pub(crate) local_display_spec: VirtualDisplaySpec,
    pub(crate) input_bridge: InputBridge,
    pub(crate) scale_mode: ScaleMode,
    pub(crate) resolution_preset: ResolutionPreset,
    pub(crate) pending_virtual_display_preset: Option<ResolutionPreset>,
    pub(crate) adaptive_window_resolution: bool,
    pub(crate) adaptive_resize_generation: u64,
    pub(crate) last_adaptive_target: Option<(u32, u32)>,
    pub(crate) baseline_display_resolutions: HashMap<u16, (u32, u32)>,
    pub(crate) refresh_baseline_on_next_snapshot: bool,
    pub(crate) display_resolution_modes: HashMap<u16, DisplayResolutionMode>,
    pub(crate) pending_resolution_transition: Option<PendingResolutionTransition>,
    pub(crate) display_modes_requested_for: Option<u16>,
    pub(crate) bitrate_choice: BitrateChoice,
    pub(crate) custom_bitrate_enabled: bool,
    pub(crate) custom_bitrate_preview_mbps: u32,
    pub(crate) custom_bitrate_slider: Entity<SliderState>,
    pub(crate) volume_slider: Entity<SliderState>,
    pub(crate) audio_volume: f32,
    pub(crate) last_nonzero_volume: f32,
    pub(crate) selected_output_device: Option<String>,
    pub(crate) selected_input_device: Option<String>,
    /// 缓存的本地音频输出设备列表（仅在打开控制中心或切入声音子菜单时刷新，杜绝渲染热路径每帧枚举 WASAPI）。
    pub(crate) cached_audio_output_devices: Vec<AudioDeviceItem>,
    /// 缓存的本地麦克风输入设备列表（仅在打开控制中心或切入外设子菜单时刷新，杜绝渲染热路径每帧枚举 WASAPI）。
    pub(crate) cached_audio_input_devices: Vec<AudioDeviceItem>,
    pub(crate) force_relay_enabled: bool,
    pub(crate) force_relay_pending: Option<bool>,
    /// 会话本地路径反馈状态：记录上一个稳定路径与手动 P2P 探测上下文，
    /// 使中间态 `Connecting` 不丢失切换/回落横幅且换代时显式清理。
    pub(crate) path_feedback: path_feedback::PathFeedbackState,
    pub(crate) preferred_desktop_cursor_mode: CursorMode,
    pub(crate) always_on_top: bool,
    pub(crate) pre_mini_always_on_top: Option<bool>,
    pub(crate) mini_window_mode: bool,
    pub(crate) window_opacity: f32,
    pub(crate) game_mode_active: bool,
    pub(crate) pre_game_profile: Option<(StreamProfile, BitrateChoice)>,
    pub(crate) capture_system_combos: bool,
    pub(crate) granted_access_mode: AccessMode,
    pub(crate) local_view_only_override: bool,
    pub(crate) native_scroll: (f32, f32),
    pub(crate) canvas_bounds: Option<Bounds<Pixels>>,
    pub(crate) control_center: ControlCenterState,
    pub(crate) virtual_display_slots: HashMap<u16, u8>,
    pub(crate) active_topbar_popover: Option<TopbarPopover>,
    pub(crate) fullscreen_hud: FullscreenHudState,
    pub(crate) hud_visible: bool,
    /// 会话级共享安全确认状态机：同一 LiveViewerSession 的主窗与全部副屏窗共享同一份权威状态。
    pub(crate) control_ack: Arc<Mutex<SystemControlAckTracker>>,
    pub(crate) lock_on_disconnect: bool,
    pub(crate) pending_power_confirm: Option<RemotePowerAction>,
    pub(crate) port_forward_modal_open: bool,
    pub(crate) port_forward_busy: bool,
    pub(crate) port_forward_error: Option<String>,
    pub(crate) port_forward_rules: Vec<PortForwardRuleView>,
    pub(crate) pf_name_input: Entity<InputState>,
    pub(crate) pf_local_port_input: Entity<InputState>,
    pub(crate) pf_remote_host_input: Entity<InputState>,
    pub(crate) pf_remote_port_input: Entity<InputState>,
    pub(crate) uac_secure_desktop_warning: bool,
    pub(crate) uac_warning_dismissed: bool,
    pub(crate) uipi_elevation: InputElevationRequestTracker,
    pub(crate) link_diag: crate::link_diagnostics_panel::LinkDiagViewState,
    pub(crate) dismissed_file_offer_id: Option<u64>,
    pub(crate) saving_offered_files: bool,
    pub(crate) reconnect_in_flight: bool,
    pub(crate) reconnect_attempt_id: u64,
    pub(crate) reconnect_guard_timer: Option<Task<()>>,
    pub(crate) waiting_frame_started_at: Option<Instant>,
    pub(crate) waiting_frame_delayed: bool,
    pub(crate) waiting_frame_timer: Option<Task<()>>,
    pub(crate) waiting_refresh_timer: Option<Task<()>>,
    pub(crate) waiting_refresh_in_flight: bool,
    pub(crate) banner_note: Option<(u64, BannerTone, String)>,
    pub(crate) last_negotiation_reasons: Vec<String>,
    pub(crate) banner_generation: u64,
    pub(crate) started_at: Instant,
    pub(crate) frozen_elapsed_secs: Option<u64>,
    pub(crate) last_notified_elapsed_secs: Option<u64>,
    pub(crate) last_hook_state: Option<(bool, bool)>,
    pub(crate) last_pointer_lock_state: Option<bool>,
    pub(crate) focus_handle: FocusHandle,
    owner_window: AnyWindowHandle,
    _focus_sub: Subscription,
    _blur_sub: Subscription,
    _activation_sub: Subscription,
    _appearance_sub: Subscription,
    _release_sub: Subscription,
    _slider_subs: Vec<Subscription>,
}

impl RemoteSessionView {
    /// 拷贝当前会话级安全状态快照，供绘制与弹层逻辑读取，避免持有互斥锁跨 UI 回调。
    pub(crate) fn control_ack_snapshot(&self) -> SystemControlAckTracker {
        self.control_ack
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 在互斥保护下修改共享确认状态机，确保多显示器窗口对同一安全操作只能提交一次。
    pub(crate) fn with_control_ack<R>(
        &self,
        f: impl FnOnce(&mut SystemControlAckTracker) -> R,
    ) -> R {
        let mut guard = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    }

    /// 创建会话时只在视图保留已确认槽位，在途挂载随控制回执统一初始化和回收。
    pub fn new(
        device_name: impl Into<String>,
        snapshot: ViewerSessionSnapshot,
        bridge: Arc<dyn SessionCommandBridge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        window.focus(&focus_handle, cx);
        let owner_window = window.window_handle();
        let window_scale_factor = window.scale_factor();
        let local_display_spec = resolve_window_local_display_spec(bridge.as_ref(), window, cx);
        let control_ack = bridge
            .shared_control_ack_tracker()
            .unwrap_or_else(|| Arc::new(Mutex::new(SystemControlAckTracker::default())));
        let initial_volume = bridge.audio_volume().clamp(0.0, 1.0);
        let last_nonzero_volume = if initial_volume > 0.0 {
            initial_volume
        } else {
            0.8
        };
        let force_relay_enabled = bridge.is_force_relay_enabled() || snapshot.force_relay;
        let selected_output_device = bridge.selected_audio_output_device();
        let selected_input_device = bridge.selected_audio_input_device();
        let preferred_desktop_cursor_mode = match snapshot.profile.cursor_mode {
            CursorMode::GameRelativeLocked => CursorMode::Smart,
            other => other,
        };

        let custom_bitrate_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(500.0)
                .step(1.0)
                .scale(SliderScale::Linear)
                .default_value(30.0)
        });
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .scale(SliderScale::Linear)
                .default_value((initial_volume * 100.0).round())
        });

        let br_sub = cx.subscribe(
            &custom_bitrate_slider,
            |view, _, event: &SliderEvent, cx| {
                let (raw_mbps, is_release) = match event {
                    SliderEvent::Change(val) => (val.start(), false),
                    SliderEvent::Release(val) => (val.start(), true),
                };
                let (clamped_mbps, commit) =
                    resolve_bitrate_slider_event(view.custom_bitrate_enabled, is_release, raw_mbps);
                view.custom_bitrate_preview_mbps = clamped_mbps;
                if let Some(choice) = commit {
                    let _ = view.select_bitrate_choice(choice, cx);
                } else {
                    cx.notify();
                }
            },
        );
        let vol_sub = cx.subscribe(&volume_slider, |view, _, event: &SliderEvent, cx| {
            if let SliderEvent::Change(val) = event {
                let volume = (val.start() / 100.0).clamp(0.0, 1.0);
                view.set_audio_volume(volume, cx);
            }
        });

        let pf_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Optional, such as MySQL"));
        let pf_local_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("15432"));
        let pf_remote_host_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("127.0.0.1")
                .default_value("127.0.0.1")
        });
        let pf_remote_port_input = cx.new(|cx| InputState::new(window, cx).placeholder("5432"));
        let mut subs = vec![br_sub, vol_sub];
        for pf_input in [
            &pf_name_input,
            &pf_local_port_input,
            &pf_remote_host_input,
            &pf_remote_port_input,
        ] {
            subs.push(cx.subscribe_in(
                pf_input,
                window,
                |view, input, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. })
                        && view.port_forward_modal_open
                        && !crate::is_ime_composing(input, window, cx)
                    {
                        view.submit_session_port_forward(window, cx);
                    }
                },
            ));
        }

        let focus_sub = cx.on_focus(&focus_handle, window, |view, window, cx| {
            view.restore_canvas_capture_state(window, cx);
        });
        let blur_sub = cx.on_blur(&focus_handle, window, |view, _window, cx| {
            view.local_pointer_canvas = None;
            view.sync_local_cursor_visibility();
            view.reset_os_input_hooks();
            view.release_input_guard(cx);
        });
        // 监听 OS 级窗口失活/激活（如本机截图冻结覆盖层弹出、切窗、系统弹窗、最小化切回前台）：
        // - 失活瞬间立刻恢复本机系统光标、解除低级键盘钩子与指针锁，并释放远端已按下键与修饰键；
        // - 切回前台时即使 GPUI 在后台失活期间清空了焦点，也立刻恢复画布焦点与键鼠钩子，
        //   并在真实 `false -> true` 前台恢复边沿非阻塞补发一次 `ManualRefresh` IDR，确保画面瞬间鲜活。
        let mut was_window_active = window.is_window_active();
        let activation_sub = cx.observe_window_activation(window, move |view, window, cx| {
            let is_active = window.is_window_active();
            // 同步真实 OS 窗口激活态，供光标裁决使用（与 FullControl 门控的钩子状态解耦）。
            view.window_active = is_active;
            if !is_active {
                if view.fullscreen_hud.is_active() {
                    view.close_control_center(cx);
                    view.fullscreen_hud.reset_interaction();
                }
                view.local_pointer_canvas = None;
                view.sync_local_cursor_visibility();
                view.reset_os_input_hooks();
                view.release_input_guard(cx);
            } else {
                if !view.has_blocking_overlay()
                    && (view.focus_handle.is_focused(window) || window.focused(cx).is_none())
                {
                    view.restore_canvas_capture_state(window, cx);
                }
                if !was_window_active && view.is_streaming() {
                    let _ = view.bridge.request_idr(IdrReason::ManualRefresh);
                }
            }
            was_window_active = is_active;
        });
        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| cx.notify());
        let release_sub = cx.on_release(move |view: &mut Self, app| {
            view.reset_os_input_hooks();
            if view.local_cursor_hidden_claimed || view.local_cursor_restore_pending {
                view.local_cursor_hidden_claimed = false;
                view.local_cursor_restore_pending = false;
                view.bridge.set_local_cursor_hidden(false);
            }
            let owner = view.owner_window;
            let mut images = view.frame_store.drain_all();
            images.extend(view.cursor_overlay.drain_all());
            if !images.is_empty() {
                app.defer(move |app| {
                    let _ = owner.update(app, |_, window, _| {
                        for image in images {
                            let _ = window.drop_image(image);
                        }
                    });
                });
            }
        });

        let granted_access_mode = snapshot.access_mode;
        let path_feedback = path_feedback::PathFeedbackState::from_telemetry(&snapshot.telemetry);
        let mut input_bridge = InputBridge::new();
        input_bridge.set_capturing(granted_access_mode == AccessMode::FullControl);
        input_bridge.set_remote_os(snapshot.remote_os);
        input_bridge.set_mac_key_mapping(bridge.mac_key_mapping());
        let mut baseline_display_resolutions = HashMap::new();
        let _ = sync_baseline_display_resolutions(
            &mut baseline_display_resolutions,
            &snapshot.displays,
            false,
        );

        let mut view = Self {
            bridge,
            device_name: device_name.into(),
            snapshot,
            frame_store: VideoFrameStore::default(),
            cursor_overlay: CursorOverlayStore::default(),
            local_pointer_canvas: None,
            local_cursor_hidden_claimed: false,
            local_cursor_restore_pending: false,
            cursor_snapshot: ViewerCursorSnapshot::default(),
            cursor_overlay_shape_key: 0,
            native_hide_failed: false,
            last_cursor_decision: nndesk_application::CursorRenderDecision {
                presentation: nndesk_domain::CursorPresentation::NativeLocal,
                hide_native: false,
                overlay: None,
            },
            window_active: window.is_window_active(),
            window_scale_factor,
            local_display_spec,
            input_bridge,
            scale_mode: ScaleMode::Fit,
            resolution_preset: ResolutionPreset::Auto,
            pending_virtual_display_preset: None,
            adaptive_window_resolution: false,
            adaptive_resize_generation: 0,
            last_adaptive_target: None,
            baseline_display_resolutions,
            refresh_baseline_on_next_snapshot: false,
            display_resolution_modes: HashMap::new(),
            pending_resolution_transition: None,
            display_modes_requested_for: None,
            bitrate_choice: BitrateChoice::Auto,
            custom_bitrate_enabled: false,
            custom_bitrate_preview_mbps: 30,
            custom_bitrate_slider,
            volume_slider,
            audio_volume: initial_volume,
            last_nonzero_volume,
            selected_output_device,
            selected_input_device,
            cached_audio_output_devices: Vec::new(),
            cached_audio_input_devices: Vec::new(),
            force_relay_enabled,
            force_relay_pending: None,
            path_feedback,
            preferred_desktop_cursor_mode,
            always_on_top: false,
            pre_mini_always_on_top: None,
            mini_window_mode: false,
            window_opacity: 1.0,
            game_mode_active: false,
            pre_game_profile: None,
            capture_system_combos: true,
            granted_access_mode,
            local_view_only_override: false,
            native_scroll: (0.0, 0.0),
            canvas_bounds: None,
            control_center: ControlCenterState::default(),
            virtual_display_slots: HashMap::new(),
            active_topbar_popover: None,
            fullscreen_hud: FullscreenHudState::default(),
            hud_visible: true,
            control_ack,
            lock_on_disconnect: false,
            pending_power_confirm: None,
            port_forward_modal_open: false,
            port_forward_busy: false,
            port_forward_error: None,
            port_forward_rules: Vec::new(),
            pf_name_input,
            pf_local_port_input,
            pf_remote_host_input,
            pf_remote_port_input,
            uac_secure_desktop_warning: false,
            uac_warning_dismissed: false,
            uipi_elevation: InputElevationRequestTracker::default(),
            link_diag: crate::link_diagnostics_panel::LinkDiagViewState::default(),
            dismissed_file_offer_id: None,
            saving_offered_files: false,
            reconnect_in_flight: false,
            reconnect_attempt_id: 0,
            reconnect_guard_timer: None,
            waiting_frame_started_at: None,
            waiting_frame_delayed: false,
            waiting_frame_timer: None,
            waiting_refresh_timer: None,
            waiting_refresh_in_flight: false,
            banner_note: None,
            last_negotiation_reasons: Vec::new(),
            banner_generation: 0,
            started_at: Instant::now(),
            frozen_elapsed_secs: None,
            last_notified_elapsed_secs: None,
            last_hook_state: None,
            last_pointer_lock_state: None,
            focus_handle,
            owner_window,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
            _activation_sub: activation_sub,
            _appearance_sub: appearance_sub,
            _release_sub: release_sub,
            _slider_subs: subs,
        };
        // 若视图以已建链但尚未首帧的 Streaming 快照创建，立即启动 8s 延迟引导计时任务。
        view.sync_waiting_first_frame_timer(cx);
        view
    }
}
