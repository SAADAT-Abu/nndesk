//! 基于 `portable-pty` 的命名持久化终端会话池管理器（实现 `PersistentTerminalPort`）。
//!
//! 核心机制与死锁防护红线：
//! - 单个用户会话最多同时维护 **5 个命名持久化终端会话**（`MAX_PERSISTENT_TERMINAL_SESSIONS = 5`）；
//! - 重连附着（`attach_session`）导出 `1 MiB` 历史回放，并触发 **30ms 间隔两阶段 `resize(rows-1) -> resize(rows)`**，
//!   强制 `vim` / `htop` / `claude` 收到尺寸变更信号立即全屏重绘；
//! - 销毁会话严格遵守 **「1. 置退出位 -> 2. 关输入流 -> 3. 杀子进程并释放 MasterPty -> 4. 锁外 join 读取线程」** 顺序。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError,
    ports::terminal::{PersistentTerminalPort, TerminalOutputChunk},
};
use nndesk_domain::{
    MAX_PERSISTENT_TERMINAL_SESSIONS, TerminalSessionInfo, validate_terminal_dimensions,
};
use portable_pty::{ChildKiller, MasterPty, PtySize, native_pty_system};

pub use crate::platform::pty_reader::{PtyTeardownObserver, PtyTeardownPhase};
use crate::platform::{
    pty_buffer::{build_pty_command, resolve_shell_spec},
    pty_reader::{
        SharedPtyWriter, SharedSessionOutput, run_pty_reader_loop, spawn_child_exit_watcher,
        trigger_reattach_two_stage_resize,
    },
};

struct ManagedPtySession {
    info: TerminalSessionInfo,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    stdin_writer: SharedPtyWriter,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    shared_output: Arc<SharedSessionOutput>,
    closing: Arc<AtomicBool>,
    cancel_pair: Arc<(Mutex<bool>, Condvar)>,
    resize_epoch: Arc<AtomicU64>,
    wait_join: Option<JoinHandle<()>>,
    reader_join: Option<JoinHandle<()>>,
    redraw_joins: Vec<JoinHandle<()>>,
}

/// 命名持久化 PTY 终端会话池管理器。
#[derive(Clone)]
pub struct PersistentPtyManager {
    sessions: Arc<Mutex<BTreeMap<String, ManagedPtySession>>>,
    replay_capacity_bytes: usize,
    teardown_observer: Option<PtyTeardownObserver>,
}

