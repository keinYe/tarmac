//! Resident per-session GPUI terminal view, selection, IME and daemon stream wiring.

use std::ops::Range;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gpui::{
    Action, App, Bounds, ClipboardEntry, ClipboardItem, Context, ExternalPaths, FocusHandle,
    Focusable, Font, FontFallbacks, FontStyle, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent, ShapedLine, Styled, Task,
    UTF16Selection, WeakEntity, Window, div, font, point, prelude::FluentBuilder, px, size,
};
use tarmac_term::SCROLLBACK;
use tarmac_term::alacritty_terminal::grid::Scroll;
use tarmac_term::alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use tarmac_term::alacritty_terminal::selection::{Selection, SelectionType};
use tarmac_term::alacritty_terminal::term::TermMode;
use tarmac_term::alacritty_terminal::term::cell::Flags;

use super::element::TerminalElement;
use super::geometry::{self, CellSize, GridSize, Half, ViewportCell};
use super::keys::{self, KeyAction, KeyInput, KeyModes, Mods};
use super::palette;
use super::paste::paste_bytes;
use super::scroll::{self, PtyMouse};
use super::stream::TerminalStream;
use crate::app::TarmacAppView;
use crate::daemon::{DaemonBridge, DaemonCommand};
use crate::remote::config::{LOCAL_HOST, split_id};
use crate::remote::hosts::{RemoteCommand, RemoteHostManager};
use crate::remote::upload::{format_uploaded_paths, normalize_clipboard_image};
use crate::theme::{FONT_CJK, FONT_MONO, FONT_SYMBOLS, ThemeMode, ThemePalette};

pub const FONT_SIZE: f32 = 16.0;
pub const LETTER_SPACING: f32 = 0.5;
pub const LINE_HEIGHT: f32 = 22.0;
pub const PADDING: f32 = 4.0;
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);

pub fn terminal_font(bold: bool, italic: bool) -> Font {
    Font {
        weight: if bold {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        },
        style: if italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        fallbacks: Some(FontFallbacks::from_fonts(vec![
            FONT_CJK.to_owned(),
            FONT_SYMBOLS.to_owned(),
        ])),
        ..font(FONT_MONO)
    }
}

pub fn measure_cell(window: &mut Window) -> CellSize {
    let scale = window.scale_factor();
    let text = window.text_system();
    let font_id = text.resolve_font(&terminal_font(false, false));
    let advance = text
        .advance(font_id, px(FONT_SIZE), 'm')
        .map(|s| s.width.as_f32())
        .unwrap_or(FONT_SIZE * 0.5);
    let snap = |v: f32| (v * scale).round().max(1.0) / scale;
    CellSize {
        width: snap(advance + LETTER_SPACING),
        height: snap(LINE_HEIGHT),
    }
}

pub struct TerminalPaneView {
    pub session_id: String,
    pub instance_id: String,
    pub(crate) stream: TerminalStream,
    bridge: DaemonBridge,
    remote_mgr: Option<RemoteHostManager>,
    pub(crate) focus: FocusHandle,
    pub(crate) cell: CellSize,
    pub(crate) grid: GridSize,
    pub(crate) marked: Option<String>,
    marked_selection: Option<Range<usize>>,
    pub(crate) marked_layout: Option<ShapedLine>,
    pub(crate) origin: Point<Pixels>,
    pub(crate) cursor_cell: (usize, usize),
    selecting: bool,
    /// A left press in an agent that tracks the mouse, until the pointer moves or the button is
    /// released: a click goes to the agent, a drag selects text (spec 10.6).
    pending_press: Option<MouseDownEvent>,
    /// The button whose press went to a mouse-tracking program, so its drag and release follow.
    reported_button: Option<u8>,
    scroll_remainder: f32,
    pending_uploads: usize,
    uploaded_paths: Vec<String>,
    queued_inputs: Vec<Vec<u8>>,
    upload_error: Option<String>,
    sync_task: Option<Task<()>>,
    pub(crate) cursor_blink_on: bool,
    cursor_blink_task: Option<Task<()>>,
    /// The path under the pointer while Ctrl is held, underlined (spec 15.5).
    pub(crate) link: Option<TerminalLink>,
    hover: Option<(usize, usize)>,
    ctrl: bool,
    /// The App, asked whether a path exists in the session's project and to open it.
    app: Option<WeakEntity<TarmacAppView>>,
    pub(crate) theme_mode: ThemeMode,
}

