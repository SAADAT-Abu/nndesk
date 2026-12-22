//! Windows WASAPI default audio device change listener (modelled on
//! `obs-studio/plugins/win-wasapi/wasapi-notify.cpp`):
//! performs `CoInitializeEx(COINIT_MULTITHREADED)`, `IMMDeviceEnumerator` creation,
//! `RegisterEndpointNotificationCallback`, and the matching unregistration and `CoUninitialize` on
//! exit, all on a separate managed MTA thread,
//! so it never pollutes the caller's STA thread while keeping cross-thread `Send + Sync` moves and
//! drop 100% within COM apartment rules with zero leaks.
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

/// Cap on the listener thread's initialization and bounded exit wait.
const WATCHER_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Standard Win32 COM object layout (the first field is a static `IMMNotificationClient_Vtbl`
/// pointer, modelled on `obs-studio` `NotificationClient`).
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

/// Implements `IUnknown::QueryInterface`, supporting `IUnknown` and `IMMNotificationClient`
/// interface queries.
unsafe extern "system" fn com_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    if interface.is_null() || iid.is_null() || this.is_null() {
        return E_POINTER;
    }
    // SAFETY: `iid` and `interface` have been checked non-null.
    let requested = unsafe { *iid };
    if requested == IUnknown::IID || requested == IMMNotificationClient::IID {
        // SAFETY: returns the same object pointer and increments the COM reference count in a
        // matching pair.
        unsafe {
            *interface = this;
            let _ = com_add_ref(this);
        }
        S_OK
    } else {
        // SAFETY: when the interface is not found, writes a null output pointer per the COM
        // contract.
        unsafe { *interface = std::ptr::null_mut() };
        E_NOINTERFACE
    }
}

/// Implements `IUnknown::AddRef`, atomically incrementing the reference count.
unsafe extern "system" fn com_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a valid `ComNotificationClient` pointer created by `Box::into_raw`.
    let obj = unsafe { &*this.cast::<ComNotificationClient>() };
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

/// Implements `IUnknown::Release`, synchronizing with an `Acquire` fence and reclaiming the heap
/// object when the reference count reaches zero.
unsafe extern "system" fn com_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` is valid; when the count drops from 1 to 0 it exclusively reclaims the `Box`.
    let prev = unsafe {
        (*this.cast::<ComNotificationClient>())
            .refs
            .fetch_sub(1, Ordering::Release)
    };
    let remaining = prev.saturating_sub(1);
    if remaining == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the reference count reached zero and synchronization is complete, so the memory
        // originally allocated by `Box::into_raw` is reclaimed safely.
        unsafe { drop(Box::from_raw(this.cast::<ComNotificationClient>())) };
    }
    remaining
}

/// `IMMNotificationClient::OnDeviceStateChanged` callback (ignoring state jitter of non-default
/// devices).
unsafe extern "system" fn com_on_device_state_changed(
    _this: *mut c_void,
    _device_id: PCWSTR,
    _new_state: DEVICE_STATE,
) -> HRESULT {
    S_OK
}

/// `IMMNotificationClient::OnDeviceAdded` callback.
unsafe extern "system" fn com_on_device_added(_this: *mut c_void, _device_id: PCWSTR) -> HRESULT {
    S_OK
}

/// `IMMNotificationClient::OnDeviceRemoved` callback: increments the generation when a device is
/// unplugged to trigger a safety check.
unsafe extern "system" fn com_on_device_removed(this: *mut c_void, _device_id: PCWSTR) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` points to a live `ComNotificationClient`.
        let obj = unsafe { &*this.cast::<ComNotificationClient>() };
        obj.change_epoch.fetch_add(1, Ordering::Release);
    }
    S_OK
}

/// `IMMNotificationClient::OnDefaultDeviceChanged` callback: atomically increments the change
/// generation when the target flow and role match.
unsafe extern "system" fn com_on_default_device_changed(
    this: *mut c_void,
    flow: EDataFlow,
    role: ERole,
    _default_device_id: PCWSTR,
) -> HRESULT {
    if !this.is_null() {
        // SAFETY: `this` points to a live `ComNotificationClient`.
        let obj = unsafe { &*this.cast::<ComNotificationClient>() };
        if flow == obj.target_flow && (role == eConsole || role == eMultimedia) {
            obj.change_epoch.fetch_add(1, Ordering::Release);
        }
    }
    S_OK
}

/// `IMMNotificationClient::OnPropertyValueChanged` callback.
unsafe extern "system" fn com_on_property_value_changed(
    _this: *mut c_void,
    _device_id: PCWSTR,
    _key: PROPERTYKEY,
) -> HRESULT {
    S_OK
}

/// Builds an `IMMNotificationClient` COM handle with an initial reference count of 1.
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
    // SAFETY: `ComNotificationClient` follows the standard COM ABI and its first field points to
    // the static `IMMNotificationClient_Vtbl`;
    // the initial reference count is 1, and ownership is handed over to the `IMMNotificationClient`
    // RAII handle.
    unsafe { IMMNotificationClient::from_raw(raw.cast()) }
}

