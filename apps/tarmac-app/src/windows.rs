//! Multi-window registry and close-lifecycle state machine (`docs/app-rust-spec.md` §10.3 & §15).
//!
//! Keeps one main session window distinct from secondary per-project windows (Project Files and
//! Read-Only Git History). Pure generic logic with no GPUI runtime requirement so lifecycle rules
//! are exhaustively unit-tested.

use std::collections::HashMap;

use crate::files::ProjectKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WindowKind {
    Files,
    GitHistory,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SecondaryWindowKey {
    pub kind: WindowKind,
    pub project: ProjectKey,
}

impl SecondaryWindowKey {
    pub fn files(project: ProjectKey) -> Self {
        Self {
            kind: WindowKind::Files,
            project,
        }
    }

    pub fn git_history(project: ProjectKey) -> Self {
        Self {
            kind: WindowKind::GitHistory,
            project,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenDecision<H> {
    Focus(H),
    Create,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondaryCloseDecision {
    /// Close only this secondary window; never trigger `desktop-exit` or `cx.quit()`.
    CloseWindowOnly,
    /// Prompt inside this file window for unsaved edits belonging solely to `project`.
    PromptUnsaved {
        project: ProjectKey,
        paths: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainCloseDecision {
    /// No unsaved files across open projects; proceed to §10.3 `desktop-exit` confirmation.
    BeginDesktopExit,
    /// Aggregate unsaved files across all open file windows before closing anything.
    PromptUnsaved(Vec<(ProjectKey, String, bool)>),
}

#[derive(Debug, Clone)]
pub struct WindowRegistry<H: Copy + Eq> {
    secondary: HashMap<SecondaryWindowKey, H>,
}

impl<H: Copy + Eq> Default for WindowRegistry<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: Copy + Eq> WindowRegistry<H> {
    pub fn new() -> Self {
        Self {
            secondary: HashMap::new(),
        }
    }

    /// Deduplicates secondary windows by `(WindowKind, ProjectKey)`.
    pub fn open_or_focus(&self, key: &SecondaryWindowKey) -> OpenDecision<H> {
        match self.secondary.get(key).copied() {
            Some(handle) => OpenDecision::Focus(handle),
            None => OpenDecision::Create,
        }
    }

    pub fn register(&mut self, key: SecondaryWindowKey, handle: H) {
        self.secondary.insert(key, handle);
    }

    pub fn unregister(&mut self, key: &SecondaryWindowKey) -> Option<H> {
        self.secondary.remove(key)
    }

    pub fn get(&self, key: &SecondaryWindowKey) -> Option<H> {
        self.secondary.get(key).copied()
    }

    #[cfg(test)]
    pub fn is_open(&self, key: &SecondaryWindowKey) -> bool {
        self.secondary.contains_key(key)
    }

    pub fn get_open_file_projects(&self) -> Vec<ProjectKey> {
        self.secondary
            .keys()
            .filter(|k| k.kind == WindowKind::Files)
            .map(|k| k.project.clone())
            .collect()
    }

    /// Evaluates a close request on a secondary window; it never leads to App exit.
    pub fn on_secondary_close_request(
        &self,
        key: &SecondaryWindowKey,
        all_unsaved: &[(ProjectKey, String)],
    ) -> SecondaryCloseDecision {
        match key.kind {
            WindowKind::GitHistory => SecondaryCloseDecision::CloseWindowOnly,
            WindowKind::Files => {
                let paths: Vec<String> = all_unsaved
                    .iter()
                    .filter(|(proj, _)| proj == &key.project)
                    .map(|(_, path)| path.clone())
                    .collect();
                if paths.is_empty() {
                    SecondaryCloseDecision::CloseWindowOnly
                } else {
                    SecondaryCloseDecision::PromptUnsaved {
                        project: key.project.clone(),
                        paths,
                    }
                }
            }
        }
    }

    /// Evaluates a close request on the main session window, aggregating unsaved files across all
    /// open file windows.
    pub fn on_main_close_request(&self, all_unsaved: &[(ProjectKey, String)]) -> MainCloseDecision {
        if all_unsaved.is_empty() {
            MainCloseDecision::BeginDesktopExit
        } else {
            MainCloseDecision::PromptUnsaved(
                all_unsaved
                    .iter()
                    .map(|(k, p)| (k.clone(), p.clone(), true))
                    .collect(),
            )
        }
    }

    /// Removes any secondary window entries whose OS handles are no longer in `live_handles`,
    /// returning the keys that closed so per-window resources (`fs-watch`, search) can be freed.
    pub fn prune_closed(&mut self, live_handles: &[H]) -> Vec<SecondaryWindowKey> {
        let closed: Vec<SecondaryWindowKey> = self
            .secondary
            .iter()
            .filter(|(_, h)| !live_handles.contains(h))
            .map(|(k, _)| k.clone())
            .collect();
        for key in &closed {
            self.secondary.remove(key);
        }
        closed
    }

    /// Drains all secondary window handles when the main window is quitting.
    pub fn take_all_secondary(&mut self) -> Vec<(SecondaryWindowKey, H)> {
        self.secondary.drain().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_windows_deduplicate_by_kind_and_project_and_never_quit_app() {
        let mut reg = WindowRegistry::<u64>::new();
        let proj_a = ProjectKey::new("local", "/home/me/app-a");
        let proj_b = ProjectKey::new("remote-1", "/srv/app-b");

        let files_a = SecondaryWindowKey::files(proj_a.clone());
        let git_a = SecondaryWindowKey::git_history(proj_a.clone());
        let files_b = SecondaryWindowKey::files(proj_b.clone());

        assert_eq!(reg.open_or_focus(&files_a), OpenDecision::Create);
        reg.register(files_a.clone(), 101);
        // Same project + same kind focuses existing window instead of duplicating.
        assert_eq!(reg.open_or_focus(&files_a), OpenDecision::Focus(101));
        // Same project + different kind opens a separate independent window.
        assert_eq!(reg.open_or_focus(&git_a), OpenDecision::Create);
        reg.register(git_a.clone(), 102);
        // Different project opens a separate independent window.
        assert_eq!(reg.open_or_focus(&files_b), OpenDecision::Create);
        reg.register(files_b.clone(), 103);

        let unsaved = vec![
            (proj_a.clone(), "src/main.rs".to_owned()),
            (proj_b.clone(), "README.md".to_owned()),
        ];

        // Closing Files(A) only checks unsaved tabs of A, not B.
        assert_eq!(
            reg.on_secondary_close_request(&files_a, &unsaved),
            SecondaryCloseDecision::PromptUnsaved {
                project: proj_a.clone(),
                paths: vec!["src/main.rs".to_owned()],
            }
        );

        // Closing GitHistory(A) is read-only and never prompts or quits the app.
        assert_eq!(
            reg.on_secondary_close_request(&git_a, &unsaved),
            SecondaryCloseDecision::CloseWindowOnly
        );
        assert_eq!(reg.unregister(&git_a), Some(102));

        // Closing clean Files(A) only closes that window and keeps the main app running.
        let only_b_unsaved = vec![(proj_b.clone(), "README.md".to_owned())];
        assert_eq!(
            reg.on_secondary_close_request(&files_a, &only_b_unsaved),
            SecondaryCloseDecision::CloseWindowOnly
        );
        assert_eq!(reg.unregister(&files_a), Some(101));
        assert!(reg.is_open(&files_b));
    }

    #[test]
    fn main_window_close_aggregates_all_unsaved_and_drains_secondaries() {
        let mut reg = WindowRegistry::<u64>::new();
        let proj_a = ProjectKey::new("local", "/home/me/app-a");
        let proj_b = ProjectKey::new("local", "/home/me/app-b");
        reg.register(SecondaryWindowKey::files(proj_a.clone()), 201);
        reg.register(SecondaryWindowKey::files(proj_b.clone()), 202);
        reg.register(SecondaryWindowKey::git_history(proj_a.clone()), 203);

        let unsaved = vec![
            (proj_a.clone(), "a.rs".to_owned()),
            (proj_b.clone(), "b.rs".to_owned()),
        ];
        assert_eq!(
            reg.on_main_close_request(&unsaved),
            MainCloseDecision::PromptUnsaved(vec![
                (proj_a.clone(), "a.rs".to_owned(), true),
                (proj_b.clone(), "b.rs".to_owned(), true),
            ])
        );

        // Once saved or discarded, main close proceeds to desktop-exit.
        assert_eq!(
            reg.on_main_close_request(&[]),
            MainCloseDecision::BeginDesktopExit
        );

        // External close pruning cleans only vanished handles.
        let pruned = reg.prune_closed(&[201, 202]);
        assert_eq!(pruned, vec![SecondaryWindowKey::git_history(proj_a)]);

        // On QuitApp, all remaining secondary windows are drained.
        let remaining = reg.take_all_secondary();
        assert_eq!(remaining.len(), 2);
        assert!(reg.get_open_file_projects().is_empty());
    }
}
