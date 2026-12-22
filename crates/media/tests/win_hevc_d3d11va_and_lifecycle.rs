//! Entry for the full set of external unit tests for Wave 2 Windows media pipeline hardening and
//! GPU real device end-to-end regression tests:
//! covers pure std HEVC syntax/RExt/DPB stand-in frames, the static layout and 128B padding of DXVA
//! structs,
//! `ViewerMediaRunner` heterogeneous packet blocking recovery on failed cross-codec switches, the
//! encode backpressure suppression hook, and Windows GPU integration tests.
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

#[cfg(windows)]
mod win_hevc_gpu_support;

use std::{
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
    ports::transport::VideoSendBackpressureToken,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    HostMediaConfig, ViewerMediaRunner,
    codec::{
        win_hevc_dpb::{HevcDpb, HevcRefSlot, HevcShortTermRps, HevcSliceHeader},
        win_hevc_dxva::{
            DxvaPicParamsHevc, DxvaPicParamsHevcRext, DxvaQmatrixHevc, DxvaSliceHevcShort,
            build_dxva_pic_params_main, build_dxva_pic_params_rext,
            pack_dxva_hevc_bitstream_and_slices,
        },
        win_hevc_syntax::{
            BitReader, HevcPps, HevcPpsRangeExt, HevcSps, HevcSpsRangeExt, NAL_IDR_W_RADL,
            unescape_rbsp,
        },
    },
};
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

