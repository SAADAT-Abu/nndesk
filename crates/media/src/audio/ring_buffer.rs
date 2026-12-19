//! 实时音频线程专用的单生产单消费（SPSC）无锁 `f32` 环形缓冲区：
//! 内部容量向上对齐 2 的整数次幂，通过 `Acquire/Release` 原子读写游标同步。
//! 环形缓冲所有权在创建时一次性拆分为不可克隆的 `SpscProducer` / `SpscConsumer`：
//! 写游标、读游标与非原子样本槽位只能分别由持有对应独占句柄的线程访问，安全 Rust
//! 因而无法构造两个生产者或两个消费者；只读统计句柄不暴露任何修改入口。
//!
//! @author kongweiguang

use std::{
    cell::UnsafeCell,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

/// SPSC 共享存储。该类型私有，公开入口只能通过下面的独占端点或只读统计句柄访问。
struct RingInner {
    storage: UnsafeCell<Box<[f32]>>,
    mask: usize,
    capacity: usize,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    dropped_samples: AtomicU64,
}

// SAFETY: `RingInner` 不直接公开。`SpscProducer` 是唯一写 `write_pos` 和空闲槽位的入口，
// `SpscConsumer` 是唯一写 `read_pos` 和已发布槽位的入口；二者均以 `&mut self` 修改状态，
// 且不可克隆。Acquire/Release 发布顺序保证跨线程样本可见性，统计原子可安全并发读取。
unsafe impl Send for RingInner {}
unsafe impl Sync for RingInner {}

/// 环形缓冲构造器/所有者。调用 `split` 后所有权转移给唯一生产者和消费者。
pub struct LockFreeAudioRingBuffer {
    inner: Box<RingInner>,
}

/// 只读环形统计快照入口；可以克隆，但不包含推入、弹出或游标修改方法。
#[derive(Clone)]
pub struct RingStats {
    inner: Arc<RingInner>,
}

/// 唯一 SPSC 生产者句柄（不可克隆，写入方法要求 `&mut self`）。
pub struct SpscProducer {
    inner: Arc<RingInner>,
}

/// 唯一 SPSC 消费者句柄（不可克隆，读取方法要求 `&mut self`）。
pub struct SpscConsumer {
    inner: Arc<RingInner>,
}

impl LockFreeAudioRingBuffer {
    /// 创建不小于 `min_samples` 的 2 次幂容量无锁环形缓冲（下限 1024 样本）。
    pub fn with_min_capacity(min_samples: usize) -> Self {
        let capacity = min_samples.max(1024).next_power_of_two();
        Self {
            inner: Box::new(RingInner {
                storage: UnsafeCell::new(vec![0.0_f32; capacity].into_boxed_slice()),
                mask: capacity - 1,
                capacity,
                write_pos: AtomicUsize::new(0),
                read_pos: AtomicUsize::new(0),
                dropped_samples: AtomicU64::new(0),
            }),
        }
    }

    /// 一次性拆分唯一生产者和消费者；构造器本身随后被消费，无法再次拆分或克隆端点。
    pub fn split(self) -> (SpscProducer, SpscConsumer) {
        let inner: Arc<RingInner> = Arc::from(self.inner);
        (
            SpscProducer {
                inner: Arc::clone(&inner),
            },
            SpscConsumer { inner },
        )
    }

    /// 返回环形缓冲最大可容纳样本数（构造期只读查询）。
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }
}

impl RingStats {
    /// 返回环形缓冲最大可容纳样本数。
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// 返回当前可读样本数量快照。
    pub fn available_read(&self) -> usize {
        available_read(&self.inner)
    }

    /// 返回当前空闲可写样本数量快照。
    pub fn available_write(&self) -> usize {
        available_write(&self.inner)
    }

    /// 返回自创建以来因环形缓冲已满而丢弃的样本总数。
    pub fn dropped_samples(&self) -> u64 {
        self.inner.dropped_samples.load(Ordering::Relaxed)
    }
}

impl SpscProducer {
    /// 返回只读统计句柄，供另一线程查询占用而不取得生产权。
    pub fn stats(&self) -> RingStats {
        RingStats {
            inner: Arc::clone(&self.inner),
        }
    }

    /// 返回当前空闲可写样本数量快照。
    pub fn available_write(&self) -> usize {
        available_write(&self.inner)
    }

    /// 返回当前可读样本数量快照（只读，不改变生产者游标）。
    pub fn available_read(&self) -> usize {
        available_read(&self.inner)
    }

    /// 返回自创建以来因环形缓冲已满而丢弃的样本总数。
    pub fn dropped_samples(&self) -> u64 {
        self.inner.dropped_samples.load(Ordering::Relaxed)
    }

