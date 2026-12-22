//! Linux display session routing, Wayland fractional scaling coordinate conversion, KWin scroll
//! multiplier adaptation and XDG Portal restore token self-healing policy.
//!
//! This module stays fully cross-platform pure logic (no `#[cfg(target_os = "linux")]` gating), so
//! unit tests run 100% deterministically
//! on Windows / macOS development machines and in all-platform CI.
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use nndesk_application::ports::media::DisplayInfo;

/// XDG Desktop Portal `persist_mode = 2` (persisting the permission until the user revokes it
/// explicitly).
pub const PORTAL_PERSIST_UNTIL_REVOKED: u32 = 2;

/// Scale multiplier for discrete scroll injection by old KWin (`< 6.8.80`) through the
/// `xdg-desktop-portal-kde` fake input channel.
pub const KWIN_FAKE_INPUT_UNITS_PER_STEP: i32 = 10;

/// Standard step value of a single notch corresponding to `1/120` of a notch in the protocol
/// layer's high-resolution scrolling.
pub const HIGH_RES_WHEEL_DELTA_PER_NOTCH: i32 = 120;

/// Linux desktop display backend routing result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LinuxDisplayBackend {
    /// Native Wayland session (using XDG Desktop Portal + PipeWire for GStreamer-free screen
    /// capture and RemoteDesktop/uinput input).
    Wayland,
    /// Native X11 session (using `x11rb` XRandR + XShm + XFixes + XTest).
    X11,
}

/// Snapshot of the environment variables needed to detect the Linux display session, passed
/// explicitly so tests do not race on global environment variables.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxSessionEnv {
    pub wayland_display: Option<String>,
    pub xdg_session_type: Option<String>,
    pub display: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub xdg_session_desktop: Option<String>,
}

impl LinuxSessionEnv {
    /// Collects the Linux display session snapshot from the current process environment variables.
    pub fn from_process() -> Self {
        Self {
            wayland_display: non_empty_env("WAYLAND_DISPLAY"),
            xdg_session_type: non_empty_env("XDG_SESSION_TYPE"),
            display: non_empty_env("DISPLAY"),
            xdg_current_desktop: non_empty_env("XDG_CURRENT_DESKTOP"),
            xdg_session_desktop: non_empty_env("XDG_SESSION_DESKTOP"),
        }
    }
}

/// Decides the Linux display backend strictly with "Wayland first, then X11" priority, so XWayland
/// also exporting `DISPLAY` does not misroute to X11.
///
/// When both are missing (typically a `systemd --user` service that did not import the desktop
/// environment variables, or a pure headless terminal),
/// returns a clear Chinese diagnosis containing the `systemctl --user import-environment` fix
/// command.
pub fn detect_linux_display_backend(env: &LinuxSessionEnv) -> Result<LinuxDisplayBackend, String> {
    let wayland_display = trim_non_empty(env.wayland_display.as_deref());
    let session_type = trim_non_empty(env.xdg_session_type.as_deref());
    let x11_display = trim_non_empty(env.display.as_deref());

    // 1. Wayland is checked strictly first, fully immune to misjudgment from the XWayland
    //    compatibility setting `DISPLAY=:0`.
    if wayland_display.is_some()
        || session_type.is_some_and(|kind| kind.eq_ignore_ascii_case("wayland"))
    {
        return Ok(LinuxDisplayBackend::Wayland);
    }

    // 2. Then the native X11 session is checked.
    if x11_display.is_some() || session_type.is_some_and(|kind| kind.eq_ignore_ascii_case("x11")) {
        return Ok(LinuxDisplayBackend::X11);
    }

    // 3. When neither is available, an actionable systemd user environment import diagnosis is
    //    given.
    Err(
        "No usable Linux graphical display session was detected (WAYLAND_DISPLAY, XDG_SESSION_TYPE and DISPLAY are all unset). \
If running as a systemd user service or in the background over SSH, first run this in the desktop session: \
`systemctl --user import-environment WAYLAND_DISPLAY XDG_SESSION_TYPE DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_DESKTOP DBUS_SESSION_BUS_ADDRESS`"
            .to_owned(),
    )
}

