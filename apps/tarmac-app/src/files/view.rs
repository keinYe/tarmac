//! Renders the showing project's file browser in the center column (docs/app-rust-spec.md
//! section 15): the explorer, the tab bar, the toolbar and notices, the content of the active
//! tab (editor, Markdown preview, image, file card) and the status bar.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, IntoElement, MouseButton, MouseDownEvent, ObjectFit, SharedString, Window,
    div, img, prelude::*, px, svg, uniform_list,
};
use gpui_component::input::Editor;
use gpui_component::text::TextView;
use tarmac_proto::{FS_EDIT_MAX_BYTES, GitFileStatus};

use super::diff::{self, LineKind};
use super::ui::{FileOp, FilesUi, ImageZoom};
use super::{
    Asset, DiffState, DiskCopy, FileBrowser, ProjectKey, ProjectView, SideView, Tab, TabContent,
    TabMode, TreeRow, preview, tree_rows,
};
use crate::app::TarmacAppView;
use crate::sidebar::icons;
use crate::state::AppState;
use crate::theme::{self, ThemePalette, with_alpha};

const EXPLORER_WIDTH: f32 = 248.0;
const ROW_HEIGHT: f32 = 26.0;

pub fn render_for(
    key: &ProjectKey,
    state: &AppState,
    ui: &FilesUi,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let browser: &FileBrowser = &state.files;
    let Some(project) = browser.project_view(key) else {
        return div().flex_1().bg(palette.win_bg).into_any_element();
    };
    let targets = super::ops::targets(&state.sessions, &project.key.host, |id| {
        state.panes.get(id).is_some_and(|pane| pane.yielded)
    });
    let body = div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(render_explorer(project, browser, ui, &palette, cx))
        .child(render_main(project, browser, ui, &targets, &palette, cx));
    let status = render_status(project, ui, &palette, cx);
    let close_key = project.key.clone();
    let notice = ui
        .insert_notice
        .get(&project.key)
        .cloned()
        .map(|(session, label)| {
            let name = label.split(" · ").next().unwrap_or(&label).to_owned();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(12.0))
                .py(px(5.0))
                .flex_shrink_0()
                .bg(palette.sys_blue_soft)
                .border_t_1()
                .border_color(palette.hairline)
                .text_size(px(12.0))
                .text_color(palette.text_primary)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(format!("已插入到 {label}，没有发送回车")),
                )
                .child(
                    small_button("insert-switch", format!("切到 {name}"), &palette).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.files_switch_to(session.clone(), cx)
                        }),
                    ),
                )
                .child(
                    small_button("insert-close", "×", &palette).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.files_ui.insert_notice.remove(&close_key);
                            cx.notify();
                        },
                    )),
                )
        });
    div()
        .id("file-browser")
        .key_context("FileBrowser")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(palette.win_bg)
        .text_color(palette.text_primary)
        .child(body)
        .when_some(notice, |el, notice| el.child(notice))
        .child(status)
        .into_any_element()
}

fn icon(path: &'static str, color: gpui::Hsla) -> impl IntoElement {
    svg()
        .path(path)
        .size(px(14.0))
        .flex_shrink_0()
        .text_color(color)
}

fn small_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    palette: &ThemePalette,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = palette.fill_hover;
    let hover_fg = palette.text_primary;
    div()
        .id(id)
        .px(px(6.0))
        .py(px(2.5))
        .rounded(px(6.0))
        .cursor_pointer()
        .text_size(px(11.5))
        .text_color(palette.text_secondary)
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .child(label.into())
}

fn render_explorer(
    project: &ProjectView,
    browser: &FileBrowser,
    ui: &FilesUi,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    if project.tree_collapsed {
        let key = project.key.clone();
        return div()
            .w(px(36.0))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(8.0))
            .bg(palette.sidebar_bg)
            .border_r_1()
            .border_color(palette.hairline)
            .child(
                small_button("tree-expand", "▸", palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.state.files.showing = Some(key.clone());
                        this.files_toggle_tree(cx);
                    },
                )),
            )
            .into_any_element();
    }
    let key_collapse = project.key.clone();
    let key_hide = project.key.clone();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(36.0))
        .flex_shrink_0()
        .px(px(10.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child("资源管理器"),
        )
        .child(
            small_button("tree-collapse-all", "⊟", palette).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.state.files.showing = Some(key_collapse.clone());
                    this.files_collapse_all(cx);
                },
            )),
        )
        .child(
            small_button("tree-hide", "◂", palette).on_click(cx.listener(move |this, _, _, cx| {
                this.state.files.showing = Some(key_hide.clone());
                this.files_toggle_tree(cx);
            })),
        );

    let mut column = div()
        .w(px(EXPLORER_WIDTH))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .min_h_0()
        .bg(palette.sidebar_bg)
        .border_r_1()
        .border_color(palette.hairline)
        .child(header);
    if let Some(error) = &project.error {
        column = column.child(
            div()
                .mx(px(10.0))
                .mb(px(6.0))
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(7.0))
                .bg(palette.sys_red_soft)
                .text_size(px(11.5))
                .text_color(palette.sys_red)
                .child(error.clone()),
        );
    }
    column = column.child(side_tabs(project, palette, cx));
    let body = match project.side_view {
        SideView::Changes if project.git_available => changes_view(project, palette, cx),
        SideView::Search => search_view(project, browser, ui, palette, cx),
        _ => tree_view(project, ui, palette, cx),
    };
    column.child(body).into_any_element()
}

fn side_tabs(
    project: &ProjectView,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> impl IntoElement {
    let shown = match project.side_view {
        SideView::Changes if !project.git_available => SideView::Files,
        view => view,
    };
    let hover_fg = palette.text_primary;
    let tab = |id: &'static str, label: String, view: SideView| {
        let selected = shown == view;
        let key = project.key.clone();
        div()
            .id(id)
            .px(px(10.0))
            .py(px(5.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .font_weight(if selected {
                gpui::FontWeight::SEMIBOLD
            } else {
                gpui::FontWeight::MEDIUM
            })
            .text_color(if selected {
                palette.text_primary
            } else {
                palette.text_tertiary
            })
            .border_b_2()
            .border_color(if selected {
                palette.sys_blue
            } else {
                gpui::transparent_black()
            })
            .hover(move |s| s.text_color(hover_fg))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.state.files.showing = Some(key.clone());
                this.files_set_side_view(view, window, cx);
            }))
            .child(label)
    };
    let changed = project.git.len();
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .px(px(6.0))
        .border_b_1()
        .border_color(palette.hairline)
        .child(tab("side-files", "文件".to_owned(), SideView::Files))
        .when(project.git_available, |el| {
            el.child(tab(
                "side-changes",
                if changed > 0 {
                    format!("变更 {changed}")
                } else {
                    "变更".to_owned()
                },
                SideView::Changes,
            ))
        })
        .child(tab("side-search", "搜索".to_owned(), SideView::Search))
}

