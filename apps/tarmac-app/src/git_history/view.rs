//! Read-only Git History two-pane GPUI view: left multi-lane DAG commit graph + right commit
//! metadata, file filter chips, grouped unified diffs and session reference insertion.

use gpui::{
    AnyElement, Bounds, Context, Hsla, LineCap, LineJoin, MouseButton, PathBuilder, PathStyle,
    Pixels, SharedString, StrokeOptions, Window, canvas, div, point, prelude::*, px,
};
use tarmac_proto::{GitCommitFileStatus, GitCommitSummary, GitRefKind, GitShowFile, GitShowResult};

use super::graph::GraphRow;
use super::model::{
    GitLogState, GitScope, GitShowState, ProjectGitHistory, commit_reference, relative_time,
    short_hash,
};
use crate::app::TarmacAppView;
use crate::files::{
    ProjectKey,
    diff::{LineKind, parse_unified},
};
use crate::theme::{self, ThemePalette, with_alpha};
use crate::time::{format_datetime, now_ms};
use crate::widgets::{
    bars::diffstat_bar,
    chrome::{inset_group, pill_badge, segmented_control},
};

const COMMIT_ROW_HEIGHT_PLAIN: f32 = 52.0;
const COMMIT_ROW_HEIGHT_WITH_REFS: f32 = 70.0;
const LANE_SPACING: f32 = 16.0;
const GRAPH_LEFT_PAD: f32 = 12.0;
/// Lanes the graph column is sized for.
const MAX_GRAPH_LANES: usize = 8;
/// Diff rows of one file card.
const FILE_ROW_LIMIT: usize = 600;
/// Diff rows of one commit across its file cards; later cards stay collapsed until their filter
/// chip is picked.
const COMMIT_ROW_BUDGET: usize = 1500;
/// `diff --git`, mode, `index`, `---` and `+++` lines that may precede the first hunk.
const DIFF_HEADER_LINES: usize = 8;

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

pub fn render_for(
    key: &ProjectKey,
    state: &crate::state::AppState,
    history: Option<&ProjectGitHistory>,
    host_label: &str,
    branch: Option<&str>,
    utc_offset: i32,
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

    let left = render_left_pane(key, hist, &palette, cx);
    let right = render_right_pane(key, hist, host_label, branch, utc_offset, &palette, cx);

    div()
        .id("git-history-body")
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(palette.win_bg)
        .child(left)
        .child(right)
        .into_any_element()
}

fn render_left_pane(
    key: &ProjectKey,
    hist: &ProjectGitHistory,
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

    let now_sec = now_ms() / 1000;
    let mut rows = div()
        .id("git-commit-list")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(px(6.0))
        .py(px(4.0))
        .gap(px(2.0));

    if hist.commits.is_empty() {
        rows = rows.child(
            div()
                .p(px(16.0))
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child("当前分支暂无提交记录"),
        );
    } else {
        for (idx, commit) in hist.commits.iter().enumerate() {
            let graph_row = hist.graph.get(idx).cloned();
            let selected = hist.selected_hash.as_deref() == Some(commit.hash.as_str());
            rows = rows.child(render_commit_row(
                key,
                idx,
                commit,
                graph_row,
                graph_width,
                selected,
                now_sec,
                palette,
                cx,
            ));
        }
    }

    if hist.next_after.is_some() {
        let more_key = key.clone();
        let hover_bg = palette.fill_hover;
        rows = rows.child(
            div()
                .id("git-load-more")
                .mx(px(6.0))
                .my(px(8.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .bg(palette.surface_1)
                .border_1()
                .border_color(palette.hairline)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(if hist.loading_more {
                    palette.text_tertiary
                } else {
                    palette.sys_blue
                })
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.git_history_load_more(&more_key, cx);
                }))
                .child(if hist.loading_more {
                    "正在加载更多提交…"
                } else {
                    "加载更多提交"
                }),
        );
    }

    div()
        .flex()
        .flex_col()
        .w(px(380.0))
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
        .child(rows)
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
    let row_height = if has_refs {
        COMMIT_ROW_HEIGHT_WITH_REFS
    } else {
        COMMIT_ROW_HEIGHT_PLAIN
    };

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
        .flex()
        .flex_row()
        .items_center()
        .h(px(row_height))
        .pr(px(10.0))
        .rounded(px(9.0))
        .cursor_pointer()
        .when(selected, |el| {
            el.bg(palette.sys_blue_soft)
                .border_1()
                .border_color(with_alpha(palette.sys_blue, 0.30))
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
            // The column fits a capped number of lanes; further lanes share its last one instead
            // of painting over the commit text.
            let last_lane = lane_capacity(width_px).saturating_sub(1);
            let lane_x =
                |lane: usize| x0 + GRAPH_LEFT_PAD + lane.min(last_lane) as f32 * LANE_SPACING;

            let stroke_line =
                |window: &mut Window, p1: (f32, f32), p2: (f32, f32), color: Hsla, width: f32| {
                    let mut builder = PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(
                        StrokeOptions {
                            line_width: width,
                            line_cap: LineCap::Round,
                            line_join: LineJoin::Round,
                            miter_limit: 4.0,
                        },
                    ));
                    builder.move_to(point(px(p1.0), px(p1.1)));
                    builder.line_to(point(px(p2.0), px(p2.1)));
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, color);
                    }
                };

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
                    with_alpha(lane_color(col_idx, &palette), 0.72),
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

