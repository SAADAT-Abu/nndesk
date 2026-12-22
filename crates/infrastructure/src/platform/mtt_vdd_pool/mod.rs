//! MttVDD cross-process exclusive lease, XML/PnP atomic transactions, zero-flicker reuse and
//! closed-loop rollback lifecycle management.
//!
//! Root cause and constraints:
//! - the old pipe reload command is a no-op, and an enabled `<count>0</count>` is clamped to 1; so
//!   the "pool display count" is modeled
//!   as explicit state: `count >= 1` is only written before a PnP enable transaction, and
//!   `count == 0` only serves as the idle intent paired with `DICS_DISABLE`;
//! - the global XML/PnP display count is inherently a single-writer resource: holding an active
//!   display or running any XML/PnP/reuse transaction must exclusively hold
//!   the active lease and operation gate of `mttvdd.lock`, so two simultaneously active processes
//!   do not break displays or deadlock through each other's PnP restarts;
//! - a failed transaction must roll back XML and PnP state to the pre-operation snapshot; if the
//!   rollback fails too, the recovery journal and in-memory record are kept and
//!   `RollbackPending` returned, never falsely reporting success or wiping the context;
//! - every wait is bounded (6 seconds by default), and the CCD/enumeration/PnP ports can all be
//!   replaced by doubles, so tests never touch real host display devices.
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

/// Cross-process lock file name (in the MttVDD shared config/state directory).
pub const MTT_VDD_LOCK_FILENAME: &str = "mttvdd.lock";

/// Transaction recovery journal file name (exists only during a transaction or after a failed
/// rollback).
pub const MTT_VDD_RECOVERY_FILENAME: &str = "mttvdd.recovery.json";

/// Default maximum wait for the PnP device to come online and display adapters to enumerate (6
/// seconds).
pub const MTT_VDD_PNP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);

/// Default wait poll interval (100 milliseconds).
pub const MTT_VDD_PNP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// MttVDD pool config: XML/lock/recovery journal paths and bounded wait parameters.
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
    /// Derives the lock and recovery journal paths in the same directory from the given
    /// `vdd_settings.xml` path.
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

    /// Explicitly overrides the lock file path (for tests to inject a temp directory).
    pub fn with_lock_path(mut self, lock_path: impl Into<PathBuf>) -> Self {
        self.lock_path = lock_path.into();
        self
    }

    /// Explicitly overrides the bounded wait parameters (tests can shorten timeouts to verify
    /// rollback).
    pub fn with_wait_timeout(mut self, timeout: Duration) -> Self {
        self.wait_timeout = timeout;
        self
    }

    /// Explicitly overrides the wait poll interval.
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Explicitly overrides the hardware ID (default `Root\MttVDD`).
    pub fn with_hardware_id(mut self, hardware_id: impl Into<String>) -> Self {
        self.hardware_id = hardware_id.into();
        self
    }
}

impl Default for MttVddPoolConfig {
    /// Uses the production default `C:\VirtualDisplayDriver\vdd_settings.xml` with the
    /// lock/recovery journal in the same directory.
    fn default() -> Self {
        Self::new(MTT_VDD_DEFAULT_XML_PATH)
    }
}

/// Result of an attach or count change transaction: the new enumerated output name, the old device
/// name reorder mapping and whether it was a zero-flicker reuse.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MttVddCountOutcome {
    pub applied_count: u8,
    pub activated_device: Option<String>,
    pub reused: bool,
    pub rebound: Vec<(String, String)>,
    pub outputs: Vec<String>,
}

/// Idle reclaim result: explicitly distinguishes disabled, already idle and kept for headless
/// anti-black-screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MttVddIdleOutcome {
    AlreadyIdle,
    Disabled,
    KeptAliveHeadless,
}

/// Pure function: aligns old MttVDD output names to the new names after restart in system
/// enumeration order, producing the reorder/rebind mapping.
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

/// Only records reordering for managed slots: prefers keeping bindings that are still online with
/// the same name, assigns missing names in enumeration order to new outputs not yet taken,
/// and also returns the set of new outputs already assigned to old slots (lowercase), so newly
/// attached slots pick from the remaining outputs.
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

