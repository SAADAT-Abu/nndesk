//! Dedicated long-lived single-thread clipboard worker: the only driver instance lives on the same
//! thread, and reads, writes and privacy probes run serially.
//!
//! Root-cause point: the Linux X11/Wayland selection owner must be held by the same long-lived
//! instance,
//! and the Windows clipboard handle must be accessed on the same thread attached to the active
//! input desktop, so every command is delivered through a channel to a single background thread.
//!
//! @author kongweiguang

use std::{
    sync::{Mutex, mpsc},
    thread::{self, JoinHandle},
};

use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::clipboard_files::{ClipboardBackend, SingleThreadClipboardDriver},
};

enum WorkerCommand {
    Read {
        reply: mpsc::Sender<Result<Option<ClipboardPayload>, InfraError>>,
    },
    Write {
        payload: ClipboardPayload,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    ProbePrivacy {
        reply: mpsc::Sender<Result<bool, InfraError>>,
    },
    Shutdown,
}

struct WorkerHandle {
    tx: Option<mpsc::Sender<WorkerCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// Sends the shutdown instruction and waits for the background thread to exit, so the driver is
    /// dropped on its own thread.
    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

type DriverFactory<D> = Box<dyn FnMut() -> Result<D, InfraError> + Send + 'static>;
type WorkerStarter = Box<dyn FnOnce() -> Result<WorkerHandle, InfraError> + Send>;

/// Generic long-lived single-thread clipboard backend.
pub struct PersistentClipboardWorkerBackend {
    state: Mutex<WorkerSlot>,
}

enum WorkerSlot {
    Uninitialized(Option<WorkerStarter>),
    Running(WorkerHandle),
    Stopped,
}

impl PersistentClipboardWorkerBackend {
    /// Builds a lazy persistent background worker backend with a custom single-thread driver
    /// factory (the thread and driver start only on the first read or write).
    pub fn from_factory<D, F>(factory: F) -> Self
    where
        D: SingleThreadClipboardDriver + 'static,
        F: FnMut() -> Result<D, InfraError> + Send + 'static,
    {
        let starter: WorkerStarter = Box::new(move || {
            let boxed_factory: DriverFactory<D> = Box::new(factory);
            spawn_clipboard_worker_thread(boxed_factory)
        });
        Self {
            state: Mutex::new(WorkerSlot::Uninitialized(Some(starter))),
        }
    }

    /// Probes the privacy exemption marker on the dedicated thread; when the thread is unavailable
    /// it is conservatively treated as "marked", better to miss a sync than to leak.
    pub fn probe_privacy_marked(&self) -> bool {
        self.dispatch(|reply| WorkerCommand::ProbePrivacy { reply })
            .unwrap_or(true)
    }

    /// Lazily starts the background thread and waits synchronously for the result of one command.
    fn dispatch<T>(
        &self,
        build_command: impl FnOnce(mpsc::Sender<Result<T, InfraError>>) -> WorkerCommand,
    ) -> Result<T, InfraError> {
        let tx = {
            let mut slot = self.state.lock().map_err(|_| InfraError::Clipboard {
                reason: "The clipboard background thread state lock is poisoned".to_owned(),
            })?;
            match &mut *slot {
                WorkerSlot::Uninitialized(starter_opt) => {
                    let starter = starter_opt.take().ok_or_else(|| InfraError::Clipboard {
                        reason: "The clipboard background thread init factory is no longer valid"
                            .to_owned(),
                    })?;
                    let handle = starter()?;
                    let sender = handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "The clipboard background thread channel is not ready".to_owned(),
                    })?;
                    *slot = WorkerSlot::Running(handle);
                    sender
                }
                WorkerSlot::Running(handle) => {
                    handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "The clipboard background thread is closed".to_owned(),
                    })?
                }
                WorkerSlot::Stopped => {
                    return Err(InfraError::Clipboard {
                        reason:
                            "The clipboard background thread has stopped; new requests are refused"
                                .to_owned(),
                    });
                }
            }
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(build_command(reply_tx))
            .map_err(|_| InfraError::Clipboard {
                reason: "The clipboard background worker thread exited unexpectedly".to_owned(),
            })?;
        reply_rx.recv().map_err(|_| InfraError::Clipboard {
            reason: "Failed to wait for the clipboard background worker thread response".to_owned(),
        })?
    }
}

impl ClipboardBackend for PersistentClipboardWorkerBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.dispatch(|reply| WorkerCommand::Read { reply })
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let cloned = payload.clone();
        self.dispatch(|reply| WorkerCommand::Write {
            payload: cloned,
            reply,
        })
    }

    fn is_privacy_marked(&self) -> bool {
        self.probe_privacy_marked()
    }
}

impl Drop for PersistentClipboardWorkerBackend {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.lock()
            && let WorkerSlot::Running(mut handle) =
                std::mem::replace(&mut *slot, WorkerSlot::Stopped)
        {
            handle.shutdown();
        }
    }
}

/// Starts the named background thread: the driver is lazily created, reused and finally dropped
/// inside the thread.
fn spawn_clipboard_worker_thread<D>(
    mut factory: DriverFactory<D>,
) -> Result<WorkerHandle, InfraError>
where
    D: SingleThreadClipboardDriver + 'static,
{
    let (tx, rx) = mpsc::channel::<WorkerCommand>();
    let thread = thread::Builder::new()
        .name("nndesk-clipboard-worker".to_owned())
        .spawn(move || {
            let mut driver: Option<D> = None;
            while let Ok(command) = rx.recv() {
                match command {
                    WorkerCommand::Read { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).and_then(|d| d.read());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Write { payload, reply } => {
                        let result = ensure_driver(&mut driver, &mut factory)
                            .and_then(|d| d.write(&payload));
                        let _ = reply.send(result);
                    }
                    WorkerCommand::ProbePrivacy { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).map(|d| d.is_privacy_marked());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Shutdown => break,
                }
            }
            drop(driver);
        })
        .map_err(|err| InfraError::Clipboard {
            reason: format!("Failed to start the dedicated clipboard background thread: {err}"),
        })?;
    Ok(WorkerHandle {
        tx: Some(tx),
        thread: Some(thread),
    })
}

/// Makes sure the driver instance exists in the thread (a failure retries creation on the next
/// command).
fn ensure_driver<'a, D>(
    slot: &'a mut Option<D>,
    factory: &mut DriverFactory<D>,
) -> Result<&'a mut D, InfraError> {
    if slot.is_none() {
        *slot = Some(factory()?);
    }
    slot.as_mut().ok_or_else(|| InfraError::Clipboard {
        reason: "The clipboard driver instance is unavailable".to_owned(),
    })
}
