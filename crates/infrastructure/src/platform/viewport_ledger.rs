//! 原物理屏活动窗口就地自适应的 Write-Ahead 账本：先落盘原窗口信息再改窗，崩溃/断网/切窗/交接均可安全还原。
//!
//! 核心不变量：
//! 1. 首次改动任一窗口前，原矩形/最大化态/字号步数/落位尺寸/时间戳必须原子落盘成功，否则拒绝改窗；
//! 2. 实际宽高相对落位尺寸漂移超阈值（Windows 36px / macOS 28pt）即视为用户手动接管，永不再强行改回；
//! 3. 切走目标窗口 1.5s 防抖后还原，断网 15s 宽限期后整体还原，冷启动发现残留账本自动自愈；
//! 4. 用户态 Worker 与服务态宿主靠 owner+epoch+交接标记移交账本，旧持有者冻结且不会误触发闪回还原。
//!
//! 全部时间由调用方以毫秒参数注入，账本本身不读时钟、不起线程，便于纯逻辑测试；
//! 上层应周期性（建议 ≤250ms）调用 [`ViewportLedger::poll`] 驱动到期的防抖与宽限还原。
//!
//! @author kongweiguang

mod backend;
mod controller_loop;
mod fit;
mod lifecycle;
mod model;
mod port_bridge;
mod restore;
mod schedule;
mod store;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub use backend::{UnsupportedWindowFitBackend, WindowFitBackend, create_window_fit_backend};
pub use fit::{FitOutcome, FitRequest};
pub use lifecycle::{RecoveryReport, StartOutcome};
pub use model::{
    DEFAULT_DISCONNECT_GRACE_MS, DEFAULT_HANDOFF_TTL_MS, HandoffMark, IMMEDIATE_RESTORE_GRACE_MS,
    LEDGER_SCHEMA_VERSION, LedgerConfig, LedgerFile, LedgerOwner, MACOS_DRIFT_THRESHOLD,
    MAX_DISCONNECT_GRACE_MS, OwnerKind, PlacedWindowRecord, SWITCH_RESTORE_DEBOUNCE_MS,
    WINDOWS_DRIFT_THRESHOLD, WindowRect, WindowState, ZOOM_STEP_MAX, ZOOM_STEP_MIN, exceeds_drift,
};
pub use port_bridge::{
    HostViewportFitController, VIEWPORT_LEDGER_FILENAME, VIEWPORT_POLL_INTERVAL,
    compute_mobile_target_rect, recover_host_display_and_viewport_on_startup,
    recover_viewport_ledger_on_startup, resolve_shared_viewport_ledger_path,
    resolve_shared_viewport_ledger_path_with_inputs, viewport_ledger_path,
};
pub use restore::RestoreOutcome;
pub use schedule::{DisconnectOutcome, RestoreReport};

use crate::error::InfraError;

/// 视口账本：内存态记录集合 + 磁盘 Write-Ahead 文件 + 防抖/宽限计时器（以注入时间驱动）。
#[derive(Debug)]
pub struct ViewportLedger {
    path: PathBuf,
    config: LedgerConfig,
    owner: LedgerOwner,
    epoch: u64,
    handoff: Option<HandoffMark>,
    records: BTreeMap<u64, PlacedWindowRecord>,
    active_target: Option<u64>,
    pending_switch: BTreeMap<u64, u64>,
    grace_deadline_ms: Option<u64>,
    app_owner: Option<(String, u64)>,
    pending_identity: Option<(u64, String)>,
    app_restore: Option<(u64, u64)>,
    app_restore_exhausted: bool,
}

impl ViewportLedger {
    /// 构造空账本，仅供 `lifecycle` 的启动流程使用；对外必须经 `start` 完成残留自愈或交接。
    fn new_empty(path: &Path, owner: LedgerOwner, config: LedgerConfig, epoch: u64) -> Self {
        Self {
            path: path.to_path_buf(),
            config,
            owner,
            epoch,
            handoff: None,
            records: BTreeMap::new(),
            active_target: None,
            pending_switch: BTreeMap::new(),
            grace_deadline_ms: None,
            app_owner: None,
            pending_identity: None,
            app_restore: None,
            app_restore_exhausted: false,
        }
    }

    /// 账本文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 当前持有者身份。
    pub fn owner(&self) -> &LedgerOwner {
        &self.owner
    }

    /// 当前所有权 epoch；每次冷启动或交接接手都会递增。
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 是否处于「已发起交接、等待接手」的冻结态。
    pub fn is_handing_off(&self) -> bool {
        self.handoff.is_some()
    }

    /// 当前被接管的目标窗口。
    pub fn active_target(&self) -> Option<u64> {
        self.active_target
    }

    /// 读取某窗口的账本记录。
    pub fn record(&self, window_id: u64) -> Option<&PlacedWindowRecord> {
        self.records.get(&window_id)
    }

    /// 迭代全部账本记录（按窗口句柄升序）。
    pub fn records(&self) -> impl Iterator<Item = &PlacedWindowRecord> {
        self.records.values()
    }

    /// 账本中是否没有任何待还原记录。
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// 是否正处于断网 15s 宽限期等待重连状态。
    pub fn is_in_disconnect_grace(&self) -> bool {
        self.grace_deadline_ms.is_some()
    }

    /// 最近一个到期时间（防抖或宽限），供上层决定下一次 `poll` 的唤醒时刻。
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.pending_switch
            .values()
            .copied()
            .chain(self.grace_deadline_ms)
            .chain(self.app_restore.map(|(next, _)| next))
            .min()
    }

    /// 修改账本前的统一准入：交接冻结期拒绝一切变更，避免与接手方双写。
    fn guard_mutation(&self) -> Result<(), InfraError> {
        if self.handoff.is_some() {
            return Err(InfraError::Conflict {
                reason: "The viewport ledger is frozen during handover; refusing to modify windows"
                    .to_owned(),
            });
        }
        Ok(())
    }

    /// 校验磁盘上的账本没有被更新的持有者接手；被取代的旧持有者必须停止一切改窗与还原。
    fn ensure_current_owner(&self) -> Result<(), InfraError> {
        if let Some(disk) = store::peek(&self.path)
            && (disk.epoch > self.epoch || (disk.epoch == self.epoch && disk.owner != self.owner))
        {
            return Err(InfraError::Conflict {
                reason: format!(
                    "The viewport ledger was taken over by the holder of epoch {} (current epoch {}); this instance no longer has control",
                    disk.epoch, self.epoch
                ),
            });
        }
        Ok(())
    }

    /// 把内存记录原子落盘；先校验所有权再写，写盘失败原样返回错误。
    fn persist(&self, now_ms: u64) -> Result<(), InfraError> {
        self.ensure_current_owner()?;
        store::save(&self.path, &self.snapshot(now_ms))
    }

    /// 生成当前落盘快照。
    fn snapshot(&self, now_ms: u64) -> LedgerFile {
        LedgerFile {
            schema_version: LEDGER_SCHEMA_VERSION,
            owner: self.owner.clone(),
            epoch: self.epoch,
            handoff: self.handoff.clone(),
            updated_at_ms: now_ms,
            records: self.records.values().cloned().collect(),
        }
    }
}
