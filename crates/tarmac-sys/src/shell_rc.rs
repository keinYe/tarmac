//! Shell startup files that auto-start tmux take over the Tarmac terminal: the agent then runs in
//! the tmux server, outside the PTY, and cannot be identified. With the user's consent this module
//! guards recognized auto-start lines so they are skipped inside Tarmac (`TARMAC_SESSION_ID` is
//! set in every Tarmac PTY): plan, review, then apply with a hash check. Only edits carrying the
//! ` # tarmac-app` marker are ever reverted.
//!
//! The rules are v3's regular expressions written out by hand; whitespace means ASCII whitespace.

use crate::Error;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The marker every Tarmac edit carries.
pub const MARKER: &str = " # tarmac-app";
/// The condition that skips a line inside Tarmac.
pub const GUARD: &str = "[[ -z \"$TARMAC_SESSION_ID\" ]]";
const IF_GUARD: &str = "if [[ -z \"$TARMAC_SESSION_ID\" ]] && ";
const WRAP_OPEN: &str = "if [[ -z \"$TARMAC_SESSION_ID\" ]]; then # tarmac-app";
const WRAP_CLOSE: &str = "fi # tarmac-app";
const MAX_FILE: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Install,
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// The guard is prepended to an `if` condition.
    If,
    /// The line is wrapped in a guarded `if` block.
    Wrap,
}

/// One edit; `line` is 1-based in the text it applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RcChange {
    pub line: usize,
    pub kind: ChangeKind,
    pub before: String,
    pub after: Vec<String>,
}

/// A tmux launch the rules cannot guard safely; reported for the user to edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RcUnrecognized {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RcFilePlan {
    /// The startup file as the shell reads it.
    pub file: PathBuf,
    /// The file actually edited: the resolved target when `file` is a symlink.
    pub target: PathBuf,
    pub symlink: bool,
    /// SHA-256 (hex) of the content the plan was made from.
    pub before_hash: String,
    pub changes: Vec<RcChange>,
    pub unrecognized: Vec<RcUnrecognized>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RcPlan {
    pub version: u32,
    pub operation: Operation,
    pub shell: String,
    pub files: Vec<RcFilePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<String>,
}

/// The result of applying a plan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Applied {
    pub changed: Vec<PathBuf>,
    pub backups: Vec<PathBuf>,
}

/// Guarded text plus every change, and tmux launches it cannot safely guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guarded {
    pub text: String,
    pub changes: Vec<RcChange>,
    pub unrecognized: Vec<RcUnrecognized>,
}

const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

const fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn trim_start(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8))
}

fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii() && is_space(c as u8))
}

fn indent(line: &str) -> &str {
    &line[..line.len() - trim_start(line).len()]
}

/// `^\s*#`
fn comment(line: &str) -> bool {
    trim_start(line).starts_with('#')
}

/// Whether `text` starts with `word` followed by whitespace (`^\s*word\s` after trimming).
fn starts_with_word_space(text: &str, word: &str) -> bool {
    text.strip_prefix(word)
        .is_some_and(|rest| rest.bytes().next().is_some_and(is_space))
}

/// `\b` before position `at`, for a word that starts there.
fn boundary_before(bytes: &[u8], at: usize) -> bool {
    at == 0 || !is_word(bytes[at - 1])
}

fn skip_space_back(bytes: &[u8], mut at: usize) -> usize {
    while at > 0 && is_space(bytes[at - 1]) {
        at -= 1;
    }
    at
}

/// Whether a command position ends at `at`: `^`, one of `;&|({!`, or `then`, `do`, `else`.
fn command_position_ends_at(bytes: &[u8], at: usize) -> bool {
    if at == 0 || b";&|({!".contains(&bytes[at - 1]) {
        return true;
    }
    ["then", "do", "else"].iter().any(|word| {
        bytes[..at].ends_with(word.as_bytes()) && boundary_before(bytes, at - word.len())
    })
}

