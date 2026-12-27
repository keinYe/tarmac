//! Read-only Git History two-pane GPUI view: left multi-lane DAG commit graph with the selected
//! commit's files under it, right commit metadata, diffs and session reference insertion.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, Context, Hsla, LineCap, LineJoin, PathBuilder, PathStyle, Pixels,
    SharedString, StrokeOptions, TextRun, Window, canvas, div, point, prelude::*, px, size, svg,
};
use gpui_component::{VirtualListScrollHandle, v_virtual_list};
use tarmac_proto::{GitCommitFileStatus, GitCommitSummary, GitRefKind, GitShowFile, GitShowResult};

use super::graph::GraphRow;
use super::model::{
    GitLogState, GitScope, GitShowState, ProjectGitHistory, commit_reference, relative_time,
    short_hash,
};
use crate::app::TarmacAppView;
use crate::files::{ProjectKey, diff::parse_unified};
use crate::sidebar::icons;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::time::{format_datetime, now_ms};
use crate::widgets::{
    bars::diffstat_bar,
    chrome::{pill_badge, segmented_control, text_tooltip},
    diff::{CardHead, DiffArea, DiffFile, DiffPane, layout_switch},
};

const LIST_WIDTH: f32 = 380.0;
/// Between two rows of the list; the round ends of the graph lines bridge it.
const LIST_GAP: f32 = 2.0;
const FILE_ROW_HEIGHT: f32 = 24.0;
const LOAD_MORE_HEIGHT: f32 = 48.0;
/// Opacity of a graph line that passes a row without touching its commit.
const PASSING_ALPHA: f32 = 0.72;
/// The commit message under the title.
const BODY_FONT_SIZE: f32 = 12.0;
const BODY_LINE_HEIGHT: f32 = 18.0;
const BODY_LINES: usize = 2;
const SUMMARY_PAD: f32 = 16.0;

const COMMIT_ROW_HEIGHT_PLAIN: f32 = 52.0;
const COMMIT_ROW_HEIGHT_WITH_REFS: f32 = 70.0;
const LANE_SPACING: f32 = 16.0;
const GRAPH_LEFT_PAD: f32 = 12.0;
/// Lanes the graph column is sized for.
const MAX_GRAPH_LANES: usize = 8;
fn lane_color(idx: usize, palette: &ThemePalette) -> Hsla {
    let colors = [
        palette.sys_blue,
        palette.sys_purple,
        palette.sys_green,
        palette.sys_orange,
        palette.sys_teal,
        palette.sys_red,
    ];
    colors[idx % colors.len()]
}

fn ref_colors(kind: GitRefKind, palette: &ThemePalette) -> (Hsla, Hsla) {
    match kind {
        GitRefKind::Head => (palette.sys_blue, palette.sys_blue_soft),
        GitRefKind::Branch => (palette.sys_green, palette.sys_green_soft),
        GitRefKind::Remote => (palette.text_secondary, palette.pill_bg),
        GitRefKind::Tag => (palette.sys_orange, palette.sys_orange_soft),
    }
}

fn file_status_meta(status: GitCommitFileStatus, palette: &ThemePalette) -> (&'static str, Hsla) {
    match status {
        GitCommitFileStatus::A => ("A", palette.sys_green),
        GitCommitFileStatus::M => ("M", palette.sys_orange),
        GitCommitFileStatus::D => ("D", palette.sys_red),
        GitCommitFileStatus::R => ("R", palette.sys_purple),
    }
}

/// What a window keeps between frames: its scroll positions and the parsed diffs of the commit
/// it shows.
pub struct GitPanes {
    commits: VirtualListScrollHandle,
    diff: DiffPane,
    parsed: Option<(String, Vec<DiffFile>)>,
}

impl GitPanes {
    pub fn new() -> Self {
        Self {
            commits: VirtualListScrollHandle::new(),
            diff: DiffPane::default(),
            parsed: None,
        }
    }

    /// The diffs of `detail`, parsed once per selected commit.
    fn diffs(&mut self, detail: &GitShowResult) -> &[DiffFile] {
        if self
            .parsed
            .as_ref()
            .is_none_or(|(hash, _)| *hash != detail.hash)
        {
            let files = detail.files.iter().map(diff_file).collect();
            self.parsed = Some((detail.hash.clone(), files));
        }
        self.parsed.as_ref().map_or(&[], |(_, files)| files)
    }
}

fn diff_file(file: &GitShowFile) -> DiffFile {
    let diff = parse_unified(if file.binary { "" } else { &file.diff });
    let note = match (file.binary, diff.lines.is_empty(), file.truncated) {
        (true, _, _) => Some("二进制文件变更，不展示文本差异"),
        (_, true, true) => Some("差异过大已截断"),
        (_, true, false) => Some("无文本行差异（可能是模式变更或空文件）"),
        (_, false, true) => Some("差异较长，仅展示前一部分内容"),
        (_, false, false) => None,
    };
    DiffFile {
        diff: Arc::new(diff),
        note,
    }
}

/// Where the window shows its project: host, branch and the host's clock.
pub struct GitPlace<'a> {
    pub host_label: &'a str,
    pub branch: Option<&'a str>,
    pub utc_offset: i32,
}

