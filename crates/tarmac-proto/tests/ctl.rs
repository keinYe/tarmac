//! `tarmac ctl` JSON compared field by field with the examples in docs/tarmac-ctl.md.

use serde_json::{Value, json};
use tarmac_proto::*;

fn doc(example: &str) -> Value {
    serde_json::from_str(example).unwrap()
}

fn session() -> RemoteSession {
    RemoteSession {
        session_id: "S".to_owned(),
        instance_id: "I".to_owned(),
        pid: 1234,
        alive: true,
        cwd: "/home/u/proj".to_owned(),
        origin: Some("my-bot".to_owned()),
        foreground: Some(Foreground {
            pid: 1240,
            name: "claude".to_owned(),
            cwd: "/home/u/proj".to_owned(),
            provider: None,
            profile: None,
        }),
    }
}

#[test]
fn list_matches_section_4_1() {
    let example = doc(r#"{"ok": true, "sessions": [
  {
    "sessionId": "S", "instanceId": "I",
    "pid": 1234, "alive": true, "cwd": "/home/u/proj",
    "origin": "my-bot",
    "foreground": {"pid": 1240, "name": "claude", "cwd": "/home/u/proj"}
  }
]}"#);
    assert_eq!(
        serde_json::to_value(CtlOutput::Sessions(vec![session()])).unwrap(),
        example
    );
    let sessions: Vec<RemoteSession> = serde_json::from_value(example["sessions"].clone()).unwrap();
    assert_eq!(sessions, vec![session()]);
}

#[test]
fn list_writes_null_origin_and_foreground_and_reads_them_omitted() {
    let bare = RemoteSession {
        origin: None,
        foreground: None,
        alive: false,
        ..session()
    };
    let value = serde_json::to_value(&bare).unwrap();
    assert_eq!(value["origin"], Value::Null);
    assert_eq!(value["foreground"], Value::Null);
    let omitted = json!({"sessionId": "S", "instanceId": "I", "pid": 1234, "alive": false, "cwd": "/home/u/proj"});
    assert_eq!(
        serde_json::from_value::<RemoteSession>(omitted).unwrap(),
        bare
    );
    // Callers ignore fields they do not know; so does the reader.
    let mut extended = serde_json::to_value(session()).unwrap();
    extended["foreground"]["provider"] = json!("claude");
    extended["later"] = json!(true);
    let read: RemoteSession = serde_json::from_value(extended).unwrap();
    assert_eq!(read.foreground.unwrap().provider, Some(Provider::Claude));
}

#[test]
fn screen_matches_section_4_2() {
    let output = CtlOutput::Screen(RemoteScreen {
        text: "…".to_owned(),
        alternate: false,
    });
    assert_eq!(
        serde_json::to_value(output).unwrap(),
        doc(r#"{"ok": true, "text": "…", "alternate": false}"#)
    );
    let screen: RemoteScreen =
        serde_json::from_value(json!({"text": "a\nb", "alternate": true})).unwrap();
    assert_eq!(
        screen,
        RemoteScreen {
            text: "a\nb".to_owned(),
            alternate: true
        }
    );
}

#[test]
fn text_key_and_close_match_sections_4_3_4_4_and_4_6() {
    assert_eq!(
        serde_json::to_value(CtlOutput::Done).unwrap(),
        doc(r#"{"ok": true}"#)
    );
}

#[test]
fn create_matches_section_4_5() {
    let created = RemoteCreated {
        session_id: "S".to_owned(),
        instance_id: "I".to_owned(),
        pid: 1234,
    };
    assert_eq!(
        serde_json::to_value(CtlOutput::Created(created.clone())).unwrap(),
        doc(r#"{"ok": true, "session": {"sessionId": "S", "instanceId": "I", "pid": 1234}}"#)
    );
    let read: RemoteCreated =
        result_as(json!({"sessionId": "S", "instanceId": "I", "pid": 1234})).unwrap();
    assert_eq!(read, created);
}

#[test]
fn failures_match_section_3_2_with_every_code() {
    let codes = [
        (CtlCode::Unavailable, "unavailable"),
        (CtlCode::Unsupported, "unsupported"),
        (CtlCode::Stale, "stale"),
        (CtlCode::Rejected, "rejected"),
        (CtlCode::Invalid, "invalid"),
        (CtlCode::Failed, "failed"),
    ];
    for (code, name) in codes {
        let output = CtlOutput::Failed {
            code,
            message: "m".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(output).unwrap(),
            json!({"ok": false, "code": name, "message": "m"})
        );
        assert_eq!(
            serde_json::from_value::<CtlCode>(json!(name)).unwrap(),
            code
        );
    }
}

#[test]
fn output_is_one_line_with_ok_first() {
    let line = serde_json::to_string(&CtlOutput::Screen(RemoteScreen {
        text: "a\nb".to_owned(),
        alternate: true,
    }))
    .unwrap();
    assert!(!line.contains('\n'));
    assert_eq!(line, r#"{"ok":true,"text":"a\nb","alternate":true}"#);
}

#[test]
fn remote_requests_keep_the_v3_contract_fields() {
    let created = Request::RemoteCreate {
        cwd: "/home/u/proj".to_owned(),
        command: "claude".to_owned(),
        args: vec!["--resume".to_owned()],
        origin: None,
    };
    let value = serde_json::to_value(&created).unwrap();
    assert_eq!(
        value,
        json!({"type": "remote-create", "cwd": "/home/u/proj", "command": "claude", "args": ["--resume"]})
    );
    assert_eq!(REMOTE_TEXT_BYTES, 1024 * 1024);
    assert_eq!(REMOTE_SCREEN_LINES, 2000);
}
