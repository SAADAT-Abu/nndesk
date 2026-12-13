//! MttVDD（Virtual-Display-Driver）独显 LUID 探测、`vdd_settings.xml` 生成与命名管道握手实现。
//!
//! 设计原则与约束：
//! - 自动探测被控端主硬件编码独显（NVIDIA / AMD / Intel 独立显卡优先，按专用显存排序），将显卡友好名称与
//!   `AdapterLuid` 同步写入 `vdd_settings.xml`，确保 IddCx 交换链与硬编器落在同一物理 GPU，消除跨卡拷贝与黑屏；
//! - 通过 `\\.\pipe\MttVirtualDisplayPipe` 发送实时控制指令（`SETGPU` / `SETCOUNT` / `RELOAD`）动态增减虚拟屏；
//! - 若遇到 `ERROR_ACCESS_DENIED (5)`，如实转换为结构化提权诊断，绝不吞错返回假成功。
//!
//! @author kongweiguang

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{error::InfraError, storage::atomic::atomic_write_file};

/// MttVDD（MikeTheTech / VirtualDrivers）实时控制命名管道路径（Windows NPFS 大小写不敏感）。
pub const MTT_VDD_PIPE_PATH: &str = r"\\.\pipe\MttVirtualDisplayPipe";

/// MttVDD 默认持久化 XML 配置文件路径。
pub const MTT_VDD_DEFAULT_XML_PATH: &str = r"C:\VirtualDisplayDriver\vdd_settings.xml";

/// 被控端主硬件编码 GPU 绑定元数据，供 `vdd_settings.xml` 与 `SETGPU` 锁定同一独显 LUID。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HardwareEncodeGpuBinding {
    /// DXGI 适配器友好名称（如 `NVIDIA GeForce RTX 5080`）。
    pub friendly_name: String,
    /// DXGI 适配器 LUID 高 32 位。
    pub luid_high: i32,
    /// DXGI 适配器 LUID 低 32 位。
    pub luid_low: u32,
    /// 专用显存字节数（用于区分独显与核显）。
    pub dedicated_vram_bytes: u64,
}

impl HardwareEncodeGpuBinding {
    /// 格式化为可读 `High:Low` 十六进制 LUID 标识串，写入 `vdd_settings.xml` 供驱动与诊断核验。
    pub fn format_luid(&self) -> String {
        format!("{:08x}:{:08x}", self.luid_high as u32, self.luid_low)
    }
}

/// MttVDD 管道或配置文件交互错误细分，供上层映射结构化 UI 引导。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MttVddOpError {
    /// 当前桌面进程缺少访问驱动管道或配置目录的管理员/服务权限（`ERROR_ACCESS_DENIED`）。
    ElevationRequired(String),
    /// MttVDD 驱动管道未就绪或未安装。
    PipeUnavailable(String),
    /// 管道读写或 XML 落盘 I/O 失败。
    IoFailure(String),
}

impl MttVddOpError {
    /// 转换为基础设施层统一错误类型，保留权限不足语义以便 UI 弹出提权/服务启动引导。
    pub fn into_infra_error(self) -> InfraError {
        match self {
            Self::ElevationRequired(reason) => InfraError::PermissionDenied {
                action: "virtual_display_idd",
                reason,
            },
            Self::PipeUnavailable(reason) | Self::IoFailure(reason) => {
                InfraError::VirtualDisplay { reason }
            }
        }
    }
}

/// 从候选 GPU 列表中挑选最适合绑定虚拟显示器的主硬件编码 GPU（纯函数，便于单测验证多卡排序）。
///
/// 选择策略：
/// - 过滤掉软件光栅化适配器与已知虚拟显示适配器名称；
/// - 优先选择具备独立显存（`dedicated_vram_bytes >= 512 MiB`）的独显（NVIDIA / AMD / Intel Arc）；
/// - 按专用显存降序排列，保证在“核显 + 独显”双显卡主机上 100% 锁定硬编独显 LUID。
pub fn select_preferred_encode_gpu(
    candidates: &[HardwareEncodeGpuBinding],
) -> Option<HardwareEncodeGpuBinding> {
    const DISCRETE_VRAM_THRESHOLD: u64 = 512 * 1024 * 1024;
    candidates
        .iter()
        .filter(|gpu| {
            let lower = gpu.friendly_name.to_ascii_lowercase();
            !lower.is_empty()
                && !lower.contains("microsoft basic render")
                && !lower.contains("virtual display")
                && !lower.contains("iddsample")
                && !lower.contains("parsec")
                && !lower.contains("gameviewer")
                && !lower.contains("todesk")
                && !lower.contains("oray")
                && !lower.contains("spacedesk")
                && !lower.contains("amyuni")
        })
        .max_by_key(|gpu| {
            let is_discrete = u8::from(gpu.dedicated_vram_bytes >= DISCRETE_VRAM_THRESHOLD);
            let vendor_rank = {
                let lower = gpu.friendly_name.to_ascii_lowercase();
                if lower.contains("nvidia") || lower.contains("geforce") || lower.contains("rtx") {
                    3u8
                } else if lower.contains("radeon") || lower.contains("amd") {
                    2u8
                } else if lower.contains("arc") || lower.contains("intel") {
                    1u8
                } else {
                    0u8
                }
            };
            (is_discrete, gpu.dedicated_vram_bytes, vendor_rank)
        })
        .cloned()
}

