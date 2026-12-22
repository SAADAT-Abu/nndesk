//! Regression tests for the Windows UIPI silent block decision matrix and self-healing of
//! controller decoder post-IDR silent `Ok(None)` hangs.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::ViewerMediaRunner;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

#[cfg(windows)]
use nndesk_media::input::win_sendinput::{
    SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
    SECURITY_MANDATORY_SYSTEM_RID, TargetPrivilegeProbe, WinProcessPrivilege,
    current_process_privilege, is_uipi_target_blocked,
};

fn make_packet(seq: u64, keyframe: bool) -> EncodedFrame {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    let payload = if keyframe {
        // Minimal H.264 Annex-B IDR NALU placeholder, making sure `ParameterSetCache` recognizes it
        // as a valid non-empty IDR.
        vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21]
    } else {
        vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22, 0x11]
    };
    EncodedFrame {
        header: VideoFrameHeader::new(
            seq,
            seq.saturating_mul(16_667),
            0,
            WireVideoCodec::H264,
            flags,
            payload.len() as u32,
        ),
        payload,
    }
}

fn make_decoded(seq: u64) -> DecodedFrame {
    DecodedFrame {
        frame_seq: seq,
        width: 16,
        height: 16,
        stride: 64,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: seq.saturating_mul(16_667),
        decode_time_us: 150,
        data: vec![255u8; 16 * 16 * 4],
    }
}

/// Programmable decoder double: the first frame decodes successfully (making
/// `saw_idr_since_reset == true`), then it returns `Ok(None)` forever, simulating a silent hardware
/// MFT hang.
struct WedgingDecoder {
    is_hw: bool,
    healthy_frames_remaining: usize,
}

impl VideoDecoder for WedgingDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        self.is_hw
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        if self.healthy_frames_remaining > 0 {
            self.healthy_frames_remaining -= 1;
            return Ok(Some(make_decoded(packet.header.frame_seq)));
        }
        Ok(None)
    }

    fn flush(&mut self) {}
}

/// Rebuilt decoder double that always produces frames healthily.
struct HealthyDecoder {
    is_hw: bool,
}

impl VideoDecoder for HealthyDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        self.is_hw
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        Ok(Some(make_decoded(packet.header.frame_seq)))
    }

    fn flush(&mut self) {}
}

#[cfg(windows)]
#[test]
fn uipi_privilege_decision_matrix_covers_il_uiaccess_and_access_denied() {
    let medium = WinProcessPrivilege {
        integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
        ui_access: false,
    };
    let medium_uiaccess = WinProcessPrivilege {
        integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
        ui_access: true,
    };
    let high = WinProcessPrivilege {
        integrity_rid: SECURITY_MANDATORY_HIGH_RID,
        ui_access: false,
    };
    let system = WinProcessPrivilege {
        integrity_rid: SECURITY_MANDATORY_SYSTEM_RID,
        ui_access: true,
    };
    let low = WinProcessPrivilege {
        integrity_rid: SECURITY_MANDATORY_LOW_RID,
        ui_access: false,
    };

    // Medium -> High (elevated windows such as an admin Task Manager) must be judged a UIPI block.
    assert!(is_uipi_target_blocked(
        medium,
        TargetPrivilegeProbe::Resolved(high)
    ));
    // Medium (non-uiAccess) -> Medium (uiAccess) must be judged a block.
    assert!(is_uipi_target_blocked(
        medium,
        TargetPrivilegeProbe::Resolved(medium_uiaccess)
    ));
    // Medium -> ordinary windows at the same or lower level are not blocked.
    assert!(!is_uipi_target_blocked(
        medium,
        TargetPrivilegeProbe::Resolved(medium)
    ));
    assert!(!is_uipi_target_blocked(
        medium,
        TargetPrivilegeProbe::Resolved(low)
    ));
    // A Medium minimal rights probe returning AccessDenied for the target process (PPL/elevated
    // processes) is treated as blocked.
    assert!(is_uipi_target_blocked(
        medium,
        TargetPrivilegeProbe::AccessDenied
    ));
    // An unavailable target (window already closed and so on) must never be falsely reported.
    assert!(!is_uipi_target_blocked(
        medium,
        TargetPrivilegeProbe::Unavailable
    ));
    // An admin host (High) operating an admin window (High) is not blocked, while operating a
    // SYSTEM window still reports a block.
    assert!(!is_uipi_target_blocked(
        high,
        TargetPrivilegeProbe::Resolved(high)
    ));
    assert!(is_uipi_target_blocked(
        high,
        TargetPrivilegeProbe::Resolved(system)
    ));
    // A signed accessibility elevated Medium (uiAccess=true) process can pass through UIPI of high
    // integrity windows on the default desktop.
    assert!(!is_uipi_target_blocked(
        medium_uiaccess,
        TargetPrivilegeProbe::Resolved(high)
    ));
    // A SYSTEM system service host is never blocked by desktop UIPI.
    assert!(!is_uipi_target_blocked(
        system,
        TargetPrivilegeProbe::Resolved(high)
    ));
    assert!(!is_uipi_target_blocked(
        system,
        TargetPrivilegeProbe::AccessDenied
    ));
}

