//! Apple-style 44 px titlebar with 4 graphical progress capsules (Context ring, Token segmented
//! bar, Account quota rings, System CPU/Memory/Net), frosted popovers, theme switcher, MiSans
//! credit tooltip and platform-aware window controls (`docs/app-rust-spec.md` §10.2).

pub mod model;

use gpui::{
    AnyElement, Context, Hsla, MouseButton, Window, WindowControlArea, deferred, div, img,
    prelude::*, px, svg,
};
use tarmac_sys::env::TitlebarStyle;

use crate::app::TarmacAppView;
use crate::remote::config::LOCAL_HOST;
use crate::sidebar::icons;
use crate::state::{ConnectionState, TitlebarPopover};
use crate::theme::{self, ThemePalette, with_alpha};
use crate::time::{format_clock, now_ms};
use crate::widgets::{
    bars::{capsule_bar, segmented_bar},
    chrome::{inset_group, popover_container},
    context_color, load_color, quota_color,
    ring::{concentric_rings, progress_ring, progress_ring_labeled},
};
use model::{
    ContextModel, SystemModel, TokenUsageView, exceeds_drag_threshold, format_grouped,
    shows_client_window_controls, system_model, token_usage_model, visible_stats,
};

fn window_control_button(
    id: &'static str,
    icon_path: &'static str,
    is_close: bool,
    palette: &ThemePalette,
    area: WindowControlArea,
    style: TitlebarStyle,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let fg = palette.text_secondary;
    let hover_bg = if is_close {
        palette.sys_red
    } else {
        palette.fill_hover
    };
    let hover_fg = if is_close {
        theme::color(0xffffff)
    } else {
        palette.text_primary
    };
    div()
        .id(id)
        .group(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(38.0))
        .h_full()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .when(style == TitlebarStyle::WindowsHitTest, |el| {
            el.window_control_area(area)
        })
        .when(style == TitlebarStyle::LinuxClient, |el| {
            el.on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(on_click)
        })
        .child(
            svg()
                .path(icon_path)
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(fg)
                .group_hover(id, move |s| s.text_color(hover_fg)),
        )
        .into_any_element()
}

fn titlebar_pill(
    id: &'static str,
    open: bool,
    palette: &ThemePalette,
) -> gpui::Stateful<gpui::Div> {
    let bg = if open {
        palette.sys_blue_soft
    } else {
        palette.pill_bg
    };
    let border = if open {
        with_alpha(palette.sys_blue, 0.42)
    } else {
        palette.pill_border
    };
    let hover_bg = palette.fill_active;
    let hover_border = palette.hairline_strong;
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(28.0))
        .px(px(9.0))
        .rounded(px(999.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(11.5))
        .text_color(palette.text_primary)
        .whitespace_nowrap()
        .flex_shrink_0()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).border_color(hover_border))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

fn titlebar_icon_btn(
    id: &'static str,
    active: bool,
    danger: bool,
    palette: &ThemePalette,
) -> gpui::Stateful<gpui::Div> {
    let (bg, fg) = if danger {
        (palette.sys_red_soft, palette.sys_red)
    } else if active {
        (palette.sys_blue_soft, palette.sys_blue)
    } else {
        (gpui::transparent_black(), palette.text_secondary)
    };
    let hover_bg = palette.fill_hover;
    let hover_fg = palette.text_primary;
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(7.0))
        .bg(bg)
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(fg)
        .whitespace_nowrap()
        .flex_shrink_0()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

struct TitlebarSnapshot {
    host_label: Option<String>,
    host_online: bool,
    usage: Option<TokenUsageView>,
    sys: Option<SystemModel>,
    clock: Option<String>,
}

