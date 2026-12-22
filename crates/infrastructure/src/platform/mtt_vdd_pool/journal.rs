//! MttVDD transaction snapshots, the recovery journal (with its own large JSON cap) and the failure
//! rollback closed loop.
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

/// Failure rollback record: keeps the XML/PnP/output snapshot from before the operation for exact
/// restoration on self-healing at the next startup or a later retry.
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
    /// Reads the persisted transaction recovery journal (the raw JSON has its own cap, not bound by
    /// the XML 1 MiB limit).
    pub(super) fn read_recovery_journal(
        &self,
    ) -> Result<Option<MttVddRecoveryRecord>, MttVddOpError> {
        match read_mtt_recovery_json(&self.config.recovery_path) {
            Ok(None) => Ok(None),
            Ok(Some(raw)) => serde_json::from_str::<MttVddRecoveryRecord>(&raw)
                .map(Some)
                .map_err(|err| {
                    MttVddOpError::IoFailure(format!(
                        "Failed to parse the MttVDD transaction recovery journal {}: {err}",
                        self.config.recovery_path.display()
                    ))
                }),
            Err(InfraError::StorageIo { source, .. }) if source.kind() == ErrorKind::NotFound => {
                Ok(None)
            }
            Err(err) => Err(map_mtt_settings_io_error(&self.config.recovery_path, err)),
        }
    }

    /// Returns whether a pending recovery transaction journal exists.
    pub(super) fn has_pending_recovery_journal(&self) -> Result<bool, MttVddOpError> {
        Ok(self.read_recovery_journal()?.is_some())
    }

    /// Atomically writes the transaction recovery journal (persisted before any XML/PnP change).
    pub(super) fn save_recovery_journal(
        &self,
        record: &MttVddRecoveryRecord,
    ) -> Result<(), MttVddOpError> {
        let bytes = serde_json::to_vec_pretty(record).map_err(|err| {
            MttVddOpError::IoFailure(format!(
                "Failed to serialize the MttVDD transaction recovery journal: {err}"
            ))
        })?;
        if bytes.len() as u64 > MTT_VDD_RECOVERY_MAX_BYTES {
            return Err(MttVddOpError::IoFailure(format!(
                "The MttVDD transaction recovery journal exceeds the {}-byte limit ({} bytes)",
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
                    InfraError::storage_io("Creating the recovery journal directory", err),
                )
            })?;
        }
        validate_mtt_vdd_recovery_path(&self.config.recovery_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.recovery_path, err))?;
        atomic_write_file(&self.config.recovery_path, &bytes)
            .map_err(|err| map_mtt_settings_io_error(&self.config.recovery_path, err))
    }

    /// Cleans up the transaction recovery journal; failures are reported explicitly, never silently
    /// leaving an old snapshot behind.
    pub(super) fn remove_recovery_journal(&self) -> Result<(), MttVddOpError> {
        validate_mtt_vdd_recovery_path(&self.config.recovery_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.recovery_path, err))?;
        match fs::remove_file(&self.config.recovery_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(map_mtt_settings_io_error(
                &self.config.recovery_path,
                InfraError::storage_io("Cleaning up the MttVDD transaction recovery journal", err),
            )),
        }
    }

    /// Tries to recover a leftover transaction journal under an exclusive transaction; returns
    /// `true` after cleaning up on success.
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
                "The MttVDD snapshot was restored, but cleaning up the transaction recovery journal failed (the record is kept for self-healing): {err}"
            )));
        }
        let mut inner = self.lock_inner()?;
        inner.pending_recovery = None;
        Ok(true)
    }

    /// Captures the pre-transaction snapshot: the original old XML, the PnP state and the system
    /// enumeration output order.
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

    /// Atomically restores the old XML to the pre-operation snapshot; removes a newly created file
    /// when the original file did not exist.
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
                        InfraError::storage_io(
                            "Removing the newly created MttVDD config file",
                            err,
                        ),
                    )),
                }
            }
        }
    }

    /// One PnP recovery attempt: restores the device state to what the snapshot requires (running
    /// one reload restart when enabling the old config).
    fn recover_pnp_state(&self, snapshot: &MttVddRecoveryRecord) -> Result<(), MttVddOpError> {
        let current = self.pnp.query_state(&self.config.hardware_id)?;
        match snapshot.previous_pnp {
            MttVddPnpState::Missing => {
                if current == MttVddPnpState::Missing {
                    Ok(())
                } else {
                    Err(MttVddOpError::PnpFailed(
                        "Cannot restore an MttVDD device node that did not exist originally"
                            .to_owned(),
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
                    "The device node is missing while rolling back the MttVDD enable state"
                        .to_owned(),
                )),
                MttVddPnpState::Disabled | MttVddPnpState::Problem => {
                    self.pnp.set_enabled(&self.config.hardware_id, true)
                }
                MttVddPnpState::Enabled => {
                    // Restoring the old XML in the enabled state needs one PnP restart for
                    // FinishInit to read it again.
                    self.pnp.set_enabled(&self.config.hardware_id, false)?;
                    self.pnp.set_enabled(&self.config.hardware_id, true)
                }
            },
        }
    }

    /// Records the failure context in the pool with lock poisoning info attached; state lock errors
    /// are never silently swallowed.
    fn note_pending_recovery(&self, record: &MttVddRecoveryRecord, message: &mut String) {
        match self.lock_inner() {
            Ok(mut inner) => {
                inner.pending_recovery = Some(MttVddRecoveryRecord {
                    reason: message.clone(),
                    ..record.clone()
                });
            }
            Err(err) => {
                *message = format!(
                    "{message}; registering the pending restore record in the pool failed: {err}"
                );
            }
        }
    }

    /// Restores XML and PnP state using the recovery record; any failed step keeps the record and
    /// returns `RollbackPending`.
    fn restore_snapshot(&self, snapshot: &MttVddRecoveryRecord) -> Result<(), MttVddOpError> {
        let xml_result = self.restore_previous_xml(snapshot);
        let pnp_result = self.recover_pnp_state(snapshot);
        match (xml_result, pnp_result) {
            (Ok(()), Ok(())) => Ok(()),
            (xml, pnp) => {
                let mut detail = Vec::new();
                if let Err(err) = xml {
                    detail.push(format!("XML restore failed: {err}"));
                }
                if let Err(err) = pnp {
                    detail.push(format!("PnP restore failed: {err}"));
                }
                let mut message = format!(
                    "The MttVDD transaction rollback failed; the restore record is kept for later self-healing: {}",
                    detail.join("; ")
                );
                let record = MttVddRecoveryRecord {
                    reason: message.clone(),
                    ..snapshot.clone()
                };
                if let Err(journal_err) = self.save_recovery_journal(&record) {
                    message =
                        format!("{message}; writing the recovery journal failed: {journal_err}");
                }
                self.note_pending_recovery(&record, &mut message);
                Err(MttVddOpError::RollbackPending(message))
            }
        }
    }

    /// Transaction failure closed loop: rolls back the snapshot as far as possible, cleans up the
    /// journal on success and converges the lock per the original active lease state, keeping the
    /// record and returning `RollbackPending` on failure.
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
                        "{original}; the rollback succeeded but converging the MttVDD active lease failed: {lock_err}"
                    )),
                },
                Err(journal_err) => {
                    let mut message = format!(
                        "{original}; rolled back but cleaning up the recovery journal failed (the record was kept): {journal_err}"
                    );
                    let record = MttVddRecoveryRecord {
                        reason: message.clone(),
                        ..snapshot.clone()
                    };
                    if let Err(save_err) = self.save_recovery_journal(&record) {
                        message =
                            format!("{message}; rewriting the recovery journal failed: {save_err}");
                    }
                    self.note_pending_recovery(&record, &mut message);
                    if let Err(lock_err) = tx.finish_preserving_pending(self, keep_active) {
                        message = format!(
                            "{message}; converging the MttVDD active lease failed: {lock_err}"
                        );
                    }
                    MttVddOpError::RollbackPending(message)
                }
            },
            Err(rollback_err) => {
                let mut message = format!("{original}; rollback failed: {rollback_err}");
                let record = MttVddRecoveryRecord {
                    reason: message.clone(),
                    ..snapshot.clone()
                };
                if let Err(save_err) = self.save_recovery_journal(&record) {
                    message =
                        format!("{message}; rewriting the recovery journal failed: {save_err}");
                }
                self.note_pending_recovery(&record, &mut message);
                if let Err(lock_err) = tx.finish_preserving_pending(self, keep_active) {
                    message =
                        format!("{message}; converging the MttVDD active lease failed: {lock_err}");
                }
                MttVddOpError::RollbackPending(message)
            }
        }
    }
}