/// A row of the tree view: an entry or note, or the input of a name being typed.
enum ViewRow {
    Tree(TreeRow),
    Edit(usize),
    EditError(usize, String),
}

fn tree_view(
    project: &ProjectView,
    ui: &FilesUi,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut rows: Vec<ViewRow> = tree_rows(project).into_iter().map(ViewRow::Tree).collect();
    let edit = ui.tree_edit.as_ref().filter(|edit| edit.key == project.key);
    if let Some(edit) = edit {
        let found = rows.iter().position(|row| match (row, &edit.rename) {
            (ViewRow::Tree(TreeRow::Entry { path, .. }), Some(renamed)) => path == renamed,
            (ViewRow::Tree(TreeRow::Entry { path, .. }), None) => *path == edit.dir,
            _ => false,
        });
        let depth_at = |at: usize| match &rows[at] {
            ViewRow::Tree(TreeRow::Entry { depth, .. }) => *depth,
            _ => 0,
        };
        let at = match (&edit.rename, found) {
            (Some(_), Some(at)) => {
                let depth = depth_at(at);
                rows[at] = ViewRow::Edit(depth);
                Some((at, depth))
            }
            (None, Some(at)) => {
                let depth = depth_at(at) + 1;
                rows.insert(at + 1, ViewRow::Edit(depth));
                Some((at + 1, depth))
            }
            (None, None) if edit.dir.is_empty() => {
                rows.insert(0, ViewRow::Edit(0));
                Some((0, 0))
            }
            _ => None,
        };
        if let (Some((at, depth)), Some(error)) = (at, &edit.error) {
            rows.insert(at + 1, ViewRow::EditError(depth, error.clone()));
        }
    }
    let rows = Rc::new(rows);
    let active_path = project.active_tab().map(|tab| tab.path.clone());
    let selected = ui.tree_selected.get(&project.key).cloned();
    let input = edit.map(|edit| edit.input.clone());
    let focus = ui.tree_focus_for(&project.key).cloned();
    let view = cx.entity();
    let row_key = project.key.clone();
    let pal = *palette;
    let list = uniform_list(
        "file-tree",
        rows.len(),
        move |range: Range<usize>, _window, _cx| {
            range
                .map(|index| match &rows[index] {
                    ViewRow::Tree(row) => tree_row(
                        &row_key,
                        row,
                        index,
                        active_path.as_deref(),
                        selected.as_deref(),
                        focus.as_ref(),
                        &pal,
                        &view,
                    ),
                    ViewRow::Edit(depth) => div()
                        .h(px(ROW_HEIGHT))
                        .w_full()
                        .flex()
                        .items_center()
                        .pl(px(6.0 + *depth as f32 * 14.0 + 17.0))
                        .pr(px(6.0))
                        .when_some(input.as_ref(), |el, input| {
                            el.child(
                                div()
                                    .flex_1()
                                    .child(gpui_component::input::Input::new(input)),
                            )
                        })
                        .into_any_element(),
                    ViewRow::EditError(depth, error) => div()
                        .h(px(ROW_HEIGHT))
                        .flex()
                        .items_center()
                        .pl(px(6.0 + *depth as f32 * 14.0 + 17.0))
                        .text_size(px(11.5))
                        .text_color(pal.sys_red)
                        .child(error.clone())
                        .into_any_element(),
                })
                .collect::<Vec<_>>()
        },
    )
    .flex_1()
    .px(px(6.0))
    .pb(px(12.0));
    let menu_key = project.key.clone();
    let list = div()
        .id("file-tree-area")
        .key_context("FileTree")
        .when_some(ui.tree_focus_for(&project.key), |el, focus| {
            el.track_focus(focus)
        })
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                this.state.files.showing = Some(menu_key.clone());
                this.files_tree_menu(None, true, event.position, window, cx);
            }),
        )
        .child(list);
    let q_key = project.key.clone();
    let hover_border = palette.hairline_strong;
    let quick_open = div()
        .id("quick-open-box")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .mx(px(10.0))
        .my(px(8.0))
        .px(px(9.0))
        .py(px(5.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(palette.hairline)
        .bg(palette.surface_1)
        .cursor_pointer()
        .text_size(px(12.0))
        .text_color(palette.text_tertiary)
        .hover(move |s| s.border_color(hover_border))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.state.files.showing = Some(q_key.clone());
            this.files_quick_open(window, cx);
        }))
        .child(div().flex_1().child("搜索文件名…"))
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(10.5))
                .child("Ctrl+P"),
        );
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(quick_open)
        .child(list)
        .into_any_element()
}

fn changes_view(
    project: &ProjectView,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut files: Vec<(String, GitFileStatus)> = project
        .git
        .iter()
        .map(|(path, status)| (path.clone(), *status))
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    if files.is_empty() {
        return div()
            .p(px(16.0))
            .text_size(px(12.5))
            .text_color(palette.text_tertiary)
            .child("和 HEAD 相比没有改动。")
            .into_any_element();
    }
    let active = project.active_tab().map(|t| t.path.clone());
    let files = Rc::new(files);
    let view = cx.entity();
    let proj_key = project.key.clone();
    let pal = *palette;
    uniform_list("changes", files.len(), move |range: Range<usize>, _, _| {
        range
            .map(|index| {
                let (path, status) = &files[index];
                let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
                let open = path.clone();
                let selected = active.as_deref() == Some(path.as_str());
                let view = view.clone();
                let key = proj_key.clone();
                let hover_bg = pal.fill_hover;
                div()
                    .id(("change-row", index))
                    .h(px(ROW_HEIGHT))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(pal.sys_blue_soft))
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| {
                            this.state.files.showing = Some(key.clone());
                            this.files_open_diff(&open, cx);
                        });
                    })
                    .child(icon(icons::FILE, pal.text_tertiary))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.5))
                            .text_color(git_color(*status, &pal))
                            .child(name.to_owned()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(11.0))
                            .text_color(pal.text_tertiary)
                            .child(dir.to_owned()),
                    )
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.0))
                            .text_color(git_color(*status, &pal))
                            .child(git_letter(*status)),
                    )
            })
            .collect::<Vec<_>>()
    })
    .flex_1()
    .px(px(6.0))
    .py(px(6.0))
    .into_any_element()
}

/// A row of the search results: a file header or one hit.
enum SearchRow {
    File { path: String, count: usize },
    Hit(usize),
}

