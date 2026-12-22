//! macOS `CGVirtualDisplay` dynamic reflection HiDPI virtual display spec planning and the
//! `VirtualDisplayDriverBackend` implementation.
//!
//! Design notes:
//! - `MacVirtualDisplaySpec::resolve` and `is_macos_placeholder_display` are public cross-platform,
//!   so the 220 PPI HiDPI single logical point mode locking for `>= 175%` / `> 3440x1800`
//!   and the serial number dedup logic can be unit tested deterministically on every platform;
//! - at runtime, system support is strictly checked through `NSClassFromString` +
//!   `respondsToSelector:`, and `InfraError::Unsupported` is returned faithfully when unsupported.
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::{collections::HashMap, ffi::CString, os::raw::c_void, sync::Mutex};

use nndesk_application::ports::media::{VirtualDisplayHandle, VirtualDisplaySpec};
#[cfg(target_os = "macos")]
use nndesk_domain::VirtualDisplayDriverKind;

use crate::{
    error::InfraError,
    platform::{
        virtual_display::{
            DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot,
            VirtualDisplayDriverBackend,
        },
        win_idd_driver::{PluggedIddSlot, VirtualDisplayMountMode},
    },
};

/// Private non-PnP vendor identifier (`'NN'`) of NNDesk macOS virtual displays, used to tell them
/// exactly apart from real physical displays.
pub const MAC_VIRTUAL_DISPLAY_VENDOR_ID: u32 = 0x4E4E;

/// Vendor ID (`'unkn'`) of the default headless placeholder display WindowServer mounts on macOS
/// when no physical display is connected.
pub const MAC_PLACEHOLDER_VENDOR_ID: u32 = 0x756E_6B6E;

/// Model ID (`'virt'`) of the macOS headless placeholder display.
pub const MAC_PLACEHOLDER_MODEL_ID: u32 = 0x7669_7274;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_vd_is_supported() -> bool;
    fn nndesk_mac_real_physical_display_count(our_vendor_id: u32) -> u32;
    fn nndesk_mac_vd_create(
        utf8_name: *const std::os::raw::c_char,
        pixel_w: u32,
        pixel_h: u32,
        hidpi: bool,
        requested_hz: u32,
        vendor_id: u32,
        serial_num: u32,
        make_primary_if_headless: bool,
        out_display_id: *mut u32,
        out_actual_hz: *mut u32,
    ) -> *mut c_void;
    fn nndesk_mac_vd_destroy(raw_handle: *mut c_void);
}

/// Returns whether the `(vendor_id, model_id)` of a given CoreGraphics display is the macOS system
/// placeholder display used when there is no display.
pub const fn is_macos_placeholder_display(vendor_id: u32, model_id: u32) -> bool {
    vendor_id == MAC_PLACEHOLDER_VENDOR_ID && model_id == MAC_PLACEHOLDER_MODEL_ID
}

/// macOS `CGVirtualDisplay` creation spec after dynamic HiDPI and even pixel normalization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacVirtualDisplaySpec {
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub hidpi: bool,
    pub refresh_hz: u16,
}

impl MacVirtualDisplaySpec {
    /// Computes the best macOS virtual display spec from the controller screen's
    /// `(width, height, scale_percent)`, the requested stream size and the target frame rate.
    ///
    /// Key HiDPI rule:
    /// - when the controller scaling is `>= 175%` (with a half size `>= 960x540`) or the resolution
    ///   is ultra high definition (`w > 3440 || h > 1800` with `h / 2 >= 600`),
    ///   `hidpi = true` is enabled automatically (220 PPI, single logical point mode of
    ///   `pixel / 2`), keeping Retina text sharp without losing modes to the macOS 1x limit.
    pub fn resolve(
        viewer_screen: Option<(u32, u32, u16)>,
        requested_stream: (u32, u32),
        target_fps: u16,
    ) -> Self {
        let (mut w, mut h, mut scale) = match viewer_screen {
            Some((sw, sh, sc)) if sw > 0 && sh > 0 => (sw, sh, sc.max(100)),
            _ if requested_stream.0 >= 640 && requested_stream.1 >= 480 => {
                (requested_stream.0, requested_stream.1, 100)
            }
            _ => (1920, 1080, 100),
        };
        if requested_stream.0 >= 640
            && requested_stream.1 >= 480
            && (w > requested_stream.0 || h > requested_stream.1)
        {
            let k = (f64::from(requested_stream.0) / f64::from(w))
                .min(f64::from(requested_stream.1) / f64::from(h))
                .min(1.0);
            w = (f64::from(w) * k).round() as u32;
            h = (f64::from(h) * k).round() as u32;
            scale = ((f64::from(scale) * k).round() as u16).max(100);
        }
        let fit = (7680.0 / f64::from(w.max(1)))
            .min(4320.0 / f64::from(h.max(1)))
            .min(1.0);
        w = ((f64::from(w) * fit) as u32).clamp(640, 7680) & !1;
        h = ((f64::from(h) * fit) as u32).clamp(480, 4320) & !1;

        let hidpi = (scale >= 175 && w / 2 >= 960 && h / 2 >= 540)
            || ((w > 3440 || h > 1800) && h / 2 >= 600);
        let refresh_hz = if target_fps > 120 {
            144
        } else if target_fps > 60 {
            120
        } else {
            60
        };
        Self {
            pixel_width: w,
            pixel_height: h,
            hidpi,
            refresh_hz,
        }
    }