fn collect_snapshot(state: &crate::state::AppState) -> TitlebarSnapshot {
    let now = now_ms();
    let host_id = state.selected_host_id();
    let (host_label, connected, prev_sys, curr_sys) = if host_id == LOCAL_HOST {
        (
            None,
            state.connection == ConnectionState::Connected,
            state.prev_system.as_ref(),
            state.curr_system.as_ref(),
        )
    } else {
        let view = state.host_view(host_id);
        let online = !state.is_host_disconnected(host_id);
        let pair = if online {
            state
                .remote_system
                .get(host_id)
                .map(|(p, c)| (p.as_ref(), c.as_ref()))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        (view.map(|h| h.config.name.clone()), online, pair.0, pair.1)
    };
    let utc_offset = curr_sys.and_then(|s| s.utc_offset).unwrap_or(0);
    let usage = if connected {
        token_usage_model(state.selected_session(), now, utc_offset)
    } else {
        None
    };
    let sys = curr_sys.map(|curr| system_model(prev_sys, curr));
    let clock = if !connected && host_id != LOCAL_HOST {
        None
    } else {
        Some(
            sys.as_ref()
                .and_then(|s| s.clock.clone())
                .unwrap_or_else(|| format_clock(now, utc_offset)),
        )
    };
    TitlebarSnapshot {
        host_label,
        host_online: connected,
        usage,
        sys,
        clock,
    }
}

pub fn render(
    state: &crate::state::AppState,
    dashboard_open: bool,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let palette = state.palette();
    let snap = collect_snapshot(state);
    let viewport_w = window.viewport_size().width.as_f32();
    let vis = visible_stats(viewport_w);
    let show_ctx_ratio = viewport_w > 1080.0;
    let open_pop = state.open_popover;

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .min_w_0()
        .child(
            div()
                .id("titlebar-brand")
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .pl(px(4.0))
                .pr(px(7.0))
                .py(px(4.0))
                .rounded(px(8.0))
                .hover({
                    let h = palette.fill_hover;
                    move |s| s.bg(h)
                })
                .on_hover(cx.listener(|this, hovered, _, cx| {
                    this.set_brand_hovered(*hovered, cx);
                }))
                .child(
                    img(icons::TARMAC_LOGO)
                        .size(px(20.0))
                        .rounded(px(5.0))
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .font_family(theme::FONT_UI)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(px(13.5))
                        .text_color(palette.text_primary)
                        .child("Tarmac"),
                )
                .when(state.hovered_brand, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(36.0))
                            .px(px(12.0))
                            .py(px(8.0))
                            .rounded(px(10.0))
                            .bg(palette.popover_bg)
                            .border_1()
                            .border_color(palette.popover_border)
                            .text_size(px(11.5))
                            .text_color(palette.text_secondary)
                            .whitespace_nowrap()
                            .child(theme::FONT_CREDIT),
                    )
                }),
        )
        .when_some(snap.host_label, |el, label| {
            let dot_col = if snap.host_online {
                palette.sys_green
            } else {
                palette.text_tertiary
            };
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(999.0))
                    .bg(palette.sys_blue_soft)
                    .text_size(px(11.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(palette.sys_blue)
                    .whitespace_nowrap()
                    .child(div().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(dot_col))
                    .child(label),
            )
        });

    if let Some(u) = &snap.usage {
        // 1. Context circular ring capsule (aligned with design: ring + Context + pct + used/limit)
        if vis.show_context
            && let Some(ctx_model) = &u.context
        {
            let ring_col = context_color(ctx_model.used_percent, &palette);
            let pct_color = if ctx_model.used_percent.is_some() {
                ring_col
            } else {
                palette.text_primary
            };
            let ratio_text = match &ctx_model.limit_label {
                Some(limit) => format!("{}/{limit}", ctx_model.used_label),
                None => "上限未知".to_owned(),
            };
            left = left.child(
                titlebar_pill(
                    "titlebar-pill-context",
                    open_pop == Some(TitlebarPopover::Context),
                    &palette,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_popover(TitlebarPopover::Context, cx);
                }))
                .child(progress_ring(
                    18.0,
                    2.3,
                    ctx_model.used_percent,
                    ring_col,
                    palette.ring_track,
                ))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(palette.text_secondary)
                        .child("Context"),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(pct_color)
                        .child(ctx_model.compact_pill.clone()),
                )
                .when(show_ctx_ratio, |el| {
                    el.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(palette.text_tertiary)
                            .child(ratio_text),
                    )
                }),
            );
        }

        // 2. Cumulative Token segmented-bar capsule (design order: Token + total + mini segbar)
        if vis.show_tokens {
            let segs = [
                (u.non_cached_input_tokens, palette.sys_blue),
                (u.cache_read_tokens, palette.sys_mint),
                (u.cache_write_tokens, palette.sys_purple),
                (u.output_tokens, palette.sys_orange),
            ];
            left = left.child(
                titlebar_pill(
                    "titlebar-pill-tokens",
                    open_pop == Some(TitlebarPopover::Tokens),
                    &palette,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_popover(TitlebarPopover::Tokens, cx);
                }))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(palette.text_secondary)
                        .child("Token"),
                )
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(if u.available {
                            u.compact_total.clone()
                        } else {
                            "暂无".to_owned()
                        }),
                )
                .child(segmented_bar(Some(28.0), 5.0, &segs, palette.ring_track)),
            );
        }

        // 3. Account quota rings capsule
        if vis.show_quota && !u.windows.is_empty() {
            let mut pill = titlebar_pill(
                "titlebar-pill-quota",
                open_pop == Some(TitlebarPopover::Quota),
                &palette,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_popover(TitlebarPopover::Quota, cx);
            }));
            for (idx, w) in u.windows.iter().take(2).enumerate() {
                if idx > 0 {
                    pill = pill.child(div().w(px(1.0)).h(px(13.0)).bg(palette.hairline_strong));
                }
                let qcol = quota_color(w.used_percent as f64, &palette);
                pill = pill
                    .child(progress_ring(
                        15.0,
                        2.0,
                        Some(w.used_percent as f64),
                        qcol,
                        palette.ring_track,
                    ))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.text_secondary)
                            .child(w.period.clone()),
                    )
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(qcol)
                            .child(format!("{}%", w.used_percent)),
                    )
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(palette.text_tertiary)
                            .child(w.reset.clone()),
                    );
            }
            left = left.child(pill);
        }
    }

    let style = tarmac_sys::env::titlebar_style();
    let client_decorated = matches!(
        window.window_decorations(),
        gpui::Decorations::Client { .. }
    );
    let show_controls = shows_client_window_controls(style, client_decorated);

    let mut right_stats = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .flex_shrink_0();

    // 4. System CPU ring + Memory capsule + Net pill
    if let Some(s) = &snap.sys {
        let show_any = (vis.show_cpu && s.cpu_percent.is_some())
            || vis.show_mem
            || (vis.show_net && s.net.is_some());
        if show_any {
            let mut sys_pill = titlebar_pill(
                "titlebar-pill-system",
                open_pop == Some(TitlebarPopover::System),
                &palette,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_popover(TitlebarPopover::System, cx);
            }));
            let mut has_item = false;
            if vis.show_cpu
                && let Some(cpu_pct) = s.cpu_percent
            {
                let ccol = load_color(cpu_pct as f64, &palette);
                sys_pill = sys_pill
                    .child(progress_ring(
                        15.0,
                        2.0,
                        Some(cpu_pct as f64),
                        ccol,
                        palette.ring_track,
                    ))
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_color(ccol)
                            .child(format!("{cpu_pct}%")),
                    );
                has_item = true;
            }
            if vis.show_mem {
                if has_item {
                    sys_pill =
                        sys_pill.child(div().w(px(1.0)).h(px(13.0)).bg(palette.hairline_strong));
                }
                let mcol = load_color(s.mem_percent as f64, &palette);
                sys_pill = sys_pill
                    .child(capsule_bar(
                        Some(22.0),
                        5.0,
                        s.mem_percent as f64,
                        mcol,
                        palette.ring_track,
                    ))
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_color(palette.text_secondary)
                            .child(s.mem.clone()),
                    );
                has_item = true;
            }
            if vis.show_net
                && let Some(net) = &s.net
            {
                if has_item {
                    sys_pill =
                        sys_pill.child(div().w(px(1.0)).h(px(13.0)).bg(palette.hairline_strong));
                }
                sys_pill = sys_pill.child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(10.5))
                        .text_color(palette.text_tertiary)
                        .child(net.clone()),
                );
            }
            right_stats = right_stats.child(sys_pill);
        }
    }

    if let Some(c) = snap.clock {
        right_stats = right_stats.child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .px(px(4.0))
                .child(c),
        );
    }

    let drag_area = div()
        .id("titlebar-drag")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_1()
        .h_full()
        .min_w_0()
        .gap(px(8.0))
        .window_control_area(WindowControlArea::Drag)
        .when(style != TitlebarStyle::WindowsHitTest, |el| {
            el.on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, _| {
                    if !window.default_prevented() {
                        this.titlebar_drag_origin = Some(event.position);
                    }
                }),
            )
            .on_mouse_down_out(cx.listener(|this, _, _, _| {
                this.titlebar_drag_origin = None;
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.titlebar_drag_origin = None;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.titlebar_drag_origin = None;
                }),
            )
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if event.pressed_button != Some(MouseButton::Left) {
                        this.titlebar_drag_origin = None;
                        return;
                    }
                    if let Some(origin) = this.titlebar_drag_origin
                        && exceeds_drag_threshold(
                            (event.position.x - origin.x).as_f32(),
                            (event.position.y - origin.y).as_f32(),
                        )
                    {
                        this.titlebar_drag_origin = None;
                        cx.stop_active_drag(window);
                        window.start_window_move();
                    }
                }),
            )
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, _| {
                    if event.click_count() == 2 {
                        this.titlebar_drag_origin = None;
                        match style {
                            TitlebarStyle::LinuxClient => window.zoom_window(),
                            TitlebarStyle::MacOsTrafficLights => window.titlebar_double_click(),
                            TitlebarStyle::WindowsHitTest => {}
                        }
                    }
                }),
            )
            .when(
                style == TitlebarStyle::LinuxClient && client_decorated,
                |el| {
                    el.on_mouse_down(MouseButton::Right, |event, window, _| {
                        window.show_window_menu(event.position);
                    })
                },
            )
        })
        .child(left)
        .child(right_stats);

    let theme_icon = if state.theme_mode.is_dark() {
        icons::SUN
    } else {
        icons::MOON
    };
    let mute_icon = if state.notifications_muted {
        icons::BELL_OFF
    } else {
        icons::BELL
    };
    let usage_label = if dashboard_open { "返回" } else { "统计" };
    let dash_fg = if dashboard_open {
        palette.sys_blue
    } else {
        palette.text_secondary
    };
    let mute_fg = if state.notifications_muted {
        palette.sys_red
    } else {
        palette.text_secondary
    };
    let insp_fg = if state.right_panel_open {
        palette.sys_blue
    } else {
        palette.text_secondary
    };

    let right_controls = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(3.0))
        .flex_shrink_0()
        .h_full()
        .child(
            div()
                .w(px(1.0))
                .h(px(14.0))
                .mx(px(3.0))
                .bg(palette.hairline_strong),
        )
        .child(
            titlebar_icon_btn("titlebar-usage-dashboard", dashboard_open, false, &palette)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_usage_dashboard(window, cx);
                }))
                .child(svg().path(icons::CHART).size(px(14.5)).text_color(dash_fg))
                .child(usage_label),
        )
        .child(
            titlebar_icon_btn(
                "titlebar-notify-mute",
                false,
                state.notifications_muted,
                &palette,
            )
            .px(px(7.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_notifications_muted(cx);
            }))
            .child(svg().path(mute_icon).size(px(14.5)).text_color(mute_fg)),
        )
        .child(
            titlebar_icon_btn(
                "titlebar-inspector-toggle",
                state.right_panel_open,
                false,
                &palette,
            )
            .px(px(7.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_history(cx);
            }))
            .child(
                svg()
                    .path(icons::INSPECTOR)
                    .size(px(14.5))
                    .text_color(insp_fg),
            ),
        )
        .child(
            titlebar_icon_btn("titlebar-theme-toggle", false, false, &palette)
                .px(px(7.0))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_theme_mode(cx);
                }))
                .child(
                    svg()
                        .path(theme_icon)
                        .size(px(14.5))
                        .text_color(palette.text_secondary),
                ),
        )
        .when(show_controls, |el| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h_full()
                    .pl(px(4.0))
                    .child(window_control_button(
                        "titlebar-win-min",
                        icons::WIN_MIN,
                        false,
                        &palette,
                        WindowControlArea::Min,
                        style,
                        |_, window, _| window.minimize_window(),
                    ))
                    .child(window_control_button(
                        "titlebar-win-max",
                        if window.is_maximized() {
                            icons::WIN_RESTORE
                        } else {
                            icons::WIN_MAX
                        },
                        false,
                        &palette,
                        WindowControlArea::Max,
                        style,
                        |_, window, _| window.zoom_window(),
                    ))
                    .child(window_control_button(
                        "titlebar-win-close",
                        icons::WIN_CLOSE,
                        true,
                        &palette,
                        WindowControlArea::Close,
                        style,
                        cx.listener(|this, _, window, cx| {
                            if this.should_close_window(window, cx) {
                                window.remove_window();
                            }
                        }),
                    )),
            )
        });

    let left_pad = if style == TitlebarStyle::MacOsTrafficLights {
        px(76.0)
    } else {
        px(12.0)
    };
    let right_pad = if show_controls { px(0.0) } else { px(12.0) };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(theme::TITLEBAR_HEIGHT))
        .pl(left_pad)
        .pr(right_pad)
        .bg(palette.titlebar_bg)
        .border_b_1()
        .border_color(palette.hairline)
        .text_size(px(12.0))
        .child(drag_area)
        .child(right_controls)
        .into_any_element()
}