fn toggle(
    id: &'static str,
    label: &'static str,
    on: bool,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let hover_fg = palette.text_primary;
    div()
        .id(id)
        .px(px(5.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .font_family(theme::FONT_MONO)
        .text_size(px(11.5))
        .text_color(if on {
            palette.sys_blue
        } else {
            palette.text_tertiary
        })
        .when(on, |el| el.bg(palette.sys_blue_soft))
        .hover(move |s| s.text_color(hover_fg))
        .on_click(on_click)
        .child(label)
}

/// The search summary line: color and text.
fn search_status(
    search: &super::SearchState,
    palette: &ThemePalette,
) -> Option<(gpui::Hsla, String)> {
    if search.query.is_empty() {
        return None;
    }
    Some(match (&search.error, search.done) {
        (Some(_), _) if search.regex => (
            palette.sys_red,
            "正则表达式不完整或有误，补全后会自动搜索".to_owned(),
        ),
        (Some(error), _) => (palette.sys_red, format!("搜索失败：{error}")),
        (None, false) => (
            palette.text_tertiary,
            format!("正在搜索…已找到 {} 处", search.hits.len()),
        ),
        (None, true) if search.hits.is_empty() => (palette.text_tertiary, "没有找到".to_owned()),
        (None, true) => {
            let files = search
                .hits
                .iter()
                .map(|h| h.path.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            if search.truncated {
                (
                    palette.sys_orange,
                    format!(
                        "只显示前 {} 处（{files} 个文件），请缩小范围",
                        search.hits.len()
                    ),
                )
            } else {
                (
                    palette.text_tertiary,
                    format!("{files} 个文件中共 {} 处", search.hits.len()),
                )
            }
        }
    })
}

fn search_view(
    project: &ProjectView,
    browser: &FileBrowser,
    ui: &FilesUi,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let search = browser.searches.get(&project.key);
    let regex = search.is_some_and(|s| s.regex);
    let case = search.is_some_and(|s| s.case_sensitive);
    let key_case = project.key.clone();
    let key_regex = project.key.clone();
    let input_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .mx(px(10.0))
        .my(px(8.0))
        .when_some(ui.search_input_for(&project.key), |el, input| {
            el.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(gpui_component::input::Input::new(input)),
            )
        })
        .child(toggle(
            "search-case",
            "Aa",
            case,
            palette,
            cx.listener(move |this, _, _, cx| {
                this.state.files.showing = Some(key_case.clone());
                this.files_run_search(None, Some(!case), cx);
            }),
        ))
        .child(toggle(
            "search-regex",
            ".*",
            regex,
            palette,
            cx.listener(move |this, _, _, cx| {
                this.state.files.showing = Some(key_regex.clone());
                this.files_run_search(Some(!regex), None, cx);
            }),
        ));
    let status = search.and_then(|s| search_status(s, palette));
    let column = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(input_row)
        .when_some(status, |el, (color, text)| {
            el.child(
                div()
                    .px(px(12.0))
                    .pb(px(6.0))
                    .text_size(px(11.5))
                    .text_color(color)
                    .child(text),
            )
        });
    let Some(search) = search.filter(|s| !s.hits.is_empty()) else {
        return column.into_any_element();
    };
    let hits = Rc::new(search.hits.clone());
    let mut rows = Vec::new();
    let mut index = 0;
    while index < hits.len() {
        let path = hits[index].path.clone();
        let start = index;
        while index < hits.len() && hits[index].path == path {
            index += 1;
        }
        rows.push(SearchRow::File {
            path,
            count: index - start,
        });
        rows.extend((start..index).map(SearchRow::Hit));
    }
    let rows = Rc::new(rows);
    let view = cx.entity();
    let proj_key = project.key.clone();
    let pal = *palette;
    let list = uniform_list(
        "search-results",
        rows.len(),
        move |range: Range<usize>, _, _| {
            range
                .map(|row| match &rows[row] {
                    SearchRow::File { path, count } => search_file_row(row, path, *count, &pal),
                    SearchRow::Hit(at) => search_hit_row(&proj_key, row, &hits[*at], &pal, &view),
                })
                .collect::<Vec<_>>()
        },
    )
    .flex_1()
    .px(px(4.0))
    .pb(px(10.0));
    column.child(list).into_any_element()
}

fn search_file_row(
    row: usize,
    path: &str,
    count: usize,
    palette: &ThemePalette,
) -> gpui::Stateful<gpui::Div> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    div()
        .id(("search-row", row))
        .h(px(ROW_HEIGHT - 2.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(6.0))
        .child(icon(icons::FILE, palette.text_tertiary))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(palette.text_primary)
                .child(name.to_owned()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .child(dir.to_owned()),
        )
        .child(
            div()
                .px(px(5.0))
                .rounded(px(8.0))
                .bg(palette.pill_bg)
                .text_size(px(10.5))
                .text_color(palette.text_secondary)
                .child(count.to_string()),
        )
}

/// The text of a hit split around the match; the part before is shortened from the left.
fn hit_parts(hit: &tarmac_proto::SearchHit) -> (String, String, String) {
    let start = (hit.col.max(1) - 1) as usize;
    let end = (start + hit.len as usize).min(hit.text.len());
    let (before, matched, after) = match (
        hit.text.get(..start),
        hit.text.get(start..end),
        hit.text.get(end..),
    ) {
        (Some(b), Some(m), Some(a)) => (b, m, a),
        _ => (hit.text.as_str(), "", ""),
    };
    let before = before.trim_start();
    let before = if before.chars().count() > 24 {
        let tail: Vec<char> = before.chars().rev().take(24).collect();
        format!("…{}", tail.into_iter().rev().collect::<String>())
    } else {
        before.to_owned()
    };
    (before, matched.to_owned(), after.to_owned())
}

fn search_hit_row(
    key: &ProjectKey,
    row: usize,
    hit: &tarmac_proto::SearchHit,
    palette: &ThemePalette,
    view: &gpui::Entity<TarmacAppView>,
) -> gpui::Stateful<gpui::Div> {
    let (before, matched, after) = hit_parts(hit);
    let path = hit.path.clone();
    let (line, column, len) = (hit.line, hit.col.max(1) - 1, hit.len);
    let view = view.clone();
    let key = key.clone();
    let hover_bg = palette.fill_hover;
    div()
        .id(("search-row", row))
        .h(px(ROW_HEIGHT - 2.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .pl(px(26.0))
        .pr(px(6.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_, _, cx| {
            view.update(cx, |this, cx| {
                this.state.files.showing = Some(key.clone());
                this.files_open_hit(&path, line, column, len, cx);
            });
        })
        .child(
            div()
                .flex_shrink_0()
                .font_family(theme::FONT_MONO)
                .text_size(px(10.5))
                .text_color(palette.text_tertiary)
                .child(hit.line.to_string()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(before)
                .child(
                    div()
                        .bg(palette.sys_orange_soft)
                        .text_color(palette.text_primary)
                        .child(matched),
                )
                .child(after),
        )
}

fn git_color(status: GitFileStatus, palette: &ThemePalette) -> gpui::Hsla {
    match status {
        GitFileStatus::M => palette.sys_orange,
        GitFileStatus::U => palette.sys_green,
        GitFileStatus::D => palette.sys_red,
    }
}

fn git_letter(status: GitFileStatus) -> &'static str {
    match status {
        GitFileStatus::M => "M",
        GitFileStatus::U => "U",
        GitFileStatus::D => "D",
    }
}

#[allow(clippy::too_many_arguments)]
fn tree_row(
    key: &ProjectKey,
    row: &TreeRow,
    index: usize,
    active: Option<&str>,
    picked: Option<&str>,
    focus: Option<&gpui::FocusHandle>,
    palette: &ThemePalette,
    view: &gpui::Entity<TarmacAppView>,
) -> AnyElement {
    match row {
        TreeRow::Note { depth, text } => div()
            .h(px(ROW_HEIGHT))
            .flex()
            .items_center()
            .pl(px(26.0 + *depth as f32 * 14.0))
            .text_size(px(12.0))
            .text_color(palette.text_tertiary)
            .child(text.clone())
            .into_any_element(),
        TreeRow::Entry {
            depth,
            path,
            name,
            is_dir,
            expanded,
            ignored,
            outside,
            git,
            has_changes,
        } => {
            let selected = active == Some(path.as_str());
            let picked = picked == Some(path.as_str()) && !selected;
            let name_color = match git {
                Some(status) => git_color(*status, palette),
                None if selected => palette.text_primary,
                None => palette.text_secondary,
            };
            let click_path = path.clone();
            let menu_path = path.clone();
            let is_dir = *is_dir;
            let view = view.clone();
            let menu_view = view.clone();
            let click_key = key.clone();
            let menu_key = key.clone();
            let focus = focus.cloned();
            let hover_bg = palette.fill_hover;
            div()
                .id(("tree-row", index))
                .h(px(ROW_HEIGHT))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .pl(px(6.0 + *depth as f32 * 14.0))
                .pr(px(8.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .when(*ignored, |el| el.opacity(0.55))
                .when(selected, |el| el.bg(palette.sys_blue_soft))
                .when(picked, |el| el.bg(palette.fill_active))
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_, window, cx| {
                    if let Some(focus) = &focus {
                        window.focus(focus, cx);
                    }
                    view.update(cx, |this, cx| {
                        this.state.files.showing = Some(click_key.clone());
                        this.files_ui
                            .tree_selected
                            .insert(click_key.clone(), click_path.clone());
                        if is_dir {
                            this.files_toggle_dir(&click_path, cx);
                        } else {
                            this.files_open_file(&click_path, cx);
                        }
                    });
                })
                .on_mouse_down(
                    MouseButton::Right,
                    move |event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        let path = menu_path.clone();
                        menu_view.update(cx, |this, cx| {
                            this.state.files.showing = Some(menu_key.clone());
                            this.files_tree_menu(Some(path), is_dir, event.position, window, cx);
                        });
                    },
                )
                .child(
                    div()
                        .w(px(12.0))
                        .flex_shrink_0()
                        .text_size(px(10.0))
                        .text_color(palette.text_tertiary)
                        .child(if !is_dir {
                            ""
                        } else if *expanded {
                            "▾"
                        } else {
                            "▸"
                        }),
                )
                .child(if is_dir {
                    icon(
                        if *expanded {
                            icons::FOLDER_OPEN
                        } else {
                            icons::FOLDER
                        },
                        palette.sys_blue,
                    )
                    .into_any_element()
                } else {
                    icon(icons::FILE, palette.text_tertiary).into_any_element()
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(12.5))
                        .text_color(name_color)
                        .child(name.clone()),
                )
                .when(*outside, |el| {
                    el.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(palette.text_tertiary)
                            .child("外部"),
                    )
                })
                .when(*has_changes, |el| {
                    el.child(div().size(px(6.0)).rounded_full().bg(palette.sys_orange))
                })
                .when_some(*git, |el, status| {
                    el.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(git_color(status, palette))
                            .child(git_letter(status)),
                    )
                })
                .into_any_element()
        }
    }
}

fn render_main(
    project: &ProjectView,
    browser: &FileBrowser,
    ui: &FilesUi,
    targets: &[super::ops::Target],
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let tabs_scroll = ui.tabs_scroll_for(&project.key);
    let mut tabbar = div()
        .id("file-tabs")
        .flex()
        .flex_row()
        .h(px(36.0))
        .flex_shrink_0()
        .bg(palette.surface_2)
        .border_b_1()
        .border_color(palette.hairline)
        .overflow_x_scroll()
        .track_scroll(&tabs_scroll);
    for (index, tab) in project.tabs.iter().enumerate() {
        let active = project.active == Some(index);
        let menu_path = tab.path.clone();
        let tab_key = project.key.clone();
        let menu_key = project.key.clone();
        let close_key = project.key.clone();
        let deleted = tab.flags.deleted || matches!(tab.content, TabContent::Missing);
        let badge = if tab.flags.conflict {
            Some(("冲突", palette.sys_red))
        } else if deleted {
            Some(("已删除", palette.sys_red))
        } else if tab.flags.reloaded && !active {
            Some(("已更新", palette.sys_blue))
        } else {
            None
        };
        let close_hover_bg = palette.fill_hover;
        let close_hover_fg = palette.text_primary;
        tabbar = tabbar.child(
            div()
                .id(("file-tab", index))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .max_w(px(240.0))
                .pl(px(12.0))
                .pr(px(6.0))
                .flex_shrink_0()
                .border_r_1()
                .border_color(palette.hairline)
                .cursor_pointer()
                .text_color(if active {
                    palette.text_primary
                } else {
                    palette.text_secondary
                })
                .when(active, |el| {
                    el.bg(palette.win_bg)
                        .border_t_2()
                        .border_color(palette.sys_blue)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.files.showing = Some(tab_key.clone());
                    this.files_activate_tab(index, cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.state.files.showing = Some(menu_key.clone());
                        this.files_open_tab_menu(menu_path.clone(), event.position, cx);
                    }),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(12.5))
                        .child(tab.name().to_owned()),
                )
                .when_some(badge, |el, (label, color)| {
                    el.child(
                        div()
                            .px(px(5.0))
                            .rounded(px(4.0))
                            .bg(with_alpha(color, 0.16))
                            .text_size(px(10.5))
                            .text_color(color)
                            .child(label),
                    )
                })
                .child(
                    div()
                        .id(("file-tab-close", index))
                        .group("tab-close")
                        .w(px(18.0))
                        .flex()
                        .justify_center()
                        .rounded(px(4.0))
                        .text_size(px(12.0))
                        .text_color(if tab.flags.dirty {
                            palette.text_primary
                        } else {
                            palette.text_tertiary
                        })
                        .hover(move |s| s.bg(close_hover_bg).text_color(close_hover_fg))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.state.files.showing = Some(close_key.clone());
                            this.files_request_close_tab(index, cx);
                        }))
                        .child(if tab.flags.dirty { "●" } else { "×" }),
                ),
        );
    }
    let mut column = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .child(tabbar);
    let Some(tab) = project.active_tab() else {
        return column
            .child(center_note(
                "还没有打开文件",
                "从左侧文件树点开文件，或按 Ctrl+P 快速打开。",
                palette,
            ))
            .into_any_element();
    };
    let read_only = tab.read_only(project.read_only());
    column = column.child(render_toolbar(project, tab, read_only, ui, palette, cx));
    let diff_shown = tab.flags.conflict
        && ui.conflict_diff.as_ref() == Some(&(project.key.clone(), tab.path.clone()));
    let offline = browser.is_offline(&project.key.host);
    for bar in notice_bars(project, tab, diff_shown, offline, palette, cx) {
        column = column.child(bar);
    }
    if let Some((_, input)) = ui.go_to.as_ref().filter(|(k, _)| k == &project.key) {
        column = column.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(12.0))
                .py(px(6.0))
                .flex_shrink_0()
                .border_b_1()
                .border_color(palette.hairline)
                .bg(palette.surface_2)
                .text_size(px(12.0))
                .text_color(palette.text_primary)
                .child("跳转到行")
                .child(
                    div()
                        .w(px(200.0))
                        .child(gpui_component::input::Input::new(input)),
                )
                .child(
                    div()
                        .text_color(palette.text_tertiary)
                        .child("Enter 跳转，Esc 取消"),
                ),
        );
    }
    if tab.mode == TabMode::Diff {
        return column
            .child(git_diff_view(project, tab, browser, ui, palette, cx))
            .into_any_element();
    }
    if diff_shown {
        let mine = ui.text(&project.key, &tab.path, cx).unwrap_or_default();
        let content = match browser
            .disk_copies
            .get(&(project.key.clone(), tab.path.clone()))
        {
            Some(DiskCopy::Ready(disk)) => diff_view(disk, &mine, palette),
            Some(DiskCopy::Failed(error)) => center_note("无法读取磁盘上的版本", error, palette),
            _ => center_note("正在读取磁盘上的版本…", "", palette),
        };
        return column.child(content).into_any_element();
    }
    let content = match &tab.content {
        TabContent::Loading { .. } => center_note("正在读取…", "", palette),
        TabContent::Text { .. } => match ui.editor(&project.key, &tab.path) {
            None => center_note("正在打开…", "", palette),
            Some(state) => {
                let menu = editor_menu(&tab.path, read_only, targets);
                let editor = || {
                    let menu = menu.clone();
                    div().flex_1().min_w_0().min_h_0().child(
                        Editor::new(state)
                            .h_full()
                            .bordered(false)
                            .readonly(read_only)
                            .context_menu(move |_, _, _| (*menu)()),
                    )
                };
                let markdown = super::extension(&tab.path).eq_ignore_ascii_case("md");
                match tab.mode {
                    TabMode::Preview if markdown => {
                        markdown_view(project, tab, browser, ui, cx).into_any_element()
                    }
                    TabMode::Split if markdown => div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .child(editor().border_r_1().border_color(palette.hairline))
                        .child(markdown_view(project, tab, browser, ui, cx))
                        .into_any_element(),
                    _ => editor().into_any_element(),
                }
            }
        },
        TabContent::Image { image, size, .. } => {
            image_view(project, tab, image, *size, ui, palette)
        }
        TabContent::Binary { size } => file_card(project, tab, "二进制文件", *size, palette, cx),
        TabContent::TooLarge { size } => file_card(
            project,
            tab,
            "文件太大，超过 50 MB 不打开",
            *size,
            palette,
            cx,
        ),
        TabContent::Missing => center_note("文件已不存在", &tab.path, palette),
        TabContent::Failed(message) => center_note("无法打开文件", message, palette),
    };
    column.child(content).into_any_element()
}

