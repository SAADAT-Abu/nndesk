//! Pure standard library (cross-platform, no `cfg(windows)`) HEVC VPS, short-term reference picture
//! set (ST-RPS), parameter set store, shallow Slice Segment Header parsing,
//! 8.3.1 POC wraparound and 8.3.2 RPS DPB reference frame slot state machine (including stand-in
//! tolerance for Apple VideoToolbox POC wraparound).
//!
//! @author kongweiguang

use std::{collections::VecDeque, sync::Arc};

use nndesk_application::AppError;

use crate::codec::win_hevc_syntax::{
    BitReader, HevcPps, HevcSps, HevcVps, NAL_PPS, NAL_SPS, NAL_VPS, hevc_nal_type, is_hevc_idr,
    is_hevc_irap, syntax_err, unescape_rbsp,
};

const RECENT_DECODED_POC_WINDOW: usize = 64;
pub const MAX_HEVC_DPB_REFS: usize = 15;

/// Computes `ceil(log2(x))`, used to derive the bit width of HEVC RPS candidate indexes.
const fn ceil_log2(x: u32) -> u32 {
    u32::BITS - x.saturating_sub(1).leading_zeros()
}

/// Short-term reference picture set `st_ref_pic_set` (`neg` is the negative decreasing `S0`, `pos`
/// the positive increasing `S1`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcShortTermRps {
    pub neg: Vec<(i32, bool)>,
    pub pos: Vec<(i32, bool)>,
}

/// Parses `st_ref_pic_set` (7.3.7, supporting inter RPS prediction), returning
/// `(rps, ref_num_delta_pocs)`.
pub fn parse_short_term_rps(
    r: &mut BitReader<'_>,
    idx: usize,
    sets: &[HevcShortTermRps],
    in_slice: bool,
) -> Result<(HevcShortTermRps, u8), AppError> {
    if idx > 0 && r.flag()? {
        let delta_idx = if in_slice {
            r.ue_max(63)? as usize + 1
        } else {
            1
        };
        let base = sets
            .get(idx.wrapping_sub(delta_idx))
            .filter(|_| delta_idx <= idx)
            .ok_or_else(|| syntax_err("delta_idx_minus1 out of range"))?;
        let (sign, abs) = (r.flag()?, r.ue_max(32767)? as i32 + 1);
        let drps = if sign { -abs } else { abs };
        let (nn, np) = (base.neg.len(), base.pos.len());
        let n = nn + np;
        let mut s = HevcShortTermRps::default();
        for j in 0..=n {
            let used = r.flag()?;
            let keep = used || r.flag()?;
            let orig = if j < nn {
                base.neg[j].0
            } else if j < n {
                base.pos[j - nn].0
            } else {
                0
            };
            let d = orig + drps;
            if keep && d < 0 {
                s.neg.push((d, used));
            } else if keep && d > 0 {
                s.pos.push((d, used));
            }
        }
        s.neg.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        s.pos.sort_unstable_by_key(|a| a.0);
        (s.neg.len() + s.pos.len() <= 16)
            .then_some((s, n as u8))
            .ok_or_else(|| syntax_err("Predicted ST-RPS exceeds the limit"))
    } else {
        let (nn, np) = (r.ue_max(16)? as usize, r.ue_max(16)? as usize);
        if nn + np > 16 {
            return Err(syntax_err("ST-RPS exceeds the 16-frame limit"));
        }
        let mut s = HevcShortTermRps::default();
        let mut poc = 0i32;
        for _ in 0..nn {
            poc -= r.ue_max(32767)? as i32 + 1;
            s.neg.push((poc, r.flag()?));
        }
        poc = 0;
        for _ in 0..np {
            poc += r.ue_max(32767)? as i32 + 1;
            s.pos.push((poc, r.flag()?));
        }
        Ok((s, 0))
    }
}

/// HEVC parameter set cache store (keeping the latest VPS `0..16`, SPS `0..16`, PPS `0..64` by ID).
#[derive(Clone, Debug)]
pub struct HevcParamSetStore {
    pub vps: [Option<Arc<HevcVps>>; 16],
    pub sps: [Option<Arc<HevcSps>>; 16],
    pub pps: Vec<Option<Arc<HevcPps>>>,
}

impl Default for HevcParamSetStore {
    /// Creates a parameter set cache store with empty VPS/SPS slots and 64 empty PPS slots.
    fn default() -> Self {
        Self {
            vps: Default::default(),
            sps: Default::default(),
            pps: vec![None; 64],
        }
    }
}

