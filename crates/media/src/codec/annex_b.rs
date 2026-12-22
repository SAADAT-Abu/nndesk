//! H.264 / HEVC Annex-B and AVCC/HVCC bidirectional bitstream parsing, parameter set
//! extraction/stripping/change detection and truncated stream defense:
//! accurately recognizes IDR keyframes, automatically prepending SPS/PPS/VPS when the hardware
//! encoder did not repeat them with an IDR,
//! and provides unambiguous lossless conversion between macOS VideoToolbox (AVCC/HVCC) and the
//! cross-platform wire protocol (Annex-B).
//!
//! @author kongweiguang

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;

/// Standard 4-byte Annex-B start code (`00 00 00 01`).
pub const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Slice view of a single Annex-B NAL unit (`with_start_code` includes the start code, `body`
/// follows right after it).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnnexBNal<'a> {
    pub with_start_code: &'a [u8],
    pub body: &'a [u8],
}

/// NAL semantic scan summary of a single coded access unit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessUnitSummary {
    pub has_idr: bool,
    pub has_sps: bool,
    pub has_pps: bool,
    pub has_vps: bool,
}

/// Parameter set extraction and change detection result, for the decoder to decide whether
/// `CMVideoFormatDescription` / the decode session needs rebuilding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParameterSetUpdate {
    pub summary: AccessUnitSummary,
    /// At least one VPS/SPS/PPS raw payload in this frame changed byte-wise relative to the cache.
    pub changed: bool,
    /// Whether the current cache already holds every parameter set needed for decoding (SPS+PPS for
    /// H.264; VPS+SPS+PPS for HEVC).
    pub complete: bool,
    /// Number of non-parameter-set NAL units actually written into the AVCC/HVCC buffer after
    /// stripping parameter sets.
    pub vcl_nal_count: usize,
}

/// Parameter set cache: continuously captures the latest VPS/SPS/PPS (storing both the raw NAL
/// payload and the standard 4-byte start code encapsulation),
/// supporting automatic IDR prepend injection, raw parameter set change detection and Annex-B ->
/// AVCC/HVCC stripping conversion.
#[derive(Clone, Debug, Default)]
pub struct ParameterSetCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParameterSetCache {
    /// Creates an empty parameter set cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the cached parameter sets (for resolution reconfiguration, display switches or
    /// encoder switches).
    pub fn clear(&mut self) {
        self.vps = None;
        self.sps = None;
        self.pps = None;
    }

    /// Returns the latest cached raw VPS payload (without start code, for creating the HEVC
    /// `CMVideoFormatDescription`).
    pub fn raw_vps(&self) -> Option<&[u8]> {
        self.vps.as_deref().map(strip_leading_start_code)
    }

    /// Returns the latest cached raw SPS payload (without start code).
    pub fn raw_sps(&self) -> Option<&[u8]> {
        self.sps.as_deref().map(strip_leading_start_code)
    }

    /// Returns the latest cached raw PPS payload (without start code).
    pub fn raw_pps(&self) -> Option<&[u8]> {
        self.pps.as_deref().map(strip_leading_start_code)
    }

    /// Returns whether the current cache has the full set of parameter sets the given codec needs.
    pub fn has_complete_sets(&self, codec: VideoCodecKind) -> bool {
        match codec {
            VideoCodecKind::H264 => self.sps.is_some() && self.pps.is_some(),
            VideoCodecKind::Hevc => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
            VideoCodecKind::Av1 => false,
        }
    }

