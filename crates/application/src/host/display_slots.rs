//! Multi-slot virtual display state machine and multi-display split-window subscription set for a
//! single host session.
//!
//! Strictly enforced invariants:
//! 1. at most `MAX_EXTEND_VIRTUAL_DISPLAYS = 3` manual extended virtual displays (slots `0..3`),
//!    and attaching a new slot never tears down an existing one;
//! 2. physical displays + active virtual displays are capped at `MAX_TOTAL_DISPLAYS = 5`;
//! 3. the "super display" (`VirtualDisplayMode::SuperScreenExclusive`) and extended virtual
//!    displays are explicitly mutually exclusive, and the physical topology is fully restored in
//!    reverse order on exit or disconnect.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use nndesk_domain::{
    MAX_EXTEND_VIRTUAL_DISPLAYS, MAX_TOTAL_DISPLAYS, StreamProfile, VirtualDisplayMode,
};
use nndesk_protocol::DisplayDescriptor;

use crate::{
    error::AppError,
    host::slot_ownership::is_opaque_display_token,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};

/// Sentinel value meaning "pick the first free extended virtual display slot automatically".
pub const AUTO_VIRTUAL_DISPLAY_SLOT: u8 = u8::MAX;

/// Multi-slot virtual displays and multi-display stream subscriptions held by a single inbound
/// remote session.
#[derive(Clone, Debug, Default)]
pub struct SessionVirtualDisplaySlots {
    extend_slots: BTreeMap<u8, VirtualDisplayHandle>,
    super_screen: Option<VirtualDisplayHandle>,
    subscribed_displays: BTreeMap<u16, StreamProfile>,
}

impl SessionVirtualDisplaySlots {
    /// Creates the initial session topology state, registering the negotiated primary display in
    /// the subscription table by default.
    pub fn with_primary_subscription(display_id: u16, profile: StreamProfile) -> Self {
        let mut subscribed_displays = BTreeMap::new();
        subscribed_displays.insert(display_id, profile);
        Self {
            extend_slots: BTreeMap::new(),
            super_screen: None,
            subscribed_displays,
        }
    }

    /// Returns every virtual display handle the session currently has active (extended slots and
    /// super display).
    pub fn active_handles(&self) -> Vec<VirtualDisplayHandle> {
        let mut out: Vec<VirtualDisplayHandle> = self.extend_slots.values().cloned().collect();
        if let Some(super_handle) = &self.super_screen {
            out.push(super_handle.clone());
        }
        out
    }

    /// Returns the number of extended virtual display slots currently active.
    pub fn extend_count(&self) -> usize {
        self.extend_slots.len()
    }

    /// Returns whether the session is currently in exclusive super display mode.
    pub fn is_super_screen_active(&self) -> bool {
        self.super_screen.is_some()
    }

    /// Returns whether this session already occupies the given extended virtual display slot.
    pub(crate) fn has_extend_slot(&self, slot: u8) -> bool {
        self.extend_slots.contains_key(&slot)
    }

    /// Once the host polls the real DXGI/OS `display_id`, rebinds the matching virtual display
    /// handle and split-window subscriptions from the driver's temporary ID to the real one.
    ///
    /// Design intent: the `display_id` in driver handles returned by Windows pre-attached virtual
    /// adapters, multi-display hosts or macOS `CGVirtualDisplay`
    /// often differs from the 0-based DXGI/OS enumeration index; rebinding promptly guarantees
    /// later `DetachVirtualDisplay { display_id }` hits exactly.
    pub(crate) fn rebind_display_id(&mut self, old_display_id: u16, new_display_id: u16) -> bool {
        if old_display_id == new_display_id {
            return false;
        }
        let mut updated = false;
        if let Some(super_handle) = self.super_screen.as_mut()
            && super_handle.display_id == old_display_id
        {
            super_handle.display_id = new_display_id;
            updated = true;
        }
        for handle in self.extend_slots.values_mut() {
            if handle.display_id == old_display_id {
                handle.display_id = new_display_id;
                updated = true;
            }
        }
        if updated && let Some(profile) = self.subscribed_displays.remove(&old_display_id) {
            self.subscribed_displays
                .entry(new_display_id)
                .or_insert(profile);
        }
        updated
    }

