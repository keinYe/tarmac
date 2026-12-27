//! Multi-window registry and close-lifecycle state machine (`docs/app-rust-spec.md` §10.3 & §15).
//!
//! Keeps one main session window distinct from secondary per-project windows (Project Files and
//! Read-Only Git History). Pure generic logic with no GPUI runtime requirement so lifecycle rules
//! are exhaustively unit-tested.

use std::collections::{HashMap, HashSet};

use gpui::{App, Bounds, DisplayId, Pixels, PlatformDisplay, Size, point, px, size};

use crate::files::ProjectKey;

/// Declarative sizing specification for desktop windows, clamped against the target display's
/// `visible_bounds` so secondary and main windows never overflow small or high-DPI screens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSizeSpec {
    pub preferred_w: f32,
    pub preferred_h: f32,
    pub min_w: f32,
    pub min_h: f32,
    pub max_w_ratio: f32,
    pub max_h_ratio: f32,
}

pub const MAIN_WINDOW_SPEC: WindowSizeSpec = WindowSizeSpec {
    preferred_w: 1200.0,
    preferred_h: 760.0,
    min_w: 640.0,
    min_h: 420.0,
    max_w_ratio: 0.90,
    max_h_ratio: 0.90,
};

pub const GIT_WINDOW_SPEC: WindowSizeSpec = WindowSizeSpec {
    // The commit list plus a diff area wide enough for two columns.
    preferred_w: 1280.0,
    preferred_h: 640.0,
    min_w: 640.0,
    min_h: 420.0,
    max_w_ratio: 0.82,
    max_h_ratio: 0.82,
};

