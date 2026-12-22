//! Free-threaded frame pool for a single HWND, passing ready notifications only through a bounded
//! channel.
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
    /// Moving across threads is forbidden, ensuring a paired exit on the initializing thread after
    /// the last WinRT reference is released.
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
    /// Verifies the instance again right next to the binding point; secondary windows the system
    /// attaches automatically are disabled, and popups are composited only from the allowlist.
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

    /// Closing is terminal, and frame notifications already queued must not override it.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// The pool is only reconfigured in place after the frame is returned; the first frame after a
    /// size switch may have been truncated by the old surface and must be discarded.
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
    /// Cancels the callback before closing the frame producer, and no single failure may skip the
    /// remaining cleanup.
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
