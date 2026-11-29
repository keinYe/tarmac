//! Line framing (docs/app-rust-spec.md section 2.2): one UTF-8 JSON object per line, at most
//! [`FRAME_BYTES`] including the newline, every frame carrying `v`. Decoding is sans-IO: feed
//! bytes as they arrive and take complete frames out.

use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::limits::{
    FRAME_BYTES, PROTOCOL_VERSION, REQUEST_ID_CHARS, UNKNOWN_REQUEST_TYPE, VERSION_MISMATCH,
    is_legacy_protocol,
};
use crate::message::{Request, ServerEvent};

/// A request with its id; written as `{v, id, type, ...}`.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestFrame {
    pub id: String,
    pub request: Request,
}

/// The daemon's answer to the request with the same `id`; written as `{v, type: "result", ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultFrame {
    pub id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Human-readable detail for an `error` code (file requests, spec section 14.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The daemon's protocol version, sent with [`VERSION_MISMATCH`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u64>,
}

impl ResultFrame {
    pub fn success(id: impl Into<String>, value: Value) -> Self {
        ResultFrame {
            id: id.into(),
            ok: true,
            value: Some(value),
            error: None,
            message: None,
            protocol: None,
        }
    }

    pub fn failure(id: impl Into<String>, error: impl Into<String>) -> Self {
        ResultFrame {
            id: id.into(),
            ok: false,
            value: None,
            error: Some(error.into()),
            message: None,
            protocol: None,
        }
    }

    /// A failure with an error code and a detail message (spec section 14.5).
    pub fn failure_with_message(
        id: impl Into<String>,
        error: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        ResultFrame {
            message: Some(message.into()),
            ..ResultFrame::failure(id, error)
        }
    }

    /// `{v: 5, type: "result", id, ok: false, error: "protocol version mismatch", protocol: 5}`.
    pub fn version_mismatch(id: impl Into<String>) -> Self {
        ResultFrame {
            protocol: Some(PROTOCOL_VERSION),
            ..ResultFrame::failure(id, VERSION_MISMATCH)
        }
    }
}

/// Anything the daemon sends.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerFrame {
    Result(ResultFrame),
    Event(ServerEvent),
}

impl Serialize for RequestFrame {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            v: u64,
            id: &'a str,
            #[serde(flatten)]
            request: &'a Request,
        }
        Wire {
            v: PROTOCOL_VERSION,
            id: &self.id,
            request: &self.request,
        }
        .serialize(serializer)
    }
}

impl Serialize for ServerFrame {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct ResultWire<'a> {
            v: u64,
            r#type: &'static str,
            #[serde(flatten)]
            result: &'a ResultFrame,
        }
        #[derive(Serialize)]
        struct EventWire<'a> {
            v: u64,
            #[serde(flatten)]
            event: &'a ServerEvent,
        }
        match self {
            ServerFrame::Result(result) => ResultWire {
                v: PROTOCOL_VERSION,
                r#type: "result",
                result,
            }
            .serialize(serializer),
            ServerFrame::Event(event) => EventWire {
                v: PROTOCOL_VERSION,
                event,
            }
            .serialize(serializer),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    #[error("frame exceeds limit")]
    TooLarge,
    #[error("frame cannot be encoded: {0}")]
    Json(String),
}

/// Serializes one frame and appends the newline; fails above [`FRAME_BYTES`].
pub fn encode_frame<T: Serialize + ?Sized>(frame: &T) -> Result<Vec<u8>, EncodeError> {
    let mut line =
        serde_json::to_vec(frame).map_err(|error| EncodeError::Json(error.to_string()))?;
    line.push(b'\n');
    if line.len() > FRAME_BYTES {
        return Err(EncodeError::TooLarge);
    }
    Ok(line)
}

/// Why a received frame was rejected. The receiver reports it and disconnects; `id` is the
/// request id when it could be read, so the daemon can answer with [`DecodeError::reply`] first.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("frame exceeds limit")]
    TooLarge,
    #[error("frame is not UTF-8")]
    NotUtf8,
    #[error("invalid JSON frame: {0}")]
    Json(String),
    /// The peer speaks an earlier protocol (v3 or v4): an older Tarmac daemon (or client) is
    /// running.
    #[error("peer speaks protocol v{version} (an older Tarmac is running)")]
    LegacyVersion { id: Option<String>, version: u64 },
    #[error("protocol version mismatch")]
    VersionMismatch {
        id: Option<String>,
        found: Option<Value>,
    },
    #[error("unknown frame type {kind:?}")]
    UnknownType { id: Option<String>, kind: String },
    #[error("invalid frame: {message}")]
    Field { id: Option<String>, message: String },
}

impl DecodeError {
    /// The request id read from the rejected frame, if any.
    pub fn id(&self) -> Option<&str> {
        match self {
            DecodeError::LegacyVersion { id, .. }
            | DecodeError::VersionMismatch { id, .. }
            | DecodeError::UnknownType { id, .. }
            | DecodeError::Field { id, .. } => id.as_deref(),
            DecodeError::TooLarge | DecodeError::NotUtf8 | DecodeError::Json(_) => None,
        }
    }

