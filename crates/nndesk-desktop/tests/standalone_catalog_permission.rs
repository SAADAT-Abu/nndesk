//! 两种宿主共用的单应用目录权限门禁回归。@author kongweiguang

#[path = "../src/host_standalone_catalog_permission.rs"]
mod permission;

use nndesk_application::AppError;

/// 观看模式必须明确拒绝且不能调用枚举闭包；完全控制保留正常结果。
#[test]
fn view_only_never_enumerates_standalone_apps() {
    let rejected = permission::authorized_catalog::<()>(false, || panic!("不应枚举"));
    assert!(
        matches!(rejected, Err(AppError::PermissionDenied(message)) if message == "View-only mode cannot query the single app directory")
    );
    assert_eq!(permission::authorized_catalog(true, || Ok(42)).unwrap(), 42);
}
