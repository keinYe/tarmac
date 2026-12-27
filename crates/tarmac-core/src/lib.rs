//! Tarmac daemon core: PTY hosting, session lifecycle, storage and the socket service
//! (docs/app-rust-spec.md section 9).

mod files;
pub mod history;
mod hook_failures;
pub mod http;
pub mod log;
mod peer;
pub mod pty;
pub mod registry;
pub mod remote;
pub mod server;
pub mod session;
pub mod time;
pub mod uploads;
pub mod usage;
pub mod workspace;

pub use history::{AcceptOutcome, HistoryStore, SyncMode};
pub use server::{Daemon, DaemonOptions};
pub use time::now_ms;
