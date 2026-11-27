use crate::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

pub(super) type Stream = tokio::net::UnixStream;

pub(super) struct Listener(tokio::net::UnixListener);

impl Listener {
    pub(super) async fn bind(address: &str) -> Result<Self, Error> {
        let path = Path::new(address);
        recover_stale(path).await?;
        let listener = tokio::net::UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(Self(listener))
    }

    pub(super) async fn accept(&mut self) -> io::Result<Stream> {
        Ok(self.0.accept().await?.0)
    }
}

/// Removes a socket file left behind by a daemon that is gone. Every other state of the path is
/// either fine (nothing there) or an error that leaves the path untouched.
async fn recover_stale(path: &Path) -> Result<(), Error> {
    let before = match fs::symlink_metadata(path) {
        Ok(before) => before,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !before.file_type().is_socket() || before.uid() != crate::unix::current_uid() {
        return Err(Error::NotOwnedSocket);
    }
    // A non-blocking connect to a Unix socket settles at once: refused or missing means stale.
    match tokio::net::UnixStream::connect(path).await {
        Ok(_) => return Err(Error::ActiveListener),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) => {}
        Err(error) => return Err(Error::LivenessUnknown(error)),
    }
    let after = match fs::symlink_metadata(path) {
        Ok(after) => after,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if after.dev() != before.dev() || after.ino() != before.ino() {
        return Err(Error::SocketChanged);
    }
    fs::remove_file(path)?;
    Ok(())
}

pub(super) async fn connect(address: &str) -> io::Result<Stream> {
    tokio::net::UnixStream::connect(address).await
}

pub(super) struct BlockingStream(std::os::unix::net::UnixStream);

impl BlockingStream {
    pub(super) fn connect(address: &str) -> io::Result<Self> {
        Ok(Self(std::os::unix::net::UnixStream::connect(address)?))
    }

    pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SO_RCVTIMEO expiry surfaces as EAGAIN; report it as Windows does.
        self.0.read(buf).map_err(|error| match error.kind() {
            io::ErrorKind::WouldBlock => io::Error::new(io::ErrorKind::TimedOut, error),
            _ => error,
        })
    }

    pub(super) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
