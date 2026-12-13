//! V2 能力门控与降级策略回归。@author kongweiguang

use super::{AppCatalog, AppError, ControlMessage, FEAT_APPS_CATALOG_V2};
use nndesk_application::{AppCatalogEntryV2, InstalledAppDescriptor};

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
        Some(AppError::Timeout("超时".into())),
        Some(AppError::InvalidState("不支持".into())),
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
