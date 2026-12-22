//! Windows MttVDD 驱动签名证书信任与 Root 枚举 PnP 设备节点（`SetupAPI` + `newdev.dll` + `crypt32.dll`）运维实现。
//!
//! 设计原因与安全约束：
//! - 官方 `MttVDD 26.12.3`（`VirtualDisplayDriver-x64.Driver.Only.zip`）是 Root 枚举 UMDF IddCx 显示驱动
//!   （`ClassGUID = {4D36E968-E325-11CE-BFC1-08002BE10318}`，硬件 ID `Root\MttVDD`），仅执行
//!   `pnputil /add-driver /install` 只会将驱动包导入 DriverStore，绝不会在全新机器上创建 `Root\MttVDD` 设备节点；
//! - `MttVDD.cat` 由 SignPath Foundation Authenticode 签名（链至系统受信任的 GlobalSign Root CA），
//!   将叶级签名者证书写入 `LocalMachine\TrustedPublisher` 可避免静默/非交互安装被安全弹窗阻断，同时保留完整根证书链校验；
//! - 全程仅调用 Windows 系统原生 `crypt32.dll`、`setupapi.dll` 与 `System32\newdev.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`），
//!   不依赖第三方 `nefconw.exe`/`devcon.exe`；若驱动绑定失败则立即 `DIF_REMOVE` 回滚新建设备节点，防止残留未知设备。
//!
//! @author kongweiguang

use std::{ffi::c_void, mem::size_of, path::Path, ptr};

use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIF_REMOVE, HDEVINFO,
            SETUP_DI_GET_CLASS_DEVS_FLAGS, SP_DEVINFO_DATA, SPDRP_HARDWAREID,
            SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList, SetupDiCreateDeviceInfoW,
            SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
            SetupDiGetDeviceRegistryPropertyW, SetupDiSetDeviceRegistryPropertyW,
        },
        Foundation::{
            ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, FreeLibrary, GetLastError, HMODULE,
        },
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::{GUID, PCWSTR},
};

use crate::{error::InfraError, platform::win_power_win32::to_wide_null};

/// Windows Display 设备类 GUID：`{4D36E968-E325-11CE-BFC1-08002BE10318}`。
const GUID_DEVCLASS_DISPLAY: GUID = GUID::from_u128(0x4d36_e968_e325_11ce_bfc1_0800_2be1_0318);

/// `UpdateDriverForPlugAndPlayDevicesW` 强制安装标志（`INSTALLFLAG_FORCE`）。
const INSTALLFLAG_FORCE: u32 = 0x0000_0001;

/// `CryptQueryObject` / `CertOpenStore` 常量定义（来自 Windows SDK `wincrypt.h`）。
const CERT_QUERY_OBJECT_FILE: u32 = 1;
const CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED: u32 = 1 << 8;
const CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBEDDED: u32 = 1 << 10;
const CERT_QUERY_FORMAT_FLAG_BINARY: u32 = 1 << 1;
const CERT_STORE_PROV_SYSTEM_W: *const u8 = 10 as *const u8;
const CERT_SYSTEM_STORE_LOCAL_MACHINE: u32 = 2 << 16;
const CERT_STORE_OPEN_EXISTING_FLAG: u32 = 0x0000_4000;
const CERT_STORE_ADD_REPLACE_EXISTING: u32 = 3;
const X509_ASN_ENCODING: u32 = 0x0000_0001;
const PKCS_7_ASN_ENCODING: u32 = 0x0001_0000;
const CMSG_SIGNER_CERT_INFO_PARAM: u32 = 7;

