//! 持久化 PTY 后台读取循环、Windows ConPTY `\x1b[6n` 跨块握手代答、子进程退出监听与两阶段重绘实现。
//!
//! 根因治本说明：
//! - 使用 `Utf8ChunkAccumulator` + `ConhostHandshakeFilter` 两级流式状态机，保证无论底层 `read()` 在何处切分
//!   3 字节中文、4 字节 Emoji 或 `\x1b[?9001h` / `\x1b[6n` 控制序列，均零 `U+FFFD` 乱码且 100% 准确回写 `\x1b[1;1R`；
//! - 针对 Windows ConPTY 在子进程 `exit` 后仍因 `HPCON` 未释放而阻塞 `ReadFile` 的内核特性，通过零轮询阻塞 `child.wait()`
//!   监听真实 `ExitStatus::exit_code()` 并释放 `MasterPty` 闭合伪控制台管道，使远端终端自然退出瞬间准确上报真实退出码。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nndesk_application::ports::terminal::TerminalOutputChunk;
use portable_pty::{Child, MasterPty, PtySize};

use crate::platform::pty_buffer::{
    ConhostHandshakeFilter, PTY_REATTACH_REDRAW_DELAY, PtyReplayRingBuffer, Utf8ChunkAccumulator,
};

/// 终端会话销毁阶段审计枚举，供集成测试精确断言 4 步无死锁销毁顺序。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PtyTeardownPhase {
    /// 第 1 步：原子置位 `closing = true` 并唤醒挂起的重绘与输出等待线程。
    SetClosingFlag,
    /// 第 2 步：关闭并释放标准输入写端句柄（`drop(stdin_writer)`）。
    CloseStdinStream,
    /// 第 3 步：终止子进程并释放 `MasterPty`（触发 ConPTY `ClosePseudoConsole` 唤醒阻塞读取）。
    KillChildAndDropPty,
    /// 第 4 步：在释放会话表锁后 `join` 回收后台读取线程。
    JoinReaderThread,
}

/// 销毁阶段审计轨迹共享队列类型别名。
pub type PtyTeardownObserver = Arc<Mutex<Vec<(String, PtyTeardownPhase)>>>;

/// PTY 输入写端跨线程共享锁类型别名。
pub(crate) type SharedPtyWriter = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

/// 单个会话在读取线程、子进程退出监视器与控制路径间共享的输出状态与条件变量。
pub(crate) struct SharedSessionOutput {
    pub(crate) inner: Mutex<SharedSessionBuffer>,
    pub(crate) notify: Condvar,
    pub(crate) conhost_ready: AtomicBool,
}

pub(crate) struct SharedSessionBuffer {
    pub(crate) replay_ring: PtyReplayRingBuffer,
    pub(crate) pending_chunks: VecDeque<TerminalOutputChunk>,
    pub(crate) natural_exit_code: Option<i32>,
    pub(crate) alive: bool,
}

impl SharedSessionOutput {
    /// 构造指定历史回放容量的共享输出状态。
    pub(crate) fn new(replay_capacity_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SharedSessionBuffer {
                replay_ring: PtyReplayRingBuffer::new(replay_capacity_bytes),
                pending_chunks: VecDeque::new(),
                natural_exit_code: None,
                alive: true,
            }),
            notify: Condvar::new(),
            conhost_ready: AtomicBool::new(!cfg!(windows)),
        })
    }

    /// 在 Windows 上有界等待 `conhost.exe` 完成初始 `\x1b[6n -> \x1b[1;1R` 光标位置握手，防止首条 `write_stdin` 被吞。
    pub(crate) fn wait_conhost_ready(&self, timeout: Duration) {
        if self.conhost_ready.load(Ordering::Acquire) {
            return;
        }
        let deadline = Instant::now() + timeout;
        if let Ok(mut guard) = self.inner.lock() {
            while !self.conhost_ready.load(Ordering::Acquire) && guard.alive {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match self.notify.wait_timeout(guard, rem) {
                    Ok((next_g, _)) => guard = next_g,
                    Err(_) => break,
                }
            }
        }
    }
}

/// 阻塞等待子进程退出的零轮询监视器：捕获真实 `exit_code`，并在自然退出时释放 `MasterPty`（触发 Windows `ClosePseudoConsole` 使读取线程收到 EOF）。
pub(crate) fn spawn_child_exit_watcher(
    session_id: &str,
    mut child: Box<dyn Child + Send + Sync>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    stdin_writer: SharedPtyWriter,
    shared_output: Arc<SharedSessionOutput>,
    cancel_pair: Arc<(Mutex<bool>, Condvar)>,
    closing: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("nndesk-pty-wait-{session_id}"))
        .spawn(move || {
            let code = child
                .wait()
                .map(|status| i32::try_from(status.exit_code()).unwrap_or(1))
                .unwrap_or(0);
            if let Ok(mut g) = shared_output.inner.lock() {
                g.natural_exit_code = Some(code);
                shared_output.notify.notify_all();
            }
            if closing.load(Ordering::SeqCst) {
                return;
            }
            // 给 ConPTY 最多 25ms 排空子进程退出前最后刷出的字节，若会话正在主动关闭则立即被 Condvar 唤醒。
            let (lock, cvar) = &*cancel_pair;
            if let Ok(g) = lock.lock()
                && !*g
            {
                let _ = cvar.wait_timeout(g, Duration::from_millis(25));
            }
            if closing.load(Ordering::SeqCst) {
                return;
            }
            if let Ok(mut wg) = stdin_writer.lock() {
                let _ = wg.take();
            }
            if let Ok(mut mg) = master.lock() {
                let _ = mg.take();
            }
        })
        .ok()
}

