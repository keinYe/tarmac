//! Port of the v3 `packages/daemon/src/state.test.ts`. Synthetic protocol fixtures: these are not
//! recordings of installed agent behavior.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tarmac_proto::{Activity, AgentView, HookEnvelope, Provider};

use super::*;

const NOW: u64 = 10_000_000;

fn event_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("event-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn event(name: &str, payload: Value, provider: Provider) -> HookEnvelope {
    let mut map = serde_json::Map::new();
    map.insert("session_id".into(), "agent-session".into());
    map.insert("hook_event_name".into(), name.into());
    if let Value::Object(extra) = payload {
        map.extend(extra);
    }
    HookEnvelope {
        event_id: event_id(),
        session_id: "pty".into(),
        instance_id: "instance".into(),
        provider,
        agent_pid: None,
        hook_pid: None,
        hook_started_at: None,
        payload: map,
    }
}

fn codex(name: &str, payload: Value) -> HookEnvelope {
    event(name, payload, Provider::Codex)
}

fn at(mut event: HookEnvelope, time: u64) -> HookEnvelope {
    event.hook_started_at = Some(time);
    event
}

fn tracker() -> StateTracker {
    let mut state = StateTracker::new();
    state.bind("instance", "process-1").unwrap();
    state
}

impl StateTracker {
    fn feed(&mut self, event: HookEnvelope) -> Option<AgentView> {
        self.apply(&event, "process-1", NOW)
    }
    fn activity(&self) -> Option<Activity> {
        self.view().map(|view| view.activity)
    }
    fn reason(&self) -> Option<String> {
        self.view().and_then(|view| view.reason)
    }
    fn pending_tools(&self) -> Vec<String> {
        self.view()
            .map(|view| view.pending_tools)
            .unwrap_or_default()
    }
}

#[test]
fn waiting_turns_idle_after_the_tui_threshold_and_the_clock_restarts_on_any_other_view() {
    let mut clock = IdleClock::default();
    let waiting = AgentView {
        provider: Provider::Claude,
        agent_session_id: "a".into(),
        agent_run_id: "7".into(),
        activity: Activity::Waiting,
        reason: None,
        turn_id: Some("t1".into()),
        pending_tools: vec![],
        model: None,
        reasoning_effort: None,
    };
    let with = |activity| AgentView {
        activity,
        ..waiting.clone()
    };
    assert_eq!(IDLE_AFTER_MS, 120_000);
    assert_eq!(clock.present(None, 0), None);
    let activity = |clock: &mut IdleClock, view: &AgentView, now| {
        clock.present(Some(view.clone()), now).unwrap().activity
    };
    assert_eq!(activity(&mut clock, &waiting, 1000), Activity::Waiting);
    assert_eq!(
        activity(&mut clock, &waiting, 1000 + IDLE_AFTER_MS - 1),
        Activity::Waiting
    );
    assert_eq!(
        activity(&mut clock, &waiting, 1000 + IDLE_AFTER_MS),
        Activity::Idle
    );
    assert_eq!(
        waiting.activity,
        Activity::Waiting,
        "the tracked view itself is never rewritten"
    );
    // Working in between restarts the clock even when the next turn ends with the same identity.
    assert_eq!(
        activity(&mut clock, &with(Activity::Working), 200_000),
        Activity::Working
    );
    assert_eq!(activity(&mut clock, &waiting, 200_001), Activity::Waiting);
    assert_eq!(
        activity(&mut clock, &waiting, 200_001 + IDLE_AFTER_MS),
        Activity::Idle
    );
    // A new turn, conversation or run seen only while waiting also restarts it.
    let changes = [
        AgentView {
            turn_id: Some("t2".into()),
            ..waiting.clone()
        },
        AgentView {
            agent_session_id: "b".into(),
            ..waiting.clone()
        },
        AgentView {
            agent_run_id: "8".into(),
            ..waiting.clone()
        },
    ];
    for view in changes {
        assert_eq!(activity(&mut clock, &view, 900_000), Activity::Waiting);
        assert_eq!(
            activity(&mut clock, &view, 900_000 + IDLE_AFTER_MS),
            Activity::Idle
        );
    }
    // Other states pass through untouched however long they last.
    for state in [
        Activity::Running,
        Activity::Working,
        Activity::Permission,
        Activity::Exited,
    ] {
        assert_eq!(activity(&mut clock, &with(state), 0), state);
        assert_eq!(
            activity(&mut clock, &with(state), 10 * IDLE_AFTER_MS),
            state
        );
    }
}

