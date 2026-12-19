//! View-side state of the file browser that holds GPUI entities or only matters while the
//! windows are open: per-project editors, search boxes, scroll handles, tab menu, unsaved-changes
//! dialogs and image zoom (`docs/app-rust-spec.md` sections 15.3 to 15.6).

use std::collections::HashMap;
use std::time::Duration;

use gpui::{
    Action, AppContext, Context, Entity, FocusHandle, ScrollHandle, UniformListScrollHandle,
    Window, point, px,
};
use gpui_component::input::{EditorState, InputEvent, InputState, Position, RopeExt};
use tarmac_proto::{CreateKind, FS_EDIT_MAX_BYTES};

use super::search::{self, Ranked};
use super::{FileBrowser, IndexState, ProjectKey, TabContent, TabMode, editor};
use crate::app::TarmacAppView;

/// Up to this size an edit is compared with the disk text, so undoing all edits is clean.
const CLEAN_CHECK_MAX_BYTES: u64 = 1024 * 1024;

/// Markdown files up to this size wrap long lines in the editor.
const SOFT_WRAP_MAX_BYTES: u64 = 1024 * 1024;

/// How an image tab is scaled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImageZoom {
    Fit,
    Scale(f32),
}

/// A file operation chosen in a menu (section 15.5): `op` names it, `path` is the project
/// path, `session` the target of an insert.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, Action)]
#[action(namespace = tarmac_files, no_json)]
pub struct FileOp {
    pub op: String,
    pub path: String,
    pub session: String,
}

impl FileOp {
    pub fn boxed(op: &str, path: &str, session: &str) -> Box<dyn Action> {
        Box::new(FileOp {
            op: op.to_owned(),
            path: path.to_owned(),
            session: session.to_owned(),
        })
    }
}

/// "Open in file browser" on a path in a terminal: the session it was shown in, the path
/// relative to the session's directory, and a 1-based line and column (0 when absent).
#[derive(Clone, PartialEq, Eq, serde::Deserialize, Action)]
#[action(namespace = tarmac_files, no_json)]
pub struct OpenTerminalPath {
    pub session: String,
    pub path: String,
    pub line: u32,
    pub column: u32,
}

/// A name typed in the tree: a new file or directory in `dir`, or a rename of `rename`.
pub struct TreeEdit {
    pub key: ProjectKey,
    pub dir: String,
    pub rename: Option<String>,
    pub kind: CreateKind,
    pub input: Entity<InputState>,
    pub error: Option<String>,
}

/// Quick open (Ctrl+P): its owning project, input, ranked paths and selected row.
pub struct Palette {
    pub key: ProjectKey,
    pub input: Entity<InputState>,
    pub results: Vec<Ranked>,
    pub selected: usize,
    /// The index list the results were ranked against (its address), to re-rank when a new
    /// list arrives.
    ranked_against: usize,
}

/// The search box waits this long after the last keystroke before searching.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// A right-click menu on a tab.
#[derive(Debug, Clone, PartialEq)]
pub struct TabMenu {
    pub key: ProjectKey,
    pub path: String,
    pub x: f32,
    pub y: f32,
}

/// Questions about unsaved changes (section 15.6) and save conflicts (section 15.4).
#[derive(Debug, Clone, PartialEq)]
pub enum FilesDialog {
    /// Closing a tab with unsaved changes: save, discard or cancel.
    CloseTab { key: ProjectKey, path: String },
    /// Closing a project's file window while some of its tabs are unsaved.
    CloseProject { key: ProjectKey, paths: Vec<String> },
    /// Quitting the main window while tabs are unsaved across any project.
    Exit {
        items: Vec<(ProjectKey, String, bool)>,
    },
    /// Deleting a tree entry: to the trash, or permanently where there is none.
    Delete {
        key: ProjectKey,
        path: String,
        is_dir: bool,
        permanent: bool,
    },
}

