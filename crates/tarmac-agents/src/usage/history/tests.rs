use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;

use serde_json::json;
use tarmac_proto::HookEnvelope;

use super::*;
use crate::codex::HookUsage;
use crate::test_support::temp_dir;
use crate::{AgentEnv, UsageContext, agent};

const CLAUDE_ID: &str = "00000000-0000-4000-8000-000000000001";
const CODEX_ID: &str = "0193a6b2-7c1d-7e8f-9a0b-1c2d3e4f5a6b";
const LIVE_MS: i64 = 1_794_704_400_123;
const CLAUDE_FIXTURE: &str = include_str!("../../claude/fixtures/transcript.jsonl");
const CODEX_FIXTURE: &str = include_str!("../../codex/fixtures/rollout.jsonl");
const AGY_FIXTURE: &str = include_str!("../../agy/fixtures/transcript_full.jsonl");
const KIMI_FIXTURE: &str = include_str!("../../kimi/fixtures/wire.jsonl");

fn append(file: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn source(root: &Path, provider: Provider, run: &str, text: &str) -> (HistorySource, PathBuf) {
    let env = AgentEnv::new(root, root.join("project"));
    let (id, file) = match provider {
        Provider::Claude => (CLAUDE_ID, root.join(format!(".claude/projects/project/{CLAUDE_ID}.jsonl"))),
        Provider::Agy => ("agy-session", root.join(".gemini/antigravity-cli/brain/agy-session/.system_generated/logs/transcript_full.jsonl")),
        Provider::Kimi => ("kimi-session", root.join(".kimi-code/sessions/project/kimi-session/agents/main/wire.jsonl")),
        Provider::Codex => (CODEX_ID, root.join(format!(".codex/sessions/2026/11/15/rollout-test-{CODEX_ID}.jsonl"))),
    };
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, text).unwrap();
    let ctx = UsageContext {
        env: &env,
        pid: 123,
        agent_run_id: run,
        agent_session_id: Some(id),
        record: Some(&file),
    };
    let mut live = agent(provider).usage_reader(&ctx).unwrap();
    live.poll().unwrap();
    (live.history_source().unwrap(), file)
}

fn totals(records: Vec<UsageRecord>) -> UsageCounts {
    let mut by_key = HashMap::new();
    for record in records {
        by_key.insert(record.key, record.counts);
    }
    by_key
        .into_values()
        .fold(UsageCounts::default(), |sum, counts| UsageCounts {
            input: sum.input + counts.input,
            output: sum.output + counts.output,
            cache_read: sum.cache_read + counts.cache_read,
            cache_write: sum.cache_write + counts.cache_write,
        })
}

fn counts(input: u64, output: u64, cache_read: u64, cache_write: u64) -> UsageCounts {
    UsageCounts {
        input,
        output,
        cache_read,
        cache_write,
    }
}

#[test]
fn the_existing_readers_select_the_four_history_sources_and_preserve_the_fixture_totals() {
    let dir = temp_dir();
    for (provider, fixture, expected) in [
        (
            Provider::Claude,
            CLAUDE_FIXTURE,
            counts(6013, 75, 5000, 1000),
        ),
        (Provider::Agy, AGY_FIXTURE, counts(27693, 940, 11338, 0)),
        (Provider::Kimi, KIMI_FIXTURE, counts(440, 20, 300, 40)),
        (Provider::Codex, CODEX_FIXTURE, counts(1000, 100, 800, 0)),
    ] {
        let (source, file) = source(dir.path(), provider, "1", fixture);
        let mut history = source.open(None).unwrap();
        let batch = history.poll(LIVE_MS, Some(dir.path())).unwrap();
        assert!(batch.caught_up);
        assert_eq!(
            batch.checkpoint.unwrap().end,
            fs::metadata(file).unwrap().len()
        );
        assert!(
            batch
                .records
                .iter()
                .all(|record| record.time == RecordTime::Unknown)
        );
        if provider != Provider::Claude {
            assert!(
                batch
                    .records
                    .iter()
                    .all(|record| record.project_path.is_none())
            );
        }
        assert_eq!(totals(batch.records), expected);
        assert!(
            history
                .poll(LIVE_MS + 1000, None)
                .unwrap()
                .records
                .is_empty()
        );
    }
}

