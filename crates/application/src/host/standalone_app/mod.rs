//! Standalone app connections only consume host-verified instance snapshots and hold no platform
//! resources.
//! @author kongweiguang

mod launch;
mod pending_input;
pub use launch::{LAUNCH_TIMEOUT_MS, LaunchBook, LaunchPermit, ReattachContinuity};
pub use pending_input::{PointerCoalescer, input_matches_binding, is_coalescible_pointer};

use crate::{ControlMessage as Message, DiscoveredWindow as Window, DiscoveredWindowKind as Kind};
use nndesk_protocol::{
    AppWindowPauseReason as Pause, RemoteAppWindowDescriptor as Descriptor, RemoteAppWindowKind,
    RemoteAppWindowState as State,
};
use std::collections::{BTreeMap, HashSet};

pub const MAX_LIVE_APP_STREAMS: usize = 4;

/// While dragging, the last commit carries the full size; previews are not queued and produce no
/// ledger writes.
pub fn resize_preview(message: &Message) -> bool {
    matches!(
        message,
        Message::AppWindowCommand {
            command: nndesk_protocol::RemoteAppWindowCommand::Resize { commit: false, .. },
            ..
        }
    )
}

/// Truncates by the request cap rather than by success count, so many missing icons cannot amplify
/// disk access.
pub fn app_icons(paths: Vec<String>, mut extract: impl FnMut(&str) -> Option<Vec<u8>>) -> Message {
    use nndesk_protocol::{AppIconPayload, MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES};
    let icons = paths
        .into_iter()
        .take(MAX_APP_ICONS)
        .filter(|path| path.len() <= MAX_APP_PATH_BYTES)
        .filter_map(|path| {
            let png_bytes = extract(&path)?;
            (1..=MAX_APP_ICON_BYTES)
                .contains(&png_bytes.len())
                .then_some(AppIconPayload { path, png_bytes })
        })
        .collect();
    Message::AppIconsResponse { icons }
}

/// Discovered sizes are physical pixels, and encoder padding must not change the window coordinate
/// system.
pub fn descriptor(window: &Window) -> Descriptor {
    Descriptor {
        window_id: window.window_id,
        parent_window_id: window.parent_window_id,
        app_id: window.app_id.clone(),
        title: window.title.chars().take(512).collect(),
        kind: match window.kind {
            Kind::Main => RemoteAppWindowKind::Main,
            Kind::ModalDialog => RemoteAppWindowKind::ModalDialog,
            _ => RemoteAppWindowKind::Secondary,
        },
        x: window.rect.x,
        y: window.rect.y,
        width: window.rect.width.max(0) as u32,
        height: window.rect.height.max(0) as u32,
        dpi_scale_percent: window.dpi_scale_percent,
        minimized: window.minimized,
        maximized: window.maximized,
        focused: window.focused,
        stream_slot: None,
        generation: 0,
        state: State::PausedBudget,
    }
}

/// Within one continuous input chain, the current key-holding owner that an old video binding is
/// allowed to route to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRoute {
    pub stream_slot: u16,
    pub generation: u64,
    pub input_epoch: u64,
}

#[derive(Clone, Debug)]
struct InputContinuity {
    epoch: u64,
    token: crate::WindowInstanceToken,
    aliases: BTreeMap<u64, u16>,
}

#[derive(Default)]
pub struct WindowSession {
    windows: BTreeMap<u64, Window>,
    catalog: BTreeMap<u64, Descriptor>,
    priorities: BTreeMap<u64, u64>,
    blocked: BTreeMap<u64, Pause>,
    surfaces: BTreeMap<u64, (u32, u32)>,
    rebind: HashSet<u64>,
    detached: HashSet<u64>,
    /// P1-02: session-level desktop block reason (lock screen / secure desktop). When present,
    /// reconcile() short-circuits stream ranking
    /// and slot allocation for every window, so PausedBudget windows are not reassigned slots while
    /// locked.
    desktop_blocked: Option<Pause>,
    input: BTreeMap<u64, InputContinuity>,
    retired_input_epochs: BTreeMap<u64, u64>,
    clock: u64,
    generation: u64,
    slot: u16,
    exhausted: bool,
}

