#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tarmac_core::{Daemon, DaemonOptions, SyncMode};
use tarmac_proto::{
    AsyncClient, ClientError, CreateOptions, HookEnvelope, Provider, Request, ServerEvent,
    SessionInfo,
};
use tarmac_sys::transport::{LocalStream, connect};
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::sleep;

pub struct TestDaemon {
    pub _dir: TempDir,
    pub data_dir: PathBuf,
    pub work_dir: PathBuf,
    pub daemon: Arc<Daemon>,
}

impl TestDaemon {
    pub async fn start() -> Self {
        Self::start_with(DaemonOptions {
            history_sync_mode: SyncMode::Immediate,
            ..DaemonOptions::default()
        })
        .await
    }

    pub async fn start_with(options: DaemonOptions) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        Self::start_in_tempdir(temp, options).await
    }

    pub async fn start_in_tempdir(temp: TempDir, mut options: DaemonOptions) -> Self {
        let data_dir = temp.path().join("data");
        let work_dir = temp.path().join("work");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");
        std::fs::create_dir_all(&work_dir).expect("create work_dir");
        if options.home_dir.is_none() {
            let fake_home = temp.path().join("home");
            std::fs::create_dir_all(&fake_home).expect("create fake_home");
            options.home_dir = Some(fake_home);
        }
        let daemon = Daemon::new(&data_dir, options).expect("daemon new");
        daemon.start().await.expect("daemon start");
        Self {
            _dir: temp,
            data_dir,
            work_dir,
            daemon,
        }
    }

    pub async fn connect_raw(&self) -> (AsyncClient, UnboundedReceiver<ServerEvent>) {
        let stream: LocalStream = connect(self.daemon.socket_path())
            .await
            .expect("connect socket");
        let (reader, writer) = tokio::io::split(stream);
        let (client, driver, events) = AsyncClient::new(reader, writer);
        tokio::spawn(async move {
            let _ = driver.run().await;
        });
        (client, events)
    }

    pub async fn connect(&self) -> (AsyncClient, UnboundedReceiver<ServerEvent>) {
        let (client, events) = self.connect_raw().await;
        if let Some(token) = self.daemon.token() {
            client
                .request(
                    Request::Auth {
                        token: token.to_owned(),
                    },
                    Duration::from_secs(5),
                )
                .await
                .expect("auth succeeds");
        }
        (client, events)
    }

    pub async fn stop(&self) {
        self.daemon.stop().await;
    }
}

pub fn fake_agent_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/fake-agent.mjs")
}

pub async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred().await {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met within {timeout:?}");
}

pub fn create_fake_agent_options(
    cwd: &Path,
    extra_env: Option<BTreeMap<String, String>>,
    provider: Option<Provider>,
) -> CreateOptions {
    let mut env = BTreeMap::new();
    env.insert(
        "CLAUDE_CONFIG_DIR".to_owned(),
        cwd.join("isolated-claude").display().to_string(),
    );
    env.insert(
        "CODEX_HOME".to_owned(),
        cwd.join("isolated-codex").display().to_string(),
    );
    env.insert(
        "KIMI_CODE_HOME".to_owned(),
        cwd.join("isolated-kimi").display().to_string(),
    );
    if let Some(extra) = extra_env {
        for (k, v) in extra {
            env.insert(k, v);
        }
    }
    CreateOptions {
        command: "node".to_owned(),
        args: vec![fake_agent_path().display().to_string()],
        cwd: cwd.display().to_string(),
        cols: 80,
        rows: 24,
        env: Some(env),
        provider,
        origin: None,
    }
}

pub async fn create_fake_agent(
    client: &AsyncClient,
    cwd: &Path,
    extra_env: Option<BTreeMap<String, String>>,
    provider: Option<Provider>,
) -> SessionInfo {
    let val = client
        .request(
            Request::Create {
                options: create_fake_agent_options(cwd, extra_env, provider),
            },
            // Generous: the workspace's tests run in parallel and can slow the daemon down.
            Duration::from_secs(30),
        )
        .await
        .expect("create succeeds");
    serde_json::from_value(val).expect("SessionInfo")
}