impl Default for PersistentPtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PersistentPtyManager {
    /// 以默认 `1 MiB` 环形历史缓冲构造持久化终端会话管理器。
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
            replay_capacity_bytes: crate::platform::pty_buffer::PTY_REPLAY_RING_CAPACITY_BYTES,
            teardown_observer: None,
        }
    }

    /// 构造注入自定义回放缓冲大小与销毁顺序观测器的实例（供确定性回归测试使用）。
    pub fn with_config_and_observer(
        replay_capacity_bytes: usize,
        observer: PtyTeardownObserver,
    ) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
            replay_capacity_bytes: replay_capacity_bytes.max(64),
            teardown_observer: Some(observer),
        }
    }

    /// 事件驱动等待指定会话产出新输出块（由后台读取线程写入瞬间通过 `Condvar` 唤醒，零轮询锁争用）。
    pub fn wait_output(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Vec<TerminalOutputChunk>, AppError> {
        let shared = {
            let guard = self.sessions.lock().map_err(|_| {
                AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
            })?;
            let entry = guard.get(session_id).ok_or_else(|| {
                AppError::NotFound(format!("Terminal session {session_id} not found"))
            })?;
            Arc::clone(&entry.shared_output)
        };
        let mut buf = shared
            .inner
            .lock()
            .map_err(|_| AppError::Internal("The PTY output buffer lock is poisoned".to_owned()))?;
        if buf.pending_chunks.is_empty() && buf.alive {
            let (waited, _) = shared.notify.wait_timeout(buf, timeout).map_err(|_| {
                AppError::Internal("The PTY output condition variable wait is poisoned".to_owned())
            })?;
            buf = waited;
        }
        Ok(buf.pending_chunks.drain(..).collect())
    }

    fn record_phase(&self, session_id: &str, phase: PtyTeardownPhase) {
        if let Some(ref obs) = self.teardown_observer
            && let Ok(mut guard) = obs.lock()
        {
            guard.push((session_id.to_owned(), phase));
        }
    }

    /// 严格按「置退出位 -> 关输入流 -> 杀子进程释放 PTY -> 锁外 join 读取线程」无死锁销毁指定会话实例。
    fn teardown_session_entry(&self, session_id: &str, mut entry: ManagedPtySession) {
        // 第 1 步：置退出位并唤醒任何挂起等待线程
        entry.closing.store(true, Ordering::SeqCst);
        entry.shared_output.notify.notify_all();
        {
            let (lock, cvar) = &*entry.cancel_pair;
            if let Ok(mut cancelled) = lock.lock() {
                *cancelled = true;
                cvar.notify_all();
            }
        }
        self.record_phase(session_id, PtyTeardownPhase::SetClosingFlag);

        // 第 2 步：关闭标准输入流
        if let Ok(mut wg) = entry.stdin_writer.lock() {
            drop(wg.take());
        }
        self.record_phase(session_id, PtyTeardownPhase::CloseStdinStream);

        // 第 3 步：终止子进程并立即释放 MasterPty（关闭伪控制台管道使阻塞 read 立即返回 EOF）
        if let Ok(mut kg) = entry.killer.lock()
            && let Some(mut killer) = kg.take()
        {
            let _ = killer.kill();
        }
        if let Ok(mut master_guard) = entry.master.lock() {
            let _ = master_guard.take();
        }
        self.record_phase(session_id, PtyTeardownPhase::KillChildAndDropPty);

        // 第 4 步：锁外 join 子进程等待线程、重绘线程与后台读取线程
        for handle in entry.redraw_joins.drain(..) {
            let _ = handle.join();
        }
        if let Some(wait_h) = entry.wait_join.take() {
            let _ = wait_h.join();
        }
        if let Some(reader) = entry.reader_join.take() {
            let _ = reader.join();
        }
        self.record_phase(session_id, PtyTeardownPhase::JoinReaderThread);
    }
}

impl Drop for PersistentPtyManager {
    fn drop(&mut self) {
        if Arc::strong_count(&self.sessions) == 1 {
            let _ = self.kill_all_sessions();
        }
    }
}

impl PersistentTerminalPort for PersistentPtyManager {
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError> {
        let mut guard = self.sessions.lock().map_err(|_| {
            AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
        })?;
        let mut list = Vec::with_capacity(guard.len());
        for entry in guard.values_mut() {
            if let Ok(out_guard) = entry.shared_output.inner.lock() {
                entry.info.alive = out_guard.alive;
            }
            list.push(entry.info.clone());
        }
        Ok(list)
    }

    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, AppError> {
        let resolved_shell = resolve_shell_spec(shell.as_deref());
        let info = TerminalSessionInfo {
            session_id: session_id.trim().to_owned(),
            name: name.trim().to_owned(),
            shell: resolved_shell.display_name.clone(),
            rows,
            cols,
            created_at_unix_secs: Utc::now().timestamp(),
            alive: true,
        };
        info.validate().map_err(AppError::from)?;

        {
            let mut guard = self.sessions.lock().map_err(|_| {
                AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
            })?;
            if guard.contains_key(&info.session_id) {
                return Err(AppError::Conflict(format!(
                    "Terminal session {} already exists",
                    info.session_id
                )));
            }
            for existing in guard.values_mut() {
                if let Ok(og) = existing.shared_output.inner.lock() {
                    existing.info.alive = og.alive;
                }
            }
            let active_count = guard.values().filter(|s| s.info.alive).count();
            if active_count >= MAX_PERSISTENT_TERMINAL_SESSIONS
                || guard.len() >= MAX_PERSISTENT_TERMINAL_SESSIONS
            {
                return Err(AppError::InvalidState(format!(
                    "The number of persistent terminal sessions has reached the limit (at most {MAX_PERSISTENT_TERMINAL_SESSIONS}). Close idle terminal sessions first"
                )));
            }
        }

        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| {
                AppError::Internal(format!("Failed to create the pseudo-terminal PTY: {err}"))
            })?;