/// Reads the current process environment and routes the Linux display backend.
pub fn detect_current_linux_display_backend() -> Result<LinuxDisplayBackend, String> {
    detect_linux_display_backend(&LinuxSessionEnv::from_process())
}

/// Returns whether the current `XDG_CURRENT_DESKTOP` contains a given desktop environment name
/// (supporting colon-separated lists, case-insensitive).
pub fn desktop_env_contains(xdg_current_desktop: Option<&str>, target: &str) -> bool {
    let Some(raw) = trim_non_empty(xdg_current_desktop) else {
        return false;
    };
    raw.split(':')
        .map(str::trim)
        .any(|entry| entry.eq_ignore_ascii_case(target))
}

/// Returns whether the current Wayland compositor needs Portal pointer coordinates scaled by the
/// physical/logical resolution ratio (KDE and Niri do).
pub fn should_scale_wayland_pointer(xdg_current_desktop: Option<&str>) -> bool {
    desktop_env_contains(xdg_current_desktop, "KDE")
        || desktop_env_contains(xdg_current_desktop, "niri")
}

/// Computes the scale factor from the physical pixel coordinate system to the logical one under
/// Wayland fractional scaling.
///
/// Returns `physical / logical` only on desktops needing pointer coordinate conversion (KDE / Niri)
/// with valid physical and logical sizes,
/// falling back safely to `1.0` otherwise so division by zero or non-finite floats cannot pollute
/// D-Bus calls.
pub fn compute_wayland_pointer_scale(
    physical_extent: u32,
    logical_extent: u32,
    xdg_current_desktop: Option<&str>,
) -> f64 {
    if !should_scale_wayland_pointer(xdg_current_desktop)
        || physical_extent == 0
        || logical_extent == 0
    {
        return 1.0;
    }
    f64::from(physical_extent) / f64::from(logical_extent)
}

/// Converts normalized screen coordinates (`0..=65535`) into float coordinates within the Wayland
/// Portal single stream logical coordinate system.
///
/// Follows the `org.freedesktop.portal.RemoteDesktop.NotifyPointerMotionAbsolute` contract:
/// the origin is the target stream's top-left `(0.0, 0.0)`, and the range is clamped to
/// `[0.0, max_logical]` so out-of-bounds values are not dropped by the compositor.
pub fn map_normalized_to_wayland_stream(
    x_norm: u16,
    y_norm: u16,
    logical_width: u32,
    logical_height: u32,
) -> (f64, f64) {
    if logical_width == 0 || logical_height == 0 {
        return (0.0, 0.0);
    }
    let max_x = f64::from(logical_width.saturating_sub(1));
    let max_y = f64::from(logical_height.saturating_sub(1));
    let x = ((f64::from(x_norm) / f64::from(u16::MAX)) * max_x).clamp(0.0, max_x);
    let y = ((f64::from(y_norm) / f64::from(u16::MAX)) * max_y).clamp(0.0, max_y);
    (x, y)
}

/// Logical coordinate system and fractional scaling geometry of a single Wayland Portal video
/// stream.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaylandStreamGeometry {
    pub origin_x: i32,
    pub origin_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_x: f64,
    pub scale_y: f64,
}

/// Converts physical global coordinates into Portal stream-local logical coordinates by the
/// fractional scaling ratio and stream logical origin, clamped to the stream size.
pub fn map_physical_to_wayland_stream(
    physical_x: f64,
    physical_y: f64,
    stream: WaylandStreamGeometry,
) -> (f64, f64) {
    if stream.logical_width == 0 || stream.logical_height == 0 {
        return (0.0, 0.0);
    }
    let safe_sx = if stream.scale_x.is_finite() && stream.scale_x > 0.0 {
        stream.scale_x
    } else {
        1.0
    };
    let safe_sy = if stream.scale_y.is_finite() && stream.scale_y > 0.0 {
        stream.scale_y
    } else {
        1.0
    };
    let max_x = f64::from(stream.logical_width.saturating_sub(1));
    let max_y = f64::from(stream.logical_height.saturating_sub(1));
    let lx = ((physical_x / safe_sx) - f64::from(stream.origin_x)).clamp(0.0, max_x);
    let ly = ((physical_y / safe_sy) - f64::from(stream.origin_y)).clamp(0.0, max_y);
    (lx, ly)
}

