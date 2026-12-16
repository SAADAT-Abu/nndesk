//! MttVDD XML 目标配置写入、PnP 启停等待与无头保活辅助实现。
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
    /// 有界等待 PnP 设备上线并枚举出至少 `expected_outputs` 个 MttVDD 显示输出。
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
                    "等待 MttVDD PnP 就绪超时（状态 {state:?}，枚举到 {} 个输出，期望至少 {expected_outputs} 个）",
                    outputs.len()
                )));
            }
            thread::sleep(self.config.poll_interval);
        }
    }

    /// 有界等待设备脱离启用状态（停用完成）。
    pub(super) fn wait_for_disabled(&self) -> Result<(), MttVddOpError> {
        let deadline = Instant::now() + self.config.wait_timeout;
        loop {
            let state = self.pnp.query_state(&self.config.hardware_id)?;
            if state != MttVddPnpState::Enabled {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(MttVddOpError::Timeout(
                    "等待 MttVDD PnP 设备停用超时".to_owned(),
                ));
            }
            thread::sleep(self.config.poll_interval);
        }
    }

    /// 无头防黑屏保留分支：确保启用态配置至少保持 `count >= 1`，绝不保留 `<count>0</count>` 启用态。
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

    /// 写入目标屏数对应的 XML：既有模板精确补丁保留内容并按需合并请求模式，缺失时生成新配置。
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

    /// 确保设备处于启用/重启后的期望配置：
    /// - 当前 Disabled/Problem：`DICS_ENABLE` 修复启动；
    /// - 当前 Enabled 且 XML/屏数变化或原先非启用：`DICS_DISABLE -> DICS_ENABLE` 由 `FinishInit` 重读 XML；
    /// - 当前 Enabled 且配置未变：仅做就绪等待。
    pub(super) fn ensure_enabled_with_config(
        &self,
        previous_pnp: MttVddPnpState,
        config_changed: bool,
    ) -> Result<(), MttVddOpError> {
        if previous_pnp == MttVddPnpState::Missing {
            return Err(MttVddOpError::PipeUnavailable(format!(
                "未找到硬件 ID 为 {} 的 MttVDD 设备节点",
                self.config.hardware_id
            )));
        }
        let current = self.pnp.query_state(&self.config.hardware_id)?;
        match current {
            MttVddPnpState::Missing => Err(MttVddOpError::PipeUnavailable(format!(
                "未找到硬件 ID 为 {} 的 MttVDD 设备节点",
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

    /// 新屏输出选择：旧输出重排映射完成后，首个未被旧槽位占用的新名称即本次新增监视器。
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
                MttVddOpError::PnpFailed("PnP 重启后未找到本次新增的 MttVDD 显示输出".to_owned())
            })
    }
}
