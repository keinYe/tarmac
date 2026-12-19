//! Xcode-style right Inspector panel (`docs/app-rust-spec.md` §10.4): segmented switcher between
//! prompt input history and graphical diagnostics / Context / Token / Quota meters.

pub mod model;

use std::collections::HashSet;

use gpui::{AnyElement, Context, Window, div, prelude::*, px, svg};

use crate::app::TarmacAppView;
use crate::remote::config::LOCAL_HOST;
use crate::sidebar::icons;
use crate::state::InspectorTab;
use crate::theme::{self, ThemePalette, with_alpha};
use crate::time::now_ms;
use crate::titlebar::model::{format_compact_tokens, format_grouped};
use crate::widgets::{
    bars::{capsule_bar, effort_color, effort_meter, segmented_bar},
    chrome::{inset_group, pill_badge, segmented_control},
    context_color, quota_color,
};
use model::{InspectorModel, inspector_model};

const RECORD_PREVIEW_CHARS: usize = 96;

fn preview_record_text(text: &str) -> (String, bool) {
    let normalized = text.replace('\r', "");
    let first_line_break = normalized.find('\n');
    let mut out = String::new();
    let mut truncated = false;
    for (count, ch) in normalized.chars().enumerate() {
        if ch == '\n' || count >= RECORD_PREVIEW_CHARS {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    if first_line_break.is_some() && !truncated {
        truncated = true;
    }
    if truncated {
        out.push('…');
    }
    (out, truncated)
}

pub fn render(
    state: &crate::state::AppState,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let host_id = state.selected_host_id();
    let curr_sys = if host_id == LOCAL_HOST {
        state.curr_system.as_ref()
    } else {
        state
            .remote_system
            .get(host_id)
            .and_then(|(_, c)| c.as_ref())
    };
    let utc_offset = curr_sys.and_then(|s| s.utc_offset).unwrap_or(0);
    let mut model = inspector_model(state.selected_session(), now_ms(), utc_offset);
    if host_id != LOCAL_HOST
        && let Some(host) = state.host_view(host_id)
    {
        model.history.diagnostics.insert(
            0,
            (
                "主机",
                format!("{} ({})", host.config.name, host.config.address),
            ),
        );
    }

    let tab = state.inspector_tab;
    let body = match tab {
        InspectorTab::History => {
            render_history_tab(&model, &state.expanded_history_ids, &palette, cx)
        }
        InspectorTab::Diagnostics => render_diagnostics_tab(&model, &palette),
    };

    let app = cx.entity();
    let tabs = segmented_control(
        "inspector-tabs",
        &[
            ("输入记录", tab == InspectorTab::History),
            ("诊断与配额", tab == InspectorTab::Diagnostics),
        ],
        &palette,
        move |idx, _, cx| {
            let next = if idx == 0 {
                InspectorTab::History
            } else {
                InspectorTab::Diagnostics
            };
            app.update(cx, |this, cx| this.set_inspector_tab(next, cx));
        },
    );

    let hover_bg = palette.fill_hover;
    let hover_fg = palette.text_primary;

    div()
        .id("inspector-panel")
        .flex()
        .flex_col()
        .w(px(theme::RIGHT_PANEL_WIDTH))
        .h_full()
        .bg(palette.inspector_bg)
        .border_l_1()
        .border_color(palette.hairline)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(9.0))
                .border_b_1()
                .border_color(palette.hairline)
                .child(div().flex_1().min_w_0().child(tabs))
                .child(
                    div()
                        .id("close-history-btn")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(26.0))
                        .flex_shrink_0()
                        .rounded(px(7.0))
                        .text_color(palette.text_tertiary)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_history(cx);
                        }))
                        .child(
                            svg()
                                .path(icons::WIN_CLOSE)
                                .size(px(11.0))
                                .text_color(palette.text_secondary),
                        ),
                ),
        )
        .child(body)
        .into_any_element()
}

