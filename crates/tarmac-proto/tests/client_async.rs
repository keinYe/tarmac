//! Ports of packages/protocol/src/client.test.ts for the tokio client, over an in-memory duplex
//! stream instead of a Unix socket.
#![cfg(feature = "tokio")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tarmac_proto::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, WriteHalf};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio::time::sleep;

const LONG: Duration = Duration::from_secs(5);

struct Server {
    writer: Mutex<Option<WriteHalf<DuplexStream>>>,
}

impl Server {
    async fn send(&self, line: &[u8]) {
        if let Some(writer) = self.writer.lock().await.as_mut() {
            let _ = writer.write_all(line).await;
        }
    }

    async fn reply(&self, id: &str, value: Value) {
        self.send(&encode_frame(&ServerFrame::Result(ResultFrame::success(id, value))).unwrap())
            .await;
    }

    /// Ends the server's side of the connection.
    async fn end(&self) {
        if let Some(mut writer) = self.writer.lock().await.take() {
            let _ = writer.shutdown().await;
        }
    }
}

struct Fixture {
    client: AsyncClient,
    server: Arc<Server>,
    requests: mpsc::UnboundedReceiver<RequestFrame>,
    events: mpsc::UnboundedReceiver<ServerEvent>,
    driver: JoinHandle<Result<(), ClientError>>,
}

fn fixture() -> Fixture {
    let (client_side, server_side) = tokio::io::duplex(64 * 1024);
    let (mut server_reader, server_writer) = tokio::io::split(server_side);
    let server = Arc::new(Server {
        writer: Mutex::new(Some(server_writer)),
    });
    let (forward, requests) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut decoder = FrameDecoder::<RequestFrame>::new();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            while let Some(frame) = decoder.next_frame() {
                if forward.send(frame.unwrap()).is_err() {
                    return;
                }
            }
            match server_reader.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => decoder.feed(&buffer[..read]),
            }
        }
    });
    let (reader, writer) = tokio::io::split(client_side);
    let (client, driver, events) = AsyncClient::new(reader, writer);
    let driver = tokio::spawn(driver.run());
    Fixture {
        client,
        server,
        requests,
        events,
        driver,
    }
}

fn spawn_request(
    client: &AsyncClient,
    request: Request,
    wait: Duration,
) -> JoinHandle<Result<Value, ClientError>> {
    tokio::spawn(client.request(request, wait))
}

async fn settle(
    handles: Vec<JoinHandle<Result<Value, ClientError>>>,
) -> Vec<Result<Value, ClientError>> {
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.unwrap());
    }
    results
}

fn input(data: &str) -> Request {
    Request::Input {
        session_id: "s".to_owned(),
        instance_id: "i".to_owned(),
        data: data.to_owned(),
        binary: None,
    }
}

#[tokio::test]
async fn waiting_for_daemon_shutdown_is_bounded_leaves_a_timed_out_connection_usable_and_handles_prior_disconnect()
 {
    let Fixture {
        client,
        server,
        mut requests,
        ..
    } = fixture();
    let close_next = Arc::new(AtomicBool::new(false));
    let close = close_next.clone();
    tokio::spawn(async move {
        while let Some(frame) = requests.recv().await {
            server.reply(&frame.id, json!("ready")).await;
            if close.load(Ordering::SeqCst) {
                server.end().await;
            }
        }
    });
    assert_eq!(
        client.wait_for_disconnect(Duration::from_millis(15)).await,
        Err(ClientError::ShutdownTimeout)
    );
    assert_eq!(
        client.request(Request::List, LONG).await.unwrap(),
        json!("ready")
    );
    let ended = {
        let client = client.clone();
        tokio::spawn(async move { client.wait_for_disconnect(Duration::from_secs(1)).await })
    };
    close_next.store(true, Ordering::SeqCst);
    client.request(Request::List, LONG).await.unwrap();
    ended.await.unwrap().unwrap();
    client
        .wait_for_disconnect(Duration::from_millis(15))
        .await
        .unwrap();
}

