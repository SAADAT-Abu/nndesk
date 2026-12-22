//! Cross-platform enumeration of audio output (playback/loopback) and input (microphone) endpoints,
//! order-preserving dedup, Chinese/English virtual sound card recognition and precise selection by
//! ID/name.
//!
//! Root-cause design notes:
//! 1. **Output and input are strictly isolated**: with no output device it never falls back across
//!    directions to open the physical microphone;
//! 2. **Order-preserving dedup of multi-pin / multi-host duplicate endpoints**: graphics audio
//!    drivers such as Windows NVIDIA High Definition Audio, with multiple DP/HDMI
//!    or two monitors of the same model, register several active `IMMDevice`s with exactly the same
//!    `FriendlyName` (e.g. two `PHL 279P1 (NVIDIA High Definition Audio)`),
//!    and some platform backends may return duplicates with the same ID.
//!    `deduplicate_audio_devices` dedups at the data source by stable endpoint `id` and normalized
//!    name, preserving order,
//!    and on a name conflict prefers keeping the real GUID of the system's currently active default
//!    endpoint (`is_default == true`);
//! 3. **Chinese/English virtual sound card recognition**: covers both English (`VB-Audio` /
//!    `CABLE Input` / `Virtual Audio`) and Chinese (`虚拟音频` / `UU远程虚拟音频设备` / `虚拟声卡`).
//!
//! @author kongweiguang

use cpal::{
    Device, Host,
    traits::{DeviceTrait, HostTrait},
};
use nndesk_application::AppError;
pub use nndesk_domain::AudioDeviceBrief;

/// Name signature table of common virtual audio cable/virtual microphone render endpoints
/// (lowercase substring and Chinese keyword matching).
const VIRTUAL_MIC_RENDER_PATTERNS: &[&str] = &[
    "cable input",
    "vb-audio",
    "virtual audio",
    "virtual cable",
    "blackhole",
    "voicemeeter",
    "nndesk virtual",
    "nndesk mic",
    "virtual mic",
    "steam streaming microphone",
    "gameviewer",
    "uuremote",
    "uu remote",
    "oray virtual",
    "虚拟音频",
    "虚拟声卡",
    "虚拟麦克风",
];

/// Name signature table of common virtual speaker/headless virtual audio render endpoints
/// (lowercase substring and Chinese keyword matching).
const VIRTUAL_SPEAKER_PATTERNS: &[&str] = &[
    "virtual speaker",
    "nndesk virtual speaker",
    "steam streaming speakers",
    "virtual audio",
    "vb-audio",
    "cable input",
    "blackhole",
    "voicemeeter",
    "虚拟音频",
    "虚拟声卡",
    "虚拟扬声器",
];

/// Type alias of audio endpoint descriptions: aligned directly with the domain contract
/// `nndesk_domain::AudioDeviceBrief`,
/// shared with zero conversion by `CodecCapabilities` capability reporting, the control center
/// "Sound / Peripherals" dropdowns and port hot switching.
pub type AudioDeviceInfo = AudioDeviceBrief;

/// Virtual sound card driver family classification, ensuring the virtual microphone injection
/// render side and recording side fall strictly in the same sound card family, fixing the mute mic
/// bug caused by mismatching multiple virtual sound cards.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VirtualAudioFamily {
    Nndesk,
    VbCable,
    SteamStreaming,
    Voicemeeter,
    UuRemote,
    ToDesk,
    GenericVirtual,
}

impl VirtualAudioFamily {
    /// Returns the automatic selection priority of a virtual sound card family (lower values have
    /// higher priority).
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::Nndesk => 0,
            Self::VbCable => 1,
            Self::SteamStreaming => 2,
            Self::Voicemeeter => 3,
            Self::UuRemote => 4,
            Self::ToDesk => 5,
            Self::GenericVirtual => 6,
        }
    }

    /// Returns the Chinese driver family name for the user interface and diagnostic hints.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nndesk => "NNDesk virtual audio",
            Self::VbCable => "VB-Cable virtual sound card",
            Self::SteamStreaming => "Steam virtual sound card",
            Self::Voicemeeter => "VoiceMeeter virtual sound card",
            Self::UuRemote => "UU Remote virtual audio",
            Self::ToDesk => "ToDesk virtual audio",
            Self::GenericVirtual => "Generic virtual sound card",
        }
    }
}