#[test]
fn a_hook_cannot_bind_itself_to_a_foreground_process() {
    let mut state = StateTracker::new();
    assert_eq!(state.feed(codex("SessionStart", json!({}))), None);
    state.bind("instance", "process-1").unwrap();
    assert_eq!(
        state
            .feed(codex("SessionStart", json!({})))
            .map(|v| v.activity),
        Some(Activity::Running)
    );
    assert_eq!(state.bind("", "process-1"), Err(EmptyBinding));
    assert_eq!(state.bind("instance", ""), Err(EmptyBinding));
}

#[test]
fn bound_instance_and_foreground_run_reject_stale_hooks_exit_is_final() {
    let mut state = tracker();
    let initial = codex(
        "UserPromptSubmit",
        json!({"turn_id": "t1", "prompt": "work"}),
    );
    assert_eq!(state.feed(initial).unwrap().activity, Activity::Working);
    assert_eq!(
        state
            .apply(&codex("Stop", json!({})), "old-process", NOW)
            .unwrap()
            .activity,
        Activity::Working
    );
    let mut other = codex("Stop", json!({}));
    other.instance_id = "old-instance".into();
    assert_eq!(state.feed(other).unwrap().activity, Activity::Working);
    state.exit();
    assert_eq!(
        state
            .feed(codex("UserPromptSubmit", json!({"prompt": "late"})))
            .unwrap()
            .activity,
        Activity::Exited
    );
    state.bind("instance", "process-2").unwrap();
    assert_eq!(state.view(), None);
    state.reset();
    assert_eq!(
        state.apply(&codex("SessionStart", json!({})), "process-2", NOW),
        None
    );
}

