//! Markers that hook commands leave in `hook-failures/` when an event did not reach the daemon
//! (docs/app-rust-spec.md section 4.2). Each one matters only to the session instance it names,
//! so reading a marker also removes it; otherwise the directory would grow without end.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::Value;

/// A backlog left by earlier versions is worked off over several passes.
const MARKERS_PER_PASS: usize = 1000;
const MARKER_BYTES: u64 = 1024;
/// A marker that does not parse may still be in the middle of being written.
const WRITE_GRACE: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HookFailure {
    pub session_id: String,
    pub instance_id: String,
    pub reason: String,
}

/// Reads and removes the markers in `dir`. Anything else in there is left alone.
pub(crate) fn take(dir: &Path) -> Vec<HookFailure> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_marker_name))
        .take(MARKERS_PER_PASS)
        .filter_map(|entry| take_marker(&entry.path()))
        .collect()
}

fn take_marker(path: &Path) -> Option<HookFailure> {
    let info = fs::symlink_metadata(path).ok()?;
    if !info.is_file() || info.len() > MARKER_BYTES {
        return None;
    }
    let failure = fs::read_to_string(path).ok().as_deref().and_then(parse);
    let being_written = || {
        let age = info
            .modified()
            .map(|at| SystemTime::now().duration_since(at));
        matches!(age, Ok(Ok(age)) if age < WRITE_GRACE)
    };
    if failure.is_some() || !being_written() {
        let _ = fs::remove_file(path);
    }
    failure
}

fn parse(text: &str) -> Option<HookFailure> {
    let marker: Value = serde_json::from_str(text).ok()?;
    let field = |name| marker.get(name).and_then(Value::as_str).map(str::to_owned);
    Some(HookFailure {
        session_id: field("sessionId")?,
        instance_id: field("instanceId")?,
        reason: field("reason")?,
    })
}

fn is_marker_name(name: &str) -> bool {
    name.strip_suffix(".json")
        .is_some_and(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn name(n: usize) -> String {
        format!("00000000-0000-4000-8000-{n:012}.json")
    }

    fn marker(session: &str) -> String {
        json!({"sessionId": session, "instanceId": "i", "reason": "timeout"}).to_string()
    }

    fn left(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn a_marker_is_read_once_and_other_files_stay() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(name(1)), marker("s")).unwrap();
        fs::write(dir.path().join("notes.json"), marker("s")).unwrap();
        fs::write(dir.path().join(name(2)), "x".repeat(2000)).unwrap();
        fs::create_dir(dir.path().join(name(3))).unwrap();
        assert_eq!(
            take(dir.path()),
            [HookFailure {
                session_id: "s".to_owned(),
                instance_id: "i".to_owned(),
                reason: "timeout".to_owned(),
            }]
        );
        assert_eq!(take(dir.path()), []);
        assert_eq!(left(dir.path()), 3);
        assert_eq!(take(&dir.path().join("missing")), []);
    }

    #[test]
    fn an_unfinished_marker_waits_and_a_broken_old_one_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name(1));
        fs::write(&path, "{\"sessionId\":").unwrap();
        assert_eq!(take(dir.path()), []);
        assert!(path.exists(), "still being written");
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - WRITE_GRACE * 2)
            .unwrap();
        assert_eq!(take(dir.path()), []);
        assert!(!path.exists());
    }

    #[test]
    fn a_backlog_is_worked_off_in_bounded_passes() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..MARKERS_PER_PASS + 5 {
            fs::write(dir.path().join(name(n)), marker("s")).unwrap();
        }
        assert_eq!(take(dir.path()).len(), MARKERS_PER_PASS);
        assert_eq!(take(dir.path()).len(), 5);
        assert_eq!(left(dir.path()), 0);
    }
}
