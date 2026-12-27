//! The read-only diff area shared by the file window and the Git history window
//! (`docs/app-rust-spec.md` section 15.11): unified or side by side, one file or a column of file
//! cards. Only the visible rows are laid out, and long lines scroll sideways under fixed line
//! numbers, both columns together.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, Context, Div, Font, FontWeight, Hsla, MouseButton, Pixels, Point,
    ScrollEvent, SharedString, Size, TextRun, Window, div, point, prelude::*, px, size,
};
use gpui_component::scroll::{Scrollbar, ScrollbarHandle};
use gpui_component::{VirtualListScrollHandle, v_virtual_list};

use super::chrome::text_tooltip;
use crate::app::TarmacAppView;
use crate::files::diff::{DiffLayout, DiffLine, LineKind, ParsedDiff};
use crate::theme::{self, ThemePalette};

const ROW_HEIGHT: f32 = 20.0;
const HEAD_HEIGHT: f32 = 36.0;
const NOTE_HEIGHT: f32 = 36.0;
const FOOT_HEIGHT: f32 = 8.0;
const CARD_GAP: f32 = 12.0;
const CARD_MARGIN: f32 = 14.0;
const CARD_RADIUS: f32 = 10.0;
const FONT_SIZE: f32 = 12.5;
const NUMBER_FONT_SIZE: f32 = 11.0;
const GUTTER_WIDTH: f32 = 3.0;
const MARK_WIDTH: f32 = 18.0;
/// Room kept after the end of the longest line.
const TEXT_END: f32 = 24.0;
/// ASCII lines longer than this are shaped only where they are visible.
const LONG_LINE: usize = 1000;

/// One file of a diff area.
#[derive(Clone)]
pub struct DiffFile {
    pub diff: Arc<ParsedDiff>,
    /// Shown after the lines: binary, no text change, cut off.
    pub note: Option<&'static str>,
}

/// What a diff area shows.
pub struct DiffArea {
    /// Names the content: the scroll position starts over when it changes.
    pub id: String,
    pub files: Vec<DiffFile>,
    /// The header of a file; with one, every file is a card. Without, the files are shown bare.
    pub head: Option<CardHead>,
    /// The layout to show, already fitted to `width`.
    pub layout: DiffLayout,
    pub width: f32,
}

/// Renders the header of the file with this index.
pub type CardHead = Rc<dyn Fn(usize, &mut Context<TarmacAppView>) -> AnyElement>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Space,
    Head(usize),
    /// A file and the row of its diff in the current layout.
    Line(usize, usize),
    Note(usize),
    /// The rounded end of a card whose last line may have a background.
    Foot,
}

impl Row {
    fn height(self) -> f32 {
        match self {
            Row::Space => CARD_GAP,
            Row::Head(_) => HEAD_HEIGHT,
            Row::Line(..) => ROW_HEIGHT,
            Row::Note(_) => NOTE_HEIGHT,
            Row::Foot => FOOT_HEIGHT,
        }
    }
}

/// The rows of `files`, top to bottom.
fn rows_of(files: &[DiffFile], split: bool, cards: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    for (index, file) in files.iter().enumerate() {
        if cards {
            rows.push(Row::Space);
            rows.push(Row::Head(index));
        }
        let lines = if split {
            file.diff.split.len()
        } else {
            file.diff.lines.len()
        };
        rows.extend((0..lines).map(|row| Row::Line(index, row)));
        if file.note.is_some() {
            rows.push(Row::Note(index));
        } else if cards {
            rows.push(Row::Foot);
        }
    }
    if cards {
        rows.push(Row::Space);
    }
    rows
}

/// The row that shows line `line` of file `file`.
fn row_showing(
    rows: &[Row],
    files: &[DiffFile],
    split: bool,
    file: usize,
    line: usize,
) -> Option<usize> {
    let first = rows.iter().position(|row| *row == Row::Line(file, 0))?;
    if !split {
        return Some(first + line);
    }
    let row = files[file]
        .diff
        .split
        .iter()
        .position(|row| row.old == Some(line) || row.new == Some(line))?;
    Some(first + row)
}