#[test]
fn claude_uses_the_matching_turn_project_and_explicit_event_time() {
    let dir = temp_dir();
    let recorded = dir.path().join("original-project");
    let rows = [
        json!({"type":"user", "sessionId":CLAUDE_ID, "cwd":recorded}),
        json!({"type":"user", "sessionId":"side", "isSidechain": true, "cwd":dir.path()}),
        json!({"type":"assistant", "sessionId":CLAUDE_ID, "timestamp":"2026-11-15T01:00:00.123Z", "message":{"id":"msg", "usage":{"input_tokens":10,"output_tokens":2}}}),
    ];
    let text = rows
        .into_iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>();
    let (source, _) = source(dir.path(), Provider::Claude, "1", &text);
    let batch = source
        .open(None)
        .unwrap()
        .poll(LIVE_MS + 100, Some(dir.path()))
        .unwrap();
    assert_eq!(batch.records[0].time, RecordTime::Event(LIVE_MS));
    assert_eq!(batch.records[0].project_path.as_deref(), recorded.to_str());
}

#[test]
fn native_keys_survive_revisions_and_a_replaced_transcript() {
    let dir = temp_dir();
    for (provider, fixture, key, updated) in [
        (
            Provider::Claude,
            CLAUDE_FIXTURE,
            RecordKey::Message("msg_01".into()),
            json!({
                "type":"assistant", "sessionId":CLAUDE_ID, "message":{"id":"msg_01", "usage":{"input_tokens":12,"output_tokens":30}}
            }),
        ),
        (
            Provider::Agy,
            AGY_FIXTURE,
            RecordKey::Step(1),
            json!({
                "type":"PLANNER_RESPONSE", "source":"MODEL", "step_index":1, "input_tokens":12,"output_tokens":30
            }),
        ),
    ] {
        let (source, file) = source(dir.path(), provider, "first", fixture);
        let mut history = source.open(None).unwrap();
        let original = history.poll(LIVE_MS, None).unwrap();
        assert!(original.records.iter().any(|record| record.key == key));
        let record = format!("{updated}\n");
        append(&file, record.as_bytes());
        let mut committed = history.poll(LIVE_MS + 1, None).unwrap();
        let revision = committed.records.pop().unwrap();
        assert_eq!(revision.key, key);
        assert_eq!(revision.counts, counts(12, 30, 0, 0));
        let mut reopened = source.open(committed.checkpoint).unwrap();
        assert!(reopened.poll(LIVE_MS + 2, None).unwrap().records.is_empty());
        fs::write(&file, &record).unwrap();
        let recheck = history.poll(LIVE_MS + 3, None).unwrap();
        assert!(recheck.records.is_empty() && !recheck.caught_up);
        let replacement = history.poll(LIVE_MS + 4, None).unwrap();
        assert_eq!(replacement.records.len(), 1);
        assert_eq!(replacement.records[0].key, revision.key);
        assert_eq!(replacement.records[0].time, RecordTime::Unknown);
    }
}

#[test]
fn incomplete_and_identical_kimi_rows_keep_distinct_positions_and_dates() {
    let dir = temp_dir();
    let line = KIMI_FIXTURE.lines().last().unwrap();
    let split = line.len() / 2;
    let (source, file) = source(
        dir.path(),
        Provider::Kimi,
        "1",
        &format!("{line}\n{}", &line[..split]),
    );
    let mut reader = source.open(None).unwrap();
    let initial = reader.poll(LIVE_MS, Some(dir.path())).unwrap();
    assert_eq!(initial.records.len(), 1);
    assert_eq!(initial.records[0].time, RecordTime::Unknown);
    append(&file, format!("{}\n{line}\n", &line[split..]).as_bytes());
    let next = reader.poll(LIVE_MS + 1, Some(dir.path())).unwrap();
    assert_eq!(next.records.len(), 2);
    assert_eq!(next.records[0].time, RecordTime::Unknown);
    assert!(next.records[0].project_path.is_none());
    assert_eq!(next.records[1].time, RecordTime::Observed(LIVE_MS + 1));
    assert_eq!(next.records[1].project_path.as_deref(), dir.path().to_str());
    assert_ne!(next.records[0].key, next.records[1].key);
    let committed = next.checkpoint.unwrap();
    let mut reopened = source.open(Some(committed.clone())).unwrap();
    let replay = reopened.poll(LIVE_MS + 2, None).unwrap();
    assert!(replay.records.is_empty());
    assert_eq!(replay.checkpoint, Some(committed));
    let full = source.open(None).unwrap().poll(LIVE_MS, None).unwrap();
    let combined = initial.records.into_iter().chain(next.records).collect();
    assert_eq!(totals(combined), totals(full.records));
}

