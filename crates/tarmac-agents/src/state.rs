//! Hook-driven agent state (port of the v3 `packages/daemon/src/state.ts`): one tracker per
//! session, bound by the daemon to an observed foreground process, never to a hook claim.

use std::collections::HashSet;

use serde_json::{Map, Value};
use tarmac_proto::{Activity, AgentView, HookEnvelope, Provider};

/// A waiting session counts as idle after two minutes without activity.
pub const IDLE_AFTER_MS: u64 = 2 * 60_000;

type Payload = Map<String, Value>;

fn field<'a>(payload: &'a Payload, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn nonempty_array(payload: &Payload, key: &str) -> bool {
    payload
        .get(key)
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

/// The event that submits a user prompt. Antigravity runs PreInvocation before every model call
/// of a turn; invocationNum restarts at 0 for each user message, so only that first call submits.
pub fn is_prompt_event(provider: Provider, payload: &Payload) -> bool {
    let name = field(payload, "hook_event_name");
    name == Some("UserPromptSubmit")
        || (provider == Provider::Agy
            && name == Some("PreInvocation")
            && !payload
                .get("invocationNum")
                .and_then(Value::as_f64)
                .is_some_and(|n| n > 0.0))
}

pub fn is_subagent_event(payload: &Payload) -> bool {
    field(payload, "agent_id").is_some()
        || field(payload, "hook_event_name").is_some_and(|name| name.starts_with("Subagent"))
}

/// Waiting for input that lasts [`IDLE_AFTER_MS`] is presented as idle. The clock restarts
/// whenever the view leaves waiting or names another conversation, run or turn, so it covers the
/// hook tracker and Codex rollouts without either of them knowing about it.
#[derive(Debug, Default)]
pub struct IdleClock {
    key: Option<(Provider, String, String, String)>,
    since: u64,
}

impl IdleClock {
    pub fn present(&mut self, view: Option<AgentView>, now: u64) -> Option<AgentView> {
        let Some(mut view) = view else {
            self.key = None;
            return None;
        };
        if view.activity != Activity::Waiting {
            self.key = None;
            return Some(view);
        }
        let key = (
            view.provider,
            view.agent_session_id.clone(),
            view.agent_run_id.clone(),
            view.turn_id.clone().unwrap_or_default(),
        );
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key);
            self.since = now;
        }
        if now.saturating_sub(self.since) >= IDLE_AFTER_MS {
            view.activity = Activity::Idle;
        }
        Some(view)
    }
}

/// Insertion-ordered set of pending tool IDs (the view lists them in the order they arrived).
#[derive(Debug, Default, Clone)]
struct Pending(Vec<String>);