/// 通过 DXGI 枚举本机物理显卡并选出主硬件编码 GPU（及其精确 LUID）；非 Windows 返回 `None`。
#[cfg(windows)]
pub fn probe_primary_hardware_encode_gpu() -> Option<HardwareEncodeGpuBinding> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
        IDXGIFactory1,
    };

    let mut gpus = Vec::new();
    // SAFETY: 只读枚举 DXGI 硬件适配器描述符与 LUID，不创建 D3D 设备、不产生任何显示副作用。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut idx = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(idx) {
                Ok(item) => item,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = adapter.GetDesc1() {
                let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
                if !is_software {
                    let end = desc
                        .Description
                        .iter()
                        .position(|&ch| ch == 0)
                        .unwrap_or(desc.Description.len());
                    let friendly_name = String::from_utf16_lossy(&desc.Description[..end])
                        .trim()
                        .to_owned();
                    gpus.push(HardwareEncodeGpuBinding {
                        friendly_name,
                        luid_high: desc.AdapterLuid.HighPart,
                        luid_low: desc.AdapterLuid.LowPart,
                        dedicated_vram_bytes: desc.DedicatedVideoMemory as u64,
                    });
                }
            }
            idx += 1;
        }
    }
    select_preferred_encode_gpu(&gpus)
}

/// 非 Windows 平台无 DXGI 独显 LUID 探测，返回 `None`。
#[cfg(not(windows))]
pub fn probe_primary_hardware_encode_gpu() -> Option<HardwareEncodeGpuBinding> {
    None
}

/// 生成绑定目标 GPU 友好名称、LUID、虚拟屏数量与高刷分辨率表的标准 `vdd_settings.xml` 文本。
///
/// 设计原因与约束：
/// - 同时内置主流 16:9 / 16:10 / 21:9 分辨率及 60/90/120/144Hz 刷新率，并把本次客户端请求的自定义尺寸并入，
///   保证后续 `ChangeDisplaySettingsExW(dwFlags=0)` 切换临时分辨率或高刷时驱动已暴露精确模式；
/// - 严格执行 XML 实体转义，杜绝显卡名含 `&`（如 `Radeon(TM) R7 & R9`）破坏配置文件。
pub fn render_mtt_vdd_settings_xml(
    monitor_count: u8,
    gpu: Option<&HardwareEncodeGpuBinding>,
    requested_mode: Option<(u32, u32, u16)>,
) -> String {
    let gpu_name = gpu
        .map(|g| escape_xml_text(&g.friendly_name))
        .unwrap_or_else(|| "default".to_owned());
    let gpu_luid = gpu
        .map(HardwareEncodeGpuBinding::format_luid)
        .unwrap_or_else(|| "00000000:00000000".to_owned());

    let mut base_modes: Vec<(u32, u32, u16)> = vec![
        (1920, 1080, 60),
        (1920, 1080, 120),
        (1920, 1080, 144),
        (2560, 1440, 60),
        (2560, 1440, 90),
        (2560, 1440, 120),
        (2560, 1440, 144),
        (2560, 1600, 60),
        (2560, 1600, 120),
        (3840, 2160, 60),
        (3840, 2160, 120),
        (3840, 2160, 144),
    ];
    if let Some((w, h, hz)) = requested_mode
        && w >= 640
        && h >= 480
    {
        let hz = hz.clamp(30, 240);
        // 将客户端请求分辨率置顶到 `<resolutions>` 首项，让 MttVDD 热重载挂起新屏时默认即命中目标分辨率；
        // 若请求刷新率非 60Hz，同时紧随其后提供同分辨率 60Hz 兜底，避免无独显主机拒绝高刷时整档回落到 1920x1080。
        base_modes.retain(|&m| m != (w, h, hz));
        base_modes.insert(0, (w, h, hz));
        if hz != 60 && !base_modes.contains(&(w, h, 60)) {
            base_modes.insert(1, (w, h, 60));
        }
    }

    let mut resolutions_xml = String::new();
    for (w, h, hz) in base_modes {
        resolutions_xml.push_str(&format!(
            "    <resolution>\n      <width>{w}</width>\n      <height>{h}</height>\n      <refresh_rate>{hz}</refresh_rate>\n    </resolution>\n"
        ));
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<vdd_settings>\n\
  <monitors>\n\
    <count>{monitor_count}</count>\n\
  </monitors>\n\
  <gpu>\n\
    <friendlyname>{gpu_name}</friendlyname>\n\
    <luid>{gpu_luid}</luid>\n\
  </gpu>\n\
  <global>\n\
    <g_refresh_rate>60</g_refresh_rate>\n\
    <g_refresh_rate>90</g_refresh_rate>\n\
    <g_refresh_rate>120</g_refresh_rate>\n\
    <g_refresh_rate>144</g_refresh_rate>\n\
  </global>\n\
  <resolutions>\n\
{resolutions_xml}  </resolutions>\n\
  <options>\n\
    <CustomEdid>false</CustomEdid>\n\
    <HardwareCursor>true</HardwareCursor>\n\
    <SDR10bit>true</SDR10bit>\n\
    <HDRPlus>false</HDRPlus>\n\
  </options>\n\
</vdd_settings>\n"
    )
}