#[test]
fn a_changed_positioned_prefix_cannot_credit_unidentified_rows() {
    let dir = temp_dir();
    let (source, file) = source(dir.path(), Provider::Kimi, "1", KIMI_FIXTURE);
    let mut reader = source.open(None).unwrap();
    let committed = reader.poll(LIVE_MS, None).unwrap().checkpoint.unwrap();
    let changed = format!(
        "{}{}",
        KIMI_FIXTURE.replace("inputOther\":100", "inputOther\":900"),
        KIMI_FIXTURE
    );
    fs::write(&file, changed).unwrap();
    assert!(reader.poll(LIVE_MS + 1, None).is_err());
    let mut resumed = source.open(Some(committed)).unwrap();
    assert!(resumed.poll(LIVE_MS + 1, None).is_err());
    fs::write(&file, "").unwrap();
    assert!(resumed.poll(LIVE_MS + 2, None).is_err());
    append(&file, format!("{KIMI_FIXTURE}{KIMI_FIXTURE}").as_bytes());
    let recovered = resumed.poll(LIVE_MS + 3, None).unwrap();
    assert_eq!(recovered.records.len(), 1);
    assert_eq!(recovered.records[0].counts, counts(440, 20, 300, 40));
}

#[test]
fn reopening_a_rotated_stream_verifies_its_prefix_before_emitting_only_new_rows() {
    let dir = temp_dir();
    let (source, file) = source(dir.path(), Provider::Kimi, "1", KIMI_FIXTURE);
    let committed = source
        .open(None)
        .unwrap()
        .poll(LIVE_MS, None)
        .unwrap()
        .checkpoint
        .unwrap();
    let rotated = file.with_extension("replacement");
    fs::write(&rotated, format!("{KIMI_FIXTURE}{KIMI_FIXTURE}")).unwrap();
    fs::rename(rotated, file).unwrap();
    let batch = source
        .open(Some(committed))
        .unwrap()
        .poll(LIVE_MS + 1, Some(dir.path()))
        .unwrap();
    assert_eq!(batch.records.len(), 1);
    assert_eq!(batch.records[0].time, RecordTime::Observed(LIVE_MS + 1));
    assert!(
        batch.records[0].project_path.is_none(),
        "current project cannot establish attribution for backlog"
    );
}

#[test]
fn a_large_checkpoint_is_verified_across_bounded_batches() {
    let dir = temp_dir();
    let padding_row = format!("{{\"comment\":\"{}\"}}\n", "x".repeat(4096));
    let text = format!("{}{KIMI_FIXTURE}", padding_row.repeat(1100));
    let (source, file) = source(dir.path(), Provider::Kimi, "1", &text);
    let mut history = source.open(None).unwrap();
    let first = history.poll(LIVE_MS, None).unwrap();
    assert!(!first.caught_up && first.records.is_empty());
    let second = history.poll(LIVE_MS, None).unwrap();
    assert!(second.caught_up);
    assert_eq!(second.records.len(), 1);
    append(&file, KIMI_FIXTURE.as_bytes());
    let mut reopened = source.open(second.checkpoint).unwrap();
    let verifying = reopened.poll(LIVE_MS + 1, None).unwrap();
    assert!(!verifying.caught_up && verifying.records.is_empty() && verifying.checkpoint.is_none());
    let batch = reopened.poll(LIVE_MS + 1, None).unwrap();
    assert!(batch.caught_up);
    assert_eq!(batch.records.len(), 1);
    assert_eq!(batch.records[0].counts, counts(440, 20, 300, 40));
}