/// The editor's right-click menu (section 15.5): editing, the path with lines, and
/// "insert reference to" any session.
fn editor_menu(
    path: &str,
    read_only: bool,
    targets: &[super::ops::Target],
) -> Rc<dyn Fn() -> gpui_component::native_menu::NativeMenu> {
    use gpui_component::input::{Copy, Cut, Paste, SelectAll};
    use gpui_component::native_menu::NativeMenu;
    let path = path.to_owned();
    let targets = targets.to_vec();
    Rc::new(move || {
        let mut insert = NativeMenu::new();
        if targets.is_empty() {
            insert = insert.menu_with_disabled("没有会话", true, FileOp::boxed("", "", ""));
        }
        for target in &targets {
            let label = match target.disabled {
                Some(reason) => format!("{}（{reason}）", target.label),
                None => target.label.clone(),
            };
            insert = insert.menu_with_disabled(
                label,
                target.disabled.is_some(),
                FileOp::boxed("insert-ref", &path, &target.session_id),
            );
        }
        NativeMenu::new()
            .menu_with_disabled("剪切", read_only, Box::new(Cut))
            .menu("复制", Box::new(Copy))
            .menu_with_disabled("粘贴", read_only, Box::new(Paste))
            .separator()
            .menu("全选", Box::new(SelectAll))
            .separator()
            .menu(
                "复制路径和行号",
                FileOp::boxed("copy-path-lines", &path, ""),
            )
            .submenu("插入引用到", insert)
    })
}