/// `newdev.dll!UpdateDriverForPlugAndPlayDevicesW` Win32 ABI 函数原型。
type UpdateDriverForPlugAndPlayDevicesWFn = unsafe extern "system" fn(
    hwnd_parent: isize,
    hardware_id: *const u16,
    full_inf_path: *const u16,
    install_flags: u32,
    reboot_required: *mut i32,
) -> i32;

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptQueryObject(
        object_type: u32,
        object: *const c_void,
        expected_content_type_flags: u32,
        expected_format_type_flags: u32,
        flags: u32,
        msg_and_cert_encoding_type: *mut u32,
        content_type: *mut u32,
        format_type: *mut u32,
        cert_store: *mut *mut c_void,
        msg: *mut *mut c_void,
        context: *mut *const c_void,
    ) -> i32;
    fn CryptMsgGetParam(
        crypt_msg: *mut c_void,
        param_type: u32,
        index: u32,
        data: *mut c_void,
        data_size: *mut u32,
    ) -> i32;
    fn CryptMsgClose(crypt_msg: *mut c_void) -> i32;
    fn CertGetSubjectCertificateFromStore(
        cert_store: *mut c_void,
        cert_encoding_type: u32,
        cert_id: *const c_void,
    ) -> *const c_void;
    fn CertOpenStore(
        store_provider: *const u8,
        encoding_type: u32,
        crypt_prov: usize,
        flags: u32,
        para: *const c_void,
    ) -> *mut c_void;
    fn CertAddCertificateContextToStore(
        cert_store: *mut c_void,
        cert_context: *const c_void,
        add_disposition: u32,
        store_context: *mut *const c_void,
    ) -> i32;
    fn CertFreeCertificateContext(cert_context: *const c_void) -> i32;
    fn CertCloseStore(cert_store: *mut c_void, flags: u32) -> i32;
}

struct OwnedDevInfoSet(HDEVINFO);
impl Drop for OwnedDevInfoSet {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 SetupDi 系列 API 返回的设备信息集句柄。
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }
}

struct OwnedHModule(HMODULE);
impl Drop for OwnedHModule {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `LoadLibraryExW` 加载的系统 DLL 句柄。
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

struct OwnedCertStore(*mut c_void);
impl Drop for OwnedCertStore {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 配对释放 `CryptQueryObject` / `CertOpenStore` 返回的证书存储句柄。
            let _ = unsafe { CertCloseStore(self.0, 0) };
        }
    }
}

struct OwnedCryptMsg(*mut c_void);
impl Drop for OwnedCryptMsg {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 配对释放 `CryptQueryObject` 返回的 PKCS#7 消息句柄。
            let _ = unsafe { CryptMsgClose(self.0) };
        }
    }
}

struct OwnedCertContext(*const c_void);
impl Drop for OwnedCertContext {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 配对释放 `CertGetSubjectCertificateFromStore` 返回的证书上下文。
            let _ = unsafe { CertFreeCertificateContext(self.0) };
        }
    }
}