    /// Exports the full cached Annex-B parameter set byte stream (HEVC: VPS+SPS+PPS; H.264:
    /// SPS+PPS), for the decoder to warm up immediately after an in-place rebuild.
    pub fn to_annex_b_parameter_sets(&self, codec: VideoCodecKind) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.has_complete_sets(codec) {
            return out;
        }
        if codec == VideoCodecKind::Hevc
            && let Some(vps) = &self.vps
        {
            out.extend_from_slice(vps);
        }
        if let Some(sps) = &self.sps {
            out.extend_from_slice(sps);
        }
        if let Some(pps) = &self.pps {
            out.extend_from_slice(pps);
        }
        out
    }

    /// Scans a single frame's Annex-B bitstream, updating the latest parameter set cache and
    /// returning keyframe and parameter set presence flags.
    pub fn inspect_and_update(&mut self, codec: VideoCodecKind, data: &[u8]) -> AccessUnitSummary {
        self.inspect_and_track_changes(codec, data).0
    }

    /// Scans a single frame's Annex-B bitstream, comparing parameter sets for changes by raw NAL
    /// payload bytes (ignoring 3/4-byte start code differences).
    pub fn inspect_and_track_changes(
        &mut self,
        codec: VideoCodecKind,
        data: &[u8],
    ) -> (AccessUnitSummary, bool) {
        let mut summary = AccessUnitSummary::default();
        let mut changed = false;
        for nal in iter_annex_b_nals(data) {
            if nal.body.is_empty() {
                continue;
            }
            match codec {
                VideoCodecKind::H264 => match nal.body[0] & 0x1F {
                    5 => summary.has_idr = true,
                    7 => {
                        summary.has_sps = true;
                        changed |= update_cached_nal(&mut self.sps, nal.body);
                    }
                    8 => {
                        summary.has_pps = true;
                        changed |= update_cached_nal(&mut self.pps, nal.body);
                    }
                    _ => {}
                },
                VideoCodecKind::Hevc => match (nal.body[0] >> 1) & 0x3F {
                    19..=21 => summary.has_idr = true,
                    32 => {
                        summary.has_vps = true;
                        changed |= update_cached_nal(&mut self.vps, nal.body);
                    }
                    33 => {
                        summary.has_sps = true;
                        changed |= update_cached_nal(&mut self.sps, nal.body);
                    }
                    34 => {
                        summary.has_pps = true;
                        changed |= update_cached_nal(&mut self.pps, nal.body);
                    }
                    _ => {}
                },
                VideoCodecKind::Av1 => {}
            }
        }
        (summary, changed)
    }

    /// Scans an Annex-B frame: extracts and tracks VPS/SPS/PPS changes, converting the remaining
    /// NALs after stripping parameter sets into 4-byte big-endian length-prefixed AVCC/HVCC written
    /// to `out_avcc`.
    /// If the encoded length overflows it rolls back `out_avcc` and returns an error, so the decode
    /// pipeline never consumes a half-written dirty frame.
    pub fn extract_and_strip_to_avcc(
        &mut self,
        codec: VideoCodecKind,
        annex_b: &[u8],
        out_avcc: &mut Vec<u8>,
    ) -> Result<ParameterSetUpdate, AppError> {
        let mut summary = AccessUnitSummary::default();
        let mut changed = false;
        let mut vcl_nal_count = 0usize;
        let orig_len = out_avcc.len();

        for nal in iter_annex_b_nals(annex_b) {
            if nal.body.is_empty() {
                continue;
            }
            let is_param_set = match codec {
                VideoCodecKind::H264 => match nal.body[0] & 0x1F {
                    5 => {
                        summary.has_idr = true;
                        false
                    }
                    7 => {
                        summary.has_sps = true;
                        changed |= update_cached_nal(&mut self.sps, nal.body);
                        true
                    }
                    8 => {
                        summary.has_pps = true;
                        changed |= update_cached_nal(&mut self.pps, nal.body);
                        true
                    }
                    _ => false,
                },
                VideoCodecKind::Hevc => match (nal.body[0] >> 1) & 0x3F {
                    19..=21 => {
                        summary.has_idr = true;
                        false
                    }
                    32 => {
                        summary.has_vps = true;
                        changed |= update_cached_nal(&mut self.vps, nal.body);
                        true
                    }
                    33 => {
                        summary.has_sps = true;
                        changed |= update_cached_nal(&mut self.sps, nal.body);
                        true
                    }
                    34 => {
                        summary.has_pps = true;
                        changed |= update_cached_nal(&mut self.pps, nal.body);
                        true
                    }
                    _ => false,
                },
                VideoCodecKind::Av1 => false,
            };

            if is_param_set {
                continue;
            }
            let Ok(nal_len) = u32::try_from(nal.body.len()) else {
                out_avcc.truncate(orig_len);
                return Err(AppError::Media(format!(
                    "The single NAL length {} exceeds the AVCC/HVCC 32-bit limit",
                    nal.body.len()
                )));
            };
            out_avcc.extend_from_slice(&nal_len.to_be_bytes());
            out_avcc.extend_from_slice(nal.body);
            vcl_nal_count += 1;
        }

        Ok(ParameterSetUpdate {
            summary,
            changed,
            complete: self.has_complete_sets(codec),
            vcl_nal_count,
        })
    }

    /// If the current frame is an IDR, it reorders and fills in missing parameter sets in the
    /// codec's canonical order (H.264: `SPS, PPS`; HEVC: `VPS, SPS, PPS`),
    /// then appends every non-parameter-set payload.
    ///
    /// Root-cause constraint: the old implementation only appended in front of missing slots, so if
    /// an IDR inlined SPS but lacked PPS, PPS was inserted
    /// before SPS, breaking the strict Annex-B parameter set order; here the canonical sequence is
    /// rebuilt uniformly, keeping both existing and cache-filled sets strictly ordered.
    pub fn ensure_parameter_sets_on_idr(
        &self,
        codec: VideoCodecKind,
        summary: AccessUnitSummary,
        out: &mut Vec<u8>,
    ) {
        if !summary.has_idr || codec == VideoCodecKind::Av1 {
            return;
        }
        let nals = iter_annex_b_nals(out);
        if nals.is_empty() {
            return;
        }
        // An IDR that is already complete and ordered must stay byte-for-byte unchanged, avoiding
        // pointless rewrites that swallow empty NALs or trailing padding.
        if has_canonical_complete_parameter_sets(codec, &nals) {
            return;
        }
        let mut existing_vps: Vec<&[u8]> = Vec::new();
        let mut existing_sps: Vec<&[u8]> = Vec::new();
        let mut existing_pps: Vec<&[u8]> = Vec::new();
        let mut leading_aud: Vec<&[u8]> = Vec::new();
        let mut payload: Vec<&[u8]> = Vec::new();
        let mut in_leading_prefix = true;
        for nal in &nals {
            if nal.body.is_empty() {
                continue;
            }
            if in_leading_prefix && is_access_unit_delimiter(codec, nal.body) {
                leading_aud.push(nal.with_start_code);
                continue;
            }
            in_leading_prefix = false;
            match codec {
                VideoCodecKind::H264 => match nal.body[0] & 0x1F {
                    7 => existing_sps.push(nal.with_start_code),
                    8 => existing_pps.push(nal.with_start_code),
                    _ => payload.push(nal.with_start_code),
                },
                VideoCodecKind::Hevc => match (nal.body[0] >> 1) & 0x3F {
                    32 => existing_vps.push(nal.with_start_code),
                    33 => existing_sps.push(nal.with_start_code),
                    34 => existing_pps.push(nal.with_start_code),
                    _ => payload.push(nal.with_start_code),
                },
                VideoCodecKind::Av1 => continue,
            }
        }
        let mut canonical = Vec::with_capacity(out.len());
        // AUD is an access unit prefix and must stay before the parameter sets; later AUDs keep
        // their relative order as ordinary payload.
        for aud in leading_aud {
            canonical.extend_from_slice(aud);
        }
        // Parameter sets of the same type may legally appear several times (e.g. several SPS/PPS
        // sets), so reordering may only change the order between groups and must never drop any.
        if codec == VideoCodecKind::Hevc {
            if existing_vps.is_empty() {
                if let Some(vps) = self.vps.as_deref() {
                    canonical.extend_from_slice(vps);
                }
            } else {
                for vps in existing_vps {
                    canonical.extend_from_slice(vps);
                }
            }
        }
        if existing_sps.is_empty() {
            if let Some(sps) = self.sps.as_deref() {
                canonical.extend_from_slice(sps);
            }
        } else {
            for sps in existing_sps {
                canonical.extend_from_slice(sps);
            }
        }
        if existing_pps.is_empty() {
            if let Some(pps) = self.pps.as_deref() {
                canonical.extend_from_slice(pps);
            }
        } else {
            for pps in existing_pps {
                canonical.extend_from_slice(pps);
            }
        }
        for unit in payload {
            canonical.extend_from_slice(unit);
        }
        *out = canonical;
    }
}

