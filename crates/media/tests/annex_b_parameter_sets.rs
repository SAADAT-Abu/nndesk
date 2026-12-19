//! Mobile #3 Annex-B IDR 参数集规范顺序回归：H.264 `[SPS, PPS, ...]`、HEVC `[VPS, SPS, PPS, ...]`。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_domain::VideoCodecKind;
use nndesk_media::codec::annex_b::{ANNEX_B_START_CODE, ParameterSetCache, iter_annex_b_nals};

/// IDR 已内联部分参数集时必须补齐并重排为严格规范顺序，绝不能把缓存参数集插到已有参数集之前。
#[test]
fn annex_b_idr_parameter_set_prepend_preserves_canonical_order() {
    let sps = [0x67u8, 0x42, 0xE0, 0x1F];
    let pps = [0x68u8, 0xCE, 0x3C, 0x80];
    let idr = [0x65u8, 0x88, 0x80, 0x01];

    let mut frame = Vec::new();
    for nal in [&sps[..], &pps[..], &idr[..]] {
        frame.extend_from_slice(&ANNEX_B_START_CODE);
        frame.extend_from_slice(nal);
    }
    let mut cache = ParameterSetCache::new();
    let summary = cache.inspect_and_update(VideoCodecKind::H264, &frame);
    let mut canonical = frame.clone();
    cache.ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, &mut canonical);
    assert_eq!(canonical, frame, "已规范的完整 IDR 必须逐字节保持不变");

    // IDR 已带 SPS、缺 PPS：必须补齐到 SPS 之后而非插到 SPS 之前。
    let mut missing_pps = Vec::new();
    for nal in [&sps[..], &idr[..]] {
        missing_pps.extend_from_slice(&ANNEX_B_START_CODE);
        missing_pps.extend_from_slice(nal);
    }
    let summary = cache.inspect_and_update(VideoCodecKind::H264, &missing_pps);
    assert!(summary.has_sps && !summary.has_pps && summary.has_idr);
    let mut out = missing_pps.clone();
    cache.ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(bodies, vec![&sps[..], &pps[..], &idr[..]]);

    // IDR 已带 PPS、缺 SPS：补齐 SPS 仍必须在 PPS 之前。
    let mut missing_sps = Vec::new();
    for nal in [&pps[..], &idr[..]] {
        missing_sps.extend_from_slice(&ANNEX_B_START_CODE);
        missing_sps.extend_from_slice(nal);
    }
    let summary = cache.inspect_and_update(VideoCodecKind::H264, &missing_sps);
    assert!(!summary.has_sps && summary.has_pps && summary.has_idr);
    let mut out = missing_sps;
    cache.ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(bodies, vec![&sps[..], &pps[..], &idr[..]]);

    let vps = [32u8 << 1, 0x01, 0x0C, 0x01];
    let hsps = [33u8 << 1, 0x01, 0x01, 0x60];
    let hpps = [34u8 << 1, 0x01, 0xC1, 0x72];
    let hidr = [19u8 << 1, 0x01, 0xAF, 0x00];
    let mut hevc_frame = Vec::new();
    for nal in [&vps[..], &hsps[..], &hpps[..], &hidr[..]] {
        hevc_frame.extend_from_slice(&ANNEX_B_START_CODE);
        hevc_frame.extend_from_slice(nal);
    }
    let mut hevc_cache = ParameterSetCache::new();
    let _ = hevc_cache.inspect_and_update(VideoCodecKind::Hevc, &hevc_frame);

    // HEVC 已带 VPS+PPS、缺 SPS：补齐后必须为 `[VPS, SPS, PPS, IDR]`。
    let mut hevc_missing_sps = Vec::new();
    for nal in [&vps[..], &hpps[..], &hidr[..]] {
        hevc_missing_sps.extend_from_slice(&ANNEX_B_START_CODE);
        hevc_missing_sps.extend_from_slice(nal);
    }
    let summary = hevc_cache.inspect_and_update(VideoCodecKind::Hevc, &hevc_missing_sps);
    assert!(summary.has_vps && !summary.has_sps && summary.has_pps && summary.has_idr);
    let mut out = hevc_missing_sps;
    hevc_cache.ensure_parameter_sets_on_idr(VideoCodecKind::Hevc, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(bodies, vec![&vps[..], &hsps[..], &hpps[..], &hidr[..]]);

    // HEVC 已带 SPS+PPS、缺 VPS：缓存补齐 VPS 仍必须在最前。
    let mut hevc_missing_vps = Vec::new();
    for nal in [&hsps[..], &hpps[..], &hidr[..]] {
        hevc_missing_vps.extend_from_slice(&ANNEX_B_START_CODE);
        hevc_missing_vps.extend_from_slice(nal);
    }
    let summary = hevc_cache.inspect_and_update(VideoCodecKind::Hevc, &hevc_missing_vps);
    assert!(!summary.has_vps && summary.has_sps && summary.has_pps && summary.has_idr);
    let mut out = hevc_missing_vps;
    hevc_cache.ensure_parameter_sets_on_idr(VideoCodecKind::Hevc, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(bodies, vec![&vps[..], &hsps[..], &hpps[..], &hidr[..]]);
}

/// 同类型参数集允许合法重复；规范排序不得把后续 SPS/PPS 静默丢弃。
#[test]
fn annex_b_idr_parameter_set_reorder_preserves_duplicate_sets() {
    let sps_a = [0x67u8, 0x42, 0x00, 0x1F];
    let sps_b = [0x67u8, 0x64, 0x00, 0x2A];
    let pps_a = [0x68u8, 0xCE, 0x3C, 0x80];
    let pps_b = [0x68u8, 0xEE, 0x3C, 0x80];
    let idr = [0x65u8, 0x88, 0x80, 0x01];
    let mut frame = Vec::new();
    // 故意打乱组间顺序，并把第二份 PPS 放在 IDR 之后。
    for nal in [&pps_a[..], &sps_a[..], &idr[..], &sps_b[..], &pps_b[..]] {
        frame.extend_from_slice(&ANNEX_B_START_CODE);
        frame.extend_from_slice(nal);
    }
    let mut cache = ParameterSetCache::new();
    let summary = cache.inspect_and_update(VideoCodecKind::H264, &frame);
    let mut out = frame;
    cache.ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|nal| nal.body)
        .collect();
    assert_eq!(
        bodies,
        vec![&sps_a[..], &sps_b[..], &pps_a[..], &pps_b[..], &idr[..]]
    );
}