impl HevcParamSetStore {
    /// Parses and caches a single VPS / SPS / PPS NAL unit; non-parameter sets are ignored
    /// automatically.
    pub fn insert_nal(&mut self, nal: &[u8]) -> Result<(), AppError> {
        match hevc_nal_type(nal) {
            Some(NAL_VPS) => {
                let v = HevcVps::parse(nal)?;
                let idx = usize::from(v.id & 15);
                self.vps[idx] = Some(Arc::new(v));
            }
            Some(NAL_SPS) => {
                let s = HevcSps::parse(nal)?;
                let idx = usize::from(s.id & 15);
                self.sps[idx] = Some(Arc::new(s));
            }
            Some(NAL_PPS) => {
                let p = HevcPps::parse(nal)?;
                let idx = usize::from(p.id & 63);
                self.pps[idx] = Some(Arc::new(p));
            }
            _ => {}
        }
        Ok(())
    }

    /// Looks up a cached SPS by ID.
    pub fn sps(&self, id: u8) -> Result<Arc<HevcSps>, AppError> {
        self.sps[usize::from(id & 15)]
            .clone()
            .ok_or_else(|| syntax_err(format!("Missing SPS #{id}")))
    }

    /// Looks up a cached PPS by ID.
    pub fn pps(&self, id: u8) -> Result<Arc<HevcPps>, AppError> {
        self.pps[usize::from(id & 63)]
            .clone()
            .ok_or_else(|| syntax_err(format!("Missing PPS #{id}")))
    }
}

/// Slice Header long-term reference frame entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HevcLongTermRef {
    pub poc_lsb: u32,
    pub used_by_curr: bool,
    pub msb_present: bool,
    pub delta_poc_msb_cycle: u32,
}

/// HEVC Slice Segment Header shallow parse result (7.3.6.1, parsed up to the end of the RPS for
/// DXVA Short Slice hardware decoding).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcSliceHeader {
    pub nal_type: u8,
    pub temporal_id: u8,
    pub first_slice_in_pic: bool,
    pub pps_id: u8,
    pub dependent: bool,
    pub slice_type: u8,
    pub pic_output: bool,
    pub poc_lsb: u32,
    pub st_rps: HevcShortTermRps,
    pub st_rps_bits: u16,
    pub st_rps_ref_num_delta_pocs: u8,
    pub lt_refs: Vec<HevcLongTermRef>,
}

impl HevcSliceHeader {
    /// Shallowly parses a single VCL Slice NAL header (only the first 2 KiB of RBSP are unescaped;
    /// later macroblocks are parsed by GPU hardware).
    pub fn parse(nal: &[u8], store: &HevcParamSetStore) -> Result<Self, AppError> {
        let nal_type = hevc_nal_type(nal).ok_or_else(|| syntax_err("Invalid slice NAL header"))?;
        if nal.len() < 3 || (nal[1] & 0x07) == 0 {
            return Err(syntax_err("Invalid slice temporal_id"));
        }
        let rb = unescape_rbsp(&nal[2..], 2048);
        let mut r = BitReader::new(&rb);
        let first_slice_in_pic = r.flag()?;
        if is_hevc_irap(nal_type) {
            r.skip(1)?;
        }
        let pps_id = r.ue_max(63)? as u8;
        let pps = store.pps(pps_id)?;
        let sps = store.sps(pps.sps_id)?;
        let mut sh = Self {
            nal_type,
            temporal_id: (nal[1] & 0x07) - 1,
            first_slice_in_pic,
            pps_id,
            slice_type: 2,
            pic_output: true,
            ..Self::default()
        };
        if !first_slice_in_pic {
            if pps.dependent_slice_segments_enabled() {
                sh.dependent = r.flag()?;
            }
            let (ctb_w, ctb_h) = sps.size_in_ctbs();
            r.skip(ceil_log2(ctb_w.saturating_mul(ctb_h)) as usize)?;
        }
        if sh.dependent {
            return Ok(sh);
        }
        r.skip(usize::from(pps.num_extra_slice_header_bits()))?;
        sh.slice_type = r.ue_max(2)? as u8;
        if pps.output_flag_present() {
            sh.pic_output = r.flag()?;
        }
        if sps.separate_colour_plane {
            r.skip(2)?;
        }
        if is_hevc_idr(nal_type) {
            return Ok(sh);
        }
        sh.poc_lsb = r.bits(u32::from(sps.log2_max_poc_lsb))?;
        if !r.flag()? {
            let start = r.pos;
            let (rps, ref_n) = parse_short_term_rps(&mut r, sps.st_rps.len(), &sps.st_rps, true)?;
            (sh.st_rps, sh.st_rps_ref_num_delta_pocs, sh.st_rps_bits) =
                (rps, ref_n, (r.pos - start) as u16);
        } else {
            let idx = r.bits(ceil_log2(sps.st_rps.len() as u32))? as usize;
            sh.st_rps = sps
                .st_rps
                .get(idx)
                .cloned()
                .ok_or_else(|| syntax_err("ST-RPS out of range"))?;
        }
        if sps.long_term_refs_present() {
            let n_sps = if sps.lt_ref_pics.is_empty() {
                0
            } else {
                r.ue_max(sps.lt_ref_pics.len() as u32)?
            };
            let (n_pics, mut prev_cycle) = (r.ue_max(32)?, 0u32);
            for i in 0..(n_sps + n_pics) {
                let (poc_lsb, used_by_curr) = if i < n_sps {
                    let idx = r.bits(ceil_log2(sps.lt_ref_pics.len() as u32))? as usize;
                    *sps.lt_ref_pics
                        .get(idx)
                        .ok_or_else(|| syntax_err("lt_idx out of range"))?
                } else {
                    (r.bits(u32::from(sps.log2_max_poc_lsb))?, r.flag()?)
                };
                let msb_present = r.flag()?;
                let mut cycle = if msb_present { r.ue_max(u32::MAX)? } else { 0 };
                if i != 0 && i != n_sps {
                    cycle = cycle.saturating_add(prev_cycle);
                }
                prev_cycle = cycle;
                sh.lt_refs.push(HevcLongTermRef {
                    poc_lsb,
                    used_by_curr,
                    msb_present,
                    delta_poc_msb_cycle: cycle,
                });
            }
        }
        Ok(sh)
    }
}