pub fn render_for(
    key: &ProjectKey,
    state: &crate::state::AppState,
    history: Option<&ProjectGitHistory>,
    place: GitPlace,
    panes: &mut GitPanes,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let Some(hist) = history else {
        return center_state("正在初始化 Git 历史…", "", None, &palette);
    };

    match &hist.state {
        GitLogState::Idle | GitLogState::Loading if hist.commits.is_empty() => {
            return center_state("正在读取提交历史…", &key.root, None, &palette);
        }
        GitLogState::Unsupported(msg) => {
            return center_state("不支持只读 Git 历史", msg, None, &palette);
        }
        GitLogState::NotRepo => {
            return center_state(
                "当前目录不是 Git 仓库",
                "仅在包含 .git 的项目工作区中提供只读提交历史与 Diff 浏览。",
                None,
                &palette,
            );
        }
        GitLogState::Error(err) if hist.commits.is_empty() => {
            let k = key.clone();
            let app = cx.entity();
            let retry = div()
                .id("git-retry-btn")
                .px(px(14.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(palette.sys_blue)
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::color(0xffffff))
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    let k = k.clone();
                    app.update(cx, |this, cx| this.git_history_refresh(&k, cx));
                })
                .child("重试")
                .into_any_element();
            return center_state("读取 Git 历史失败", err, Some(retry), &palette);
        }
        _ => {}
    }

    let left = hist
        .list_open
        .then(|| render_left_pane(key, hist, &panes.commits, &palette, cx));
    let window_width = window.viewport_size().width.as_f32();
    let width = window_width - if hist.list_open { LIST_WIDTH } else { 0.0 };
    let right = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .children(render_right_pane(
            key,
            hist,
            state.diff_layout,
            place,
            width,
            panes,
            &palette,
            window,
            cx,
        ));

    div()
        .id("git-history-body")
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(palette.win_bg)
        .children(left)
        .child(right)
        .into_any_element()
}

/// One row of the commit list. The selected commit's files follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListRow {
    Commit(usize),
    /// Rows under commit `.0`: all its files, one of them, or "show all".
    AllFiles(usize),
    File(usize, usize),
    MoreFiles(usize),
    LoadMore,
}

fn list_rows(hist: &ProjectGitHistory) -> Vec<ListRow> {
    let mut rows = Vec::with_capacity(hist.commits.len() + 1);
    let listed = hist.listed_files();
    for (index, commit) in hist.commits.iter().enumerate() {
        rows.push(ListRow::Commit(index));
        if listed == 0 || hist.selected_hash.as_deref() != Some(commit.hash.as_str()) {
            continue;
        }
        rows.push(ListRow::AllFiles(index));
        rows.extend((0..listed).map(|file| ListRow::File(index, file)));
        if let Some(GitShowState::Ready(detail)) = hist.selected_detail()
            && listed < detail.files.len()
        {
            rows.push(ListRow::MoreFiles(index));
        }
    }
    if hist.next_after.is_some() {
        rows.push(ListRow::LoadMore);
    }
    rows
}

fn commit_row_height(commit: &GitCommitSummary) -> f32 {
    if commit.refs.is_empty() {
        COMMIT_ROW_HEIGHT_PLAIN
    } else {
        COMMIT_ROW_HEIGHT_WITH_REFS
    }
}

fn render_left_pane(
    key: &ProjectKey,
    hist: &ProjectGitHistory,
    scroll: &VirtualListScrollHandle,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let app = cx.entity();
    let scope_key = key.clone();
    let scope_ctrl = segmented_control(
        "git-scope-switch",
        &[
            ("全部分支", hist.scope == GitScope::AllBranches),
            ("仅当前分支", hist.scope == GitScope::CurrentBranch),
        ],
        palette,
        move |idx, _, cx| {
            let next = if idx == 0 {
                GitScope::AllBranches
            } else {
                GitScope::CurrentBranch
            };
            let k = scope_key.clone();
            app.update(cx, |this, cx| this.git_history_set_scope(&k, next, cx));
        },
    );

    let max_lanes = hist
        .graph
        .iter()
        .map(|g| g.lane_count)
        .max()
        .unwrap_or(1)
        .clamp(1, MAX_GRAPH_LANES);
    let graph_width = graph_width_for(max_lanes);

    let rows = list_rows(hist);
    let sizes = rows.iter().map(|row| {
        let height = match row {
            ListRow::Commit(index) => commit_row_height(&hist.commits[*index]),
            ListRow::LoadMore => LOAD_MORE_HEIGHT,
            _ => FILE_ROW_HEIGHT,
        };
        size(px(0.0), px(height))
    });
    let sizes = Rc::new(sizes.collect());
    let (pal, list_key) = (*palette, key.clone());
    let list = v_virtual_list(
        cx.entity(),
        "git-commit-list",
        sizes,
        move |this, range, _, cx: &mut Context<TarmacAppView>| {
            let now_sec = now_ms() / 1000;
            let hist = this.git_history.get(&list_key);
            range
                .map(|index| match hist {
                    Some(hist) => render_list_row(
                        &list_key,
                        hist,
                        rows[index],
                        graph_width,
                        now_sec,
                        &pal,
                        cx,
                    ),
                    None => div().into_any_element(),
                })
                .collect::<Vec<_>>()
        },
    )
    .track_scroll(scroll)
    .px(px(6.0))
    .py(px(4.0))
    .gap(px(LIST_GAP));
    let list = if hist.commits.is_empty() {
        div()
            .p(px(16.0))
            .text_size(px(12.0))
            .text_color(palette.text_tertiary)
            .child("当前分支暂无提交记录")
            .into_any_element()
    } else {
        list.into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .w(px(LIST_WIDTH))
        .flex_shrink_0()
        .h_full()
        .bg(palette.sidebar_bg)
        .border_r_1()
        .border_color(palette.hairline)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(8.0))
                .border_b_1()
                .border_color(palette.hairline)
                .child(div().flex_1().min_w_0().child(scope_ctrl))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child(format!(
                            "{}{} 次提交",
                            hist.commits.len(),
                            if hist.next_after.is_some() { "+" } else { "" }
                        )),
                ),
        )
        .child(div().flex_1().min_h_0().child(list))
        .into_any_element()
}