/// Reads the syntax type number of a single raw NAL payload (low 5 bits for H.264; bits `[6..1]`
/// for HEVC).
pub const fn nal_unit_type(codec: VideoCodecKind, nal_body: &[u8]) -> Option<u8> {
    if nal_body.is_empty() {
        return None;
    }
    match codec {
        VideoCodecKind::H264 => Some(nal_body[0] & 0x1F),
        VideoCodecKind::Hevc => Some((nal_body[0] >> 1) & 0x3F),
        VideoCodecKind::Av1 => None,
    }
}

/// Returns whether a raw NAL is an Access Unit Delimiter (H.264 type 9; HEVC type 35).
fn is_access_unit_delimiter(codec: VideoCodecKind, nal_body: &[u8]) -> bool {
    matches!(
        (codec, nal_unit_type(codec, nal_body)),
        (VideoCodecKind::H264, Some(9)) | (VideoCodecKind::Hevc, Some(35))
    )
}

/// Returns whether an IDR already carries complete parameter sets in canonical order within and
/// between groups; such frames need no rewrite.
fn has_canonical_complete_parameter_sets(codec: VideoCodecKind, nals: &[AnnexBNal<'_>]) -> bool {
    let mut last_rank = 0u8;
    let mut payload_started = false;
    let mut in_leading_prefix = true;
    let mut has_vps = false;
    let mut has_sps = false;
    let mut has_pps = false;
    for nal in nals {
        if nal.body.is_empty() {
            continue;
        }
        if in_leading_prefix && is_access_unit_delimiter(codec, nal.body) {
            continue;
        }
        in_leading_prefix = false;
        let rank = match codec {
            VideoCodecKind::H264 => match nal.body[0] & 0x1F {
                7 => Some(0),
                8 => Some(1),
                _ => None,
            },
            VideoCodecKind::Hevc => match (nal.body[0] >> 1) & 0x3F {
                32 => Some(0),
                33 => Some(1),
                34 => Some(2),
                _ => None,
            },
            VideoCodecKind::Av1 => return false,
        };
        if let Some(rank) = rank {
            if payload_started || rank < last_rank {
                return false;
            }
            last_rank = rank;
            match (codec, rank) {
                (VideoCodecKind::Hevc, 0) => has_vps = true,
                (VideoCodecKind::H264, 0) | (VideoCodecKind::Hevc, 1) => has_sps = true,
                (VideoCodecKind::H264, 1) | (VideoCodecKind::Hevc, 2) => has_pps = true,
                _ => return false,
            }
        } else {
            payload_started = true;
        }
    }
    match codec {
        VideoCodecKind::H264 => has_sps && has_pps,
        VideoCodecKind::Hevc => has_vps && has_sps && has_pps,
        VideoCodecKind::Av1 => false,
    }
}

/// Returns whether a given raw NAL payload is a parameter set (H.264 SPS/PPS; HEVC VPS/SPS/PPS).
pub const fn is_parameter_set_nal(codec: VideoCodecKind, nal_body: &[u8]) -> bool {
    matches!(
        (codec, nal_unit_type(codec, nal_body)),
        (VideoCodecKind::H264, Some(7 | 8)) | (VideoCodecKind::Hevc, Some(32..=34))
    )
}

/// Returns whether a given raw NAL payload is a random access keyframe (H.264 IDR=5; HEVC
/// IDR/CRA=19..=21).
pub const fn is_idr_nal(codec: VideoCodecKind, nal_body: &[u8]) -> bool {
    matches!(
        (codec, nal_unit_type(codec, nal_body)),
        (VideoCodecKind::H264, Some(5)) | (VideoCodecKind::Hevc, Some(19..=21))
    )
}

/// Checks whether the first access unit of a new encoder generation is independently decodable.
/// Design constraint: the historical parameter set cache cannot be reused, so this access unit must
/// itself carry
/// H.264 SPS+PPS+IDR or HEVC VPS+SPS+PPS+IDR/IRAP, otherwise clients such as WebCodecs cannot
/// initialize.
pub fn is_complete_random_access_unit(codec: VideoCodecKind, data: &[u8]) -> bool {
    let mut cache = ParameterSetCache::new();
    let summary = cache.inspect_and_update(codec, data);
    match codec {
        VideoCodecKind::H264 => summary.has_idr && summary.has_sps && summary.has_pps,
        VideoCodecKind::Hevc => {
            summary.has_idr && summary.has_vps && summary.has_sps && summary.has_pps
        }
        VideoCodecKind::Av1 => false,
    }
}

/// Returns whether a given Annex-B bitstream contains an IDR keyframe.
pub fn contains_idr(codec: VideoCodecKind, data: &[u8]) -> bool {
    let mut cache = ParameterSetCache::new();
    cache.inspect_and_update(codec, data).has_idr
}

/// Splits an Annex-B byte stream into views of each NAL unit (handling both the 3-byte `00 00 01`
/// and 4-byte `00 00 00 01` start codes).
pub fn iter_annex_b_nals(data: &[u8]) -> Vec<AnnexBNal<'_>> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3));
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (start, sc_len) = starts[idx];
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if end > start + sc_len {
            nals.push(AnnexBNal {
                with_start_code: &data[start..end],
                body: &data[start + sc_len..end],
            });
        }
    }
    nals
}

