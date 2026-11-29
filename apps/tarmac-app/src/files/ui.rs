//! View-side state of the file browser that holds GPUI entities or only matters while the
//! window is open: the editors of the open tabs, the tab menu, the unsaved-changes dialogs
//! and image zoom (docs/app-rust-spec.md sections 15.3 to 15.6).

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

/// Quick open (Ctrl+P): its input, the ranked paths and the selected row.
pub struct Palette {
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
    pub path: String,
    pub x: f32,
    pub y: f32,
}

/// Questions about unsaved changes (section 15.6) and save conflicts (section 15.4).
#[derive(Debug, Clone, PartialEq)]
pub enum FilesDialog {
    /// Closing a tab with unsaved changes: save, discard or cancel.
    CloseTab { key: ProjectKey, path: String },
    /// Closing a project's file browser while some of its tabs are unsaved.
    CloseProject { key: ProjectKey, paths: Vec<String> },
    /// Quitting while tabs are unsaved; each can be ticked to be saved.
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

#[derive(Default)]
pub struct FilesUi {
    editors: HashMap<(ProjectKey, String), Entity<EditorState>>,
    pub tab_menu: Option<TabMenu>,
    pub dialog: Option<FilesDialog>,
    pub zoom: HashMap<(ProjectKey, String), ImageZoom>,
    /// Exit waits for these saves before going on to the exit confirmation.
    pub exit_after_saves: bool,
    /// The tab bar scrolls to the active tab when it changes.
    pub tabs_scroll: ScrollHandle,
    last_active: Option<(ProjectKey, usize)>,
    /// Markdown previews scroll in our own container so split mode can follow the editor.
    preview_scroll: HashMap<(ProjectKey, String), ScrollHandle>,
    synced_row: HashMap<(ProjectKey, String), usize>,
    /// The "go to line" input, while it is open.
    pub go_to: Option<Entity<InputState>>,
    /// The tab whose conflict diff is shown instead of its editor.
    pub conflict_diff: Option<(ProjectKey, String)>,
    /// Quick open, while it is open.
    pub palette: Option<Palette>,
    /// Set when quick open closed: its input is gone, so the root takes focus back.
    pub refocus_root: bool,
    /// The full-text search box and the project its text belongs to.
    pub search_input: Option<Entity<InputState>>,
    search_input_for: Option<ProjectKey>,
    search_seq: u64,
    /// The name being typed in the tree, if any.
    pub tree_edit: Option<TreeEdit>,
    /// The tree row last clicked (F2 and Delete act on it) and the tree's focus.
    pub tree_selected: Option<String>,
    pub tree_focus: Option<FocusHandle>,
    /// The last insert: session id and label, shown with "switch to" until closed.
    pub insert_notice: Option<(String, String)>,
    /// The Git diff view's list and the hunk last moved to.
    pub diff_scroll: UniformListScrollHandle,
    pub diff_hunk: usize,
}

impl FilesUi {
    pub fn editor(&self, key: &ProjectKey, path: &str) -> Option<&Entity<EditorState>> {
        self.editors.get(&(key.clone(), path.to_owned()))
    }

    pub fn preview_scroll(&self, key: &ProjectKey, path: &str) -> Option<&ScrollHandle> {
        self.preview_scroll.get(&(key.clone(), path.to_owned()))
    }

    /// Opens "go to line" for the active editor; Enter moves the cursor there.
    pub fn open_go_to(
        &mut self,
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
        self.go_to = Some(input);
    }

    /// The editor's text of a tab, or `None` when it has no editor.
    pub fn text(&self, key: &ProjectKey, path: &str, cx: &gpui::App) -> Option<String> {
        self.editor(key, path)
            .map(|state| state.read(cx).value().to_string())
    }

