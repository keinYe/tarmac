//! Ported from the Codex and HookUsage cases of v3 `usage.test.ts`. The record-independent IO
//! cases (overlapping reads, split UTF-8, rotation, large first loads) belong to `JsonlTail`
//! (`src/usage/tests.rs`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tarmac_proto::{HookEnvelope, Provider, RateLimits, RateWindow, TokenUsage, UsageScope};

use super::*;
use crate::codex::Codex;
use crate::test_support::temp_dir;
use crate::{Agent, AgentEnv, UsageContext};

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn session(id: &str) -> Value {
    json!({"type": "session_meta", "payload": {"id": id}})
}

fn codex(input: u64, output: u64) -> Value {
    json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
        "total_token_usage": {"input_tokens": input, "output_tokens": output,
            "total_tokens": input + output, "cached_input_tokens": 800, "reasoning_output_tokens": 50},
    }}})
}

fn quota(at: &str, limit_id: &str, extra: Value) -> Value {
    let mut limits = json!({"limit_id": limit_id,
        "primary": {"window_minutes": 10080, "used_percent": 7, "resets_at": 2_000_000_000_i64},
        "secondary": {"window_minutes": 300, "used_percent": 37, "resets_at": 1_900_000_000_i64}});
    if let (Some(limits), Value::Object(extra)) = (limits.as_object_mut(), extra) {
        limits.extend(extra);
    }
    json!({"timestamp": at, "type": "event_msg", "payload": {
        "type": "token_count", "info": null, "rate_limits": limits}})
}

struct Fixture {
    _dir: tempfile::TempDir,
    file: PathBuf,
    env: AgentEnv,
}

impl Fixture {
    fn new(data: &str) -> Self {
        let dir = temp_dir();
        let file = dir.path().join("session.jsonl");
        fs::write(&file, data).unwrap();
        let env = AgentEnv::new(dir.path(), dir.path());
        Self {
            _dir: dir,
            file,
            env,
        }
    }

    fn reader(&self, session: Option<&str>) -> Box<dyn UsageReader> {
        reader_for(&self.env, &self.file, session).expect("reader")
    }

    fn append(&self, text: &str) {
        OpenOptions::new()
            .append(true)
            .open(&self.file)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }
}

fn reader_for(env: &AgentEnv, file: &Path, session: Option<&str>) -> Option<Box<dyn UsageReader>> {
    Codex.usage_reader(&UsageContext {
        env,
        pid: 42,
        agent_run_id: "42",
        agent_session_id: session,
        record: Some(file),
    })
}

fn usage(input: u64, output: u64, cache_read: u64, total: u64) -> TokenUsage {
    TokenUsage {
        provider: Provider::Codex,
        agent_session_id: "s".into(),
        agent_run_id: "42".into(),
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: 0,
        total_tokens: total,
        scope: None,
        rate_limits: None,
        context: None,
    }
}

fn error(result: Result<Option<TokenUsage>, UsageError>) -> String {
    result.expect_err("reader must fail").to_string()
}

#[test]
fn codex_uses_the_latest_cumulative_snapshot_without_adding_cache_or_reasoning_twice() {
    let t = Fixture::new(&jsonl(&[session("s"), codex(1000, 100), codex(1000, 100)]));
    let mut reader = t.reader(Some("s"));
    assert_eq!(reader.poll().unwrap().map(|u| u.total_tokens), Some(1100));
    t.append(&jsonl(&[
        codex(1500, 200),
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}),
    ]));
    assert_eq!(reader.poll().unwrap(), Some(usage(1500, 200, 800, 1700)));
    assert_eq!(
        reader.poll().unwrap(),
        Some(usage(1500, 200, 800, 1700)),
        "unchanged reads do not add again"
    );
}

