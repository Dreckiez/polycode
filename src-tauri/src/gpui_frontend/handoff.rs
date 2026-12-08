use std::collections::BTreeSet;

use gpui::{div, prelude::*, Context, Div, Window};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    attachments::Attachment,
    control,
    models::{Choice, Key},
    navigation::provider_name,
    provider::Provider,
    theme::rgb,
    Workspace,
};
use crate::session_store::{SessionRecord, SessionUpsert};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Origin {
    harness: String,
    session_id: Option<String>,
    account_id: Option<String>,
}

impl Origin {
    pub(super) fn session(record: &SessionRecord) -> Self {
        Self {
            harness: record.harness.clone(),
            session_id: record.provider_session_id.clone(),
            account_id: record.provider_account_id.clone(),
        }
    }

    pub(super) fn matches(&self, record: &SessionRecord) -> bool {
        self.harness == record.harness
            && self.session_id == record.provider_session_id
            && self.account_id == record.provider_account_id
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Pending {
    pub(super) origin: Origin,
    pub(super) harness: String,
    pub(super) choice: Choice,
    #[serde(default)]
    pub(super) restart: bool,
}

impl Pending {
    pub(super) fn apply(&self, update: &mut SessionUpsert, account: Option<String>) {
        update.harness.clone_from(&self.harness);
        update.model.clone_from(&self.choice.id);
        update.model_settings = json!(self.choice.settings);
        update.provider_session_id = None;
        update.provider_account_id = account;
        update.context_used = None;
        update.context_window = None;
    }
}

#[derive(Clone)]
pub(super) struct Brief {
    from: String,
    to: String,
    text: String,
}

impl Brief {
    pub(super) fn new(session: &SessionRecord, to: &str) -> Self {
        Self {
            from: session.harness.clone(),
            to: to.to_owned(),
            text: summarize(session),
        }
    }

    pub(super) fn through_turn(blocks: &[Value], from: &str, to: &str) -> Self {
        Self {
            from: from.to_owned(),
            to: to.to_owned(),
            text: summarize_blocks(blocks),
        }
    }

    pub(super) fn restarting(session: &SessionRecord) -> Self {
        let blocks = session.blocks.as_array().map_or(&[][..], Vec::as_slice);
        let cutoff = failed_request(session).map_or(blocks.len(), |(index, _)| index);
        Self::through_turn(&blocks[..cutoff], &session.harness, &session.harness)
    }

    pub(super) fn divider(&self) -> Value {
        json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "role": "handoff",
            "text": self.text,
            "handoff": { "from": self.from, "to": self.to, "status": "ready", "pending": true }
        })
    }

    pub(super) fn unfinished(session: &SessionRecord) -> Option<Self> {
        let block = session
            .blocks
            .as_array()?
            .iter()
            .rev()
            .find(|block| block["role"] == "handoff")?;
        let handoff = &block["handoff"];
        let to = handoff["to"].as_str()?;
        if to != session.harness || handoff["pending"] != true || handoff["status"] != "ready" {
            return None;
        }
        Some(Self {
            from: handoff["from"].as_str()?.to_owned(),
            to: to.to_owned(),
            text: block["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| summarize(session)),
        })
    }

    pub(super) fn wrap(&self, message: &str) -> String {
        if self.from == self.to {
            return format!("Continue this existing conversation. Use the recap as context for the user’s request.\n\n{message}\n\n<handoff>\n{}\n</handoff>", self.text);
        }
        let from = provider_name(&self.from);
        format!(
            "Continue this existing conversation from {from}. Use the recap as context for the user’s new request.\n\n{message}\n\n<handoff>\n{}\n</handoff>",
            self.text,
        )
    }
}

pub(super) fn mark_delivered(blocks: &mut Value) {
    if let Some(block) = blocks
        .as_array_mut()
        .into_iter()
        .flatten()
        .rev()
        .find(|block| block["role"] == "handoff")
    {
        if block["handoff"]["pending"] == true {
            block["handoff"]["pending"] = json!(false);
        }
    }
}

impl Workspace {
    pub(super) fn pending_switch(&self, session: &SessionRecord) -> Option<&Pending> {
        self.provider_switches.get(&session.id).filter(|pending| {
            pending.origin.matches(session)
                && (pending.harness != session.harness || pending.restart)
                && Provider::parse(&pending.harness).is_some()
        })
    }

    pub(super) fn composer_harness<'a>(&'a self, session: &'a SessionRecord) -> &'a str {
        self.pending_switch(session)
            .map_or(&session.harness, |pending| &pending.harness)
    }

    pub(super) fn composer_model<'a>(&'a self, session: &'a SessionRecord) -> &'a str {
        self.pending_switch(session)
            .map_or(&session.model, |pending| &pending.choice.id)
    }

    pub(super) fn composer_model_key(&self, session: &SessionRecord) -> Option<Key> {
        let Some(pending) = self
            .pending_switch(session)
            .filter(|pending| !pending.restart)
        else {
            return Key::session(session);
        };
        let provider = Provider::parse(&pending.harness)?;
        Some(Key::new(
            provider,
            self.settings.account(&session.cwd, provider.id()),
        ))
    }

