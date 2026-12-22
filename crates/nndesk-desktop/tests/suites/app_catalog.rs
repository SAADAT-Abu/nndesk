//! V2 能力门控与降级策略回归。@author kongweiguang

use super::{AppCatalog, AppError, ControlMessage, FEAT_APPS_CATALOG_V2};
use nndesk_application::{AppCatalogEntryV2, InstalledAppDescriptor};

/// 旧版缺少专用能力时不得退回包含不可附着入口的普通目录。
#[tokio::test]
async fn standalone_catalog_legacy_does_not_send() {
    for bits in [
        FEAT_APPS_CATALOG_V2,
        super::FEAT_STANDALONE_APP_CATALOG,
        super::FEAT_STANDALONE_APP,
    ] {
        let catalog = AppCatalog::new(Some(bits));
        let result = catalog
            .request_standalone(|_| {
                std::future::ready(Err(AppError::InvalidState("不应发送".into())))
            })
            .await;
        assert!(result.unwrap_err().contains("upgrade"));
    }
}

/// 空目录是成功结果，明确错误必须原样传递且不能被旧响应污染。
#[tokio::test]
async fn standalone_catalog_correlates_and_propagates_errors() {
    let catalog = AppCatalog::new(Some(
        super::FEAT_STANDALONE_APP_CATALOG | super::FEAT_STANDALONE_APP,
    ));
    let first = catalog
        .request_standalone(|message| {
            let ControlMessage::ListStandaloneApps { request_id } = message else {
                panic!("请求类型错误")
            };
            catalog.publish_standalone(request_id, Vec::new(), None);
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    assert!(first.is_empty());
    let second = catalog
        .request_standalone(|message| {
            let ControlMessage::ListStandaloneApps { request_id } = message else {
                panic!("请求类型错误")
            };
            catalog.publish_standalone(request_id - 1, Vec::new(), None);
            catalog.publish_standalone(request_id, Vec::new(), Some("远端失败".into()));
            catalog.publish_standalone(request_id - 1, Vec::new(), None);
            std::future::ready(Ok(()))
        })
        .await;
    assert_eq!(second.unwrap_err(), "远端失败");
}

/// 同设备的查询借用必须阻止空闲回收，取消任务则自动归还最后一个借用。
#[tokio::test]
async fn app_resource_leases_survive_overlap_and_release_on_cancellation() {
    use super::AppResources;
    use nndesk_domain::DeviceId;
    use std::sync::Arc;
    let resources = Arc::new(AppResources::default());
    let device = DeviceId::new();
    let other = DeviceId::new();
    let first = resources.lease(device, || {});
    let second = resources.lease(device, || {});
    assert!(!resources.with_idle_device(device, || true));
    assert!(resources.with_idle_device(other, || true));
    drop(first);
    assert!(!resources.with_idle_device(device, || true));
    let task = tokio::spawn(async move {
        let _lease = second;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    task.abort();
    let _ = task.await;
    assert!(resources.with_idle_device(device, || true));
}

/// 同一设备的建链互斥不应阻塞其他设备，取消等待者也不能占住下一次建链。
#[tokio::test]
async fn connection_attempts_are_serialized_per_device() {
    use super::AppResources;
    use nndesk_domain::DeviceId;
    use std::sync::Arc;
    let resources = Arc::new(AppResources::default());
    let device = DeviceId::new();
    let first = resources.connect_device(device).await;
    let other = resources.connect_device(DeviceId::new()).await;
    let waiting_resources = resources.clone();
    let waiter = tokio::spawn(async move { waiting_resources.connect_device(device).await });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    waiter.abort();
    let _ = waiter.await;
    drop(first);
    let _next = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        resources.connect_device(device),
    )
    .await
    .expect("取消的等待者不能阻塞后续建链");
    drop(other);
}

/// 图标不支持时连请求都不能发出，明确空结果供界面回退。
#[tokio::test]
async fn legacy_icons_do_not_send() {
    let catalog = AppCatalog::new(Some(FEAT_APPS_CATALOG_V2));
    let result = catalog
        .request_icons(vec!["a.exe".into()], |_| {
            std::future::ready(Err(AppError::InvalidState("旧端不应收到请求".into())))
        })
        .await
        .unwrap();
    assert!(result.is_empty());
}

/// 即时响应不能抢跑，跨批去重、跨设备隔离，缓存全中时不允许重新建链。
#[tokio::test]
async fn bounded_icon_requests_are_correlated_and_cached_per_device() {
    use super::{AppIconPayload, AppResources, FEAT_APP_ICONS, MAX_APP_ICONS, cached_icons};
    use nndesk_domain::DeviceId;
    let resources = AppResources::default();
    let device = DeviceId::new();
    let catalog = AppCatalog::new(Some(FEAT_APP_ICONS));
    let mut paths: Vec<_> = (0..=MAX_APP_ICONS)
        .map(|number| format!("app{number}"))
        .collect();
    paths.push("app0".into());
    let mut batches = vec![];
    let mut cache = resources.for_device(device).await;
    let icons = cached_icons(&mut cache, paths.clone(), |missing| {
        catalog.request_icons(missing, |request| {
            let ControlMessage::GetAppIcons { paths } = request else {
                panic!("应发送图标请求")
            };
            batches.push(paths.len());
            let mut response: Vec<_> = paths
                .into_iter()
                .map(|path| AppIconPayload {
                    path,
                    png_bytes: vec![1, 2, 3],
                })
                .collect();
            if response.len() == 1 {
                response.push(AppIconPayload {
                    path: "other".into(),
                    png_bytes: vec![4],
                });
            }
            catalog.publish_icons(response);
            std::future::ready(Ok(()))
        })
    })
    .await
    .unwrap();
    assert_eq!(batches, [MAX_APP_ICONS, 1]);
    assert_eq!(icons.len(), MAX_APP_ICONS + 1);
    assert!(!icons.contains_key("other"));
    drop(cache);
    let mut cache = resources.for_device(device).await;
    let reused = cached_icons(&mut cache, paths, |_| {
        std::future::ready(Err("不应建链".into()))
    })
    .await
    .unwrap();
    assert_eq!(reused, icons);
    assert!(resources.for_device(DeviceId::new()).await.is_empty());
}

/// 已声明能力的空 V2 列表也是有效结果，不能因此重发旧指令。
#[tokio::test]
async fn advertised_v2_accepts_empty_response() {
    let cache = AppCatalog::new(Some(FEAT_APPS_CATALOG_V2));
    let apps = cache
        .request(|message| {
            assert!(matches!(message, ControlMessage::ListAppsCatalogV2));
            cache.publish(Vec::<AppCatalogEntryV2>::new());
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    assert!(apps.is_empty());
}

/// 无能力直接使用 V1，明确不支持和超时各只允许一次降级。
#[tokio::test]
async fn fallback_is_bounded_and_capability_gated() {
    for failure in [
        None,
        Some(AppError::Timeout("Timeout".into())),
        Some(AppError::InvalidState("Not supported".into())),
    ] {
        let advertised = failure.is_some();
        let cache = AppCatalog::new(Some(if advertised { FEAT_APPS_CATALOG_V2 } else { 0 }));
        let mut failure = failure;
        let mut requests = Vec::new();
        let apps = cache
            .request(|message| {
                requests.push(message.clone());
                if matches!(message, ControlMessage::ListAppsCatalogV2) {
                    return std::future::ready(Err(failure.take().unwrap()));
                }
                assert!(matches!(message, ControlMessage::ListInstalledApps));
                cache.publish(vec![InstalledAppDescriptor {
                    name: "编辑器".into(),
                    executable_path: "editor.exe".into(),
                    icon_key: None,
                }]);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        assert_eq!(requests.len(), if advertised { 2 } else { 1 });
        assert!(!apps[0].app_id.is_empty());
    }
}

/// 权限错误即使带有“不支持”字样也要原样终止。
#[tokio::test]
async fn permission_denial_does_not_retry() {
    let cache = AppCatalog::new(Some(FEAT_APPS_CATALOG_V2));
    let err = cache
        .request(|message| {
            assert!(matches!(message, ControlMessage::ListAppsCatalogV2));
            std::future::ready(Err(AppError::PermissionDenied("不支持当前权限".into())))
        })
        .await
        .unwrap_err();
    assert!(err.contains("不支持当前权限"));
}
