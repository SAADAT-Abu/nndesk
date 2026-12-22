//! Cross-platform pure Rust state machine for ScreenCaptureKit cursor configuration, shared by the
//! native adapter and regression tests.
//!
//! @author kongweiguang

use nndesk_domain::CursorCaptureMode;

/// The committed mode, handle generation, indeterminate isolation state and recovery confirmation
/// epoch of the SCK cursor config.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SckCursorConfigState {
    committed_mode: CursorCaptureMode,
    indeterminate: bool,
    /// The most recently allocated Objective-C handle generation; it never rolls back after
    /// creation, even if starting fails.
    handle_generation: u64,
    /// The confirmed handle generation `epoch` belongs to, so a new handle's epoch is never
    /// compared with an old handle's.
    confirmed_handle_generation: u64,
    handle_created: bool,
    handle_allocation_pending: bool,
    epoch: u64,
    recovery_confirmed: bool,
}

impl SckCursorConfigState {
    /// Builds the state with the confirmed mode, initial handle generation 1 and native initial
    /// epoch 1.
    pub const fn new(mode: CursorCaptureMode) -> Self {
        Self {
            committed_mode: mode,
            indeterminate: false,
            handle_generation: 1,
            confirmed_handle_generation: 1,
            handle_created: false,
            handle_allocation_pending: false,
            epoch: 1,
            recovery_confirmed: false,
        }
    }

    /// Returns the last confirmed cursor mode.
    pub const fn committed_mode(&self) -> CursorCaptureMode {
        self.committed_mode
    }

    /// Returns the most recently allocated Objective-C handle generation.
    pub const fn handle_generation(&self) -> u64 {
        self.handle_generation
    }

    /// Returns the most recently confirmed native config epoch; it is only comparable within
    /// `confirmed_handle_generation`.
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Registers a new Objective-C handle allocation; the first use takes generation 1, and later
    /// allocations increase strictly.
    /// A failed start also consumes a generation, so the next start cannot reuse an epoch space not
    /// yet confirmed.
    pub fn allocate_handle_generation(&mut self) -> u64 {
        if self.handle_created {
            self.handle_generation = self.handle_generation.saturating_add(1);
        }
        self.handle_created = true;
        self.handle_allocation_pending = true;
        self.recovery_confirmed = false;
        self.handle_generation
    }

    /// On a failed start the pending allocation is ended, keeping the consumed generation and
    /// continuing to isolate the old state.
    pub fn cancel_handle_allocation(&mut self) {
        self.handle_allocation_pending = false;
        self.recovery_confirmed = false;
    }

    /// Queries whether it is currently in the indeterminate isolation state.
    pub const fn is_indeterminate(&self) -> bool {
        self.indeterminate
    }

    /// Compatibility entry: only syncs the currently confirmed handle, refusing confirmation for
    /// pending allocations or generation mismatches.
    pub fn sync_native(
        &mut self,
        mode: CursorCaptureMode,
        indeterminate: bool,
        native_epoch: u64,
    ) -> bool {
        self.sync_native_for_handle(
            self.confirmed_handle_generation,
            mode,
            indeterminate,
            native_epoch,
        )
    }

    /// Syncs the native query result of a given handle; a stale or not yet confirmed handle
    /// generation must not modify the current state.
    /// Recovery within the same handle still requires `native_epoch > self.epoch`.
    pub fn sync_native_for_handle(
        &mut self,
        handle_generation: u64,
        mode: CursorCaptureMode,
        indeterminate: bool,
        native_epoch: u64,
    ) -> bool {
        if self.handle_allocation_pending
            || handle_generation != self.handle_generation
            || handle_generation != self.confirmed_handle_generation
        {
            return false;
        }
        self.sync_native_current(mode, indeterminate, native_epoch)
    }

    /// Confirms that a new Objective-C handle has started and explicitly applied `committed_mode`.
    /// A new handle's native epoch may restart from 1; the first start produces no migration, while
    /// a real replacement sets a one-time
    /// recovery confirmation, for the media runner to advance a brand-new capture epoch and publish
    /// a fresh boundary.
    /// Returns whether this handle transition is accepted; repeated, stale or same-handle
    /// impersonated replacements all return `false`.
    pub fn on_handle_replaced(
        &mut self,
        new_handle_generation: u64,
        native_epoch: u64,
        committed_mode: CursorCaptureMode,
    ) -> bool {
        let initial = !self.handle_created
            && new_handle_generation == self.handle_generation
            && new_handle_generation == self.confirmed_handle_generation;
        let allocated = self.handle_allocation_pending
            && new_handle_generation == self.handle_generation
            && new_handle_generation >= self.confirmed_handle_generation;
        let direct_replacement = new_handle_generation > self.handle_generation;
        if native_epoch == 0 || !(initial || allocated || direct_replacement) {
            return false;
        }

        let replacement =
            new_handle_generation != self.confirmed_handle_generation || self.indeterminate;
        self.handle_created = true;
        self.handle_allocation_pending = false;
        self.handle_generation = new_handle_generation;
        self.confirmed_handle_generation = new_handle_generation;
        self.epoch = native_epoch;
        self.committed_mode = committed_mode;
        self.indeterminate = false;
        self.recovery_confirmed = replacement;
        true
    }

    /// Native state transition within the currently confirmed handle; lifting isolation must still
    /// strictly advance the epoch.
    fn sync_native_current(
        &mut self,
        mode: CursorCaptureMode,
        indeterminate: bool,
        native_epoch: u64,
    ) -> bool {
        if indeterminate {
            self.mark_indeterminate();
            return false;
        }
        let recovering = self.indeterminate;
        if recovering && native_epoch <= self.epoch {
            // The same handle has not provided a new epoch yet, so samples that may still be
            // mixed-mode cannot be let through again.
            return false;
        }
        self.committed_mode = mode;
        self.indeterminate = false;
        self.epoch = self.epoch.max(native_epoch);
        if recovering {
            self.recovery_confirmed = true;
        }
        recovering
    }

    /// After a commit timeout it enters isolation and clears any leftover old recovery
    /// confirmation.
    pub fn mark_indeterminate(&mut self) {
        self.indeterminate = true;
        self.recovery_confirmed = false;
    }

    /// With no active native handle only the mode used by later stream setup is updated, without
    /// pretending the native config was confirmed.
    pub fn confirm_detached(&mut self, mode: CursorCaptureMode) {
        debug_assert!(!self.indeterminate);
        self.committed_mode = mode;
        self.recovery_confirmed = false;
    }

    /// Atomically takes and clears the recovery or replacement confirmation, so the runner advances
    /// the media epoch only once per confirmation.
    pub fn take_recovery_confirmation(&mut self) -> bool {
        std::mem::take(&mut self.recovery_confirmed)
    }

    /// No video samples may be accepted during isolation.
    pub const fn should_accept_sample(&self) -> bool {
        !self.indeterminate
    }

    /// A no-op short circuit is allowed only when confirmed and the target equals the current mode.
    pub fn should_short_circuit(&self, target: CursorCaptureMode) -> bool {
        !self.indeterminate && self.committed_mode == target
    }
}
