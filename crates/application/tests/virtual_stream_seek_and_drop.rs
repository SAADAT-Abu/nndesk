//! Wave 4 re-review regression: `WindowedVirtualStreamReader` repositioning across offsets, a
//! second reread of the same `offer_id` from `0`,
//! and sending `Cancel` for unfinished windows when the reader is dropped early.
//!
//! @author kongweiguang

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, BulkFrame, FileTransferService,
    ports::transport::BulkStream,
    tools::{VirtualClipboardShelf, VirtualStreamOpener, WindowedVirtualStreamReader},
};
use nndesk_protocol::FileTransferFrame;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use uuid::Uuid;

/// Test window size (256 KiB); small windows cover multi-window switching within a few hundred KiB.
const WINDOW: u64 = 256 * 1024;

/// End result of the server task after each window open, appended in window open order.
type ServeOutcomes = Arc<StdMutex<Vec<Result<u64, AppError>>>>;

/// One-direction capacity-limited in-memory `BulkStream`: once the consumer stops reading, the
/// server is bound to block writing a `Chunk`.
struct BackpressuredBulkStream {
    tx: mpsc::Sender<BulkFrame>,
    rx: AsyncMutex<mpsc::Receiver<BulkFrame>>,
}

impl BackpressuredBulkStream {
    /// Builds a pair of connected backpressure streams (client half, server half).
    fn pair(capacity: usize) -> (Arc<Self>, Arc<Self>) {
        let (a_tx, b_rx) = mpsc::channel(capacity);
        let (b_tx, a_rx) = mpsc::channel(capacity);
        let a = Self {
            tx: a_tx,
            rx: AsyncMutex::new(a_rx),
        };
        let b = Self {
            tx: b_tx,
            rx: AsyncMutex::new(b_rx),
        };
        (Arc::new(a), Arc::new(b))
    }
}

#[async_trait::async_trait]
impl BulkStream for BackpressuredBulkStream {
    /// Sends a frame, returning a transport error when the peer has been released.
    async fn send_frame(&self, frame: &BulkFrame) -> Result<(), AppError> {
        self.tx
            .send(frame.clone())
            .await
            .map_err(|_| AppError::Transport("背压测试流对端已释放".to_owned()))
    }

    /// Receives a frame, returning `None` once every sender on the peer side has been released.
    async fn recv_frame(&self) -> Result<Option<BulkFrame>, AppError> {
        Ok(self.rx.lock().await.recv().await)
    }

    /// In-memory streams need no explicit half close.
    async fn close(&self) -> Result<(), AppError> {
        Ok(())
    }
}

/// Test fixture: temporary source file, authorized shelf, counting window opener and server result
/// collector.
struct Fixture {
    dir: PathBuf,
    path: PathBuf,
    expected: Vec<u8>,
    opener: VirtualStreamOpener,
    opens: Arc<AtomicUsize>,
    outcomes: ServeOutcomes,
}

