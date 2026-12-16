//! MttVDD 事务快照、恢复日志（独立大尺寸 JSON 上限）与失败回滚闭环。
//!
//! @author kongweiguang

use std::{fs, io::ErrorKind};

use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    platform::{
        mtt_vdd_pool::{ExclusiveTx, MttVddPool},
        win_idd_mtt::MttVddOpError,
        win_mtt_pnp::MttVddPnpState,
        win_mtt_settings::{
            MTT_VDD_RECOVERY_MAX_BYTES, atomic_write_mtt_vdd_settings_xml,
            map_mtt_settings_io_error, read_mtt_recovery_json, read_mtt_vdd_settings_xml,
            validate_mtt_vdd_recovery_path,
        },
    },
    storage::atomic::atomic_write_file,
};

/// 失败回滚记录：保留操作前 XML/PnP/输出快照供下次启动自愈或后续重试精确还原。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MttVddRecoveryRecord {
    pub schema_version: u32,
    pub previous_xml: Option<String>,
    pub previous_pnp: MttVddPnpState,
    pub previous_outputs: Vec<String>,
    pub previous_count: Option<u8>,
    pub reason: String,
}

impl MttVddPool {
    /// 读取持久化事务恢复日志（原始 JSON 独立上限，不受 XML 1 MiB 限制）。
    pub(super) fn read_recovery_journal(
        &self,
    ) -> Result<Option<MttVddRecoveryRecord>, MttVddOpError> {
        match read_mtt_recovery_json(&self.config.recovery_path) {
            Ok(None) => Ok(None),
            Ok(Some(raw)) => serde_json::from_str::<MttVddRecoveryRecord>(&raw)
                .map(Some)
                .map_err(|err| {
                    MttVddOpError::IoFailure(format!(
                        "解析 MttVDD 事务恢复日志 {} 失败：{err}",
                        self.config.recovery_path.display()
                    ))
                }),
            Err(InfraError::StorageIo { source, .. }) if source.kind() == ErrorKind::NotFound => {
                Ok(None)
            }
            Err(err) => Err(map_mtt_settings_io_error(&self.config.recovery_path, err)),
        }
    }

    /// 判断是否存在待恢复事务日志。
    pub(super) fn has_pending_recovery_journal(&self) -> Result<bool, MttVddOpError> {
        Ok(self.read_recovery_journal()?.is_some())
    }