/// A command position that starts tmux: `tmux`, `exec tmux`, `command tmux`, optionally with
/// arguments, but not `tmux has-session|ls|list-*|-V`. v3:
/// `(?:^|[;&|({!]|\bthen|\bdo|\belse)\s*(?:exec\s+|command\s+)?tmux(?=\s|$|;|\)|\})(?!\s+(?:has-session|ls|list-\w+|-V)\b)`
fn launch(line: &str) -> bool {
    let bytes = line.as_bytes();
    line.match_indices("tmux")
        .any(|(at, _)| launch_follows(bytes, at + 4) && launch_precedes(bytes, at))
}

fn launch_follows(bytes: &[u8], end: usize) -> bool {
    if bytes
        .get(end)
        .is_some_and(|&next| !(is_space(next) || b";)}".contains(&next)))
    {
        return false;
    }
    let mut start = end;
    while start < bytes.len() && is_space(bytes[start]) {
        start += 1;
    }
    if start == end {
        return true;
    }
    let rest = &bytes[start..];
    let word_ends = |length: usize| rest.get(length).is_none_or(|&next| !is_word(next));
    let query = (rest.starts_with(b"has-session") && word_ends(11))
        || (rest.starts_with(b"ls") && word_ends(2))
        || (rest.starts_with(b"-V") && word_ends(2))
        || (rest.starts_with(b"list-") && rest.get(5).is_some_and(|&next| is_word(next)));
    !query
}

fn launch_precedes(bytes: &[u8], at: usize) -> bool {
    let before = skip_space_back(bytes, at);
    if command_position_ends_at(bytes, before) {
        return true;
    }
    before < at
        && ["exec", "command"].iter().any(|word| {
            bytes[..before].ends_with(word.as_bytes())
                && command_position_ends_at(bytes, skip_space_back(bytes, before - word.len()))
        })
}

/// `\$\{?TMUX\b(?!_)`
fn tmux_var(line: &str) -> bool {
    let bytes = line.as_bytes();
    line.match_indices('$').any(|(at, _)| {
        let start = if bytes.get(at + 1) == Some(&b'{') {
            at + 2
        } else {
            at + 1
        };
        bytes[start..].starts_with(b"TMUX")
            && bytes.get(start + 4).is_none_or(|&next| !is_word(next))
    })
}

/// oh-my-zsh: `^\s*(?:export\s+)?ZSH_TMUX_AUTOSTART=(?:true|"true"|'true')\s*(?:#.*)?$`
fn omz_autostart(line: &str) -> bool {
    let mut text = trim_start(line);
    if starts_with_word_space(text, "export") {
        text = trim_start(&text["export".len()..]);
    }
    let Some(value) = text.strip_prefix("ZSH_TMUX_AUTOSTART=") else {
        return false;
    };
    let Some(rest) = ["true", "\"true\"", "'true'"]
        .iter()
        .find_map(|literal| value.strip_prefix(literal))
    else {
        return false;
    };
    let rest = trim_start(rest);
    rest.is_empty() || rest.starts_with('#')
}

/// `^\s*if\s`
fn if_line(line: &str) -> bool {
    starts_with_word_space(trim_start(line), "if")
}

/// `\bfi\s*(?:#.*)?$`
fn ends_with_fi(line: &str) -> bool {
    let bytes = line.as_bytes();
    line.match_indices("fi").any(|(at, _)| {
        let rest = trim_start(&line[at + 2..]);
        boundary_before(bytes, at) && (rest.is_empty() || rest.starts_with('#'))
    })
}

/// `^\s*fi\b`
fn starts_with_fi(line: &str) -> bool {
    trim_start(line)
        .strip_prefix("fi")
        .is_some_and(|rest| rest.bytes().next().is_none_or(|next| !is_word(next)))
}

