//! MttVDD 统一数量生命周期：独占事务下复用/附加/缩放/归零与遗留事务恢复。
//!
//! @author kongweiguang

use crate::platform::{
    mtt_vdd_pool::{
        ExclusiveTx, MttVddCountOutcome, MttVddIdleOutcome, MttVddPool,
        reconcile_tracked_mtt_outputs,
    },
    virtual_display::DisplayAdapterInfo,
    win_idd_driver::VirtualDisplayMountMode,
    win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError},
    win_mtt_pnp::MttVddPnpState,
    win_mtt_settings::{
        atomic_write_mtt_vdd_settings_xml, map_mtt_settings_io_error, parse_mtt_vdd_settings_count,
        patch_mtt_vdd_settings_xml_with_mode, read_mtt_vdd_settings_xml,
    },
};

impl MttVddPool {
    /// 在已持有独占事务时完成复用激活；激活成功后若枚举失败必须保留活动租约保护已激活显示。
    fn finish_reuse_activation(
        &self,
        tx: ExclusiveTx,
        count: u8,
        candidate: DisplayAdapterInfo,
        requested_mode: (u32, u32, u16),
        mode: VirtualDisplayMountMode,
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        let (width, height, refresh_hz) = requested_mode;
        if let Err(err) = self
            .ccd
            .activate(&candidate.device_name, width, height, refresh_hz, mode)
        {
            return Err(tx.abort(err));
        }
        match self.enumerate_mtt_outputs() {
            Ok(outputs) => {
                let output_names = outputs
                    .into_iter()
                    .map(|adapter| adapter.device_name)
                    .collect::<Vec<_>>();
                tx.finish(self, true)?;
                Ok(MttVddCountOutcome {
                    applied_count: count,
                    activated_device: Some(candidate.device_name),
                    reused: true,
                    rebound: Vec::new(),
                    outputs: output_names,
                })
            }
            Err(err) => match tx.finish(self, true) {
                Ok(()) => Err(MttVddOpError::IoFailure(format!(
                    "MttVDD 输出 {} 已通过 CCD 激活，但激活后枚举输出失败；已保留活动租约保护显示：{err}",
                    candidate.device_name
                ))),
                Err(commit_err) => Err(commit_err),
            },
        }
    }

    /// 零闪屏复用：独占事务下探测唯一未使用且精确支持目标模式的输出并直接 CCD 激活，
    /// 序列化跨进程竞争，避免两个进程同时认领同一输出。
    pub fn reuse_existing_output(
        &self,
        requested_mode: (u32, u32, u16),
        mode: VirtualDisplayMountMode,
        tracked_outputs: &[String],
    ) -> Result<Option<MttVddCountOutcome>, MttVddOpError> {
        let _op = self.lock_operation_gate()?;
        let tx = self.begin_exclusive_transaction()?;
        if let Err(err) = self.recover_journal_with_tx(&tx) {
            return Err(tx.abort(err));
        }
        match self.find_reuse_candidate(1, requested_mode, tracked_outputs) {
            Ok(Some(candidate)) => self
                .finish_reuse_activation(tx, 1, candidate, requested_mode, mode)
                .map(Some),
            Ok(None) => {
                let keep_active = tx.had_active_lease();
                tx.finish(self, keep_active)?;
                Ok(None)
            }
            Err(err) => Err(tx.abort(err)),
        }
    }