fn segment(
    id: &'static str,
    label: &'static str,
    selected: bool,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let hover_fg = palette.text_primary;
    div()
        .id(id)
        .px(px(9.0))
        .py(px(2.5))
        .rounded(px(6.0))
        .cursor_pointer()
        .text_size(px(11.5))
        .text_color(if selected {
            palette.text_primary
        } else {
            palette.text_tertiary
        })
        .when(selected, |el| el.bg(palette.surface_1))
        .hover(move |s| s.text_color(hover_fg))
        .on_click(on_click)
        .child(label)
}

fn render_toolbar(
    project: &ProjectView,
    tab: &Tab,
    read_only: bool,
    ui: &FilesUi,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(12.0))
        .text_color(palette.text_tertiary);
    let parts: Vec<&str> = tab.path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            left = left.child("›");
        }
        let last = i + 1 == parts.len();
        left = left.child(
            div()
                .text_color(if last {
                    palette.text_primary
                } else {
                    palette.text_tertiary
                })
                .child((*part).to_owned()),
        );
    }
    let mut right = div().flex().flex_row().items_center().gap(px(8.0));
    let markdown = super::extension(&tab.path).eq_ignore_ascii_case("md");
    let html = matches!(
        super::extension(&tab.path).to_ascii_lowercase().as_str(),
        "html" | "htm"
    );
    let text = matches!(tab.content, TabContent::Text { .. });
    let changed = project.git.contains_key(&tab.path) || tab.mode == TabMode::Diff;
    let mut modes: Vec<(&'static str, &'static str, TabMode)> = Vec::new();
    if text && markdown {
        modes.push(("mode-preview", "预览", TabMode::Preview));
    }
    if text {
        modes.push(("mode-edit", "编辑", TabMode::Edit));
    }
    if text && markdown {
        modes.push(("mode-split", "并排", TabMode::Split));
    }
    if changed {
        modes.push(("mode-diff", "差异", TabMode::Diff));
    }
    if modes.len() > 1 {
        let mode = tab.mode;
        let group = modes.into_iter().fold(
            div()
                .flex()
                .flex_row()
                .p(px(2.0))
                .gap(px(2.0))
                .rounded(px(8.0))
                .bg(palette.pill_bg)
                .border_1()
                .border_color(palette.hairline),
            |el, (id, label, target)| {
                let k = project.key.clone();
                el.child(segment(
                    id,
                    label,
                    mode == target,
                    palette,
                    cx.listener(move |this, _, _, cx| {
                        this.state.files.showing = Some(k.clone());
                        this.files_set_mode(target, cx);
                    }),
                ))
            },
        );
        right = right.child(group);
    }
    if html && matches!(tab.content, TabContent::Text { .. }) {
        let k = project.key.clone();
        right = right.child(small_button("html-open", "在浏览器打开", palette).on_click(
            cx.listener(move |this, _, _, cx| {
                this.state.files.showing = Some(k.clone());
                this.files_open_in_browser(cx);
            }),
        ));
    }
    if let TabContent::Image { .. } = &tab.content {
        let zoom = ui
            .zoom
            .get(&(project.key.clone(), tab.path.clone()))
            .copied()
            .unwrap_or(ImageZoom::Fit);
        let scale = match zoom {
            ImageZoom::Fit => None,
            ImageZoom::Scale(scale) => Some(scale),
        };
        let (k1, k2, k3, k4) = (
            project.key.clone(),
            project.key.clone(),
            project.key.clone(),
            project.key.clone(),
        );
        right = right
            .child(segment(
                "img-fit",
                "适应窗口",
                zoom == ImageZoom::Fit,
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.state.files.showing = Some(k1.clone());
                    this.files_zoom(ImageZoom::Fit, cx);
                }),
            ))
            .child(segment(
                "img-actual",
                "实际大小",
                scale == Some(1.0),
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.state.files.showing = Some(k2.clone());
                    this.files_zoom(ImageZoom::Scale(1.0), cx);
                }),
            ))
            .child(small_button("img-out", "−", palette).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.state.files.showing = Some(k3.clone());
                    this.files_zoom(ImageZoom::Scale((scale.unwrap_or(1.0) / 1.25).max(0.1)), cx);
                },
            )))
            .child(
                div()
                    .w(px(40.0))
                    .flex()
                    .justify_center()
                    .text_size(px(11.5))
                    .text_color(palette.text_tertiary)
                    .child(match scale {
                        Some(scale) => format!("{:.0}%", scale * 100.0),
                        None => "适应".to_owned(),
                    }),
            )
            .child(small_button("img-in", "+", palette).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.state.files.showing = Some(k4.clone());
                    this.files_zoom(
                        ImageZoom::Scale((scale.unwrap_or(1.0) * 1.25).min(16.0)),
                        cx,
                    );
                },
            )));
    }
    if matches!(tab.content, TabContent::Text { .. }) && !read_only {
        let dirty = tab.flags.dirty || tab.flags.deleted;
        let save_key = project.key.clone();
        right = right.child(
            div()
                .id("file-save")
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(2.5))
                .rounded(px(6.0))
                .text_size(px(11.5))
                .text_color(if dirty {
                    palette.sys_blue
                } else {
                    palette.text_tertiary
                })
                .when(dirty, |el| {
                    el.bg(palette.sys_blue_soft)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.files.showing = Some(save_key.clone());
                            this.files_save_active(cx);
                        }))
                })
                .child("保存")
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(10.0))
                        .text_color(palette.text_tertiary)
                        .child("Ctrl+S"),
                ),
        );
    }
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .h(px(34.0))
        .flex_shrink_0()
        .px(px(12.0))
        .bg(palette.surface_1)
        .border_b_1()
        .border_color(palette.hairline)
        .child(div().flex_1().min_w_0().child(left))
        .child(right)
        .into_any_element()
}