    /// 生产者侧无锁写入样本切片；空间不足时仅写入可容纳前缀并累计丢弃样本。
    pub fn push_slice(&mut self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(inner.capacity);
        let free = inner.capacity.saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write < samples.len() {
            inner
                .dropped_samples
                .fetch_add((samples.len() - to_write) as u64, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        let start = w & inner.mask;
        let first = to_write.min(inner.capacity - start);
        let second = to_write - first;
        // SAFETY: 当前独占生产者只写消费者尚未读取的空闲区间；消费者不会同时写这些槽位。
        unsafe {
            let buf = &mut *inner.storage.get();
            buf[start..start + first].copy_from_slice(&samples[..first]);
            if second > 0 {
                buf[..second].copy_from_slice(&samples[first..to_write]);
            }
        }
        inner
            .write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// 按完整帧粒度写入交错样本，绝不提交半帧；返回样本数（必为 `channels` 整数倍）。
    pub fn push_slice_frames(&mut self, samples: &[f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let complete_samples = (samples.len() / ch) * ch;
        if complete_samples == 0 {
            return 0;
        }
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(inner.capacity);
        let free = inner.capacity.saturating_sub(used);
        let to_write = (free / ch * ch).min(complete_samples);
        if to_write < samples.len() {
            inner
                .dropped_samples
                .fetch_add((samples.len() - to_write) as u64, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        let start = w & inner.mask;
        let first = to_write.min(inner.capacity - start);
        let second = to_write - first;
        // SAFETY: 与 `push_slice` 相同，独占生产者仅写空闲完整帧区间。
        unsafe {
            let buf = &mut *inner.storage.get();
            buf[start..start + first].copy_from_slice(&samples[..first]);
            if second > 0 {
                buf[..second].copy_from_slice(&samples[first..to_write]);
            }
        }
        inner
            .write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// 将多声道交错样本按帧均值下混为单声道写入，实时回调内不分配临时堆内存。
    pub fn push_downmixed_mono(&mut self, interleaved: &[f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let frames = interleaved.len() / ch;
        if frames == 0 {
            return 0;
        }
        let inner = &*self.inner;
        let w = inner.write_pos.load(Ordering::Relaxed);
        let r = inner.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(inner.capacity);
        let free = inner.capacity.saturating_sub(used);
        let to_write = frames.min(free);
        if to_write < frames {
            inner
                .dropped_samples
                .fetch_add((frames - to_write) as u64, Ordering::Relaxed);
        }
        if to_write == 0 {
            return 0;
        }

        // SAFETY: 独占生产者仅写空闲槽位，最后以 Release 一次性发布写游标。
        unsafe {
            let buf = &mut *inner.storage.get();
            for i in 0..to_write {
                let base = i * ch;
                let mono =
                    crate::audio::resampler::downmix_frame_to_mono(&interleaved[base..base + ch]);
                buf[(w.wrapping_add(i)) & inner.mask] = mono;
            }
        }
        inner
            .write_pos
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }
}

impl SpscConsumer {
    /// 返回只读统计句柄。
    pub fn stats(&self) -> RingStats {
        RingStats {
            inner: Arc::clone(&self.inner),
        }
    }

    /// 返回当前可读样本数量快照。
    pub fn available_read(&self) -> usize {
        available_read(&self.inner)
    }

    /// 读取并清零溢出丢弃样本计数（仅消费者可执行，避免统计清零竞态）。
    pub fn take_dropped_samples(&mut self) -> u64 {
        self.inner.dropped_samples.swap(0, Ordering::AcqRel)
    }

    /// 无锁读取最多 `out.len()` 个样本直接写入调用方切片，不分配堆内存。
    pub fn pop_into_slice(&mut self, out: &mut [f32]) -> usize {
        pop_into_slice_inner(&self.inner, out)
    }

    /// 按完整帧读取交错样本；尾部不足一帧的输出空间保持不变，避免声道旋转。
    pub fn pop_into_slice_frames(&mut self, out: &mut [f32], channels: usize) -> usize {
        let ch = channels.max(1);
        let aligned = (out.len() / ch) * ch;
        pop_into_slice_inner(&self.inner, &mut out[..aligned])
    }

    /// 无锁读取最多 `max_samples` 个样本追加到 `out`（非实时消费者使用）。
    pub fn pop_into(&mut self, out: &mut Vec<f32>, max_samples: usize) -> usize {
        if max_samples == 0 {
            return 0;
        }
        let inner = &*self.inner;
        let r = inner.read_pos.load(Ordering::Relaxed);
        let w = inner.write_pos.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(inner.capacity);
        let to_read = avail.min(max_samples);
        if to_read == 0 {
            return 0;
        }

        let start = r & inner.mask;
        let first = to_read.min(inner.capacity - start);
        let second = to_read - first;
        out.reserve(to_read);
        // SAFETY: 独占消费者只读取生产者已 Release 发布、且尚未被覆写的区间。
        unsafe {
            let buf = &*inner.storage.get();
            out.extend_from_slice(&buf[start..start + first]);
            if second > 0 {
                out.extend_from_slice(&buf[..second]);
            }
        }
        inner
            .read_pos
            .store(r.wrapping_add(to_read), Ordering::Release);
        to_read
    }
}

fn available_read(inner: &RingInner) -> usize {
    let w = inner.write_pos.load(Ordering::Acquire);
    let r = inner.read_pos.load(Ordering::Relaxed);
    w.wrapping_sub(r).min(inner.capacity)
}

fn available_write(inner: &RingInner) -> usize {
    let w = inner.write_pos.load(Ordering::Relaxed);
    let r = inner.read_pos.load(Ordering::Acquire);
    let used = w.wrapping_sub(r).min(inner.capacity);
    inner.capacity - used
}

fn pop_into_slice_inner(inner: &RingInner, out: &mut [f32]) -> usize {
    if out.is_empty() {
        return 0;
    }
    let r = inner.read_pos.load(Ordering::Relaxed);
    let w = inner.write_pos.load(Ordering::Acquire);
    let avail = w.wrapping_sub(r).min(inner.capacity);
    let to_read = avail.min(out.len());
    if to_read == 0 {
        return 0;
    }

    let start = r & inner.mask;
    let first = to_read.min(inner.capacity - start);
    let second = to_read - first;
    // SAFETY: 独占消费者只读取已发布区间；生产者在 read_pos 前进前不会覆写这些槽位。
    unsafe {
        let buf = &*inner.storage.get();
        out[..first].copy_from_slice(&buf[start..start + first]);
        if second > 0 {
            out[first..to_read].copy_from_slice(&buf[..second]);
        }
    }
    inner
        .read_pos
        .store(r.wrapping_add(to_read), Ordering::Release);
    to_read
}
