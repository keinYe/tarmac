//! Changed-file counts of the sidebar's projects (docs/app-rust-spec.md section 15.10): when to
//! ask for a project's `git-status`, and what the last answer was. `FileBrowser` sends the
//! requests.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use tarmac_proto::GitStatusResult;

use super::ProjectKey;

/// How often a project is read again while the main window is visible.
pub const REFRESH_LOCAL: Duration = Duration::from_secs(30);
pub const REFRESH_REMOTE: Duration = Duration::from_secs(60);
/// A project that took longer than this is only read again when an agent ends a turn.
pub const SLOW: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeCount {
    pub files: usize,
    /// The daemon stopped listing at its limit, so there are more than `files`.
    pub truncated: bool,
}

impl ChangeCount {
    pub fn label(self) -> String {
        if self.truncated {
            format!("{}+", self.files)
        } else {
            self.files.to_string()
        }
    }

    pub fn hint(self) -> String {
        if self.truncated {
            format!("超过 {} 个文件有改动", self.files)
        } else {
            format!("{} 个文件有改动", self.files)
        }
    }
}

#[derive(Debug, Default)]
struct Tracked {
    count: Option<ChangeCount>,
    /// When the request still waiting for its answer went out.
    asked: Option<Instant>,
    /// When the project was last asked for or its status seen; the interval starts here.
    last: Option<Instant>,
    /// Read again as soon as possible, whatever the interval says.
    wanted: bool,
    slow: bool,
}

impl Tracked {
    fn record(&mut self, status: &GitStatusResult) {
        self.count = (status.available && !status.files.is_empty()).then_some(ChangeCount {
            files: status.files.len(),
            truncated: status.truncated,
        });
    }
}

#[derive(Debug, Default)]
pub struct ChangeTracker {
    projects: BTreeMap<ProjectKey, Tracked>,
    main_visible: bool,
}

impl ChangeTracker {
    pub fn count(&self, key: &ProjectKey) -> Option<ChangeCount> {
        self.projects.get(key).and_then(|project| project.count)
    }

    /// Follows exactly the projects in `live`; new ones are read at the next [`Self::due`].
    pub fn follow(&mut self, live: BTreeSet<ProjectKey>) {
        self.projects.retain(|key, _| live.contains(key));
        for key in live {
            self.projects.entry(key).or_insert_with(|| Tracked {
                wanted: true,
                ..Tracked::default()
            });
        }
    }

    /// An agent ended a turn in `key`.
    pub fn refresh(&mut self, key: &ProjectKey) {
        if let Some(project) = self.projects.get_mut(key) {
            project.wanted = true;
        }
    }

    /// The projects to ask for now, which counts as asking. `skip` holds back projects whose
    /// host is offline or whose file window already reads their status.
    pub fn due(
        &mut self,
        now: Instant,
        main_visible: bool,
        skip: impl Fn(&ProjectKey) -> bool,
    ) -> Vec<ProjectKey> {
        let shown_again = main_visible && !self.main_visible;
        self.main_visible = main_visible;
        let mut due = Vec::new();
        for (key, project) in &mut self.projects {
            if shown_again && !project.slow {
                project.wanted = true;
            }
            let interval = if key.is_remote() {
                REFRESH_REMOTE
            } else {
                REFRESH_LOCAL
            };
            let elapsed = project
                .last
                .is_none_or(|last| now.duration_since(last) >= interval);
            let scheduled = main_visible && !project.slow && elapsed;
            if project.asked.is_some() || skip(key) || !(project.wanted || scheduled) {
                continue;
            }
            project.asked = Some(now);
            project.last = Some(now);
            project.wanted = false;
            due.push(key.clone());
        }
        due
    }

    /// The answer to a request from [`Self::due`]; a failure keeps the last count.
    pub fn answered(&mut self, key: &ProjectKey, now: Instant, status: Option<&GitStatusResult>) {
        let Some(project) = self.projects.get_mut(key) else {
            return;
        };
        if let Some(asked) = project.asked.take() {
            project.slow = now.duration_since(asked) > SLOW;
        }
        if let Some(status) = status {
            project.record(status);
        }
    }

    /// A status the project's file window read for itself.
    pub fn seen(&mut self, key: &ProjectKey, now: Instant, status: &GitStatusResult) {
        if let Some(project) = self.projects.get_mut(key) {
            project.record(status);
            project.last = Some(now);
            project.wanted = false;
        }
    }

