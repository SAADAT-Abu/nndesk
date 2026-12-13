//! Wave 4 双向虚拟文件剪贴板目录树供给与 8 MiB 窗口按需流请求线缆协议回归测试。
//!
//! 覆盖要点：
//! 1. `postcard` 铁律：`WebRtcSignal` (53) 与 `DownloadRequest` (7) 既有判别子冻结不变，
//!    `ClipboardVirtualFilesOffer` (54) 与 `StreamRangeRequest` (8) 的线缆编号冻结；
//! 2. 特性位门控：`FEAT_BIDIR_VIRTUAL_FILE_TREE = 1 << 5` 并入 `KNOWN_FEATURE_BITS`，`required_feature_bit()` 精确返回该位；
//! 3. 旧版桌面端/移动端兼容降级：未声明 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 时绝不发新变体，仅筛选顶层普通文件降级为
//!    `RemoteFilesOffered`（零文件夹、零 `/` 或 `\` 路径分隔符注入）；C→H 对旧被控端直接返回 `None`；
//! 4. 编解码边界防御：空列表撤回往返一致，伪造 `..`、反斜杠、前导 `/` 或 Windows 盘符 `:` 在解码入口即刻拦截。
//!
//! @author kongweiguang

use nndesk_domain::TransferId;
use nndesk_protocol::{
    BulkFrame, ControlMessage, DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES, FEAT_BIDIR_VIRTUAL_FILE_TREE,
    FEAT_REMOTE_FILE_OFFER, FileTransferFrame, KNOWN_FEATURE_BITS, OfferedRemoteFile,
    PeerCapabilitiesExtInfo, ProtocolError, VirtualClipboardTopItem, VirtualClipboardTreeEntry,
    WebRtcSignalKind, decode_bulk_frame, decode_control_frame, encode_bulk_frame,
    encode_control_frame, negotiate_virtual_files_offer_for_peer,
    try_decode_control_frame_tolerant,
};

type SampleTree = (
    Vec<VirtualClipboardTopItem>,
    Vec<VirtualClipboardTreeEntry>,
    (Option<u32>, Option<u64>),
);

