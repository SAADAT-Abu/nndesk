//! 自建云端目录与账号同步 HTTP/JSON 客户端模块（供桌面端与系统服务宿主共同复用）。
//!
//! @author kongweiguang

pub mod server_client;
mod server_errors;

pub use server_client::*;
