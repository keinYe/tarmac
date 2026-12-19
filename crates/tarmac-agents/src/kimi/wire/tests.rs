use std::fs::{self, OpenOptions};
use std::io::Write;

use serde_json::{Value, json};

use super::*;
use crate::test_support::temp_dir;
use crate::{Agent, UsageContext};

const WIRE: &str = include_str!("../fixtures/wire.jsonl");

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn append(file: &Path, text: &str) {
    OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// `<dir>/<session>/agents/main/wire.jsonl` holding `data`.
fn wire_file(dir: &Path, session: &str, data: &str) -> PathBuf {
    let file = dir.join(session).join("agents/main/wire.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, data).unwrap();
    file
}

fn total(reader: &mut WireReader) -> Option<u64> {
    reader.poll().unwrap().map(|usage| usage.total_tokens)
}

fn ctx<'a>(
    env: &'a AgentEnv,
    session: Option<&'a str>,
    record: Option<&'a Path>,
) -> UsageContext<'a> {
    UsageContext {
        env,
        pid: 42,
        agent_run_id: "42",
        agent_session_id: session,
        record,
    }
}

fn end(reason: &str, time: u64) -> Option<TurnEnd> {
    Some(TurnEnd {
        reason: reason.into(),
        time,
    })
}

// v3 kimi-usage.test.ts: "Kimi finds only a unique exact hook ID, never the newest session in
// the same project".
#[test]
fn only_a_unique_exact_hook_id_is_found_never_the_newest_session() {
    let dir = temp_dir();
    let home = dir.path().join("kimi-home");
    let env =
        AgentEnv::new(dir.path(), dir.path()).with_var("KIMI_CODE_HOME", home.to_str().unwrap());
    let sessions = home.join("sessions");
    let expected = wire_file(&sessions.join("project"), "exact", "");
    wire_file(&sessions.join("project"), "newest", "");
    assert_eq!(transcript("exact", &env), Some(expected));
    assert_eq!(transcript("missing", &env), None);
    assert_eq!(transcript("../exact", &env), None);
    assert_eq!(transcript("", &env), None);
    assert_eq!(transcript(&"a".repeat(129), &env), None);
    wire_file(&sessions.join("another-project"), "exact", "");
    assert_eq!(transcript("exact", &env), None);
}

#[test]
fn transcripts_need_a_regular_file_and_a_bounded_sessions_directory() {
    let dir = temp_dir();
    let env = AgentEnv::new(dir.path(), dir.path());
    let sessions = dir.path().join(".kimi-code/sessions");
    assert_eq!(transcript("s", &env), None, "no sessions directory");
    fs::create_dir_all(sessions.join("project/s/agents/main/wire.jsonl")).unwrap();
    assert_eq!(transcript("s", &env), None, "a directory is not a wire log");
    fs::write(sessions.join("stray-file"), "").unwrap();
    let real = wire_file(&sessions.join("project2"), "s", "");
    assert_eq!(
        transcript("s", &env),
        Some(real),
        "files and directories are skipped"
    );
    let crowded = dir.path().join("crowded");
    for index in 0..=MAX_BUCKETS {
        fs::create_dir_all(crowded.join(format!("sessions/p{index}"))).unwrap();
    }
    wire_file(&crowded.join("sessions/p0"), "s", "");
    let env =
        AgentEnv::new(dir.path(), dir.path()).with_var("KIMI_CODE_HOME", crowded.to_str().unwrap());
    assert_eq!(transcript("s", &env), None, "more than 1000 buckets");
}

// v3 usage.test.ts: "Kimi wire increments, partial lines, truncation and exact session paths".
#[test]
fn wire_increments_partial_lines_truncation_and_exact_session_paths() {
    let dir = temp_dir();
    let file = wire_file(dir.path(), "s", WIRE);
    let mut reader = WireReader::new("42", &file, "s").unwrap();
    let usage = reader.poll().unwrap().unwrap();
    assert_eq!(usage.provider, Provider::Kimi);
    assert_eq!(usage.agent_run_id, "42");
    assert_eq!(usage.agent_session_id, "s");
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
            usage.total_tokens
        ),
        (440, 20, 300, 40, 460)
    );
    let line = WIRE.lines().nth(1).unwrap().to_owned() + "\n";
    append(&file, &line[..20]);
    assert_eq!(total(&mut reader), Some(460));
    append(&file, &line[20..]);
    assert_eq!(total(&mut reader), Some(920));
    assert_eq!(total(&mut reader), Some(920));
    fs::write(&file, &line).unwrap();
    assert_eq!(total(&mut reader), Some(460));
    assert!(matches!(
        WireReader::new("42", &file, "wrong"),
        Err(UsageError::Invalid(message)) if message.contains("不匹配")
    ));
    append(
        &file,
        &jsonl(&[json!({"type": "usage.record", "usage": {"output": -1}})]),
    );
    assert!(matches!(
        reader.poll(),
        Err(UsageError::Invalid(message)) if message.contains("无效")
    ));
}