/// 构造包含顶层文件、嵌套目录、子文件与空目录的典型复制树样本。
fn sample_clipboard_tree() -> SampleTree {
    let tops = vec![
        VirtualClipboardTopItem {
            name: "project".to_owned(),
            is_dir: true,
        },
        VirtualClipboardTopItem {
            name: "readme.md".to_owned(),
            is_dir: false,
        },
    ];
    let entries = vec![
        VirtualClipboardTreeEntry {
            relative_path: "project".to_owned(),
            remote_path: "D:\\work\\project".to_owned(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: Some(1_710_000_000),
        },
        VirtualClipboardTreeEntry {
            relative_path: "project/empty_dir".to_owned(),
            remote_path: "D:\\work\\project\\empty_dir".to_owned(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: Some(1_710_000_010),
        },
        VirtualClipboardTreeEntry {
            relative_path: "project/src/main.rs".to_owned(),
            remote_path: "D:\\work\\project\\src\\main.rs".to_owned(),
            is_dir: false,
            size_bytes: 4096,
            modified_unix_secs: Some(1_710_000_020),
        },
        VirtualClipboardTreeEntry {
            relative_path: "readme.md".to_owned(),
            remote_path: "D:\\work\\readme.md".to_owned(),
            is_dir: false,
            size_bytes: 1024,
            modified_unix_secs: Some(1_710_000_030),
        },
    ];
    (tops, entries, (Some(2), Some(5120)))
}

/// 单独固定旧消息的编号，使后续扩展可以继续追加。
#[test]
fn postcard_appended_discriminants_and_feature_bits_remain_strictly_backward_compatible() {
    assert_eq!(FEAT_BIDIR_VIRTUAL_FILE_TREE, 1 << 5);
    assert_ne!(KNOWN_FEATURE_BITS & FEAT_BIDIR_VIRTUAL_FILE_TREE, 0);
    assert_eq!(DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES, 8 * 1024 * 1024);

    // 1. 既有末尾变体 WebRtcSignal 判别子冻结为 53，新追加的 ClipboardVirtualFilesOffer 为 54
    let prev_wire = encode_control_frame(&ControlMessage::WebRtcSignal {
        kind: WebRtcSignalKind::EndOfCandidates,
        payload: String::new(),
        mid: None,
        mline_index: None,
    })
    .expect("encode WebRtcSignal");
    assert_eq!(prev_wire[4], 53);

    let (top_items, entries, (total_file_count, total_bytes)) = sample_clipboard_tree();
    let offer_msg = ControlMessage::ClipboardVirtualFilesOffer {
        offer_id: 42,
        withdrawn: false,
        top_items,
        entries,
        total_file_count,
        total_bytes,
    };
    assert_eq!(
        offer_msg.required_feature_bit(),
        FEAT_BIDIR_VIRTUAL_FILE_TREE
    );

    let offer_wire = encode_control_frame(&offer_msg).expect("encode ClipboardVirtualFilesOffer");
    assert_eq!(offer_wire[4], 54);
    assert_eq!(
        decode_control_frame(&offer_wire).expect("decode offer"),
        offer_msg
    );

    // 2. 空列表撤回消息往返验证
    let withdraw_msg = ControlMessage::ClipboardVirtualFilesOffer {
        offer_id: 43,
        withdrawn: true,
        top_items: Vec::new(),
        entries: Vec::new(),
        total_file_count: None,
        total_bytes: None,
    };
    let withdraw_wire = encode_control_frame(&withdraw_msg).expect("encode withdraw");
    assert_eq!(
        decode_control_frame(&withdraw_wire).expect("decode withdraw"),
        withdraw_msg
    );

    // 3. FileTransferFrame 既有 DownloadRequest 判别子冻结为 7，新增 StreamRangeRequest 判别子为 8
    let tid = TransferId::new();
    let dl_frame = BulkFrame::FileTransfer(FileTransferFrame::DownloadRequest {
        transfer_id: tid,
        remote_path: "/tmp/a.bin".to_owned(),
        resume_offset: 0,
    });
    let dl_wire = encode_bulk_frame(&dl_frame).expect("encode DownloadRequest");
    // BulkFrame::FileTransfer 判别子为 0，紧随其后的字节即 FileTransferFrame 判别子
    assert_eq!((dl_wire[4], dl_wire[5]), (0, 7));

    let range_frame = BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
        transfer_id: tid,
        remote_path: "/tmp/big.iso".to_owned(),
        offset: 8 * 1024 * 1024,
        max_bytes: DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES,
    });
    let range_wire = encode_bulk_frame(&range_frame).expect("encode StreamRangeRequest");
    assert_eq!((range_wire[4], range_wire[5]), (0, 8));
    assert_eq!(
        decode_bulk_frame(&range_wire).expect("decode StreamRangeRequest"),
        range_frame
    );
}

#[test]
fn peer_capability_downgrade_filters_folders_and_nested_paths_for_legacy_peers() {
    let (tops, entries, stats) = sample_clipboard_tree();

    // 1. 新版双端（支持 FEAT_BIDIR_VIRTUAL_FILE_TREE）：C→H 与 H→C 均产出完整目录树供给
    let modern_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_REMOTE_FILE_OFFER | FEAT_BIDIR_VIRTUAL_FILE_TREE,
        hw_encode: true,
        capture_backend: "DXGI".to_owned(),
    };
    let c2h = negotiate_virtual_files_offer_for_peer(
        &modern_caps,
        false,
        101,
        false,
        tops.clone(),
        entries.clone(),
        stats,
    )
    .expect("modern C->H offer");
    assert!(matches!(
        c2h,
        ControlMessage::ClipboardVirtualFilesOffer {
            offer_id: 101,
            withdrawn: false,
            ..
        }
    ));

    // 2. 旧版桌面端/移动端（仅声明 FEAT_REMOTE_FILE_OFFER）：
    //    - H→C 自动降级为 RemoteFilesOffered，仅保留顶层普通文件 readme.md，绝不含目录或带 `/` 的子文件！
    //    - C→H 旧版被控端不识别文件供给，返回 None。
    let legacy_viewer_caps = PeerCapabilitiesExtInfo {
        feature_bits: FEAT_REMOTE_FILE_OFFER,
        hw_encode: true,
        capture_backend: "DXGI".to_owned(),
    };
    assert_eq!(
        negotiate_virtual_files_offer_for_peer(
            &legacy_viewer_caps,
            false,
            102,
            false,
            tops.clone(),
            entries.clone(),
            stats,
        ),
        None
    );

    let downgraded = negotiate_virtual_files_offer_for_peer(
        &legacy_viewer_caps,
        true,
        102,
        false,
        tops.clone(),
        entries.clone(),
        stats,
    )
    .expect("legacy H->C downgrade");
    assert_eq!(
        downgraded,
        ControlMessage::RemoteFilesOffered {
            offer_id: 102,
            files: vec![OfferedRemoteFile {
                file_name: "readme.md".to_owned(),
                remote_path: "D:\\work\\readme.md".to_owned(),
                size_bytes: 1024,
            }],
        }
    );

    // 若仅复制了文件夹（无顶层普通文件），向旧端降级返回 None，绝不发送空或非法路径
    let folders_only: Vec<VirtualClipboardTreeEntry> = entries
        .into_iter()
        .filter(|e| e.relative_path != "readme.md")
        .collect();
    assert_eq!(
        negotiate_virtual_files_offer_for_peer(
            &legacy_viewer_caps,
            true,
            103,
            false,
            vec![tops[0].clone()],
            folders_only,
            (Some(1), Some(4096)),
        ),
        None
    );

    // 3. 零扩展能力的极旧端：恒返回 None
    let v2_caps = PeerCapabilitiesExtInfo::default();
    assert_eq!(
        negotiate_virtual_files_offer_for_peer(
            &v2_caps,
            true,
            104,
            false,
            tops,
            Vec::new(),
            (None, None)
        ),
        None
    );
}

