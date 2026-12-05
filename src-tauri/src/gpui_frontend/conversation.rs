use gpui::{div, prelude::*, px, rgb, Context, Div};
use serde_json::{json, Value};
use std::rc::Rc;
use tauri::Manager;

use super::{codex, control, Workspace};
use crate::session_store::{self, SessionRecord, SessionUpsert};

pub(super) struct ActiveTurn {
    pub(super) session: SessionUpsert,
    pub(super) process: codex::Turn,
    text: String,
    approvals: Vec<(Value, String)>,
}

impl Workspace {
    pub(super) fn new_session(&mut self, cx: &mut Context<Self>) {
        let id = uuid::Uuid::new_v4().to_string();
        let session = SessionRecord {
            id: id.clone(),
            cwd: self.project.clone(),
            title: "New Codex session".into(),
            harness: "codex".into(),
            model: String::new(),
            model_settings: json!({}),
            runtime_mode: "supervised".into(),
            provider_session_id: None,
            provider_account_id: self
                .settings
                .account(&self.project, "codex")
                .filter(|account| account != "default"),
            blocks: json!([]),
            context_used: None,
            context_window: None,
            branch: None,
            worktree_cwd: None,
            linked_work_item: None,
            created_at: 0,
            updated_at: 0,
        };
        self.nav.ensure_tab(&session.cwd, &id, Some(&session.title));
        self.session_cache.insert(id.clone(), Rc::new(session));
        self.open_session(id, cx);
    }