impl FilesDialog {
    /// The project window that owns this dialog, or `None` for the main-window exit dialog.
    pub fn project_key(&self) -> Option<&ProjectKey> {
        match self {
            FilesDialog::CloseTab { key, .. }
            | FilesDialog::CloseProject { key, .. }
            | FilesDialog::Delete { key, .. } => Some(key),
            FilesDialog::Exit { .. } => None,
        }
    }
}

#[derive(Default)]
pub struct FilesUi {
    editors: HashMap<(ProjectKey, String), Entity<EditorState>>,
    pub tab_menu: Option<TabMenu>,
    pub dialog: Option<FilesDialog>,
    pub zoom: HashMap<(ProjectKey, String), ImageZoom>,
    /// Exit waits for these saves before going on to the exit confirmation.
    pub exit_after_saves: bool,
    /// Per-project tab bar scroll handles.
    pub tabs_scroll: HashMap<ProjectKey, ScrollHandle>,
    last_active: HashMap<ProjectKey, usize>,
    /// Markdown previews scroll in our own container so split mode can follow the editor.
    preview_scroll: HashMap<(ProjectKey, String), ScrollHandle>,
    synced_row: HashMap<(ProjectKey, String), usize>,
    /// The "go to line" input, while it is open in a project window.
    pub go_to: Option<(ProjectKey, Entity<InputState>)>,
    /// The tab whose conflict diff is shown instead of its editor.
    pub conflict_diff: Option<(ProjectKey, String)>,
    /// Quick open, while it is open in a project window.
    pub palette: Option<Palette>,
    /// Set when quick open closed: its input is gone, so the owning file window takes focus back.
    pub refocus_window: Option<ProjectKey>,
    /// Per-project full-text search input boxes.
    pub search_inputs: HashMap<ProjectKey, Entity<InputState>>,
    search_seq: HashMap<ProjectKey, u64>,
    /// The name being typed in the tree, if any.
    pub tree_edit: Option<TreeEdit>,
    /// The tree row last clicked (F2 and Delete act on it) per project, and per-window tree focus.
    pub tree_selected: HashMap<ProjectKey, String>,
    pub tree_focus: HashMap<ProjectKey, FocusHandle>,
    /// The last insert per project: session id and label, shown with "switch to" until closed.
    pub insert_notice: HashMap<ProjectKey, (String, String)>,
    /// Per-project Git diff view's list scroll handle and last hunk index.
    pub diff_scroll: HashMap<ProjectKey, UniformListScrollHandle>,
    pub diff_hunk: HashMap<ProjectKey, usize>,
}

impl FilesUi {
    pub fn editor(&self, key: &ProjectKey, path: &str) -> Option<&Entity<EditorState>> {
        self.editors.get(&(key.clone(), path.to_owned()))
    }

    pub fn preview_scroll(&self, key: &ProjectKey, path: &str) -> Option<&ScrollHandle> {
        self.preview_scroll.get(&(key.clone(), path.to_owned()))
    }

    pub fn tabs_scroll_for(&self, key: &ProjectKey) -> ScrollHandle {
        self.tabs_scroll.get(key).cloned().unwrap_or_default()
    }

    pub fn diff_scroll_for(&self, key: &ProjectKey) -> UniformListScrollHandle {
        self.diff_scroll.get(key).cloned().unwrap_or_default()
    }

    pub fn search_input_for(&self, key: &ProjectKey) -> Option<&Entity<InputState>> {
        self.search_inputs.get(key)
    }

    pub fn tree_focus_for(&self, key: &ProjectKey) -> Option<&FocusHandle> {
        self.tree_focus.get(key)
    }

    /// Opens "go to line" for the active editor of `key`; Enter moves the cursor there.
    pub fn open_go_to(
        &mut self,
        key: ProjectKey,
        target: Entity<EditorState>,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("行号，或 行:列"));
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.subscribe_in(
            &input,
            window,
            move |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let text = input.read(cx).value().to_string();
                    let lines = target.read(cx).text().lines_len();
                    if let Some((line, column)) = editor::parse_go_to(&text, lines) {
                        target.update(cx, |state, cx| {
                            state.set_cursor_position(Position::new(line, column), window, cx)
                        });
                    }
                    this.files_ui.go_to = None;
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.files_ui.go_to = None;
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        self.go_to = Some((key, input));
    }

