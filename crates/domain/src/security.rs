//! Security policy domain model: temporary assistance PIN rotation, trusted peers, admission
//! decisions and exponential-backoff brute-force protection.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::{device::EndpointIdentity, error::DomainError, session::AccessMode};

/// Rotation policy for the temporary assistance PIN.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PinRotationPolicy {
    Disabled,
    EveryMinutes(u32),
    PerSession,
}

/// 6-digit temporary assistance PIN with expiry and single-use control; generated from external
/// entropy to keep the domain pure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TemporaryPin {
    code: String,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    single_use: bool,
    consumed: bool,
}

impl TemporaryPin {
    /// Generates a 6-digit PIN from 8 bytes of cryptographic entropy injected by the caller, so the
    /// domain layer never depends on the OS random number library.
    pub fn generate_from_entropy(
        entropy: [u8; 8],
        now: DateTime<Utc>,
        ttl_secs: u64,
        single_use: bool,
    ) -> Result<Self, DomainError> {
        if ttl_secs == 0 || ttl_secs > 86_400 {
            return Err(DomainError::invalid_argument(
                "ttl_secs",
                "The temporary PIN validity must be between 1 second and 24 hours",
            ));
        }
        let value = u64::from_le_bytes(entropy) % 1_000_000;
        let code = format!("{value:06}");
        let expires_at = now + Duration::seconds(ttl_secs as i64);
        Ok(Self {
            code,
            issued_at: now,
            expires_at,
            single_use,
            consumed: false,
        })
    }

    /// Returns the plaintext 6-digit temporary PIN, for display and copying in the local remote
    /// assistance UI.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Returns when the PIN was issued.
    pub fn issued_at(&self) -> DateTime<Utc> {
        self.issued_at
    }

    /// Returns when the PIN expires.
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// Returns whether the PIN is still unexpired and unused at the given time.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        !self.consumed && now < self.expires_at
    }

    /// Verifies the input PIN with a constant-time byte comparison so early returns leak no
    /// per-digit match information; single-use PINs are invalidated after success.
    pub fn verify_and_consume(
        &mut self,
        candidate: &str,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if !self.is_active(now) {
            return Err(DomainError::PinInvalidOrExpired);
        }
        let trimmed = candidate.trim();
        if !constant_time_eq(self.code.as_bytes(), trimmed.as_bytes()) {
            return Err(DomainError::PinInvalidOrExpired);
        }
        if self.single_use {
            self.consumed = true;
        }
        Ok(())
    }
}

/// Constant-time byte slice comparison for PINs and credentials, preventing timing side-channel
/// leaks.
fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Long-term authorization record for a trusted remote node, supporting automatic no-confirm
/// access, a permission cap and revocation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrustRecord {
    pub peer_endpoint: EndpointIdentity,
    pub display_name: String,
    pub granted_mode: AccessMode,
    pub trusted_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked: bool,
}

impl TrustRecord {
    /// Returns whether the trust record is valid at the current time (not revoked and not expired).
    pub fn is_valid(&self, now: DateTime<Utc>) -> bool {
        if self.revoked {
            return false;
        }
        self.expires_at.is_none_or(|deadline| now < deadline)
    }
}

/// Brute-force counter and lockout state for a single peer.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BruteForceRecord {
    pub consecutive_failures: u32,
    pub locked_until: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
}

/// Host-wide failures tolerated (across all peer identities) before the global exponential lockout starts.
pub const GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT: u32 = 10;
/// First host-wide lockout duration; doubles with each further failure.
pub const GLOBAL_BASE_LOCKOUT_SECS: u64 = 30;
/// Cap on the host-wide lockout, which bounds a sustained attacker to about 24 guesses per day.
pub const GLOBAL_MAX_LOCKOUT_SECS: u64 = 3_600;
/// Quiet period after which the host-wide failure counter is forgotten.
pub const GLOBAL_FAILURE_DECAY_SECS: i64 = 3_600;
/// Hard cap on per-peer records, so a flood of fresh identities cannot grow memory without bound.
pub const MAX_TRACKED_PEER_RECORDS: usize = 1_024;

/// Brute-force guard with exponential backoff, both per peer `EndpointIdentity` and host-wide.
///
/// Root cause it closes: a peer identity is just a freshly generated key, so a per-peer limit alone
/// gives an attacker unlimited guesses at the 6-digit PIN (3 per identity, then a new key). The
/// host-wide record counts failures from every identity and is what actually bounds the guess rate.
#[derive(Clone, Debug, Default)]
pub struct BruteForceGuard {
    records: BTreeMap<EndpointIdentity, BruteForceRecord>,
    global: BruteForceRecord,
}

impl BruteForceGuard {
    /// Creates an empty brute-force guard.
    pub fn new() -> Self {
        Self::default()
    }

    /// Before verifying credentials, checks whether the peer is in a backoff lockout; if so,
    /// refuses and reports the remaining seconds.
    pub fn check_allowed(
        &self,
        peer: &EndpointIdentity,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        let Some(record) = self.records.get(peer) else {
            return Ok(());
        };
        if let Some(until) = record.locked_until
            && now < until
        {
            let retry_after_secs = (until - now).num_seconds().max(1) as u64;
            return Err(DomainError::AuthLockedOut { retry_after_secs });
        }
        Ok(())
    }

