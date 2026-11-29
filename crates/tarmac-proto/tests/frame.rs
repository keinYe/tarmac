//! Framing and decode errors (spec section 2.2).

use serde_json::json;
use tarmac_proto::*;

fn list(id: &str) -> Vec<u8> {
    encode_frame(&RequestFrame {
        id: id.to_owned(),
        request: Request::List,
    })
    .unwrap()
}

fn drain(decoder: &mut FrameDecoder<RequestFrame>) -> Vec<Result<RequestFrame, DecodeError>> {
    std::iter::from_fn(|| decoder.next_frame()).collect()
}

#[test]
fn encode_rejects_frames_above_eight_mib_including_the_newline() {
    // {"v":5,"id":"1","type":"input","sessionId":"S","instanceId":"I","data":"..."} + newline
    let overhead = encode_frame(&RequestFrame {
        id: "1".to_owned(),
        request: Request::Input {
            session_id: "S".to_owned(),
            instance_id: "I".to_owned(),
            data: String::new(),
            binary: None,
        },
    })
    .unwrap()
    .len();
    let frame = |data_len: usize| RequestFrame {
        id: "1".to_owned(),
        request: Request::Input {
            session_id: "S".to_owned(),
            instance_id: "I".to_owned(),
            data: "x".repeat(data_len),
            binary: None,
        },
    };
    assert_eq!(
        encode_frame(&frame(FRAME_BYTES - overhead)).unwrap().len(),
        FRAME_BYTES
    );
    assert_eq!(
        encode_frame(&frame(FRAME_BYTES - overhead + 1)),
        Err(EncodeError::TooLarge)
    );
}

#[test]
fn half_frames_wait_for_the_rest() {
    let line = list("1");
    let mut decoder = FrameDecoder::<RequestFrame>::new();
    for byte in &line[..line.len() - 1] {
        decoder.feed(std::slice::from_ref(byte));
        assert!(decoder.next_frame().is_none());
    }
    decoder.feed(b"\n");
    let frame = decoder.next_frame().unwrap().unwrap();
    assert_eq!(
        frame,
        RequestFrame {
            id: "1".to_owned(),
            request: Request::List
        }
    );
    assert!(decoder.next_frame().is_none());
    assert_eq!(decoder.buffered(), 0);
}

#[test]
fn several_frames_in_one_chunk_and_frames_split_across_chunks() {
    let mut bytes = Vec::new();
    for id in ["1", "2", "3"] {
        bytes.extend(list(id));
    }
    let tail = list("4");
    bytes.extend(&tail[..5]);
    let mut decoder = FrameDecoder::<RequestFrame>::new();
    decoder.feed(&bytes);
    let ids: Vec<String> = drain(&mut decoder)
        .into_iter()
        .map(|frame| frame.unwrap().id)
        .collect();
    assert_eq!(ids, ["1", "2", "3"]);
    assert_eq!(decoder.buffered(), 5);
    // The rest of frame 4 sticks to frame 5.
    let mut rest = tail[5..].to_vec();
    rest.extend(list("5"));
    decoder.feed(&rest);
    let ids: Vec<String> = drain(&mut decoder)
        .into_iter()
        .map(|frame| frame.unwrap().id)
        .collect();
    assert_eq!(ids, ["4", "5"]);
}

#[test]
fn an_unterminated_line_is_rejected_as_soon_as_it_reaches_the_limit() {
    let mut decoder = FrameDecoder::<RequestFrame>::new();
    let chunk = vec![b'x'; 1024 * 1024];
    for _ in 0..7 {
        decoder.feed(&chunk);
        assert!(decoder.next_frame().is_none());
    }
    decoder.feed(&chunk[..1024 * 1024 - 1]);
    assert!(
        decoder.next_frame().is_none(),
        "8 MiB - 1 bytes may still end with a newline"
    );
    decoder.feed(b"x");
    assert_eq!(decoder.next_frame(), Some(Err(DecodeError::TooLarge)));
    assert_eq!(
        decoder.buffered(),
        FRAME_BYTES,
        "nothing beyond the limit is kept waiting"
    );
}

#[test]
fn a_terminated_line_above_the_limit_is_rejected() {
    let mut decoder = FrameDecoder::<RequestFrame>::new();
    let mut line = vec![b'x'; FRAME_BYTES];
    line.push(b'\n');
    // Fed at once, so the newline arrives with the oversized line.
    decoder.feed(&line);
    decoder.feed(&list("2"));
    assert_eq!(decoder.next_frame(), Some(Err(DecodeError::TooLarge)));
}

#[test]
fn a_frame_of_exactly_the_limit_is_accepted() {
    let base = list("1");
    // Pad with whitespace inside the JSON line: still a valid frame of FRAME_BYTES with newline.
    let mut line = base[..base.len() - 1].to_vec();
    line.resize(FRAME_BYTES - 1, b' ');
    line.push(b'\n');
    let mut decoder = FrameDecoder::<RequestFrame>::new();
    decoder.feed(&line);
    assert_eq!(decoder.next_frame().unwrap().unwrap().id, "1");
}

