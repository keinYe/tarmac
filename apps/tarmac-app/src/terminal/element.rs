//! Cell-grid painter for `TerminalPaneView`.

use gpui::{
    App, Bounds, Element, ElementId, ElementInputHandler, Entity, GlobalElementId, Hsla,
    InspectorElementId, LayoutId, PaintQuad, Pixels, Point, ShapedLine, StrikethroughStyle, Style,
    TextAlign, TextRun, UnderlineStyle, Window, fill, outline, point, px, relative, size,
};
use tarmac_term::alacritty_terminal::index::Point as GridPoint;
use tarmac_term::alacritty_terminal::term::cell::Flags;
use tarmac_term::alacritty_terminal::vte::ansi::{CursorShape, Rgb};

use super::geometry::{self, GridSize};
use super::palette::{LIGHT_MIN_CONTRAST, TerminalPalette, to_hsla};
use super::view::{FONT_SIZE, PADDING, TerminalPaneView, terminal_font};

pub struct TerminalElement {
    view: Entity<TerminalPaneView>,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalPaneView>) -> Self {
        Self { view }
    }
}

pub struct Frame {
    backgrounds: Vec<PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<PaintQuad>,
    preedit: Option<(Point<Pixels>, ShapedLine, PaintQuad, Hsla)>,
    /// The underline of a Ctrl-hovered project path.
    link: Option<PaintQuad>,
}

#[derive(Clone, Copy, PartialEq)]
struct TextStyle {
    fg: Rgb,
    bold: bool,
    italic: bool,
    underline: bool,
    undercurl: bool,
    strike: bool,
}

struct Segment {
    col: usize,
    next_col: usize,
    text: String,
    runs: Vec<TextRun>,
}

impl Segment {
    fn push(&mut self, text: &str, style: TextStyle) {
        self.next_col += 1;
        let start = self.text.len();
        self.text.push_str(text);
        let len = self.text.len() - start;
        if let Some(last) = self.runs.last_mut()
            && same_style(last, style)
        {
            last.len += len;
            return;
        }
        self.runs.push(text_run(len, style));
    }
}

fn text_run(len: usize, style: TextStyle) -> TextRun {
    let color = to_hsla(style.fg);
    TextRun {
        len,
        font: terminal_font(style.bold, style.italic),
        color,
        background_color: None,
        underline: (style.underline || style.undercurl).then_some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(color),
            wavy: style.undercurl,
        }),
        strikethrough: style.strike.then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(color),
        }),
    }
}

fn same_style(run: &TextRun, style: TextStyle) -> bool {
    let other = text_run(0, style);
    run.color == other.color
        && run.font == other.font
        && run.underline == other.underline
        && run.strikethrough == other.strikethrough
}