/// Converts an Annex-B byte stream into a 4-byte big-endian length-prefixed AVCC/HVCC byte stream
/// appended to `out`;
/// `strip_param_sets_for` can strip inline VPS/SPS/PPS per codec, returning the number of NALs
/// written.
pub fn annex_b_to_length_prefixed(
    annex_b: &[u8],
    strip_param_sets_for: Option<VideoCodecKind>,
    out: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let orig_len = out.len();
    let mut written = 0usize;
    for nal in iter_annex_b_nals(annex_b) {
        if nal.body.is_empty() {
            continue;
        }
        if let Some(codec) = strip_param_sets_for
            && is_parameter_set_nal(codec, nal.body)
        {
            continue;
        }
        let Ok(len_u32) = u32::try_from(nal.body.len()) else {
            out.truncate(orig_len);
            return Err(AppError::Media(format!(
                "The Annex-B NAL length {} overflows the AVCC 4-byte length field",
                nal.body.len()
            )));
        };
        out.extend_from_slice(&len_u32.to_be_bytes());
        out.extend_from_slice(nal.body);
        written += 1;
    }
    Ok(written)
}

/// Zero-copy parses a length-prefixed AVCC/HVCC byte stream into a list of raw NAL slices, strictly
/// defending against truncation, zero lengths and illegal length field widths.
pub fn iter_length_prefixed_nals(
    avcc: &[u8],
    nal_length_size: usize,
) -> Result<Vec<&[u8]>, AppError> {
    validate_nal_length_size(nal_length_size)?;
    let mut nals = Vec::new();
    let mut offset = 0usize;
    while offset < avcc.len() {
        let Some(len_end) = offset.checked_add(nal_length_size) else {
            return Err(AppError::Media(
                "AVCC/HVCC length offset overflowed".to_owned(),
            ));
        };
        if len_end > avcc.len() {
            return Err(AppError::Media(format!(
                "AVCC/HVCC length prefix truncated: offset={offset}, need={nal_length_size}, total={}",
                avcc.len()
            )));
        }
        let nal_len = read_be_length(&avcc[offset..len_end]);
        offset = len_end;
        if nal_len == 0 {
            return Err(AppError::Media(format!(
                "AVCC/HVCC contains an illegal zero-length NAL (offset={offset})"
            )));
        }
        let Some(payload_end) = offset.checked_add(nal_len) else {
            return Err(AppError::Media(
                "AVCC/HVCC NAL payload offset overflowed".to_owned(),
            ));
        };
        if payload_end > avcc.len() {
            return Err(AppError::Media(format!(
                "AVCC/HVCC NAL payload truncated: declared={nal_len}, remaining={}",
                avcc.len() - offset
            )));
        }
        nals.push(&avcc[offset..payload_end]);
        offset = payload_end;
    }
    Ok(nals)
}

