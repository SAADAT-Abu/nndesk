//! 系统服务控制管道原语与有界等待；不包含连接状态判定，避免 I/O 副作用绕过收敛状态机。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_domain::EndpointIdentity;
use nndesk_infrastructure::{
    HOST_CONTROL_PIPE_NAME, HostServiceRequest, HostServiceResponse, HostServiceSnapshot,
    send_host_control_request,
};

pub(super) const INITIAL_PIPE_WAIT_BUDGET: Duration = Duration::from_secs(6);
pub(super) const ADOPT_RESPAWN_WAIT_BUDGET: Duration = Duration::from_secs(8);
pub(super) const IPC_CALL_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// 硬件编解码开关同步与强制重测等待超时：覆盖服务端 15s 隔离探针上限并保留传输余量。
pub const CODEC_PROBE_IPC_TIMEOUT: Duration = Duration::from_secs(20);

/// 返回生产环境默认控制管道名，集中管理平台常量，避免测试和启动路径漂移。
pub(super) fn default_pipe_name() -> String {
    HOST_CONTROL_PIPE_NAME.to_owned()
}

/// 发送一条控制请求并将传输错误转换为可展示中文，响应语义由收敛层统一解释。
pub(super) async fn send_request(
    pipe_name: &str,
    request: &HostServiceRequest,
    timeout: Duration,
) -> Result<HostServiceResponse, String> {
    send_host_control_request(pipe_name, request, timeout)
        .await
        .map_err(|err| err.to_string())
}

/// 读取一份权威快照；非快照响应一律视为协议错误，不在地基层猜测在线状态。
pub(super) async fn get_snapshot(
    pipe_name: &str,
    timeout: Duration,
) -> Result<HostServiceSnapshot, String> {
    match send_request(pipe_name, &HostServiceRequest::GetSnapshot, timeout).await? {
        HostServiceResponse::Snapshot(snapshot) => Ok(*snapshot),
        other => Err(format!(
            "The system service returned an abnormal snapshot response: {other:?}"
        )),
    }
}

/// 在有界预算内等待管道首次可用；这里只负责传输探测，不把结果直接标记 Ready。
pub(super) async fn wait_for_snapshot(
    pipe_name: &str,
    budget: Duration,
) -> Option<HostServiceSnapshot> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if let Ok(snapshot) = get_snapshot(pipe_name, Duration::from_millis(700)).await {
            return Some(snapshot);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 等待身份移交后的新 Worker；必须同时满足目标 Endpoint 和已移交标记，旧 Worker 残留快照无效。
pub(super) async fn wait_for_adopted_snapshot(
    pipe_name: &str,
    expected_endpoint_id: &EndpointIdentity,
    budget: Duration,
) -> Option<HostServiceSnapshot> {
    let deadline = tokio::time::Instant::now() + budget;
    // 先让旧 Worker 有机会优雅关闭管道，随后仍以 Endpoint 校验作为唯一接纳条件。
    tokio::time::sleep(Duration::from_millis(300)).await;
    loop {
        if let Ok(snapshot) = get_snapshot(pipe_name, Duration::from_millis(700)).await
            && snapshot.identity_adopted
            && snapshot.endpoint_id == *expected_endpoint_id
        {
            return Some(snapshot);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
