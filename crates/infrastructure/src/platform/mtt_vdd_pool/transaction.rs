//! MttVDD XML target config writing, PnP enable/disable waits and headless keepalive helpers.
//!
//! @author kongweiguang

use std::{collections::HashSet, thread, time::Instant};

use crate::platform::{
    mtt_vdd_pool::{MttVddPool, MttVddRecoveryRecord},
    virtual_display::DisplayAdapterInfo,
    win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError, render_mtt_vdd_settings_xml},
    win_mtt_pnp::MttVddPnpState,
    win_mtt_settings::{
        atomic_write_mtt_vdd_settings_xml, map_mtt_settings_io_error, parse_mtt_vdd_settings_count,
        patch_mtt_vdd_settings_xml_with_mode, read_mtt_vdd_settings_xml,
    },
};

impl MttVddPool {
    /// Waits boundedly for the PnP device to come online and enumerate at least `expected_outputs`
    /// MttVDD display outputs.
    pub(super) fn wait_for_ready_outputs(
        &self,
        expected_outputs: u8,
    ) -> Result<Vec<DisplayAdapterInfo>, MttVddOpError> {
        let deadline = Instant::now() + self.config.wait_timeout;
        loop {
            let state = self.pnp.query_state(&self.config.hardware_id)?;
            let outputs = if state == MttVddPnpState::Enabled {
                self.enumerate_mtt_outputs()?
            } else {
                Vec::new()
            };
            if outputs.len() >= usize::from(expected_outputs) {
                return Ok(outputs);
            }
            if Instant::now() >= deadline {
                return Err(MttVddOpError::Timeout(format!(
                    "Timed out waiting for MttVDD PnP readiness (state {state:?}, {} outputs enumerated, expected at least {expected_outputs})",
                    outputs.len()
                )));
            }
            thread::sleep(self.config.poll_interval);
        }
    }

    /// Waits boundedly for the device to leave the enabled state (disable completed).
    pub(super) fn wait_for_disabled(&self) -> Result<(), MttVddOpError> {
        let deadline = Instant::now() + self.config.wait_timeout;
        loop {
            let state = self.pnp.query_state(&self.config.hardware_id)?;
            if state != MttVddPnpState::Enabled {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(MttVddOpError::Timeout(
                    "Timed out waiting for the MttVDD PnP device to be disabled".to_owned(),
                ));
            }
            thread::sleep(self.config.poll_interval);
        }
    }

    /// Headless anti-black-screen keep branch: makes sure the enabled config keeps at least
    /// `count >= 1`, never keeping an enabled `<count>0</count>`.
    pub(super) fn ensure_keepalive_count_one(
        &self,
        snapshot: &MttVddRecoveryRecord,
    ) -> Result<(), MttVddOpError> {
        match snapshot.previous_xml.as_deref() {
            Some(existing) => {
                let parsed = parse_mtt_vdd_settings_count(existing)
                    .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                if parsed == 0 {
                    let patched = patch_mtt_vdd_settings_xml_with_mode(existing, 1, None)
                        .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                    atomic_write_mtt_vdd_settings_xml(&self.config.xml_path, &patched)?;
                }
            }
            None => {
                let rendered = render_mtt_vdd_settings_xml(1, None, None);
                let patched = patch_mtt_vdd_settings_xml_with_mode(&rendered, 1, None)
                    .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?;
                atomic_write_mtt_vdd_settings_xml(&self.config.xml_path, &patched)?;
            }
        }
        Ok(())
    }

    /// Writes the XML for the target display count: an existing template is patched exactly,
    /// keeping its content and merging the requested mode as needed, and a new config is generated
    /// when missing.
    pub(super) fn write_target_xml(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
    ) -> Result<String, MttVddOpError> {
        let prepared = match read_mtt_vdd_settings_xml(&self.config.xml_path)
            .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?
        {
            Some(existing) => {
                patch_mtt_vdd_settings_xml_with_mode(&existing, count, requested_mode)
                    .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?
            }
            None => {
                let rendered = render_mtt_vdd_settings_xml(count, gpu, requested_mode);
                patch_mtt_vdd_settings_xml_with_mode(&rendered, count, requested_mode)
                    .map_err(|err| map_mtt_settings_io_error(&self.config.xml_path, err))?
            }
        };
        atomic_write_mtt_vdd_settings_xml(&self.config.xml_path, &prepared)?;
        Ok(prepared)
    }

    /// Makes sure the device is in the expected config after enable/restart:
    /// - currently Disabled/Problem: `DICS_ENABLE` repairs startup;
    /// - currently Enabled with an XML/display count change, or previously not enabled:
    ///   `DICS_DISABLE -> DICS_ENABLE` makes `FinishInit` reread the XML;
    /// - currently Enabled with an unchanged config: only waits for readiness.
    pub(super) fn ensure_enabled_with_config(
        &self,
        previous_pnp: MttVddPnpState,
        config_changed: bool,
    ) -> Result<(), MttVddOpError> {
        if previous_pnp == MttVddPnpState::Missing {
            return Err(MttVddOpError::PipeUnavailable(format!(
                "No MttVDD device node with hardware ID {} was found",
                self.config.hardware_id
            )));
        }
        let current = self.pnp.query_state(&self.config.hardware_id)?;
        match current {
            MttVddPnpState::Missing => Err(MttVddOpError::PipeUnavailable(format!(
                "No MttVDD device node with hardware ID {} was found",
                self.config.hardware_id
            ))),
            MttVddPnpState::Disabled | MttVddPnpState::Problem => {
                self.pnp.set_enabled(&self.config.hardware_id, true)
            }
            MttVddPnpState::Enabled => {
                if config_changed || previous_pnp != MttVddPnpState::Enabled {
                    self.pnp.set_enabled(&self.config.hardware_id, false)?;
                    self.pnp.set_enabled(&self.config.hardware_id, true)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// New display output selection: after the old output reorder mapping completes, the first new
    /// name not taken by an old slot is the newly added monitor.
    pub(super) fn choose_new_output(
        used_current: &HashSet<String>,
        outputs: &[DisplayAdapterInfo],
    ) -> Result<String, MttVddOpError> {
        outputs
            .iter()
            .find(|adapter| {
                !adapter.device_name.trim().is_empty()
                    && !used_current.contains(&adapter.device_name.to_ascii_lowercase())
            })
            .map(|adapter| adapter.device_name.clone())
            .ok_or_else(|| {
                MttVddOpError::PnpFailed(
                    "The newly added MttVDD display output was not found after the PnP restart"
                        .to_owned(),
                )
            })
    }
}