fn render_right_pane(
    key: &ProjectKey,
    hist: &ProjectGitHistory,
    host_label: &str,
    branch: Option<&str>,
    utc_offset: i32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let selected_short = hist.selected_hash.as_deref().map(short_hash);
    let content = match hist.selected_detail() {
        None => center_state("选择左侧提交以查看改动", "", None, palette),
        Some(GitShowState::Loading) => center_state("正在读取提交改动…", "", None, palette),
        Some(GitShowState::Error(err)) => center_state("无法读取提交详情", err, None, palette),
        Some(GitShowState::Ready(detail)) => render_commit_detail(
            key,
            detail,
            hist.file_filter.as_deref(),
            utc_offset,
            palette,
            cx,
        ),
    };

    let status_left = match selected_short {
        Some(sh) => format!("git show {sh} · 只读历史浏览 · 协议 v5"),
        None => "只读 Git 历史 · 协议 v5".to_owned(),
    };
    let status_right = match branch.filter(|b| !b.is_empty()) {
        Some(b) => format!("{host_label} · {} ({b})", key.name()),
        None => format!("{host_label} · {}", key.name()),
    };

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .child(content)
        .child(
            div()
                .flex()
                .flex_row()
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
                .child(div().font_family(theme::FONT_MONO).child(status_right)),
        )
        .into_any_element()
}

fn render_commit_detail(
    key: &ProjectKey,
    detail: &GitShowResult,
    file_filter: Option<&str>,
    utc_offset: i32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let total_added: u32 = detail.files.iter().map(|f| f.added).sum();
    let total_removed: u32 = detail.files.iter().map(|f| f.removed).sum();
    let full_hash = detail.hash.clone();
    let hover_bg = palette.fill_hover;

    let formatted_time = format_datetime(detail.timestamp_sec * 1000, utc_offset);

    let mut header_card = inset_group(palette).p(px(14.0)).gap(px(8.0)).child(
        div()
            .text_size(px(15.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(palette.text_primary)
            .child(detail.subject.clone()),
    );

    if let Some(body) = detail
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        header_card = header_card.child(
            div()
                .p(px(9.0))
                .rounded(px(8.0))
                .bg(palette.surface_2)
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(body.to_owned()),
        );
    }

    let hash_for_copy = full_hash.clone();
    header_card = header_card.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(10.0))
            .text_size(px(11.5))
            .child(
                div()
                    .id("git-copy-full-hash")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(8.0))
                    .py(px(2.5))
                    .rounded(px(6.0))
                    .bg(palette.pill_bg)
                    .border_1()
                    .border_color(palette.pill_border)
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.0))
                    .text_color(palette.sys_blue)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                            hash_for_copy.clone(),
                        ));
                        this.git_history_toast(
                            format!("已复制完整 Hash：{}", short_hash(&hash_for_copy)),
                            cx,
                        );
                    }))
                    .child(full_hash),
            )
            .child(
                div()
                    .text_color(palette.text_secondary)
                    .child(detail.author.clone()),
            )
            .child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_color(palette.text_tertiary)
                    .child(formatted_time),
            )
            .when(!detail.parents.is_empty(), |el| {
                let parents: Vec<&str> = detail.parents.iter().map(|p| short_hash(p)).collect();
                el.child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child(format!("父提交：{}", parents.join(", "))),
                )
            }),
    );

    header_card = header_card.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .pt(px(2.0))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(palette.text_secondary)
                    .child(format!("{} 个文件变更", detail.files.len())),
            )
            .child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.sys_green)
                    .child(format!("+{total_added}")),
            )
            .child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.sys_red)
                    .child(format!("-{total_removed}")),
            )
            .child(diffstat_bar(total_added, total_removed, 72.0, palette))
            .when(detail.truncated, |el| {
                el.child(pill_badge(
                    "Diff 超出 2 MiB 已截断",
                    palette.sys_orange,
                    palette.sys_orange_soft,
                ))
            }),
    );

    // File filter chips
    let all_key = key.clone();
    let mut chips = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .child(filter_chip(
            "git-chip-all".into(),
            format!("全部文件 ({})", detail.files.len()),
            None,
            file_filter.is_none(),
            palette,
            cx.listener(move |this, _, _, cx| {
                this.git_history_set_filter(&all_key, None, cx);
            }),
        ));

    for (idx, file) in detail.files.iter().enumerate() {
        let (st_label, st_col) = file_status_meta(file.status, palette);
        let active = file_filter == Some(file.path.as_str());
        let fk = key.clone();
        let fp = file.path.clone();
        let short_name = file
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&file.path)
            .to_owned();
        chips = chips.child(filter_chip(
            SharedString::from(format!("git-chip-{idx}")),
            short_name,
            Some((st_label, st_col)),
            active,
            palette,
            cx.listener(move |this, _, _, cx| {
                let next = if active { None } else { Some(fp.clone()) };
                this.git_history_set_filter(&fk, next, cx);
            }),
        ));
    }

    // Grouped per-file diffs
    let mut diffs = div().flex().flex_col().gap(px(12.0));
    let visible_files: Vec<&GitShowFile> = detail
        .files
        .iter()
        .filter(|f| file_filter.is_none_or(|flt| flt == f.path))
        .collect();

    if visible_files.is_empty() {
        diffs = diffs.child(
            div()
                .p(px(16.0))
                .rounded(px(11.0))
                .bg(palette.surface_1)
                .border_1()
                .border_color(palette.hairline)
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child("此提交没有文件差异"),
        );
    } else {
        let mut budget = COMMIT_ROW_BUDGET;
        for (idx, file) in visible_files.into_iter().enumerate() {
            let (card, used) = render_file_diff_card(key, detail, idx, file, budget, palette, cx);
            budget = budget.saturating_sub(used);
            diffs = diffs.child(card);
        }
    }

    div()
        .id("git-detail-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(14.0))
        .gap(px(12.0))
        .child(header_card)
        .when(!detail.files.is_empty(), |el| el.child(chips))
        .child(diffs)
        .into_any_element()
}

