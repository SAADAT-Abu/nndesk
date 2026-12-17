//! 无头被控端剪贴板契约回归：
//! 1. 退出会话后不得留下可覆盖新会话的迟到写入（写盘令牌栅栏）；
//! 2. 远端覆写本机剪贴板后，出站摘要去重必须失效（`A → B → A` 的第二次 `A` 仍会发送）。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::{
    ClipboardBackend, ClipboardOutboundGuard, InfraError, MemoryClipboardBackend,
    SystemClipboardPort,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// 被退役会话的迟到阻塞写必须被栅栏拦下，绝不覆盖新会话刚写入的剪贴板。
#[tokio::test]
async fn retired_session_write_cannot_overwrite_live_clipboard() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());
    let token = nndesk_infrastructure::acquire_clipboard_write_token();
    assert!(
        port.write_fenced(&ClipboardPayload::Text("live-session".to_owned()), token)
            .await?
    );
    // 会话结束：令牌退役。
    nndesk_infrastructure::retire_clipboard_write_token(token);
    assert!(
        !port
            .write_fenced(
                &ClipboardPayload::Text("late-dead-session".to_owned()),
                token
            )
            .await?
    );
    assert_eq!(
        backend.read_raw()?,
        Some(ClipboardPayload::Text("live-session".to_owned()))
    );
    Ok(())
}

/// 出站去重必须绑定远端覆写代次：远端写入 B 之后，本地重新复制回 A 必须再次同步。
#[tokio::test]
async fn outbound_dedup_is_invalidated_by_remote_write() -> TestResult {
    let guard = ClipboardOutboundGuard::new();
    let alpha = blake3::hash(b"A:alpha");
    let first = Some((guard.generation(), alpha));
    assert!(guard.is_duplicate(first, alpha));
    // 远端写入 B：作废旧摘要。
    guard.invalidate();
    assert!(
        !guard.is_duplicate(first, alpha),
        "远端覆写后必须允许再次发送原内容"
    );
    Ok(())
}

/// 同一进程内并存的两个写盘令牌互不影响，只有被退役的那个会失效。
#[test]
fn retiring_one_token_keeps_other_sessions_writable() {
    let live = nndesk_infrastructure::acquire_clipboard_write_token();
    let retired = nndesk_infrastructure::acquire_clipboard_write_token();
    nndesk_infrastructure::retire_clipboard_write_token(retired);
    assert!(nndesk_infrastructure::clipboard_write_token_is_active(live));
    assert!(!nndesk_infrastructure::clipboard_write_token_is_active(
        retired
    ));
    // 收尾：避免退役表无限增长影响后续用例（上限 256，纯防御性）。
    nndesk_infrastructure::retire_clipboard_write_token(live);
}

/// 编译期确保测试桩仍可实现完整后端契约。
fn _assert_backend_contract<T: ClipboardBackend>() {}
fn _assert_port_object_safe(_: &dyn ClipboardPort) {}
fn _assert_error(_: InfraError) {}
