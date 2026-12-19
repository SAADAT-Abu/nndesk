//! H.264 / HEVC Annex-B 与 AVCC/HVCC 双向比特流解析、参数集提取/剥离/变更检测与截断流防御：
//! 准确识别 IDR 关键帧，在硬件编码器未随 IDR 重复输出 SPS/PPS/VPS 时自动前置补齐，
//! 并为 macOS VideoToolbox（AVCC/HVCC）与跨平台线缆协议（Annex-B）提供零歧义无损互转。
//!
//! @author kongweiguang

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;

/// 标准 4 字节 Annex-B 起始码（`00 00 00 01`）。
pub const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// 单个 Annex-B NAL 单元切片视图（`with_start_code` 包含起始码，`body` 紧随起始码之后）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnnexBNal<'a> {
    pub with_start_code: &'a [u8],
    pub body: &'a [u8],
}

/// 单个编码访问单元的 NAL 语义扫描摘要。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessUnitSummary {
    pub has_idr: bool,
    pub has_sps: bool,
    pub has_pps: bool,
    pub has_vps: bool,
}

/// 参数集提取与变更检测结果，供解码端判断是否需要重建 `CMVideoFormatDescription` / 解码会话。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ParameterSetUpdate {
    pub summary: AccessUnitSummary,
    /// 本帧中至少有一个 VPS/SPS/PPS 的裸载荷相对缓存发生了字节级变化。
    pub changed: bool,
    /// 当前缓存是否已齐备解码所需的全部参数集（H.264 为 SPS+PPS；HEVC 为 VPS+SPS+PPS）。
    pub complete: bool,
    /// 剥离参数集后实际写入 AVCC/HVCC 缓冲的非参数集 NAL 单元数量。
    pub vcl_nal_count: usize,
}

/// 参数集缓存器：持续捕获最新 VPS/SPS/PPS（同时保存裸 NAL 载荷与标准 4 字节起始码封装），
/// 支持 IDR 自动前置注入、裸参数集变更检测及 Annex-B → AVCC/HVCC 剥离转换。
#[derive(Clone, Debug, Default)]
pub struct ParameterSetCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParameterSetCache {
    /// 创建空参数集缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空已缓存的参数集（用于重配分辨率、切屏或切换编码器时）。
    pub fn clear(&mut self) {
        self.vps = None;
        self.sps = None;
        self.pps = None;
    }

    /// 返回最新缓存的裸 VPS 载荷（不含起始码，供 HEVC `CMVideoFormatDescription` 创建）。
    pub fn raw_vps(&self) -> Option<&[u8]> {
        self.vps.as_deref().map(strip_leading_start_code)
    }

    /// 返回最新缓存的裸 SPS 载荷（不含起始码）。
    pub fn raw_sps(&self) -> Option<&[u8]> {
        self.sps.as_deref().map(strip_leading_start_code)
    }

    /// 返回最新缓存的裸 PPS 载荷（不含起始码）。
    pub fn raw_pps(&self) -> Option<&[u8]> {
        self.pps.as_deref().map(strip_leading_start_code)
    }

    /// 判断当前缓存是否已凑齐指定编码标准所需的全套参数集。
    pub fn has_complete_sets(&self, codec: VideoCodecKind) -> bool {
        match codec {
            VideoCodecKind::H264 => self.sps.is_some() && self.pps.is_some(),
            VideoCodecKind::Hevc => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
            VideoCodecKind::Av1 => false,
        }
    }

    /// 导出已缓存的全套 Annex-B 参数集字节流（HEVC: VPS+SPS+PPS；H.264: SPS+PPS），供解码器原地重建后即时预热。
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

    /// 扫描单帧 Annex-B 比特流，更新最新参数集缓存并返回关键帧与参数集存在标记。
    pub fn inspect_and_update(&mut self, codec: VideoCodecKind, data: &[u8]) -> AccessUnitSummary {
        self.inspect_and_track_changes(codec, data).0
    }