/// 执行重连附着时的两阶段 `30ms` 间隔 `resize(rows-1) -> resize(rows)` 全屏重绘唤醒。
pub(crate) fn trigger_reattach_two_stage_resize(
    master: &Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    cancel_pair: &Arc<(Mutex<bool>, Condvar)>,
    closing: &Arc<AtomicBool>,
    resize_epoch: &Arc<AtomicU64>,
    rows: u16,
    cols: u16,
) -> Option<JoinHandle<()>> {
    let bounce_rows = if rows > 1 { rows - 1 } else { 2 };
    let epoch = resize_epoch.fetch_add(1, Ordering::SeqCst) + 1;
    if let Ok(master_guard) = master.lock()
        && let Some(ref m) = *master_guard
    {
        let _ = m.resize(PtySize {
            rows: bounce_rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    let master_arc = Arc::clone(master);
    let cancel_arc = Arc::clone(cancel_pair);
    let closing_arc = Arc::clone(closing);
    let epoch_arc = Arc::clone(resize_epoch);
    thread::Builder::new()
        .name("nndesk-pty-redraw".to_owned())
        .spawn(move || {
            let (lock, cvar) = &*cancel_arc;
            if let Ok(g) = lock.lock() {
                if *g {
                    return;
                }
                let _ = cvar.wait_timeout(g, PTY_REATTACH_REDRAW_DELAY);
            }
            if closing_arc.load(Ordering::SeqCst) || epoch_arc.load(Ordering::SeqCst) != epoch {
                return;
            }
            if let Ok(mg) = master_arc.lock()
                && let Some(ref m) = *mg
            {
                let _ = m.resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
        })
        .ok()
}

/// 后台 PTY 读取主循环：处理跨块 UTF-8 与 ConPTY DSR 握手，采集真实退出码，并双写环形历史与实时增量队列。
pub(crate) fn run_pty_reader_loop(
    session_id: String,
    mut reader: Box<dyn Read + Send>,
    stdin_writer: SharedPtyWriter,
    shared_output: Arc<SharedSessionOutput>,
    closing: Arc<AtomicBool>,
) {
    const MAX_PENDING_CHUNKS: usize = 4096;
    let mut raw_buf = [0u8; 8192];
    let mut utf8_acc = Utf8ChunkAccumulator::new();
    let mut conhost_filter = ConhostHandshakeFilter::new();
    let mut exit_reason: Option<String> = None;

    loop {
        match reader.read(&mut raw_buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut valid = utf8_acc.push_chunk(&raw_buf[..n]);
                if cfg!(windows) {
                    let outcome = conhost_filter.filter_chunk(&valid);
                    if outcome.need_dsr_reply
                        && let Ok(mut wg) = stdin_writer.lock()
                        && let Some(ref mut w) = *wg
                    {
                        let _ = w.write_all(b"\x1b[1;1R");
                        let _ = w.flush();
                    }
                    if outcome.is_conhost_ready
                        && !shared_output.conhost_ready.swap(true, Ordering::Release)
                    {
                        shared_output.notify.notify_all();
                    }
                    valid = outcome.clean_bytes;
                }

                if !valid.is_empty()
                    && let Ok(mut guard) = shared_output.inner.lock()
                {
                    guard.replay_ring.push(&valid);
                    if guard.pending_chunks.len() >= MAX_PENDING_CHUNKS {
                        let _ = guard.pending_chunks.pop_front();
                    }
                    guard.pending_chunks.push_back(TerminalOutputChunk::Stdout {
                        session_id: session_id.clone(),
                        is_replay: false,
                        data: valid,
                    });
                    shared_output.notify.notify_all();
                }
            }
            Err(err) => {
                if !closing.load(Ordering::SeqCst) {
                    exit_reason = Some(format!("PTY output stream ended: {err}"));
                }
                break;
            }
        }
    }

    let mut tail = Vec::new();
    if cfg!(windows) {
        tail.extend(conhost_filter.flush_eof());
    }
    tail.extend(utf8_acc.flush_eof());

    if let Ok(mut guard) = shared_output.inner.lock() {
        if !tail.is_empty() {
            guard.replay_ring.push(&tail);
            guard.pending_chunks.push_back(TerminalOutputChunk::Stdout {
                session_id: session_id.clone(),
                is_replay: false,
                data: tail,
            });
        }
        if guard.natural_exit_code.is_none() && !closing.load(Ordering::SeqCst) {
            let wait_deadline = Instant::now() + Duration::from_millis(300);
            while guard.natural_exit_code.is_none() && !closing.load(Ordering::SeqCst) {
                let rem = wait_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                match shared_output.notify.wait_timeout(guard, rem) {
                    Ok((g, _)) => guard = g,
                    Err(poisoned) => {
                        guard = poisoned.into_inner().0;
                        break;
                    }
                }
            }
        }
        if guard.natural_exit_code.is_some() {
            exit_reason = None;
        }
        guard.alive = false;
        let exit_code = guard.natural_exit_code.unwrap_or(0);
        shared_output.conhost_ready.store(true, Ordering::Release);
        guard.pending_chunks.push_back(TerminalOutputChunk::Exited {
            session_id,
            exit_code,
            reason: exit_reason,
        });
        shared_output.notify.notify_all();
    }
}