/// Converts AVCC/HVCC (supporting 1/2/4-byte length prefixes) losslessly into 4-byte start code
/// Annex-B appended to `out`;
/// on any truncated or malformed NAL it rolls `out` back fully to its length before the call,
/// leaving no half-written dirty data.
pub fn length_prefixed_to_annex_b(
    avcc: &[u8],
    nal_length_size: usize,
    out: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let orig_len = out.len();
    let nals = match iter_length_prefixed_nals(avcc, nal_length_size) {
        Ok(list) => list,
        Err(err) => {
            out.truncate(orig_len);
            return Err(err);
        }
    };
    let additional: usize = nals
        .iter()
        .map(|nal| ANNEX_B_START_CODE.len() + nal.len())
        .sum();
    out.reserve(additional);
    for nal in &nals {
        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(nal);
    }
    Ok(nals.len())
}

/// Merges the parameter set list output by VideoToolbox (prepended in original order only when
/// `is_idr`, keeping VPS->SPS->PPS for HEVC and SPS->PPS for H.264)
/// with the AVCC/HVCC payload into a standard Annex-B frame written to `out`; on failure `out` is
/// rolled back atomically.
pub fn append_vt_sample_to_annex_b(
    param_sets: &[&[u8]],
    avcc: &[u8],
    nal_length_size: usize,
    is_idr: bool,
    out: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let orig_len = out.len();
    if is_idr {
        for ps in param_sets {
            if ps.is_empty() {
                out.truncate(orig_len);
                return Err(AppError::Media(
                    "The VideoToolbox parameter set is empty".to_owned(),
                ));
            }
            out.extend_from_slice(&ANNEX_B_START_CODE);
            out.extend_from_slice(ps);
        }
    }
    match length_prefixed_to_annex_b(avcc, nal_length_size, out) {
        Ok(count) => Ok(count),
        Err(err) => {
            out.truncate(orig_len);
            Err(err)
        }
    }
}