/// 已知变体的非法载荷必须报错；按当前上限编码未知编号，避免协议扩展后误测合法消息。
#[test]
fn wire_validation_rejects_traversal_backslashes_drive_letters_and_corrupted_known_tag() {
    for bad_rel in [
        "",
        "/etc/passwd",
        "dir/",
        "dir\\file.txt",
        "../secret.txt",
        "dir/../escape.bin",
        "dir/./a.txt",
        "C:/Windows/System32/cmd.exe",
        "file.txt:zone.identifier",
        "bad\0name.txt",
    ] {
        let bad_msg = ControlMessage::ClipboardVirtualFilesOffer {
            offer_id: 9,
            withdrawn: false,
            top_items: vec![VirtualClipboardTopItem {
                name: "ok".to_owned(),
                is_dir: true,
            }],
            entries: vec![VirtualClipboardTreeEntry {
                relative_path: bad_rel.to_owned(),
                remote_path: "/tmp/x".to_owned(),
                is_dir: false,
                size_bytes: 1,
                modified_unix_secs: None,
            }],
            total_file_count: Some(1),
            total_bytes: Some(1),
        };
        assert!(
            matches!(
                encode_control_frame(&bad_msg),
                Err(ProtocolError::InvalidPayload { .. })
            ),
            "必须拦截非法相对路径: {bad_rel:?}"
        );

        // 即使攻击者绕过发送端直接手搓 postcard 帧字节，解码端同样必须在入口拦截！
        let raw_payload = postcard::to_allocvec(&bad_msg).expect("raw postcard");
        let mut forged_frame = Vec::with_capacity(4 + raw_payload.len());
        forged_frame.extend_from_slice(&(raw_payload.len() as u32).to_be_bytes());
        forged_frame.extend_from_slice(&raw_payload);
        assert!(
            matches!(
                decode_control_frame(&forged_frame),
                Err(ProtocolError::InvalidPayload { .. })
            ),
            "解码端必须拦截伪造穿越路径: {bad_rel:?}"
        );
        assert!(
            matches!(
                try_decode_control_frame_tolerant(&forged_frame),
                Err(ProtocolError::InvalidPayload { .. })
            ),
            "容错解码器不得将已知变体(54)的非法载荷吞掉: {bad_rel:?}"
        );
    }

    let truncated_54 = [0_u8, 0, 0, 1, 54];
    assert!(matches!(
        try_decode_control_frame_tolerant(&truncated_54),
        Err(ProtocolError::Codec(_))
    ));
    let unknown = nndesk_protocol::MAX_CONTROL_MESSAGE_DISCRIMINANT + 1;
    let payload = postcard::to_allocvec(&(unknown, 0_u8)).expect("future payload");
    let mut future = (payload.len() as u32).to_be_bytes().to_vec();
    future.extend_from_slice(&payload);
    assert_eq!(
        try_decode_control_frame_tolerant(&future).expect("future skipped"),
        Some((None, future.len()))
    );
}