impl Pending {
    fn add(&mut self, id: String) {
        if !self.0.contains(&id) {
            self.0.push(id);
        }
    }
    fn delete(&mut self, id: &str) {
        self.0.retain(|item| item != id);
    }
    fn clear(&mut self) {
        self.0.clear();
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Binding {
    instance_id: String,
    agent_run_id: String,
}

/// Why a [`StateTracker::bind`] call was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("state binding requires instance and agent run")]
pub struct EmptyBinding;

#[derive(Debug, Default)]
pub struct StateTracker {
    binding: Option<Binding>,
    current: Option<AgentView>,
    exited: bool,
    seen_events: HashSet<String>,
    retired_sessions: HashSet<(Provider, String)>,
    retired_turns: HashSet<String>,
    pending: Pending,
    has_submitted: bool,
    last_hook_at: u64,
    submitted_at: u64,
    /// tool_use_id → tool_name, in arrival order.
    tools: Vec<(String, String)>,
    kimi_user_stopped: bool,
    kimi_turn: Option<u64>,
}

impl StateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The current view; a copy, so callers cannot change the tracker through it.
    pub fn view(&self) -> Option<AgentView> {
        self.current.clone().map(|mut view| {
            view.pending_tools = self.pending.0.clone();
            view
        })
    }

    pub fn bind(&mut self, instance_id: &str, agent_run_id: &str) -> Result<(), EmptyBinding> {
        if instance_id.is_empty() || agent_run_id.is_empty() {
            return Err(EmptyBinding);
        }
        let binding = Binding {
            instance_id: instance_id.into(),
            agent_run_id: agent_run_id.into(),
        };
        if self.binding.as_ref() == Some(&binding) {
            return Ok(());
        }
        self.reset();
        self.binding = Some(binding);
        Ok(())
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Numeric turn of the latest Kimi TurnStarted hook still awaiting its end.
    pub fn open_kimi_turn(&self) -> Option<u64> {
        self.kimi_turn
    }

    /// Supplementary end for Kimi turns whose Stop hook never arrives (from the same exact-session
    /// wire log). Only the exact turn announced by TurnStarted, in the same conversation and run,
    /// may end.
    pub fn kimi_turn_ended(
        &mut self,
        agent_session_id: &str,
        agent_run_id: &str,
        turn_id: u64,
        reason: &str,
        time: u64,
    ) -> bool {
        let Some(current) = &self.current else {
            return false;
        };
        if self.exited
            || current.provider != Provider::Kimi
            || current.agent_session_id != agent_session_id
            || self.binding.as_ref().map(|b| b.agent_run_id.as_str()) != Some(agent_run_id)
            || self.kimi_turn != Some(turn_id)
        {
            return false;
        }
        if self.submitted_at != 0 && time < self.submitted_at {
            return false;
        }
        if !matches!(current.activity, Activity::Working | Activity::Permission) {
            return false;
        }
        if !matches!(reason, "completed" | "cancelled" | "failed") {
            return false;
        }
        self.kimi_turn = None;
        self.pending.clear();
        if reason == "completed" {
            self.set(Activity::Waiting, None);
            self.kimi_user_stopped = true;
        } else {
            let why = if reason == "cancelled" {
                "turn_interrupted"
            } else {
                "turn_failed"
            };
            self.set(Activity::Running, Some(why));
        }
        true
    }

    pub fn exit(&mut self) {
        self.exited = true;
        self.pending.clear();
        if let Some(current) = &mut self.current {
            current.activity = Activity::Exited;
            current.reason = Some("agent_exited".into());
            current.pending_tools.clear();
        }
    }

    /// Applies one hook event. `now` (milliseconds since the Unix epoch) bounds how far in the
    /// future a hook start time may lie before it is ignored.
    pub fn apply(
        &mut self,
        event: &HookEnvelope,
        agent_run_id: &str,
        now: u64,
    ) -> Option<AgentView> {
        let bound = self.binding.as_ref().is_some_and(|binding| {
            binding.instance_id == event.instance_id && binding.agent_run_id == agent_run_id
        });
        if !bound || self.exited || self.seen_events.contains(&event.event_id) {
            return self.view();
        }
        let p = &event.payload;
        let (Some(name), Some(session_id)) = (field(p, "hook_event_name"), field(p, "session_id"))
        else {
            return self.view();
        };
        if is_subagent_event(p) || name == "StatusLine" {
            return self.view();
        }
        // Capture time is assigned before CLI stdin/transport waits, not on arrival.
        let at = event
            .hook_started_at
            .filter(|&at| at > 0 && at <= now.saturating_add(1000))
            .unwrap_or(0);
        // Synchronous Claude hooks have no native turn ID. Ignore older invocations.
        if at != 0 && at < self.last_hook_at {
            return self.view();
        }

        if self
            .retired_sessions
            .contains(&(event.provider, session_id.to_owned()))
        {
            return self.view();
        }
        if let Some(current) = &self.current
            && (current.provider != event.provider || current.agent_session_id != session_id)
        {
            // Only a newly observed SessionStart may switch agent conversation in the same process.
            if name != "SessionStart" {
                return self.view();
            }
            self.retired_sessions
                .insert((current.provider, current.agent_session_id.clone()));
            self.retired_turns.clear();
            self.pending.clear();
            self.has_submitted = false;
            self.tools.clear();
            self.kimi_user_stopped = false;
            self.kimi_turn = None;
            self.submitted_at = 0;
            self.current = None;
        }
        self.seen_events.insert(event.event_id.clone());
        let current = self.current.get_or_insert_with(|| AgentView {
            provider: event.provider,
            agent_session_id: session_id.to_owned(),
            agent_run_id: agent_run_id.to_owned(),
            activity: Activity::Running,
            reason: Some("awaiting_activity_evidence".into()),
            turn_id: None,
            pending_tools: Vec::new(),
            model: None,
            reasoning_effort: None,
        });
        if name == "PostModelRequest" {
            return self.view(); // Usage is diagnostic, not completion evidence.
        }
        // Kimi emits TurnStarted asynchronously, while UserPromptSubmit/Stop are synchronous.
        // A late notification cannot reopen the already closed input.
        let kimi = event.provider == Provider::Kimi;
        if kimi
            && name == "TurnStarted"
            && p.get("origin_kind").and_then(Value::as_str) == Some("user")
            && self.kimi_user_stopped
        {
            return self.view();
        }

        let turn_id = field(p, "turn_id").map(str::to_owned);
        if turn_id
            .as_ref()
            .is_some_and(|turn| self.retired_turns.contains(turn))
        {
            return self.view();
        }
        if is_prompt_event(event.provider, p) || (kimi && name == "TurnStarted") {
            self.kimi_user_stopped = false;
            if kimi {
                // The CLI normalizes Kimi's numeric turn_id to a decimal string.
                self.kimi_turn = (name == "TurnStarted")
                    .then_some(turn_id.as_deref())
                    .flatten()
                    .filter(|turn| {
                        (1..=15).contains(&turn.len()) && turn.bytes().all(|b| b.is_ascii_digit())
                    })
                    .and_then(|turn| turn.parse().ok());
            }
            if at != 0 {
                self.last_hook_at = at;
            }
            if let Some(previous) = &current.turn_id
                && turn_id.as_ref() != Some(previous)
            {
                self.retired_turns.insert(previous.clone());
            }
            current.turn_id = turn_id;
            self.has_submitted = true;
            self.submitted_at = at;
            self.pending.clear();
            self.tools.clear();
            self.set(Activity::Working, None);
            return self.view();
        }
        if let (Some(turn), Some(open)) = (&turn_id, &current.turn_id)
            && turn != open
        {
            return self.view();
        }
        if turn_id.is_some() && current.turn_id.is_none() {
            current.turn_id = turn_id.clone();
        }
        if at != 0 {
            self.last_hook_at = at;
        }

        let tool_use_id = field(p, "tool_use_id").map(str::to_owned);
        match name {
            // Resume/compact can announce the same session while a turn is still working.
            "SessionStart" => {}
            "PermissionRequest" => {
                let tool_name = field(p, "tool_name");
                let matching: Vec<&String> = self
                    .tools
                    .iter()
                    .filter(|(_, name)| Some(name.as_str()) == tool_name)
                    .map(|(id, _)| id)
                    .collect();
                let tool = tool_use_id
                    .clone()
                    .or_else(|| (matching.len() == 1).then(|| matching[0].clone()));
                let resolved = tool.is_some();
                self.pending
                    .add(tool.unwrap_or_else(|| format!("unresolved:{}", event.event_id)));
                self.set(
                    Activity::Permission,
                    (!resolved).then_some("permission_has_no_tool_id"),
                );
            }
            "Notification" => match field(p, "notification_type") {
                Some("permission_prompt") => {
                    let resolved = tool_use_id.is_some();
                    self.pending
                        .add(tool_use_id.unwrap_or_else(|| "unresolved:notification".into()));
                    self.set(
                        Activity::Permission,
                        (!resolved).then_some("permission_has_no_tool_id"),
                    );
                }
                Some("idle_prompt") => {
                    // A delayed notification without a turn cannot end a newer working turn. Claude
                    // sends idle_prompt about 60 s after Stop with no turn id; its hook time places
                    // it after the submit.
                    if !self.ends_current_turn(event.provider, turn_id.is_some(), at) {
                        if self.pending.is_empty() {
                            self.set(Activity::Running, Some("idle_without_turn_correlation"));
                        }
                    } else {
                        self.pending.clear();
                        self.set(Activity::Waiting, None);
                    }
                }
                _ => {}
            },
            "PostToolUse" | "PermissionResult" | "PostToolUseFailure" => {
                if name == "PermissionResult" && !kimi {
                    return self.view();
                }
                if let Some(tool) = &tool_use_id {
                    self.pending.delete(tool);
                    if name != "PermissionResult" {
                        self.tools.retain(|(id, _)| id != tool);
                    }
                }
                if !self.pending.is_empty() {
                    self.set(Activity::Permission, Some("other_permission_still_pending"));
                } else if name == "PostToolUseFailure"
                    && p.get("is_interrupt").and_then(Value::as_bool) == Some(true)
                {
                    self.set(Activity::Running, Some("tool_interrupted"));
                } else {
                    self.set(Activity::Working, None);
                }
            }
            "PreToolUse" => {
                if let (Some(id), Some(tool)) = (&tool_use_id, field(p, "tool_name")) {
                    match self.tools.iter_mut().find(|(known, _)| known == id) {
                        Some(entry) => entry.1 = tool.to_owned(),
                        None => self.tools.push((id.clone(), tool.to_owned())),
                    }
                }
                if self.pending.is_empty() {
                    self.set(Activity::Working, None);
                }
            }
            "PreModelRequest" | "PreInvocation" => {
                if self.pending.is_empty() {
                    self.set(Activity::Working, None);
                }
            }
            "PermissionDenied" => {
                // Claude's event describes auto-mode denial, not a manual dialog response.
                if event.provider != Provider::Claude
                    || p.get("permission_mode").and_then(Value::as_str) != Some("auto")
                {
                    return self.view();
                }
                if let Some(tool) = &tool_use_id {
                    self.pending.delete(tool);
                }
                if self.pending.is_empty() {
                    self.set(Activity::Running, Some("auto_permission_denied"));
                }
            }
            "Stop" => self.stop(event.provider, p, turn_id.is_some(), at),
            "Interrupt" => {
                if matches!(event.provider, Provider::Codex | Provider::Kimi) {
                    self.pending.clear();
                    self.set(Activity::Running, Some("turn_interrupted"));
                }
            }
            "StopFailure" => {
                if matches!(event.provider, Provider::Claude | Provider::Kimi) {
                    self.pending.clear();
                    self.set(Activity::Running, Some("turn_failed"));
                }
            }
            "SessionEnd" => {
                self.pending.clear();
                self.set(
                    Activity::Running,
                    Some("session_ended_process_probe_required"),
                );
            }
            // Unknown events cannot clear verified work or outstanding permission facts.
            _ => {}
        }
        self.view()
    }

    fn stop(&mut self, provider: Provider, p: &Payload, has_turn: bool, at: u64) {
        if !self.ends_current_turn(provider, has_turn, at) {
            let activity = if self.pending.is_empty() {
                Activity::Running
            } else {
                Activity::Permission
            };
            self.set(activity, Some("stop_without_turn_correlation"));
            return;
        }
        let agy = provider == Provider::Agy;
        if p.get("stop_hook_active").and_then(Value::as_bool) == Some(true)
            || nonempty_array(p, "background_tasks")
            || nonempty_array(p, "session_crons")
            || (agy && p.get("fullyIdle").and_then(Value::as_bool) == Some(false))
        {
            if self.pending.is_empty() {
                self.set(Activity::Running, Some("stop_may_continue"));
            }
            return;
        }
        let termination = p.get("terminationReason").and_then(Value::as_str);
        if agy && termination == Some("USER_CANCELED") {
            self.pending.clear();
            self.set(Activity::Running, Some("turn_interrupted"));
            return;
        }
        if agy && termination == Some("ERROR") {
            self.pending.clear();
            self.set(Activity::Running, Some("turn_failed"));
            return;
        }
        self.pending.clear();
        self.set(Activity::Waiting, None);
        if provider == Provider::Kimi {
            self.kimi_user_stopped = true;
        }
    }

    /// A completion signal belongs to the latest submitted turn when it names that turn, or, for
    /// the synchronous Claude, Kimi and Antigravity hooks that carry no turn id, when it started
    /// after the submit.
    fn ends_current_turn(&self, provider: Provider, has_turn: bool, at: u64) -> bool {
        !self.has_submitted
            || has_turn
            || (matches!(provider, Provider::Claude | Provider::Kimi | Provider::Agy)
                && at != 0
                && self.submitted_at != 0
                && at >= self.submitted_at)
    }

    fn set(&mut self, activity: Activity, reason: Option<&str>) {
        if let Some(current) = &mut self.current {
            current.activity = activity;
            current.reason = reason.map(str::to_owned);
            current.pending_tools = self.pending.0.clone();
        }
    }
}

#[cfg(test)]
mod tests;
