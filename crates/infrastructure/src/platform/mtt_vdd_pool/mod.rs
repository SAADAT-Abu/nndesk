//! MttVDD 跨进程独占租约、XML/PnP 原子事务、零闪屏复用与闭环回滚生命周期管理。
//!
//! 根因与约束：
//! - 驱动 `RELOAD_DRIVER` 是空操作、启用态 `<count>0</count>` 会被钳制为 1；因此把“池内屏数”建模为
//!   显式状态：`count >= 1` 只在 PnP 启用事务前写入，`count == 0` 仅作为与 `DICS_DISABLE` 配对的空闲意图；
//! - 全局 XML/PnP 屏数天然是单写者资源：持有活动显示或执行任何 XML/PnP/复用事务都必须独占
//!   `mttvdd.lock` 的活动租约与操作闸门，避免两个进程同时活跃后互相 PnP 重启破坏显示或死锁；
//! - 事务失败必须把 XML 与 PnP 状态回滚到操作前快照；回滚再失败时保留恢复日志与内存记录并返回
//!   `RollbackPending`，绝不假报成功或清空现场；
//! - 所有等待均有界（默认 6 秒），CCD/枚举/PnP 端口均可注入替身，测试不接触真实宿主显示设备。
//!
//! @author kongweiguang

mod journal;
mod lifecycle;
mod lock;
mod ports;
mod transaction;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use crate::platform::{
    virtual_display::{DisplayAdapterInfo, is_mtt_vdd_adapter_device_id},
    win_idd_mtt::{MTT_VDD_DEFAULT_XML_PATH, MttVddOpError},
    win_mtt_pnp::{MTT_VDD_HARDWARE_ID, MttVddPnpState},
    win_mtt_settings::{map_mtt_settings_io_error, read_mtt_vdd_settings_xml},
};

pub use journal::MttVddRecoveryRecord;
pub use ports::{
    MttVddCcdPort, MttVddDisplayEnumeratorPort, SystemMttVddCcdPort, SystemMttVddDisplayEnumerator,
};

use lock::{LockAttemptError, LockGuard, MttVddLock, lock_attempt_to_error};

/// 跨进程锁文件名（位于 MttVDD 共享配置/状态目录）。
pub const MTT_VDD_LOCK_FILENAME: &str = "mttvdd.lock";

/// 事务恢复日志文件名（仅在事务进行中或回滚失败时存在）。
pub const MTT_VDD_RECOVERY_FILENAME: &str = "mttvdd.recovery.json";

/// 默认等待 PnP 设备上线与显示适配器枚举的最长时限（6 秒）。
pub const MTT_VDD_PNP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);

/// 默认等待轮询间隔（100 毫秒）。
pub const MTT_VDD_PNP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// MttVDD 池配置：XML/锁/恢复日志路径与有界等待参数。
#[derive(Clone, Debug)]
pub struct MttVddPoolConfig {
    pub hardware_id: String,
    pub xml_path: PathBuf,
    pub lock_path: PathBuf,
    pub recovery_path: PathBuf,
    pub wait_timeout: Duration,
    pub poll_interval: Duration,
}

impl MttVddPoolConfig {
    /// 以给定 `vdd_settings.xml` 路径推导同目录锁与恢复日志路径。
    pub fn new(xml_path: impl Into<PathBuf>) -> Self {
        let xml_path = xml_path.into();
        let parent = xml_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            hardware_id: MTT_VDD_HARDWARE_ID.to_owned(),
            xml_path,
            lock_path: parent.join(MTT_VDD_LOCK_FILENAME),
            recovery_path: parent.join(MTT_VDD_RECOVERY_FILENAME),
            wait_timeout: MTT_VDD_PNP_WAIT_TIMEOUT,
            poll_interval: MTT_VDD_PNP_POLL_INTERVAL,
        }
    }

    /// 显式覆盖锁文件路径（供测试注入临时目录）。
    pub fn with_lock_path(mut self, lock_path: impl Into<PathBuf>) -> Self {
        self.lock_path = lock_path.into();
        self
    }

    /// 显式覆盖有界等待参数（测试可缩短超时验证回滚）。
    pub fn with_wait_timeout(mut self, timeout: Duration) -> Self {
        self.wait_timeout = timeout;
        self
    }

    /// 显式覆盖等待轮询间隔。
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// 显式覆盖硬件 ID（默认 `Root\MttVDD`）。
    pub fn with_hardware_id(mut self, hardware_id: impl Into<String>) -> Self {
        self.hardware_id = hardware_id.into();
        self
    }
}

