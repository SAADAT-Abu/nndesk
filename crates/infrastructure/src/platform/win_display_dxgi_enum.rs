//! Windows DXGI 双遍活跃显示输出枚举与虚拟显示器判定子模块。
//!
//! 设计约束：与 `nndesk-media::capture::win_dxgi_enum` 口径 100% 一致（Pass 0 硬件适配器、
//! Pass 1 软件虚拟屏适配器，并过滤非活跃子监视器），确保 `display_id` 与抓屏端严格 1:1 对齐。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{collections::HashMap, mem::size_of};

use nndesk_domain::{
    DISPLAY_MONITOR_ACTIVE_FLAG, DxgiRawOutputMeta, classify_virtual_driver,
    select_two_pass_dxgi_device_names,
};
use windows::{
    Win32::Graphics::{
        Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
            IDXGIFactory1, IDXGIOutput,
        },
        Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW},
    },
    core::PCWSTR,
};

use crate::{
    error::InfraError,
    platform::{
        virtual_display::DisplayAdapterInfo,
        virtual_display_win::{enumerate_host_display_adapters, utf16_null_terminated},
    },
};

/// 综合对照 DXGI 适配器描述、GDI 适配器表与 `0..16` 活跃子监视器条目，精确判断输出是否属于虚拟显示器。
fn inspect_dxgi_output_is_virtual(
    device_key: &str,
    device_name_wide: &[u16],
    adapter_desc: &str,
    gdi_adapters: &HashMap<String, DisplayAdapterInfo>,
) -> bool {
    if classify_virtual_driver(adapter_desc, "").is_some() {
        return true;
    }
    if let Some(meta) = gdi_adapters.get(device_key)
        && (meta.detected_virtual_driver.is_some()
            || classify_virtual_driver(&meta.device_string, &meta.device_id).is_some())
    {
        return true;
    }

    for mon_idx in 0..16u32 {
        let mut monitor_dev = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: `device_name_wide` 来自 `DXGI_OUTPUT_DESC::DeviceName`（以 NUL 结尾的固定宽字符数组）。
        let ok = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(device_name_wide.as_ptr()),
                mon_idx,
                &mut monitor_dev,
                0,
            )
            .as_bool()
        };
        if !ok {
            break;
        }
        if (monitor_dev.StateFlags.0 & DISPLAY_MONITOR_ACTIVE_FLAG) != 0 {
            let mon_str = utf16_null_terminated(&monitor_dev.DeviceString);
            let mon_id = utf16_null_terminated(&monitor_dev.DeviceID);
            return classify_virtual_driver(&mon_str, &mon_id).is_some();
        }
    }
    false
}

/// 按与 `win_dxgi_enum` 完全一致的双遍枚举规则返回活跃显示输出 `(DeviceName, is_virtual)` 列表。
pub(crate) fn enumerate_dxgi_active_devices() -> Result<Vec<(String, bool)>, InfraError> {
    let gdi_adapters: HashMap<String, DisplayAdapterInfo> = enumerate_host_display_adapters()
        .unwrap_or_default()
        .into_iter()
        .filter(|item| !item.device_name.is_empty())
        .map(|item| (item.device_name.to_ascii_lowercase(), item))
        .collect();
    let mut raw_outputs = Vec::new();
    let mut virtual_map: HashMap<String, bool> = HashMap::new();

    // SAFETY: 只读枚举 DXGI 适配器与已附着桌面的输出设备元数据。
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|err| InfraError::SystemControl {
                action: "display_mode_switch",
                reason: format!("CreateDXGIFactory1 failed: {err}"),
            })?;
        let mut adapter_index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => {
                    return Err(InfraError::SystemControl {
                        action: "display_mode_switch",
                        reason: format!("EnumAdapters1 failed: {err}"),
                    });
                }
            };
            let adesc = adapter
                .GetDesc1()
                .map_err(|err| InfraError::SystemControl {
                    action: "display_mode_switch",
                    reason: format!("IDXGIAdapter1::GetDesc1 failed: {err}"),
                })?;
            let is_software = (adesc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            let adapter_desc = utf16_null_terminated(&adesc.Description);

            let mut output_index = 0u32;
            loop {
                let output: IDXGIOutput = match adapter.EnumOutputs(output_index) {
                    Ok(o) => o,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => {
                        return Err(InfraError::SystemControl {
                            action: "display_mode_switch",
                            reason: format!("EnumOutputs failed: {err}"),
                        });
                    }
                };
                if let Ok(odesc) = output.GetDesc()
                    && odesc.AttachedToDesktop.as_bool()
                {
                    let device_name = utf16_null_terminated(&odesc.DeviceName);
                    let key = device_name.to_ascii_lowercase();
                    let is_virtual_output = inspect_dxgi_output_is_virtual(
                        &key,
                        &odesc.DeviceName,
                        &adapter_desc,
                        &gdi_adapters,
                    );
                    virtual_map.entry(key).or_insert(is_virtual_output);
                    raw_outputs.push(DxgiRawOutputMeta {
                        device_name,
                        vendor_id: adesc.VendorId,
                        device_id: adesc.DeviceId,
                        adapter_flags: adesc.Flags,
                        adapter_desc: adapter_desc.clone(),
                        is_software_adapter: is_software,
                        is_virtual_output,
                    });
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
    }

    let names = select_two_pass_dxgi_device_names(&raw_outputs);
    if names.is_empty() {
        return Err(InfraError::SystemControl {
            action: "display_mode_switch",
            reason: "DXGI did not enumerate any display output attached to the desktop".to_owned(),
        });
    }
    Ok(names
        .into_iter()
        .map(|name| {
            let is_virtual = virtual_map
                .get(&name.to_ascii_lowercase())
                .copied()
                .unwrap_or(false);
            (name, is_virtual)
        })
        .collect())
}