        let cmd = build_pty_command(&resolved_shell);

        let child = pair.slave.spawn_command(cmd).map_err(|err| {
            AppError::Internal(format!(
                "Failed to start the terminal shell `{}`: {err}",
                resolved_shell.program
            ))
        })?;
        drop(pair.slave);
        let killer = child.clone_killer();

        let reader = pair.master.try_clone_reader().map_err(|err| {
            AppError::Internal(format!("Failed to clone the PTY output stream: {err}"))
        })?;
        let writer = pair.master.take_writer().map_err(|err| {
            AppError::Internal(format!("Failed to get the PTY input stream: {err}"))
        })?;

        let master_arc = Arc::new(Mutex::new(Some(pair.master)));
        let stdin_writer: SharedPtyWriter = Arc::new(Mutex::new(Some(writer)));
        let shared_output = SharedSessionOutput::new(self.replay_capacity_bytes);
        let closing = Arc::new(AtomicBool::new(false));
        let cancel_pair = Arc::new((Mutex::new(false), Condvar::new()));

        let wait_join = spawn_child_exit_watcher(
            &info.session_id,
            child,
            Arc::clone(&master_arc),
            Arc::clone(&stdin_writer),
            Arc::clone(&shared_output),
            Arc::clone(&cancel_pair),
            Arc::clone(&closing),
        );

        let reader_output = Arc::clone(&shared_output);
        let reader_writer = Arc::clone(&stdin_writer);
        let reader_closing = Arc::clone(&closing);
        let sid_for_reader = info.session_id.clone();

        let reader_join = thread::Builder::new()
            .name(format!("nndesk-pty-read-{}", info.session_id))
            .spawn(move || {
                run_pty_reader_loop(
                    sid_for_reader,
                    reader,
                    reader_writer,
                    reader_output,
                    reader_closing,
                );
            })
            .map_err(|err| {
                AppError::Internal(format!("Failed to start the PTY reader thread: {err}"))
            })?;

        shared_output.wait_conhost_ready(Duration::from_millis(500));

        let managed = ManagedPtySession {
            info: info.clone(),
            master: master_arc,
            stdin_writer,
            killer: Mutex::new(Some(killer)),
            shared_output,
            closing,
            cancel_pair,
            resize_epoch: Arc::new(AtomicU64::new(0)),
            wait_join,
            reader_join: Some(reader_join),
            redraw_joins: Vec::new(),
        };