impl Default for MttVddPoolConfig {
    /// 使用生产默认 `C:\VirtualDisplayDriver\vdd_settings.xml` 与同目录锁/恢复日志。
    fn default() -> Self {
        Self::new(MTT_VDD_DEFAULT_XML_PATH)
    }
}

/// 附加或数量变更事务的结果：新枚举输出名、旧设备名重排映射与是否零闪屏复用。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MttVddCountOutcome {
    pub applied_count: u8,
    pub activated_device: Option<String>,
    pub reused: bool,
    pub rebound: Vec<(String, String)>,
    pub outputs: Vec<String>,
}

/// 空闲回收结果：显式区分已停用、本就空闲与无头防黑屏保留。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MttVddIdleOutcome {
    AlreadyIdle,
    Disabled,
    KeptAliveHeadless,
}

/// 纯函数：按系统枚举顺序把旧 MttVDD 输出名对齐到重启后的新名称，生成重排重绑映射。
pub fn reconcile_mtt_output_names(
    previous: &[String],
    current: &[String],
) -> Vec<(String, String)> {
    previous
        .iter()
        .zip(current.iter())
        .filter(|(old, new)| !old.eq_ignore_ascii_case(new))
        .map(|(old, new)| (old.clone(), new.clone()))
        .collect()
}

/// 仅针对受管槽位记录重排：优先保留仍在线且同名的绑定，缺失名称按枚举顺序分配给尚未占用的新输出，
/// 同时返回已分配给旧槽位的新输出集合（小写）供新附加槽位选择剩余输出。
pub(super) fn reconcile_tracked_mtt_outputs(
    tracked_outputs: &[String],
    current: &[String],
) -> (Vec<(String, String)>, HashSet<String>) {
    let mut used_current: HashSet<String> = HashSet::new();
    let mut unmatched_old: Vec<String> = Vec::new();
    for old in tracked_outputs {
        let old_trim = old.trim();
        if old_trim.is_empty() {
            continue;
        }
        if let Some(current_name) = current
            .iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(old_trim))
        {
            used_current.insert(current_name.to_ascii_lowercase());
        } else {
            unmatched_old.push(old_trim.to_owned());
        }
    }
    let mut rebound = Vec::new();
    for old in unmatched_old {
        let Some(next) = current.iter().find(|candidate| {
            !candidate.trim().is_empty() && !used_current.contains(&candidate.to_ascii_lowercase())
        }) else {
            break;
        };
        used_current.insert(next.to_ascii_lowercase());
        rebound.push((old, next.clone()));
    }
    (rebound, used_current)
}

/// 判断单个适配输出是否属于 `Root\MttVDD` 硬件 ID（严格前缀匹配，不解析昵称）。
pub(super) fn is_mtt_vdd_display_adapter(adapter: &DisplayAdapterInfo) -> bool {
    is_mtt_vdd_adapter_device_id(&adapter.device_id)
}

#[derive(Default)]
pub(super) struct PoolInner {
    owner_lease: Option<LockGuard>,
    pending_recovery: Option<MttVddRecoveryRecord>,
}

/// 独占事务守卫：持有操作闸门，并在进入前无活动租约时临时获取独占活动租约。
pub(super) struct ExclusiveTx {
    gate: Option<LockGuard>,
    new_lease: Option<LockGuard>,
    had_active_lease: bool,
}

