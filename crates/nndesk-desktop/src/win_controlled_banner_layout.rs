//! Windows 被控悬浮胶囊的主屏工作区定位、生命周期表与原生窗口配置辅助：
//! 负责 `rcWork` 底部居中物理像素计算、重复配置幂等、HWND 复用代次隔离，
//! 以及置顶/`WDA_NONE`/subclass 安装/无焦点显示等原生窗口操作。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, OnceLock},
};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint},
    UI::{
        HiDpi::{GetDpiForSystem, GetDpiForWindow},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST, IsWindowVisible, SPI_GETWORKAREA,
            SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow,
            SystemParametersInfoW, WDA_NONE, WS_EX_NOACTIVATE,
        },
    },
};

pub use super::controlled_banner_input::TaggedConsumptionSnapshot;
use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerInputState, BannerOutcome, InputOrigin,
};

/// 物理像素屏幕矩形：`x/y` 为左上角，`width/height` 为宽高。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BannerScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// 主屏工作区矩形（`rcWork`，物理像素）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WorkAreaRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// 悬浮胶囊逻辑尺寸与底部安全边距（DIP，96 DPI 基准）。
pub(crate) const BANNER_WIDTH_DIP: i32 = 388;
pub(crate) const BANNER_HEIGHT_DIP: i32 = 44;
pub(crate) const BANNER_BOTTOM_MARGIN_DIP: i32 = 16;
const STANDARD_DPI: f64 = 96.0;

/// 纯定位函数：按当前窗口 DPI 将 388×44 DIP 与底部 16 DIP 边距统一换算物理像素，
/// 在主屏 rcWork 底部居中并夹紧进工作区，绝不混算物理 rcWork 与 GPUI 逻辑 DIP。
pub(crate) fn compute_banner_rect_in_work_area(
    work: WorkAreaRect,
    dpi: u32,
    width_dip: i32,
    height_dip: i32,
    margin_dip: i32,
) -> BannerScreenRect {
    let effective_dpi = if dpi == 0 { STANDARD_DPI as u32 } else { dpi };
    let scale = f64::from(effective_dpi) / STANDARD_DPI;
    let scale_dip = |dip: i32| ((f64::from(dip) * scale).round() as i64).max(0);
    let desired_width = scale_dip(width_dip).max(1);
    let desired_height = scale_dip(height_dip).max(1);
    let margin = scale_dip(margin_dip);
    let work_width = (i64::from(work.right) - i64::from(work.left)).max(1);
    let work_height = (i64::from(work.bottom) - i64::from(work.top)).max(1);
    let width = desired_width.min(work_width);
    let height = desired_height.min(work_height);
    let x = i64::from(work.left) + ((work_width - width) / 2).max(0);
    let y = (i64::from(work.bottom) - margin - height).max(i64::from(work.top));
    BannerScreenRect {
        x: x as i32,
        y: y as i32,
        width: width as i32,
        height: height as i32,
    }
}

/// 混合 DPI 两段收敛的第二段纯计算：首次移动后重新读取窗口 DPI，
/// 若观察值有效则按新 DPI 重算矩形，否则回退初始 DPI，避免跨屏混合 DPI 下尺寸错位。
pub(crate) fn compute_banner_rect_for_observed_dpi(
    work: WorkAreaRect,
    initial_dpi: u32,
    observed_dpi: u32,
) -> BannerScreenRect {
    let effective_dpi = if observed_dpi == 0 {
        initial_dpi
    } else {
        observed_dpi
    };
    compute_banner_rect_in_work_area(
        work,
        effective_dpi,
        BANNER_WIDTH_DIP,
        BANNER_HEIGHT_DIP,
        BANNER_BOTTOM_MARGIN_DIP,
    )
}

/// 配置/定位计划：重复配置沿用同一代次与 subclass，仅首次需要真正安装 subclass。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ConfigurePlan {
    pub generation: usize,
    pub install_subclass: bool,
}

/// 生命周期表条目：绑定 HWND 代次、subclass 安装态、首次定位态与独立输入状态机。
#[derive(Debug)]
pub(crate) struct BannerWindowEntry {
    pub generation: usize,
    pub subclass_installed: bool,
    pub positioned: bool,
    pub input: BannerInputState,
}

/// 纯生命周期表：集中管理重复配置幂等、销毁清理与 HWND 复用代次隔离。
#[derive(Default)]
pub(crate) struct BannerLifecycleTable {
    entries: HashMap<isize, BannerWindowEntry>,
    next_generation: usize,
}