/// Renders the active titlebar popover anchored below the 44 px titlebar, with a backdrop that
/// closes it on outside click.
pub fn render_popover(
    state: &crate::state::AppState,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> Option<AnyElement> {
    let kind = state.open_popover?;
    let palette = state.palette();
    let snap = collect_snapshot(state);
    let viewport_w = window.viewport_size().width.as_f32();
    let style = tarmac_sys::env::titlebar_style();
    let mac_shift = if style == TitlebarStyle::MacOsTrafficLights {
        64.0
    } else {
        0.0
    };
    let host_shift = if snap.host_label.is_some() { 96.0 } else { 0.0 };
    let ctx_shift = if snap
        .usage
        .as_ref()
        .and_then(|u| u.context.as_ref())
        .is_some()
    {
        if viewport_w > 1080.0 { 188.0 } else { 120.0 }
    } else {
        0.0
    };
    let clamp_left =
        |raw: f32, pop_w: f32| -> f32 { raw.clamp(12.0, (viewport_w - pop_w - 12.0).max(12.0)) };

    let (align_right, left_offset, card) = match kind {
        TitlebarPopover::Context => {
            let ctx_model = snap.usage.as_ref().and_then(|u| u.context.as_ref())?;
            let x = clamp_left(104.0 + mac_shift + host_shift, 336.0);
            (false, x, render_context_popover(ctx_model, &palette))
        }
        TitlebarPopover::Tokens => {
            let u = snap.usage.as_ref()?;
            let x = clamp_left(104.0 + mac_shift + host_shift + ctx_shift, 344.0);
            (false, x, render_tokens_popover(u, &palette))
        }
        TitlebarPopover::Quota => {
            let u = snap.usage.as_ref()?;
            let x = clamp_left(224.0 + mac_shift + host_shift + ctx_shift, 340.0);
            (false, x, render_quota_popover(u, &palette))
        }
        TitlebarPopover::System => {
            let s = snap.sys.as_ref()?;
            let host_name = snap.host_label.as_deref();
            (
                true,
                16.0,
                render_system_popover(s, host_name, snap.clock.as_deref(), &palette),
            )
        }
    };

    Some(
        deferred(
            div()
                .id("titlebar-popover-backdrop")
                .absolute()
                .top(px(theme::TITLEBAR_HEIGHT))
                .left_0()
                .right_0()
                .bottom_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_popover(cx);
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(8.0))
                        .when(!align_right, |el| el.left(px(left_offset)))
                        .when(align_right, |el| el.right(px(left_offset)))
                        .child(card),
                ),
        )
        .with_priority(3)
        .into_any_element(),
    )
}

