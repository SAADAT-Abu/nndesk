//! Windows Media Foundation 公共运行时守卫、硬件 MFT 枚举排序、异步事件追踪与样本构建工具。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    mem::size_of,
    ptr,
    sync::OnceLock,
    time::{Duration, Instant},
};

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;
use windows::{
    Win32::{
        Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        Media::MediaFoundation::{
            IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType,
            IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
            MF_E_NO_EVENTS_AVAILABLE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
            MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
            MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
            MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
            MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFStartup,
            MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
            MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
            MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
            MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
            MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
            MFVideoInterlace_Progressive,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    },
    core::{GUID, Interface},
};

use crate::codec::probe::{CodecDescriptor, classify_mft_backend};

/// 每线程 COM 多线程套间守卫：由 `thread_local!` 持有，确保 `CoInitializeEx` 与 `CoUninitialize`
/// 严格在同一个 OS 线程配对执行，绝不跨线程错误反初始化。
struct ThreadComGuard {
    owned: bool,
}

impl Drop for ThreadComGuard {
    /// 仅撤销本线程成功取得的 COM 引用，避免破坏外部套间。
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: 该守卫仅在创建它的同一 OS 线程退出时析构，与本线程 `CoInitializeEx` 严格配对。
            unsafe { CoUninitialize() };
        }
    }
}

/// 在线程函数返回前释放套间，避开 Windows 线程退出时的加载器锁。
pub(crate) struct MediaThreadComScope;

impl Drop for MediaThreadComScope {
    /// 媒体对象应先于此守卫销毁，以免对象释放时套间已经失效。
    fn drop(&mut self) {
        THREAD_COM_GUARD.with(|slot| drop(slot.borrow_mut().take()));
    }
}

thread_local! {
    static THREAD_COM_GUARD: RefCell<Option<ThreadComGuard>> = const { RefCell::new(None) };
}

/// 确保当前 OS 线程已完成 COM 多线程套间初始化（幂等，且由线程局部守卫在线程退出时配对释放）。
pub fn ensure_thread_com_initialized() -> Result<(), AppError> {
    THREAD_COM_GUARD.with(|slot| {
        if slot.borrow().is_some() {
            return Ok(());
        }
        // SAFETY: 仅在当前线程尚未初始化时调用一次，由同线程 `ThreadComGuard::drop` 配对释放。
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let owned = com_hr == S_OK || com_hr == S_FALSE;
        if !owned && com_hr != RPC_E_CHANGED_MODE {
            return Err(AppError::Media(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) 失败：{com_hr:?}"
            )));
        }
        *slot.borrow_mut() = Some(ThreadComGuard { owned });
        Ok(())
    })
}

/// Media Foundation 进程级单例初始化守卫：
/// - 每条访问线程均通过 `ensure_thread_com_initialized` 完成 COM 初始化与线程退出配对释放；
/// - `MFStartup` 在进程生命周期内仅初始化一次且不将平台引用计数降回 0，
///   规避 Windows 10/11 `MFShutdown(1->0)` 卸载 RTWorkQ/厂商 MFT 工厂后再次 `MFStartup` + `MFTEnumEx`
///   触发 `0xc0000005`（STATUS_ACCESS_VIOLATION）的已知平台缺陷（与 Chromium / OBS 实践一致）。
pub struct MfRuntimeGuard {
    _private: (),
}

impl MfRuntimeGuard {
    /// 确保当前线程 COM 就绪且进程级 Media Foundation 平台已完成一次性初始化。
    pub fn acquire() -> Result<Self, AppError> {
        ensure_thread_com_initialized()?;
        static MF_PLATFORM_READY: OnceLock<Result<(), String>> = OnceLock::new();
        let init = MF_PLATFORM_READY.get_or_init(|| {
            // SAFETY: 进程级一次性调用 `MFStartup`，确保后续 MFT 枚举与硬编解码器可安全反复启停。
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|err| format!("MFStartup 失败：{err}"))
        });
        init.clone().map_err(AppError::Media)?;
        Ok(Self { _private: () })
    }
}

