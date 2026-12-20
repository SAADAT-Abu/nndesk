//! 桌面端硬件编解码状态合并纯函数外置回归测试：
//! 覆盖内嵌、委派混合角色（硬编/硬解、硬编/软解、软编/硬解）、服务侧故障/超时、
//! 本机侧故障、连接中断与旧版服务缺失 DTO 的全部诚实降级分叉。
//!
//! @author kongweiguang

use nndesk_desktop::runtime::service_host_codec::merge_hardware_codec_status;
use nndesk_domain::EndpointIdentity;
use nndesk_infrastructure::{HostHardwareCodecDto, HostHardwareCodecModeDto, HostServiceSnapshot};
use nndesk_ui::{HardwareCodecMode, HardwareCodecStatusSnapshot, bridge::HardwareCodecSource};

fn local_snapshot(
    mode: HardwareCodecMode,
    hw_encoder: bool,
    hw_decoder: bool,
) -> HardwareCodecStatusSnapshot {
    HardwareCodecStatusSnapshot {
        mode,
        hw_encoder,
        hw_decoder,
        fault_code_hex: None,
        fault_reason: None,
        freshly_tripped_fault: false,
        source: HardwareCodecSource::Local,
        service_delegated: false,
        service_connected: false,
        service_legacy_no_codec_dto: false,
        fault_recorded_at_unix: None,
    }
}

fn service_dto(mode: HostHardwareCodecModeDto, hw_encoder: bool) -> HostHardwareCodecDto {
    HostHardwareCodecDto {
        mode,
        user_enabled: true,
        hw_encoder,
        fault_code_hex: None,
        fault_stage: None,
        fault_reason: None,
        fault_recorded_at_unix: None,
        freshly_tripped_fault: false,
        platform_unsupported: None,
    }
}

fn service_snapshot(dto: Option<HostHardwareCodecDto>) -> HostServiceSnapshot {
    HostServiceSnapshot {
        config_revision: None,
        endpoint_id: EndpointIdentity::parse("a".repeat(64)).expect("endpoint"),
        direct_addrs: Vec::new(),
        relay_url: None,
        relay_connected: false,
        observed_public_addrs: 0,
        relay_last_error: None,
        host_name: "Test-Host".to_owned(),
        current_pin: "123456".to_owned(),
        allow_incoming: true,
        allow_file_transfer: true,
        identity_adopted: true,
        incoming_controllers: Vec::new(),
        hardware_codec: dto,
        assist_auth_mode: None,
        allow_same_account: None,
        unattended_password_configured: None,
    }
}

#[test]
fn embedded_mode_returns_local_snapshot_verbatim() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let merged = merge_hardware_codec_status(&local, false, false, None);
    assert_eq!(merged, local);
    assert_eq!(merged.source, HardwareCodecSource::Local);
    assert!(!merged.service_delegated);
    assert!(!merged.service_connected);
}

#[test]
fn delegated_active_both_roles_reports_full_hardware_acceleration() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let service = service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::Active);
    assert!(merged.hw_encoder);
    assert!(merged.hw_decoder);
    assert!(merged.service_delegated);
    assert!(merged.service_connected);
    assert_eq!(merged.source, HardwareCodecSource::Local);
}

#[test]
fn delegated_software_encoder_with_hardware_decoder_reports_mixed_roles() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let service = service_snapshot(Some(service_dto(
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
        false,
    )));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::Active);
    assert!(!merged.hw_encoder);
    assert!(merged.hw_decoder);
    assert!(merged.service_connected);
}

#[test]
fn delegated_hardware_encoder_with_software_decoder_reports_mixed_roles() {
    let local = local_snapshot(HardwareCodecMode::Active, true, false);
    let service = service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::Active);
    assert!(merged.hw_encoder);
    assert!(!merged.hw_decoder);
}

#[test]
fn service_driver_fault_with_healthy_local_decoder_surfaces_service_fault() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let mut dto = service_dto(HostHardwareCodecModeDto::DriverFaultFallback, false);
    dto.fault_code_hex = Some("0xC0000094".to_owned());
    dto.fault_stage = Some("mf_hevc_encoder_format".to_owned());
    dto.fault_reason = Some("硬件编解码探测异常退出".to_owned());
    dto.fault_recorded_at_unix = Some(1_760_000_123);
    dto.freshly_tripped_fault = true;
    let service = service_snapshot(Some(dto));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DriverFaultFallback);
    assert_eq!(merged.source, HardwareCodecSource::HostService);
    assert!(!merged.hw_encoder);
    assert!(merged.hw_decoder);
    assert_eq!(merged.fault_code_hex.as_deref(), Some("0xC0000094"));
    assert_eq!(merged.fault_recorded_at_unix, Some(1_760_000_123));
    assert!(merged.freshly_tripped_fault);
    assert!(merged.service_connected);
}

