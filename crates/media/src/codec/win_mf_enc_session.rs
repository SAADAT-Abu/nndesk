//! Media Foundation hardware encode MFT session lifetime helper module for graceful draining and
//! full destruction:
//! releases the RTWorkQ background worker threads' hold on `IMFDXGIDeviceManager` and the
//! input/output D3D11 surfaces strictly in the order
//! `NOTIFY_END_OF_STREAM -> COMMAND_DRAIN -> bounded wait for drain -> NOTIFY_END_STREAMING -> IMFShutdown::Shutdown -> ShutdownObject`.
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use windows::{
    Win32::Media::MediaFoundation::{
        IMFActivate, IMFMediaEventGenerator, IMFSample, IMFShutdown, IMFTransform,
        METransformDrainComplete, METransformHaveOutput, MF_E_NO_EVENTS_AVAILABLE,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_EVENT_FLAG_NO_WAIT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_OUTPUT_DATA_BUFFER,
    },
    core::Interface,
};

use crate::codec::{
    win_mf_common::{
        AsyncMftEvents, allocate_output_sample, query_output_stream_requirements,
        read_encoded_sample_into_vec,
    },
    win_mf_tuning::renegotiate_encoder_output_type,
};

const ASYNC_DRAIN_SHUTDOWN_TIMEOUT_MS: u64 = 200;
const ASYNC_ENCODE_EVENT_TIMEOUT_MS: u64 = 400;

static MF_ENC_DRAIN_TEARDOWN_COUNT: AtomicU64 = AtomicU64::new(0);

/// Returns the total number of times since process start the MF hardware encoder completed "drain
/// and destroy the old MFT session first, then build the new one".
pub fn mf_enc_teardown_before_rebuild_count() -> u64 {
    MF_ENC_DRAIN_TEARDOWN_COUNT.load(Ordering::Acquire)
}

/// Increments the process-wide "drained and destroyed the old MF session before rebuilding" counter
/// (for external tests to check the lifetime order).
pub(crate) fn record_mf_enc_rebuild_teardown() {
    MF_ENC_DRAIN_TEARDOWN_COUNT.fetch_add(1, Ordering::Release);
}

pub(crate) struct ActiveMftEncoderSession {
    pub(crate) events: AsyncMftEvents,
    pub(crate) transform: IMFTransform,
    pub(crate) activate: IMFActivate,
}

