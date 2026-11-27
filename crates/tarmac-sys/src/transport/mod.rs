//! Local transport between the daemon and its clients: a Unix socket on POSIX, a named pipe on
//! Windows. Addresses come from the caller (`tarmac-proto` computes them); this module only
//! listens and connects.

use std::io::{self, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

/// The daemon's listening endpoint.
pub struct LocalListener {
    inner: imp::Listener,
}

impl LocalListener {
    /// Listens on `address`. Must be called within a tokio runtime with I/O enabled.
    ///
    /// POSIX: a leftover socket file is removed only when it is a socket owned by the current
    /// user with no listener behind it, and did not change while that was checked; anything else
    /// at the path is an error and stays untouched. The new socket is made 0600. The caller holds
    /// the data directory lease and has verified its runtime marker before calling this.
    ///
    /// Windows: the pipe is created as the first instance, so a second daemon gets
    /// [`crate::Error::AddressInUse`]; the pipe vanishes with its process.
    pub async fn bind(address: &str) -> Result<Self, crate::Error> {
        Ok(Self {
            inner: imp::Listener::bind(address).await?,
        })
    }

    /// Waits for the next client.
    pub async fn accept(&mut self) -> io::Result<LocalStream> {
        Ok(LocalStream {
            inner: self.inner.accept().await?,
        })
    }
}

/// An async connection, from either side.
pub struct LocalStream {
    inner: imp::Stream,
}

/// Connects to `address`. Must be called within a tokio runtime with I/O (and, on Windows, time)
/// enabled. Windows retries a busy pipe for up to one second.
pub async fn connect(address: &str) -> io::Result<LocalStream> {
    Ok(LocalStream {
        inner: imp::connect(address).await?,
    })
}

impl AsyncRead for LocalStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A blocking connection for short-lived CLI processes (hooks, statusLine, ctl).
pub struct BlockingStream {
    inner: imp::BlockingStream,
}

/// Connects to `address` without an async runtime. With `read_timeout`, a read that waits longer
/// fails with [`io::ErrorKind::TimedOut`] on every platform.
pub fn connect_blocking(
    address: &str,
    read_timeout: Option<Duration>,
) -> io::Result<BlockingStream> {
    let stream = BlockingStream {
        inner: imp::BlockingStream::connect(address)?,
    };
    stream.set_read_timeout(read_timeout)?;
    Ok(stream)
}

impl BlockingStream {
    /// `None` waits forever; a zero duration is rejected as invalid input.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout == Some(Duration::ZERO) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read timeout must be positive",
            ));
        }
        self.inner.set_read_timeout(timeout)
    }
}

impl Read for BlockingStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for BlockingStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests;
