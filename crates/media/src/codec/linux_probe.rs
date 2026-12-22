//! Linux hardware codec runtime driver probe (`libnvidia-encode.so.1` / `libva.so.2` +
//! `/dev/dri/renderD128..135`).
//!
//! Uses `libloading` dynamic probing and read-only sysfs checks throughout, with zero build-time
//! static CUDA/VA-API/FFmpeg dependencies,
//! reporting the local GPU render node permissions and hardware acceleration library readiness
//! faithfully for logs and UI diagnostics.
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

use libloading::Library;
use tracing::{debug, info};

/// Probe result of a single DRM render node (`/dev/dri/renderD128..135`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxDrmRenderNode {
    pub path: PathBuf,
    pub accessible: bool,
    pub permission_denied: bool,
    pub vendor_id: Option<String>,
    pub vendor_name: String,
}

/// Combined diagnostic report of Linux hardware codec drivers and render nodes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxCodecProbeReport {
    pub render_nodes: Vec<LinuxDrmRenderNode>,
    pub nvenc_available: bool,
    pub vaapi_available: bool,
    pub vaapi_drm_available: bool,
    pub diagnostics: Vec<String>,
}

impl LinuxCodecProbeReport {
    /// Returns whether at least one openable DRM render node was detected on this machine.
    pub fn has_accessible_render_node(&self) -> bool {
        self.render_nodes.iter().any(|node| node.accessible)
    }

    /// Returns whether this machine meets the VA-API runtime readiness conditions (the library file
    /// exists and at least one render node is accessible).
    pub fn is_vaapi_ready(&self) -> bool {
        self.vaapi_available && self.vaapi_drm_available && self.has_accessible_render_node()
    }

    /// Generates a single-line diagnostic summary, for startup logs and troubleshooting.
    pub fn summary_line(&self) -> String {
        format!(
            "Linux hardware codec probe: NVENC={}, VA-API={} (DRM={}), render node={} (accessible={})",
            if self.nvenc_available {
                "loaded"
            } else {
                "not detected"
            },
            if self.vaapi_available {
                "loaded"
            } else {
                "not detected"
            },
            if self.vaapi_drm_available {
                "loaded"
            } else {
                "not detected"
            },
            self.render_nodes.len(),
            self.render_nodes.iter().filter(|n| n.accessible).count(),
        )
    }
}

/// Runs the Linux runtime hardware codec library (NVENC / VA-API) and DRM render node probe.
pub fn probe_linux_hardware_codecs() -> LinuxCodecProbeReport {
    let render_nodes = scan_drm_render_nodes();
    let nvenc_available = probe_dynamic_symbol(
        &["libnvidia-encode.so.1", "libnvidia-encode.so"],
        b"NvEncodeAPICreateInstance\0",
    );
    let vaapi_available = probe_dynamic_symbol(&["libva.so.2", "libva.so"], b"vaInitialize\0");
    let vaapi_drm_available =
        probe_dynamic_symbol(&["libva-drm.so.2", "libva-drm.so"], b"vaGetDisplayDRM\0");

    let mut diagnostics = Vec::new();
    if nvenc_available {
        diagnostics.push(
            "Detected libnvidia-encode.so.1 (the NVIDIA NVENC runtime driver is available)"
                .to_owned(),
        );
    } else {
        diagnostics.push(
            "libnvidia-encode.so.1 was not loaded (not an NVIDIA GPU or the proprietary driver is not installed; skipping NVENC)"
                .to_owned(),
        );
    }

    if vaapi_available && vaapi_drm_available {
        diagnostics.push(
            "Detected libva.so.2 and libva-drm.so.2 (the VA-API runtime libraries are ready)"
                .to_owned(),
        );
    } else if vaapi_available {
        diagnostics.push(
            "libva.so.2 is loaded but libva-drm.so.2 is missing, so VA-API cannot be initialized through a DRM node".to_owned(),
        );
    } else {
        diagnostics.push(
            "libva.so.2 was not loaded (the VA-API runtime is not installed; falling back to OpenH264 software encoding)".to_owned(),
        );
    }

    if render_nodes.is_empty() {
        diagnostics.push(
            "No /dev/dri/renderD128..135 render node was found (no hardware GPU, or /dev/dri is not mounted in the container)"
                .to_owned(),
        );
    } else {
        for node in &render_nodes {
            if node.accessible {
                diagnostics.push(format!(
                    "Render node {} is accessible (vendor: {})",
                    node.path.display(),
                    node.vendor_name
                ));
            } else if node.permission_denied {
                diagnostics.push(format!(
                    "Render node {} exists but permission is insufficient (vendor: {}). Add the current user to the `render` / `video` groups",
                    node.path.display(),
                    node.vendor_name
                ));
            } else {
                diagnostics.push(format!(
                    "Render node {} cannot be opened (vendor: {})",
                    node.path.display(),
                    node.vendor_name
                ));
            }
        }
    }

    let report = LinuxCodecProbeReport {
        render_nodes,
        nvenc_available,
        vaapi_available,
        vaapi_drm_available,
        diagnostics,
    };
    info!("{}", report.summary_line());
    for line in &report.diagnostics {
        debug!(diagnostic = line, "Linux 编解码探测明细");
    }
    report
}