/// `line.replace(/^\s*if\s.*?;\s*then/, 'then')`
fn without_if_condition(line: &str) -> String {
    if !if_line(line) {
        return line.to_owned();
    }
    let start = indent(line).len() + 3;
    for (offset, _) in line[start..].match_indices(';') {
        let after = trim_start(&line[start + offset + 1..]);
        if let Some(rest) = after.strip_prefix("then") {
            return format!("then{rest}");
        }
    }
    line.to_owned()
}

/// `line.replace(/;\s*then\b.*$/, '')`
fn condition(line: &str) -> &str {
    for (at, _) in line.match_indices(';') {
        let after = trim_start(&line[at + 1..]);
        if after
            .strip_prefix("then")
            .is_some_and(|rest| rest.bytes().next().is_none_or(|next| !is_word(next)))
        {
            return &line[..at];
        }
    }
    line
}

/// `\\\s*$`: a line continued on the next one.
fn continued(line: &str) -> bool {
    line.trim_end_matches(|c: char| c.is_ascii() && is_space(c as u8))
        .ends_with('\\')
}

/// Guards recognized tmux auto-starts. Already guarded text is left alone; CRLF text is never
/// edited, only reported.
pub fn guard_text(text: &str) -> Guarded {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut changes = Vec::new();
    let mut unrecognized = Vec::new();
    let report = |index: usize, line: &str| RcUnrecognized {
        line: index + 1,
        text: trim(line).to_owned(),
    };
    if text.contains('\r') {
        for (index, line) in lines.iter().enumerate() {
            if !comment(line) && launch(line) {
                unrecognized.push(report(index, line));
            }
        }
        return Guarded {
            text: text.to_owned(),
            changes,
            unrecognized,
        };
    }
    let mut covered = vec![false; lines.len()];
    let guarded = |index: usize| {
        lines[index].contains("TARMAC_SESSION_ID")
            || (index > 0 && trim(lines[index - 1]) == WRAP_OPEN)
    };
    for (index, &line) in lines.iter().enumerate() {
        if comment(line) || covered[index] {
            continue;
        }
        if guarded(index) {
            covered[index] = true;
            continue;
        }
        if if_line(line) && tmux_var(line) {
            // Body: up to the first `fi` at the same or lower indentation.
            let mut end = index;
            if !ends_with_fi(line) {
                end = index + 1;
                while end < lines.len()
                    && !(starts_with_fi(lines[end])
                        && indent(lines[end]).len() <= indent(line).len())
                {
                    end += 1;
                }
            }
            let last = end.min(lines.len() - 1);
            if !lines[index..=last]
                .iter()
                .any(|item| !comment(item) && launch(&without_if_condition(item)))
            {
                continue;
            }
            // `if a || b` would bind as `(guard && a) || b`; a continued line cannot carry the marker.
            if condition(line).contains("||") || continued(line) {
                unrecognized.push(report(index, line));
            } else {
                let body = trim_start(&trim_start(line)[2..]);
                changes.push(RcChange {
                    line: index + 1,
                    kind: ChangeKind::If,
                    before: line.to_owned(),
                    after: vec![format!("{}{IF_GUARD}{body}{MARKER}", indent(line))],
                });
            }
            covered[index..=last].fill(true);
            continue;
        }
        let one_line = tmux_var(line)
            && launch(line)
            && !starts_with_word_space(trim_start(line), "alias")
            && !starts_with_word_space(trim_start(line), "function")
            && !continued(line);
        if one_line || omz_autostart(line) {
            let pad = indent(line);
            changes.push(RcChange {
                line: index + 1,
                kind: ChangeKind::Wrap,
                before: line.to_owned(),
                after: vec![
                    format!("{pad}{WRAP_OPEN}"),
                    line.to_owned(),
                    format!("{pad}{WRAP_CLOSE}"),
                ],
            });
            covered[index] = true;
        }
    }
    for (index, line) in lines.iter().enumerate() {
        if !covered[index]
            && !comment(line)
            && !starts_with_word_space(trim_start(line), "alias")
            && launch(line)
        {
            unrecognized.push(report(index, line));
        }
    }
    let by_line: HashMap<usize, &RcChange> = changes
        .iter()
        .map(|change| (change.line - 1, change))
        .collect();
    let mut output: Vec<&str> = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        match by_line.get(&index) {
            Some(change) => output.extend(change.after.iter().map(String::as_str)),
            None => output.push(line),
        }
    }
    let text = output.join("\n");
    Guarded {
        text,
        changes,
        unrecognized,
    }
}