/// Verifies HEVC RBSP unwrapping, DXVA struct byte sizes, the RExt bit6/bit7 swap and Bitstream
/// 128B zero padding.
#[test]
fn hevc_rbsp_dxva_sizes_rext_bit67_swap_and_128b_padding_are_exact() {
    assert_eq!(size_of::<DxvaPicParamsHevc>(), 232);
    assert_eq!(size_of::<DxvaPicParamsHevcRext>(), 253);
    assert_eq!(size_of::<DxvaQmatrixHevc>(), 1000);
    assert_eq!(size_of::<DxvaSliceHevcShort>(), 10);

    let raw = [0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x00, 0xAA];
    assert_eq!(
        unescape_rbsp(&raw, 64),
        vec![0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xAA]
    );

    let mut r = BitReader::new(&[0b1010_0110, 0b0100_0000]);
    assert_eq!(r.ue_max(10).unwrap(), 0);
    assert_eq!(r.ue_max(10).unwrap(), 1);
    assert_eq!(r.se_range(-5, 5).unwrap(), -1);

    let sps = HevcSps {
        coded_width: 64,
        coded_height: 64,
        display_width: 64,
        display_height: 64,
        chroma_format_idc: 3,
        bit_depth_luma: 8,
        bit_depth_chroma: 8,
        log2_max_poc_lsb: 8,
        max_dec_pic_buffering: 4,
        cb_tb_hierarchy: [3, 3, 2, 3, 2, 2],
        range_ext: Some(HevcSpsRangeExt {
            sps_flags: (1 << 6) | (1 << 0),
        }),
        ..Default::default()
    };
    let pps = HevcPps {
        range_ext: Some(HevcPpsRangeExt {
            cross_component_prediction_enabled: true,
            chroma_qp_offset_list_enabled: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let sh = HevcSliceHeader {
        nal_type: NAL_IDR_W_RADL,
        ..Default::default()
    };
    let base = build_dxva_pic_params_main(&sps, &pps, &sh, &[], &Default::default(), 2, 7);
    let rext = build_dxva_pic_params_rext(base, &sps, &pps);
    let flags = rext.dw_range_extension_flags;
    assert_eq!(flags & 1, 1);
    assert_eq!(
        (flags >> 6) & 1,
        0,
        "persistent_rice_adaptation 应位于 dxva bit 6"
    );
    assert_eq!(
        (flags >> 7) & 1,
        1,
        "high_precision_offsets 应交换至 dxva bit 7"
    );
    assert_eq!(
        (flags >> 9) & 1,
        1,
        "cross_component_prediction 应位于 dxva bit 9"
    );

    let s1 = [0x26u8, 0x01, 0xAF, 0x11, 0x22];
    let s2 = [0x26u8, 0x01, 0x20, 0x33];
    let mut dst = vec![0xEEu8; 256];
    let (aligned_len, ctls) = pack_dxva_hevc_bitstream_and_slices(&[&s1, &s2], &mut dst).unwrap();
    assert_eq!(aligned_len, 128);
    assert_eq!(ctls.len(), 2);
    let (loc0, len0) = (
        ctls[0].bs_nal_unit_data_location,
        ctls[0].slice_bytes_in_buffer,
    );
    let (loc1, len1) = (
        ctls[1].bs_nal_unit_data_location,
        ctls[1].slice_bytes_in_buffer,
    );
    assert_eq!((loc0, len0), (0, 8));
    assert_eq!((loc1, len0 + len1), (8, 128));
    assert_eq!(&dst[0..3], &[0, 0, 1]);
    assert_eq!(&dst[8..11], &[0, 0, 1]);
    assert!(
        dst[15..128].iter().all(|&b| b == 0),
        "尾部 128B 对齐区必须全零填充"
    );
}

/// Verifies HEVC DPB POC wraparound, Apple VideoToolbox stand-in reference slot borrowing and
/// rejecting real frame loss errors.
#[test]
fn hevc_dpb_handles_poc_wraparound_apple_vt_stand_in_and_rejects_true_loss() {
    let sps = HevcSps {
        coded_width: 64,
        coded_height: 64,
        display_width: 64,
        display_height: 64,
        chroma_format_idc: 1,
        bit_depth_luma: 8,
        bit_depth_chroma: 8,
        log2_max_poc_lsb: 4,
        max_dec_pic_buffering: 4,
        cb_tb_hierarchy: [3, 3, 2, 3, 0, 0],
        ..Default::default()
    };
    let mut dpb = HevcDpb::new();
    let mut alloc =
        |refs: &[HevcRefSlot]| (0..8).find(|&i| !refs.iter().any(|r| r.surface_idx == i));

    let make_slice = |nal_type, poc_lsb, neg: &[(i32, bool)]| HevcSliceHeader {
        nal_type,
        first_slice_in_pic: true,
        pic_output: true,
        poc_lsb,
        st_rps: HevcShortTermRps {
            neg: neg.to_vec(),
            pos: vec![],
        },
        ..Default::default()
    };

    let r0 = dpb
        .begin_picture(&make_slice(NAL_IDR_W_RADL, 0, &[]), &sps, &mut alloc)
        .unwrap()
        .unwrap();
    assert_eq!(r0.poc, 0);
    dpb.commit_decoded_picture(0, 0).unwrap();

    for (slot, lsb, expected_poc, neg) in [
        (1, 6, 6, &[(-6, true)][..]),
        (2, 12, 12, &[(-6, true), (-12, true)][..]),
        (3, 2, 18, &[(-6, true)][..]),
    ] {
        let r = dpb
            .begin_picture(&make_slice(1, lsb, neg), &sps, &mut alloc)
            .unwrap()
            .unwrap();
        assert_eq!(r.poc, expected_poc);
        if expected_poc == 18 {
            assert_eq!(dpb.refs().len(), 1);
        }
        dpb.commit_decoded_picture(slot, expected_poc).unwrap();
    }

    let r19 = dpb
        .begin_picture(
            &make_slice(1, 3, &[(-1, true), (-19, true)]),
            &sps,
            &mut alloc,
        )
        .unwrap()
        .unwrap();
    assert_eq!(r19.poc, 19);
    assert_eq!(
        r19.stand_in_indices.len(),
        1,
        "已解码过的淘汰帧必须借用 Stand-in 替身槽位"
    );
    dpb.commit_decoded_picture(4, 19).unwrap();

    assert!(
        dpb.begin_picture(&make_slice(1, 4, &[(-5, true)]), &sps, &mut alloc)
            .is_err()
    );
}

struct CountingH264Decoder {
    calls: Arc<AtomicUsize>,
}

impl VideoDecoder for CountingH264Decoder {
    /// Returns the H.264 codec protocol type the test stub declares.
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    /// Marks the test stub as a pure in-memory software decode stub implementation.
    fn is_hardware(&self) -> bool {
        false
    }

    /// Asserts every arriving packet is H.264, increments the call count and returns a blank
    /// `BGRA8` frame.
    fn decode(&mut self, pkt: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        assert_eq!(
            pkt.header.codec_kind().unwrap(),
            VideoCodecKind::H264,
            "严禁异构包进入 H264 解码器"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(DecodedFrame {
            frame_seq: pkt.header.frame_seq,
            capture_timestamp_us: pkt.header.capture_timestamp_us,
            decode_time_us: 10,
            width: 16,
            height: 16,
            stride: 64,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0u8; 16 * 16 * 4],
        }))
    }
    /// Flushes the test stub state (no internal reference frames to clean up).
    fn flush(&mut self) {}
}

/// Builds a test `EncodedFrame` with the given sequence, codec protocol and keyframe flag.
fn make_test_packet(
    seq: u64,
    codec: WireVideoCodec,
    is_key: bool,
    payload: Vec<u8>,
) -> EncodedFrame {
    let flags = FrameFlags::from_bits(if is_key { FrameFlags::KEY_FRAME } else { 0 }).unwrap();
    EncodedFrame {
        header: VideoFrameHeader::new(seq, seq * 16_666, 0, codec, flags, payload.len() as u32)
            .with_encode_time_us(50),
        payload,
    }
}

/// Verifies that on a failed cross-codec switch heterogeneous packets never reach the old decoder,
/// the explicit recovery state is entered, and switching back to a compatible codec self-heals
/// automatically.
#[test]
fn viewer_runner_blocks_foreign_packets_on_failed_codec_switch_and_recovers() {
    let h264_calls = Arc::new(AtomicUsize::new(0));
    let idr_callbacks = Arc::new(AtomicUsize::new(0));
    let dec = Box::new(CountingH264Decoder {
        calls: Arc::clone(&h264_calls),
    });
    let mut runner = ViewerMediaRunner::spawn_with_rebuilder(
        dec,
        16,
        None,
        Box::new(|target, _hw| Err(AppError::Media(format!("模拟 {target:?} 解码器不可用")))),
    )
    .unwrap();
    let cb_cnt = Arc::clone(&idr_callbacks);
    runner.set_on_idr_needed(Arc::new(move || {
        cb_cnt.fetch_add(1, Ordering::SeqCst);
    }));

    assert!(runner.try_submit_encoded(make_test_packet(
        1,
        WireVideoCodec::H264,
        true,
        vec![0, 0, 0, 1, 0x65, 1]
    )));
    let deadline = Instant::now() + Duration::from_secs(2);
    while runner.stats().decoded_frames < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(h264_calls.load(Ordering::SeqCst), 1);

    for seq in 2..=5 {
        assert!(runner.try_submit_encoded(make_test_packet(
            seq,
            WireVideoCodec::Hevc,
            seq == 2,
            vec![0, 0, 0, 1, 0x26, 1, 0xAF]
        )));
    }
    while runner.stats().decode_errors < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        h264_calls.load(Ordering::SeqCst),
        1,
        "异构 HEVC 包绝不能喂给旧 H264 解码器"
    );
    assert_eq!(runner.failed_codec_switch(), Some(VideoCodecKind::Hevc));
    assert!(runner.codec_switch_failures() >= 1);
    assert!(idr_callbacks.load(Ordering::SeqCst) >= 1);

    assert!(runner.try_submit_encoded(make_test_packet(
        6,
        WireVideoCodec::H264,
        true,
        vec![0, 0, 0, 1, 0x65, 2]
    )));
    while runner.stats().decoded_frames < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runner.failed_codec_switch(), None);
    assert_eq!(h264_calls.load(Ordering::SeqCst), 2);
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .unwrap();
}