impl WindowSession {
    /// Running out of slots must end the connection, so late video cannot enter a new window
    /// binding.
    pub fn exhausted(&self) -> bool {
        self.exhausted
    }
    /// The actual texture may include extra borders, so the physical frame used for input must not
    /// be overwritten by the texture size.
    pub fn surface_changed(&mut self, id: u64, width: u32, height: u32) {
        self.surfaces.insert(id, (width, height));
        self.rebind.insert(id);
    }

    /// The catalog and encoder share one size source; before the first capture the frame is padded
    /// up to even numbers.
    pub fn surface(&self, item: &Descriptor) -> (u32, u32) {
        self.surfaces
            .get(&item.window_id)
            .copied()
            .unwrap_or_else(|| {
                (
                    item.width.next_multiple_of(2),
                    item.height.next_multiple_of(2),
                )
            })
    }

    /// Any pause/revocation boundary retires the old epoch immediately and records a lower bound,
    /// so in-flight old presses cannot revive it.
    pub fn retire_input(&mut self, id: u64) {
        if let Some(current) = self.input.remove(&id) {
            let retired = self.retired_input_epochs.entry(id).or_default();
            *retired = (*retired).max(current.epoch);
        }
    }

    /// Only ordinary ownership events on the current exact stream binding can adopt an epoch;
    /// release events have no such entry;
    /// the retired epoch lower bound is rejected outright, so in-flight old presses during a soft
    /// pause cannot revive the old continuous chain.
    pub fn adopt_input_epoch(
        &mut self,
        id: u64,
        slot: u16,
        generation: u64,
        epoch: u64,
        target: &Window,
    ) -> bool {
        if epoch == 0
            || self
                .retired_input_epochs
                .get(&id)
                .is_some_and(|retired| epoch <= *retired)
            || self.bound(id, slot, generation) != Some(target)
        {
            return false;
        }
        if let Some(current) = self.input.get_mut(&id) {
            if current.epoch != epoch || !current.token.matches(&target.token) {
                return false;
            }
            current.aliases.insert(generation, slot);
            return true;
        }
        self.input.insert(
            id,
            InputContinuity {
                epoch,
                token: target.token.clone(),
                aliases: BTreeMap::from([(generation, slot)]),
            },
        );
        true
    }

    /// Returns the input continuity epoch currently established; `None` before any ordinary press
    /// has established ownership.
    pub fn input_epoch(&self, id: u64) -> Option<u64> {
        self.input.get(&id).map(|current| current.epoch)
    }

    /// An old video binding may route to the current owner only with the same epoch, the same
    /// native instance and without crossing a termination boundary.
    pub fn resolve_input_route(
        &self,
        id: u64,
        slot: u16,
        generation: u64,
        epoch: u64,
        target: &Window,
    ) -> Option<InputRoute> {
        let item = self.catalog.get(&id)?;
        if item.state != State::Streaming {
            return None;
        }
        let current_slot = item.stream_slot?;
        let current = self.input.get(&id)?;
        if current.epoch != epoch
            || !current.token.matches(&target.token)
            || !self
                .windows
                .get(&id)
                .is_some_and(|window| window.token.matches(&target.token))
            || current.aliases.get(&generation) != Some(&slot)
        {
            return None;
        }
        Some(InputRoute {
            stream_slot: current_slot,
            generation: item.generation,
            input_epoch: epoch,
        })
    }

    /// Automatic device retries only clear media capture failures and cannot be used to lift hard
    /// blocks such as the lock screen or secure desktop.
    pub fn retry(&mut self, id: u64) {
        self.clear_block_if(id, |reason| *reason == Pause::CaptureError);
    }

