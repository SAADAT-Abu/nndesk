//! Windows 息屏主动唤醒、活动输入桌面线程附着与 DXGI 采集可恢复错误判定模块。
//!
//! 设计原因与约束：
//! - **线程局部桌面跟随**：Win32 `SetThreadDesktop` 严格作用于当前调用线程，且要求线程未创建窗口或钩子；
//!   因此必须由专用采集 OS 线程（`nndesk-host-vram` / `nndesk-host-media`）亲自在初始化与重建时调用
//!   `sync_current_thread_to_input_desktop()`，彻底替代在随机 Tokio 线程池中无效切桌面的做法；
//! - **主动唤醒不干扰用户**：息屏状态下先通过 `SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)`
//!   通知电源管理器，再向当前输入桌面注入零位移相对鼠标脉冲 `SendInput(MOUSEEVENTF_MOVE, 0, 0)` 点亮 DPMS / Modern Standby
//!   显示器与 DWM 合成器，既不移动光标也不触发按键；
//! - **零 `Cargo.lock` 漂移**：沿用 `win_sendinput.rs` 同款轻量 `extern "system"` 声明，不额外新增 crate 依赖。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

/// Win32 `E_ACCESSDENIED` (`0x80070005`)：常见于锁屏安全桌面、UAC 或显示器刚熄屏 DWM 暂停合成。
pub const HRESULT_E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
/// Win32 `DXGI_ERROR_ACCESS_LOST` (`0x887A0026`)：桌面切换、模式变化或锁屏/解锁导致的复制句柄失效。
pub const HRESULT_DXGI_ERROR_ACCESS_LOST: i32 = 0x887A_0026_u32 as i32;
/// Win32 `DXGI_ERROR_INVALID_CALL` (`0x887A0001`)：切屏或桌面切换瞬间的短暂句柄状态错位。
pub const HRESULT_DXGI_ERROR_INVALID_CALL: i32 = 0x887A_0001_u32 as i32;
/// Win32 `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` (`0x887A0022`)：输出处于低功耗或复制会话暂不可用。
pub const HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: i32 = 0x887A_0022_u32 as i32;
/// Win32 `DXGI_ERROR_UNSUPPORTED` (`0x887A0004`)：显示器刚唤醒或过渡桌面（如全屏切换/息屏恢复）瞬时不支持复制。
pub const HRESULT_DXGI_ERROR_UNSUPPORTED: i32 = 0x887A_0004_u32 as i32;
/// Win32 `DXGI_ERROR_SESSION_DISCONNECTED` (`0x887A0028`)：控制台会话短暂重连或快速用户切换过渡态。
pub const HRESULT_DXGI_ERROR_SESSION_DISCONNECTED: i32 = 0x887A_0028_u32 as i32;

/// DXGI 启动期唤醒与重试预算（按当前进程是否具备 `SYSTEM` 特权分档，兼顾系统服务唤醒耐心与普通用户锁屏快速报错）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureRetryBudget {
    /// 启动阶段最大尝试次数（含首次尝试）。
    pub max_attempts: u32,
    /// 两次重试之间的固定退避间隔。
    pub retry_interval: Duration,
    /// 连续重试期间触发显示器唤醒脉冲的最小冷却间隔，避免高频重复注入。
    pub wake_cooldown: Duration,
}

/// 纯函数：判断给定 Win32 `HRESULT` 是否属于可由锁屏/安全桌面/显示器休眠/桌面切换恢复的瞬态访问状态。
///
/// 设计与历史兼容：明确排除 `DXGI_ERROR_UNSUPPORTED`，避免把 RDP/虚拟机/基础显示驱动等
/// 确定性不支持误当成锁屏过渡无限重试；该集合专供运行期恢复与启动延迟恢复决策使用。
pub const fn is_transient_dxgi_capture_hresult(hresult: i32) -> bool {
    matches!(
        hresult,
        HRESULT_E_ACCESSDENIED
            | HRESULT_DXGI_ERROR_ACCESS_LOST
            | HRESULT_DXGI_ERROR_INVALID_CALL
            | HRESULT_DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
            | HRESULT_DXGI_ERROR_SESSION_DISCONNECTED
    )
}

/// 纯函数：判断给定 `HRESULT` 是否属于确定性不支持/适配器或功能级别不兼容错误，
/// 此类错误无法靠等待解锁自愈，必须及时返回错误交由上层透明降级 GDI。
pub const fn is_deterministic_dxgi_unsupported_hresult(hresult: i32) -> bool {
    matches!(hresult, HRESULT_DXGI_ERROR_UNSUPPORTED)
}