/// Description of a single reference frame slot resident in the DPB.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HevcRefSlot {
    pub surface_idx: usize,
    pub poc: i32,
    pub is_long_term: bool,
}

/// POC of the picture currently being decoded and the indexes of each reference list pointing into
/// the updated `HevcDpb::refs()`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcPictureRefs {
    pub poc: i32,
    pub st_curr_before: Vec<usize>,
    pub st_curr_after: Vec<usize>,
    pub lt_curr: Vec<usize>,
    pub stand_in_indices: Vec<usize>,
}

/// HEVC decoded picture buffer (DPB) and POC wraparound tracking state machine.
#[derive(Clone, Debug, Default)]
pub struct HevcDpb {
    refs: Vec<HevcRefSlot>,
    recent_decoded_pocs: VecDeque<i32>,
    prev_tid0_poc: i32,
    sequence_started: bool,
    after_eos: bool,
    no_rasl_output: bool,
}

impl HevcDpb {
    /// Creates an empty DPB state machine.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears every reference frame and the sequence state (after a packet loss `flush` or device
    /// rebuild, waiting for the next IRAP).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Only clears the resident surface reference slots (called when rebuilding the D3D11 surface
    /// pool).
    pub fn clear_refs(&mut self) {
        self.refs.clear();
    }

    /// Marks that `EOS_NUT (36)` was received, so the next IRAP starts a brand-new sequence.
    pub fn mark_end_of_sequence(&mut self) {
        self.after_eos = true;
    }

    /// Returns a slice of every currently resident reference frame slot.
    pub fn refs(&self) -> &[HevcRefSlot] {
        &self.refs
    }

    /// Returns whether the given decode surface slot `surface_idx` is referenced by the DPB.
    pub fn is_surface_referenced(&self, surface_idx: usize) -> bool {
        self.refs.iter().any(|slot| slot.surface_idx == surface_idx)
    }