    /// The editor's text of a tab, or `None` when it has no editor.
    pub fn text(&self, key: &ProjectKey, path: &str, cx: &gpui::App) -> Option<String> {
        self.editor(key, path)
            .map(|state| state.read(cx).value().to_string())
    }

    /// Makes the editors match the tabs of `key`: creates one for the active text tab, loads text
    /// read from disk into editors without unsaved changes, and drops editors of closed projects.
    pub fn sync_for(
        &mut self,
        key: &ProjectKey,
        browser: &mut FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        self.tree_focus
            .entry(key.clone())
            .or_insert_with(|| cx.focus_handle());
        self.tabs_scroll.entry(key.clone()).or_default();
        self.diff_scroll.entry(key.clone()).or_default();

        // Renamed files keep their editors (and unsaved edits) under the new path.
        for (rkey, from, to) in std::mem::take(&mut browser.renames) {
            let moved: Vec<((ProjectKey, String), (ProjectKey, String))> = self
                .editors
                .keys()
                .filter(|id| id.0 == rkey)
                .filter_map(|id| {
                    let path = super::ops::renamed(&id.1, &from, &to)?;
                    Some((id.clone(), (rkey.clone(), path)))
                })
                .collect();
            for (old, new) in moved {
                if let Some(state) = self.editors.remove(&old) {
                    self.editors.insert(new, state);
                }
            }
            if let Some(selected) = self.tree_selected.get(&rkey).cloned()
                && let Some(path) = super::ops::renamed(&selected, &from, &to)
            {
                self.tree_selected.insert(rkey, path);
            }
        }
        self.editors.retain(|(k, path), _| {
            browser
                .projects
                .get(k)
                .is_some_and(|p| p.tabs.iter().any(|t| &t.path == path))
        });
        self.zoom.retain(|(k, path), _| {
            browser
                .projects
                .get(k)
                .is_some_and(|p| p.tabs.iter().any(|t| &t.path == path))
        });
        self.preview_scroll.retain(|(k, path), _| {
            browser
                .projects
                .get(k)
                .is_some_and(|p| p.tabs.iter().any(|t| &t.path == path))
        });
        self.search_inputs
            .retain(|k, _| browser.projects.contains_key(k));
        self.tabs_scroll
            .retain(|k, _| browser.projects.contains_key(k));
        self.diff_scroll
            .retain(|k, _| browser.projects.contains_key(k));
        self.tree_focus
            .retain(|k, _| browser.projects.contains_key(k));
        self.tree_selected
            .retain(|k, _| browser.projects.contains_key(k));
        self.insert_notice
            .retain(|k, _| browser.projects.contains_key(k));

        let Some(project) = browser.projects.get(key) else {
            return;
        };
        let Some(tab) = project.active_tab() else {
            return;
        };
        if let Some(index) = project.active
            && self.last_active.get(key) != Some(&index)
        {
            if let Some(scroll) = self.tabs_scroll.get(key) {
                scroll.scroll_to_item(index);
            }
            self.last_active.insert(key.clone(), index);
        }
        let markdown_mode = super::extension(&tab.path)
            .eq_ignore_ascii_case("md")
            .then_some(tab.mode)
            .filter(|mode| matches!(mode, TabMode::Preview | TabMode::Split));
        if markdown_mode.is_some() {
            self.preview_scroll
                .entry((key.clone(), tab.path.clone()))
                .or_default();
        }
        if markdown_mode == Some(TabMode::Split) {
            self.follow_editor(key, &tab.path, cx);
        }
        let TabContent::Text {
            text,
            version,
            size,
            ..
        } = &tab.content
        else {
            return;
        };
        let path = tab.path.clone();
        let id = (key.clone(), path.clone());
        let stale = tab.flags.editor_version != *version && !tab.flags.dirty;
        match self.editors.get(&id) {
            Some(state) => {
                if stale {
                    let text = text.clone();
                    state.update(cx, |state, cx| state.set_value(text, window, cx));
                    let version = version.clone();
                    browser.editor_synced(key, &path, &version);
                }
            }
            None => {
                let language = if *size > FS_EDIT_MAX_BYTES {
                    "text"
                } else {
                    editor::language_for(&path)
                };
                let wrap = language == "markdown" && *size <= SOFT_WRAP_MAX_BYTES;
                let text = text.clone();
                let version = version.clone();
                let state = cx.new(|cx| {
                    EditorState::new(window, cx)
                        .language(language)
                        .line_number(true)
                        .searchable(true)
                        .indent_guides(true)
                        .soft_wrap(wrap)
                        .default_value(text)
                });
                let (sub_key, sub_path) = id.clone();
                cx.observe(&state, |_, _, cx| cx.notify()).detach();
                cx.subscribe_in(
                    &state,
                    window,
                    move |this, state, event: &InputEvent, _, cx| {
                        if let InputEvent::Change = event {
                            let files = &mut this.state.files;
                            if files
                                .text_size(&sub_key, &sub_path)
                                .is_some_and(|size| size <= CLEAN_CHECK_MAX_BYTES)
                            {
                                let current = state.read(cx).value().to_string();
                                files.edited(&sub_key, &sub_path, &current);
                            } else {
                                files.mark_dirty(&sub_key, &sub_path);
                            }
                            cx.notify();
                        }
                    },
                )
                .detach();
                self.editors.insert(id, state);
                browser.editor_synced(key, &path, &version);
            }
        }
        self.apply_cursor_target_for(key, browser, window, cx);
    }