#[cfg(windows)]
#[test]
fn windows_current_process_privilege_resolves_valid_pid_and_integrity_level() {
    let (pid, priv_info) =
        current_process_privilege().expect("Windows 当前进程令牌完整性级别应可正常读取");
    assert_eq!(pid, std::process::id());
    assert!(
        priv_info.integrity_rid >= SECURITY_MANDATORY_LOW_RID,
        "当前测试进程完整性级别不应低于 Low IL：{:?}",
        priv_info
    );
}

#[test]
fn viewer_runner_recovers_from_post_idr_silent_none_decoder_wedge() {
    let idr_requests = Arc::new(AtomicUsize::new(0));
    let idr_cb_count = Arc::clone(&idr_requests);
    let rebuild_calls = Arc::new(AtomicUsize::new(0));
    let rebuild_calls_cb = Arc::clone(&rebuild_calls);

    let initial = Box::new(WedgingDecoder {
        is_hw: true,
        healthy_frames_remaining: 1,
    });
    let mut runner = ViewerMediaRunner::spawn_with_rebuilder(
        initial,
        16,
        None,
        Box::new(move |_codec, prefer_hw| {
            rebuild_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(HealthyDecoder { is_hw: prefer_hw }))
        }),
    )
    .expect("应成功启动主控端解码线程");
    runner.set_on_idr_needed(Arc::new(move || {
        idr_cb_count.fetch_add(1, Ordering::SeqCst);
    }));
    let slot = runner.latest_frame_slot();

    // 1. The first frame IDR decodes normally, entering the `saw_idr_since_reset == true` state.
    assert!(runner.try_submit_encoded(make_packet(1, true)));
    let deadline = Instant::now() + Duration::from_secs(2);
    while slot.take_latest().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runner.stats().decoded_frames, 1);

    // 2. The decoder then hangs silently (returning Ok(None)): sending later packets (including
    //    IDRs) must trigger the IDR callback and a decoder rebuild, recovering frame output.
    for seq in 2..=15 {
        let is_idr = seq == 5 || seq == 10 || seq == 15;
        assert!(runner.try_submit_encoded(make_packet(seq, is_idr)));
        std::thread::sleep(Duration::from_millis(10));
    }

    let recover_deadline = Instant::now() + Duration::from_secs(2);
    let mut recovered = false;
    while Instant::now() < recover_deadline {
        if let Some(frame) = slot.take_latest()
            && frame.frame_seq >= 10
        {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        recovered,
        "post-IDR 静默 Ok(None) 卡死后应自动重建解码器并恢复出帧，stats={:?}",
        runner.stats()
    );
    assert!(
        idr_requests.load(Ordering::SeqCst) >= 1,
        "静默卡死应至少触发一次 IDR 请求回调"
    );
    assert!(
        rebuild_calls.load(Ordering::SeqCst) >= 1,
        "静默卡死应至少触发一次解码器原地重建"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("应正常关闭主控端解码线程");
}

#[test]
fn viewer_runner_falls_back_to_software_when_rebuilt_hw_decoder_still_stalls() {
    let rebuild_prefs = Arc::new(Mutex::new(Vec::<bool>::new()));
    let rebuild_prefs_cb = Arc::clone(&rebuild_prefs);

    let initial = Box::new(WedgingDecoder {
        is_hw: true,
        healthy_frames_remaining: 1,
    });
    let mut runner = ViewerMediaRunner::spawn_with_rebuilder(
        initial,
        16,
        None,
        Box::new(move |_codec, prefer_hw| {
            rebuild_prefs_cb
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(prefer_hw);
            if prefer_hw {
                // Simulates a hardware decoder that keeps hanging silently even after one in-place
                // rebuild.
                Ok(Box::new(WedgingDecoder {
                    is_hw: true,
                    healthy_frames_remaining: 0,
                }))
            } else {
                // Falling back to the software decoder recovers normal frame output immediately.
                Ok(Box::new(HealthyDecoder { is_hw: false }))
            }
        }),
    )
    .expect("应成功启动主控端解码线程");
    let slot = runner.latest_frame_slot();

    assert!(runner.try_submit_encoded(make_packet(1, true)));
    let deadline = Instant::now() + Duration::from_secs(2);
    while slot.take_latest().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runner.stats().decoded_frames, 1);

    // Delivers two consecutive rounds of IDR silent hangs: the 1st tries a hardware in-place
    // rebuild, and the 2nd must fall back automatically to the software decoder (prefer_hw=false)
    // and recover frame output.
    for seq in 2..=8 {
        assert!(runner.try_submit_encoded(make_packet(seq, true)));
        std::thread::sleep(Duration::from_millis(15));
    }

    let recover_deadline = Instant::now() + Duration::from_secs(2);
    let mut recovered = false;
    while Instant::now() < recover_deadline {
        if let Some(frame) = slot.take_latest()
            && frame.frame_seq >= 4
        {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(recovered, "连续硬件静默卡死后应自动回退软件解码并恢复出帧");
    let prefs = rebuild_prefs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert!(
        prefs.len() >= 2 && prefs[0] && !prefs[1],
        "重建偏好应先硬件重试再回退软件（[true, false, ...]），实际={prefs:?}"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("应正常关闭主控端解码线程");
}

/// Simulates a healthy hardware decoder: before an IDR arrives it returns `Ok(None)` for orphan P
/// frames, and decodes normally as soon as an IDR arrives.
struct WaitingForIdrHwDecoder {
    saw_idr: bool,
}

impl VideoDecoder for WaitingForIdrHwDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let is_idr = packet
            .header
            .frame_flags()
            .is_ok_and(FrameFlags::is_key_frame);
        if is_idr {
            self.saw_idr = true;
        }
        if !self.saw_idr {
            return Ok(None);
        }
        Ok(Some(make_decoded(packet.header.frame_seq)))
    }

    fn flush(&mut self) {
        self.saw_idr = false;
    }
}

#[test]
fn viewer_runner_does_not_rebuild_or_downgrade_hw_on_pre_idr_orphan_p_frames() {
    let rebuild_calls = Arc::new(AtomicUsize::new(0));
    let rebuild_calls_cb = Arc::clone(&rebuild_calls);
    let idr_requests = Arc::new(AtomicUsize::new(0));
    let idr_cb = Arc::clone(&idr_requests);

    let mut runner = ViewerMediaRunner::spawn_with_rebuilder(
        Box::new(WaitingForIdrHwDecoder { saw_idr: false }),
        32,
        None,
        Box::new(move |_codec, prefer_hw| {
            rebuild_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(HealthyDecoder { is_hw: prefer_hw }))
        }),
    )
    .expect("应成功启动主控端解码线程");
    runner.set_on_idr_needed(Arc::new(move || {
        idr_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let slot = runner.latest_frame_slot();

    // Simulates 20 orphan P frames arriving in a row before the first frame IDR returns on a high
    // RTT WAN: only IDR nudges may be triggered, with zero false teardown/degradation of healthy
    // hardware decode.
    for seq in 1..=20 {
        assert!(runner.try_submit_encoded(make_packet(seq, false)));
        std::thread::sleep(Duration::from_millis(5));
    }
    // Then the real IDR arrives, and the original hardware decoder decodes the picture normally
    // right away.
    assert!(runner.try_submit_encoded(make_packet(21, true)));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got_idr = false;
    while Instant::now() < deadline {
        if let Some(frame) = slot.take_latest()
            && frame.frame_seq == 21
        {
            got_idr = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(got_idr, "首帧 IDR 抵达后原健康硬解应直接出帧");
    assert_eq!(
        rebuild_calls.load(Ordering::SeqCst),
        0,
        "pre-IDR 孤立 P 帧绝不应误触发解码器重建或降级软件解码"
    );
    assert!(
        idr_requests.load(Ordering::SeqCst) >= 1,
        "孤立 P 帧仍应正常触发 IDR 请求催促"
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("应正常关闭主控端解码线程");
}