/// Converts a relative mouse movement by the fractional scaling factor into a Wayland Portal
/// `NotifyPointerMotion` logical delta.
pub fn map_relative_wayland_delta(dx: i16, dy: i16, scale: f64) -> (f64, f64) {
    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (f64::from(dx) / safe_scale, f64::from(dy) / safe_scale)
}

/// Computes the combined bounding box of multiple displays `(left, top, width, height)`, for
/// initializing the X11 / uinput absolute pointer range.
///
/// Filters abnormal entries with zero width or height, supporting extended displays at negative
/// coordinates to the left of or above the primary.
pub fn compute_virtual_desktop_union(displays: &[DisplayInfo]) -> Option<(i32, i32, u32, u32)> {
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut found = false;

    for disp in displays {
        if disp.width == 0 || disp.height == 0 {
            continue;
        }
        let left = i64::from(disp.x);
        let top = i64::from(disp.y);
        let right = left.saturating_add(i64::from(disp.width));
        let bottom = top.saturating_add(i64::from(disp.height));
        min_x = min_x.min(left);
        min_y = min_y.min(top);
        max_x = max_x.max(right);
        max_y = max_y.max(bottom);
        found = true;
    }

    if !found || max_x <= min_x || max_y <= min_y {
        return None;
    }
    let width = u32::try_from(max_x - min_x).ok()?;
    let height = u32::try_from(max_y - min_y).ok()?;
    let left = i32::try_from(min_x).ok()?;
    let top = i32::try_from(min_y).ok()?;
    Some((left, top, width, height))
}

/// Parses the KWin version string and returns the single-notch scroll multiplier for
/// `NotifyPointerAxisDiscrete`.
///
/// The `xdg-desktop-portal-kde` fake input backend of KWin `< 6.8.80` treats 1 parameter unit as
/// 1/10 of a scroll notch,
/// so it returns `10`; KWin `>= 6.8.80` (including the Plasma 6.9 libei backend) and unparseable
/// versions return `1`.
pub fn kwin_portal_scroll_units_per_step(kwin_version: &str) -> i32 {
    let mut parts = kwin_version.trim().split('.').map(parse_leading_u32);
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => {
            let patch = parts.next().flatten().unwrap_or(0);
            if (major, minor, patch) < (6, 8, 80) {
                KWIN_FAKE_INPUT_UNITS_PER_STEP
            } else {
                1
            }
        }
        _ => 1,
    }
}

/// Combines the current desktop type and KWin version to compute the final step value passed to
/// Portal `NotifyPointerAxisDiscrete`.
pub fn scale_portal_discrete_scroll(
    discrete_steps: i32,
    xdg_current_desktop: Option<&str>,
    kwin_version: Option<&str>,
) -> i32 {
    if discrete_steps == 0 {
        return 0;
    }
    let multiplier = if desktop_env_contains(xdg_current_desktop, "KDE") {
        kwin_version.map_or(1, kwin_portal_scroll_units_per_step)
    } else {
        1
    };
    discrete_steps.saturating_mul(multiplier)
}

/// Residual accumulator converting high-resolution scrolling (`1/120` notch micro steps) into
/// discrete notches, so small touchpad slides are not divided down to zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WheelStepAccumulator {
    remainder_x: i32,
    remainder_y: i32,
}

impl WheelStepAccumulator {
    /// Creates a cleared scroll micro step accumulator.
    pub const fn new() -> Self {
        Self {
            remainder_x: 0,
            remainder_y: 0,
        }
    }

