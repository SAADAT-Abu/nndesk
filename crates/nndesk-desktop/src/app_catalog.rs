//! 两种控制通道共享的目录能力协商与响应缓存。@author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, FEAT_APPS_CATALOG_V2,
    ports::{system::RemoteAppCatalogEntry, transport::PeerTransport},
};
use nndesk_domain::DeviceId;
use nndesk_protocol::{
    AppCatalogEntryV2, AppIconPayload, FEAT_APP_ICONS, FEAT_STANDALONE_APP,
    FEAT_STANDALONE_APP_CATALOG, MAX_APP_ICONS, MAX_APP_PATH_BYTES,
};
use tokio::{
    sync::{Mutex, watch},
    time::timeout,
};

#[cfg(test)]
#[path = "../tests/suites/app_catalog.rs"]
mod tests;

pub(crate) type Icons = HashMap<String, Vec<u8>>;
type StandaloneResponse = Option<(u64, Result<Vec<RemoteAppCatalogEntry>, String>)>;

/// 锁只覆盖同一设备的目录和图标，避免并发轻量查询互相驱逐传输。
#[derive(Default)]
pub(crate) struct AppResources {
    caches: Mutex<HashMap<DeviceId, Arc<Mutex<Icons>>>>,
    connections: Mutex<HashMap<DeviceId, Arc<Mutex<()>>>>,
    leases: Arc<StdMutex<HashMap<DeviceId, usize>>>,
}

