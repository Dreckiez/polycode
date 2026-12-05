use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use super::syntax::{self, Span};
use gpui::{
    div, fill, point, prelude::*, px, relative, rgb, size, App, AvailableSpace, Bounds,
    ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, GlobalElementId, InspectorElementId, KeyDownEvent, LayoutId,
    MouseButton, MouseDownEvent, Pixels, Point, Style, Task, TextAlign, TextRun, UTF16Selection,
    Window, WrappedLine,
};
use unicode_segmentation::UnicodeSegmentation;

fn line_height() -> Pixels {
    px(21.)
}

pub(super) struct Input {
    text: String,
    anchor: usize,
    cursor: usize,
    marked: Option<Range<usize>>,
    focus: FocusHandle,
    layout: Option<(Bounds<Pixels>, Vec<WrappedLine>)>,
    path: Option<String>,
    syntax: Arc<Vec<Span>>,
    analysis: Option<HighlightJob>,
}

struct HighlightJob {
    cancelled: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for HighlightJob {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Input {
    pub(super) fn new(text: String, cx: &mut Context<Self>) -> Self {
        Self {
            text,
            anchor: 0,
            cursor: 0,
            marked: None,
            focus: cx.focus_handle(),
            layout: None,
            path: None,
            syntax: Arc::new(Vec::new()),
            analysis: None,
        }
    }

    pub(super) fn new_file(path: String, text: String, cx: &mut Context<Self>) -> Self {
        let mut input = Self::new(text, cx);
        input.path = Some(path);
        input.highlight(Duration::ZERO, cx);
        input
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.replace(0..self.text.len(), "", cx);
        cx.notify();
    }

    pub(super) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn replace(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let start = range.start;
        let old_end = range.end;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.text.replace_range(range, &text);
        self.cursor = start + text.len();
        self.anchor = self.cursor;
        self.marked = None;
        if self.path.is_some() {
            let new_end = self.cursor;
            Arc::make_mut(&mut self.syntax).retain_mut(|span| {
                if span.bytes.end <= start {
                    return true;
                }
                if span.bytes.start >= old_end {
                    span.bytes = (span.bytes.start - old_end + new_end)
                        ..(span.bytes.end - old_end + new_end);
                    return true;
                }
                false
            });
            self.highlight(Duration::from_millis(180), cx);
        }
    }

    fn highlight(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        self.analysis = None;
        let text = self.text.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_flag = cancelled.clone();
        let executor = cx.background_executor().clone();
        let task = cx.spawn(async move |input, cx| {
            if !delay.is_zero() {
                executor.timer(delay).await;
            }
            let active = worker_flag.clone();
            let result = executor
                .spawn(async move { syntax::analyze(&path, &text, active) })
                .await;
            let Ok(spans) = result else { return };
            let _ = input.update(cx, |input, cx| {
                if worker_flag.load(Ordering::Relaxed) {
                    return;
                }
                input.syntax = Arc::new(spans);
                cx.notify();
            });
        });
        self.analysis = Some(HighlightJob {
            cancelled,
            _task: task,
        });
    }

    fn utf16(&self, byte: usize) -> usize {
        self.text[..byte].encode_utf16().count()
    }

    fn offset(text: &str, units: usize) -> usize {
        let mut consumed = 0;
        for (offset, scalar) in text.char_indices() {
            consumed += scalar.len_utf16();
            if consumed > units {
                return offset;
            }
        }
        text.len()
    }

    fn range(&self, utf16: Range<usize>) -> Range<usize> {
        Self::offset(&self.text, utf16.start)..Self::offset(&self.text, utf16.end)
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |scalar| self.cursor + scalar.len())
    }

    fn move_to(&mut self, offset: usize, select: bool) {
        self.cursor = offset;
        if !select {
            self.anchor = offset;
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let shift = key.modifiers.shift;
        let selected = self.selection();
        if key.modifiers.control && !key.modifiers.alt {
            match key.key.as_str() {
                "a" => {
                    self.anchor = 0;
                    self.cursor = self.text.len();
                }
                "c" | "x" => {
                    if !selected.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            self.text[selected.clone()].to_owned(),
                        ));
                        if key.key == "x" {
                            self.replace(selected, "", cx);
                        }
                    }
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.replace(selected, &text, cx);
                    }
                }
                _ => return,
            }
        } else {
            match key.key.as_str() {
                "left" => self.move_to(
                    if shift || selected.is_empty() {
                        self.previous()
                    } else {
                        selected.start
                    },
                    shift,
                ),
                "right" => self.move_to(
                    if shift || selected.is_empty() {
                        self.next()
                    } else {
                        selected.end
                    },
                    shift,
                ),
                "home" => self.move_to(
                    self.text[..self.cursor].rfind('\n').map_or(0, |n| n + 1),
                    shift,
                ),
                "end" => self.move_to(
                    self.text[self.cursor..]
                        .find('\n')
                        .map_or(self.text.len(), |n| self.cursor + n),
                    shift,
                ),
                "backspace" => self.replace(
                    if selected.is_empty() {
                        self.previous()..self.cursor
                    } else {
                        selected
                    },
                    "",
                    cx,
                ),
                "delete" => self.replace(
                    if selected.is_empty() {
                        self.cursor..self.next()
                    } else {
                        selected
                    },
                    "",
                    cx,
                ),
                "enter" => self.replace(selected, "\n", cx),
                _ => return,
            }
        }
        cx.notify();
        cx.stop_propagation();
    }

    fn position(&self, offset: usize) -> Option<Point<Pixels>> {
        let (bounds, lines) = self.layout.as_ref()?;
        let mut start = 0;
        let mut origin = bounds.origin;
        for line in lines {
            if offset <= start + line.len() {
                return line
                    .position_for_index(offset - start, line_height())
                    .map(|point| point + origin);
            }
            start += line.len() + 1;
            origin.y += line.size(line_height()).height;
        }
        Some(origin)
    }

    fn hit(&self, position: Point<Pixels>) -> usize {
        let Some((bounds, lines)) = &self.layout else {
            return 0;
        };
        let mut local = position - bounds.origin;
        let mut start = 0;
        for line in lines {
            let height = line.size(line_height()).height;
            if local.y < height {
                local.y = local.y.max(px(0.));
                let within = line
                    .closest_index_for_position(local, line_height())
                    .unwrap_or_else(|offset| offset);
                return (start + within).min(self.text.len());
            }
            local.y -= height;
            start += line.len() + 1;
        }
        self.text.len()
    }
}

