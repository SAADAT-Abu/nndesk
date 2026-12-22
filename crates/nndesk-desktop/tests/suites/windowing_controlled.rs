//! 被控胶囊窗注册表编排回归：快照借用释放、失败重建与重入句柄隔离。
//!
//! @author kongweiguang

use std::cell::RefCell;

use super::{
    BannerClearOutcome, ControlledBannerSlot, ExistingBannerOutcome, clear_banner_if_matching,
    sync_existing_banner_slot,
};

#[derive(Default)]
struct FakeRegistry {
    controlled_banner: Option<(u32, u32)>,
}

impl ControlledBannerSlot for FakeRegistry {
    type Handle = u32;
    type Banner = u32;

    /// 返回测试槽位的只读引用。
    fn banner_slot(&self) -> &Option<(Self::Handle, Self::Banner)> {
        &self.controlled_banner
    }

    /// 返回测试槽位的可变引用。
    fn banner_slot_mut(&mut self) -> &mut Option<(Self::Handle, Self::Banner)> {
        &mut self.controlled_banner
    }
}

/// 构造包含指定窗口句柄与占位视图句柄的假注册表。
fn registry_with(handle: u32) -> RefCell<FakeRegistry> {
    RefCell::new(FakeRegistry {
        controlled_banner: Some((handle, handle + 100)),
    })
}

/// 既有窗口配置失败时只清理匹配旧句柄，并明确进入下方重建流程。
#[test]
fn configuration_failure_clears_matching_slot_and_rebuilds() {
    let registry = registry_with(7);
    let outcome = sync_existing_banner_slot(&registry, |handle, banner| {
        assert_eq!((*handle, *banner), (7, 107));
        false
    });
    assert_eq!(outcome, ExistingBannerOutcome::Rebuild);
    assert_eq!(registry.borrow().controlled_banner, None);
}

/// 失效 handle 的销毁回调可重入清理注册表；快照 `Ref` 必须已释放，否则此处会确定性 panic。
#[test]
fn invalid_handle_reentrant_cleanup_does_not_panic_and_rebuilds() {
    let registry = registry_with(11);
    let outcome = sync_existing_banner_slot(&registry, |handle, _| {
        assert_eq!(*handle, 11);
        // 模拟 remove_window / 失效 handle 回调在刷新闭包内重新取得可变借用。
        registry.borrow_mut().controlled_banner = None;
        false
    });
    assert_eq!(outcome, ExistingBannerOutcome::Rebuild);
    assert_eq!(registry.borrow().controlled_banner, None);
}

/// 刷新期间重入新建的窗口句柄不同，旧失败路径不得清空它，也不应再发起重复新建。
#[test]
fn mismatched_reentrant_handle_is_preserved_and_not_rebuilt() {
    let registry = registry_with(21);
    let outcome = sync_existing_banner_slot(&registry, |handle, _| {
        assert_eq!(*handle, 21);
        registry.borrow_mut().controlled_banner = Some((22, 122));
        false
    });
    assert_eq!(outcome, ExistingBannerOutcome::Keep);
    assert_eq!(registry.borrow().controlled_banner, Some((22, 122)));
    assert_eq!(
        clear_banner_if_matching(&registry, &21),
        BannerClearOutcome::Replaced
    );
    assert_eq!(registry.borrow().controlled_banner, Some((22, 122)));
}

/// 刷新成功与空槽位分别保留现有窗口、进入首次新建，避免编排辅助改变正常路径。
#[test]
fn successful_refresh_keeps_slot_and_empty_slot_rebuilds() {
    let registry = registry_with(31);
    let outcome = sync_existing_banner_slot(&registry, |_, _| true);
    assert_eq!(outcome, ExistingBannerOutcome::Keep);
    assert_eq!(registry.borrow().controlled_banner, Some((31, 131)));

    let empty = RefCell::new(FakeRegistry::default());
    let outcome = sync_existing_banner_slot(&empty, |_, _| panic!("空槽位不得调用刷新闭包"));
    assert_eq!(outcome, ExistingBannerOutcome::Rebuild);
}
