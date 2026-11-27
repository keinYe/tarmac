//! `tarmac ctl` output (docs/tarmac-ctl.md section 3.2): exactly one JSON line on stdout.

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};

use crate::message::{RemoteCreated, RemoteScreen, RemoteSession};

/// Error codes (docs/tarmac-ctl.md section 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CtlCode {
    Unavailable,
    Unsupported,
    Stale,
    Rejected,
    Invalid,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtlOutput {
    /// `ctl list`: `{"ok": true, "sessions": [...]}`.
    Sessions(Vec<RemoteSession>),
    /// `ctl screen`: `{"ok": true, "text": ..., "alternate": ...}`.
    Screen(RemoteScreen),
    /// `ctl create`: `{"ok": true, "session": {...}}`.
    Created(RemoteCreated),
    /// `ctl text`, `key`, `close`: `{"ok": true}`.
    Done,
    /// `{"ok": false, "code": ..., "message": ...}`, exit code 1.
    Failed { code: CtlCode, message: String },
}

impl Serialize for CtlOutput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("ok", &!matches!(self, CtlOutput::Failed { .. }))?;
        match self {
            CtlOutput::Sessions(sessions) => map.serialize_entry("sessions", sessions)?,
            CtlOutput::Screen(screen) => {
                map.serialize_entry("text", &screen.text)?;
                map.serialize_entry("alternate", &screen.alternate)?;
            }
            CtlOutput::Created(session) => map.serialize_entry("session", session)?,
            CtlOutput::Done => {}
            CtlOutput::Failed { code, message } => {
                map.serialize_entry("code", code)?;
                map.serialize_entry("message", message)?;
            }
        }
        map.end()
    }
}