/// The inverse of [`guard_text`]: removes only marked edits.
pub fn unguard_text(text: &str) -> (String, Vec<RcChange>) {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut output: Vec<String> = Vec::with_capacity(lines.len());
    let mut changes = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if trim(line) == WRAP_OPEN
            && index + 2 < lines.len()
            && trim(lines[index + 2]) == WRAP_CLOSE
        {
            changes.push(RcChange {
                line: index + 1,
                kind: ChangeKind::Wrap,
                before: lines[index + 1].to_owned(),
                after: lines[index..index + 3]
                    .iter()
                    .map(|item| item.to_string())
                    .collect(),
            });
            output.push(lines[index + 1].to_owned());
            index += 3;
            continue;
        }
        if line.ends_with(MARKER) && trim_start(line).starts_with(IF_GUARD) {
            let original = line[..line.len() - MARKER.len()].replacen(IF_GUARD, "if ", 1);
            changes.push(RcChange {
                line: index + 1,
                kind: ChangeKind::If,
                before: original.clone(),
                after: vec![line.to_owned()],
            });
            output.push(original);
        } else {
            output.push(line.to_owned());
        }
        index += 1;
    }
    (output.join("\n"), changes)
}

fn startup_files(shell: &str, home: &Path, zdotdir: Option<&Path>) -> Option<Vec<PathBuf>> {
    let name = Path::new(shell).file_name()?.to_str()?;
    let names: &[&str] = match name {
        "zsh" => &[".zshenv", ".zprofile", ".zshrc", ".zlogin"],
        "bash" => &[".bash_profile", ".bash_login", ".profile", ".bashrc"],
        _ => return None,
    };
    let base = match zdotdir {
        Some(directory) if name == "zsh" && directory.is_absolute() => directory,
        _ => home,
    };
    Some(names.iter().map(|file| base.join(file)).collect())
}

struct Target {
    target: PathBuf,
    symlink: bool,
    text: String,
}

