mod common;

use std::time::Duration;

use tarmac_core::{DaemonOptions, SyncMode};
use tarmac_proto::{
    AUTHENTICATION_FAILED, ClientError, PROTOCOL_VERSION, Request, VERSION_MISMATCH,
};
use tarmac_sys::transport::connect;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use common::TestDaemon;

async fn start_authed_daemon() -> TestDaemon {
    TestDaemon::start_with(DaemonOptions {
        require_token: Some(true),
        history_sync_mode: SyncMode::Immediate,
        ..DaemonOptions::default()
    })
    .await
}

#[tokio::test]
async fn valid_token_authenticates_and_allows_requests() {
    let daemon = start_authed_daemon().await;
    assert!(daemon.daemon.token().is_some());
    let (client, _events) = daemon.connect().await;
    let res = client
        .request(Request::List, Duration::from_secs(5))
        .await
        .expect("list succeeds after auth");
    assert_eq!(res, serde_json::json!([]));
    daemon.stop().await;
}

#[tokio::test]
async fn unauthenticated_request_is_rejected_and_closed() {
    let daemon = start_authed_daemon().await;
    let (client, _events) = daemon.connect_raw().await;
    let err = client
        .request(Request::List, Duration::from_secs(5))
        .await
        .expect_err("unauthenticated list must fail");
    assert!(
        matches!(err, ClientError::Disconnected | ClientError::Daemon(_)),
        "unexpected error: {err:?}"
    );
    client
        .wait_for_disconnect(Duration::from_secs(3))
        .await
        .expect("peer closes connection");
    daemon.stop().await;
}

#[tokio::test]
async fn wrong_token_fails_with_authentication_failed_and_closes() {
    let daemon = start_authed_daemon().await;
    let (client, _events) = daemon.connect_raw().await;
    let err = client
        .request(
            Request::Auth {
                token: "wrong-token-0000".to_owned(),
            },
            Duration::from_secs(5),
        )
        .await
        .expect_err("wrong token must fail");
    assert!(
        matches!(&err, ClientError::Daemon(msg) if msg == AUTHENTICATION_FAILED),
        "expected authentication failed, got {err:?}"
    );
    client
        .wait_for_disconnect(Duration::from_secs(3))
        .await
        .expect("wrong auth closes connection");
    daemon.stop().await;
}

#[tokio::test]
async fn authentication_is_scoped_per_connection() {
    let daemon = start_authed_daemon().await;
    let (authed, _) = daemon.connect().await;
    assert!(
        authed
            .request(Request::List, Duration::from_secs(5))
            .await
            .is_ok()
    );

    let (second, _) = daemon.connect_raw().await;
    let err = second
        .request(Request::List, Duration::from_secs(5))
        .await
        .expect_err("second connection must authenticate independently");
    assert!(matches!(
        err,
        ClientError::Disconnected | ClientError::Daemon(_)
    ));

    // Original connection remains usable.
    assert!(
        authed
            .request(Request::List, Duration::from_secs(5))
            .await
            .is_ok()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn protocol_version_mismatch_is_rejected_without_dropping_daemon() {
    let daemon = TestDaemon::start().await;
    for bad_version in [3u64, 99u64] {
        let stream = connect(daemon.daemon.socket_path())
            .await
            .expect("raw connect");
        let (reader, mut writer) = tokio::io::split(stream);
        let line = format!("{{\"v\":{bad_version},\"id\":\"r1\",\"type\":\"list\"}}\n");
        writer.write_all(line.as_bytes()).await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let reply = lines
            .next_line()
            .await
            .expect("read reply")
            .expect("reply frame");
        let val: serde_json::Value = serde_json::from_str(&reply).expect("valid json");
        assert_eq!(val["v"], PROTOCOL_VERSION);
        assert_eq!(val["id"], "r1");
        assert_eq!(val["ok"], false);
        assert_eq!(val["error"], VERSION_MISMATCH);
    }

    // Daemon stays healthy for a real v4 client afterwards.
    let (client, _) = daemon.connect().await;
    assert!(
        client
            .request(Request::List, Duration::from_secs(5))
            .await
            .is_ok()
    );
    daemon.stop().await;
}
