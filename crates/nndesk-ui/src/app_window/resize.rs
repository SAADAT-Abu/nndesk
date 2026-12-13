//! 只从本地布局变化发起尺寸请求，独立处理拖动预览与最终提交。
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{Bounds, Context, Pixels};

use super::StandaloneAppWindowView;

#[derive(Default)]
pub struct ResizeSync {
    local: Option<(u32, u32)>,
    pending: Option<(u32, u32)>,
}

impl ResizeSync {
    /// 首次布局仅建基线；远端主动调整引起的同尺寸布局不回发，也不取消已发预览的最终提交。
    pub fn observe(&mut self, local: (u32, u32), remote: (u32, u32)) -> bool {
        if local.0 == 0 || local.1 == 0 || self.local == Some(local) {
            return false;
        }
        let first = self.local.replace(local).is_none();
        self.pending = (!first && local != remote).then_some(local);
        self.pending.is_some()
    }

    /// 预览只读取最后一次拖动尺寸，不消费提交权。
    pub fn preview(&self) -> Option<(u32, u32)> {
        self.pending
    }

    /// 定时器和最大化边沿可能重合，只允许一次最终提交。
    pub fn commit(&mut self) -> Option<(u32, u32)> {
        self.pending.take()
    }
}

impl StandaloneAppWindowView {
    /// 更换推流或恢复远端原尺寸时取消待执行任务，避免旧预览覆盖远端决定。
    pub(super) fn cancel_resize(&mut self) {
        self.preview = None;
        self.commit = None;
        self.resize = ResizeSync::default();
        self.viewport = None;
    }

    /// 按本地 DPI 换算物理像素，持续拖动每 50ms 最多预览一次，静止 150ms 后提交。
    pub(super) fn measure(
        &mut self,
        viewport: (Bounds<Pixels>, f32, bool),
        cx: &mut Context<Self>,
    ) {
        let (bounds, scale, maximized) = viewport;
        let zoom_changed = self
            .viewport
            .replace(viewport)
            .is_some_and(|old| old.2 != maximized);
        if !self.interaction.streaming() {
            return;
        }
        let physical = |value: Pixels| (f32::from(value) * scale).round() as u32;
        let local = (physical(bounds.size.width), physical(bounds.size.height));
        let snapshot = &self.interaction.snapshot;
        let changed = self
            .resize
            .observe(local, (snapshot.remote_width, snapshot.remote_height));
        if zoom_changed {
            self.preview = None;
            self.commit = None;
            self.send_resize(true);
        } else if changed {
            if self.preview.is_none() {
                self.preview = Some(cx.spawn(async move |weak, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |view, _| {
                            view.preview = None;
                            view.send_resize(false);
                        });
                    }
                }));
            }
            self.commit = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |view, _| view.send_resize(true));
                }
            }));
        }
    }

    /// 只发送当前推流仍有效的最后一组尺寸。
    fn send_resize(&mut self, commit: bool) {
        let pending = if commit {
            self.resize.commit()
        } else {
            self.resize.preview()
        };
        if self.interaction.streaming()
            && let Some((width, height)) = pending
        {
            self.interaction
                .bridge
                .request_resize(width, height, commit);
        }
    }
}
