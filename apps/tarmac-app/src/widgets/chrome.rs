//! Apple-style segmented controls, frosted-glass popover containers, inset grouped cards and
//! status pills.

use gpui::{
    AnyElement, AnyView, App, BoxShadow, Context, Div, Hsla, MouseButton, Render, SharedString,
    Stateful, Window, div, point, prelude::*, px,
};

use crate::theme::{ThemePalette, with_alpha};

/// Frosted-glass-styled popover container anchored beneath a titlebar capsule.
pub fn popover_container(id: &'static str, width_px: f32, palette: &ThemePalette) -> Stateful<Div> {
    let shadow_color = if palette.mode.is_dark() {
        with_alpha(gpui::rgb(0x000000).into(), 0.56)
    } else {
        with_alpha(gpui::rgb(0x0f172a).into(), 0.18)
    };
    div()
        .id(id)
        .w(px(width_px))
        .p(px(14.0))
        .rounded(px(14.0))
        .bg(palette.popover_bg)
        .border_1()
        .border_color(palette.popover_border)
        .shadow(vec![BoxShadow {
            color: shadow_color,
            offset: point(px(0.0), px(14.0)),
            blur_radius: px(32.0),
            spread_radius: px(0.0),
            inset: false,
        }])
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

/// Apple Settings / Xcode Inspector rounded grouped card container.
pub fn inset_group(palette: &ThemePalette) -> Div {
    div()
        .flex()
        .flex_col()
        // `overflow_hidden` drops the content-height minimum, so a card in a scrolling column
        // would shrink to nothing once the column overflows. Row cards opt back in with `flex_1`.
        .flex_shrink_0()
        .rounded(px(11.0))
        .bg(palette.surface_1)
        .border_1()
        .border_color(palette.hairline)
        .overflow_hidden()
}

/// Compact pill badge with soft tinted fill.
pub fn pill_badge(text: impl Into<gpui::SharedString>, fg: Hsla, bg: Hsla) -> AnyElement {
    div()
        .flex()
        .items_center()
        .px(px(7.0))
        .py(px(1.5))
        .rounded(px(999.0))
        .bg(bg)
        .text_size(px(10.5))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(fg)
        .whitespace_nowrap()
        .child(text.into())
        .into_any_element()
}

/// Apple-style horizontal segmented control.
pub fn segmented_control<F>(
    id: &'static str,
    items: &[(&'static str, bool)],
    palette: &ThemePalette,
    on_select: F,
) -> AnyElement
where
    F: Fn(usize, &mut Window, &mut App) + Clone + 'static,
{
    let mut container = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(9.0))
        .bg(palette.pill_bg)
        .border_1()
        .border_color(palette.hairline);
    for (idx, (label, active)) in items.iter().enumerate() {
        let on_select = on_select.clone();
        let active = *active;
        let btn_id = gpui::SharedString::from(format!("{id}-{idx}"));
        let active_bg = palette.surface_1;
        let active_border = palette.hairline_strong;
        let hover_fg = palette.text_primary;
        container = container.child(
            div()
                .id(btn_id)
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .text_size(px(11.5))
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(if active {
                    palette.text_primary
                } else {
                    palette.text_secondary
                })
                .when(active, |el| {
                    el.bg(active_bg).border_1().border_color(active_border)
                })
                .when(!active, |el| el.hover(move |s| s.text_color(hover_fg)))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| on_select(idx, window, cx))
                .child(*label),
        );
    }
    container.into_any_element()
}

struct TextTooltip(SharedString, ThemePalette);

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(9.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .bg(self.1.popover_bg)
            .border_1()
            .border_color(self.1.popover_border)
            .font_family(crate::theme::FONT_UI)
            .text_size(px(11.0))
            .text_color(self.1.text_primary)
            .child(self.0.clone())
    }
}

/// A plain text hint for `.tooltip(..)`.
pub fn text_tooltip(
    text: impl Into<SharedString>,
    palette: &ThemePalette,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let (text, palette) = (text.into(), *palette);
    move |_, cx| cx.new(|_| TextTooltip(text.clone(), palette)).into()
}
