use std::collections::HashMap;
use std::ops::RangeInclusive;

use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    index::{Boundary, Direction, Point as GridPoint},
    term::{
        cell::Flags,
        point_to_viewport,
        search::{RegexIter, RegexSearch},
        Config, Term, TermMode,
    },
    vte::ansi::{CursorShape, Processor, StdSyncHandler},
};
use gpui::{
    div, prelude::*, px, rgb, Context, ElementId, FocusHandle, KeyDownEvent, MouseButton,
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
        if key.modifiers.control && key.modifiers.shift && key.key == "v" {
            if let Some(text) = cx
                .read_from_clipboard()
                .and_then(|clipboard| clipboard.text())
            {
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
                _ => key.key_char.clone(),
            }
        };
        if let Some(bytes) = bytes {
            self.write(bytes, cx);
            cx.stop_propagation();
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
        let window_width = window.viewport_size().width;
        let columns = (f32::from(window_width) / 7.8).floor() as usize;
        let size = Size {
            columns: columns.clamp(20, 240),
            rows: self.size.rows,
        };
        if size != self.size {
            self.size = size;
            self.term.resize(size);
            let _ = pty::pty_resize(
                self.app.state(),
                self.id.clone(),
                size.columns as u16,
                size.rows as u16,
            );
        }
        let screen = self.term.renderable_content();
        let cursor = (screen.cursor.shape != CursorShape::Hidden && self.focus.is_focused(window))
            .then_some(screen.cursor.point);
        let mut rows = vec![Vec::new(); size.rows];
        for cell in screen.display_iter {
            if let Some(at) = point_to_viewport(screen.display_offset, cell.point) {
                if !cell.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    rows[at.line].push((cell.point, cell.cell.c));
                }
            }
        }
        let mut links_by_line = HashMap::new();
        let regex = &mut self.urls;
        let terminal = &self.term;
        let body = rows.into_iter().enumerate().map(|(row, cells)| {
            let line_links = cells.first().and_then(|(at, _)| {
                let start = terminal.line_search_left(*at);
                let regex = regex.as_mut()?;
                Some(
                    links_by_line
                        .entry((start.line.0, start.column.0))
                        .or_insert_with(|| plain_links(terminal, start, regex)),
                )
            });
            let mut runs = Vec::<(String, Option<String>, bool)>::new();
            for (at, ch) in cells {
                let link = if let Some(link) = terminal.grid()[at].hyperlink() {
                    let uri = link.uri();
                    is_http(uri).then(|| uri.to_owned())
                } else {
                    line_links.as_ref().and_then(|links| {
                        links
                            .iter()
                            .find_map(|(range, uri)| range.contains(&at).then(|| uri.clone()))
                    })
                };
                let is_cursor = cursor == Some(at);
                if let Some((text, previous, was_cursor)) = runs.last_mut() {
                    if *previous == link && !*was_cursor && !is_cursor {
                        text.push(ch);
                        text.extend(terminal.grid()[at].zerowidth().unwrap_or_default());
                        continue;
                    }
                }
                let mut text = ch.to_string();
                text.extend(terminal.grid()[at].zerowidth().unwrap_or_default());
                runs.push((text, link, is_cursor));
            }
            div()
                .flex()
                .h(px(17.))
                .children(
                    runs.into_iter()
                        .enumerate()
                        .map(|(index, (text, link, cursor))| {
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "pty-{row}-{index}"
                                ))))
                                .whitespace_nowrap()
                                .when(cursor, |cell| {
                                    cell.bg(rgb(0xd8d8d8)).text_color(rgb(0x151515))
                                })
                                .child(text.replace(' ', "\u{a0}"))
                                .when_some(link, |element, uri| {
                                    element.cursor_pointer().text_color(rgb(0x80b6f5)).on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            if let Err(error) =
                                                this.app.opener().open_url(&uri, None::<&str>)
                                            {
                                                this.error = Some(error.to_string());
                                                cx.notify();
                                            }
                                        }),
                                    )
                                })
                        }),
                )
        });
        div()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x151515))
            .px_2()
            .py_1()
            .track_focus(&self.focus)
            .font_family("Cascadia Mono")
            .text_size(px(13.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
            )
            .on_key_down(cx.listener(Self::key_down))
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                let rows = (f32::from(event.delta.pixel_delta(px(17.)).y) / 17.) as i32;
                this.term.scroll_display(Scroll::Delta(rows));
                cx.notify();
                cx.stop_propagation();
            }))
            .when_some(self.error.clone(), |view, error| {
                view.child(div().text_color(rgb(0xff9090)).child(error))
            })
            .children(body)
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
