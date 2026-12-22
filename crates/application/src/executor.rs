//! Shared async task executor and bounded shutdown deadline (`ShutdownDeadline`), fully isolating
//! the UI from the concrete runtime and preventing zombie tasks.
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::task::JoinHandle;

use crate::error::AppError;

/// Globally shared absolute shutdown deadline; every subsystem (capture, encode, decode, Iroh
/// connections, virtual display restore) shares one budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShutdownDeadline {
    deadline: Instant,
}

impl ShutdownDeadline {
    /// Builds an absolute deadline from now plus the given budget.
    pub fn from_timeout(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
        }
    }

    /// Builds a deadline from an existing absolute instant, for passing one budget across
    /// subsystems.
    pub fn at(deadline: Instant) -> Self {
        Self { deadline }
    }

    /// Returns the underlying absolute `Instant`, to pass directly as the `deadline` argument of
    /// port methods.
    pub fn as_instant(&self) -> Instant {
        self.deadline
    }

    /// Returns the time remaining until the deadline, saturating to zero once expired.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Returns whether the deadline has been reached or passed.
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Returns the earlier of this deadline and another, so downstream code cannot extend the
    /// shutdown limit on its own.
    pub fn earlier(self, other: Self) -> Self {
        Self {
            deadline: self.deadline.min(other.deadline),
        }
    }
}

/// Boxed async task future type, keeping `ApplicationTaskExecutor` object-safe.
pub type BoxedTaskFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Lightweight control handle for a dispatched background task, supporting immediate cancellation
/// and status queries.
#[derive(Clone)]
pub struct TaskHandle {
    id: u64,
    name: Arc<str>,
    abort_fn: Arc<dyn Fn() + Send + Sync>,
    is_finished_fn: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl TaskHandle {
    /// Returns the task's unique ID.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the task's diagnostic name, for pinpointing stuck tasks when shutdown times out.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Cancels the task.
    pub fn abort(&self) {
        (self.abort_fn)();
    }

    /// Returns whether the task has finished.
    pub fn is_finished(&self) -> bool {
        (self.is_finished_fn)()
    }
}

/// Shared application-layer task executor abstraction: the UI layer only depends on this trait to
/// dispatch background use cases and must never depend on `tokio` directly.
#[async_trait::async_trait]
pub trait ApplicationTaskExecutor: Send + Sync {
    /// Dispatches a named async task on the shared background runtime and returns a cancellable
    /// handle.
    fn spawn_boxed(&self, name: &'static str, future: BoxedTaskFuture) -> TaskHandle;

    /// Runs CPU-heavy or synchronous platform operations on the blocking thread pool, so async I/O
    /// threads are not starved.
    fn spawn_blocking_boxed(
        &self,
        name: &'static str,
        work: Box<dyn FnOnce() + Send + 'static>,
    ) -> TaskHandle;

    /// Returns the number of managed tasks not yet finished, for diagnostics and asserting no task
    /// leaks in tests.
    fn active_task_count(&self) -> usize;

    /// Waits gracefully up to the shared absolute deadline and forcibly cancels stuck tasks,
    /// guaranteeing zero zombie threads on exit.
    async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError>;
}

struct TrackedTask {
    id: u64,
    name: &'static str,
    handle: JoinHandle<()>,
}

/// Production shared executor based on `tokio::runtime::Handle`, tracking every managed task and
/// enforcing a bounded shutdown.
pub struct TokioTaskExecutor {
    runtime: tokio::runtime::Handle,
    next_id: AtomicU64,
    tasks: Mutex<Vec<TrackedTask>>,
}

impl TokioTaskExecutor {
    /// Binds the Tokio runtime handle passed in by the caller (owned by the `nndesk-desktop` /
    /// `nndesk-host` composition roots).
    pub fn new(runtime: tokio::runtime::Handle) -> Self {
        Self {
            runtime,
            next_id: AtomicU64::new(1),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// Cleans up handles of finished tasks, so the tracking list does not grow linearly over the
    /// life of a long-running process.
    fn prune_finished(tasks: &mut Vec<TrackedTask>) {
        tasks.retain(|entry| !entry.handle.is_finished());
    }

    /// Registers a `JoinHandle` in the managed table and builds a cancellable `TaskHandle`.
    fn register(&self, name: &'static str, handle: JoinHandle<()>) -> TaskHandle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let abort_handle = handle.abort_handle();
        let abort_for_fn = abort_handle.clone();
        let finished_for_fn = abort_handle;

        let mut guard = self.tasks.lock().expect("task registry mutex poisoned");
        Self::prune_finished(&mut guard);
        guard.push(TrackedTask { id, name, handle });

        TaskHandle {
            id,
            name: Arc::from(name),
            abort_fn: Arc::new(move || abort_for_fn.abort()),
            is_finished_fn: Arc::new(move || finished_for_fn.is_finished()),
        }
    }
}

#[async_trait::async_trait]
impl ApplicationTaskExecutor for TokioTaskExecutor {
    fn spawn_boxed(&self, name: &'static str, future: BoxedTaskFuture) -> TaskHandle {
        let handle = self.runtime.spawn(future);
        self.register(name, handle)
    }

    fn spawn_blocking_boxed(
        &self,
        name: &'static str,
        work: Box<dyn FnOnce() + Send + 'static>,
    ) -> TaskHandle {
        let handle = self.runtime.spawn_blocking(work);
        self.register(name, handle)
    }

    fn active_task_count(&self) -> usize {
        let mut guard = self.tasks.lock().expect("task registry mutex poisoned");
        Self::prune_finished(&mut guard);
        guard.len()
    }

    async fn shutdown(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let pending = {
            let mut guard = self.tasks.lock().expect("task registry mutex poisoned");
            Self::prune_finished(&mut guard);
            std::mem::take(&mut *guard)
        };
        if pending.is_empty() {
            return Ok(());
        }

        // First signals cooperative cancellation to every in-flight task, then waits for all of
        // them to exit within the shared deadline.
        for task in &pending {
            task.handle.abort();
        }

        let mut timed_out = Vec::new();
        for task in pending {
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                if !task.handle.is_finished() {
                    timed_out.push(format!("{}#{}", task.name, task.id));
                }
                continue;
            }
            match tokio::time::timeout(remaining, task.handle).await {
                Ok(_) => {}
                Err(_) => timed_out.push(format!("{}#{}", task.name, task.id)),
            }
        }

        if timed_out.is_empty() {
            Ok(())
        } else {
            Err(AppError::Timeout(format!(
                "The following managed tasks did not exit before the shutdown deadline: {}",
                timed_out.join(", ")
            )))
        }
    }
}
