use super::{
    CONVERT_CHUNK_SAMPLES, MAX_QUEUED_RAW_PCM_CHUNKS, RawPcmCaptureChunk,
    StatefulCaptureAccumulator, push_converted_input,
};
use crossbeam_channel::{Receiver, TryRecvError, bounded};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
    time::Duration,
};

// Counts only the current test thread, so allocations of other parallel tests do not pollute the
// realtime callback assertions.
thread_local! {
    static TRACK_CALLBACK_ALLOCATIONS: Cell<bool> = const { Cell::new(false) };
}
static CALLBACK_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CallbackAllocationAllocator;

#[global_allocator]
static CALLBACK_ALLOCATOR: CallbackAllocationAllocator = CallbackAllocationAllocator;

fn record_callback_allocation() {
    if TRACK_CALLBACK_ALLOCATIONS.with(Cell::get) {
        CALLBACK_ALLOCATIONS.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

// SAFETY: every method forwards as-is the pointer, layout and alignment constraints guaranteed by
// the GlobalAlloc caller.
unsafe impl GlobalAlloc for CallbackAllocationAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_callback_allocation();
        // SAFETY: the layout comes from the GlobalAlloc calling convention and is handed directly
        // to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr/layout come from the GlobalAlloc calling convention and are returned directly
        // to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_callback_allocation();
        // SAFETY: ptr/layout/new_size come from the GlobalAlloc calling convention and are
        // forwarded directly.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_callback_allocation();
        // SAFETY: the layout comes from the GlobalAlloc calling convention and is handed directly
        // to the system allocator.
        unsafe { System.alloc_zeroed(layout) }
    }
}

struct CallbackAllocationTrace;

impl CallbackAllocationTrace {
    fn start() -> Self {
        CALLBACK_ALLOCATIONS.store(0, AtomicOrdering::Relaxed);
        TRACK_CALLBACK_ALLOCATIONS.with(|tracked| tracked.set(true));
        Self
    }

    fn finish(self) -> usize {
        TRACK_CALLBACK_ALLOCATIONS.with(|tracked| tracked.set(false));
        CALLBACK_ALLOCATIONS.load(AtomicOrdering::Relaxed)
    }
}

impl Drop for CallbackAllocationTrace {
    fn drop(&mut self) {
        TRACK_CALLBACK_ALLOCATIONS.with(|tracked| tracked.set(false));
    }
}

fn accumulator(
    src_rate: u32,
    src_channels: usize,
    dst_channels: usize,
    frame_samples: usize,
) -> (StatefulCaptureAccumulator, Receiver<RawPcmCaptureChunk>) {
    let (tx, rx) = bounded(16);
    let acc = StatefulCaptureAccumulator::new(
        tx,
        src_rate,
        src_channels,
        dst_channels,
        frame_samples,
        "callback-test",
    )
    .expect("valid test capture format");
    (acc, rx)
}

fn receive_chunk(rx: &Receiver<RawPcmCaptureChunk>) -> RawPcmCaptureChunk {
    rx.recv_timeout(Duration::from_secs(1))
        .expect("callback should emit a complete frame")
}

fn assert_samples(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len(), "sample count changed");
    for (index, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (actual - expected).abs() <= 1e-6,
            "sample {index}: actual={actual}, expected={expected}"
        );
    }
}

fn assert_capacities_unchanged(
    acc: &StatefulCaptureAccumulator,
    pending_capacity: usize,
    resampled_capacity: usize,
) {
    assert_eq!(acc.pending.capacity(), pending_capacity);
    assert_eq!(acc.resampled_scratch.capacity(), resampled_capacity);
}

/// Integer formats all go through a fixed stack conversion; an odd trailing sample must not form a
/// half-channel frame, and the second send must also reuse the pool buffer.
fn run_converted_case<T: Copy>(input: &[T], expected: &[f32], convert: impl Fn(T) -> f32) {
    let (mut acc, rx) = accumulator(48_000, 2, 2, 4);
    let pending_capacity = acc.pending.capacity();
    let resampled_capacity = acc.resampled_scratch.capacity();

    let trace = CallbackAllocationTrace::start();
    push_converted_input(&mut acc, input, &convert);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "integer conversion allocated in callback");
    assert_capacities_unchanged(&acc, pending_capacity, resampled_capacity);

    let first = receive_chunk(&rx);
    assert_eq!(first.samples.len(), 4);
    assert!(first.samples.capacity() >= 4);
    assert_samples(&first.samples, expected);
    drop(first);

    let trace = CallbackAllocationTrace::start();
    push_converted_input(&mut acc, input, &convert);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "recycled integer callback allocated");
    assert_capacities_unchanged(&acc, pending_capacity, resampled_capacity);
    let second = receive_chunk(&rx);
    assert_samples(&second.samples, expected);
    drop(second);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
}

/// F32 is CPAL's direct path, separately verified to also go through no runtime Vec growth.
fn run_f32_case(input: &[f32], expected: &[f32]) {
    let (mut acc, rx) = accumulator(48_000, 2, 2, 4);
    let pending_capacity = acc.pending.capacity();
    let resampled_capacity = acc.resampled_scratch.capacity();

    let trace = CallbackAllocationTrace::start();
    acc.push_f32(input);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "F32 callback allocated");
    assert_capacities_unchanged(&acc, pending_capacity, resampled_capacity);

    let chunk = receive_chunk(&rx);
    assert_eq!(chunk.samples.len(), 4);
    assert_samples(&chunk.samples, expected);
    drop(chunk);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
}