/// 从已签名的驱动 `.cat` 目录文件中提取叶级签名者证书，并幂等导入 `LocalMachine\TrustedPublisher`。
///
/// 安全约束：仅导入叶级发布者证书而不修改 `LocalMachine\Root`，Windows PnP 安装时仍会强制校验完整根证书链。
pub(crate) fn trust_catalog_signer_certificate(cat_path: &Path) -> Result<(), InfraError> {
    let cat_wide = to_wide_null(&cat_path.to_string_lossy());
    let mut embedded_store: *mut c_void = ptr::null_mut();
    let mut crypt_msg: *mut c_void = ptr::null_mut();

    // SAFETY: `cat_wide` 为合法 NUL 结尾宽路径，仅从目标 `.cat` 文件读取 PKCS#7 签名信息。
    let query_ok = unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            cat_wide.as_ptr().cast::<c_void>(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED | CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBEDDED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut embedded_store,
            &mut crypt_msg,
            ptr::null_mut(),
        )
    };
    if query_ok == 0 || embedded_store.is_null() || crypt_msg.is_null() {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "Failed to parse the driver catalog signature {} (Win32 error code {})",
                cat_path.display(),
                err.0
            ),
        });
    }
    let _store_guard = OwnedCertStore(embedded_store);
    let _msg_guard = OwnedCryptMsg(crypt_msg);

    let mut cert_info_len = 0u32;
    // SAFETY: 先查询 `CMSG_SIGNER_CERT_INFO_PARAM` 缓冲大小，再精确分配后读取不透明 `CERT_INFO`。
    let size_ok = unsafe {
        CryptMsgGetParam(
            crypt_msg,
            CMSG_SIGNER_CERT_INFO_PARAM,
            0,
            ptr::null_mut(),
            &mut cert_info_len,
        )
    };
    if size_ok == 0 || cert_info_len == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "Failed to read the driver signer certificate info length ({}, Win32 error code {})",
                cat_path.display(),
                err.0
            ),
        });
    }

    let mut cert_info_buf = vec![0u8; cert_info_len as usize];
    // SAFETY: `cert_info_buf` 大小严格匹配上一步查询的 `cert_info_len`。
    let read_ok = unsafe {
        CryptMsgGetParam(
            crypt_msg,
            CMSG_SIGNER_CERT_INFO_PARAM,
            0,
            cert_info_buf.as_mut_ptr().cast::<c_void>(),
            &mut cert_info_len,
        )
    };
    if read_ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "Failed to read the driver signer certificate info ({}, Win32 error code {})",
                cat_path.display(),
                err.0
            ),
        });
    }

    // SAFETY: 使用不透明 `CERT_INFO` 在 `.cat` 内嵌证书存储中定位精确叶级签名者证书。
    let signer_cert = unsafe {
        CertGetSubjectCertificateFromStore(
            embedded_store,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            cert_info_buf.as_ptr().cast::<c_void>(),
        )
    };
    if signer_cert.is_null() {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "No leaf signer certificate was found in driver catalog {} (Win32 error code {})",
                cat_path.display(),
                err.0
            ),
        });
    }
    let _cert_guard = OwnedCertContext(signer_cert);

    let store_name_wide = to_wide_null("TrustedPublisher");
    // SAFETY: 打开本机 `LocalMachine\TrustedPublisher` 系统证书存储以幂等登记驱动发布者证书。
    let trusted_store = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_OPEN_EXISTING_FLAG,
            store_name_wide.as_ptr().cast::<c_void>(),
        )
    };
    if trusted_store.is_null() {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "Failed to open the local TrustedPublisher certificate store (Win32 error code {})",
                err.0
            ),
        });
    }
    let _trusted_guard = OwnedCertStore(trusted_store);

    // SAFETY: 将叶级签名者证书按替换模式写入 `LocalMachine\TrustedPublisher`。
    let add_ok = unsafe {
        CertAddCertificateContextToStore(
            trusted_store,
            signer_cert,
            CERT_STORE_ADD_REPLACE_EXISTING,
            ptr::null_mut(),
        )
    };
    if add_ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "Failed to import the driver signer certificate into TrustedPublisher (Win32 error code {})",
                err.0
            ),
        });
    }
    Ok(())
}

/// 确保目标 Root 枚举虚拟显示设备节点（如 `Root\MttVDD`）存在并绑定至指定 `.inf` 驱动。
///
/// 返回 `(created_new_devnode, reboot_required)`：
/// - 若宿主机已存在对应硬件 ID 的 Display 设备节点，则直接就地更新绑定；
/// - 若不存在，则通过 `SetupDiCreateDeviceInfoW` + `DIF_REGISTERDEVICE` 创建 `ROOT\MTTVDD\0000` 并调用
///   `newdev.dll!UpdateDriverForPlugAndPlayDevicesW` 绑定；若绑定失败则立即 `DIF_REMOVE` 回滚新建节点。
pub(crate) fn ensure_root_vdd_device_installed(
    inf_path: &Path,
    hardware_id: &str,
) -> Result<(bool, bool), InfraError> {
    let already_present = has_display_device_with_hwid(hardware_id)?;
    if already_present {
        let reboot_required = update_driver_for_hardware_id(hardware_id, inf_path)?;
        return Ok((false, reboot_required));
    }

    // SAFETY: 创建针对 Display 设备类的空设备信息集用于注册新的 Root 枚举设备节点。
    let dev_info = unsafe { SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_DISPLAY), None) }
        .map_err(|err| InfraError::VirtualDisplay {
            reason: format!("Failed to create the Display device info set: {err}"),
        })?;
    let dev_info = OwnedDevInfoSet(dev_info);

    let device_node_name = to_wide_null(device_node_prefix_from_hwid(hardware_id));
    let mut dev_data = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: 使用 `DICD_GENERATE_ID` 生成规范的 `ROOT\<PREFIX>\0000` 实例 ID。
    unsafe {
        SetupDiCreateDeviceInfoW(
            dev_info.0,
            PCWSTR(device_node_name.as_ptr()),
            &GUID_DEVCLASS_DISPLAY,
            PCWSTR::null(),
            None,
            DICD_GENERATE_ID,
            Some(&mut dev_data),
        )
    }
    .map_err(|err| InfraError::VirtualDisplay {
        reason: format!("Failed to create the virtual display device node ({hardware_id}): {err}"),
    })?;

    let hwid_multi_sz = encode_utf16_multi_sz(hardware_id);
    // SAFETY: 将 `REG_MULTI_SZ` 格式的硬件 ID（双 NUL 结尾 UTF-16LE）写入新建设备节点。
    unsafe {
        SetupDiSetDeviceRegistryPropertyW(
            dev_info.0,
            &mut dev_data,
            SPDRP_HARDWAREID,
            Some(&hwid_multi_sz),
        )
    }
    .map_err(|err| InfraError::VirtualDisplay {
        reason: format!(
            "Failed to write the virtual display device hardware ID ({hardware_id}): {err}"
        ),
    })?;

    // SAFETY: 向 PnP 管理器正式注册设备节点。
    unsafe { SetupDiCallClassInstaller(DIF_REGISTERDEVICE, dev_info.0, Some(&dev_data)) }.map_err(
        |err| InfraError::VirtualDisplay {
            reason: format!(
                "Failed to register the virtual display device node with Windows PnP: {err}"
            ),
        },
    )?;

    match update_driver_for_hardware_id(hardware_id, inf_path) {
        Ok(reboot_required) => Ok((true, reboot_required)),
        Err(err) => {
            // SAFETY: 驱动绑定失败时立即回滚刚创建的设备节点，防止在设备管理器留下“未知设备”。
            let _ = unsafe { SetupDiCallClassInstaller(DIF_REMOVE, dev_info.0, Some(&dev_data)) };
            Err(err)
        }
    }
}

