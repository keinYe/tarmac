//! The blocking client over a scripted in-memory stream.

use std::collections::VecDeque;
use std::io::{self, Read, Write};

use serde_json::json;
use tarmac_proto::*;

/// Reads come from `script` (an `Err` entry simulates a timeout); writes are recorded.
struct Scripted {
    script: VecDeque<io::Result<Vec<u8>>>,
    written: Vec<u8>,
}

impl Scripted {
    fn new(script: Vec<io::Result<Vec<u8>>>) -> Self {
        Scripted {
            script: script.into(),
            written: Vec::new(),
        }
    }

    fn requests(&self) -> Vec<RequestFrame> {
        let mut decoder = FrameDecoder::<RequestFrame>::new();
        decoder.feed(&self.written);
        std::iter::from_fn(|| decoder.next_frame())
            .map(Result::unwrap)
            .collect()
    }
}

impl Read for Scripted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.script.pop_front() {
            None => Ok(0),
            Some(Err(error)) => Err(error),
            Some(Ok(mut bytes)) => {
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                if n < bytes.len() {
                    self.script.push_front(Ok(bytes.split_off(n)));
                }
                Ok(n)
            }
        }
    }
}

impl Write for Scripted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn result(id: &str, value: serde_json::Value) -> Vec<u8> {
    encode_frame(&ServerFrame::Result(ResultFrame::success(id, value))).unwrap()
}

fn resync() -> ServerEvent {
    ServerEvent::Resync {
        session_id: "S".to_owned(),
        instance_id: "I".to_owned(),
        reason: "r".to_owned(),
    }
}

#[test]
fn ids_increase_and_results_match_by_id_while_events_queue() {
    let event = encode_frame(&ServerFrame::Event(resync())).unwrap();
    let mut first = result("99", json!("stray"));
    first.extend(&event);
    first.extend(result("1", json!("one")));
    let mut client = Client::new(Scripted::new(vec![
        Ok(first),
        Ok(result("2", json!({"desktops": 1}))),
    ]));
    assert_eq!(client.request(Request::List).unwrap(), json!("one"));
    let registered: DesktopRegistered = result_as(
        client
            .request(Request::DesktopRegister {
                app_id: None,
                theme: None,
            })
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        registered,
        DesktopRegistered {
            desktops: 1,
            usage_stats_version: None,
            git_history_version: None,
            terminal_theme_version: None,
        }
    );
    assert_eq!(client.next_event().unwrap(), resync());
    let stream = client.into_inner();
    let ids: Vec<String> = stream
        .requests()
        .into_iter()
        .map(|frame| frame.id)
        .collect();
    assert_eq!(ids, ["1", "2"]);
}

#[test]
fn results_split_across_reads_are_reassembled() {
    let line = result("1", json!(true));
    let script = line.iter().map(|byte| Ok(vec![*byte])).collect();
    let mut client = Client::new(Scripted::new(script));
    assert_eq!(client.request(Request::System).unwrap(), json!(true));
}

#[test]
fn daemon_errors_and_missing_values() {
    let failure = encode_frame(&ServerFrame::Result(ResultFrame::failure(
        "1",
        STALE_SESSION,
    )))
    .unwrap();
    let bare = b"{\"v\":5,\"type\":\"result\",\"id\":\"2\",\"ok\":false}\n".to_vec();
    let empty = b"{\"v\":5,\"type\":\"result\",\"id\":\"3\",\"ok\":true}\n".to_vec();
    let mut client = Client::new(Scripted::new(vec![Ok(failure), Ok(bare), Ok(empty)]));
    assert_eq!(
        client.request(Request::List),
        Err(ClientError::Daemon(STALE_SESSION.to_owned()))
    );
    assert_eq!(
        client.request(Request::List),
        Err(ClientError::Daemon("request failed".to_owned()))
    );
    assert_eq!(
        client.request(Request::List).unwrap(),
        serde_json::Value::Null
    );
    assert!(client.is_open());
}