    /// Returns the logical point width locked into `CGVirtualDisplayMode`.
    pub const fn logical_width(self) -> u32 {
        if self.hidpi {
            self.pixel_width / 2
        } else {
            self.pixel_width
        }
    }

    /// Returns the logical point height locked into `CGVirtualDisplayMode`.
    pub const fn logical_height(self) -> u32 {
        if self.hidpi {
            self.pixel_height / 2
        } else {
            self.pixel_height
        }
    }

    /// Returns the equivalent pixel density of the virtual panel (220 PPI for HiDPI, 110 PPI for
    /// standard 1x).
    pub const fn panel_ppi(self) -> f64 {
        if self.hidpi { 220.0 } else { 110.0 }
    }

    /// Generates a deterministic serial number bound to the resolution, HiDPI and refresh rate
    /// tier, so WindowServer does not mismatch old resolution preferences to the new spec.
    pub const fn deterministic_serial(self) -> u32 {
        let hz_bits: u32 = if self.refresh_hz > 120 {
            2
        } else if self.refresh_hz > 60 {
            1
        } else {
            0
        };
        let hidpi_bit: u32 = if self.hidpi { 1 << 31 } else { 0 };
        hidpi_bit
            | (hz_bits << 29)
            | ((self.pixel_width & 0x7FFF) << 14)
            | (self.pixel_height & 0x3FFF)
    }
}

