//! Custom 36 px titlebar with MiSans license credit, token/quota view, and responsive system
//! stats (`docs/app-rust-spec.md` section 10.2 & 10.4).

pub mod model;

use gpui::{
    AnyElement, AnyView, App, Context, MouseButton, Render, Window, WindowControlArea, div,
    prelude::*, px, svg,
};
use tarmac_sys::env::TitlebarStyle;

use crate::app::TarmacAppView;
use crate::remote::config::LOCAL_HOST;
use crate::sidebar::icons;
use crate::state::ConnectionState;
use crate::theme;
use crate::time::{format_clock, now_ms};
use model::{
    Tone, exceeds_drag_threshold, shows_client_window_controls, system_model, token_usage_model,
    visible_stats,
};

struct TextTooltip(String);

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(theme::color(theme::RAISE))
            .border_1()
            .border_color(theme::color(theme::LINE))
            .font_family(theme::FONT_MONO)
            .text_size(px(11.5))
            .text_color(theme::color(theme::TEXT))
            .max_w(px(420.0))
            .child(self.0.clone())
    }
}

fn text_tooltip(text: String) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_, cx| {
        let text = text.clone();
        cx.new(|_| TextTooltip(text)).into()
    }
}

fn window_control_button(
    id: &'static str,
    icon_path: &'static str,
    hover_bg: u32,
    hover_fg: u32,
    area: WindowControlArea,
    style: TitlebarStyle,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .group(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(36.0))
        .h_full()
        .cursor_pointer()
        .hover(move |s| s.bg(theme::color(hover_bg)))
        // On Windows, `WindowControlArea` drives native non-client hit testing (including
        // Snap Layouts and maximize/restore toggle); stopping propagation or handling clicks
        // in GPUI would swallow `WM_NCLBUTTONDOWN` / `WM_NCLBUTTONUP`.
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
                .text_color(theme::color(theme::DIM))
                .group_hover(id, move |s| s.text_color(theme::color(hover_fg))),
        )
        .into_any_element()
}

fn tone_color(tone: Tone) -> u32 {
    match tone {
        Tone::Ok => theme::USAGE_OK,
        Tone::Warn => theme::USAGE_WARN,
        Tone::Danger => theme::USAGE_DANGER,
    }
}

fn opt_tone_color(tone: Option<Tone>) -> u32 {
    match tone {
        None => theme::DIM,
        Some(t) => tone_color(t),
    }
}