    /// Only clears hard blocks of the given reason, keeping other security or resource barriers.
    pub fn clear_block_if(&mut self, id: u64, predicate: impl FnOnce(&Pause) -> bool) {
        if self.blocked.get(&id).is_some_and(predicate) {
            self.blocked.remove(&id);
        }
    }

    /// Pauses every live unblocked window in one round according to the current desktop state, or
    /// unconditionally clears leftover desktop barriers once the interactive desktop is back.
    ///
    /// P1-02 root-cause fix: also maintains the session-level `desktop_blocked` fact. The old
    /// implementation only registered a pause barrier for the previous round's Streaming
    /// windows, so the 5th+ windows in PausedBudget were instead given new video slots and useless
    /// media Runners
    /// in the following reconcile(). Here the desktop block is promoted to a session-level fact,
    /// and reconcile() uses it to short-circuit stream ranking and slot allocation for every
    /// window.
    ///
    /// Returns the original catalog generation of targets newly paused this round, so the host can
    /// send the exact hard pause reason before publishing the new catalog;
    /// repeated scans never return already paused windows again and do not depend on the previous
    /// desktop state edge, so a UAC recovery between two scans cannot lose the clear.
    /// Newly paused windows also register a rebind, so a desktop recovery that bypasses scan still
    /// swaps slots, bumps the generation and sends the catalog.
    pub fn reconcile_desktop(&mut self, desktop: Result<(), Pause>) -> Vec<(u64, u64, Pause)> {
        match desktop {
            Err(reason @ (Pause::Locked | Pause::UacOrSecureDesktop)) => {
                self.desktop_blocked = Some(reason);
                for id in self.catalog.keys().copied().collect::<Vec<_>>() {
                    self.retire_input(id);
                }
                let paused: Vec<_> = self
                    .catalog
                    .values()
                    .filter(|item| {
                        item.state == State::Streaming
                            && !self.blocked.contains_key(&item.window_id)
                    })
                    .map(|item| (item.window_id, item.generation, reason))
                    .collect();
                for (id, _, reason) in &paused {
                    self.blocked.insert(*id, *reason);
                    self.rebind.insert(*id);
                }
                paused
            }
            Ok(()) => {
                self.desktop_blocked = None;
                let ids: Vec<u64> = self.catalog.keys().copied().collect();
                for id in ids {
                    self.clear_block_if(id, |reason| {
                        matches!(reason, Pause::Locked | Pause::UacOrSecureDesktop)
                    });
                }
                Vec::new()
            }
            Err(_) => Vec::new(),
        }
    }
    /// Only windows still present in this calibration with a matching generation may accept
    /// commands, including paused windows.
    pub fn target(&self, id: u64, generation: u64) -> Option<&Window> {
        (self.catalog.get(&id)?.generation == generation).then(|| self.windows.get(&id))?
    }

    /// Removal only depends on window IDs that are never reused within the connection, unaffected
    /// by stream generation bumps from normal size changes.
    pub fn current_target(&self, id: u64) -> Option<&Window> {
        self.catalog
            .contains_key(&id)
            .then(|| self.windows.get(&id))?
    }

    /// Input and async media callbacks share the triple, so late events cannot affect the new
    /// stream.
    pub fn bound(&self, id: u64, slot: u16, generation: u64) -> Option<&Window> {
        (self.catalog.get(&id)?.stream_slot == Some(slot)).then(|| self.target(id, generation))?
    }

    /// Snapshots are sorted by session ID, making it easy for the composition root to reconcile and
    /// reclaim vanished instances.
    pub fn catalog(&self) -> impl Iterator<Item = &Descriptor> {
        self.catalog.values()
    }

    /// The same connection splits bitrate only once, and no full-speed stream is invented when
    /// there is no foreground window.
    pub fn budget(&self, id: u64, total: u32, fps: u16) -> (u32, u16) {
        let count = self
            .catalog()
            .filter(|item| item.stream_slot.is_some())
            .count();
        (
            nndesk_domain::stream::display_bitrate_kbps(total, count),
            if self.catalog.get(&id).is_some_and(|item| item.focused) {
                fps
            } else {
                fps.min(15)
            },
        )
    }

