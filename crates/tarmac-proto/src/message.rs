//! Message types of protocol v5 (docs/app-rust-spec.md sections 2.3, 2.4 and 14). JSON follows
//! the v3 shapes: `type` is the tag (kebab-case), fields are camelCase, absent optional fields
//! are not written, unknown fields are ignored when reading.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::fs::{CreateKind, DeleteMode, SearchHit};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Kimi,
    Agy,
}

/// `idle` is presented by the daemon for waiting without activity; trackers never set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Running,
    Working,
    Permission,
    Waiting,
    Idle,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookEnvelope {
    pub event_id: String,
    pub session_id: String,
    pub instance_id: String,
    pub provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pid: Option<u32>,
    /// Windows: the hook's own PID; the daemon resolves the agent ancestor from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_pid: Option<u32>,
    /// Milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_started_at: Option<u64>,
    pub payload: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    XHigh,
}

impl ReasoningEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh => "xhigh",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            ReasoningEffort::Low => "L",
            ReasoningEffort::Medium => "M",
            ReasoningEffort::High => "H",
            ReasoningEffort::XHigh => "XH",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            ReasoningEffort::Low => "Low",
            ReasoningEffort::Medium => "Medium",
            ReasoningEffort::High => "High",
            ReasoningEffort::XHigh => "XHigh",
        }
    }

    pub const fn level(self) -> u8 {
        match self {
            ReasoningEffort::Low => 1,
            ReasoningEffort::Medium => 2,
            ReasoningEffort::High => 3,
            ReasoningEffort::XHigh => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub used_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentView {
    pub provider: Provider,
    pub agent_session_id: String,
    pub agent_run_id: String,
    pub activity: Activity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub pending_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookHealth {
    pub configured: bool,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputRecord {
    pub event_id: String,
    pub provider: Provider,
    pub agent_session_id: String,
    pub seq: u64,
    pub at: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarmac_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryView {
    pub records: Vec<InputRecord>,
    pub read_seq: u64,
    pub unread: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Foreground {
    pub pid: u32,
    pub name: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageScope {
    Observed,
}

/// Where rate limits came from when the session did not record them itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateLimitSource {
    /// Fetched from the provider's account endpoint.
    Account,
    /// Recorded by another session of the same account.
    Shared,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateWindow {
    /// 0 for a window without a fixed length, named by `period` (such as a calendar month).
    pub window_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    pub used_percent: f64,
    /// Seconds since the Unix epoch.
    pub resets_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimits {
    pub observed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<RateLimitSource>,
    pub windows: Vec<RateWindow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub provider: Provider,
    pub agent_session_id: String,
    pub agent_run_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<UsageScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
}

/// The launched shell replaced itself (a startup file runs `exec tmux`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellTakeover {
    Tmux,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Persisted metadata enabling safe post-restart session restore (`docs/app-rust-spec.md` §13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRestore {
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ambiguous: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub restorable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_exists: Option<bool>,
}

/// v4: v3's `replay` is gone; `title` and optional `restore` are added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub session_id: String,
    pub instance_id: String,
    pub pid: u32,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<Foreground>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_takeover: Option<ShellTakeover>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_error: Option<String>,
    /// Written as `null` when there is no agent.
    pub agent: Option<AgentView>,
    pub hooks: HookHealth,
    pub history: HistoryView,
    /// Who created the session from outside the App (`tarmac ctl create --origin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<SessionRestore>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Keys `remote-key` accepts (`REMOTE_KEYS` in v3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteKey {
    Enter,
    Up,
    Down,
    Escape,
}

impl RemoteKey {
    pub const ALL: [RemoteKey; 4] = [
        RemoteKey::Enter,
        RemoteKey::Up,
        RemoteKey::Down,
        RemoteKey::Escape,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            RemoteKey::Enter => "Enter",
            RemoteKey::Up => "Up",
            RemoteKey::Down => "Down",
            RemoteKey::Escape => "Escape",
        }
    }

    pub fn parse(name: &str) -> Option<RemoteKey> {
        RemoteKey::ALL.into_iter().find(|key| key.as_str() == name)
    }
}

/// Image kinds `upload` accepts (`UPLOAD_KINDS` in v3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UploadKind {
    Png,
    Jpg,
    Gif,
    Webp,
}

/// A session as `remote-list` and `ctl list` report it (docs/tarmac-ctl.md section 4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSession {
    pub session_id: String,
    pub instance_id: String,
    pub pid: u32,
    pub alive: bool,
    pub cwd: String,
    /// `null` when the session was not created with an origin.
    #[serde(default)]
    pub origin: Option<String>,
    /// `null` when there is no foreground process.
    #[serde(default)]
    pub foreground: Option<Foreground>,
}

/// `remote-screen` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteScreen {
    pub text: String,
    pub alternate: bool,
}

/// `remote-create` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCreated {
    pub session_id: String,
    pub instance_id: String,
    pub pid: u32,
}

/// One entry of the `workspace` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryFacts {
    pub path: String,
    pub exists: bool,
    /// Branch name, `HEAD:<short sha>` when detached, empty when unknown.
    pub branch: String,
    /// Root of the main work tree when the directory belongs to a linked Git worktree.
    #[serde(
        rename = "worktreeOf",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_of: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalTheme {
    #[default]
    Dark,
    Light,
}

/// `desktop-register` result: registered desktop connections, this one included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRegistered {
    pub desktops: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_stats_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_history_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_theme_version: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummaryRequest {
    pub boundaries_utc_ms: Vec<i64>,
    #[serde(default, skip_serializing_if = "UsageProjectFilter::is_all")]
    pub project_path: UsageProjectFilter,
    pub provider: Option<Provider>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDayRequest {
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    #[serde(default, skip_serializing_if = "UsageProjectFilter::is_all")]
    pub project_path: UsageProjectFilter,
    pub provider: Option<Provider>,
    pub after: Option<UsageGroupCursor>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UsageProjectFilter {
    #[default]
    All,
    Unknown,
    Path(String),
    Invalid,
}

impl UsageProjectFilter {
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }
}

impl Serialize for UsageProjectFilter {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::All | Self::Unknown => serializer.serialize_none(),
            Self::Path(path) => serializer.serialize_str(path),
            Self::Invalid => Err(serde::ser::Error::custom("invalid usage project filter")),
        }
    }
}

impl<'de> Deserialize<'de> for UsageProjectFilter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Value::deserialize(deserializer).map(|value| match value {
            Value::Null => Self::Unknown,
            Value::String(path) => Self::Path(path),
            _ => Self::Invalid,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageGroupCursor {
    pub project_path: Option<String>,
    pub provider: Provider,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummaryResult {
    pub totals: UsageTotals,
    pub days: Vec<UsageTotals>,
    pub by_agent: Vec<UsageAgentTotal>,
    pub by_project: Vec<UsageProjectTotal>,
    pub unknown_date: UsageTotals,
    pub other_projects: UsageTotals,
    pub collection_state: UsageCollectionState,
    /// Absent, like `other_models` and `prices_as_of`, from a daemon without model statistics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_model: Option<Vec<UsageModelTotal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_models: Option<UsageTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices_as_of: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageCollectionState {
    Ready,
    Backfilling,
    Degraded,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub usage: UsageAmounts,
    pub record_count: u64,
    pub observed_date: UsageAmounts,
    pub partial: UsageAmounts,
    /// Absent from a daemon without model statistics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<UsageCost>,
}

/// List-price value of the part of the usage whose model has an official price.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub micro_usd: u64,
    pub priced_tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAmounts {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAgentTotal {
    pub provider: Provider,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageProjectTotal {
    pub project_path: Option<String>,
    pub totals: UsageTotals,
}

/// `model` is `null` when the source did not name one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageModelTotal {
    pub model: Option<String>,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageProjectPage {
    pub items: Vec<String>,
    pub next_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDayItem {
    pub project_path: Option<String>,
    pub provider: Provider,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDayPage {
    pub items: Vec<UsageDayItem>,
    pub next_after: Option<UsageGroupCursor>,
}

pub const USAGE_STATS_VERSION: u32 = 1;
pub const GIT_HISTORY_VERSION: u32 = 1;
pub const TERMINAL_THEME_VERSION: u32 = 1;
pub const USAGE_BAD_REQUEST: &str = "USAGE_BAD_REQUEST";
pub const USAGE_STORE_UNAVAILABLE: &str = "USAGE_STORE_UNAVAILABLE";

/// `desktop-exit` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopExitResult {
    Detached,
    ConfirmationRequired,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetCounters {
    pub rx: u64,
    pub tx: u64,
}

/// `system` result: cumulative counters of the daemon's machine; clients derive rates from two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemSample {
    /// Milliseconds since the Unix epoch.
    pub at: u64,
    /// Minutes east of UTC on that machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset: Option<i32>,
    pub cores: u32,
    /// Milliseconds summed over all cores since boot.
    pub cpu_idle: u64,
    pub cpu_total: u64,
    pub mem_total: u64,
    pub mem_available: u64,
    /// Bytes over physical interfaces; `null` where not collected.
    pub net: Option<NetCounters>,
}

/// A request without its frame fields (`v`, `id`). `sessionId` and `instanceId` identify the
/// session; a mismatch fails with [`crate::STALE_SESSION`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Request {
    /// Required first request where [`crate::token_required`] holds.
    Auth {
        token: String,
    },
    List,
    /// `appId`: the App instance, kept across its reconnects (see `attach.ifFree`).
    DesktopRegister {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme: Option<TerminalTheme>,
    },
    /// Synchronizes the active desktop appearance to authoritative terminals (OSC 10/11/12 & Mode 2031).
    SetTheme {
        theme: TerminalTheme,
    },
    DesktopExit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmed: Option<bool>,
    },
    Create {
        options: CreateOptions,
    },
    /// `ifFree`: take control only if no other connection holds it, else [`crate::SESSION_BUSY`].
    Attach {
        session_id: String,
        instance_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_free: Option<bool>,
    },
    Detach {
        session_id: String,
        instance_id: String,
    },
    Ack {
        session_id: String,
        instance_id: String,
        seq: u64,
    },
    /// `data` is text, or base64 bytes when `binary` is true.
    Input {
        session_id: String,
        instance_id: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary: Option<bool>,
    },
    Resize {
        session_id: String,
        instance_id: String,
        cols: u16,
        rows: u16,
    },
    Close {
        session_id: String,
        instance_id: String,
    },
    Read {
        session_id: String,
        instance_id: String,
        seq: u64,
    },
    Hook {
        event: HookEnvelope,
    },
    Shutdown,
    RemoteList,
    RemoteScreen {
        session_id: String,
        instance_id: String,
        lines: u32,
        join: bool,
    },
    RemoteText {
        session_id: String,
        instance_id: String,
        expect_pid: u32,
        text: String,
    },
    RemoteKey {
        session_id: String,
        instance_id: String,
        expect_pid: u32,
        keys: Vec<RemoteKey>,
    },
    RemoteClose {
        session_id: String,
        instance_id: String,
        expect_pid: u32,
    },
    RemoteCreate {
        cwd: String,
        command: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
    /// Read-only: existence and git branch of directories on the daemon's machine.
    Workspace {
        paths: Vec<String>,
    },
    /// Read-only: CPU, memory and network counters of the daemon's machine.
    System,
    UsageProjects {
        after: Option<String>,
    },
    UsageSummary {
        request: UsageSummaryRequest,
    },
    UsageDay {
        request: UsageDayRequest,
    },
    /// One part of an image; parts arrive in order starting at 0.
    Upload {
        session_id: String,
        instance_id: String,
        upload_id: String,
        kind: UploadKind,
        part: u32,
        parts: u32,
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    /// Project facts: canonical root, read-only, trash and Git availability (section 14.3).
    FsProject {
        root: String,
    },
    /// Directory entries; an empty `path` lists the root.
    FsList {
        root: String,
        path: String,
    },
    FsStat {
        root: String,
        path: String,
    },
    /// One part of a file, `length` at most [`crate::FS_READ_CHUNK_BYTES`].
    FsRead {
        root: String,
        path: String,
        offset: u64,
        length: u32,
    },
    /// Whole-file write; `baseVersion` is the version the client edited, `null` when the file
    /// must not exist yet.
    FsWrite {
        root: String,
        path: String,
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
        base_version: Option<String>,
    },
    FsCreate {
        root: String,
        path: String,
        kind: CreateKind,
    },
    FsRename {
        root: String,
        from: String,
        to: String,
    },
    FsDelete {
        root: String,
        path: String,
        mode: DeleteMode,
    },
    /// Replaces this connection's watch set for the project; empty `paths` stops watching.
    FsWatch {
        root: String,
        paths: Vec<String>,
        coalesce_ms: u32,
    },
    GitStatus {
        root: String,
    },
    GitDiff {
        root: String,
        path: String,
    },
    /// Read-only commit history in topological order (spec section 14.3).
    GitLog {
        root: String,
        all_branches: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// Read-only commit metadata and per-file unified diff (spec section 14.3).
    GitShow {
        root: String,
        hash: String,
    },
    /// Hits arrive as `fs-search-hits` events, then `fs-search-done`.
    FsSearch {
        root: String,
        search_id: String,
        query: String,
        regex: bool,
        case_sensitive: bool,
    },
    FsSearchCancel {
        search_id: String,
    },
    FsIndex {
        root: String,
    },
}

impl Request {
    /// A project file request (section 14): answered with [`crate::FsErrorCode`] errors.
    pub fn is_file_request(&self) -> bool {
        matches!(
            self,
            Request::FsProject { .. }
                | Request::FsList { .. }
                | Request::FsStat { .. }
                | Request::FsRead { .. }
                | Request::FsWrite { .. }
                | Request::FsCreate { .. }
                | Request::FsRename { .. }
                | Request::FsDelete { .. }
                | Request::FsWatch { .. }
                | Request::GitStatus { .. }
                | Request::GitDiff { .. }
                | Request::GitLog { .. }
                | Request::GitShow { .. }
                | Request::FsSearch { .. }
                | Request::FsSearchCancel { .. }
                | Request::FsIndex { .. }
        )
    }

    /// Every request `type`; any other value is [`crate::DecodeError::UnknownType`].
    pub const TYPES: [&'static str; 43] = [
        "auth",
        "list",
        "desktop-register",
        "set-theme",
        "desktop-exit",
        "create",
        "attach",
        "detach",
        "ack",
        "input",
        "resize",
        "close",
        "read",
        "hook",
        "shutdown",
        "remote-list",
        "remote-screen",
        "remote-text",
        "remote-key",
        "remote-close",
        "remote-create",
        "workspace",
        "system",
        "usage-projects",
        "usage-summary",
        "usage-day",
        "upload",
        "fs-project",
        "fs-list",
        "fs-stat",
        "fs-read",
        "fs-write",
        "fs-create",
        "fs-rename",
        "fs-delete",
        "fs-watch",
        "git-status",
        "git-diff",
        "git-log",
        "git-show",
        "fs-search",
        "fs-search-cancel",
        "fs-index",
    ];
}

/// A server event without `v`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ServerEvent {
    /// Structured snapshot; `seq` is the last record it contains.
    Snapshot {
        session_id: String,
        instance_id: String,
        seq: u64,
        cols: u16,
        rows: u16,
        format: u32,
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    /// Output records `first` to `first + chunks.len() - 1`, one chunk per record.
    Output {
        session_id: String,
        instance_id: String,
        first: u64,
        #[serde(with = "base64_chunks")]
        chunks: Vec<Vec<u8>>,
    },
    /// A size change, itself a record numbered with the output.
    Resize {
        session_id: String,
        instance_id: String,
        seq: u64,
        cols: u16,
        rows: u16,
    },
    /// One session per event; clients merge by `sessionId`.
    Info { session: Box<SessionInfo> },
    /// The client drops its local state and attaches again.
    Resync {
        session_id: String,
        instance_id: String,
        reason: String,
    },
    /// Watched paths changed (coalesced); `git`: `.git/HEAD` or `.git/index` changed.
    FsChanged {
        root: String,
        paths: Vec<String>,
        git: bool,
    },
    /// One batch of hits, at most [`crate::SEARCH_BATCH_HITS`].
    FsSearchHits {
        search_id: String,
        hits: Vec<SearchHit>,
    },
    /// The search ended; `error` is set when the pattern was invalid or the walk failed.
    FsSearchDone {
        search_id: String,
        total: u32,
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl ServerEvent {
    /// Every event `type`.
    pub const TYPES: [&'static str; 8] = [
        "snapshot",
        "output",
        "resize",
        "info",
        "resync",
        "fs-changed",
        "fs-search-hits",
        "fs-search-done",
    ];
}

pub(crate) mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text.as_bytes()).map_err(D::Error::custom)
    }
}

mod base64_chunks {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(chunks: &[Vec<u8>], serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(chunks.len()))?;
        for chunk in chunks {
            seq.serialize_element(&STANDARD.encode(chunk))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Vec<u8>>, D::Error> {
        let texts = Vec::<String>::deserialize(deserializer)?;
        texts
            .iter()
            .map(|text| STANDARD.decode(text.as_bytes()).map_err(D::Error::custom))
            .collect()
    }
}
