use gpui::{div, prelude::*, Context, Div, PromptLevel, Window};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use super::{control, theme::rgb, Workspace};
use crate::session_store::{self, SessionRecord, SessionSummary, SessionUpsert};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Recovery {
    pub(super) update: SessionUpsert,
    base_len: usize,
    base_last_id: Option<String>,
    finished: bool,
    #[serde(default)]
    replace_from: Option<usize>,
    #[serde(default)]
    handoff_origin: Option<super::handoff::Origin>,
}

impl Recovery {
    pub(super) fn new(session: &SessionUpsert) -> Self {
        let blocks = session.blocks.as_array();
        let base_len = blocks.map_or(0, Vec::len);
        let base_last_id = blocks
            .and_then(|blocks| block_id(blocks.last()))
            .map(str::to_owned);
        Self {
            update: SessionUpsert {
                id: session.id.clone(),
                cwd: session.cwd.clone(),
                title: session.title.clone(),
                harness: session.harness.clone(),
                model: session.model.clone(),
                model_settings: session.model_settings.clone(),
                runtime_mode: session.runtime_mode.clone(),
                provider_session_id: session.provider_session_id.clone(),
                provider_account_id: session.provider_account_id.clone(),
                blocks: json!([]),
                context_used: session.context_used,
                context_window: session.context_window,
                branch: session.branch.clone(),
                worktree_cwd: session.worktree_cwd.clone(),
                linked_work_item: session.linked_work_item.clone(),
            },
            base_len,
            base_last_id,
            finished: false,
            replace_from: None,
            handoff_origin: None,
        }
    }

    pub(super) fn capture(
        &self,
        session: &SessionUpsert,
        live: impl Iterator<Item = Value>,
        finished: bool,
    ) -> Self {
        let mut journal = self.clone();
        journal.update.title.clone_from(&session.title);
        journal
            .update
            .provider_session_id
            .clone_from(&session.provider_session_id);
        journal.update.context_used = session.context_used;
        journal.update.context_window = session.context_window;
        journal.update.blocks = Value::Array(
            session
                .blocks
                .as_array()
                .into_iter()
                .flatten()
                .skip(self.appended_from())
                .cloned()
                .chain(live)
                .collect(),
        );
        journal.finished = finished;
        journal
    }

    pub(super) fn appended_from(&self) -> usize {
        self.replace_from.unwrap_or(self.base_len)
    }

    pub(super) fn rewind_from(&mut self, start: usize) {
        self.replace_from = Some(start);
    }

    pub(super) fn switching_provider(&mut self, origin: super::handoff::Origin) {
        self.handoff_origin = Some(origin);
    }

    pub(super) fn already_saved(&self, record: &SessionRecord) -> bool {
        let first = self
            .update
            .blocks
            .as_array()
            .and_then(|blocks| block_id(blocks.first()));
        first.is_some_and(|id| {
            record
                .blocks
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block_id(Some(block)) == Some(id)))
        })
    }

    fn restore(self, app: &AppHandle) -> Result<(Option<SessionSummary>, SessionRecord), String> {
        let existing = session_store::session_get(app.state(), self.update.id.clone())?;
        if let Some(record) = existing
            .as_ref()
            .filter(|record| self.already_saved(record))
        {
            return Ok((None, record.clone()));
        }
        let mut metadata = if let Some(origin) = &self.handoff_origin {
            if !existing
                .as_ref()
                .is_some_and(|record| origin.matches(record))
            {
                return Err("The original provider conversation changed. The recovery copy is still available.".into());
            }
            None
        } else {
            existing.as_ref().map(super::conversation::session_update)
        };
        let prior = existing
            .and_then(|record| match record.blocks {
                Value::Array(blocks) => Some(blocks),
                _ => None,
            })
            .unwrap_or_default();
        if prior.len() != self.base_len || block_id(prior.last()) != self.base_last_id.as_deref() {
            return Err("The saved history changed after this checkpoint. The recovery copy is still available.".into());
        }
        let mut update = self.update;
        let Some(tail) = update.blocks.as_array_mut() else {
            return Err("The recovery copy is unreadable".into());
        };
        let mut blocks = prior;
        if let Some(start) = self.replace_from {
            blocks.truncate(start);
        }
        blocks.append(tail);
        if !self.finished {
            blocks.push(json!({
                "id":uuid::Uuid::new_v4().to_string(), "role":"status",
                "text":"Recovered after PolyCode closed during this turn.",
            }));
        }
        if let Some(metadata) = metadata.as_mut() {
            if metadata.cwd != update.cwd
                || metadata.harness != update.harness
                || metadata.provider_account_id != update.provider_account_id
            {
                return Err("The project or provider profile changed. The recovery copy is still available.".into());
            }
            metadata.provider_session_id = update
                .provider_session_id
                .take()
                .or_else(|| metadata.provider_session_id.take());
            metadata.context_used = update.context_used;
            metadata.context_window = update.context_window;
        }
        let mut update = metadata.unwrap_or(update);
        update.blocks = Value::Array(blocks);
        let summary = session_store::session_upsert(app.state(), update)?;
        let record = session_store::session_get(app.state(), summary.id.clone())?
            .ok_or("The conversation could not be loaded after recovery")?;
        Ok((Some(summary), record))
    }
}