impl BannerLifecycleTable {
    /// 登记或复用窗口配置：已存在则保持原代次/定位/输入状态，重复调用绝不重置。
    pub(crate) fn configure(&mut self, hwnd: isize) -> ConfigurePlan {
        if let Some(entry) = self.entries.get(&hwnd) {
            return ConfigurePlan {
                generation: entry.generation,
                install_subclass: !entry.subclass_installed,
            };
        }
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.entries.insert(
            hwnd,
            BannerWindowEntry {
                generation,
                subclass_installed: false,
                positioned: false,
                input: BannerInputState::new(hwnd),
            },
        );
        ConfigurePlan {
            generation,
            install_subclass: true,
        }
    }

    /// 标记指定代次的 subclass 已安装；代次不匹配（窗口已销毁重建）时拒绝并返回 false。
    pub(crate) fn mark_subclass_installed(&mut self, hwnd: isize, generation: usize) -> bool {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.subclass_installed = true;
            return true;
        }
        false
    }

    /// 移除指定代次的窗口条目；仅代次匹配才删除，防止旧窗口销毁回调误删复用后的新窗口状态。
    pub(crate) fn remove_window(&mut self, hwnd: isize, generation: usize) -> bool {
        if self
            .entries
            .get(&hwnd)
            .is_some_and(|entry| entry.generation == generation)
        {
            self.entries.remove(&hwnd);
            true
        } else {
            false
        }
    }

    /// 按 HWND 移除任意代次条目，供配置失败回滚与 HWND 复用清理使用。
    pub(crate) fn remove_window_any(&mut self, hwnd: isize) -> bool {
        self.entries.remove(&hwnd).is_some()
    }

    /// 读取指定窗口已消费的 NndeskTagged 消息数（只读观测）。
    pub(crate) fn tagged_consumed_count(&self, hwnd: isize) -> u64 {
        self.entries
            .get(&hwnd)
            .map(|entry| entry.input.tagged_consumed_count())
            .unwrap_or(0)
    }

    /// 读取指定窗口的分类消费快照；窗口不存在时返回全零，保持失败关闭的只读语义。
    pub(crate) fn tagged_consumption_snapshot(&self, hwnd: isize) -> TaggedConsumptionSnapshot {
        self.entries
            .get(&hwnd)
            .map(|entry| entry.input.tagged_consumption_snapshot())
            .unwrap_or_default()
    }

    /// 向匹配代次的窗口状态机派发消息；缺失或代次不匹配返回 None 表示旧 subclass 已失效。
    pub(crate) fn process_message(
        &mut self,
        hwnd: isize,
        generation: usize,
        origin: InputOrigin,
        event: BannerInputEvent,
        ctx: BannerInputContext,
    ) -> Option<BannerOutcome> {
        let entry = self.entries.get_mut(&hwnd)?;
        if entry.generation != generation {
            return None;
        }
        Some(entry.input.process(origin, event, ctx))
    }

    /// 普通鼠标抬起转发完成后清理保护位与未消费授权；代次不匹配时安全忽略。
    pub(crate) fn finish_forwarded_mouse_up(&mut self, hwnd: isize, generation: usize) {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.input.finish_forwarded_mouse_up();
        }
    }

    /// 清除匹配窗口与生命周期代次的拖动状态，供 Win32 捕获建立失败后的锁外回滚使用。
    pub(crate) fn clear_drag(&mut self, hwnd: isize, generation: usize) {
        if let Some(entry) = self.entries.get_mut(&hwnd)
            && entry.generation == generation
        {
            entry.input.clear_drag();
        }
    }

    /// 查询窗口当前本地按下代次；窗口或生命周期表项缺失时失败关闭。
    pub(crate) fn active_local_press_generation(&self, hwnd: isize) -> Option<u64> {
        self.entries
            .get(&hwnd)
            .and_then(|entry| entry.input.active_local_press_generation(hwnd))
    }

    /// 按手势代次消费一次性授权；授权无论匹配与否都会从窗口状态中清空。
    pub(crate) fn take_action_authorization_for_generation(
        &mut self,
        hwnd: isize,
        expected_generation: u64,
    ) -> bool {
        self.entries.get_mut(&hwnd).is_some_and(|entry| {
            entry
                .input
                .take_action_authorization_for_generation(hwnd, expected_generation)
        })
    }

    /// 消费指定窗口的一次性本地动作授权；表项不存在即返回 false（失败关闭）。
    pub(crate) fn take_action_authorization(&mut self, hwnd: isize) -> bool {
        self.entries
            .get_mut(&hwnd)
            .is_some_and(|entry| entry.input.take_action_authorization(hwnd))
    }

    /// 仅当窗口已配置且从未定位过时允许首次定位，后续会话刷新不得重置本地拖动位置。
    pub(crate) fn should_position_initial(&self, hwnd: isize) -> bool {
        self.entries
            .get(&hwnd)
            .is_some_and(|entry| !entry.positioned)
    }

    /// 记录窗口已完成初次底部居中定位。
    pub(crate) fn mark_positioned(&mut self, hwnd: isize) {
        if let Some(entry) = self.entries.get_mut(&hwnd) {
            entry.positioned = true;
        }
    }

    /// 查询窗口是否处于配置且已安装输入保护 subclass 的状态。
    pub(crate) fn is_subclass_installed(&self, hwnd: isize) -> bool {
        self.entries
            .get(&hwnd)
            .is_some_and(|entry| entry.subclass_installed)
    }
}