    pub(super) fn handoff_card(&self, session: &SessionRecord, cx: &Context<Self>) -> Option<Div> {
        let pending = self.pending_switch(session)?;
        let from = provider_name(&session.harness);
        let to = provider_name(&pending.harness);
        let id = session.id.clone();
        let explanation = if pending.restart {
            format!("The next message will start a fresh {to} thread with a recap of this conversation.")
        } else {
            format!("Continue with {to}. The next message will include a recap from {from}.")
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .p_2()
                .bg(rgb(0x252525))
                .rounded_md()
                .text_xs()
                .child(div().flex_1().min_w_0().child(explanation))
                .child(
                    control("cancel-provider-switch")
                        .p_1()
                        .child("Cancel")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.provider_switches.remove(&id);
                            this.composer_options = None;
                            this.queue_layout_save(cx);
                            cx.notify();
                        })),
                ),
        )
    }

    pub(super) fn resume_with_context_card(
        &self,
        session: &SessionRecord,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if self.pending_switch(session).is_some() || self.recoveries.contains_key(&session.id) {
            return None;
        }
        failed_request(session)?;
        let id = session.id.clone();
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .p_2()
                .rounded_md()
                .bg(rgb(0x252525))
                .text_xs()
                .child(
                    div()
                        .flex_1()
                        .child("The saved provider thread is unavailable."),
                )
                .child(
                    control("continue-with-context")
                        .p_1()
                        .child("Continue with context")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.restart_provider_thread(&id, window, cx)
                        })),
                ),
        )
    }

    fn restart_provider_thread(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.turns.contains_key(id)
            || self.saving_sessions.contains(id)
            || self.recoveries.contains_key(id)
        {
            return;
        }
        let Some(session) = self.session_cache.get(id) else {
            return;
        };
        let Some((_, request)) = failed_request(session) else {
            return;
        };
        let pending = Pending {
            origin: Origin::session(session),
            harness: session.harness.clone(),
            choice: Choice::session(session),
            restart: true,
        };
        let original = request["text"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let files = serde_json::from_value::<Vec<Attachment>>(request["attachments"].clone())
            .unwrap_or_default();
        self.provider_switches.insert(id.to_owned(), pending);
        if let Some(queue) = self.queues.get_mut(id) {
            queue.paused = true;
        }
        let input = self.pane_input(id, cx);
        if !original.is_empty() && !input.read(cx).text().contains(&original) {
            input.update(cx, |field, cx| {
                let end = field.text().len();
                let text = if end == 0 {
                    original
                } else {
                    format!("\n\n{original}")
                };
                field.replace(end..end, &text, cx);
            });
        }
        let draft_files = self.draft_attachments.entry(id.to_owned()).or_default();
        for file in files {
            if !draft_files
                .iter()
                .any(|existing| existing.path == file.path)
            {
                draft_files.push(file);
            }
        }
        input.read(cx).focus_handle().focus(window, cx);
        self.error = None;
        self.queue_layout_save(cx);
        cx.notify();
    }
}

fn failed_request(session: &SessionRecord) -> Option<(usize, &Value)> {
    session.provider_session_id.as_ref()?;
    let blocks = session.blocks.as_array()?;
    let failure = blocks.last()?;
    if !matches!(failure["role"].as_str(), Some("system" | "status")) {
        return None;
    }
    let text = failure["text"].as_str()?.to_ascii_lowercase();
    if ![
        "provider session was removed",
        "session not found",
        "thread not found",
        "conversation not found",
        "no conversation found",
        "no thread found",
        "invalid session",
        "unknown session",
        "unknown thread",
        "session does not exist",
        "thread does not exist",
    ]
    .iter()
    .any(|label| text.contains(*label))
    {
        return None;
    }
    let index = blocks[..blocks.len() - 1]
        .iter()
        .rposition(|block| block["role"] == "user")?;
    let request = &blocks[index];
    if request["internal"] == true
        || blocks[index + 1..blocks.len() - 1]
            .iter()
            .any(|block| block["role"] == "assistant" || block["role"] == "tool")
    {
        return None;
    }
    Some((index, request))
}

fn summarize(session: &SessionRecord) -> String {
    let Some(blocks) = session.blocks.as_array() else {
        return String::new();
    };
    summarize_blocks(blocks)
}

fn summarize_blocks(blocks: &[Value]) -> String {
    let mut user: Vec<_> = blocks
        .iter()
        .rev()
        .filter(|block| {
            block["role"] == "user" && block["internal"] != true && block["draft"] != true
        })
        .filter_map(|block| block["text"].as_str())
        .filter(|text| !text.trim().is_empty())
        .take(2)
        .map(|text| format!("User: {}", compact(text, 240)))
        .collect();
    user.reverse();
    let last_text = |role: &str| {
        blocks
            .iter()
            .rev()
            .filter(|block| block["role"] == role)
            .filter_map(|block| block["text"].as_str())
            .find(|text| !text.trim().is_empty())
    };
    if let Some(reply) = last_text("assistant") {
        user.push(format!("Assistant: {}", compact(reply, 500)));
    }
    let mut sections = Vec::new();
    if !user.is_empty() {
        sections.push(format!("## Session so far\n{}", user.join("\n")));
    }
    let paths = edited_paths(blocks);
    if !paths.is_empty() {
        sections.push(format!("## Files edited\n- {}", paths.join("\n- ")));
    }
    if let Some(plan) = last_text("plan") {
        sections.push(format!("## Plan\n{}", compact(plan, 400)));
    }
    sections.join("\n\n").chars().take(1800).collect()
}

pub(super) fn edited_paths(blocks: &[Value]) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for block in blocks.iter().rev() {
        let tool = &block["tool"];
        if !matches!(
            tool["kind"].as_str(),
            Some("edit" | "write" | "delete" | "move")
        ) && tool["preview"]["kind"] != "write"
        {
            continue;
        }
        for path in tool["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .chain(tool["preview"]["path"].as_str())
            .chain(tool["preview"]["fileName"].as_str())
        {
            if paths.len() < 40 {
                paths.insert(compact(path, 160));
            }
        }
    }
    paths.into_iter().collect()
}

pub(super) fn compact(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}
