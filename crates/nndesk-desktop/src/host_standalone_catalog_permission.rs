//! 单应用目录授权边界。@author kongweiguang

use nndesk_application::AppError;

/// 权限检查先于闭包执行，观看会话不能探测被控设备的应用信息。
pub(crate) fn authorized_catalog<T>(
    full_control: bool,
    enumerate: impl FnOnce() -> Result<T, AppError>,
) -> Result<T, AppError> {
    if !full_control {
        return Err(AppError::PermissionDenied(
            "观看模式不能查询单应用目录".to_owned(),
        ));
    }
    enumerate()
}
