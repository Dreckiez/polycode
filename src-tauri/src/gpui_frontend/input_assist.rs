use gpui::{anchored, deferred, div, prelude::*, px, Context, MouseButton, Window};

use super::{point, syntax, Arc, AtomicBool, Duration, HighlightJob, Input, Ordering};
use crate::gpui_frontend::{control, theme};
use syntax::{Completion, Transform};

#[derive(Default)]
pub(super) struct Assist {
    job: Option<HighlightJob>,
    popup: Option<Suggestions>,
    message: Option<&'static str>,
}

struct Suggestions {
    options: Vec<Completion>,
    selected: usize,
}

impl Input {
    pub(super) fn editor_message(&self) -> Option<&'static str> {
        self.assist.message
    }

    pub(super) fn cancel_assist(&mut self) {
        self.assist = Assist::default();
    }

    pub(super) fn request_completions(&mut self, explicit: bool, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.marked.is_some() || !self.selection().is_empty() {
            return;
        }
        self.cancel_assist();
        let text = self.text.clone();
        let cursor = self.cursor;
        let revision = self.revision;
        let cancelled = Arc::new(AtomicBool::new(false));
        let check = cancelled.clone();
        let executor = cx.background_executor().clone();
        let task = cx.spawn(async move |editor, cx| {
            if !explicit {
                executor.timer(Duration::from_millis(240)).await;
            }
            let active = check.clone();
            let result = executor
                .spawn(async move { syntax::completion(&path, &text, cursor, explicit, active) })
                .await;
            let _ = editor.update(cx, |editor, cx| {
                if check.load(Ordering::Relaxed)
                    || editor.revision != revision
                    || editor.cursor != cursor
                    || !editor.selection().is_empty()
                {
                    return;
                }
                if let Ok(options) = result {
                    if options.is_empty() {
                        editor.assist.message = explicit.then_some("No completions");
                    } else {
                        editor.assist.popup = Some(Suggestions {
                            options,
                            selected: 0,
                        });
                    }
                }
                cx.notify();
            });
        });
        self.assist.job = Some(HighlightJob {
            cancelled,
            _task: task,
        });
    }

    pub(super) fn handle_completion_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let Some(popup) = self.assist.popup.as_mut() else {
            return false;
        };
        match key {
            "up" => popup.selected = popup.selected.saturating_sub(1),
            "down" => popup.selected = (popup.selected + 1).min(popup.options.len() - 1),
            "enter" | "tab" => {
                let index = popup.selected;
                self.accept_completion(index, cx);
            }
            "escape" => self.cancel_assist(),
            _ => return false,
        }
        cx.notify();
        true
    }

    fn accept_completion(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(popup) = self.assist.popup.take() else {
            return;
        };
        let Some(option) = popup.options.into_iter().nth(index) else {
            return;
        };
        self.replace(option.from..option.to, &option.insert, cx);
        let cursor = option.from + option.cursor;
        self.select(cursor..cursor, cx);
    }

    pub(super) fn completion_popup(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui::Deferred> {
        let popup = self.assist.popup.as_ref()?;
        if !self.focus.is_focused(window) {
            return None;
        }
        let position = self.position(self.cursor)?;
        let first = popup.selected.saturating_sub(6);
        Some(deferred(
            anchored()
                .position(position + point(px(0.), super::line_height()))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w(px(300.))
                        .border_1()
                        .border_color(theme::rgb(0x444444))
                        .bg(theme::rgb(0x232323))
                        .rounded_md()
                        .shadow_md()
                        .py_1()
                        .children(popup.options.iter().enumerate().skip(first).take(7).map(
                            |(index, option)| {
                                control(format!("completion-option-{index}"))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .when(popup.selected == index, |row| {
                                        row.bg(theme::rgb(0x324159))
                                    })
                                    .child(div().flex_1().truncate().child(option.label.clone()))
                                    .child(
                                        div()
                                            .truncate()
                                            .max_w(px(115.))
                                            .text_xs()
                                            .text_color(theme::rgb(0xaaaaaa))
                                            .child(if option.detail.is_empty() {
                                                option.kind.clone()
                                            } else {
                                                option.detail.clone()
                                            }),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .on_click(cx.listener(move |editor, _, _, cx| {
                                        editor.accept_completion(index, cx)
                                    }))
                            },
                        )),
                ),
        ))
    }

    pub(super) fn try_emmet(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.path.as_ref() else {
            return false;
        };
        let suffix = std::path::Path::new(path)
            .extension()
            .and_then(|suffix| suffix.to_str());
        let markup = suffix.is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "html" | "htm" | "md" | "markdown" | "mdx" | "jsx" | "tsx"
            )
        });
        if !markup
            || !self.selection().is_empty()
            || self.marked.is_some()
            || !self.text[..self.cursor]
                .chars()
                .next_back()
                .is_some_and(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, ']' | '}' | ')' | '!' | '$')
                })
        {
            return false;
        }
        self.transform_editor(Transform::Emmet, cx);
        true
    }

    pub(super) fn format_document(&mut self, cx: &mut Context<Self>) {
        self.transform_editor(Transform::Format, cx);
    }

    fn transform_editor(&mut self, operation: Transform, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        self.cancel_assist();
        let text = self.text.clone();
        let cursor = self.cursor;
        let selection = self.selection();
        let revision = self.revision;
        let cancelled = Arc::new(AtomicBool::new(false));
        let check = cancelled.clone();
        let executor = cx.background_executor().clone();
        let task = cx.spawn(async move |editor, cx| {
            let active = check.clone();
            let result = executor
                .spawn(async move { syntax::transform(operation, &path, &text, cursor, active) })
                .await;
            let _ = editor.update(cx, |editor, cx| {
                if check.load(Ordering::Relaxed)
                    || editor.revision != revision
                    || editor.cursor != cursor
                    || editor.selection() != selection
                {
                    return;
                }
                match result {
                    Ok(Some(result)) => {
                        editor.replace_document(&result.formatted, cx);
                        editor.select(result.cursor_offset..result.cursor_offset, cx);
                    }
                    _ if operation == Transform::Emmet => editor.indent(false, cx),
                    _ => editor.assist.message = Some("This document could not be formatted"),
                }
                editor.reveal();
                cx.notify();
            });
        });
        self.assist.job = Some(HighlightJob {
            cancelled,
            _task: task,
        });
    }

    pub(in crate::gpui_frontend) fn replace_document(
        &mut self,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let (old, new) = changed_range(&self.text, text);
        self.replace(old, &text[new], cx);
    }
}

fn changed_range(
    previous: &str,
    current: &str,
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let prefix: usize = previous
        .chars()
        .zip(current.chars())
        .take_while(|(left, right)| left == right)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let suffix: usize = previous[prefix..]
        .chars()
        .rev()
        .zip(current[prefix..].chars().rev())
        .take_while(|(left, right)| left == right)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    (
        prefix..previous.len() - suffix,
        prefix..current.len() - suffix,
    )
}