fn kv_row(label: &str, value: String, value_color: Hsla, palette: &ThemePalette) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(palette.hairline)
        .child(
            div()
                .text_size(px(11.5))
                .text_color(palette.text_secondary)
                .child(label.to_owned()),
        )
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(value_color)
                .child(value),
        )
        .into_any_element()
}

fn kv_swatch_row(
    swatch: Hsla,
    label: &str,
    value: String,
    value_color: Hsla,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(10.0))
        .py(px(6.5))
        .border_b_1()
        .border_color(palette.hairline)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(div().w(px(8.0)).h(px(8.0)).rounded(px(3.0)).bg(swatch))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_secondary)
                        .child(label.to_owned()),
                ),
        )
        .child(
            div()
                .font_family(theme::FONT_MONO)
                .text_size(px(11.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(value_color)
                .child(value),
        )
        .into_any_element()
}

fn render_context_popover(ctx: &ContextModel, palette: &ThemePalette) -> AnyElement {
    let ring_col = context_color(ctx.used_percent, palette);
    let label_col = if ctx.used_percent.is_some() {
        ring_col
    } else {
        palette.text_primary
    };
    let bar_pct = ctx.used_percent.unwrap_or(0.0);
    let limit_note = match (&ctx.limit_label, &ctx.remain_label) {
        (Some(lim), Some(rem)) => format!("窗口上限 {lim} · 剩余约 {rem}"),
        _ => "该 Agent 未上报上下文上限，仅展示最近一轮输入".to_owned(),
    };
    let advice = if ctx.warn_compact {
        "当前上下文已超过 85%，建议执行 /compact 或开启新对话。"
    } else if ctx.limit_tokens.is_none() {
        "遵循容错原则：缺少官方上限字段时不估算百分比。"
    } else {
        "上下文空间健康；超过 85% 时圆环自动变红提醒。"
    };

    let mut rows = inset_group(palette)
        .child(kv_swatch_row(
            ring_col,
            "当前上下文占用",
            format!("{} tokens", format_grouped(ctx.used_tokens)),
            palette.text_primary,
            palette,
        ))
        .child(kv_swatch_row(
            palette.text_tertiary,
            "模型窗口上限",
            ctx.limit_tokens
                .map(|l| format!("{} tokens", format_grouped(l)))
                .unwrap_or_else(|| "未上报（未知上限）".to_owned()),
            palette.text_secondary,
            palette,
        ));
    if let Some(limit) = ctx.limit_tokens {
        rows = rows.child(kv_swatch_row(
            palette.sys_green,
            "剩余可用空间",
            format!(
                "{} tokens",
                format_grouped(limit.saturating_sub(ctx.used_tokens))
            ),
            ring_col,
            palette,
        ));
    }

    popover_container("popover-context", 336.0, palette)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child("当前 Context 上下文窗口"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(14.0))
                .p(px(11.0))
                .rounded(px(11.0))
                .bg(palette.fill_hover)
                .border_1()
                .border_color(palette.hairline)
                .child(progress_ring_labeled(
                    72.0,
                    6.5,
                    ctx.used_percent,
                    ring_col,
                    palette.ring_track,
                    ctx.compact_pill.clone(),
                    label_col,
                    14.5,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(5.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(palette.text_secondary)
                                        .child("当前占用"),
                                )
                                .child(
                                    div()
                                        .font_family(theme::FONT_MONO)
                                        .text_size(px(13.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.text_primary)
                                        .child(ctx.used_label.clone()),
                                ),
                        )
                        .child(capsule_bar(
                            None,
                            6.0,
                            bar_pct,
                            ring_col,
                            palette.ring_track,
                        ))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(palette.text_tertiary)
                                .child(limit_note),
                        ),
                ),
        )
        .child(rows)
        .child(
            div()
                .pt(px(8.0))
                .border_t_1()
                .border_color(palette.hairline)
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .child(advice),
        )
        .into_any_element()
}

