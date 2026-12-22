//! 账本生命周期：冷启动残留自愈、Windows 用户态/服务态交接（`HostServiceTakeover`）。
//!
//! 交接协议：旧持有者 `begin_handoff` 写入带截止时间的交接标记并冻结；新持有者 `start`
//! 发现标记指向自己的类型且未过期，则接手全部记录（epoch+1、清除标记）而不还原窗口，
//! 因此服务态接管用户态 Worker 时不会触发闪回还原。标记过期或指向其他类型则按崩溃残留处理/拒绝。
//!
//! @author kongweiguang

use std::path::Path;

use super::{
    ViewportLedger,
    backend::WindowFitBackend,
    model::{HandoffMark, LedgerConfig, LedgerOwner, OwnerKind},
    schedule::RestoreReport,
    store,
};
use crate::error::InfraError;

/// 启动时对既有账本文件的处置结论。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// 崩溃残留还原清单；空表示没有残留或交接接手。
    pub restored: RestoreReport,
    /// 通过交接协议接手的记录条数（此时不还原任何窗口）。
    pub adopted: usize,
    /// 账本文件已损坏并被改名隔离。
    pub corrupt_quarantined: bool,
}

/// `start` 的返回：就绪的账本与启动处置报告。
#[derive(Debug)]
pub struct StartOutcome {
    pub ledger: ViewportLedger,
    pub report: RecoveryReport,
}

impl ViewportLedger {
    /// 以指定持有者启动账本，自动处理磁盘上已有的账本文件。
    ///
    /// - 无文件：全新账本；
    /// - 有指向自己类型且未过期的交接标记：接手记录，不还原窗口，并立即落盘新 epoch；
    /// - 有指向其他类型且未过期的交接标记：返回冲突，等对方接手；
    /// - 其余（崩溃残留或交接已过期）：按记录还原全部窗口，失败项保留在账本中等待重试。
    ///
    /// 新 epoch 恒为旧文件 epoch+1，因此仍在运行的旧持有者下一次写盘会因 epoch 落后而被拒绝。
    pub fn start(
        path: &Path,
        owner: LedgerOwner,
        config: LedgerConfig,
        backend: &dyn WindowFitBackend,
        now_ms: u64,
    ) -> Result<StartOutcome, InfraError> {
        let loaded = store::load(path)?;
        let mut report = RecoveryReport {
            corrupt_quarantined: loaded.corrupt_moved_to.is_some(),
            ..RecoveryReport::default()
        };
        let Some(file) = loaded.file else {
            return Ok(StartOutcome {
                ledger: Self::new_empty(path, owner, config, 1),
                report,
            });
        };

        let mut ledger = Self::new_empty(path, owner.clone(), config, file.epoch.saturating_add(1));
        for record in file.records {
            ledger.records.insert(record.window_id, record);
        }
        match file.handoff {
            Some(mark) if now_ms <= mark.deadline_ms => {
                if mark.to != owner.kind {
                    return Err(InfraError::Conflict {
                        reason: format!(
                            "The viewport ledger is being handed over to {:?}; the current launcher {:?} cannot take it over",
                            mark.to, owner.kind
                        ),
                    });
                }
                report.adopted = ledger.records.len();
                ledger.persist(now_ms)?;
            }
            _ => {
                report.restored = ledger.restore_all(backend, now_ms)?;
            }
        }
        Ok(StartOutcome { ledger, report })
    }

    /// 发起向 `to` 类型持有者的交接：落盘交接标记并冻结自身，`ttl_ms` 内未被接手则视为崩溃残留。
    ///
    /// 落盘失败时撤销标记并返回错误，保持原持有者继续可用。
    pub fn begin_handoff(
        &mut self,
        to: OwnerKind,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<(), InfraError> {
        self.guard_mutation()?;
        self.ensure_current_owner()?;
        self.handoff = Some(HandoffMark {
            from: self.owner.clone(),
            to,
            deadline_ms: now_ms.saturating_add(ttl_ms),
        });
        self.pending_switch.clear();
        self.grace_deadline_ms = None;
        if let Err(error) = self.persist(now_ms) {
            self.handoff = None;
            return Err(error);
        }
        Ok(())
    }

    /// 取消交接并恢复控制权（接手方迟迟没有出现时使用）；若已被接手则返回冲突。
    pub fn cancel_handoff(&mut self, now_ms: u64) -> Result<(), InfraError> {
        if self.handoff.is_none() {
            return Ok(());
        }
        self.ensure_current_owner()?;
        let previous = self.handoff.take();
        if let Err(error) = self.persist(now_ms) {
            self.handoff = previous;
            return Err(error);
        }
        Ok(())
    }
}