fn filter_chip(
    id: SharedString,
    label: String,
    badge: Option<(&'static str, Hsla)>,
    active: bool,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let hover_bg = palette.fill_hover;
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .px(px(9.0))
        .py(px(3.5))
        .rounded(px(999.0))
        .bg(if active {
            palette.sys_blue_soft
        } else {
            palette.pill_bg
        })
        .border_1()
        .border_color(if active {
            with_alpha(palette.sys_blue, 0.38)
        } else {
            palette.pill_border
        })
        .text_size(px(11.0))
        .text_color(if active {
            palette.sys_blue
        } else {
            palette.text_secondary
        })
        .cursor_pointer()
        .when(!active, |el| el.hover(move |s| s.bg(hover_bg)))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(on_click)
        .when_some(badge, |el, (st, col)| {
            el.child(
                div()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(10.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(col)
                    .child(st),
            )
        })
        .child(label)
        .into_any_element()
}

/// Renders one file's diff card with at most `row_budget` diff rows; returns the card and the rows
/// it used. A card without budget left stays collapsed to its header.
fn render_file_diff_card(
    key: &ProjectKey,
    detail: &GitShowResult,
    idx: usize,
    file: &GitShowFile,
    row_budget: usize,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> (AnyElement, usize) {
    let (st_label, st_col) = file_status_meta(file.status, palette);
    let cite = commit_reference(detail, Some(&file.path));
    let host_id = key.host.clone();
    let hover_bg = palette.fill_hover;

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .bg(palette.surface_2)
        .border_b_1()
        .border_color(palette.hairline)
        .child(pill_badge(st_label, st_col, with_alpha(st_col, 0.16)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(theme::FONT_MONO)
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .child(file.path.clone()),
        )
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(11.0))
                .text_color(palette.sys_green)
                .child(format!("+{}", file.added)),
        )
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(11.0))
                .text_color(palette.sys_red)
                .child(format!("-{}", file.removed)),
        )
        .child(diffstat_bar(file.added, file.removed, 48.0, palette))
        .child(
            div()
                .id(("git-insert-file-ref", idx))
                .px(px(7.0))
                .py(px(2.5))
                .rounded(px(6.0))
                .text_size(px(10.5))
                .text_color(palette.text_secondary)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.git_history_insert_reference(&host_id, cite.clone(), cx);
                }))
                .child("插入路径"),
        );

    let mut card = inset_group(palette).child(header);

    if file.binary {
        card = card.child(
            div()
                .px(px(12.0))
                .py(px(10.0))
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child("二进制文件变更，不展示文本差异"),
        );
        return (card.into_any_element(), 0);
    }
    if row_budget == 0 {
        card = card.child(
            div()
                .px(px(12.0))
                .py(px(10.0))
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child("此提交改动较多，该文件差异已折叠；点击上方文件芯片单独查看"),
        );
        return (card.into_any_element(), 0);
    }

    // Parses only the lines that can be shown, so a huge diff is not re-parsed whole on every
    // render.
    let limit = FILE_ROW_LIMIT.min(row_budget);
    let (shown, cut) = leading_lines(&file.diff, limit + DIFF_HEADER_LINES);
    let parsed = parse_unified(shown);
    if parsed.lines.is_empty() {
        card = card.child(
            div()
                .px(px(12.0))
                .py(px(10.0))
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child(if file.truncated {
                    "差异过大已截断"
                } else {
                    "无文本行差异（可能是模式变更或空文件）"
                }),
        );
        return (card.into_any_element(), 0);
    }

    let mut lines_box = div()
        .flex()
        .flex_col()
        .py(px(4.0))
        .font_family(theme::FONT_MONO)
        .text_size(px(12.0));

    let used = parsed.lines.len().min(limit);
    for line in parsed.lines.iter().take(limit) {
        let (mark, fg, bg, gutter) = match line.kind {
            LineKind::Added => (
                "+",
                palette.diff_add_fg,
                Some(palette.diff_add_bg),
                palette.sys_green,
            ),
            LineKind::Removed => (
                "−",
                palette.diff_del_fg,
                Some(palette.diff_del_bg),
                palette.sys_red,
            ),
            LineKind::Same => (" ", palette.text_primary, None, gpui::transparent_black()),
            LineKind::Gap => (
                "⋯",
                palette.diff_hunk_fg,
                Some(palette.diff_hunk_bg),
                gpui::transparent_black(),
            ),
        };
        let num = |n: Option<usize>| {
            div()
                .w(px(40.0))
                .flex_shrink_0()
                .pr(px(8.0))
                .flex()
                .justify_end()
                .text_size(px(10.5))
                .text_color(palette.text_tertiary)
                .child(n.map(|v| v.to_string()).unwrap_or_default())
        };
        lines_box = lines_box.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_h(px(19.0))
                .border_l(px(3.0))
                .border_color(gutter)
                .when_some(bg, |el, bg| el.bg(bg))
                .child(num(line.old))
                .child(num(line.new))
                .child(div().w(px(16.0)).flex_shrink_0().text_color(fg).child(mark))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_color(fg)
                        .child(SharedString::from(line.text.clone())),
                ),
        );
    }

    if parsed.lines.len() > limit || cut || file.truncated {
        lines_box = lines_box.child(
            div()
                .px(px(12.0))
                .py(px(6.0))
                .text_size(px(11.0))
                .text_color(palette.sys_orange)
                .child("差异较长，仅展示前一部分内容"),
        );
    }

    (card.child(lines_box).into_any_element(), used)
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

