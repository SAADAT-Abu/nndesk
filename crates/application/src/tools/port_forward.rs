//! Port mapping rule and tunnel lifecycle orchestration service, blocking port binding conflicts
//! and establishing forwarding channels over Plane 3 bulk streams.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use nndesk_domain::PortMappingRule;
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use uuid::Uuid;

use crate::{error::AppError, ports::transport::BulkStream};

/// Port mapping use case service, maintaining rule set invariants and orchestrating the
/// `PortForwardFrame` open/close handshake.
pub struct PortForwardService {
    rules: Mutex<BTreeMap<Uuid, PortMappingRule>>,
    next_stream_id: AtomicU64,
}

impl Default for PortForwardService {
    /// Consistent with `new()`, so tunnel stream IDs always start at 1 rather than 0.
    fn default() -> Self {
        Self::new()
    }
}

impl PortForwardService {
    /// Creates an empty port mapping orchestration service.
    pub fn new() -> Self {
        Self {
            rules: Mutex::new(BTreeMap::new()),
            next_stream_id: AtomicU64::new(1),
        }
    }

    /// Returns every current port mapping rule.
    pub fn list_rules(&self) -> Vec<PortMappingRule> {
        let guard = self.rules.lock().expect("port rules mutex poisoned");
        guard.values().cloned().collect()
    }

    /// Adds or updates a port mapping rule; refused if validation fails or the listen address
    /// conflicts with an existing enabled rule.
    pub fn upsert_rule(&self, rule: PortMappingRule) -> Result<(), AppError> {
        rule.validate()?;
        let mut guard = self.rules.lock().expect("port rules mutex poisoned");
        if rule.enabled {
            for existing in guard.values() {
                if existing.enabled && rule.conflicts_with(existing) {
                    return Err(AppError::Conflict(format!(
                        "Port forwarding rules '{}' and '{}' have a listening conflict on {}:{}",
                        rule.name, existing.name, rule.bind_host, rule.bind_port
                    )));
                }
            }
        }
        guard.insert(rule.id, rule);
        Ok(())
    }

    /// Deletes the given port mapping rule, returning whether it existed and was deleted.
    pub fn remove_rule(&self, rule_id: Uuid) -> bool {
        let mut guard = self.rules.lock().expect("port rules mutex poisoned");
        guard.remove(&rule_id).is_some()
    }

    /// Opens a remote port forwarding tunnel per the rule on the given Plane 3 `BulkStream` and
    /// waits for the peer's confirmation.
    pub async fn open_tunnel(
        &self,
        rule_id: Uuid,
        stream: &dyn BulkStream,
    ) -> Result<u64, AppError> {
        let rule = {
            let guard = self.rules.lock().expect("port rules mutex poisoned");
            guard.get(&rule_id).cloned().ok_or_else(|| {
                AppError::NotFound(format!("Port forwarding rule {rule_id} not found"))
            })?
        };
        if !rule.enabled {
            return Err(AppError::InvalidState(format!(
                "Port forwarding rule '{}' is currently disabled",
                rule.name
            )));
        }

        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
                stream_id,
                rule_id: rule.id,
                protocol: rule.protocol,
                target_host: rule.target_host,
                target_port: rule.target_port,
            }))
            .await?;

        match stream.recv_frame().await? {
            Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id: ack_id,
                accepted: true,
                ..
            })) if ack_id == stream_id => Ok(stream_id),
            Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id: ack_id,
                accepted: false,
                reason,
            })) if ack_id == stream_id => Err(AppError::Transport(reason.unwrap_or_else(|| {
                "The peer refused to open the port forwarding tunnel".to_owned()
            }))),
            other => Err(AppError::Transport(format!(
                "Opening the port forwarding tunnel received an unexpected frame: {other:?}"
            ))),
        }
    }

    /// Sends the peer a notification to close the port forwarding tunnel.
    pub async fn close_tunnel(
        &self,
        stream_id: u64,
        reason: Option<String>,
        stream: &dyn BulkStream,
    ) -> Result<(), AppError> {
        stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason,
            }))
            .await
    }
}