/// 已激活 `IMFActivate` 的 RAII 清理守卫：初始化中途失败时自动调用 `ShutdownObject` 防止硬件会话泄漏。
pub struct ActivatedMftGuard {
    activate: Option<IMFActivate>,
}

impl ActivatedMftGuard {
    /// 接管刚刚完成 `ActivateObject` 的 `IMFActivate` 句柄。
    pub fn new(activate: IMFActivate) -> Self {
        Self {
            activate: Some(activate),
        }
    }

    /// 初始化完全成功后解除失败回滚保护并移交 `IMFActivate` 所有权。
    pub fn into_inner(mut self) -> IMFActivate {
        self.activate
            .take()
            .expect("ActivatedMftGuard::into_inner called once")
    }
}

impl Drop for ActivatedMftGuard {
    fn drop(&mut self) {
        if let Some(activate) = self.activate.take() {
            // SAFETY: 仅在构造失败提前返回时执行，确保已激活的硬件 MFT 立即归还 GPU 槽位。
            let _ = unsafe { activate.ShutdownObject() };
        }
    }
}

/// 被枚举出的单个硬件 MFT 候选，附带激活对象与厂商评分。
pub struct HardwareMftCandidate {
    pub activate: IMFActivate,
    pub descriptor: CodecDescriptor,
}

/// 枚举本机全部 Windows Media Foundation 硬件视频编码器与解码器（H.264 & HEVC）。
pub fn enumerate_hardware_mfts() -> Result<(Vec<CodecDescriptor>, Vec<CodecDescriptor>), AppError> {
    let _runtime = MfRuntimeGuard::acquire()?;
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();

    for codec in [VideoCodecKind::Hevc, VideoCodecKind::H264] {
        for cand in find_hardware_mfts(codec, true)? {
            encoders.push(cand.descriptor);
        }
        for cand in find_hardware_mfts(codec, false)? {
            decoders.push(cand.descriptor);
        }
    }
    Ok((encoders, decoders))
}

/// 按视频标准与编码/解码方向枚举可用硬件 MFT，按厂商优先级（NVENC > AMF > QSV）降序排列。
pub fn find_hardware_mfts(
    codec: VideoCodecKind,
    is_encoder: bool,
) -> Result<Vec<HardwareMftCandidate>, AppError> {
    let subtype = codec_to_mf_subtype(codec)?;
    let category = if is_encoder {
        MFT_CATEGORY_VIDEO_ENCODER
    } else {
        MFT_CATEGORY_VIDEO_DECODER
    };
    let type_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let (in_type, out_type) = if is_encoder {
        (None, Some(&type_info as *const MFT_REGISTER_TYPE_INFO))
    } else {
        (Some(&type_info as *const MFT_REGISTER_TYPE_INFO), None)
    };
    // Windows 10/11 下 Microsoft H.264 / HEVC 硬件 D3D11VA 解码 MFT 以同步/本地 MFT 注册，
    // 但在绑定 `IMFDXGIDeviceManager` 后运行在真实 GPU DXVA/D3D11VA 硬解管线上。
    let flags = if is_encoder {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_LOCALMFT
            | MFT_ENUM_FLAG_SORTANDFILTER
    };

    let mut raw_list: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `MFTEnumEx` 分配的数组由下方 `CoTaskMemFree` 统一回收，每个元素移交所有权。
    unsafe {
        MFTEnumEx(
            category,
            flags,
            in_type,
            out_type,
            &mut raw_list,
            &mut count,
        )
        .map_err(|err| AppError::Media(format!("MFTEnumEx 枚举硬件 MFT 失败：{err}")))?;
    }

    let mut candidates = Vec::with_capacity(count as usize);
    if !raw_list.is_null() && count > 0 {
        // SAFETY: `raw_list` 指向 `count` 个 COM `Option<IMFActivate>` 槽位。
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_list, count as usize);
            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take() {
                    let friendly_name = read_friendly_name(&activate);
                    let backend = classify_mft_backend(&friendly_name);
                    let score = backend.priority_score();
                    candidates.push(HardwareMftCandidate {
                        activate,
                        descriptor: CodecDescriptor {
                            codec,
                            backend,
                            friendly_name,
                            is_hardware: true,
                            score,
                        },
                    });
                }
            }
            CoTaskMemFree(Some(raw_list.cast()));
        }
    }

    candidates.sort_by(|a, b| {
        b.descriptor
            .score
            .cmp(&a.descriptor.score)
            .then_with(|| a.descriptor.friendly_name.cmp(&b.descriptor.friendly_name))
    });
    Ok(candidates)
}