    /// 附加虚拟屏或数量变更（目标屏数必须 `>= 1`）：
    /// 独占租约 ->（若有遗留恢复日志先还原）-> 复用快速路径或快照旧 XML/PnP -> 写 XML -> PnP 启用/重启 ->
    /// 有界等待上线与枚举 -> 重排重绑旧槽位 -> 校验并激活新输出 -> 保持独占活动租约。
    /// 任一环节失败均回滚快照并恢复原锁状态。
    pub fn attach_display(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
        mode: VirtualDisplayMountMode,
        tracked_outputs: &[String],
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        if count == 0 {
            return Err(MttVddOpError::IoFailure(
                "启用 MttVDD 驱动时目标屏数必须 >= 1（<count>0</count> 仅可作为停用空闲意图）"
                    .to_owned(),
            ));
        }
        let _op = self.lock_operation_gate()?;
        let tx = self.begin_exclusive_transaction()?;
        if let Err(err) = self.recover_journal_with_tx(&tx) {
            return Err(tx.abort(err));
        }
        if let Some(requested) = requested_mode {
            match self.find_reuse_candidate(count, requested, tracked_outputs) {
                Ok(Some(candidate)) => {
                    return self.finish_reuse_activation(tx, count, candidate, requested, mode);
                }
                Ok(None) => {}
                Err(err) => return Err(tx.abort(err)),
            }
        }
        let mut snapshot = match self.capture_snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => return Err(tx.abort(err)),
        };
        if snapshot.previous_pnp == MttVddPnpState::Missing {
            return Err(tx.abort(MttVddOpError::PipeUnavailable(format!(
                "未找到硬件 ID 为 {} 的 MttVDD 设备节点",
                self.config.hardware_id
            ))));
        }
        snapshot.reason = format!("附加 MttVDD 虚拟屏至 count={count} 失败，需恢复原配置");
        if let Err(err) = self.save_recovery_journal(&snapshot) {
            return Err(tx.abort(err));
        }
        let previous_xml = snapshot.previous_xml.clone();
        let new_xml = match self.write_target_xml(count, gpu, requested_mode) {
            Ok(xml) => xml,
            Err(err) => return Err(self.fail_and_rollback(tx, &snapshot, err)),
        };
        let config_changed = previous_xml.as_deref() != Some(new_xml.as_str());
        let count_changed = snapshot.previous_count != Some(count);
        if let Err(err) =
            self.ensure_enabled_with_config(snapshot.previous_pnp, config_changed || count_changed)
        {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        let outputs = match self.wait_for_ready_outputs(count) {
            Ok(outputs) => outputs,
            Err(err) => return Err(self.fail_and_rollback(tx, &snapshot, err)),
        };
        let output_names: Vec<String> = outputs
            .iter()
            .map(|adapter| adapter.device_name.clone())
            .collect();
        let (rebound, used_current) = reconcile_tracked_mtt_outputs(tracked_outputs, &output_names);
        let activated_device = match requested_mode {
            Some((width, height, refresh_hz)) => {
                let new_device = match Self::choose_new_output(&used_current, &outputs) {
                    Ok(name) => name,
                    Err(err) => return Err(self.fail_and_rollback(tx, &snapshot, err)),
                };
                if let Err(err) = self
                    .ccd
                    .activate(&new_device, width, height, refresh_hz, mode)
                {
                    return Err(self.fail_and_rollback(tx, &snapshot, err));
                }
                Some(new_device)
            }
            None => None,
        };
        if let Err(err) = self.remove_recovery_journal() {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        tx.finish(self, true)?;
        Ok(MttVddCountOutcome {
            applied_count: count,
            activated_device,
            reused: false,
            rebound,
            outputs: output_names,
        })
    }

    /// 分离虚拟屏或空闲归零：
    /// - 先独占租约并在末屏路径先验证防黑屏守卫，再执行 CCD 分离；Busy/黑屏保护时绝不提前分离显示；
    /// - 存在其它活跃输出时写 `count=0` 并 `DICS_DISABLE`，否则保留 `count=1` 返回 `WouldBlackout`；
    /// - 非末屏缩放先分离目标，再在独占事务下更新 XML/PnP 并重排重绑。
    pub fn detach_display(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        let _op = self.lock_operation_gate()?;
        let tx = self.begin_exclusive_transaction()?;
        if let Err(err) = self.recover_journal_with_tx(&tx) {
            return Err(tx.abort(err));
        }
        let mut snapshot = match self.capture_snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => return Err(tx.abort(err)),
        };
        let target_device = target_device.filter(|name| !name.trim().is_empty());
        let current_pnp = match self.pnp.query_state(&self.config.hardware_id) {
            Ok(state) => state,
            Err(err) => return Err(tx.abort(err)),
        };

        if remaining_count == 0 {
            snapshot.reason = "MttVDD 空闲归零失败，需恢复原配置与启用状态".to_owned();
            if current_pnp != MttVddPnpState::Enabled {
                if let Err(err) = self.save_recovery_journal(&snapshot) {
                    return Err(tx.abort(err));
                }
                let converge = (|| -> Result<(), MttVddOpError> {
                    if current_pnp == MttVddPnpState::Problem {
                        self.pnp.set_enabled(&self.config.hardware_id, false)?;
                        self.wait_for_disabled()?;
                    }
                    if let Some(existing) = read_mtt_vdd_settings_xml(&self.config.xml_path)
                        .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?
                    {
                        let parsed = parse_mtt_vdd_settings_count(&existing)
                            .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                        if parsed != 0 {
                            let patched = patch_mtt_vdd_settings_xml_with_mode(&existing, 0, None)
                                .map_err(|err| {
                                    map_mtt_settings_io_error(&self.config.xml_path, err)
                                })?;
                            atomic_write_mtt_vdd_settings_xml(&self.config.xml_path, &patched)?;
                        }
                    }
                    Ok(())
                })();
                if let Err(err) = converge {
                    return Err(self.fail_and_rollback(tx, &snapshot, err));
                }
                if let Err(err) = self.remove_recovery_journal() {
                    return Err(self.fail_and_rollback(tx, &snapshot, err));
                }
                tx.finish(self, false)?;
                return Ok(MttVddCountOutcome {
                    applied_count: 0,
                    activated_device: None,
                    reused: false,
                    rebound: Vec::new(),
                    outputs: Vec::new(),
                });
            }
            match self.ensure_not_last_display() {
                Ok(()) => {}
                Err(MttVddOpError::WouldBlackout(reason)) => {
                    if let Err(err) = self.ensure_keepalive_count_one(&snapshot) {
                        return Err(tx.abort(err));
                    }
                    tx.finish(self, true)?;
                    return Err(MttVddOpError::WouldBlackout(reason));
                }
                Err(err) => return Err(tx.abort(err)),
            }
            // 恢复日志必须先于任何 CCD 分离落盘：分离中途或后续 PnP 失败时才能据此回滚已拆屏幕。
            if let Err(err) = self.save_recovery_journal(&snapshot) {
                return Err(tx.abort(err));
            }
            if let Some(device) = target_device
                && let Err(err) = self.ccd.detach(device)
            {
                return Err(self.fail_and_rollback(tx, &snapshot, err));
            }
            if let Err(err) = self.write_target_xml(0, gpu, None) {
                return Err(self.fail_and_rollback(tx, &snapshot, err));
            }
            if let Err(err) = self.pnp.set_enabled(&self.config.hardware_id, false) {
                return Err(self.fail_and_rollback(tx, &snapshot, err));
            }
            if let Err(err) = self.wait_for_disabled() {
                return Err(self.fail_and_rollback(tx, &snapshot, err));
            }
            if let Err(err) = self.remove_recovery_journal() {
                return Err(self.fail_and_rollback(tx, &snapshot, err));
            }
            tx.finish(self, false)?;
            return Ok(MttVddCountOutcome {
                applied_count: 0,
                activated_device: None,
                reused: false,
                rebound: Vec::new(),
                outputs: Vec::new(),
            });
        }

        snapshot.reason = format!("调整 MttVDD 屏数至 {remaining_count} 失败，需恢复原配置");
        let mut detach_target: Option<&str> = None;
        if let Some(device) = target_device {
            let target_active = current_pnp == MttVddPnpState::Enabled
                && match self.enumerate_mtt_outputs() {
                    Ok(outputs) => outputs.iter().any(|adapter| {
                        adapter.active && adapter.device_name.eq_ignore_ascii_case(device)
                    }),
                    Err(err) => return Err(tx.abort(err)),
                };
            if target_active {
                if let Err(err) = self.ensure_target_not_last_display(device) {
                    return Err(tx.abort(err));
                }
                detach_target = Some(device);
            }
        }
        // 与末屏路径一致：先落盘恢复日志，再触碰任何 CCD 分离，失败时据此还原已分离输出。
        if let Err(err) = self.save_recovery_journal(&snapshot) {
            return Err(tx.abort(err));
        }
        if let Some(device) = detach_target
            && let Err(err) = self.ccd.detach(device)
        {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        let previous_xml = snapshot.previous_xml.clone();
        let new_xml = match self.write_target_xml(remaining_count, gpu, None) {
            Ok(xml) => xml,
            Err(err) => return Err(self.fail_and_rollback(tx, &snapshot, err)),
        };
        let config_changed = previous_xml.as_deref() != Some(new_xml.as_str());
        let count_changed = snapshot.previous_count != Some(remaining_count);
        if let Err(err) =
            self.ensure_enabled_with_config(snapshot.previous_pnp, config_changed || count_changed)
        {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        let outputs = match self.wait_for_ready_outputs(remaining_count) {
            Ok(outputs) => outputs,
            Err(err) => return Err(self.fail_and_rollback(tx, &snapshot, err)),
        };
        let output_names: Vec<String> = outputs
            .iter()
            .map(|adapter| adapter.device_name.clone())
            .collect();
        let (rebound, _) = reconcile_tracked_mtt_outputs(tracked_outputs, &output_names);
        if let Err(err) = self.remove_recovery_journal() {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        tx.finish(self, true)?;
        Ok(MttVddCountOutcome {
            applied_count: remaining_count,
            activated_device: None,
            reused: false,
            rebound,
            outputs: output_names,
        })
    }

    /// 启动或会话空闲时的托管 MttVDD 回收：
    /// - 独占锁成功且存在其它活跃物理/非 MttVDD 输出：CCD 分离活跃虚拟输出后写 `count=0` + 停用 PnP；
    /// - 无头唯一显示：保留 `count>=1` 且保持启用（持有独占活动租约），返回 `KeptAliveHeadless`；
    /// - 其它进程仍持有活动租约：返回 `Busy`，绝不转为假成功。
    pub fn reclaim_idle(&self) -> Result<MttVddIdleOutcome, MttVddOpError> {
        let _op = self.lock_operation_gate()?;
        if self.lock_inner()?.owner_lease.is_some() {
            return Ok(MttVddIdleOutcome::AlreadyIdle);
        }
        let tx = self.begin_exclusive_transaction()?;
        if let Err(err) = self.recover_journal_with_tx(&tx) {
            return Err(tx.abort(err));
        }
        let current_pnp = match self.pnp.query_state(&self.config.hardware_id) {
            Ok(state) => state,
            Err(err) => return Err(tx.abort(err)),
        };
        if current_pnp != MttVddPnpState::Enabled {
            let converge = (|| -> Result<(), MttVddOpError> {
                if current_pnp == MttVddPnpState::Problem {
                    self.pnp.set_enabled(&self.config.hardware_id, false)?;
                    self.wait_for_disabled()?;
                }
                if let Some(existing) = read_mtt_vdd_settings_xml(&self.config.xml_path)
                    .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?
                {
                    let parsed = parse_mtt_vdd_settings_count(&existing)
                        .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                    if parsed != 0 {
                        let patched = patch_mtt_vdd_settings_xml_with_mode(&existing, 0, None)
                            .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                        atomic_write_mtt_vdd_settings_xml(&self.config.xml_path, &patched)?;
                    }
                }
                Ok(())
            })();
            if let Err(err) = converge {
                return Err(tx.abort(err));
            }
            tx.finish(self, false)?;
            return Ok(MttVddIdleOutcome::AlreadyIdle);
        }
        let mut snapshot = match self.capture_snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => return Err(tx.abort(err)),
        };
        snapshot.reason = "回收空闲 MttVDD 驱动失败，需恢复原配置与启用状态".to_owned();
        match self.ensure_not_last_display() {
            Ok(()) => {}
            Err(MttVddOpError::WouldBlackout(_)) => {
                if let Err(err) = self.ensure_keepalive_count_one(&snapshot) {
                    return Err(tx.abort(err));
                }
                tx.finish(self, true)?;
                return Ok(MttVddIdleOutcome::KeptAliveHeadless);
            }
            Err(err) => return Err(tx.abort(err)),
        }
        let active_outputs: Vec<String> = match self.enumerate_mtt_outputs() {
            Ok(outputs) => outputs
                .into_iter()
                .filter(|adapter| adapter.active && !adapter.mirroring_driver)
                .map(|adapter| adapter.device_name)
                .collect(),
            Err(err) => return Err(tx.abort(err)),
        };
        // 循环分离前先写恢复日志：中途任一 detach 失败都能完整回滚已分离输出的状态。
        if let Err(err) = self.save_recovery_journal(&snapshot) {
            return Err(tx.abort(err));
        }
        for device in active_outputs {
            if let Err(err) = self.ccd.detach(&device) {
                return Err(self.fail_and_rollback(tx, &snapshot, err));
            }
        }
        if let Err(err) = self.write_target_xml(0, None, None) {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        if let Err(err) = self.pnp.set_enabled(&self.config.hardware_id, false) {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        if let Err(err) = self.wait_for_disabled() {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        if let Err(err) = self.remove_recovery_journal() {
            return Err(self.fail_and_rollback(tx, &snapshot, err));
        }
        tx.finish(self, false)?;
        Ok(MttVddIdleOutcome::Disabled)
    }

    /// 恢复遗留事务：独占租约下还原快照，失败保持恢复日志并返回 `RollbackPending`。
    pub fn recover_pending(&self) -> Result<bool, MttVddOpError> {
        let _op = self.lock_operation_gate()?;
        if !self.has_pending_recovery_journal()? {
            let mut inner = self.lock_inner()?;
            inner.pending_recovery = None;
            return Ok(false);
        }
        let tx = self.begin_exclusive_transaction()?;
        let keep_active = tx.had_active_lease();
        match self.recover_journal_with_tx(&tx) {
            Ok(restored) => {
                tx.finish(self, keep_active)?;
                Ok(restored)
            }
            Err(err) => Err(tx.abort(err)),
        }
    }
}