    /// Only adjusts stream budget priority, never rebuilding healthy streams or lifting any hard
    /// block.
    pub fn prioritize(&mut self, id: u64) {
        self.clock += 1;
        self.priorities.insert(id, self.clock);
    }

    /// A passively discovered foreground change only raises budget order and never clears hard
    /// blocks such as lock screen or capture failure.
    pub fn observe_foreground(&mut self, id: u64) {
        self.prioritize(id);
    }

    /// Compatibility with the old call name: explicit focus only raises priority, and healthy
    /// streams keep their slots and generations.
    pub fn focus(&mut self, id: u64) {
        self.prioritize(id);
    }

    /// Only when an older viewer explicitly needs recovery is this window given a brand-new stream
    /// slot and generation.
    pub fn rebind_for_legacy_recovery(&mut self, id: u64) {
        if self
            .catalog
            .get(&id)
            .is_some_and(|item| item.stream_slot.is_some())
        {
            self.rebind.insert(id);
        }
    }

    /// A failed window leaves the budget, and sibling streams take no part in the rebuild.
    pub fn pause(&mut self, id: u64, reason: Pause) {
        self.retire_input(id);
        // A terminating media event must not reuse the old slot and generation of an exited Runner
        // after recovery.
        self.rebind.insert(id);
        self.blocked.insert(id, reason);
    }

    /// Only an explicit reattach restores a window shell that was closed locally.
    pub fn attach(&mut self, id: u64) {
        self.detached.remove(&id);
        self.prioritize(id);
    }

    /// Keeps the exclusion marker, so the next system event does not add the just-removed window
    /// back automatically.
    pub fn detach(&mut self, id: u64) {
        self.retire_input(id);
        self.detached.insert(id);
    }