#[test]
fn service_probe_timeout_with_healthy_local_decoder_surfaces_transient_fault() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let mut dto = service_dto(HostHardwareCodecModeDto::ProbeUnavailable, false);
    dto.fault_stage = Some("spawn_probe_child".to_owned());
    dto.fault_reason = Some("硬件编解码探测在 15s 内未响应".to_owned());
    let service = service_snapshot(Some(dto));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::ProbeUnavailable);
    assert_eq!(merged.source, HardwareCodecSource::HostService);
    assert!(!merged.hw_encoder);
    assert!(merged.hw_decoder);
    assert!(
        merged
            .fault_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("未响应"))
    );
    assert!(!merged.freshly_tripped_fault);
}

#[test]
fn local_driver_fault_while_service_healthy_surfaces_local_fault_with_service_encoder() {
    let mut local = local_snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    local.fault_code_hex = Some("0xC0000005".to_owned());
    local.fault_reason = Some("本机解码探测异常".to_owned());
    local.freshly_tripped_fault = true;
    local.fault_recorded_at_unix = Some(1_760_000_222);
    let service = service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DriverFaultFallback);
    assert_eq!(merged.source, HardwareCodecSource::Local);
    assert!(merged.hw_encoder);
    assert!(!merged.hw_decoder);
    assert_eq!(merged.fault_code_hex.as_deref(), Some("0xC0000005"));
    assert_eq!(merged.fault_recorded_at_unix, Some(1_760_000_222));
    assert!(merged.freshly_tripped_fault);
}

#[test]
fn both_sides_faulting_marks_both_source() {
    let mut local = local_snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    local.fault_code_hex = Some("0xC0000094".to_owned());
    let mut dto = service_dto(HostHardwareCodecModeDto::DriverFaultFallback, false);
    dto.fault_code_hex = Some("0xC0000094".to_owned());
    let service = service_snapshot(Some(dto));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DriverFaultFallback);
    assert_eq!(merged.source, HardwareCodecSource::Both);
}

#[test]
fn service_disconnected_never_claims_hardware_encoder_ready() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let service = service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let merged = merge_hardware_codec_status(&local, true, false, Some(&service));
    assert!(merged.service_delegated);
    assert!(!merged.service_connected);
    assert!(!merged.hw_encoder);
    assert!(merged.hw_decoder);
    assert_eq!(merged.mode, local.mode);
}

#[test]
fn legacy_online_service_is_distinguished_from_disconnected_service() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let service = service_snapshot(None);
    let legacy = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert!(legacy.service_delegated);
    assert!(legacy.service_connected);
    assert!(legacy.service_legacy_no_codec_dto);
    assert!(!legacy.hw_encoder);
    assert!(legacy.hw_decoder);
    assert_eq!(legacy.mode, local.mode);

    let offline = merge_hardware_codec_status(&local, true, false, Some(&service));
    assert!(!offline.service_connected);
    assert!(!offline.service_legacy_no_codec_dto);
    assert!(!offline.hw_encoder);
    assert!(offline.hw_decoder);
    assert_ne!(legacy.service_connected, offline.service_connected);
}

#[test]
fn local_external_disable_is_preserved_when_service_is_disconnected() {
    let local = local_snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, false);
    let service = service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let merged = merge_hardware_codec_status(&local, true, false, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DisabledByEnvOrCli);
    assert_eq!(merged.source, HardwareCodecSource::Local);
    assert!(!merged.service_connected);
    assert!(!merged.service_legacy_no_codec_dto);
    assert!(!merged.hw_encoder);
    assert!(!merged.hw_decoder);
}