/// Probes whether the current host runtime really supports macOS `CGVirtualDisplay`.
pub fn is_mac_virtual_display_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: pure read-only reflection probe of Objective-C classes and selectors, without
        // modifying global state.
        unsafe { nndesk_mac_vd_is_supported() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
struct OwnedCgVirtualDisplayPtr(*mut c_void);

#[cfg(target_os = "macos")]
// SAFETY: a `CGVirtualDisplay` instance internally binds a serial GCD queue and is only created and
// destroyed under mutex protection.
unsafe impl Send for OwnedCgVirtualDisplayPtr {}

#[cfg(target_os = "macos")]
impl Drop for OwnedCgVirtualDisplayPtr {
    /// Releases the strong reference to the Objective-C `CGVirtualDisplay`, making WindowServer
    /// unplug the virtual screen immediately.
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: returns the `__bridge_retained` reference to unload the virtual screen.
            unsafe { nndesk_mac_vd_destroy(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Virtual display driver backend based on macOS `CGVirtualDisplay` dynamic reflection.
#[derive(Default)]
pub struct MacVirtualDisplayBackend {
    #[cfg(target_os = "macos")]
    active_displays: Mutex<HashMap<u16, (u32, MacVirtualDisplaySpec, OwnedCgVirtualDisplayPtr)>>,
    #[cfg(target_os = "macos")]
    viewer_scale_hint_pct: Mutex<u16>,
}

impl MacVirtualDisplayBackend {
    /// Builds the default macOS virtual display backend.
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates the remote control client's screen scale hint (for example `200` means 200% Retina),
    /// for the HiDPI decision when creating the next screen.
    pub fn set_viewer_scale_hint_percent(&self, scale_percent: u16) {
        #[cfg(target_os = "macos")]
        if let Ok(mut guard) = self.viewer_scale_hint_pct.lock() {
            *guard = scale_percent.max(100);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = scale_percent;
    }
}

impl VirtualDisplayDriverBackend for MacVirtualDisplayBackend {
    /// Enumerates the real physical screens currently online on macOS (filtering out headless
    /// placeholder displays) and the `CGVirtualDisplay`s this process manages.
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        #[cfg(target_os = "macos")]
        {
            let real_count =
                unsafe { nndesk_mac_real_physical_display_count(MAC_VIRTUAL_DISPLAY_VENDOR_ID) };
            let mut out = Vec::new();
            for idx in 0..real_count {
                out.push(DisplayAdapterInfo {
                    device_name: format!("cgdisplay:physical:{idx}"),
                    device_string: "macOS Physical Display".to_owned(),
                    device_id: format!("APPLE\\PHYSICAL\\{idx}"),
                    active: true,
                    primary: idx == 0,
                    mirroring_driver: false,
                    detected_virtual_driver: None,
                });
            }
            if let Ok(guard) = self.active_displays.lock() {
                for (&handle_id, &(cg_id, _, _)) in guard.iter() {
                    out.push(DisplayAdapterInfo {
                        device_name: format!("cgdisplay:virtual:{cg_id}"),
                        device_string: "NNDesk Virtual Display".to_owned(),
                        device_id: format!("APPLE\\NNDESK_IDD\\{handle_id}"),
                        active: true,
                        primary: real_count == 0,
                        mirroring_driver: false,
                        detected_virtual_driver: Some(VirtualDisplayDriverKind::NndeskIdd),
                    });
                }
            }
            Ok(out)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Vec::new())
        }
    }

    /// Collects the topology snapshot of the physical and virtual displays currently online on
    /// macOS.
    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let adapters = self.enumerate_adapters()?;
        Ok(DisplayTopologySnapshot {
            entries: adapters
                .into_iter()
                .map(|a| DisplayTopologyEntry {
                    device_name: a.device_name,
                    device_string: a.device_string,
                    device_id: a.device_id,
                    active: a.active,
                    primary: a.primary,
                    position_x: 0,
                    position_y: 0,
                    width: if a.active { 1920 } else { 0 },
                    height: if a.active { 1080 } else { 0 },
                    refresh_hz: if a.active { 60 } else { 0 },
                    bits_per_pel: if a.active { 32 } else { 0 },
                    detected_virtual_driver: a.detected_virtual_driver,
                })
                .collect(),
        })
    }

    /// Creates a macOS `CGVirtualDisplay` virtual screen through reflection with the requested
    /// spec.
    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        let mode = if spec.make_primary {
            VirtualDisplayMountMode::HeadlessPrimary
        } else {
            VirtualDisplayMountMode::Extended
        };
        let (handle, _) = self.create_virtual_display_in_slot(spec.slot, spec, mode, &[])?;
        Ok(handle)
    }

    /// Creates a macOS `CGVirtualDisplay` through reflection in the given slot with the dynamic
    /// HiDPI spec, promoting it to the primary display when headless.
    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (slot, spec, mode);
            Err(InfraError::Unsupported {
                feature: "mac_virtual_display",
                reason: "This is not macOS, so CGVirtualDisplay cannot be used to create a virtual display".to_owned(),
            })
        }
        #[cfg(target_os = "macos")]
        {
            if !is_mac_virtual_display_supported() {
                return Err(InfraError::Unsupported {
                    feature: "mac_virtual_display",
                    reason: "The current macOS runtime does not support the CGVirtualDisplay dynamic reflection interface".to_owned(),
                });
            }
            let scale_pct = self
                .viewer_scale_hint_pct
                .lock()
                .map(|g| (*g).max(100))
                .unwrap_or(100);
            let resolved = MacVirtualDisplaySpec::resolve(
                Some((spec.width, spec.height, scale_pct)),
                (spec.width, spec.height),
                spec.refresh_hz,
            );
            let c_name = CString::new(format!("nnDesk virtual display #{}", slot + 1))
                .unwrap_or_else(|_| CString::new("nnDesk Virtual Display").expect("valid cstr"));
            let mut cg_display_id = 0u32;
            let mut actual_hz = 0u32;
            let make_primary = mode != VirtualDisplayMountMode::Extended;
            // SAFETY: the parameters are bounds checked and `c_name` is NUL-terminated, and the
            // returned pointer is managed and released by `OwnedCgVirtualDisplayPtr`.
            let raw_ptr = unsafe {
                nndesk_mac_vd_create(
                    c_name.as_ptr(),
                    resolved.pixel_width,
                    resolved.pixel_height,
                    resolved.hidpi,
                    u32::from(resolved.refresh_hz),
                    MAC_VIRTUAL_DISPLAY_VENDOR_ID,
                    resolved.deterministic_serial(),
                    make_primary,
                    &mut cg_display_id,
                    &mut actual_hz,
                )
            };
            if raw_ptr.is_null() || cg_display_id == 0 {
                return Err(InfraError::VirtualDisplay {
                    reason: format!(
                        "Failed to create the macOS CGVirtualDisplay ({}x{} @{}Hz, HiDPI={})",
                        resolved.pixel_width,
                        resolved.pixel_height,
                        resolved.refresh_hz,
                        resolved.hidpi
                    ),
                });
            }
            let handle_id = u16::try_from(cg_display_id & 0xFFFF)
                .unwrap_or(1)
                .max(u16::from(slot).saturating_add(1));
            let mut guard =
                self.active_displays
                    .lock()
                    .map_err(|_| InfraError::VirtualDisplay {
                        reason: "The macOS virtual display state lock is poisoned".to_owned(),
                    })?;
            guard.insert(
                handle_id,
                (cg_display_id, resolved, OwnedCgVirtualDisplayPtr(raw_ptr)),
            );
            let handle = VirtualDisplayHandle::with_slot_mode(
                handle_id,
                slot,
                spec.mode,
                format!("slot={slot};device=cgdisplay:{cg_display_id}"),
            );
            Ok((handle, None))
        }
    }

    /// Removes the matching `CGVirtualDisplay` instance from the managed table and releases it.
    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        #[cfg(target_os = "macos")]
        {
            let mut guard =
                self.active_displays
                    .lock()
                    .map_err(|_| InfraError::VirtualDisplay {
                        reason: "The macOS virtual display state lock is poisoned".to_owned(),
                    })?;
            let _removed = guard.remove(&handle.display_id);
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = handle;
            Ok(())
        }
    }
}