/// COM MTA pairing guard of the dedicated listener thread: ensures every COM object is released
/// first, and `CoUninitialize` runs last on the same thread.
struct DedicatedMtaComGuard {
    owned: bool,
}

impl Drop for DedicatedMtaComGuard {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: paired strictly on the same thread with the
            // `CoInitializeEx(COINIT_MULTITHREADED)` at the start of this dedicated thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Windows WASAPI default audio endpoint hot switch listener:
/// internally a separate managed MTA thread exclusively holds the `IMMDeviceEnumerator` and the
/// callback lifetime, naturally satisfying `Send + Sync`
/// without polluting the calling thread's STA apartment; on drop it tells the thread to unregister
/// safely in the original MTA apartment and exit within a bound.
pub struct WasapiDefaultDeviceWatcher {
    change_epoch: Arc<AtomicU64>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiDefaultDeviceWatcher {
    /// Starts change listening for the Windows default render device (`eRender`, covering both
    /// loopback capture and viewer playback).
    pub fn new_render_watcher() -> Result<Self, AppError> {
        Self::new_for_flow(eRender, "nndesk-wasapi-watch")
    }

    /// Starts change listening for the Windows default capture device (`eCapture`, for sensing hot
    /// plugs of the controller's local microphone).
    pub fn new_capture_watcher() -> Result<Self, AppError> {
        Self::new_for_flow(eCapture, "nndesk-wasapi-mic")
    }

    /// Registers default device hot switch listening for the given audio flow on a separate MTA
    /// thread, keeping it thread-safe without polluting the caller's apartment.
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
            .map_err(|err| {
                AppError::Media(format!("Failed to start the WASAPI listener thread: {err}"))
            })?;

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
                    "Initializing the WASAPI default device listener thread timed out".to_owned(),
                ))
            }
        }
    }

    /// Returns the current cumulative default audio device change generation.
    pub fn epoch(&self) -> u64 {
        self.change_epoch.load(Ordering::Acquire)
    }

    /// Returns the shared generation atomic reference (for the capture/playback hot rebind state
    /// machines or tests to observe).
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

/// Main function of the separate managed MTA listener thread: registers and unregisters
/// `IMMNotificationClient` in strict pairs within a single MTA apartment.
fn run_dedicated_mta_watcher(
    target_flow: EDataFlow,
    change_epoch: Arc<AtomicU64>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    init_tx: crossbeam_channel::Sender<Result<(), AppError>>,
) {
    // SAFETY: a brand-new OS thread initializes the COM multithreaded apartment for the first time,
    // and `_com_guard` pairs it with `CoUninitialize` at the very end of this function.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let owned = com_hr == S_OK || com_hr == S_FALSE;
    if !owned {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "WASAPI listener thread CoInitializeEx(MTA) failed: {com_hr:?}"
        ))));
        return;
    }
    let _com_guard = DedicatedMtaComGuard { owned };

    let client = create_notification_client(target_flow, change_epoch);
    // SAFETY: creates the `MMDeviceEnumerator` and registers the callback on the current MTA
    // thread, then unregisters and releases them on the same thread.
    let enumerator = match unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    } {
        Ok(inst) => inst,
        Err(err) => {
            let _ = init_tx.send(Err(AppError::Media(format!(
                "CoCreateInstance(MMDeviceEnumerator) failed: {err}"
            ))));
            return;
        }
    };
    if let Err(err) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
        let _ = init_tx.send(Err(AppError::Media(format!(
            "RegisterEndpointNotificationCallback failed: {err}"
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

    // SAFETY: unregisters the callback on the same MTA thread that created and registered it, then
    // releases COM objects before exiting to trigger `CoUninitialize`.
    if let Err(err) = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) } {
        warn!("UnregisterEndpointNotificationCallback 返回异常：{err}");
    }
    drop(enumerator);
    drop(client);
}

/// Sends the stop signal to the managed WASAPI listener thread and wakes the `Condvar`.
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

/// Waits within a bound for the listener thread to exit, so extreme driver faults cannot block drop
/// forever.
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

/// Returns whether a given audio stream error text or HRESULT matches a WASAPI device failure
/// (`AUDCLNT_E_DEVICE_INVALIDATED` / `0x88890004`).
pub fn is_wasapi_device_invalidated_error(err_text: &str) -> bool {
    super::contains_ascii_case_insensitive(err_text, "88890004")
        || super::contains_ascii_case_insensitive(err_text, "audclnt_e_device_invalidated")
        || super::contains_ascii_case_insensitive(err_text, "device is no longer available")
        || super::contains_ascii_case_insensitive(err_text, "devicenotavailable")
        || super::contains_ascii_case_insensitive(err_text, "invalidated")
}