fn render_list_row(
    key: &ProjectKey,
    hist: &ProjectGitHistory,
    row: ListRow,
    graph_width: f32,
    now_sec: i64,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let (commit, content) = match row {
        ListRow::Commit(index) => {
            let Some(commit) = hist.commits.get(index) else {
                return div().into_any_element();
            };
            return render_commit_row(
                key,
                index,
                commit,
                hist.graph.get(index).cloned(),
                graph_width,
                hist.selected_hash.as_deref() == Some(commit.hash.as_str()),
                now_sec,
                palette,
                cx,
            );
        }
        ListRow::LoadMore => return render_load_more(key, hist.loading_more, palette, cx),
        ListRow::AllFiles(commit) => (commit, None),
        ListRow::File(commit, file) => (commit, Some(file)),
        ListRow::MoreFiles(commit) => (commit, None),
    };
    let Some(GitShowState::Ready(detail)) = hist.selected_detail() else {
        return div().into_any_element();
    };
    let rails = hist.graph.get(commit).map(rails_below).unwrap_or_default();
    let item = if row == ListRow::MoreFiles(commit) {
        let key = key.clone();
        file_row("git-files-more", false, palette)
            .text_color(palette.sys_blue)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.git_history_update_view(&key, |view| view.all_files = true, cx);
            }))
            .child(format!("显示全部 {} 个文件", detail.files.len()))
    } else {
        let file = content.and_then(|index| detail.files.get(index));
        let shown = hist.file_filter.as_deref();
        let picked = file.map(|f| f.path.clone());
        let active = shown == picked.as_deref();
        let (added, removed) = match file {
            Some(f) => (f.added, f.removed),
            None => totals(detail),
        };
        let (name, place) = match file {
            Some(f) => match f.path.rsplit_once('/') {
                Some((dir, name)) => (name.to_owned(), dir.to_owned()),
                None => (f.path.clone(), String::new()),
            },
            None => ("全部文件".to_owned(), format!("{} 个", detail.files.len())),
        };
        let id = match content {
            Some(index) => SharedString::from(format!("git-file-{index}")),
            None => "git-files-all".into(),
        };
        let badge = file.map(|f| status_letter(f.status, palette));
        let hint = picked
            .as_deref()
            .map(|path| text_tooltip(path.to_owned(), palette));
        let key = key.clone();
        file_row(id, active, palette)
            .on_click(cx.listener(move |this, _, _, cx| {
                let picked = picked.clone();
                this.git_history_update_view(&key, |view| view.file_filter = picked, cx);
            }))
            .when_some(hint, |el, hint| el.tooltip(hint))
            .children(badge)
            .child(div().min_w_0().truncate().child(name))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.5))
                    .font_weight(gpui::FontWeight::NORMAL)
                    .text_color(palette.text_tertiary)
                    .child(place),
            )
            .children(change_counts(added, removed, palette))
    };
    div()
        .flex()
        .flex_row()
        .size_full()
        .pr(px(10.0))
        .child(render_rails(rails, graph_width, *palette))
        .child(item)
        .into_any_element()
}

fn file_row(
    id: impl Into<gpui::ElementId>,
    active: bool,
    palette: &ThemePalette,
) -> gpui::Stateful<gpui::Div> {
    let (hover_bg, hover_fg) = (palette.fill_hover, palette.text_primary);
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .h_full()
        .px(px(7.0))
        .gap(px(6.0))
        .rounded(px(6.0))
        .text_size(px(11.5))
        .text_color(palette.text_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .when(active, |el| {
            el.bg(palette.fill_active)
                .text_color(palette.text_primary)
                .font_weight(gpui::FontWeight::SEMIBOLD)
        })
}

fn status_letter(status: GitCommitFileStatus, palette: &ThemePalette) -> impl IntoElement {
    let (letter, color) = file_status_meta(status, palette);
    div()
        .w(px(12.0))
        .flex_shrink_0()
        .font_family(theme::FONT_MONO)
        .text_size(px(10.5))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(color)
        .child(letter)
}

/// "+N" and "−M", each only when there is something to count.
fn change_counts(added: u32, removed: u32, palette: &ThemePalette) -> Vec<AnyElement> {
    let count = |mark: char, n: u32, color: Hsla| {
        div()
            .flex_shrink_0()
            .font_family(theme::FONT_MONO)
            .text_size(px(11.0))
            .font_weight(gpui::FontWeight::NORMAL)
            .text_color(color)
            .child(format!("{mark}{n}"))
            .into_any_element()
    };
    let counts = [
        ('+', added, palette.sys_green),
        ('−', removed, palette.sys_red),
    ];
    let counts = counts.into_iter().filter(|(_, n, _)| *n > 0);
    counts
        .map(|(mark, n, color)| count(mark, n, color))
        .collect()
}

fn totals(detail: &GitShowResult) -> (u32, u32) {
    let files = detail.files.iter();
    files.fold((0, 0), |(added, removed), f| {
        (added + f.added, removed + f.removed)
    })
}

fn render_load_more(
    key: &ProjectKey,
    loading: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let key = key.clone();
    let hover_bg = palette.fill_hover;
    div()
        .size_full()
        .px(px(6.0))
        .py(px(8.0))
        .child(
            div()
                .id("git-load-more")
                .size_full()
                .rounded(px(8.0))
                .bg(palette.surface_1)
                .border_1()
                .border_color(palette.hairline)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(if loading {
                    palette.text_tertiary
                } else {
                    palette.sys_blue
                })
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.git_history_load_more(&key, cx);
                }))
                .child(if loading {
                    "正在加载更多提交…"
                } else {
                    "加载更多提交"
                }),
        )
        .into_any_element()
}