    /// Makes the editors match the tabs: creates one for the active text tab of the showing
    /// project, loads text read from disk into editors without unsaved changes, and drops
    /// the editors of closed tabs.
    pub fn sync(
        &mut self,
        browser: &mut FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        if self.tree_focus.is_none() {
            self.tree_focus = Some(cx.focus_handle());
        }
        // Renamed files keep their editors (and unsaved edits) under the new path.
        for (key, from, to) in std::mem::take(&mut browser.renames) {
            let moved: Vec<((ProjectKey, String), (ProjectKey, String))> = self
                .editors
                .keys()
                .filter(|id| id.0 == key)
                .filter_map(|id| {
                    let path = super::ops::renamed(&id.1, &from, &to)?;
                    Some((id.clone(), (key.clone(), path)))
                })
                .collect();
            for (old, new) in moved {
                if let Some(state) = self.editors.remove(&old) {
                    self.editors.insert(new, state);
                }
            }
            if let Some(selected) = &self.tree_selected
                && let Some(path) = super::ops::renamed(selected, &from, &to)
            {
                self.tree_selected = Some(path);
            }
        }
        self.editors.retain(|(key, path), _| {
            browser
                .projects
                .get(key)
                .is_some_and(|p| p.tabs.iter().any(|t| &t.path == path))
        });
        self.zoom.retain(|(key, path), _| {
            browser
                .projects
                .get(key)
                .is_some_and(|p| p.tabs.iter().any(|t| &t.path == path))
        });
        self.preview_scroll.retain(|(key, path), _| {
            browser
                .projects
                .get(key)
                .is_some_and(|p| p.tabs.iter().any(|t| &t.path == path))
        });
        let Some(project) = browser.showing_view() else {
            return;
        };
        let key = project.key.clone();
        let Some(tab) = project.active_tab() else {
            return;
        };
        if let Some(index) = project.active
            && self.last_active != Some((key.clone(), index))
        {
            self.tabs_scroll.scroll_to_item(index);
            self.last_active = Some((key.clone(), index));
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
            self.follow_editor(&key, &tab.path, cx);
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
                    browser.editor_synced(&key, &path, &version);
                }
            }
            None => {
                // Highlighting is off for files above the editing limit (section 15.3).
                let language = if *size > FS_EDIT_MAX_BYTES {
                    "text"
                } else {
                    editor::language_for(&path)
                };
                // Wrapping lays out every line; only Markdown prose of moderate size wraps.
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
                // Cursor moves and scrolling redraw the status bar and the split preview.
                cx.observe(&state, |_, _, cx| cx.notify()).detach();
                cx.subscribe_in(
                    &state,
                    window,
                    move |this, state, event: &InputEvent, _, cx| {
                        if let InputEvent::Change = event {
                            let files = &mut this.state.files;
                            // Comparing on every keystroke is only cheap for moderate files.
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
                browser.editor_synced(&key, &path, &version);
            }
        }
        self.apply_cursor_target(browser, window, cx);
    }

    /// Moves the editor to a search match once the file is loaded into it.
    fn apply_cursor_target(
        &mut self,
        browser: &mut FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let Some(target) = browser.cursor_target.clone() else {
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

    /// Makes sure the search box exists and shows the showing project's query.
    pub fn sync_search_input(
        &mut self,
        browser: &FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let Some(key) = browser.showing.clone() else {
            return;
        };
        let input = match &self.search_input {
            Some(input) => input.clone(),
            None => {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("在项目中搜索"));
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                        let immediate = matches!(event, InputEvent::PressEnter { .. });
                        this.files_ui.schedule_search(immediate, window, cx);
                    }
                })
                .detach();
                self.search_input = Some(input.clone());
                input
            }
        };
        if self.search_input_for.as_ref() != Some(&key) {
            let query = browser
                .searches
                .get(&key)
                .map(|s| s.query.clone())
                .unwrap_or_default();
            input.update(cx, |input, cx| input.set_value(query, window, cx));
            self.search_input_for = Some(key);
        }
    }

    /// Runs the search for the box's text after a short pause (or now, on Enter).
    pub fn schedule_search(
        &mut self,
        immediate: bool,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        self.search_seq += 1;
        let seq = self.search_seq;
        cx.spawn_in(window, async move |this, cx| {
            if !immediate {
                cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            }
            let _ = this.update(cx, |this, cx| {
                if this.files_ui.search_seq != seq {
                    return;
                }
                this.files_run_search(None, None, cx);
            });
        })
        .detach();
    }

    /// The search box's text.
    pub fn search_query(&self, cx: &gpui::App) -> String {
        self.search_input
            .as_ref()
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

    /// Opens quick open on the showing project.
    pub fn open_palette(
        &mut self,
        browser: &FileBrowser,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("按文件名查找，字符可以不连续"));
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    this.files_rank_palette(cx);
                }
                InputEvent::PressEnter { .. } => this.files_palette_open_selected(cx),
                _ => {}
            },
        )
        .detach();
        self.palette = Some(Palette {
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
        let Some(key) = browser.showing.as_ref() else {
            return;
        };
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

    /// The palette was ranked against an older file list than the one at hand.
    pub fn palette_stale(&self, browser: &FileBrowser) -> bool {
        let (Some(palette), Some(key)) = (&self.palette, browser.showing.as_ref()) else {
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
