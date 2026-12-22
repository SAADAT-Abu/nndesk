//! Plane 3 low-priority bulk stream protocol: resumable chunked file transfer with BLAKE3
//! verification, port mapping tunnels and frames for up to 5 named persistent terminal sessions.
//!
//! @author kongweiguang

use nndesk_domain::{
    MAX_PERSISTENT_TERMINAL_SESSIONS, PortProtocol, TerminalSessionInfo, TransferId,
    validate_terminal_dimensions,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ProtocolError;

/// Size cap for a single Plane 3 bulk stream frame (8 MiB), covering the largest 4 MiB file chunk
/// and `1MB` terminal replay blocks.
pub const MAX_BULK_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Default sliding request window (8 MiB) for on-demand bidirectional virtual file streaming, so a
/// slow consumer cannot block the stream and unbounded reads cannot fill the send buffer.
pub const DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const LENGTH_PREFIX_BYTES: usize = 4;

/// Business subchannel tag of a standalone Plane 3 bi-stream, written as the first byte so the
/// receiver can route it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum BulkChannelKind {
    FileTransfer = 1,
    PortForward = 2,
    RemoteTerminal = 3,
    FileBrowser = 4,
}

impl BulkChannelKind {
    /// Parses the bulk stream type from the single-byte header, rejecting unknown subchannels.
    pub fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
        match byte {
            1 => Ok(Self::FileTransfer),
            2 => Ok(Self::PortForward),
            3 => Ok(Self::RemoteTerminal),
            4 => Ok(Self::FileBrowser),
            other => Err(ProtocolError::InvalidTag {
                kind: "bulk_channel",
                tag: other,
            }),
        }
    }
}

/// Remote file browser entry type, distinguishing drives/roots, folders and regular files.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RemoteFsEntryKind {
    Drive,
    Directory,
    File,
}

/// Metadata of a single directory entry in the remote file browser.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteFsEntry {
    pub name: String,
    pub path: String,
    pub kind: RemoteFsEntryKind,
    pub size_bytes: u64,
    pub modified_unix_secs: i64,
}

/// Remote file browser request/response frames: list drives and shortcut folders, list directory
/// contents, create a folder.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileBrowserFrame {
    ListRoots,
    ListDir {
        path: String,
    },
    CreateDir {
        parent_path: String,
        name: String,
    },
    DirListing {
        path: String,
        parent: Option<String>,
        entries: Vec<RemoteFsEntry>,
        error: Option<String>,
    },
    OpResult {
        ok: bool,
        path: String,
        error: Option<String>,
    },
}

/// Frames for chunked file transfer, resume, and BLAKE3 integrity verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileTransferFrame {
    Offer {
        transfer_id: TransferId,
        file_name: String,
        remote_path: String,
        total_bytes: u64,
        chunk_size: u32,
        blake3_hash: [u8; 32],
    },
    Accept {
        transfer_id: TransferId,
        resume_offset: u64,
    },
    Reject {
        transfer_id: TransferId,
        reason: String,
    },
    Chunk {
        transfer_id: TransferId,
        offset: u64,
        data: Vec<u8>,
    },
    Ack {
        transfer_id: TransferId,
        next_offset: u64,
    },
    Complete {
        transfer_id: TransferId,
        blake3_hash: [u8; 32],
    },
    Cancel {
        transfer_id: TransferId,
        reason: String,
    },
    DownloadRequest {
        transfer_id: TransferId,
        remote_path: String,
        resume_offset: u64,
    },
    /// Windowed on-demand stream range request (enabled after negotiating
    /// `FEAT_BIDIR_VIRTUAL_FILE_TREE`, default window `8 MiB` per request):
    /// the sender sends at most `max_bytes` starting at `offset`, then emits this window's
    /// `Complete`, working with the receiver's sliding window renewal and immediate `Cancel`.
    StreamRangeRequest {
        transfer_id: TransferId,
        remote_path: String,
        offset: u64,
        max_bytes: u64,
    },
}

/// Multiplexed port mapping tunnel frames.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PortForwardFrame {
    Open {
        stream_id: u64,
        rule_id: Uuid,
        protocol: PortProtocol,
        target_host: String,
        target_port: u16,
    },
    OpenAck {
        stream_id: u64,
        accepted: bool,
        reason: Option<String>,
    },
    Data {
        stream_id: u64,
        payload: Vec<u8>,
    },
    Close {
        stream_id: u64,
        reason: Option<String>,
    },
}