fn top_of(rows: &[Row], index: usize) -> f32 {
    rows[..index].iter().map(|row| row.height()).sum()
}

/// The rows last laid out, kept so that scrolling does not build them again.
#[derive(Default)]
struct Laid {
    id: String,
    files: Vec<DiffFile>,
    split: bool,
    rows: Rc<Vec<Row>>,
    sizes: Rc<Vec<Size<Pixels>>>,
}

/// Scroll position of one diff area; clones share it.
#[derive(Clone)]
pub struct DiffPane {
    list: VirtualListScrollHandle,
    /// How far the text is scrolled sideways, and how far it can be.
    x: Rc<Cell<f32>>,
    max_x: Rc<Cell<f32>>,
    laid: Rc<RefCell<Laid>>,
}

impl Default for DiffPane {
    fn default() -> Self {
        Self {
            list: VirtualListScrollHandle::new(),
            x: Rc::default(),
            max_x: Rc::default(),
            laid: Rc::default(),
        }
    }
}

/// One scrollbar pair for the whole area: down the list, and across the text of both columns.
impl ScrollbarHandle for DiffPane {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.list.bounds()
    }

    fn offset(&self) -> Point<Pixels> {
        point(px(-self.x.get()), self.list.offset().y)
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        self.scroll_x_to(-offset.x.as_f32());
        self.list.set_offset(point(px(0.0), offset.y));
    }

    fn content_size(&self) -> Size<Pixels> {
        size(
            self.list.bounds().size.width + px(self.max_x.get()),
            self.list.content_size().height,
        )
    }
}

impl DiffPane {
    fn scroll_x_to(&self, x: f32) -> bool {
        let x = x.clamp(0.0, self.max_x.get());
        self.x.replace(x) != x
    }

    /// Scrolls so that line `line` of file `file` is at the top.
    pub fn scroll_to_line(&self, file: usize, line: usize) {
        let laid = self.laid.borrow();
        if let Some(row) = row_showing(&laid.rows, &laid.files, laid.split, file, line) {
            self.list
                .set_offset(point(px(0.0), px(-top_of(&laid.rows, row))));
        }
    }

    /// The file and line of the topmost row that shows one, unless the area is at its top.
    fn top_line(&self) -> Option<(usize, usize)> {
        let laid = self.laid.borrow();
        let mut above = -self.list.offset().y.as_f32();
        if above <= 0.0 {
            return None;
        }
        let shown = laid.rows.iter().skip_while(|row| {
            above -= row.height();
            above >= 0.0
        });
        shown
            .filter_map(|row| match *row {
                Row::Line(file, row) if laid.split => {
                    let pair = laid.files[file].diff.split[row];
                    Some((file, pair.old.or(pair.new)?))
                }
                Row::Line(file, row) => Some((file, row)),
                _ => None,
            })
            .next()
    }

    /// Builds the rows when the content or the layout changed. New content starts at its top; a
    /// new layout keeps the topmost line in place.
    fn lay_out(&self, area: &DiffArea) {
        let split = area.layout == DiffLayout::Split;
        let (same_id, same) = {
            let laid = self.laid.borrow();
            let same_files = laid.files.len() == area.files.len()
                && laid
                    .files
                    .iter()
                    .zip(&area.files)
                    .all(|(a, b)| Arc::ptr_eq(&a.diff, &b.diff) && a.note == b.note);
            let same_id = laid.id == area.id;
            (same_id, same_id && same_files && laid.split == split)
        };
        if same {
            return;
        }
        let top = if same_id { self.top_line() } else { None };
        if !same_id {
            self.list.set_offset(point(px(0.0), px(0.0)));
            self.x.set(0.0);
        }
        let rows = rows_of(&area.files, split, area.head.is_some());
        let sizes = rows.iter().map(|row| size(px(0.0), px(row.height())));
        let sizes = Rc::new(sizes.collect());
        *self.laid.borrow_mut() = Laid {
            id: area.id.clone(),
            files: area.files.clone(),
            split,
            rows: Rc::new(rows),
            sizes,
        };
        if let Some((file, line)) = top {
            self.scroll_to_line(file, line);
        }
    }