fn render_tokens_popover(u: &TokenUsageView, palette: &ThemePalette) -> AnyElement {
    let segs = [
        (u.non_cached_input_tokens, palette.sys_blue),
        (u.cache_read_tokens, palette.sys_mint),
        (u.cache_write_tokens, palette.sys_purple),
        (u.output_tokens, palette.sys_orange),
    ];
    let rows = inset_group(palette)
        .child(kv_swatch_row(
            palette.sys_blue,
            "非缓存输入",
            format_grouped(u.non_cached_input_tokens),
            palette.text_primary,
            palette,
        ))
        .child(kv_swatch_row(
            palette.sys_mint,
            "缓存读取",
            format_grouped(u.cache_read_tokens),
            palette.text_primary,
            palette,
        ))
        .child(kv_swatch_row(
            palette.sys_purple,
            "缓存写入",
            format_grouped(u.cache_write_tokens),
            palette.text_primary,
            palette,
        ))
        .child(kv_swatch_row(
            palette.sys_orange,
            "输出",
            format_grouped(u.output_tokens),
            palette.text_primary,
            palette,
        ));

    popover_container("popover-tokens", 344.0, palette)
        .flex()
        .flex_col()
        .gap(px(11.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(if u.observed {
                            "当前会话 Token 累计（接入后）"
                        } else {
                            "当前会话 Token 累计构成"
                        }),
                )
                .when_some(u.cache_hit_percent, |el, hit| {
                    el.child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(palette.sys_green)
                            .child(format!("缓存命中 {:.0}%", hit)),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .text_size(px(22.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(palette.text_primary)
                        .child(format_grouped(u.total_tokens)),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_tertiary)
                        .child("tokens 累计"),
                ),
        )
        .child(segmented_bar(None, 9.0, &segs, palette.ring_track))
        .child(rows)
        .child(
            div()
                .pt(px(8.0))
                .border_t_1()
                .border_color(palette.hairline)
                .text_size(px(11.0))
                .text_color(palette.text_tertiary)
                .child("累计总量包含多轮对话消耗；当前单轮上下文占用请看左侧 Context 圆环。"),
        )
        .into_any_element()
}

fn render_quota_popover(u: &TokenUsageView, palette: &ThemePalette) -> AnyElement {
    let outer = u
        .windows
        .first()
        .map(|w| {
            (
                Some(w.used_percent as f64),
                quota_color(w.used_percent as f64, palette),
            )
        })
        .unwrap_or((None, palette.sys_green));
    let inner = u.windows.get(1).map(|w| {
        (
            Some(w.used_percent as f64),
            quota_color(w.used_percent as f64, palette),
        )
    });

    let mut list = div().flex().flex_col().gap(px(10.0));
    for w in &u.windows {
        let col = quota_color(w.used_percent as f64, palette);
        list = list.child(
            div()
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
                                .text_size(px(12.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.text_primary)
                                .child(format!("{} 窗口", w.period)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .font_family(theme::FONT_MONO)
                                .text_size(px(11.5))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(col)
                                        .child(format!("{}%", w.used_percent)),
                                )
                                .child(
                                    div()
                                        .text_color(palette.text_tertiary)
                                        .child(format!("· {} 后复位", w.reset)),
                                ),
                        ),
                )
                .child(capsule_bar(
                    None,
                    6.0,
                    w.used_percent as f64,
                    col,
                    palette.ring_track,
                )),
        );
    }

    popover_container("popover-quota", 340.0, palette)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(14.0))
                .child(concentric_rings(
                    64.0,
                    5.5,
                    outer,
                    inner,
                    palette.ring_track,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.text_primary)
                                .child("账户配额快照"),
                        )
                        .when_some(u.rate_source_label, |el, src| {
                            el.child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(palette.text_secondary)
                                    .child(src),
                            )
                        })
                        .when_some(u.rate_observed_at.clone(), |el, at| {
                            el.child(
                                div()
                                    .font_family(theme::FONT_MONO)
                                    .text_size(px(10.5))
                                    .text_color(palette.text_tertiary)
                                    .child(at),
                            )
                        }),
                ),
        )
        .child(list)
        .into_any_element()
}

