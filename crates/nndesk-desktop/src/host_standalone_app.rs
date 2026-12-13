//! 两个组合根共用同一窗口泵，避免权限检查与回收顺序漂移。
//! @author kongweiguang

#[path = "../../nndesk-host/src/session_standalone_app.rs"]
mod shared;
pub(crate) use shared::*;