#[tokio::test]
async fn hundred_simultaneous_short_input_requests_are_sent_in_order_with_at_most_eight_in_flight()
{
    let Fixture {
        client,
        server,
        mut requests,
        ..
    } = fixture();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let (in_flight, peak, received) = (in_flight.clone(), peak.clone(), received.clone());
        tokio::spawn(async move {
            while let Some(frame) = requests.recv().await {
                let Request::Input { data, .. } = frame.request else {
                    panic!("expected input")
                };
                received.lock().unwrap().push(data.clone());
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let (server, in_flight) = (server.clone(), in_flight.clone());
                tokio::spawn(async move {
                    sleep(Duration::from_millis(5)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    server.reply(&frame.id, json!(data)).await;
                });
            }
        });
    }
    let values: Vec<String> = (0..100).map(|index| index.to_string()).collect();
    let handles = values
        .iter()
        .map(|data| spawn_request(&client, input(data), LONG))
        .collect();
    let results: Vec<Value> = settle(handles)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        results,
        values.iter().map(|value| json!(value)).collect::<Vec<_>>()
    );
    assert_eq!(*received.lock().unwrap(), values);
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= MAX_IN_FLIGHT && peak > 1, "peak in-flight {peak}");
    assert_eq!(
        client
            .request(input("still-connected"), LONG)
            .await
            .unwrap(),
        json!("still-connected")
    );
}

#[tokio::test]
async fn queue_holds_at_most_1024_waiting_requests_and_close_rejects_every_accepted_request() {
    let Fixture {
        client,
        mut requests,
        ..
    } = fixture();
    let handles: Vec<_> = (0..MAX_QUEUED + MAX_IN_FLIGHT)
        .map(|_| spawn_request(&client, Request::List, LONG))
        .collect();
    assert_eq!(
        client.request(Request::List, LONG).await,
        Err(ClientError::QueueFull)
    );
    sleep(Duration::from_millis(20)).await;
    let mut received = 0;
    while requests.try_recv().is_ok() {
        received += 1;
    }
    assert_eq!(received, MAX_IN_FLIGHT);
    client.close();
    assert!(settle(handles).await.iter().all(Result::is_err));
    assert_eq!(
        client.request(Request::List, LONG).await,
        Err(ClientError::Disconnected)
    );
}

#[tokio::test]
async fn total_encoded_request_frames_are_bounded_to_16_mib_and_budget_is_released_after_replies() {
    let Fixture {
        client,
        server,
        mut requests,
        ..
    } = fixture();
    let large = "x".repeat(6 * 1024 * 1024);
    let first = spawn_request(&client, input(&large), LONG);
    let second = spawn_request(&client, input(&large), LONG);
    assert_eq!(
        client.request(input(&large), LONG).await,
        Err(ClientError::BufferFull)
    );
    let waiting = [
        requests.recv().await.unwrap(),
        requests.recv().await.unwrap(),
    ];
    for frame in &waiting {
        server.reply(&frame.id, json!(true)).await;
    }
    assert_eq!(
        settle(vec![first, second]).await,
        [Ok(json!(true)), Ok(json!(true))]
    );
    let third = spawn_request(&client, input(&large), LONG);
    let frame = requests.recv().await.unwrap();
    server.reply(&frame.id, json!(true)).await;
    assert_eq!(third.await.unwrap(), Ok(json!(true)));
}

#[tokio::test]
async fn an_unsent_request_can_time_out_without_sending_it_or_closing_unrelated_requests() {
    let Fixture {
        client,
        server,
        mut requests,
        ..
    } = fixture();
    let busy: Vec<_> = (0..MAX_IN_FLIGHT)
        .map(|_| spawn_request(&client, Request::List, LONG))
        .collect();
    assert_eq!(
        client
            .request(Request::List, Duration::from_millis(15))
            .await,
        Err(ClientError::TimeoutBeforeSend)
    );
    let mut waiting = Vec::new();
    while let Ok(frame) = requests.try_recv() {
        waiting.push(frame);
    }
    assert_eq!(waiting.len(), MAX_IN_FLIGHT);
    for frame in &waiting {
        server.reply(&frame.id, json!(true)).await;
    }
    assert!(
        settle(busy)
            .await
            .into_iter()
            .all(|result| result == Ok(json!(true)))
    );
    let next = spawn_request(&client, Request::List, LONG);
    let frame = requests.recv().await.unwrap();
    assert!(
        requests.try_recv().is_err(),
        "the timed-out request was never sent"
    );
    server.reply(&frame.id, json!(true)).await;
    assert_eq!(next.await.unwrap(), Ok(json!(true)));
}