    /// Moves the editor of `key` to a search/terminal-link match once the file is loaded.
    fn apply_cursor_target_for(
        &mut self,
        key: &ProjectKey,
        browser: &mut FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let Some(target) = browser.cursor_target.clone().filter(|t| &t.key == key) else {
            return;
        };
        let loaded = browser
            .projects
            .get(&target.key)
            .and_then(|p| p.tabs.iter().find(|t| t.path == target.path))
            .is_some_and(|t| {
                matches!(&t.content, TabContent::Text { version, .. } if *version == t.flags.editor_version)
            });
        if !loaded {
            return;
        }
        let Some(state) = self.editors.get(&(target.key.clone(), target.path.clone())) else {
            return;
        };
        browser.cursor_target = None;
        state.update(cx, |state, cx| {
            let row = (target.line.max(1) - 1) as usize;
            let start = state.text().line_start_offset(row) + target.column as usize;
            let end = (start + target.len as usize).min(state.text().len());
            let position = state.text().offset_to_position(start.min(end));
            state.set_cursor_position(position, window, cx);
            state.set_selected_range(start.min(end)..end, cx);
        });
    }

    /// Ensures the search box exists for `key` and shows its query.
    pub fn sync_search_input_for(
        &mut self,
        key: &ProjectKey,
        browser: &FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        if self.search_inputs.contains_key(key) {
            return;
        }
        let initial = browser
            .searches
            .get(key)
            .map(|s| s.query.clone())
            .unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("在项目中搜索"));
        if !initial.is_empty() {
            input.update(cx, |input, cx| input.set_value(initial, window, cx));
        }
        let sub_key = key.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    let immediate = matches!(event, InputEvent::PressEnter { .. });
                    this.files_ui
                        .schedule_search(sub_key.clone(), immediate, window, cx);
                }
            },
        )
        .detach();
        self.search_inputs.insert(key.clone(), input);
    }

    /// Runs the search for `key`'s box text after a short pause (or now, on Enter).
    pub fn schedule_search(
        &mut self,
        key: ProjectKey,
        immediate: bool,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let entry = self.search_seq.entry(key.clone()).or_insert(0);
        *entry += 1;
        let seq = *entry;
        cx.spawn_in(window, async move |this, cx| {
            if !immediate {
                cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            }
            let _ = this.update(cx, |this, cx| {
                if this.files_ui.search_seq.get(&key) != Some(&seq) {
                    return;
                }
                this.state.files.showing = Some(key);
                this.files_run_search(None, None, cx);
            });
        })
        .detach();
    }

    /// The search box's text for `key`.
    pub fn search_query_for(&self, key: &ProjectKey, cx: &gpui::App) -> String {
        self.search_inputs
            .get(key)
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    /// Starts typing a name in the tree: a new entry in `dir`, or a rename of `rename`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_tree_edit(
        &mut self,
        key: ProjectKey,
        dir: String,
        rename: Option<String>,
        kind: CreateKind,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let current = rename
            .as_deref()
            .map(|path| path.rsplit('/').next().unwrap_or(path).to_owned());
        let placeholder = match (&rename, kind) {
            (Some(_), _) => "新名称",
            (None, CreateKind::File) => "文件名",
            (None, CreateKind::Dir) => "文件夹名",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        input.update(cx, |input, cx| {
            if let Some(name) = &current {
                input.set_value(name.clone(), window, cx);
            }
            input.focus(window, cx);
        });
        cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.files_commit_tree_edit(window, cx),
                InputEvent::Blur => {
                    this.files_ui.tree_edit = None;
                    cx.notify();
                }
                _ => {}
            },
        )
        .detach();
        self.tree_edit = Some(TreeEdit {
            key,
            dir,
            rename,
            kind,
            input,
            error: None,
        });
    }

    /// Opens quick open on `key`.
    pub fn open_palette(
        &mut self,
        key: ProjectKey,
        browser: &FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("按文件名查找，字符可以不连续"));
        input.update(cx, |input, cx| input.focus(window, cx));
        let sub_key = key.clone();
        cx.subscribe_in(
            &input,
            window,
            move |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    this.state.files.showing = Some(sub_key.clone());
                    this.files_rank_palette(cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.state.files.showing = Some(sub_key.clone());
                    this.files_palette_open_selected(cx);
                }
                _ => {}
            },
        )
        .detach();
        self.palette = Some(Palette {
            key,
            input,
            results: Vec::new(),
            selected: 0,
            ranked_against: 0,
        });
        self.rank_palette(browser, cx);
    }

    /// Ranks the index against the palette's text.
    pub fn rank_palette(&mut self, browser: &FileBrowser, cx: &gpui::App) {
        let Some(palette) = &mut self.palette else {
            return;
        };
        let key = &palette.key;
        let query = palette.input.read(cx).value().to_string();
        let paths = match browser.index.get(key) {
            Some(IndexState::Ready { paths, .. }) => paths.clone(),
            _ => Default::default(),
        };
        let recent = browser.recent.get(key).cloned().unwrap_or_default();
        palette.results = search::rank(&query, &paths, &recent);
        palette.selected = 0;
        palette.ranked_against = std::sync::Arc::as_ptr(&paths) as usize;
    }

    /// The palette for `key` was ranked against an older file list than the one at hand.
    pub fn palette_stale_for(&self, key: &ProjectKey, browser: &FileBrowser) -> bool {
        let Some(palette) = self.palette.as_ref().filter(|p| &p.key == key) else {
            return false;
        };
        match browser.index.get(key) {
            Some(IndexState::Ready { paths, .. }) => {
                palette.ranked_against != std::sync::Arc::as_ptr(paths) as usize
            }
            _ => false,
        }
    }

    /// Split mode: the preview scrolls to the same share of the document as the editor.
    fn follow_editor(&mut self, key: &ProjectKey, path: &str, cx: &mut Context<TarmacAppView>) {
        let id = (key.clone(), path.to_owned());
        let (Some(state), Some(handle)) = (self.editors.get(&id), self.preview_scroll.get(&id))
        else {
            return;
        };
        let state = state.read(cx);
        let Some(rows) = state.visible_row_range() else {
            return;
        };
        if self.synced_row.get(&id) == Some(&rows.start) {
            return;
        }
        let total = state.text().lines_len();
        let scrollable = total.saturating_sub(rows.len()).max(1);
        let share = (rows.start as f32 / scrollable as f32).clamp(0.0, 1.0);
        let max = handle.max_offset().y;
        handle.set_offset(point(px(0.0), -(max * share)));
        self.synced_row.insert(id, rows.start);
    }
}
