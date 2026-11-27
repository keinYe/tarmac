//! Named pipes. Pending verification on a real Windows machine: this file is only written against
//! the tokio and windows-sys declarations, never compiled on the author's host.

use crate::Error;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};

const BUSY_RETRY: Duration = Duration::from_millis(20);
const BUSY_ATTEMPTS: u32 = 50;

fn is_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
}

pub(super) struct Listener {
    address: String,
    next: NamedPipeServer,
}

impl Listener {
    pub(super) async fn bind(address: &str) -> Result<Self, Error> {
        // tokio rejects remote clients by default; the first instance flag makes a second daemon
        // fail with ERROR_ACCESS_DENIED instead of sharing the pipe.
        let next = ServerOptions::new()
            .first_pipe_instance(true)
            .create(address)
            .map_err(|error| {
                if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                    Error::AddressInUse
                } else {
                    error.into()
                }
            })?;
        Ok(Self {
            address: address.to_owned(),
            next,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<Stream> {
        let connected = self.next.connect().await;
        // A fresh instance takes over listening whether or not this one connected.
        let fresh = ServerOptions::new().create(&self.address)?;
        let instance = std::mem::replace(&mut self.next, fresh);
        connected?;
        Ok(Stream::Server(instance))
    }
}

pub(super) enum Stream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

pub(super) async fn connect(address: &str) -> io::Result<Stream> {
    let mut attempt = 0;
    loop {
        match ClientOptions::new().open(address) {
            Ok(client) => return Ok(Stream::Client(client)),
            Err(error) if is_busy(&error) && attempt < BUSY_ATTEMPTS => attempt += 1,
            Err(error) => return Err(error),
        }
        tokio::time::sleep(BUSY_RETRY).await;
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            Self::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            Self::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Server(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Self::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

/// A synchronous pipe handle serializes reads and writes and has no read timeout, so the client
/// drives tokio's overlapped pipe on a private current-thread runtime instead.
pub(super) struct BlockingStream {
    runtime: tokio::runtime::Runtime,
    pipe: NamedPipeClient,
    read_timeout: std::sync::Mutex<Option<Duration>>,
}

impl BlockingStream {
    pub(super) fn connect(address: &str) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        // The pipe registers with the runtime it is opened in.
        let context = runtime.enter();
        let mut attempt = 0;
        let pipe = loop {
            match ClientOptions::new().open(address) {
                Ok(pipe) => break pipe,
                Err(error) if is_busy(&error) && attempt < BUSY_ATTEMPTS => attempt += 1,
                Err(error) => return Err(error),
            }
            std::thread::sleep(BUSY_RETRY);
        };
        drop(context);
        Ok(Self {
            runtime,
            pipe,
            read_timeout: std::sync::Mutex::new(None),
        })
    }

    pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        *self
            .read_timeout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = timeout;
        Ok(())
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = *self
            .read_timeout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pipe = &mut self.pipe;
        self.runtime.block_on(async move {
            match timeout {
                Some(limit) => tokio::time::timeout(limit, pipe.read(buf))
                    .await
                    .unwrap_or_else(|_| {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "read timed out"))
                    }),
                None => pipe.read(buf).await,
            }
        })
    }

    pub(super) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let pipe = &mut self.pipe;
        self.runtime.block_on(pipe.write(buf))
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        let pipe = &mut self.pipe;
        self.runtime.block_on(pipe.flush())
    }
}