#[test]
fn codex_uses_a_verified_first_request_and_monotonic_deltas() {
    let dir = temp_dir();
    let project = dir.path().join("history-project");
    let meta = json!({ "type":"session_meta", "timestamp":"2026-11-15T01:00:00Z", "payload":{"id":CODEX_ID,"cwd":project} });
    let snapshot = |input, output, cache, second, first| {
        let usage =
            json!({"input_tokens":input, "output_tokens":output, "cached_input_tokens":cache});
        let mut info = json!({"total_token_usage":usage});
        if first {
            info["last_token_usage"] = usage;
        }
        json!({ "type":"event_msg", "timestamp":format!("2026-11-15T01:00:{second:02}Z"), "payload":{"type":"token_count", "info":info} })
    };
    let file_text = [
        meta,
        snapshot(1000, 100, 800, 1, true),
        snapshot(1100, 120, 880, 2, false),
        snapshot(1100, 120, 880, 3, false),
        snapshot(20, 10, 0, 4, false),
        snapshot(1200, 160, 930, 5, false),
        snapshot(1300, 190, 960, 4, false),
    ]
    .into_iter()
    .map(|row| format!("{row}\n"))
    .collect::<String>();
    let (source, _) = source(dir.path(), Provider::Codex, "1", &file_text);
    let batch = source.open(None).unwrap().poll(LIVE_MS, None).unwrap();
    assert_eq!(batch.records.len(), 4);
    assert!(matches!(batch.records[0].time, RecordTime::Event(_)));
    assert_eq!(batch.records[0].project_path.as_deref(), project.to_str());
    assert_eq!(batch.records[1].counts, counts(100, 20, 80, 0));
    assert!(matches!(batch.records[1].time, RecordTime::Event(_)));
    assert_eq!(batch.records[2].time, RecordTime::Unknown);
    assert_eq!(batch.records[3].time, RecordTime::Unknown);
    assert_eq!(totals(batch.records), counts(1300, 190, 960, 0));
    assert_eq!(
        batch.checkpoint.unwrap().codex_baseline,
        Some(counts(1300, 190, 960, 0))
    );
}

#[test]
fn verified_hook_records_share_the_rollout_namespace_and_are_excluded_once_it_is_available() {
    let dir = temp_dir();
    let (source, _) = source(dir.path(), Provider::Codex, "1", CODEX_FIXTURE);
    let event = HookEnvelope {
        event_id: "request-1".into(),
        session_id: "pty-1".into(),
        instance_id: "instance-1".into(),
        provider: Provider::Codex,
        agent_pid: Some(12),
        hook_pid: None,
        hook_started_at: Some(LIVE_MS as u64 - 1),
        payload:
            json!({"session_id":CODEX_ID, "hook_event_name":"PostModelRequest", "model":"gpt-6.2-sol", "token_usage":{
                "input_tokens":100, "output_tokens":20, "cached_input_tokens":80
            }})
            .as_object()
            .unwrap()
            .clone(),
    };
    let root = dir.path().join(".codex");
    let read = |id| HookUsage::history_record(&event, id, &root, Some(dir.path()), LIVE_MS);
    assert!(read("other-session").is_none());
    let (conversation, record) = read(CODEX_ID).unwrap();
    assert_eq!(conversation, source.conversation);
    assert_eq!(read(CODEX_ID).unwrap().1, record);
    assert_eq!(record.key, RecordKey::CodexHook("request-1".into()));
    assert_eq!(record.time, RecordTime::Observed(LIVE_MS - 1));
    assert_eq!(record.counts, counts(100, 20, 80, 0));
    assert_eq!(record.details.model.as_deref(), Some("gpt-6.2-sol"));
    assert!(record.included(false));
    assert!(!record.included(true));
    let mut nested = event.clone();
    nested.payload.insert("agent_id".into(), json!("child"));
    assert!(HookUsage::history_record(&nested, CODEX_ID, &root, None, LIVE_MS).is_none());
}

#[test]
fn codex_forked_rollouts_cannot_charge_another_conversations_history() {
    let dir = temp_dir();
    let fork = CODEX_FIXTURE.replacen(
        "\"originator\":\"codex-tui\"",
        "\"originator\":\"codex-tui\",\"forked_from_id\":\"parent\"",
        1,
    );
    let (source, _) = source(dir.path(), Provider::Codex, "1", &fork);
    assert!(source.open(None).unwrap().poll(LIVE_MS, None).is_err());
}