impl EntityInputHandler for Input {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range(range);
        *actual = Some(self.utf16(range.start)..self.utf16(range.end));
        Some(self.text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selection = self.selection();
        Some(UTF16Selection {
            range: self.utf16(selection.start)..self.utf16(selection.end),
            reversed: self.cursor < self.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked
            .as_ref()
            .map(|range| self.utf16(range.start)..self.utf16(range.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .map(|range| self.range(range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        self.replace(range, text, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .map(|range| self.range(range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        let start = range.start;
        self.replace(range, text, cx);
        let end = self.cursor;
        if start != end {
            self.marked = Some(start..end);
        }
        if let Some(selection) = selection {
            let inserted = &self.text[start..end];
            self.anchor = start + Self::offset(inserted, selection.start);
            self.cursor = start + Self::offset(inserted, selection.end);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        selection: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(Bounds::new(
            self.position(self.range(selection).start)?,
            size(px(1.), line_height()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.utf16(self.hit(point)))
    }
}

impl Render for Input {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    this.move_to(this.hit(event.position), event.modifiers.shift);
                    cx.notify();
                }),
            )
            .child(InputElement(cx.entity()))
    }
}

struct InputElement(Entity<Input>);

impl IntoElement for InputElement {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

fn shape(text: &str, spans: &[Span], width: Pixels, window: &Window) -> Vec<WrappedLine> {
    let run = TextRun {
        len: text.len(),
        font: window.text_style().font(),
        color: window.text_style().color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut runs = Vec::new();
    let mut offset = 0;
    for span in spans {
        if span.bytes.start < offset || span.bytes.end > text.len() {
            continue;
        }
        if span.bytes.start > offset {
            runs.push(TextRun {
                len: span.bytes.start - offset,
                ..run.clone()
            });
        }
        runs.push(TextRun {
            len: span.bytes.len(),
            color: rgb(span.color).into(),
            ..run.clone()
        });
        offset = span.bytes.end;
    }
    if offset < text.len() || runs.is_empty() {
        runs.push(TextRun {
            len: text.len() - offset,
            ..run
        });
    }
    window
        .text_system()
        .shape_text(text.to_owned().into(), px(14.), &runs, Some(width), None)
        .map(|lines| lines.into_iter().collect())
        .unwrap_or_default()
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = Vec<WrappedLine>;

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let text = self.0.read(cx).text.clone();
        let spans = self.0.read(cx).syntax.clone();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let id = window.request_measured_layout(style, move |known, available, window, _| {
            let width = known.width.unwrap_or_else(|| match available.width {
                AvailableSpace::Definite(width) => width,
                _ => px(400.),
            });
            let height = shape(&text, &spans, width, window)
                .iter()
                .map(|line| line.size(line_height()).height)
                .sum::<Pixels>();
            size(width, height.max(line_height()))
        });
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.0.read(cx);
        shape(&input.text, &input.syntax, bounds.size.width, window)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        lines: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let lines = std::mem::take(lines);
        let input = self.0.read(cx);
        let focus = input.focus.clone();
        let selection = input.selection();
        let cursor = input.cursor;
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.0.clone()), cx);
        let mut origin = bounds.origin;
        let mut start = 0;
        for line in &lines {
            let end = start + line.len();
            let first = selection.start.max(start);
            let last = selection.end.min(end);
            if first < last {
                if let (Some(from), Some(to)) = (
                    line.position_for_index(first - start, line_height()),
                    line.position_for_index(last - start, line_height()),
                ) {
                    let mut y = from.y;
                    while y <= to.y {
                        let left = if y == from.y { from.x } else { px(0.) };
                        let right = if y == to.y { to.x } else { bounds.size.width };
                        window.paint_quad(fill(
                            Bounds::new(
                                origin + point(left, y),
                                size((right - left).max(px(0.)), line_height()),
                            ),
                            rgb(0x34466c),
                        ));
                        y += line_height();
                    }
                }
            }
            let _ = line.paint(
                origin,
                line_height(),
                TextAlign::Left,
                Some(bounds),
                window,
                cx,
            );
            if focus.is_focused(window) && (start..=end).contains(&cursor) {
                if let Some(caret) = line.position_for_index(cursor - start, line_height()) {
                    window.paint_quad(fill(
                        Bounds::new(origin + caret, size(px(1.), line_height())),
                        rgb(0xe4e4e4),
                    ));
                }
            }
            origin.y += line.size(line_height()).height;
            start = end + 1;
        }
        self.0
            .update(cx, |input, _| input.layout = Some((bounds, lines)));
    }
}
