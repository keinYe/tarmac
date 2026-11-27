//! Shared hook stdin checks (v3 `packages/cli/src/hook.ts` `parsePayload`). Adapters call these
//! from [`crate::Agent::hook_payload`] and add their own normalization.

use serde_json::Value;
use tarmac_proto::HOOK_BYTES;

use crate::Payload;

/// The hook input is not something Tarmac delivers; the hook exits 0 and the agent continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid-payload")]
pub struct InvalidPayload;

/// Parses stdin as one JSON object of at most 4 MiB.
pub fn parse_object(stdin: &[u8]) -> Result<Payload, InvalidPayload> {
    if stdin.len() > HOOK_BYTES {
        return Err(InvalidPayload);
    }
    match serde_json::from_slice::<Value>(stdin) {
        Ok(Value::Object(payload)) => Ok(payload),
        _ => Err(InvalidPayload),
    }
}

/// A statusLine invocation has no event name of its own; it is delivered as `StatusLine`.
pub fn mark_status_line(payload: &mut Payload) {
    payload.insert("hook_event_name".into(), "StatusLine".into());
}

/// Every delivered payload names its event and agent conversation. `allow_empty_session` admits
/// an empty `session_id` string (Antigravity's statusLine before the first message).
pub fn require_identity(
    payload: &Payload,
    allow_empty_session: bool,
) -> Result<(), InvalidPayload> {
    let name = payload.get("hook_event_name").and_then(Value::as_str);
    let session = payload.get("session_id").and_then(Value::as_str);
    match (name, session) {
        (Some(name), Some(session))
            if !name.is_empty() && (allow_empty_session || !session.is_empty()) =>
        {
            Ok(())
        }
        _ => Err(InvalidPayload),
    }
}

/// The common path: parse, mark a statusLine, require identity, no agent-specific changes.
pub fn plain_payload(stdin: &[u8], status_line: bool) -> Result<Payload, InvalidPayload> {
    let mut payload = parse_object(stdin)?;
    if status_line {
        mark_status_line(&mut payload);
    }
    require_identity(&payload, false)?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_must_be_bounded_objects_with_event_and_session() {
        assert!(plain_payload(br#"{"hook_event_name":"Stop","session_id":"s"}"#, false).is_ok());
        for bad in [
            &b"[]"[..],
            b"null",
            b"{",
            br#"{"hook_event_name":"Stop"}"#,
            br#"{"session_id":"s"}"#,
            br#"{"hook_event_name":"","session_id":"s"}"#,
            br#"{"hook_event_name":"Stop","session_id":""}"#,
            br#"{"hook_event_name":1,"session_id":"s"}"#,
        ] {
            assert_eq!(
                plain_payload(bad, false),
                Err(InvalidPayload),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        let big = format!(
            r#"{{"hook_event_name":"Stop","session_id":"s","x":"{}"}}"#,
            "a".repeat(HOOK_BYTES)
        );
        assert_eq!(plain_payload(big.as_bytes(), false), Err(InvalidPayload));
        let status = plain_payload(br#"{"session_id":"s"}"#, true).unwrap();
        assert_eq!(status["hook_event_name"], "StatusLine");
        let mut empty = parse_object(br#"{"session_id":""}"#).unwrap();
        mark_status_line(&mut empty);
        assert!(require_identity(&empty, true).is_ok());
        assert_eq!(require_identity(&empty, false), Err(InvalidPayload));
    }
}