/// The graph lines leaving `row` at its bottom, as (lane, color, opacity). They run through the
/// files listed under the commit into the next one.
fn rails_below(row: &GraphRow) -> Vec<(usize, usize, f32)> {
    let rails = row.outgoing_rails.iter().map(|&(lane, color)| {
        let passing = row.pass_through_rails.contains(&(lane, color));
        (lane, color, if passing { PASSING_ALPHA } else { 1.0 })
    });
    rails.collect()
}

fn stroke_line(window: &mut Window, p1: (f32, f32), p2: (f32, f32), color: Hsla, width: f32) {
    let mut builder = PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        miter_limit: 4.0,
    }));
    builder.move_to(point(px(p1.0), px(p1.1)));
    builder.line_to(point(px(p2.0), px(p2.1)));
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn render_rails(rails: Vec<(usize, usize, f32)>, width: f32, palette: ThemePalette) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
            let last_lane = lane_capacity(width).saturating_sub(1);
            for &(lane, color, alpha) in &rails {
                let x = bounds.left().as_f32() + lane_offset(lane, last_lane);
                let (top, bottom) = (bounds.top().as_f32(), bounds.bottom().as_f32());
                let color = with_alpha(lane_color(color, &palette), alpha);
                stroke_line(window, (x, top), (x, bottom), color, 2.0);
            }
        },
    )
    .w(px(width))
    .h_full()
    .flex_shrink_0()
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_commit_row(
    key: &ProjectKey,
    idx: usize,
    commit: &GitCommitSummary,
    graph_row: Option<GraphRow>,
    graph_width: f32,
    selected: bool,
    now_sec: i64,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let is_head = commit.refs.iter().any(|r| r.kind == GitRefKind::Head);
    let hover_bg = palette.fill_hover;
    let sel_key = key.clone();
    let sel_hash = commit.hash.clone();
    let has_refs = !commit.refs.is_empty();
    let row_height = commit_row_height(commit);

    let graph_el = match graph_row {
        Some(row) => render_graph_cell(row, graph_width, row_height, is_head, selected, *palette),
        None => div()
            .w(px(graph_width))
            .h(px(row_height))
            .into_any_element(),
    };

    let subject_line = div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_size(px(12.5))
        .font_weight(if selected || is_head {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::MEDIUM
        })
        .text_color(if commit.on_current || selected {
            palette.text_primary
        } else {
            palette.text_secondary
        })
        .child(commit.subject.clone());

    let refs_line = if has_refs {
        let mut line = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .min_w_0()
            .overflow_hidden();
        for git_ref in commit.refs.iter().take(3) {
            let (fg, bg) = ref_colors(git_ref.kind, palette);
            line = line.child(pill_badge(git_ref.name.clone(), fg, bg));
        }
        Some(line)
    } else {
        None
    };

    let meta_line = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(10.5))
                .text_color(palette.sys_blue)
                .child(short_hash(&commit.hash).to_owned()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .child(commit.author.clone()),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(palette.text_tertiary)
                .flex_shrink_0()
                .child(relative_time(commit.timestamp_sec, now_sec)),
        );

    div()
        .id(("git-commit-row", idx))
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .h(px(row_height))
        .pr(px(10.0))
        .rounded(px(9.0))
        .cursor_pointer()
        .when(selected, |el| {
            // An overlay, because a border of the row would move its rail out of line.
            el.bg(palette.sys_blue_soft).child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(9.0))
                    .border_1()
                    .border_color(with_alpha(palette.sys_blue, 0.30)),
            )
        })
        .when(!selected, |el| el.hover(move |s| s.bg(hover_bg)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.git_history_select_commit(&sel_key, sel_hash.clone(), cx);
        }))
        .child(graph_el)
        .child(
            div()
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(3.5))
                .flex_1()
                .min_w_0()
                .child(subject_line)
                .when_some(refs_line, |el, refs| el.child(refs))
                .child(meta_line),
        )
        .into_any_element()
}

