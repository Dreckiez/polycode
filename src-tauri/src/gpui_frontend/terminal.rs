use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::{cell::Cell, rc::Rc};

use super::theme::{self, rgb};
use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Boundary, Column, Direction, Point as GridPoint},
    selection::{Selection, SelectionType},
    term::{
        cell::Flags,
        color::Colors,
        point_to_viewport,
        search::{RegexIter, RegexSearch},
        viewport_to_point, Config, Term, TermMode,
    },
    vte::ansi::{Color, CursorShape, NamedColor, Processor, StdSyncHandler},
};
use gpui::{
    canvas, div, prelude::*, Bounds, ClipboardItem, Context, ElementId, FocusHandle, FontWeight,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Rgba,
    ScrollWheelEvent, SharedString, Window,
};
use serde::Deserialize;
use tauri::{AppHandle, Listener, Manager};
use tauri_plugin_opener::OpenerExt;

use crate::pty;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    columns: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

#[derive(Clone)]
struct TerminalOutput(async_channel::Sender<Event>);

impl EventListener for TerminalOutput {
    fn send_event(&self, event: Event) {
        let _ = self.0.try_send(event);
    }
}

#[derive(Deserialize)]
struct PtyData {
    id: String,
    data: String,
}

pub(super) struct Terminal {
    app: AppHandle,
    id: String,
    listener: tauri::EventId,
    focus: FocusHandle,
    size: Size,
    parser: Processor<StdSyncHandler>,
    term: Term<TerminalOutput>,
    urls: Option<RegexSearch>,
    error: Option<String>,
    title: Option<String>,
    geometry: Rc<Cell<Option<Geometry>>>,
    dragged: bool,
    pressed: Option<Point<Pixels>>,
    scroll_fraction: f32,
}

#[derive(Clone, Copy)]
struct Geometry {
    bounds: Bounds<Pixels>,
    column: Pixels,
    line: Pixels,
}

