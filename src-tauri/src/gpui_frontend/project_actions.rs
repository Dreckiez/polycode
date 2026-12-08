use std::{cmp::Reverse, collections::HashSet};

use gpui::{prelude::*, Context, PromptLevel, Window};
use tauri::{AppHandle, Manager};

use super::{Input, Workspace};
use crate::{
    chat_background,
    gpui_frontend::{app_search::text_rank, input::Submit, preferences::project_key},
    project_logo, session_store,
};

impl Workspace {
    pub(super) fn toggle_project_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.nav.close_project_menu() {
            self.project_appearance.close();
        } else {
            let query = cx.new(|cx| Input::new(String::new(), cx));
            query.update(cx, |input, _| input.enable_submit());
            cx.observe(&query, |_, _, cx| cx.notify()).detach();
            cx.subscribe(&query, |this, input, _: &Submit, cx| {
                if this.nav.project_query.as_ref() != Some(&input) {
                    return;
                }
                if let Some(path) = this
                    .visible_projects(cx)
                    .first()
                    .map(|path| path.to_string())
                {
                    this.open_project(path, None, cx);
                }
            })
            .detach();
            query.read(cx).focus_handle().focus(window, cx);
            self.nav.project_query = Some(query);
            self.nav.project_menu = true;
        }
        cx.notify();
    }

    pub(super) fn visible_projects(&self, cx: &Context<Self>) -> Vec<&String> {
        let query = self
            .nav
            .project_query
            .as_ref()
            .map(|input| input.read(cx).text().trim().to_lowercase())
            .unwrap_or_default();
        if query.is_empty() {
            return self.nav.projects.iter().collect();
        }
        let mut ranked: Vec<_> = self
            .nav
            .projects
            .iter()
            .filter_map(|path| {
                let score = text_rank(&self.project_display_name(path), &query)
                    .map(|score| score + 80)
                    .or_else(|| text_rank(path, &query))?;
                Some((score, path))
            })
            .collect();
        ranked.sort_by_key(|(score, _)| Reverse(*score));
        ranked.into_iter().map(|(_, path)| path).collect()
    }

    pub(in crate::gpui_frontend) fn project_is_removing(&self, path: &str) -> bool {
        self.nav.removing_projects.contains(&project_key(path))
    }

    pub(super) fn confirm_project_delete(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if path == "~" || self.project_is_removing(path) {
            return;
        }
        let name = self.project_display_name(path);
        let confirm = window.prompt(
            PromptLevel::Warning,
            &format!("Delete {name} from PolyCode?"),
            Some(&format!("{path}\n\nDeletes this project’s saved conversations, drafts, and appearance. Its folder and files stay on disk.")),
            &["Cancel", "Delete"],
            cx,
        );
        let path = path.to_owned();
        cx.spawn(async move |view, cx| {
            if matches!(confirm.await, Ok(1)) {
                let _ = view.update(cx, |this, cx| this.delete_project(path, cx));
            }
        })
        .detach();
    }

    fn delete_project(&mut self, path: String, cx: &mut Context<Self>) {
        let key = project_key(&path);
        if self.project_appearance.is_updating(&key) {
            self.error = Some("Wait for the project image to finish updating.".into());
            cx.notify();
            return;
        }
        let belongs = |cwd: &str| project_key(cwd) == key;
        if self.turns.values().any(|turn| belongs(&turn.session.cwd))
            || self.saving_sessions.iter().any(|id| {
                self.session_cache
                    .get(id)
                    .is_some_and(|session| belongs(&session.cwd))
            })
        {
            self.error = Some("Wait for this project’s running conversations to finish before deleting their history.".into());
            cx.notify();
            return;
        }
        if !self.nav.removing_projects.insert(key.clone()) {
            return;
        }
        self.project_appearance.close();
        let target = path.clone();
        let target_key = key.clone();
        self.request(
            move |app| Ok(delete_project_data(app, target, target_key)),
            move |this, (deleted, error), cx| {
                this.nav.removing_projects.remove(&key);
                if let Some(error) = error {
                    for id in deleted {
                        this.remove_session_state(&id, cx);
                    }
                    this.error = Some(error);
                    this.queue_layout_save(cx);
                } else {
                    this.remove_project_state(&key, deleted, cx);
                }
            },
            cx,
        );
        cx.notify();
    }

    fn remove_project_state(&mut self, key: &str, deleted: Vec<String>, cx: &mut Context<Self>) {
        let belongs = |cwd: &str| project_key(cwd) == key;
        let was_current = belongs(&self.project);
        let mut ids: HashSet<_> = deleted.into_iter().collect();
        self.nav.tabs.retain(|tab| {
            if !belongs(&tab.project) {
                return true;
            }
            let mut leaves = Vec::new();
            tab.layout.leaves(&mut leaves);
            ids.extend(leaves);
            false
        });
        ids.extend(
            self.session_cache
                .iter()
                .filter(|(_, session)| belongs(&session.cwd))
                .map(|(id, _)| id.clone()),
        );
        ids.extend(
            self.recoveries
                .iter()
                .filter(|(_, item)| belongs(&item.update.cwd))
                .map(|(id, _)| id.clone()),
        );
        if was_current {
            self.session = None;
            self.requested_session = None;
            self.files = Default::default();
            self.terminal = Default::default();
        }
        for id in ids {
            self.remove_session_state(&id, cx);
            self.nav.titles.remove(&id);
            self.release_idle_pane(&id);
        }
        self.nav.projects.retain(|cwd| !belongs(cwd));
        self.nav.project_sessions.retain(|cwd, _| !belongs(cwd));
        self.nav.projects_state.retain(|cwd, _| !belongs(cwd));
        self.nav.saved_surfaces.retain(|cwd, _| !belongs(cwd));
        self.nav.session_folders.remove(key);
        self.forget_project_appearance(key, cx);
        if was_current {
            let next = self
                .nav
                .projects
                .iter()
                .find(|cwd| *cwd != "~")
                .cloned()
                .unwrap_or_else(|| "~".into());
            self.open_project(next, None, cx);
            self.nav.projects_state.retain(|cwd, _| !belongs(cwd));
        }
        self.queue_layout_save(cx);
        self.error = None;
        cx.notify();
    }
}

fn delete_project_data(app: AppHandle, path: String, key: String) -> (Vec<String>, Option<String>) {
    let sessions = match session_store::session_list_by_project(app.state(), path) {
        Ok(sessions) => sessions,
        Err(error) => return (Vec::new(), Some(error)),
    };
    let mut deleted = Vec::new();
    let mut failure = None;
    for row in sessions {
        match session_store::session_delete(app.clone(), app.state(), row.id.clone()) {
            Ok(()) => deleted.push(row.id),
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    if failure.is_none() {
        failure = tauri::async_runtime::block_on(async {
            project_logo::remove_project_logo(app.clone(), key.clone()).await?;
            chat_background::remove_project_chat_background(app, key).await
        })
        .err();
    }
    (deleted, failure)
}
