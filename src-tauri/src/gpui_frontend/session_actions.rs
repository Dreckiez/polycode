use gpui::{div, prelude::*, Context, Div, Entity, PromptLevel, Window};
use tauri::Manager;

use crate::session_store;

use super::{control, Input, Navigation, Workspace};
use crate::gpui_frontend::conversation::session_update;

pub(super) struct Rename {
    session: String,
    title: Entity<Input>,
}

impl Navigation {
    pub(super) fn cancel_session_rename(&mut self) -> bool {
        self.rename.take().is_some()
    }
}

impl Workspace {
    pub(super) fn rename_session_row(&self, id: &str, cx: &Context<Self>) -> Option<Div> {
        let rename = self
            .nav
            .rename
            .as_ref()
            .filter(|rename| rename.session == id)?;
        Some(
            div()
                .flex()
                .items_center()
                .gap_1()
                .py_1()
                .px_2()
                .child(div().min_w_0().flex_1().child(rename.title.clone()))
                .child(
                    control("save-session-title")
                        .p_1()
                        .child("Save")
                        .on_click(cx.listener(|this, _, _, cx| this.submit_session_rename(cx))),
                )
                .child(
                    control("cancel-session-rename")
                        .p_1()
                        .child("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.nav.cancel_session_rename();
                            cx.notify();
                        })),
                ),
        )
    }

    pub(super) fn open_session_rename(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.turns.contains_key(id) || self.saving_sessions.contains(id) {
            return;
        }
        let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        let title = session.title.clone();
        let len = title.len();
        let input = cx.new(|cx| Input::new(title, cx));
        input.update(cx, |input, cx| {
            input.enable_submit();
            input.select(0..len, cx);
        });
        cx.subscribe(&input, |view, _, _: &super::super::input::Submit, cx| {
            view.submit_session_rename(cx);
        })
        .detach();
        input.read(cx).focus_handle().focus(window, cx);
        self.nav.session_menu = None;
        self.nav.rename = Some(Rename {
            session: id.to_owned(),
            title: input,
        });
        cx.notify();
    }

    fn submit_session_rename(&mut self, cx: &mut Context<Self>) {
        let Some(rename) = self.nav.rename.as_ref() else {
            return;
        };
        let id = rename.session.clone();
        let title = rename
            .title
            .read(cx)
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(150)
            .collect::<String>();
        if title.is_empty()
            || self.turns.contains_key(&id)
            || !self.saving_sessions.insert(id.clone())
        {
            return;
        }
        self.nav.cancel_session_rename();
        self.request(
            move |app| {
                let result = (|| {
                    let record = session_store::session_get(app.state(), id.clone())?
                        .ok_or_else(|| "This conversation is no longer available".to_owned())?;
                    let mut update = session_update(&record);
                    update.title = title;
                    session_store::session_upsert(app.state(), update)
                })();
                Ok((id, result))
            },
            |this, (id, result), cx| {
                this.saving_sessions.remove(&id);
                match result {
                    Ok(summary) => {
                        this.nav.set_title(&id, &summary.title);
                        if let Some(cached) = this.session_cache.get_mut(&id) {
                            std::rc::Rc::make_mut(cached).title = summary.title.clone();
                            if this.requested_session.as_deref() == Some(&id) {
                                this.session = Some(cached.clone());
                            }
                        }
                        if let Some(row) = this.sessions.iter_mut().find(|row| row.id == id) {
                            *row = summary;
                        }
                        this.dispatch_queue(&id, cx);
                    }
                    Err(error) => {
                        this.error = Some(error);
                        if let Some(queue) = this.queues.get_mut(&id) {
                            queue.paused = true;
                        }
                    }
                }
                this.queue_layout_save(cx);
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn confirm_session_delete(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.turns.contains_key(id) || self.saving_sessions.contains(id) {
            return;
        }
        let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
            return;
        };
        let confirm = window.prompt(
            PromptLevel::Warning,
            "Delete this conversation?",
            Some(&format!(
                "{}\n\nThis removes its PolyCode history and unsent drafts.",
                session.title
            )),
            &["Cancel", "Delete"],
            cx,
        );
        let id = id.to_owned();
        self.nav.session_menu = None;
        cx.spawn(async move |view, cx| {
            if matches!(confirm.await, Ok(1)) {
                let _ = view.update(cx, |this, cx| this.delete_session(id, cx));
            }
        })
        .detach();
        cx.notify();
    }

    fn delete_session(&mut self, id: String, cx: &mut Context<Self>) {
        if self.turns.contains_key(&id) || !self.saving_sessions.insert(id.clone()) {
            return;
        }
        self.request(
            move |app| {
                let result = session_store::session_delete(app.clone(), app.state(), id.clone());
                Ok((id, result))
            },
            |this, (id, result), cx| {
                this.saving_sessions.remove(&id);
                if let Err(error) = result {
                    this.error = Some(error);
                    if let Some(queue) = this.queues.get_mut(&id) {
                        queue.paused = true;
                    }
                    this.queue_layout_save(cx);
                    return;
                }
                this.remove_session_state(&id, cx);
            },
            cx,
        );
    }

    pub(super) fn remove_session_state(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sessions.retain(|session| session.id != id);
        self.nav.prune_session_folder(id);
        self.drafts.remove(id);
        self.draft_attachments.remove(id);
        self.draft_notes.remove(id);
        self.draft_plans.remove(id);
        self.turn_edits.remove(id);
        self.provider_switches.remove(id);
        self.attachment_tasks.remove(id);
        self.queues.remove(id);
        self.recoveries.remove(id);
        self.finished_turns.remove(id);
        self.close_pane(id, cx);
    }
}
