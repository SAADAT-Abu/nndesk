//! MttVDD injectable display enumeration/CCD ports and the real Windows production implementation.
//!
//! @author kongweiguang

#[cfg(windows)]
use crate::error::InfraError;
use crate::platform::{
    virtual_display::{DisplayAdapterInfo, DisplayModeCandidate},
    win_idd_driver::VirtualDisplayMountMode,
    win_idd_mtt::MttVddOpError,
};

/// MttVDD host display adapter enumeration port (replaceable by a double).
pub trait MttVddDisplayEnumeratorPort: Send + Sync {
    /// Enumerates every display adapter on the current host (keeping the system enumeration order,
    /// for a stable reorder mapping).
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError>;

    /// Queries the list of display modes the given display output supports.
    fn supported_modes(
        &self,
        device_name: &str,
    ) -> Result<Vec<DisplayModeCandidate>, MttVddOpError>;
}

/// MttVDD desktop path activation/detach port (CCD operations, replaceable by a double).
pub trait MttVddCcdPort: Send + Sync {
    /// Activates the given output at the target resolution/refresh rate and verifies the mode by
    /// reading it back; failures must return an error for transaction rollback.
    fn activate(
        &self,
        device_name: &str,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(), MttVddOpError>;

    /// Detaches the given virtual output path from the current desktop; returns `WouldBlackout`
    /// only in anti-black-screen cases such as the only active screen.
    fn detach(&self, device_name: &str) -> Result<(), MttVddOpError>;
}

/// Real system display adapter enumeration port: read-only queries with no display side effects.
pub struct SystemMttVddDisplayEnumerator;

impl MttVddDisplayEnumeratorPort for SystemMttVddDisplayEnumerator {
    /// Enumerates host display adapters, converting into structured errors.
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_win::enumerate_host_display_adapters().map_err(|err| {
                MttVddOpError::IoFailure(format!(
                    "Failed to enumerate the host display adapters: {err}"
                ))
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    /// Queries the modes the given output supports.
    fn supported_modes(
        &self,
        device_name: &str,
    ) -> Result<Vec<DisplayModeCandidate>, MttVddOpError> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_win::enumerate_supported_modes(device_name).map_err(
                |err| {
                    MttVddOpError::IoFailure(format!(
                        "Failed to enumerate the modes supported by {device_name}: {err}"
                    ))
                },
            )
        }
        #[cfg(not(windows))]
        {
            Err(MttVddOpError::IoFailure(format!(
                "Cannot enumerate the display modes of {device_name} on non-Windows platforms"
            )))
        }
    }
}

/// Real Windows CCD desktop path activation/detach port.
pub struct SystemMttVddCcdPort;

/// Maps infrastructure display errors into MttVdd structured errors, keeping the typed
/// anti-black-screen/elevation semantics;
/// only called on the real Windows CCD operation path, avoiding unused dead code on non-Windows
/// platforms.
#[cfg(windows)]
fn map_ccd_infra_error(context: &str, err: InfraError) -> MttVddOpError {
    match err {
        InfraError::PermissionDenied { reason, .. } => MttVddOpError::ElevationRequired(reason),
        InfraError::WouldBlackout { reason } => MttVddOpError::WouldBlackout(reason),
        other => MttVddOpError::IoFailure(format!("{context} failed: {other}")),
    }
}

impl MttVddCcdPort for SystemMttVddCcdPort {
    /// Activates a real Windows virtual output and verifies resolution/refresh rate by reading
    /// back, never misreporting a mode that did not take effect as success.
    fn activate(
        &self,
        device_name: &str,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(), MttVddOpError> {
        #[cfg(windows)]
        {
            use crate::platform::virtual_display_ccd::activate_windows_virtual_adapter;
            use crate::platform::virtual_display_win::{
                capture_host_topology_snapshot, enumerate_host_display_adapters,
                read_current_display_mode,
            };
            let adapters = enumerate_host_display_adapters()
                .map_err(|err| map_ccd_infra_error("Enumerating display adapters", err))?;
            let adapter = adapters
                .into_iter()
                .find(|item| item.device_name.eq_ignore_ascii_case(device_name))
                .ok_or_else(|| {
                    MttVddOpError::PnpFailed(format!(
                        "Activating MttVDD output {device_name} failed: the device is not in the live adapter list"
                    ))
                })?;
            let snapshot = capture_host_topology_snapshot().map_err(|err| {
                map_ccd_infra_error("Capturing the display topology snapshot", err)
            })?;
            activate_windows_virtual_adapter(&adapter, &snapshot, width, height, refresh_hz, mode)
                .map_err(|err| map_ccd_infra_error("Activating the MttVDD display output", err))?;
            let actual = read_current_display_mode(device_name).ok_or_else(|| {
                MttVddOpError::PnpFailed(format!(
                    "Cannot read back the current display mode after activating MttVDD output {device_name}"
                ))
            })?;
            let (_, _, actual_w, actual_h, actual_hz, _) = actual;
            if actual_w != width || actual_h != height || actual_hz.abs_diff(refresh_hz) > 1 {
                return Err(MttVddOpError::PnpFailed(format!(
                    "MttVDD output {device_name} mode check failed: expected {width}x{height}@{refresh_hz}Hz, actual {actual_w}x{actual_h}@{actual_hz}Hz"
                )));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (device_name, width, height, refresh_hz, mode);
            Err(MttVddOpError::PnpFailed(
                "CCD virtual display output activation is not supported on non-Windows platforms"
                    .to_owned(),
            ))
        }
    }

    /// Detaches a real Windows virtual output path, passing through the only-display
    /// anti-black-screen refusal as a typed error.
    fn detach(&self, device_name: &str) -> Result<(), MttVddOpError> {
        #[cfg(windows)]
        {
            crate::platform::virtual_display_ccd::detach_windows_virtual_adapter(device_name)
                .map_err(|err| map_ccd_infra_error("Detaching the MttVDD display output", err))
        }
        #[cfg(not(windows))]
        {
            let _ = device_name;
            Err(MttVddOpError::PnpFailed(
                "CCD virtual display output detaching is not supported on non-Windows platforms"
                    .to_owned(),
            ))
        }
    }
}
