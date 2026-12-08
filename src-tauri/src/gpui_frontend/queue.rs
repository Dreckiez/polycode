use std::collections::VecDeque;

use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div};
use serde::{Deserialize, Serialize};

use super::{attachments::Prompt, control, Workspace};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct QueuedMessage {
    pub(super) id: String,
    pub(super) prompt: Prompt,
}

impl QueuedMessage {
    pub(super) fn new(prompt: Prompt) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            prompt,
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Queue {
    pub(super) paused: bool,
    pub(super) messages: VecDeque<QueuedMessage>,
}

impl Workspace {
    pub(super) fn queue_message(&mut self, session: &str, prompt: Prompt, cx: &mut Context<Self>) {
        self.queues
            .entry(session.to_owned())
            .or_default()
            .messages
            .push_back(QueuedMessage::new(prompt));
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn dispatch_queue(&mut self, session: &str, cx: &mut Context<Self>) {
        if self.closing_window
            || self.turns.contains_key(session)
            || self.saving_sessions.contains(session)
            || !self.session_cache.contains_key(session)
        {
            return;
        }
        let Some(queue) = self.queues.get_mut(session).filter(|queue| !queue.paused) else {
            return;
        };
        let Some(message) = queue.messages.pop_front() else {
            return;
        };
        if !self.begin_message(session, &message.prompt, cx) {
            let queue = self.queues.entry(session.to_owned()).or_default();
            queue.messages.push_front(message);
            queue.paused = true;
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn toggle_queue(&mut self, session: &str, cx: &mut Context<Self>) {
        if let Some(queue) = self.queues.get_mut(session) {
            queue.paused = !queue.paused;
            self.dispatch_queue(session, cx);
            self.queue_layout_save(cx);
            cx.notify();
        }
    }

    fn remove_queued_message(&mut self, session: &str, message: &str, cx: &mut Context<Self>) {
        if let Some(queue) = self.queues.get_mut(session) {
            queue.messages.retain(|queued| queued.id != message);
            if queue.messages.is_empty() {
                self.queues.remove(session);
            }
            self.queue_layout_save(cx);
            cx.notify();
        }
    }

    fn edit_queued_message(&mut self, session: &str, message: &str, cx: &mut Context<Self>) {
        let Some(draft) = self.drafts.get(session).cloned() else {
            return;
        };
        if !draft.read(cx).text().is_empty()
            || self.draft_notes.contains_key(session)
            || self
                .draft_attachments
                .get(session)
                .is_some_and(|files| !files.is_empty())
            || self.attachment_tasks.contains_key(session)
        {
            self.error =
                Some("Clear or send the current draft before editing a queued message".into());
            cx.notify();
            return;
        }
        let Some(queue) = self.queues.get_mut(session) else {
            return;
        };
        let Some(index) = queue
            .messages
            .iter()
            .position(|queued| queued.id == message)
        else {
            return;
        };
        let Some(queued) = queue.messages.remove(index) else {
            return;
        };
        if queue.messages.is_empty() {
            self.queues.remove(session);
        }
        draft.update(cx, |input, cx| {
            input.replace(0..0, &queued.prompt.text, cx);
            cx.notify();
        });
        self.draft_attachments
            .insert(session.to_owned(), queued.prompt.attachments);
        if let Some(note) = queued.prompt.note {
            self.draft_notes.insert(session.to_owned(), note);
        }
        if queued.prompt.planning {
            self.draft_plans.insert(session.to_owned());
        } else {
            self.draft_plans.remove(session);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn queued_messages(&self, session: &str, cx: &mut Context<Self>) -> Option<Div> {
        let queue = self
            .queues
            .get(session)
            .filter(|queue| !queue.messages.is_empty())?;
        let owner = session.to_owned();
        Some(
            div()
                .flex()
                .flex_col()
                .border_1()
                .border_color(rgb(0x373737))
                .rounded_md()
                .mb_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .child(div().flex_1().text_xs().child(if queue.paused {
                            "Queue paused"
                        } else {
                            "Queued messages"
                        }))
                        .child(
                            control("queue-pause")
                                .p_1()
                                .text_xs()
                                .child(if queue.paused {
                                    "Resume queue"
                                } else {
                                    "Pause"
                                })
                                .on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_queue(&owner, cx)
                                    }),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("queue-messages")
                        .max_h(px(150.))
                        .overflow_y_scroll()
                        .children(queue.messages.iter().map(|queued| {
                            let edit = (session.to_owned(), queued.id.clone());
                            let remove = edit.clone();
                            let text = if queued.prompt.text.is_empty() {
                                queued
                                    .prompt
                                    .attachments
                                    .first()
                                    .map_or("Attachment", |file| file.name.as_str())
                            } else {
                                &queued.prompt.text
                            };
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .border_t_1()
                                .border_color(rgb(0x373737))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_xs()
                                        .child(text.to_owned()),
                                )
                                .child(
                                    control(format!("queue-edit-{}", queued.id))
                                        .p_1()
                                        .text_xs()
                                        .child("Edit")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.edit_queued_message(&edit.0, &edit.1, cx)
                                        })),
                                )
                                .child(
                                    control(format!("queue-remove-{}", queued.id))
                                        .p_1()
                                        .text_xs()
                                        .aria_label("Remove queued message")
                                        .child("×")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_queued_message(&remove.0, &remove.1, cx)
                                        })),
                                )
                        })),
                ),
        )
    }
}