#[tokio::test]
async fn an_in_flight_timeout_closes_the_connection_and_rejects_in_flight_and_queued_requests() {
    let Fixture {
        client,
        driver,
        requests: _requests,
        ..
    } = fixture();
    let mut handles = vec![spawn_request(
        &client,
        Request::List,
        Duration::from_millis(15),
    )];
    handles.extend((0..30).map(|_| spawn_request(&client, Request::List, LONG)));
    let results = settle(handles).await;
    assert_eq!(results[0], Err(ClientError::Timeout));
    assert!(results.iter().all(Result::is_err));
    assert_eq!(
        client.request(Request::List, LONG).await,
        Err(ClientError::Disconnected)
    );
    assert_eq!(
        driver.await.unwrap(),
        Ok(()),
        "the driver stops once the client closes"
    );
}

#[tokio::test]
async fn daemon_disconnect_rejects_all_accepted_requests() {
    let Fixture {
        client,
        server,
        mut requests,
        ..
    } = fixture();
    tokio::spawn(async move {
        if requests.recv().await.is_some() {
            server.end().await;
        }
    });
    let handles = (0..50)
        .map(|_| spawn_request(&client, Request::List, LONG))
        .collect();
    assert!(
        settle(handles)
            .await
            .iter()
            .all(|result| *result == Err(ClientError::Disconnected))
    );
}

#[tokio::test]
async fn events_arrive_in_order_and_stray_results_are_ignored() {
    let Fixture {
        client,
        server,
        mut requests,
        mut events,
        ..
    } = fixture();
    let output = |first: u64| ServerEvent::Output {
        session_id: "S".to_owned(),
        instance_id: "I".to_owned(),
        first,
        chunks: vec![b"x".to_vec()],
    };
    let pending = spawn_request(&client, Request::List, LONG);
    let frame = requests.recv().await.unwrap();
    server
        .send(&encode_frame(&ServerFrame::Event(output(1))).unwrap())
        .await;
    server.reply("unknown", json!(0)).await;
    server
        .send(&encode_frame(&ServerFrame::Event(output(2))).unwrap())
        .await;
    server.reply(&frame.id, json!("done")).await;
    assert_eq!(pending.await.unwrap(), Ok(json!("done")));
    assert_eq!(events.recv().await.unwrap(), output(1));
    assert_eq!(events.recv().await.unwrap(), output(2));
}

#[tokio::test]
async fn a_v3_daemon_fails_pending_requests_as_legacy_and_ends_the_driver() {
    let Fixture {
        client,
        server,
        mut requests,
        driver,
        ..
    } = fixture();
    let pending = spawn_request(&client, Request::List, LONG);
    let frame = requests.recv().await.unwrap();
    let answer = format!(
        r#"{{"v":3,"type":"result","id":"{}","ok":false,"error":"protocol version mismatch"}}"#,
        frame.id
    );
    server.send(format!("{answer}\n").as_bytes()).await;
    let error = pending.await.unwrap().unwrap_err();
    assert!(error.is_legacy_daemon(), "{error:?}");
    assert!(driver.await.unwrap().unwrap_err().is_legacy_daemon());
    assert!(client.is_closed());
    assert_eq!(
        client.request(Request::List, LONG).await,
        Err(ClientError::Disconnected)
    );
}

#[tokio::test]
async fn other_versions_close_with_a_version_mismatch() {
    let Fixture {
        client,
        server,
        mut requests,
        driver,
        ..
    } = fixture();
    let pending = spawn_request(&client, Request::List, LONG);
    let frame = requests.recv().await.unwrap();
    server
        .send(
            format!(
                "{{\"v\":6,\"type\":\"result\",\"id\":\"{}\",\"ok\":true}}\n",
                frame.id
            )
            .as_bytes(),
        )
        .await;
    let error = pending.await.unwrap().unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::Decode(DecodeError::VersionMismatch { .. })
        ),
        "{error:?}"
    );
    assert!(driver.await.unwrap().is_err());
}

#[tokio::test]
async fn oversized_requests_fail_without_closing() {
    let Fixture {
        client,
        server,
        mut requests,
        ..
    } = fixture();
    let huge = "x".repeat(FRAME_BYTES);
    assert_eq!(
        client.request(input(&huge), LONG).await,
        Err(ClientError::Encode(EncodeError::TooLarge))
    );
    let pending = spawn_request(&client, Request::List, LONG);
    let frame = requests.recv().await.unwrap();
    server.reply(&frame.id, json!(1)).await;
    assert_eq!(pending.await.unwrap(), Ok(json!(1)));
}
