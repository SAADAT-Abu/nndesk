//! 无头主机 mDNS 广播策略、IPC 热更新触发条件与停止/恢复时序回归测试。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_application::{
    AppError,
    ports::{
        storage::AppSettings,
        transport::{DiscoveredLanPeer, LanDiscovery},
    },
};
use nndesk_domain::{AccessPolicy, DeviceOs};
use nndesk_host::{
    control_ipc::{should_refresh_lan_advertising, sync_lan_advertising_after_config},
    headless_host::{initialize_lan_advertising, should_advertise_lan, sync_lan_advertising},
};

#[derive(Default)]
struct RecordingLanDiscovery {
    calls: Mutex<Vec<String>>,
}

impl RecordingLanDiscovery {
    /// 返回按调用顺序记录的广播动作，供策略和热更新时序断言。
    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls mutex poisoned").clone()
    }
}

#[async_trait::async_trait]
impl LanDiscovery for RecordingLanDiscovery {
    /// 记录启动广播及设备名，不触发真实网络副作用。
    async fn start_advertising(&self, device_name: &str, _os: DeviceOs) -> Result<(), AppError> {
        self.calls
            .lock()
            .expect("calls mutex poisoned")
            .push(format!("start:{device_name}"));
        Ok(())
    }

    /// 记录停止广播，验证外部接入关闭会落实到底层发现端口。
    async fn stop_advertising(&self) -> Result<(), AppError> {
        self.calls
            .lock()
            .expect("calls mutex poisoned")
            .push("stop".to_owned());
        Ok(())
    }

    /// 返回空发现列表，本测试只关注对外广播动作。
    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError> {
        Ok(Vec::new())
    }
}

/// 验证无头主机在发现开关与外部接入开关的四种组合下只保留被动发现或主动广播。
#[tokio::test]
async fn host_advertising_policy_covers_full_matrix() {
    for enable_lan_discovery in [false, true] {
        for allow_incoming in [false, true] {
            let discovery = RecordingLanDiscovery::default();
            let expected_start = enable_lan_discovery && allow_incoming;
            assert_eq!(
                should_advertise_lan(enable_lan_discovery, allow_incoming),
                expected_start
            );
            sync_lan_advertising(
                &discovery,
                "host-matrix",
                enable_lan_discovery,
                allow_incoming,
            )
            .await
            .expect("sync host advertising");
            assert_eq!(
                discovery.calls(),
                vec![if expected_start {
                    "start:host-matrix".to_owned()
                } else {
                    "stop".to_owned()
                }]
            );
        }
    }
}

/// 验证无头冷启动复用已有被动会话，禁播时零调用、允播时仅启动一次，不触发会重建会话的 stop。
#[tokio::test]
async fn cold_start_never_restarts_passive_session_when_advertising_is_disabled() {
    for enable_lan_discovery in [false, true] {
        for allow_incoming in [false, true] {
            let discovery = RecordingLanDiscovery::default();
            let settings = AppSettings {
                enable_lan_discovery,
                access_policy: AccessPolicy {
                    allow_incoming,
                    ..AccessPolicy::default()
                },
                device_name: "host-cold-start".to_owned(),
                ..AppSettings::default()
            };
            initialize_lan_advertising(&discovery, &settings)
                .await
                .expect("initialize host advertising");

            let expected_calls: Vec<String> = if enable_lan_discovery && allow_incoming {
                vec!["start:host-cold-start".to_owned()]
            } else {
                Vec::new()
            };
            assert_eq!(
                discovery.calls(),
                expected_calls,
                "enable={enable_lan_discovery}, allow={allow_incoming}"
            );
        }
    }
}

/// 验证 IPC 热更新即使用户只切换 `allow_incoming` 或设备名，也会进入广播刷新分支。
#[test]
fn ipc_refresh_detects_allow_incoming_and_device_name_changes() {
    let previous = AppSettings::default();
    let mut next = previous.clone();
    assert!(!should_refresh_lan_advertising(&previous, &next, false));

    next.access_policy.allow_incoming = !previous.access_policy.allow_incoming;
    assert!(
        should_refresh_lan_advertising(&previous, &next, false),
        "仅切换允许外部设备接入必须刷新广播"
    );

    next = previous.clone();
    next.device_name = format!("{}-renamed", previous.device_name);
    assert!(
        should_refresh_lan_advertising(&previous, &next, false),
        "设备名变化必须刷新广播内容"
    );

    next = previous.clone();
    next.enable_lan_discovery = !previous.enable_lan_discovery;
    assert!(should_refresh_lan_advertising(&previous, &next, false));
    assert!(
        should_refresh_lan_advertising(&previous, &previous, true),
        "显式 LAN 补丁保留既有幂等刷新行为"
    );
}

/// 验证 IPC 组合入口会按配置前后快照执行停止、恢复和改名广播，无关配置则零调用。
#[tokio::test]
async fn ipc_config_refresh_executes_stop_restore_and_rename_actions() {
    let discovery = RecordingLanDiscovery::default();
    let previous = AppSettings {
        enable_lan_discovery: true,
        access_policy: nndesk_domain::AccessPolicy {
            allow_incoming: true,
            ..nndesk_domain::AccessPolicy::default()
        },
        device_name: "before".to_owned(),
        ..AppSettings::default()
    };

    let mut disabled = previous.clone();
    disabled.access_policy.allow_incoming = false;
    assert!(
        sync_lan_advertising_after_config(&discovery, &previous, &disabled, false)
            .await
            .expect("disable advertising")
    );

    let mut enabled = disabled.clone();
    enabled.access_policy.allow_incoming = true;
    assert!(
        sync_lan_advertising_after_config(&discovery, &disabled, &enabled, false)
            .await
            .expect("restore advertising")
    );

    let unchanged = enabled.clone();
    assert!(
        !sync_lan_advertising_after_config(&discovery, &enabled, &unchanged, false)
            .await
            .expect("unchanged config must not refresh")
    );

    let mut renamed = enabled.clone();
    renamed.device_name = "after".to_owned();
    assert!(
        sync_lan_advertising_after_config(&discovery, &enabled, &renamed, false)
            .await
            .expect("rename advertising")
    );
    assert_eq!(
        discovery.calls(),
        vec!["stop", "start:before", "start:after"]
    );
}