/// Verifies the `HostMediaConfig` backpressure flag stays in live sync with the cross-layer
/// `VideoSendBackpressureToken`.
#[test]
fn host_media_config_backpressure_hook_tracks_dynamic_congestion_flag() {
    let congested = Arc::new(AtomicBool::new(false));
    let cfg = HostMediaConfig::default().with_backpressure_flag(Arc::clone(&congested));
    assert!(!cfg.is_backpressured());
    congested.store(true, Ordering::Release);
    assert!(cfg.is_backpressured());
    congested.store(false, Ordering::Release);
    assert!(!cfg.is_backpressured());

    let token = VideoSendBackpressureToken::new();
    let cfg_token = HostMediaConfig::default().with_backpressure_token(token.clone());
    assert!(!cfg_token.is_backpressured());
    token.set_backpressured(true);
    assert!(cfg_token.is_backpressured());
    token.set_backpressured(false);
    assert!(!cfg_token.is_backpressured());
}

/// Test MSB-first bitstream encoder (for precisely synthesizing standard HEVC SPS with VUI/HRD and
/// RExt).
#[derive(Default)]
struct TestBitWriter {
    bytes: Vec<u8>,
    bit_pos: usize,
}

impl TestBitWriter {
    /// Writes a fixed-length unsigned integer of the low `n` bits.
    fn write_bits(&mut self, val: u32, n: usize) {
        for shift in (0..n).rev() {
            if self.bit_pos.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if ((val >> shift) & 1) != 0 {
                let last = self.bytes.last_mut().expect("byte allocated");
                *last |= 1 << (7 - (self.bit_pos % 8));
            }
            self.bit_pos += 1;
        }
    }