impl ExclusiveTx {
    pub(super) fn had_active_lease(&self) -> bool {
        self.had_active_lease
    }

    /// 结束事务并确定活动租约去留：保留活动屏时把新租约登记进池状态，归零时释放租约。
    /// 若提交后登记/释放状态失败，返回显式已提交错误（绝不误报为已回滚）；成功后清理池内待恢复缓存。
    pub(super) fn finish(self, pool: &MttVddPool, keep_active: bool) -> Result<(), MttVddOpError> {
        self.finish_with_pending_policy(pool, keep_active, true)
    }

    /// 回滚失败已登记待恢复记录时结束事务：只收敛锁与租约状态，绝不清空 `pending_recovery`，
    /// 保证 `pending_recovery()` 持续可见直到恢复真正成功。
    pub(super) fn finish_preserving_pending(
        self,
        pool: &MttVddPool,
        keep_active: bool,
    ) -> Result<(), MttVddOpError> {
        self.finish_with_pending_policy(pool, keep_active, false)
    }

    /// 锁与租约收敛实现；`clear_pending` 仅在正常事务提交或成功恢复后为真。
    fn finish_with_pending_policy(
        mut self,
        pool: &MttVddPool,
        keep_active: bool,
        clear_pending: bool,
    ) -> Result<(), MttVddOpError> {
        if keep_active {
            if let Some(lease) = self.new_lease.take() {
                match pool.lock_inner() {
                    Ok(mut inner) => {
                        inner.owner_lease = Some(lease);
                        if clear_pending {
                            inner.pending_recovery = None;
                        }
                    }
                    Err(err) => {
                        // 提交已生效且屏幕已激活，必须保留 OS 租约直到进程退出以免显示失去保护。
                        std::mem::forget(lease);
                        drop(self.gate.take());
                        return Err(MttVddOpError::RollbackPending(format!(
                            "MttVDD 事务已提交并激活显示，但登记占用租约失败：{err}"
                        )));
                    }
                }
            } else if clear_pending {
                match pool.lock_inner() {
                    Ok(mut inner) => inner.pending_recovery = None,
                    Err(err) => {
                        drop(self.gate.take());
                        return Err(MttVddOpError::RollbackPending(format!(
                            "MttVDD 事务已提交，但清理池内待恢复缓存失败：{err}"
                        )));
                    }
                }
            }
        } else {
            drop(self.new_lease.take());
            match pool.lock_inner() {
                Ok(mut inner) => {
                    inner.owner_lease = None;
                    if clear_pending {
                        inner.pending_recovery = None;
                    }
                }
                Err(err) => {
                    drop(self.gate.take());
                    return Err(MttVddOpError::RollbackPending(format!(
                        "MttVDD 事务已提交归零，但清理池内租约状态失败：{err}"
                    )));
                }
            }
        }
        drop(self.gate.take());
        Ok(())
    }

    /// 事务未提交即失败时放弃新获取的租约并释放闸门；原有活动租约始终留在池状态中保持保护。
    pub(super) fn abort(mut self, err: MttVddOpError) -> MttVddOpError {
        drop(self.new_lease.take());
        drop(self.gate.take());
        err
    }
}

/// MttVDD 统一生命周期池：所有外部端口均可注入，生产环境装配真实 SetupAPI/CCD 实现。
pub struct MttVddPool {
    config: MttVddPoolConfig,
    pnp: Arc<dyn crate::platform::win_mtt_pnp::MttVddPnpPort>,
    displays: Arc<dyn MttVddDisplayEnumeratorPort>,
    ccd: Arc<dyn MttVddCcdPort>,
    /// 进程内串行化池变更（锁内 I/O 不持有内部状态互斥锁，避免查询/日志被长等待阻塞）。
    op_gate: Mutex<()>,
    inner: Mutex<PoolInner>,
    locks: MttVddLock,
}

