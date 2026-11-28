//! Right history and diagnostics panel (`docs/app-rust-spec.md` section 10.4).

pub mod model;

use gpui::{AnyElement, Context, Window, div, prelude::*, px};

use crate::app::TarmacAppView;
use crate::remote::config::LOCAL_HOST;
use crate::theme;
use model::history_model;

pub fn render(
    state: &crate::state::AppState,
    _window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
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
    let mut model = history_model(state.selected_session(), utc_offset);
    if host_id != LOCAL_HOST
        && let Some(host) = state.host_view(host_id)
    {
        model.diagnostics.insert(
            0,
            (
                "主机",
                format!("{} ({})", host.config.name, host.config.address),
            ),
        );
    }

    let mut records_list = div()
        .id("history-scroll-area")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .px(px(14.0));

    if model.records.is_empty() {
        records_list = records_list.child(
            div()
                .py(px(10.0))
                .text_size(px(12.0))
                .text_color(theme::color(theme::FAINT))
                .child("暂无输入记录"),
        );
    } else {
        for rec in model.records.into_iter().rev() {
            records_list = records_list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .py(px(10.0))
                    .border_b_1()
                    .border_color(theme::color(theme::LINE))
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.5))
                            .text_color(theme::color(theme::FAINT))
                            .child(rec.time),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme::color(theme::TEXT))
                            .child(rec.text),
                    ),
            );
        }
    }

    let mut diag = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(px(14.0))
        .py(px(12.0))
        .border_t_1()
        .border_color(theme::color(theme::LINE))
        .text_size(px(12.0));

    for (key, value) in model.diagnostics {
        diag = diag.child(
            div()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(44.0))
                        .text_color(theme::color(theme::FAINT))
                        .child(key),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme::color(theme::DIM))
                        .child(value),
                ),
        );
    }
    for alert in model.alerts {
        diag = diag.child(div().text_color(theme::color(theme::APPROVAL)).child(alert));
    }
    for note in model.notes {
        diag = diag.child(div().text_color(theme::color(theme::FAINT)).child(note));
    }

    div()
        .flex()
        .flex_col()
        .w(px(theme::RIGHT_PANEL_WIDTH))
        .h_full()
        .bg(theme::color(theme::BG))
        .border_l_1()
        .border_color(theme::color(theme::EDGE))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::color(theme::TEXT))
                        .child("输入记录"),
                )
                .child(
                    div()
                        .id("close-history-btn")
                        .text_size(px(12.0))
                        .text_color(theme::color(theme::FAINT))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_history(cx);
                        }))
                        .child("关闭 (Ctrl+Shift+H)"),
                ),
        )
        .child(records_list)
        .child(diag)
        .into_any_element()
}