fn notice(tint: gpui::Hsla, text: String, palette: &ThemePalette) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .px(px(12.0))
        .py(px(6.0))
        .flex_shrink_0()
        .bg(tint)
        .border_b_1()
        .border_color(palette.hairline)
        .text_size(px(12.0))
        .text_color(palette.text_primary)
        .child(div().flex_1().min_w_0().child(text))
}

fn notice_bars(
    project: &ProjectView,
    tab: &Tab,
    diff_shown: bool,
    offline: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> Vec<AnyElement> {
    let mut bars = Vec::new();
    if offline {
        let place = if project.key.is_remote() {
            format!("与远程主机 {} 的连接已断开", project.key.host)
        } else {
            "与 daemon 的连接已断开".to_owned()
        };
        let k = project.key.clone();
        bars.push(
            notice(
                palette.sys_red_soft,
                format!("{place}。未保存的改动保留在这里，重连后可以保存。"),
                palette,
            )
            .when(matches!(tab.content, TabContent::Text { .. }), |el| {
                el.child(
                    small_button("save-copy", "另存到本机", palette).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.state.files.showing = Some(k.clone());
                            this.files_save_copy(cx);
                        },
                    )),
                )
            })
            .into_any_element(),
        );
    }
    if tab.flags.conflict {
        let (k1, k2, k3, k4) = (
            project.key.clone(),
            project.key.clone(),
            project.key.clone(),
            project.key.clone(),
        );
        bars.push(
            notice(
                palette.sys_orange_soft,
                if tab.flags.error.is_some() {
                    "没有保存：磁盘上的文件在你打开后被修改过。".to_owned()
                } else {
                    "磁盘上的文件已被修改，而你有未保存的改动。".to_owned()
                },
                palette,
            )
            .when(tab.flags.error.is_some(), |el| {
                el.child(
                    small_button("conflict-save", "仍然保存", palette).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.state.files.showing = Some(k1.clone());
                            this.files_save_anyway(cx);
                        },
                    )),
                )
            })
            .child(
                small_button(
                    "conflict-diff",
                    if diff_shown {
                        "返回编辑"
                    } else {
                        "查看差异"
                    },
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.files.showing = Some(k2.clone());
                    this.files_toggle_conflict_diff(cx);
                })),
            )
            .child(
                small_button("conflict-keep", "保留我的", palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.state.files.showing = Some(k3.clone());
                        this.files_keep_mine(cx);
                    },
                )),
            )
            .child(
                small_button("conflict-reload", "重新加载", palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.state.files.showing = Some(k4.clone());
                        this.files_reload(cx);
                    },
                )),
            )
            .into_any_element(),
        );
    } else if tab.flags.deleted {
        bars.push(
            notice(
                palette.sys_red_soft,
                "这个文件已在磁盘上删除；内容仍保留在这里，保存会重新创建它。".to_owned(),
                palette,
            )
            .into_any_element(),
        );
    }
    if let Some(error) = tab.flags.error.as_ref().filter(|_| !tab.flags.conflict) {
        bars.push(
            notice(
                palette.sys_red_soft,
                format!("保存失败：{error}。内容仍保留在编辑器中。"),
                palette,
            )
            .into_any_element(),
        );
    }
    if let TabContent::Text { size, lossy, .. } = &tab.content {
        if *lossy {
            bars.push(
                notice(
                    palette.sys_orange_soft,
                    "文件不是 UTF-8 编码，按替换字符只读显示。".to_owned(),
                    palette,
                )
                .into_any_element(),
            );
        } else if *size > FS_EDIT_MAX_BYTES {
            bars.push(
                notice(
                    palette.sys_orange_soft,
                    "文件超过 5 MB，只读显示并关闭语法高亮。".to_owned(),
                    palette,
                )
                .into_any_element(),
            );
        } else if project.read_only() {
            bars.push(
                notice(
                    palette.sys_orange_soft,
                    "这个项目位于主目录或文件系统根目录，文件只读。".to_owned(),
                    palette,
                )
                .into_any_element(),
            );
        }
    }
    bars
}