/// 全进程生命周表；只在纯状态计算期间持锁，绝不跨 Win32 可重入 API 持锁。
fn banner_states() -> &'static Mutex<BannerLifecycleTable> {
    static STATES: OnceLock<Mutex<BannerLifecycleTable>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(BannerLifecycleTable::default()))
}

/// 获取状态表锁并吞掉毒锁，避免线程 panic 后后续窗口配置永久不可用。
pub(super) fn lock_states() -> MutexGuard<'static, BannerLifecycleTable> {
    banner_states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 查询主屏工作区物理像素 rcWork：优先 MonitorFromPoint(0,0) 主屏信息，失败回退 SPI_GETWORKAREA。
fn query_primary_work_area() -> Option<WorkAreaRect> {
    // SAFETY: 均为只读系统查询；MONITORINFO.cbSize 按规范初始化。
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if !monitor.is_null() {
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                return Some(WorkAreaRect {
                    left: info.rcWork.left,
                    top: info.rcWork.top,
                    right: info.rcWork.right,
                    bottom: info.rcWork.bottom,
                });
            }
        }
        let mut rect: RECT = std::mem::zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut RECT).cast(), 0) != 0 {
            return Some(WorkAreaRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            });
        }
    }
    None
}

/// 读取窗口当前 DPI；查询失败时回退系统 DPI，最后回退 96，保证纯计算仍有确定输入。
fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: 只读 DPI 查询。
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        if dpi != 0 {
            return dpi;
        }
        let system_dpi = GetDpiForSystem();
        if system_dpi != 0 {
            system_dpi
        } else {
            STANDARD_DPI as u32
        }
    }
}

/// 按物理像素矩形设置胶囊窗口位置与尺寸，不改变 Z 序且不激活窗口。
fn set_banner_window_rect(hwnd: HWND, rect: BannerScreenRect) -> bool {
    // SAFETY: hwnd 已验证存活；仅设置位置/尺寸且不改变 Z 序、不激活窗口。
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        ) != 0
    }
}

/// 配置失败回滚：卸载 subclass 并清空状态表，保证失败窗口不会残留可交互保护状态。
fn rollback_banner_window(raw_hwnd: isize, hwnd: HWND) {
    // SAFETY: hwnd 已核验；卸载本模块 subclass 即使未安装也无害。
    let _ = super::controlled_banner_subclass::uninstall_subclass(hwnd);
    lock_states().remove_window_any(raw_hwnd);
}

/// 配置原生胶囊窗口：置顶、WDA_NONE、WS_EX_NOACTIVATE 与 subclass 安装必须全部成功才返回 true。
/// 任一步失败均回滚 subclass 与状态表，调用方必须 fail-closed，绝不显示按钮失效的残缺胶囊。
pub fn configure_host_controlled_banner_native_window(raw_hwnd: isize) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    // SAFETY: hwnd 已核验为当前进程存活窗口；以下仅更新样式、置顶层级与采集亲和性。
    let attributes_ok = unsafe {
        let topmost_ok = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) != 0;
        let affinity_ok = SetWindowDisplayAffinity(hwnd, WDA_NONE) != 0;
        let current_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, current_ex | WS_EX_NOACTIVATE as isize);
        let verified_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let noactivate_ok = (verified_ex & WS_EX_NOACTIVATE as isize) != 0;
        topmost_ok && affinity_ok && noactivate_ok
    };
    if !attributes_ok {
        tracing::warn!("被控悬浮胶囊窗原生属性配置失败，执行 fail-closed 回滚");
        rollback_banner_window(raw_hwnd, hwnd);
        return false;
    }
    let plan = lock_states().configure(raw_hwnd);
    if !plan.install_subclass {
        return true;
    }
    if super::controlled_banner_subclass::install_subclass(hwnd, plan.generation)
        && lock_states().mark_subclass_installed(raw_hwnd, plan.generation)
    {
        return true;
    }
    tracing::warn!("为被控悬浮胶囊窗安装同线程输入保护 subclass 失败，执行 fail-closed 回滚");
    rollback_banner_window(raw_hwnd, hwnd);
    false
}