fn render_history_tab(
    model: &InspectorModel,
    expanded_ids: &HashSet<String>,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let mut list = div()
        .id("history-scroll-area")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .gap(px(7.0))
        .p(px(12.0));

    if model.history.records.is_empty() {
        list = list.child(
            div()
                .p(px(14.0))
                .rounded(px(11.0))
                .bg(palette.surface_1)
                .border_1()
                .border_color(palette.hairline)
                .text_size(px(12.0))
                .text_color(palette.text_tertiary)
                .child("暂无输入记录"),
        );
    } else {
        let hover_bg = palette.fill_hover;
        let mut last_day: Option<&str> = None;
        for (idx, rec) in model.history.records.iter().rev().enumerate() {
            if last_day != Some(rec.day_group.as_str()) {
                last_day = Some(rec.day_group.as_str());
                list = list.child(
                    div()
                        .px(px(4.0))
                        .when(idx > 0, |el| el.pt(px(6.0)))
                        .text_size(px(10.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_tertiary)
                        .child(rec.day_group.clone()),
                );
            }
            let (preview, expandable) = preview_record_text(&rec.text);
            let is_expanded = expanded_ids.contains(&rec.id);
            let shown_text = if is_expanded || !expandable {
                rec.text.clone()
            } else {
                preview
            };
            let rec_id = rec.id.clone();

            list = list.child(
                div()
                    .id(("history-record", idx))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(palette.surface_1)
                    .border_1()
                    .border_color(if is_expanded {
                        with_alpha(palette.sys_blue, 0.35)
                    } else {
                        palette.hairline
                    })
                    .when(expandable, |el| {
                        el.cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_history_record(rec_id.clone(), cx);
                            }))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_family(theme::FONT_MONO)
                                    .text_size(px(10.5))
                                    .text_color(palette.text_tertiary)
                                    .child(rec.time.clone()),
                            )
                            .when(expandable, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(palette.sys_blue)
                                        .child(if is_expanded { "收起" } else { "展开" }),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(palette.text_primary)
                            .child(shown_text),
                    ),
            );
        }
    }

    if !model.history.alerts.is_empty() || !model.history.notes.is_empty() {
        let mut foot = div()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .px(px(12.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(palette.hairline);
        for alert in &model.history.alerts {
            foot = foot.child(
                div()
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(7.0))
                    .bg(palette.sys_red_soft)
                    .text_size(px(11.0))
                    .text_color(palette.sys_red)
                    .child(alert.clone()),
            );
        }
        for note in &model.history.notes {
            foot = foot.child(
                div()
                    .text_size(px(11.0))
                    .text_color(palette.text_tertiary)
                    .child(note.clone()),
            );
        }
        return div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(list)
            .child(foot)
            .into_any_element();
    }

    list.into_any_element()
}