    /// The `result` error the daemon sends before disconnecting, when the request id is known.
    pub fn reply(&self) -> Option<ResultFrame> {
        let id = self.id()?;
        Some(match self {
            DecodeError::LegacyVersion { .. } | DecodeError::VersionMismatch { .. } => {
                ResultFrame::version_mismatch(id)
            }
            DecodeError::UnknownType { .. } => ResultFrame::failure(id, UNKNOWN_REQUEST_TYPE),
            _ => ResultFrame::failure(id, self.to_string()),
        })
    }
}

/// A frame type [`FrameDecoder`] can produce.
pub trait Frame: Sized {
    fn decode(line: &[u8]) -> Result<Self, DecodeError>;
}

impl Frame for RequestFrame {
    fn decode(line: &[u8]) -> Result<Self, DecodeError> {
        let object = parse_object(line)?;
        let id = match object.get("id") {
            Some(Value::String(id)) if (1..=REQUEST_ID_CHARS).contains(&id.chars().count()) => {
                id.clone()
            }
            _ => {
                return Err(DecodeError::Field {
                    id: None,
                    message: format!(
                        "request id must be a string of 1-{REQUEST_ID_CHARS} characters"
                    ),
                });
            }
        };
        check_version(&object, Some(&id))?;
        let kind = frame_type(&object, Some(&id))?;
        if !Request::TYPES.contains(&kind) {
            return Err(DecodeError::UnknownType {
                id: Some(id),
                kind: kind.to_owned(),
            });
        }
        let request =
            Request::deserialize(Value::Object(object)).map_err(|error| DecodeError::Field {
                id: Some(id.clone()),
                message: error.to_string(),
            })?;
        Ok(RequestFrame { id, request })
    }
}

impl Frame for ServerFrame {
    fn decode(line: &[u8]) -> Result<Self, DecodeError> {
        let object = parse_object(line)?;
        let id = object.get("id").and_then(Value::as_str).map(str::to_owned);
        check_version(&object, id.as_deref())?;
        let kind = frame_type(&object, id.as_deref())?;
        let field = |error: serde_json::Error| DecodeError::Field {
            id: id.clone(),
            message: error.to_string(),
        };
        if kind == "result" {
            return ResultFrame::deserialize(Value::Object(object))
                .map(ServerFrame::Result)
                .map_err(field);
        }
        if !ServerEvent::TYPES.contains(&kind) {
            return Err(DecodeError::UnknownType {
                id,
                kind: kind.to_owned(),
            });
        }
        ServerEvent::deserialize(Value::Object(object))
            .map(ServerFrame::Event)
            .map_err(field)
    }
}

fn parse_object(line: &[u8]) -> Result<Map<String, Value>, DecodeError> {
    let text = std::str::from_utf8(line).map_err(|_| DecodeError::NotUtf8)?;
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(DecodeError::Json("expected an object".to_owned())),
        Err(error) => Err(DecodeError::Json(error.to_string())),
    }
}

fn check_version(object: &Map<String, Value>, id: Option<&str>) -> Result<(), DecodeError> {
    let found = object.get("v");
    match found.and_then(Value::as_u64) {
        Some(PROTOCOL_VERSION) => Ok(()),
        Some(version) if is_legacy_protocol(version) => Err(DecodeError::LegacyVersion {
            id: id.map(str::to_owned),
            version,
        }),
        _ => Err(DecodeError::VersionMismatch {
            id: id.map(str::to_owned),
            found: found.cloned(),
        }),
    }
}

fn frame_type<'a>(
    object: &'a Map<String, Value>,
    id: Option<&str>,
) -> Result<&'a str, DecodeError> {
    object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| DecodeError::Field {
            id: id.map(str::to_owned),
            message: "missing or invalid field `type`".to_owned(),
        })
}

/// Splits a byte stream into frames. Call [`FrameDecoder::next_frame`] until it returns `None` after
/// every [`FrameDecoder::feed`]; then at most one partial line (under [`FRAME_BYTES`]) plus the
/// last chunk stays buffered.
#[derive(Debug)]
pub struct FrameDecoder<T> {
    buffer: Vec<u8>,
    /// Start of the first line not yet returned.
    start: usize,
    /// Bytes from `start` up to here contain no newline.
    scanned: usize,
    frame: PhantomData<fn() -> T>,
}

impl<T: Frame> Default for FrameDecoder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Frame> FrameDecoder<T> {
    pub fn new() -> Self {
        FrameDecoder {
            buffer: Vec::new(),
            start: 0,
            scanned: 0,
            frame: PhantomData,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.scanned -= self.start;
            self.start = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// The next complete frame, an error for a bad or oversized line, or `None` when more bytes
    /// are needed. An unterminated line that already exceeds the limit is reported at once and
    /// stays reported; the connection must be closed.
    pub fn next_frame(&mut self) -> Option<Result<T, DecodeError>> {
        let newline = self.buffer[self.scanned..]
            .iter()
            .position(|&byte| byte == b'\n');
        let Some(offset) = newline else {
            self.scanned = self.buffer.len();
            return (self.buffer.len() - self.start >= FRAME_BYTES)
                .then_some(Err(DecodeError::TooLarge));
        };
        let end = self.scanned + offset;
        let start = self.start;
        self.start = end + 1;
        self.scanned = self.start;
        if end + 1 - start > FRAME_BYTES {
            return Some(Err(DecodeError::TooLarge));
        }
        Some(T::decode(&self.buffer[start..end]))
    }

    /// Bytes buffered for the line in progress.
    pub fn buffered(&self) -> usize {
        self.buffer.len() - self.start
    }
}
