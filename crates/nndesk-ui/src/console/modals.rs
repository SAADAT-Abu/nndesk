//! 主控制台轻量模态弹层：设备重命名、删除设备二次确认、重启/关机危险电源确认与快速启动应用管理。
//!
//! 所有模态弹层严格遮挡底层点击（`.occlude()` + `stop_propagation`），点击遮罩背景不会关闭弹层，
//! 仅允许通过右上角 `X`、底部确认/取消按钮或 `Esc` 键关闭，彻底杜绝点击穿透到 Hero 卡片。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, Focusable as _, FontWeight, Hsla, Pixels, SharedString, Window,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px,
};
use nndesk_application::RemotePowerAction;
use nndesk_domain::DeviceId;

use crate::{
    console::{
        MainConsoleView, NoticeKind, port_forward_drawer, quick_apps_manage, quick_apps_picker,
    },
    theme::{ThemeTokens, ui_popup::popup_surface},
};

/// 主控制台当前激活的轻量交互弹层类型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleModal {
    /// 设备重命名输入框（自动聚焦，回车保存、Esc 取消）。
    RenameDevice {
        device_id: DeviceId,
    },
    /// 本机对外显示名称修改弹层（同步更新设置、被控编排器、云端注册与 mDNS）。
    RenameLocalDevice,
    /// 删除设备二次确认弹层。
    ConfirmDeleteDevice {
        device_id: DeviceId,
        device_name: String,
    },
    /// 重启/关机等危险电源指令二次确认弹层。
    ConfirmPowerAction {
        device_id: DeviceId,
        device_name: String,
        action: RemotePowerAction,
    },
    /// 远端目录多选独立于本地排序，离线也能进入管理页。
    QuickAppPicker {
        device_id: DeviceId,
    },
    QuickAppManager {
        device_id: DeviceId,
    },
    /// 居中端口映射管理弹层（支持自定义规则名称与内网跳板）。
    PortForward {
        device_id: Option<DeviceId>,
    },
    /// 停用并卸载 Windows 后台系统服务二次确认弹层。
    ConfirmDisableHostService,
    /// 清除固定无人值守密码二次确认弹层（处于仅无人值守密码模式时提示将自动回退临时验证码）。
    ConfirmClearUnattendedPassword {
        fallback_to_pin_only: bool,
    },
}

/// 判断模态框是否为高危动作二次确认弹窗，复用统一对话框焦点围栏与 Escape 焦点归还路径。
pub(crate) fn is_confirm_modal(modal: &ConsoleModal) -> bool {
    matches!(
        modal,
        ConsoleModal::ConfirmDeleteDevice { .. }
            | ConsoleModal::ConfirmPowerAction { .. }
            | ConsoleModal::ConfirmDisableHostService
            | ConsoleModal::ConfirmClearUnattendedPassword { .. }
    )
}

impl MainConsoleView {
    /// 打开高危二次确认弹层：保存触发前焦点供取消/确认/Esc 归还，并将键盘焦点迁入弹层焦点作用域。
    pub(crate) fn open_confirm_modal(
        &mut self,
        modal: ConsoleModal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_root_focus = false;
        self.app_return_focus = window.focused(cx);
        self.active_modal = Some(modal);
        window.focus(&self.app_modal_focus, cx);
        cx.notify();
    }

    /// 打开设备重命名弹层，预填当前设备名称并全选文本以便直接键入替换，同时立即将焦点切入重命名输入框。
    pub(crate) fn open_rename_modal(
        &mut self,
        device_id: DeviceId,
        current_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = current_name.to_owned();
        self.rename_device_input.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
            state.select_all(window, cx);
        });
        let input_focus = self.rename_device_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
        self.rename_error = None;
        self.active_modal = Some(ConsoleModal::RenameDevice { device_id });
        cx.notify();
    }

    /// 校验并提交设备重命名请求，成功后经 `UiAppBridge` 持久化并刷新快照。
    pub(crate) fn submit_rename_device(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        let next_name = self.rename_device_input.read(cx).value().trim().to_owned();
        if next_name.is_empty() {
            self.rename_error = Some("设备名称不能为空".to_owned());
            cx.notify();
            return;
        }
        match self.bridge.rename_device(device_id, next_name) {
            Ok(updated) => {
                self.close_modal(cx);
                self.refresh_snapshots(cx);
                self.show_notice(
                    NoticeKind::Success,
                    format!("已重命名为「{}」", updated.name),
                    cx,
                );
            }
            Err(err) => {
                self.rename_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 关闭当前模态确认或输入弹层、清理临时错误文案并将键盘焦点交还控制台根节点。
    pub(crate) fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.rename_error = None;
        self.picker = Default::default();
        self.port_forward_error = None;
        self.pending_root_focus = true;
        cx.notify();
    }
}

/// 渲染模态弹层统一标题行（左侧语义图标 + 标题，右侧固定 `X` 关闭按钮）。
fn render_modal_header(
    theme: ThemeTokens,
    icon: IconName,
    icon_color: Hsla,
    title: &'static str,
    close_id: &'static str,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(Icon::new(icon).small().text_color(icon_color))
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                ),
        )
        .child(
            Button::new(close_id)
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .on_click(cx.listener(|view, _, _, cx| {
                    view.close_modal(cx);
                })),
        )
        .into_any_element()
}