fn render_diagnostics_tab(model: &InspectorModel, palette: &ThemePalette) -> AnyElement {
    let mut scroll = div()
        .id("inspector-diagnostics-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .gap(px(10.0))
        .p(px(12.0));

    // 1. Current Context Window
    if let Some(ctx) = model.usage.as_ref().and_then(|u| u.context.as_ref()) {
        let col = context_color(ctx.used_percent, palette);
        let right_val = match ctx.used_percent {
            Some(p) => format!("{}%", p.round() as u32),
            None => format_compact_tokens(ctx.used_tokens),
        };
        let sub_text = match (ctx.limit_tokens, ctx.used_percent) {
            (Some(lim), Some(p)) if p >= 85.0 => format!(
                "{} / {} · 建议 /compact 释放上下文",
                format_compact_tokens(ctx.used_tokens),
                format_compact_tokens(lim)
            ),
            (Some(lim), _) => format!(
                "{} / {}（剩余 {}）",
                format_compact_tokens(ctx.used_tokens),
                format_compact_tokens(lim),
                format_compact_tokens(lim.saturating_sub(ctx.used_tokens))
            ),
            (None, _) => format!(
                "已用 {} · 当前 agent 未上报上限",
                format_compact_tokens(ctx.used_tokens)
            ),
        };
        let mut card = inset_group(palette).p(px(12.0)).gap(px(7.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_secondary)
                        .child("当前 Context 占用"),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(12.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(col)
                        .child(right_val),
                ),
        );
        if let Some(pct) = ctx.used_percent {
            card = card.child(capsule_bar(None, 5.5, pct, col, palette.ring_track));
        }
        card = card.child(
            div()
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .child(sub_text),
        );
        scroll = scroll.child(card);
    }

    // 2. Model & Reasoning Effort
    if model.model.is_some() || model.reasoning_effort.is_some() {
        let mut card = inset_group(palette).p(px(12.0)).gap(px(8.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_secondary)
                        .child("模型与推理级别"),
                )
                .when_some(model.reasoning_effort, |el, effort| {
                    el.child(effort_meter(effort, palette, palette.mode.is_dark()))
                }),
        );
        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(
                            model
                                .model
                                .clone()
                                .unwrap_or_else(|| "模型未上报".to_owned()),
                        ),
                )
                .when_some(model.reasoning_effort, |el, effort| {
                    let col = effort_color(effort, palette);
                    el.child(pill_badge(
                        effort.display_label(),
                        col,
                        with_alpha(col, 0.16),
                    ))
                }),
        );
        if let Some(effort) = model.reasoning_effort {
            let pct = match effort {
                tarmac_proto::ReasoningEffort::Low => 25.0,
                tarmac_proto::ReasoningEffort::Medium => 50.0,
                tarmac_proto::ReasoningEffort::High => 75.0,
                tarmac_proto::ReasoningEffort::XHigh => 100.0,
            };
            card = card.child(capsule_bar(
                None,
                5.0,
                pct,
                effort_color(effort, palette),
                palette.ring_track,
            ));
        }
        scroll = scroll.child(card);
    }

    // 3. Token Breakdown & Cache Hit Rate
    if let Some(usage) = &model.usage
        && usage.total_tokens > 0
    {
        let segs = [
            (usage.non_cached_input_tokens, palette.sys_blue),
            (usage.cache_read_tokens, palette.sys_mint),
            (usage.cache_write_tokens, palette.sys_purple),
            (usage.output_tokens, palette.sys_orange),
        ];
        let mut card = inset_group(palette).p(px(12.0)).gap(px(7.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_secondary)
                        .child("Token 缓存命中率"),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(12.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(if usage.cache_hit_percent.is_some() {
                            palette.sys_green
                        } else {
                            palette.text_primary
                        })
                        .child(
                            usage
                                .cache_hit_percent
                                .map(|hit| format!("{:.0}%", hit))
                                .unwrap_or_else(|| format_grouped(usage.total_tokens)),
                        ),
                ),
        );
        if let Some(hit) = usage.cache_hit_percent {
            card = card.child(capsule_bar(
                None,
                5.5,
                hit,
                palette.sys_mint,
                palette.ring_track,
            ));
        }
        card = card
            .child(segmented_bar(None, 6.0, &segs, palette.ring_track))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_size(px(10.5))
                    .text_color(palette.text_tertiary)
                    .child(format!(
                        "累计 {} tokens",
                        format_grouped(usage.total_tokens)
                    ))
                    .child(format!(
                        "读 {} / 出 {}",
                        format_compact_tokens(usage.cache_read_tokens),
                        format_compact_tokens(usage.output_tokens)
                    )),
            );
        scroll = scroll.child(card);
    }

    // 4. Account Quota Health
    if let Some(usage) = &model.usage
        && !usage.windows.is_empty()
    {
        let mut card = inset_group(palette).p(px(12.0)).gap(px(9.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_secondary)
                        .child("配额健康度"),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child("实时快照"),
                ),
        );
        for w in &usage.windows {
            let pct = w.used_percent as f64;
            let left_pct = 100u64.saturating_sub(w.used_percent);
            let col = quota_color(pct, palette);
            let mut row = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .child(w.period.clone()),
                        )
                        .child(
                            div()
                                .font_family(theme::FONT_MONO)
                                .text_size(px(11.0))
                                .text_color(col)
                                .child(format!("已用 {}% · 剩 {}%", w.used_percent, left_pct)),
                        ),
                )
                .child(capsule_bar(None, 5.5, pct, col, palette.ring_track));
            if !w.reset.is_empty() {
                row = row.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child(format!("重置：{}", w.reset)),
                );
            }
            card = card.child(row);
        }
        if let Some(source) = usage.rate_source_label {
            let meta = match &usage.rate_observed_at {
                Some(obs) => format!("来源：{source} · 观测 {obs}"),
                None => format!("来源：{source}"),
            };
            card = card.child(
                div()
                    .text_size(px(10.0))
                    .text_color(palette.text_tertiary)
                    .child(meta),
            );
        }
        scroll = scroll.child(card);
    }

    // 5. Session Diagnostics inset group
    let mut diag_group = inset_group(palette);
    for (idx, (key, value)) in model.history.diagnostics.iter().enumerate() {
        diag_group = diag_group.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(12.0))
                .py(px(8.0))
                .when(idx > 0, |el| el.border_t_1().border_color(palette.hairline))
                .child(
                    div()
                        .w(px(46.0))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .text_color(palette.text_tertiary)
                        .child(*key),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(palette.text_primary)
                        .child(value.clone()),
                ),
        );
    }
    scroll = scroll.child(diag_group);

    if !model.history.alerts.is_empty() || !model.history.notes.is_empty() {
        let mut notes_box = div().flex().flex_col().gap(px(6.0));
        for alert in &model.history.alerts {
            notes_box = notes_box.child(
                div()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(9.0))
                    .bg(palette.sys_red_soft)
                    .text_size(px(11.5))
                    .text_color(palette.sys_red)
                    .child(alert.clone()),
            );
        }
        for note in &model.history.notes {
            notes_box = notes_box.child(
                div()
                    .px(px(4.0))
                    .text_size(px(11.0))
                    .text_color(palette.text_tertiary)
                    .child(note.clone()),
            );
        }
        scroll = scroll.child(notes_box);
    }

    scroll.into_any_element()
}