    pub fn render(
        &self,
        area: DiffArea,
        palette: &ThemePalette,
        window: &mut Window,
        cx: &mut Context<TarmacAppView>,
    ) -> AnyElement {
        self.lay_out(&area);
        let (rows, sizes) = {
            let laid = self.laid.borrow();
            (laid.rows.clone(), laid.sizes.clone())
        };
        let split = area.layout == DiffLayout::Split;
        let cards = area.head.is_some();
        let inner = area.width - if cards { 2.0 * CARD_MARGIN + 2.0 } else { 0.0 };
        let font = gpui::font(theme::FONT_MONO);
        let advance = advance(&font, FONT_SIZE, window);
        let digit = self::advance(&font, NUMBER_FONT_SIZE, window);
        let columns: Vec<Columns> = area
            .files
            .iter()
            .map(|file| {
                let digits = file.diff.last_number().max(100).ilog10() as f32 + 1.0;
                let number = (digits * digit).ceil() + 16.0;
                let text = if split {
                    inner / 2.0 - GUTTER_WIDTH - number - MARK_WIDTH
                } else {
                    inner - GUTTER_WIDTH - 2.0 * number - MARK_WIDTH
                };
                let widest = file.diff.lines.get(file.diff.widest);
                let longest = widest.map_or(0.0, |l| text_width(&l.text, &font, advance, window));
                Columns {
                    number,
                    text,
                    max_x: (longest + TEXT_END - text).max(0.0),
                    advance,
                }
            })
            .collect();
        let max_x = columns.iter().fold(0.0, |max: f32, c| max.max(c.max_x));
        self.max_x.set(max_x);
        self.scroll_x_to(self.x.get());

        let (pal, files, head, x) = (*palette, area.files, area.head, self.x.clone());
        let list = v_virtual_list(
            cx.entity(),
            "diff-rows",
            sizes,
            move |_, range, _, cx: &mut Context<TarmacAppView>| {
                range
                    .map(|index| {
                        let row = rows[index];
                        let content = match row {
                            Row::Space => return div().h(px(CARD_GAP)).into_any_element(),
                            Row::Head(file) => match &head {
                                Some(head) => head(file, cx),
                                None => div().into_any_element(),
                            },
                            Row::Line(file, row) => {
                                let columns = &columns[file];
                                // A file whose lines are shorter stops at its own end.
                                let shift = x.get().min(columns.max_x);
                                diff_row(&files[file].diff, row, split, columns, shift, &pal)
                            }
                            Row::Note(file) => div()
                                .size_full()
                                .flex()
                                .items_center()
                                .px(px(14.0))
                                .text_size(px(12.0))
                                .text_color(pal.text_tertiary)
                                .children(files[file].note)
                                .into_any_element(),
                            // Taller than the row, which cuts it: corners are at most half
                            // as round as their box is tall.
                            Row::Foot => div()
                                .absolute()
                                .bottom_0()
                                .left(px(CARD_MARGIN))
                                .right(px(CARD_MARGIN))
                                .h(px(24.0))
                                .rounded_b(px(CARD_RADIUS))
                                .bg(pal.surface_1)
                                .border_color(pal.hairline)
                                .border_l_1()
                                .border_r_1()
                                .border_b_1()
                                .into_any_element(),
                        };
                        let body = div()
                            .relative()
                            .w_full()
                            .h(px(row.height()))
                            .overflow_hidden();
                        if !cards || row == Row::Foot {
                            return body.child(content).into_any_element();
                        }
                        let top = matches!(row, Row::Head(_));
                        let last = matches!(row, Row::Note(_));
                        div()
                            .w_full()
                            .px(px(CARD_MARGIN))
                            .child(
                                body.bg(pal.surface_1)
                                    .border_color(pal.hairline)
                                    .border_l_1()
                                    .border_r_1()
                                    .when(top, |el| el.border_t_1().rounded_t(px(CARD_RADIUS)))
                                    .when(last, |el| el.border_b_1().rounded_b(px(CARD_RADIUS)))
                                    .child(content),
                            )
                            .into_any_element()
                    })
                    .collect::<Vec<_>>()
            },
        )
        .track_scroll(&self.list);

        let pane = self.clone();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(list)
            // Above the list, so that a sideways wheel turn does not reach it.
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .on_scroll(move |event: &ScrollEvent, window, cx| {
                        if pane.on_wheel(event, px(ROW_HEIGHT)) {
                            cx.stop_propagation();
                            window.refresh();
                        }
                    }),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(Scrollbar::new(self).id("diff-scrollbar")),
            )
            .into_any_element()
    }

    /// Scrolls sideways when the wheel turn means that; whether it was used.
    fn on_wheel(&self, event: &ScrollEvent, line_height: Pixels) -> bool {
        let delta = event.delta.pixel_delta(line_height);
        let across = if event.modifiers.shift && delta.x == Pixels::ZERO {
            delta.y
        } else if delta.x.abs() > delta.y.abs() {
            delta.x
        } else {
            return false;
        };
        if self.max_x.get() <= 0.0 {
            return false;
        }
        self.scroll_x_to(self.x.get() - across.as_f32());
        true
    }
}