pub fn render(
    state: &crate::state::AppState,
    dashboard_open: bool,
    window: &mut Window,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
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
    let vis = visible_stats(window.viewport_size().width.as_f32());

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(16.0))
        .min_w_0()
        .child(
            div()
                .id("titlebar-brand")
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .on_hover(cx.listener(|this, hovered, _, cx| {
                    this.set_brand_hovered(*hovered, cx);
                }))
                .child(
                    div()
                        .font_family(theme::FONT_MONO)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(px(13.0))
                        .text_color(theme::color(theme::TEXT))
                        .child("Tarmac"),
                )
                .when(state.hovered_brand, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(28.0))
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(6.0))
                            .bg(theme::color(theme::RAISE))
                            .border_1()
                            .border_color(theme::color(theme::LINE))
                            .text_size(px(11.5))
                            .text_color(theme::color(theme::DIM))
                            .whitespace_nowrap()
                            .child(theme::FONT_CREDIT),
                    )
                }),
        )
        .when_some(host_label, |el, label| {
            el.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(theme::color(theme::RAISE))
                    .border_1()
                    .border_color(theme::color(theme::LINE))
                    .text_size(px(11.0))
                    .text_color(theme::color(theme::ACCENT))
                    .child(label),
            )
        });

    if let Some(u) = usage {
        let usage_detail = u.detail;
        let limits_detail = u.limits_detail;
        left = left.child(
            div()
                .id("titlebar-token-usage")
                .font_family(theme::FONT_MONO)
                .text_color(theme::color(if u.available {
                    theme::USAGE_TOKEN
                } else {
                    theme::TEXT
                }))
                .whitespace_nowrap()
                .when(!usage_detail.is_empty(), |el| {
                    el.tooltip(text_tooltip(usage_detail))
                })
                .child(u.label),
        );
        if !u.windows.is_empty() {
            let mut quota = div()
                .id("titlebar-quota")
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(theme::FONT_MONO)
                .text_color(theme::color(theme::DIM))
                .when_some(limits_detail, |el, tip| el.tooltip(text_tooltip(tip)));
            for (idx, w) in u.windows.into_iter().enumerate() {
                if idx > 0 {
                    quota = quota.child(div().text_color(theme::color(theme::FAINT)).child(" ｜ "));
                }
                quota = quota
                    .child(
                        div()
                            .text_color(theme::color(theme::USAGE_LABEL))
                            .child(w.period),
                    )
                    .child(" 已用 ")
                    .child(
                        div()
                            .text_color(theme::color(tone_color(w.tone)))
                            .child(format!("{}%", w.used_percent)),
                    )
                    .child(" · ")
                    .child(
                        div()
                            .text_color(theme::color(theme::USAGE_TIME))
                            .child(w.reset),
                    );
            }
            left = left.child(quota);
        } else if let Some(limits) = u.limits {
            left = left.child(
                div()
                    .id("titlebar-quota-fallback")
                    .font_family(theme::FONT_MONO)
                    .text_color(theme::color(theme::DIM))
                    .when_some(limits_detail, |el, tip| el.tooltip(text_tooltip(tip)))
                    .child(limits),
            );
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
        .gap(px(0.0))
        .font_family(theme::FONT_MONO)
        .text_color(theme::color(theme::DIM))
        .whitespace_nowrap();

    if let Some(s) = sys {
        let mut metrics = div()
            .id("titlebar-sys")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(0.0));
        let mut any_metric = false;
        let push_sep = |el: gpui::Stateful<gpui::Div>, any: &mut bool| {
            if *any {
                el.child(div().text_color(theme::color(theme::FAINT)).child(" ｜ "))
            } else {
                *any = true;
                el
            }
        };
        if vis.show_cpu
            && let Some(cpu) = s.cpu
        {
            metrics = push_sep(metrics, &mut any_metric).child(
                div()
                    .text_color(theme::color(opt_tone_color(s.cpu_tone)))
                    .child(cpu),
            );
        }
        if vis.show_mem {
            metrics = push_sep(metrics, &mut any_metric).child(
                div()
                    .text_color(theme::color(opt_tone_color(s.mem_tone)))
                    .child(s.mem),
            );
        }
        if vis.show_net
            && let Some(net) = s.net
        {
            metrics = push_sep(metrics, &mut any_metric).child(net);
        }
        if any_metric {
            right_stats = right_stats.child(metrics.when(!s.detail.is_empty(), |el| {
                el.tooltip(text_tooltip(s.detail))
            }));
            if clock.is_some() {
                right_stats =
                    right_stats.child(div().text_color(theme::color(theme::FAINT)).child(" ｜ "));
            }
        }
    }
    if let Some(c) = clock {
        right_stats = right_stats.child(div().text_color(theme::color(theme::TEXT)).child(c));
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

    let mute_label = if state.notifications_muted {
        "静音"
    } else {
        "通知"
    };
    let usage_dashboard_label = if window.viewport_size().width.as_f32() < 820.0 {
        if dashboard_open { "返回" } else { "统计" }
    } else if dashboard_open {
        "← 返回会话"
    } else {
        "▥ 用量统计"
    };
    let right_controls = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .h_full()
        .font_family(theme::FONT_MONO)
        .text_color(theme::color(theme::DIM))
        .whitespace_nowrap()
        .child(div().text_color(theme::color(theme::FAINT)).child(" ｜ "))
        .child(
            div()
                .id("titlebar-usage-dashboard")
                .px(px(9.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(theme::color(if dashboard_open {
                    theme::RAISE
                } else {
                    theme::ACCENT
                }))
                .text_size(px(11.0))
                .text_color(theme::color(if dashboard_open {
                    theme::TEXT
                } else {
                    theme::BG
                }))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_usage_dashboard(window, cx);
                }))
                .child(usage_dashboard_label),
        )
        .child(div().text_color(theme::color(theme::FAINT)).child(" ｜ "))
        .child(
            div()
                .id("titlebar-notify-mute")
                .px(px(6.0))
                .py(px(1.5))
                .rounded(px(4.0))
                .bg(theme::color(if state.notifications_muted {
                    theme::APPROVAL
                } else {
                    theme::RAISE
                }))
                .text_size(px(11.0))
                .text_color(theme::color(if state.notifications_muted {
                    theme::BG
                } else {
                    theme::DIM
                }))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_notifications_muted(cx);
                }))
                .child(mute_label),
        )
        .when(show_controls, |el| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h_full()
                    .pl(px(8.0))
                    .child(window_control_button(
                        "titlebar-win-min",
                        icons::WIN_MIN,
                        theme::LINE,
                        theme::TEXT,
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
                        theme::LINE,
                        theme::TEXT,
                        WindowControlArea::Max,
                        style,
                        |_, window, _| window.zoom_window(),
                    ))
                    .child(window_control_button(
                        "titlebar-win-close",
                        icons::WIN_CLOSE,
                        theme::USAGE_DANGER,
                        theme::TEXT,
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
        px(16.0)
    };
    let right_pad = if show_controls { px(0.0) } else { px(16.0) };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(theme::TITLEBAR_HEIGHT))
        .pl(left_pad)
        .pr(right_pad)
        .bg(theme::color(theme::BG))
        .border_b_1()
        .border_color(theme::color(theme::EDGE))
        .text_size(px(12.0))
        .child(drag_area)
        .child(right_controls)
        .into_any_element()
}
