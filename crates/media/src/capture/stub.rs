//! Degraded placeholder screen capture strategy for non-Windows platforms and environments without
//! a desktop session, returning explicit errors without breaking cross-platform compilation.
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{CaptureOutcome, DisplayInfo, ScreenCapturer},
};

/// Cross-platform screen capture fallback implementation that refuses to silently fake black
/// frames; every method returns an explicit diagnosis.
#[derive(Clone, Debug)]
pub struct StubScreenCapturer {
    reason: String,
}

impl StubScreenCapturer {
    /// Builds the placeholder capture strategy with the given degradation reason.
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl ScreenCapturer for StubScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(Vec::new())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        Err(AppError::Media(format!(
            "Cannot switch to display #{display_id}: {}",
            self.reason
        )))
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        Err(AppError::Media(self.reason.clone()))
    }
}