    /// Filters minimized and blocked windows first, then picks streams within the budget by most
    /// recent focus;
    /// when a window disappears, its input continuity chain and retired epoch lower bound are
    /// cleared too, so a new instance is not locked out by an old ID.
    pub fn reconcile(&mut self, snapshot: impl IntoIterator<Item = Window>) -> Vec<Message> {
        let mut next = BTreeMap::new();
        for window in snapshot {
            let id = window.window_id;
            if matches!(
                window.kind,
                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
            ) || self.detached.contains(&id)
                || next.len() >= 256
            {
                continue;
            }
            if window.focused && !self.windows.get(&id).is_some_and(|old| old.focused) {
                self.observe_foreground(id);
            }
            // P1-01 root-cause fix: minimization is modelled as a live environmental fact rather
            // than edge-triggered.
            // The old implementation only cleared Pause::Minimized on the old.minimized==true ->
            // new.minimized==false edge,
            // so when the capture thread reported Minimized first and the user restored the window
            // before the discovery thread's next scan,
            // both snapshots were minimized==false, the true->false edge was missing and the window
            // stayed paused forever.
            // Here the barrier is cleared unconditionally as soon as the latest trusted snapshot
            // explicitly reports minimized==false.
            if !window.minimized {
                self.clear_block_if(id, |reason| *reason == Pause::Minimized);
            }
            next.insert(id, window);
        }
        self.priorities.retain(|id, _| next.contains_key(id));
        self.blocked.retain(|id, _| next.contains_key(id));
        self.surfaces.retain(|id, _| {
            self.windows
                .get(id)
                .zip(next.get(id))
                .is_some_and(|(old, new)| {
                    old.rect.width == new.rect.width
                        && old.rect.height == new.rect.height
                        && old.token == new.token
                })
        });
        let mut ranked: Vec<_> = next
            .values()
            .filter(|window| !window.minimized && !self.blocked.contains_key(&window.window_id))
            .map(|window| window.window_id)
            .collect();
        // P1-02: while a session-level desktop block exists, stream ranking short-circuits
        // entirely; every window is uniformly in the desktop-blocked state,
        // so PausedBudget windows are not reassigned slots and given useless Runners during the
        // lock screen / secure desktop.
        if self.desktop_blocked.is_some() {
            ranked.clear();
        }
        ranked.sort_by_key(|id| {
            std::cmp::Reverse(self.priorities.get(id).copied().unwrap_or_default())
        });
        ranked.truncate(MAX_LIVE_APP_STREAMS);
        let mut messages = Vec::new();
        let mut catalog = BTreeMap::new();
        for (&id, window) in &next {
            let mut item = descriptor(window);
            let pause = if window.minimized {
                Some(Pause::Minimized)
            } else if let Some(reason) = self.blocked.get(&id) {
                Some(*reason)
            } else if let Some(reason) = self.desktop_blocked {
                // P1-02: during a desktop block, windows not explicitly blocked are also given the
                // desktop block reason
                // rather than BudgetSuspended, so the viewer shows the correct lock screen / secure
                // desktop hint.
                Some(reason)
            } else if !ranked.contains(&id) {
                Some(Pause::BudgetSuspended)
            } else {
                None
            };
            item.state = match pause {
                Some(Pause::Minimized) => State::PausedMinimized,
                Some(Pause::BudgetSuspended) => State::PausedBudget,
                Some(_) => State::PausedBlocked,
                None => State::Streaming,
            };
            if let Some(old) = self.catalog.get(&id).filter(|old| {
                old.state == item.state
                    && !self.rebind.contains(&id)
                    && old.width == item.width
                    && old.height == item.height
                    && old.dpi_scale_percent == item.dpi_scale_percent
                    && self.windows[&id].token.matches(&window.token)
            }) {
                item.stream_slot = old.stream_slot;
                item.generation = old.generation;
            } else {
                self.generation += 1;
                item.generation = self.generation;
                if let Some(reason) = pause {
                    messages.push(Message::AppWindowPauseNotice {
                        window_id: id,
                        generation: item.generation,
                        reason,
                    });
                } else {
                    if self.slot == 65534 {
                        self.exhausted = true;
                        item.state = State::PausedBlocked;
                        messages.push(Message::SessionClosing {
                            reason: "App video slots are exhausted. Please reconnect".into(),
                        });
                        catalog.insert(id, item);
                        break;
                    }
                    self.slot += 1;
                    item.stream_slot = Some(self.slot);
                    let (width, height) = self.surface(&item);
                    messages.push(Message::AppWindowStreamBound {
                        window_id: id,
                        stream_slot: self.slot,
                        generation: item.generation,
                        width,
                        height,
                        dpi_scale_percent: item.dpi_scale_percent,
                    });
                }
            }
            let continuous = item.state == State::Streaming
                && self.catalog.get(&id).is_some_and(|old| {
                    old.state == State::Streaming
                        && self
                            .windows
                            .get(&id)
                            .is_some_and(|previous| previous.token.matches(&window.token))
                });
            if continuous {
                if let Some(current) = self.input.get_mut(&id)
                    && current.token.matches(&window.token)
                    && let Some(slot) = item.stream_slot
                {
                    current.aliases.insert(item.generation, slot);
                }
            } else {
                // New instances, pause recovery and any non-Streaming state must never inherit old
                // aliases.
                self.retire_input(id);
            }
            catalog.insert(id, item);
        }
        for id in self.input.keys().copied().collect::<Vec<_>>() {
            if !next.contains_key(&id) {
                self.retire_input(id);
            }
        }
        self.retired_input_epochs
            .retain(|id, _| next.contains_key(id));
        self.windows = next;
        self.rebind.clear();
        if catalog != self.catalog {
            self.catalog = catalog;
            messages.insert(
                0,
                Message::AppWindowCatalogUpdate {
                    windows: self.catalog().cloned().collect(),
                },
            );
        }
        messages
    }
}