/// 将领域层 `VideoCodecKind` 映射为 Media Foundation 子类型 GUID。
pub fn codec_to_mf_subtype(codec: VideoCodecKind) -> Result<GUID, AppError> {
    match codec {
        VideoCodecKind::H264 => Ok(MFVideoFormat_H264),
        VideoCodecKind::Hevc => Ok(MFVideoFormat_HEVC),
        VideoCodecKind::Av1 => Err(AppError::Media(
            "当前 MF 硬件管线尚未启用 AV1 子类型".to_owned(),
        )),
    }
}

/// 读取 `IMFActivate` 的友好名称属性，供厂商识别与日志诊断。
pub fn read_friendly_name(activate: &IMFActivate) -> String {
    // SAFETY: `IMFActivate` 继承自 `IMFAttributes`。
    unsafe {
        let len = activate
            .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
            .unwrap_or(0);
        if len == 0 {
            return "Windows Hardware MFT".to_owned();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        if activate
            .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)
            .is_ok()
        {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        } else {
            "Windows Hardware MFT".to_owned()
        }
    }
}

/// 解锁异步 MFT 并尝试配置通用低延迟属性；返回该 MFT 是否工作在异步事件模式。
pub fn unlock_and_query_async(transform: &IMFTransform) -> Result<bool, AppError> {
    // SAFETY: 读取与写入 MFT 顶层属性均经过 HRESULT 检查。
    unsafe {
        let Ok(attrs) = transform.GetAttributes() else {
            return Ok(false);
        };
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async {
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(|err| AppError::Media(format!("解锁异步硬件 MFT 失败：{err}")))?;
        }
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        Ok(is_async)
    }
}

