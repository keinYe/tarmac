//! Limits (docs/app-rust-spec.md section 2.6), protocol constants and the error texts that
//! clients and `tarmac ctl` match on. Texts are the same as in protocol v3.

use std::time::Duration;

/// Protocol version carried by every frame (`v`); 5 since 0.4.0 (spec section 14.1).
pub const PROTOCOL_VERSION: u64 = 5;
/// Earlier protocols: a peer that sends one is an older Tarmac (spec sections 4.3 and 14.1).
pub const LEGACY_PROTOCOL_VERSIONS: [u64; 2] = [3, 4];

/// True for a protocol an older Tarmac speaks ([`LEGACY_PROTOCOL_VERSIONS`]).
pub fn is_legacy_protocol(version: u64) -> bool {
    LEGACY_PROTOCOL_VERSIONS.contains(&version)
}

/// One frame, including its trailing newline.
pub const FRAME_BYTES: usize = 8 * 1024 * 1024;
/// One hook payload.
pub const HOOK_BYTES: usize = 4 * 1024 * 1024;
/// Unacknowledged output per connection before the daemon pauses sending to it.
pub const UNACKED_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
/// How long a hook client waits for the daemon.
pub const HOOK_TIMEOUT: Duration = Duration::from_millis(500);
/// Terminal scrollback, the same in the daemon and the App.
pub const SCROLLBACK_LINES: usize = 2000;
/// `remote-text` body.
pub const REMOTE_TEXT_BYTES: usize = 1024 * 1024;
/// Maximum `remote-screen` lines.
pub const REMOTE_SCREEN_LINES: u32 = 2000;
/// One `upload` part (decoded bytes).
pub const UPLOAD_PART_BYTES: usize = 1024 * 1024;
/// One uploaded image (decoded bytes).
pub const UPLOAD_MAX_BYTES: usize = 20 * 1024 * 1024;

/// Request ids are strings of 1 to this many characters.
pub const REQUEST_ID_CHARS: usize = 64;

/// The attach failure that says another connection controls the session.
pub const SESSION_BUSY: &str = "session controlled by another connection";
/// Session or instance does not match (`ctl` code `stale`).
pub const STALE_SESSION: &str = "stale session instance";
/// `--expect-pid` is not the foreground process (`ctl` code `rejected`).
pub const FOREGROUND_REJECTED: &str = "expected process is not in the foreground";
/// A `remote-*` request with invalid arguments (`ctl` code `invalid`).
pub const INVALID_REMOTE_REQUEST: &str = "invalid remote request";
/// Reply to a frame whose `v` is not [`PROTOCOL_VERSION`].
pub const VERSION_MISMATCH: &str = "protocol version mismatch";
/// Reply to a request whose `type` is unknown.
pub const UNKNOWN_REQUEST_TYPE: &str = "unknown request type";
pub const DAEMON_INITIALIZING: &str = "daemon initializing";
pub const DAEMON_SHUTTING_DOWN: &str = "daemon shutting down";
pub const AUTHENTICATION_FAILED: &str = "authentication failed";

/// Terminal sizes accepted by `create` and `resize`: cols 2 to 500, rows 1 to 200.
pub fn valid_size(cols: u16, rows: u16) -> bool {
    (2..=500).contains(&cols) && (1..=200).contains(&rows)
}

/// `ctl create --origin`: `[a-z0-9-]{1,32}`.
pub fn valid_origin(origin: &str) -> bool {
    (1..=32).contains(&origin.len())
        && origin
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `upload` ids: `[0-9a-f]{32}`.
pub fn valid_upload_id(id: &str) -> bool {
    id.len() == 32 && is_lower_hex(id)
}

pub(crate) fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
