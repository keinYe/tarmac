//! Tarmac protocol v5 (docs/app-rust-spec.md sections 2 and 14): message types, line framing and
//! limits, version checks, data directory and IPC addresses, token rules, clients, `ctl` contract
//! types and project file request types. Pure logic: no file or network I/O.

mod client;
#[cfg(feature = "tokio")]
mod client_async;
mod ctl;
mod frame;
mod fs;
mod limits;
mod message;
mod platform;
mod token;

pub use client::{Client, ClientError, result_as};
#[cfg(feature = "tokio")]
pub use client_async::{AsyncClient, Driver, MAX_BUFFERED_BYTES, MAX_IN_FLIGHT, MAX_QUEUED};
pub use ctl::{CtlCode, CtlOutput};
pub use frame::{
    DecodeError, EncodeError, Frame, FrameDecoder, RequestFrame, ResultFrame, ServerFrame,
    encode_frame,
};
pub use fs::*;
pub use limits::*;
pub use message::*;
pub use platform::{
    DATA_DIR_ENV, EndpointError, Platform, SOCKET_FILE, SOCKET_PATH_BYTES, default_data_dir,
    endpoint_path, token_required,
};
pub use token::{
    TOKEN_FILE, new_token, parse_token_file, same_token, token_file_contents, valid_token,
};