#[test]
fn codex_quota_only_events_retain_tokens_use_window_metadata_and_ignore_separate_pools() {
    let t = Fixture::new(&jsonl(&[
        session("s"),
        codex(1000, 100),
        quota("2026-11-15T01:00:00Z", "codex", json!({})),
    ]));
    let mut reader = t.reader(Some("s"));
    let first = reader.poll().unwrap().expect("usage");
    assert_eq!(first.total_tokens, 1100);
    let limits = RateLimits {
        observed_at: "2026-11-15T01:00:00.000Z".into(),
        source: None,
        windows: vec![
            RateWindow {
                window_minutes: 10080,
                period: None,
                used_percent: 7.0,
                resets_at: 2_000_000_000,
            },
            RateWindow {
                window_minutes: 300,
                period: None,
                used_percent: 37.0,
                resets_at: 1_900_000_000,
            },
        ],
    };
    assert_eq!(first.rate_limits.as_ref(), Some(&limits));
    // Another pool and an older record never replace the account limits.
    t.append(&jsonl(&[
        quota("2026-11-15T02:00:00Z", "codex_spark", json!({})),
        quota("2026-11-14T01:00:00Z", "codex", json!({})),
    ]));
    assert_eq!(reader.poll().unwrap().unwrap().rate_limits, Some(limits));
    t.append(&jsonl(&[quota(
        "2026-11-15T03:00:00Z",
        "codex",
        json!({"primary": {"window_minutes": 300, "used_percent": -1, "resets_at": 1_900_000_000_i64},
            "secondary": null}),
    )]));
    let latest = reader.poll().unwrap().unwrap();
    assert_eq!(latest.rate_limits, None);
    assert_eq!(
        latest.total_tokens, 1100,
        "invalid quota does not discard valid token counts"
    );
    fs::write(&t.file, jsonl(&[session("s"), codex(1500, 100)])).unwrap();
    assert_eq!(
        reader.poll().unwrap().unwrap().rate_limits,
        None,
        "truncation clears earlier account data"
    );
}

#[test]
fn quota_windows_are_validated_one_by_one() {
    let window = |bucket: Value| {
        let t = Fixture::new(&jsonl(&[
            session("s"),
            codex(1000, 100),
            quota(
                "2026-11-15T01:00:00Z",
                "codex",
                json!({"primary": bucket, "secondary": null}),
            ),
        ]));
        let mut reader = t.reader(Some("s"));
        reader
            .poll()
            .unwrap()
            .unwrap()
            .rate_limits
            .map(|limits| limits.windows)
    };
    let valid =
        json!({"window_minutes": 300.0, "used_percent": 100, "resets_at": 1_900_000_000_i64});
    assert_eq!(
        window(valid),
        Some(vec![RateWindow {
            window_minutes: 300,
            period: None,
            used_percent: 100.0,
            resets_at: 1_900_000_000
        }])
    );
    for bad in [
        json!({"window_minutes": 0, "used_percent": 1, "resets_at": 1}),
        json!({"window_minutes": 1.5, "used_percent": 1, "resets_at": 1}),
        json!({"window_minutes": 300, "used_percent": 100.5, "resets_at": 1}),
        json!({"window_minutes": 300, "used_percent": "7", "resets_at": 1}),
        json!({"window_minutes": 300, "used_percent": 1, "resets_at": 0}),
        json!({"window_minutes": 300, "used_percent": 1, "resets_at": 9_000_000_000_000_i64}),
        json!({"window_minutes": 300, "used_percent": 1}),
        json!("bucket"),
    ] {
        assert_eq!(window(bad.clone()), None, "{bad}");
    }
    // A quota row without a valid time is not adopted.
    let t = Fixture::new(&jsonl(&[
        session("s"),
        codex(1000, 100),
        quota("yesterday", "codex", json!({})),
    ]));
    assert_eq!(
        t.reader(Some("s")).poll().unwrap().unwrap().rate_limits,
        None
    );
}

#[test]
fn a_process_associated_codex_file_needs_its_own_session_metadata() {
    let t = Fixture::new(&jsonl(&[session("s"), codex(1000, 100)]));
    let mut discovered = t.reader(None);
    assert_eq!(
        discovered.poll().unwrap().map(|u| u.agent_session_id),
        Some("s".into())
    );
    fs::write(&t.file, jsonl(&[codex(1000, 100)])).unwrap();
    assert!(error(discovered.poll()).contains("会话关联"));
}

#[test]
fn a_different_conversation_is_rejected_even_when_the_file_contains_valid_usage() {
    let t = Fixture::new(&jsonl(&[session("other"), codex(1000, 100)]));
    assert!(error(t.reader(Some("s")).poll()).contains("不匹配"));
    let t = Fixture::new(&jsonl(&[session("s"), session("other"), codex(1000, 100)]));
    assert!(error(t.reader(None).poll()).contains("不匹配"));
}

