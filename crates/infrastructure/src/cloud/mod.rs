//! HTTP/JSON client module for self-hosted cloud directory and account sync (shared by the desktop
//! app and the system service host).
//!
//! @author kongweiguang

pub mod server_client;
mod server_errors;

pub use server_client::*;