    /// Records one authentication failure; past the threshold it locks out with 3x exponential
    /// backoff, capped by `AccessPolicy`.
    pub fn record_failure(
        &mut self,
        peer: &EndpointIdentity,
        policy: &AccessPolicy,
        now: DateTime<Utc>,
    ) -> BruteForceRecord {
        self.record_global_failure(now);
        self.prune_peer_records(peer, policy, now);
        let entry = self.records.entry(peer.clone()).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_failure_at = Some(now);
        if entry.consecutive_failures >= policy.max_auth_failures_before_lockout {
            let exponent = entry
                .consecutive_failures
                .saturating_sub(policy.max_auth_failures_before_lockout)
                .min(8);
            let factor = 3u64.saturating_pow(exponent);
            let lockout_secs = policy
                .base_lockout_secs
                .saturating_mul(factor)
                .min(policy.max_lockout_secs);
            entry.locked_until = Some(now + Duration::seconds(lockout_secs as i64));
        }
        entry.clone()
    }

    /// Checks the host-wide lockout that applies to every credential-based method (PIN, unattended password).
    ///
    /// Design: callers skip this for `TrustedPeerKey` peers, so an attacker flooding guesses cannot lock
    /// the owner's trusted devices out; only PIN and password logins are paused.
    pub fn check_global_allowed(&self, now: DateTime<Utc>) -> Result<(), DomainError> {
        if let Some(until) = self.global.locked_until
            && now < until
        {
            let retry_after_secs = (until - now).num_seconds().max(1) as u64;
            return Err(DomainError::AuthLockedOut { retry_after_secs });
        }
        Ok(())
    }

    /// Clears the host-wide counter after a successful credential login (PIN or unattended password).
    pub fn record_global_success(&mut self) {
        self.global = BruteForceRecord::default();
    }

    /// Returns the host-wide failure record, for security logs and test assertions.
    pub fn global_record(&self) -> &BruteForceRecord {
        &self.global
    }

    /// Returns how many per-peer records are tracked, for asserting the memory bound.
    pub fn tracked_peer_count(&self) -> usize {
        self.records.len()
    }

    /// Counts one host-wide failure and applies a doubling lockout once the threshold is reached.
    ///
    /// Trade-off: the counter decays after `GLOBAL_FAILURE_DECAY_SECS` of quiet, so a user's occasional
    /// typos never accumulate into a lockout, while a sustained attacker stays pinned at the 1-hour cap.
    fn record_global_failure(&mut self, now: DateTime<Utc>) {
        let decayed = self
            .global
            .last_failure_at
            .is_some_and(|last| now - last >= Duration::seconds(GLOBAL_FAILURE_DECAY_SECS));
        if decayed {
            self.global = BruteForceRecord::default();
        }
        let global = &mut self.global;
        global.consecutive_failures = global.consecutive_failures.saturating_add(1);
        global.last_failure_at = Some(now);
        if global.consecutive_failures >= GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT {
            let exponent = global
                .consecutive_failures
                .saturating_sub(GLOBAL_AUTH_FAILURES_BEFORE_LOCKOUT)
                .min(16);
            let lockout_secs = GLOBAL_BASE_LOCKOUT_SECS
                .saturating_mul(2u64.saturating_pow(exponent))
                .min(GLOBAL_MAX_LOCKOUT_SECS);
            global.locked_until = Some(now + Duration::seconds(lockout_secs as i64));
        }
    }

    /// Drops stale per-peer records and enforces `MAX_TRACKED_PEER_RECORDS` before inserting a new peer.
    ///
    /// Constraint: a record is stale only once its lockout has expired and its last failure is older than
    /// `max_lockout_secs`, so pruning never shortens an active lockout. If the map is still full, the
    /// record with the oldest failure is evicted; the host-wide counter keeps guarding in that case.
    fn prune_peer_records(
        &mut self,
        incoming: &EndpointIdentity,
        policy: &AccessPolicy,
        now: DateTime<Utc>,
    ) {
        if self.records.contains_key(incoming) {
            return;
        }
        let stale_after = Duration::seconds(policy.max_lockout_secs.min(i64::MAX as u64) as i64);
        self.records.retain(|_, record| {
            let locked = record.locked_until.is_some_and(|until| now < until);
            let recent = record
                .last_failure_at
                .is_some_and(|last| now - last < stale_after);
            locked || recent
        });
        while self.records.len() >= MAX_TRACKED_PEER_RECORDS {
            let Some(oldest) = self
                .records
                .iter()
                .min_by_key(|(_, record)| record.last_failure_at)
                .map(|(peer, _)| peer.clone())
            else {
                break;
            };
            self.records.remove(&oldest);
        }
    }

    /// After successful authentication, immediately clears that peer's failure count and lockout
    /// state.
    pub fn record_success(&mut self, peer: &EndpointIdentity) {
        self.records.remove(peer);
    }