/// Virtual microphone routing plan bound strictly as a same-family pair (render injection side +
/// system default recording side).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PairedVirtualMicRoute {
    /// Owning virtual sound card family.
    pub family: VirtualAudioFamily,
    /// ID of the render device targeted for virtual sound card audio injection.
    pub render_device_id: String,
    /// Name of the render device targeted for virtual sound card audio injection.
    pub render_device_name: String,
    /// ID of the virtual sound card's system default recording device on the host.
    pub capture_device_id: String,
    /// Name of the virtual sound card's system default recording device on the host.
    pub capture_device_name: String,
}

/// Pure function: classifies a Chinese/English audio endpoint friendly name into its virtual sound
/// card family; ordinary physical speakers/headphones/microphones return `None`.
///
/// Ordering constraint: `VoiceMeeter` must be recognized before `VB-Audio`, so
/// `VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)`
/// is not wrongly classified as `VbCable` and mismatched with the real `CABLE Output`.
pub fn classify_virtual_audio_family(device_name: &str) -> Option<VirtualAudioFamily> {
    let lower = device_name.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("nndesk")
        && (lower.contains("virtual")
            || lower.contains("mic")
            || lower.contains("audio")
            || lower.contains("speaker")
            || lower.contains("虚拟"))
    {
        return Some(VirtualAudioFamily::Nndesk);
    }
    if lower.contains("voicemeeter") {
        return Some(VirtualAudioFamily::Voicemeeter);
    }
    if lower.contains("vb-audio") || lower.contains("cable input") || lower.contains("cable output")
    {
        return Some(VirtualAudioFamily::VbCable);
    }
    if lower.contains("steam streaming") {
        return Some(VirtualAudioFamily::SteamStreaming);
    }
    if lower.contains("uu远程虚拟")
        || lower.contains("uuremote")
        || lower.contains("uu remote")
        || lower.contains("gameviewer")
    {
        return Some(VirtualAudioFamily::UuRemote);
    }
    if lower.contains("todesk virtual audio")
        || lower.contains("oray virtual")
        || (lower.contains("todesk")
            && (lower.contains("virtual") || lower.contains("audio") || lower.contains("虚拟")))
    {
        return Some(VirtualAudioFamily::ToDesk);
    }
    if lower.contains("virtual audio")
        || lower.contains("virtual cable")
        || lower.contains("virtual mic")
        || lower.contains("virtual microphone")
        || lower.contains("virtual speaker")
        || lower.contains("blackhole")
        || lower.contains("scream")
        || lower.contains("虚拟音频")
        || lower.contains("虚拟声卡")
        || lower.contains("虚拟麦克风")
        || lower.contains("虚拟扬声器")
    {
        return Some(VirtualAudioFamily::GenericVirtual);
    }
    None
}

/// Pure function: enumerates every virtual microphone route usable as a strict same-family pair
/// from the online render and recording device lists (sorted stably by family priority and
/// deduped).
///
/// Alignment constraint: matches
/// `nndesk-infrastructure::platform::win_audio_state::enumerate_paired_virtual_mic_devices` item by
/// item.
pub fn enumerate_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
) -> Vec<PairedVirtualMicRoute> {
    let virtual_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = render_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();
    let virtual_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = capture_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();

    if virtual_renders.is_empty() || virtual_captures.is_empty() {
        return Vec::new();
    }

    let mut ranked_captures: Vec<(usize, &AudioDeviceBrief, VirtualAudioFamily)> = virtual_captures
        .iter()
        .enumerate()
        .map(|(idx, &(dev, fam))| (idx, dev, fam))
        .collect();
    ranked_captures.sort_by_key(|(idx, dev, fam)| {
        (
            fam.priority_rank(),
            capture_role_penalty(*fam, &dev.name),
            *idx,
        )
    });

    let mut routes = Vec::new();
    for (_, cap_dev, family) in ranked_captures {
        let Some(render_dev) = pick_best_render_for_family(&virtual_renders, family, Some(cap_dev))
        else {
            continue;
        };
        let duplicate = routes.iter().any(|existing: &PairedVirtualMicRoute| {
            existing.family == family
                && (existing.capture_device_id.eq_ignore_ascii_case(&cap_dev.id)
                    || existing
                        .capture_device_name
                        .eq_ignore_ascii_case(&cap_dev.name))
        });
        if !duplicate {
            routes.push(build_paired_route(family, render_dev, cap_dev));
        }
    }
    routes
}