/// 将生成的 `vdd_settings.xml` 原子写入指定路径；若权限被拒（非管理员写 `C:\VirtualDisplayDriver`），返回 `ElevationRequired`。
pub fn write_mtt_vdd_settings_xml(
    xml_path: &Path,
    monitor_count: u8,
    gpu: Option<&HardwareEncodeGpuBinding>,
    requested_mode: Option<(u32, u32, u16)>,
) -> Result<(), MttVddOpError> {
    let xml = render_mtt_vdd_settings_xml(monitor_count, gpu, requested_mode);
    atomic_write_file(xml_path, xml.as_bytes()).map_err(|err| match err {
        InfraError::StorageIo { ref source, .. }
            if source.kind() == std::io::ErrorKind::PermissionDenied
                || source.raw_os_error() == Some(5) =>
        {
            MttVddOpError::ElevationRequired(format!(
                "写入 MttVDD 配置文件 {} 被拒绝访问（ERROR_ACCESS_DENIED）：请以管理员权限运行或启动 NNDesk 系统服务",
                xml_path.display()
            ))
        }
        other => MttVddOpError::IoFailure(format!(
            "写入 MttVDD 配置文件 {} 失败：{other}",
            xml_path.display()
        )),
    })
}

/// 构造发往 `\\.\pipe\MttVirtualDisplayPipe` 的标准控制命令序列（对齐 `MttVDD 26.12.3` `Driver.cpp` 协议）。
///
/// 协议约束（源自 `VirtualDrivers/Virtual-Display-Driver@26.12.3` `Driver.cpp`）：
/// - `SETGPU "<friendly_name>"`：驱动对 `buffer + 7` 执行 `substr(1, size - 2)` 剥离首尾双引号；
/// - `SETDISPLAYCOUNT <count>`：驱动以 `swscanf_s(buffer + 15, L"%d", ...)` 解析屏幕数量；
/// - `RELOAD_DRIVER`：触发 `ReloadDriver(hPipe)` 重新读取 `vdd_settings.xml` 并热重载显示适配器。
pub fn build_mtt_pipe_commands(
    monitor_count: u8,
    gpu: Option<&HardwareEncodeGpuBinding>,
) -> Vec<String> {
    let mut cmds = Vec::with_capacity(3);
    if let Some(binding) = gpu
        && !binding.friendly_name.is_empty()
    {
        cmds.push(format!("SETGPU \"{}\"", binding.friendly_name));
    }
    cmds.push(format!("SETDISPLAYCOUNT {monitor_count}"));
    cmds.push("RELOAD_DRIVER".to_owned());
    cmds
}