/// "Copy" in the terminal menu, with the text selected when the menu opened: output that arrives
/// while it is open may clear the selection.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, Action)]
#[action(namespace = tarmac_terminal, no_json)]
struct CopyText {
    text: String,
}

/// "Copy all" in the terminal menu: the scrollback and the screen.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, Action)]
#[action(namespace = tarmac_terminal, no_json)]
struct CopyAll;

/// A project path shown in the terminal: viewport row, columns `start..end`, and where to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLink {
    pub row: usize,
    pub start: usize,
    pub end: usize,
    pub path: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

impl TerminalPaneView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        instance_id: String,
        cols: u16,
        rows: u16,
        bridge: DaemonBridge,
        remote_mgr: Option<RemoteHostManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cell = measure_cell(window);
        let grid = GridSize {
            cols: cols.max(geometry::MIN_COLS),
            rows: rows.max(geometry::MIN_ROWS),
        };
        let stream = TerminalStream::new(grid.cols, grid.rows).expect("create terminal stream");
        Self {
            session_id,
            instance_id,
            stream,
            bridge,
            remote_mgr,
            focus: cx.focus_handle(),
            cell,
            grid,
            marked: None,
            marked_selection: None,
            marked_layout: None,
            origin: point(px(0.0), px(0.0)),
            cursor_cell: (0, 0),
            selecting: false,
            pending_press: None,
            reported_button: None,
            scroll_remainder: 0.0,
            pending_uploads: 0,
            uploaded_paths: Vec::new(),
            queued_inputs: Vec::new(),
            upload_error: None,
            sync_task: None,
            cursor_blink_on: true,
            cursor_blink_task: None,
            link: None,
            hover: None,
            ctrl: false,
            app: None,
            theme_mode: ThemeMode::Dark,
        }
    }

    pub fn set_app(&mut self, app: WeakEntity<TarmacAppView>) {
        self.app = Some(app);
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if self.theme_mode != mode {
            self.theme_mode = mode;
            cx.notify();
        }
    }

    /// The text of a viewport row and the column of each of its characters.
    fn row_text(&self, row: usize) -> (String, Vec<usize>) {
        let term = self.stream.terminal().term();
        let grid = term.grid();
        let line = Line(geometry::viewport_to_line(row, grid.display_offset()));
        let cells = &grid[line];
        let mut text = String::new();
        let mut columns = Vec::new();
        for col in 0..usize::from(self.grid.cols) {
            let cell = &cells[Column(col)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            text.push(cell.c);
            columns.push(col);
        }
        (text, columns)
    }

    /// The project path at a viewport cell, if the session's project has that file. Asks
    /// the App for the project's file list when it has none yet.
    fn link_at(&self, row: usize, col: usize, cx: &mut Context<Self>) -> Option<TerminalLink> {
        let app = self.app.as_ref()?.upgrade()?;
        let (text, columns) = self.row_text(row);
        let found = crate::files::ops::path_refs(&text).into_iter().find(|r| {
            let start = columns.get(r.start).copied().unwrap_or(usize::MAX);
            let end = columns
                .get(r.end)
                .copied()
                .unwrap_or(usize::from(self.grid.cols));
            (start..end).contains(&col)
        })?;
        match app
            .read(cx)
            .terminal_path_known(&self.session_id, &found.path)
        {
            Some(true) => {}
            Some(false) => return None,
            None => {
                let session = self.session_id.clone();
                cx.defer(move |cx| {
                    app.update(cx, |app, _| app.want_terminal_index(&session, false));
                });
                return None;
            }
        }
        Some(TerminalLink {
            row,
            start: columns[found.start],
            end: columns
                .get(found.end)
                .copied()
                .unwrap_or(usize::from(self.grid.cols)),
            path: found.path,
            line: found.line,
            column: found.column,
        })
    }

    fn refresh_link(&mut self, cx: &mut Context<Self>) {
        let link = match (self.ctrl, self.hover) {
            (true, Some((row, col))) => self.link_at(row, col, cx),
            _ => None,
        };
        if link != self.link {
            self.link = link;
            cx.notify();
        }
    }

    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pressed = event.modifiers.control && !self.ctrl;
        self.ctrl = event.modifiers.control;
        if pressed && let Some(app) = self.app.as_ref().and_then(|app| app.upgrade()) {
            // Files created since the list was read show up on the next press.
            let session = self.session_id.clone();
            cx.defer(move |cx| {
                app.update(cx, |app, _| app.want_terminal_index(&session, true));
            });
        }
        self.refresh_link(cx);
    }

    fn open_link(&self, link: &TerminalLink, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app) = self.app.as_ref().and_then(|app| app.upgrade()) else {
            return;
        };
        let (session, link) = (self.session_id.clone(), link.clone());
        app.update(cx, |app, cx| {
            app.open_terminal_path(&session, &link.path, link.line, link.column, window, cx)
        });
    }

    fn selected_text(&self) -> Option<String> {
        let text = self.stream.terminal().term().selection_to_string()?;
        (!text.is_empty()).then_some(text)
    }

    fn copy_all(&mut self, _: &CopyAll, _window: &mut Window, cx: &mut Context<Self>) {
        let screen = self.stream.terminal().screen_text(SCROLLBACK, true);
        let text = screen.text.trim_end_matches('\n');
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        if let Some(app) = self.app.as_ref().and_then(|app| app.upgrade()) {
            let lines = text.lines().count();
            app.update(cx, |app, cx| {
                app.toast(format!("已复制终端全部内容，共 {lines} 行"));
                cx.notify();
            });
        }
    }

    /// Right-click: copy, and "open in file browser" when the pointer is on a project path.
    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The menu dispatches its actions to the focused element.
        window.focus(&self.focus, cx);
        let mut menu = gpui_component::native_menu::NativeMenu::new();
        let cell = self.viewport_cell(event.position);
        if let Some(link) = self.link_at(cell.row, cell.col, cx) {
            let shown = match link.line {
                Some(line) => format!("{}:{line}", link.path),
                None => link.path.clone(),
            };
            menu = menu
                .menu(
                    format!("在文件浏览中打开 {shown}"),
                    Box::new(crate::files::ui::OpenTerminalPath {
                        session: self.session_id.clone(),
                        path: link.path,
                        line: link.line.unwrap_or(0),
                        column: link.column.unwrap_or(0),
                    }),
                )
                .separator();
        }
        let selected = self.selected_text();
        menu.menu_with_disabled(
            "复制",
            selected.is_none(),
            Box::new(CopyText {
                text: selected.unwrap_or_default(),
            }),
        )
        .menu("复制全部内容", Box::new(CopyAll))
        .show(event.position, window, cx);
        cx.stop_propagation();
    }

    fn send_ack(&self, seq: u64) {
        let (host_id, raw_sid) = split_id(&self.session_id);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::Ack {
                session_id: self.session_id.clone(),
                instance_id: self.instance_id.clone(),
                seq,
            });
        } else if let Some(mgr) = &self.remote_mgr {
            mgr.send(RemoteCommand::Ack {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id: self.instance_id.clone(),
                seq,
            });
        }
    }

    fn send_resize(&self, cols: u16, rows: u16) {
        let (host_id, raw_sid) = split_id(&self.session_id);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::Resize {
                session_id: self.session_id.clone(),
                instance_id: self.instance_id.clone(),
                cols,
                rows,
            });
        } else if let Some(mgr) = &self.remote_mgr {
            mgr.send(RemoteCommand::Resize {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id: self.instance_id.clone(),
                cols,
                rows,
            });
        }
    }

    fn dispatch_raw_input(&self, bytes: &[u8]) {
        let data = STANDARD.encode(bytes);
        let (host_id, raw_sid) = split_id(&self.session_id);
        if host_id == LOCAL_HOST {
            self.bridge.send(DaemonCommand::Input {
                session_id: self.session_id.clone(),
                instance_id: self.instance_id.clone(),
                data,
                binary: true,
            });
        } else if let Some(mgr) = &self.remote_mgr {
            mgr.send(RemoteCommand::Input {
                host_id: host_id.to_owned(),
                session_id: raw_sid.to_owned(),
                instance_id: self.instance_id.clone(),
                data,
                binary: true,
            });
        }
    }

    pub fn prepare_for_attach(&mut self, instance_id: String, cx: &mut Context<Self>) {
        self.instance_id = instance_id;
        self.stream.prepare();
        cx.notify();
    }

    pub fn mark_disconnected(&mut self, cx: &mut Context<Self>) {
        self.stream.mark_disconnected();
        cx.notify();
    }

    pub fn apply_snapshot(
        &mut self,
        seq: u64,
        format: u32,
        data: &[u8],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let ack_seq = self.stream.apply_snapshot_bytes(seq, format, data)?;
        self.grid = GridSize {
            cols: self.stream.terminal().cols(),
            rows: self.stream.terminal().rows(),
        };
        self.send_ack(ack_seq);
        self.schedule_sync_timeout(window, cx);
        cx.notify();
        Ok(())
    }

    pub fn apply_output(
        &mut self,
        first: u64,
        chunks: &[Vec<u8>],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let ack_seq = self.stream.apply_output_bytes(first, chunks)?;
        self.send_ack(ack_seq);
        self.schedule_sync_timeout(window, cx);
        cx.notify();
        Ok(())
    }

    pub fn apply_resize(
        &mut self,
        seq: u64,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let ack_seq = self.stream.apply_resize(seq, cols, rows)?;
        self.grid = GridSize { cols, rows };
        self.send_ack(ack_seq);
        cx.notify();
        Ok(())
    }

    fn schedule_sync_timeout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(deadline) = self.stream.terminal().sync_deadline() else {
            self.sync_task = None;
            return;
        };
        if self.sync_task.is_some() {
            return;
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        self.sync_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sync_task = None;
                if this
                    .stream
                    .terminal()
                    .sync_deadline()
                    .is_some_and(|d| d <= Instant::now())
                {
                    let _ = this.stream.terminal_mut().flush_sync();
                    cx.notify();
                }
                this.schedule_sync_timeout(window, cx);
            });
        }));
    }

    pub(crate) fn sync_cursor_blink(
        &mut self,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !active {
            self.cursor_blink_task = None;
            self.cursor_blink_on = true;
            return;
        }
        if self.cursor_blink_task.is_some() {
            return;
        }
        self.cursor_blink_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
                let keep_going = this.update_in(cx, |this, window, cx| {
                    let active = window.is_window_active() && this.focus.is_focused(window);
                    if !active {
                        this.cursor_blink_on = true;
                        this.cursor_blink_task = None;
                        cx.notify();
                        return false;
                    }
                    this.cursor_blink_on = !this.cursor_blink_on;
                    cx.notify();
                    true
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn reset_cursor_blink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cursor_blink_on = true;
        self.cursor_blink_task = None;
        let active = window.is_window_active() && self.focus.is_focused(window);
        self.sync_cursor_blink(active, window, cx);
    }

    pub(crate) fn set_grid(&mut self, grid: GridSize) {
        if grid == self.grid {
            return;
        }
        self.grid = grid;
        let _ = self.stream.terminal_mut().resize(grid.cols, grid.rows);
        if self.stream.is_ready() {
            self.send_resize(grid.cols, grid.rows);
        }
    }

    fn send_input(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if bytes.is_empty() || !self.stream.is_ready() {
            return;
        }
        self.upload_error = None;
        let term = self.stream.terminal_mut().term_mut();
        term.scroll_display(Scroll::Bottom);
        term.selection = None;
        if self.pending_uploads > 0 {
            self.queued_inputs.push(bytes.to_vec());
        } else {
            self.dispatch_raw_input(bytes);
        }
        cx.notify();
    }

    pub fn finish_remote_upload(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        self.pending_uploads = self.pending_uploads.saturating_sub(1);
        match result {
            Ok(path) => self.uploaded_paths.push(path),
            Err(err) => self.upload_error = Some(err),
        }
        if self.pending_uploads == 0 {
            if !self.uploaded_paths.is_empty() && self.stream.is_ready() {
                let text = format_uploaded_paths(&self.uploaded_paths);
                let bracketed = self
                    .stream
                    .terminal()
                    .term_mode()
                    .contains(TermMode::BRACKETED_PASTE);
                self.dispatch_raw_input(&paste_bytes(&text, bracketed));
            }
            self.uploaded_paths.clear();
            for pending in std::mem::take(&mut self.queued_inputs) {
                if self.stream.is_ready() {
                    self.dispatch_raw_input(&pending);
                }
            }
        }
        cx.notify();
    }

    fn try_paste_remote_image(&mut self, item: &ClipboardItem) -> bool {
        let (host_id, _) = split_id(&self.session_id);
        if self.remote_mgr.is_none() || host_id == LOCAL_HOST || !self.stream.is_ready() {
            return false;
        }
        for entry in &item.entries {
            if let ClipboardEntry::Image(img) = entry {
                match normalize_clipboard_image(&img.bytes) {
                    Ok(bytes) => return self.enqueue_remote_image(bytes),
                    Err(err) => {
                        self.upload_error = Some(err);
                        return true;
                    }
                }
            }
        }
        let mut uploaded = false;
        for entry in &item.entries {
            if let ClipboardEntry::ExternalPaths(paths) = entry {
                for path in &paths.0 {
                    if let Ok(raw) = std::fs::read(path)
                        && let Ok(bytes) = normalize_clipboard_image(&raw)
                        && self.enqueue_remote_image(bytes)
                    {
                        uploaded = true;
                    }
                }
            }
        }
        uploaded
    }

    fn enqueue_remote_image(&mut self, bytes: Vec<u8>) -> bool {
        let (host_id, raw_sid) = split_id(&self.session_id);
        let Some(mgr) = &self.remote_mgr else {
            return false;
        };
        if host_id == LOCAL_HOST || !self.stream.is_ready() {
            return false;
        }
        self.upload_error = None;
        self.pending_uploads += 1;
        mgr.send(RemoteCommand::UploadImage {
            host_id: host_id.to_owned(),
            session_id: raw_sid.to_owned(),
            instance_id: self.instance_id.clone(),
            bytes,
        });
        true
    }

    fn on_drop_paths(
        &mut self,
        paths: &ExternalPaths,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.remote_mgr.is_none() || paths.0.is_empty() {
            return;
        }
        for path in &paths.0 {
            match std::fs::read(path) {
                Ok(raw) => match normalize_clipboard_image(&raw) {
                    Ok(bytes) => {
                        let _ = self.enqueue_remote_image(bytes);
                    }
                    Err(err) => {
                        self.upload_error = Some(err);
                    }
                },
                Err(err) => {
                    self.upload_error = Some(format!("读取拖入图片失败：{err}"));
                }
            }
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_cursor_blink(window, cx);
        let ks = &event.keystroke;
        if self.remote_mgr.is_some()
            && ks.modifiers.control
            && !ks.modifiers.shift
            && !ks.modifiers.alt
            && !ks.modifiers.platform
            && ks.key.eq_ignore_ascii_case("v")
            && let Some(item) = cx.read_from_clipboard()
            && self.try_paste_remote_image(&item)
        {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let input = KeyInput {
            key: &ks.key,
            key_char: ks.key_char.as_deref(),
            mods: Mods {
                ctrl: ks.modifiers.control,
                alt: ks.modifiers.alt,
                shift: ks.modifiers.shift,
                platform: ks.modifiers.platform,
            },
        };
        let modes = KeyModes {
            app_cursor: self
                .stream
                .terminal()
                .term_mode()
                .contains(TermMode::APP_CURSOR),
        };
        match keys::encode(input, modes) {
            KeyAction::Send(bytes) => {
                self.send_input(&bytes, cx);
                cx.stop_propagation();
            }
            KeyAction::Copy => {
                if let Some(text) = self.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                cx.stop_propagation();
            }
            KeyAction::Paste => {
                if let Some(item) = cx.read_from_clipboard() {
                    if !self.try_paste_remote_image(&item)
                        && let Some(text) = item.text()
                    {
                        let bracketed = self
                            .stream
                            .terminal()
                            .term_mode()
                            .contains(TermMode::BRACKETED_PASTE);
                        self.send_input(&paste_bytes(&text, bracketed), cx);
                    } else {
                        cx.notify();
                    }
                }
                cx.stop_propagation();
            }
            KeyAction::Text | KeyAction::Ignore => {}
        }
    }

    fn viewport_cell(&self, position: Point<Pixels>) -> ViewportCell {
        let local = position - self.origin;
        geometry::pixel_to_cell(local.x.as_f32(), local.y.as_f32(), self.cell, self.grid)
    }

    fn grid_point(&self, position: Point<Pixels>) -> (GridPoint, Side) {
        let cell = self.viewport_cell(position);
        let offset = self.stream.terminal().term().grid().display_offset();
        let point = GridPoint::new(
            Line(geometry::viewport_to_line(cell.row, offset)),
            Column(cell.col),
        );
        let side = match cell.half {
            Half::Left => Side::Left,
            Half::Right => Side::Right,
        };
        (point, side)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.reset_cursor_blink(window, cx);
        if event.modifiers.control {
            let cell = self.viewport_cell(event.position);
            if let Some(link) = self.link_at(cell.row, cell.col, cx) {
                self.open_link(&link, window, cx);
                return;
            }
        }
        if self.mouse_tracking(event.modifiers.shift).is_some() && self.runs_agent(cx) {
            self.pending_press = Some(event.clone());
            return;
        }
        if self.press_to_pty(event, cx) {
            return;
        }
        self.start_selection(event);
        cx.notify();
    }

    fn runs_agent(&self, cx: &App) -> bool {
        self.app
            .as_ref()
            .and_then(|app| app.upgrade())
            .is_some_and(|app| app.read(cx).session_runs_agent(&self.session_id))
    }

    fn start_selection(&mut self, event: &MouseDownEvent) {
        let (point, side) = self.grid_point(event.position);
        let ty = match event.click_count {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.stream.terminal_mut().term_mut().selection = Some(Selection::new(ty, point, side));
        self.selecting = true;
    }

    fn on_middle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.press_to_pty(event, cx);
    }

    /// The terminal mode when the pointer belongs to the program, under the same conditions as the
    /// wheel; Shift keeps it for local selection.
    fn mouse_tracking(&self, shift: bool) -> Option<TermMode> {
        let terminal = self.stream.terminal();
        let mode = terminal.term_mode();
        (!shift
            && self.stream.is_ready()
            && mode.intersects(TermMode::MOUSE_MODE)
            && terminal.term().grid().display_offset() == 0)
            .then_some(mode)
    }

    fn report_mouse(
        &mut self,
        mode: TermMode,
        position: Point<Pixels>,
        modifiers: gpui::Modifiers,
        event: PtyMouse,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(bytes) = scroll::pty_mouse(mode, self.viewport_cell(position), modifiers, event)
        else {
            return false;
        };
        // Moving the pointer is not input: the text selected with Shift stays, to be copied.
        let selection = match event {
            PtyMouse::Motion => self.stream.terminal().term().selection.clone(),
            _ => None,
        };
        self.send_input(&bytes, cx);
        if selection.is_some() {
            self.stream.terminal_mut().term_mut().selection = selection;
        }
        true
    }

    fn press_to_pty(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) -> bool {
        let Some(button) = button_code(event.button) else {
            return false;
        };
        let Some(mode) = self.mouse_tracking(event.modifiers.shift) else {
            return false;
        };
        let pressed = PtyMouse::Press(button);
        let sent = self.report_mouse(mode, event.position, event.modifiers, pressed, cx);
        if sent {
            self.reported_button = Some(button);
        }
        sent
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cell = self.viewport_cell(event.position);
        let moved = self.hover != Some((cell.row, cell.col));
        if moved {
            self.hover = Some((cell.row, cell.col));
            self.ctrl = event.modifiers.control;
            self.refresh_link(cx);
        }
        if let Some(press) = self.pending_press.take()
            && event.dragging()
        {
            let start = self.viewport_cell(press.position);
            if (start.row, start.col) == (cell.row, cell.col) {
                self.pending_press = Some(press);
            } else {
                self.start_selection(&press);
            }
        }
        if let Some(button) = self.reported_button {
            if moved {
                let mode = self.stream.terminal().term_mode();
                let drag = PtyMouse::Drag(button);
                self.report_mouse(mode, event.position, event.modifiers, drag, cx);
            }
            return;
        }
        if moved
            && event.pressed_button.is_none()
            && let Some(mode) = self.mouse_tracking(event.modifiers.shift)
        {
            self.report_mouse(mode, event.position, event.modifiers, PtyMouse::Motion, cx);
        }
        if !self.selecting || !event.dragging() {
            return;
        }
        let (point, side) = self.grid_point(event.position);
        if let Some(selection) = self.stream.terminal_mut().term_mut().selection.as_mut() {
            selection.update(point, side);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left
            && let Some(press) = self.pending_press.take()
        {
            self.press_to_pty(&press, cx);
        }
        if let Some(button) = button_code(event.button)
            && self.reported_button == Some(button)
        {
            self.reported_button = None;
            let mode = self.stream.terminal().term_mode();
            let released = PtyMouse::Release(button);
            self.report_mouse(mode, event.position, event.modifiers, released, cx);
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        self.selecting = false;
        let term = self.stream.terminal_mut().term_mut();
        if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            term.selection = None;
        }
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let (x, y) = match event.delta {
            ScrollDelta::Lines(delta) => (delta.x, delta.y),
            ScrollDelta::Pixels(delta) => (
                delta.x.as_f32() / self.cell.height,
                delta.y.as_f32() / self.cell.height,
            ),
        };
        // GPUI may remap the vertical wheel to the horizontal axis when Shift is held.
        let delta = if event.shift && y == 0.0 { x } else { y };
        if delta == 0.0 || !delta.is_finite() {
            return;
        }
        cx.stop_propagation();
        let lines = delta + self.scroll_remainder;
        let whole = lines.trunc();
        self.scroll_remainder = lines - whole;
        let history = tarmac_term::SCROLLBACK as i32;
        let count = (whole as i32).clamp(-history, history);
        if count == 0 {
            return;
        }
        let terminal = self.stream.terminal();
        let page = i32::from(self.grid.rows);
        if !event.shift
            && self.stream.is_ready()
            && terminal.term().grid().display_offset() == 0
            && let Some(bytes) = scroll::pty_wheel(
                terminal.term_mode(),
                self.viewport_cell(event.position),
                event.modifiers,
                count.clamp(-page, page),
            )
        {
            self.send_input(&bytes, cx);
        } else {
            self.stream
                .terminal_mut()
                .term_mut()
                .scroll_display(Scroll::Delta(count));
            cx.notify();
        }
    }

    fn range_bounds(&self, range: Range<usize>) -> Bounds<Pixels> {
        let (col, row) = self.cursor_cell;
        let x = self.origin.x + px(col as f32 * self.cell.width);
        let y = self.origin.y + px(row as f32 * self.cell.height);
        let height = px(self.cell.height);
        match (&self.marked, &self.marked_layout) {
            (Some(text), Some(layout)) => {
                let start = layout.x_for_index(geometry::utf16_to_byte(text, range.start));
                let end =
                    layout.x_for_index(geometry::utf16_to_byte(text, range.end.max(range.start)));
                Bounds::new(point(x + start, y), size(end - start, height))
            }
            _ => Bounds::new(point(x, y), size(px(self.cell.width), height)),
        }
    }
}

/// Buttons reported to mouse-tracking programs; right click stays the Tarmac context menu.
fn button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        _ => None,
    }
}

impl Focusable for TerminalPaneView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalPaneView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let term_pal = palette::TerminalPalette::for_mode(self.theme_mode);
        let ui_pal = ThemePalette::for_mode(self.theme_mode);
        div()
            .relative()
            .size_full()
            .bg(palette::to_hsla(term_pal.background))
            .track_focus(&self.focus)
            .key_context("Terminal")
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(|_, copy: &CopyText, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy.text.clone()));
            }))
            .on_action(cx.listener(Self::copy_all))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_middle_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_drop(cx.listener(Self::on_drop_paths))
            .child(TerminalElement::new(cx.entity()))
            .when_some(self.upload_error.clone(), |el, err| {
                el.child(
                    div()
                        .absolute()
                        .right(px(14.0))
                        .bottom(px(14.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(ui_pal.popover_bg)
                        .border_1()
                        .border_color(ui_pal.sys_red)
                        .text_size(px(12.0))
                        .text_color(ui_pal.sys_red)
                        .child(err),
                )
            })
    }
}

impl gpui::EntityInputHandler for TerminalPaneView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text = self.marked.as_deref().unwrap_or("");
        let len = geometry::utf16_len(text);
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        adjusted_range.replace(start..end);
        Some(
            text[geometry::utf16_to_byte(text, start)..geometry::utf16_to_byte(text, end)]
                .to_owned(),
        )
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let len = self.marked.as_deref().map_or(0, geometry::utf16_len);
        let range = self.marked_selection.clone().unwrap_or(len..len);
        Some(UTF16Selection {
            range,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked
            .as_deref()
            .map(|text| 0..geometry::utf16_len(text))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        self.marked_selection = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_cursor_blink(window, cx);
        self.marked = None;
        self.marked_selection = None;
        self.send_input(text.as_bytes(), cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_text.is_empty() {
            self.marked = None;
            self.marked_selection = None;
        } else {
            let len = geometry::utf16_len(new_text);
            self.marked = Some(new_text.to_owned());
            self.marked_selection = new_selected_range.map(|r| r.start.min(len)..r.end.min(len));
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(self.range_bounds(range_utf16))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
