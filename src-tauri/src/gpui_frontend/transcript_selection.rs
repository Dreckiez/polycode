use std::{cell::RefCell, ops::Range, rc::Rc};

use gpui::{
    div, prelude::*, App, ClipboardItem, CursorStyle, Div, FocusHandle, HighlightStyle,
    MouseButton, TextLayout, WeakEntity, Window,
};

use super::Block;
use crate::gpui_frontend::{
    control, navigation::CopyTranscriptSelection, sound, theme::rgb, Workspace,
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Part {
    pub(super) block: usize,
    pub(super) row: usize,
    pub(super) column: usize,
}

impl Part {
    pub(super) fn block(block: usize) -> Self {
        Self {
            block,
            row: 0,
            column: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    part: Part,
    byte: usize,
}

#[derive(Clone, Default)]
pub(super) struct Store(Rc<RefCell<Option<Selection>>>);

impl Store {
    pub(super) fn clear(&self) -> bool {
        self.0.borrow_mut().take().is_some()
    }
}

struct Selection {
    owner: String,
    anchor: Position,
    head: Position,
    dragging: bool,
    focus: FocusHandle,
}

impl Selection {
    fn bounds(&self) -> (Position, Position) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    fn range(&self, part: Part, body: &str) -> Option<Range<usize>> {
        let (first, last) = self.bounds();
        if part < first.part || part > last.part {
            return None;
        }
        let start = if part == first.part {
            body.floor_char_boundary(first.byte.min(body.len()))
        } else {
            0
        };
        let end = if part == last.part {
            body.floor_char_boundary(last.byte.min(body.len()))
        } else {
            body.len()
        };
        (start < end).then_some(start..end)
    }
}

#[derive(Clone)]
pub(super) struct Source(Rc<Message>);

struct Message {
    store: Store,
    document: Rc<Vec<Block>>,
    owner: String,
    session: String,
    notes_enabled: bool,
    workspace: WeakEntity<Workspace>,
}

impl Source {
    pub(super) fn new(
        store: Store,
        document: Rc<Vec<Block>>,
        key: &str,
        session: &str,
        notes_enabled: bool,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        Self(Rc::new(Message {
            store,
            document,
            owner: format!("{session}-{key}"),
            session: session.to_owned(),
            notes_enabled,
            workspace,
        }))
    }

    fn notify(&self, cx: &mut App) {
        let _ = self.0.workspace.update(cx, |_, cx| cx.notify());
    }

    fn body(&self, part: Part) -> Option<&str> {
        match self.0.document.get(part.block)? {
            Block::Text { text, .. } => Some(&text.text),
            Block::Code { text, .. } => Some(text.trim_end_matches('\n')),
            Block::Table(rows) => Some(&rows.get(part.row)?.get(part.column)?.text),
            _ => None,
        }
    }

    fn position(
        &self,
        part: Part,
        layout: &TextLayout,
        pointer: gpui::Point<gpui::Pixels>,
    ) -> Position {
        let index = layout
            .index_for_position(pointer)
            .unwrap_or_else(|edge| edge);
        let byte = self
            .body(part)
            .map_or(0, |body| body.floor_char_boundary(index.min(body.len())));
        Position { part, byte }
    }

    pub(super) fn has_range(&self) -> bool {
        self.0
            .store
            .0
            .borrow()
            .as_ref()
            .is_some_and(|state| state.owner == self.0.owner && state.anchor != state.head)
    }

    pub(super) fn highlights(
        &self,
        part: Part,
        text: &str,
        runs: &[(Range<usize>, HighlightStyle)],
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let selected = self
            .0
            .store
            .0
            .borrow()
            .as_ref()
            .filter(|state| state.owner == self.0.owner)
            .and_then(|state| state.range(part, text));
        let Some(selected) = selected else {
            return runs.to_vec();
        };
        let mut output = Vec::new();
        let mut cursor = 0;
        for (range, style) in runs {
            if cursor < range.start {
                append_highlight(
                    &mut output,
                    cursor..range.start,
                    &HighlightStyle::default(),
                    &selected,
                );
            }
            append_highlight(&mut output, range.clone(), style, &selected);
            cursor = range.end;
        }
        if cursor < text.len() {
            append_highlight(
                &mut output,
                cursor..text.len(),
                &HighlightStyle::default(),
                &selected,
            );
        }
        output
    }

    pub(super) fn text_element(
        &self,
        part: Part,
        layout: TextLayout,
        child: gpui::AnyElement,
    ) -> Div {
        let select = self.clone();
        let extend = self.clone();
        let origin = layout.clone();
        div()
            .cursor(CursorStyle::IBeam)
            .child(child)
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                let position = select.position(part, &origin, event.position);
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                *select.0.store.0.borrow_mut() = Some(Selection {
                    owner: select.0.owner.clone(),
                    anchor: position,
                    head: position,
                    dragging: true,
                    focus,
                });
                select.notify(cx);
            })
            .on_mouse_move(move |event, _, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                let mut selection = extend.0.store.0.borrow_mut();
                let Some(state) = selection
                    .as_mut()
                    .filter(|state| state.dragging && state.owner == extend.0.owner)
                else {
                    return;
                };
                let position = extend.position(part, &layout, event.position);
                if state.head == position {
                    return;
                }
                state.head = position;
                drop(selection);
                extend.notify(cx);
            })
    }

    pub(super) fn wrap(&self, message: Div) -> gpui::Stateful<Div> {
        let end = self.clone();
        let leave = self.clone();
        let copy = self.clone();
        let focus = self
            .0
            .store
            .0
            .borrow()
            .as_ref()
            .filter(|state| state.owner == self.0.owner)
            .map(|state| state.focus.clone());
        let ready = self.has_range()
            && !self
                .0
                .store
                .0
                .borrow()
                .as_ref()
                .is_some_and(|state| state.dragging);
        div()
            .id(format!("selectable-{}", self.0.owner))
            .flex()
            .flex_col()
            .min_w_0()
            .child(message)
            .when_some(focus, |view, focus| {
                view.track_focus(&focus).key_context("TranscriptSelection")
            })
            .on_action(move |_: &CopyTranscriptSelection, _, cx| copy.copy(cx))
            .on_mouse_up(MouseButton::Left, move |_, _, cx| end.finish(cx))
            .on_mouse_up_out(MouseButton::Left, {
                let end = self.clone();
                move |_, _, cx| end.finish(cx)
            })
            .on_mouse_down_out(move |_, _, cx| leave.clear_owned(cx))
            .when(ready, |view| view.child(self.actions()))
    }

    fn finish(&self, cx: &mut App) {
        let mut selection = self.0.store.0.borrow_mut();
        let Some(state) = selection
            .as_mut()
            .filter(|state| state.owner == self.0.owner && state.dragging)
        else {
            return;
        };
        state.dragging = false;
        if state.anchor == state.head {
            selection.take();
        }
        drop(selection);
        self.notify(cx);
    }

    fn clear_owned(&self, cx: &mut App) {
        let mut selection = self.0.store.0.borrow_mut();
        if selection
            .as_ref()
            .is_some_and(|state| state.owner == self.0.owner)
        {
            selection.take();
            drop(selection);
            self.notify(cx);
        }
    }

    fn excerpt(&self) -> Option<String> {
        let selected = self.0.store.0.borrow();
        let selection = selected
            .as_ref()
            .filter(|state| state.owner == self.0.owner)?;
        let (first, last) = selection.bounds();
        let mut text = String::new();
        let mut previous: Option<Part> = None;
        let mut push = |part: Part, body: &str| {
            let Some(range) = selection.range(part, body) else {
                return;
            };
            if let Some(previous) = previous {
                text.push_str(if previous.block != part.block {
                    "\n\n"
                } else if previous.row != part.row {
                    "\n"
                } else {
                    "\t"
                });
            }
            text.push_str(&body[range]);
            previous = Some(part);
        };
        for (index, item) in self
            .0
            .document
            .iter()
            .enumerate()
            .take(last.part.block.saturating_add(1))
            .skip(first.part.block)
        {
            match item {
                Block::Text { text, .. } => push(Part::block(index), &text.text),
                Block::Code { text, .. } => push(Part::block(index), text.trim_end_matches('\n')),
                Block::Table(rows) => {
                    for (row, cells) in rows.iter().enumerate() {
                        for (column, cell) in cells.iter().enumerate() {
                            push(
                                Part {
                                    block: index,
                                    row,
                                    column,
                                },
                                &cell.text,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        (!text.trim().is_empty()).then_some(text)
    }

    fn actions(&self) -> Div {
        let copy = self.clone();
        let quote = self.clone();
        let note = self.clone();
        div()
            .flex()
            .gap_1()
            .items_center()
            .text_xs()
            .child(
                control("copy-transcript-selection")
                    .p_1()
                    .child("Copy selection")
                    .on_click(move |_, _, cx| copy.copy(cx)),
            )
            .child(
                control("quote-transcript-selection")
                    .p_1()
                    .child("Add to chat")
                    .on_click(move |_, window, cx| quote.add_to_chat(window, cx)),
            )
            .when(self.0.notes_enabled, |row| {
                row.child(
                    control("save-transcript-selection")
                        .p_1()
                        .child("Save to Notes")
                        .on_click(move |_, _, cx| {
                            let Some(text) = note.excerpt() else { return };
                            note.clear_owned(cx);
                            let _ = note.0.workspace.update(cx, |view, cx| {
                                view.save_message_as_note(&note.0.session, text, cx)
                            });
                        }),
                )
            })
    }

    fn copy(&self, cx: &mut App) {
        let Some(text) = self.excerpt() else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let _ = self
            .0
            .workspace
            .update(cx, |view, _| view.play_cue(sound::Cue::Copy));
    }

    fn add_to_chat(&self, window: &mut Window, cx: &mut App) {
        let Some(text) = self.excerpt() else { return };
        self.clear_owned(cx);
        let quote = text
            .trim()
            .lines()
            .map(|line| {
                if line.is_empty() {
                    ">".to_owned()
                } else {
                    format!("> {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let id = &self.0.session;
        let _ = self.0.workspace.update(cx, |this, cx| {
            this.focus_pane(id, cx);
            let draft = this.pane_input(id, cx);
            draft.update(cx, |input, cx| {
                let previous = input.text();
                let spacing = if previous.is_empty() || previous.ends_with("\n\n") {
                    ""
                } else if previous.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                let end = previous.len();
                input.replace(end..end, &format!("{spacing}{quote}\n\n"), cx);
            });
            draft.read(cx).focus_handle().focus(window, cx);
            this.queue_layout_save(cx);
            cx.notify();
        });
    }
}

fn append_highlight(
    output: &mut Vec<(Range<usize>, HighlightStyle)>,
    range: Range<usize>,
    style: &HighlightStyle,
    selected: &Range<usize>,
) {
    let start = range.start.max(selected.start);
    let end = range.end.min(selected.end);
    if start >= end {
        output.push((range, *style));
        return;
    }
    if range.start < start {
        output.push((range.start..start, *style));
    }
    output.push((
        start..end,
        HighlightStyle {
            background_color: Some(rgb(0x324a68).into()),
            ..*style
        },
    ));
    if end < range.end {
        output.push((end..range.end, *style));
    }
}