/// The widths of one file's columns.
struct Columns {
    number: f32,
    text: f32,
    max_x: f32,
    /// The width of one ASCII character.
    advance: f32,
}

fn advance(font: &Font, font_size: f32, window: &Window) -> f32 {
    let text = window.text_system();
    text.advance(text.resolve_font(font), px(font_size), '0')
        .map_or(font_size * 0.6, |size| size.width.as_f32())
}

fn text_width(text: &str, font: &Font, advance: f32, window: &Window) -> f32 {
    if text.len() > LONG_LINE && text.is_ascii() {
        return text.len() as f32 * advance;
    }
    let run = TextRun {
        len: text.len(),
        font: font.clone(),
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text = SharedString::from(text.to_owned());
    let line = window
        .text_system()
        .shape_line(text, px(FONT_SIZE), &[run], None);
    line.width.as_f32()
}

/// The part of `text` to draw in a column `width` wide scrolled by `shift`, and where it starts.
fn visible_text(text: &str, shift: f32, width: f32, advance: f32) -> (&str, f32) {
    if text.len() <= LONG_LINE || !text.is_ascii() || advance <= 0.0 {
        return (text, -shift);
    }
    let first = ((shift / advance) as usize).min(text.len());
    let count = (width.max(0.0) / advance) as usize + 2;
    let last = (first + count).min(text.len());
    (&text[first..last], first as f32 * advance - shift)
}

fn diff_row(
    diff: &ParsedDiff,
    row: usize,
    split: bool,
    columns: &Columns,
    shift: f32,
    pal: &ThemePalette,
) -> AnyElement {
    if !split {
        let line = &diff.lines[row];
        return diff_cell(Some(line), &[line.old, line.new], columns, shift, pal)
            .size_full()
            .into_any_element();
    }
    let pair = diff.split[row];
    let old = pair.old.map(|index| &diff.lines[index]);
    let new = pair.new.map(|index| &diff.lines[index]);
    let half = |cell: Div| cell.w_1_2().h_full().flex_shrink_0();
    div()
        .size_full()
        .flex()
        .flex_row()
        .child(half(diff_cell(
            old,
            &[old.and_then(|l| l.old)],
            columns,
            shift,
            pal,
        )))
        .child(
            half(diff_cell(
                new,
                &[new.and_then(|l| l.new)],
                columns,
                shift,
                pal,
            ))
            .relative()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .h_full()
                    .w(px(1.0))
                    .bg(pal.hairline_strong),
            ),
        )
        .into_any_element()
}

