//! macOS VideoToolbox zero-copy async output callback and `JitEncodeScheduler` engine time sampling
//! state slot (a private submodule of `mac_vt_zero_copy`).
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    ffi::c_void,
    sync::{Arc, Mutex},
    time::Instant,
};

use nndesk_application::{AppError, ports::media::EncodedPacketMeta};

use crate::codec::{
    mac_vt_ffi::{
        CmSampleBufferRef, K_VT_ENCODE_INFO_FRAME_DROPPED, OsStatus,
        mac_vt_sample::decode_vt_encoded_sample_to_annex_b,
    },
    mac_vt_policy::{JitEncodeScheduler, VT_INVALID_SESSION_ERR},
};

/// Wakeup hook for the zero-copy encode completion callback (so the `mac_vram_host` encode thread
/// wakes in 0us the moment `in_flight` frees up).
pub type ZeroCopyEncoderWakeFn = Arc<dyn Fn() + Send + Sync>;

/// Product data packet of a single completed zero-copy async encode.
pub struct ZeroCopyEncodedOutput {
    pub display_id: u16,
    pub capture_timestamp_us: u64,
    pub is_keepalive: bool,
    pub meta: EncodedPacketMeta,
    pub payload: Vec<u8>,
}

/// In-flight frame context: strictly isolates leftover callbacks from old destroyed sessions
/// through `session_epoch`.
#[derive(Clone, Copy)]
pub(super) struct InFlightFrameRecord {
    pub token: usize,
    pub session_epoch: u64,
    pub display_id: u16,
    pub capture_timestamp_us: u64,
    pub is_keepalive: bool,
    pub submit_mono_us: u64,
    pub req_key_gen: u64,
    pub requested_key: bool,
}

/// Async pipeline and JIT estimation state shared between the encode thread and VideoToolbox
/// background callback threads.
pub(super) struct AsyncZeroCopyInner {
    pub session_epoch: u64,
    pub next_token: usize,
    pub in_flight_records: VecDeque<InFlightFrameRecord>,
    pub completed_outputs: VecDeque<Result<ZeroCopyEncodedOutput, OsStatus>>,
    pub jit: JitEncodeScheduler,
    pub force_key_gen: u64,
    pub in_flight_key_gen: u64,
    pub satisfied_key_gen: u64,
    pub last_format_ptr: usize,
    pub invalid_session_flagged: bool,
}

impl AsyncZeroCopyInner {
    /// Builds the initialized async shared state.
    pub(super) fn new() -> Self {
        Self {
            session_epoch: 0,
            next_token: 0,
            in_flight_records: VecDeque::with_capacity(4),
            completed_outputs: VecDeque::with_capacity(4),
            jit: JitEncodeScheduler::new(),
            force_key_gen: 1,
            in_flight_key_gen: 0,
            satisfied_key_gen: 0,
            last_format_ptr: 0,
            invalid_session_flagged: false,
        }
    }

    /// Consumes the matching in-flight frame record and immediately updates the
    /// `JitEncodeScheduler` engine time EWMA.
    pub(super) fn take_matching_record(
        &mut self,
        token: usize,
        vt_done_us: u64,
        valid_out: bool,
        status: OsStatus,
    ) -> Option<InFlightFrameRecord> {
        let pos = self
            .in_flight_records
            .iter()
            .position(|r| r.token == token)?;
        let rec = self.in_flight_records.remove(pos)?;
        if rec.session_epoch != self.session_epoch {
            return None;
        }
        self.jit
            .on_completed(rec.submit_mono_us, vt_done_us, valid_out, rec.requested_key);
        if !valid_out && rec.requested_key && self.in_flight_key_gen == rec.req_key_gen {
            self.in_flight_key_gen = 0;
        }
        if status == VT_INVALID_SESSION_ERR {
            self.invalid_session_flagged = true;
        }
        Some(rec)
    }

    /// Pushes the extracted Annex-B frame into the completion queue and updates the keyframe
    /// generation state.
    pub(super) fn commit_extracted_sample(
        &mut self,
        rec: InFlightFrameRecord,
        vt_done_us: u64,
        payload: Vec<u8>,
        extract_res: Result<(bool, usize), AppError>,
    ) {
        if rec.session_epoch != self.session_epoch {
            return;
        }
        match extract_res {
            Ok((is_sync, fmt_addr)) => {
                if !is_sync && self.last_format_ptr != 0 && fmt_addr != self.last_format_ptr {
                    self.force_key_gen = self.force_key_gen.wrapping_add(1).max(1);
                }
                self.last_format_ptr = fmt_addr;
                if is_sync {
                    if rec.req_key_gen > self.satisfied_key_gen {
                        self.satisfied_key_gen = rec.req_key_gen;
                    }
                    if self.in_flight_key_gen == rec.req_key_gen {
                        self.in_flight_key_gen = 0;
                    }
                } else if rec.requested_key && self.in_flight_key_gen == rec.req_key_gen {
                    self.in_flight_key_gen = 0;
                }
                let enc_us = vt_done_us
                    .saturating_sub(rec.submit_mono_us)
                    .min(u64::from(u32::MAX)) as u32;
                self.completed_outputs.push_back(Ok(ZeroCopyEncodedOutput {
                    display_id: rec.display_id,
                    capture_timestamp_us: rec.capture_timestamp_us,
                    is_keepalive: rec.is_keepalive,
                    meta: EncodedPacketMeta {
                        is_keyframe: is_sync,
                        encode_time_us: enc_us,
                        is_hdr10: false,
                        is_chroma_444: false,
                    },
                    payload,
                }));
            }
            Err(_) => {
                if rec.requested_key && self.in_flight_key_gen == rec.req_key_gen {
                    self.in_flight_key_gen = 0;
                }
            }
        }
    }
}

/// Container for the clock base, mutex state and waker shared across callback threads.
pub(super) struct AsyncZeroCopyShared {
    pub clock_origin: Instant,
    pub mutex: Mutex<AsyncZeroCopyInner>,
    pub waker: Option<ZeroCopyEncoderWakeFn>,
}

impl AsyncZeroCopyShared {
    /// Returns a monotonically increasing microsecond timestamp relative to the encoder start base.
    pub(super) fn now_mono_us(&self) -> u64 {
        self.clock_origin.elapsed().as_micros() as u64
    }
}

/// VideoToolbox zero-copy async output callback: samples the engine completion time first thing to
/// update `JitEncodeScheduler`, extracts Annex-B and wakes the encode thread.
pub(super) unsafe extern "C" fn vt_zero_copy_output_callback(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    // SAFETY: `output_callback_ref_con` points at the heap-stable address of
    // `MacVtZeroCopyEncoder::shared`.
    let shared = unsafe { &*output_callback_ref_con.cast::<AsyncZeroCopyShared>() };
    let vt_done_us = shared.now_mono_us();
    let valid_out = status == 0
        && (info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED) == 0
        && !sample_buffer.is_null();

    let Some(record) = shared
        .mutex
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take_matching_record(source_frame_ref_con as usize, vt_done_us, valid_out, status)
    else {
        return;
    };

    if !valid_out {
        if status != 0 {
            shared
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .completed_outputs
                .push_back(Err(status));
        }
        if let Some(waker) = &shared.waker {
            waker();
        }
        return;
    }

    let mut payload = Vec::with_capacity(64 * 1024);
    let extract_res =
        decode_vt_encoded_sample_to_annex_b(status, info_flags, sample_buffer, &mut payload);
    shared
        .mutex
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .commit_extracted_sample(record, vt_done_us, payload, extract_res);

    if let Some(waker) = &shared.waker {
        waker();
    }
}