impl MttVddPool {
    /// 构造注入全部端口的测试或生产池实例。
    pub fn new(
        config: MttVddPoolConfig,
        pnp: Arc<dyn crate::platform::win_mtt_pnp::MttVddPnpPort>,
        displays: Arc<dyn MttVddDisplayEnumeratorPort>,
        ccd: Arc<dyn MttVddCcdPort>,
    ) -> Self {
        let locks = MttVddLock::new(config.lock_path.clone());
        Self {
            config,
            pnp,
            displays,
            ccd,
            op_gate: Mutex::new(()),
            inner: Mutex::new(PoolInner::default()),
            locks,
        }
    }

    /// 构造生产默认端口装配（真实 SetupAPI + 宿主显示枚举 + CCD 拓扑实现）。
    pub fn system() -> Self {
        Self::new(
            MttVddPoolConfig::default(),
            Arc::new(crate::platform::win_mtt_pnp::WindowsMttVddPnpPort),
            Arc::new(SystemMttVddDisplayEnumerator),
            Arc::new(SystemMttVddCcdPort),
        )
    }

    /// 获取池配置引用（只读诊断用）。
    pub fn config(&self) -> &MttVddPoolConfig {
        &self.config
    }

    /// 返回当前保留的失败回滚记录（不吞失败现场，供上层诊断与重试）。
    pub fn pending_recovery(&self) -> Option<MttVddRecoveryRecord> {
        self.lock_inner()
            .ok()
            .and_then(|inner| inner.pending_recovery.clone())
    }