#[test]
fn cpal_input_formats_preserve_frame_alignment_without_callback_allocations() {
    run_converted_case(
        &[0_i16, i16::MAX, -i16::MAX, i16::MIN, 123],
        &[0.0, 1.0, -1.0, f32::from(i16::MIN) / f32::from(i16::MAX)],
        |sample| f32::from(sample) / f32::from(i16::MAX),
    );
    run_converted_case(
        &[0_u16, u16::MAX, 32_768, u16::MAX, 123],
        &[
            -1.0,
            (65_535.0 / 32_768.0) - 1.0,
            0.0,
            (65_535.0 / 32_768.0) - 1.0,
        ],
        |sample| (f32::from(sample) / 32_768.0) - 1.0,
    );
    run_converted_case(
        &[0_i32, i32::MAX, -i32::MAX, i32::MIN, 123],
        &[
            0.0,
            1.0,
            -1.0,
            (f64::from(i32::MIN) / f64::from(i32::MAX)) as f32,
        ],
        |sample| (f64::from(sample) / f64::from(i32::MAX)) as f32,
    );
    run_f32_case(&[0.0, 0.5, -0.5, 1.0, 99.0], &[0.0, 0.5, -0.5, 1.0]);
}

#[test]
fn multi_chunk_f32_input_never_emits_partial_frames_or_grows_buffers() {
    let input: Vec<f32> = (0..(CONVERT_CHUNK_SAMPLES + 2))
        .map(|index| index as f32)
        .collect();
    let continuation: Vec<f32> = (0..1022)
        .map(|index| (CONVERT_CHUNK_SAMPLES + 2 + index) as f32)
        .collect();
    let mut expected_next = Vec::with_capacity(1024);
    expected_next.extend_from_slice(&input[CONVERT_CHUNK_SAMPLES..]);
    expected_next.extend_from_slice(&continuation);

    let (mut acc, rx) = accumulator(48_000, 2, 2, 1024);
    let pending_capacity = acc.pending.capacity();
    let resampled_capacity = acc.resampled_scratch.capacity();

    let trace = CallbackAllocationTrace::start();
    acc.push_f32(&input);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "multi-chunk callback allocated");
    assert_capacities_unchanged(&acc, pending_capacity, resampled_capacity);
    assert_eq!(acc.pending.len(), 2, "only the incomplete frame may remain");

    let mut actual = Vec::new();
    for _ in 0..4 {
        let chunk = receive_chunk(&rx);
        assert_eq!(chunk.samples.len(), 1024);
        actual.extend_from_slice(&chunk.samples);
    }
    assert_samples(&actual, &input[..CONVERT_CHUNK_SAMPLES]);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

    let trace = CallbackAllocationTrace::start();
    acc.push_f32(&continuation);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "frame-completion callback allocated");
    assert_capacities_unchanged(&acc, pending_capacity, resampled_capacity);
    let next = receive_chunk(&rx);
    assert_samples(&next.samples, &expected_next);
}

#[test]
fn resampling_and_channel_conversion_stay_within_preallocated_capacity() {
    let input = vec![0.25_f32; CONVERT_CHUNK_SAMPLES];
    let (mut acc, rx) = accumulator(44_100, 2, 1, 480);
    let pending_capacity = acc.pending.capacity();
    let resampled_capacity = acc.resampled_scratch.capacity();

    let trace = CallbackAllocationTrace::start();
    acc.push_f32(&input);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "resampling callback allocated");
    assert_capacities_unchanged(&acc, pending_capacity, resampled_capacity);

    for _ in 0..4 {
        let chunk = receive_chunk(&rx);
        assert_eq!(chunk.samples.len(), 480);
    }
}

/// A full downstream queue and an exhausted frame pool only drop whole frames; returned chunks
/// recycle buffers and must not trigger hidden allocations.
#[test]
fn callback_backpressure_and_pool_exhaustion_never_allocate() {
    let input = vec![0.0_f32; 4 * 32];

    let (tx, rx) = bounded(1);
    let mut full_queue_acc =
        StatefulCaptureAccumulator::new(tx, 48_000, 2, 2, 4, "full-queue-test")
            .expect("valid full-queue test format");
    let pending_capacity = full_queue_acc.pending.capacity();
    let resampled_capacity = full_queue_acc.resampled_scratch.capacity();
    let trace = CallbackAllocationTrace::start();
    full_queue_acc.push_f32(&input);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "full-queue callback allocated");
    assert_capacities_unchanged(&full_queue_acc, pending_capacity, resampled_capacity);
    assert_eq!(rx.len(), 1);

    let (tx, rx) = bounded(16);
    let mut empty_pool_acc =
        StatefulCaptureAccumulator::new(tx, 48_000, 2, 2, 4, "empty-pool-test")
            .expect("valid empty-pool test format");
    let pending_capacity = empty_pool_acc.pending.capacity();
    let resampled_capacity = empty_pool_acc.resampled_scratch.capacity();
    let trace = CallbackAllocationTrace::start();
    empty_pool_acc.push_f32(&input);
    let allocations = trace.finish();
    assert_eq!(allocations, 0, "empty-pool callback allocated");
    assert_capacities_unchanged(&empty_pool_acc, pending_capacity, resampled_capacity);
    assert_eq!(
        rx.len(),
        MAX_QUEUED_RAW_PCM_CHUNKS + 1,
        "only the preallocated pool may be queued"
    );
}