/// Returns whether a single adapter output belongs to the `Root\MttVDD` hardware ID (strict prefix
/// match, without parsing nicknames).
pub(super) fn is_mtt_vdd_display_adapter(adapter: &DisplayAdapterInfo) -> bool {
    is_mtt_vdd_adapter_device_id(&adapter.device_id)
}

#[derive(Default)]
pub(super) struct PoolInner {
    owner_lease: Option<LockGuard>,
    pending_recovery: Option<MttVddRecoveryRecord>,
}

/// Exclusive transaction guard: holds the operation gate, and temporarily takes the exclusive
/// active lease on entry when there is no active lease.
pub(super) struct ExclusiveTx {
    gate: Option<LockGuard>,
    new_lease: Option<LockGuard>,
    had_active_lease: bool,
}

impl ExclusiveTx {
    pub(super) fn had_active_lease(&self) -> bool {
        self.had_active_lease
    }

    /// Ends the transaction and decides whether the active lease stays: registers the new lease in
    /// the pool state when keeping an active display, and releases it when zeroing.
    /// If registering/releasing state fails after commit, returns an explicit already-committed
    /// error (never misreported as rolled back); after success the pool's pending recovery cache is
    /// cleared.
    pub(super) fn finish(self, pool: &MttVddPool, keep_active: bool) -> Result<(), MttVddOpError> {
        self.finish_with_pending_policy(pool, keep_active, true)
    }

    /// Ends the transaction when a failed rollback has already registered a pending recovery
    /// record: only the lock and lease state are converged, never clearing `pending_recovery`,
    /// so `pending_recovery()` stays visible until recovery really succeeds.
    pub(super) fn finish_preserving_pending(
        self,
        pool: &MttVddPool,
        keep_active: bool,
    ) -> Result<(), MttVddOpError> {
        self.finish_with_pending_policy(pool, keep_active, false)
    }

    /// Lock and lease convergence implementation; `clear_pending` is only true after a normal
    /// transaction commit or a successful recovery.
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
                        // The commit has taken effect and the screen is activated, so the OS lease
                        // must be kept until the process exits, or the display would lose
                        // protection.
                        std::mem::forget(lease);
                        drop(self.gate.take());
                        return Err(MttVddOpError::RollbackPending(format!(
                            "The MttVDD transaction was committed and the display activated, but registering the occupancy lease failed: {err}"
                        )));
                    }
                }
            } else if clear_pending {
                match pool.lock_inner() {
                    Ok(mut inner) => inner.pending_recovery = None,
                    Err(err) => {
                        drop(self.gate.take());
                        return Err(MttVddOpError::RollbackPending(format!(
                            "The MttVDD transaction was committed, but cleaning up the pool's pending restore cache failed: {err}"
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
                        "The MttVDD transaction was committed to zero, but cleaning up the pool lease state failed: {err}"
                    )));
                }
            }
        }
        drop(self.gate.take());
        Ok(())
    }

    /// When the transaction fails before commit, the newly acquired lease is given up and the gate
    /// released; an existing active lease always stays in the pool state to keep protection.
    pub(super) fn abort(mut self, err: MttVddOpError) -> MttVddOpError {
        drop(self.new_lease.take());
        drop(self.gate.take());
        err
    }
}

/// MttVDD unified lifecycle pool: every external port can be injected, and production assembles the
/// real SetupAPI/CCD implementation.
pub struct MttVddPool {
    config: MttVddPoolConfig,
    pnp: Arc<dyn crate::platform::win_mtt_pnp::MttVddPnpPort>,
    displays: Arc<dyn MttVddDisplayEnumeratorPort>,
    ccd: Arc<dyn MttVddCcdPort>,
    /// Serializes pool changes within the process (I/O under the lock does not hold the internal
    /// state mutex, so queries/logs are not blocked by long waits).
    op_gate: Mutex<()>,
    inner: Mutex<PoolInner>,
    locks: MttVddLock,
}