/// 查询 MFT 输出流是否自行分配样本以及建议的最小样本容量（编解码器共用）。
pub fn query_output_stream_requirements(transform: &IMFTransform) -> Result<(bool, u32), AppError> {
    // SAFETY: 只读查询输出流属性。
    let info = unsafe {
        transform
            .GetOutputStreamInfo(0)
            .map_err(|err| AppError::Media(format!("GetOutputStreamInfo 失败：{err}")))?
    };
    let flags = info.dwFlags;
    let provides = (flags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0
        || (flags & (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)) != 0;
    Ok((provides, info.cbSize))
}

/// 为外部供样的 MFT 分配空白输出 `IMFSample`（编解码器共用）。
pub fn allocate_output_sample(size: u32) -> Result<IMFSample, AppError> {
    // SAFETY: 分配指定容量的内存缓冲并挂载至样本。
    unsafe {
        let buf = MFCreateMemoryBuffer(size)
            .map_err(|err| AppError::Media(format!("分配输出缓冲失败：{err}")))?;
        let sample =
            MFCreateSample().map_err(|err| AppError::Media(format!("分配输出样本失败：{err}")))?;
        sample
            .AddBuffer(&buf)
            .map_err(|err| AppError::Media(format!("挂载输出缓冲失败：{err}")))?;
        Ok(sample)
    }
}

/// 将两个 `u32`（高 32 位 / 低 32 位）打包为 Media Foundation `UINT64` 属性（帧尺寸、帧率等）。
pub const fn pack_u64(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// 解包 Media Foundation `UINT64` 属性为 `(high, low)`。
pub const fn unpack_u64(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// 创建一个包含给定字节切片拷贝的 `IMFSample`，设置时间戳与持续时间（100ns 单位）。
pub fn create_memory_sample(
    bytes: &[u8],
    timestamp_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, AppError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| AppError::Media("采样缓冲区超过 u32 上限".to_owned()))?;
    // SAFETY: 锁定 `IMFMediaBuffer` 后精确写入 `bytes.len()` 字节并立即解锁设置有效长度。
    unsafe {
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(len)
            .map_err(|err| AppError::Media(format!("MFCreateMemoryBuffer 失败：{err}")))?;
        let mut dst_ptr = ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .map_err(|err| AppError::Media(format!("IMFMediaBuffer::Lock 失败：{err}")))?;
        if !dst_ptr.is_null() && !bytes.is_empty() {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
        }
        let unlock_res = buffer.Unlock();
        let len_res = buffer.SetCurrentLength(len);
        unlock_res.map_err(|err| AppError::Media(format!("IMFMediaBuffer::Unlock 失败：{err}")))?;
        len_res.map_err(|err| {
            AppError::Media(format!("IMFMediaBuffer::SetCurrentLength 失败：{err}"))
        })?;

        let sample = MFCreateSample()
            .map_err(|err| AppError::Media(format!("MFCreateSample 失败：{err}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| AppError::Media(format!("IMFSample::AddBuffer 失败：{err}")))?;
        let _ = sample.SetSampleTime(timestamp_100ns);
        let _ = sample.SetSampleDuration(duration_100ns);
        Ok(sample)
    }
}

/// 异步 MFT 事件计数器，跟踪尚未消费的 `METransformNeedInput` 与 `METransformHaveOutput` 事件。
pub struct AsyncMftEvents {
    generator: Option<IMFMediaEventGenerator>,
    pub need_input: usize,
    pub have_output: usize,
}

impl AsyncMftEvents {
    /// 根据是否异步模式创建事件跟踪器。
    pub fn new(transform: &IMFTransform, is_async: bool) -> Result<Self, AppError> {
        let generator = if is_async {
            Some(transform.cast::<IMFMediaEventGenerator>().map_err(|err| {
                AppError::Media(format!("异步 MFT 缺少 IMFMediaEventGenerator：{err}"))
            })?)
        } else {
            None
        };
        Ok(Self {
            generator,
            need_input: 0,
            have_output: 0,
        })
    }

    /// 判断当前是否运行在异步事件驱动模式。
    pub fn is_async(&self) -> bool {
        self.generator.is_some()
    }

    /// 非阻塞排空所有已就绪事件，更新 `need_input` 与 `have_output` 计数。
    pub fn drain_nonblocking(&mut self) -> Result<(), AppError> {
        let Some(generator) = &self.generator else {
            return Ok(());
        };
        loop {
            // SAFETY: 使用 `MF_EVENT_FLAG_NO_WAIT` 非阻塞读取队列事件。
            match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType().unwrap_or(0) };
                    if kind == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.have_output += 1;
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => {
                    return Err(AppError::Media(format!("读取异步 MFT 事件失败：{err}")));
                }
            }
        }
        Ok(())
    }

    /// 在绝对截止时间 `deadline` 前有界轮询至少一条异步事件（仅使用 `MF_EVENT_FLAG_NO_WAIT`，
    /// 彻底杜绝驱动异常时 `GetEvent(0)` 永久阻塞死锁）。
    /// 前 4ms 内采用 `yield_now()` 亚毫秒级响应，避免 Windows 默认 15.6ms 定时器粒度拖慢硬编/硬解延迟；
    /// 超过 4ms 后退让为 `sleep(1ms)` 避免异常等待空转占满 CPU。收到事件返回 `Ok(true)`，超时返回 `Ok(false)`。
    pub fn wait_for_event_until(&mut self, deadline: Instant) -> Result<bool, AppError> {
        let Some(generator) = &self.generator else {
            return Ok(false);
        };
        let spin_until = Instant::now() + Duration::from_millis(4);
        loop {
            // SAFETY: 始终采用 `MF_EVENT_FLAG_NO_WAIT` 非阻塞探测，保证严格遵守截止时间。
            match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType().unwrap_or(0) };
                    if kind == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.have_output += 1;
                    }
                    return Ok(true);
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(false);
                    }
                    if now < spin_until {
                        std::thread::yield_now();
                    } else {
                        let sleep_for = deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(1));
                        std::thread::sleep(sleep_for);
                    }
                }
                Err(err) => {
                    return Err(AppError::Media(format!("等待异步 MFT 事件失败：{err}")));
                }
            }
        }
    }
}