        let mut guard = self.sessions.lock().map_err(|_| {
            AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
        })?;
        if guard.len() >= MAX_PERSISTENT_TERMINAL_SESSIONS {
            drop(guard);
            self.teardown_session_entry(&info.session_id, managed);
            return Err(AppError::InvalidState(format!(
                "Persistent terminal sessions reached the concurrency limit of {MAX_PERSISTENT_TERMINAL_SESSIONS}"
            )));
        }
        guard.insert(info.session_id.clone(), managed);
        Ok(info)
    }

    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError> {
        validate_terminal_dimensions(rows, cols).map_err(AppError::from)?;
        let mut guard = self.sessions.lock().map_err(|_| {
            AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
        })?;
        let entry = guard.get_mut(session_id).ok_or_else(|| {
            AppError::NotFound(format!("Terminal session {session_id} not found"))
        })?;

        let (replay_bytes, alive) = {
            let mut out = entry.shared_output.inner.lock().map_err(|_| {
                AppError::Internal("The PTY output buffer lock is poisoned".to_owned())
            })?;
            let snapshot = out.replay_ring.snapshot();
            out.pending_chunks
                .retain(|chunk| matches!(chunk, TerminalOutputChunk::Exited { .. }));
            (snapshot, out.alive)
        };
        entry.info.alive = alive;
        entry.info.rows = rows;
        entry.info.cols = cols;
        let updated_info = entry.info.clone();

        if alive {
            entry.redraw_joins.retain(|h| !h.is_finished());
            if let Some(handle) = trigger_reattach_two_stage_resize(
                &entry.master,
                &entry.cancel_pair,
                &entry.closing,
                &entry.resize_epoch,
                rows,
                cols,
            ) {
                entry.redraw_joins.push(handle);
            }
        }
        Ok((updated_info, replay_bytes))
    }

    fn rename_session(&self, session_id: &str, new_name: String) -> Result<(), AppError> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(AppError::InvalidState(
                "The terminal session name cannot be empty".to_owned(),
            ));
        }
        let mut guard = self.sessions.lock().map_err(|_| {
            AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
        })?;
        let entry = guard.get_mut(session_id).ok_or_else(|| {
            AppError::NotFound(format!("Terminal session {session_id} not found"))
        })?;
        entry.info.name = trimmed.to_owned();
        Ok(())
    }

    fn write_stdin(&self, session_id: &str, data: &[u8]) -> Result<(), AppError> {
        if data.is_empty() {
            return Ok(());
        }
        let writer_arc = {
            let guard = self.sessions.lock().map_err(|_| {
                AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
            })?;
            let entry = guard.get(session_id).ok_or_else(|| {
                AppError::NotFound(format!("Terminal session {session_id} not found"))
            })?;
            Arc::clone(&entry.stdin_writer)
        };
        let mut wg = writer_arc
            .lock()
            .map_err(|_| AppError::Internal("The PTY input stream lock is poisoned".to_owned()))?;
        let writer = wg.as_mut().ok_or_else(|| {
            AppError::InvalidState(format!(
                "The input stream of terminal session {session_id} is closed"
            ))
        })?;
        writer
            .write_all(data)
            .and_then(|()| writer.flush())
            .map_err(|err| {
                AppError::Internal(format!(
                    "Failed to write to terminal session {session_id}: {err}"
                ))
            })
    }

    fn resize_session(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), AppError> {
        validate_terminal_dimensions(rows, cols).map_err(AppError::from)?;
        let mut guard = self.sessions.lock().map_err(|_| {
            AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
        })?;
        let entry = guard.get_mut(session_id).ok_or_else(|| {
            AppError::NotFound(format!("Terminal session {session_id} not found"))
        })?;
        entry.resize_epoch.fetch_add(1, Ordering::SeqCst);
        if let Ok(mg) = entry.master.lock()
            && let Some(ref master) = *mg
        {
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|err| AppError::Internal(format!("Failed to resize the PTY: {err}")))?;
        }
        entry.info.rows = rows;
        entry.info.cols = cols;
        Ok(())
    }

    fn drain_output(&self, session_id: &str) -> Result<Vec<TerminalOutputChunk>, AppError> {
        let mut guard = self.sessions.lock().map_err(|_| {
            AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
        })?;
        let entry = guard.get_mut(session_id).ok_or_else(|| {
            AppError::NotFound(format!("Terminal session {session_id} not found"))
        })?;
        let mut out =
            entry.shared_output.inner.lock().map_err(|_| {
                AppError::Internal("The PTY output buffer lock is poisoned".to_owned())
            })?;
        entry.info.alive = out.alive;
        Ok(out.pending_chunks.drain(..).collect())
    }

    fn kill_session(&self, session_id: &str) -> Result<(), AppError> {
        let removed = {
            let mut guard = self.sessions.lock().map_err(|_| {
                AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
            })?;
            guard.remove(session_id)
        };
        let Some(entry) = removed else {
            return Err(AppError::NotFound(format!(
                "Terminal session {session_id} not found"
            )));
        };
        self.teardown_session_entry(session_id, entry);
        Ok(())
    }

    fn kill_all_sessions(&self) -> Result<(), AppError> {
        let drained: Vec<(String, ManagedPtySession)> = {
            let mut guard = self.sessions.lock().map_err(|_| {
                AppError::Internal("The persistent PTY session lock is poisoned".to_owned())
            })?;
            std::mem::take(&mut *guard).into_iter().collect()
        };
        for (sid, entry) in drained {
            self.teardown_session_entry(&sid, entry);
        }
        Ok(())
    }
}