#[test]
fn a_resumed_and_a_concurrent_reader_use_the_same_keys_but_other_roots_stay_distinct() {
    let first = temp_dir();
    let second = temp_dir();
    let (original, _) = source(first.path(), Provider::Kimi, "pty-1", KIMI_FIXTURE);
    let (resumed, _) = source(first.path(), Provider::Kimi, "pty-2", KIMI_FIXTURE);
    let (other, _) = source(second.path(), Provider::Kimi, "pty-2", KIMI_FIXTURE);
    let collect = |source: HistorySource| source.open(None).unwrap().poll(LIVE_MS, None).unwrap();
    assert_eq!(original, resumed);
    assert_ne!(resumed.conversation, other.conversation);
    let remote = std::thread::spawn(move || collect(resumed));
    let direct = collect(original);
    let parallel = remote.join().unwrap();
    assert_eq!(direct.records, parallel.records);
    assert_eq!(direct.checkpoint, parallel.checkpoint);
    assert!(other.open(direct.checkpoint).is_err());
}

#[test]
fn wrong_conversations_do_not_produce_partial_batches() {
    let dir = temp_dir();
    let (source, file) = source(dir.path(), Provider::Claude, "1", CLAUDE_FIXTURE);
    let mut history = source.open(None).unwrap();
    let initial = history.poll(LIVE_MS, None).unwrap();
    let stray = json!({ "type":"assistant", "sessionId":"foreign", "message":{"id":"m", "usage":{"input_tokens":1,"output_tokens":2}} });
    append(&file, format!("{stray}\n").as_bytes());
    assert!(history.poll(LIVE_MS + 1, None).is_err());
    assert_eq!(initial.checkpoint.unwrap().end, CLAUDE_FIXTURE.len() as u64);
}

#[test]
fn damaged_rows_leave_a_durable_gap_and_later_records_are_collected() {
    let dir = temp_dir();
    let (source, file) = source(dir.path(), Provider::Claude, "1", CLAUDE_FIXTURE);
    let mut reader = source.open(None).unwrap();
    let initial = reader.poll(LIVE_MS, None).unwrap().checkpoint.unwrap();
    let line = |id: &str, input: i64| {
        json!({
            "type":"assistant", "sessionId":source.conversation.native_id,
            "message":{"id":id,"usage":{"input_tokens":input,"output_tokens":2}}
        })
    };
    append(
        &file,
        format!("not-json\n{}\n{}\n", line("invalid", -1), line("next", 3)).as_bytes(),
    );
    let batch = reader.poll(LIVE_MS, None).unwrap();
    assert_eq!(batch.records.len(), 1);
    assert_eq!(batch.records[0].key, RecordKey::Message("next".into()));
    let checkpoint = batch.checkpoint.unwrap();
    assert!(checkpoint.has_gap && checkpoint.end > initial.end);

    append(&file, format!("{}\n", line("after-reopen", 4)).as_bytes());
    let batch = source
        .open(Some(checkpoint))
        .unwrap()
        .poll(LIVE_MS, None)
        .unwrap();
    assert_eq!(batch.records.len(), 1);
    assert_eq!(
        batch.records[0].key,
        RecordKey::Message("after-reopen".into())
    );
    assert!(batch.checkpoint.unwrap().has_gap);
}

/// Polls to the end of the log and returns the records with every checkpoint on the way.
fn drain(
    source: &HistorySource,
    checkpoint: Option<HistoryCheckpoint>,
) -> Result<(Vec<UsageRecord>, Vec<HistoryCheckpoint>), UsageError> {
    let mut reader = source.open(checkpoint).unwrap();
    let (mut records, mut checkpoints) = (Vec::new(), Vec::new());
    loop {
        let batch = reader.poll(LIVE_MS, None)?;
        records.extend(batch.records);
        checkpoints.extend(batch.checkpoint);
        if batch.caught_up {
            return Ok((records, checkpoints));
        }
    }
}

#[test]
fn an_overlong_row_is_passed_without_a_gap_and_stays_part_of_the_verified_prefix() {
    let root = temp_dir();
    let (source, file) = source(root.path(), Provider::Kimi, "run", KIMI_FIXTURE);
    let before = drain(&source, None).unwrap().0.len();
    let long = json!({"type": "tool.output", "text": "x".repeat(9 * 1024 * 1024)});
    append(&file, format!("{long}\n").as_bytes());

    let (records, checkpoints) = drain(&source, None).unwrap();
    assert_eq!(records.len(), before);
    assert!(checkpoints.len() > 1, "the row spans several batches");
    let last = checkpoints.last().unwrap().clone();
    assert_eq!(last.end, fs::metadata(&file).unwrap().len());
    assert!(!last.has_gap);

    // Rows after it are collected, from the start as well as from any checkpoint on the way.
    let usage = KIMI_FIXTURE
        .lines()
        .find(|line| line.contains("usage.record"))
        .unwrap();
    append(&file, format!("{usage}\n").as_bytes());
    assert_eq!(drain(&source, None).unwrap().0.len(), before + 1);
    for checkpoint in checkpoints {
        assert_eq!(drain(&source, Some(checkpoint)).unwrap().0.len(), 1);
    }

    // A change inside the skipped row is noticed.
    let changed = fs::read_to_string(&file).unwrap().replacen("xxx", "xyx", 1);
    fs::write(&file, changed).unwrap();
    assert!(matches!(
        drain(&source, Some(last)),
        Err(UsageError::Invalid(_))
    ));
}