/// 渲染通用二次确认弹层（删除设备、危险电源动作、停用服务、清除密码共用统一头部与动作栏）。
#[allow(clippy::too_many_arguments)]
fn render_confirm_modal(
    theme: ThemeTokens,
    width: Pixels,
    icon_color: Hsla,
    title: &'static str,
    body: impl Into<SharedString>,
    close_id: &'static str,
    cancel_id: &'static str,
    confirm_id: &'static str,
    confirm_label: &'static str,
    confirm_disabled: bool,
    on_confirm: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    popup_surface(theme, width)
        .p(px(18.0))
        .gap(px(12.0))
        .child(render_modal_header(
            theme,
            IconName::TriangleAlert,
            icon_color,
            title,
            close_id,
            cx,
        ))
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(body.into()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .pt(px(4.0))
                .child(
                    Button::new(cancel_id)
                        .small()
                        .label("取消")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.close_modal(cx);
                        })),
                )
                .child(
                    Button::new(confirm_id)
                        .danger()
                        .small()
                        .disabled(confirm_disabled)
                        .label(confirm_label)
                        .on_click(on_confirm),
                ),
        )
        .into_any_element()
}

/// 渲染主控制台居中模态弹层；遮罩层严格拦截鼠标按下与点击，防止误关或穿透至底层 Hero 预览卡。
pub fn render_console_modal(
    view: &MainConsoleView,
    modal: &ConsoleModal,
    theme: ThemeTokens,
    window: &Window,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let card: AnyElement = match modal {
        ConsoleModal::RenameDevice { device_id } => {
            let target_id = *device_id;
            let error_note = view.rename_error.clone();
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    "重命名设备",
                    "modal-rename-close",
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("按回车保存修改，按 Esc 或点击右上角关闭按钮取消。"),
                )
                .child(Input::new(&view.rename_device_input))
                .when_some(error_note, |box_el, err| {
                    box_el.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-rename-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.close_modal(cx);
                                })),
                        )
                        .child(
                            Button::new("modal-rename-save")
                                .primary()
                                .small()
                                .label("保存")
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.submit_rename_device(target_id, cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::RenameLocalDevice => {
            let error_note = view.rename_error.clone();
            popup_surface(theme, px(384.0))
                .p(px(18.0))
                .gap(px(12.0))
                .child(render_modal_header(
                    theme,
                    IconName::Pencil,
                    theme.accent,
                    "修改本机名称",
                    "modal-rename-local-close",
                    cx,
                ))
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child("修改后将同步更新本机协助名片、局域网广播与云端设备列表。"),
                )
                .child(Input::new(&view.rename_device_input))
                .when_some(error_note, |box_el, err| {
                    box_el.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.danger)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            Button::new("modal-rename-local-cancel")
                                .small()
                                .label("取消")
                                .on_click(cx.listener(|view, _, _, cx| view.close_modal(cx))),
                        )
                        .child(
                            Button::new("modal-rename-local-save")
                                .primary()
                                .small()
                                .label("保存")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.submit_rename_local_device(cx);
                                })),
                        ),
                )
                .into_any_element()
        }
        ConsoleModal::ConfirmDeleteDevice {
            device_id,
            device_name,
        } => {
            let target_id = *device_id;
            let display_name = device_name.clone();
            render_confirm_modal(
                theme,
                px(384.0),
                theme.danger,
                "删除设备",
                format!(
                    "确定从设备簿删除「{display_name}」？删除后如需再次远控，需通过协助票据或局域网重新发现连接。"
                ),
                "modal-del-close",
                "modal-del-cancel",
                "modal-del-confirm",
                "确认删除",
                false,
                cx.listener(move |view, _, _, cx| {
                    view.close_modal(cx);
                    if view.bridge.active_session_count(&target_id) > 0 {
                        view.show_notice(
                            NoticeKind::Info,
                            "该设备正在远控中，请先断开远控后再删除",
                            cx,
                        );
                        return;
                    }
                    match view.bridge.remove_device(target_id) {
                        Ok(()) => {
                            view.refresh_snapshots(cx);
                            view.show_notice(
                                NoticeKind::Info,
                                format!("已删除设备「{display_name}」"),
                                cx,
                            );
                        }
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmPowerAction {
            device_id,
            device_name,
            action,
        } => {
            let target_id = *device_id;
            let power_action = *action;
            let (title, body, confirm_label, done_msg) = match power_action {
                RemotePowerAction::Restart => (
                    "确认重启远端设备",
                    format!(
                        "即将向「{device_name}」下发系统重启指令，远端未保存的工作可能会丢失并中断当前远控连接。"
                    ),
                    "确认重启",
                    "已向远端下发重启指令",
                ),
                RemotePowerAction::Shutdown => (
                    "确认关闭远端设备",
                    format!(
                        "即将向「{device_name}」下发关机指令，关机后需物理开机或通过局域网唤醒 (WoL) 才能重新连接。"
                    ),
                    "确认关机",
                    "已向远端下发关机指令",
                ),
                RemotePowerAction::LockScreen => (
                    "确认锁定远端屏幕",
                    format!("即将锁定「{device_name}」的操作系统桌面。"),
                    "确认锁屏",
                    "已向远端下发锁屏指令",
                ),
                RemotePowerAction::SignOut => (
                    "确认注销远端会话",
                    format!(
                        "即将注销「{device_name}」当前操作系统登录会话，未保存的应用数据可能丢失。"
                    ),
                    "确认注销",
                    "已向远端下发注销指令",
                ),
                RemotePowerAction::SendCtrlAltDel => (
                    "确认发送 Ctrl+Alt+Del",
                    format!("即将向「{device_name}」发送安全组合键 Ctrl+Alt+Del。"),
                    "确认发送",
                    "已发送 Ctrl+Alt+Del",
                ),
            };
            render_confirm_modal(
                theme,
                px(392.0),
                theme.danger,
                title,
                body,
                "modal-power-close",
                "modal-power-cancel",
                "modal-power-confirm",
                confirm_label,
                false,
                cx.listener(move |view, _, _, cx| {
                    view.close_modal(cx);
                    match view.bridge.send_power_action(target_id, power_action) {
                        Ok(()) => {
                            view.show_notice(NoticeKind::Info, done_msg, cx);
                        }
                        Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                    }
                }),
                cx,
            )
        }
        ConsoleModal::QuickAppManager { device_id } => {
            quick_apps_manage::render(view, *device_id, theme, window, cx)
        }
        ConsoleModal::QuickAppPicker { device_id } => {
            quick_apps_picker::render(view, *device_id, theme, window, cx)
        }
        ConsoleModal::PortForward { device_id } => {
            port_forward_drawer::render_port_forward_modal_card(view, *device_id, theme, window, cx)
        }
        ConsoleModal::ConfirmDisableHostService => {
            let body = if view.host_service_status.delegated_active {
                "停用并卸载 Windows 后台系统服务后，本机将切回普通模式运行。锁屏远程解锁、息屏唤醒与 UAC 管理员窗口控制将不可用，关闭应用后也无法无人值守连接。需要管理员权限确认，完成后应用会自动重启。"
            } else {
                "停用并卸载 Windows 后台系统服务后，本机将切回普通模式运行。锁屏远程解锁、息屏唤醒与 UAC 管理员窗口控制将不可用，关闭应用后也无法无人值守连接。需要管理员权限确认。"
            };
            render_confirm_modal(
                theme,
                px(384.0),
                theme.warning,
                "停用后台系统服务？",
                body,
                "modal-disable-service-close",
                "modal-disable-service-cancel",
                "modal-disable-service-confirm",
                "停用服务",
                view.host_service_busy.is_some(),
                cx.listener(|view, _, window, cx| {
                    view.close_modal(cx);
                    view.disable_host_service_async(window, cx);
                }),
                cx,
            )
        }
        ConsoleModal::ConfirmClearUnattendedPassword {
            fallback_to_pin_only,
        } => {
            let fallback = *fallback_to_pin_only;
            let body = if fallback {
                "当前外部验证方式为「仅无人值守密码」。清除密码后，将自动切换为「仅临时验证码」以防外部设备无法验证连接。"
            } else {
                "清除后，外部设备将无法使用固定无人值守密码连接本机。"
            };
            render_confirm_modal(
                theme,
                px(384.0),
                theme.warning,
                "清除无人值守密码？",
                body,
                "modal-clear-unattended-close",
                "modal-clear-unattended-cancel",
                "modal-clear-unattended-confirm",
                "清除密码",
                view.unattended_password_pending.is_some(),
                cx.listener(move |view, _, window, cx| {
                    view.close_modal(cx);
                    view.clear_unattended_password_operation(fallback, window, cx);
                }),
                cx,
            )
        }
    };

    div()
        .id("console-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .p(px(16.0))
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("console-modal-card-wrapper")
                .occlude()
                .when(
                    matches!(
                        modal,
                        ConsoleModal::QuickAppPicker { .. } | ConsoleModal::QuickAppManager { .. }
                    ) || is_confirm_modal(modal),
                    |wrapper| {
                        wrapper
                            .track_focus(&view.app_modal_focus)
                            .tab_group()
                            .role(gpui_kit::Role::Dialog)
                    },
                )
                .child(card)
                .when(is_confirm_modal(modal), |wrapper| {
                    wrapper.child(div().absolute().track_focus(&view.app_modal_end))
                }),
        )
        .into_any_element()
}
