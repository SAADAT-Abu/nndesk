//! 两种控制通道共享的目录能力协商与响应缓存。@author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, FEAT_APPS_CATALOG_V2,
    ports::{system::RemoteAppCatalogEntry, transport::PeerTransport},
};
use nndesk_domain::DeviceId;
use nndesk_protocol::{AppIconPayload, FEAT_APP_ICONS, MAX_APP_ICONS, MAX_APP_PATH_BYTES};
use tokio::{
    sync::{Mutex, watch},
    time::timeout,
};

#[cfg(test)]
#[path = "../tests/suites/app_catalog.rs"]
mod tests;

pub(crate) type Icons = HashMap<String, Vec<u8>>;

/// 锁只覆盖同一设备的目录和图标，避免并发轻量查询互相驱逐传输。
#[derive(Default)]
pub(crate) struct AppResources(Mutex<HashMap<DeviceId, Arc<Mutex<Icons>>>>);

impl AppResources {
    /// 资源随桌面运行时释放，切换桌面和轻量通道不丢失已获取的 PNG。
    pub async fn for_device(&self, device_id: DeviceId) -> tokio::sync::OwnedMutexGuard<Icons> {
        let cache = self.0.lock().await.entry(device_id).or_default().clone();
        cache.lock_owned().await
    }
}

/// 先过滤缓存再决定是否建链；仅补齐合法且唯一的缺口。
pub(crate) async fn cached_icons<Fut: Future<Output = Result<Icons, String>>>(
    cache: &mut Icons,
    paths: Vec<String>,
    fetch: impl FnOnce(Vec<String>) -> Fut,
) -> Result<Icons, String> {
    let mut seen = HashSet::new();
    let mut found = Icons::new();
    let mut missing = Vec::new();
    for path in paths {
        if path.trim().is_empty() || path.len() > MAX_APP_PATH_BYTES || !seen.insert(path.clone()) {
            continue;
        }
        if let Some(icon) = cache.get(&path) {
            found.insert(path, icon.clone());
        } else {
            missing.push(path);
        }
    }
    if !missing.is_empty() {
        for (path, png) in fetch(missing).await? {
            if cache.len() >= 512
                && let Some(old) = cache.keys().next().cloned()
            {
                cache.remove(&old);
            }
            cache.insert(path.clone(), png.clone());
            found.insert(path, png);
        }
    }
    Ok(found)
}

/// 用 watch 代替累积等待队列，超时或取消即释放订阅，空目录也是合法响应。
pub(crate) struct AppCatalog {
    pub capabilities: watch::Sender<Option<u64>>,
    entries: watch::Sender<Vec<RemoteAppCatalogEntry>>,
    icons: watch::Sender<Vec<AppIconPayload>>,
    icon_request: Mutex<()>,
}

impl AppCatalog {
    /// 轻量握手可能在流协商结束后才收到能力通告，未知与明确不支持需区分。
    pub fn new(bits: Option<u64>) -> Self {
        Self {
            capabilities: watch::Sender::new(bits),
            entries: watch::Sender::new(Vec::new()),
            icons: watch::Sender::new(Vec::new()),
            icon_request: Mutex::new(()),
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

    /// 只向本连接已有订阅者投递，禁止迟到响应被后续批次复用。
    pub fn publish_icons(&self, icons: Vec<AppIconPayload>) {
        if self.icons.send(icons).is_err() {
            tracing::debug!("忽略无等待者的图标响应");
        }
    }

    /// 对端可能在流协商完成后才通告能力，明确旧版则无需等待。
    async fn supports(&self, feature: u64) -> bool {
        let mut features = self.capabilities.subscribe();
        if features.borrow().is_none() {
            let _advertisement = timeout(Duration::from_millis(750), features.changed()).await;
        }
        features.borrow().is_some_and(|bits| bits & feature != 0)
    }

    /// 线缆没有请求号，同一连接逐批订阅并核对路径，空响应也结束本批。
    pub async fn request_icons<Fut>(
        &self,
        paths: Vec<String>,
        mut send: impl FnMut(ControlMessage) -> Fut,
    ) -> Result<Icons, String>
    where
        Fut: Future<Output = Result<(), AppError>>,
    {
        let mut result = Icons::new();
        if !self.supports(FEAT_APP_ICONS).await {
            return Ok(result);
        }
        let _guard = self.icon_request.lock().await;
        for batch in paths.chunks(MAX_APP_ICONS) {
            let mut response = self.icons.subscribe();
            timeout(Duration::from_secs(5), async {
                send(ControlMessage::GetAppIcons {
                    paths: batch.to_vec(),
                })
                .await
                .map_err(|err| err.to_string())?;
                loop {
                    response
                        .changed()
                        .await
                        .map_err(|_| "图标通道已关闭".to_owned())?;
                    let icons = response.borrow_and_update();
                    if !icons.is_empty() && !icons.iter().any(|icon| batch.contains(&icon.path)) {
                        continue;
                    }
                    for icon in icons
                        .iter()
                        .filter(|icon| batch.contains(&icon.path) && !icon.png_bytes.is_empty())
                    {
                        result.insert(icon.path.clone(), icon.png_bytes.clone());
                    }
                    return Ok::<_, String>(());
                }
            })
            .await
            .map_err(|_| "等待远端应用图标超时".to_owned())??;
        }
        Ok(result)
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
        let supports_v2 = self.supports(FEAT_APPS_CATALOG_V2).await;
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