#[test]
fn codex_does_not_assign_an_unverified_baseline_or_gap_to_the_current_project() {
    let dir = temp_dir();
    let project = dir.path().join("current-project");
    let meta =
        json!({"type":"session_meta","timestamp":"2026-11-15T01:00:00Z","payload":{"id":CODEX_ID}});
    let context = json!({"type":"turn_context","payload":{"cwd":project}});
    let sample = |input| {
        json!({
            "type":"event_msg","timestamp":"2026-11-15T01:01:00Z",
            "payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":input,"output_tokens":0}}}
        })
    };
    let (source, file) = source(
        dir.path(),
        Provider::Codex,
        "1",
        &format!("{meta}\n{context}\n{}\n", sample(100)),
    );
    append(
        &file,
        format!("not-json\n{context}\n{}\n{}\n", sample(140), sample(150)).as_bytes(),
    );
    let batch = source.open(None).unwrap().poll(LIVE_MS, None).unwrap();
    assert!(batch.checkpoint.unwrap().has_gap);
    assert_eq!(batch.records.len(), 3);
    assert_eq!(batch.records[0].counts.input, 100);
    assert_eq!(batch.records[1].counts.input, 40);
    for record in &batch.records[..2] {
        assert_eq!(record.time, RecordTime::Unknown);
        assert_eq!(record.project_path, None);
    }
    assert_eq!(batch.records[2].counts.input, 10);
    assert_eq!(batch.records[2].project_path.as_deref(), project.to_str());
}

#[test]
fn kimi_backlog_is_dated_by_its_own_record_time() {
    let dir = temp_dir();
    let row = |time: serde_json::Value| {
        format!(
            "{}\n",
            json!({"type":"usage.record", "time":time, "usage":{"inputOther":10,"output":2}})
        )
    };
    let text = [
        row(json!(LIVE_MS)),
        // Seconds, text and missing values are not epoch milliseconds.
        row(json!(LIVE_MS / 1000)),
        row(json!("2026-11-15T01:00:00Z")),
        KIMI_FIXTURE.lines().last().unwrap().to_owned() + "\n",
    ]
    .concat();
    let (source, _) = source(dir.path(), Provider::Kimi, "1", &text);
    let batch = source.open(None).unwrap().poll(LIVE_MS + 9, None).unwrap();
    let times: Vec<_> = batch.records.iter().map(|record| record.time).collect();
    assert_eq!(
        times,
        [
            RecordTime::Event(LIVE_MS),
            RecordTime::Unknown,
            RecordTime::Unknown,
            RecordTime::Unknown
        ]
    );
}

fn models(records: &[UsageRecord]) -> Vec<Option<&str>> {
    records
        .iter()
        .map(|record| record.details.model.as_deref())
        .collect()
}

fn read_all(source: &HistorySource) -> Vec<UsageRecord> {
    source
        .open(None)
        .unwrap()
        .poll(LIVE_MS, None)
        .unwrap()
        .records
}

#[test]
fn the_shared_fixtures_name_only_the_models_their_rows_state() {
    let dir = temp_dir();
    for (provider, fixture, expected) in [
        (Provider::Claude, CLAUDE_FIXTURE, None),
        (Provider::Codex, CODEX_FIXTURE, None),
        (Provider::Kimi, KIMI_FIXTURE, Some("kimi-code/k3")),
        (Provider::Agy, AGY_FIXTURE, Some("gemini-3.8-flash")),
    ] {
        let (source, _) = source(dir.path(), provider, "1", fixture);
        let records = read_all(&source);
        assert!(!records.is_empty());
        assert!(models(&records).iter().all(|model| *model == expected));
    }
}

