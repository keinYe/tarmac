//! Blocking client over any `Read + Write` stream, for short-lived commands (`hook`, `ctl`).
//! Requests run one at a time; events that arrive meanwhile are queued. Timeouts come from the
//! stream (for example `set_read_timeout`): a timed-out read fails the request and closes the
//! client, since the daemon may still be executing it.

use std::collections::VecDeque;
use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::frame::{
    DecodeError, EncodeError, FrameDecoder, RequestFrame, ResultFrame, ServerFrame, encode_frame,
};
use crate::message::{Request, ServerEvent};

const READ_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error("daemon disconnected")]
    Disconnected,
    #[error("request timeout")]
    Timeout,
    #[error("request timeout before send")]
    TimeoutBeforeSend,
    #[error("request queue exceeds limit")]
    QueueFull,
    #[error("request buffer exceeds limit")]
    BufferFull,
    #[error("daemon shutdown timeout")]
    ShutdownTimeout,
    #[error(transparent)]
    Encode(#[from] EncodeError),
    /// A bad frame from the daemon; [`ClientError::is_legacy_daemon`] tells an older daemon apart.
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error("{message}")]
    Io {
        kind: io::ErrorKind,
        message: String,
    },
    /// The daemon answered `ok: false` with this error text.
    #[error("{0}")]
    Daemon(String),
    /// The daemon answered `ok: false` with an error code and a detail message (file requests,
    /// spec section 14.5).
    #[error("{code}: {message}")]
    Rejected { code: String, message: String },
    /// The result value does not have the expected shape.
    #[error("unexpected result: {0}")]
    Result(String),
}

impl ClientError {
    /// The daemon speaks an earlier protocol (spec sections 4.3 and 14.1).
    pub fn is_legacy_daemon(&self) -> bool {
        self.legacy_version().is_some()
    }

    /// The earlier protocol version the daemon speaks, if it is an older Tarmac.
    pub fn legacy_version(&self) -> Option<u64> {
        match self {
            ClientError::Decode(DecodeError::LegacyVersion { version, .. }) => Some(*version),
            _ => None,
        }
    }

    /// The error code of a rejected request (`Daemon` text or `Rejected` code).
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Daemon(code) | ClientError::Rejected { code, .. } => Some(code),
            _ => None,
        }
    }

    pub(crate) fn io(error: &io::Error) -> ClientError {
        match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ClientError::Timeout,
            kind => ClientError::Io {
                kind,
                message: error.to_string(),
            },
        }
    }

    pub(crate) fn from_result(result: ResultFrame) -> Result<Value, ClientError> {
        if result.ok {
            return Ok(result.value.unwrap_or(Value::Null));
        }
        let code = result.error.unwrap_or_else(|| "request failed".to_owned());
        Err(match result.message {
            Some(message) => ClientError::Rejected { code, message },
            None => ClientError::Daemon(code),
        })
    }
}

/// Decodes a result value into the type the request returns.
pub fn result_as<T: DeserializeOwned>(value: Value) -> Result<T, ClientError> {
    serde_json::from_value(value).map_err(|error| ClientError::Result(error.to_string()))
}

pub struct Client<S> {
    stream: S,
    decoder: FrameDecoder<ServerFrame>,
    events: VecDeque<ServerEvent>,
    next_id: u64,
    closed: bool,
}

impl<S: Read + Write> Client<S> {
    pub fn new(stream: S) -> Self {
        Client {
            stream,
            decoder: FrameDecoder::new(),
            events: VecDeque::new(),
            next_id: 0,
            closed: false,
        }
    }

    /// Sends `request` and waits for its result.
    pub fn request(&mut self, request: Request) -> Result<Value, ClientError> {
        if self.closed {
            return Err(ClientError::Disconnected);
        }
        self.next_id += 1;
        let id = self.next_id.to_string();
        let line = encode_frame(&RequestFrame {
            id: id.clone(),
            request,
        })?;
        if let Err(error) = self
            .stream
            .write_all(&line)
            .and_then(|()| self.stream.flush())
        {
            return Err(self.fail(ClientError::io(&error)));
        }
        loop {
            match self.read_frame()? {
                ServerFrame::Result(result) if result.id == id => {
                    return ClientError::from_result(result);
                }
                ServerFrame::Result(_) => {}
                ServerFrame::Event(event) => self.events.push_back(event),
            }
        }
    }

    /// The next event: a queued one, or one read from the stream.
    pub fn next_event(&mut self) -> Result<ServerEvent, ClientError> {
        if let Some(event) = self.events.pop_front() {
            return Ok(event);
        }
        if self.closed {
            return Err(ClientError::Disconnected);
        }
        loop {
            if let ServerFrame::Event(event) = self.read_frame()? {
                return Ok(event);
            }
        }
    }

    /// False once the stream failed, ended or sent a bad frame.
    pub fn is_open(&self) -> bool {
        !self.closed
    }

    pub fn into_inner(self) -> S {
        self.stream
    }

    fn read_frame(&mut self) -> Result<ServerFrame, ClientError> {
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            match self.decoder.next_frame() {
                Some(Ok(frame)) => return Ok(frame),
                Some(Err(error)) => return Err(self.fail(error.into())),
                None => {}
            }
            let read = match self.stream.read(&mut chunk) {
                Ok(0) => return Err(self.fail(ClientError::Disconnected)),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(self.fail(ClientError::io(&error))),
            };
            self.decoder.feed(&chunk[..read]);
        }
    }

    fn fail(&mut self, error: ClientError) -> ClientError {
        self.closed = true;
        error
    }
}
