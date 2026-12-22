//! Windows WASAPI silent render keepalive stream (`SilentRenderKeepAlive`):
//! keeps submitting silent buffers flagged `AUDCLNT_BUFFERFLAGS_SILENT` to the target render
//! endpoint,
//! preventing the sound card's power-saving sleep from swallowing the first syllable and stopping
//! the regular loopback clock.
//!
//! @author kongweiguang

use nndesk_application::AppError;
use windows::Win32::{
    Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient,
        IMMDevice,
    },
    System::Com::CoTaskMemFree,
};

use crate::audio::win_wasapi_activate::{
    HNS_BUFFER_DURATION_40MS, activate_audio_client_on_device,
};

/// Silent render keepalive stream handle.
pub(crate) struct SilentRenderKeepAlive {
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    buffer_frames: u32,
}

impl SilentRenderKeepAlive {
    /// Starts a shared mode silent keepalive stream on the given render `IMMDevice`.
    pub fn start(endpoint: &IMMDevice) -> Result<Self, AppError> {
        let audio_client = activate_audio_client_on_device(endpoint)?;
        // SAFETY: memory allocated by `GetMixFormat` is released immediately in a matching
        // `CoTaskMemFree`.
        let mix_ptr = unsafe { audio_client.GetMixFormat() }.map_err(|err| {
            AppError::Media(format!("Keep-alive stream GetMixFormat failed: {err}"))
        })?;
        let init_res = unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                HNS_BUFFER_DURATION_40MS,
                0,
                mix_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        init_res.map_err(|err| {
            AppError::Media(format!("Keep-alive stream Initialize failed: {err}"))
        })?;

        let buffer_frames = unsafe { audio_client.GetBufferSize() }.map_err(|err| {
            AppError::Media(format!("Keep-alive stream GetBufferSize failed: {err}"))
        })?;
        let render_client: IAudioRenderClient =
            unsafe { audio_client.GetService() }.map_err(|err| {
                AppError::Media(format!(
                    "The keep-alive stream failed to get IAudioRenderClient: {err}"
                ))
            })?;

        if buffer_frames > 0
            && let Ok(_buf) = unsafe { render_client.GetBuffer(buffer_frames) }
        {
            let _ = unsafe {
                render_client.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            };
        }
        unsafe { audio_client.Start() }.map_err(|err| {
            AppError::Media(format!(
                "Failed to start the silent keep-alive render stream: {err}"
            ))
        })?;

        Ok(Self {
            audio_client,
            render_client,
            buffer_frames,
        })
    }

    /// Tops up silent frames to keep the render clock running continuously; if the endpoint fails
    /// it returns the underlying COM error so the upper layer can trigger a hot rebind.
    pub fn pump_silence(&self) -> Result<(), windows::core::Error> {
        let padding = unsafe { self.audio_client.GetCurrentPadding() }?;
        let avail = self.buffer_frames.saturating_sub(padding);
        if avail > 0 {
            let _ = unsafe { self.render_client.GetBuffer(avail) }?;
            unsafe {
                self.render_client
                    .ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
        }
        Ok(())
    }
}

impl Drop for SilentRenderKeepAlive {
    fn drop(&mut self) {
        unsafe {
            let _ = self.audio_client.Stop();
        }
    }
}