/// 仅首次创建时按主屏工作区底部居中定位；混合 DPI 下先移动到主屏，再读取新 DPI 二次收敛。
/// 重复会话刷新绝不再调用以保留本地拖动后的位置。
pub fn position_host_controlled_banner_initial(raw_hwnd: isize) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    if !lock_states().should_position_initial(raw_hwnd) {
        return false;
    }
    let Some(work) = query_primary_work_area() else {
        tracing::warn!("读取主屏工作区失败，无法定位被控悬浮胶囊窗");
        return false;
    };
    let initial_dpi = window_dpi(hwnd);
    let first = compute_banner_rect_in_work_area(
        work,
        initial_dpi,
        BANNER_WIDTH_DIP,
        BANNER_HEIGHT_DIP,
        BANNER_BOTTOM_MARGIN_DIP,
    );
    if !set_banner_window_rect(hwnd, first) {
        tracing::warn!("首次定位被控悬浮胶囊窗失败（SetWindowPos 返回 0）");
        return false;
    }
    // 跨屏混合 DPI：首次 SetWindowPos 已把窗口移到主屏，此时重新读取 DPI 并按新值收敛。
    let observed_dpi = window_dpi(hwnd);
    let final_rect = compute_banner_rect_for_observed_dpi(work, initial_dpi, observed_dpi);
    if final_rect != first && !set_banner_window_rect(hwnd, final_rect) {
        tracing::warn!("混合 DPI 二次收敛定位失败（SetWindowPos 返回 0）");
        return false;
    }
    lock_states().mark_positioned(raw_hwnd);
    true
}

/// 隐藏创建并完成首帧绘制后无焦点显示窗口；以实际可见态校验成功，ShowWindow 返回 0 不误判失败。
pub fn show_host_controlled_banner_no_activate(raw_hwnd: isize) -> bool {
    let Some(hwnd) = super::resolve_verified_own_raw_hwnd(raw_hwnd) else {
        return false;
    };
    // SAFETY: hwnd 已核验；仅无焦点显示窗口，随后以只读 IsWindowVisible 校验真实可见态。
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        IsWindowVisible(hwnd) != 0
    }
}

/// 查询胶囊窗口当前本地左键按下手势代次，状态缺失时返回 None。
pub fn active_host_controlled_banner_local_press_generation(raw_hwnd: isize) -> Option<u64> {
    lock_states().active_local_press_generation(raw_hwnd)
}

/// 按本地手势代次消费胶囊窗口的一次性动作授权，任意身份/代次不匹配都返回 false。
pub fn take_host_controlled_banner_action_authorization_for_generation(
    raw_hwnd: isize,
    expected_generation: u64,
) -> bool {
    lock_states().take_action_authorization_for_generation(raw_hwnd, expected_generation)
}

/// 消费窗口一次性本地动作授权；不重读 GetMessageExtraInfo()，不做任何全局来源猜测。
pub fn take_host_controlled_banner_action_authorization(raw_hwnd: isize) -> bool {
    lock_states().take_action_authorization(raw_hwnd)
}

/// 查询窗口输入保护 subclass 是否已安装（供真实 Win32 回归及诊断核验清理状态）。
pub fn is_host_controlled_banner_input_installed(raw_hwnd: isize) -> bool {
    lock_states().is_subclass_installed(raw_hwnd)
}

/// 读取指定窗口已被 subclass 消费的 NndeskTagged 消息数（正向观测，供真实 SendInput 验收）。
pub fn host_controlled_banner_tagged_consumed_count(raw_hwnd: isize) -> u64 {
    lock_states().tagged_consumed_count(raw_hwnd)
}

/// 读取指定窗口的分类注入消费快照（正向观测，供真实 SendInput 验收）。
pub fn host_controlled_banner_tagged_consumption_snapshot(
    raw_hwnd: isize,
) -> TaggedConsumptionSnapshot {
    lock_states().tagged_consumption_snapshot(raw_hwnd)
}
