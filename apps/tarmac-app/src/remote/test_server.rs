//! In-process SSH test server built on `russh::server` for G6 automated tests (`password` +
//! `<home>/.ssh/authorized_keys` public-key auth and full-duplex `/bin/sh -c` exec).

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use russh::keys::{PrivateKey, PublicKeyBase64, ssh_key};
use russh::server::{
    Auth, ChannelOpenHandle, Config, Handler, Msg, Server, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelMsg, MethodSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct TestSshServerOptions {
    pub user: String,
    pub password: String,
    pub home: PathBuf,
    pub env: HashMap<String, String>,
}

pub struct TestSshServer {
    pub port: u16,
    shutdown: Option<oneshot::Sender<()>>,
}

impl TestSshServer {
    pub async fn start(options: TestSshServerOptions) -> Self {
        let mut seed = [0u8; 32];
        let _ = getrandom::fill(&mut seed);
        let keypair = ssh_key::private::Ed25519Keypair::from_seed(&seed);
        let private = PrivateKey::new(ssh_key::private::KeypairData::Ed25519(keypair), "test-host")
            .expect("create ephemeral ed25519 host key");

        let mut methods = MethodSet::empty();
        methods.push(russh::MethodKind::Password);
        methods.push(russh::MethodKind::PublicKey);

        let config = Arc::new(Config {
            methods,
            auth_rejection_time: Duration::from_millis(0),
            auth_rejection_time_initial: Some(Duration::from_millis(0)),
            keys: vec![private],
            ..Config::default()
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test ssh server");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = oneshot::channel::<()>();

        let mut server = TestServerFactory { options };
        tokio::spawn(async move {
            let mut running = server.run_on_socket(config, &listener);
            let shutdown_handle = running.handle();
            tokio::select! {
                _ = &mut running => {}
                _ = rx => {
                    shutdown_handle.shutdown("test complete".to_owned());
                    let _ = tokio::time::timeout(Duration::from_secs(1), running).await;
                }
            }
        });

        Self {
            port,
            shutdown: Some(tx),
        }
    }

    pub fn close(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for TestSshServer {
    fn drop(&mut self) {
        self.close();
    }
}

struct TestServerFactory {
    options: TestSshServerOptions,
}

impl Server for TestServerFactory {
    type Handler = TestClientSession;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        TestClientSession {
            options: self.options.clone(),
        }
    }
}

struct TestClientSession {
    options: TestSshServerOptions,
}

fn authorized_keys_match(home: &Path, verified_blob: &[u8]) -> bool {
    let Ok(raw) = fs::read_to_string(home.join(".ssh").join("authorized_keys")) else {
        return false;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(_ktype) = parts.next() else {
            continue;
        };
        let Some(b64) = parts.next() else {
            continue;
        };
        if let Ok(blob) = STANDARD.decode(b64.as_bytes())
            && blob == verified_blob
        {
            return true;
        }
    }
    false
}

impl Handler for TestClientSession {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == self.options.user && password == self.options.password {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == self.options.user
            && authorized_keys_match(&self.options.home, &key.public_key.public_key_bytes())
        {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        mut channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        let cid = channel.id();
        let handle = session.handle();
        let options = self.options.clone();

        tokio::spawn(async move {
            let mut stdin_tx: Option<mpsc::UnboundedSender<Option<Vec<u8>>>> = None;
            let mut exec_done_rx: Option<oneshot::Receiver<u32>> = None;
            let mut pending_stdin: Vec<Vec<u8>> = Vec::new();
            let mut pending_eof = false;

            loop {
                tokio::select! {
                    biased;
                    code = async {
                        match exec_done_rx.as_mut() {
                            Some(rx) => rx.await.ok(),
                            None => std::future::pending().await,
                        }
                    } => {
                        let status = code.unwrap_or(1);
                        let _ = handle.exit_status_request(cid, status).await;
                        let _ = handle.eof(cid).await;
                        let _ = handle.close(cid).await;
                        break;
                    }
                    maybe_msg = channel.wait() => {
                        let Some(msg) = maybe_msg else {
                            if let Some(tx) = stdin_tx.take() {
                                let _ = tx.send(None);
                            }
                            break;
                        };
                        match msg {
                            ChannelMsg::Data { data } => {
                                if let Some(tx) = &stdin_tx {
                                    let _ = tx.send(Some(data.to_vec()));
                                } else {
                                    pending_stdin.push(data.to_vec());
                                }
                            }
                            ChannelMsg::Eof => {
                                if let Some(tx) = stdin_tx.take() {
                                    let _ = tx.send(None);
                                } else {
                                    pending_eof = true;
                                }
                            }
                            ChannelMsg::Close => {
                                let _ = handle.close(cid).await;
                                break;
                            }
                            ChannelMsg::Exec { want_reply, command } => {
                                if want_reply {
                                    let _ = handle.channel_success(cid).await;
                                }
                                let cmd_str = String::from_utf8_lossy(&command).into_owned();
                                let mut proc_cmd = Command::new("/bin/sh");
                                proc_cmd
                                    .arg("-c")
                                    .arg(&cmd_str)
                                    .current_dir(&options.home)
                                    .env("HOME", &options.home)
                                    .stdin(Stdio::piped())
                                    .stdout(Stdio::piped())
                                    .stderr(Stdio::piped())
                                    .kill_on_drop(true);
                                for (k, v) in &options.env {
                                    proc_cmd.env(k, v);
                                }

                                let Ok(mut child) = proc_cmd.spawn() else {
                                    let _ = handle.extended_data(cid, 1, b"spawn failed\n".as_slice()).await;
                                    let _ = handle.exit_status_request(cid, 127).await;
                                    let _ = handle.eof(cid).await;
                                    let _ = handle.close(cid).await;
                                    break;
                                };

                                let (st_tx, mut st_rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
                                for chunk in pending_stdin.drain(..) {
                                    let _ = st_tx.send(Some(chunk));
                                }
                                if pending_eof {
                                    let _ = st_tx.send(None);
                                } else {
                                    stdin_tx = Some(st_tx);
                                }

                                if let Some(mut child_in) = child.stdin.take() {
                                    tokio::spawn(async move {
                                        while let Some(maybe_bytes) = st_rx.recv().await {
                                            match maybe_bytes {
                                                Some(bytes) => {
                                                    if child_in.write_all(&bytes).await.is_err() {
                                                        break;
                                                    }
                                                }
                                                None => break,
                                            }
                                        }
                                        let _ = child_in.shutdown().await;
                                    });
                                }

                                let out_handle = handle.clone();
                                let out_task = child.stdout.take().map(|mut stdout| {
                                    tokio::spawn(async move {
                                        let mut buf = [0u8; 16 * 1024];
                                        loop {
                                            match stdout.read(&mut buf).await {
                                                Ok(0) | Err(_) => break,
                                                Ok(n) => {
                                                    if out_handle.data(cid, buf[..n].to_vec()).await.is_err() {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    })
                                });

                                let err_handle = handle.clone();
                                let err_task = child.stderr.take().map(|mut stderr| {
                                    tokio::spawn(async move {
                                        let mut buf = [0u8; 8 * 1024];
                                        loop {
                                            match stderr.read(&mut buf).await {
                                                Ok(0) | Err(_) => break,
                                                Ok(n) => {
                                                    if err_handle.extended_data(cid, 1, buf[..n].to_vec()).await.is_err() {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    })
                                });

                                let (done_tx, done_rx) = oneshot::channel();
                                exec_done_rx = Some(done_rx);
                                tokio::spawn(async move {
                                    let code = child
                                        .wait()
                                        .await
                                        .ok()
                                        .and_then(|s| s.code())
                                        .unwrap_or(1) as u32;
                                    if let Some(t) = out_task {
                                        let _ = t.await;
                                    }
                                    if let Some(t) = err_task {
                                        let _ = t.await;
                                    }
                                    let _ = done_tx.send(code);
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn dummy_user_key_authorized_line() -> String {
    "ssh-ed25519 AAAAexisting other@laptop".to_owned()
}