    /// Before aligning topology IDs, syncs the old-to-new output name mapping produced by an
    /// underlying PnP restart into the stored handle tokens,
    /// so a handle still carrying its pre-restart `\\.\DISPLAY#` name can still claim the new ID by
    /// stable device identity.
    pub(crate) fn apply_device_rebindings(&mut self, rebindings: &[(String, String)]) {
        if rebindings.is_empty() {
            return;
        }
        for handle in self
            .super_screen
            .iter_mut()
            .chain(self.extend_slots.values_mut())
        {
            rewrite_handle_device_rebinding(handle, rebindings);
        }
    }

    /// Aligns the real `display_id` of every active virtual display handle using device names (e.g.
    /// `\\.\DISPLAY2`) from the latest system display topology,
    /// returning every remapped `(old_id, new_id)` pair so upper layers can sync the active display
    /// ID.
    ///
    /// Design intent: when an earlier virtual display among several extended ones is closed,
    /// Windows DXGI/GDI renumbers the remaining active displays from 0;
    /// correcting `handle.display_id` and split-window subscription mappings by device name
    /// prevents ID drift when the remaining virtual displays are closed later.
    ///
    /// Uniqueness constraint (root-cause fix): the ID is the unique key for rebinding,
    /// unsubscribing and lookup by id. If an earlier virtual display is offline, unconfirmed or
    /// timed out
    /// while another display (including a newly hot-plugged physical display or another session's
    /// display) took its old ID, the online display must keep its ID
    /// and this handle yields to a reserved per-slot placeholder ID; otherwise a later remap would
    /// move the online display's main stream and subscriptions to this handle,
    /// and rollback would delete subscriptions by the same ID. Only the existing identity contract
    /// for "synthetic displays with nameless handles" and legacy opaque tokens is kept.
    pub(crate) fn reconcile_display_ids(
        &mut self,
        displays: &[DisplayDescriptor],
    ) -> Vec<(u16, u16)> {
        // (slot, old ID, the real ID with exactly one match in the enumeration, whether the online
        // synthetic ID may be kept),
        // in exactly the same order as the later handle writes.
        let entries: Vec<(u8, u16, Option<u16>, bool)> = self
            .super_screen
            .iter()
            .chain(self.extend_slots.values())
            .map(|handle| {
                let target = handle
                    .device_name()
                    .and_then(|name| unique_virtual_display_id(displays, name));
                let keeps_online = owns_synthetic_display_entry(handle, displays);
                (handle.slot, handle.display_id, target, keeps_online)
            })
            .collect();
        // Every online display ID (including physical displays and other sessions' displays) must
        // be preserved: an unconfirmed/offline handle's old ID
        // can only yield if an online display is using it; otherwise the next step would move that
        // display's main stream and subscriptions to this handle.
        let online_ids: BTreeSet<u16> = displays.iter().map(|display| display.id).collect();
        let mut claimed: BTreeSet<u16> = BTreeSet::new();
        // Online displays claim real IDs first; when duplicate names make several displays claim
        // the same ID, the later one yields.
        let mut assigned: Vec<Option<u16>> =
            entries.iter().map(|(_, _, target, _)| *target).collect();
        for (index, (_, _, target, _)) in entries.iter().enumerate() {
            if let Some(id) = target
                && !claimed.insert(*id)
            {
                assigned[index] = None;
            }
        }
        let mut finals: Vec<u16> = Vec::with_capacity(entries.len());
        for (index, (slot, old, _, keeps_online)) in entries.iter().enumerate() {
            let final_id = match assigned[index] {
                Some(id) => id,
                // The old ID is kept when no other handle uses it and (it is offline, or it belongs
                // to its own synthetic description);
                // otherwise a reserved placeholder ID isolated from all online IDs is used instead
                // (the old ID is kept when no candidate is available, never silently dropping the
                // handle).
                None if !claimed.contains(old) && (!online_ids.contains(old) || *keeps_online) => {
                    *old
                }
                None => reserved_display_id(*slot, |id| {
                    claimed.contains(&id) || online_ids.contains(&id)
                })
                .unwrap_or(*old),
            };
            claimed.insert(final_id);
            finals.push(final_id);
        }
        let remapped: Vec<(u16, u16)> = entries
            .iter()
            .zip(finals.iter())
            .filter(|((_, old, _, _), new)| old != *new)
            .map(|((_, old, _, _), new)| (*old, *new))
            .collect();
        if remapped.is_empty() {
            return remapped;
        }
        // Handles are written in order first and subscriptions moved all at once afterwards,
        // supporting reorders where targets A and B take each other's IDs.
        let mut cursor = finals.into_iter();
        if let Some(handle) = self.super_screen.as_mut()
            && let Some(id) = cursor.next()
        {
            handle.display_id = id;
        }
        for handle in self.extend_slots.values_mut() {
            if let Some(id) = cursor.next() {
                handle.display_id = id;
            }
        }
        let mut migrated = Vec::new();
        for &(old_id, new_id) in &remapped {
            if let Some(profile) = self.subscribed_displays.remove(&old_id) {
                migrated.push((new_id, profile));
            }
        }
        for (new_id, profile) in migrated {
            self.subscribed_displays.entry(new_id).or_insert(profile);
        }
        remapped
    }