    /// Converts protocol layer scroll deltas into discrete scroll notches `(steps_x, steps_y)`.
    ///
    /// - `high_resolution == false`: `delta_x`/`delta_y` are already discrete notches, passed
    ///   straight through with the corresponding axis residual cleared;
    /// - `high_resolution == true`: outputs a notch for every `120` accumulated micro steps,
    ///   dropping the old opposite residual on a direction reversal to stay responsive.
    pub fn consume(&mut self, delta_x: i16, delta_y: i16, high_resolution: bool) -> (i32, i32) {
        let sx = Self::consume_axis(&mut self.remainder_x, delta_x, high_resolution);
        let sy = Self::consume_axis(&mut self.remainder_y, delta_y, high_resolution);
        (sx, sy)
    }

    /// Resets the horizontal and vertical residuals (called after a session switch or focus loss).
    pub fn reset(&mut self) {
        self.remainder_x = 0;
        self.remainder_y = 0;
    }

    /// Handles single-axis discrete/high-resolution scroll conversion.
    fn consume_axis(remainder: &mut i32, delta: i16, high_resolution: bool) -> i32 {
        if delta == 0 {
            return 0;
        }
        if !high_resolution {
            *remainder = 0;
            return i32::from(delta);
        }
        let d = i32::from(delta);
        if (*remainder > 0 && d < 0) || (*remainder < 0 && d > 0) {
            *remainder = 0;
        }
        let total = remainder.saturating_add(d);
        let steps = total / HIGH_RES_WHEEL_DELTA_PER_NOTCH;
        *remainder = total % HIGH_RES_WHEEL_DELTA_PER_NOTCH;
        steps
    }
}

/// Normalizes `XDG_SESSION_DESKTOP` as the Portal restore token file name suffix, fully blocking
/// path traversal and illegal characters.
///
/// Only ASCII letters, digits, underscores and hyphens are allowed, lowercased; when missing or
/// containing illegal characters it falls back to `"unknown"`.
pub fn sanitize_session_desktop_suffix(xdg_session_desktop: Option<&str>) -> String {
    let Some(raw) = trim_non_empty(xdg_session_desktop) else {
        return "unknown".to_owned();
    };
    let lower = raw.to_ascii_lowercase();
    let is_safe = lower
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if is_safe { lower } else { "unknown".to_owned() }
}

/// Computes the Portal `restore_token` persistence file path isolated by `XDG_SESSION_DESKTOP`
/// (such as `portal_token.kde`).
///
/// When several desktop environments share the same home directory (e.g. GNOME and KDE both
/// installed), tokens of different portal backends are incompatible,
/// so storing them with per-desktop suffixes stops them overwriting and invalidating each other
/// when switching desktop logins.
pub fn portal_restore_token_path(base_dir: &Path, xdg_session_desktop: Option<&str>) -> PathBuf {
    let suffix = sanitize_session_desktop_suffix(xdg_session_desktop);
    base_dir.join(format!("portal_token.{suffix}"))
}

/// Computes the old unsuffixed Portal token file path, for a smooth migration on first upgrade.
pub fn legacy_portal_restore_token_path(base_dir: &Path) -> PathBuf {
    base_dir.join("portal_token")
}

/// Resolves the Linux user data directory (preferring `$XDG_DATA_HOME/nndesk`, then
/// `$HOME/.local/share/nndesk`).
pub fn resolve_portal_token_dir(
    xdg_data_home: Option<&str>,
    home_dir: Option<&str>,
) -> Option<PathBuf> {
    if let Some(xdg) = trim_non_empty(xdg_data_home) {
        return Some(PathBuf::from(xdg).join("nndesk"));
    }
    trim_non_empty(home_dir).map(|home| PathBuf::from(home).join(".local/share/nndesk"))
}

/// Abstraction of the XDG Portal `Start` stage result, driving decisions of the restore token
/// self-healing state machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortalStartOutcome {
    /// Started successfully and returned at least one PipeWire stream, possibly carrying the latest
    /// `restore_token` after portal rotation.
    Success { new_token: Option<String> },
    /// The Portal returned a success code but an empty stream list (typically because a display hot
    /// plug invalidated the old `restore_token`).
    NoStreams,
    /// The user cancelled authorization, D-Bus timed out or the Portal service failed.
    Failed(String),
}