/// 枚举并移除所有匹配指定硬件 ID（如 `Root\MttVDD`）的 Display 设备节点，返回实际移除的节点数量。
pub(crate) fn remove_root_vdd_devices(hardware_id: &str) -> Result<usize, InfraError> {
    // SAFETY: 枚举所有 Display 类设备（含已停用/非活跃状态），确保卸载彻底清理。
    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_DISPLAY),
            PCWSTR::null(),
            None,
            SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
        )
    }
    .map_err(|err| InfraError::VirtualDisplay {
        reason: format!("Failed to enumerate the Display device class: {err}"),
    })?;
    let dev_info = OwnedDevInfoSet(dev_info);

    let mut removed = 0usize;
    let mut index = 0u32;
    loop {
        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: 按索引遍历设备信息集，遇到 `ERROR_NO_MORE_ITEMS` 结束枚举。
        if unsafe { SetupDiEnumDeviceInfo(dev_info.0, index, &mut dev_data) }.is_err() {
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_ITEMS {
                break;
            }
            break;
        }
        index = index.saturating_add(1);

        if device_has_matching_hwid(dev_info.0, &dev_data, hardware_id) {
            // SAFETY: 精确移除硬件 ID 匹配的 NNDesk 托管 MttVDD 设备节点。
            unsafe { SetupDiCallClassInstaller(DIF_REMOVE, dev_info.0, Some(&dev_data)) }.map_err(
                |err| InfraError::VirtualDisplay {
                    reason: format!(
                        "Failed to remove the virtual display device node ({hardware_id}): {err}"
                    ),
                },
            )?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// 探测本机 Display 类中是否已存在指定硬件 ID 的设备节点。
fn has_display_device_with_hwid(hardware_id: &str) -> Result<bool, InfraError> {
    // SAFETY: 只读枚举本机 Display 类设备，检查是否存在目标硬件 ID 节点以实现幂等安装。
    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_DISPLAY),
            PCWSTR::null(),
            None,
            SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
        )
    }
    .map_err(|err| InfraError::VirtualDisplay {
        reason: format!("Failed to enumerate the local Display device nodes: {err}"),
    })?;
    let dev_info = OwnedDevInfoSet(dev_info);

    let mut index = 0u32;
    loop {
        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: 逐项遍历 Display 设备并匹配硬件 ID。
        if unsafe { SetupDiEnumDeviceInfo(dev_info.0, index, &mut dev_data) }.is_err() {
            break;
        }
        index = index.saturating_add(1);
        if device_has_matching_hwid(dev_info.0, &dev_data, hardware_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 读取设备节点的 `SPDRP_HARDWAREID` 多字符串属性，判断是否包含目标硬件 ID（大小写不敏感）。
fn device_has_matching_hwid(
    dev_info: HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    target_hwid: &str,
) -> bool {
    let mut required_bytes = 0u32;
    // SAFETY: 首次调用仅查询 `SPDRP_HARDWAREID` 缓冲字节数。
    let _ = unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            dev_data,
            SPDRP_HARDWAREID,
            None,
            None,
            Some(&mut required_bytes),
        )
    };
    if required_bytes < 2 {
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER || required_bytes < 2 {
            return false;
        }
    }

    let mut buf = vec![0u8; required_bytes as usize];
    // SAFETY: `buf` 按精确查询字节数分配，读取 UTF-16LE `REG_MULTI_SZ` 硬件 ID 列表。
    if unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            dev_data,
            SPDRP_HARDWAREID,
            None,
            Some(&mut buf),
            Some(&mut required_bytes),
        )
    }
    .is_err()
    {
        return false;
    }

    let units: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    units
        .split(|&ch| ch == 0)
        .filter(|slice| !slice.is_empty())
        .any(|slice| String::from_utf16_lossy(slice).eq_ignore_ascii_case(target_hwid))
}