    /// 扫描单帧 Annex-B 比特流，按裸 NAL 载荷字节比较参数集是否发生变化（忽略 3/4 字节起始码差异）。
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

    /// 扫描 Annex-B 帧：提取并追踪 VPS/SPS/PPS 变更，将剥离参数集后的其余 NAL 转为 4 字节大端长度前缀 AVCC/HVCC 写入 `out_avcc`。
    /// 若编码长度溢出则回滚 `out_avcc` 返回错误，保证解码管线不消费半截脏帧。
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
                    "单个 NAL 长度 {} 超过 AVCC/HVCC 32 位上限",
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

    /// 若当前帧为 IDR，则按编码标准规范顺序（H.264: `SPS, PPS`；HEVC: `VPS, SPS, PPS`）
    /// 重排并补齐缺失参数集，再拼接全部非参数集载荷。
    ///
    /// 根因约束：历史实现仅在缺失槽位前追加，若 IDR 已内联 SPS 却缺 PPS，会把 PPS 插到
    /// SPS 之前破坏 Annex-B 严格参数集顺序；此处统一重建规范序列，保证已存在与缓存补齐都严格有序。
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
        // 已经完整且有序的 IDR 必须逐字节保持不变，避免无意义重写吞掉空 NAL 或尾部填充。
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
        // AUD 属于访问单元前缀，必须留在参数集之前；后续 AUD 则按普通载荷保留相对顺序。
        for aud in leading_aud {
            canonical.extend_from_slice(aud);
        }
        // 同类型参数集可能合法出现多份（例如多套 SPS/PPS），重排只能改变组间顺序，绝不能丢包。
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

/// 读取单个裸 NAL 载荷的语法类型号（H.264 低 5 位；HEVC bit `[6..1]`）。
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

/// 判断裸 NAL 是否为 Access Unit Delimiter（H.264 type 9；HEVC type 35）。
fn is_access_unit_delimiter(codec: VideoCodecKind, nal_body: &[u8]) -> bool {
    matches!(
        (codec, nal_unit_type(codec, nal_body)),
        (VideoCodecKind::H264, Some(9)) | (VideoCodecKind::Hevc, Some(35))
    )
}

/// 判断 IDR 是否已携带完整参数集且组内、组间顺序均规范；此类帧无需重写。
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

/// 判断给定裸 NAL 载荷是否属于参数集（H.264 SPS/PPS；HEVC VPS/SPS/PPS）。
pub const fn is_parameter_set_nal(codec: VideoCodecKind, nal_body: &[u8]) -> bool {
    matches!(
        (codec, nal_unit_type(codec, nal_body)),
        (VideoCodecKind::H264, Some(7 | 8)) | (VideoCodecKind::Hevc, Some(32..=34))
    )
}

/// 判断给定裸 NAL 载荷是否属于随机访问关键帧（H.264 IDR=5；HEVC IDR/CRA=19..=21）。
pub const fn is_idr_nal(codec: VideoCodecKind, nal_body: &[u8]) -> bool {
    matches!(
        (codec, nal_unit_type(codec, nal_body)),
        (VideoCodecKind::H264, Some(5)) | (VideoCodecKind::Hevc, Some(19..=21))
    )
}

/// 校验新编码器世代的首个访问单元是否可独立解码。
/// 设计约束：不能复用历史参数集缓存，必须在本访问单元内同时携带
/// H.264 SPS+PPS+IDR 或 HEVC VPS+SPS+PPS+IDR/IRAP，避免 WebCodecs 等客户端无法初始化。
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

/// 判断给定 Annex-B 比特流中是否包含 IDR 关键帧。
pub fn contains_idr(codec: VideoCodecKind, data: &[u8]) -> bool {
    let mut cache = ParameterSetCache::new();
    cache.inspect_and_update(codec, data).has_idr
}

/// 将 Annex-B 字节流拆分为各个 NAL 单元视图（同时兼容 3 字节 `00 00 01` 与 4 字节 `00 00 00 01` 起始码）。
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

/// 将 Annex-B 字节流转换为 4 字节大端长度前缀的 AVCC/HVCC 字节流并追加到 `out`；
/// 可通过 `strip_param_sets_for` 按编解码器剥离内联 VPS/SPS/PPS，返回写入的 NAL 数量。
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
                "Annex-B NAL 长度 {} 溢出 AVCC 4 字节长度字段",
                nal.body.len()
            )));
        };
        out.extend_from_slice(&len_u32.to_be_bytes());
        out.extend_from_slice(nal.body);
        written += 1;
    }
    Ok(written)
}

