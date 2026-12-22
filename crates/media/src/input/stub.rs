//! Placeholder keyboard/mouse input injection for non-Windows platforms, keeping the workspace
//! compiling cleanly across platforms.
//!
//! @author kongweiguang

use nndesk_application::{AppError, ports::media::InputInjector};
use nndesk_protocol::ReliableInputEvent;

/// Placeholder input injector for non-Windows platforms; every injection request returns an
/// explicit error.
#[derive(Clone, Debug)]
pub struct StubInputInjector {
    reason: String,
}

impl StubInputInjector {
    /// Builds the placeholder input injector with the given reason.
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl InputInjector for StubInputInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Err(AppError::Media(self.reason.clone()))
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Err(AppError::Media(self.reason.clone()))
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Err(AppError::Media(self.reason.clone()))
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}