/// A placeholder shown for images that are loading, missing or blocked.
fn placeholder_image() -> Arc<gpui::Image> {
    static IMAGE: std::sync::LazyLock<Arc<gpui::Image>> = std::sync::LazyLock::new(|| {
        Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Svg,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="90" viewBox="0 0 160 90"><rect x="1" y="1" width="158" height="88" rx="6" fill="#1e2227" stroke="#3a4048" stroke-dasharray="4 3"/><path d="M60 62l14-16 10 11 7-7 13 12z" fill="#565e66"/><circle cx="95" cy="34" r="6" fill="#565e66"/></svg>"##
                .to_vec(),
        ))
    });
    IMAGE.clone()
}

fn markdown_view(
    project: &ProjectView,
    tab: &Tab,
    browser: &FileBrowser,
    ui: &FilesUi,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Div {
    let key = project.key.clone();
    let doc = tab.path.clone();
    let source = match (&tab.content, tab.flags.dirty) {
        (_, true) => ui.text(&key, &doc, cx).unwrap_or_default(),
        (TabContent::Text { text, .. }, false) => text.clone(),
        _ => String::new(),
    };
    let mut images: HashMap<String, Arc<gpui::Image>> = HashMap::new();
    for image in preview::image_refs(&source) {
        let ready = if preview::is_network(&image.uri) {
            browser
                .net_allowed(&key, &doc, &image.uri)
                .then(|| browser.net_images.get(&image.uri))
                .flatten()
        } else {
            preview::resolve_relative(&doc, &image.uri)
                .and_then(|path| browser.assets.get(&(key.clone(), path)))
        };
        if let Some(Asset::Ready(ready)) = ready {
            images.insert(image.uri, ready.clone());
        }
    }
    let shown = preview::block_network_images(&source, |uri| {
        if !browser.net_allowed(&key, &doc, uri) {
            return preview::NetImageState::Blocked;
        }
        match browser.net_images.get(uri) {
            Some(Asset::Failed(error)) => preview::NetImageState::Failed(error.clone()),
            _ => preview::NetImageState::Shown,
        }
    });
    let images = Arc::new(images);
    let weak = cx.entity().downgrade();
    let (link_key, link_doc) = (key.clone(), doc.clone());
    let scroll = ui.preview_scroll(&key, &doc).cloned().unwrap_or_default();
    div().flex().flex_col().flex_1().min_w_0().min_h_0().child(
        div()
            .id(SharedString::from(format!(
                "md-scroll:{}:{}:{}",
                key.host, key.root, doc
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .px(px(28.0))
            .py(px(16.0))
            .child(
                TextView::markdown(
                    SharedString::from(format!("md-preview:{}:{}:{}", key.host, key.root, doc)),
                    shown,
                )
                .selectable(true)
                .image_source(move |uri| {
                    gpui::ImageSource::from(
                        images
                            .get(uri.as_ref())
                            .cloned()
                            .unwrap_or_else(placeholder_image),
                    )
                })
                .on_link_click(move |url, _, _, cx| {
                    let (key, doc, url) = (link_key.clone(), link_doc.clone(), url.to_string());
                    let _ = weak.update(cx, |this, cx| {
                        this.files_markdown_link(&key, &doc, &url, cx)
                    });
                }),
            ),
    )
}

/// Read-only unified diff: removed lines red, added green; only visible lines are laid out.
fn diff_view(disk: &str, mine: &str, palette: &ThemePalette) -> AnyElement {
    let lines = Rc::new(diff::unified(disk, mine, 3));
    if lines.is_empty() {
        return center_note("没有差异", "磁盘上的内容与编辑器中的相同。", palette);
    }
    let header = div()
        .flex()
        .flex_row()
        .gap(px(16.0))
        .px(px(12.0))
        .py(px(5.0))
        .flex_shrink_0()
        .border_b_1()
        .border_color(palette.hairline)
        .text_size(px(12.0))
        .text_color(palette.text_tertiary)
        .child(div().text_color(palette.sys_red).child("− 磁盘上的版本"))
        .child(
            div()
                .text_color(palette.sys_green)
                .child("+ 编辑器中的版本"),
        );
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(header)
        .child(diff_list("conflict-diff", lines, None, palette))
        .into_any_element()
}

/// The rows of a diff; Git hunk headers show their section text.
fn diff_list(
    id: &'static str,
    lines: Rc<Vec<diff::DiffLine>>,
    scroll: Option<&gpui::UniformListScrollHandle>,
    palette: &ThemePalette,
) -> impl IntoElement {
    let pal = *palette;
    let list = uniform_list(id, lines.len(), move |range: Range<usize>, _, _| {
        range
            .map(|index| {
                let line = &lines[index];
                let (mark, fg, bg) = match line.kind {
                    LineKind::Added => ("+", pal.diff_add_fg, Some(pal.diff_add_bg)),
                    LineKind::Removed => ("−", pal.diff_del_fg, Some(pal.diff_del_bg)),
                    LineKind::Same => (" ", pal.text_primary, None),
                    LineKind::Gap => ("⋯", pal.diff_hunk_fg, Some(pal.diff_hunk_bg)),
                };
                let number = |n: Option<usize>| {
                    div()
                        .w(px(44.0))
                        .flex_shrink_0()
                        .pr(px(8.0))
                        .flex()
                        .justify_end()
                        .text_color(pal.text_tertiary)
                        .child(n.map(|n| n.to_string()).unwrap_or_default())
                };
                div()
                    .h(px(ROW_HEIGHT - 6.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(12.5))
                    .when_some(bg, |el, bg| el.bg(bg))
                    .child(number(line.old))
                    .child(number(line.new))
                    .child(div().w(px(18.0)).flex_shrink_0().text_color(fg).child(mark))
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_color(fg)
                            .child(SharedString::from(line.text.clone())),
                    )
            })
            .collect::<Vec<_>>()
    })
    .flex_1()
    .py(px(6.0));
    match scroll {
        Some(handle) => list.track_scroll(handle),
        None => list,
    }
}

/// The Git diff of a changed file against HEAD (section 15.3).
fn git_diff_view(
    project: &ProjectView,
    tab: &Tab,
    browser: &FileBrowser,
    ui: &FilesUi,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let state = browser.diffs.get(&(project.key.clone(), tab.path.clone()));
    let (diff, binary, truncated) = match state {
        None | Some(DiffState::Loading) => return center_note("正在读取差异…", "", palette),
        Some(DiffState::Failed(error)) => return center_note("无法读取差异", error, palette),
        Some(DiffState::Ready {
            diff,
            binary,
            truncated,
        }) => (diff.clone(), *binary, *truncated),
    };
    if binary {
        return center_note("二进制文件", "和 HEAD 相比有改动，不显示差异。", palette);
    }
    if diff.lines.is_empty() {
        return center_note("没有改动", "这个文件和 HEAD 相同。", palette);
    }
    let k1 = project.key.clone();
    let k2 = project.key.clone();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .px(px(12.0))
        .py(px(5.0))
        .flex_shrink_0()
        .border_b_1()
        .border_color(palette.hairline)
        .text_size(px(12.0))
        .text_color(palette.text_tertiary)
        .child("相对 HEAD")
        .child(
            div()
                .text_color(palette.sys_green)
                .child(format!("+{}", diff.added)),
        )
        .child(
            div()
                .text_color(palette.sys_red)
                .child(format!("−{}", diff.removed)),
        )
        .when(truncated, |el| {
            el.child(
                div()
                    .text_color(palette.sys_orange)
                    .child("差异太大，只显示前一部分"),
            )
        })
        .when(tab.flags.dirty, |el| {
            el.child(
                div()
                    .text_color(palette.sys_orange)
                    .child("按磁盘内容计算，未保存的改动不在其中"),
            )
        })
        .child(div().flex_1())
        .child(
            small_button("diff-prev", "↑ 上一处", palette).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.state.files.showing = Some(k1.clone());
                    this.files_diff_step(-1, cx);
                },
            )),
        )
        .child(
            small_button("diff-next", "↓ 下一处", palette).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.state.files.showing = Some(k2.clone());
                    this.files_diff_step(1, cx);
                },
            )),
        );
    let scroll = ui.diff_scroll_for(&project.key);
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(header)
        .child(diff_list(
            "git-diff",
            Rc::new(diff.lines.clone()),
            Some(&scroll),
            palette,
        ))
        .into_any_element()
}