/// Computes the role penalty of same-family recording endpoints (shared by single selection and
/// full enumeration).
fn capture_role_penalty(family: VirtualAudioFamily, friendly_name: &str) -> u8 {
    let lower = friendly_name.to_lowercase();
    match family {
        VirtualAudioFamily::SteamStreaming => u8::from(!lower.contains("microphone")),
        VirtualAudioFamily::VbCable | VirtualAudioFamily::Voicemeeter => {
            u8::from(!(lower.contains("output") || lower.contains("out")))
        }
        _ => 0,
    }
}

/// Pure function: resolves a strict same-family paired virtual microphone route from the online
/// render and recording device lists.
///
/// Root-cause guarantees:
/// - the render side (injecting audio) and recording side (switching the system default mic) must
///   belong to the same `VirtualAudioFamily`, never mixing across sound cards;
/// - if the given `preferred` hits a render or recording endpoint of some paired virtual sound card
///   family (by ID or name substring), that family is chosen first and followed precisely;
/// - if a virtual sound card exists on one side only (e.g. a virtual speaker with no same-family
///   recording side), it is not judged a usable virtual microphone;
/// - if no paired virtual sound card exists, it returns `None`, never falling back to physical
///   speakers or microphones.
pub fn resolve_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
    preferred: Option<&str>,
) -> Option<PairedVirtualMicRoute> {
    let pref = normalize_device_selector(preferred);

    let virtual_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = render_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();
    let virtual_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = capture_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();

    if virtual_renders.is_empty() || virtual_captures.is_empty() {
        return None;
    }

    if let Some(pref_selector) = pref.as_deref() {
        let matched_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = virtual_captures
            .iter()
            .copied()
            .filter(|(dev, _)| device_matches_selector(dev, pref_selector))
            .collect();
        let matched_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = virtual_renders
            .iter()
            .copied()
            .filter(|(dev, _)| device_matches_selector(dev, pref_selector))
            .collect();

        // Tries the families of all matching recording endpoints in turn, so a first match on an
        // incomplete one-sided device does not miss a later matched paired preferred sound card.
        let mut tried_capture_families = Vec::new();
        for &(_, family) in &matched_captures {
            if tried_capture_families.contains(&family) {
                continue;
            }
            tried_capture_families.push(family);
            if let Some(cap_dev) = pick_best_capture_for_family(&matched_captures, family, None)
                && let Some(render_dev) =
                    pick_best_render_for_family(&matched_renders, family, Some(cap_dev)).or_else(
                        || pick_best_render_for_family(&virtual_renders, family, Some(cap_dev)),
                    )
            {
                return Some(build_paired_route(family, render_dev, cap_dev));
            }
        }

        // If none of the matching recording endpoints has a paired render side, tries the families
        // of all matching render endpoints in turn.
        let mut tried_render_families = Vec::new();
        for &(_, family) in &matched_renders {
            if tried_render_families.contains(&family) {
                continue;
            }
            tried_render_families.push(family);
            if let Some(render_dev) = pick_best_render_for_family(&matched_renders, family, None)
                && let Some(cap_dev) =
                    pick_best_capture_for_family(&virtual_captures, family, Some(render_dev))
            {
                return Some(build_paired_route(family, render_dev, cap_dev));
            }
        }
    }

    const PRIORITY_ORDER: [VirtualAudioFamily; 7] = [
        VirtualAudioFamily::Nndesk,
        VirtualAudioFamily::VbCable,
        VirtualAudioFamily::SteamStreaming,
        VirtualAudioFamily::Voicemeeter,
        VirtualAudioFamily::UuRemote,
        VirtualAudioFamily::ToDesk,
        VirtualAudioFamily::GenericVirtual,
    ];

    for family in PRIORITY_ORDER {
        if let Some(cap_dev) = pick_best_capture_for_family(&virtual_captures, family, None)
            && let Some(render_dev) =
                pick_best_render_for_family(&virtual_renders, family, Some(cap_dev))
        {
            return Some(build_paired_route(family, render_dev, cap_dev));
        }
    }
    None
}

