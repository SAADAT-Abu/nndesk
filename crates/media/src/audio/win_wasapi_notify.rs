//! Windows WASAPI 默认音频设备变更监听器（参考 `obs-studio/plugins/win-wasapi/wasapi-notify.cpp`）：
//! 在独立受管 MTA 线程中完成 `CoInitializeEx(COINIT_MULTITHREADED)`、`IMMDeviceEnumerator` 创建、
//! `RegisterEndpointNotificationCallback` 及退出时配对反注册与 `CoUninitialize`，
//! 既绝不污染调用方 STA 线程，又保证跨线程 `Send + Sync` 移动与析构 100% 符合 COM 套间规则、零泄漏。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::bounded;
use nndesk_application::AppError;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Foundation::{E_NOINTERFACE, E_POINTER, PROPERTYKEY, S_FALSE, S_OK},
        Media::Audio::{
            DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
            IMMNotificationClient_Vtbl, MMDeviceEnumerator, eCapture, eConsole, eMultimedia,
            eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        },
    },
    core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR},
};

/// 监听线程初始化与有界退出等待上限。
const WATCHER_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(2);

/// 标准 Win32 COM 对象布局（首字段为静态 `IMMNotificationClient_Vtbl` 指针，参考 `obs-studio` `NotificationClient`）。
#[repr(C)]
struct ComNotificationClient {
    vtbl: *const IMMNotificationClient_Vtbl,
    refs: AtomicU32,
    target_flow: EDataFlow,
    change_epoch: Arc<AtomicU64>,
}

static NOTIFICATION_CLIENT_VTBL: IMMNotificationClient_Vtbl = IMMNotificationClient_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: com_query_interface,
        AddRef: com_add_ref,
        Release: com_release,
    },
    OnDeviceStateChanged: com_on_device_state_changed,
    OnDeviceAdded: com_on_device_added,
    OnDeviceRemoved: com_on_device_removed,
    OnDefaultDeviceChanged: com_on_default_device_changed,
    OnPropertyValueChanged: com_on_property_value_changed,
};

/// 实现 `IUnknown::QueryInterface`，支持 `IUnknown` 与 `IMMNotificationClient` 接口查询。
unsafe extern "system" fn com_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    if interface.is_null() || iid.is_null() || this.is_null() {
        return E_POINTER;
    }
    // SAFETY: `iid` 与 `interface` 已校验非空。
    let requested = unsafe { *iid };
    if requested == IUnknown::IID || requested == IMMNotificationClient::IID {
        // SAFETY: 返回同对象指针并配对递增 COM 引用计数。
        unsafe {
            *interface = this;
            let _ = com_add_ref(this);
        }
        S_OK
    } else {
        // SAFETY: 查无接口时按 COM 契约写空输出指针。
        unsafe { *interface = std::ptr::null_mut() };
        E_NOINTERFACE
    }
}

/// 实现 `IUnknown::AddRef`，原子递增引用计数。
unsafe extern "system" fn com_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` 为 `Box::into_raw` 创建的有效 `ComNotificationClient` 指针。
    let obj = unsafe { &*this.cast::<ComNotificationClient>() };
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

/// 实现 `IUnknown::Release`，引用计数归零时用 `Acquire` 栅栏同步并回收堆对象。
unsafe extern "system" fn com_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` 有效；当计数由 1 降至 0 时独占回收 `Box`。
    let prev = unsafe {
        (*this.cast::<ComNotificationClient>())
            .refs
            .fetch_sub(1, Ordering::Release)
    };
    let remaining = prev.saturating_sub(1);
    if remaining == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: 引用计数归零且已完成同步，安全回收最初由 `Box::into_raw` 分配的内存。
        unsafe { drop(Box::from_raw(this.cast::<ComNotificationClient>())) };
    }
    remaining
}

/// `IMMNotificationClient::OnDeviceStateChanged` 回调（忽略非默认设备状态抖动）。
unsafe extern "system" fn com_on_device_state_changed(
    _this: *mut c_void,
    _device_id: PCWSTR,
    _new_state: DEVICE_STATE,
) -> HRESULT {
    S_OK
}

/// `IMMNotificationClient::OnDeviceAdded` 回调。
unsafe extern "system" fn com_on_device_added(_this: *mut c_void, _device_id: PCWSTR) -> HRESULT {
    S_OK
}