#[test]
fn non_utf8_and_invalid_json_have_their_own_errors() {
    assert_eq!(
        RequestFrame::decode(b"{\"v\":5,\"id\":\"\xff\"}"),
        Err(DecodeError::NotUtf8)
    );
    assert!(matches!(
        RequestFrame::decode(b"{\"v\":5,"),
        Err(DecodeError::Json(_))
    ));
    assert!(matches!(
        RequestFrame::decode(b"[1,2]"),
        Err(DecodeError::Json(_))
    ));
    assert!(matches!(
        RequestFrame::decode(b""),
        Err(DecodeError::Json(_))
    ));
    assert!(matches!(
        ServerFrame::decode(b"\xc3\x28"),
        Err(DecodeError::NotUtf8)
    ));
    assert!(matches!(
        ServerFrame::decode(b"null"),
        Err(DecodeError::Json(_))
    ));
    // Deep nesting is an error, not a stack overflow.
    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    assert!(matches!(
        RequestFrame::decode(deep.as_bytes()),
        Err(DecodeError::Json(_))
    ));
}

#[test]
fn unknown_types_are_errors_with_the_request_id() {
    let error = RequestFrame::decode(br#"{"v":5,"id":"9","type":"snapshot-part"}"#).unwrap_err();
    assert_eq!(
        error,
        DecodeError::UnknownType {
            id: Some("9".to_owned()),
            kind: "snapshot-part".to_owned()
        }
    );
    assert_eq!(
        error.reply(),
        Some(ResultFrame::failure("9", UNKNOWN_REQUEST_TYPE))
    );
    // v4 has no snapshot-part events either.
    let error =
        ServerFrame::decode(br#"{"v":5,"type":"snapshot-part","sessionId":"S"}"#).unwrap_err();
    assert!(matches!(error, DecodeError::UnknownType { id: None, .. }));
    let error = RequestFrame::decode(br#"{"v":5,"id":"9"}"#).unwrap_err();
    assert!(matches!(error, DecodeError::Field { id: Some(_), .. }));
}

#[test]
fn missing_or_mistyped_fields_are_errors_with_the_request_id() {
    for line in [
        r#"{"v":5,"id":"5","type":"auth"}"#,
        r#"{"v":5,"id":"5","type":"auth","token":42}"#,
        r#"{"v":5,"id":"5","type":"ack","sessionId":"S","instanceId":"I","seq":-1}"#,
        r#"{"v":5,"id":"5","type":"resize","sessionId":"S","instanceId":"I","cols":1.5,"rows":2}"#,
        r#"{"v":5,"id":"5","type":"remote-key","sessionId":"S","instanceId":"I","expectPid":2,"keys":["Tab"]}"#,
        r#"{"v":5,"id":"5","type":"upload","sessionId":"S","instanceId":"I","uploadId":"u","kind":"bmp","part":0,"parts":1,"data":""}"#,
        r#"{"v":5,"id":"5","type":"create","options":{"command":"sh"}}"#,
        r#"{"v":5,"id":"5","type":42}"#,
    ] {
        let error = RequestFrame::decode(line.as_bytes()).unwrap_err();
        assert!(
            matches!(&error, DecodeError::Field { id: Some(id), .. } if id == "5"),
            "{line}: {error:?}"
        );
        let reply = error.reply().unwrap();
        assert_eq!((reply.id.as_str(), reply.ok), ("5", false));
    }
}

#[test]
fn request_ids_are_strings_of_one_to_sixty_four_characters() {
    let frame = |id: serde_json::Value| {
        serde_json::to_vec(&json!({"v":5, "id": id, "type": "list"})).unwrap()
    };
    assert!(RequestFrame::decode(&frame(json!("x".repeat(64)))).is_ok());
    assert!(
        RequestFrame::decode(&frame(json!("é".repeat(64)))).is_ok(),
        "characters, not bytes"
    );
    for bad in [json!("x".repeat(65)), json!(""), json!(1), json!(null)] {
        let error = RequestFrame::decode(&frame(bad)).unwrap_err();
        assert!(matches!(error, DecodeError::Field { id: None, .. }));
        assert_eq!(error.reply(), None, "no id to answer");
    }
    let missing = RequestFrame::decode(br#"{"v":5,"type":"list"}"#).unwrap_err();
    assert!(matches!(missing, DecodeError::Field { id: None, .. }));
}

#[test]
fn versions_three_and_four_are_legacy_peers_and_others_a_mismatch() {
    for version in [3, 4] {
        let line = format!(r#"{{"v":{version},"id":"1","type":"list"}}"#);
        let error = RequestFrame::decode(line.as_bytes()).unwrap_err();
        assert_eq!(
            error,
            DecodeError::LegacyVersion {
                id: Some("1".to_owned()),
                version
            }
        );
        assert_eq!(error.reply(), Some(ResultFrame::version_mismatch("1")));
    }
    for (v, found) in [
        ("6", Some(json!(6))),
        ("0", Some(json!(0))),
        ("\"5\"", Some(json!("5"))),
        ("5.5", Some(json!(5.5))),
    ] {
        let line = format!(r#"{{"v":{v},"id":"2","type":"list"}}"#);
        let error = RequestFrame::decode(line.as_bytes()).unwrap_err();
        assert_eq!(
            error,
            DecodeError::VersionMismatch {
                id: Some("2".to_owned()),
                found
            }
        );
        let reply = error.reply().unwrap();
        assert_eq!(reply.error.as_deref(), Some(VERSION_MISMATCH));
        assert_eq!(reply.protocol, Some(5));
    }
    let error = RequestFrame::decode(br#"{"id":"2","type":"list"}"#).unwrap_err();
    assert_eq!(
        error,
        DecodeError::VersionMismatch {
            id: Some("2".to_owned()),
            found: None
        }
    );
    // A v3 daemon's answer, a v3 event and a v4 (0.3.0) daemon's answer, as a v5 client sees them.
    let answer =
        br#"{"v":3,"type":"result","id":"1","ok":false,"error":"protocol version mismatch"}"#;
    assert_eq!(
        ServerFrame::decode(answer),
        Err(DecodeError::LegacyVersion {
            id: Some("1".to_owned()),
            version: 3
        })
    );
    let event = br#"{"v":3,"type":"snapshot-part","sessionId":"S","instanceId":"I","seq":1,"part":1,"data":""}"#;
    assert_eq!(
        ServerFrame::decode(event),
        Err(DecodeError::LegacyVersion {
            id: None,
            version: 3
        })
    );
    let v4 = br#"{"v":4,"type":"result","id":"7","ok":false,"error":"protocol version mismatch","protocol":4}"#;
    assert_eq!(
        ServerFrame::decode(v4),
        Err(DecodeError::LegacyVersion {
            id: Some("7".to_owned()),
            version: 4
        })
    );
    assert!(matches!(
        ServerFrame::decode(br#"{"v":2,"type":"result"}"#),
        Err(DecodeError::VersionMismatch { .. })
    ));
}

#[test]
fn errors_without_an_id_have_no_reply() {
    for error in [
        DecodeError::TooLarge,
        DecodeError::NotUtf8,
        DecodeError::Json("x".to_owned()),
    ] {
        assert_eq!(error.id(), None);
        assert_eq!(error.reply(), None);
    }
    assert_eq!(DecodeError::TooLarge.to_string(), "frame exceeds limit");
    assert_eq!(EncodeError::TooLarge.to_string(), "frame exceeds limit");
}

#[test]
fn unknown_fields_are_ignored() {
    let line =
        br#"{"v":5,"id":"1","type":"attach","sessionId":"S","instanceId":"I","future":{"x":1}}"#;
    let frame = RequestFrame::decode(line).unwrap();
    assert_eq!(
        frame.request,
        Request::Attach {
            session_id: "S".to_owned(),
            instance_id: "I".to_owned(),
            if_free: None
        }
    );
    let line = br#"{"v":5,"type":"result","id":"1","ok":true,"value":null,"extra":true}"#;
    assert_eq!(
        ServerFrame::decode(line).unwrap(),
        ServerFrame::Result(ResultFrame {
            id: "1".to_owned(),
            ok: true,
            value: None,
            error: None,
            message: None,
            protocol: None
        })
    );
}

#[test]
fn limits_and_validators_match_v3() {
    assert_eq!(FRAME_BYTES, 8 * 1024 * 1024);
    assert_eq!(HOOK_BYTES, 4 * 1024 * 1024);
    assert_eq!(UNACKED_OUTPUT_BYTES, 2 * 1024 * 1024);
    assert_eq!(HOOK_TIMEOUT.as_millis(), 500);
    assert_eq!(SCROLLBACK_LINES, 2000);
    assert_eq!(REMOTE_TEXT_BYTES, 1024 * 1024);
    assert_eq!(REMOTE_SCREEN_LINES, 2000);
    assert_eq!(
        (UPLOAD_PART_BYTES, UPLOAD_MAX_BYTES),
        (1024 * 1024, 20 * 1024 * 1024)
    );
    assert_eq!(SESSION_BUSY, "session controlled by another connection");
    assert_eq!(STALE_SESSION, "stale session instance");
    assert_eq!(
        FOREGROUND_REJECTED,
        "expected process is not in the foreground"
    );
    assert_eq!(INVALID_REMOTE_REQUEST, "invalid remote request");
    assert!(valid_size(2, 1) && valid_size(500, 200) && valid_size(80, 24));
    assert!(
        !valid_size(1, 24) && !valid_size(501, 24) && !valid_size(80, 0) && !valid_size(80, 201)
    );
    assert!(valid_origin("my-bot") && valid_origin(&"a".repeat(32)) && valid_origin("0-9"));
    assert!(
        !valid_origin("")
            && !valid_origin(&"a".repeat(33))
            && !valid_origin("My-bot")
            && !valid_origin("a_b")
    );
    assert!(valid_upload_id("0123456789abcdef0123456789abcdef"));
    assert!(!valid_upload_id("0123456789ABCDEF0123456789abcdef") && !valid_upload_id("0123"));
}
