//! 主副屏共享连接级 ABR 预算，编码器仅接收各自的份额。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::ports::media::EncoderConfig;
use nndesk_domain::stream::{all_displays_idle, display_bitrate_kbps};

use super::HostMediaRunner;

pub struct StreamBudget {
    primary: Arc<Mutex<Option<HostMediaRunner>>>,
    total: Arc<Mutex<EncoderConfig>>,
    applied: Mutex<EncoderConfig>,
}

impl StreamBudget {
    /// 主屏启动时已经应用连接初值，不重复触发首帧重配。
    pub fn new(
        primary: Arc<Mutex<Option<HostMediaRunner>>>,
        total: Arc<Mutex<EncoderConfig>>,
    ) -> Self {
        let initial = total.lock().unwrap_or_else(|p| p.into_inner()).clone();
        Self {
            primary,
            total,
            applied: Mutex::new(initial),
        }
    }

    /// 仅同步速率和帧率，保留副屏本身的分辨率及编码格式。
    pub fn apply_share(&self, cfg: &mut EncoderConfig, streams: usize) {
        let total = self.total.lock().unwrap_or_else(|p| p.into_inner());
        cfg.bitrate_kbps = display_bitrate_kbps(total.bitrate_kbps, streams);
        cfg.target_fps = total.target_fps;
    }

    /// 任何活跃副屏都应解除空闲冻结，主屏暂时重建时也不冻结。
    pub fn all_idle<'a>(&self, others: impl Iterator<Item = &'a HostMediaRunner>) -> bool {
        let idle = self
            .primary
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(HostMediaRunner::is_in_keepalive);
        all_displays_idle(idle, others.map(HostMediaRunner::is_in_keepalive))
    }

    /// 调用方保持拓扑稳定；仅在成功投递后记账，遇到队列拥塞时下轮重试。
    pub fn rebalance<'a>(
        &self,
        others: impl ExactSizeIterator<Item = (u16, &'a HostMediaRunner, &'a mut EncoderConfig)>,
    ) {
        let mut share = self.total.lock().unwrap_or_else(|p| p.into_inner()).clone();
        share.bitrate_kbps = display_bitrate_kbps(share.bitrate_kbps, others.len() + 1);
        let mut applied = self.applied.lock().unwrap_or_else(|p| p.into_inner());
        if *applied != share
            && let Some(primary) = self
                .primary
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
        {
            match primary.reconfigure(share.clone()) {
                Ok(()) => *applied = share.clone(),
                Err(err) => tracing::warn!(%err, "主屏预算更新失败"),
            }
        }
        for (display_id, runner, current) in others {
            let mut next = current.clone();
            next.bitrate_kbps = share.bitrate_kbps;
            next.target_fps = share.target_fps;
            if next != *current {
                match runner.reconfigure(next.clone()) {
                    Ok(()) => *current = next,
                    Err(err) => tracing::warn!(%err, display_id, "副屏预算更新失败"),
                }
            }
        }
    }
}