/// The first `n` lines of `text` (ending at a newline) and whether anything was left out.
fn leading_lines(text: &str, n: usize) -> (&str, bool) {
    match text.match_indices('\n').nth(n.saturating_sub(1)) {
        Some((at, _)) if at + 1 < text.len() => (&text[..at + 1], true),
        _ => (text, false),
    }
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

    #[test]
    fn lanes_beyond_the_column_share_its_last_lane() {
        for lanes in 1..=MAX_GRAPH_LANES {
            assert_eq!(lane_capacity(graph_width_for(lanes)), lanes);
        }
        let width = graph_width_for(MAX_GRAPH_LANES);
        let last = GRAPH_LEFT_PAD + (lane_capacity(width) - 1) as f32 * LANE_SPACING;
        assert!(last <= width - GRAPH_LEFT_PAD);
    }

    #[test]
    fn only_the_shown_lines_of_a_diff_are_kept_for_parsing() {
        assert_eq!(leading_lines("a\nb\nc\n", 2), ("a\nb\n", true));
        assert_eq!(leading_lines("a\nb\n", 2), ("a\nb\n", false));
        assert_eq!(leading_lines("a\nb", 5), ("a\nb", false));
        let diff = format!("@@ -1,900 +1,900 @@\n{}", " x\n".repeat(900));
        let (shown, cut) = leading_lines(&diff, FILE_ROW_LIMIT + DIFF_HEADER_LINES);
        assert!(cut);
        assert!(parse_unified(shown).lines.len() > FILE_ROW_LIMIT);
    }
}
