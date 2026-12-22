//! 跨平台状态看门狗底层子进程等待（Win32 `SYNCHRONIZE` / Unix 管道 `EOF`）与防重入幂等紧急还原执行器。
//!
//! 根因防递归设计：
//! - `HealReentrancyGuard` 以进程级 `AtomicBool` 拦截任何重入自愈调用；
//! - `WindowsCcdDisplayOff` 紧急还原直接调用 `VirtualDisplayPort::restore_all` 与 `viewport_ledger` 恢复，
//!   **严禁回调 `SystemVirtualDisplayPort::startup_self_heal()`**，从架构根源斩断互调递归环。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    io::{Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    error::InfraError,
    platform::state_watchdog::{STATE_WATCHDOG_CLI_FLAG, WatchdogGuardReason},
    storage::atomic::atomic_write_file,
};

/// 正常撤防时父进程向守护子进程 `stdin` 管道发送的单字节退出信令。
pub(super) const WATCHDOG_CLEAN_DISARM_BYTE: u8 = 0xA5;

/// 跨调用栈防重入原子标志，杜绝任何自愈钩子间接重入紧急还原逻辑引发栈溢出。
static EMERGENCY_HEAL_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// 守护子进程句柄与匿名撤防通信管道。
pub(super) struct WatchdogChildHandle {
    pub(super) child: Child,
    pub(super) stdin_pipe: Option<ChildStdin>,
}

/// 紧急自愈防重入 RAII 守卫：析构时无条件释放重入锁。
struct HealReentrancyGuard;

impl HealReentrancyGuard {
    /// 尝试原子获取自愈执行权；若当前已在自愈调用栈内则返回 `None` 立即短路。
    fn try_acquire() -> Option<Self> {
        EMERGENCY_HEAL_IN_PROGRESS
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for HealReentrancyGuard {
    /// 退出自愈作用域时重置重入原子位。
    fn drop(&mut self) {
        EMERGENCY_HEAL_IN_PROGRESS.store(false, Ordering::Release);
    }
}

/// 拉起与宿主同二进制的 `--state-watchdog <parent_pid> <state_dir>` 无窗口守护子进程。
pub(super) fn spawn_watchdog_child(
    exe: &Path,
    state_dir: &Path,
) -> Result<WatchdogChildHandle, InfraError> {
    let mut cmd = Command::new(exe);
    cmd.arg(STATE_WATCHDOG_CLI_FLAG)
        .arg(std::process::id().to_string())
        .arg(state_dir.as_os_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|err| {
        InfraError::storage_io("Spawning the --state-watchdog daemon child process", err)
    })?;
    let stdin_pipe = child.stdin.take();
    Ok(WatchdogChildHandle { child, stdin_pipe })
}

/// 向守护子进程写入正常撤防信令 `0xA5` 并有界等待回收，防止僵尸进程驻留。
pub(super) fn signal_clean_disarm_and_reap(handle: &mut WatchdogChildHandle) {
    if let Some(mut pipe) = handle.stdin_pipe.take() {
        let _ = pipe.write_all(&[WATCHDOG_CLEAN_DISARM_BYTE]);
        let _ = pipe.flush();
    }
    for _ in 0..15 {
        if let Ok(Some(_)) = handle.child.try_wait() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    let _ = handle.child.kill();
    let _ = handle.child.wait();
}

/// 在 Windows 上通过 `OpenProcess(PROCESS_SYNCHRONIZE) + WaitForMultipleObjects` 监控父进程强杀或正常撤防。
///
/// 句柄生命周期安全约束：
/// - `disarm_event` 经 `Arc<Mutex<Option<isize>>>` 托管，确保分离 `stdin` 线程的 `SetEvent` 与主等待线程的
///   `CloseHandle` 严格互斥，彻底杜绝父进程强杀后 `SetEvent` 命中已关闭或内核已复用句柄的悬垂风险。
#[cfg(windows)]
pub(super) fn wait_for_parent_death_or_disarm(parent_pid: u32) -> bool {
    use std::sync::{Arc, Mutex};
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Threading::{
            CreateEventW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent,
            WaitForMultipleObjects, WaitForSingleObject,
        },
    };

    let clean_flag = Arc::new(AtomicBool::new(false));
    // SAFETY: 创建匿名手动重置事件供 stdin 撤防监听线程唤醒主等待线程。
    let disarm_event =
        unsafe { CreateEventW(None, true, false, windows::core::PCWSTR::null()).ok() };
    let shared_event = Arc::new(Mutex::new(
        disarm_event
            .filter(|h| !h.is_invalid())
            .map(|h| h.0 as isize),
    ));
    let event_for_reader = Arc::clone(&shared_event);
    let flag_clone = Arc::clone(&clean_flag);

    std::thread::spawn(move || {
        let mut byte = [0u8; 1];
        if let Ok(1) = std::io::stdin().read(&mut byte)
            && byte[0] == WATCHDOG_CLEAN_DISARM_BYTE
        {
            flag_clone.store(true, Ordering::Release);
        }
        let guard = event_for_reader.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(raw) = *guard {
            // SAFETY: 持有 `shared_event` 互斥锁确保主线程尚未 `CloseHandle`，安全触发事件唤醒等待。
            let _ = unsafe { SetEvent(HANDLE(raw as *mut std::ffi::c_void)) };
        }
    });

    // SAFETY: 仅申请最小权限 `PROCESS_SYNCHRONIZE` 等待父进程终止信号。
    let parent_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid).ok() };
    let valid_ev = disarm_event.filter(|h| !h.is_invalid());
    match (parent_handle.filter(|h| !h.is_invalid()), valid_ev) {
        (Some(ph), Some(ev)) => {
            let handles = [ph, ev];
            let _ = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            // SAFETY: `ph` 仅归主线程独占，等待结束后立即关闭。
            let _ = unsafe { CloseHandle(ph) };
        }
        (Some(ph), None) => {
            let _ = unsafe { WaitForSingleObject(ph, INFINITE) };
            let _ = unsafe { CloseHandle(ph) };
        }
        (None, Some(ev)) => {
            let _ = unsafe { WaitForSingleObject(ev, INFINITE) };
        }
        (None, None) => {}
    }
    // 在持有 `shared_event` 互斥锁期间唯一摘除并关闭事件句柄，确保后台线程此后绝不触碰已关闭句柄。
    let mut guard = shared_event.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(raw) = guard.take() {
        // SAFETY: `raw` 由本函数 `CreateEventW` 创建且仅此处唯一关闭一次。
        let _ = unsafe { CloseHandle(HANDLE(raw as *mut std::ffi::c_void)) };
    }
    clean_flag.load(Ordering::Acquire)
}