impl MttVddPool {
    /// Builds a test or production pool instance with every port injected.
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

    /// Builds the production default port assembly (real SetupAPI + host display enumeration + CCD
    /// topology implementation).
    pub fn system() -> Self {
        Self::new(
            MttVddPoolConfig::default(),
            Arc::new(crate::platform::win_mtt_pnp::WindowsMttVddPnpPort),
            Arc::new(SystemMttVddDisplayEnumerator),
            Arc::new(SystemMttVddCcdPort),
        )
    }

    /// Gets a reference to the pool config (for read-only diagnostics).
    pub fn config(&self) -> &MttVddPoolConfig {
        &self.config
    }

    /// Returns the currently kept failure rollback record (not swallowing the failure context, for
    /// upper layer diagnostics and retries).
    pub fn pending_recovery(&self) -> Option<MttVddRecoveryRecord> {
        self.lock_inner()
            .ok()
            .and_then(|inner| inner.pending_recovery.clone())
    }

    /// In-process operation gate, explicitly returning an I/O failure on conflict.
    pub(super) fn lock_operation_gate(&self) -> Result<MutexGuard<'_, ()>, MttVddOpError> {
        self.op_gate.lock().map_err(|_| {
            MttVddOpError::IoFailure("The MttVDD lifecycle operation lock is poisoned".to_owned())
        })
    }

    /// Short critical section internal state lock.
    pub(super) fn lock_inner(&self) -> Result<MutexGuard<'_, PoolInner>, MttVddOpError> {
        self.inner.lock().map_err(|_| {
            MttVddOpError::IoFailure("The MttVDD pool state lock is poisoned".to_owned())
        })
    }

    /// Enters an exclusive transaction: takes the operation gate first, then reuses the existing
    /// active lease or takes the exclusive active lease.
    /// An existing active lease is never released or reacquired, so no rollback/commit window loses
    /// protection.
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

    /// Probes whether another process holds the MttVDD active lease; when this pool holds the lease
    /// itself it is judged that there is no other process.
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

    /// Queries the PnP state of the device node of the target hardware ID.
    pub fn query_pnp_state(&self) -> Result<MttVddPnpState, MttVddOpError> {
        self.pnp.query_state(&self.config.hardware_id)
    }

    /// Enumerates the display outputs in the current host strictly matching MttVDD (keeping the
    /// system enumeration order).
    pub(super) fn enumerate_mtt_outputs(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError> {
        Ok(self
            .displays
            .enumerate_adapters()?
            .into_iter()
            .filter(is_mtt_vdd_display_adapter)
            .collect())
    }

    /// Anti-black-screen guard: MttVDD may only be disabled when other active physical screens or
    /// non-MttVDD display outputs exist.
    pub fn ensure_not_last_display(&self) -> Result<(), MttVddOpError> {
        let adapters = self.displays.enumerate_adapters()?;
        if adapters.iter().any(|adapter| {
            adapter.active && !adapter.mirroring_driver && !is_mtt_vdd_display_adapter(adapter)
        }) {
            return Ok(());
        }
        Err(MttVddOpError::WouldBlackout(
            "MttVDD is the host's only active display output; refused to disable it to prevent a headless black screen".to_owned(),
        ))
    }

    /// Non-last-display detach guard: as long as the target output is not the only active display
    /// in the system (other physical or MttVDD screens remain),
    /// detaching the target under an exclusive transaction is allowed; otherwise it is refused
    /// before touching CCD to prevent a black screen.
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
            "MttVDD output {target} is the host's only active display; refused to detach it to prevent a headless black screen"
        )))
    }

    /// Zero-flicker reuse probe: when the driver is enabled, the XML display count matches the
    /// target and exactly one inactive registered MttVDD
    /// output exactly supports the requested mode, reuse directly through CCD under the exclusive
    /// lease is allowed without rewriting the XML or restarting PnP.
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
    /// Releases the process's lock handles; the kernel also reclaims every lock automatically when
    /// the process crashes.
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.owner_lease = None;
        }
    }
}