#[test]
fn v3_and_v4_daemons_are_reported_as_legacy_and_close_the_client() {
    for version in [3u64, 4] {
        let answer = format!(
            r#"{{"v":{version},"type":"result","id":"1","ok":false,"error":"protocol version mismatch"}}"#
        )
        .into_bytes();
        let mut client = Client::new(Scripted::new(vec![Ok([answer, b"\n".to_vec()].concat())]));
        let error = client.request(Request::List).unwrap_err();
        assert!(error.is_legacy_daemon(), "{error:?}");
        assert_eq!(error.legacy_version(), Some(version));
        assert!(!client.is_open());
        assert_eq!(
            client.request(Request::List),
            Err(ClientError::Disconnected)
        );
    }
}

#[test]
fn rejected_results_carry_code_and_message() {
    let answer =
        br#"{"v":5,"type":"result","id":"1","ok":false,"error":"outside-root","message":"path leaves the project"}"#
            .to_vec();
    let mut client = Client::new(Scripted::new(vec![Ok([answer, b"\n".to_vec()].concat())]));
    let error = client.request(Request::List).unwrap_err();
    assert_eq!(
        error,
        ClientError::Rejected {
            code: "outside-root".to_owned(),
            message: "path leaves the project".to_owned()
        }
    );
    assert_eq!(error.code(), Some("outside-root"));
    assert!(client.is_open(), "a rejected request keeps the connection");
}

#[test]
fn other_versions_and_bad_frames_close_the_client() {
    for line in [
        br#"{"v":6,"type":"result","id":"1","ok":true}"#.to_vec(),
        b"\xff\xfe".to_vec(),
        b"{not json".to_vec(),
        br#"{"v":5,"type":"snapshot-part"}"#.to_vec(),
    ] {
        let mut client = Client::new(Scripted::new(vec![Ok([line, b"\n".to_vec()].concat())]));
        let error = client.request(Request::List).unwrap_err();
        assert!(
            matches!(error, ClientError::Decode(_)) && !error.is_legacy_daemon(),
            "{error:?}"
        );
        assert!(!client.is_open());
    }
}

#[test]
fn a_timed_out_read_fails_the_request_and_closes() {
    for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
        let mut client = Client::new(Scripted::new(vec![
            Err(io::Error::from(kind)),
            Ok(result("1", json!(1))),
        ]));
        assert_eq!(client.request(Request::List), Err(ClientError::Timeout));
        assert_eq!(
            client.request(Request::List),
            Err(ClientError::Disconnected)
        );
    }
}

#[test]
fn end_of_stream_and_io_errors_are_reported() {
    let mut client = Client::new(Scripted::new(vec![]));
    assert_eq!(
        client.request(Request::List),
        Err(ClientError::Disconnected)
    );
    let mut client = Client::new(Scripted::new(vec![Err(io::Error::from(
        io::ErrorKind::ConnectionReset,
    ))]));
    assert!(matches!(
        client.request(Request::List),
        Err(ClientError::Io {
            kind: io::ErrorKind::ConnectionReset,
            ..
        })
    ));
    let mut client = Client::new(Scripted::new(vec![
        Err(io::Error::from(io::ErrorKind::Interrupted)),
        Ok(result("1", json!(1))),
    ]));
    assert_eq!(
        client.request(Request::List).unwrap(),
        json!(1),
        "interrupted reads are retried"
    );
}

#[test]
fn oversized_requests_are_refused_before_sending() {
    let mut client = Client::new(Scripted::new(vec![]));
    let request = Request::Input {
        session_id: "S".to_owned(),
        instance_id: "I".to_owned(),
        data: "x".repeat(FRAME_BYTES),
        binary: None,
    };
    assert_eq!(
        client.request(request),
        Err(ClientError::Encode(EncodeError::TooLarge))
    );
    assert!(client.is_open());
    assert!(client.into_inner().written.is_empty());
}

#[test]
fn next_event_reads_until_an_event_arrives() {
    let mut bytes = result("5", json!(null));
    bytes.extend(encode_frame(&ServerFrame::Event(resync())).unwrap());
    let mut client = Client::new(Scripted::new(vec![Ok(bytes)]));
    assert_eq!(client.next_event().unwrap(), resync());
    assert_eq!(client.next_event(), Err(ClientError::Disconnected));
}
