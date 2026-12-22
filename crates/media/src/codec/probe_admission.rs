//! Isolated admission deduplication of hardware encoders and the process-wide native NVENC
//! capability admission snapshot.
//!
//! Design and constraints:
//! - the parent process cannot read the static capability cache inside the isolated probe child
//!   process directly, so the probe report must be the single source of truth,
//!   publishing to the parent process "which codecs are really admitted for native `NvencNative`"
//!   after each authoritative probe/retest,
//!   so GPUs without NVENC hardware (such as NVIDIA MX series dGPUs) are not woken up and tried
//!   repeatedly, triggering driver faults;
//! - before any authoritative probe completes it allows by default (a `None` snapshot), keeping the
//!   existing behaviour of unit tests and standalone callers;
//! - MF hardware encoder admission is deduplicated per codec: each codec constructs
//!   `MfHardwareEncoder` at most once within a probe,
//!   keeping only the description of the real winning backend and caching failures, avoiding
//!   repeated MFT activation and draining costs of hundreds of milliseconds;
//! - every admission decision is a pure function or injectable closure, so the external `tests/`
//!   can verify them deterministically.
//!
//! @author kongweiguang

use std::sync::{Mutex, OnceLock};

use nndesk_domain::VideoCodecKind;

use crate::codec::{
    hw_guard::is_hardware_codec_allowed,
    probe::{CodecBackendKind, CodecDescriptor, CodecProbeReport},
};

/// The real backend and friendly name returned after an MF hardware encoder is constructed
/// successfully (the single winning MF description for that codec).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmittedMfEncoderInfo {
    pub backend: CodecBackendKind,
    pub friendly_name: String,
}

impl AdmittedMfEncoderInfo {
    /// Builds the admission result from the actually activated encoder backend and name, reused
    /// uniformly by tests and the probe adapter layer.
    pub fn new(backend: CodecBackendKind, friendly_name: impl Into<String>) -> Self {
        Self {
            backend,
            friendly_name: friendly_name.into(),
        }
    }
}

/// Returns whether a backend belongs to the Media Foundation hardware encoder family (for
/// deduplicating MF candidates within a codec).
pub fn is_mf_hardware_backend(backend: CodecBackendKind) -> bool {
    matches!(
        backend,
        CodecBackendKind::MfNvenc
            | CodecBackendKind::MfAmf
            | CodecBackendKind::MfQsv
            | CodecBackendKind::MfGenericHardware
    )
}

#[derive(Default)]
struct CodecAdmissionState {
    native_probed: bool,
    native_admitted: bool,
    mf_probed: bool,
    mf_info: Option<AdmittedMfEncoderInfo>,
    mf_admitted_once: bool,
}

/// Runs hardware encoder baseline admission deduplicated per codec:
/// - native `NvencNative` and MF hardware backends are independent, each probed at most once per
///   codec;
/// - MF only admits the winning description matching the really constructed
///   `(backend, friendly_name)`, removing the other MF descriptions of the same codec;
/// - a failed MF selection result is cached within the same probe and never constructed a second
///   time;
/// - non-hardware descriptions (the OpenH264 software fallback) are always kept as-is.
pub fn admit_validated_hardware_encoders_dedup(
    descriptors: Vec<CodecDescriptor>,
    mut probe_native_nvenc: impl FnMut(VideoCodecKind) -> bool,
    mut probe_mf_hardware: impl FnMut(VideoCodecKind) -> Option<AdmittedMfEncoderInfo>,
) -> Vec<CodecDescriptor> {
    let mut states: Vec<(VideoCodecKind, CodecAdmissionState)> = Vec::new();
    let mut admitted = Vec::with_capacity(descriptors.len());

    for descriptor in descriptors {
        if !descriptor.is_hardware {
            admitted.push(descriptor);
            continue;
        }
        if descriptor.codec == VideoCodecKind::Av1 {
            continue;
        }
        let state_index = if let Some(index) = states
            .iter()
            .position(|(codec, _)| *codec == descriptor.codec)
        {
            index
        } else {
            states.push((descriptor.codec, CodecAdmissionState::default()));
            states.len() - 1
        };
        let state = &mut states[state_index].1;

        match descriptor.backend {
            CodecBackendKind::NvencNative => {
                if !state.native_probed {
                    state.native_probed = true;
                    state.native_admitted = probe_native_nvenc(descriptor.codec);
                }
                if state.native_admitted {
                    admitted.push(descriptor);
                }
            }
            backend if is_mf_hardware_backend(backend) => {
                if !state.mf_probed {
                    state.mf_probed = true;
                    state.mf_info = probe_mf_hardware(descriptor.codec);
                }
                if state.mf_admitted_once {
                    continue;
                }
                let Some(info) = state.mf_info.as_ref() else {
                    continue;
                };
                // Generates the single admission description directly from the backend that really
                // won construction, which must not be dropped silently even if it did not appear in
                // the earlier enumeration list.
                state.mf_admitted_once = true;
                admitted.push(CodecDescriptor {
                    codec: descriptor.codec,
                    backend: info.backend,
                    friendly_name: info.friendly_name.clone(),
                    is_hardware: true,
                    score: info.backend.priority_score(),
                });
            }
            // Native hardware backends of other platforms are handled in their own platform probe
            // flows, kept as-is here to avoid cross-platform regressions.
            _ => admitted.push(descriptor),
        }
    }

    admitted
}

