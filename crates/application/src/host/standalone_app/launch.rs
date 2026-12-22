//! Launch permits are deduplicated per app, while waiting and cancellation are isolated per
//! request.
//! @author kongweiguang

use super::{Kind, Message, Window, descriptor};
use crate::WindowInstanceToken;
use nndesk_protocol::AppLaunchStatus as Status;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};

pub const LAUNCH_TIMEOUT_MS: u64 = 15000;

struct CandidateSelection {
    app: String,
    deadline: u64,
    windows: HashSet<u64>,
    reattach: bool,
}

#[derive(Default)]
pub struct LaunchPermit(AtomicU8);

impl LaunchPermit {
    /// The permit must be taken before the request's worker thread starts, so a delayed launch
    /// cannot still run after cancellation succeeds.
    pub fn claim(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Cancellation is only confirmed while the launch thread has not taken the permit yet; a
    /// program already started is not forcibly terminated.
    pub fn cancel(&self) -> bool {
        self.0
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Window continuity the host can prove on reconnect; without proof of continuity the user must
/// still pick a window explicitly, never silently authorized just by candidate count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReattachContinuity {
    /// Native window instance token attached last time; if the same token is still among the
    /// candidates, the original window resumes seamlessly.
    pub previous_token: Option<WindowInstanceToken>,
    /// Every verified attached window token of the same app (most recently active first), used to
    /// resume surviving multiple top-level windows.
    pub previous_tokens: Vec<WindowInstanceToken>,
    /// Single-candidate auto-resume is only allowed once the host confirms exactly one process
    /// instance exists with no competing instance.
    pub single_instance: bool,
}

#[derive(Default)]
pub struct LaunchBook {
    waiting: BTreeMap<u64, (String, Option<u64>, u64, Option<u64>)>,
    started: HashSet<String>,
    completed: BTreeMap<u64, Status>,
    reattach: HashSet<u64>,
    reattach_continuity: BTreeMap<u64, ReattachContinuity>,
    candidates: BTreeMap<u64, CandidateSelection>,
    selected_reattach: HashSet<u64>,
    attached_reattach: HashSet<u64>,
}

impl LaunchBook {
    /// Retransmission does not reset the timeout; an explicit window choice may only reference
    /// discovered instances and never triggers a launch.
    pub fn begin(
        &mut self,
        id: u64,
        app: &str,
        target: Option<u64>,
        running: bool,
        now: u64,
    ) -> bool {
        if self.completed.contains_key(&id) || self.waiting.contains_key(&id) {
            return false;
        }
        self.candidates
            .retain(|_, candidate| now < candidate.deadline);
        let authorization_deadline = target.and_then(|target| {
            let previous = self
                .candidates
                .iter()
                .find_map(|(request, candidate)| (candidate.app == app).then_some(*request))?;
            let candidate = self.candidates.remove(&previous)?;
            if !candidate.windows.contains(&target) {
                return None;
            }
            if candidate.reattach {
                self.selected_reattach.insert(id);
            }
            Some(candidate.deadline)
        });
        self.waiting.insert(
            id,
            (
                app.to_owned(),
                target,
                now.saturating_add(LAUNCH_TIMEOUT_MS),
                authorization_deadline,
            ),
        );
        target.is_none() && !running && self.started.insert(app.to_owned())
    }

    /// A new connection has no reliable old instance identifier, so the candidate must be
    /// reconfirmed by the user and the program is never launched.
    pub fn begin_reattach(&mut self, id: u64, app: &str, now: u64) {
        self.begin_reattach_with_continuity(id, app, now, ReattachContinuity::default());
    }

    /// Reconnects with host-verified window continuity; window selection is skipped only on a
    /// continuity hit, and ambiguous candidates still go through explicit selection.
    pub fn begin_reattach_with_continuity(
        &mut self,
        id: u64,
        app: &str,
        now: u64,
        continuity: ReattachContinuity,
    ) {
        if !self.known(id) {
            self.begin(id, app, None, true, now);
            self.reattach.insert(id);
            self.reattach_continuity.insert(id, continuity);
        }
    }

    /// Terminal states only keep a lightweight tombstone, not titles or stale bindings.
    pub fn known(&self, id: u64) -> bool {
        self.waiting.contains_key(&id) || self.completed.contains_key(&id)
    }

    /// No process handle is held, so cancellation can only withdraw waiters.
    pub fn cancel(&mut self, id: u64) -> Option<Message> {
        if self.waiting.remove(&id).is_none() && self.candidates.remove(&id).is_none() {
            return None;
        }
        Some(self.finish(id, Status::Cancelled, Vec::new()))
    }

    /// The permit is released only when the launch call is confirmed to have failed; a timeout may
    /// still be launching in the background, so it cannot be retried blindly.
    pub fn launch_failed(&mut self, id: u64) -> Option<Message> {
        let (app, _, _, _) = self.waiting.remove(&id)?;
        self.started.remove(&app);
        Some(self.finish(id, Status::Failed, Vec::new()))
    }

    /// Even if the caller has cancelled waiting, the app's permit can still be released after a
    /// started launch is confirmed failed.
    pub fn forget_failed_app(&mut self, app: &str) {
        self.started.remove(app);
    }

    /// A cancellation confirmed before launch can release this launch permit, so the user's next
    /// request can retry.
    pub fn cancel_unstarted(&mut self, id: u64) -> Option<Message> {
        let (app, _, _, _) = self.waiting.get(&id)?;
        self.started.remove(app);
        self.cancel(id)
    }

    /// Other waiting requests still need the connection and must not be aborted because the last
    /// visible window was removed.
    pub fn has_waiters(&self) -> bool {
        !self.waiting.is_empty() || !self.candidates.is_empty()
    }

    /// Refusals and platform failures must also reach an explicit terminal state, so the client
    /// never waits forever.
    pub fn fail(&mut self, id: u64, status: Status) -> Message {
        self.waiting.remove(&id);
        self.finish(id, status, Vec::new())
    }

    /// A reconnect choice only attaches the selected window tree, and the consumed marker stops
    /// later requests from reusing the old authorization.
    pub fn take_reattach_attachment(&mut self, id: u64) -> bool {
        self.attached_reattach.remove(&id)
    }

    /// Candidate selection has its own timer, so launch time does not eat into the user's window
    /// selection time.
    pub fn poll(&mut self, app: &str, windows: &[Window], now: u64) -> Vec<Message> {
        self.candidates
            .retain(|_, candidate| now < candidate.deadline);
        let mut ready = Vec::new();
        self.waiting
            .retain(|&id, (name, target, deadline, authorization_deadline)| {
                if name != app {
                    return true;
                }
                let eligible: Vec<_> = windows
                    .iter()
                    .filter(|window| {
                        window.app_id == app
                            && !matches!(
                                window.kind,
                                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
                            )
                            && window.rect.width > 0
                            && window.rect.height > 0
                            && target.map_or(
                                self.reattach.contains(&id) || window.kind == Kind::Main,
                                |selected| {
                                    selected == window.window_id
                                        && authorization_deadline.is_some_and(|until| now < until)
                                },
                            )
                    })
                    .take(256)
                    .collect();
                let mut choices: Vec<_> =
                    eligible.iter().map(|window| descriptor(window)).collect();
                let reattach = self.reattach.contains(&id);
                let mut resumed = false;
                if reattach && target.is_none() {
                    let continuity = self.reattach_continuity.get(&id);
                    let remembered: Vec<&WindowInstanceToken> = continuity
                        .map(|continuity| {
                            continuity
                                .previous_tokens
                                .iter()
                                .chain(continuity.previous_token.iter())
                                .collect()
                        })
                        .unwrap_or_default();
                    let exact = remembered.iter().find_map(|previous| {
                        eligible
                            .iter()
                            .position(|window| previous.matches(&window.token))
                    });
                    if let Some(index) = exact {
                        // The same native instance token proves it is the window attached before,
                        // so only that window tree is resumed without making the user pick again.
                        choices = vec![descriptor(eligible[index])];
                        resumed = true;
                    } else if remembered.is_empty()
                        && eligible.len() == 1
                        && continuity.is_some_and(|continuity| continuity.single_instance)
                    {
                        // Key fix: once the last attached instance is remembered but no longer
                        // matches (e.g. A was closed and only an unrelated B remains),
                        // a single candidate cannot be taken as evidence that "the same app is
                        // still running", and the user must pick the window explicitly.
                        resumed = true;
                    }
                }
                let status = match choices.len() {
                    0 if target.is_some() => Status::Rejected,
                    0 if now < *deadline => return true,
                    0 => Status::Failed,
                    _ if reattach && !resumed => Status::MultipleCandidates,
                    1 if self.started.contains(app) => Status::StartedAndAttached,
                    1 => Status::Attached,
                    _ => Status::MultipleCandidates,
                };
                if status == Status::MultipleCandidates {
                    self.candidates.insert(
                        id,
                        CandidateSelection {
                            app: name.clone(),
                            deadline: now.saturating_add(LAUNCH_TIMEOUT_MS),
                            windows: choices.iter().map(|window| window.window_id).collect(),
                            reattach,
                        },
                    );
                }
                ready.push((id, status, choices));
                false
            });
        ready
            .into_iter()
            .map(|(id, status, windows)| self.finish(id, status, windows))
            .collect()
    }

    /// Bounds history memory; even when request tombstones are evicted, launch permits are not
    /// released with them.
    fn finish(
        &mut self,
        request_id: u64,
        status: Status,
        windows: Vec<super::Descriptor>,
    ) -> Message {
        let reattach = self.reattach.remove(&request_id);
        self.reattach_continuity.remove(&request_id);
        let selected = self.selected_reattach.remove(&request_id);
        if (selected || reattach) && matches!(status, Status::Attached | Status::StartedAndAttached)
        {
            self.attached_reattach.insert(request_id);
        }
        if self.completed.len() >= 4096 {
            self.completed.pop_first();
        }
        self.completed.insert(request_id, status);
        Message::AppLaunchResult {
            request_id,
            status,
            windows,
            message: None,
        }
    }
}