/// Leading AUD 是访问单元前缀，补齐/重排参数集时不得把它移到 SPS/PPS 之后。
#[test]
fn annex_b_leading_aud_stays_before_canonical_parameter_sets() {
    let aud = [0x09u8, 0xF0];
    let sps = [0x67u8, 0x42, 0xE0, 0x1F];
    let pps = [0x68u8, 0xCE, 0x3C, 0x80];
    let idr = [0x65u8, 0x88, 0x80, 0x01];
    let mut complete = Vec::new();
    for nal in [&aud[..], &sps[..], &pps[..], &idr[..]] {
        complete.extend_from_slice(&ANNEX_B_START_CODE);
        complete.extend_from_slice(nal);
    }
    let mut cache = ParameterSetCache::new();
    let _ = cache.inspect_and_update(VideoCodecKind::H264, &complete);

    let mut missing_pps = Vec::new();
    for nal in [&aud[..], &sps[..], &idr[..]] {
        missing_pps.extend_from_slice(&ANNEX_B_START_CODE);
        missing_pps.extend_from_slice(nal);
    }
    let summary = cache.inspect_and_update(VideoCodecKind::H264, &missing_pps);
    let mut out = missing_pps;
    cache.ensure_parameter_sets_on_idr(VideoCodecKind::H264, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|nal| nal.body)
        .collect();
    assert_eq!(bodies, vec![&aud[..], &sps[..], &pps[..], &idr[..]]);

    let hevc_aud = [35u8 << 1, 0x01];
    let vps = [32u8 << 1, 0x01, 0x0C, 0x01];
    let hsps = [33u8 << 1, 0x01, 0x01, 0x60];
    let hpps = [34u8 << 1, 0x01, 0xC1, 0x72];
    let hidr = [19u8 << 1, 0x01, 0xAF, 0x00];
    let mut hevc_complete = Vec::new();
    for nal in [&hevc_aud[..], &vps[..], &hsps[..], &hpps[..], &hidr[..]] {
        hevc_complete.extend_from_slice(&ANNEX_B_START_CODE);
        hevc_complete.extend_from_slice(nal);
    }
    let mut hevc_cache = ParameterSetCache::new();
    let _ = hevc_cache.inspect_and_update(VideoCodecKind::Hevc, &hevc_complete);
    let mut hevc_missing_pps = Vec::new();
    for nal in [&hevc_aud[..], &vps[..], &hsps[..], &hidr[..]] {
        hevc_missing_pps.extend_from_slice(&ANNEX_B_START_CODE);
        hevc_missing_pps.extend_from_slice(nal);
    }
    let summary = hevc_cache.inspect_and_update(VideoCodecKind::Hevc, &hevc_missing_pps);
    let mut out = hevc_missing_pps;
    hevc_cache.ensure_parameter_sets_on_idr(VideoCodecKind::Hevc, summary, &mut out);
    let bodies: Vec<&[u8]> = iter_annex_b_nals(&out)
        .into_iter()
        .map(|nal| nal.body)
        .collect();
    assert_eq!(
        bodies,
        vec![&hevc_aud[..], &vps[..], &hsps[..], &hpps[..], &hidr[..]]
    );
}
