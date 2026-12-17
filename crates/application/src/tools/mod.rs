//! Plane 3 辅助工具用例编排导出（文件传输、双向虚拟剪贴板目录树与 `8 MiB` 窗口流、端口映射与纯 Rust 终端网格模型）。
//!
//! @author kongweiguang

pub mod clipboard_delivery;
pub mod file_transfer;
pub mod port_forward;
mod terminal_ansi;
pub mod terminal_grid;
mod terminal_sgr;
pub mod virtual_clip_reader;
pub mod virtual_clip_shelf;
pub mod virtual_clip_stream;
pub mod virtual_clip_tree;

pub use clipboard_delivery::{ClipboardDelivery, clipboard_payload_len, deliver_clipboard_control};
pub use file_transfer::{FileTransferService, SendBytesOptions};
pub use port_forward::PortForwardService;
pub use terminal_grid::{
    DEFAULT_SCROLLBACK_LINES, TerminalCell, TerminalCellFlags, TerminalColor, TerminalCursor,
    TerminalScreenGrid,
};
pub use virtual_clip_stream::{
    StreamRangeServeParams, VirtualStreamCancelHandle, VirtualStreamOpener,
    WindowedVirtualStreamReader, serve_virtual_stream_range,
};
pub use virtual_clip_tree::{
    MAX_VIRTUAL_CLIP_SHELF_SLOTS, VIRTUAL_CLIP_ENUM_BUDGET, VIRTUAL_STREAM_CHUNK_BYTES,
    VIRTUAL_STREAM_WINDOW_BYTES, VirtualClipboardShelf, VirtualClipboardTreeSnapshot,
    enumerate_virtual_clipboard_tree, enumerate_virtual_clipboard_tree_until,
    enumerate_virtual_clipboard_tree_with_budget, is_windows_reserved_device_segment,
    sanitize_virtual_relative_path,
};