/// 通过 `System32\newdev.dll!UpdateDriverForPlugAndPlayDevicesW` 将指定 `.inf` 驱动绑定至目标硬件 ID 设备。
fn update_driver_for_hardware_id(hardware_id: &str, inf_path: &Path) -> Result<bool, InfraError> {
    let dll_wide = to_wide_null("newdev.dll");
    // SAFETY: 严格使用 `LOAD_LIBRARY_SEARCH_SYSTEM32` 仅从 System32 加载官方 `newdev.dll`，防止 DLL 劫持。
    let module = unsafe {
        LoadLibraryExW(
            PCWSTR(dll_wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
    .map_err(|err| InfraError::VirtualDisplay {
        reason: format!("Failed to load the system newdev.dll: {err}"),
    })?;
    let _lib_guard = OwnedHModule(module);

    // SAFETY: 查询 `newdev.dll` 导出的 `UpdateDriverForPlugAndPlayDevicesW` 函数地址。
    let proc_addr = unsafe {
        GetProcAddress(
            module,
            windows::core::s!("UpdateDriverForPlugAndPlayDevicesW"),
        )
    }
    .ok_or_else(|| InfraError::VirtualDisplay {
        reason: "The system newdev.dll is missing the UpdateDriverForPlugAndPlayDevicesW export"
            .to_owned(),
    })?;
    // SAFETY: Win32 ABI 签名为 `BOOL WINAPI UpdateDriverForPlugAndPlayDevicesW(HWND, LPCWSTR, LPCWSTR, DWORD, PBOOL)`。
    let update_driver: UpdateDriverForPlugAndPlayDevicesWFn =
        unsafe { std::mem::transmute::<_, UpdateDriverForPlugAndPlayDevicesWFn>(proc_addr) };

    let hwid_wide = to_wide_null(hardware_id);
    let inf_wide = to_wide_null(&inf_path.to_string_lossy());
    let mut reboot_required: i32 = 0;

    // SAFETY: 所有宽字符串缓冲有效且以 NUL 结尾，`reboot_required` 为可写指针。
    let ok = unsafe {
        update_driver(
            0,
            hwid_wide.as_ptr(),
            inf_wide.as_ptr(),
            INSTALLFLAG_FORCE,
            &mut reboot_required,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "Binding virtual display driver {} to {} failed (Win32 error code {})",
                inf_path.display(),
                hardware_id,
                err.0
            ),
        });
    }
    Ok(reboot_required != 0)
}

/// 从 `Root\MttVDD` 提取用于 `SetupDiCreateDeviceInfoW` 的节点前缀（`MttVDD`）。
fn device_node_prefix_from_hwid(hardware_id: &str) -> &str {
    hardware_id
        .split('\\')
        .next_back()
        .filter(|part| !part.is_empty())
        .unwrap_or("MttVDD")
}

/// 将单个硬件 ID 编码为 `REG_MULTI_SZ` 所需的双 NUL 结尾 UTF-16LE 字节缓冲。
fn encode_utf16_multi_sz(value: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((value.len() + 2) * 2);
    for unit in value.encode_utf16().chain([0u16, 0u16]) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}