    fn send_message(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let id = session.id.clone();
        if self.turns.contains_key(&id) || self.saving_sessions.contains(&id) {
            return;
        }
        if !can_send(session) {
            return;
        }
        let prompt = self.composer.read(cx).text().trim().to_string();
        if prompt.is_empty() {
            return;
        }
        let mut update = session_update(session);
        if session.created_at == 0 {
            update.title = prompt
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(64)
                .collect();
        }
        append_block(&mut update, "user", prompt.clone());
        self.error = None;
        self.composer.update(cx, |input, cx| input.clear(cx));
        let (process, events) = codex::start(self.backend.clone(), update.clone(), prompt);
        self.turns.insert(
            id.clone(),
            ActiveTurn {
                session: update,
                process,
                text: String::new(),
                approvals: Vec::new(),
            },
        );
        cx.spawn(async move |view, cx| {
            while let Ok(event) = events.recv().await {
                if view
                    .update(cx, |view, cx| {
                        if let Some(turn) = view.turns.get_mut(&id) {
                            match event {
                                Ok(codex::Event::Thread(id)) => {
                                    turn.session.provider_session_id = Some(id)
                                }
                                Ok(codex::Event::Text(text)) => turn.text.push_str(&text),
                                Ok(codex::Event::Approval {
                                    id,
                                    description,
                                    permissions,
                                }) => {
                                    let description = if let Some(permissions) = permissions {
                                        format!("{description}\n{permissions}")
                                    } else {
                                        description
                                    };
                                    turn.approvals.push((id, description));
                                }
                                Err(error) => view.error = Some(error),
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = view.update(cx, |view, cx| view.save_turn(&id, cx));
        })
        .detach();
        cx.notify();
    }

    fn save_turn(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mut turn) = self.turns.remove(id) else {
            return;
        };
        if !turn.text.is_empty() {
            append_block(&mut turn.session, "assistant", turn.text);
        }
        let id = id.to_owned();
        self.saving_sessions.insert(id.clone());
        let app = self.backend.clone();
        let work = cx.background_executor().spawn(async move {
            let summary = session_store::session_upsert(app.state(), turn.session)?;
            let record = session_store::session_get(app.state(), summary.id.clone())?;
            Ok::<_, String>((summary, record))
        });
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |view, cx| {
                view.saving_sessions.remove(&id);
                match result {
                    Ok((summary, record)) => {
                        let record = record.map(Rc::new);
                        view.nav
                            .refresh_titles(&summary.cwd, std::slice::from_ref(&summary));
                        if view.project == summary.cwd {
                            view.sessions.retain(|session| session.id != summary.id);
                            view.sessions.insert(0, summary);
                        }
                        if let Some(record) = &record {
                            view.session_cache.insert(id.clone(), record.clone());
                        }
                        if view.requested_session.as_deref() == Some(&id) {
                            view.session = record;
                        }
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn active_turn(&self) -> Option<&ActiveTurn> {
        self.requested_session
            .as_ref()
            .and_then(|id| self.turns.get(id))
    }

    pub(super) fn live_turn(&self) -> Option<(String, String)> {
        let turn = self.active_turn()?;
        let prompt = turn
            .session
            .blocks
            .as_array()
            .and_then(|blocks| blocks.last())
            .and_then(|block| block["text"].as_str())
            .unwrap_or_default();
        Some((
            prompt.to_owned(),
            if turn.text.is_empty() {
                "Working…".into()
            } else {
                turn.text.clone()
            },
        ))
    }

    pub(super) fn composer_view(&self, cx: &mut Context<Self>) -> Div {
        if let Some(turn) = self.active_turn() {
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .children(
                    turn.approvals
                        .iter()
                        .enumerate()
                        .map(|(index, (id, description))| {
                            let allow_id = id.clone();
                            let deny_id = id.clone();
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .bg(rgb(0x403622))
                                .child(div().flex_1().child(description.clone()))
                                .child(
                                    control(("approval-allow", index))
                                        .child("Allow once")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decide(allow_id.clone(), true, cx);
                                        })),
                                )
                                .child(control(("approval-deny", index)).child("Deny").on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.decide(deny_id.clone(), false, cx);
                                    }),
                                ))
                        }),
                )
                .child(control("stop-turn").child("Stop").on_click(cx.listener(
                    |this, _, _, _| {
                        if let Some(turn) = this.active_turn() {
                            turn.process.stop();
                        }
                    },
                )));
        }
        if self
            .requested_session
            .as_ref()
            .is_some_and(|id| self.saving_sessions.contains(id))
        {
            return div().text_sm().child("Saving conversation…");
        }
        if !self.session.as_deref().is_some_and(can_send) {
            return div().text_sm().text_color(rgb(0xaaaaaa)).child("This session is available to read. Use New Codex session to send a message in Supervised mode.");
        }
        div()
            .flex()
            .items_center()
            .gap_2()
            .bg(rgb(0x212121))
            .rounded_md()
            .p_2()
            .child(
                div()
                    .id("message-input")
                    .flex_1()
                    .min_w_0()
                    .max_h(px(128.))
                    .overflow_y_scroll()
                    .p_2()
                    .child(self.composer.clone()),
            )
            .child(
                control("send-message")
                    .child("Send")
                    .on_click(cx.listener(|this, _, _, cx| this.send_message(cx))),
            )
    }

    fn decide(&mut self, id: Value, allow: bool, cx: &mut Context<Self>) {
        if let Some(turn) = self
            .requested_session
            .as_ref()
            .and_then(|session| self.turns.get_mut(session))
        {
            turn.process.decide(id.clone(), allow);
            turn.approvals.retain(|(request, _)| *request != id);
            cx.notify();
        }
    }
}

fn can_send(session: &SessionRecord) -> bool {
    session.harness == "codex" && session.runtime_mode == "supervised"
}

fn append_block(session: &mut SessionUpsert, role: &str, text: String) {
    if let Some(blocks) = session.blocks.as_array_mut() {
        blocks.push(json!({"id":uuid::Uuid::new_v4().to_string(),"role":role,"text":text}));
    }
}

fn session_update(session: &SessionRecord) -> SessionUpsert {
    SessionUpsert {
        id: session.id.clone(),
        cwd: session.cwd.clone(),
        harness: session.harness.clone(),
        model: session.model.clone(),
        model_settings: session.model_settings.clone(),
        runtime_mode: session.runtime_mode.clone(),
        title: session.title.clone(),
        provider_session_id: session.provider_session_id.clone(),
        provider_account_id: session.provider_account_id.clone(),
        blocks: session.blocks.clone(),
        context_used: session.context_used,
        context_window: session.context_window,
        branch: session.branch.clone(),
        worktree_cwd: session.worktree_cwd.clone(),
        linked_work_item: session.linked_work_item.clone(),
    }
}
