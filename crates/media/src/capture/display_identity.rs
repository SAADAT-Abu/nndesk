//! 跨平台可测试的显示器身份规范化：把操作系统枚举结果映射成宿主可精确匹配的稳定设备身份。
//!
//! 设计原因：虚拟屏驱动句柄与采集枚举是两条完全独立的路径，宿主编排层只能靠真实设备身份
//!（而非枚举序号或临时编号）把驱动句柄对齐到系统显示编号。macOS 采集端原先把名称写成
//! `External Display N` 且 `is_virtual` 恒为 0，而 `CGVirtualDisplay` 句柄携带的是真实
//! `CGDirectDisplayID`（`cgdisplay:{id}`），两者永远无法匹配，导致虚拟屏挂载后的身份确认必然失败。
//! 反向也不能拍脑袋：按序号猜测或“所有外接屏都是虚拟屏”会把真实外接屏误标为虚拟屏并破坏物理屏拓扑。
//!
//! 取舍：模块与 `cfg` 无关，平台判定（`CGDisplayVendorNumber`）仍留在 macOS 采集端，真正的
//! 命名与判定规则放在这里，才可以在 Windows/Linux 上回归虚拟屏身份逻辑。
//!
//! @author kongweiguang

/// NNDesk `CGVirtualDisplay` 描述的 EDID 厂商号。
///
/// 与 `nndesk-infrastructure` 创建虚拟屏时写入的 `MAC_VIRTUAL_DISPLAY_VENDOR_ID` 必须严格一致：
/// 采集端只凭它识别“本应用创建的虚拟屏”，其它外接屏与内建屏保持物理身份。媒体层不能依赖
/// infrastructure（依赖方向相反），因此这里保留同值常量而不是跨层引用。
pub const MAC_VIRTUAL_DISPLAY_VENDOR_ID: u32 = 0x4E4E;

/// macOS 虚拟屏设备身份前缀，必须与驱动句柄令牌 `slot={slot};device=cgdisplay:{id}` 完全一致。
pub const MAC_DISPLAY_DEVICE_PREFIX: &str = "cgdisplay:";

/// 仅按驱动厂商标识判定虚拟屏，避免把普通外接屏或内建屏标成虚拟屏而破坏物理屏呈现。
pub const fn is_mac_virtual_display(vendor_id: u32) -> bool {
    vendor_id == MAC_VIRTUAL_DISPLAY_VENDOR_ID
}

/// 生成采集端对外公布的显示器名称。
///
/// 虚拟屏用真实 `CGDirectDisplayID` 作为身份（与驱动句柄令牌同源，保证精确匹配），
/// 物理屏原样保留系统名称，确保普通屏的界面呈现与历史行为完全一致。
pub fn mac_display_name(cg_display_id: u32, is_virtual: bool, system_name: &str) -> String {
    if is_virtual {
        format!("{MAC_DISPLAY_DEVICE_PREFIX}{cg_display_id}")
    } else {
        system_name.to_owned()
    }
}

/// 把虚拟屏身份名反解回 `CGDirectDisplayID`。
///
/// 只接受规范化十进制，拒绝 `cgdisplay:virtual:{id}` 这类复合令牌或带前导零的写法，
/// 也拒绝 `0`（CoreGraphics 用 0 表示无效/创建失败），避免身份匹配退化成“包含某个数字即可”的模糊匹配。
pub fn parse_mac_virtual_display_name(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix(MAC_DISPLAY_DEVICE_PREFIX)?;
    let id = suffix.parse::<u32>().ok()?;
    (id != 0 && id.to_string() == suffix).then_some(id)
}