fn render_system_popover(
    s: &SystemModel,
    host_name: Option<&str>,
    clock: Option<&str>,
    palette: &ThemePalette,
) -> AnyElement {
    let cpu_pct = s.cpu_percent.unwrap_or(0) as f64;
    let mem_pct = s.mem_percent as f64;
    let cpu_col = load_color(cpu_pct, palette);
    let mem_col = load_color(mem_pct, palette);
    let cpu_txt = s
        .cpu_percent
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "—".to_owned());
    let title = match host_name {
        Some(name) => format!("远程主机 · {name}"),
        None => "本机系统监控".to_owned(),
    };

    let mut details = inset_group(palette);
    if let (Some(down), Some(up)) = (&s.net_down, &s.net_up) {
        details = details
            .child(kv_swatch_row(
                palette.sys_blue,
                "网络下载",
                format!("{down}B/s"),
                palette.text_primary,
                palette,
            ))
            .child(kv_swatch_row(
                palette.sys_mint,
                "网络上传",
                format!("{up}B/s"),
                palette.text_primary,
                palette,
            ));
    }
    if let Some(c) = clock {
        details = details.child(kv_row(
            "主机时间",
            c.to_owned(),
            palette.text_primary,
            palette,
        ));
    }

    popover_container("popover-system", 336.0, palette)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .when_some(clock, |el, c| {
                    el.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(11.0))
                            .text_color(palette.text_tertiary)
                            .child(c.to_owned()),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_around()
                .p(px(12.0))
                .rounded(px(11.0))
                .bg(palette.fill_hover)
                .border_1()
                .border_color(palette.hairline)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.0))
                        .child(progress_ring_labeled(
                            68.0,
                            6.5,
                            s.cpu_percent.map(|p| p as f64),
                            cpu_col,
                            palette.ring_track,
                            cpu_txt,
                            palette.text_primary,
                            13.5,
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(palette.text_secondary)
                                .child(format!("CPU · {} 核", s.cores)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.0))
                        .child(progress_ring_labeled(
                            68.0,
                            6.5,
                            Some(mem_pct),
                            mem_col,
                            palette.ring_track,
                            format!("{}%", s.mem_percent),
                            palette.text_primary,
                            13.5,
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(palette.text_secondary)
                                .child(format!(
                                    "{:.1} / {:.1} GiB",
                                    s.mem_used_gib, s.mem_total_gib
                                )),
                        ),
                ),
        )
        .child(details)
        .into_any_element()
}