/// Paints one row of the DAG commit graph using GPUI `canvas` + `PathBuilder` (vertical rails,
/// smooth cubic Bezier fork/merge edges, and commit node dot).
fn render_graph_cell(
    row: GraphRow,
    width_px: f32,
    height_px: f32,
    is_head: bool,
    selected: bool,
    palette: ThemePalette,
) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let h = f32::from(bounds.size.height);
            let mid_y = y0 + h * 0.5;
            let last_lane = lane_capacity(width_px).saturating_sub(1);
            let lane_x = |lane: usize| x0 + lane_offset(lane, last_lane);

            let stroke_curve =
                |window: &mut Window, from: (f32, f32), to: (f32, f32), color: Hsla| {
                    let mut builder =
                        PathBuilder::stroke(px(2.0)).with_style(PathStyle::Stroke(StrokeOptions {
                            line_width: 2.0,
                            line_cap: LineCap::Round,
                            line_join: LineJoin::Round,
                            miter_limit: 4.0,
                        }));
                    let cy = (from.1 + to.1) * 0.5;
                    builder.move_to(point(px(from.0), px(from.1)));
                    builder.cubic_bezier_to(
                        point(px(to.0), px(to.1)),
                        point(px(from.0), px(cy)),
                        point(px(to.0), px(cy)),
                    );
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, color);
                    }
                };

            // 1. Pass-through vertical rails
            for &(lane, col_idx) in &row.pass_through_rails {
                let x = lane_x(lane);
                stroke_line(
                    window,
                    (x, y0),
                    (x, y0 + h),
                    with_alpha(lane_color(col_idx, &palette), PASSING_ALPHA),
                    2.0,
                );
            }

            let cx_node = lane_x(row.commit_lane);
            let node_col = lane_color(row.color_idx, &palette);

            // 2. Vertical segments entering/leaving this commit node
            if row.connect_up {
                stroke_line(window, (cx_node, y0), (cx_node, mid_y), node_col, 2.0);
            }
            if row.connect_down {
                stroke_line(window, (cx_node, mid_y), (cx_node, y0 + h), node_col, 2.0);
            }

            // 3. Converging merge edges from top into this commit
            for edge in &row.edges_from_top {
                stroke_curve(
                    window,
                    (lane_x(edge.from_lane), y0),
                    (lane_x(edge.to_lane), mid_y),
                    lane_color(edge.color_idx, &palette),
                );
            }

            // 4. Branch-out / merge-parent curves from this commit downward
            for edge in &row.edges_to_bottom {
                stroke_curve(
                    window,
                    (lane_x(edge.from_lane), mid_y),
                    (lane_x(edge.to_lane), y0 + h),
                    lane_color(edge.color_idx, &palette),
                );
            }

            // 5. Commit dot (with outer halo for HEAD or selected commit)
            if is_head || selected {
                let halo_r = 7.0_f32;
                paint_circle(window, cx_node, mid_y, halo_r, with_alpha(node_col, 0.24));
            }
            paint_circle(window, cx_node, mid_y, 4.4, palette.sidebar_bg);
            paint_circle(window, cx_node, mid_y, 3.4, node_col);
        },
    )
    .w(px(width_px))
    .h(px(height_px))
    .flex_shrink_0()
    .into_any_element()
}

fn paint_circle(window: &mut Window, cx: f32, cy: f32, r: f32, fill: Hsla) {
    // 4-segment cubic Bezier circle approximation (`k = 0.55228475`).
    let k = r * 0.552_284_8;
    let mut b = PathBuilder::fill();
    b.move_to(point(px(cx), px(cy - r)));
    b.cubic_bezier_to(
        point(px(cx + r), px(cy)),
        point(px(cx + k), px(cy - r)),
        point(px(cx + r), px(cy - k)),
    );
    b.cubic_bezier_to(
        point(px(cx), px(cy + r)),
        point(px(cx + r), px(cy + k)),
        point(px(cx + k), px(cy + r)),
    );
    b.cubic_bezier_to(
        point(px(cx - r), px(cy)),
        point(px(cx - k), px(cy + r)),
        point(px(cx - r), px(cy + k)),
    );
    b.cubic_bezier_to(
        point(px(cx), px(cy - r)),
        point(px(cx - r), px(cy - k)),
        point(px(cx - k), px(cy - r)),
    );
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, fill);
    }
}

/// The commit summary, the diff toolbar, the diffs and the status bar.
#[allow(clippy::too_many_arguments)]
fn render_right_pane(
    key: &ProjectKey,
    hist: &ProjectGitHistory,
    layout: crate::files::diff::DiffLayout,
    place: GitPlace,
    width: f32,
    panes: &mut GitPanes,
    palette: &ThemePalette,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> Vec<AnyElement> {
    let mut parts = Vec::new();
    match hist.selected_detail() {
        Some(GitShowState::Ready(detail)) => {
            let picked = hist
                .file_filter
                .as_deref()
                .and_then(|path| detail.files.iter().position(|f| f.path == path));
            parts.push(render_commit_summary(
                key,
                hist,
                detail,
                place.utc_offset,
                width,
                palette,
                window,
                cx,
            ));
            let title = match picked {
                Some(index) => file_title(key, detail, index, palette, cx),
                None => vec![
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("全部文件（{}）", detail.files.len()))
                        .into_any_element(),
                ],
            };
            let switch = layout_switch("git-diff-layout", layout, width, palette, cx);
            parts.push(
                diff_toolbar(key, hist.list_open, palette, cx)
                    .children(title)
                    .child(switch)
                    .into_any_element(),
            );
            parts.push(if detail.files.is_empty() {
                center_state("此提交没有文件差异", "", None, palette)
            } else {
                let diffs = panes.diffs(detail);
                let (files, head) = match picked {
                    Some(index) => (vec![diffs[index].clone()], None),
                    None => (diffs.to_vec(), Some(card_head(key, detail, palette))),
                };
                let area = DiffArea {
                    id: format!(
                        "{}:{}",
                        detail.hash,
                        hist.file_filter.as_deref().unwrap_or("")
                    ),
                    files,
                    head,
                    layout: layout.fitted(width),
                    width,
                };
                panes.diff.render(area, palette, window, cx)
            });
        }
        other => {
            let (title, detail) = match other {
                Some(GitShowState::Loading) => ("正在读取提交改动…", ""),
                Some(GitShowState::Error(err)) => ("无法读取提交详情", err.as_str()),
                _ => ("选择左侧提交以查看改动", ""),
            };
            parts.push(diff_toolbar(key, hist.list_open, palette, cx).into_any_element());
            parts.push(center_state(title, detail, None, palette));
        }
    }

    let status_left = match hist.selected_hash.as_deref().map(short_hash) {
        Some(sh) => format!("git show {sh} · 只读历史浏览 · 协议 v5"),
        None => "只读 Git 历史 · 协议 v5".to_owned(),
    };
    let host_label = place.host_label;
    let status_right = match place.branch.filter(|b| !b.is_empty()) {
        Some(b) => format!("{host_label} · {} ({b})", key.name()),
        None => format!("{host_label} · {}", key.name()),
    };
    parts.push(
        div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .h(px(26.0))
            .px(px(12.0))
            .bg(palette.surface_1)
            .border_t_1()
            .border_color(palette.hairline)
            .text_size(px(10.5))
            .text_color(palette.text_tertiary)
            .child(status_left)
            .child(div().font_family(theme::FONT_MONO).child(status_right))
            .into_any_element(),
    );
    parts
}

