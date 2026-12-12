//! 两种控制通道共享的目录能力协商与响应缓存。@author kongweiguang

use std::time::Duration;

use nndesk_application::{
    AppError, ControlMessage, FEAT_APPS_CATALOG_V2,
    ports::{system::RemoteAppCatalogEntry, transport::PeerTransport},
};
use tokio::{sync::watch, time::timeout};

#[cfg(test)]
#[path = "../tests/suites/app_catalog.rs"]
mod tests;

/// 用 watch 代替累积等待队列，超时或取消即释放订阅，空目录也是合法响应。
pub(crate) struct AppCatalog {
    pub capabilities: watch::Sender<Option<u64>>,
    entries: watch::Sender<Vec<RemoteAppCatalogEntry>>,
}

impl AppCatalog {
    /// 轻量握手可能在流协商结束后才收到能力通告，未知与明确不支持需区分。
    pub fn new(bits: Option<u64>) -> Self {
        Self {
            capabilities: watch::Sender::new(bits),
            entries: watch::Sender::new(Vec::new()),
        }
    }

    /// 兼容 V1 和 V2 泵，不丢弃增强字段。
    pub fn publish(&self, apps: Vec<impl Into<RemoteAppCatalogEntry>>) {
        self.entries
            .send_replace(apps.into_iter().map(Into::into).collect());
    }

    /// GUI 只读快照，不跨线程等待网络。
    pub fn cached(&self) -> Vec<RemoteAppCatalogEntry> {
        self.entries.borrow().clone()
    }

    /// 订阅先于请求，避免本机回环响应抢跑；只有不支持或超时才尝试旧指令。
    pub async fn query(
        &self,
        transport: &dyn PeerTransport,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        self.request(|request| async move { transport.send_control(&request).await })
            .await
    }

    /// 协商与实际发送解耦，权限和连接故障不能被旧版重试掩盖。
    async fn request<Fut>(
        &self,
        mut send: impl FnMut(ControlMessage) -> Fut,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String>
    where
        Fut: Future<Output = Result<(), AppError>>,
    {
        let mut features = self.capabilities.subscribe();
        if features.borrow().is_none() {
            let _advertisement = timeout(Duration::from_millis(750), features.changed()).await;
        }
        let supports_v2 = features
            .borrow()
            .is_some_and(|bits| bits & FEAT_APPS_CATALOG_V2 != 0);
        let mut responses = self.entries.subscribe();
        for v2 in [true, false] {
            if v2 && !supports_v2 {
                continue;
            }
            let request = if v2 {
                ControlMessage::ListAppsCatalogV2
            } else {
                ControlMessage::ListInstalledApps
            };
            let result = timeout(Duration::from_secs(7), async {
                send(request).await?;
                responses
                    .changed()
                    .await
                    .map_err(|_| AppError::Cancelled("应用目录连接已关闭".into()))
            })
            .await;
            match result {
                Ok(Ok(())) => return Ok(self.cached()),
                Err(_) | Ok(Err(AppError::Timeout(_))) => continue,
                Ok(Err(AppError::InvalidState(err) | AppError::Transport(err)))
                    if v2
                        && (err.contains("不支持")
                            || err.to_lowercase().contains("unsupported")) =>
                {
                    continue;
                }
                Ok(Err(err)) => return Err(format!("请求远端应用目录失败：{err}")),
            }
        }
        Err("等待远端应用目录超时，请重试或手动输入应用路径".into())
    }
}
