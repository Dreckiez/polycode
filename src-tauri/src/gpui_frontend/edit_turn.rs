use gpui::{div, prelude::*, px, Context, Div, Entity, Window};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    attachments::{Attachment, Prompt},
    control,
    input::Input,
    theme::rgb,
    Workspace,
};
use crate::session_store::SessionRecord;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Target {
    pub(super) block: String,
    pub(super) provider_turn: Option<String>,
    pub(super) start: usize,
}

impl Target {
    pub(super) fn matches_message(
        &self,
        blocks: &Value,
        provider_id: &str,
        provider_text: &str,
    ) -> bool {
        if let Some(expected) = &self.provider_turn {
            return expected == provider_id;
        }
        let original = blocks.as_array().and_then(|blocks| {
            blocks
                .iter()
                .find(|block| block["id"] == self.block)
                .and_then(|block| block["text"].as_str())
        });
        original.is_some_and(|text| !text.is_empty() && text == provider_text)
    }
}

pub(super) struct Edit {
    target: Target,
    attachments: Vec<Attachment>,
    text: Entity<Input>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct SavedEdit {
    pub(super) target: Target,
    pub(super) text: String,
    pub(super) attachments: Vec<Attachment>,
}

impl Edit {
    pub(super) fn saved(&self, cx: &Context<Workspace>) -> SavedEdit {
        SavedEdit {
            target: self.target.clone(),
            text: self.text.read(cx).text().to_owned(),
            attachments: self.attachments.clone(),
        }
    }
}

fn editable(session: &SessionRecord) -> Option<(Target, &Value)> {
    if !matches!(
        session.harness.as_str(),
        "codex" | "pi" | "omp" | "opencode"
    ) || session.provider_session_id.is_none()
    {
        return None;
    }
    let blocks = session.blocks.as_array()?;
    if blocks.iter().any(|block| block["role"] == "handoff") {
        return None;
    }
    let last = blocks.iter().rposition(|block| {
        block["role"] == "user" && block["internal"] != true && block["draft"] != true
    })?;
    let block = &blocks[last];
    if !block["noteCard"].is_null()
        || !block["secondOpinion"].is_null()
        || !block["ciContext"].is_null()
    {
        return None;
    }
    let provider_turn = block["providerTurnId"].as_str();
    let mut start = last;
    if session.harness == "codex" {
        let id = provider_turn?;
        for index in (0..last).rev() {
            let earlier = &blocks[index];
            if earlier["role"] == "user" {
                if earlier["providerTurnId"] != id {
                    break;
                }
                if earlier["internal"] != true && earlier["draft"] != true {
                    start = index;
                }
            }
        }
    }
    Some((
        Target {
            block: block["id"].as_str()?.to_owned(),
            provider_turn: provider_turn.map(str::to_owned),
            start,
        },
        block,
    ))
}

pub(super) fn validate(session: &SessionRecord, target: &Target) -> bool {
    editable(session).is_some_and(|(latest, _)| {
        latest.block == target.block
            && latest.provider_turn == target.provider_turn
            && latest.start == target.start
    })
}

impl Workspace {
    pub(super) fn is_editing_turn(&self, session: &SessionRecord) -> bool {
        self.can_edit(&session.id)
            && self
                .turn_edits
                .get(&session.id)
                .is_some_and(|edit| validate(session, &edit.target))
    }

    fn can_edit(&self, id: &str) -> bool {
        !self.turns.contains_key(id)
            && !self.saving_sessions.contains(id)
            && !self.recoveries.contains_key(id)
            && self
                .session_cache
                .get(id)
                .is_none_or(|session| self.pending_switch(session).is_none())
            && self
                .queues
                .get(id)
                .is_none_or(|queue| queue.messages.is_empty())
    }

    fn open_turn_edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit(id) {
            return;
        }
        let Some((target, block)) = self
            .session_cache
            .get(id)
            .and_then(|session| editable(session))
        else {
            return;
        };
        let attachments = if block["attachments"].is_null() {
            Vec::new()
        } else {
            let Ok(attachments) = serde_json::from_value(block["attachments"].clone()) else {
                self.error = Some("The original attachments could not be restored".into());
                cx.notify();
                return;
            };
            attachments
        };
        let original = block["text"].as_str().unwrap_or_default().to_owned();
        let end = original.len();
        let text = cx.new(|cx| Input::new(original, cx));
        cx.observe(&text, |this, _, cx| {
            this.queue_layout_save(cx);
            cx.notify();
        })
        .detach();
        text.update(cx, |text, cx| text.select(end..end, cx));
        text.read(cx).focus_handle().focus(window, cx);
        self.turn_edits.insert(
            id.to_owned(),
            Edit {
                target,
                attachments,
                text,
            },
        );
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn resend_turn_edit(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(edit) = self.turn_edits.get(id) else {
            return;
        };
        if !self.can_edit(id) {
            return;
        }
        let prompt = Prompt {
            text: edit.text.read(cx).text().trim().to_owned(),
            attachments: edit.attachments.clone(),
            note: None,
            planning: false,
            approved_plan: None,
            build_target: None,
            second_opinion: None,
            rewrite: Some(edit.target.clone()),
            handoff: None,
            mention_index: self.mention_index(id),
            referenced_notes: Vec::new(),
        };
        if !prompt.is_empty() && self.begin_message(id, &prompt, cx) {
            self.turn_edits.remove(id);
            self.queue_layout_save(cx);
        }
    }

    pub(super) fn restore_turn_edit(
        &mut self,
        id: &str,
        target: Target,
        body: String,
        attachments: Vec<Attachment>,
        cx: &mut Context<Self>,
    ) {
        let text = cx.new(|cx| Input::new(body, cx));
        cx.observe(&text, |this, _, cx| {
            this.queue_layout_save(cx);
            cx.notify();
        })
        .detach();
        self.turn_edits.insert(
            id.to_owned(),
            Edit {
                target,
                attachments,
                text,
            },
        );
    }

    pub(super) fn edit_turn_controls(
        &self,
        session: &SessionRecord,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if !self.can_edit(&session.id) {
            return None;
        }
        let (target, _) = editable(session)?;
        let id = session.id.clone();
        if let Some(edit) = self
            .turn_edits
            .get(&session.id)
            .filter(|edit| edit.target.block == target.block)
        {
            let cancel = id.clone();
            return Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .bg(rgb(0x252525))
                    .rounded_md()
                    .child(div().text_sm().child("Edit last message"))
                    .child(
                        div()
                            .id("edit-last-turn-text")
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .track_scroll(edit.text.read(cx).scroll())
                            .bg(rgb(0x171717))
                            .p_2()
                            .child(edit.text.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                control("resend-edited-turn")
                                    .p_1()
                                    .child("Resend edited message")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.resend_turn_edit(&id, cx)
                                    })),
                            )
                            .child(
                                control("cancel-edited-turn")
                                    .p_1()
                                    .child("Cancel")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.turn_edits.remove(&cancel);
                                        this.queue_layout_save(cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }
        Some(
            div().child(
                control("edit-last-turn")
                    .p_1()
                    .text_xs()
                    .child("Edit last message")
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.open_turn_edit(&id, window, cx)
                        }),
                    ),
            ),
        )
    }
}
