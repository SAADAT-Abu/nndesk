//! Exports for the host session orchestration, admission authentication, multi-slot virtual display
//! and stream negotiation modules.
//!
//! @author kongweiguang

pub mod auth;
mod control_router;
pub mod display_slots;
pub mod host_orchestrator;
mod incoming_handshake;
mod slot_ownership;
pub mod standalone_app;
mod topology_sync;

pub use auth::{
    ColorFormatArbitration, DefaultHostAuthVerifier, HostAuthVerifier, apply_software_codec_clamp,
    negotiate_stream_for_display, negotiate_stream_parameters, resolve_color_and_hdr_exclusivity,
    resolve_h264_profile_hint,
};
pub use display_slots::{AUTO_VIRTUAL_DISPLAY_SLOT, SessionVirtualDisplaySlots};
pub use host_orchestrator::{
    AssistAuthMode, CommittedHostMediaProfile, EffectiveStreamConstraint,
    HostMediaProfileTransaction, HostSessionConfig, HostSessionOrchestrator, HostSessionRecord,
};
pub use topology_sync::SessionTopologySyncState;