/// 辅助读取 `IMFAttributes` 中的 `UINT32` 键值，缺失时返回 `None`。
pub fn get_attr_u32(attrs: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: 只读属性查询。
    unsafe { attrs.GetUINT32(key).ok() }
}

/// 辅助读取 `IMFAttributes` 中的 `UINT64` 键值，缺失时返回 `None`。
pub fn get_attr_u64(attrs: &IMFAttributes, key: &GUID) -> Option<u64> {
    // SAFETY: 只读属性查询。
    unsafe { attrs.GetUINT64(key).ok() }
}

/// 辅助安全读取固定大小结构体属性（如 `MFVideoArea`）。
pub fn get_attr_struct<T: Default>(attrs: &IMFAttributes, key: &GUID) -> Option<T> {
    let mut val = T::default();
    let len = size_of::<T>();
    // SAFETY: 将 `T` 按字节切片写入后返回。
    let bytes = unsafe { std::slice::from_raw_parts_mut((&mut val as *mut T).cast::<u8>(), len) };
    let mut written = 0u32;
    let res = unsafe { attrs.GetBlob(key, bytes, Some(&mut written)) };
    if res.is_ok() && written as usize == len {
        Some(val)
    } else {
        None
    }
}

/// 构造标准视频 `IMFMediaType`（公共几何/帧率/逐行属性，按需附加平均码率）。
pub fn build_video_media_type(
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: Option<u32>,
) -> Result<IMFMediaType, AppError> {
    // SAFETY: 构造并填充标准 `IMFMediaType` 字段。
    unsafe {
        let mt: IMFMediaType = MFCreateMediaType()
            .map_err(|err| AppError::Media(format!("MFCreateMediaType 失败：{err}")))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| AppError::Media(format!("设置主媒体类型失败：{err}")))?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|err| AppError::Media(format!("设置子媒体类型失败：{err}")))?;
        if let Some(bps) = bitrate_bps {
            mt.SetUINT32(&MF_MT_AVG_BITRATE, bps)
                .map_err(|err| AppError::Media(format!("设置目标码率失败：{err}")))?;
        }
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|err| AppError::Media(format!("设置逐行扫描失败：{err}")))?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|err| AppError::Media(format!("设置帧尺寸失败：{err}")))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|err| AppError::Media(format!("设置帧率失败：{err}")))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|err| AppError::Media(format!("设置像素纵横比失败：{err}")))?;
        Ok(mt)
    }
}

/// 将编码产出的 `IMFSample` 拷贝进调用方复用的 `out` 缓冲，并返回其 `CleanPoint` 标记。
pub fn read_encoded_sample_into_vec(
    sample: &IMFSample,
    out: &mut Vec<u8>,
) -> Result<bool, AppError> {
    // SAFETY: 转换为连续缓冲后读取当前有效字节并配对解锁。
    unsafe {
        let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|err| AppError::Media(format!("ConvertToContiguousBuffer 失败：{err}")))?;
        let mut src_ptr = ptr::null_mut();
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut src_ptr, None, Some(&mut cur_len))
            .map_err(|err| AppError::Media(format!("锁定编码输出缓冲失败：{err}")))?;
        out.clear();
        if !src_ptr.is_null() && cur_len > 0 {
            let slice = std::slice::from_raw_parts(src_ptr, cur_len as usize);
            out.extend_from_slice(slice);
        }
        buffer
            .Unlock()
            .map_err(|err| AppError::Media(format!("解锁编码输出缓冲失败：{err}")))?;
        Ok(clean_point)
    }
}
