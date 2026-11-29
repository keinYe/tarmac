use super::*;
use crate::test_support::temp_dir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// A per-test address: the data directory socket on POSIX, a unique pipe name on Windows.
fn address(dir: &std::path::Path) -> String {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_string_lossy();
        format!("\\\\.\\pipe\\tarmac-sys-test-{name}")
    } else {
        dir.join("daemon.sock").to_string_lossy().into_owned()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn listen_and_connect_round_trip() {
    let dir = temp_dir();
    let address = address(dir.path());
    let mut listener = LocalListener::bind(&address).await.unwrap();
    let server = tokio::spawn(async move {
        let stream = listener.accept().await.unwrap();
        let mut lines = BufReader::new(stream);
        let mut line = String::new();
        lines.read_line(&mut line).await.unwrap();
        lines
            .get_mut()
            .write_all(format!("echo {line}").as_bytes())
            .await
            .unwrap();
        lines.get_mut().flush().await.unwrap();
        listener
    });
    let mut client = BufReader::new(connect(&address).await.unwrap());
    client.get_mut().write_all(b"ping\n").await.unwrap();
    let mut reply = String::new();
    client.read_line(&mut reply).await.unwrap();
    assert_eq!(reply, "echo ping\n");
    drop(server.await.unwrap());
}

#[tokio::test(flavor = "current_thread")]
async fn blocking_client_talks_to_the_async_listener_and_times_out_reads() {
    let dir = temp_dir();
    let address = address(dir.path());
    let mut listener = LocalListener::bind(&address).await.unwrap();
    let client_address = address.clone();
    let client = std::thread::spawn(move || {
        let mut stream =
            connect_blocking(&client_address, Some(Duration::from_millis(100))).unwrap();
        stream.write_all(b"hello\n").unwrap();
        stream.flush().unwrap();
        let mut reply = [0u8; 3];
        stream.read_exact(&mut reply).unwrap();
        // The server sends nothing more but keeps the connection open.
        let timed_out = stream.read(&mut [0u8; 1]).unwrap_err();
        assert!(stream.set_read_timeout(Some(Duration::ZERO)).is_err());
        stream.write_all(b"done\n").unwrap();
        (reply, timed_out.kind())
    });
    let stream = listener.accept().await.unwrap();
    let mut lines = BufReader::new(stream);
    let mut line = String::new();
    lines.read_line(&mut line).await.unwrap();
    assert_eq!(line, "hello\n");
    lines.get_mut().write_all(b"ok\n").await.unwrap();
    line.clear();
    lines.read_line(&mut line).await.unwrap();
    assert_eq!(line, "done\n");
    let (reply, kind) = client.join().unwrap();
    assert_eq!(&reply, b"ok\n");
    assert_eq!(kind, io::ErrorKind::TimedOut);
}

#[tokio::test(flavor = "current_thread")]
async fn connecting_without_a_listener_fails() {
    let dir = temp_dir();
    let address = address(dir.path());
    assert!(connect(&address).await.is_err());
    tokio::task::spawn_blocking(move || assert!(connect_blocking(&address, None).is_err()))
        .await
        .unwrap();
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    #[tokio::test(flavor = "current_thread")]
    async fn the_socket_is_private() {
        let dir = temp_dir();
        let address = address(dir.path());
        let _listener = LocalListener::bind(&address).await.unwrap();
        assert_eq!(
            fs::metadata(&address).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// Leaves a socket file whose listener is gone. Closing the listener is not enough by
    /// itself: a process another test spawns at that moment holds a copy of the descriptor
    /// between fork and exec, and the socket keeps accepting until that child execs. Wait until
    /// connecting is refused, so the socket is really stale.
    fn stale_socket(address: &str) {
        drop(std::os::unix::net::UnixListener::bind(address).unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(address).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the closed listener still accepts"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stale_owned_socket_is_replaced() {
        let dir = temp_dir();
        let address = address(dir.path());
        // A listener that is gone leaves its socket file behind.
        stale_socket(&address);
        assert!(
            fs::symlink_metadata(&address)
                .unwrap()
                .file_type()
                .is_socket()
        );
        let mut listener = LocalListener::bind(&address).await.unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
        connect(&address).await.unwrap();
        accepted.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_active_listener_keeps_its_socket() {
        let dir = temp_dir();
        let address = address(dir.path());
        let _first = LocalListener::bind(&address).await.unwrap();
        assert!(matches!(
            LocalListener::bind(&address).await,
            Err(crate::Error::ActiveListener)
        ));
        assert!(
            fs::symlink_metadata(&address)
                .unwrap()
                .file_type()
                .is_socket(),
            "the live socket stays"
        );
        connect(&address).await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_that_are_not_sockets_are_never_removed() {
        let dir = temp_dir();
        let address = address(dir.path());
        fs::write(&address, "user data").unwrap();
        assert!(matches!(
            LocalListener::bind(&address).await,
            Err(crate::Error::NotOwnedSocket)
        ));
        assert_eq!(fs::read_to_string(&address).unwrap(), "user data");

        fs::remove_file(&address).unwrap();
        let elsewhere = dir.path().join("other.sock");
        drop(std::os::unix::net::UnixListener::bind(&elsewhere).unwrap());
        std::os::unix::fs::symlink(&elsewhere, &address).unwrap();
        assert!(
            matches!(
                LocalListener::bind(&address).await,
                Err(crate::Error::NotOwnedSocket)
            ),
            "a symlink is not adopted"
        );
        assert!(
            fs::symlink_metadata(&address)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(elsewhere.exists());
    }
}
