//! MttVDD unified count lifecycle: reuse/attach/scale/zero under an exclusive transaction and
//! recovery of leftover transactions.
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
    /// Completes reuse activation while already holding the exclusive transaction; if enumeration
    /// fails after a successful activation the active lease must be kept to protect the activated
    /// display.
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
                    "MttVDD output {} was activated through CCD, but enumerating outputs after activation failed; the active lease is kept to protect the display: {err}",
                    candidate.device_name
                ))),
                Err(commit_err) => Err(commit_err),
            },
        }
    }

    /// Zero-flicker reuse: under an exclusive transaction, probes the single unused output that
    /// exactly supports the target mode and activates it directly through CCD,
    /// serializing cross-process competition so two processes never claim the same output at the
    /// same time.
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

    /// Attaching a virtual display or changing the count (the target display count must be `>= 1`):
    /// exclusive lease -> (restoring first if a leftover recovery journal exists) -> the reuse fast
    /// path or snapshotting the old XML/PnP -> writing XML -> PnP enable/restart ->
    /// bounded wait for coming online and enumeration -> reordering and rebinding old slots ->
    /// verifying and activating the new output -> keeping the exclusive active lease.
    /// Any failed step rolls back the snapshot and restores the original lock state.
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
                "When enabling the MttVDD driver the target display count must be >= 1 (<count>0</count> is only valid as an idle disable intent)"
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
                "No MttVDD device node with hardware ID {} was found",
                self.config.hardware_id
            ))));
        }
        snapshot.reason = format!(
            "Attaching the MttVDD virtual display to count={count} failed; the original config must be restored"
        );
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

    /// Detaching a virtual display or zeroing when idle:
    /// - takes the exclusive lease first and on the last display path verifies the
    ///   anti-black-screen guard before running the CCD detach; displays are never detached early
    ///   on Busy/black screen protection;
    /// - when other active outputs exist it writes `count=0` and `DICS_DISABLE`, otherwise it keeps
    ///   `count=1` and returns `WouldBlackout`;
    /// - scaling that is not on the last display detaches the target first, then updates XML/PnP
    ///   and reorders/rebinds under the exclusive transaction.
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
            snapshot.reason = "Resetting MttVDD to idle zero failed; the original config and enable state must be restored".to_owned();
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
            // The recovery journal must be persisted before any CCD detach: only then can already
            // removed screens be rolled back from it when a detach fails midway or a later PnP
            // fails.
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

        snapshot.reason = format!(
            "Adjusting the MttVDD display count to {remaining_count} failed; the original config must be restored"
        );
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
        // Same as the last display path: the recovery journal is persisted first, before touching
        // any CCD detach, so detached outputs can be restored from it on failure.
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

    /// Reclaiming managed MttVDD at startup or when the session is idle:
    /// - exclusive lock acquired and other active physical/non-MttVDD outputs exist: CCD detaches
    ///   the active virtual outputs, then writes `count=0` + disables PnP;
    /// - headless single display: keeps `count>=1` enabled (holding the exclusive active lease),
    ///   returning `KeptAliveHeadless`;
    /// - another process still holds the active lease: returns `Busy`, never turning it into a fake
    ///   success.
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
        snapshot.reason = "Reclaiming the idle MttVDD driver failed; the original config and enable state must be restored".to_owned();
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
        // The recovery journal is written before the detach loop: if any detach fails midway the
        // state of detached outputs can be fully rolled back.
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

    /// Recovers a leftover transaction: restores the snapshot under the exclusive lease, keeping
    /// the recovery journal and returning `RollbackPending` on failure.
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
