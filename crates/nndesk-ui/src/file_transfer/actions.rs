//! 双栏文件传输窗口业务动作与异步目录导航：列目录、后退/上级、行内建目录、多选发送与批量传输控制。
//!
//! 拆分自 `file_transfer/mod.rs`，保持视图定义与业务编排清晰高内聚。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{Context, Focusable as _, Window};
use nndesk_domain::TransferId;

use crate::{
    console::NoticeKind,
    file_transfer::{
        FileTransferView,
        state::{FilePaneSide, FilePaneState},
    },
};

impl FileTransferView {
    /// 展示窗口底部自动淡出的轻提示条，每次递增代次防止旧定时器误清后续消息。
    pub(crate) fn show_notice(
        &mut self,
        kind: NoticeKind,
        text: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.notice_generation = self.notice_generation.saturating_add(1);
        let generation = self.notice_generation;
        self.notice = Some((generation, kind, text.into()));
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2600))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.notice.as_ref().is_some_and(|n| n.0 == generation) {
                    view.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 异步加载指定侧的目录或「此电脑」根列表，递增窗格导航代次并丢弃晚到的过期回执，避免阻塞 GPUI 主渲染线程。
    pub(crate) fn navigate_to(
        &mut self,
        side: FilePaneSide,
        target_path: String,
        push_history: bool,
        cx: &mut Context<Self>,
    ) {
        let req_gen = self.pane_mut(side).begin_navigation();
        cx.notify();

        let bridge = Arc::clone(&self.bridge);
        let device_id = self.device_id;
        let path_for_bg = target_path.clone();
        let is_root = target_path.is_empty();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match side {
                        FilePaneSide::Local => {
                            if is_root {
                                bridge.list_local_roots()
                            } else {
                                bridge.list_local_dir(&path_for_bg)
                            }
                        }
                        FilePaneSide::Remote => {
                            if is_root {
                                bridge.list_remote_roots(device_id)
                            } else {
                                bridge.list_remote_dir(device_id, &path_for_bg)
                            }
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(listing) => {
                        if req_gen != view.pane(side).nav_generation {
                            return;
                        }
                        if is_root {
                            match side {
                                FilePaneSide::Local => view.local_roots = listing.entries.clone(),
                                FilePaneSide::Remote => view.remote_roots = listing.entries.clone(),
                            }
                        }
                        view.pane_mut(side).apply_listing_for_generation(
                            req_gen,
                            listing,
                            push_history,
                        );
                    }
                    Err(err) => {
                        if !view.pane_mut(side).apply_error_for_generation(req_gen, err) {
                            return;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 返回指定侧的上一条历史浏览路径。
    pub(crate) fn go_back(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        if let Some(target) = self.pane_mut(side).pop_back_target() {
            self.navigate_to(side, target, false, cx);
        }
    }

    /// 返回指定侧的父目录或「此电脑」根视图。
    pub(crate) fn go_up(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        if let Some(target) = self.pane(side).up_target() {
            self.navigate_to(side, target, true, cx);
        }
    }

    /// 刷新指定侧当前目录快照，并自动递增窗格导航代次使在途旧请求失效。
    pub(crate) fn refresh_pane(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        let current = self.pane(side).current_path.clone();
        self.navigate_to(side, current, false, cx);
    }

    /// 清除指定侧窗格最近一次目录加载错误，立即恢复显示当前已缓存目录列表。
    pub(crate) fn clear_pane_error(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        self.pane_mut(side).error = None;
        cx.notify();
    }

    /// 切换指定侧路径栏快捷跳转下拉显隐，关闭对侧下拉并确保窗口根焦点就绪以支持 `Esc` 关闭。
    pub(crate) fn toggle_quick_jump(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match side {
            FilePaneSide::Local => {
                self.local_quick_jump_open = !self.local_quick_jump_open;
                self.remote_quick_jump_open = false;
            }
            FilePaneSide::Remote => {
                self.remote_quick_jump_open = !self.remote_quick_jump_open;
                self.local_quick_jump_open = false;
            }
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 关闭两侧全部快捷跳转浮层菜单。
    pub(crate) fn close_quick_jump(&mut self, cx: &mut Context<Self>) {
        if self.local_quick_jump_open || self.remote_quick_jump_open {
            self.local_quick_jump_open = false;
            self.remote_quick_jump_open = false;
            cx.notify();
        }
    }

    /// 展开或收起指定侧的行内新建文件夹输入条，展开时立即聚焦输入框、收起时将焦点交还根视图。
    pub(crate) fn toggle_new_folder_bar(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane(side).is_at_root() || self.pane(side).creating_folder_busy {
            return;
        }
        let next = !self.pane(side).creating_folder;
        self.pane_mut(side).creating_folder = next;
        if next {
            let input = match side {
                FilePaneSide::Local => &self.local_new_folder_input,
                FilePaneSide::Remote => &self.remote_new_folder_input,
            };
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
            let focus = input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// 取消行内新建文件夹输入状态并将焦点安全交还窗口根节点。
    pub(crate) fn cancel_new_folder(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane(side).creating_folder_busy {
            return;
        }
        self.pane_mut(side).creating_folder = false;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 在后台线程创建指定侧当前目录下的新文件夹，避免远端 RPC 阻塞 GPUI 主线程；
    /// 通过 `creating_folder_busy` 防止在途重复提交，成功后自动刷新目录并收起输入条。
    pub(crate) fn submit_new_folder(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        if self.pane(side).creating_folder_busy {
            return;
        }
        let parent_path = self.pane(side).current_path.clone();
        if parent_path.is_empty() {
            self.show_notice(
                NoticeKind::Error,
                "Please open the target disk or directory before creating a folder",
                cx,
            );
            return;
        }
        let input = match side {
            FilePaneSide::Local => &self.local_new_folder_input,
            FilePaneSide::Remote => &self.remote_new_folder_input,
        };
        let folder_name = input.read(cx).value().trim().to_owned();
        if folder_name.is_empty() {
            self.show_notice(NoticeKind::Error, "The folder name cannot be empty", cx);
            return;
        }

        self.pane_mut(side).creating_folder_busy = true;
        let pending_notice = match side {
            FilePaneSide::Local => "Creating local directory…",
            FilePaneSide::Remote => "Creating remote directory…",
        };
        self.show_notice(NoticeKind::Info, pending_notice, cx);

        let bridge = Arc::clone(&self.bridge);
        let device_id = self.device_id;
        let parent_for_bg = parent_path.clone();
        let name_for_bg = folder_name.clone();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match side {
                        FilePaneSide::Local => {
                            bridge.create_local_dir(&parent_for_bg, &name_for_bg)
                        }
                        FilePaneSide::Remote => {
                            bridge.create_remote_dir(device_id, &parent_for_bg, &name_for_bg)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.pane_mut(side).creating_folder_busy = false;
                match result {
                    Ok(_) => {
                        if view.pane(side).current_path == parent_path {
                            view.pane_mut(side).creating_folder = false;
                            view.pending_root_focus = true;
                            view.refresh_pane(side, cx);
                        }
                        view.show_notice(
                            NoticeKind::Success,
                            format!("Created folder “{folder_name}”"),
                            cx,
                        );
                    }
                    Err(err) => view.show_notice(NoticeKind::Error, err, cx),
                }
            });
        })
        .detach();
    }

    /// 切换指定侧单条目录项勾选态。
    pub(crate) fn toggle_entry_selection(
        &mut self,
        side: FilePaneSide,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        self.pane_mut(side).toggle_select(path);
        cx.notify();
    }

    /// 单击行时将该条目设为当前选中项。
    pub(crate) fn select_single_entry(
        &mut self,
        side: FilePaneSide,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        self.pane_mut(side).select_only(path);
        cx.notify();
    }

    /// 切换指定侧全选/取消全选。
    pub(crate) fn toggle_select_all(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        self.pane_mut(side).toggle_select_all();
        cx.notify();
    }

    /// 在后台线程将来源侧已勾选条目发送至对端当前目录（本机→远端上传，远端→本机下载），避免远端拨号与 RPC 阻塞主线程。
    pub(crate) fn send_selected_from(&mut self, source: FilePaneSide, cx: &mut Context<Self>) {
        let (selected, target_dir) = match source {
            FilePaneSide::Local => (
                self.local_pane.selected_list(),
                self.remote_pane.current_path.clone(),
            ),
            FilePaneSide::Remote => (
                self.remote_pane.selected_list(),
                self.local_pane.current_path.clone(),
            ),
        };
        if selected.is_empty() {
            self.show_notice(
                NoticeKind::Info,
                "Please check at least one file or folder to send",
                cx,
            );
            return;
        }
        if target_dir.is_empty() {
            self.show_notice(
                NoticeKind::Info,
                "Please open the target disk or folder on the other side first",
                cx,
            );
            return;
        }

        self.show_notice(NoticeKind::Info, "Starting transfer…", cx);

        let bridge = Arc::clone(&self.bridge);
        let device_id = self.device_id;

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let started = match source {
                        FilePaneSide::Local => {
                            bridge.start_file_upload_to_dir(device_id, selected, target_dir)
                        }
                        FilePaneSide::Remote => {
                            bridge.start_file_download_to_dir(device_id, selected, target_dir)
                        }
                    };
                    started.map(|items| (items.len(), bridge.transfers()))
                })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok((count, transfers)) => {
                    view.pane_mut(source).selected_paths.clear();
                    view.apply_transfer_snapshot(transfers, cx);
                    let label = match source {
                        FilePaneSide::Local => format!("Added {count} upload tasks"),
                        FilePaneSide::Remote => format!("Added {count} download tasks"),
                    };
                    view.show_notice(NoticeKind::Success, label, cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程暂停单条传输任务并刷新队列。
    pub(crate) fn pause_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.pause_transfer(id).map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => view.apply_transfer_snapshot(items, cx),
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程恢复单条已暂停传输任务并刷新队列。
    pub(crate) fn resume_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.resume_transfer(id).map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => view.apply_transfer_snapshot(items, cx),
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程取消单条传输任务并刷新队列。
    pub(crate) fn cancel_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.confirming_cancel_transfer = None;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.cancel_transfer(id).map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => {
                    view.apply_transfer_snapshot(items, cx);
                    view.show_notice(NoticeKind::Info, "Transfer task cancelled", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 在后台线程重试单条失败或已取消的传输任务并刷新队列，避免远端拨号与 RPC 阻塞 GPUI 主线程。
    pub(crate) fn retry_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.show_notice(NoticeKind::Info, "Retrying transfer…", cx);

        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.retry_transfer(id).map(|_| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(transfers) => {
                    view.seen_completed_transfers.remove(&id);
                    view.apply_transfer_snapshot(transfers, cx);
                    view.show_notice(NoticeKind::Success, "Added back to the transfer queue", cx);
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 批量暂停全部进行中传输任务。
    pub(crate) fn pause_all_transfers(&mut self, cx: &mut Context<Self>) {
        match self.bridge.pause_all_transfers() {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(NoticeKind::Info, "Paused all running transfer tasks", cx);
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 批量恢复全部已暂停传输任务。
    pub(crate) fn resume_all_transfers(&mut self, cx: &mut Context<Self>) {
        match self.bridge.resume_all_transfers() {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.show_notice(NoticeKind::Info, "Resumed all paused tasks", cx);
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 在后台线程批量取消全部未完结传输任务。
    pub(crate) fn cancel_all_transfers(&mut self, cx: &mut Context<Self>) {
        self.confirming_cancel_all = false;
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { bridge.cancel_all_transfers().map(|()| bridge.transfers()) })
                .await;
            let _ = this.update(cx, |view, cx| match res {
                Ok(items) => {
                    view.apply_transfer_snapshot(items, cx);
                    view.show_notice(
                        NoticeKind::Info,
                        "Cancelled all unfinished transfer tasks",
                        cx,
                    );
                }
                Err(err) => view.show_notice(NoticeKind::Error, err, cx),
            });
        })
        .detach();
    }

    /// 清除全部已完成/已取消/已失败的历史传输记录，并同步修剪已见完成任务集合。
    pub(crate) fn clear_finished_transfers(&mut self, cx: &mut Context<Self>) {
        match self.bridge.clear_finished_transfers() {
            Ok(()) => {
                self.transfers = self.bridge.transfers();
                self.seen_completed_transfers
                    .retain(|id| self.transfers.iter().any(|item| item.task.id == *id));
                self.show_notice(NoticeKind::Info, "Cleared finished task records", cx);
            }
            Err(err) => self.show_notice(NoticeKind::Error, err, cx),
        }
    }

    /// 返回指定侧文件窗格只读引用。
    fn pane(&self, side: FilePaneSide) -> &FilePaneState {
        match side {
            FilePaneSide::Local => &self.local_pane,
            FilePaneSide::Remote => &self.remote_pane,
        }
    }

    /// 返回指定侧文件窗格可变引用。
    fn pane_mut(&mut self, side: FilePaneSide) -> &mut FilePaneState {
        match side {
            FilePaneSide::Local => &mut self.local_pane,
            FilePaneSide::Remote => &mut self.remote_pane,
        }
    }
}
