use std::collections::BTreeSet;

use gpui::{div, prelude::*, Context, Div};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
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
                && pending.harness != session.harness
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
        let Some(pending) = self.pending_switch(session) else {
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
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .p_2()
                .bg(rgb(0x252525))
                .rounded_md()
                .text_xs()
                .child(div().flex_1().min_w_0().child(format!(
                    "Continue with {to}. The next message will include a recap from {from}.",
                )))
                .child(
                    control("cancel-provider-switch")
                        .p_1()
                        .child("Cancel switch")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.provider_switches.remove(&id);
                            this.composer_options = None;
                            this.queue_layout_save(cx);
                            cx.notify();
                        })),
                ),
        )
    }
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
