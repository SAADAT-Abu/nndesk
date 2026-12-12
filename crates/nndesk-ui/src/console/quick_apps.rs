//! 设备详情页「常用应用」区与业务动作协调：一键拉起、远端应用刷新与增删管理。
//!
//! 弹窗渲染拆分至 `quick_apps_modal.rs`，保持单文件简洁高内聚；
//! 采用 Apple 风格紧凑水平圆角微卡片布局，离线时诚实降透并阻止无效拉起，刷新失败时保留旧缓存不误清。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, Role, SharedString, Window,
    assets::IconName,
    component::{Icon, Sizable as _, button::Button},
    div,
    prelude::*,
    px,
};
use nndesk_domain::{Device, DeviceId, DeviceStatus, QuickLaunchApp};
use uuid::Uuid;

use crate::{
    bridge::InstalledAppDescriptor,
    console::{MainConsoleView, NoticeKind, modals::ConsoleModal},
    theme::ThemeTokens,
};

impl MainConsoleView {
    /// 打开指定设备的「常用应用管理」弹层，并异步刷新远端已安装应用列表。
    pub(crate) fn open_quick_app_manager_modal(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.device_menu_open = false;
        self.more_actions_open = false;
        self.quick_app_error = None;
        self.quick_app_name_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        self.quick_app_path_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        if self.remote_installed_apps_device != Some(device_id) {
            self.remote_installed_apps.clear();
            self.remote_installed_apps_error = None;
            self.remote_installed_apps_device = Some(device_id);
        }
        self.active_modal = Some(ConsoleModal::QuickAppManager { device_id });
        window.focus(&self.focus_handle, cx);
        self.refresh_remote_installed_apps(device_id, window, cx);
        cx.notify();
    }