/// 通过 Windows 命名管道 `\\.\pipe\MttVirtualDisplayPipe` 发送实时控制命令。
#[cfg(windows)]
pub fn send_mtt_pipe_commands(pipe_path: &str, commands: &[String]) -> Result<(), MttVddOpError> {
    use std::ptr;

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GetLastError,
        HANDLE, INVALID_HANDLE_VALUE,
    };

    const GENERIC_READ_WRITE: u32 = 0x8000_0000 | 0x4000_0000;
    const GENERIC_WRITE_ONLY: u32 = 0x4000_0000;
    const OPEN_EXISTING_DISP: u32 = 3;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attrs: *const core::ffi::c_void,
            creation_disposition: u32,
            flags_and_attrs: u32,
            template_file: isize,
        ) -> isize;
        fn WaitNamedPipeW(named_pipe_name: *const u16, timeout_ms: u32) -> i32;
        fn WriteFile(
            file: isize,
            buffer: *const u8,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn FlushFileBuffers(file: isize) -> i32;
    }

    let wide_pipe: Vec<u16> = pipe_path.encode_utf16().chain(std::iter::once(0)).collect();

    for cmd in commands {
        // SAFETY: `wide_pipe` 为合法 NUL 结尾宽字符串，尝试读写或只写打开 MttVDD 命名管道。
        let mut raw_handle = unsafe {
            CreateFileW(
                wide_pipe.as_ptr(),
                GENERIC_READ_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING_DISP,
                0,
                0,
            )
        };
        if raw_handle == INVALID_HANDLE_VALUE.0 as isize {
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY {
                // SAFETY: 管道瞬时繁忙时有界等待最多 400ms 后重试一次。
                let _ = unsafe { WaitNamedPipeW(wide_pipe.as_ptr(), 400) };
                raw_handle = unsafe {
                    CreateFileW(
                        wide_pipe.as_ptr(),
                        GENERIC_WRITE_ONLY,
                        0,
                        ptr::null(),
                        OPEN_EXISTING_DISP,
                        0,
                        0,
                    )
                };
            } else if err == ERROR_ACCESS_DENIED {
                raw_handle = unsafe {
                    CreateFileW(
                        wide_pipe.as_ptr(),
                        GENERIC_WRITE_ONLY,
                        0,
                        ptr::null(),
                        OPEN_EXISTING_DISP,
                        0,
                        0,
                    )
                };
            }
        }

        if raw_handle == INVALID_HANDLE_VALUE.0 as isize {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                return Err(MttVddOpError::ElevationRequired(format!(
                    "连接 MttVDD 控制管道 {pipe_path} 被拒绝访问（ERROR_ACCESS_DENIED）：请以管理员提权或启动 NNDesk 系统服务"
                )));
            }
            if err == ERROR_FILE_NOT_FOUND {
                return Err(MttVddOpError::PipeUnavailable(format!(
                    "未检测到 MttVDD 驱动管道 {pipe_path}（驱动未安装或未启动）"
                )));
            }
            return Err(MttVddOpError::PipeUnavailable(format!(
                "打开 MttVDD 控制管道 {pipe_path} 失败（Win32 错误码 {}）",
                err.0
            )));
        }

        // MttVDD 26.12.3 HandleClient 以 `buffer[bytesRead / sizeof(wchar_t)] = L'\0'` 封端，
        // 严禁附加 `\n` 或尾部 NUL，否则 `SETGPU` 的 `substr(1, size - 2)` 会截断显卡名末尾字符。
        let payload_utf16: Vec<u16> = cmd.encode_utf16().collect();
        let byte_len = (payload_utf16.len() * std::mem::size_of::<u16>()) as u32;
        let mut written = 0u32;
        // SAFETY: `raw_handle` 为有效管道句柄，写入完整 UTF-16LE 命令帧后立即刷新并关闭句柄。
        let ok = unsafe {
            let res = WriteFile(
                raw_handle,
                payload_utf16.as_ptr().cast::<u8>(),
                byte_len,
                &mut written,
                ptr::null_mut(),
            );
            let _ = FlushFileBuffers(raw_handle);
            let _ = CloseHandle(HANDLE(raw_handle as *mut core::ffi::c_void));
            res
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(MttVddOpError::IoFailure(format!(
                "向 MttVDD 管道写入指令 `{cmd}` 失败（Win32 错误码 {}）",
                err.0
            )));
        }
    }
    Ok(())
}

/// 非 Windows 平台不支持 MttVDD 命名管道通信。
#[cfg(not(windows))]
pub fn send_mtt_pipe_commands(_pipe_path: &str, _commands: &[String]) -> Result<(), MttVddOpError> {
    Err(MttVddOpError::PipeUnavailable(
        "当前非 Windows 平台，不支持 MttVDD 命名管道控制".to_owned(),
    ))
}

/// 转义 XML 文本节点中的 5 类保留字符。
fn escape_xml_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}