#[allow(clippy::too_many_arguments)]
fn render_commit_summary(
    key: &ProjectKey,
    hist: &ProjectGitHistory,
    detail: &GitShowResult,
    utc_offset: i32,
    width: f32,
    palette: &ThemePalette,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let (added, removed) = totals(detail);
    let time = format_datetime(detail.timestamp_sec * 1000, utc_offset);
    let hash = detail.hash.clone();
    let mut hash_hint = format!("点击复制完整 Hash：{hash}");
    if !detail.parents.is_empty() {
        let parents: Vec<&str> = detail.parents.iter().map(|p| short_hash(p)).collect();
        hash_hint += &format!("（父提交：{}）", parents.join("、"));
    }
    let title = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .id("git-copy-full-hash")
                .flex_shrink_0()
                .px(px(7.0))
                .py(px(1.0))
                .rounded(px(5.0))
                .bg(palette.sys_blue_soft)
                .font_family(theme::FONT_MONO)
                .text_size(px(11.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.sys_blue)
                .cursor_pointer()
                .tooltip(text_tooltip(hash_hint, palette))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(hash.clone()));
                    this.git_history_toast(format!("已复制完整 Hash：{}", short_hash(&hash)), cx);
                }))
                .child(short_hash(&detail.hash).to_owned()),
        )
        .child(
            div()
                .id("git-commit-title")
                .flex_1()
                .min_w(px(180.0))
                .truncate()
                .text_size(px(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .tooltip(text_tooltip(detail.subject.clone(), palette))
                .child(detail.subject.clone()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .gap(px(10.0))
                .text_size(px(11.5))
                .text_color(palette.text_secondary)
                .whitespace_nowrap()
                .child(format!("{} · {time}", detail.author))
                .children(change_counts(added, removed, palette))
                .child(diffstat_bar(added, removed, 54.0, palette)),
        )
        .when(detail.truncated, |el| {
            el.child(pill_badge(
                "Diff 超出 2 MiB 已截断",
                palette.sys_orange,
                palette.sys_orange_soft,
            ))
        });

    let body = detail.body.as_deref().map(str::trim);
    let body = body.filter(|s| !s.is_empty()).map(|body| {
        let folds = visual_lines(body, width - 2.0 * SUMMARY_PAD, window) > BODY_LINES;
        let open = hist.body_open;
        let key = key.clone();
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(2.0))
            .pt(px(6.0))
            .child(
                div()
                    .id("git-commit-body")
                    .w_full()
                    .text_size(px(BODY_FONT_SIZE))
                    .line_height(px(BODY_LINE_HEIGHT))
                    .text_color(palette.text_secondary)
                    .map(|el| {
                        if open {
                            el.max_h(px(12.0 * BODY_LINE_HEIGHT)).overflow_y_scroll()
                        } else {
                            el.max_h(px(BODY_LINES as f32 * BODY_LINE_HEIGHT))
                                .overflow_hidden()
                        }
                    })
                    .child(body.to_owned()),
            )
            .when(folds, |el| {
                el.child(
                    div()
                        .id("git-commit-body-toggle")
                        .cursor_pointer()
                        .text_size(px(11.0))
                        .text_color(palette.sys_blue)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.git_history_update_view(
                                &key,
                                |view| view.body_open = !view.body_open,
                                cx,
                            );
                        }))
                        .child(if open { "收起说明" } else { "展开说明" }),
                )
            })
    });
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .px(px(SUMMARY_PAD))
        .pt(px(11.0))
        .pb(px(10.0))
        .bg(palette.surface_1)
        .border_b_1()
        .border_color(palette.hairline)
        .child(title)
        .children(body)
        .into_any_element()
}

