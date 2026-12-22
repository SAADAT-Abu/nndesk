//! 单应用目录授权边界。@author kongweiguang

use nndesk_application::AppError;

/// 权限检查先于闭包执行，观看会话不能探测被控设备的应用信息。
pub(crate) fn authorized_catalog<T>(
    full_control: bool,
    enumerate: impl FnOnce() -> Result<T, AppError>,
) -> Result<T, AppError> {
    if !full_control {
        return Err(AppError::PermissionDenied(
            "View-only mode cannot query the single app directory".to_owned(),
        ));
    }
    enumerate()
}
