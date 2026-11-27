//! Kimi hooks in `config.toml` (v3 `kimi-config.ts` and `kimiConfigSnippet`). Kimi keeps hooks as
//! `[[hooks]]` tables next to the user's providers and models. Without a TOML parser the file is
//! edited at block level only: owned blocks (command ending in the marker) are removed whole, new
//! ones are appended at the end, and every other byte stays as it was. Anything block-level
//! editing cannot handle safely is refused.

use std::path::{Path, PathBuf};

use tarmac_proto::Provider;

use super::{kimi_home, normalize};
use crate::AgentEnv;
use crate::config::{
    Action, Applied, Change, ConfigError, HookConfig, Inspection, MARKER, Operation, PLAN_VERSION,
    Plan, check_plan, marked_command, read_existing, sha256_hex,
};

const FILE_NAME: &str = "config.toml";

/// The events Tarmac installs, in snippet order.
pub const EVENTS: [&str; 12] = [
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "TurnStarted",
    "PermissionRequest",
    "PermissionResult",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "Interrupt",
];

/// A reviewable snippet of the 12 `[[hooks]]` entries for `command` (the base hook command);
/// existing TOML is never parsed or rewritten.
pub fn config_snippet(command: &str) -> Result<String, ConfigError> {
    let marked = marked_command(Some(command))?;
    let quoted = quote(&marked);
    Ok(EVENTS
        .iter()
        .map(|event| {
            format!(
                "[[hooks]]\nevent = {}\ncommand = {quoted}\ntimeout = 1\n",
                quote(event)
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// A TOML basic string, written as a JSON string literal as v3 did.
fn quote(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn invalid(message: &str) -> ConfigError {
    ConfigError::Invalid(message.to_owned())
}

/// The rest of `line` after optional leading whitespace and `prefix`.
fn after<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.trim_start().strip_prefix(prefix)
}

/// Nothing, or only a comment.
fn blank_or_comment(rest: &str) -> bool {
    let rest = rest.trim_start();
    rest.is_empty() || rest.starts_with('#')
}

fn is_header(line: &str) -> bool {
    after(line, "[").is_some()
}

fn is_hooks_header(line: &str) -> bool {
    after(line, "[[")
        .and_then(|rest| after(rest, "hooks"))
        .and_then(|rest| after(rest, "]]"))
        .is_some_and(blank_or_comment)
}

fn is_key_value(line: &str) -> bool {
    let line = line.trim_start();
    let key = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || "_.-\"'".contains(c)))
        .unwrap_or(line.len());
    key > 0 && line[key..].trim_start().starts_with('=')
}

fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

/// The string value of `key = "…"` or `key = '…'` on one line; `None` for anything else.
fn string_value(line: &str, key: &str) -> Option<String> {
    let rest = after(line, key)?;
    let rest = after(rest, "=")?.trim_start();
    let (value, tail) = if let Some(inner) = rest.strip_prefix('\'') {
        let end = inner.find('\'')?;
        (inner[..end].to_owned(), &inner[end + 1..])
    } else if rest.starts_with('"') {
        let bytes = rest.as_bytes();
        let mut index = 1;
        loop {
            match bytes.get(index)? {
                b'"' => break,
                b'\\' => index += 2,
                _ => index += 1,
            }
        }
        if index >= bytes.len() {
            return None;
        }
        let literal = &rest[..=index];
        let tail = &rest[index + 1..];
        if !blank_or_comment(tail) {
            return None;
        }
        return serde_json::from_str::<String>(literal).ok();
    } else {
        return None;
    };
    blank_or_comment(tail).then_some(value)
}

fn trim_trailing_newlines(text: &mut String) {
    while text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
}

/// v3 `kimiTransform`: removes every owned `[[hooks]]` block and, for install, appends one block
/// per event. Returns the new text and the changes, removals first.
pub(super) fn transform(
    text: &str,
    operation: Operation,
    command: Option<&str>,
) -> Result<(String, Vec<Change>), ConfigError> {
    // A table header inside a multi-line string would be indistinguishable from a real one.
    if text.contains("\"\"\"") || text.contains("'''") {
        return Err(invalid(
            "Kimi config.toml uses multi-line strings; edit its hooks manually",
        ));
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let pieces: Vec<&str> = text.split('\n').collect();
    let last_piece = pieces.len() - 1;
    let lines: Vec<&str> = pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| match piece.strip_suffix('\r') {
            Some(line) if index < last_piece => line,
            _ => piece,
        })
        .collect();
    let mut changes = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if !is_hooks_header(lines[index]) {
            kept.push(lines[index]);
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < lines.len() && !is_header(lines[end]) {
            end += 1;
        }
        // Comments right above the next header belong to that header, not to this block.
        let mut last = end - 1;
        while last > index && blank_or_comment(lines[last]) {
            last -= 1;
        }
        let body = &lines[index + 1..last + 1];
        let value = body.iter().find_map(|line| string_value(line, "command"));
        let Some(value) = value.filter(|value| value.ends_with(MARKER)) else {
            kept.extend_from_slice(&lines[index..end]);
            index = end;
            continue;
        };
        if body
            .iter()
            .any(|line| (!is_key_value(line) && !blank_or_comment(line)) || is_comment(line))
        {
            return Err(invalid(
                "a Tarmac hook entry in Kimi config.toml was edited by hand; remove it manually",
            ));
        }
        changes.push(Change {
            event: body
                .iter()
                .find_map(|line| string_value(line, "event"))
                .unwrap_or_default(),
            command: value,
            action: Action::Remove,
        });
        // Keep trailing comments; drop the block's own blank lines.
        let mut tail = last + 1;
        while tail < end && lines[tail].trim().is_empty() {
            tail += 1;
        }
        kept.extend_from_slice(&lines[tail..end]);
        index = end;
    }
    let mut next = kept.join(eol);
    if !changes.is_empty() {
        let any = !next.trim().is_empty();
        trim_trailing_newlines(&mut next);
        if any {
            next.push_str(eol);
        }
    }
    if operation == Operation::Install {
        let snippet = config_snippet(command.unwrap_or_default())?;
        let marked = marked_command(command)?;
        changes.extend(EVENTS.iter().map(|event| Change {
            event: (*event).to_owned(),
            command: marked.clone(),
            action: Action::Add,
        }));
        trim_trailing_newlines(&mut next);
        if !next.is_empty() {
            next.push_str(eol);
            next.push_str(eol);
        }
        next.push_str(&snippet.replace('\n', eol));
    }
    Ok((next, changes))
}

/// Kimi's hooks in `<KIMI_CODE_HOME>/config.toml`. A missing file means Kimi has not been set up;
/// Tarmac does not create it.
#[derive(Debug, Clone, Copy, Default)]
pub struct KimiHooks;

impl HookConfig for KimiHooks {
    fn directory(&self, env: &AgentEnv) -> PathBuf {
        kimi_home(env)
    }

    fn plan(
        &self,
        directory: &Path,
        operation: Operation,
        command: Option<&str>,
    ) -> Result<Plan, ConfigError> {
        if !directory.is_absolute() {
            return Err(ConfigError::RelativeDirectory);
        }
        let directory = normalize(directory);
        let target = directory.join(FILE_NAME);
        let existing = read_existing(&target)?.ok_or(ConfigError::Missing)?;
        let (_, changes) = transform(&existing.text, operation, command)?;
        Ok(Plan {
            version: PLAN_VERSION,
            provider: Provider::Kimi,
            operation,
            directory,
            target,
            before_hash: Some(sha256_hex(&existing.text)),
            command: command.map(str::to_owned),
            changes,
            requires_agent_trust: false,
        })
    }

    fn apply(&self, plan: &Plan, backup_dir: &Path) -> Result<Applied, ConfigError> {
        check_plan(plan, Provider::Kimi, &plan.directory.join(FILE_NAME))?;
        if !tarmac_sys::files::resolves_to_itself(&plan.directory)? {
            return Err(ConfigError::Symlink);
        }
        let existing = read_existing(&plan.target)?.ok_or(ConfigError::Changed)?;
        if Some(sha256_hex(&existing.text)) != plan.before_hash {
            return Err(ConfigError::Changed);
        }
        let (next, changes) = transform(&existing.text, plan.operation, plan.command.as_deref())?;
        if changes != plan.changes {
            return Err(ConfigError::PlanMismatch);
        }
        if changes.is_empty() {
            return Ok(Applied {
                target: plan.target.clone(),
                changed: false,
                backup: None,
            });
        }
        crate::config::write_checked(plan, &next, backup_dir)
    }

    /// Kimi TOML hooks are not inspected; only a new session shows whether they run.
    fn inspect(&self, _env: &AgentEnv, _args: &[String]) -> Inspection {
        Inspection {
            configured: false,
            source: Some(
                "Kimi TOML hooks require runtime verification; configuration is not inspected"
                    .into(),
            ),
            error: None,
        }
    }
}

#[cfg(test)]
mod tests;
