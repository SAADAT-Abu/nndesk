//! macOS 虚拟屏采集身份规范化跨平台回归测试：
//! 采集枚举必须用真实 `CGDirectDisplayID`（`cgdisplay:{id}`）精确识别 NNDesk 自有 `CGVirtualDisplay`，
//! 普通物理屏（内建与外接）名称与身份保持不变，且宿主身份匹配不会退化成按序号或“外接即虚拟”猜测。
//!
//! 本文件无任何平台 `cfg` 门控，可在 Windows / Linux / macOS 三端 100% 编译运行。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use nndesk_application::{
    SessionTopologySyncState,
    ports::media::{DisplayInfo, VirtualDisplayHandle},
};
use nndesk_media::capture::display_identity::{
    MAC_DISPLAY_DEVICE_PREFIX, MAC_VIRTUAL_DISPLAY_VENDOR_ID, is_mac_virtual_display,
    mac_display_name, parse_mac_virtual_display_name,
};

/// 真实 `CGDirectDisplayID`（视作 `CGVirtualDisplay` 分配的 32 位编号）用于身份往返验证。
const VIRTUAL_CG_ID: u32 = 0x2B2B_0001;

/// 仅驱动厂商号能判定虚拟屏，普通显卡/面板厂商号绝不能被当作虚拟屏。
#[test]
fn only_driver_vendor_id_marks_a_display_virtual() {
    // 契约锚点：必须与 `nndesk-infrastructure` 创建 `CGVirtualDisplay` 时写入的 vendorID 一致，
    // 两侧依赖方向相反无法共享常量，改动此值必须同步驱动侧。
    assert_eq!(MAC_VIRTUAL_DISPLAY_VENDOR_ID, 0x4E4E);
    assert!(is_mac_virtual_display(MAC_VIRTUAL_DISPLAY_VENDOR_ID));
    for vendor in [
        0x0000_0000, // 未知厂商
        0x6100_0002, // Apple 内建面板
        0x756E_6B6E, // 无显示器时的系统占位屏
        0x10DE,      // NVIDIA
        0x8086,      // Intel
    ] {
        assert!(
            !is_mac_virtual_display(vendor),
            "厂商号 {vendor:#x} 不是虚拟屏驱动，必须保持物理屏身份"
        );
    }
}

/// 虚拟屏身份名由真实 CG 编号构成，物理屏（内建/外接）名称原样保留，普通屏呈现不变。
#[test]
fn virtual_display_name_uses_cg_id_while_physical_names_stay_unchanged() {
    assert_eq!(
        mac_display_name(VIRTUAL_CG_ID, true, "External Display 2"),
        format!("{MAC_DISPLAY_DEVICE_PREFIX}{VIRTUAL_CG_ID}")
    );
    assert_eq!(
        mac_display_name(724_033_411, false, "External Display 2"),
        "External Display 2"
    );
    assert_eq!(
        mac_display_name(1, false, "Built-in Display"),
        "Built-in Display"
    );
    // 同一块虚拟屏的枚举顺序变化不影响身份：名称只由 CG 编号决定。
    assert_eq!(
        mac_display_name(VIRTUAL_CG_ID, true, "External Display 9"),
        mac_display_name(VIRTUAL_CG_ID, true, "External Display 1")
    );
}

/// 身份名必须能反解回同一个 CG 编号，且拒绝序号式或复合令牌，避免模糊匹配串屏。
#[test]
fn virtual_display_name_round_trips_and_rejects_guessed_forms() {
    let identity = mac_display_name(VIRTUAL_CG_ID, true, "External Display 1");
    assert_eq!(
        parse_mac_virtual_display_name(&identity),
        Some(VIRTUAL_CG_ID)
    );
    for rejected in [
        "External Display 1",
        "Built-in Display",
        "cgdisplay:virtual:65537",
        "cgdisplay:",
        "cgdisplay:00",
        "cgdisplay:0",
        "cgdisplay:0x2b2b0001",
        "cgdisplay 2",
        "",
    ] {
        assert_eq!(
            parse_mac_virtual_display_name(rejected),
            None,
            "`{rejected}` 不能作为虚拟屏设备身份"
        );
    }
}

/// 宿主身份匹配回归：采集端公布的虚拟屏名必须与驱动句柄令牌完全一致，
/// 且真实外接屏（`External Display N`）既不会被当作新虚拟屏认领，也不会阻塞唯一候选的确认。
#[test]
fn host_identity_match_accepts_cg_identity_and_ignores_physical_externals() {
    let physical_external = DisplayInfo {
        id: 1,
        name: "External Display 2".to_owned(),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
        ..DisplayInfo::default()
    };
    let virtual_screen = DisplayInfo {
        id: 3,
        name: mac_display_name(VIRTUAL_CG_ID, true, "External Display 3"),
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
        ..DisplayInfo::default()
    };
    let displays = vec![physical_external.clone(), virtual_screen.clone()];
    let handle = VirtualDisplayHandle::new(1, format!("slot=0;device={}", virtual_screen.name));
    assert_eq!(handle.device_name(), Some(virtual_screen.name.as_str()));

    let previous = std::collections::HashSet::new();
    let matched =
        SessionTopologySyncState::attachment_target(&displays, &previous, handle.device_name())
            .expect("按 CG 身份必须能定位到唯一虚拟屏");
    assert_eq!(matched.id, virtual_screen.id);
    assert!(matched.is_virtual);

    // 未提供设备名时也只能认领唯一新增虚拟屏，物理外接屏永远不参与候选。
    assert_eq!(
        SessionTopologySyncState::attachment_target(
            &[physical_external, virtual_screen.clone()],
            &previous,
            None
        )
        .map(|display| display.id),
        Some(virtual_screen.id)
    );
    // 系统中只剩已发布过的虚拟屏时不能再被当成“新增虚拟屏”重复认领。
    assert!(
        SessionTopologySyncState::attachment_target(
            std::slice::from_ref(&virtual_screen),
            &std::collections::HashSet::from([virtual_screen.name.clone()]),
            None
        )
        .is_none()
    );
}