/// Updates a single parameter set slot, normalized uniformly to 4-byte start code storage,
/// returning whether the raw payload materially changed.
fn update_cached_nal(slot: &mut Option<Vec<u8>>, body: &[u8]) -> bool {
    if slot
        .as_deref()
        .is_some_and(|existing| strip_leading_start_code(existing) == body)
    {
        return false;
    }
    let mut normalized = Vec::with_capacity(ANNEX_B_START_CODE.len() + body.len());
    normalized.extend_from_slice(&ANNEX_B_START_CODE);
    normalized.extend_from_slice(body);
    *slot = Some(normalized);
    true
}

/// Strips the 3-byte or 4-byte Annex-B start code prefix of a single cached parameter set,
/// returning the raw NAL payload.
fn strip_leading_start_code(bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&ANNEX_B_START_CODE) {
        &bytes[4..]
    } else if bytes.starts_with(&[0x00, 0x00, 0x01]) {
        &bytes[3..]
    } else {
        bytes
    }
}

/// Validates the byte width of the AVCC/HVCC NAL length field (ISO/IEC 14496-15 only allows 1, 2 or
/// 4 bytes).
fn validate_nal_length_size(nal_length_size: usize) -> Result<(), AppError> {
    if matches!(nal_length_size, 1 | 2 | 4) {
        Ok(())
    } else {
        Err(AppError::Media(format!(
            "Unsupported AVCC/HVCC NAL length field width: {nal_length_size} (only 1/2/4 supported)"
        )))
    }
}

/// Reads a 1/2/4-byte length field in big-endian byte order.
fn read_be_length(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .fold(0usize, |acc, &b| (acc << 8) | usize::from(b))
}
