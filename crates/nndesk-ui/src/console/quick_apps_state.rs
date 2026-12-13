//! 目录、筛选投影与提交状态分离，避免输入时丢失跨页选择。@author kongweiguang

use std::collections::HashSet;

use nndesk_application::ports::system::{RemoteAppCatalogEntry, stable_app_id};
use nndesk_domain::{
    Device, MAX_QUICK_LAUNCH_APPS, QuickAppLaunchMode, QuickLaunchApp, pinyin::matches_app_query,
};
use uuid::Uuid;

#[cfg(test)]
#[path = "../../tests/suites/quick_apps_state.rs"]
mod tests;

#[derive(Default)]
pub(super) struct Picker {
    pub mode: QuickAppLaunchMode,
    pub catalog: Vec<RemoteAppCatalogEntry>,
    pub visible: Vec<usize>,
    pub selected: HashSet<String>,
    pub cursor: usize,
    pub quota: usize,
    pub manual: bool,
    pub loading: bool,
    pub load_error: Option<String>,
    pub saving: bool,
    pub save_error: Option<String>,
    pub last_edit: Option<super::quick_apps_manage::Edit>,
    excluded: HashSet<String>,
}

impl Picker {
    /// 排除范围和配额只从打开时的目标页计算，旧版无标识条目按规范化路径匹配。
    pub fn new(device: &Device) -> Self {
        let mode = device.last_app_tab;
        let mut excluded = HashSet::new();
        let mut count = 0;
        for app in device.quick_apps_for_mode(mode) {
            count += 1;
            excluded.insert(stable_app_id(&app.executable_path));
            excluded.extend(app.app_id.iter().cloned());
        }
        Self {
            mode,
            quota: MAX_QUICK_LAUNCH_APPS.saturating_sub(count),
            excluded,
            ..Self::default()
        }
    }

    /// 刷新只移除已消失的选项；失败时保持旧目录和勾选可重试。
    pub fn loaded(&mut self, result: Result<Vec<RemoteAppCatalogEntry>, String>, query: &str) {
        self.loading = false;
        self.load_error = None;
        match result {
            Ok(apps) => {
                let mut seen = self.excluded.clone();
                self.catalog = apps
                    .into_iter()
                    .filter(|app| {
                        let path = stable_app_id(&app.executable_path);
                        if seen.contains(&path)
                            || seen.contains(&app.app_id)
                            || app.app_id.is_empty()
                        {
                            return false;
                        }
                        seen.insert(path);
                        seen.insert(app.app_id.clone());
                        true
                    })
                    .collect();
                self.selected
                    .retain(|id| self.catalog.iter().any(|app| &app.app_id == id));
                self.filter(query);
            }
            Err(error) => self.load_error = Some(error),
        }
    }

    /// 只重建索引，搜索不改变目录顺序、行身份或已选集合。
    pub fn filter(&mut self, query: &str) {
        self.cursor = 0;
        self.visible = self
            .catalog
            .iter()
            .enumerate()
            .filter_map(|(index, app)| {
                matches_app_query(
                    query,
                    &app.name,
                    app.english_name.as_deref(),
                    &app.window_titles,
                )
                .then_some(index)
            })
            .collect();
    }

    /// 名额按整组勾选计算；搜索改变可见行数，但不能改变剩余额度。
    pub fn remaining(&self) -> usize {
        self.quota.saturating_sub(self.selected.len())
    }

    /// 键盘和鼠标共享同一上限，满额仍允许取消选择。
    pub fn toggle(&mut self, index: usize) {
        if self.saving || self.loading || self.manual {
            return;
        }
        let Some(&row) = self.visible.get(index) else {
            return;
        };
        self.cursor = index;
        self.save_error = None;
        let id = &self.catalog[row].app_id;
        if !self.selected.remove(id) && self.remaining() > 0 {
            self.selected.insert(id.clone());
        }
    }

    /// 提交按目录顺序生成独立行号，避免同一程序跨模式复用数据库主键。
    pub fn batch(&self) -> Vec<QuickLaunchApp> {
        self.catalog
            .iter()
            .filter(|app| self.selected.contains(&app.app_id))
            .map(|app| QuickLaunchApp {
                id: Uuid::new_v4(),
                launch_mode: self.mode,
                app_id: Some(app.app_id.clone()),
                name: app.name.clone(),
                executable_path: app.executable_path.clone(),
                args: Vec::new(),
                icon_key: app.icon_key.clone(),
            })
            .collect()
    }

    /// 只有真实提交成功才允许关闭，错误保留输入和选择供原地重试。
    pub fn finish(&mut self, result: Result<Device, String>) -> bool {
        self.saving = false;
        self.save_error = result.err();
        self.save_error.is_none()
    }
}