/// 在 Unix（macOS/Linux）上通过父子匿名管道 `stdin` 阻塞读等待 `EOF` + `kill(pid, 0)` 校验父进程存活态。
#[cfg(unix)]
pub(super) fn wait_for_parent_death_or_disarm(parent_pid: u32) -> bool {
    let mut byte = [0u8; 1];
    if let Ok(1) = std::io::stdin().read(&mut byte)
        && byte[0] == WATCHDOG_CLEAN_DISARM_BYTE
    {
        return true;
    }
    if let Ok(pid) = i32::try_from(parent_pid) {
        for _ in 0..20 {
            // SAFETY: `kill(pid, 0)` 不发送信号，仅探测目标 PID 是否仍存活。
            if unsafe { libc::kill(pid, 0) } != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    false
}

/// 非 Windows/Unix 平台兜底等待钩子。
#[cfg(not(any(windows, unix)))]
pub(super) fn wait_for_parent_death_or_disarm(_parent_pid: u32) -> bool {
    false
}

/// 按活跃保护原因执行防重入幂等紧急还原；当注入 `custom_healer` 时交由测试后端替代真实宿主显示修改。
pub(super) fn execute_idempotent_emergency_heal_with(
    state_dir: &Path,
    reasons: &BTreeSet<WatchdogGuardReason>,
    custom_healer: Option<&mut dyn FnMut()>,
) {
    let Some(_reentrancy_guard) = HealReentrancyGuard::try_acquire() else {
        return;
    };
    if reasons.contains(&WatchdogGuardReason::SimulatedGlobalMutationProbe) {
        let marker = state_dir.join("state_watchdog_probe_healed.marker");
        let _ = atomic_write_file(&marker, b"healed");
    }
    let touches_real_os = reasons.iter().any(|r| {
        matches!(
            r,
            WatchdogGuardReason::WindowsCcdDisplayOff
                | WatchdogGuardReason::WindowsSystemCursorHidden
                | WatchdogGuardReason::MacGammaOrCursorHidden
        )
    });
    if !touches_real_os {
        return;
    }
    if let Some(healer) = custom_healer {
        healer();
        return;
    }

    restore_os_cursor_and_gamma_unconditionally();

    if reasons.contains(&WatchdogGuardReason::WindowsCcdDisplayOff) {
        #[cfg(windows)]
        {
            use nndesk_application::ports::media::VirtualDisplayPort;
            let _ = crate::platform::win_session::sync_current_thread_to_active_input_desktop();
            let vdd_path = crate::platform::virtual_display::virtual_display_state_path(state_dir);
            let saved_ccd = crate::platform::virtual_display_state::load_persisted_state(&vdd_path)
                .ok()
                .flatten()
                .and_then(|s| s.baseline_ccd_snapshot);
            let _ = crate::platform::virtual_display_ccd_restore::restore_windows_ccd_with_three_tier_fallback(
                saved_ccd.as_ref(),
                &[],
            );
            // 严禁调用 port.startup_self_heal() 以免反向重入 recover_lingering_global_state_on_startup！
            let port = crate::platform::virtual_display::SystemVirtualDisplayPort::with_state_file(
                vdd_path,
            );
            let _ = port.restore_all();
            let _ = crate::platform::viewport_ledger::recover_host_display_and_viewport_on_startup(
                state_dir,
                crate::platform::viewport_ledger::OwnerKind::UserWorker,
            );
        }
    }
}

/// 无条件幂等恢复本机系统鼠标光标可见性与 macOS ColorSync Gamma 表。
pub(super) fn restore_os_cursor_and_gamma_unconditionally() {
    #[cfg(windows)]
    {
        crate::platform::win_privacy_curtain_wnd::force_show_windows_system_cursor();
    }
    #[cfg(target_os = "macos")]
    {
        crate::platform::mac_privacy_curtain::restore_mac_cursor_and_gamma_idempotent();
    }
}