/// v3 named persistent remote terminal frames (up to 5 named persistent PTY sessions, history
/// replay and hot attach).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteTerminalFrame {
    /// Queries all named persistent terminal sessions currently on the host.
    ListSessions,
    /// Returns the host's current persistent terminal session list and the maximum quota (default
    /// 5).
    SessionsListed {
        sessions: Vec<TerminalSessionInfo>,
        max_sessions: u8,
    },
    /// Creates a named persistent terminal session (when `shell` is empty the host auto-detects
    /// `pwsh` -> `powershell` -> `cmd` / the login shell).
    Open {
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    },
    /// Reattaches to an existing persistent terminal session, triggering the `1MB` ring history
    /// replay and two-phase redraw.
    Attach {
        session_id: String,
        rows: u16,
        cols: u16,
    },
    /// Renames the label of a persistent terminal session.
    Rename {
        session_id: String,
        new_name: String,
    },
    /// Destroys and terminates a persistent terminal session.
    Kill { session_id: String },
    /// Writes stdin bytes to a terminal session.
    Stdin { session_id: String, data: Vec<u8> },
    /// Terminal output byte block (`is_replay = true` means history ring buffer replay data sent on
    /// attach).
    Stdout {
        session_id: String,
        is_replay: bool,
        data: Vec<u8>,
    },
    /// Adjusts the viewport rows and columns of a terminal session.
    Resize {
        session_id: String,
        rows: u16,
        cols: u16,
    },
    /// Receipt for a terminal child process exit or a failed operation.
    Exit {
        session_id: String,
        exit_code: i32,
        reason: Option<String>,
    },
}

impl RemoteTerminalFrame {
    /// Validates the session count cap, non-empty identifiers and legal row/column bounds in
    /// terminal frames.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::SessionsListed { sessions, .. } => {
                if sessions.len() > MAX_PERSISTENT_TERMINAL_SESSIONS {
                    return Err(ProtocolError::InvalidPayload {
                        reason: format!(
                            "The persistent terminal session list exceeds the limit {}: actual {}",
                            MAX_PERSISTENT_TERMINAL_SESSIONS,
                            sessions.len()
                        ),
                    });
                }
                for item in sessions {
                    item.validate()
                        .map_err(|err| ProtocolError::InvalidPayload {
                            reason: err.to_string(),
                        })?;
                }
            }
            Self::Open {
                session_id,
                name,
                rows,
                cols,
                ..
            } => {
                if session_id.trim().is_empty() || name.trim().is_empty() {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "The terminal Open session ID and name cannot be empty".to_owned(),
                    });
                }
                validate_terminal_dimensions(*rows, *cols).map_err(|err| {
                    ProtocolError::InvalidPayload {
                        reason: err.to_string(),
                    }
                })?;
            }
            Self::Attach {
                session_id,
                rows,
                cols,
            }
            | Self::Resize {
                session_id,
                rows,
                cols,
            } => {
                if session_id.trim().is_empty() {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "The terminal session ID cannot be empty".to_owned(),
                    });
                }
                validate_terminal_dimensions(*rows, *cols).map_err(|err| {
                    ProtocolError::InvalidPayload {
                        reason: err.to_string(),
                    }
                })?;
            }
            Self::Rename {
                session_id,
                new_name,
            } if session_id.trim().is_empty() || new_name.trim().is_empty() => {
                return Err(ProtocolError::InvalidPayload {
                    reason: "The terminal Rename session ID and new name cannot be empty"
                        .to_owned(),
                });
            }
            _ => {}
        }
        Ok(())
    }
}

/// Unified Plane 3 bulk stream message envelope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BulkFrame {
    FileTransfer(FileTransferFrame),
    PortForward(PortForwardFrame),
    RemoteTerminal(RemoteTerminalFrame),
    FileBrowser(FileBrowserFrame),
}

/// Computes the 32-byte BLAKE3 digest of any byte slice, shared by the file transfer Offer and
/// receiver verification.
pub fn compute_blake3(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Encodes a `BulkFrame` as a 4-byte big-endian length prefix + `postcard` payload.
pub fn encode_bulk_frame(frame: &BulkFrame) -> Result<Vec<u8>, ProtocolError> {
    if let BulkFrame::RemoteTerminal(term) = frame {
        term.validate()?;
    }
    let payload =
        postcard::to_allocvec(frame).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_BULK_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_BULK_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// Decodes a `BulkFrame` from a complete single-frame byte slice.
pub fn decode_bulk_frame(bytes: &[u8]) -> Result<BulkFrame, ProtocolError> {
    match try_decode_bulk_frame(bytes)? {
        Some((frame, consumed)) if consumed == bytes.len() => Ok(frame),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "The bulk stream frame has extra trailing bytes: consumed {consumed}, total length {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: if bytes.len() < LENGTH_PREFIX_BYTES {
                LENGTH_PREFIX_BYTES
            } else {
                LENGTH_PREFIX_BYTES.saturating_add(u32::from_be_bytes(
                    bytes[0..4].try_into().expect("4 bytes"),
                ) as usize)
            },
            actual: bytes.len(),
        }),
    }
}

/// Streaming attempt to decode a single `BulkFrame`: a partial frame returns `Ok(None)` and an
/// oversized length is rejected immediately.
pub fn try_decode_bulk_frame(bytes: &[u8]) -> Result<Option<(BulkFrame, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_BULK_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_BULK_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let frame: BulkFrame = postcard::from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
        .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if let BulkFrame::RemoteTerminal(term) = &frame {
        term.validate()?;
    }
    Ok(Some((frame, total)))
}