// v3 usage.test.ts: "Kimi wire turn.ended records main-agent turn ends without affecting usage".
#[test]
fn turn_ended_records_main_agent_turn_ends_without_affecting_usage() {
    let dir = temp_dir();
    let row = json!({"type": "usage.record", "usage": {"inputOther": 100, "output": 20}});
    let file = wire_file(
        dir.path(),
        "s",
        &jsonl(&[
            json!({"type": "turn.ended", "agentId": "main", "turnId": 0, "reason": "completed", "durationMs": 10, "time": 1000}),
            json!({"type": "turn.ended", "agentId": "subagent-1", "turnId": 1, "reason": "completed", "time": 1100}),
            json!({"type": "turn.ended", "agentId": "main", "turnId": "2", "reason": "completed", "time": 1200}),
            json!({"type": "turn.ended", "agentId": "main", "turnId": 3, "reason": "cancelled"}),
        ]),
    );
    let mut reader = WireReader::new("42", &file, "s").unwrap();
    // A turn end alone is not usage.
    assert_eq!(reader.poll().unwrap(), None);
    assert_eq!(reader.turn_end(0), end("completed", 1000));
    assert_eq!(reader.turn_end(1), None);
    assert_eq!(reader.turn_end(2), None);
    assert_eq!(reader.turn_end(3), None);
    append(
        &file,
        &jsonl(&[
            row.clone(),
            json!({"type": "turn.ended", "agentId": "main", "turnId": 4, "reason": "failed", "time": 2000}),
        ]),
    );
    assert_eq!(total(&mut reader), Some(120));
    assert_eq!(reader.turn_end(4), end("failed", 2000));
    // Truncation drops ends read from the previous file contents.
    fs::write(&file, jsonl(&[row])).unwrap();
    reader.poll().unwrap();
    assert_eq!(reader.turn_end(0), None);
}

#[test]
fn turn_ends_keep_the_latest_32_and_an_absent_agent_id_means_main() {
    let dir = temp_dir();
    let rows: Vec<Value> = (0..40u64)
        .map(|turn| json!({"type": "turn.ended", "turnId": turn, "reason": "completed", "time": turn}))
        .collect();
    let file = wire_file(dir.path(), "s", &jsonl(&rows));
    let mut reader = WireReader::new("42", &file, "s").unwrap();
    assert_eq!(reader.poll().unwrap(), None);
    assert_eq!(reader.turn_end(7), None);
    assert_eq!(reader.turn_end(8), end("completed", 8));
    assert_eq!(reader.turn_end(39), end("completed", 39));
    // A repeated turn replaces its earlier end and becomes the newest.
    append(
        &file,
        &jsonl(&[
            json!({"type": "turn.ended", "turnId": 8, "reason": "cancelled", "time": 50}),
            json!({"type": "turn.ended", "turnId": 40, "reason": "completed", "time": 51}),
        ]),
    );
    reader.poll().unwrap();
    assert_eq!(reader.turn_end(8), end("cancelled", 50));
    assert_eq!(reader.turn_end(9), None);
    assert_eq!(reader.turn_end(40), end("completed", 51));
}

#[test]
fn malformed_records_fail_the_reader_until_the_file_is_replaced() {
    let dir = temp_dir();
    let file = wire_file(dir.path(), "s", "{broken}\n");
    let mut reader = WireReader::new("42", &file, "s").unwrap();
    assert!(matches!(reader.poll(), Err(UsageError::Invalid(_))));
    append(&file, WIRE);
    assert!(
        matches!(reader.poll(), Err(UsageError::Invalid(_))),
        "a failure is sticky"
    );
    fs::write(&file, WIRE).unwrap();
    assert_eq!(total(&mut reader), Some(460));
    for (index, bad) in [
        json!({"type": "usage.record", "usage": {"inputOther": 1.5}}),
        json!({"type": "usage.record", "usage": {"inputOther": "1"}}),
        json!({"type": "usage.record", "usage": {"output": 9_007_199_254_740_992u64}}),
        json!({"type": "usage.record", "usage": {"inputOther": 9_007_199_254_740_991u64, "inputCacheRead": 1}}),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("bad{index}");
        let file = wire_file(dir.path(), &session, &jsonl(std::slice::from_ref(&bad)));
        let mut reader = WireReader::new("42", &file, &session).unwrap();
        assert!(
            matches!(reader.poll(), Err(UsageError::Invalid(_))),
            "{bad}"
        );
    }
}

