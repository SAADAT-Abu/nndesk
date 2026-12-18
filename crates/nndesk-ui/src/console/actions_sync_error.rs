//! 设置同步错误的操作元数据与精确恢复判定。
//!
//! @author kongweiguang

use gpui_kit::Context;

use crate::console::{MainConsoleView, NoticeKind, SettingsSyncOperation, settings_hw_codec};

impl MainConsoleView {
    /// 统一按「本地保存错误 > 后台同步错误」优先级读取最近一次设置错误，避免回滚路径丢弃异步错误上下文。
    pub(crate) fn last_settings_error(&self) -> Option<&str> {
        crate::console::settings_view::resolve_last_settings_error(
            self.settings_save_error.as_deref(),
            self.settings_sync_error.as_deref(),
        )
    }

    /// 记录与完整配置修订绑定的同步错误，只有对应 revision 收敛后才允许自动清除。
    pub(crate) fn set_settings_sync_error_for_config(&mut self, error: String) {
        let revision = self.bridge.host_service_status().desired_config_revision;
        self.set_settings_sync_error_for_revision(revision, error);
    }

    /// 记录明确 revision 的异步错误，避免查询时已推进到更新操作而丢失原失败标识。
    pub(crate) fn set_settings_sync_error_for_revision(&mut self, revision: u64, error: String) {
        self.settings_sync_error_operation =
            (revision > 0).then_some(SettingsSyncOperation::ConfigRevision(revision));
        self.settings_sync_error = Some(error);
    }

    /// 记录连接/重测等独立操作错误，成功回执只能清除相同操作标识。
    pub(crate) fn set_settings_sync_error_for_operation(
        &mut self,
        error: String,
        operation: SettingsSyncOperation,
    ) {
        self.settings_sync_error_operation = Some(operation);
        self.settings_sync_error = Some(error);
    }

    /// 同时清除错误文本和操作元数据，防止旧回执在后续快照中误触发恢复。
    pub(crate) fn clear_settings_sync_error(&mut self) {
        self.settings_sync_error = None;
        self.settings_sync_error_operation = None;
    }

    /// 按操作标识和 revision 门禁完成错误恢复，绝不让无关成功回执误清其他设置错误。
    pub(crate) fn complete_settings_sync_operation(
        &mut self,
        operation: SettingsSyncOperation,
    ) -> bool {
        let host_service = self.bridge.host_service_status();
        if settings_hw_codec::settings_sync_error_cleared_by_operation(
            self.settings_sync_error_operation,
            operation,
            &host_service,
        ) {
            self.clear_settings_sync_error();
            true
        } else {
            false
        }
    }

    /// 配置操作成功后查询最新 revision，再执行统一的操作恢复判定。
    pub(crate) fn recover_settings_sync_error_if_converged(&mut self) -> bool {
        let revision = self.bridge.host_service_status().desired_config_revision;
        self.complete_settings_sync_operation(SettingsSyncOperation::ConfigRevision(revision))
    }

    /// 应用后台配置推送结果；成功只刷新快照，错误则绑定原 revision 并立即反馈。
    pub fn apply_config_sync_result(
        &mut self,
        revision: u64,
        result: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => self.refresh_snapshots(cx),
            Err(err) => {
                if settings_hw_codec::config_sync_error_is_stale(
                    &self.bridge.host_service_status(),
                    revision,
                ) {
                    self.refresh_snapshots(cx);
                    return;
                }
                self.settings_status_note = None;
                self.set_settings_sync_error_for_revision(revision, err.clone());
                self.show_notice(NoticeKind::Error, err, cx);
                cx.notify();
            }
        }
    }

    /// 处理后台异步保存核心设置失败：先同步刷新已回滚的权威快照，再保留可见错误横幅与提示，避免静默回弹。
    pub fn apply_settings_save_rollback_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.refresh_snapshots(cx);
        self.settings_status_note = None;
        self.settings_save_error = Some(error.clone());
        self.show_notice(NoticeKind::Error, error, cx);
        cx.notify();
    }
}