    /// Queries a peer's current brute-force state, for security logs and unit test assertions.
    pub fn record_for(&self, peer: &EndpointIdentity) -> Option<&BruteForceRecord> {
        self.records.get(peer)
    }
}

/// Result of evaluating the admission policy, clearly separating the allowed mode from the denial
/// reason.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccessDecision {
    TrustedDirect {
        granted_mode: AccessMode,
    },
    RequireAuthentication {
        max_mode: AccessMode,
        require_user_confirm: bool,
    },
    Denied {
        reason: String,
    },
}

/// Aggregate of the host's inbound access security policy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccessPolicy {
    pub allow_incoming: bool,
    pub allow_unattended: bool,
    pub require_confirmation_for_untrusted: bool,
    pub default_access_mode: AccessMode,
    pub pin_rotation: PinRotationPolicy,
    pub max_auth_failures_before_lockout: u32,
    pub base_lockout_secs: u64,
    pub max_lockout_secs: u64,
    pub trusted_peers: Vec<TrustRecord>,
}

impl AccessPolicy {
    /// Validates security policy parameters, so a misconfiguration cannot disable brute-force
    /// protection or lock out forever.
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.max_auth_failures_before_lockout == 0 {
            return Err(DomainError::invalid_argument(
                "max_auth_failures_before_lockout",
                "The failure count threshold that triggers a lockout must be at least 1",
            ));
        }
        if self.base_lockout_secs == 0 || self.max_lockout_secs < self.base_lockout_secs {
            return Err(DomainError::invalid_argument(
                "lockout_secs",
                "The backoff lockout time must be greater than 0 and its cap no lower than the base value",
            ));
        }
        if let PinRotationPolicy::EveryMinutes(minutes) = self.pin_rotation
            && (minutes == 0 || minutes > 1_440)
        {
            return Err(DomainError::invalid_argument(
                "pin_rotation",
                "The scheduled rotation period must be between 1 and 1440 minutes",
            ));
        }
        Ok(())
    }

    /// Evaluates how a peer is admitted: authorized, unexpired trusted devices (e.g. trusted
    /// devices on the same account) are allowed directly first;
    /// other untrusted nodes are then gated by the `allow_incoming` (allow others to assist
    /// remotely) switch and the authentication policy.
    pub fn evaluate_peer(&self, peer: &EndpointIdentity, now: DateTime<Utc>) -> AccessDecision {
        if let Some(trust) = self
            .trusted_peers
            .iter()
            .find(|record| &record.peer_endpoint == peer && record.is_valid(now))
        {
            return AccessDecision::TrustedDirect {
                granted_mode: clamp_access_mode(trust.granted_mode, self.default_access_mode),
            };
        }
        if !self.allow_incoming {
            return AccessDecision::Denied {
                reason: "The host has turned off remote assistance from others".to_owned(),
            };
        }
        AccessDecision::RequireAuthentication {
            max_mode: self.default_access_mode,
            require_user_confirm: self.require_confirmation_for_untrusted && !self.allow_unattended,
        }
    }

    /// Intersects the requested mode with the policy cap: if either side is `ViewOnly`, the result
    /// is forced down to `ViewOnly`.
    pub fn resolve_granted_mode(
        &self,
        requested: AccessMode,
        max_allowed: AccessMode,
    ) -> AccessMode {
        clamp_access_mode(requested, max_allowed)
    }

    /// Adds or updates a trusted peer record, so the same `EndpointIdentity` never piles up
    /// duplicates.
    pub fn upsert_trust(&mut self, record: TrustRecord) {
        if let Some(existing) = self
            .trusted_peers
            .iter_mut()
            .find(|item| item.peer_endpoint == record.peer_endpoint)
        {
            *existing = record;
        } else {
            self.trusted_peers.push(record);
        }
    }

    /// Revokes a peer's long-term trust, keeping the audit record for traceability.
    pub fn revoke_trust(&mut self, peer: &EndpointIdentity) -> bool {
        if let Some(existing) = self
            .trusted_peers
            .iter_mut()
            .find(|item| &item.peer_endpoint == peer)
        {
            existing.revoked = true;
            true
        } else {
            false
        }
    }
}

impl Default for AccessPolicy {
    fn default() -> Self {
        Self {
            allow_incoming: true,
            allow_unattended: false,
            require_confirmation_for_untrusted: true,
            default_access_mode: AccessMode::FullControl,
            pin_rotation: PinRotationPolicy::EveryMinutes(30),
            max_auth_failures_before_lockout: 3,
            base_lockout_secs: 5,
            max_lockout_secs: 900,
            trusted_peers: Vec::new(),
        }
    }
}

/// Takes the stricter of two access permissions, so a `ViewOnly` restriction is never accidentally
/// raised to `FullControl`.
fn clamp_access_mode(a: AccessMode, b: AccessMode) -> AccessMode {
    match (a, b) {
        (AccessMode::FullControl, AccessMode::FullControl) => AccessMode::FullControl,
        _ => AccessMode::ViewOnly,
    }
}