#[test]
fn asymmetric_external_disable_preserves_healthy_role_capability() {
    // 后台系统服务外部禁用，本机解码仍健康
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let service = service_snapshot(Some(service_dto(
        HostHardwareCodecModeDto::DisabledByEnvOrCli,
        false,
    )));
    let service_disabled = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(service_disabled.mode, HardwareCodecMode::DisabledByEnvOrCli);
    assert_eq!(service_disabled.source, HardwareCodecSource::HostService);
    assert!(!service_disabled.hw_encoder);
    assert!(service_disabled.hw_decoder);
    assert!(service_disabled.service_connected);

    // 本机外部禁用，后台服务编码仍健康
    let local_disabled = local_snapshot(HardwareCodecMode::DisabledByEnvOrCli, false, false);
    let active_service =
        service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let local_side =
        merge_hardware_codec_status(&local_disabled, true, true, Some(&active_service));
    assert_eq!(local_side.mode, HardwareCodecMode::DisabledByEnvOrCli);
    assert_eq!(local_side.source, HardwareCodecSource::Local);
    assert!(local_side.hw_encoder);
    assert!(!local_side.hw_decoder);
    assert!(local_side.service_connected);
}

#[test]
fn local_driver_fault_is_not_lost_when_service_has_transient_probe_timeout() {
    // P2-01 回归：本机 DriverFaultFallback + 服务侧 ProbeUnavailable（临时探测超时，
    // 非驱动崩溃）不得压缩误报为 source=Both（"本机与后台系统服务均检测到显卡驱动异常"）。
    // 修复后 source=Local（故障证据仅来自本机），hw_encoder=false 诚实反映后台编码暂不可用。
    let mut local = local_snapshot(HardwareCodecMode::DriverFaultFallback, false, false);
    local.fault_code_hex = Some("0xC0000005".to_owned());
    local.fault_reason = Some("本机解码探测异常".to_owned());
    local.freshly_tripped_fault = true;
    local.fault_recorded_at_unix = Some(1_760_000_222);
    let mut dto = service_dto(HostHardwareCodecModeDto::ProbeUnavailable, false);
    dto.fault_reason = Some("硬件编解码探测在 15s 内未响应".to_owned());
    let service = service_snapshot(Some(dto));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DriverFaultFallback);
    // P2-01：服务侧 ProbeUnavailable 是临时探测未完成，不是驱动崩溃，
    // 绝不能把 source 升级为 Both 误报「双方均检测到驱动异常」。
    assert_eq!(merged.source, HardwareCodecSource::Local);
    assert_eq!(merged.fault_code_hex.as_deref(), Some("0xC0000005"));
    assert!(merged.freshly_tripped_fault);
    assert_eq!(merged.fault_recorded_at_unix, Some(1_760_000_222));
    assert!(!merged.hw_encoder);
    assert!(!merged.hw_decoder);
}

#[test]
fn env_or_cli_disable_prefers_external_state_over_user_disabled() {
    let local = local_snapshot(HardwareCodecMode::DisabledByUser, false, false);
    let service = service_snapshot(Some(service_dto(
        HostHardwareCodecModeDto::DisabledByEnvOrCli,
        false,
    )));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DisabledByEnvOrCli);
    assert_eq!(merged.source, HardwareCodecSource::HostService);
    assert!(!merged.hw_encoder);
    assert!(!merged.hw_decoder);
}

#[test]
fn role_matrix_policy_disable_preserves_local_decoder_without_claiming_encoder() {
    let local = local_snapshot(HardwareCodecMode::Active, true, true);
    let service = service_snapshot(Some(service_dto(
        HostHardwareCodecModeDto::DisabledByPolicy,
        false,
    )));
    let merged = merge_hardware_codec_status(&local, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::DisabledByPolicy);
    assert_eq!(merged.source, HardwareCodecSource::HostService);
    assert!(merged.service_connected);
    assert!(!merged.hw_encoder);
    assert!(merged.hw_decoder);

    // 矩阵其它角色已有独立用例锁定：本机故障+服务临时不可用、双端故障、
    // 服务离线、旧服务、部分加速；此处再验证策略禁用不会把这些状态合并误判。
    let offline = merge_hardware_codec_status(&local, true, false, Some(&service));
    assert!(!offline.service_connected);
    assert!(!offline.hw_encoder);
    assert!(offline.hw_decoder);
}