#[test]
fn claude_details_carry_the_model_cache_lifetime_and_speed() {
    let dir = temp_dir();
    let row = |id: &str, model: serde_json::Value, extra: serde_json::Value| {
        let mut usage = json!({
            "input_tokens":10, "cache_creation_input_tokens":100, "output_tokens":2
        });
        for (key, value) in extra.as_object().unwrap() {
            usage[key] = value.clone();
        }
        let message = json!({"id":id, "model":model, "usage":usage});
        format!(
            "{}\n",
            json!({"type":"assistant", "sessionId":CLAUDE_ID, "message":message})
        )
    };
    let hour =
        |tokens: u64| json!({"ephemeral_5m_input_tokens":0, "ephemeral_1h_input_tokens":tokens});
    let text = [
        row(
            "a",
            json!(" claude-opus-5-6 "),
            json!({"speed":"fast", "cache_creation":hour(60)}),
        ),
        row("b", json!("claude-opus-5-6"), json!({"speed":"standard"})),
        // More than was written at all says nothing about the split.
        row(
            "c",
            json!("<synthetic>"),
            json!({"cache_creation":hour(101)}),
        ),
        row("d", json!("x".repeat(129)), json!({})),
        row("e", json!("a\nb"), json!({})),
        row("f", json!(7), json!({})),
    ]
    .concat();
    let (source, _) = source(dir.path(), Provider::Claude, "1", &text);
    let records = read_all(&source);
    assert_eq!(
        records[0].details,
        UsageDetails {
            model: Some("claude-opus-5-6".into()),
            cache_write_1h: 60,
            fast: true,
        }
    );
    assert_eq!(
        records[1].details,
        UsageDetails {
            model: Some("claude-opus-5-6".into()),
            ..UsageDetails::default()
        }
    );
    assert_eq!(records.len(), 6);
    for record in &records[2..] {
        assert_eq!(record.details, UsageDetails::default());
    }
}

#[test]
fn codex_usage_takes_the_latest_turn_model_across_a_resume() {
    let dir = temp_dir();
    let at = |second: u32| format!("2026-11-15T01:00:{second:02}Z");
    let meta = json!({"type":"session_meta", "timestamp":at(0), "payload":{"id":CODEX_ID}});
    let turn =
        |model: &str| json!({"type":"turn_context", "payload":{"cwd":"/project", "model":model}});
    let sample = |input: u64, second: u32| {
        let total = json!({"input_tokens":input, "output_tokens":1});
        let info = json!({"total_token_usage":total, "last_token_usage":total});
        json!({"type":"event_msg", "timestamp":at(second), "payload":{"type":"token_count", "info":info}})
    };
    let lines = |rows: &[serde_json::Value]| {
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>()
    };
    let text = lines(&[
        meta.clone(),
        turn("gpt-6.2-sol"),
        sample(10, 1),
        turn("gpt-6-luna"),
        sample(30, 2),
    ]);
    let (source, file) = source(dir.path(), Provider::Codex, "1", &text);
    let first = source.open(None).unwrap().poll(LIVE_MS, None).unwrap();
    assert_eq!(
        models(&first.records),
        [Some("gpt-6.2-sol"), Some("gpt-6-luna")]
    );

    // The model precedes the checkpoint; reopening replays that prefix and recovers it.
    append(&file, lines(&[sample(60, 3)]).as_bytes());
    let resumed = source
        .open(first.checkpoint)
        .unwrap()
        .poll(LIVE_MS, None)
        .unwrap();
    assert_eq!(models(&resumed.records), [Some("gpt-6-luna")]);

    // A damaged line may have changed the model, and the next delta may span both.
    append(
        &file,
        format!(
            "not-json\n{}",
            lines(&[
                sample(70, 4),
                sample(80, 5),
                turn("gpt-6.2-sol"),
                sample(90, 6)
            ])
        )
        .as_bytes(),
    );
    assert_eq!(
        models(&read_all(&source))[2..],
        [Some("gpt-6-luna"), None, None, Some("gpt-6.2-sol")]
    );

    // A first total that is not the first request covers earlier, unseen ones.
    let mut baseline = sample(500, 1);
    baseline["payload"]["info"]["last_token_usage"]["input_tokens"] = json!(20);
    fs::write(&file, lines(&[meta, turn("gpt-6.2-sol"), baseline])).unwrap();
    assert_eq!(models(&read_all(&source)), [None]);
}