    /// 原子写入事务恢复日志（在任何 XML/PnP 变更之前落盘）。
    pub(super) fn save_recovery_journal(
        &self,
        record: &MttVddRecoveryRecord,
    ) -> Result<(), MttVddOpError> {
        let bytes = serde_json::to_vec_pretty(record).map_err(|err| {
            MttVddOpError::IoFailure(format!("序列化 MttVDD 事务恢复日志失败：{err}"))
        })?;
        if bytes.len() as u64 > MTT_VDD_RECOVERY_MAX_BYTES {
            return Err(MttVddOpError::IoFailure(format!(
                "MttVDD 事务恢复日志超过 {} 字节上限（{} 字节）",
                MTT_VDD_RECOVERY_MAX_BYTES,
                bytes.len()
            )));
        }
        if let Some(parent) = self
            .config
            .recovery_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            && !parent.exists()
        {
            fs::create_dir_all(parent).map_err(|err| {
                map_mtt_settings_io_error(
                    &self.config.recovery_path,
                    InfraError::storage_io("创建恢复日志目录", err),
                )
            })?;
        }
        validate_mtt_vdd_recovery_path(&self.config.recovery_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.recovery_path, err))?;
        atomic_write_file(&self.config.recovery_path, &bytes)
            .map_err(|err| map_mtt_settings_io_error(&self.config.recovery_path, err))
    }

    /// 清理事务恢复日志；失败显式上报，绝不静默遗留旧快照。
    pub(super) fn remove_recovery_journal(&self) -> Result<(), MttVddOpError> {
        validate_mtt_vdd_recovery_path(&self.config.recovery_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.recovery_path, err))?;
        match fs::remove_file(&self.config.recovery_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(map_mtt_settings_io_error(
                &self.config.recovery_path,
                InfraError::storage_io("清理 MttVDD 事务恢复日志", err),
            )),
        }
    }

    /// 在独占事务下尝试恢复遗留事务日志；成功清理并返回 `true`。
    pub(super) fn recover_journal_with_tx(&self, _tx: &ExclusiveTx) -> Result<bool, MttVddOpError> {
        let Some(record) = self.read_recovery_journal()? else {
            return Ok(false);
        };
        {
            let mut inner = self.lock_inner()?;
            inner.pending_recovery = Some(record.clone());
        }
        self.restore_snapshot(&record)?;
        if let Err(err) = self.remove_recovery_journal() {
            return Err(MttVddOpError::RollbackPending(format!(
                "已恢复 MttVDD 快照，但清理事务恢复日志失败（记录保持待自愈）：{err}"
            )));
        }
        let mut inner = self.lock_inner()?;
        inner.pending_recovery = None;
        Ok(true)
    }

    /// 捕获事务前快照：旧 XML 原文、PnP 状态与系统枚举输出顺序。
    pub(super) fn capture_snapshot(&self) -> Result<MttVddRecoveryRecord, MttVddOpError> {
        let previous_xml = read_mtt_vdd_settings_xml(&self.config.xml_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
        let previous_pnp = self.pnp.query_state(&self.config.hardware_id)?;
        let previous_outputs = self
            .enumerate_mtt_outputs()?
            .into_iter()
            .map(|adapter| adapter.device_name)
            .collect();
        let previous_count = previous_xml.as_deref().and_then(|xml| {
            crate::platform::win_mtt_settings::parse_mtt_vdd_settings_count(xml).ok()
        });
        Ok(MttVddRecoveryRecord {
            schema_version: 1,
            previous_xml,
            previous_pnp,
            previous_outputs,
            previous_count,
            reason: String::new(),
        })
    }

    /// 把旧 XML 原子还原到操作前快照；原文件不存在时移除新建文件。
    fn restore_previous_xml(&self, snapshot: &MttVddRecoveryRecord) -> Result<(), MttVddOpError> {
        match snapshot.previous_xml.as_deref() {
            Some(xml) => atomic_write_mtt_vdd_settings_xml(&self.config.xml_path, xml),
            None => {
                crate::platform::win_mtt_settings::validate_mtt_vdd_settings_path(
                    &self.config.xml_path,
                )
                .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                match fs::remove_file(&self.config.xml_path) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(map_mtt_settings_io_error(
                        &self.config.xml_path,
                        InfraError::storage_io("移除新建的 MttVDD 配置文件", err),
                    )),
                }
            }
        }
    }

    /// 一次 PnP 恢复尝试：把设备状态恢复到快照要求（启用旧配置时执行一次重载重启）。
    fn recover_pnp_state(&self, snapshot: &MttVddRecoveryRecord) -> Result<(), MttVddOpError> {
        let current = self.pnp.query_state(&self.config.hardware_id)?;
        match snapshot.previous_pnp {
            MttVddPnpState::Missing => {
                if current == MttVddPnpState::Missing {
                    Ok(())
                } else {
                    Err(MttVddOpError::PnpFailed(
                        "无法恢复原本不存在的 MttVDD 设备节点".to_owned(),
                    ))
                }
            }
            MttVddPnpState::Disabled | MttVddPnpState::Problem => match current {
                MttVddPnpState::Missing | MttVddPnpState::Disabled | MttVddPnpState::Problem => {
                    Ok(())
                }
                MttVddPnpState::Enabled => self.pnp.set_enabled(&self.config.hardware_id, false),
            },
            MttVddPnpState::Enabled => match current {
                MttVddPnpState::Missing => Err(MttVddOpError::PnpFailed(
                    "回滚 MttVDD 启用状态时设备节点缺失".to_owned(),
                )),
                MttVddPnpState::Disabled | MttVddPnpState::Problem => {
                    self.pnp.set_enabled(&self.config.hardware_id, true)
                }
                MttVddPnpState::Enabled => {
                    // 启用态下恢复旧 XML 需要一次 PnP 重启才会被 FinishInit 重新读取。
                    self.pnp.set_enabled(&self.config.hardware_id, false)?;
                    self.pnp.set_enabled(&self.config.hardware_id, true)
                }
            },
        }
    }

    /// 记录失败现场到池内并附带锁中毒信息；绝不静默吞掉状态锁错误。
    fn note_pending_recovery(&self, record: &MttVddRecoveryRecord, message: &mut String) {
        match self.lock_inner() {
            Ok(mut inner) => {
                inner.pending_recovery = Some(MttVddRecoveryRecord {
                    reason: message.clone(),
                    ..record.clone()
                });
            }
            Err(err) => {
                *message = format!("{message}；登记池内待恢复记录失败：{err}");
            }
        }
    }

    /// 使用恢复记录还原 XML 与 PnP 状态；任一步失败都保留记录并返回 `RollbackPending`。
    fn restore_snapshot(&self, snapshot: &MttVddRecoveryRecord) -> Result<(), MttVddOpError> {
        let xml_result = self.restore_previous_xml(snapshot);
        let pnp_result = self.recover_pnp_state(snapshot);
        match (xml_result, pnp_result) {
            (Ok(()), Ok(())) => Ok(()),
            (xml, pnp) => {
                let mut detail = Vec::new();
                if let Err(err) = xml {
                    detail.push(format!("XML 还原失败：{err}"));
                }
                if let Err(err) = pnp {
                    detail.push(format!("PnP 恢复失败：{err}"));
                }
                let mut message = format!(
                    "MttVDD 事务回滚失败，已保留恢复记录等待后续自愈：{}",
                    detail.join("；")
                );
                let record = MttVddRecoveryRecord {
                    reason: message.clone(),
                    ..snapshot.clone()
                };
                if let Err(journal_err) = self.save_recovery_journal(&record) {
                    message = format!("{message}；恢复日志落盘失败：{journal_err}");
                }
                self.note_pending_recovery(&record, &mut message);
                Err(MttVddOpError::RollbackPending(message))
            }
        }
    }

    /// 事务失败闭环：尽力回滚快照，成功后清理日志并按原活动租约状态收敛锁，失败保留记录返回 `RollbackPending`。
    pub(super) fn fail_and_rollback(
        &self,
        tx: ExclusiveTx,
        snapshot: &MttVddRecoveryRecord,
        original: MttVddOpError,
    ) -> MttVddOpError {
        let keep_active = tx.had_active_lease();
        match self.restore_snapshot(snapshot) {
            Ok(()) => match self.remove_recovery_journal() {
                Ok(()) => match tx.finish(self, keep_active) {
                    Ok(()) => original,
                    Err(lock_err) => MttVddOpError::RollbackPending(format!(
                        "{original}；回滚成功但收敛 MttVDD 活动租约失败：{lock_err}"
                    )),
                },
                Err(journal_err) => {
                    let mut message = format!(
                        "{original}；已回滚但清理恢复日志失败（记录已保留）：{journal_err}"
                    );
                    let record = MttVddRecoveryRecord {
                        reason: message.clone(),
                        ..snapshot.clone()
                    };
                    if let Err(save_err) = self.save_recovery_journal(&record) {
                        message = format!("{message}；重写恢复日志失败：{save_err}");
                    }
                    self.note_pending_recovery(&record, &mut message);
                    if let Err(lock_err) = tx.finish_preserving_pending(self, keep_active) {
                        message = format!("{message}；收敛 MttVDD 活动租约失败：{lock_err}");
                    }
                    MttVddOpError::RollbackPending(message)
                }
            },
            Err(rollback_err) => {
                let mut message = format!("{original}；回滚失败：{rollback_err}");
                let record = MttVddRecoveryRecord {
                    reason: message.clone(),
                    ..snapshot.clone()
                };
                if let Err(save_err) = self.save_recovery_journal(&record) {
                    message = format!("{message}；重写恢复日志失败：{save_err}");
                }
                self.note_pending_recovery(&record, &mut message);
                if let Err(lock_err) = tx.finish_preserving_pending(self, keep_active) {
                    message = format!("{message}；收敛 MttVDD 活动租约失败：{lock_err}");
                }
                MttVddOpError::RollbackPending(message)
            }
        }
    }
}