fn image_view(
    project: &ProjectView,
    tab: &Tab,
    image: &Arc<gpui::Image>,
    size: u64,
    ui: &FilesUi,
    palette: &ThemePalette,
) -> AnyElement {
    let zoom = ui
        .zoom
        .get(&(project.key.clone(), tab.path.clone()))
        .copied()
        .unwrap_or(ImageZoom::Fit);
    let dims = preview::image_size(&image.bytes);
    let info = match dims {
        Some((w, h)) => format!("{w} × {h} · {}", human_size(size)),
        None => human_size(size),
    };
    let picture = match (zoom, dims) {
        (ImageZoom::Scale(scale), Some((w, h))) => div()
            .id("image-scroll")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .p(px(16.0))
            .child(
                img(image.clone())
                    .w(px(w as f32 * scale))
                    .h(px(h as f32 * scale))
                    .flex_shrink_0(),
            )
            .into_any_element(),
        _ => div()
            .flex_1()
            .min_h_0()
            .p(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                img(image.clone())
                    .max_w_full()
                    .max_h_full()
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element(),
    };
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(picture)
        .child(
            div()
                .flex()
                .justify_center()
                .pb(px(8.0))
                .text_size(px(11.5))
                .text_color(palette.text_tertiary)
                .child(info),
        )
        .into_any_element()
}

fn file_card(
    project: &ProjectView,
    tab: &Tab,
    kind: &str,
    size: u64,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let local = !project.key.is_remote();
    let path = tab.path.clone();
    let reveal_path = tab.path.clone();
    let k1 = project.key.clone();
    let k2 = project.key.clone();
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(20.0))
                .min_w(px(320.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(palette.hairline)
                .bg(palette.surface_1)
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(tab.name().to_owned()),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(palette.text_secondary)
                        .child(format!("{kind} · {}", human_size(size))),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(11.5))
                        .text_color(palette.text_tertiary)
                        .child(tab.path.clone()),
                )
                .when(local, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .pt(px(6.0))
                            .child(
                                small_button("card-open", "用默认程序打开", palette).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.state.files.showing = Some(k1.clone());
                                        this.files_open_with_system(&path, false, cx);
                                    }),
                                ),
                            )
                            .child(
                                small_button("card-reveal", "在文件管理器中显示", palette)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.files.showing = Some(k2.clone());
                                        this.files_open_with_system(&reveal_path, true, cx);
                                    })),
                            ),
                    )
                }),
        )
        .into_any_element()
}

fn center_note(title: &str, detail: &str, palette: &ThemePalette) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(14.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(detail.to_owned()),
        )
        .into_any_element()
}

pub fn human_size(size: u64) -> String {
    const KB: f64 = 1024.0;
    let size = size as f64;
    if size >= KB * KB {
        format!("{:.1} MB", size / KB / KB)
    } else if size >= KB {
        format!("{:.1} KB", size / KB)
    } else {
        format!("{size} B")
    }
}

fn render_status(
    project: &ProjectView,
    ui: &FilesUi,
    palette: &ThemePalette,
    cx: &gpui::App,
) -> AnyElement {
    let (location, sync) = if project.key.is_remote() {
        (format!("远程 {}", project.key.host), "改动约每 2 秒同步")
    } else {
        ("本机".to_owned(), "改动实时同步")
    };
    let mut right = div().flex().flex_row().gap(px(14.0));
    if let Some(tab) = project.active_tab() {
        if let TabContent::Text {
            size,
            bom,
            lossy,
            crlf,
            mixed,
            ..
        } = &tab.content
        {
            if let Some(state) = ui.editor(&project.key, &tab.path) {
                let position = state.read(cx).cursor_position();
                right = right.child(format!(
                    "行 {}，列 {}",
                    position.line + 1,
                    position.character + 1
                ));
            }
            right = right
                .child(human_size(*size))
                .child(if *lossy {
                    "非 UTF-8"
                } else if *bom {
                    "UTF-8 BOM"
                } else {
                    "UTF-8"
                })
                .child(match (*crlf, *mixed) {
                    (_, true) => "混合换行（保存时统一）",
                    (true, false) => "CRLF",
                    (false, false) => "LF",
                });
        }
        if tab.read_only(project.read_only()) {
            right = right.child("只读");
        }
    } else if project.read_only() {
        right = right.child("只读项目");
    }
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(14.0))
        .h(px(26.0))
        .flex_shrink_0()
        .px(px(12.0))
        .bg(palette.sidebar_bg)
        .border_t_1()
        .border_color(palette.hairline)
        .text_size(px(11.5))
        .text_color(palette.text_tertiary)
        .child(
            div()
                .text_color(if project.key.is_remote() {
                    palette.sys_blue
                } else {
                    palette.text_secondary
                })
                .child(location),
        )
        .child(sync)
        .child(div().flex_1())
        .child(right)
        .into_any_element()
}
