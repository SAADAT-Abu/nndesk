//! V2 能力门控与降级策略回归。@author kongweiguang

use super::{AppCatalog, AppError, ControlMessage, FEAT_APPS_CATALOG_V2};
use nndesk_application::{AppCatalogEntryV2, InstalledAppDescriptor};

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