/// Builds the `PairedVirtualMicRoute` result struct.
fn build_paired_route(
    family: VirtualAudioFamily,
    render_dev: &AudioDeviceBrief,
    capture_dev: &AudioDeviceBrief,
) -> PairedVirtualMicRoute {
    PairedVirtualMicRoute {
        family,
        render_device_id: render_dev.id.clone(),
        render_device_name: render_dev.name.clone(),
        capture_device_id: capture_dev.id.clone(),
        capture_device_name: capture_dev.name.clone(),
    }
}

/// Strips the host prefix a `cpal` endpoint ID may carry (such as `wasapi:` / `coreaudio:` /
/// `alsa:`), aligning it with native COM Endpoint IDs.
fn strip_audio_host_prefix(selector: &str) -> &str {
    for prefix in ["wasapi:", "coreaudio:", "alsa:", "pipewire:", "jack:"] {
        if let Some(rest) = selector
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .and_then(|_| selector.get(prefix.len()..))
        {
            return rest.trim();
        }
    }
    selector
}

/// Returns whether a given audio device matches the selector by exact ID (aligning `wasapi:` and
/// other host prefixes in both directions) or by a non-empty case-insensitive name substring.
fn device_matches_selector(dev: &AudioDeviceBrief, selector: &str) -> bool {
    let trimmed_sel = selector.trim();
    if trimmed_sel.is_empty() {
        return false;
    }
    let stripped_sel = strip_audio_host_prefix(trimmed_sel);
    let dev_id = dev.id.trim();
    if !dev_id.is_empty() {
        let stripped_dev_id = strip_audio_host_prefix(dev_id);
        if dev_id.eq_ignore_ascii_case(trimmed_sel)
            || dev_id.eq_ignore_ascii_case(stripped_sel)
            || stripped_dev_id.eq_ignore_ascii_case(trimmed_sel)
            || stripped_dev_id.eq_ignore_ascii_case(stripped_sel)
        {
            return true;
        }
    }
    let lower_sel = stripped_sel.to_lowercase();
    let dev_name_lower = dev.name.trim().to_lowercase();
    if dev_name_lower.is_empty() {
        return false;
    }
    dev_name_lower.contains(&lower_sel) || lower_sel.contains(&dev_name_lower)
}

/// Picks the best matching render injection endpoint within the same virtual sound card family
/// (preferring real microphone injection endpoints and similar sub-channel names).
///
/// Alignment constraint: stays consistent item by item with
/// `nndesk-infrastructure::platform::win_audio_state::pick_best_render_for_family`,
/// so endpoint selection can never drift between the infrastructure layer and the media layer.
fn pick_best_render_for_family<'a>(
    virtual_renders: &[(&'a AudioDeviceBrief, VirtualAudioFamily)],
    family: VirtualAudioFamily,
    counterpart_capture: Option<&AudioDeviceBrief>,
) -> Option<&'a AudioDeviceBrief> {
    virtual_renders
        .iter()
        .enumerate()
        .filter(|(_, (_, fam))| *fam == family)
        .min_by_key(|(idx, (dev, _))| {
            let lower = dev.name.to_lowercase();
            let role_penalty: u8 = match family {
                VirtualAudioFamily::SteamStreaming => u8::from(!lower.contains("microphone")),
                VirtualAudioFamily::VbCable | VirtualAudioFamily::Voicemeeter => {
                    u8::from(!lower.contains("input"))
                }
                _ => u8::from(!is_virtual_mic_render_endpoint_name(&dev.name)),
            };
            let overlap_bonus = counterpart_capture
                .map(|cap| shared_subchannel_score(&dev.name, &cap.name))
                .unwrap_or(0);
            (role_penalty, std::cmp::Reverse(overlap_bonus), *idx)
        })
        .map(|(_, (dev, _))| *dev)
}