    /// Runs POC wraparound derivation (8.3.1) and RPS marking eviction (8.3.2, including stand-in
    /// tolerance) from the first Slice Header.
    pub fn begin_picture(
        &mut self,
        sh: &HevcSliceHeader,
        sps: &HevcSps,
        alloc_stand_in: &mut dyn FnMut(&[HevcRefSlot]) -> Option<usize>,
    ) -> Result<Option<HevcPictureRefs>, AppError> {
        let t = sh.nal_type;
        let (irap, is_bla, is_rasl) = (is_hevc_irap(t), matches!(t, 16..=18), matches!(t, 8 | 9));
        if irap {
            self.no_rasl_output =
                is_hevc_idr(t) || is_bla || !self.sequence_started || self.after_eos;
            (self.sequence_started, self.after_eos) = (true, false);
        } else if !self.sequence_started {
            return Err(syntax_err(
                "The HEVC DPB has not received the first IRAP keyframe yet",
            ));
        }
        if is_rasl && self.no_rasl_output {
            return Ok(None);
        }

        let (max_lsb, poc_lsb) = (1i32 << sps.log2_max_poc_lsb, sh.poc_lsb as i32);
        let poc_msb = if irap && self.no_rasl_output {
            0
        } else {
            let prev_lsb = self.prev_tid0_poc & (max_lsb - 1);
            let prev_msb = self.prev_tid0_poc - prev_lsb;
            if poc_lsb < prev_lsb && (prev_lsb - poc_lsb) >= (max_lsb / 2) {
                prev_msb.saturating_add(max_lsb)
            } else if poc_lsb > prev_lsb && (poc_lsb - prev_lsb) > (max_lsb / 2) {
                prev_msb.saturating_sub(max_lsb)
            } else {
                prev_msb
            }
        };
        let curr_poc = poc_msb.saturating_add(poc_lsb);
        if sh.temporal_id == 0
            && !is_rasl
            && !matches!(t, 6 | 7)
            && !(t <= 14 && t.is_multiple_of(2))
        {
            self.prev_tid0_poc = curr_poc;
        }

        let mut pic_refs = HevcPictureRefs {
            poc: curr_poc,
            ..Default::default()
        };
        if irap && self.no_rasl_output {
            self.refs.clear();
            self.recent_decoded_pocs.clear();
        }
        if is_hevc_idr(t) {
            return Ok(Some(pic_refs));
        }

        let (mut keep, mut missing_poc) = (vec![false; self.refs.len()], None);
        for lt in &sh.lt_refs {
            let mut target = lt.poc_lsb as i32;
            if lt.msb_present {
                let cycle = (lt.delta_poc_msb_cycle as i32).saturating_mul(max_lsb);
                target += curr_poc - cycle - (curr_poc & (max_lsb - 1));
            }
            let found = self.refs.iter().position(|s| {
                if lt.msb_present {
                    s.poc == target
                } else {
                    (s.poc & (max_lsb - 1)) == target
                }
            });
            match found {
                Some(idx) => {
                    (keep[idx], self.refs[idx].is_long_term) = (true, true);
                    if lt.used_by_curr {
                        pic_refs.lt_curr.push(idx);
                    }
                }
                None if lt.used_by_curr => missing_poc = missing_poc.or(Some(target)),
                None => {}
            }
        }

        for (dst_list, entries) in [
            (&mut pic_refs.st_curr_before, &sh.st_rps.neg),
            (&mut pic_refs.st_curr_after, &sh.st_rps.pos),
        ] {
            for &(delta, used) in entries {
                let target = curr_poc.saturating_add(delta);
                match self
                    .refs
                    .iter()
                    .position(|s| !s.is_long_term && s.poc == target)
                {
                    Some(idx) => {
                        keep[idx] = true;
                        if used {
                            dst_list.push(idx);
                        }
                    }
                    None if used && self.recent_decoded_pocs.contains(&target) => {
                        let surf = alloc_stand_in(&self.refs).ok_or_else(|| {
                            syntax_err("No free surface to allocate a stand-in frame")
                        })?;
                        self.refs.push(HevcRefSlot {
                            surface_idx: surf,
                            poc: target,
                            is_long_term: false,
                        });
                        keep.push(true);
                        let new_idx = self.refs.len() - 1;
                        dst_list.push(new_idx);
                        pic_refs.stand_in_indices.push(new_idx);
                    }
                    None if used => missing_poc = missing_poc.or(Some(target)),
                    None => {}
                }
            }
        }
        if let Some(lost) = missing_poc {
            return Err(syntax_err(format!(
                "HEVC reference frame missing (POC={lost})"
            )));
        }

        let (mut remap, mut compacted) = (
            vec![usize::MAX; self.refs.len()],
            Vec::with_capacity(self.refs.len()),
        );
        for (old_idx, slot) in self.refs.iter().copied().enumerate() {
            if keep[old_idx] {
                remap[old_idx] = compacted.len();
                compacted.push(slot);
            }
        }
        self.refs = compacted;
        for list in [
            &mut pic_refs.st_curr_before,
            &mut pic_refs.st_curr_after,
            &mut pic_refs.lt_curr,
            &mut pic_refs.stand_in_indices,
        ] {
            list.iter_mut().for_each(|idx| *idx = remap[*idx]);
        }
        Ok(Some(pic_refs))
    }

    /// Registers the just hardware-decoded surface as a short-term reference frame and records it
    /// in the POC history of the last 64 frames.
    pub fn commit_decoded_picture(&mut self, surface_idx: usize, poc: i32) -> Result<(), AppError> {
        if self.refs.len() >= MAX_HEVC_DPB_REFS {
            return Err(syntax_err(
                "HEVC DPB reference frames exceed the 15-frame limit",
            ));
        }
        self.refs.push(HevcRefSlot {
            surface_idx,
            poc,
            is_long_term: false,
        });
        if self.recent_decoded_pocs.len() >= RECENT_DECODED_POC_WINDOW {
            self.recent_decoded_pocs.pop_front();
        }
        self.recent_decoded_pocs.push_back(poc);
        Ok(())
    }
}
