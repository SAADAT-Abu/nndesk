//! 单 HWND 自由线程帧池，只用有界通道传递就绪通知。
//! @author kongweiguang

use super::{Device, WgcGpuFrame, hwnd};
use nndesk_application::{
    WindowCaptureOutcome as Outcome, WindowDiscoveryPort, WindowInstanceToken,
};
use std::{
    marker::PhantomData,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{Capture::*, DirectX::DirectXPixelFormat, SizeInt32},
    Win32::{
        Foundation::{E_ACCESSDENIED, E_FAIL, E_POINTER},
        Graphics::Direct3D11::ID3D11Device,
        System::WinRT::{
            Graphics::Capture::IGraphicsCaptureItemInterop, RO_INIT_MULTITHREADED, RoInitialize,
            RoUninitialize,
        },
    },
    core::{Interface, Result, factory},
};

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
struct Apartment(PhantomData<Rc<()>>);

impl Drop for Apartment {
    /// 禁止跨线程移动，保证最后一个 WinRT 引用释放后在初始化线程配对退出。
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

pub(super) struct Session {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    closed_cookie: i64,
    frame_cookie: i64,
    closed: Arc<AtomicBool>,
    ready: mpsc::Receiver<()>,
    pub device: Device,
    pub size: SizeInt32,
    _apartment: Apartment,
}

impl Session {
    /// 紧邻绑定点再次验证实例；禁用系统自动附带的次窗，弹窗只由白名单合成。
    pub fn open(
        discovery: &dyn WindowDiscoveryPort,
        token: &WindowInstanceToken,
        shared: Option<&ID3D11Device>,
    ) -> Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        let apartment = Apartment(PhantomData);
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(E_FAIL.into());
        }
        let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()?;
        if !discovery.validate(token) {
            return Err(E_ACCESSDENIED.into());
        }
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd(token))? };
        let size = item.Size()?;
        let device = Device::new(shared, size)?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&device.runtime, FORMAT, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        if session.cast::<IGraphicsCaptureSession6>().is_ok() {
            session.SetIncludeSecondaryWindows(false)?;
        }
        if session.cast::<IGraphicsCaptureSession3>().is_ok()
            && let Err(error) = session.SetIsBorderRequired(false)
        {
            tracing::debug!(%error, "系统保留窗口采集边框");
        }
        let (signal, ready) = mpsc::sync_channel(2);
        let wake = signal.clone();
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let closed_cookie = item.Closed(&TypedEventHandler::new(move |_, _| {
            flag.store(true, Ordering::Release);
            let _ = wake.try_send(());
            Ok(())
        }))?;
        let frame_cookie = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let _ = signal.try_send(());
            Ok(())
        }))?;
        let active = Self {
            item,
            pool,
            session,
            closed_cookie,
            frame_cookie,
            closed,
            ready,
            device,
            size,
            _apartment: apartment,
        };
        if !discovery.validate(token) || active.closed() {
            return Err(E_ACCESSDENIED.into());
        }
        active.session.StartCapture()?;
        Ok(active)
    }

    /// 关闭是终态，不能让已入队的帧通知覆盖它。
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// 只在帧归还后原地重配池；尺寸切换的首帧可能已被旧表面截断，必须丢弃。
    pub fn next(
        &mut self,
        discovery: &dyn WindowDiscoveryPort,
        token: &WindowInstanceToken,
        timeout_ms: u32,
    ) -> Result<Outcome<WgcGpuFrame>> {
        if self.closed() {
            return Ok(Outcome::WindowClosed);
        }
        let signal = self
            .ready
            .recv_timeout(Duration::from_millis(timeout_ms.into()));
        if self.closed() || !discovery.validate(token) {
            return Ok(Outcome::WindowClosed);
        }
        match signal {
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(Outcome::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(Outcome::NeedsRecreate),
            Ok(()) => {}
        }
        let frame = match self.pool.TryGetNextFrame() {
            Err(error) if error.code() == E_POINTER => return Ok(Outcome::Timeout),
            result => result?,
        };
        let size = frame.ContentSize()?;
        if size != self.size {
            frame.Close()?;
            drop(frame);
            if size.Width <= 0 || size.Height <= 0 {
                return Ok(Outcome::Timeout);
            }
            if !discovery.validate(token) || self.closed() {
                return Ok(Outcome::WindowClosed);
            }
            self.device.resize(size)?;
            self.pool.Recreate(&self.device.runtime, FORMAT, 2, size)?;
            self.size = size;
            return Ok(Outcome::Timeout);
        }
        let copy = self.device.copy(&frame, size);
        frame.Close()?;
        Ok(copy?.map_or(Outcome::Timeout, Outcome::Frame))
    }
}

impl Drop for Session {
    /// 先取消回调再关闭帧生产者，任何单项失败都不能跳过余下的清理。
    fn drop(&mut self) {
        for result in [
            self.pool.RemoveFrameArrived(self.frame_cookie),
            self.item.RemoveClosed(self.closed_cookie),
            self.session.Close(),
            self.pool.Close(),
        ] {
            if let Err(error) = result {
                tracing::debug!(%error, "关闭 WGC 会话资源失败");
            }
        }
    }
}