fn read_target(file: &Path) -> Result<Option<Target>, Error> {
    let link = match fs::symlink_metadata(file) {
        Ok(link) => link,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let symlink = link.file_type().is_symlink();
    let target = if symlink {
        fs::canonicalize(file)?
    } else {
        file.to_owned()
    };
    let info = fs::metadata(&target)?;
    if !info.is_file() {
        return Err(Error::NotRegularFile(file.to_owned()));
    }
    if info.len() > MAX_FILE {
        return Err(Error::TooLarge(file.to_owned()));
    }
    let mut text = String::new();
    File::open(&target)?
        .take(MAX_FILE + 1)
        .read_to_string(&mut text)?;
    Ok(Some(Target {
        target,
        symlink,
        text,
    }))
}

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Plans an install or uninstall for `shell`'s startup files under `home` (zsh: `zdotdir` when it
/// is absolute). Files without changes or findings are left out; an unsupported shell yields an
/// empty plan with `unsupported` set.
pub fn plan_shell_rc(
    shell: &str,
    operation: Operation,
    home: &Path,
    zdotdir: Option<&Path>,
) -> Result<RcPlan, Error> {
    let mut plan = RcPlan {
        version: 1,
        operation,
        shell: shell.to_owned(),
        files: Vec::new(),
        unsupported: None,
    };
    let Some(files) = startup_files(shell, home, zdotdir) else {
        let name = Path::new(shell)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("unknown");
        plan.unsupported = Some(format!("暂不支持 {name} 的启动文件"));
        return Ok(plan);
    };
    for file in files {
        let Some(current) = read_target(&file)? else {
            continue;
        };
        let (changes, unrecognized) = match operation {
            Operation::Install => {
                let guarded = guard_text(&current.text);
                (guarded.changes, guarded.unrecognized)
            }
            Operation::Uninstall => (unguard_text(&current.text).1, Vec::new()),
        };
        if changes.is_empty() && unrecognized.is_empty() {
            continue;
        }
        plan.files.push(RcFilePlan {
            file,
            target: current.target,
            symlink: current.symlink,
            before_hash: hash(&current.text),
            changes,
            unrecognized,
        });
    }
    Ok(plan)
}

/// Applies the files of `plan` that have changes. Each target is re-verified against the plan,
/// backed up into `backup_dir` (created 0700), written next to itself and renamed into place, so
/// a symlinked dotfile keeps its link and the replacement is atomic.
pub fn apply_shell_rc(plan: &RcPlan, backup_dir: &Path) -> Result<Applied, Error> {
    if plan.version != 1 {
        return Err(Error::InvalidPlan);
    }
    if !backup_dir.is_absolute() {
        return Err(Error::RelativeBackupDir);
    }
    let mut applied = Applied::default();
    for entry in plan.files.iter().filter(|entry| !entry.changes.is_empty()) {
        let current = read_target(&entry.file)?
            .filter(|current| {
                current.target == entry.target && hash(&current.text) == entry.before_hash
            })
            .ok_or_else(|| Error::ChangedSincePlan(entry.file.clone()))?;
        let info = fs::metadata(&current.target)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if info.uid() != crate::unix::current_uid() {
                return Err(Error::ForeignOwner(current.target.clone()));
            }
        }
        let (text, changes) = match plan.operation {
            Operation::Install => {
                let guarded = guard_text(&current.text);
                (guarded.text, guarded.changes)
            }
            Operation::Uninstall => unguard_text(&current.text),
        };
        if changes != entry.changes {
            return Err(Error::PlanMismatch(entry.file.clone()));
        }
        applied
            .backups
            .push(back_up(&current.target, backup_dir, &info)?);
        replace(&current.target, &entry.before_hash, text.as_bytes(), &info).map_err(|error| {
            match error {
                Error::ChangedWhileApplying(_) => Error::ChangedWhileApplying(entry.file.clone()),
                other => other,
            }
        })?;
        applied.changed.push(entry.file.clone());
    }
    Ok(applied)
}

fn back_up(target: &Path, backup_dir: &Path, info: &fs::Metadata) -> Result<PathBuf, Error> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(backup_dir)?;
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stamp = timestamp();
    // Two applies within one millisecond get distinct names instead of failing.
    let mut attempt = 0u32;
    loop {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let backup = backup_dir.join(format!("{name}.{stamp}{suffix}.bak"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(&fs::read(target)?)?;
                file.set_permissions(info.permissions())?;
                file.sync_all()?;
                return Ok(backup);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn replace(
    target: &Path,
    before_hash: &str,
    content: &[u8],
    info: &fs::Metadata,
) -> Result<(), Error> {
    let directory = target
        .parent()
        .ok_or_else(|| Error::NotRegularFile(target.to_owned()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = directory.join(format!(".tarmac-rc-{}-{nanos}", std::process::id()));
    let result = (|| -> Result<(), Error> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.set_permissions(info.permissions())?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        let now = fs::read_to_string(target)?;
        if hash(&now) != before_hash {
            return Err(Error::ChangedWhileApplying(target.to_owned()));
        }
        fs::rename(&temporary, target)?;
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    result
}

/// `Date#toISOString()` with `:` and `.` replaced by `-`, as v3 named backups.
fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    iso_stamp(now.as_millis())
}

fn iso_stamp(millis: u128) -> String {
    let seconds = millis / 1000;
    let (days, time) = ((seconds / 86_400) as i64, seconds % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}-{:03}Z",
        time / 3600,
        time / 60 % 60,
        time % 60,
        millis % 1000
    )
}

#[cfg(test)]
mod tests;