    /// Once the topology refreshes, stale handles holding old IDs are excluded by device name;
    /// before enumeration finishes, newly attached slots stay protected.
    pub(crate) fn contains_display_id(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> bool {
        self.find_display_handle(display_id, live).is_some()
    }

    /// The ownership check and the actual detach must select the same device, so an old slot cannot
    /// match ahead of the renumbered online device.
    /// When the host synthesizes topology the display name is not a device name; only a registered
    /// opaque token may match the full placeholder name and model of that ID.
    fn find_display_handle(
        &self,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Option<&VirtualDisplayHandle> {
        self.super_screen
            .iter()
            .chain(self.extend_slots.values())
            .find(|handle| {
                handle.display_id == display_id
                    && live.is_none_or(|display| {
                        display.is_virtual
                            && (handle
                                .device_name()
                                .is_none_or(|name| name.eq_ignore_ascii_case(&display.name))
                                || (display.model_name.as_deref() == Some("nnDesk Virtual")
                                    && is_opaque_display_token(&handle.token)
                                    && display.name
                                        == format!("NNDesk Virtual Display #{display_id}")))
                    })
            })
    }

    /// On reconnect of a new session, re-adopts virtual display handles kept earlier by "keep
    /// virtual displays after remote control disconnects",
    /// returning `(adopted, still_retained, discarded_offline)`.
    ///
    /// Strict safety constraints:
    /// 1. only adopts virtual displays whose online identity is confirmed exactly by stable device
    ///    name in `live_displays`, refreshing to the live `display_id`;
    ///    if the original device is offline or was removed externally (even if the old numeric ID
    ///    is reused by another display), it is never adopted by old ID
    ///    and goes into `discarded_offline` so the caller can log a warning and clean up;
    /// 2. if the target slot or exclusive super display is held by another active session
    ///    (ownership conflict), it is never taken over and the handle is never lost;
    ///    it is put back as-is in `still_retained` for upper layers to return to
    ///    `retained_virtual_displays`.
    pub(crate) fn adopt_retained_handles(
        &mut self,
        handles: Vec<VirtualDisplayHandle>,
        live_displays: &[DisplayDescriptor],
        occupied_extend_slots: &BTreeSet<u8>,
        other_session_has_super_screen: bool,
        other_session_has_any_virtual: bool,
    ) -> (
        Vec<VirtualDisplayHandle>,
        Vec<VirtualDisplayHandle>,
        Vec<VirtualDisplayHandle>,
    ) {
        let mut adopted = Vec::new();
        let mut still_retained = Vec::new();
        let mut discarded_offline = Vec::new();
        for mut handle in handles {
            let Some(dev) = handle.device_name() else {
                discarded_offline.push(handle);
                continue;
            };
            let Some(live) = live_displays
                .iter()
                .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(dev))
            else {
                // The original virtual display is offline or was removed externally: reported
                // explicitly in discarded_offline, so reusing the old ID never touches another
                // display.
                discarded_offline.push(handle);
                continue;
            };
            handle.display_id = live.id;
            match handle.mode {
                VirtualDisplayMode::SuperScreenExclusive => {
                    if other_session_has_any_virtual
                        || self.super_screen.is_some()
                        || !self.extend_slots.is_empty()
                    {
                        still_retained.push(handle);
                    } else {
                        self.super_screen = Some(handle.clone());
                        adopted.push(handle);
                    }
                }
                VirtualDisplayMode::Extend => {
                    if usize::from(handle.slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                        discarded_offline.push(handle);
                        continue;
                    }
                    if other_session_has_super_screen
                        || occupied_extend_slots.contains(&handle.slot)
                        || self.super_screen.is_some()
                        || self.extend_slots.contains_key(&handle.slot)
                    {
                        still_retained.push(handle);
                    } else {
                        self.extend_slots.insert(handle.slot, handle.clone());
                        adopted.push(handle);
                    }
                }
            }
        }
        (adopted, still_retained, discarded_offline)
    }

    /// Only removes the handles to restore; unsubscribing waits until the driver succeeds and the
    /// topology is checked, so a new display reusing the old ID keeps its subscription.
    pub(crate) fn take_all_handles_for_teardown(
        &mut self,
    ) -> (
        Option<VirtualDisplayHandle>,
        Vec<(u8, VirtualDisplayHandle)>,
    ) {
        let super_handle = self.super_screen.take();
        let extend_handles = std::mem::take(&mut self.extend_slots)
            .into_iter()
            .rev()
            .collect();
        (super_handle, extend_handles)
    }

    /// Subscriptions of failed items are always kept, so restoring the handle is enough to retry in
    /// the original slot.
    pub(crate) fn restore_handle_after_failed_teardown(&mut self, handle: VirtualDisplayHandle) {
        match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                self.super_screen = Some(handle);
            }
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(handle.slot, handle);
            }
        }
    }

    /// Returns a snapshot of every subscribed `(display_id -> StreamProfile)` mapping within the
    /// single session.
    pub fn subscribed_displays(&self) -> &BTreeMap<u16, StreamProfile> {
        &self.subscribed_displays
    }

    /// Registers or updates the split-window video stream subscription of a single display.
    pub fn subscribe_display(
        &mut self,
        display_id: u16,
        profile: StreamProfile,
    ) -> Result<(), AppError> {
        profile.validate()?;
        self.subscribed_displays.insert(display_id, profile);
        Ok(())
    }

    /// Unsubscribes a secondary display's video stream (called when its standalone window closes,
    /// without affecting the main session or other subscribed displays).
    pub fn unsubscribe_display(&mut self, display_id: u16) -> bool {
        self.subscribed_displays.remove(&display_id).is_some()
    }

    /// Validates the extended slot and quota first, so a refused request never loses the exclusive
    /// display and its subscriptions.
    /// Extended displays are registered under the slot the driver actually allocated; slot zero is
    /// valid too, and the token format plays no part in slot selection.
    /// When the returned slot is abnormal, registration is refused; rollback is only allowed by a
    /// verifiable new device identity, never by tearing down a display from a wrong slot number.
    pub fn attach_virtual_display(
        &mut self,
        port: &dyn VirtualDisplayPort,
        physical_display_count: usize,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let requested_slot = spec.slot;
        let width = spec.width;
        let height = spec.height;
        let refresh_hz = spec.refresh_hz;
        let mode = spec.mode;
        if width == 0 || height == 0 || refresh_hz == 0 {
            return Err(AppError::InvalidState(
                "Virtual display width, height and refresh rate must all be greater than 0"
                    .to_owned(),
            ));
        }

        match mode {
            VirtualDisplayMode::SuperScreenExclusive => {
                // Before switching to the exclusive super display, safely detaches every attached
                // extended virtual display in reverse slot order.
                self.detach_all_extend_slots(port)?;
                if let Some(prev_super) = self.super_screen.as_ref() {
                    self.detach_by_display_id(port, prev_super.display_id)?;
                }
                let mut handle = port.attach_virtual_display(VirtualDisplaySpec::super_screen(
                    width, height, refresh_hz,
                ))?;
                handle.mode = VirtualDisplayMode::SuperScreenExclusive;
                self.super_screen = Some(handle.clone());
                Ok(handle)
            }
            VirtualDisplayMode::Extend => {
                let target_slot = self.resolve_extend_slot(requested_slot)?;
                let replacing_same_slot = self.extend_slots.contains_key(&target_slot);

                if !replacing_same_slot {
                    if self.extend_slots.len() >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                        return Err(AppError::InvalidState(format!(
                            "The extended virtual display limit was reached (at most {MAX_EXTEND_VIRTUAL_DISPLAYS})"
                        )));
                    }
                    let total_after =
                        physical_display_count.saturating_add(self.extend_slots.len() + 1);
                    if total_after > MAX_TOTAL_DISPLAYS {
                        return Err(AppError::InvalidState(format!(
                            "The total display limit was reached ({physical_display_count} physical displays + virtual displays, at most {MAX_TOTAL_DISPLAYS} in total)"
                        )));
                    }
                    if let Some(prev_super) = self.super_screen.as_ref() {
                        self.detach_by_display_id(port, prev_super.display_id)?;
                    }
                } else if let Some(existing) = self.extend_slots.get(&target_slot) {
                    // Only updates the old handle of the same slot, never touching extended virtual
                    // displays in other slots!
                    match port.detach_virtual_display(existing) {
                        Ok(()) | Err(AppError::NotFound(_)) => {
                            let old_id = existing.display_id;
                            self.subscribed_displays.remove(&old_id);
                            self.extend_slots.remove(&target_slot);
                        }
                        Err(err) => return Err(err),
                    }
                }

                let mut handle = port.attach_virtual_display(VirtualDisplaySpec::extend(
                    target_slot,
                    width,
                    height,
                    refresh_hz,
                ))?;
                let invalid = if usize::from(handle.slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
                    Some(AppError::InvalidState(format!(
                        "The extended virtual display slot #{} returned by the driver is out of range",
                        handle.slot
                    )))
                } else if self.extend_slots.contains_key(&handle.slot) {
                    Some(AppError::Conflict(format!(
                        "The extended virtual display slot #{} returned by the driver is already taken",
                        handle.slot
                    )))
                } else {
                    None
                };
                if let Some(error) = invalid {
                    if self.is_distinct_device(&handle)
                        && let Err(rollback) = port.detach_virtual_display(&handle)
                        && !matches!(rollback, AppError::NotFound(_))
                    {
                        return Err(AppError::Internal(format!(
                            "{error}; rolling back the new display failed: {rollback}"
                        )));
                    }
                    return Err(error);
                }
                handle.mode = VirtualDisplayMode::Extend;
                self.extend_slots.insert(handle.slot, handle.clone());
                Ok(handle)
            }
        }
    }

    /// The driver only gives a temporary ID per slot (`slot + 1` for Windows IddCx), so the second
    /// display's temporary ID can collide with the first one's already rebound real ID,
    /// or even an online physical display's ID. While waiting for the real identity, a high
    /// reserved ID per slot is used so rebinding and unsubscribing only hit this new display,
    /// neither moving the original display's ID and subscriptions nor leaving `active_handles`
    /// unable to locate the current main stream because of a duplicate ID.
    /// Placeholder IDs exist only inside the session and expire once the real ID is filled in, so
    /// they are never written to the external topology or used for cross-session ownership.
    pub(crate) fn ensure_unique_display_id(
        &mut self,
        handle: &VirtualDisplayHandle,
        live: &[DisplayDescriptor],
    ) -> VirtualDisplayHandle {
        // First removes the handle registered this time, so its own ID is not treated as a conflict
        // source.
        let stored = match handle.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen.take(),
            VirtualDisplayMode::Extend => self.extend_slots.remove(&handle.slot),
        };
        let Some(mut updated) = stored else {
            return handle.clone();
        };
        let taken = |id: u16| {
            live.iter().any(|display| display.id == id)
                || self
                    .super_screen
                    .iter()
                    .chain(self.extend_slots.values())
                    .any(|item| item.display_id == id)
        };
        if taken(updated.display_id)
            && let Some(reserved) = reserved_display_id(updated.slot, taken)
        {
            updated.display_id = reserved;
        }
        match updated.mode {
            VirtualDisplayMode::SuperScreenExclusive => self.super_screen = Some(updated.clone()),
            VirtualDisplayMode::Extend => {
                self.extend_slots.insert(updated.slot, updated.clone());
            }
        }
        updated
    }

    /// Plans the full old-ID-to-real-ID mapping for this topology commit, matching only by stable
    /// device identity.
    ///
    /// Design: when a virtual display is added, real hosts renumber existing displays as a whole
    /// (e.g. A: 2 -> 3 while new display B takes 2).
    /// Checking only "is the target ID already used by another handle" before committing would
    /// reject legitimate reorders forever, while simply relaxing it would let
    /// two displays bind to the same ID. So this first requires each locatable handle to have
    /// exactly one virtual display with the same name in the enumeration, then requires the planned
    /// IDs to be pairwise distinct; when old handle IDs themselves overlap or target IDs still
    /// collide it returns `None`, and the caller keeps refusing without any partial write.
    /// Constraint: only after the caller accepts the plan does `apply_displays_locked` perform the
    /// atomic move within the same critical section; this method changes no state.
    pub(crate) fn plan_display_rebind(
        &self,
        displays: &[DisplayDescriptor],
    ) -> Option<Vec<(u16, u16)>> {
        let mut plan = Vec::new();
        for handle in self.super_screen.iter().chain(self.extend_slots.values()) {
            let target = handle
                .device_name()
                .and_then(|name| unique_virtual_display_id(displays, name));
            plan.push((handle.display_id, target.unwrap_or(handle.display_id)));
        }
        let mut olds: Vec<u16> = plan.iter().map(|(old, _)| *old).collect();
        let mut finals: Vec<u16> = plan.iter().map(|(_, new)| *new).collect();
        olds.sort_unstable();
        olds.dedup();
        finals.sort_unstable();
        finals.dedup();
        (olds.len() == plan.len() && finals.len() == plan.len()).then_some(plan)
    }

    /// Locates the handle created by this request from the before/after difference of "slot + mode
    /// + token".
    ///
    /// Design: the driver's temporary ID becomes invalid after a reorder or rebind and cannot serve
    /// as identity; a handle is returned only when the difference is exactly one,
    /// and when several were added at once (concurrent requests or polluted state) the caller gives
    /// up targeted reclamation and leaves it to session-level restore.
    pub(crate) fn newly_attached_handle(
        before: &[VirtualDisplayHandle],
        after: &[VirtualDisplayHandle],
    ) -> Option<VirtualDisplayHandle> {
        let mut created = after.iter().filter(|handle| {
            !before.iter().any(|old| {
                old.slot == handle.slot && old.mode == handle.mode && old.token == handle.token
            })
        });
        let first = created.next()?;
        created.next().is_none().then(|| first.clone())
    }

    /// Detaches this attempt's handle by slot, mode and token, never relying on an ID that may be
    /// reordered or reused.
    ///
    /// Design: after a hot-plug reorder the driver's temporary ID can coincide with an already
    /// moved old display; detaching by ID could tear down a different display
    /// and delete its subscriptions. So this first confirms by (slot + mode + token) that the
    /// stored handle is still the one this attempt created,
    /// then removes only that handle and its own subscriptions; if the handle was replaced or is no
    /// longer in the slot table, nothing is done.
    pub(crate) fn detach_exact(
        &mut self,
        port: &dyn VirtualDisplayPort,
        expected: &VirtualDisplayHandle,
    ) -> Result<bool, AppError> {
        let stored = self
            .super_screen
            .iter()
            .chain(self.extend_slots.values())
            .find(|handle| {
                handle.slot == expected.slot
                    && handle.mode == expected.mode
                    && handle.token == expected.token
            })
            .cloned();
        let Some(stored) = stored else {
            return Ok(false);
        };
        match port.detach_virtual_display(&stored) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                match stored.mode {
                    VirtualDisplayMode::SuperScreenExclusive => {
                        if self
                            .super_screen
                            .as_ref()
                            .is_some_and(|handle| handle.token == stored.token)
                        {
                            self.super_screen = None;
                        }
                    }
                    VirtualDisplayMode::Extend => {
                        if self
                            .extend_slots
                            .get(&stored.slot)
                            .is_some_and(|handle| handle.token == stored.token)
                        {
                            self.extend_slots.remove(&stored.slot);
                        }
                    }
                }
                self.subscribed_displays.remove(&stored.display_id);
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    /// Only accepts an explicit system device path; a missing token, bare slot number, reused ID or
    /// duplicate device name all leave the state untouched.
    fn is_distinct_device(&self, handle: &VirtualDisplayHandle) -> bool {
        let identity = |item: &VirtualDisplayHandle| {
            let name = item.device_name()?.to_ascii_lowercase();
            let (platform, suffix) = if let Some(number) = name.strip_prefix(r"\\.\display") {
                ("windows", number)
            } else {
                let number = name.strip_prefix("cgdisplay:")?;
                ("macos", number.strip_prefix("virtual:").unwrap_or(number))
            };
            let number = suffix.parse::<u32>().ok()?;
            (number != 0 && number.to_string() == suffix).then_some((platform, number))
        };
        let Some(device) = identity(handle) else {
            return false;
        };
        self.extend_slots.values().all(|existing| {
            existing.display_id != handle.display_id
                && identity(existing).is_some_and(|known| known != device)
        })
    }

    /// Keeps the entry point for callers without a topology snapshot; control routing uses the
    /// detach path with device identity checks.
    pub fn detach_by_display_id(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.detach_in_topology(port, display_id, None)
    }

    /// When a device with the same ID does not match the identity, the fallback is refused; the
    /// slot and subscriptions are only released after the driver confirms detach or offline.
    pub(crate) fn detach_in_topology(
        &mut self,
        port: &dyn VirtualDisplayPort,
        display_id: u16,
        live: Option<&DisplayDescriptor>,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let Some(handle) = self.find_display_handle(display_id, live).cloned() else {
            if self.contains_display_id(display_id, None) {
                return Err(AppError::Conflict(format!(
                    "The device identity of display #{display_id} changed. Please refresh and retry"
                )));
            }
            return Err(AppError::NotFound(format!(
                "Active virtual display #{display_id} not found"
            )));
        };
        match port.detach_virtual_display(&handle) {
            Ok(()) | Err(AppError::NotFound(_)) => {
                match handle.mode {
                    VirtualDisplayMode::SuperScreenExclusive => self.super_screen = None,
                    VirtualDisplayMode::Extend => {
                        self.extend_slots.remove(&handle.slot);
                    }
                }
                self.subscribed_displays.remove(&display_id);
                Ok(handle)
            }
            Err(err) => Err(err),
        }
    }

    /// Detaches every extended virtual display and super display held by this session in reverse
    /// order, restoring the physical display topology exactly.
    pub fn restore_all_for_session(
        &mut self,
        port: &dyn VirtualDisplayPort,
    ) -> Result<(), AppError> {
        let mut first_error: Option<AppError> = None;

        if let Some(super_handle) = self.super_screen.as_ref() {
            match port.restore_physical_topology(super_handle) {
                Ok(()) | Err(AppError::NotFound(_)) => {
                    self.subscribed_displays.remove(&super_handle.display_id);
                    self.super_screen = None;
                }
                Err(err) => first_error = Some(err),
            }
        }

        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.get(&slot) {
                match port.restore_physical_topology(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => {
                        self.subscribed_displays.remove(&handle.display_id);
                        self.extend_slots.remove(&slot);
                    }
                    Err(err) if first_error.is_none() => first_error = Some(err),
                    Err(_) => {}
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn detach_all_extend_slots(&mut self, port: &dyn VirtualDisplayPort) -> Result<(), AppError> {
        let slots_desc: Vec<u8> = self.extend_slots.keys().copied().rev().collect();
        for slot in slots_desc {
            if let Some(handle) = self.extend_slots.get(&slot) {
                match port.detach_virtual_display(handle) {
                    Ok(()) | Err(AppError::NotFound(_)) => {
                        self.subscribed_displays.remove(&handle.display_id);
                        self.extend_slots.remove(&slot);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }

    fn resolve_extend_slot(&self, requested_slot: u8) -> Result<u8, AppError> {
        if requested_slot == AUTO_VIRTUAL_DISPLAY_SLOT {
            for candidate in 0..(MAX_EXTEND_VIRTUAL_DISPLAYS as u8) {
                if !self.extend_slots.contains_key(&candidate) {
                    return Ok(candidate);
                }
            }
            return Err(AppError::InvalidState(format!(
                "The extended virtual display limit was reached (at most {MAX_EXTEND_VIRTUAL_DISPLAYS})"
            )));
        }
        if usize::from(requested_slot) >= MAX_EXTEND_VIRTUAL_DISPLAYS {
            return Err(AppError::InvalidState(format!(
                "Extended virtual display slot #{requested_slot} is out of range (only 0..{} allowed)",
                MAX_EXTEND_VIRTUAL_DISPLAYS - 1
            )));
        }
        Ok(requested_slot)
    }
}

/// Derives a per-slot reserved ID that online IDs can never occupy, shared by "waiting for identity
/// confirmation" and "yielding while offline".
///
/// Design: the driver's temporary IDs and the real IDs after a reorder can change at any time, so
/// the session needs a placeholder range that never overlaps real IDs
/// for rebinding, unsubscribing and lookup by id to always hit a single device; placeholder IDs
/// never enter the external topology and expire once the real ID is filled in.
fn reserved_display_id(slot: u8, taken: impl Fn(u16) -> bool) -> Option<u16> {
    let slot = u16::from(slot);
    (0..=MAX_EXTEND_VIRTUAL_DISPLAYS as u16)
        .map(|offset| u16::MAX.saturating_sub(slot).saturating_sub(offset))
        .find(|candidate| !taken(*candidate))
}

/// A nameless placeholder display synthesized by the host is identified only by its ID: decides
/// whether the current handle may keep an online ID on that basis.
///
/// Design: physical displays and other online displays with explicit device names never belong to a
/// virtual handle; letting an unconfirmed/offline handle take their IDs
/// would make a later remap move those displays' main streams and subscriptions away. But two kinds
/// of handle have no stable device path, and the ID is their only identity:
/// (1) handles with an empty device name; (2) legacy opaque tokens (no `=` or path separator, such
/// as historically persisted handles and test doubles).
/// As long as the online entry with that ID is a virtual display, it is accepted as the handle's
/// own synthetic description (consistent with the old contract of `find_display_handle` /
/// `exclusive_snapshot`);
/// production driver tokens of the form `slot=...;device=...` always carry a stable path, so they
/// always identify by device name and yield to any online ID.
fn owns_synthetic_display_entry(
    handle: &VirtualDisplayHandle,
    displays: &[DisplayDescriptor],
) -> bool {
    let id = handle.display_id;
    let Some(online) = displays.iter().find(|display| display.id == id) else {
        return false;
    };
    online.is_virtual && (handle.device_name().is_none() || is_opaque_display_token(&handle.token))
}

/// Rewrites device names in handle tokens through the chained mapping, keeping the `slot=N` prefix
/// and leaving nameless/opaque tokens as they are.
///
/// Design: PnP restart mappings may accumulate over several operations (`A -> B` then `B -> C`), so
/// they must be folded into
/// the final device name in one pass, keeping the slot ownership information when a mapping pair
/// hits a handle.
pub(super) fn rewrite_handle_device_rebinding(
    handle: &mut VirtualDisplayHandle,
    rebindings: &[(String, String)],
) {
    let Some(original) = handle.device_name().map(str::to_owned) else {
        return;
    };
    let mut current = original.clone();
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(&current) {
            current = new.clone();
        }
    }
    if current.eq_ignore_ascii_case(&original) {
        return;
    }
    let slot = handle
        .token
        .split(';')
        .find_map(|segment| segment.trim().strip_prefix("slot=").map(str::trim));
    handle.token = match slot {
        Some(slot) => format!("slot={slot};device={current}"),
        None => current,
    };
}

/// A real ID is accepted only when exactly one virtual display in the enumeration uses that stable
/// device name; missing or duplicate names mean identity cannot be determined.
///
/// Design: rebinding, detaching and reorder decisions must all confirm identity first, and this is
/// the single place that decides it,
/// so no code path "takes the first match by name" and treats displays with duplicate names as the
/// same device.
fn unique_virtual_display_id(displays: &[DisplayDescriptor], device_name: &str) -> Option<u16> {
    let mut matches = displays
        .iter()
        .filter(|display| display.is_virtual && display.name.eq_ignore_ascii_case(device_name));
    let id = matches.next()?.id;
    matches.next().is_none().then_some(id)
}