#[test]
fn invalid_counters_and_malformed_records_never_become_plausible_totals() {
    let t = Fixture::new(&jsonl(&[session("s"), codex(10, 5)]));
    assert!(error(t.reader(Some("s")).poll()).contains("缓存"));
    let count = |usage: Value| {
        let row = json!({"type": "event_msg", "payload": {"type": "token_count",
            "info": {"total_token_usage": usage}}});
        let t = Fixture::new(&jsonl(&[session("s"), row]));
        t.reader(Some("s")).poll()
    };
    for bad in [
        json!({"input_tokens": -1, "output_tokens": 1}),
        json!({"input_tokens": 1.5, "output_tokens": 1}),
        json!({"input_tokens": 9_007_199_254_740_992_u64, "output_tokens": 1}),
        json!({"output_tokens": 1}),
        json!({"input_tokens": 1, "output_tokens": 1, "total_tokens": "2"}),
    ] {
        assert!(error(count(bad.clone())).contains("无效"), "{bad}");
    }
    // Absent or null optional counts are 0; an absent total is input plus output.
    assert_eq!(
        count(json!({"input_tokens": 10, "output_tokens": 2, "cached_input_tokens": null}))
            .unwrap(),
        Some(usage(10, 2, 0, 12))
    );
    let t = Fixture::new("{broken}\n");
    assert!(error(t.reader(Some("s")).poll()).contains("无法解析"));
    let t = Fixture::new(&jsonl(&[json!({"type": "session_meta", "payload": {}})]));
    assert!(error(t.reader(None).poll()).contains("缺少 ID"));
}

#[test]
fn a_failure_is_sticky_until_the_file_is_replaced() {
    let t = Fixture::new(&jsonl(&[session("s"), codex(10, 5)]));
    let mut reader = t.reader(Some("s"));
    assert!(error(reader.poll()).contains("缓存"));
    t.append(&jsonl(&[codex(1000, 100)]));
    assert!(
        error(reader.poll()).contains("缓存"),
        "later valid rows do not clear it"
    );
    fs::write(&t.file, jsonl(&[session("s"), codex(1000, 100)])).unwrap();
    assert_eq!(reader.poll().unwrap().map(|u| u.total_tokens), Some(1100));
}

#[test]
fn unknown_rows_partial_lines_and_empty_files_do_not_fabricate_usage() {
    let t = Fixture::new("");
    let mut reader = t.reader(Some("s"));
    assert_eq!(reader.poll().unwrap(), None);
    t.append(&jsonl(&[
        json!({"type": "response_item", "payload": {}}),
        json!([1, 2]),
    ]));
    assert_eq!(reader.poll().unwrap(), None);
    let line = jsonl(&[codex(1000, 100)]);
    t.append(&line[..30]);
    assert_eq!(reader.poll().unwrap(), None, "a partial line waits");
    t.append(&line[30..]);
    assert_eq!(reader.poll().unwrap().map(|u| u.total_tokens), Some(1100));
}

#[test]
fn the_fixture_rollout_reports_tokens_and_only_the_codex_pool() {
    let t = Fixture::new(include_str!("../fixtures/rollout.jsonl"));
    let usage = t.reader(None).poll().unwrap().expect("usage");
    assert_eq!(
        usage.agent_session_id,
        "0193a6b2-7c1d-7e8f-9a0b-1c2d3e4f5a6b"
    );
    assert_eq!(
        (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.total_tokens
        ),
        (1000, 800, 1100)
    );
    let limits = usage.rate_limits.expect("limits");
    assert_eq!(limits.observed_at, "2026-11-15T01:00:09.000Z");
    assert_eq!(
        limits
            .windows
            .iter()
            .map(|w| (w.window_minutes, w.used_percent))
            .collect::<Vec<_>>(),
        [(10080, 7.0), (300, 37.5)]
    );
}

#[test]
fn a_reader_needs_an_exact_absolute_record() {
    let t = Fixture::new("");
    assert!(reader_for(&t.env, Path::new("relative.jsonl"), Some("s")).is_none());
    let ctx = UsageContext {
        env: &t.env,
        pid: 42,
        agent_run_id: "42",
        agent_session_id: Some("s"),
        record: None,
    };
    assert!(
        Codex.usage_reader(&ctx).is_none(),
        "never searches for a record"
    );
    let mut missing = reader_for(&t.env, &t.file.with_extension("gone"), Some("s")).unwrap();
    assert!(missing.poll().is_err());
}

fn hook_event(id: &str, payload: Value) -> HookEnvelope {
    HookEnvelope {
        event_id: id.into(),
        session_id: "pty".into(),
        instance_id: "instance".into(),
        provider: Provider::Codex,
        agent_pid: None,
        hook_pid: None,
        hook_started_at: None,
        payload: payload.as_object().unwrap().clone(),
    }
}