impl Terminal {
    pub(super) fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(super) fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub(super) fn new(app: AppHandle, cwd: String, cx: &mut Context<Self>) -> Self {
        let id = format!("native-{}", uuid::Uuid::new_v4());
        let size = Size {
            columns: 100,
            rows: 13,
        };
        let (sender, receiver) = async_channel::unbounded();
        let output = app.listen("pty-data", {
            let id = id.clone();
            move |event| {
                if let Ok(PtyData { id: event_id, data }) = serde_json::from_str(event.payload()) {
                    if event_id == id {
                        let _ = sender.try_send(data);
                    }
                }
            }
        });
        let (events, term_events) = async_channel::unbounded();
        let terminal = Term::new(Config::default(), &size, TerminalOutput(events));
        let spawn = cx.background_executor().spawn({
            let app = app.clone();
            let id = id.clone();
            async move { pty::pty_spawn(app.clone(), app.state(), id, cwd, 100, 13) }
        });
        let cleanup = (app.clone(), id.clone());
        cx.spawn(async move |this, cx| {
            let result = spawn.await;
            let started = result.is_ok();
            if this
                .update(cx, |this, cx| {
                    match result {
                        Ok(_) => {
                            let _ = pty::pty_resize(
                                this.app.state(),
                                this.id.clone(),
                                this.size.columns as u16,
                                this.size.rows as u16,
                            );
                        }
                        Err(error) => this.error = Some(error),
                    }
                    cx.notify();
                })
                .is_err()
            {
                if started {
                    let (app, id) = cleanup;
                    tauri::async_runtime::spawn_blocking(move || {
                        let _ = pty::pty_kill(app.state(), id);
                    });
                }
                return;
            }
            while let Ok(data) = receiver.recv().await {
                if this
                    .update(cx, |this, cx| {
                        this.parser.advance(&mut this.term, data.as_bytes());
                        for data in (0..32).map_while(|_| receiver.try_recv().ok()) {
                            this.parser.advance(&mut this.term, data.as_bytes());
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = term_events.recv().await {
                if this
                    .update(cx, |this, cx| match event {
                        Event::PtyWrite(text) => this.write(text, cx),
                        Event::Title(title) => {
                            this.title = Some(title);
                            cx.notify();
                        }
                        Event::ResetTitle => {
                            this.title = None;
                            cx.notify();
                        }
                        _ => {}
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            app,
            id,
            listener: output,
            focus: cx.focus_handle(),
            size,
            parser: Processor::new(),
            term: terminal,
            urls: RegexSearch::new(r#"https?://[^\s"'<>]+"#).ok(),
            error: None,
            title: None,
            geometry: Rc::default(),
            dragged: false,
            pressed: None,
            scroll_fraction: 0.,
        }
    }

    fn write(&mut self, text: String, cx: &mut Context<Self>) {
        self.term.scroll_display(Scroll::Bottom);
        if let Err(error) = pty::pty_write(self.app.state(), self.id.clone(), text) {
            self.error = Some(error);
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.control && key.key == "j" {
            return;
        }
        if key.modifiers.control && !key.modifiers.alt && key.key == "c" {
            if let Some(text) = self
                .term
                .selection_to_string()
                .filter(|text| !text.is_empty())
            {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.term.selection = None;
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if key.modifiers.shift {
                cx.stop_propagation();
                return;
            }
        }
        if key.modifiers.control && !key.modifiers.alt && key.key == "v" {
            if let Some(text) = cx
                .read_from_clipboard()
                .and_then(|clipboard| clipboard.text())
            {
                let text = text.replace("\r\n", "\r").replace('\n', "\r");
                let text = if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
                    format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
                } else {
                    text
                };
                self.write(text, cx);
            }
            cx.stop_propagation();
            return;
        }
        if key.modifiers.shift && !key.modifiers.control && !key.modifiers.alt {
            let scroll = match key.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "home" => Some(Scroll::Top),
                "end" => Some(Scroll::Bottom),
                _ => None,
            };
            if let Some(scroll) = scroll {
                self.term.scroll_display(scroll);
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        let bytes = if key.modifiers.control && !key.modifiers.alt {
            match key.key.as_bytes() {
                [byte @ b'a'..=b'z'] => Some(char::from(byte - b'a' + 1).to_string()),
                _ => None,
            }
        } else {
            let cursor_prefix = if self.term.mode().contains(TermMode::APP_CURSOR) {
                "\x1bO"
            } else {
                "\x1b["
            };
            match key.key.as_str() {
                "enter" => Some("\r".into()),
                "backspace" => Some("\x7f".into()),
                "tab" => Some("\t".into()),
                "escape" => Some("\x1b".into()),
                "up" => Some(format!("{cursor_prefix}A")),
                "down" => Some(format!("{cursor_prefix}B")),
                "right" => Some(format!("{cursor_prefix}C")),
                "left" => Some(format!("{cursor_prefix}D")),
                "home" => Some(format!("{cursor_prefix}H")),
                "end" => Some(format!("{cursor_prefix}F")),
                "delete" => Some("\x1b[3~".into()),
                "insert" => Some("\x1b[2~".into()),
                "pageup" => Some("\x1b[5~".into()),
                "pagedown" => Some("\x1b[6~".into()),
                _ => key.key_char.clone(),
            }
        };
        if let Some(bytes) = bytes {
            self.term.selection = None;
            self.write(bytes, cx);
            cx.stop_propagation();
        }
    }

    fn grid_position(&self, position: Point<Pixels>) -> Option<(GridPoint, Direction)> {
        let geometry = self.geometry.get()?;
        let local = position - geometry.bounds.origin;
        let x = (f32::from(local.x) / f32::from(geometry.column))
            .clamp(0., self.size.columns as f32 - 0.01);
        let y =
            (f32::from(local.y) / f32::from(geometry.line)).clamp(0., self.size.rows as f32 - 0.01);
        let at = viewport_to_point(
            self.term.grid().display_offset(),
            GridPoint::new(y as usize, Column(x as usize)),
        );
        let side = if x.fract() < 0.5 {
            Direction::Left
        } else {
            Direction::Right
        };
        Some((at, side))
    }

    fn select_start(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        self.dragged = event.click_count > 1 || event.modifiers.shift;
        self.pressed = None;
        let Some((at, side)) = self.grid_position(event.position) else {
            return;
        };
        if event.modifiers.shift {
            if let Some(selection) = &mut self.term.selection {
                selection.update(at, side);
                self.pressed = Some(event.position);
                cx.notify();
                return;
            }
        }
        let mode = if event.modifiers.alt {
            SelectionType::Block
        } else {
            match event.click_count {
                2 => SelectionType::Semantic,
                3.. => SelectionType::Lines,
                _ => SelectionType::Simple,
            }
        };
        self.term.selection = Some(Selection::new(mode, at, side));
        self.pressed = Some(event.position);
        cx.notify();
    }

    fn select_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(origin) = self.pressed else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            self.pressed = None;
            return;
        }
        if !self.dragged {
            let distance = event.position - origin;
            if f32::from(distance.x).abs().max(f32::from(distance.y).abs()) < 3. {
                return;
            }
            self.dragged = true;
        }
        if let Some((at, side)) = self.grid_position(event.position) {
            if let Some(selection) = &mut self.term.selection {
                selection.update(at, side);
                cx.notify();
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.app.unlisten(self.listener);
        let app = self.app.clone();
        let id = self.id.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = pty::pty_kill(app.state(), id);
        });
    }
}

impl Render for Terminal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        const FONT: &str = "Cascadia Mono";
        let font_size = theme::font_px(13.);
        let line_height = theme::font_px(17.);
        let text_system = window.text_system();
        let font = text_system.resolve_font(&gpui::font(FONT));
        let advance = text_system
            .advance(font, font_size, 'M')
            .map(|size| size.width)
            .unwrap_or(theme::font_px(7.8))
            .max(gpui::px(1.));
        let viewport = cx.weak_entity();
        let geometry = self.geometry.clone();
        let old_size = self.size;
        let screen = self.term.renderable_content();
        let cursor = (screen.cursor.shape != CursorShape::Hidden && self.focus.is_focused(window))
            .then_some(screen.cursor.point);
        let mut rows = vec![Vec::new(); old_size.rows];
        for cell in screen.display_iter {
            if let Some(at) = point_to_viewport(screen.display_offset, cell.point) {
                if !cell.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    if let Some(row) = rows.get_mut(at.line) {
                        row.push(cell.point);
                    }
                }
            }
        }
        let mut links_by_line = HashMap::new();
        let regex = &mut self.urls;
        let terminal = &self.term;
        let body = rows.into_iter().enumerate().map(|(row, cells)| {
            let line_links = cells.first().and_then(|at| {
                let start = terminal.line_search_left(*at);
                let regex = regex.as_mut()?;
                Some(
                    links_by_line
                        .entry((start.line.0, start.column.0))
                        .or_insert_with(|| plain_links(terminal, start, regex)),
                )
            });
            let mut runs = Vec::<Run>::new();
            for at in cells {
                let cell = &terminal.grid()[at];
                let link = if let Some(link) = cell.hyperlink() {
                    let uri = link.uri();
                    is_http(uri).then(|| uri.to_owned())
                } else {
                    line_links.as_ref().and_then(|links| {
                        links
                            .iter()
                            .find_map(|(range, uri)| range.contains(&at).then(|| uri.clone()))
                    })
                };
                let paint = CellPaint {
                    foreground: cell.fg,
                    background: cell.bg,
                    flags: cell.flags & CellPaint::FLAGS,
                    cursor: cursor == Some(at),
                    selected: screen.selection.is_some_and(|selection| {
                        selection.contains(at)
                            || (cell.flags.contains(Flags::WIDE_CHAR)
                                && selection.contains(GridPoint::new(at.line, at.column + 1)))
                    }),
                };
                let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                if runs
                    .last()
                    .is_none_or(|run| run.link != link || run.paint != paint || paint.cursor)
                {
                    runs.push(Run {
                        text: String::new(),
                        link,
                        paint,
                        columns: 0,
                    });
                }
                let run = runs.last_mut().expect("a terminal cell has a run");
                run.columns += width;
                if paint.flags.contains(Flags::HIDDEN) {
                    run.text.extend(std::iter::repeat_n('\u{a0}', width));
                } else {
                    run.text.push(if cell.c == ' ' { '\u{a0}' } else { cell.c });
                    run.text.extend(cell.zerowidth().unwrap_or_default());
                }
            }
            div()
                .flex()
                .h(line_height)
                .line_height(line_height)
                .children(runs.into_iter().enumerate().map(|(index, run)| {
                    let (foreground, background) = run.paint.colors(screen.colors);
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "pty-{row}-{index}"
                        ))))
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .w(advance * run.columns as f32)
                        .text_color(foreground)
                        .when_some(background, |cell, background| cell.bg(background))
                        .when(run.paint.flags.contains(Flags::BOLD), |cell| {
                            cell.font_weight(FontWeight::BOLD)
                        })
                        .when(run.paint.flags.intersects(Flags::ALL_UNDERLINES), |cell| {
                            cell.underline()
                        })
                        .child(run.text)
                        .when_some(run.link, |element, uri| {
                            element.cursor_pointer().underline().on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if this.dragged {
                                        return;
                                    }
                                    if let Err(error) =
                                        this.app.opener().open_url(&uri, None::<&str>)
                                    {
                                        this.error = Some(error.to_string());
                                        cx.notify();
                                    }
                                },
                            ))
                        })
                }))
        });
        div()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x151515))
            .px_2()
            .py_1()
            .track_focus(&self.focus)
            .font_family(FONT)
            .text_size(font_size)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::select_start))
            .on_mouse_move(cx.listener(Self::select_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.pressed = None),
            )
            .on_key_down(cx.listener(Self::key_down))
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                this.scroll_fraction +=
                    f32::from(event.delta.pixel_delta(line_height).y) / f32::from(line_height);
                let rows = this.scroll_fraction.trunc() as i32;
                if rows != 0 {
                    this.scroll_fraction -= rows as f32;
                    this.term.scroll_display(Scroll::Delta(rows));
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .when_some(self.error.clone(), |view, error| {
                view.child(div().text_color(rgb(0xff9090)).child(error))
            })
            .child(
                div()
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                geometry.set(Some(Geometry {
                                    bounds,
                                    column: advance,
                                    line: line_height,
                                }));
                                let size = Size {
                                    columns: ((f32::from(bounds.size.width) / f32::from(advance))
                                        as usize)
                                        .clamp(2, 500),
                                    rows: ((f32::from(bounds.size.height) / f32::from(line_height))
                                        as usize)
                                        .clamp(1, 250),
                                };
                                if size != old_size {
                                    window.defer(cx, move |_, cx| {
                                        let _ = viewport.update(cx, |terminal, cx| {
                                            if terminal.size == size {
                                                return;
                                            }
                                            terminal.size = size;
                                            terminal.term.resize(size);
                                            let _ = pty::pty_resize(
                                                terminal.app.state(),
                                                terminal.id.clone(),
                                                size.columns as u16,
                                                size.rows as u16,
                                            );
                                            cx.notify();
                                        });
                                    });
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0()
                        .size_full(),
                    )
                    .children(body),
            )
    }
}