    /// The connection to `host` is gone: its counts are unknown until it is back.
    pub fn host_disconnected(&mut self, host: &str) {
        for (key, project) in &mut self.projects {
            if key.host == host {
                *project = Tracked {
                    wanted: true,
                    ..Tracked::default()
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(host: &str, root: &str) -> ProjectKey {
        ProjectKey::new(host, root)
    }

    fn status(files: usize) -> GitStatusResult {
        let files: Vec<_> = (0..files)
            .map(|i| json!({"path": format!("f{i}"), "status": "M"}))
            .collect();
        serde_json::from_value(json!({
            "available": true, "branch": "main", "files": files, "truncated": false
        }))
        .unwrap()
    }

    fn tracker(keys: &[&ProjectKey]) -> ChangeTracker {
        let mut tracker = ChangeTracker::default();
        tracker.follow(keys.iter().map(|key| (*key).clone()).collect());
        tracker
    }

    const NEVER: fn(&ProjectKey) -> bool = |_| false;

    #[test]
    fn reads_a_new_project_at_once_then_by_interval_while_the_window_is_visible() {
        let (local, remote) = (key("local", "/p"), key("build", "/p"));
        let mut tracker = tracker(&[&local, &remote]);
        let start = Instant::now();
        assert_eq!(tracker.due(start, true, NEVER).len(), 2);
        for key in [&local, &remote] {
            tracker.answered(key, start, Some(&status(3)));
        }
        assert_eq!(tracker.count(&local).unwrap().label(), "3");

        assert!(tracker.due(start + SLOW, true, NEVER).is_empty());
        let later = start + REFRESH_LOCAL;
        assert_eq!(
            tracker.due(later, true, NEVER),
            std::slice::from_ref(&local)
        );
        tracker.answered(&local, later, Some(&status(0)));
        assert_eq!(tracker.count(&local), None, "nothing is shown at zero");
        assert_eq!(
            tracker.due(start + REFRESH_REMOTE, true, NEVER),
            [remote, local]
        );
    }

    #[test]
    fn a_hidden_window_stops_the_interval_and_catches_up_when_shown() {
        let project = key("local", "/p");
        let mut tracker = tracker(&[&project]);
        let start = Instant::now();
        tracker.due(start, true, NEVER);
        tracker.answered(&project, start, Some(&status(1)));
        assert!(
            tracker
                .due(start + REFRESH_LOCAL * 9, false, NEVER)
                .is_empty()
        );
        tracker.refresh(&project);
        let turn = start + REFRESH_LOCAL * 9;
        assert_eq!(tracker.due(turn, false, NEVER).len(), 1, "a turn ended");
        tracker.answered(&project, turn, None);
        assert_eq!(
            tracker.due(turn + SLOW, true, NEVER).len(),
            1,
            "shown again"
        );
    }

    #[test]
    fn asks_one_at_a_time_and_once_more_for_triggers_meanwhile() {
        let project = key("local", "/p");
        let mut tracker = tracker(&[&project]);
        let start = Instant::now();
        assert_eq!(tracker.due(start, true, NEVER).len(), 1);
        tracker.refresh(&project);
        tracker.refresh(&project);
        assert!(tracker.due(start + REFRESH_LOCAL, true, NEVER).is_empty());
        tracker.answered(&project, start, Some(&status(1)));
        assert_eq!(tracker.due(start, true, NEVER).len(), 1);
        tracker.answered(&project, start, Some(&status(2)));
        assert!(tracker.due(start, true, NEVER).is_empty());
    }

    #[test]
    fn a_slow_project_waits_for_the_end_of_a_turn() {
        let project = key("local", "/p");
        let mut tracker = tracker(&[&project]);
        let start = Instant::now();
        tracker.due(start, true, NEVER);
        let answered = start + SLOW * 2;
        tracker.answered(&project, answered, Some(&status(7)));
        assert!(
            tracker
                .due(start + REFRESH_LOCAL * 9, true, NEVER)
                .is_empty()
        );
        tracker.due(start + REFRESH_LOCAL * 10, false, NEVER);
        assert!(
            tracker
                .due(start + REFRESH_LOCAL * 11, true, NEVER)
                .is_empty()
        );
        tracker.refresh(&project);
        let turn = start + REFRESH_LOCAL * 12;
        assert_eq!(tracker.due(turn, true, NEVER).len(), 1);
        tracker.answered(&project, turn, Some(&status(8)));
        assert_eq!(
            tracker.due(turn + REFRESH_LOCAL, true, NEVER).len(),
            1,
            "fast again"
        );
    }

    #[test]
    fn failures_keep_the_count_and_a_lost_host_clears_it() {
        let (local, remote) = (key("local", "/p"), key("build", "/p"));
        let mut tracker = tracker(&[&local, &remote]);
        let start = Instant::now();
        tracker.due(start, true, NEVER);
        for key in [&local, &remote] {
            tracker.answered(key, start, Some(&status(4)));
        }
        tracker.due(start + REFRESH_REMOTE, true, NEVER);
        tracker.answered(&local, start + REFRESH_REMOTE, None);
        assert_eq!(tracker.count(&local).unwrap().files, 4);

        tracker.host_disconnected("build");
        assert_eq!(tracker.count(&remote), None);
        assert_eq!(tracker.count(&local).unwrap().files, 4);
        let offline = |key: &ProjectKey| key.host == "build";
        let later = start + REFRESH_REMOTE * 9;
        assert_eq!(tracker.due(later, true, offline), [local]);
        assert_eq!(
            tracker.due(later, true, NEVER),
            [remote],
            "read again once connected"
        );
    }

    #[test]
    fn a_file_window_supplies_the_count_instead_of_a_request() {
        let project = key("local", "/p");
        let mut tracker = tracker(&[&project]);
        let start = Instant::now();
        assert!(tracker.due(start, true, |_| true).is_empty());
        tracker.seen(&project, start, &status(5));
        assert_eq!(tracker.count(&project).unwrap().files, 5);
        assert!(
            tracker.due(start + SLOW, true, NEVER).is_empty(),
            "the interval starts at the window's last status"
        );

        tracker.follow(BTreeSet::new());
        tracker.seen(&project, start, &status(5));
        assert_eq!(tracker.count(&project), None, "closed projects are dropped");
    }

    #[test]
    fn a_cut_off_list_is_labelled_as_more_than_its_length() {
        let count = ChangeCount {
            files: 5000,
            truncated: true,
        };
        assert_eq!(count.label(), "5000+");
        assert_eq!(count.hint(), "超过 5000 个文件有改动");
    }
}