/// Picks the best matching recording endpoint within the same virtual sound card family (preferring
/// output/microphone endpoints and similar sub-channel names).
fn pick_best_capture_for_family<'a>(
    virtual_captures: &[(&'a AudioDeviceBrief, VirtualAudioFamily)],
    family: VirtualAudioFamily,
    counterpart_render: Option<&AudioDeviceBrief>,
) -> Option<&'a AudioDeviceBrief> {
    virtual_captures
        .iter()
        .enumerate()
        .filter(|(_, (_, fam))| *fam == family)
        .min_by_key(|(idx, (dev, _))| {
            let role_penalty = capture_role_penalty(family, &dev.name);
            let overlap_bonus = counterpart_render
                .map(|ren| shared_subchannel_score(&ren.name, &dev.name))
                .unwrap_or(0);
            (role_penalty, std::cmp::Reverse(overlap_bonus), *idx)
        })
        .map(|(_, (dev, _))| *dev)
}

/// Computes the shared keyword score of two same-family endpoint names (for precise pairing of
/// multi-channel devices such as `CABLE-A` / `CABLE-B`, `VAIO` / `AUX`).
fn shared_subchannel_score(render_name: &str, capture_name: &str) -> usize {
    let tokenize = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| {
                !c.is_alphanumeric() && c != '-' && !('\u{4e00}'..='\u{9fff}').contains(&c)
            })
            .filter(|tok| {
                !tok.is_empty()
                    && !matches!(
                        *tok,
                        "input" | "output" | "in" | "out" | "speakers" | "microphone" | "mic"
                    )
            })
            .map(str::to_owned)
            .collect()
    };
    let a = tokenize(render_name);
    let b = tokenize(capture_name);
    a.iter().filter(|tok| b.contains(tok)).count()
}

/// Backend identity snapshot of the default device (matched precisely by unique backend endpoint
/// `id` first, falling back to name matching only without an `id`).
struct DefaultEndpointIdentity {
    id: Option<String>,
    name: Option<String>,
}

impl DefaultEndpointIdentity {
    /// Extracts the unique endpoint ID and friendly name from the default `cpal::Device`.
    fn from_device(dev: &Device) -> Self {
        let id = dev
            .id()
            .ok()
            .map(|d| d.id().trim().to_owned())
            .filter(|s| !s.is_empty());
        let name = dev
            .description()
            .ok()
            .map(|d| d.name().trim().to_owned())
            .filter(|s| !s.is_empty());
        Self { id, name }
    }

    /// Returns whether a candidate device matches the system default endpoint: when both sides have
    /// a unique backend `id`, `id` is compared strictly,
    /// so a non-default HDMI/DP port with the same name is not wrongly marked as the default
    /// device.
    fn matches(&self, candidate_id: &str, candidate_name: &str) -> bool {
        if let Some(def_id) = &self.id
            && !candidate_id.is_empty()
        {
            return def_id.eq_ignore_ascii_case(candidate_id);
        }
        self.name.as_deref().is_some_and(|def_name| {
            normalize_display_name_key(def_name) == normalize_display_name_key(candidate_name)
        })
    }
}

