//! 无头被控端虚拟麦克风同家族配对与防静默公放外置集成测试。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nndesk_application::{
    AppError, AudioEndpointPort,
    ports::media::{AudioFrame, AudioPlayer},
};
use nndesk_domain::AudioDeviceBrief;
use nndesk_host::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};
use nndesk_media::{PairedVirtualMicRoute, VirtualAudioFamily};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

struct StubPlayer {
    opened_render: String,
}

impl AudioPlayer for StubPlayer {
    fn play(&mut self, _frame: &AudioFrame) -> Result<(), AppError> {
        Ok(())
    }

    fn set_muted(&mut self, _muted: bool) {}

    fn set_volume(&mut self, _volume: f32) {}
}

#[derive(Default)]
struct RecordingAudioEndpoint {
    activated_selectors: Mutex<Vec<Option<String>>>,
    restore_calls: AtomicUsize,
}

impl AudioEndpointPort for RecordingAudioEndpoint {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    fn activate_virtual_mic_as_default(
        &self,
        preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError> {
        self.activated_selectors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(preferred_device_id.map(str::to_owned));
        Ok(Some(AudioDeviceBrief {
            id: preferred_device_id.unwrap_or_default().to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: true,
            is_virtual: true,
        }))
    }

    fn restore_original_default_mic(&self) -> Result<bool, AppError> {
        self.restore_calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    fn recover_stale_endpoint_on_startup(&self) -> Result<bool, AppError> {
        Ok(false)
    }
}

/// 验证缺失成对虚拟声卡时严格返回 `Ok(None)`，绝不触发播放器打开（杜绝静默物理扬声器公放）。
#[test]
fn missing_paired_virtual_mic_rejects_without_opening_speaker() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let opened = AtomicUsize::new(0);
    let res = open_paired_virtual_mic_with(
        None,
        Some(&ep_port),
        |_| None,
        |name| {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(StubPlayer {
                opened_render: name.to_owned(),
            })
        },
    );
    assert!(matches!(res, Ok(None)));
    assert_eq!(opened.load(Ordering::SeqCst), 0);
    assert!(ep.activated_selectors.lock().unwrap().is_empty());
}

/// 验证存在成对虚拟声卡时打开同家族渲染端，并精确传递配对的 `capture_device_id` 切换默认麦。
#[test]
fn paired_virtual_mic_opens_matched_render_and_switches_paired_capture_id() {
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();
    let route = PairedVirtualMicRoute {
        family: VirtualAudioFamily::VbCable,
        render_device_id: "wasapi-render-vb".to_owned(),
        render_device_name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
        capture_device_id: "wasapi-capture-vb".to_owned(),
        capture_device_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
    };
    let res = open_paired_virtual_mic_with(
        Some("VB-Audio"),
        Some(&ep_port),
        |pref| {
            assert_eq!(pref, Some("VB-Audio"));
            Some(route.clone())
        },
        |render_name| {
            Ok(StubPlayer {
                opened_render: render_name.to_owned(),
            })
        },
    )
    .expect("paired open should succeed")
    .expect("route should be present");

    assert_eq!(res.0.opened_render, "CABLE Input (VB-Audio Virtual Cable)");
    assert!(res.1.contains("VB-Cable"));
    let selectors = ep.activated_selectors.lock().unwrap().clone();
    assert_eq!(selectors, vec![Some("wasapi-capture-vb".to_owned())]);
}

/// 验证被控端断线清理必须先取消会话令牌，再持有 `voice_op_lock` 等待在途开麦任务退出后统一清空播放器并还原默认麦。
#[tokio::test]
async fn disconnect_voice_cleanup_cancels_first_and_serializes_with_voice_op_lock() {
    let cancel = CancellationToken::new();
    let voice_op_lock = Arc::new(AsyncMutex::new(()));
    let mic_enabled = Arc::new(AtomicBool::new(false));
    let intercom_enabled = Arc::new(AtomicBool::new(true));
    let mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>> =
        Arc::new(Mutex::new(Some(Box::new(StubPlayer {
            opened_render: "CABLE Input".to_owned(),
        }))));
    let ep = Arc::new(RecordingAudioEndpoint::default());
    let ep_port: Arc<dyn AudioEndpointPort> = ep.clone();

    // 模拟在途的 `spawn_mic_passthrough_op` 已持有 `voice_op_lock` 正在打开驱动
    let in_flight_guard = voice_op_lock.clone().lock_owned().await;

    let cancel_for_cleanup = cancel.clone();
    let lock_for_cleanup = Arc::clone(&voice_op_lock);
    let mic_for_cleanup = Arc::clone(&mic_enabled);
    let intercom_for_cleanup = Arc::clone(&intercom_enabled);
    let player_for_cleanup = Arc::clone(&mic_player);
    let ep_for_cleanup = Arc::clone(&ep_port);
    let cleanup_handle = tokio::spawn(async move {
        cleanup_voice_state_on_disconnect(
            &cancel_for_cleanup,
            &lock_for_cleanup,
            &mic_for_cleanup,
            &intercom_for_cleanup,
            &player_for_cleanup,
            Some(&ep_for_cleanup),
        )
        .await;
    });

    // 等待清理任务第一时间触发 cancel，同时被 voice_op_lock 阻塞等待在途任务退出
    tokio::time::timeout(std::time::Duration::from_secs(1), cancel.cancelled())
        .await
        .expect("cleanup must cancel token before awaiting voice_op_lock");
    tokio::task::yield_now().await;
    assert_eq!(
        ep.restore_calls.load(Ordering::SeqCst),
        0,
        "在途语音操作持锁期间清理逻辑不得抢先执行"
    );

    // 模拟在途任务释放锁（即便它在退出前刚写入了状态，清理任务持锁后也必须彻底兜底清零并还原默认麦）
    mic_enabled.store(true, Ordering::SeqCst);
    drop(in_flight_guard);

    cleanup_handle.await.expect("cleanup join");
    assert!(!mic_enabled.load(Ordering::SeqCst));
    assert!(!intercom_enabled.load(Ordering::SeqCst));
    assert!(mic_player.lock().unwrap().is_none());
    assert_eq!(ep.restore_calls.load(Ordering::SeqCst), 1);
}

/// 验证语音对讲成功回执在被控静音或默认输出为虚拟声卡时提供清晰提示，正常场景保持简洁。
#[test]
fn voice_intercom_detail_warns_when_host_muted_or_virtual_default_output() {
    assert_eq!(
        format_voice_intercom_opened_detail(false, None),
        "Host speaker voice chat on"
    );
    assert_eq!(
        format_voice_intercom_opened_detail(true, None),
        "Voice chat on (note: the host is muted, so unmute it first if the other side should hear)"
    );
    let virtual_only = format_voice_intercom_opened_detail(false, Some("Steam Streaming Speakers"));
    assert!(virtual_only.contains("Steam Streaming Speakers"));
    assert!(virtual_only.contains("virtual sound card"));
    let both = format_voice_intercom_opened_detail(true, Some("CABLE Input"));
    assert!(both.contains("the host is muted"));
    assert!(both.contains("CABLE Input"));
}