/// Lines `text` takes when wrapped to `width`.
fn visual_lines(text: &str, width: f32, window: &Window) -> usize {
    let run = TextRun {
        len: text.len(),
        font: gpui::font(theme::FONT_UI),
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text = SharedString::from(text.to_owned());
    window
        .text_system()
        .shape_text(text, px(BODY_FONT_SIZE), &[run], Some(px(width)), None)
        .map_or(1, |lines| {
            lines.iter().map(|l| l.wrap_boundaries().len() + 1).sum()
        })
}

/// The bar above the diffs, with the button that shows and hides the commit list.
fn diff_toolbar(
    key: &ProjectKey,
    list_open: bool,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> gpui::Div {
    let key = key.clone();
    let hover_bg = palette.fill_active;
    let hint = if list_open {
        "收起提交列表"
    } else {
        "展开提交列表"
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(9.0))
        .h(px(38.0))
        .px(px(10.0))
        .bg(palette.surface_2)
        .border_b_1()
        .border_color(palette.hairline)
        .text_size(px(11.5))
        .text_color(palette.text_secondary)
        .child(
            div()
                .id("git-toggle-list")
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .w(px(26.0))
                .h(px(24.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(text_tooltip(hint, palette))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.git_history_update_view(&key, |view| view.list_open = !view.list_open, cx);
                }))
                .child(
                    svg()
                        .path(icons::SIDEBAR)
                        .size(px(15.0))
                        .text_color(palette.text_secondary),
                ),
        )
}

/// A file's status, path, counts and "insert path", for the toolbar or a card.
fn file_title(
    key: &ProjectKey,
    detail: &GitShowResult,
    index: usize,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> Vec<AnyElement> {
    let file = &detail.files[index];
    let title = FileTitle {
        status: file.status,
        path: file.path.clone(),
        added: file.added,
        removed: file.removed,
        reference: commit_reference(detail, Some(&file.path)),
    };
    title.render(index, &key.host, palette, cx)
}

struct FileTitle {
    status: GitCommitFileStatus,
    path: String,
    added: u32,
    removed: u32,
    reference: String,
}

impl FileTitle {
    fn render(
        &self,
        index: usize,
        host: &str,
        palette: &ThemePalette,
        cx: &mut Context<TarmacAppView>,
    ) -> Vec<AnyElement> {
        let (letter, color) = file_status_meta(self.status, palette);
        let (hover_bg, hover_fg) = (palette.fill_active, palette.text_primary);
        let (host, reference) = (host.to_owned(), self.reference.clone());
        let mut parts = vec![
            pill_badge(letter, color, with_alpha(color, 0.16)),
            div()
                .id(("git-file-title", index))
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme::FONT_MONO)
                .text_size(px(12.0))
                .text_color(palette.text_primary)
                .tooltip(text_tooltip(self.path.clone(), palette))
                .child(self.path.clone())
                .into_any_element(),
        ];
        parts.extend(change_counts(self.added, self.removed, palette));
        parts.push(
            div()
                .id(("git-insert-file-ref", index))
                .flex_shrink_0()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .text_size(px(11.0))
                .text_color(palette.text_secondary)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.git_history_insert_reference(&host, reference.clone(), cx);
                }))
                .child("插入路径")
                .into_any_element(),
        );
        parts
    }
}

/// Renders the header of each file card.
fn card_head(key: &ProjectKey, detail: &GitShowResult, palette: &ThemePalette) -> CardHead {
    let titles: Vec<FileTitle> = detail
        .files
        .iter()
        .map(|file| FileTitle {
            status: file.status,
            path: file.path.clone(),
            added: file.added,
            removed: file.removed,
            reference: commit_reference(detail, Some(&file.path)),
        })
        .collect();
    let (host, pal) = (key.host.clone(), *palette);
    Rc::new(move |index, cx| {
        div()
            .size_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .bg(pal.surface_2)
            .rounded_t(px(9.0))
            .border_b_1()
            .border_color(pal.hairline)
            .children(titles[index].render(index, &host, &pal, cx))
            .into_any_element()
    })
}

/// Where lane `lane` runs in the graph column. The column fits a capped number of lanes; further
/// lanes share its last one instead of painting over the commit text.
fn lane_offset(lane: usize, last_lane: usize) -> f32 {
    GRAPH_LEFT_PAD + lane.min(last_lane) as f32 * LANE_SPACING
}

fn graph_width_for(lanes: usize) -> f32 {
    (GRAPH_LEFT_PAD * 2.0 + (lanes as f32 - 1.0) * LANE_SPACING).max(28.0)
}

/// Lanes that fit a graph column `width` wide (at least one).
fn lane_capacity(width: f32) -> usize {
    (((width - GRAPH_LEFT_PAD * 2.0) / LANE_SPACING)
        .max(0.0)
        .floor() as usize
        + 1)
    .min(MAX_GRAPH_LANES)
}