/// Returns whether an audio output endpoint name belongs to a virtual audio cable/virtual
/// microphone render endpoint (supports Chinese and English, case-insensitive).
///
/// Design: lets the host auto-detect the virtual microphone injection channel (including
/// `CABLE Input`, `UU远程虚拟音频设备` and so on),
/// strictly excluding physical speaker and headphone endpoints, so the viewer's microphone voice
/// does not echo out of the host's physical speakers.
pub fn is_virtual_mic_render_endpoint_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    VIRTUAL_MIC_RENDER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Returns whether an audio output endpoint name belongs to a virtual speaker/virtual audio
/// endpoint (for headless hosts without physical speakers to bind a loopback render source).
pub fn is_virtual_speaker_endpoint_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    VIRTUAL_SPEAKER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Scans every local `cpal` audio output device, returning the name of the first device matching
/// the virtual microphone render endpoint signatures.
///
/// Constraint: read-only enumeration without opening audio streams; returns `None` when no virtual
/// sound card driver is installed, never falling back to the default physical speaker.
pub fn probe_virtual_mic_render_device() -> Option<String> {
    enumerate_audio_output_devices()
        .into_iter()
        .find(|dev| is_virtual_mic_render_endpoint_name(&dev.name))
        .map(|dev| dev.name)
}

/// Scans local render and recording endpoints, resolving a virtual microphone route usable as a
/// strict same-family pair (injection render side + default recording side).
///
/// Root-cause constraint: returns `Some` only when the same virtual sound card has both an online
/// render side and a recording side, preventing false reports from one-sided virtual speakers or
/// cross-card mismatched mute mics.
pub fn probe_paired_virtual_mic(preferred: Option<&str>) -> Option<PairedVirtualMicRoute> {
    let renders = enumerate_audio_output_devices();
    let captures = enumerate_audio_input_devices();
    resolve_paired_virtual_mic_devices(&renders, &captures, preferred)
}

/// Probes read-only whether a strictly paired usable virtual microphone endpoint exists locally
/// (with both a same-family render side and recording side).
///
/// Design: replaces the old
/// `probe_virtual_mic_render_device().is_some() || has_audio_playback_endpoint()`,
/// ensuring `supports_mic_passthrough` reflects only real virtual microphone passthrough
/// capability, never reporting physical speakers as a virtual microphone.
pub fn has_paired_virtual_mic_endpoint() -> bool {
    probe_paired_virtual_mic(None).is_some()
}

/// Scans the virtual speaker endpoints available among local output devices (for a safe loopback
/// fallback when there is no default physical playback device).
///
/// Safety constraint: virtual speakers are only searched in the `output_devices()` render
/// direction, and accessing any `input_devices()` is strictly forbidden.
pub fn probe_virtual_speaker_output_device() -> Option<AudioDeviceInfo> {
    enumerate_audio_output_devices()
        .into_iter()
        .find(|dev| is_virtual_speaker_endpoint_name(&dev.name))
}

/// Normalizes device selector text: `None`, an empty string, `"default"` or `"auto"` all mean
/// automatic selection/following the system default device.
pub fn normalize_device_selector(selector: Option<&str>) -> Option<String> {
    let trimmed = selector?.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Runs order-preserving dedup on the raw audio device list by stable endpoint `id` and normalized
/// display name, pinning the default device stably to the top.
///
/// Dedup and conflict resolution rules:
/// - filters items with blank names, normalizing leading/trailing and repeated extra whitespace;
/// - if duplicate `id`s or duplicate normalized names exist (e.g. two same-named monitor audio
///   endpoints NVIDIA HDA registers for multiple DP outputs),
///   only a single entry is kept: when a later duplicate is the currently active default endpoint
///   (`is_default == true`) and the existing item is not default,
///   it is replaced in place with that active default endpoint's real `id` and flag, so a user
///   click binds to the endpoint actually producing sound;
/// - finally a stable sort by `is_default` (the default device goes to position 0, and the rest
///   keep the original hardware enumeration order strictly).
pub fn deduplicate_audio_devices<I>(raw_devices: I) -> Vec<AudioDeviceInfo>
where
    I: IntoIterator<Item = AudioDeviceInfo>,
{
    let mut deduped: Vec<AudioDeviceInfo> = Vec::new();
    for mut candidate in raw_devices {
        let collapsed_name = collapse_whitespace(&candidate.name);
        if collapsed_name.is_empty() {
            continue;
        }
        candidate.name = collapsed_name;
        let trimmed_id = candidate.id.trim();
        candidate.id = if trimmed_id.is_empty() {
            candidate.name.clone()
        } else {
            trimmed_id.to_owned()
        };

        let cand_id_key = candidate.id.to_lowercase();
        let cand_name_key = normalize_display_name_key(&candidate.name);

        if let Some(existing) = deduped.iter_mut().find(|item| {
            item.id.to_lowercase() == cand_id_key
                || normalize_display_name_key(&item.name) == cand_name_key
        }) {
            if candidate.is_default && !existing.is_default {
                *existing = candidate;
            } else if candidate.is_virtual {
                existing.is_virtual = true;
            }
            continue;
        }
        deduped.push(candidate);
    }

    deduped.sort_by_key(|info| !info.is_default);
    deduped
}

/// Enumerates every available audio playback (output) device on the current host (order-preserving
/// deduped, default device first).
pub fn enumerate_audio_output_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_id = host
        .default_output_device()
        .map(|dev| DefaultEndpointIdentity::from_device(&dev));
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    collect_device_infos(devices, default_id.as_ref())
}