    /// 进程内操作闸门，冲突时显式返回 I/O 失败。
    pub(super) fn lock_operation_gate(&self) -> Result<MutexGuard<'_, ()>, MttVddOpError> {
        self.op_gate
            .lock()
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 生命周期操作锁已中毒".to_owned()))
    }

    /// 短临界区内部状态锁。
    pub(super) fn lock_inner(&self) -> Result<MutexGuard<'_, PoolInner>, MttVddOpError> {
        self.inner
            .lock()
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 池状态锁已中毒".to_owned()))
    }

    /// 进入独占事务：先取操作闸门，再复用已有活动租约或获取独占活动租约。
    /// 已有活动租约不会被释放或重获取，因此不存在回滚/提交窗口丢失保护的问题。
    pub(super) fn begin_exclusive_transaction(&self) -> Result<ExclusiveTx, MttVddOpError> {
        let gate = self
            .locks
            .try_lock_gate_exclusive()
            .map_err(lock_attempt_to_error)?;
        let has_lease = self.lock_inner()?.owner_lease.is_some();
        if has_lease {
            return Ok(ExclusiveTx {
                gate: Some(gate),
                new_lease: None,
                had_active_lease: true,
            });
        }
        match self.locks.try_lock_owner_exclusive() {
            Ok(lease) => Ok(ExclusiveTx {
                gate: Some(gate),
                new_lease: Some(lease),
                had_active_lease: false,
            }),
            Err(err) => {
                drop(gate);
                Err(lock_attempt_to_error(err))
            }
        }
    }

    /// 探测是否存在其它进程持有 MttVDD 活动租约；本池自身持有租约时直接判定无其它进程。
    pub fn other_process_active(&self) -> Result<bool, MttVddOpError> {
        if self.lock_inner()?.owner_lease.is_some() {
            return Ok(false);
        }
        match self.locks.probe_owner_busy_existing() {
            Ok(busy) => Ok(busy),
            Err(LockAttemptError::WouldBlock) => Ok(true),
            Err(LockAttemptError::Io(err)) => Err(err),
        }
    }

    /// 查询目标硬件 ID 设备节点的 PnP 状态。
    pub fn query_pnp_state(&self) -> Result<MttVddPnpState, MttVddOpError> {
        self.pnp.query_state(&self.config.hardware_id)
    }

    /// 枚举当前宿主中严格匹配 MttVDD 的显示输出（保持系统枚举顺序）。
    pub(super) fn enumerate_mtt_outputs(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError> {
        Ok(self
            .displays
            .enumerate_adapters()?
            .into_iter()
            .filter(is_mtt_vdd_display_adapter)
            .collect())
    }

    /// 防黑屏守卫：仅当存在其它活跃物理屏或非 MttVDD 显示输出时才允许停用 MttVDD。
    pub fn ensure_not_last_display(&self) -> Result<(), MttVddOpError> {
        let adapters = self.displays.enumerate_adapters()?;
        if adapters.iter().any(|adapter| {
            adapter.active && !adapter.mirroring_driver && !is_mtt_vdd_display_adapter(adapter)
        }) {
            return Ok(());
        }
        Err(MttVddOpError::WouldBlackout(
            "MttVDD 是宿主机当前唯一活跃显示输出，已拒绝停用以防止无头黑屏".to_owned(),
        ))
    }

    /// 非末屏分离守卫：只要目标输出不是系统中唯一活跃显示（还有其它物理屏或 MttVDD 屏），
    /// 就允许在独占事务下分离该目标；否则在触碰 CCD 前拒绝以防黑屏。
    pub fn ensure_target_not_last_display(&self, target_device: &str) -> Result<(), MttVddOpError> {
        let target = target_device.trim();
        let adapters = self.displays.enumerate_adapters()?;
        let has_other_active = adapters.iter().any(|adapter| {
            adapter.active
                && !adapter.mirroring_driver
                && !(is_mtt_vdd_display_adapter(adapter)
                    && adapter.device_name.eq_ignore_ascii_case(target))
        });
        if has_other_active {
            return Ok(());
        }
        Err(MttVddOpError::WouldBlackout(format!(
            "MttVDD 输出 {target} 是宿主机当前唯一活跃显示，已拒绝分离以防止无头黑屏"
        )))
    }

    /// 零闪屏复用探测：驱动已启用、XML 屏数与目标一致且恰好存在一个未激活的已注册 MttVDD
    /// 输出精确支持请求模式时，允许在独占租约下直接通过 CCD 复用而不改写 XML 或重启 PnP。
    pub(super) fn find_reuse_candidate(
        &self,
        count: u8,
        requested_mode: (u32, u32, u16),
        tracked_outputs: &[String],
    ) -> Result<Option<DisplayAdapterInfo>, MttVddOpError> {
        let (width, height, refresh_hz) = requested_mode;
        if width == 0 || height == 0 || refresh_hz == 0 {
            return Ok(None);
        }
        if self.query_pnp_state()? != MttVddPnpState::Enabled {
            return Ok(None);
        }
        let Some(xml) = read_mtt_vdd_settings_xml(&self.config.xml_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?
        else {
            return Ok(None);
        };
        let Ok(xml_count) = crate::platform::win_mtt_settings::parse_mtt_vdd_settings_count(&xml)
        else {
            return Ok(None);
        };
        if xml_count == 0 || xml_count != count {
            return Ok(None);
        }
        let outputs = self.enumerate_mtt_outputs()?;
        let unused: Vec<&DisplayAdapterInfo> = outputs
            .iter()
            .filter(|adapter| {
                !adapter.device_name.trim().is_empty()
                    && !adapter.active
                    && !adapter.mirroring_driver
                    && !tracked_outputs
                        .iter()
                        .any(|tracked| tracked.eq_ignore_ascii_case(&adapter.device_name))
            })
            .collect();
        if unused.len() != 1 {
            return Ok(None);
        }
        let candidate = unused[0];
        let modes = self.displays.supported_modes(&candidate.device_name)?;
        if modes
            .iter()
            .any(|mode| (mode.width, mode.height, mode.refresh_hz) == (width, height, refresh_hz))
        {
            Ok(Some(candidate.clone()))
        } else {
            Ok(None)
        }
    }
}

impl Drop for MttVddPool {
    /// 释放进程持锁句柄；内核同时会在进程崩溃时自动回收全部锁。
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.owner_lease = None;
        }
    }
}