/// 纯函数：判断给定 Win32 `HRESULT` 是否属于可尝试「唤醒显示器 + 切输入桌面 + 重建复制」的错误集合。
///
/// 说明：保留对 `DXGI_ERROR_UNSUPPORTED` 的兼容判定供既有诊断与测试使用；
/// 是否允许进入延迟恢复态必须再经 `should_defer_dxgi_startup_recovery_for_hresult` 过滤。
pub const fn is_recoverable_dxgi_capture_hresult(hresult: i32) -> bool {
    is_transient_dxgi_capture_hresult(hresult) || is_deterministic_dxgi_unsupported_hresult(hresult)
}

/// 纯函数：按当前进程权限级别计算 DXGI 启动唤醒重试预算。
///
/// 设计取舍：
/// - `SYSTEM` 服务模式拥有 `Winlogon` 访问权，遇熄屏唤醒或 DP 热插拔恢复给予约 2.4 秒（20 × 120ms）宽容窗口；
/// - 普通用户模式给予约 600ms（6 × 100ms）覆盖“仅息屏未锁屏”的点亮耗时，若确实处于锁屏安全桌面则快速暴露清晰引导而非长时间卡死。
pub const fn startup_capture_retry_budget(is_system_privilege: bool) -> CaptureRetryBudget {
    if is_system_privilege {
        CaptureRetryBudget {
            max_attempts: 20,
            retry_interval: Duration::from_millis(120),
            wake_cooldown: Duration::from_millis(800),
        }
    } else {
        CaptureRetryBudget {
            max_attempts: 6,
            retry_interval: Duration::from_millis(100),
            wake_cooldown: Duration::from_millis(500),
        }
    }
}

/// 纯函数：判定在冷却窗口约束下是否应当发起新一轮显示器唤醒脉冲。
pub fn should_trigger_wake_pulse(
    last_wake: Option<Instant>,
    now: Instant,
    cooldown: Duration,
) -> bool {
    match last_wake {
        None => true,
        Some(prev) => now.saturating_duration_since(prev) >= cooldown,
    }
}

/// 尝试将当前 OS 线程安全附着至活动输入桌面并返回桌面名（复用线程局部 RAII 守卫杜绝 `CloseDesktop` `ERROR_BUSY` 泄漏）。
#[cfg(windows)]
pub fn sync_current_thread_to_input_desktop() -> Option<String> {
    let (attached, name) =
        crate::input::win_sendinput_worker::sync_current_thread_to_input_desktop_with_name(0);
    if !attached {
        tracing::debug!("当前线程 SetThreadDesktop 未切换（可能已附着目标桌面或存在窗口句柄）");
    }
    name
}

/// 非 Windows 平台无需 Win32 线程桌面切换。
#[cfg(not(windows))]
pub fn sync_current_thread_to_input_desktop() -> Option<String> {
    None
}

/// 主动唤醒处于熄屏/低功耗态的 Windows 显示器与 DWM 合成器：
/// 1. 触发 `SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)` 瞬态电源唤醒请求；
/// 2. 尝试将当前线程附着至活动输入桌面（含 `LocalSystem` 下的 `Winlogon` 锁屏桌面）；
/// 3. 注入一笔零位移相对鼠标脉冲 `SendInput(MOUSEEVENTF_MOVE, dx=0, dy=0)` 点亮物理屏而不移动光标。
#[cfg(windows)]
pub fn wake_windows_display() -> bool {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };

    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    // SAFETY: 瞬态唤醒脉冲（未带 `ES_CONTINUOUS`），不会长期锁死调用线程的电源状态。
    let power_ok =
        unsafe { SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) } != 0;
    let _ = sync_current_thread_to_input_desktop();

    let pulse = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: crate::input::NNDESK_INJECTED_EXTRA_INFO,
            },
        },
    }];
    // SAFETY: 单元素连续栈切片，`cbSize` 严格匹配 `size_of::<INPUT>()`。
    let input_ok = unsafe { SendInput(&pulse, size_of::<INPUT>() as i32) } > 0;
    power_ok || input_ok
}

/// 非 Windows 平台空实现。
#[cfg(not(windows))]
pub fn wake_windows_display() -> bool {
    false
}

/// 判断当前进程是否运行于 Windows RDP 远程桌面会话（`SM_REMOTESESSION != 0`）：
/// 微软官方文档明确规定 DXGI Desktop Duplication 不支持在 RDP 会话中调用（必返 `0x887A0004`），
/// 提前识别可直接 0ms 切换至 GDI 采集，避免多级回退白白消耗数秒握手时间。
pub fn is_windows_remote_session() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        // SAFETY: `GetSystemMetrics(SM_REMOTESESSION)` 为纯只读系统度量查询，无任何副作用。
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 判断当前进程是否运行于 `LocalSystem` 或以上完整性级别（用于决定启动期重试宽容预算）。
#[cfg(windows)]
pub(crate) fn is_current_process_system_privilege() -> bool {
    crate::input::win_sendinput::current_process_privilege().is_some_and(|(_, priv_info)| {
        priv_info.integrity_rid >= crate::input::win_sendinput::SECURITY_MANDATORY_SYSTEM_RID
    })
}