/// Enumerates every available microphone (input) device on the current host (order-preserving
/// deduped, default device first).
pub fn enumerate_audio_input_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .map(|dev| DefaultEndpointIdentity::from_device(&dev));
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    collect_device_infos(devices, default_id.as_ref())
}

/// Resolves the target audio output device by selector (device backend ID, `host:id` or friendly
/// name).
///
/// Design constraints and trade-offs:
/// - `selector = Some(target)`: matches strictly in the output direction (preferring an exact match
///   on the unique endpoint ID; a name match with several same-named endpoints prefers the active
///   default endpoint),
///   returning `AppError::NotFound` immediately when not found, never silently falling back to
///   another speaker;
/// - `selector = None`: prefers the system default output device; with no default physical playback
///   device it only tries virtual speakers in the output list, and **falling back to open the
///   physical microphone is strictly forbidden**.
pub fn resolve_output_device(host: &Host, selector: Option<&str>) -> Result<Device, AppError> {
    if let Some(target) = selector {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media(
                "The audio output device identifier cannot be empty".to_owned(),
            ));
        }
        let default_id = host
            .default_output_device()
            .map(|dev| DefaultEndpointIdentity::from_device(&dev));
        return find_device_in_iter(
            host.output_devices(),
            trimmed,
            default_id.as_ref(),
            "audio output device",
        );
    }

    if let Some(default_out) = host.default_output_device() {
        return Ok(default_out);
    }

    if let Ok(outputs) = host.output_devices() {
        for dev in outputs {
            if let Ok(desc) = dev.description()
                && is_virtual_speaker_endpoint_name(desc.name())
            {
                return Ok(dev);
            }
        }
    }

    Err(AppError::NotFound(
        "No usable audio playback output device was detected on this computer (refused to fall back to the physical microphone)".to_owned(),
    ))
}

/// Resolves the target microphone input device by selector (device backend ID, `host:id` or
/// friendly name), never falling back to an output loopback endpoint.
pub fn resolve_input_device(host: &Host, selector: Option<&str>) -> Result<Device, AppError> {
    if let Some(target) = selector {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media(
                "The microphone input device identifier cannot be empty".to_owned(),
            ));
        }
        let default_id = host
            .default_input_device()
            .map(|dev| DefaultEndpointIdentity::from_device(&dev));
        return find_device_in_iter(
            host.input_devices(),
            trimmed,
            default_id.as_ref(),
            "microphone input device",
        );
    }

    host.default_input_device().ok_or_else(|| {
        AppError::NotFound(
            "No usable default microphone input device was detected on this computer".to_owned(),
        )
    })
}

