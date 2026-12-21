//! 桌面端 mDNS 广播策略矩阵与「允许外部设备接入」热切换回归测试。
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
use nndesk_desktop::runtime::{
    initialize_lan_advertising, should_advertise_lan, sync_lan_advertising,
};
use nndesk_domain::{AccessPolicy, DeviceOs};

#[derive(Default)]
struct RecordingLanDiscovery {
    calls: Mutex<Vec<String>>,
}

impl RecordingLanDiscovery {
    /// 返回按调用顺序记录的广播动作，供策略矩阵和热切换时序断言。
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

    /// 记录停止广播，验证关闭外部接入时不会仅停留在 UI 状态层。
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

/// 验证发现开关、外部接入开关和服务委派三个布尔维度的完整八种组合。
#[tokio::test]
async fn desktop_advertising_policy_covers_full_matrix() {
    for enable_lan_discovery in [false, true] {
        for allow_incoming in [false, true] {
            for service_delegated in [false, true] {
                let discovery = RecordingLanDiscovery::default();
                let expected_start = enable_lan_discovery && allow_incoming && !service_delegated;
                assert_eq!(
                    should_advertise_lan(enable_lan_discovery, allow_incoming, service_delegated),
                    expected_start
                );

                sync_lan_advertising(
                    &discovery,
                    "matrix-peer",
                    enable_lan_discovery,
                    allow_incoming,
                    service_delegated,
                )
                .await
                .expect("sync advertising");
                assert_eq!(
                    discovery.calls(),
                    vec![if expected_start {
                        "start:matrix-peer".to_owned()
                    } else {
                        "stop".to_owned()
                    }],
                    "enable={enable_lan_discovery}, allow={allow_incoming}, delegated={service_delegated}"
                );
            }
        }
    }
}

/// 验证冷启动复用 attach 已建立的被动会话：禁播组合零调用，允播组合只启动一次，绝不重复 stop 建会话。
#[tokio::test]
async fn cold_start_never_restarts_passive_session_when_advertising_is_disabled() {
    for enable_lan_discovery in [false, true] {
        for allow_incoming in [false, true] {
            for service_delegated in [false, true] {
                let discovery = RecordingLanDiscovery::default();
                let settings = AppSettings {
                    enable_lan_discovery,
                    access_policy: AccessPolicy {
                        allow_incoming,
                        ..AccessPolicy::default()
                    },
                    device_name: "cold-start-peer".to_owned(),
                    ..AppSettings::default()
                };
                initialize_lan_advertising(&discovery, &settings, service_delegated)
                    .await
                    .expect("initialize advertising");

                let expected_start = enable_lan_discovery && allow_incoming && !service_delegated;
                let expected_calls: Vec<String> = if expected_start {
                    vec!["start:cold-start-peer".to_owned()]
                } else {
                    Vec::new()
                };
                assert_eq!(
                    discovery.calls(),
                    expected_calls,
                    "enable={enable_lan_discovery}, allow={allow_incoming}, delegated={service_delegated}"
                );
            }
        }
    }
}

/// 验证仅切换外部接入开关会立即停止并恢复广播，服务委派始终强制停止。
#[tokio::test]
async fn allow_incoming_transition_stops_and_restores_advertising() {
    let discovery = RecordingLanDiscovery::default();
    for (allow_incoming, service_delegated) in
        [(true, false), (false, false), (true, false), (true, true)]
    {
        sync_lan_advertising(
            &discovery,
            "transition-peer",
            true,
            allow_incoming,
            service_delegated,
        )
        .await
        .expect("sync transition");
    }

    assert_eq!(
        discovery.calls(),
        vec![
            "start:transition-peer",
            "stop",
            "start:transition-peer",
            "stop",
        ]
    );
}