fn block_id(block: Option<&Value>) -> Option<&str> {
    block.and_then(|block| block["id"].as_str())
}

impl Workspace {
    fn restore_conversation(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(recovery) = self.recoveries.get(id).cloned() else {
            return;
        };
        if self.turns.contains_key(id) || !self.saving_sessions.insert(id.to_owned()) {
            return;
        }
        let id = id.to_owned();
        self.request(
            move |app| Ok((id, recovery.restore(&app))),
            |this, (id, result), cx| {
                this.saving_sessions.remove(&id);
                match result {
                    Ok((summary, record)) => {
                        this.recoveries.remove(&id);
                        let project = record.cwd.clone();
                        this.nav.set_title(&id, &record.title);
                        this.session_cache
                            .insert(id.clone(), std::rc::Rc::new(record));
                        if this.project == project {
                            if let Some(summary) = summary {
                                this.sessions.retain(|session| session.id != id);
                                this.sessions.insert(0, summary);
                            }
                            this.open_session(id, cx);
                        } else {
                            this.open_project(project, Some(id), cx);
                        }
                        this.queue_layout_save(cx);
                    }
                    Err(error) => this.error = Some(error),
                }
            },
            cx,
        );
        cx.notify();
    }

    fn discard_conversation_recovery(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = window.prompt(
            PromptLevel::Warning,
            "Discard the recovery copy?",
            Some("This discards the messages held in this recovery copy."),
            &["Cancel", "Discard"],
            cx,
        );
        let id = id.to_owned();
        cx.spawn(async move |view, cx| {
            if matches!(prompt.await, Ok(1)) {
                let _ = view.update(cx, |this, cx| {
                    this.discard_saved_recovery(id, cx);
                });
            }
        })
        .detach();
    }

    fn discard_saved_recovery(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.recoveries.contains_key(&id) || !self.saving_sessions.insert(id.clone()) {
            return;
        }
        self.request(
            move |app| {
                let record = session_store::session_get(app.state(), id.clone());
                Ok((id, record))
            },
            |this, (id, result), cx| {
                this.saving_sessions.remove(&id);
                match result {
                    Ok(record) => {
                        this.recoveries.remove(&id);
                        if let Some(record) = record {
                            let record = std::rc::Rc::new(record);
                            this.nav.set_title(&id, &record.title);
                            this.session_cache.insert(id.clone(), record.clone());
                            if this.requested_session.as_deref() == Some(&id) {
                                this.session = Some(record);
                            }
                        } else {
                            this.close_pane(&id, cx);
                        }
                        this.queue_layout_save(cx);
                    }
                    Err(error) => this.error = Some(error),
                }
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn recovery_notices(&self, cx: &Context<Self>) -> Option<Div> {
        let mut pending = self
            .recoveries
            .values()
            .filter(|recovery| !self.saving_sessions.contains(&recovery.update.id))
            .peekable();
        pending.peek()?;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .bg(rgb(0x403622))
                .px_3()
                .py_1()
                .children(pending.take(3).map(|recovery| {
                    let id = recovery.update.id.clone();
                    let discard = id.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(format!("Recover conversation · {}", recovery.update.title)),
                        )
                        .child(
                            control(format!("recover-session-{id}"))
                                .child("Restore")
                                .p_1()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restore_conversation(&id, cx)
                                })),
                        )
                        .child(
                            control(format!("discard-recovery-{discard}"))
                                .child("Discard")
                                .p_1()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.discard_conversation_recovery(&discard, window, cx);
                                })),
                        )
                })),
        )
    }
}
