//! Audio system endpoint routing and crash self-healing port trait: enumerates input/output
//! devices, safely switches a virtual microphone to the system default recording endpoint and
//! restores idempotently.
//!
//! @author kongweiguang

use nndesk_domain::AudioDeviceBrief;

use crate::error::AppError;

/// System audio endpoint management and default recording device routing port shared by host and
/// viewer (e.g. Windows `IPolicyConfig`).
pub trait AudioEndpointPort: Send + Sync {
    /// Enumerates every playback (output) audio endpoint currently available on the system.
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError>;

    /// Enumerates every microphone/virtual sound card (input) audio endpoint currently available on
    /// the system.
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError>;

    /// Temporarily sets the given recording endpoint (or an auto-detected virtual sound card such
    /// as VB-Cable / Steam Streaming Mic) as the system default recording device.
    ///
    /// Design constraint: before changing the system default endpoint, the implementation must
    /// atomically persist the user's original physical default microphone Endpoint ID to
    /// `audio_endpoint_state.json`, so the physical mic can still be restored losslessly after a
    /// process crash or power loss.
    fn activate_virtual_mic_as_default(
        &self,
        preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError>;

    /// When mic passthrough is turned off or the remote session disconnects, restores the user's
    /// original physical default microphone persisted before the switch; returns `Ok(false)`
    /// idempotently with no pending backup.
    fn restore_original_default_mic(&self) -> Result<bool, AppError>;

    /// On process cold start, scans for a leftover `audio_endpoint_state.json` and self-heals the
    /// restore, so an abnormal exit cannot leave the user's physical microphone silent.
    fn recover_stale_endpoint_on_startup(&self) -> Result<bool, AppError> {
        self.restore_original_default_mic()
    }
}
