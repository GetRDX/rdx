//! The bounds of protocol version 2 (`PROTOCOL.md`, "v2 errors, lifecycle, and limits"),
//! with the same values as `tmuxProtocolV2.ts`.

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// One request line, without its newline.
pub const MAX_REQUEST_BYTES: usize = MIB;
/// One encoded frame, without its newline.
pub const MAX_FRAME_BYTES: usize = 8 * MIB;
/// Decoded `pane_input` and `pane_paste` data.
pub const MAX_INPUT_BYTES: usize = 256 * KIB;
/// Columns, rows and resize cells.
pub const MAX_DIMENSION: u32 = 1_000;
/// An error frame's `code`, in UTF-8 bytes.
pub const MAX_ERROR_CODE_BYTES: usize = 128;
/// An error frame's `message`, in UTF-8 bytes.
pub const MAX_ERROR_MESSAGE_BYTES: usize = 2 * KIB;
/// Decoded `captured_data` of a `pane_capture` result.
pub const MAX_CAPTURE_BYTES: usize = 512 * KIB;
/// `line_count` of a `pane_capture` request.
pub const MAX_CAPTURE_LINES: u32 = 2_000;
/// Character cells of retained pane history.
pub const MAX_HISTORY_CELLS: u64 = 1_250_000;
/// `history_line_limit` of a `pane_select` request.
pub const MAX_HISTORY_LINES: u32 = 25_000;
/// Decoded bytes of one chunked pane reset.
pub const MAX_RESET_BYTES: usize = 16 * MIB;
/// Decoded bytes of one pane reset chunk.
pub const MAX_RESET_CHUNK_BYTES: usize = 512 * KIB;
/// Chunks of one pane reset.
pub const MAX_RESET_CHUNKS: usize = MAX_RESET_BYTES / MAX_RESET_CHUNK_BYTES;
/// The smallest `split_percent`.
pub const MIN_SPLIT_PERCENT: u32 = 1;
/// The largest `split_percent`.
pub const MAX_SPLIT_PERCENT: u32 = 99;
/// A `request_id`, in UTF-8 bytes.
pub const MAX_REQUEST_ID_BYTES: usize = 128;
/// A title, in UTF-8 bytes.
pub const MAX_TITLE_BYTES: usize = 256;
/// A path, in UTF-8 bytes, after home expansion.
pub const MAX_PATH_BYTES: usize = 4_096;
/// A tmux `$`, `@` or `%` id, in bytes.
pub const MAX_TMUX_ID_BYTES: usize = 32;
/// The exact length of a `server_epoch` or `subscription_id`: 256 bits in unpadded base64url.
pub const IDENTIFIER_CHARS: usize = 43;