pub async fn list_all(client: &AsyncClient) -> Vec<SessionInfo> {
    let val = client
        .request(Request::List, Duration::from_secs(5))
        .await
        .expect("list succeeds");
    serde_json::from_value(val).expect("Vec<SessionInfo>")
}

pub async fn session_of(client: &AsyncClient, session_id: &str) -> SessionInfo {
    list_all(client)
        .await
        .into_iter()
        .find(|s| s.session_id == session_id)
        .unwrap_or_else(|| panic!("session {session_id} missing from list"))
}

pub fn drain_events(rx: &mut UnboundedReceiver<ServerEvent>, into: &mut Vec<ServerEvent>) {
    while let Ok(ev) = rx.try_recv() {
        into.push(ev);
    }
}

pub async fn attach_and_catch_up(
    client: &AsyncClient,
    rx: &mut UnboundedReceiver<ServerEvent>,
    session_id: &str,
    instance_id: &str,
) -> (SessionInfo, u64, Vec<ServerEvent>) {
    let info: SessionInfo = serde_json::from_value(
        client
            .request(
                Request::Attach {
                    session_id: session_id.to_owned(),
                    instance_id: instance_id.to_owned(),
                    if_free: None,
                },
                Duration::from_secs(5),
            )
            .await
            .expect("attach succeeds"),
    )
    .expect("SessionInfo");

    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut snapshot_seq = None;
    while Instant::now() < deadline {
        drain_events(rx, &mut events);
        for ev in &events {
            if let ServerEvent::Snapshot {
                session_id: sid,
                seq,
                ..
            } = ev
                && sid == session_id
            {
                snapshot_seq = Some(*seq);
            }
        }
        if snapshot_seq.is_some() {
            break;
        }
        sleep(Duration::from_millis(15)).await;
    }
    let snap_seq = snapshot_seq.expect("expected snapshot after attach");
    let mut last_seq = snap_seq;
    for ev in &events {
        match ev {
            ServerEvent::Output {
                session_id: sid,
                first,
                chunks,
                ..
            } if sid == session_id && !chunks.is_empty() => {
                last_seq = last_seq.max(first + chunks.len() as u64 - 1);
            }
            ServerEvent::Resize {
                session_id: sid,
                seq,
                ..
            } if sid == session_id => {
                last_seq = last_seq.max(*seq);
            }
            _ => {}
        }
    }
    client
        .request(
            Request::Ack {
                session_id: session_id.to_owned(),
                instance_id: instance_id.to_owned(),
                seq: last_seq,
            },
            Duration::from_secs(5),
        )
        .await
        .expect("ack succeeds");
    (info, last_seq, events)
}

pub fn event_output_text(events: &[ServerEvent], session_id: &str) -> String {
    let mut out = String::new();
    for ev in events {
        if let ServerEvent::Output {
            session_id: sid,
            chunks,
            ..
        } = ev
            && sid == session_id
        {
            for chunk in chunks {
                out.push_str(&String::from_utf8_lossy(chunk));
            }
        }
    }
    out
}

pub fn make_hook(
    info: &SessionInfo,
    event_id: &str,
    provider: Provider,
    name: &str,
    extra: Value,
) -> HookEnvelope {
    let mut payload = extra.as_object().cloned().unwrap_or_default();
    payload.insert("hook_event_name".to_owned(), json!(name));
    HookEnvelope {
        event_id: event_id.to_owned(),
        session_id: info.session_id.clone(),
        instance_id: info.instance_id.clone(),
        provider,
        agent_pid: Some(info.pid),
        hook_pid: None,
        hook_started_at: None,
        payload,
    }
}

pub fn is_remote_err(err: &ClientError, expected: &str) -> bool {
    matches!(err, ClientError::Daemon(msg) if msg == expected)
}
