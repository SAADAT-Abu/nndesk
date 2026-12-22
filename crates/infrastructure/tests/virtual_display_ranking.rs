//! 虚拟显示器驱动优先级排序、空壳无模式适配器跳过、Win32 `DISP_CHANGE_*` 中文诊断与设备名令牌解析测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot, TopologyRestoreOp,
    VirtualDisplayDriverKind, device_name_from_token, format_disp_change_error,
    is_device_currently_attached, plan_primary_detach_promotion, plan_topology_restore,
    rank_usable_virtual_adapters,
};

/// 构造测试用虚拟或物理显示适配器元数据。
fn make_adapter(
    device_name: &str,
    device_string: &str,
    device_id: &str,
    active: bool,
    mirroring_driver: bool,
    detected: Option<VirtualDisplayDriverKind>,
) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: device_name.to_owned(),
        device_string: device_string.to_owned(),
        device_id: device_id.to_owned(),
        active,
        primary: false,
        mirroring_driver,
        detected_virtual_driver: detected,
    }
}

/// 验证虚拟显示器驱动按 `NndeskIdd > SudoVda > IddSampleOrMttVdd > ParsecVdd > GameViewerVdd > OrayVdd > ThirdPartyVirtualDisplay`
/// 严格排序，并自动跳过零可用模式的未插屏空壳适配器（如 `USB Mobile Monitor Virtual Display`）。
#[test]
fn virtual_display_ranking_prioritizes_drivers_and_skips_modeless_usb_dummy() {
    assert!(
        VirtualDisplayDriverKind::NndeskIdd.priority_rank()
            < VirtualDisplayDriverKind::SudoVda.priority_rank()
    );
    assert!(
        VirtualDisplayDriverKind::SudoVda.priority_rank()
            < VirtualDisplayDriverKind::IddSampleOrMttVdd.priority_rank()
    );

    let adapters = vec![
        make_adapter(
            "\\\\.\\DISPLAY1",
            "NVIDIA GeForce RTX 5080",
            "PCI\\VEN_10DE",
            true,
            false,
            None,
        ),
        // 典型未插屏空壳虚拟适配器：即使排在前面，只要零模式且未挂载桌面就必须跳过！
        make_adapter(
            "\\\\.\\DISPLAY15",
            "USB Mobile Monitor Virtual Display",
            "USB\\VID_1234",
            false,
            false,
            Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay),
        ),
        make_adapter(
            "\\\\.\\DISPLAY6",
            "GameViewer Virtual Display Adapter",
            "ROOT\\GAMEVIEWER",
            false,
            false,
            Some(VirtualDisplayDriverKind::GameViewerVdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY5",
            "Parsec Virtual Display Adapter",
            "ROOT\\PARSEC",
            false,
            false,
            Some(VirtualDisplayDriverKind::ParsecVdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY4",
            "MttVDD Virtual Display Driver",
            "ROOT\\MTTVDD",
            false,
            false,
            Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY8",
            "SudoMaker SudoVDA Virtual Display",
            "ROOT\\SUDOMAKER\\SUDOVDA",
            false,
            false,
            Some(VirtualDisplayDriverKind::SudoVda),
        ),
        make_adapter(
            "\\\\.\\DISPLAY3",
            "NNDesk Virtual Display",
            "ROOT\\NNDESK_IDD",
            false,
            false,
            Some(VirtualDisplayDriverKind::NndeskIdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY7",
            "Mirrored Virtual Display",
            "ROOT\\MIRROR",
            true,
            true,
            Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay),
        ),
    ];

    // 模拟 DISPLAY15 上报 0 模式且未挂载，其余真实虚拟驱动均有可用模式。
    let ranked = rank_usable_virtual_adapters(&adapters, |adapter| {
        adapter.device_name != "\\\\.\\DISPLAY15"
    });
    let ordered_names: Vec<&str> = ranked
        .iter()
        .map(|(_, adapter)| adapter.device_name.as_str())
        .collect();
    assert_eq!(
        ordered_names,
        vec![
            "\\\\.\\DISPLAY3", // NndeskIdd
            "\\\\.\\DISPLAY8", // SudoVda
            "\\\\.\\DISPLAY4", // IddSampleOrMttVdd
            "\\\\.\\DISPLAY5", // ParsecVdd
            "\\\\.\\DISPLAY6", // GameViewerVdd
        ]
    );

    // 若系统中仅有未插屏、零模式的 `USB Mobile Monitor Virtual Display`，结果必须为空，绝不误选。
    let only_dummy = vec![adapters[0].clone(), adapters[1].clone()];
    let usable_dummy = rank_usable_virtual_adapters(&only_dummy, |adapter| adapter.active);
    assert!(usable_dummy.is_empty());
}

/// 验证 `DISP_CHANGE_*` Win32 错误码全部翻译为可读中文诊断文案（不再出现裸 `Win32 错误码 1`）。
#[test]
fn disp_change_error_codes_translate_to_clear_chinese_diagnostics() {
    assert!(format_disp_change_error(0).contains("DISP_CHANGE_SUCCESSFUL"));
    let restart_msg = format_disp_change_error(1);
    assert!(restart_msg.contains("restart") || restart_msg.contains("virtual monitor"));
    assert!(restart_msg.contains("DISP_CHANGE_RESTART"));

    let bad_mode = format_disp_change_error(-2);
    assert!(bad_mode.contains("resolution or refresh rate is not supported"));
    assert!(bad_mode.contains("DISP_CHANGE_BADMODE"));

    assert!(format_disp_change_error(-1).contains("DISP_CHANGE_FAILED"));
    assert!(format_disp_change_error(-3).contains("DISP_CHANGE_NOTUPDATED"));
    assert!(format_disp_change_error(-4).contains("DISP_CHANGE_BADFLAGS"));
    assert!(format_disp_change_error(-5).contains("DISP_CHANGE_BADPARAM"));
    assert!(format_disp_change_error(-6).contains("DISP_CHANGE_BADDUALVIEW"));
    assert!(format_disp_change_error(-99).contains("-99"));
}

/// 验证 `device_name_from_token` 准确提取 Win32 设备名并拒绝空令牌。
#[test]
fn device_name_from_token_extracts_exact_win32_device_name() {
    assert_eq!(
        device_name_from_token("\\\\.\\DISPLAY2"),
        Some("\\\\.\\DISPLAY2")
    );
    assert_eq!(
        device_name_from_token("  device=\\\\.\\DISPLAY4  "),
        Some("\\\\.\\DISPLAY4")
    );
    assert_eq!(device_name_from_token("   "), None);
    assert_eq!(device_name_from_token("device=   "), None);
}

/// 验证 `right_most_active_edge_excluding` 在非主屏扩展切换分辨率时排除自身（避免断层空隙）、
/// 保留最右侧其他活跃屏的 `top_y`，并在无其他活跃屏时回退 `(0, 0)`。
#[test]
fn right_most_active_edge_excluding_skips_self_preserves_top_y_and_defaults_to_origin() {
    let snapshot = DisplayTopologySnapshot {
        entries: vec![
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "Primary Physical".to_owned(),
                device_id: "PCI\\1".to_owned(),
                active: true,
                primary: true,
                position_x: 0,
                position_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "Secondary Physical".to_owned(),
                device_id: "PCI\\2".to_owned(),
                active: true,
                primary: false,
                position_x: 1920,
                position_y: 180,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY3".to_owned(),
                device_string: "SudoMaker Virtual Display".to_owned(),
                device_id: "ROOT\\VDD".to_owned(),
                active: true,
                primary: false,
                position_x: 4480,
                position_y: 180,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ],
    };

    // 重激活已挂载的 DISPLAY3 时必须排除自身（区分大小写不敏感），紧贴 DISPLAY2 右边缘且保持 top_y=180。
    assert_eq!(
        snapshot.right_most_active_edge_excluding("\\\\.\\display3"),
        (4480, 180)
    );

    // 排除仅有的活跃屏或空快照时默认回退 (0, 0)。
    let only_self = DisplayTopologySnapshot {
        entries: vec![snapshot.entries[2].clone()],
    };
    assert_eq!(
        only_self.right_most_active_edge_excluding("\\\\.\\DISPLAY3"),
        (0, 0)
    );
    assert_eq!(
        DisplayTopologySnapshot::default().right_most_active_edge_excluding("\\\\.\\DISPLAY1"),
        (0, 0)
    );
}

/// 验证实时附着检测跳过未插线物理 GPU 空端口，且分离主虚拟屏时自动规划晋升物理主屏并平移其余活跃屏。
#[test]
fn detach_filter_skips_unplugged_ports_and_primary_detach_promotes_physical() {
    let live_adapters = vec![
        make_adapter("\\\\.\\DISPLAY1", "RTX 5080", "PCI\\1", true, false, None),
        make_adapter(
            "\\\\.\\DISPLAY2",
            "RTX 5080 HDMI",
            "PCI\\1",
            false,
            false,
            None,
        ),
        make_adapter(
            "\\\\.\\DISPLAY5",
            "SudoMaker Virtual Display",
            "ROOT\\VDD",
            true,
            false,
            Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
        ),
    ];
    assert!(is_device_currently_attached(
        "\\\\.\\display5",
        &live_adapters
    ));
    assert!(!is_device_currently_attached(
        "\\\\.\\DISPLAY2",
        &live_adapters
    ));
    assert!(!is_device_currently_attached("", &live_adapters));

    let virtual_primary_snapshot = DisplayTopologySnapshot {
        entries: vec![
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY5".to_owned(),
                device_string: "SudoMaker Virtual Display".to_owned(),
                device_id: "ROOT\\VDD".to_owned(),
                active: true,
                primary: true,
                position_x: 0,
                position_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "RTX 5080".to_owned(),
                device_id: "PCI\\1".to_owned(),
                active: true,
                primary: false,
                position_x: 1920,
                position_y: 120,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "RTX 5080 Side".to_owned(),
                device_id: "PCI\\2".to_owned(),
                active: true,
                primary: false,
                position_x: 4480,
                position_y: 120,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
        ],
    };

    // 分离非主屏不需要晋升其他主屏。
    assert_eq!(
        plan_primary_detach_promotion(&virtual_primary_snapshot, "\\\\.\\DISPLAY2"),
        None
    );

    // 分离当前主虚拟屏 DISPLAY5：晋升物理屏 DISPLAY1 到 (0, 0)，并将 DISPLAY2 刚性平移到 (2560, 0)。
    let plan = plan_primary_detach_promotion(&virtual_primary_snapshot, "\\\\.\\display5");
    assert_eq!(
        plan,
        Some((
            "\\\\.\\DISPLAY1".to_owned(),
            vec![("\\\\.\\DISPLAY2".to_owned(), 2560, 0)],
        ))
    );
}

/// 构造测试用拓扑快照条目。
#[allow(clippy::too_many_arguments)]
fn make_topo_entry(
    device_name: &str,
    device_string: &str,
    device_id: &str,
    active: bool,
    primary: bool,
    position_x: i32,
    position_y: i32,
    width: u32,
    height: u32,
    refresh_hz: u16,
    detected_virtual_driver: Option<VirtualDisplayDriverKind>,
) -> DisplayTopologyEntry {
    DisplayTopologyEntry {
        device_name: device_name.to_owned(),
        device_string: device_string.to_owned(),
        device_id: device_id.to_owned(),
        active,
        primary,
        position_x,
        position_y,
        width,
        height,
        refresh_hz,
        bits_per_pel: if active { 32 } else { 0 },
        detected_virtual_driver,
    }
}

/// 真实故障回归：历史基线仅记录已停用的 GameViewer 虚拟屏（物理屏为 inactive），而本机实时为双物理扩展屏时，
/// 必须判定快照已过期并返回空计划，严禁对任何物理屏生成分离指令。
#[test]
fn plan_topology_restore_never_detaches_physical_on_stale_gameviewer_snapshot() {
    let stale_baseline = DisplayTopologySnapshot {
        entries: vec![
            make_topo_entry(
                "\\\\.\\DISPLAY1",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                false,
                false,
                0,
                0,
                0,
                0,
                0,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY2",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                false,
                false,
                0,
                0,
                0,
                0,
                0,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY10",
                "GameViewer Virtual Display Adapter",
                "Root\\GameViewerIddDriver",
                true,
                true,
                0,
                0,
                3840,
                2160,
                144,
                Some(VirtualDisplayDriverKind::GameViewerVdd),
            ),
        ],
    };
    let live_dual_physical = DisplayTopologySnapshot {
        entries: vec![
            make_topo_entry(
                "\\\\.\\DISPLAY1",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                true,
                0,
                0,
                2560,
                1440,
                144,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY2",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                false,
                2560,
                0,
                2560,
                1440,
                144,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY10",
                "GameViewer Virtual Display Adapter",
                "Root\\GameViewerIddDriver",
                false,
                false,
                0,
                0,
                0,
                0,
                0,
                Some(VirtualDisplayDriverKind::GameViewerVdd),
            ),
        ],
    };

    let plan = plan_topology_restore(&stale_baseline, &live_dual_physical);
    assert!(plan.skipped_stale_snapshot);
    assert!(
        plan.ops.is_empty(),
        "过期虚拟屏快照在物理双屏已在线时绝不能产生任何 Win32 修改指令"
    );
}

/// 验证会话期间中途新接入物理副屏时：绝不分离该物理副屏，并在坐标与原主屏重叠时自动无重叠右移，仅分离虚拟屏。
#[test]
fn plan_topology_restore_preserves_newly_plugged_physical_monitor_and_shifts_overlap() {
    let baseline = DisplayTopologySnapshot {
        entries: vec![
            make_topo_entry(
                "\\\\.\\DISPLAY1",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                true,
                0,
                0,
                2560,
                1440,
                144,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY2",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                false,
                false,
                0,
                0,
                0,
                0,
                0,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY5",
                "SudoMaker Virtual Display Driver",
                "ROOT\\MTTVDD",
                false,
                false,
                0,
                0,
                0,
                0,
                0,
                Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            ),
        ],
    };
    let live = DisplayTopologySnapshot {
        entries: vec![
            make_topo_entry(
                "\\\\.\\DISPLAY5",
                "SudoMaker Virtual Display Driver",
                "ROOT\\MTTVDD",
                true,
                true,
                0,
                0,
                1920,
                1080,
                60,
                Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY1",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                false,
                1920,
                0,
                2560,
                1440,
                144,
                None,
            ),
            // 中途新插上的物理副屏，当前 X=1920 会与恢复到 [0..2560) 的 DISPLAY1 重叠。
            make_topo_entry(
                "\\\\.\\DISPLAY2",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                false,
                1920,
                120,
                1920,
                1080,
                60,
                None,
            ),
        ],
    };

    let plan = plan_topology_restore(&baseline, &live);
    assert!(!plan.skipped_stale_snapshot);
    assert!(
        !plan.ops.iter().any(|op| matches!(
            op,
            TopologyRestoreOp::DetachVirtual { device_name } if device_name == "\\\\.\\DISPLAY2"
        )),
        "绝不允许分离任何物理显示器"
    );
    assert_eq!(
        plan.ops,
        vec![
            TopologyRestoreOp::RestoreActive {
                entry: baseline.entries[0].clone(),
                required_primary: true,
            },
            TopologyRestoreOp::ShiftLivePhysical {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                position_x: 2560,
                position_y: 120,
            },
            TopologyRestoreOp::DetachVirtual {
                device_name: "\\\\.\\DISPLAY5".to_owned(),
            },
        ]
    );
}

/// 验证正常双物理屏 + 虚拟屏拓扑还原生成完整主/副恢复与虚拟屏分离指令；当桌面已与基线完全一致时返回空计划（零闪烁）。
#[test]
fn plan_topology_restore_normal_dual_physical_and_noop_when_already_restored() {
    let baseline = DisplayTopologySnapshot {
        entries: vec![
            make_topo_entry(
                "\\\\.\\DISPLAY1",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                true,
                0,
                0,
                2560,
                1440,
                144,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY2",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                false,
                2560,
                0,
                2560,
                1440,
                144,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY10",
                "GameViewer Virtual Display Adapter",
                "Root\\GameViewerIddDriver",
                false,
                false,
                0,
                0,
                0,
                0,
                0,
                Some(VirtualDisplayDriverKind::GameViewerVdd),
            ),
        ],
    };
    let live_with_virtual = DisplayTopologySnapshot {
        entries: vec![
            make_topo_entry(
                "\\\\.\\DISPLAY10",
                "GameViewer Virtual Display Adapter",
                "Root\\GameViewerIddDriver",
                true,
                true,
                0,
                0,
                1920,
                1080,
                60,
                Some(VirtualDisplayDriverKind::GameViewerVdd),
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY1",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                false,
                1920,
                0,
                2560,
                1440,
                144,
                None,
            ),
            make_topo_entry(
                "\\\\.\\DISPLAY2",
                "NVIDIA GeForce RTX 5080",
                "PCI\\VEN_10DE",
                true,
                false,
                4480,
                0,
                2560,
                1440,
                144,
                None,
            ),
        ],
    };

    let plan = plan_topology_restore(&baseline, &live_with_virtual);
    assert_eq!(
        plan.ops,
        vec![
            TopologyRestoreOp::RestoreActive {
                entry: baseline.entries[0].clone(),
                required_primary: true,
            },
            TopologyRestoreOp::RestoreActive {
                entry: baseline.entries[1].clone(),
                required_primary: false,
            },
            TopologyRestoreOp::DetachVirtual {
                device_name: "\\\\.\\DISPLAY10".to_owned(),
            },
        ]
    );

    // 桌面已与基线完全一致时返回空计划，避免触发无意义的 GDI 提交和屏幕闪烁。
    let noop_plan = plan_topology_restore(&baseline, &baseline);
    assert!(!noop_plan.skipped_stale_snapshot);
    assert!(noop_plan.ops.is_empty());
}
