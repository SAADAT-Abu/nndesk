//! CPAL 输入 PCM 帧的固定容量回收池与所有权边界。
//!
//! 所有样本缓冲在建流期分配；实时回调只借出、填写并归还，背压时丢弃整帧而不增长堆内存。
//!
//! @author kongweiguang

use std::{mem, sync::Arc};

use crossbeam_channel::{Receiver, Sender, bounded};

/// 有界原始 10ms PCM 采集块队列上限（6 帧 × 10ms = 60ms）。
pub(super) const MAX_QUEUED_RAW_PCM_CHUNKS: usize = 6;

/// 固定的可回收 PCM 帧缓冲池。所有 Vec 在流建立期分配，RT 回调只借出/归还，绝不增长堆内存。
pub(super) struct CaptureFramePool {
    tx: Sender<Vec<f32>>,
    rx: Receiver<Vec<f32>>,
}

impl CaptureFramePool {
    /// 预分配固定数量的帧缓冲；池耗尽或下游背压时丢弃整帧，而不是在回调中再分配。
    pub(super) fn new(frame_samples: usize) -> Arc<Self> {
        let (tx, rx) = bounded(MAX_QUEUED_RAW_PCM_CHUNKS + 1);
        for _ in 0..(MAX_QUEUED_RAW_PCM_CHUNKS + 1) {
            let _ = tx.try_send(Vec::with_capacity(frame_samples));
        }
        Arc::new(Self { tx, rx })
    }

    /// 非阻塞借出一个预分配缓冲；池耗尽时返回 `None`，调用方只能丢帧而不能临时分配。
    pub(super) fn checkout(&self) -> Option<Vec<f32>> {
        self.rx.try_recv().ok()
    }
}

/// 回调线程向编码侧交付的定长 10ms 浮点 PCM 块。
pub(crate) struct RawPcmCaptureChunk {
    pub samples: Vec<f32>,
    pub timestamp_us: u64,
    pool: Option<Arc<CaptureFramePool>>,
}

impl RawPcmCaptureChunk {
    /// 为非池化来源（如原生 WASAPI）保留原有构造方式。
    #[cfg(target_os = "windows")]
    pub(crate) fn new(samples: Vec<f32>, timestamp_us: u64) -> Self {
        Self {
            samples,
            timestamp_us,
            pool: None,
        }
    }

    /// 从固定池借出帧缓冲，并在 chunk Drop 时无分配归还，供下一个 RT 回调复用。
    pub(super) fn with_pool(
        samples: Vec<f32>,
        timestamp_us: u64,
        pool: Arc<CaptureFramePool>,
    ) -> Self {
        Self {
            samples,
            timestamp_us,
            pool: Some(pool),
        }
    }
}

impl Drop for RawPcmCaptureChunk {
    /// 将样本缓冲归还固定池；非池化 WASAPI chunk 保持原有 Vec 所有权语义。
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let mut samples = mem::take(&mut self.samples);
            samples.clear();
            // 池通道在创建期有界预分配；归还失败时也只走普通 Drop，不做任何分配。
            let _ = pool.tx.try_send(samples);
        }
    }
}
