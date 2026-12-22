//! Regression tests for controller decoder lazy startup, cross-codec switching and real decode
//! state telemetry.
#![cfg(feature = "desktop")]
//!
//! @author kongweiguang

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
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{ViewerMediaRunner, ViewerMediaStats};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

/// Controllable decoder: records the actual codec standard and hardware/software attribute, and can
/// be configured to keep failing decodes to trigger an internal rebuild.
struct FakeDecoder {
    codec: VideoCodecKind,
    hardware: bool,
    fail_decode: bool,
    flushes: Arc<AtomicUsize>,
}

impl FakeDecoder {
    fn boxed(
        codec: VideoCodecKind,
        hardware: bool,
        fail_decode: bool,
        flushes: Arc<AtomicUsize>,
    ) -> Box<dyn VideoDecoder> {
        Box::new(Self {
            codec,
            hardware,
            fail_decode,
            flushes,
        })
    }
}

impl VideoDecoder for FakeDecoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        if self.fail_decode {
            return Err(AppError::Media("simulated decoder failure".to_owned()));
        }
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: 90,
            width: 64,
            height: 64,
            stride: 256,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 64 * 64 * 4],
        }))
    }

    fn flush(&mut self) {
        self.flushes.fetch_add(1, Ordering::SeqCst);
    }
}

fn packet(seq: u64, codec: VideoCodecKind, key: bool) -> EncodedFrame {
    let wire_codec = match codec {
        VideoCodecKind::H264 => WireVideoCodec::H264,
        VideoCodecKind::Hevc => WireVideoCodec::Hevc,
        VideoCodecKind::Av1 => WireVideoCodec::Av1,
    };
    let flags =
        FrameFlags::from_bits(if key { FrameFlags::KEY_FRAME } else { 0 }).expect("valid flags");
    let payload = if key {
        vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]
    } else {
        vec![0, 0, 0, 1, 0x41, 0x9a, 0x22]
    };
    EncodedFrame {
        header: VideoFrameHeader::new(
            seq,
            seq * 16_666,
            0,
            wire_codec,
            flags,
            payload.len() as u32,
        ),
        payload,
    }
}

fn wait_until(
    timeout: Duration,
    mut condition: impl FnMut(&ViewerMediaStats) -> bool,
    runner: &ViewerMediaRunner,
) -> ViewerMediaStats {
    let deadline = Instant::now() + timeout;
    loop {
        let stats = runner.stats();
        if condition(&stats) {
            return stats;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for viewer state, last stats: {stats:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// When the initial HEVC decoder cannot start, the lazily started runner waits for the first H.264
/// packet and creates the decoder by the actual codec.
#[test]
fn viewer_accepts_h264_when_initial_hevc_decoder_cannot_start() {
    let created = Arc::new(Mutex::new(Vec::<VideoCodecKind>::new()));
    let created_ctor = Arc::clone(&created);
    let flushes = Arc::new(AtomicUsize::new(0));
    let flushes_ctor = Arc::clone(&flushes);
    let mut runner = ViewerMediaRunner::spawn_lazy_with_rebuilder(
        false,
        4,
        None,
        Box::new(move |codec, _prefer_hw| {
            assert_eq!(codec, VideoCodecKind::H264);
            created_ctor.lock().unwrap().push(codec);
            Ok(FakeDecoder::boxed(
                codec,
                false,
                false,
                Arc::clone(&flushes_ctor),
            ))
        }),
    )
    .expect("lazy runner");
    // No decoder is created before the first packet arrives, and the session is not aborted because
    // the initial HEVC failed.
    assert!(created.lock().unwrap().is_empty());
    assert!(runner.try_submit_encoded(packet(1, VideoCodecKind::H264, true)));
    let stats = wait_until(
        Duration::from_secs(2),
        |stats| stats.decoded_frames >= 1,
        &runner,
    );
    assert_eq!(stats.active_codec, Some(VideoCodecKind::H264));
    assert!(!stats.decoder_hardware);
    assert_eq!(stats.active_chroma, Some(ChromaSubsampling::Yuv420));
    assert_eq!(stats.active_color_depth, Some(ColorDepth::Bit8));
    assert_eq!(created.lock().unwrap().as_slice(), [VideoCodecKind::H264]);
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(1)))
        .expect("shutdown");
}

/// When the control plane correction has not arrived yet, an H.264 keyframe must drive the decoder
/// switch first and produce real telemetry immediately.
#[test]
fn viewer_switches_on_h264_idr_before_control_correction() {
    let created = Arc::new(Mutex::new(Vec::<(VideoCodecKind, bool)>::new()));
    let created_ctor = Arc::clone(&created);
    let flushes = Arc::new(AtomicUsize::new(0));
    let flushes_ctor = Arc::clone(&flushes);
    let mut runner = ViewerMediaRunner::spawn_with_rebuilder(
        FakeDecoder::boxed(VideoCodecKind::Hevc, true, false, Arc::clone(&flushes)),
        4,
        None,
        Box::new(move |codec, prefer_hw| {
            created_ctor.lock().unwrap().push((codec, prefer_hw));
            Ok(FakeDecoder::boxed(
                codec,
                prefer_hw,
                false,
                Arc::clone(&flushes_ctor),
            ))
        }),
    )
    .expect("runner");
    assert!(runner.try_submit_encoded(packet(1, VideoCodecKind::H264, true)));
    let stats = wait_until(
        Duration::from_secs(2),
        |stats| stats.decoded_frames >= 1,
        &runner,
    );
    assert_eq!(stats.active_codec, Some(VideoCodecKind::H264));
    assert_eq!(
        created.lock().unwrap().last(),
        Some(&(VideoCodecKind::H264, true))
    );
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(1)))
        .expect("shutdown");
}

/// After a hardware decoder keeps failing and triggers an internal same-codec rebuild, telemetry
/// must update to the software decoder and the real format.
#[test]
fn viewer_reports_software_decoder_after_internal_rebuild() {
    let created = Arc::new(Mutex::new(Vec::<bool>::new()));
    let created_ctor = Arc::clone(&created);
    let flushes = Arc::new(AtomicUsize::new(0));
    let flushes_ctor = Arc::clone(&flushes);
    let mut runner = ViewerMediaRunner::spawn_with_rebuilder(
        FakeDecoder::boxed(VideoCodecKind::H264, true, true, Arc::clone(&flushes)),
        8,
        None,
        Box::new(move |codec, prefer_hw| {
            assert_eq!(codec, VideoCodecKind::H264);
            created_ctor.lock().unwrap().push(prefer_hw);
            Ok(FakeDecoder::boxed(
                codec,
                prefer_hw,
                prefer_hw,
                Arc::clone(&flushes_ctor),
            ))
        }),
    )
    .expect("runner");
    for seq in 1..=12 {
        let _ = runner.try_submit_encoded(packet(seq, VideoCodecKind::H264, true));
        let stats = runner.stats();
        if stats.decoded_frames > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stats = wait_until(
        Duration::from_secs(2),
        |stats| stats.decoded_frames >= 1,
        &runner,
    );
    assert_eq!(stats.active_codec, Some(VideoCodecKind::H264));
    assert!(
        !stats.decoder_hardware,
        "内部重建切到 OpenH264 后不得继续上报硬解"
    );
    assert!(created.lock().unwrap().iter().any(|prefer| !*prefer));
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(1)))
        .expect("shutdown");
}
