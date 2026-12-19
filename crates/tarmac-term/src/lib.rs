//! Tarmac terminal model (docs/app-rust-spec.md section 3): the alacritty_terminal wrapper shared
//! by the daemon (authoritative) and the App (non-authoritative), query answers and snapshots.
//!
//! - [`Terminal`]: one emulator instance, see [`Mode`] for who answers terminal queries.
//! - [`Terminal::snapshot`] / [`Terminal::restore`]: structured snapshots (`format = 1`).
//! - [`OutputChunker`]: cuts PTY reads into records that end on complete UTF-8 characters.
//! - [`OutputLog`] / [`Subscriber`]: record numbering, retention and per-subscriber acks
//!   (spec section 2.5).
//! - [`Terminal::screen_text`]: plain screen text for `remote-screen` and approval detection.

mod chunker;
mod log;
pub mod palette;
mod screen;
mod snapshot;
mod terminal;

#[cfg(test)]
mod tests;

pub use alacritty_terminal;
pub use chunker::OutputChunker;
pub use log::{OutputLog, RETAIN_BYTES, Record, SUBSCRIBER_BYTES, Subscriber};
pub use palette::TerminalTheme;
pub use screen::ScreenText;
pub use snapshot::{MAX_SNAPSHOT_BYTES, SNAPSHOT_FORMAT};
pub use terminal::{Listener, Mode, Terminal};

/// Scrollback history of every instance, daemon and App alike (spec section 2.6).
pub const SCROLLBACK: usize = 2000;

/// Terminal sizes accepted by `create` and `resize` (spec section 2.3).
pub const COLS: std::ops::RangeInclusive<u16> = 2..=500;
pub const ROWS: std::ops::RangeInclusive<u16> = 1..=200;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid terminal size {cols}x{rows}")]
    InvalidSize { cols: u16, rows: u16 },
    #[error("snapshot decompression failed: {0}")]
    Decompress(#[source] std::io::Error),
    #[error("snapshot exceeds {MAX_SNAPSHOT_BYTES} bytes when decompressed")]
    SnapshotTooLarge,
    #[error("snapshot decoding failed: {0}")]
    Decode(#[from] postcard::Error),
    #[error("unsupported snapshot format {0}")]
    UnsupportedFormat(u32),
    #[error("inconsistent snapshot state: {0}")]
    Inconsistent(&'static str),
    #[error("invalid output acknowledgement")]
    InvalidAck,
    #[error("output log was trimmed past this subscriber")]
    Behind,
}