#[test]
fn new_turns_retire_previous_turns_and_ignore_late_old_results() {
    let mut state = tracker();
    state.feed(codex(
        "UserPromptSubmit",
        json!({"turn_id": "t1", "prompt": "first"}),
    ));
    state.feed(codex(
        "PermissionRequest",
        json!({"turn_id": "t1", "tool_use_id": "tool-1"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Permission));
    state.feed(codex(
        "UserPromptSubmit",
        json!({"turn_id": "t2", "prompt": "second"}),
    ));
    for name in [
        "Stop",
        "PermissionRequest",
        "PostToolUse",
        "UserPromptSubmit",
    ] {
        state.feed(codex(
            name,
            json!({"turn_id": "t1", "tool_use_id": "tool-1", "prompt": "old"}),
        ));
        assert_eq!(state.activity(), Some(Activity::Working));
        assert_eq!(state.view().unwrap().turn_id.as_deref(), Some("t2"));
    }
    state.feed(codex("Stop", json!({"turn_id": "unknown-turn"})));
    assert_eq!(state.activity(), Some(Activity::Working));
}

#[test]
fn separate_permissions_stay_pending_until_each_correlated_tool_returns() {
    let mut state = tracker();
    state.feed(codex("UserPromptSubmit", json!({"turn_id": "turn"})));
    for tool in ["a", "b"] {
        state.feed(codex(
            "PermissionRequest",
            json!({"turn_id": "turn", "tool_use_id": tool}),
        ));
    }
    state.feed(codex(
        "PreToolUse",
        json!({"turn_id": "turn", "tool_use_id": "a"}),
    ));
    state.feed(codex(
        "PostToolUse",
        json!({"turn_id": "turn", "tool_use_id": "unrelated"}),
    ));
    assert_eq!(state.pending_tools(), ["a", "b"]);
    state.feed(codex(
        "PostToolUse",
        json!({"turn_id": "turn", "tool_use_id": "a"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Permission));
    assert_eq!(state.pending_tools(), ["b"]);
    state.feed(codex(
        "PostToolUseFailure",
        json!({"turn_id": "turn", "tool_use_id": "b"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Working));
    assert!(state.pending_tools().is_empty());
}

#[test]
fn permission_without_tool_id_cannot_be_cleared_by_an_unrelated_result() {
    let mut state = tracker();
    state.feed(codex("PermissionRequest", json!({"tool_name": "Bash"})));
    assert_eq!(state.reason().as_deref(), Some("permission_has_no_tool_id"));
    state.feed(codex(
        "PostToolUse",
        json!({"tool_name": "Bash", "tool_use_id": "a"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Permission));
    state.feed(codex("UnexpectedEvent", json!({})));
    assert_eq!(state.activity(), Some(Activity::Permission));
    state.feed(codex("Stop", json!({})));
    assert_eq!(state.activity(), Some(Activity::Waiting));
}

#[test]
fn subagent_hooks_and_completions_cannot_overwrite_parent_state() {
    let mut state = tracker();
    state.feed(codex("UserPromptSubmit", json!({"turn_id": "turn"})));
    state.feed(codex(
        "Stop",
        json!({"turn_id": "turn", "agent_id": "child"}),
    ));
    state.feed(codex("SubagentStop", json!({"turn_id": "turn"})));
    assert_eq!(state.activity(), Some(Activity::Working));
    state.feed(codex(
        "PermissionRequest",
        json!({"turn_id": "turn", "agent_id": "child"}),
    ));
    assert!(state.pending_tools().is_empty());
}

#[test]
fn same_session_session_start_does_not_reset_working_state_retired_sessions_stay_retired() {
    let mut state = tracker();
    state.feed(codex("UserPromptSubmit", json!({"turn_id": "turn"})));
    state.feed(codex("SessionStart", json!({"source": "compact"})));
    assert_eq!(state.activity(), Some(Activity::Working));
    state.feed(codex("Stop", json!({"session_id": "other-session"})));
    assert_eq!(state.view().unwrap().agent_session_id, "agent-session");
    state.feed(codex(
        "SessionStart",
        json!({"session_id": "other-session"}),
    ));
    assert_eq!(state.view().unwrap().agent_session_id, "other-session");
    state.feed(codex("SessionStart", json!({})));
    assert_eq!(state.view().unwrap().agent_session_id, "other-session");
}

#[test]
fn stop_continuations_and_background_work_degrade_conservatively() {
    for payload in [
        json!({"stop_hook_active": true}),
        json!({"background_tasks": [{"id": "background"}]}),
        json!({"session_crons": [{"id": "scheduled"}]}),
    ] {
        let mut state = tracker();
        state.feed(codex("UserPromptSubmit", json!({"turn_id": "t"})));
        let mut stop = json!({"turn_id": "t"});
        stop.as_object_mut()
            .unwrap()
            .extend(payload.as_object().unwrap().clone());
        state.feed(codex("Stop", stop));
        assert_eq!(state.activity(), Some(Activity::Running));
        assert_eq!(state.reason().as_deref(), Some("stop_may_continue"));
    }
}

#[test]
fn provider_specific_interrupt_api_failure_and_auto_denial_have_limited_meanings() {
    let mut state = tracker();
    state.feed(codex(
        "PermissionRequest",
        json!({"turn_id": "t", "tool_use_id": "a"}),
    ));
    state.feed(codex("Interrupt", json!({"turn_id": "t"})));
    assert_eq!(state.activity(), Some(Activity::Running));
    assert_eq!(state.reason().as_deref(), Some("turn_interrupted"));
    state.reset();
    state.bind("instance", "process-1").unwrap();
    let claude = |name, payload| event(name, payload, Provider::Claude);
    state.feed(claude("PermissionRequest", json!({"tool_use_id": "a"})));
    state.feed(claude(
        "PermissionDenied",
        json!({"tool_use_id": "a", "permission_mode": "default"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Permission));
    state.feed(claude("StopFailure", json!({})));
    assert_eq!(state.activity(), Some(Activity::Running));
    assert_eq!(state.reason().as_deref(), Some("turn_failed"));
    state.feed(claude("PermissionRequest", json!({"tool_use_id": "a"})));
    state.feed(claude(
        "PermissionDenied",
        json!({"tool_use_id": "a", "permission_mode": "auto"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Running));
    assert!(state.pending_tools().is_empty());
}

#[test]
fn duplicate_prompt_and_missing_fields_cannot_clear_a_permission() {
    let mut state = tracker();
    let prompt = codex("UserPromptSubmit", json!({"turn_id": "t"}));
    state.feed(prompt.clone());
    state.feed(codex(
        "PermissionRequest",
        json!({"turn_id": "t", "tool_use_id": "a"}),
    ));
    state.feed(prompt);
    state.feed(codex("Stop", json!({"session_id": ""})));
    state.feed(codex("", json!({"session_id": "agent-session"})));
    assert_eq!(state.activity(), Some(Activity::Permission));
    let mut copy = state.view().unwrap();
    copy.pending_tools.clear();
    assert_eq!(state.pending_tools(), ["a"]);
}

#[test]
fn a_notification_without_current_turn_evidence_cannot_end_a_newer_working_turn() {
    let mut state = tracker();
    state.feed(codex("UserPromptSubmit", json!({"turn_id": "t"})));
    state.feed(codex(
        "Notification",
        json!({"notification_type": "idle_prompt"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Running));
    assert_eq!(
        state.reason().as_deref(),
        Some("idle_without_turn_correlation")
    );
    state.feed(codex(
        "Notification",
        json!({"notification_type": "idle_prompt", "turn_id": "t"}),
    ));
    assert_eq!(state.activity(), Some(Activity::Waiting));
}

#[test]
fn claude_idle_prompt_after_its_stop_keeps_waiting_while_one_older_than_the_latest_submit_cannot_end_it()
 {
    let mut state = tracker();
    let mut apply =
        |name, time, payload| state.feed(at(event(name, payload, Provider::Claude), time));
    apply("UserPromptSubmit", 1000, json!({"prompt": "first"}));
    assert_eq!(
        apply("Stop", 1100, json!({})).unwrap().activity,
        Activity::Waiting
    );
    // Claude sends idle_prompt about 60 s after the turn ends, without a turn id.
    let view = apply(
        "Notification",
        61_100,
        json!({"notification_type": "idle_prompt"}),
    );
    assert_eq!(view.unwrap().activity, Activity::Waiting);
    apply("UserPromptSubmit", 70_000, json!({"prompt": "second"}));
    let view = apply(
        "Notification",
        65_000,
        json!({"notification_type": "idle_prompt"}),
    );
    assert_ne!(
        view.unwrap().activity,
        Activity::Waiting,
        "a notification older than the latest submit is not completion"
    );
}

#[test]
fn claude_without_turn_ids_exposes_unresolved_completion_instead_of_trusting_an_old_stop() {
    let mut state = tracker();
    let claude = |name, payload| event(name, payload, Provider::Claude);
    state.feed(claude("UserPromptSubmit", json!({"prompt": "first"})));
    state.feed(claude("UserPromptSubmit", json!({"prompt": "second"})));
    state.feed(claude("Stop", json!({})));
    assert_eq!(state.activity(), Some(Activity::Running));
    assert_eq!(
        state.reason().as_deref(),
        Some("stop_without_turn_correlation")
    );
    state.feed(claude("PermissionRequest", json!({})));
    state.feed(claude("Stop", json!({})));
    assert_eq!(state.activity(), Some(Activity::Permission));
    assert_eq!(
        state.reason().as_deref(),
        Some("stop_without_turn_correlation")
    );
}

#[test]
fn synchronous_claude_hooks_complete_without_native_turn_ids_and_reject_delayed_old_invocations() {
    let mut state = tracker();
    let mut apply = |name, time, payload| {
        state
            .feed(at(event(name, payload, Provider::Claude), time))
            .unwrap()
            .activity
    };
    apply("UserPromptSubmit", 1000, json!({"prompt": "first"}));
    assert_eq!(apply("Stop", 1100, json!({})), Activity::Waiting);
    apply("UserPromptSubmit", 2000, json!({"prompt": "second"}));
    assert_eq!(apply("Stop", 1500, json!({})), Activity::Working);
    apply(
        "PreToolUse",
        2100,
        json!({"tool_use_id": "a", "tool_name": "Bash"}),
    );
    assert_eq!(
        apply("PermissionRequest", 2200, json!({"tool_name": "Bash"})),
        Activity::Permission
    );
    assert_eq!(
        apply(
            "PostToolUse",
            2300,
            json!({"tool_use_id": "a", "tool_name": "Bash"})
        ),
        Activity::Working
    );
    assert_eq!(apply("Stop", 2400, json!({})), Activity::Waiting);
}

#[test]
fn kimi_lifecycle_and_permission_events_preserve_parent_and_turn_isolation() {
    let mut state = tracker();
    let mut apply = |name, time, payload| {
        state
            .feed(at(event(name, payload, Provider::Kimi), time))
            .unwrap()
            .activity
    };
    apply("TurnStarted", 1000, json!({"turn_id": "k1"}));
    assert_eq!(
        apply(
            "PermissionRequest",
            1100,
            json!({"turn_id": "k1", "tool_use_id": "tool"})
        ),
        Activity::Permission
    );
    assert_eq!(
        apply(
            "PermissionResult",
            1200,
            json!({"turn_id": "k1", "tool_use_id": "tool"})
        ),
        Activity::Working
    );
    assert_eq!(apply("Stop", 1300, json!({})), Activity::Waiting);
    apply("TurnStarted", 2000, json!({"turn_id": "k2"}));
    assert_eq!(
        apply("Stop", 2100, json!({"turn_id": "k1"})),
        Activity::Working
    );
    assert_eq!(apply("SubagentStop", 2200, json!({})), Activity::Working);
}

#[test]
fn kimi_wire_turn_ended_ends_only_the_exact_open_turn_when_stop_never_arrives() {
    let mut state = tracker();
    let apply = |state: &mut StateTracker, name, time, payload| {
        state.feed(at(event(name, payload, Provider::Kimi), time));
    };
    // Without a numbered TurnStarted there is nothing to correlate.
    apply(
        &mut state,
        "UserPromptSubmit",
        1000,
        json!({"prompt": "first"}),
    );
    assert_eq!(state.open_kimi_turn(), None);
    assert!(!state.kimi_turn_ended("agent-session", "process-1", 0, "completed", 5000));
    assert_eq!(state.activity(), Some(Activity::Working));
    apply(
        &mut state,
        "TurnStarted",
        1100,
        json!({"turn_id": "3", "origin_kind": "user"}),
    );
    assert_eq!(state.open_kimi_turn(), Some(3));
    // Wrong turn, conversation, run, older end time and unknown reasons are ignored.
    assert!(!state.kimi_turn_ended("agent-session", "process-1", 2, "completed", 5000));
    assert!(!state.kimi_turn_ended("other-session", "process-1", 3, "completed", 5000));
    assert!(!state.kimi_turn_ended("agent-session", "process-2", 3, "completed", 5000));
    assert!(!state.kimi_turn_ended("agent-session", "process-1", 3, "completed", 1050));
    assert!(!state.kimi_turn_ended("agent-session", "process-1", 3, "paused", 5000));
    assert_eq!(state.activity(), Some(Activity::Working));
    assert!(state.kimi_turn_ended("agent-session", "process-1", 3, "completed", 5000));
    assert_eq!(state.activity(), Some(Activity::Waiting));
    assert_eq!(state.open_kimi_turn(), None);
    // The same end is not applied twice, and a late user TurnStarted cannot reopen it.
    assert!(!state.kimi_turn_ended("agent-session", "process-1", 3, "completed", 5000));
    apply(
        &mut state,
        "TurnStarted",
        5100,
        json!({"turn_id": "3", "origin_kind": "user"}),
    );
    assert_eq!(state.activity(), Some(Activity::Waiting));

    apply(
        &mut state,
        "UserPromptSubmit",
        6000,
        json!({"prompt": "second"}),
    );
    apply(
        &mut state,
        "TurnStarted",
        6100,
        json!({"turn_id": "4", "origin_kind": "user"}),
    );
    apply(
        &mut state,
        "PermissionRequest",
        6200,
        json!({"turn_id": "4", "tool_use_id": "tool"}),
    );
    assert!(state.kimi_turn_ended("agent-session", "process-1", 4, "cancelled", 7000));
    let view = state.view().unwrap();
    assert_eq!(
        (
            view.activity,
            view.reason.as_deref(),
            view.pending_tools.len()
        ),
        (Activity::Running, Some("turn_interrupted"), 0)
    );

    apply(
        &mut state,
        "UserPromptSubmit",
        8000,
        json!({"prompt": "third"}),
    );
    apply(
        &mut state,
        "TurnStarted",
        8100,
        json!({"turn_id": "5", "origin_kind": "user"}),
    );
    apply(&mut state, "Stop", 8200, json!({}));
    assert_eq!(state.activity(), Some(Activity::Waiting));
    // A turn already closed by its Stop hook stays as it is.
    assert!(!state.kimi_turn_ended("agent-session", "process-1", 5, "failed", 9000));
    assert_eq!(state.activity(), Some(Activity::Waiting));
}

#[test]
fn a_delayed_kimi_user_turn_started_cannot_reopen_a_completed_submitted_turn() {
    let mut state = tracker();
    let mut apply = |name, time, payload| {
        state
            .feed(at(event(name, payload, Provider::Kimi), time))
            .unwrap()
            .activity
    };
    apply("UserPromptSubmit", 1000, json!({"prompt": "first"}));
    assert_eq!(apply("Stop", 1200, json!({})), Activity::Waiting);
    assert_eq!(
        apply(
            "TurnStarted",
            1500,
            json!({"turn_id": "1", "origin_kind": "user"})
        ),
        Activity::Waiting
    );
    apply("UserPromptSubmit", 2000, json!({"prompt": "second"}));
    assert_eq!(
        apply(
            "TurnStarted",
            2100,
            json!({"turn_id": "2", "origin_kind": "user"})
        ),
        Activity::Working
    );
}

#[test]
fn antigravity_lifecycle_pre_invocation_pre_tool_use_and_stop_transitions() {
    let mut state = tracker();
    let mut apply = |name, time, payload| {
        state
            .feed(at(event(name, payload, Provider::Agy), time))
            .unwrap()
    };

    // Shape captured from agy: PreInvocation runs before every model call, tools carry stepIdx
    // (not forwarded as a turn), and Stop carries no turn id.
    let view = apply(
        "PreInvocation",
        1000,
        json!({"invocationNum": 0, "prompt": "test agy"}),
    );
    assert_eq!(
        (view.activity, view.provider),
        (Activity::Working, Provider::Agy)
    );

    for (index, tool) in ["run_command", "read_file"].into_iter().enumerate() {
        let id = format!("tool-{index}");
        let time = 1100 + index as u64 * 10;
        let pre = apply(
            "PreToolUse",
            time,
            json!({"tool_use_id": id, "tool_name": tool}),
        );
        assert_eq!(pre.activity, Activity::Working);
        let post = apply(
            "PostToolUse",
            time + 5,
            json!({"tool_use_id": id, "tool_name": tool}),
        );
        assert_eq!(post.activity, Activity::Working);
    }
    apply("PostInvocation", 1200, json!({"invocationNum": 0}));
    let view = apply(
        "PreInvocation",
        1210,
        json!({"invocationNum": 1, "prompt": "test agy"}),
    );
    assert_eq!(view.activity, Activity::Working);

    let stop = json!({"terminationReason": "NO_TOOL_CALL", "continuationActive": false, "fullyIdle": true});
    assert_eq!(apply("Stop", 1300, stop).activity, Activity::Waiting);

    // continuationActive only says a Stop hook already continued this turn; this Stop still ends it.
    apply(
        "PreInvocation",
        2000,
        json!({"invocationNum": 0, "prompt": "test continuation"}),
    );
    let stop =
        json!({"terminationReason": "NO_TOOL_CALL", "continuationActive": true, "fullyIdle": true});
    assert_eq!(apply("Stop", 2100, stop).activity, Activity::Waiting);

    apply(
        "PreInvocation",
        2500,
        json!({"invocationNum": 0, "prompt": "test background"}),
    );
    let view = apply(
        "Stop",
        2600,
        json!({"terminationReason": "NO_TOOL_CALL", "fullyIdle": false}),
    );
    assert_eq!(
        (view.activity, view.reason.as_deref()),
        (Activity::Running, Some("stop_may_continue"))
    );

    apply(
        "PreInvocation",
        3000,
        json!({"invocationNum": 0, "prompt": "test cancel"}),
    );
    let view = apply("Stop", 3100, json!({"terminationReason": "USER_CANCELED"}));
    assert_eq!(
        (view.activity, view.reason.as_deref()),
        (Activity::Running, Some("turn_interrupted"))
    );
}

#[test]
fn hook_start_times_far_in_the_future_are_ignored() {
    let mut state = tracker();
    let claude = |name, payload| event(name, payload, Provider::Claude);
    state.feed(at(
        claude("UserPromptSubmit", json!({"prompt": "p"})),
        NOW + 1000,
    ));
    // A start time beyond now + 1 s counts as unknown, so it neither orders nor ends turns.
    state.feed(at(
        claude("UserPromptSubmit", json!({"prompt": "q"})),
        NOW + 5000,
    ));
    state.feed(at(claude("Stop", json!({})), NOW + 1000));
    assert_eq!(state.activity(), Some(Activity::Running));
    assert_eq!(
        state.reason().as_deref(),
        Some("stop_without_turn_correlation")
    );
}