#[test]
fn codex_per_attempt_hooks_count_only_delivered_events_without_double_counting_cache_or_retries() {
    let mut reader = HookUsage::new();
    let payload = json!({"session_id": "s", "hook_event_name": "PostModelRequest", "token_usage": {
        "input_tokens": 100, "output_tokens": 20, "cached_input_tokens": 80, "reasoning_output_tokens": 10}});
    let event = hook_event("a", payload.clone());
    reader.apply(&event, "42");
    reader.apply(&event, "42");
    let view = reader.view().unwrap();
    assert_eq!(view.total_tokens, 120);
    assert_eq!(view.scope, Some(UsageScope::Observed));
    reader.apply(&hook_event("b", payload.clone()), "42");
    assert_eq!(
        reader
            .view()
            .map(|u| (u.input_tokens, u.cache_read_tokens, u.total_tokens)),
        Some((200, 160, 240))
    );
    let with = |field: &str, value: Value| {
        let mut payload = payload.clone();
        payload[field] = value;
        payload
    };
    for (id, payload) in [
        ("foreign", with("session_id", json!("other"))),
        ("null", with("token_usage", Value::Null)),
        (
            "invalid",
            with(
                "token_usage",
                json!({"input_tokens": -1, "output_tokens": 2}),
            ),
        ),
        (
            "cache",
            with(
                "token_usage",
                json!({"input_tokens": 1, "output_tokens": 2, "cached_input_tokens": 5}),
            ),
        ),
        ("pre", with("hook_event_name", json!("PreModelRequest"))),
        ("empty-session", with("session_id", json!(""))),
    ] {
        reader.apply(&hook_event(id, payload), "42");
    }
    reader.apply(&hook_event("other-run", payload.clone()), "43");
    let mut claude = hook_event("claude", payload);
    claude.provider = Provider::Claude;
    reader.apply(&claude, "42");
    assert_eq!(reader.view().map(|u| u.total_tokens), Some(240));
    reader.reset();
    assert_eq!(reader.view(), None);
}

#[test]
fn codex_rollout_extracts_model_reasoning_effort_and_context_window_with_graceful_fallback() {
    use tarmac_proto::{ContextUsage, ReasoningEffort};
    use tarmac_sys::process::ProcessEntry;

    let t = Fixture::new(&jsonl(&[
        session("s"),
        json!({
            "timestamp": "2026-11-15T01:00:01.000Z",
            "type": "turn_context",
            "payload": {
                "cwd": "/project",
                "model": "gpt-5.3-codex",
                "effort": "xhigh",
                "model_context_window": 256_000
            }
        }),
        json!({
            "timestamp": "2026-11-15T01:00:09.000Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 500_000,
                        "cached_input_tokens": 300_000,
                        "output_tokens": 12_000,
                        "total_tokens": 512_000
                    },
                    "last_token_usage": {
                        "input_tokens": 128_000,
                        "cached_input_tokens": 90_000,
                        "output_tokens": 1_200
                    },
                    "model_context_window": 256_000
                }
            }
        }),
    ]));
    let mut reader = t.reader(Some("s"));
    let polled = reader.poll().unwrap().unwrap();
    assert_eq!(
        polled.context,
        Some(ContextUsage {
            used_tokens: 128_000,
            limit_tokens: Some(256_000),
            used_percent: Some(50.0),
        })
    );
    let meta = reader.session_meta();
    assert_eq!(meta.model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(meta.reasoning_effort, Some(ReasoningEffort::XHigh));
    assert_eq!(meta.context, polled.context);

    // Unknown effort degrades to None while keeping model and context.
    t.append(&jsonl(&[json!({
        "type": "event_msg",
        "payload": {
            "type": "thread_settings_applied",
            "model": "gpt-5.3-codex-mini",
            "reasoning_effort": "unknown-tier"
        }
    })]));
    let _ = reader.poll().unwrap();
    assert_eq!(
        reader.session_meta().model.as_deref(),
        Some("gpt-5.3-codex-mini")
    );
    assert_eq!(
        reader.session_meta().reasoning_effort,
        Some(ReasoningEffort::XHigh)
    );

    // CLI `--model` flag extraction.
    let proc_flag = ProcessEntry {
        pid: 10,
        ppid: 1,
        pgid: 10,
        tpgid: 10,
        state: 'S',
        command: "codex".into(),
        executable: None,
        argv: Some(vec![
            "codex".into(),
            "-p".into(),
            "work".into(),
            "--model".into(),
            "gpt-5.3-codex".into(),
        ]),
        started_at: None,
    };
    assert_eq!(
        Codex.process_model(&proc_flag).as_deref(),
        Some("gpt-5.3-codex")
    );
    let proc_eq = ProcessEntry {
        argv: Some(vec!["codex".into(), "--model=o4-mini".into()]),
        ..proc_flag.clone()
    };
    assert_eq!(Codex.process_model(&proc_eq).as_deref(), Some("o4-mini"));
    let proc_none = ProcessEntry {
        argv: Some(vec![
            "codex".into(),
            "--".into(),
            "--model".into(),
            "ignored".into(),
        ]),
        ..proc_flag
    };
    assert_eq!(Codex.process_model(&proc_none), None);
}