/// Collects a `cpal` device iterator into a raw list and hands it to `deduplicate_audio_devices`
/// for uniform order-preserving dedup and top pinning.
fn collect_device_infos<I>(
    devices: I,
    default_identity: Option<&DefaultEndpointIdentity>,
) -> Vec<AudioDeviceInfo>
where
    I: Iterator<Item = Device>,
{
    let raw = devices.filter_map(|dev| {
        let desc = dev.description().ok()?;
        let name = collapse_whitespace(desc.name());
        if name.is_empty() {
            return None;
        }
        let raw_id = dev.id().ok().map(|d| d.id().trim().to_owned());
        let is_default =
            default_identity.is_some_and(|def| def.matches(raw_id.as_deref().unwrap_or(""), &name));
        let id = raw_id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name.clone());
        let is_virtual = classify_virtual_audio_family(&name).is_some()
            || is_virtual_mic_render_endpoint_name(&name)
            || is_virtual_speaker_endpoint_name(&name);
        Some(AudioDeviceInfo {
            id,
            name,
            is_default,
            is_virtual,
        })
    });
    deduplicate_audio_devices(raw)
}

/// Finds the target device in a `cpal` device iterator of the given direction by backend ID,
/// `host:id` or friendly name; with several same-named endpoints the active default endpoint is
/// preferred.
fn find_device_in_iter<I>(
    iter_res: Result<I, cpal::Error>,
    target: &str,
    default_identity: Option<&DefaultEndpointIdentity>,
    kind_label: &'static str,
) -> Result<Device, AppError>
where
    I: Iterator<Item = Device>,
{
    let devices = iter_res
        .map_err(|err| AppError::Media(format!("Failed to enumerate the {kind_label}: {err}")))?;
    let stripped_target = strip_audio_host_prefix(target);
    let target_name_key = normalize_display_name_key(target);
    let mut name_fallback: Option<Device> = None;

    for dev in devices {
        let raw_id = dev.id().ok();
        if let Some(dev_id) = &raw_id
            && (dev_id.id().eq_ignore_ascii_case(target)
                || dev_id.id().eq_ignore_ascii_case(stripped_target)
                || strip_audio_host_prefix(dev_id.id()).eq_ignore_ascii_case(stripped_target)
                || dev_id.to_string().eq_ignore_ascii_case(target))
        {
            return Ok(dev);
        }
        if let Ok(desc) = dev.description() {
            let dev_name = desc.name();
            if normalize_display_name_key(dev_name) == target_name_key {
                let id_str = raw_id.as_ref().map_or("", |d| d.id());
                if default_identity.is_some_and(|def| def.matches(id_str, dev_name)) {
                    return Ok(dev);
                }
                if name_fallback.is_none() {
                    name_fallback = Some(dev);
                }
            }
        }
    }

    name_fallback.ok_or_else(|| {
        AppError::NotFound(format!(
            "The specified {kind_label} was not found: {target}"
        ))
    })
}

/// Audio stream opening policy with graceful fallback when the selected device goes offline:
/// - if `selected_device` is `Some(dev)` and `allow_default_fallback == true` (regular
///   playback/loopback/microphone),
///   when the selected USB headset/external sound card is unplugged midway and opening fails, it
///   automatically falls back to opening the system default endpoint (`None`) and returns
///   `(opened, true)`;
/// - if `allow_default_fallback == false` (such as the host's fixed virtual microphone
///   `CABLE Input` injector), falling back to the default physical speaker is strictly forbidden.
pub fn try_open_with_default_fallback<T, F>(
    selected_device: Option<&str>,
    allow_default_fallback: bool,
    mut opener: F,
) -> Result<(T, bool), AppError>
where
    F: FnMut(Option<&str>) -> Result<T, AppError>,
{
    match opener(selected_device) {
        Ok(opened) => Ok((opened, false)),
        Err(primary_err) => {
            if selected_device.is_some()
                && allow_default_fallback
                && let Ok(fallback_opened) = opener(None)
            {
                return Ok((fallback_opened, true));
            }
            Err(primary_err)
        }
    }
}

/// Collapses leading/trailing and repeated inner whitespace, unifying the name spacing returned by
/// different drivers.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Builds the normalized key used for dedup and case-insensitive name matching.
fn normalize_display_name_key(name: &str) -> String {
    collapse_whitespace(name).to_lowercase()
}