/// 验证单侧平台不支持时保留另一侧真实硬件角色。
#[test]
fn platform_unsupported_merge_preserves_each_healthy_role() {
    let local_with_decoder = local_snapshot(HardwareCodecMode::Active, false, true);
    let mut service_unsupported =
        service_dto(HostHardwareCodecModeDto::SoftwareOnlyNoHardware, false);
    service_unsupported.platform_unsupported = Some(true);
    let service = service_snapshot(Some(service_unsupported));
    let merged = merge_hardware_codec_status(&local_with_decoder, true, true, Some(&service));
    assert_eq!(merged.mode, HardwareCodecMode::PlatformUnsupported);
    assert_eq!(merged.source, HardwareCodecSource::HostService);
    assert!(!merged.hw_encoder);
    assert!(merged.hw_decoder);

    let local_unsupported = local_snapshot(HardwareCodecMode::PlatformUnsupported, false, false);
    let service_with_encoder =
        service_snapshot(Some(service_dto(HostHardwareCodecModeDto::Active, true)));
    let merged =
        merge_hardware_codec_status(&local_unsupported, true, true, Some(&service_with_encoder));
    assert_eq!(merged.mode, HardwareCodecMode::PlatformUnsupported);
    assert_eq!(merged.source, HardwareCodecSource::Local);
    assert!(merged.hw_encoder);
    assert!(!merged.hw_decoder);
}

/// 验证本机、服务及双侧平台状态，且不从旧版软件态反推不支持。
#[test]
fn platform_unsupported_merge_covers_local_service_and_both_without_inference() {
    let local_unsupported = local_snapshot(HardwareCodecMode::PlatformUnsupported, false, false);
    let service_supported = service_snapshot(Some(service_dto(
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware,
        false,
    )));
    let local_only =
        merge_hardware_codec_status(&local_unsupported, true, true, Some(&service_supported));
    assert_eq!(local_only.mode, HardwareCodecMode::PlatformUnsupported);
    assert_eq!(local_only.source, HardwareCodecSource::Local);

    let local_supported = local_snapshot(HardwareCodecMode::Active, false, false);
    let mut dto = service_dto(HostHardwareCodecModeDto::SoftwareOnlyNoHardware, false);
    dto.platform_unsupported = Some(true);
    let service_unsupported = service_snapshot(Some(dto));
    let service_only =
        merge_hardware_codec_status(&local_supported, true, true, Some(&service_unsupported));
    assert_eq!(service_only.mode, HardwareCodecMode::PlatformUnsupported);
    assert_eq!(service_only.source, HardwareCodecSource::HostService);

    let both =
        merge_hardware_codec_status(&local_unsupported, true, true, Some(&service_unsupported));
    assert_eq!(both.mode, HardwareCodecMode::PlatformUnsupported);
    assert_eq!(both.source, HardwareCodecSource::Both);
    assert!(!both.hw_encoder && !both.hw_decoder);

    // None 和 Some(false) 都是旧版/已支持语义，不能仅凭 SoftwareOnly 模式推断平台不支持。
    let legacy =
        merge_hardware_codec_status(&local_supported, true, true, Some(&service_supported));
    assert_eq!(legacy.mode, HardwareCodecMode::NoHardwareDetected);
    let mut explicit_supported =
        service_dto(HostHardwareCodecModeDto::SoftwareOnlyNoHardware, false);
    explicit_supported.platform_unsupported = Some(false);
    let explicit_supported = service_snapshot(Some(explicit_supported));
    let supported =
        merge_hardware_codec_status(&local_supported, true, true, Some(&explicit_supported));
    assert_eq!(supported.mode, HardwareCodecMode::NoHardwareDetected);
}

/// 验证 Env/Cli、Policy 和 User 禁用均高于平台不支持。
#[test]
fn explicit_disables_outrank_platform_unsupported_in_merge() {
    let local_unsupported = local_snapshot(HardwareCodecMode::PlatformUnsupported, false, false);
    for (mode, expected) in [
        (
            HostHardwareCodecModeDto::DisabledByEnvOrCli,
            HardwareCodecMode::DisabledByEnvOrCli,
        ),
        (
            HostHardwareCodecModeDto::DisabledByPolicy,
            HardwareCodecMode::DisabledByPolicy,
        ),
        (
            HostHardwareCodecModeDto::DisabledByUser,
            HardwareCodecMode::DisabledByUser,
        ),
    ] {
        let mut dto = service_dto(mode, false);
        dto.platform_unsupported = Some(true);
        let service = service_snapshot(Some(dto));
        let merged = merge_hardware_codec_status(&local_unsupported, true, true, Some(&service));
        assert_eq!(merged.mode, expected);
        assert_ne!(merged.mode, HardwareCodecMode::PlatformUnsupported);
    }
}