/// Scans `/dev/dri/renderD128` to `/dev/dri/renderD135`, checking read permission and reading the
/// PCI vendor name from sysfs.
fn scan_drm_render_nodes() -> Vec<LinuxDrmRenderNode> {
    let mut nodes = Vec::new();
    for minor in 128u32..=135u32 {
        let name = format!("renderD{minor}");
        let path = PathBuf::from("/dev/dri").join(&name);
        if !path.exists() {
            continue;
        }
        let (accessible, permission_denied) = match OpenOptions::new().read(true).open(&path) {
            Ok(_) => (true, false),
            Err(err) => (false, err.kind() == std::io::ErrorKind::PermissionDenied),
        };
        let vendor_id = read_drm_vendor_id(&name);
        let vendor_name = classify_pci_vendor(vendor_id.as_deref()).to_owned();
        nodes.push(LinuxDrmRenderNode {
            path,
            accessible,
            permission_denied,
            vendor_id,
            vendor_name,
        });
    }
    nodes
}

/// Reads the PCI vendor hex ID from `/sys/class/drm/<render_name>/device/vendor`.
fn read_drm_vendor_id(render_name: &str) -> Option<String> {
    let sysfs_path = Path::new("/sys/class/drm")
        .join(render_name)
        .join("device")
        .join("vendor");
    fs::read_to_string(sysfs_path)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Maps common GPU PCI Vendor IDs to readable vendor names.
fn classify_pci_vendor(vendor_id: Option<&str>) -> &'static str {
    match vendor_id {
        Some("0x10de") => "NVIDIA",
        Some("0x8086") => "Intel",
        Some("0x1002") => "AMD",
        Some("0x1af4") => "VirtIO",
        Some("0x15ad") => "VMware",
        _ => "Unknown GPU",
    }
}

/// Tries `dlopen` on the candidate dynamic library names in order and checks whether the given
/// exported symbol exists.
fn probe_dynamic_symbol(sonames: &[&str], symbol_nul: &[u8]) -> bool {
    for &soname in sonames {
        // SAFETY: only loads the driver runtime library by its standard SONAME and looks up
        // read-only exported symbol pointers, without calling any initialization function.
        let loaded = unsafe {
            Library::new(soname)
                .ok()
                .and_then(|lib| {
                    lib.get::<*const std::ffi::c_void>(symbol_nul)
                        .ok()
                        .map(|_| ())
                })
                .is_some()
        };
        if loaded {
            return true;
        }
    }
    false
}
