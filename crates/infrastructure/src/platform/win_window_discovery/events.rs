//! 钩子线程只发失效通知，绝不在系统回调中查询目标进程。
//! @author kongweiguang

use super::platform_error;
use nndesk_application::{
    WindowCaptureError as Error, WindowLifecycleEvent as Event, WindowLifecycleSubscription,
};
use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WAIT_FAILED, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::*,
    },
};

const CALIBRATION: Duration = Duration::from_millis(500);
const FAST: Duration = Duration::from_millis(100);
const STOP_LIMIT: Duration = Duration::from_secs(2);
thread_local! { static DIRTY: Cell<bool> = const { Cell::new(false) }; }

/// OUTOFCONTEXT 固定在注册线程派发，线程局部标记可避免全局映射和重入锁。
unsafe extern "system" fn changed(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if !hwnd.is_invalid()
        && (event < EVENT_OBJECT_CREATE || (object == OBJID_WINDOW.0 && child == 0))
    {
        DIRTY.set(true);
    }
}

struct Hook(HWINEVENTHOOK);
impl Drop for Hook {
    /// 部分安装失败时也由安装线程撤销已注册的钩子。
    fn drop(&mut self) {
        if !unsafe { UnhookWinEvent(self.0) }.as_bool() {
            tracing::error!("撤销窗口事件钩子失败");
        }
    }
}

/// 先创建消息队列再发布线程号，避免立即关闭时 WM_QUIT 无处投递。
fn install() -> Result<Vec<Hook>, Error> {
    unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
    }
    [
        EVENT_OBJECT_CREATE,
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_HIDE,
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_NAMECHANGE,
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MINIMIZESTART,
        EVENT_SYSTEM_MINIMIZEEND,
    ]
    .into_iter()
    .map(|event| {
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                None,
                Some(changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.0.is_null() {
            Err(platform_error(std::io::Error::last_os_error()))
        } else {
            Ok(Hook(hook))
        }
    })
    .collect()
}

/// 事件风暴只提前一次截止时间，连续移动不能无限推迟刷新；队列满表示已有扫描待处理。
fn pump(notify: SyncSender<Event>, stopping: &AtomicBool) -> Result<(), Error> {
    let mut due = Instant::now() + CALIBRATION;
    let mut pending = false;
    let mut message = MSG::default();
    while !stopping.load(Ordering::Acquire) {
        let timeout = due.saturating_duration_since(Instant::now()).as_millis() as u32 + 1;
        if unsafe { MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
            == WAIT_FAILED
        {
            return Err(platform_error(std::io::Error::last_os_error()));
        }
        for _ in 0..64 {
            if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                break;
            }
            match message.message {
                WM_QUIT => return Ok(()),
                WM_APP => DIRTY.set(true),
                _ => unsafe {
                    DispatchMessageW(&message);
                },
            }
        }
        let now = Instant::now();
        if DIRTY.replace(false) {
            pending = true;
            due = due.min(now + FAST);
        }
        if now >= due {
            let event = if pending {
                Event::Changed
            } else {
                Event::Calibration
            };
            if let Err(mpsc::TrySendError::Disconnected(_)) = notify.try_send(event) {
                break;
            }
            due = now + CALIBRATION;
            pending = false;
        }
    }
    Ok(())
}

struct Subscription {
    id: u32,
    stopping: Arc<AtomicBool>,
    events: Receiver<Event>,
    thread: Option<JoinHandle<Result<(), Error>>>,
    done: Receiver<()>,
}

/// 启动握手失败即释放线程内守卫；完成信号只在所有钩子卸载后发送。
pub(super) fn subscribe() -> Result<Box<dyn WindowLifecycleSubscription>, Error> {
    let (ready, started) = mpsc::sync_channel(1);
    let (notify, events) = mpsc::sync_channel(1);
    let (finish, done) = mpsc::sync_channel(1);
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = stopping.clone();
    let worker = thread::Builder::new()
        .name("window-events".into())
        .spawn(move || {
            let hooks = install()?;
            ready
                .send(unsafe { GetCurrentThreadId() })
                .map_err(platform_error)?;
            let result = pump(notify, &stop);
            drop(hooks);
            if finish.send(()).is_err() {
                tracing::debug!("窗口订阅已释放");
            }
            result
        })
        .map_err(platform_error)?;
    let id = match started.recv_timeout(STOP_LIMIT) {
        Ok(id) => id,
        Err(error) => {
            stopping.store(true, Ordering::Release);
            if matches!(error, mpsc::RecvTimeoutError::Disconnected) {
                worker
                    .join()
                    .map_err(|_| platform_error("The window hook failed to start"))??;
            }
            return Err(platform_error(error));
        }
    };
    Ok(Box::new(Subscription {
        id,
        stopping,
        events,
        thread: Some(worker),
        done,
    }))
}

impl WindowLifecycleSubscription for Subscription {
    /// 区分静默期和意外退出，让宿主能重建订阅。
    fn recv_timeout(&self, timeout_ms: u32) -> Result<Option<Event>, Error> {
        match self
            .events
            .recv_timeout(Duration::from_millis(timeout_ms.into()))
        {
            Ok(event) => Ok(Some(event)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(error) => Err(platform_error(error)),
        }
    }

    /// 与系统回调共用去抖窗口，拒绝向已回收的线程号发送消息。
    fn request_rescan(&self) -> Result<(), Error> {
        if self.thread.as_ref().is_none_or(JoinHandle::is_finished) {
            return Err(Error::InvalidTarget);
        }
        unsafe { PostThreadMessageW(self.id, WM_APP, WPARAM(0), LPARAM(0)) }.map_err(platform_error)
    }

    /// 消息投递失败仍由校准截止时间唤醒并检查停止位，主线程只做有界等待。
    fn shutdown(&mut self) -> Result<(), Error> {
        let Some(worker) = &self.thread else {
            return Ok(());
        };
        self.stopping.store(true, Ordering::Release);
        if !worker.is_finished()
            && let Err(error) =
                unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) }
        {
            tracing::debug!(%error, "等待窗口钩子检查停止位");
        }
        if let Err(mpsc::RecvTimeoutError::Timeout) = self.done.recv_timeout(STOP_LIMIT) {
            return Err(platform_error(
                "Timed out waiting for the window hook to exit",
            ));
        }
        self.thread
            .take()
            .ok_or(Error::InvalidTarget)?
            .join()
            .map_err(|_| platform_error("The window event thread failed"))?
    }
}

impl Drop for Subscription {
    /// 即使调用方提前返回也执行相同的有界清理。
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::error!(%error, "窗口订阅关闭失败");
        }
    }
}