/// Output action of the Portal restore token self-healing state machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortalRecoveryAction {
    /// The session is ready; if `persist_token` is `Some`, the caller must save the new token to
    /// disk immediately.
    Ready { persist_token: Option<String> },
    /// The old token is invalid: the caller must clear the old token on disk, close the old session
    /// and retry at most once without a token.
    ClearTokenAndRetryOnce,
    /// Not self-healable or the retry budget is exhausted: the connection is terminated with a
    /// clear Chinese error.
    Abort(String),
}

/// XDG Desktop Portal `restore_token` lifecycle and failure self-healing state machine.
///
/// Reproduces and pins down Sunshine's recovery policy:
/// - the first connection carries the saved `restore_token` and `persist_mode = 2` (handed
///   preferably to `RemoteDesktop.SelectDevices`);
/// - receiving a changed new `restore_token` requires saving it to disk immediately;
/// - if `NoStreams` is hit while carrying an old token, the old token is cleared automatically and
///   only one retry allowed, preventing an endless loop of prompts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalRestoreTokenStateMachine {
    current_token: Option<String>,
    retried_without_token: bool,
}

impl PortalRestoreTokenStateMachine {
    /// Initializes the state machine with an optional token already saved on disk; blank strings
    /// are normalized to `None`.
    pub fn new(initial_token: Option<String>) -> Self {
        let normalized = initial_token
            .as_deref()
            .and_then(|s| trim_non_empty(Some(s)))
            .map(str::to_owned);
        Self {
            current_token: normalized,
            retried_without_token: false,
        }
    }

    /// Returns the `restore_token` this attempt should carry (when empty the key is omitted to
    /// trigger the authorization picker).
    pub fn current_token(&self) -> Option<&str> {
        self.current_token.as_deref()
    }

    /// Returns whether one tokenless retry after clearing the old token has already been done.
    pub const fn has_retried_without_token(&self) -> bool {
        self.retried_without_token
    }

    /// Advances the state machine from this `Start` stage result, returning the deterministic next
    /// action.
    pub fn on_start_outcome(&mut self, outcome: PortalStartOutcome) -> PortalRecoveryAction {
        match outcome {
            PortalStartOutcome::Success { new_token } => {
                let normalized = new_token
                    .as_deref()
                    .and_then(|s| trim_non_empty(Some(s)))
                    .map(str::to_owned);
                match normalized {
                    Some(tok) if self.current_token.as_deref() != Some(tok.as_str()) => {
                        self.current_token = Some(tok.clone());
                        PortalRecoveryAction::Ready {
                            persist_token: Some(tok),
                        }
                    }
                    _ => PortalRecoveryAction::Ready {
                        persist_token: None,
                    },
                }
            }
            PortalStartOutcome::NoStreams => {
                if self.current_token.is_some() && !self.retried_without_token {
                    self.current_token = None;
                    self.retried_without_token = true;
                    PortalRecoveryAction::ClearTokenAndRetryOnce
                } else {
                    PortalRecoveryAction::Abort(
                        "The XDG Desktop Portal returned no usable display PipeWire stream"
                            .to_owned(),
                    )
                }
            }
            PortalStartOutcome::Failed(reason) => PortalRecoveryAction::Abort(reason),
        }
    }
}

/// Reads a process environment variable and normalizes it to `None` when it contains only
/// whitespace.
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .and_then(|val| trim_non_empty(Some(val.as_str())).map(str::to_owned))
}

/// Trims leading/trailing whitespace and filters empty strings.
fn trim_non_empty(input: Option<&str>) -> Option<&str> {
    input.map(str::trim).filter(|s| !s.is_empty())
}

/// Parses the consecutive ASCII digits at the start of a version segment (compatible with
/// distribution suffixes like `6.8.80-beta1`).
fn parse_leading_u32(segment: &str) -> Option<u32> {
    let digits_len = segment.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    segment[..digits_len].parse::<u32>().ok()
}
