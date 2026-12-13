//! 冻结带外升级控制帧的标签、协商能力位与双向字节数约束。
//!
//! @author kongweiguang

use nndesk_protocol::{
    ControlMessage, FEAT_OOB_P2P_UPGRADE, KNOWN_FEATURE_BITS, MAX_CONTROL_MESSAGE_DISCRIMINANT,
    MAX_P2P_UPGRADE_CANDIDATES, MAX_P2P_UPGRADE_REASON_BYTES, NatTopologyKind, P2pUpgradeMessage,
    PunchMode, decode_control_frame, encode_control_frame, try_decode_control_frame_tolerant,
};

/// 用同一组候选覆盖请求和应答，防止任一方向遗漏长度校验。
fn proposals(candidates: Vec<String>) -> [P2pUpgradeMessage; 2] {
    [
        P2pUpgradeMessage::Offer {
            session_nonce: 43,
            nat_kind: NatTopologyKind::Symmetric,
            port_stride: Some(-2),
            cert_sha256: [0x42; 32],
            direct_candidates: candidates.clone(),
            punch_mode: PunchMode::LinearStride,
        },
        P2pUpgradeMessage::Answer {
            session_nonce: 43,
            nat_kind: NatTopologyKind::Symmetric,
            port_stride: None,
            cert_sha256: [0x12; 32],
            direct_candidates: candidates,
            punch_mode: PunchMode::BirthdaySpray,
        },
    ]
}

/// 验证外层与内层的实际线缆字节，并确认恰好达到限制的帧仍能双向传递。
#[test]
fn round_trips_with_frozen_tags_and_feature_bit() {
    assert_eq!(MAX_CONTROL_MESSAGE_DISCRIMINANT, 69);
    assert_eq!(FEAT_OOB_P2P_UPGRADE, 1 << 6);
    assert_ne!(KNOWN_FEATURE_BITS & FEAT_OOB_P2P_UPGRADE, 0);
    let messages = proposals(vec!["a".repeat(96); MAX_P2P_UPGRADE_CANDIDATES])
        .into_iter()
        .chain([
            P2pUpgradeMessage::Ready { session_nonce: 43 },
            P2pUpgradeMessage::DirectSwitchReady {
                session_nonce: 43,
                switch_epoch: 2,
            },
            P2pUpgradeMessage::Abort {
                session_nonce: 43,
                reason: "a".repeat(MAX_P2P_UPGRADE_REASON_BYTES),
            },
        ]);
    for (tag, signal) in messages.enumerate() {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let wire = encode_control_frame(&message).unwrap();
        assert_eq!(&wire[4..6], &[55, tag as u8]);
        assert_eq!(message.required_feature_bit(), FEAT_OOB_P2P_UPGRADE);
        assert_eq!(decode_control_frame(&wire).unwrap(), message);
    }
}

/// 绕过发送端校验构造线缆帧，确认严格与容错接收端都会拒绝超限的已知消息。
#[test]
fn rejects_invalid_candidates_and_reasons_on_both_sides() {
    let invalid = [
        vec!["a".to_owned(); MAX_P2P_UPGRADE_CANDIDATES + 1],
        vec![String::new()],
        vec!["界".repeat(33)],
    ];
    for signal in invalid
        .into_iter()
        .flat_map(proposals)
        .chain([P2pUpgradeMessage::Abort {
            session_nonce: 43,
            reason: "é".repeat(MAX_P2P_UPGRADE_REASON_BYTES / 2 + 1),
        }])
    {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        assert!(encode_control_frame(&message).is_err());
        let payload = postcard::to_allocvec(&message).unwrap();
        let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
        frame.extend(payload);
        assert!(decode_control_frame(&frame).is_err());
        assert!(try_decode_control_frame_tolerant(&frame).is_err());
    }
}

/// 将未来的未知帧紧贴已知帧，确保跳过的长度不会吞掉下一帧。
#[test]
fn unknown_tag_preserves_next_frame() {
    let next = ControlMessage::P2pUpgradeSignal(P2pUpgradeMessage::Ready { session_nonce: 1 });
    let mut stream = vec![0, 0, 0, 2, 70, 0xff];
    stream.extend(encode_control_frame(&next).unwrap());
    let (unknown, consumed) = try_decode_control_frame_tolerant(&stream).unwrap().unwrap();
    assert_eq!((unknown, consumed), (None, 6));
    assert_eq!(decode_control_frame(&stream[consumed..]).unwrap(), next);
}

/// 只提供数量与无效元素，区分数量即时拒绝与尝试解码元素后的错误。
#[test]
fn rejects_declared_candidate_count_before_reading_first_string() {
    for signal in proposals(Vec::new()) {
        let message = ControlMessage::P2pUpgradeSignal(signal);
        let mut payload = postcard::to_allocvec(&message).unwrap();
        payload.truncate(payload.len() - 2);
        payload.push(33);
        payload.extend([0xff; 33]);
        assert_eq!(
            postcard::from_bytes::<ControlMessage>(&payload),
            Err(postcard::Error::SerdeDeCustom)
        );
    }
}