#[test]
fn unknown_rows_and_empty_usage_do_not_fabricate_totals_and_zero_is_valid() {
    let dir = temp_dir();
    let file = wire_file(
        dir.path(),
        "s",
        &jsonl(&[
            json!({"type": "usage.record"}),
            json!({"type": "usage.record", "usage": {"other": 5}}),
            json!({"type": "usage.record", "usage": [1]}),
            json!([1, 2]),
            json!({"type": "llm.response", "usage": {"output": 5}}),
        ]),
    );
    let mut reader = WireReader::new("42", &file, "s").unwrap();
    assert_eq!(reader.poll().unwrap(), None);
    append(
        &file,
        &jsonl(&[json!({"type": "usage.record", "usage": {"output": 0, "inputOther": null}})]),
    );
    assert_eq!(total(&mut reader), Some(0));
    fs::write(&file, "").unwrap();
    assert_eq!(reader.poll().unwrap(), None);
}

#[test]
fn wire_paths_must_name_the_main_agent_of_the_session() {
    let dir = temp_dir();
    let root = dir.path();
    for (file, session) in [
        (root.join("s/agents/main/wire.jsonl"), ""),
        (root.join("s/agents/sub/wire.jsonl"), "s"),
        (root.join("s/agent/main/wire.jsonl"), "s"),
        (root.join("s/agents/main/context.jsonl"), "s"),
        (root.join("other/agents/main/wire.jsonl"), "s"),
    ] {
        assert!(WireReader::new("42", &file, session).is_err(), "{file:?}");
    }
    assert!(matches!(
        WireReader::new("42", Path::new("s/agents/main/wire.jsonl"), "s"),
        Err(UsageError::RelativePath)
    ));
    let mut missing = WireReader::new("42", &root.join("s/agents/main/wire.jsonl"), "s").unwrap();
    assert!(matches!(missing.poll(), Err(UsageError::Io(_))));
}

#[test]
fn the_agent_reader_needs_the_hook_session_id_and_ignores_other_records() {
    let dir = temp_dir();
    let env = AgentEnv::new(dir.path(), dir.path());
    let sessions = dir.path().join(".kimi-code/sessions/project");
    let file = wire_file(&sessions, "s", WIRE);
    let unrelated = wire_file(dir.path(), "other", WIRE);
    let kimi = crate::kimi::Kimi;
    assert!(kimi.usage_reader(&ctx(&env, None, None)).is_none());
    assert!(
        kimi.usage_reader(&ctx(&env, Some("missing"), None))
            .is_none()
    );
    let mut reader = kimi
        .usage_reader(&ctx(&env, Some("s"), Some(&unrelated)))
        .expect("exact session reader");
    let usage = reader.poll().unwrap().unwrap();
    assert_eq!(usage.agent_session_id, "s");
    assert_eq!(usage.total_tokens, 460);
    append(
        &file,
        &jsonl(&[json!({"type": "turn.ended", "turnId": 1, "reason": "completed", "time": 5})]),
    );
    reader.poll().unwrap();
    assert_eq!(reader.turn_end(1), end("completed", 5));
}

#[test]
fn kimi_wire_extracts_model_and_context_without_fabricating_limit_or_effort() {
    use tarmac_proto::ContextUsage;

    let dir = temp_dir();
    let file = wire_file(dir.path(), "s", WIRE);
    let mut reader = WireReader::new("42", &file, "s").unwrap();
    let polled = reader.poll().unwrap().unwrap();
    assert_eq!(
        polled.context,
        Some(ContextUsage {
            used_tokens: 440,
            limit_tokens: None,
            used_percent: None,
        })
    );
    let meta = reader.session_meta();
    assert_eq!(meta.model.as_deref(), Some("kimi-code/k3"));
    assert_eq!(meta.reasoning_effort, None);
    assert_eq!(meta.context, polled.context);

    // A subagent request adds to the totals but keeps the main agent's context and model.
    append(
        &file,
        &jsonl(&[
            json!({"type": "usage.record", "agentId": "subagent-1", "model": "kimi-code/k3-mini",
            "usage": {"inputOther": 8, "output": 2}}),
        ]),
    );
    let after = reader.poll().unwrap().unwrap();
    assert_eq!(after.input_tokens, polled.input_tokens + 8);
    assert_eq!(after.context.as_ref().map(|c| c.used_tokens), Some(440));
    assert_eq!(reader.session_meta().model.as_deref(), Some("kimi-code/k3"));
}