/// One line with its numbers; `None` is the blank side of a side-by-side row.
fn diff_cell(
    line: Option<&DiffLine>,
    numbers: &[Option<usize>],
    columns: &Columns,
    shift: f32,
    pal: &ThemePalette,
) -> Div {
    let Some(line) = line else {
        return div().bg(pal.diff_blank);
    };
    let none = gpui::transparent_black();
    let (mark, fg, bg, gutter) = match line.kind {
        LineKind::Added => ("+", pal.diff_add_fg, pal.diff_add_bg, pal.sys_green),
        LineKind::Removed => ("−", pal.diff_del_fg, pal.diff_del_bg, pal.sys_red),
        LineKind::Same => ("", pal.text_primary, none, none),
        LineKind::Gap => ("⋯", pal.diff_hunk_fg, pal.diff_hunk_bg, none),
    };
    let (text, left) = visible_text(&line.text, shift, columns.text, columns.advance);
    let number = |n: &Option<usize>| {
        div()
            .w(px(columns.number))
            .flex_shrink_0()
            .pr(px(9.0))
            .flex()
            .justify_end()
            .text_size(px(NUMBER_FONT_SIZE))
            .text_color(pal.text_tertiary)
            .children(n.map(|n| n.to_string()))
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .bg(bg)
        .font_family(theme::FONT_MONO)
        .text_size(px(FONT_SIZE))
        .text_color(fg)
        .child(
            div()
                .w(px(GUTTER_WIDTH))
                .h_full()
                .flex_shrink_0()
                .bg(gutter),
        )
        .children(numbers.iter().map(number))
        .child(div().w(px(MARK_WIDTH)).flex_shrink_0().child(mark))
        .child(
            div().flex_1().min_w_0().overflow_hidden().child(
                div()
                    .relative()
                    .left(px(left))
                    .whitespace_nowrap()
                    .child(SharedString::from(text.to_owned())),
            ),
        )
}

/// "统一｜并排". Side by side is off while the area is too narrow for it.
pub fn layout_switch(
    id: &'static str,
    preferred: DiffLayout,
    width: f32,
    palette: &ThemePalette,
    cx: &mut Context<TarmacAppView>,
) -> AnyElement {
    let fits = width >= crate::files::diff::SPLIT_MIN_WIDTH;
    let shown = preferred.fitted(width);
    let button = |layout: DiffLayout, label: &'static str, hint: &'static str| {
        let active = shown == layout;
        let enabled = fits || layout == DiffLayout::Unified;
        let hover_fg = palette.text_primary;
        div()
            .id(SharedString::from(format!("{id}-{}", layout.as_str())))
            .flex()
            .items_center()
            .h(px(20.0))
            .px(px(10.0))
            .rounded(px(5.0))
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(match (enabled, active) {
                (false, _) => palette.text_quaternary,
                (true, true) => palette.text_primary,
                (true, false) => palette.text_secondary,
            })
            .when(active, |el| el.bg(palette.surface_1).shadow_sm())
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.text_color(hover_fg))
                    .on_mouse_down(MouseButton::Left, |_, window, cx: &mut App| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.set_diff_layout(layout, cx)))
            })
            .when(!enabled, |el| el.cursor_not_allowed())
            .tooltip(text_tooltip(hint, palette))
            .child(label)
    };
    let unified = button(DiffLayout::Unified, "统一", "删除与新增按顺序排在一栏");
    let split = button(
        DiffLayout::Split,
        "并排",
        if fits {
            "旧版本在左，新版本在右"
        } else {
            "Diff 区域不足 800 px，加宽窗口或收起左侧列表后可用"
        },
    );
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(palette.pill_bg)
        .border_1()
        .border_color(palette.hairline)
        .child(unified)
        .child(split)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::diff::parse_unified;

    fn file(diff: &str, note: Option<&'static str>) -> DiffFile {
        DiffFile {
            diff: Arc::new(parse_unified(diff)),
            note,
        }
    }

    fn area(id: &str, files: &[DiffFile], layout: DiffLayout) -> DiffArea {
        DiffArea {
            id: id.to_owned(),
            files: files.to_vec(),
            head: None,
            layout,
            width: 1000.0,
        }
    }

    #[test]
    fn cards_hold_every_file_and_bare_files_only_their_lines() {
        let files = [
            file("@@ -1,2 +1 @@\n-a\n-b\n+c\n", None),
            file("", Some("二进制")),
        ];
        assert_eq!(
            rows_of(&files, false, true),
            [
                Row::Space,
                Row::Head(0),
                Row::Line(0, 0),
                Row::Line(0, 1),
                Row::Line(0, 2),
                Row::Line(0, 3),
                Row::Foot,
                Row::Space,
                Row::Head(1),
                Row::Note(1),
                Row::Space,
            ]
        );
        // Side by side, "a" and "c" share a row.
        assert_eq!(
            rows_of(&files[..1], true, false),
            [Row::Line(0, 0), Row::Line(0, 1), Row::Line(0, 2)]
        );
        assert!(rows_of(&[], true, false).is_empty());
    }

    #[test]
    fn a_line_is_found_in_both_layouts() {
        let files = [
            file("@@ -1 +1 @@\n x\n", None),
            file("@@ -1,2 +1 @@\n-a\n-b\n+c\n@@ -9 +9 @@\n y\n", None),
        ];
        for split in [false, true] {
            let rows = rows_of(&files, split, true);
            // Line 4 of the second file is its second hunk header.
            let hunk = row_showing(&rows, &files, split, 1, 4).unwrap();
            assert_eq!(rows[hunk], Row::Line(1, if split { 3 } else { 4 }));
            assert_eq!(
                rows[hunk + 1],
                rows[row_showing(&rows, &files, split, 1, 5).unwrap()]
            );
        }
        assert_eq!(row_showing(&[], &[], false, 0, 0), None);
    }

    #[test]
    fn a_new_layout_keeps_the_top_line_and_new_content_starts_at_its_top() {
        let hunk = "@@ -1,2 +1 @@\n-a\n-b\n+c\n x\n";
        let files = [file(&hunk.repeat(50), None)];
        let pane = DiffPane::default();
        pane.lay_out(&area("a", &files, DiffLayout::Unified));
        // Line 100 is the header of the 21st hunk; each hunk is five lines or four rows.
        pane.scroll_to_line(0, 100);
        let y = |pane: &DiffPane| -pane.list.offset().y.as_f32() / ROW_HEIGHT;
        assert_eq!(y(&pane), 100.0);
        pane.lay_out(&area("a", &files, DiffLayout::Split));
        assert_eq!(y(&pane), 80.0);
        pane.lay_out(&area("a", &files, DiffLayout::Unified));
        assert_eq!(y(&pane), 100.0);
        // The same file read again stays where it is, another one starts over.
        let reread = [file(&hunk.repeat(50), None)];
        pane.lay_out(&area("a", &reread, DiffLayout::Unified));
        assert_eq!(y(&pane), 100.0);
        pane.x.set(5.0);
        pane.lay_out(&area("b", &reread, DiffLayout::Unified));
        assert_eq!((y(&pane), pane.x.get()), (0.0, 0.0));
    }

    #[test]
    fn a_long_line_is_drawn_only_where_it_is_visible() {
        let text = "0123456789".repeat(1000);
        // 100 px at 10 px a character, scrolled into the middle of character 25.
        assert_eq!(
            visible_text(&text, 254.0, 100.0, 10.0),
            ("567890123456", -4.0)
        );
        assert_eq!(visible_text(&text, 99_995.0, 100.0, 10.0), ("9", -5.0));
        assert_eq!(visible_text("short", 20.0, 100.0, 10.0), ("short", -20.0));
        let wide = "一".repeat(2000);
        assert_eq!(visible_text(&wide, 20.0, 100.0, 10.0), (&wide[..], -20.0));
    }
}