    /// Writes an unsigned Exp-Golomb code `ue(v)` per ITU-T H.265 9.2.
    fn write_ue(&mut self, v: u32) {
        let code = v + 1;
        let bits = (u32::BITS - code.leading_zeros()) as usize;
        self.write_bits(0, bits - 1);
        self.write_bits(code, bits);
    }

    /// Wraps it into a complete byte stream with a 2-byte SPS NAL header and RBSP trailing bits
    /// (with emulation prevention `0x03` inserted).
    fn into_sps_nal(mut self) -> Vec<u8> {
        self.write_bits(1, 1);
        let mut nal = vec![0x42, 0x01];
        let mut zeros = 0u8;
        for b in self.bytes {
            if zeros >= 2 && b <= 3 {
                nal.push(0x03);
                zeros = 0;
            }
            nal.push(b);
            zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
        }
        nal
    }
}

/// Verifies a 4:4:4 SPS with `vui_parameters` + `hrd_parameters` (non-zero bitrate/CPB and
/// `cbr_flag=1`) skips VUI/HRD exactly and parses `range_ext`.
#[test]
fn hevc_sps_with_vui_hrd_parses_444_range_extension_precisely() {
    let mut w = TestBitWriter::default();
    // VPS/sub_layers/PTL (profile_idc = 4 RExt)
    for (v, n) in [(0, 4), (0, 3), (1, 1), (0, 3), (4, 5)] {
        w.write_bits(v, n);
    }
    for _ in 0..11 {
        w.write_bits(0, 8);
    }
    for v in [0, 3] {
        w.write_ue(v); // sps_id=0, chroma_format_idc=3 (4:4:4)
    }
    w.write_bits(0, 1); // separate_colour_plane_flag
    for v in [1920, 1088] {
        w.write_ue(v);
    }
    w.write_bits(1, 1); // conformance_window_flag -> bottom crop 8 => 1920x1080
    for v in [0, 0, 0, 8, 0, 0, 4] {
        w.write_ue(v);
    }
    w.write_bits(1, 1); // sub_layer_ordering_info_present_flag
    for v in [3, 0, 0, 0, 3, 0, 3, 0, 0] {
        w.write_ue(v);
    }
    w.write_bits(0b0110, 4); // scaling_list=0, amp=1, sao=1, pcm=0
    w.write_ue(0); // num_short_term_ref_pic_sets
    // lt_ref=0, tmvp=1, strong_intra=1; vui=1, aspect/overscan=0, sig=1(fmt=5,full=0,col=1,BT.709),
    // chroma_loc/3flags/disp_win=0, timing=1(1/60), poc_prop=0, hrd=1(nal=1,vcl=0,sub_pic=0,23b=0,fixed=1)
    for (v, n) in [
        (0b011, 3),
        (1, 1),
        (0, 2),
        (1, 1),
        (0b1010, 4),
        (1, 1),
        (0x01_01_01, 24),
        (0, 5),
        (1, 1),
        (1, 32),
        (60, 32),
        (0, 1),
        (1, 1),
        (0b100, 3),
        (0, 23),
        (1, 1),
    ] {
        w.write_bits(v, n);
    }
    // elemental_duration=0, cpb_cnt=0, bit_rate=1000 (first bit is 0, regressing E.2.3 without the
    // switch bit), cpb_size=2000
    for v in [0, 0, 1000, 2000] {
        w.write_ue(v);
    }
    // cbr_flag=1, bitstream_restriction=0, sps_extension=1, sps_range_ext=1 + 7 reserved=0
    // sps_range_extension 9b: bit0=1, bit2=1, bit6=1 (high_precision_offsets), bit7=0, bit8=1
    for (v, n) in [(1, 1), (0, 1), (1, 1), (0b1000_0000, 8), (0b1_0100_0101, 9)] {
        w.write_bits(v, n);
    }

    let sps = HevcSps::parse(&w.into_sps_nal()).expect("带 VUI/HRD 的 4:4:4 SPS 必须精准解析");
    assert_eq!(sps.chroma_format_idc, 3);
    assert_eq!((sps.display_width, sps.display_height), (1920, 1080));
    let rext = sps
        .range_ext
        .expect("越过 VUI/HRD 后必须完整解出 HevcSpsRangeExt");
    assert_eq!(rext.sps_flags, (1 << 0) | (1 << 2) | (1 << 6) | (1 << 8));
    assert!(rext.bit(6) && !rext.bit(7));
    assert_eq!(
        rext.to_dxva_low9_flags(),
        (1 << 0) | (1 << 2) | (1 << 7) | (1 << 8)
    );
}