pub const FILE_WINDOW_SPEC: WindowSizeSpec = WindowSizeSpec {
    preferred_w: 900.0,
    preferred_h: 620.0,
    min_w: 640.0,
    min_h: 420.0,
    max_w_ratio: 0.80,
    max_h_ratio: 0.82,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FittedWindow {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub min_width: f32,
    pub min_height: f32,
}

/// Computes centered + gently cascaded window geometry fitted inside a display's visible area.
pub fn fit_window_to_display(
    display_origin: (f32, f32),
    display_size: (f32, f32),
    spec: WindowSizeSpec,
    cascade_index: usize,
) -> FittedWindow {
    let (ox, oy) = display_origin;
    let (dw, dh) = display_size;
    if !dw.is_finite() || !dh.is_finite() || dw <= 100.0 || dh <= 100.0 {
        return FittedWindow {
            x: ox,
            y: oy,
            width: spec.preferred_w,
            height: spec.preferred_h,
            min_width: spec.min_w,
            min_height: spec.min_h,
        };
    }

    let min_width = spec.min_w.min((dw * 0.90).floor().max(320.0)).min(dw);
    let min_height = spec.min_h.min((dh * 0.90).floor().max(240.0)).min(dh);

    let max_w = (dw * spec.max_w_ratio).floor().max(min_width);
    let max_h = (dh * spec.max_h_ratio).floor().max(min_height);

    let width = spec.preferred_w.min(max_w).max(min_width).min(dw);
    let height = spec.preferred_h.min(max_h).max(min_height).min(dh);

    let base_x = ox + ((dw - width) * 0.5).max(0.0);
    let base_y = oy + ((dh - height) * 0.5).max(0.0);

    // Subtle cascade for multiple secondary windows while clamping inside the display.
    let step = (cascade_index % 6) as f32;
    let shift_x = step * 28.0;
    let shift_y = step * 24.0;
    let margin_x = if dw - width >= 16.0 { 8.0 } else { 0.0 };
    let margin_y = if dh - height >= 16.0 { 8.0 } else { 0.0 };
    let x = (base_x + shift_x).clamp(ox + margin_x, (ox + dw - width - margin_x).max(ox));
    let y = (base_y + shift_y).clamp(oy + margin_y, (oy + dh - height - margin_y).max(oy));

    FittedWindow {
        x: x.round(),
        y: y.round(),
        width: width.round(),
        height: height.round(),
        min_width: min_width.round(),
        min_height: min_height.round(),
    }
}

/// Resolves screen-adaptive `(window_bounds, min_size, display_id)` for opening a GPUI window on
/// `target_display` (falling back to `cx.primary_display()`).
pub fn fit_window_bounds(
    target_display: Option<&dyn PlatformDisplay>,
    spec: WindowSizeSpec,
    cascade_index: usize,
    cx: &App,
) -> (Bounds<Pixels>, Size<Pixels>, Option<DisplayId>) {
    let primary = if target_display.is_none() {
        cx.primary_display()
    } else {
        None
    };
    let display: Option<&dyn PlatformDisplay> = target_display.or(primary.as_deref());
    if let Some(d) = display {
        let vis = d.visible_bounds();
        let fit = fit_window_to_display(
            (vis.origin.x.as_f32(), vis.origin.y.as_f32()),
            (vis.size.width.as_f32(), vis.size.height.as_f32()),
            spec,
            cascade_index,
        );
        return (
            Bounds::new(
                point(px(fit.x), px(fit.y)),
                size(px(fit.width), px(fit.height)),
            ),
            size(px(fit.min_width), px(fit.min_height)),
            Some(d.id()),
        );
    }
    let bounds = Bounds::centered(None, size(px(spec.preferred_w), px(spec.preferred_h)), cx);
    (bounds, size(px(spec.min_w), px(spec.min_h)), None)
}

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

    pub fn secondary_count(&self) -> usize {
        self.secondary.len()
    }

    pub fn get_open_file_projects(&self) -> Vec<ProjectKey> {
        self.secondary
            .keys()
            .filter(|k| k.kind == WindowKind::Files)
            .map(|k| k.project.clone())
            .collect()
    }

    pub fn open_git_projects(&self) -> HashSet<ProjectKey> {
        self.secondary
            .keys()
            .filter(|k| k.kind == WindowKind::GitHistory)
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

    #[test]
    fn window_bounds_adapt_to_large_high_dpi_and_small_displays() {
        // A large 2560x1400 visible display keeps the preferred sizes.
        let main = fit_window_to_display((0.0, 0.0), (2560.0, 1400.0), MAIN_WINDOW_SPEC, 0);
        let git = fit_window_to_display((0.0, 0.0), (2560.0, 1400.0), GIT_WINDOW_SPEC, 0);
        let files = fit_window_to_display((0.0, 0.0), (2560.0, 1400.0), FILE_WINDOW_SPEC, 0);
        assert_eq!((main.width, main.height), (1200.0, 760.0));
        assert_eq!((git.width, git.height), (1280.0, 640.0));
        assert_eq!((files.width, files.height), (900.0, 620.0));

        // 1920x1080 @ 150% DPI scaling -> ~1280x680 visible work area: must shrink below taskbar!
        let git_hidpi = fit_window_to_display((0.0, 0.0), (1280.0, 680.0), GIT_WINDOW_SPEC, 0);
        assert!(git_hidpi.width <= 1280.0 * 0.82 + 1.0);
        assert!(git_hidpi.height <= 680.0 * 0.82 + 1.0);
        assert!(git_hidpi.y >= 0.0 && git_hidpi.y + git_hidpi.height <= 680.0);

        let files_hidpi = fit_window_to_display((0.0, 0.0), (1280.0, 680.0), FILE_WINDOW_SPEC, 1);
        assert!(files_hidpi.width <= 1280.0 * 0.80 + 1.0);
        assert!(files_hidpi.height <= 680.0 * 0.82 + 1.0);
        assert!(files_hidpi.x + files_hidpi.width <= 1280.0);
        assert!(files_hidpi.y + files_hidpi.height <= 680.0);

        // Secondary monitor with non-zero origin and tiny display still stays completely inside.
        let tiny = fit_window_to_display((1920.0, 40.0), (800.0, 500.0), GIT_WINDOW_SPEC, 3);
        assert!(tiny.x >= 1920.0 && tiny.x + tiny.width <= 2720.0);
        assert!(tiny.y >= 40.0 && tiny.y + tiny.height <= 540.0);
        assert!(tiny.min_width <= tiny.width && tiny.min_height <= tiny.height);
    }
}