fn center_state(
    title: &str,
    detail: &str,
    action: Option<AnyElement>,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p(px(24.0))
        .bg(palette.win_bg)
        .child(
            div()
                .text_size(px(14.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(title.to_owned()),
        )
        .when(!detail.is_empty(), |el| {
            el.child(
                div()
                    .text_size(px(12.0))
                    .text_color(palette.text_secondary)
                    .child(detail.to_owned()),
            )
        })
        .when_some(action, |el, btn| el.child(btn))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_history::graph::layout_graph;

    #[test]
    fn lanes_beyond_the_column_share_its_last_lane() {
        for lanes in 1..=MAX_GRAPH_LANES {
            assert_eq!(lane_capacity(graph_width_for(lanes)), lanes);
        }
        let width = graph_width_for(MAX_GRAPH_LANES);
        let last = GRAPH_LEFT_PAD + (lane_capacity(width) - 1) as f32 * LANE_SPACING;
        assert!(last <= width - GRAPH_LEFT_PAD);
    }

    fn commit(hash: &str, parents: &[&str]) -> GitCommitSummary {
        GitCommitSummary {
            hash: hash.to_owned(),
            parents: parents.iter().map(|p| (*p).to_owned()).collect(),
            refs: Vec::new(),
            author: "Jane Doe".to_owned(),
            timestamp_sec: 1_700_000_000,
            subject: format!("commit {hash}"),
            on_current: true,
        }
    }

    /// Three branches that fork and merge, with `selected` read and `files` files in it.
    fn history(selected: &str, files: usize) -> ProjectGitHistory {
        let mut hist = ProjectGitHistory::new();
        hist.commits = vec![
            commit("m2", &["a2", "c1"]),
            commit("c1", &["m1"]),
            commit("a2", &["m1"]),
            commit("m1", &["a1", "b1"]),
            commit("b1", &["root"]),
            commit("a1", &["root"]),
            commit("root", &[]),
        ];
        hist.graph = layout_graph(&hist.commits, false);
        hist.selected_hash = Some(selected.to_owned());
        let file = |i: usize| GitShowFile {
            path: format!("src/f{i}.rs"),
            status: GitCommitFileStatus::M,
            added: 2,
            removed: 1,
            diff: "@@ -1 +1,2 @@\n-a\n+b\n+c\n".to_owned(),
            binary: false,
            truncated: false,
        };
        let detail = GitShowResult {
            hash: selected.to_owned(),
            parents: Vec::new(),
            author: "Jane Doe".to_owned(),
            timestamp_sec: 1_700_000_000,
            subject: String::new(),
            body: None,
            files: (0..files).map(file).collect(),
            truncated: false,
        };
        hist.details
            .insert(selected.to_owned(), GitShowState::Ready(detail));
        hist
    }

    #[test]
    fn files_are_listed_under_the_selected_commit() {
        let mut hist = history("c1", 2);
        let files = [
            ListRow::Commit(0),
            ListRow::Commit(1),
            ListRow::AllFiles(1),
            ListRow::File(1, 0),
            ListRow::File(1, 1),
            ListRow::Commit(2),
        ];
        assert_eq!(list_rows(&hist)[..6], files);
        assert_eq!(list_rows(&hist).len(), 7 + 3);

        hist.files_open = false;
        hist.next_after = Some("root".to_owned());
        let rows = list_rows(&hist);
        assert_eq!((rows.len(), rows[7]), (8, ListRow::LoadMore));

        // More files than are shown at first add a row that shows them all.
        let mut hist = history("c1", 12);
        assert_eq!(list_rows(&hist)[13], ListRow::MoreFiles(1));
        assert_eq!(list_rows(&hist).len(), 7 + 1 + 10 + 1);
        hist.all_files = true;
        assert_eq!(list_rows(&hist).len(), 7 + 1 + 12);
        // A commit without files lists nothing.
        assert_eq!(list_rows(&history("c1", 0)).len(), 7);
    }

    #[test]
    fn graph_lines_run_through_the_listed_files_into_the_next_commit() {
        let hist = history("m2", 1);
        for pair in hist.graph.windows(2) {
            let below = rails_below(&pair[0]);
            let lanes: Vec<(usize, usize)> = below.iter().map(|&(l, c, _)| (l, c)).collect();
            assert_eq!(lanes, pair[1].incoming_rails);
        }
        // Under "c1" the line of "a2" only passes by, and its own leads on to "m1".
        let below = rails_below(&hist.graph[1]);
        assert_eq!(below.len(), 2);
        assert_eq!((below[0].2, below[1].2), (PASSING_ALPHA, 1.0));
        assert!(rails_below(hist.graph.last().unwrap()).is_empty());
    }

    #[test]
    fn a_file_without_lines_says_why() {
        let hist = history("m2", 1);
        let Some(GitShowState::Ready(detail)) = hist.selected_detail() else {
            unreachable!()
        };
        let file = detail.files[0].clone();
        let note = |change: fn(&mut GitShowFile)| {
            let mut file = file.clone();
            change(&mut file);
            let shown = diff_file(&file);
            (shown.diff.lines.len(), shown.note)
        };
        assert_eq!(note(|_| ()), (4, None));
        let (lines, cut) = note(|f| f.truncated = true);
        assert!(lines == 4 && cut.unwrap().contains("仅展示前一部分"));
        assert!(note(|f| f.binary = true).1.unwrap().contains("二进制"));
        assert!(note(|f| f.diff.clear()).1.unwrap().contains("模式变更"));
        let (lines, cut) = note(|f| (f.truncated, f.diff) = (true, String::new()));
        assert!(lines == 0 && cut.unwrap().contains("过大"));
    }

    #[test]
    fn diffs_are_parsed_once_per_commit() {
        let hist = history("m2", 2);
        let Some(GitShowState::Ready(detail)) = hist.selected_detail() else {
            unreachable!()
        };
        let mut panes = GitPanes::new();
        let first = panes.diffs(detail)[1].diff.clone();
        assert!(Arc::ptr_eq(&first, &panes.diffs(detail)[1].diff));
        let mut other = detail.clone();
        other.hash = "a2".to_owned();
        assert!(!Arc::ptr_eq(&first, &panes.diffs(&other)[1].diff));
    }
}