/// `IMMNotificationClient::OnDeviceRemoved` 回调：设备拔出时递增代数触发安全检查。
unsafe extern "system" fn com_on_device_removed(this: *mut c_void, _device_id: PCWSTR) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` 指向存活的 `ComNotificationClient`。
        let obj = unsafe { &*this.cast::<ComNotificationClient>() };
        obj.change_epoch.fetch_add(1, Ordering::Release);
    }
    S_OK
}

/// `IMMNotificationClient::OnDefaultDeviceChanged` 回调：匹配目标流向与角色时原子递增变更代数。
unsafe extern "system" fn com_on_default_device_changed(
    this: *mut c_void,
    flow: EDataFlow,
    role: ERole,
    _default_device_id: PCWSTR,
) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` 指向存活的 `ComNotificationClient`。
        let obj = unsafe { &*this.cast::<ComNotificationClient>() };
        if flow == obj.target_flow && (role == eConsole || role == eMultimedia) {
            obj.change_epoch.fetch_add(1, Ordering::Release);
        }
    }
    S_OK
}

/// `IMMNotificationClient::OnPropertyValueChanged` 回调。
unsafe extern "system" fn com_on_property_value_changed(
    _this: *mut c_void,
    _device_id: PCWSTR,
    _key: PROPERTYKEY,
) -> HRESULT {
    S_OK
}

/// 构造一个带初始引用计数 1 的 `IMMNotificationClient` COM 句柄。
fn create_notification_client(
    target_flow: EDataFlow,
    change_epoch: Arc<AtomicU64>,
) -> IMMNotificationClient {
    let raw = Box::into_raw(Box::new(ComNotificationClient {
        vtbl: &NOTIFICATION_CLIENT_VTBL,
        refs: AtomicU32::new(1),
        target_flow,
        change_epoch,
    }));
    // SAFETY: `ComNotificationClient` 遵循标准 COM ABI 且首字段指向静态 `IMMNotificationClient_Vtbl`，
    // 初始引用计数为 1，移交所有权给 `IMMNotificationClient` RAII 句柄。
    unsafe { IMMNotificationClient::from_raw(raw.cast()) }
}

/// 监听专用线程的 COM MTA 配对守卫：保证所有 COM 对象先释放，最后在同线程执行 `CoUninitialize`。
struct DedicatedMtaComGuard {
    owned: bool,
}

impl Drop for DedicatedMtaComGuard {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: 与本专用线程起始处的 `CoInitializeEx(COINIT_MULTITHREADED)` 严格同线程配对。
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows WASAPI 默认音频端点热切换监听器：
/// 内部由独立受管 MTA 线程独占持有 `IMMDeviceEnumerator` 与回调生命周期，天然满足 `Send + Sync`
/// 且不污染调用线程 STA 套间，析构时通知线程在原 MTA 套间安全反注册并有界退出。
pub struct WasapiDefaultDeviceWatcher {
    change_epoch: Arc<AtomicU64>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiDefaultDeviceWatcher {
    /// 启动针对 Windows 默认渲染设备（`eRender`，同时覆盖 Loopback 采集与主控端播放）的变更监听。
    pub fn new_render_watcher() -> Result<Self, AppError> {
        Self::new_for_flow(eRender, "nndesk-wasapi-watch")
    }

    /// 启动针对 Windows 默认采集设备（`eCapture`，用于控制端本地麦克风热插拔感知）的变更监听。
    pub fn new_capture_watcher() -> Result<Self, AppError> {
        Self::new_for_flow(eCapture, "nndesk-wasapi-mic")
    }

    /// 在独立 MTA 线程中按指定音频流向注册默认设备热切换监听，保证跨线程安全且不污染调用方套间。
    fn new_for_flow(target_flow: EDataFlow, thread_name: &str) -> Result<Self, AppError> {
        let change_epoch = Arc::new(AtomicU64::new(0));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let (init_tx, init_rx) = bounded::<Result<(), AppError>>(1);

        let epoch_for_thread = Arc::clone(&change_epoch);
        let stop_for_thread = Arc::clone(&stop_signal);

        let worker = thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                run_dedicated_mta_watcher(target_flow, epoch_for_thread, stop_for_thread, init_tx);
            })
            .map_err(|err| AppError::Media(format!("启动 WASAPI 监听线程失败：{err}")))?;