struct Run {
    text: String,
    link: Option<String>,
    paint: CellPaint,
    columns: usize,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct CellPaint {
    foreground: Color,
    background: Color,
    flags: Flags,
    cursor: bool,
    selected: bool,
}

impl CellPaint {
    const FLAGS: Flags = Flags::INVERSE
        .union(Flags::DIM)
        .union(Flags::BOLD)
        .union(Flags::HIDDEN)
        .union(Flags::ALL_UNDERLINES);

    fn colors(self, colors: &Colors) -> (Rgba, Option<Rgba>) {
        let surface = rgb(0x151515);
        if self.cursor {
            return (
                surface,
                Some(resolve_color(Color::Named(NamedColor::Cursor), colors)),
            );
        }
        if self.selected {
            return (rgb(0xebebeb), Some(rgb(0x34466c)));
        }
        let foreground = resolve_color(self.foreground, colors);
        let mut foreground = if self.flags.contains(Flags::DIM) {
            foreground.opacity(0.6)
        } else {
            foreground
        };
        let mut background = (self.background != Color::Named(NamedColor::Background)
            || colors[NamedColor::Background].is_some())
        .then(|| resolve_color(self.background, colors));
        if self.flags.contains(Flags::INVERSE) {
            let text = background.unwrap_or(surface);
            background = Some(foreground);
            foreground = text;
        }
        (foreground, background)
    }
}

fn resolve_color(color: Color, colors: &Colors) -> Rgba {
    let dynamic = |value: alacritty_terminal::vte::ansi::Rgb| {
        gpui::rgb(u32::from_be_bytes([0, value.r, value.g, value.b]))
    };
    let index = match color {
        Color::Spec(value) => return dynamic(value),
        Color::Indexed(index) => usize::from(index),
        Color::Named(name) => name as usize,
    };
    if let Some(value) = colors[index] {
        return dynamic(value);
    }
    match index {
        0..=15 => theme::ansi(index).unwrap_or_else(|| rgb(0xebebeb)),
        16..=231 => {
            let color = (index - 16) as u8;
            let level = |value| if value == 0 { 0 } else { 55 + value * 40 };
            gpui::rgb(u32::from_be_bytes([
                0,
                level(color / 36),
                level(color / 6 % 6),
                level(color % 6),
            ]))
        }
        232..=255 => {
            let level = 8 + ((index - 232) as u8) * 10;
            gpui::rgb(u32::from_be_bytes([0, level, level, level]))
        }
        257 => rgb(0x151515),
        258 => rgb(0xd8d8d8),
        _ => rgb(0xebebeb),
    }
}

fn is_http(url: &str) -> bool {
    url::Url::parse(url)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

fn plain_links(
    term: &Term<TerminalOutput>,
    at: GridPoint,
    regex: &mut RegexSearch,
) -> Vec<(RangeInclusive<GridPoint>, String)> {
    RegexIter::new(
        term.line_search_left(at),
        term.line_search_right(at),
        Direction::Right,
        term,
        regex,
    )
    .filter_map(|range| {
        let mut current = *range.start();
        let mut url = String::new();
        loop {
            let cell = &term.grid()[current];
            if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                url.push(cell.c);
            }
            if current >= *range.end() {
                break;
            }
            current = current.add(term, Boundary::None, 1);
        }
        let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', ')']);
        is_http(trimmed).then(|| (range, trimmed.to_owned()))
    })
    .collect()
}
