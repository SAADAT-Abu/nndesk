//! Frame and signalling fixtures shared by WebRTC loopback negotiation.
//!
//! @author kongweiguang

use nndesk_protocol::{
    ControlMessage, FrameFlags, VideoFrameHeader, WebRtcSignalKind, WireVideoCodec,
};
use std::time::Duration;
use tokio::sync::mpsc;

/// Uses fixed timestamps and display numbers to tell each display's keyframe reference chain apart.
pub(super) fn make_video_header(
    display_id: u16,
    seq: u64,
    key: bool,
    len: usize,
) -> VideoFrameHeader {
    let flags = if key {
        FrameFlags::empty().with(FrameFlags::KEY_FRAME)
    } else {
        FrameFlags::empty()
    };
    VideoFrameHeader::new(
        seq,
        seq * 16_666,
        display_id,
        WireVideoCodec::H264,
        flags,
        u32::try_from(len).expect("u32"),
    )
}

/// Synchronizes test timing by exact signalling rather than sleeping, distinguishing a relay resume
/// from a terminated negotiation.
pub(super) async fn expect_fallback(signals: &mut mpsc::Receiver<ControlMessage>, expected: &str) {
    let signal = tokio::time::timeout(Duration::from_secs(4), signals.recv())
        .await
        .expect("fallback deadline");
    assert!(
        matches!(signal, Some(ControlMessage::WebRtcSignal {kind: WebRtcSignalKind::FallbackRelay, payload, ..}) if payload == expected)
    );
}
