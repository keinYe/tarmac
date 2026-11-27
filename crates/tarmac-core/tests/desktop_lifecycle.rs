mod common;

use std::time::Duration;

use tarmac_proto::{CreateOptions, DesktopExitResult, DesktopRegistered, Request};
use tokio::time::sleep;

use common::{TestDaemon, create_fake_agent, wait_until};

#[tokio::test]
async fn desktop_exit_with_no_live_sessions_shuts_down() {
    let daemon = TestDaemon::start().await;
    let (client, _) = daemon.connect().await;
    let reg: DesktopRegistered = serde_json::from_value(
        client
            .request(
                Request::DesktopRegister {
                    app_id: Some("desktop-1".to_owned()),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reg.desktops, 1);

    let exit: DesktopExitResult = serde_json::from_value(
        client
            .request(
                Request::DesktopExit { confirmed: None },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(exit, DesktopExitResult::Shutdown);
    daemon.daemon.wait_stopped().await;
}

#[tokio::test]
async fn desktop_exit_with_live_session_requires_confirmation() {
    let daemon = TestDaemon::start().await;
    let (client, _) = daemon.connect().await;
    client
        .request(
            Request::DesktopRegister { app_id: None },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let _session = create_fake_agent(&client, &daemon.work_dir, None, None).await;

    let exit: DesktopExitResult = serde_json::from_value(
        client
            .request(
                Request::DesktopExit {
                    confirmed: Some(false),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(exit, DesktopExitResult::ConfirmationRequired);

    // Daemon must remain responsive.
    assert!(
        client
            .request(Request::List, Duration::from_secs(5))
            .await
            .is_ok()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn desktop_exit_with_confirmed_true_shuts_down_live_session() {
    let daemon = TestDaemon::start().await;
    let (client, _) = daemon.connect().await;
    client
        .request(
            Request::DesktopRegister { app_id: None },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let _session = create_fake_agent(&client, &daemon.work_dir, None, None).await;

    let exit: DesktopExitResult = serde_json::from_value(
        client
            .request(
                Request::DesktopExit {
                    confirmed: Some(true),
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(exit, DesktopExitResult::Shutdown);
    daemon.daemon.wait_stopped().await;
}

#[tokio::test]
async fn desktop_exit_with_another_desktop_returns_detached_and_keeps_daemon_up() {
    let daemon = TestDaemon::start().await;
    let (d1, _) = daemon.connect().await;
    let (d2, _) = daemon.connect().await;
    d1.request(
        Request::DesktopRegister { app_id: None },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let reg2: DesktopRegistered = serde_json::from_value(
        d2.request(
            Request::DesktopRegister { app_id: None },
            Duration::from_secs(5),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(reg2.desktops, 2);

    let exit1: DesktopExitResult = serde_json::from_value(
        d1.request(
            Request::DesktopExit { confirmed: None },
            Duration::from_secs(5),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(exit1, DesktopExitResult::Detached);

    assert!(
        d2.request(Request::List, Duration::from_secs(5))
            .await
            .is_ok()
    );
    daemon.stop().await;
}

#[tokio::test]
async fn disconnecting_first_desktop_makes_second_require_confirmation() {
    let daemon = TestDaemon::start().await;
    let (d1, _) = daemon.connect().await;
    let (d2, _) = daemon.connect().await;
    d1.request(
        Request::DesktopRegister { app_id: None },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    d2.request(
        Request::DesktopRegister { app_id: None },
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let _session = create_fake_agent(&client_or(&d2), &daemon.work_dir, None, None).await;

    d1.close();
    // Wait until daemon drops peer 1 from its map so d2 is sole remaining desktop.
    sleep(Duration::from_millis(80)).await;
    wait_until(Duration::from_secs(3), || {
        let d2 = d2.clone();
        async move {
            let exit: DesktopExitResult = serde_json::from_value(
                d2.request(
                    Request::DesktopExit { confirmed: None },
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            exit == DesktopExitResult::ConfirmationRequired
        }
    })
    .await;

    daemon.stop().await;
}

fn client_or(c: &tarmac_proto::AsyncClient) -> tarmac_proto::AsyncClient {
    c.clone()
}

#[tokio::test]
async fn desktop_exit_while_create_in_flight_requires_confirmation() {
    let daemon = TestDaemon::start().await;
    let (d1, _) = daemon.connect().await;
    let (d2, _) = daemon.connect().await;
    d1.request(
        Request::DesktopRegister { app_id: None },
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    // Queue `Create` first and yield briefly so the frame hits the daemon socket before `DesktopExit`.
    let create_fut = d2.request(
        Request::Create {
            options: CreateOptions {
                command: "node".to_owned(),
                args: vec![common::fake_agent_path().display().to_string()],
                cwd: daemon.work_dir.display().to_string(),
                cols: 80,
                rows: 24,
                env: None,
                provider: None,
                origin: None,
            },
        },
        Duration::from_secs(5),
    );
    tokio::pin!(create_fut);
    tokio::select! {
        _ = &mut create_fut => {}
        _ = sleep(Duration::from_millis(2)) => {}
    }

    let exit: DesktopExitResult = serde_json::from_value(
        d1.request(
            Request::DesktopExit { confirmed: None },
            Duration::from_secs(5),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(exit, DesktopExitResult::ConfirmationRequired);

    let _ = create_fut.await;
    daemon.stop().await;
}