        match init_rx.recv_timeout(WATCHER_LIFECYCLE_TIMEOUT) {
            Ok(Ok(())) => {
                debug!("已通过独立 MTA 线程注册 Windows WASAPI 默认音频设备热切换监听器");
                Ok(Self {
                    change_epoch,
                    stop_signal,
                    worker: Some(worker),
                })
            }
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                signal_watcher_stop(&stop_signal);
                bounded_join_watcher(worker, WATCHER_LIFECYCLE_TIMEOUT);
                Err(AppError::Timeout(
                    "初始化 WASAPI 默认设备监听线程超时".to_owned(),
                ))
            }
        }
    }

    /// 返回当前累计的默认音频设备变更代数。
    pub fn epoch(&self) -> u64 {
        self.change_epoch.load(Ordering::Acquire)
    }

    /// 返回共享代数原子引用（供采集/播放热重绑状态机或测试观察）。
    pub fn epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.change_epoch)
    }
}

impl Drop for WasapiDefaultDeviceWatcher {
    fn drop(&mut self) {
        signal_watcher_stop(&self.stop_signal);
        if let Some(worker) = self.worker.take() {
            bounded_join_watcher(worker, WATCHER_LIFECYCLE_TIMEOUT);
        }
    }
}

/// 独立受管 MTA 监听线程主函数：在单一 MTA 套间内严格配对注册与反注册 `IMMNotificationClient`。
fn run_dedicated_mta_watcher(
    target_flow: EDataFlow,
    change_epoch: Arc<AtomicU64>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    init_tx: crossbeam_channel::Sender<Result<(), AppError>>,
) {
    // SAFETY: 全新 OS 线程首次初始化 COM 多线程套间，由 `_com_guard` 在本函数退出最末配对 `CoUninitialize`。
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let owned = com_hr == S_OK || com_hr == S_FALSE;
    if !owned {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "WASAPI 监听线程 CoInitializeEx(MTA) 失败：{com_hr:?}"
        ))));
        return;
    }
    let _com_guard = DedicatedMtaComGuard { owned };

    let client = create_notification_client(target_flow, change_epoch);
    // SAFETY: 在当前 MTA 线程内创建 `MMDeviceEnumerator` 并注册回调，随后在同线程反注册与释放。
    let enumerator = match unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    } {
        Ok(inst) => inst,
        Err(err) => {
            let _ = init_tx.send(Err(AppError::Media(format!(
                "CoCreateInstance(MMDeviceEnumerator) 失败：{err}"
            ))));
            return;
        }
    };
    if let Err(err) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "RegisterEndpointNotificationCallback 失败：{err}"
        ))));
        return;
    }

    let _ = init_tx.send(Ok(()));

    let (lock, cvar) = &*stop_signal;
    let mut stopped = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    while !*stopped {
        stopped = match cvar.wait(stopped) {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
    }
    drop(stopped);

    // SAFETY: 在创建与注册的同一 MTA 线程内反注册回调，随后先释放 COM 对象再退出触发 `CoUninitialize`。
    if let Err(err) = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) } {
        warn!("UnregisterEndpointNotificationCallback 返回异常：{err}");
    }
    drop(enumerator);
    drop(client);
}

/// 向受管 WASAPI 监听线程发送停止信号并唤醒 `Condvar`。
fn signal_watcher_stop(stop_signal: &(Mutex<bool>, Condvar)) {
    let (lock, cvar) = stop_signal;
    let mut stopped = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    *stopped = true;
    drop(stopped);
    cvar.notify_all();
}

/// 在给定预算内有界等待监听线程退出，避免极端驱动异常导致析构永久阻塞。
fn bounded_join_watcher(worker: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    if worker.is_finished() {
        let _ = worker.join();
    } else {
        warn!("WASAPI 监听线程未能在有界时间内退出");
    }
}

/// 判断给定音频流错误文本或 HRESULT 是否命中 WASAPI 设备失效（`AUDCLNT_E_DEVICE_INVALIDATED` / `0x88890004`）。
pub fn is_wasapi_device_invalidated_error(err_text: &str) -> bool {
    super::contains_ascii_case_insensitive(err_text, "88890004")
        || super::contains_ascii_case_insensitive(err_text, "audclnt_e_device_invalidated")
        || super::contains_ascii_case_insensitive(err_text, "device is no longer available")
        || super::contains_ascii_case_insensitive(err_text, "devicenotavailable")
        || super::contains_ascii_case_insensitive(err_text, "invalidated")
}