/// 零拷贝解析 AVCC/HVCC 长度前缀字节流为裸 NAL 切片列表，严格防御截断、零长与非法长度字段宽度。
pub fn iter_length_prefixed_nals(
    avcc: &[u8],
    nal_length_size: usize,
) -> Result<Vec<&[u8]>, AppError> {
    validate_nal_length_size(nal_length_size)?;
    let mut nals = Vec::new();
    let mut offset = 0usize;
    while offset < avcc.len() {
        let Some(len_end) = offset.checked_add(nal_length_size) else {
            return Err(AppError::Media("AVCC/HVCC 长度偏移溢出".to_owned()));
        };
        if len_end > avcc.len() {
            return Err(AppError::Media(format!(
                "AVCC/HVCC 长度前缀截断：offset={offset}, need={nal_length_size}, total={}",
                avcc.len()
            )));
        }
        let nal_len = read_be_length(&avcc[offset..len_end]);
        offset = len_end;
        if nal_len == 0 {
            return Err(AppError::Media(format!(
                "AVCC/HVCC 包含非法零长度 NAL（offset={offset}）"
            )));
        }
        let Some(payload_end) = offset.checked_add(nal_len) else {
            return Err(AppError::Media("AVCC/HVCC NAL 载荷偏移溢出".to_owned()));
        };
        if payload_end > avcc.len() {
            return Err(AppError::Media(format!(
                "AVCC/HVCC NAL 载荷截断：declared={nal_len}, remaining={}",
                avcc.len() - offset
            )));
        }
        nals.push(&avcc[offset..payload_end]);
        offset = payload_end;
    }
    Ok(nals)
}

/// 将 AVCC/HVCC（支持 1/2/4 字节长度前缀）无损转换为 4 字节起始码 Annex-B 并追加至 `out`；
/// 遇到任何截断或畸形 NAL 时完整回滚 `out` 到调用前长度，杜绝残留半截脏数据。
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

/// 将 VideoToolbox 输出的参数集列表（仅在 `is_idr` 时按原顺序前置，保证 HEVC 为 VPS→SPS→PPS、H.264 为 SPS→PPS）
/// 与 AVCC/HVCC 载荷合并封装为标准 Annex-B 帧写入 `out`；失败时原子回滚 `out`。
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
                return Err(AppError::Media("VideoToolbox 参数集为空".to_owned()));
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

/// 更新单个参数集槽位，统一标准化为 4 字节起始码存储，并返回裸载荷是否发生实质变更。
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

/// 剥离单条缓存参数集前缀的 3 字节或 4 字节 Annex-B 起始码，返回裸 NAL 载荷。
fn strip_leading_start_code(bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&ANNEX_B_START_CODE) {
        &bytes[4..]
    } else if bytes.starts_with(&[0x00, 0x00, 0x01]) {
        &bytes[3..]
    } else {
        bytes
    }
}

/// 校验 AVCC/HVCC NAL 长度字段字节宽度（ISO/IEC 14496-15 仅允许 1、2 或 4 字节）。
fn validate_nal_length_size(nal_length_size: usize) -> Result<(), AppError> {
    if matches!(nal_length_size, 1 | 2 | 4) {
        Ok(())
    } else {
        Err(AppError::Media(format!(
            "不支持的 AVCC/HVCC NAL 长度字段宽度：{nal_length_size}（仅支持 1/2/4）"
        )))
    }
}

/// 以大端字节序读取 1/2/4 字节长度字段。
fn read_be_length(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .fold(0usize, |acc, &b| (acc << 8) | usize::from(b))
}