impl Drop for Fixture {
    /// Recursively cleans up the temporary directory at the end of the test.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Builds a source file of length `len` and returns a fixture where every window open is served by
/// the real `serve_shelf_stream_range_request`.
fn fixture(tag: &str, len: usize) -> Fixture {
    let dir = std::env::temp_dir().join(format!("nndesk-vseek-{tag}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("payload.bin");
    let expected: Vec<u8> = (0..len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
        .collect();
    fs::write(&path, &expected).expect("write payload");

    let shelf = Arc::new(VirtualClipboardShelf::new());
    shelf.offer_paths(std::slice::from_ref(&path));
    let svc = Arc::new(FileTransferService::new());
    let opens = Arc::new(AtomicUsize::new(0));
    let outcomes: ServeOutcomes = Arc::default();
    let (opens_c, outcomes_c) = (Arc::clone(&opens), Arc::clone(&outcomes));
    let opener: VirtualStreamOpener = Arc::new(move || {
        let (shelf, svc) = (Arc::clone(&shelf), Arc::clone(&svc));
        let (opens, outcomes) = (Arc::clone(&opens_c), Arc::clone(&outcomes_c));
        Box::pin(async move {
            opens.fetch_add(1, Ordering::AcqRel);
            let (client, server) = BackpressuredBulkStream::pair(2);
            tokio::spawn(async move {
                if let Ok(Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
                    transfer_id,
                    remote_path,
                    offset,
                    max_bytes,
                }))) = server.recv_frame().await
                {
                    let res = svc
                        .serve_shelf_stream_range_request(
                            &shelf,
                            server.as_ref(),
                            transfer_id,
                            remote_path,
                            (offset, max_bytes),
                            None,
                        )
                        .await;
                    outcomes.lock().expect("outcomes lock").push(res);
                }
            });
            let stream: Arc<dyn BulkStream> = client;
            Ok(stream)
        })
    });
    Fixture {
        dir,
        path,
        expected,
        opener,
        opens,
        outcomes,
    }
}

/// Builds a window reader from the fixture.
fn reader_for(fx: &Fixture) -> WindowedVirtualStreamReader {
    WindowedVirtualStreamReader::new(
        Arc::clone(&fx.opener),
        fx.path.to_string_lossy().into_owned(),
        fx.expected.len() as u64,
        WINDOW,
        Some(tokio::runtime::Handle::current()),
    )
    .0
}

/// Takes the earliest server end result within 3s; a timeout means the server is still pushing for
/// nothing and never received the consumer's cancel.
async fn wait_first_outcome(outcomes: &ServeOutcomes) -> Result<u64, AppError> {
    for _ in 0..300 {
        {
            let mut guard = outcomes.lock().expect("outcomes lock");
            if !guard.is_empty() {
                return guard.remove(0);
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("服务端 3s 内未退出：未收到消费端取消");
}

/// Asserts the server result is a `Cancel` sent actively by the consumer (rather than a passive
/// exit just because the stream was released).
fn assert_consumer_cancel(outcome: &Result<u64, AppError>) {
    assert!(
        matches!(outcome, Err(AppError::Cancelled(reason)) if reason.contains("consumer cancelled")),
        "服务端必须收到消费端显式 Cancel：{outcome:?}"
    );
}

#[tokio::test]
async fn seek_cancels_unfinished_window_rereads_from_zero_and_jumps_across_offsets() {
    let fx = fixture("seek", (WINDOW as usize) * 3 + 777);
    let mut reader = reader_for(&fx);

    // The first paste gives up after reading about 96 KiB; window 1 is still unfinished and the
    // server is blocked writing
    let mut head = Vec::new();
    while head.len() < 96 * 1024 {
        head.extend(reader.read_chunk(32 * 1024).await.expect("head chunk"));
    }
    assert_eq!(head[..], fx.expected[..head.len()]);

    // A second paste of the same offer rereads from 0: the old window must receive Cancel and exit
    // immediately
    reader.seek_to(0).await.expect("seek to zero");
    assert_eq!(reader.position(), 0);
    assert_consumer_cancel(&wait_first_outcome(&fx.outcomes).await);

    let mut full = Vec::with_capacity(fx.expected.len());
    loop {
        let chunk = reader
            .read_chunk_at(full.len() as u64, 64 * 1024)
            .await
            .expect("reread chunk");
        if chunk.is_empty() {
            break;
        }
        full.extend(chunk);
    }
    assert_eq!(full, fx.expected);

    // Skip-read across offsets: a window opens at the new offset and the data matches the
    // corresponding position in the source file
    let jump = WINDOW * 2 + 5;
    let piece = reader.read_chunk_at(jump, 1000).await.expect("jump read");
    assert!(!piece.is_empty());
    let start = jump as usize;
    assert_eq!(piece[..], fx.expected[start..start + piece.len()]);

    let eof = fx.expected.len() as u64;
    assert!(reader.read_chunk_at(eof, 16).await.expect("eof").is_empty());
    assert!(matches!(
        reader.seek_to(eof + 1).await,
        Err(AppError::InvalidState(_))
    ));
    // 1 abandoned window + 4 full reread windows + 1 skip-read window
    assert_eq!(fx.opens.load(Ordering::Acquire), 6);
}

#[tokio::test]
async fn dropping_reader_mid_window_sends_cancel_so_server_stops_immediately() {
    let fx = fixture("drop", (WINDOW as usize) * 2);
    let mut reader = reader_for(&fx);
    let first = reader.read_chunk(16 * 1024).await.expect("first chunk");
    assert_eq!(first[..], fx.expected[..first.len()]);

    drop(reader);
    assert_consumer_cancel(&wait_first_outcome(&fx.outcomes).await);
    assert_eq!(fx.opens.load(Ordering::Acquire), 1);
}

/// Returns the rest of a two-byte file from the requested offset; the server read half can be
/// closed to precisely inject a failed final-chunk Ack write.
async fn serve_tiny_window(server: &BackpressuredBulkStream, fail_ack: bool) -> u64 {
    let Some(BulkFrame::FileTransfer(FileTransferFrame::StreamRangeRequest {
        transfer_id,
        offset,
        ..
    })) = server.recv_frame().await.expect("request")
    else {
        panic!("expected range request")
    };
    if fail_ack {
        server.rx.lock().await.close();
    }
    let data = [7, 8][offset as usize..].to_vec();
    let hash = *blake3::hash(&data).as_bytes();
    for frame in [
        FileTransferFrame::Offer {
            transfer_id,
            file_name: "tiny".into(),
            remote_path: "tiny".into(),
            total_bytes: 2,
            chunk_size: 2,
            blake3_hash: [0; 32],
        },
        FileTransferFrame::Chunk {
            transfer_id,
            offset,
            data,
        },
        FileTransferFrame::Complete {
            transfer_id,
            blake3_hash: hash,
        },
    ] {
        server
            .send_frame(&BulkFrame::FileTransfer(frame))
            .await
            .expect("frame");
    }
    offset
}

/// Each window open delivers an independent substream, so an old window's backpressure or failure
/// does not affect the retry window.
fn tiny_reader(clients: Vec<Arc<BackpressuredBulkStream>>) -> WindowedVirtualStreamReader {
    let clients = StdMutex::new(clients.into_iter());
    let opener: VirtualStreamOpener = Arc::new(move || {
        let stream: Arc<dyn BulkStream> = clients.lock().unwrap().next().expect("unused stream");
        Box::pin(async move { Ok(stream) })
    });
    WindowedVirtualStreamReader::new(opener, "tiny".into(), 2, WINDOW, None).0
}

/// The first byte was already delivered; after the final chunk Ack write fails, the request must
/// restart from the second byte.
#[tokio::test]
async fn failed_final_ack_retries_from_last_delivered_offset() {
    let (first, failed_peer) = BackpressuredBulkStream::pair(3);
    let (second, retry_peer) = BackpressuredBulkStream::pair(3);
    let mut reader = tiny_reader(vec![first, second]);
    let (head, offset) = tokio::join!(reader.read_chunk(1), serve_tiny_window(&failed_peer, true));
    assert_eq!((head.unwrap(), offset), (vec![7], 0));
    assert!(matches!(
        reader.read_chunk(1).await,
        Err(AppError::Transport(_))
    ));
    assert_eq!(reader.position(), 1);
    let (tail, offset) = tokio::join!(reader.read_chunk(1), serve_tiny_window(&retry_peer, false));
    assert_eq!((tail.unwrap(), offset, reader.position()), (vec![8], 1, 2));
}

/// When the old window's reverse stream is completely full, repositioning can still complete, and
/// once traffic resumes the old request receives a cancel.
#[tokio::test]
async fn seek_is_independent_of_old_window_write_capacity() {
    let (client, peer) = BackpressuredBulkStream::pair(3);
    let mut reader = tiny_reader(vec![client.clone()]);
    let (head, _) = tokio::join!(reader.read_chunk(1), serve_tiny_window(&peer, false));
    assert_eq!(head.unwrap(), vec![7]);
    let held = client.tx.reserve_many(3).await.unwrap();
    tokio::time::timeout(Duration::from_millis(500), reader.seek_to(0))
        .await
        .expect("seek blocked")
        .unwrap();
    assert_eq!(reader.position(), 0);
    drop(held);
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(500), peer.recv_frame())
            .await
            .expect("Cancel")
            .unwrap(),
        Some(BulkFrame::FileTransfer(FileTransferFrame::Cancel { .. }))
    ));
}