    /// 后台非阻塞拉取目标远端设备已安装应用列表；刷新失败时保留已有缓存列表不误清。
    pub(crate) fn refresh_remote_installed_apps(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.remote_installed_apps_loading
            && self.remote_installed_apps_device == Some(device_id)
        {
            return;
        }
        self.remote_installed_apps_device = Some(device_id);
        self.remote_installed_apps_loading = true;
        self.remote_installed_apps_error = None;
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.list_remote_installed_apps(device_id) })
                .await;
            let _ = this.update_in(cx, |view, _window, cx| {
                if view.remote_installed_apps_device != Some(device_id) {
                    return;
                }
                view.remote_installed_apps_loading = false;
                match result {
                    Ok(apps) => {
                        view.remote_installed_apps = apps;
                        view.remote_installed_apps_error = None;
                    }
                    Err(err) => {
                        // 瞬时查询失败时保留同设备旧缓存，仅提示错误原因，避免白屏闪空。
                        view.remote_installed_apps_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 一键调用 `bridge.launch_quick_app` 在远端设备启动指定常用应用并弹出轻提示反馈。
    pub(crate) fn launch_quick_app(
        &mut self,
        device_id: DeviceId,
        app: QuickLaunchApp,
        cx: &mut Context<Self>,
    ) {
        let app_name = app.name.clone();
        match self.bridge.launch_quick_app(device_id, app) {
            Ok(()) => {
                self.refresh_snapshots(cx);
                self.show_notice(
                    NoticeKind::Success,
                    format!("正在远端启动「{app_name}」"),
                    cx,
                );
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 将远端枚举发现的 `InstalledAppDescriptor` 立即保存为设备的常用应用。
    pub(crate) fn add_quick_app_from_descriptor(
        &mut self,
        device_id: DeviceId,
        descriptor: InstalledAppDescriptor,
        cx: &mut Context<Self>,
    ) {
        let app = QuickLaunchApp {
            launch_mode: Default::default(),
            app_id: None,
            id: Uuid::new_v4(),
            name: descriptor.name,
            executable_path: descriptor.executable_path,
            args: Vec::new(),
            icon_key: descriptor.icon_key,
        };
        let app_name = app.name.clone();
        match self.bridge.upsert_quick_app(device_id, app) {
            Ok(_) => {
                self.quick_app_error = None;
                self.refresh_snapshots(cx);
                self.show_notice(NoticeKind::Success, format!("已添加「{app_name}」"), cx);
            }
            Err(err) => {
                self.quick_app_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 校验手动填写的名称与路径后保存常用应用，成功后清空输入框。
    pub(crate) fn submit_manual_quick_app(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.quick_app_name_input.read(cx).value().trim().to_owned();
        let path = self.quick_app_path_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.quick_app_error = Some("请输入应用显示名称".to_owned());
            cx.notify();
            return;
        }
        if path.is_empty() {
            self.quick_app_error = Some("请输入远端可执行文件路径或命令名".to_owned());
            cx.notify();
            return;
        }
        let app = QuickLaunchApp {
            launch_mode: Default::default(),
            app_id: None,
            id: Uuid::new_v4(),
            name: name.clone(),
            executable_path: path,
            args: Vec::new(),
            icon_key: None,
        };
        match self.bridge.upsert_quick_app(device_id, app) {
            Ok(_) => {
                self.quick_app_error = None;
                self.quick_app_name_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
                self.quick_app_path_input.update(cx, |state, cx| {
                    state.set_value(String::new(), window, cx);
                });
                self.refresh_snapshots(cx);
                self.show_notice(NoticeKind::Success, format!("已添加「{name}」"), cx);
            }
            Err(err) => {
                self.quick_app_error = Some(err);
                cx.notify();
            }
        }
    }

    /// 从设备簿移除指定常用应用并刷新设备详情展示。
    pub(crate) fn remove_quick_app(
        &mut self,
        device_id: DeviceId,
        app_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        match self.bridge.remove_quick_app(device_id, app_id) {
            Ok(_) => {
                self.quick_app_error = None;
                self.refresh_snapshots(cx);
                self.show_notice(NoticeKind::Info, "已移除常用应用", cx);
            }
            Err(err) => {
                self.quick_app_error = Some(err.clone());
                self.show_notice(NoticeKind::Error, err, cx);
            }
        }
    }
}

/// 渲染设备详情页下方的「常用应用」区：标题行 + 紧凑水平圆角微卡片网格 + 末尾同规格 `+ 添加应用` 卡片。
///
/// 当目标设备离线且无活跃会话时，应用卡片整体诚实降透并拦截点击，给出清晰提示而非盲目下发启动指令。
pub fn render_quick_apps_section(
    view: &MainConsoleView,
    device: &Device,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let device_id = device.id;
    let reachable =
        device.status == DeviceStatus::Online || view.bridge.active_session_count(&device.id) > 0;
    let card_bg = if theme.is_dark() {
        theme.surface
    } else {
        theme.surface_subtle
    };

    let mut tiles = div()
        .id("quick-apps-tile-row")
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(10.0));

    for app in &device.quick_apps {
        let app_clone = app.clone();
        let tile_icon = icon_for_quick_app(app);
        tiles = tiles.child(
            div()
                .id(SharedString::from(format!("quick-app-tile-{}", app.id)))
                .role(Role::Button)
                .aria_label(SharedString::from(app.name.clone()))
                .w(px(176.0))
                .h(px(44.0))
                .px(px(10.0))
                .rounded(theme.radius_ctrl)
                .border_1()
                .border_color(theme.border)
                .bg(card_bg)
                .flex()
                .items_center()
                .gap(px(10.0))
                .when(reachable, |card| {
                    card.cursor_pointer()
                        .hover(move |style| style.bg(theme.hover).border_color(theme.border_strong))
                })
                .when(!reachable, |card| card.opacity(0.48).cursor_not_allowed())
                .on_click(cx.listener(move |view, _, _, cx| {
                    if reachable {
                        view.launch_quick_app(device_id, app_clone.clone(), cx);
                    } else {
                        view.show_notice(NoticeKind::Info, "设备离线，无法启动远端应用", cx);
                    }
                }))
                .child(
                    div()
                        .w(px(28.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .rounded(px(6.0))
                        .bg(if reachable {
                            theme.accent_soft
                        } else {
                            theme.hover
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(tile_icon)
                                .size(px(15.0))
                                .text_color(if reachable {
                                    theme.accent
                                } else {
                                    theme.subtle
                                }),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .truncate()
                        .child(app.name.clone()),
                ),
        );
    }

    tiles = tiles.child(
        div()
            .id("quick-app-add-tile")
            .role(Role::Button)
            .aria_label("添加应用")
            .w(px(176.0))
            .h(px(44.0))
            .px(px(10.0))
            .rounded(theme.radius_ctrl)
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.background)
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(px(10.0))
            .hover(move |style| style.bg(theme.hover).border_color(theme.accent))
            .on_click(cx.listener(move |view, _, window, cx| {
                view.open_quick_app_manager_modal(device_id, window, cx);
            }))
            .child(
                div()
                    .w(px(28.0))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .rounded(px(6.0))
                    .bg(theme.surface_subtle)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Plus)
                            .size(px(15.0))
                            .text_color(theme.muted),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(theme.text_sm)
                    .text_color(theme.muted)
                    .truncate()
                    .child("添加应用"),
            ),
    );

    div()
        .id("device-quick-apps-section")
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("常用应用"),
                )
                .child(
                    Button::new("quick-apps-manage-btn")
                        .outline()
                        .xsmall()
                        .label("管理应用")
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.open_quick_app_manager_modal(device_id, window, cx);
                        })),
                ),
        )
        .child(tiles)
        .into_any_element()
}

/// 按常用应用的 `icon_key`、显示名或可执行文件名挑选语义匹配的内置图标。
pub(crate) fn icon_for_quick_app(app: &QuickLaunchApp) -> IconName {
    icon_for_name_or_path(app.icon_key.as_deref(), &app.name, &app.executable_path)
}

/// 根据图标键、应用名称与可执行路径匹配清晰的 Lucide 语义图标，避免空洞统一占位。
pub(crate) fn icon_for_name_or_path(icon_key: Option<&str>, name: &str, path: &str) -> IconName {
    let probe = format!("{} {} {}", icon_key.unwrap_or_default(), name, path).to_ascii_lowercase();
    if probe.contains("edge")
        || probe.contains("chrome")
        || probe.contains("firefox")
        || probe.contains("safari")
        || probe.contains("browser")
    {
        IconName::Globe
    } else if probe.contains("code")
        || probe.contains("studio")
        || probe.contains("idea")
        || probe.contains("rustrover")
        || probe.contains("cursor")
    {
        IconName::Code
    } else if probe.contains("terminal")
        || probe.contains("powershell")
        || probe.contains("pwsh")
        || probe.contains("cmd")
        || probe.contains("bash")
        || probe.contains("iterm")
    {
        IconName::SquareTerminal
    } else if probe.contains("steam") || probe.contains("game") || probe.contains("epic") {
        IconName::Gamepad2
    } else if probe.contains("wechat")
        || probe.contains("weixin")
        || probe.contains("qq")
        || probe.contains("slack")
        || probe.contains("discord")
        || probe.contains("teams")
        || probe.contains("feishu")
    {
        IconName::MessageSquare
    } else if probe.contains("music") || probe.contains("spotify") {
        IconName::Music
    } else if probe.contains("obs") || probe.contains("vlc") || probe.contains("video") {
        IconName::Film
    } else if probe.contains("explorer") || probe.contains("finder") || probe.contains("folder") {
        IconName::Folder
    } else {
        IconName::AppWindow
    }
}