pub(crate) struct AppResourceLease {
    leases: Arc<StdMutex<HashMap<DeviceId, usize>>>,
    device: DeviceId,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for AppResourceLease {
    /// 取消和正常结束共用归还路径；先释放计数锁再回收，避免重入死锁。
    fn drop(&mut self) {
        {
            let mut leases = self
                .leases
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(count) = leases.get_mut(&self.device) {
                *count -= 1;
                if *count == 0 {
                    leases.remove(&self.device);
                }
            }
        }
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

impl AppResources {
    /// 资源随桌面运行时释放，切换桌面和轻量通道不丢失已获取的 PNG。
    pub async fn for_device(&self, device_id: DeviceId) -> tokio::sync::OwnedMutexGuard<Icons> {
        let cache = self
            .caches
            .lock()
            .await
            .entry(device_id)
            .or_default()
            .clone();
        cache.lock_owned().await
    }

    /// 同设备建链串行复查缓存，防止并发拨号覆盖并关闭另一条使用中的连接。
    pub async fn connect_device(&self, device_id: DeviceId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .connections
            .lock()
            .await
            .entry(device_id)
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    /// 借用注册与回收检查共用一把短锁，避免空闲判断后连接被新查询借走。
    pub fn lease(
        &self,
        device: DeviceId,
        on_drop: impl FnOnce() + Send + 'static,
    ) -> AppResourceLease {
        let mut leases = self
            .leases
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *leases.entry(device).or_default() += 1;
        AppResourceLease {
            leases: Arc::clone(&self.leases),
            device,
            on_drop: Some(Box::new(on_drop)),
        }
    }

    /// 仅在没有应用查询借用期间执行回收，闭包不得等待或重新进入本注册表。
    pub fn with_idle_device(&self, device: DeviceId, reclaim: impl FnOnce() -> bool) -> bool {
        let leases = self
            .leases
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if leases.contains_key(&device) {
            false
        } else {
            reclaim()
        }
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
    standalone: watch::Sender<StandaloneResponse>,
    standalone_sequence: AtomicU64,
    standalone_current: StdMutex<u64>,
}

impl AppCatalog {
    /// 轻量握手可能在流协商结束后才收到能力通告，未知与明确不支持需区分。
    pub fn new(bits: Option<u64>) -> Self {
        Self {
            capabilities: watch::Sender::new(bits),
            entries: watch::Sender::new(Vec::new()),
            icons: watch::Sender::new(Vec::new()),
            icon_request: Mutex::new(()),
            standalone: watch::Sender::new(None),
            standalone_sequence: AtomicU64::new(1),
            standalone_current: StdMutex::new(0),
        }
    }

    /// 兼容 V1 和 V2 泵，不丢弃增强字段。
    pub fn publish(&self, apps: Vec<impl Into<RemoteAppCatalogEntry>>) {
        self.entries
            .send_replace(apps.into_iter().map(Into::into).collect());
    }

    /// 请求号隔离过期响应，空目录与宿主枚举失败保持不同语义。
    pub fn publish_standalone(
        &self,
        request_id: u64,
        apps: Vec<AppCatalogEntryV2>,
        error: Option<String>,
    ) {
        let current = self
            .standalone_current
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *current != request_id {
            return;
        }
        let result = match error {
            Some(error) => Err(error),
            None => Ok(apps.into_iter().map(Into::into).collect()),
        };
        self.standalone.send_replace(Some((request_id, result)));
    }

    /// 独立应用必须使用专用目录，旧目录包含无法附着的入口，不能回退。
    pub async fn query_standalone(
        &self,
        transport: &dyn PeerTransport,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String> {
        self.request_standalone(|request| async move { transport.send_control(&request).await })
            .await
    }

    /// 先订阅再发送，并按编号排除超时后到达的旧请求响应。
    async fn request_standalone<Fut>(
        &self,
        mut send: impl FnMut(ControlMessage) -> Fut,
    ) -> Result<Vec<RemoteAppCatalogEntry>, String>
    where
        Fut: Future<Output = Result<(), AppError>>,
    {
        if !self.supports(FEAT_STANDALONE_APP_CATALOG).await
            || !self.supports(FEAT_STANDALONE_APP).await
        {
            return Err(
                "The remote version does not support the single app directory. Please upgrade"
                    .to_owned(),
            );
        }
        let request_id = self.standalone_sequence.fetch_add(1, Ordering::Relaxed);
        let mut responses = self.standalone.subscribe();
        *self
            .standalone_current
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = request_id;
        timeout(Duration::from_secs(7), async {
            send(ControlMessage::ListStandaloneApps { request_id })
                .await
                .map_err(|error| error.to_string())?;
            loop {
                responses
                    .changed()
                    .await
                    .map_err(|_| "Single app directory channel closed".to_owned())?;
                if let Some((id, result)) = responses.borrow_and_update().as_ref()
                    && *id == request_id
                {
                    return result.clone();
                }
            }
        })
        .await
        .map_err(|_| "Timed out waiting for the remote single app directory".to_owned())?
    }

    /// GUI 只读快照，不跨线程等待网络。
    pub fn cached(&self) -> Vec<RemoteAppCatalogEntry> {
        self.entries.borrow().clone()
    }

    /// 只向本连接已有订阅者投递，禁止迟到响应被后续批次复用。
    pub fn publish_icons(&self, icons: Vec<AppIconPayload>) {
        if self.icons.send(icons).is_err() {
            tracing::debug!("Ignoring an icon response with no waiter");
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
                        .map_err(|_| "Icon channel closed".to_owned())?;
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
            .map_err(|_| "Timed out waiting for the remote app icon".to_owned())??;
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
                    .map_err(|_| AppError::Cancelled("App directory connection closed".into()))
            })
            .await;
            match result {
                Ok(Ok(())) => return Ok(self.cached()),
                Err(_) | Ok(Err(AppError::Timeout(_))) => continue,
                Ok(Err(AppError::InvalidState(err) | AppError::Transport(err)))
                    if v2
                        && (err.contains("不支持") || {
                            let lower = err.to_lowercase();
                            lower.contains("unsupported") || lower.contains("not supported")
                        }) =>
                {
                    continue;
                }
                Ok(Err(err)) => {
                    return Err(format!("Failed to request the remote app directory: {err}"));
                }
            }
        }
        Err("Timed out waiting for the remote app directory. Please retry or enter the app path manually".into())
    }
}