/// Parent process native NVENC admission snapshot: `None` means no authoritative probe has
/// completed yet, allowing by default for compatibility with existing callers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AdmittedNativeNvencCodecs {
    h264: bool,
    hevc: bool,
    av1: bool,
}

static ADMITTED_NATIVE_NVENC_CODECS: OnceLock<Mutex<Option<AdmittedNativeNvencCodecs>>> =
    OnceLock::new();

/// Accesses the parent process native NVENC capability admission slot.
fn native_nvenc_admission_slot() -> &'static Mutex<Option<AdmittedNativeNvencCodecs>> {
    ADMITTED_NATIVE_NVENC_CODECS.get_or_init(|| Mutex::new(None))
}

/// Publishes the native NVENC admission result from the authoritative probe report into the parent
/// process snapshot:
/// only `NvencNative` descriptions that really appear in the report's `encoders` with `is_hardware`
/// allow native NVENC to be created later.
pub fn update_admitted_native_nvenc_codecs_from_report(report: &CodecProbeReport) {
    let admitted = |codec: VideoCodecKind| {
        report.encoders.iter().any(|entry| {
            entry.codec == codec
                && entry.backend == CodecBackendKind::NvencNative
                && entry.is_hardware
        })
    };
    let snapshot = AdmittedNativeNvencCodecs {
        h264: admitted(VideoCodecKind::H264),
        hevc: admitted(VideoCodecKind::Hevc),
        av1: admitted(VideoCodecKind::Av1),
    };
    *native_nvenc_admission_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(snapshot);
}

/// Resets the parent process native NVENC admission snapshot to the "not yet authoritatively
/// probed" allow-by-default state (only for tests or explicit resets).
pub fn clear_admitted_native_nvenc_codecs() {
    *native_nvenc_admission_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
}

/// Returns whether constructing a native NVENC encoder in the parent process is currently allowed
/// for the given codec:
/// before an authoritative probe it returns `true` by default; after the report is published it
/// decides strictly by the report's admission set.
pub fn is_native_nvenc_admitted_for(codec: VideoCodecKind) -> bool {
    let guard = native_nvenc_admission_slot()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    match *guard {
        None => true,
        Some(snapshot) => match codec {
            VideoCodecKind::H264 => snapshot.h264,
            VideoCodecKind::Hevc => snapshot.hevc,
            VideoCodecKind::Av1 => snapshot.av1,
        },
    }
}

/// Combined decision on whether to actually try constructing native NVENC: the DLL must be
/// available and capability admission must pass.
pub fn should_attempt_native_nvenc(codec: VideoCodecKind, dll_available: bool) -> bool {
    dll_available && is_native_nvenc_admitted_for(codec)
}

/// Only runs the construction closure when the current codec has passed native NVENC capability
/// admission; when not admitted it returns `None` without calling the closure at all.
/// Design: gives the factory and zero-copy startup paths an injectable, testable unified gate seam,
/// avoiding scattered duplicate conditions.
pub fn try_create_native_nvenc_if_admitted<T>(
    codec: VideoCodecKind,
    create: impl FnOnce() -> T,
) -> Option<T> {
    is_native_nvenc_admitted_for(codec).then(create)
}

/// Runs the combined native NVENC delayed gate: checks the global hardware shield and codec
/// admission first, lazily probes DLL availability only after both allow,
/// and calls the construction closure last.
/// Design: non-admitted GPUs (such as MX series without NVENC or restricted codecs) must
/// short-circuit before loading `nvEncodeAPI64.dll`,
/// and closure injection makes it deterministically verifiable that the DLL probe and constructor
/// are never called when refused.
pub fn try_native_nvenc_if_admitted<T>(
    codec: VideoCodecKind,
    probe_dll_available: impl FnOnce() -> bool,
    create: impl FnOnce() -> T,
) -> Option<T> {
    if !is_hardware_codec_allowed() || !is_native_nvenc_admitted_for(codec) {
        return None;
    }
    probe_dll_available().then(create)
}

/// Returns whether the single-app window and system service zero-copy paths should try native
/// NVENC: the shield and admission checks run first with zero DLL loading,
/// and only after they pass is the NVENC DLL loaded lazily, so encode attempts do not touch the GPU
/// driver needlessly every time.
#[cfg(windows)]
pub fn should_try_native_nvenc(codec: VideoCodecKind) -> bool {
    try_native_nvenc_if_admitted(
        codec,
        crate::codec::win_nvenc_ffi::is_native_nvenc_dll_available,
        || (),
    )
    .is_some()
}

/// Non-Windows platforms have no native NVENC DLL path, so trying is always refused.
#[cfg(not(windows))]
pub fn should_try_native_nvenc(codec: VideoCodecKind) -> bool {
    let _ = codec;
    false
}