fn rgb_eq(a: Rgb, b: Rgb) -> bool {
    a.r == b.r && a.g == b.g && a.b == b.b
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Frame;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Frame {
        let origin = bounds.origin + point(px(PADDING), px(PADDING));
        self.view.update(cx, |view, _| {
            let width = bounds.size.width.as_f32() - 2.0 * PADDING;
            let height = bounds.size.height.as_f32() - 2.0 * PADDING;
            view.origin = origin;
            view.set_grid(geometry::grid_size(width, height, view.cell));
        });

        let focused = self.view.read(cx).focus.is_focused(window);
        let active_focus = focused && window.is_window_active();
        self.view.update(cx, |view, cx| {
            view.sync_cursor_blink(active_focus, window, cx);
        });
        let view = self.view.read(cx);
        let pal = TerminalPalette::for_mode(view.theme_mode);
        let cw = view.cell.width;
        let lh = view.cell.height;
        let font_size = px(FONT_SIZE);
        let cell_origin =
            |col: usize, row: usize| origin + point(px(col as f32 * cw), px(row as f32 * lh));

        let content = view.stream.terminal().term().renderable_content();
        let offset = content.display_offset;
        let colors = content.colors;
        let cursor = content.cursor;
        let selection = content.selection;
        let has_preedit = view.marked.is_some();
        let cursor_visible = !active_focus || view.cursor_blink_on;
        let block_cursor =
            focused && !has_preedit && cursor_visible && cursor.shape == CursorShape::Block;
        let GridSize { rows, .. } = view.grid;

        let mut frame = Frame {
            backgrounds: Vec::new(),
            lines: Vec::new(),
            cursor: None,
            preedit: None,
            link: view
                .link
                .as_ref()
                .filter(|link| link.row < usize::from(rows))
                .map(|link| {
                    let at = cell_origin(link.start, link.row) + point(px(0.0), px(lh - 1.5));
                    fill(
                        Bounds::new(at, size(px((link.end - link.start) as f32 * cw), px(1.5))),
                        to_hsla(pal.link),
                    )
                }),
        };
        let mut cursor_wide = false;
        let mut bg_run: Option<(usize, usize, usize, Rgb)> = None;
        let mut segment: Option<(usize, Segment)> = None;

        let flush_bg = |run: Option<(usize, usize, usize, Rgb)>, out: &mut Vec<PaintQuad>| {
            if let Some((row, start, end, color)) = run {
                let at = cell_origin(start, row);
                out.push(fill(
                    Bounds::new(at, size(px((end - start) as f32 * cw), px(lh))),
                    to_hsla(color),
                ));
            }
        };
        let flush_text = |seg: Option<(usize, Segment)>,
                          out: &mut Vec<(Point<Pixels>, ShapedLine)>,
                          window: &mut Window| {
            let Some((row, seg)) = seg else { return };
            if seg.text.trim_end_matches(' ').is_empty() {
                return;
            }
            let line = window.text_system().shape_line(
                seg.text.into(),
                font_size,
                &seg.runs,
                Some(px(cw)),
            );
            out.push((cell_origin(seg.col, row), line));
        };

        for indexed in content.display_iter {
            let GridPoint { line, column } = indexed.point;
            let Some(row) = geometry::line_to_viewport(line.0, offset, rows) else {
                continue;
            };
            let col = column.0;
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let wide = cell.flags.contains(Flags::WIDE_CHAR);
            let span = if wide { 2 } else { 1 };

            let mut fg = pal.resolve(cell.fg, colors);
            let mut bg = pal.resolve(cell.bg, colors);
            if cell.flags.contains(Flags::DIM) {
                fg = pal.dim(fg);
            }
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg;
            }
            if selection.is_some_and(|s| s.contains_cell(&indexed, cursor.point, cursor.shape)) {
                bg = pal.selection;
            }
            let at_cursor = indexed.point == cursor.point;
            if at_cursor {
                cursor_wide = wide;
                if block_cursor {
                    fg = pal.background;
                    bg = pal.cursor;
                }
            }
            if pal.is_light && !cell.flags.contains(Flags::HIDDEN) && !(at_cursor && block_cursor) {
                fg = pal.ensure_min_contrast(fg, bg, LIGHT_MIN_CONTRAST);
            }

            let extends =
                matches!(bg_run, Some((r, _, end, c)) if r == row && end == col && rgb_eq(c, bg));
            if extends {
                if let Some(run) = bg_run.as_mut() {
                    run.2 = col + span;
                }
            } else {
                flush_bg(bg_run.take(), &mut frame.backgrounds);
                if !rgb_eq(bg, pal.background) {
                    bg_run = Some((row, col, col + span, bg));
                }
            }

            let style = TextStyle {
                fg,
                bold: cell.flags.contains(Flags::BOLD),
                italic: cell.flags.contains(Flags::ITALIC),
                underline: cell.flags.intersects(Flags::ALL_UNDERLINES)
                    && !cell.flags.contains(Flags::UNDERCURL),
                undercurl: cell.flags.contains(Flags::UNDERCURL),
                strike: cell.flags.contains(Flags::STRIKEOUT),
            };
            let mut text = String::new();
            let ch = if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                ' '
            } else {
                cell.c
            };
            text.push(if ch == '\t' { ' ' } else { ch });
            if let Some(zero_width) = cell.zerowidth() {
                text.extend(zero_width);
            }

            if wide {
                flush_text(segment.take(), &mut frame.lines, window);
                let shaped = window.text_system().shape_line(
                    text.clone().into(),
                    font_size,
                    &[text_run(text.len(), style)],
                    None,
                );
                let slack = (px(2.0 * cw) - shaped.width).max(px(0.)) / 2.0;
                frame
                    .lines
                    .push((cell_origin(col, row) + point(slack, px(0.)), shaped));
                continue;
            }
            let continues = matches!(&segment, Some((r, seg)) if *r == row && seg.next_col == col);
            if !continues {
                flush_text(segment.take(), &mut frame.lines, window);
                segment = Some((
                    row,
                    Segment {
                        col,
                        next_col: col,
                        text: String::new(),
                        runs: Vec::new(),
                    },
                ));
            }
            if let Some((_, seg)) = segment.as_mut() {
                seg.push(&text, style);
            }
        }
        flush_bg(bg_run.take(), &mut frame.backgrounds);
        flush_text(segment.take(), &mut frame.lines, window);

        let cursor_row = geometry::line_to_viewport(cursor.point.line.0, offset, rows);
        let cursor_col = cursor.point.column.0;
        let cursor_width = px(if cursor_wide { 2.0 * cw } else { cw });
        if let Some(row) = cursor_row
            && !has_preedit
            && cursor_visible
        {
            let at = cell_origin(cursor_col, row);
            let color = to_hsla(pal.cursor);
            frame.cursor = match cursor.shape {
                CursorShape::Hidden => None,
                CursorShape::Block if focused => None,
                CursorShape::Beam => Some(fill(Bounds::new(at, size(px(2.0), px(lh))), color)),
                CursorShape::Underline => Some(fill(
                    Bounds::new(
                        at + point(px(0.), px(lh - 2.0)),
                        size(cursor_width, px(2.0)),
                    ),
                    color,
                )),
                CursorShape::Block | CursorShape::HollowBlock => Some(outline(
                    Bounds::new(at, size(cursor_width, px(lh))),
                    color,
                    gpui::BorderStyle::Solid,
                )),
            };
        }

        let cursor_cell = (
            cursor_col,
            cursor_row.unwrap_or(rows.saturating_sub(1) as usize),
        );
        let mut preedit_layout = None;
        if let Some(text) = view.marked.clone() {
            let style = TextStyle {
                fg: pal.foreground,
                bold: false,
                italic: false,
                underline: true,
                undercurl: false,
                strike: false,
            };
            let shaped = window.text_system().shape_line(
                text.clone().into(),
                font_size,
                &[text_run(text.len(), style)],
                None,
            );
            let at = cell_origin(cursor_cell.0, cursor_cell.1);
            let cover = fill(
                Bounds::new(at, size(shaped.width.max(px(cw)), px(lh))),
                to_hsla(pal.background),
            );
            preedit_layout = Some(shaped.clone());
            frame.preedit = Some((at, shaped, cover, to_hsla(pal.cursor)));
        }

        let moved = self.view.update(cx, |view, _| {
            let moved = view.cursor_cell != cursor_cell;
            view.cursor_cell = cursor_cell;
            view.marked_layout = preedit_layout;
            moved
        });
        if moved && focused {
            window.invalidate_character_coordinates();
        }
        frame
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        frame: &mut Frame,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.view.read(cx).focus.clone();
        let lh = px(self.view.read(cx).cell.height);
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );
        for quad in frame.backgrounds.drain(..) {
            window.paint_quad(quad);
        }
        for (origin, line) in frame.lines.drain(..) {
            let _ = line.paint(origin, lh, TextAlign::Left, None, window, cx);
        }
        if let Some(quad) = frame.cursor.take() {
            window.paint_quad(quad);
        }
        if let Some(quad) = frame.link.take() {
            window.paint_quad(quad);
        }
        if let Some((origin, line, cover, caret_color)) = frame.preedit.take() {
            window.paint_quad(cover);
            let _ = line.paint(origin, lh, TextAlign::Left, None, window, cx);
            let caret = Bounds::new(origin + point(line.width, px(0.)), size(px(1.0), lh));
            window.paint_quad(fill(caret, caret_color));
        }
    }
}