impl ActiveMftEncoderSession {
    /// Drains in-flight output strictly per the async/sync MFT spec and fully shuts down the
    /// underlying RTWorkQ and hardware encode session.
    pub(crate) fn drain_and_shutdown(self, provides_output_samples: bool, output_sample_size: u32) {
        let is_async = self.events.is_async();
        // SAFETY: sends EOS -> DRAIN -> bounded output drain -> END_STREAMING -> Shutdown ->
        // ShutdownObject in turn.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            if is_async {
                if let Ok(ev_gen) = self.transform.cast::<IMFMediaEventGenerator>() {
                    let deadline =
                        Instant::now() + Duration::from_millis(ASYNC_DRAIN_SHUTDOWN_TIMEOUT_MS);
                    loop {
                        match ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                            Ok(ev) => {
                                let kind = ev.GetType().unwrap_or(0);
                                if kind == METransformHaveOutput.0 as u32 {
                                    discard_one_output(
                                        &self.transform,
                                        provides_output_samples,
                                        output_sample_size,
                                    );
                                } else if kind == METransformDrainComplete.0 as u32 {
                                    break;
                                }
                            }
                            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                                if Instant::now() >= deadline {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(_) => break,
                        }
                    }
                }
            } else {
                for _ in 0..16 {
                    if !discard_one_output(
                        &self.transform,
                        provides_output_samples,
                        output_sample_size,
                    ) {
                        break;
                    }
                }
            }
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }

    /// Pushes a single input frame `IMFSample` after waiting for the async NeedInput token (on
    /// `NOTACCEPTING` it drains one output frame first and retries).
    pub(crate) fn feed_input_sample(
        &mut self,
        sample: &IMFSample,
        provides_output_samples: &mut bool,
        output_sample_size: &mut u32,
    ) -> Result<(), AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 && self.events.wait_for_event_until(deadline)? {}
            if self.events.need_input == 0 {
                return Err(AppError::Timeout(
                    "The async encoder timed out waiting for NeedInput".to_owned(),
                ));
            }
        }
        // SAFETY: `sample` contains complete frame data, submitted to input stream 0.
        let res = unsafe { self.transform.ProcessInput(0, sample, 0) };
        let accepted = match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                let mut discard = Vec::new();
                if matches!(
                    poll_session_output_once(
                        &self.transform,
                        provides_output_samples,
                        output_sample_size,
                        &mut discard,
                    ),
                    Ok((true, _))
                ) && self.events.is_async()
                {
                    let _ = self.events.drain_nonblocking();
                    self.events.have_output = self.events.have_output.saturating_sub(1);
                }
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF encoder ProcessInput failed: {e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF encoder ProcessInput failed: {err}"
            ))),
        };
        if accepted.is_ok() && self.events.is_async() {
            self.events.need_input = self.events.need_input.saturating_sub(1);
        }
        accepted
    }

    /// Pulls one frame of hardware encode output bitstream after waiting for the async HaveOutput
    /// token.
    pub(crate) fn pull_encoded_output(
        &mut self,
        provides_output_samples: &mut bool,
        output_sample_size: &mut u32,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool), AppError> {
        out.clear();
        if self.events.is_async() {
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            self.events.drain_nonblocking()?;
            while self.events.have_output == 0 && self.events.wait_for_event_until(deadline)? {}
            if self.events.have_output == 0 {
                return Ok((false, false));
            }
            self.events.have_output -= 1;
        }
        poll_session_output_once(
            &self.transform,
            provides_output_samples,
            output_sample_size,
            out,
        )
    }
}

/// During the drain-and-shutdown phase of the old MFT, takes and discards one leftover output
/// sample, releasing RTWorkQ's hold on the D3D11 surface.
unsafe fn discard_one_output(transform: &IMFTransform, provides: bool, sample_size: u32) -> bool {
    let pre = (!provides)
        .then(|| allocate_output_sample(sample_size.max(256 * 1024)).ok())
        .flatten();
    let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(pre),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;
    // SAFETY: takes and immediately discards the leftover output sample and event, releasing the
    // D3D11 output surface reference RTWorkQ holds.
    unsafe {
        let res = transform.ProcessOutput(0, &mut bufs, &mut status);
        let _ = ManuallyDrop::take(&mut bufs[0].pSample);
        let _ = ManuallyDrop::take(&mut bufs[0].pEvents);
        res.is_ok()
    }
}

/// Runs a single `ProcessOutput`, handling the `MF_E_TRANSFORM_STREAM_CHANGE` output media type
/// refresh automatically.
pub(crate) fn poll_session_output_once(
    transform: &IMFTransform,
    provides_output_samples: &mut bool,
    output_sample_size: &mut u32,
    out: &mut Vec<u8>,
) -> Result<(bool, bool), AppError> {
    for _ in 0..3 {
        let preallocated = (!*provides_output_samples)
            .then(|| allocate_output_sample((*output_sample_size).max(512 * 1024)))
            .transpose()?;
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(preallocated),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: moves out of the `ManuallyDrop` fields right after calling `ProcessOutput` to
        // release the COM references.
        let res = unsafe { transform.ProcessOutput(0, &mut buffers, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
        let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };
        match res {
            Ok(()) => {
                let Some(out_sample) = sample else {
                    return Ok((false, false));
                };
                return Ok((true, read_encoded_sample_into_vec(&out_sample, out)?));
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok((false, false)),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                renegotiate_encoder_output_type(transform)?;
                let (provides, size) = query_output_stream_requirements(transform)?;
                (*provides_output_samples, *output_sample_size) = (provides, size);
            }
            Err(err) => {
                return Err(AppError::Media(format!(
                    "MF hardware encoder ProcessOutput failed: {err}"
                )));
            }
        }
    }
    Ok((false, false))
}
