use std::{
    cell::RefCell,
    collections::VecDeque,
    ops::Range,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use super::syntax::{self, Span};
use super::theme::rgb;
use gpui::{
    div, fill, point, prelude::*, px, relative, size, App, AvailableSpace, Bounds, ClipboardItem,
    Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity, EntityInputHandler,
    FocusHandle, Font, GlobalElementId, Hsla, InspectorElementId, KeyDownEvent, LayoutId,
    MouseButton, MouseDownEvent, Pixels, Point, ScrollHandle, Style, Task, TextAlign, TextRun,
    UTF16Selection, Window, WrappedLine,
};
use unicode_segmentation::UnicodeSegmentation;

use super::attachments::Paste;

#[path = "input_assist.rs"]
mod assist;
#[path = "input_folding.rs"]
mod folding;

pub(super) struct Submit;

fn line_height() -> Pixels {
    super::theme::font_px(21.)
}

pub(super) struct Input {
    text: String,
    anchor: usize,
    cursor: usize,
    marked: Option<Range<usize>>,
    focus: FocusHandle,
    layout: Option<(
        Bounds<Pixels>,
        Rc<Vec<WrappedLine>>,
        Rc<folding::Projection>,
    )>,
    shape: Rc<RefCell<Option<Shape>>>,
    scroll: ScrollHandle,
    dragging: bool,
    composer: bool,
    reveal_location: bool,
    submit_on_enter: bool,
    vertical_x: Option<Pixels>,
    revision: u64,
    undo: VecDeque<Edit>,
    redo: Vec<Edit>,
    undo_bytes: usize,
    path: Option<String>,
    syntax: Arc<Vec<Span>>,
    diagnostics: Arc<Vec<syntax::Diagnostic>>,
    analysis: Option<HighlightJob>,
    assist: assist::Assist,
    folding: folding::Folding,
}

struct Shape {
    width: Pixels,
    font: Font,
    color: Hsla,
    appearance: super::theme::Style,
    lines: Rc<Vec<WrappedLine>>,
    height: Pixels,
}

struct Edit {
    start: usize,
    before: String,
    after: String,
    selection: (usize, usize),
    time: Instant,
}

impl Edit {
    fn memory(&self) -> usize {
        self.before.len() + self.after.len()
    }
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
            shape: Rc::default(),
            scroll: ScrollHandle::new(),
            dragging: false,
            composer: false,
            reveal_location: false,
            submit_on_enter: false,
            vertical_x: None,
            revision: 0,
            undo: VecDeque::new(),
            redo: Vec::new(),
            undo_bytes: 0,
            path: None,
            syntax: Arc::new(Vec::new()),
            diagnostics: Arc::default(),
            analysis: None,
            assist: assist::Assist::default(),
            folding: folding::Folding::default(),
        }
    }

    pub(super) fn new_file(path: String, text: String, cx: &mut Context<Self>) -> Self {
        let mut input = Self::new(text, cx);
        input.path = Some(path);
        input.highlight(Duration::ZERO, cx);
        input
    }

    pub(super) fn change_path(&mut self, path: String, cx: &mut Context<Self>) {
        self.cancel_assist();
        self.path = Some(path);
        self.syntax = Arc::new(Vec::new());
        self.diagnostics = Arc::default();
        self.folding = folding::Folding::default();
        self.shape.borrow_mut().take();
        self.highlight(Duration::ZERO, cx);
        cx.notify();
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn accept_attachments(&mut self) {
        self.composer = true;
        self.enable_submit();
    }

    pub(super) fn enable_submit(&mut self) {
        self.submit_on_enter = true;
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn scroll(&self) -> &ScrollHandle {
        &self.scroll
    }

    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(super) fn diagnostics(&self) -> &[syntax::Diagnostic] {
        &self.diagnostics
    }

    pub(super) fn next_diagnostic(&mut self, cx: &mut Context<Self>) {
        let next = self
            .diagnostics
            .iter()
            .find(|warning| warning.range().start > self.cursor)
            .or_else(|| self.diagnostics.first());
        if let Some(next) = next {
            self.select(next.range(), cx);
        }
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.replace(0..self.text.len(), "", cx);
        cx.notify();
    }

    pub(super) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(super) fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub(super) fn select(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.cancel_assist();
        if self.folding.reveal(range.end, &self.text) {
            self.shape.borrow_mut().take();
        }
        self.anchor = range.start;
        self.cursor = range.end;
        self.reveal();
        cx.notify();
    }

    pub(super) fn select_location(&mut self, line: usize, column: usize, cx: &mut Context<Self>) {
        let mut lines = self.text.split('\n');
        let start: usize = lines
            .by_ref()
            .take(line.saturating_sub(1))
            .map(|line| line.len() + 1)
            .sum();
        let offset = if let Some(text) = lines.next() {
            start
                + text
                    .char_indices()
                    .nth(column.saturating_sub(1))
                    .map_or(text.len(), |(offset, _)| offset)
        } else {
            self.text.len()
        };
        self.reveal_location = true;
        self.select(offset..offset, cx);
    }

    pub(super) fn replace(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let text = if text.contains('\r') {
            std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        if self.text[range.clone()] != *text {
            let edit = Edit {
                start: range.start,
                before: self.text[range.clone()].to_owned(),
                after: text.to_string(),
                selection: (self.anchor, self.cursor),
                time: Instant::now(),
            };
            self.redo.clear();
            self.record_edit(edit, true);
        }
        self.apply_edit(range, &text, cx);
    }

    fn record_edit(&mut self, edit: Edit, group: bool) {
        const LIMIT: usize = 2 * 1024 * 1024;
        self.undo_bytes = self.undo_bytes.saturating_add(edit.memory());
        let previous = self.undo.back_mut().filter(|previous| {
            group
                && edit.before.is_empty()
                && previous.before.is_empty()
                && edit.after.graphemes(true).count() == 1
                && !edit.after.contains('\n')
                && previous.start + previous.after.len() == edit.start
                && edit.time.duration_since(previous.time) < Duration::from_millis(650)
        });
        if let Some(previous) = previous {
            previous.after.push_str(&edit.after);
            previous.time = edit.time;
        } else {
            self.undo.push_back(edit);
        }
        while self.undo_bytes > LIMIT || self.undo.len() > 300 {
            if let Some(edit) = self.undo.pop_front() {
                self.undo_bytes -= edit.memory();
            } else {
                break;
            }
        }
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if let Some(edit) = self.undo.pop_back() {
            self.undo_bytes -= edit.memory();
            self.apply_edit(edit.start..edit.start + edit.after.len(), &edit.before, cx);
            (self.anchor, self.cursor) = edit.selection;
            self.redo.push(edit);
        }
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        if let Some(edit) = self.redo.pop() {
            self.apply_edit(edit.start..edit.start + edit.before.len(), &edit.after, cx);
            self.record_edit(edit, false);
        }
    }

    fn apply_edit(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.cancel_assist();
        let start = range.start;
        let old_end = range.end;
        let changed = self.text[range.clone()] != *text;
        if changed {
            self.text.replace_range(range, text);
            self.folding
                .edited(start, old_end, start + text.len(), &self.text);
            self.diagnostics = Arc::default();
            self.shape.borrow_mut().take();
            self.revision = self.revision.wrapping_add(1);
        }
        self.cursor = start + text.len();
        self.anchor = self.cursor;
        self.marked = None;
        self.vertical_x = None;
        if changed && self.path.is_some() {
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
                .spawn(async move { syntax::analyze_document(&path, &text, active) })
                .await;
            let Ok(result) = result else { return };
            let _ = input.update(cx, |input, cx| {
                if worker_flag.load(Ordering::Relaxed) {
                    return;
                }
                input.syntax = Arc::new(result.spans);
                input.diagnostics = Arc::new(result.diagnostics);
                input.folding.set(result.folds, &input.text);
                input.shape.borrow_mut().take();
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
        if self.folding.reveal(offset, &self.text) {
            self.shape.borrow_mut().take();
        }
        self.cursor = offset;
        if !select {
            self.anchor = offset;
        }
    }

    fn reveal(&self) {
        let Some(caret) = self.position(self.cursor) else {
            return;
        };
        let bounds = self.scroll.bounds();
        if bounds.size.height <= px(0.) {
            return;
        }
        let mut scroll = self.scroll.offset();
        if caret.y < bounds.top() {
            scroll.y += bounds.top() - caret.y;
        } else if caret.y + line_height() > bounds.bottom() {
            scroll.y -= caret.y + line_height() - bounds.bottom();
        }
        self.scroll.set_offset(scroll);
    }

    fn word_left(&self) -> usize {
        self.text[..self.cursor]
            .split_word_bound_indices()
            .rev()
            .find(|(_, part)| !part.chars().all(char::is_whitespace))
            .map_or(0, |(at, _)| at)
    }

    fn word_right(&self) -> usize {
        self.text[self.cursor..]
            .split_word_bound_indices()
            .find(|(_, part)| !part.chars().all(char::is_whitespace))
            .map_or(self.text.len(), |(at, part)| self.cursor + at + part.len())
    }

    fn line(&self, at: usize) -> Range<usize> {
        let start = self.text[..at]
            .rfind('\n')
            .map_or(0, |new_line| new_line + 1);
        let end = self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |new_line| at + new_line);
        start..end
    }

    fn line_break(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let start = self.line(range.start).start;
        let indent = if self.path.is_some() {
            self.text[start..range.start]
                .chars()
                .take_while(|ch| matches!(ch, ' ' | '\t'))
                .collect::<String>()
        } else {
            String::new()
        };
        self.replace(range, &format!("\n{indent}"), cx);
    }

    fn indent(&mut self, outdent: bool, cx: &mut Context<Self>) {
        let selection = self.selection();
        if selection.is_empty() && !outdent {
            let offset = self.text[self.line(self.cursor).start..self.cursor]
                .chars()
                .count();
            self.replace(selection, &" ".repeat(4 - offset % 4), cx);
            return;
        }
        let start = self.line(selection.start).start;
        let last = if selection.end > start && self.text[..selection.end].ends_with('\n') {
            selection.end - 1
        } else {
            selection.end
        };
        let end = self.line(last).end;
        let updated = self.text[start..end]
            .split('\n')
            .map(|line| {
                if outdent {
                    let remove = if line.starts_with('\t') {
                        1
                    } else {
                        line.bytes()
                            .take(4)
                            .take_while(|byte| *byte == b' ')
                            .count()
                    };
                    line[remove..].to_owned()
                } else {
                    format!("    {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.replace(start..end, &updated, cx);
        self.anchor = start;
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let shift = key.modifiers.shift;
        let selected = self.selection();
        if self.path.is_some() && key.modifiers.control && key.modifiers.shift {
            match key.key.as_str() {
                "[" | "bracketleft" => {
                    self.toggle_fold(self.line(self.cursor).start, cx);
                    cx.stop_propagation();
                    return;
                }
                "]" | "bracketright" => {
                    let line = self.line(self.cursor).start;
                    if self.folding.marker(line) == Some("▸") {
                        self.toggle_fold(line, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.path.is_some()
            && key.modifiers.control
            && key.modifiers.alt
            && matches!(key.key.as_str(), "]" | "bracketright")
        {
            if self.folding.unfold_all() {
                self.shape.borrow_mut().take();
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if self.path.is_some() && self.marked.is_none() {
            if !key.modifiers.control
                && !key.modifiers.alt
                && !shift
                && self.handle_completion_key(&key.key, cx)
            {
                cx.stop_propagation();
                return;
            }
            if key.key == "space" && key.modifiers.control && !key.modifiers.alt {
                self.request_completions(true, cx);
                cx.stop_propagation();
                return;
            }
            if key.key == "f" && shift && key.modifiers.alt && !key.modifiers.control {
                self.format_document(cx);
                cx.stop_propagation();
                return;
            }
            if key.key == "tab"
                && !shift
                && !key.modifiers.control
                && !key.modifiers.alt
                && self.try_emmet(cx)
            {
                cx.stop_propagation();
                return;
            }
        }
        if self.submit_on_enter
            && key.key == "enter"
            && !shift
            && !key.modifiers.alt
            && self.marked.is_none()
        {
            cx.emit(Submit);
            cx.stop_propagation();
            return;
        }
        if !matches!(key.key.as_str(), "up" | "down") {
            self.vertical_x = None;
        }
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
                    if let Some(item) = cx.read_from_clipboard() {
                        if let Some(paste) = self
                            .composer
                            .then(|| Paste::from_clipboard(&item))
                            .flatten()
                        {
                            cx.emit(paste);
                        } else if let Some(text) = item.text() {
                            self.replace(selected, &text, cx);
                        }
                    }
                }
                "z" if shift => self.redo(cx),
                "z" => self.undo(cx),
                "y" => self.redo(cx),
                "left" => self.move_to(self.word_left(), shift),
                "right" => self.move_to(self.word_right(), shift),
                "home" => self.move_to(0, shift),
                "end" => self.move_to(self.text.len(), shift),
                "backspace" if selected.is_empty() => {
                    self.replace(self.word_left()..self.cursor, "", cx)
                }
                "delete" if selected.is_empty() => {
                    self.replace(self.cursor..self.word_right(), "", cx)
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
                "up" | "down" => {
                    if let Some(mut position) = self.position(self.cursor) {
                        let x = *self.vertical_x.get_or_insert(position.x);
                        position.x = x;
                        position.y += if key.key == "up" {
                            -line_height()
                        } else {
                            line_height()
                        };
                        self.move_to(self.hit(position), shift);
                    }
                }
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
                "enter" => self.line_break(selected, cx),
                "tab" if self.path.is_some() => self.indent(shift, cx),
                _ => return,
            }
        }
        self.cancel_assist();
        self.reveal();
        cx.notify();
        cx.stop_propagation();
    }

    fn position(&self, offset: usize) -> Option<Point<Pixels>> {
        let (bounds, lines, projection) = self.layout.as_ref()?;
        let offset = projection.display(offset);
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
        let Some((bounds, lines, projection)) = &self.layout else {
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
                return projection.source(start + within).min(self.text.len());
            }
            local.y -= height;
            start += line.len() + 1;
        }
        self.text.len()
    }

    fn toggle_fold(&mut self, header: usize, cx: &mut Context<Self>) -> bool {
        let Some(hidden) = self.folding.toggle(header, &self.text) else {
            return false;
        };
        if self.folding.marker(header) == Some("▸") && hidden.contains(&self.cursor) {
            self.anchor = header;
            self.cursor = header;
        }
        self.cancel_assist();
        self.shape.borrow_mut().take();
        cx.notify();
        true
    }
}

impl gpui::EventEmitter<Paste> for Input {}
impl gpui::EventEmitter<Submit> for Input {}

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
        if self.path.is_some()
            && text.chars().count() == 1
            && text.starts_with(|ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '<'))
        {
            self.request_completions(false, cx);
        }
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .track_focus(&self.focus)
            .cursor(CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    this.cancel_assist();
                    let at = this.hit(event.position);
                    if this.path.is_some()
                        && this.layout.as_ref().is_some_and(|(bounds, _, _)| {
                            event.position.x >= bounds.origin.x - gutter_width(true)
                                && event.position.x < bounds.origin.x
                        })
                        && this.toggle_fold(this.line(at).start, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    this.dragging = true;
                    this.vertical_x = None;
                    if event.click_count == 2 && !event.modifiers.shift {
                        if let Some((start, word)) = this
                            .text
                            .split_word_bound_indices()
                            .find(|(start, word)| (*start..*start + word.len()).contains(&at))
                        {
                            this.anchor = start;
                            this.cursor = start + word.len();
                        }
                    } else if event.click_count >= 3 && !event.modifiers.shift {
                        let line = this.line(at);
                        this.anchor = line.start;
                        this.cursor = line.end;
                    } else {
                        this.move_to(at, event.modifiers.shift);
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if this.dragging && event.pressed_button == Some(MouseButton::Left) {
                    this.move_to(this.hit(event.position), true);
                    this.reveal();
                    cx.notify();
                } else {
                    this.dragging = false;
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = false),
            )
            .child(InputElement(cx.entity()))
            .children(self.completion_popup(window, cx))
    }
}

struct InputElement(Entity<Input>);

fn gutter_width(editor: bool) -> Pixels {
    if editor {
        super::theme::font_px(46.)
    } else {
        px(0.)
    }
}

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
            color: span.color().into(),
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
        .shape_text(
            text.to_owned().into(),
            super::theme::font_px(14.),
            &runs,
            Some(width),
            None,
        )
        .map(|lines| lines.into_iter().collect())
        .unwrap_or_default()
}

fn measured_shape(
    cache: &RefCell<Option<Shape>>,
    text: &str,
    syntax: &[Span],
    width: Pixels,
    window: &Window,
    projection: &folding::Projection,
) -> (Rc<Vec<WrappedLine>>, Pixels) {
    let style = window.text_style();
    let font = style.font();
    let color = style.color;
    let appearance = super::theme::style();
    let mut cache = cache.borrow_mut();
    if let Some(cached) = &*cache {
        if cached.width == width
            && cached.font == font
            && cached.color == color
            && cached.appearance == appearance
        {
            return (cached.lines.clone(), cached.height);
        }
    }
    let (visible, spans) = projection.text_and_spans(text, syntax);
    let lines = Rc::new(shape(&visible, &spans, width, window));
    let height = lines
        .iter()
        .map(|line| line.size(line_height()).height)
        .sum::<Pixels>()
        .max(line_height());
    *cache = Some(Shape {
        width,
        font,
        color,
        appearance,
        lines: lines.clone(),
        height,
    });
    (lines, height)
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = Rc<Vec<WrappedLine>>;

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
        let cache = self.0.read(cx).shape.clone();
        let projection = self.0.read(cx).folding.projection.clone();
        let gutter = gutter_width(self.0.read(cx).path.is_some());
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let id = window.request_measured_layout(style, move |known, available, window, _| {
            let width = known.width.unwrap_or_else(|| match available.width {
                AvailableSpace::Definite(width) => width,
                _ => px(400.),
            });
            let (_, height) = measured_shape(
                &cache,
                &text,
                &spans,
                (width - gutter).max(px(1.)),
                window,
                &projection,
            );
            size(width, height)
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
        let gutter = gutter_width(input.path.is_some());
        measured_shape(
            &input.shape,
            &input.text,
            &input.syntax,
            (bounds.size.width - gutter).max(px(1.)),
            window,
            &input.folding.projection,
        )
        .0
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
        let diagnostics = input.diagnostics.clone();
        let gutter = gutter_width(input.path.is_some());
        let projection = input.folding.projection.clone();
        let visible = window.content_mask().bounds.intersect(&bounds);
        let text_bounds = Bounds::new(
            bounds.origin + point(gutter, px(0.)),
            size((bounds.size.width - gutter).max(px(1.)), bounds.size.height),
        );
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.0.clone()), cx);
        let mut origin = text_bounds.origin;
        let mut display_start = 0;
        for (index, line) in lines.iter().enumerate() {
            let start = projection.source(display_start);
            let end = start + line.len();
            let height = line.size(line_height()).height;
            if origin.y >= visible.bottom() {
                break;
            }
            if origin.y + height <= visible.top() {
                origin.y += height;
                display_start += line.len() + 1;
                continue;
            }
            if gutter > px(0.) {
                let marker = self.0.read(cx).folding.marker(start);
                let number = projection.line_number(display_start, index);
                let label = format!("{number} {}", marker.unwrap_or(" "));
                let color = if (start..=end).contains(&cursor) {
                    0xebebeb
                } else {
                    0x888888
                };
                let run = TextRun {
                    len: label.len(),
                    font: window.text_style().font(),
                    color: rgb(color).into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let number = window.text_system().shape_line(
                    label.into(),
                    super::theme::font_px(11.),
                    &[run],
                    None,
                );
                let _ = number.paint(
                    point(bounds.origin.x, origin.y),
                    line_height(),
                    TextAlign::Right,
                    Some(gutter - px(10.)),
                    window,
                    cx,
                );
            }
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
                        let right = if y == to.y {
                            to.x
                        } else {
                            text_bounds.size.width
                        };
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
                Some(text_bounds),
                window,
                cx,
            );
            for warning in diagnostics
                .iter()
                .take_while(|warning| warning.range().start <= end)
            {
                let range = warning.range();
                if range.end < start {
                    continue;
                }
                let first = range.start.max(start) - start;
                let last = range.end.min(end) - start;
                if let (Some(from), Some(to)) = (
                    line.position_for_index(first, line_height()),
                    line.position_for_index(last, line_height()),
                ) {
                    let mut y = from.y;
                    while y <= to.y {
                        let left = if y == from.y { from.x } else { px(0.) };
                        let right = if y == to.y {
                            to.x
                        } else {
                            text_bounds.size.width
                        };
                        window.paint_quad(fill(
                            Bounds::new(
                                origin + point(left, y + line_height() - px(2.)),
                                size((right - left).max(px(3.)), px(1.)),
                            ),
                            rgb(0xff9090),
                        ));
                        y += line_height();
                    }
                }
            }
            if focus.is_focused(window) && (start..=end).contains(&cursor) {
                if let Some(caret) = line.position_for_index(cursor - start, line_height()) {
                    window.paint_quad(fill(
                        Bounds::new(origin + caret, size(px(1.), line_height())),
                        rgb(0xe4e4e4),
                    ));
                }
            }
            origin.y += height;
            display_start += line.len() + 1;
        }
        let reveal = self.0.update(cx, |input, _| {
            input.layout = Some((text_bounds, lines, projection));
            std::mem::take(&mut input.reveal_location)
        });
        if reveal {
            let input = self.0.clone();
            window.on_next_frame(move |_, cx| {
                input.update(cx, |input, cx| {
                    input.reveal();
                    cx.notify();
                });
            });
        }
    }
}
