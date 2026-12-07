use std::collections::{HashMap, HashSet};

use gpui::{div, prelude::*, Context, Div, PromptLevel, Window};
use serde_json::Value;
use tauri::{AppHandle, Manager};

use super::{control, explorer::contains, provider::Event, theme::rgb, Workspace};
use crate::{
    checkpoint::{self, CheckpointFile},
    session_store::SessionRecord,
};

#[derive(Default)]
pub(super) struct ReviewState {
    cwd: String,
    files: Vec<CheckpointFile>,
    generation: u64,
    busy: bool,
    expanded: bool,
}

#[derive(Default)]
pub(super) struct TrackEdits {
    pending: HashMap<String, HashSet<String>>,
    settled: HashSet<String>,
    pub(super) captured: bool,
}

impl TrackEdits {
    pub(super) async fn observe(&mut self, app: &AppHandle, id: &str, cwd: &str, event: &Event) {
        let Event::Tool { item, fields } = event else {
            return;
        };
        if cwd.is_empty() || cwd == "~" || self.settled.contains(item) {
            return;
        }
        let edits = matches!(
            fields["kind"].as_str(),
            Some("edit" | "delete" | "move" | "write")
        ) || fields["preview"]["kind"] == "write";
        if !edits && !self.pending.contains_key(item) {
            return;
        }
        let paths = fields["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        let paths = paths
            .chain(fields["preview"]["path"].as_str())
            .filter(|path| !path.is_empty());
        match fields["status"].as_str() {
            Some("completed" | "success") => {
                let mut owned = self.pending.remove(item).unwrap_or_default();
                owned.extend(paths.map(str::to_owned));
                if !owned.is_empty() {
                    self.settled.insert(item.clone());
                    self.captured |= checkpoint::session_checkpoint_capture(
                        app.state(),
                        id.to_owned(),
                        cwd.to_owned(),
                        owned.into_iter().collect(),
                    )
                    .await
                    .is_ok();
                }
            }
            Some("failed" | "error" | "cancelled") => {
                self.pending.remove(item);
                self.settled.insert(item.clone());
            }
            Some("in_progress" | "pending" | "running") => {
                let previous = self.pending.entry(item.clone()).or_default();
                let paths: Vec<_> = paths
                    .filter_map(|path| {
                        let path = path.to_owned();
                        previous.insert(path.clone()).then_some(path)
                    })
                    .collect();
                if !paths.is_empty() {
                    let _ = checkpoint::session_checkpoint_prepare(
                        app.state(),
                        id.to_owned(),
                        cwd.to_owned(),
                        paths,
                    )
                    .await;
                }
            }
            _ => {}
        }
    }
}

pub(super) fn input_paths(input: &Value) -> Vec<&str> {
    [
        "path",
        "file_path",
        "filePath",
        "notebook_path",
        "AbsolutePath",
        "TargetFile",
    ]
    .into_iter()
    .filter_map(|key| input[key].as_str())
    .collect()
}

impl Workspace {
    pub(super) fn load_session_review(&mut self, id: String, cwd: String, cx: &mut Context<Self>) {
        if cwd.is_empty() || cwd == "~" {
            self.session_reviews.remove(&id);
            return;
        }
        let review = self.session_reviews.entry(id.clone()).or_default();
        if review.busy {
            return;
        }
        if review.cwd != cwd {
            review.cwd = cwd.clone();
            review.files.clear();
        }
        review.generation += 1;
        let expected = review.generation;
        let session = id.clone();
        self.request(
            move |app| {
                let status = tauri::async_runtime::block_on(checkpoint::session_checkpoint_status(
                    app.state(),
                    session,
                    cwd,
                ));
                Ok(status.ok().map(|status| status.files).unwrap_or_default())
            },
            move |this, files, _| {
                if let Some(review) = this.session_reviews.get_mut(&id) {
                    if review.generation == expected {
                        review.files = files;
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn review_is_busy(&self, cwd: &str) -> bool {
        self.session_reviews
            .values()
            .any(|review| review.busy && overlaps(cwd, &review.cwd))
    }

    fn undo_available(&self, id: &str, review: &ReviewState) -> bool {
        !review.busy
            && !review.files.is_empty()
            && review.files.iter().all(|file| file.undoable)
            && !self.turns.values().any(|turn| {
                let cwd = turn
                    .session
                    .worktree_cwd
                    .as_ref()
                    .unwrap_or(&turn.session.cwd);
                overlaps(&review.cwd, cwd)
            })
            && !self.saving_sessions.contains(id)
    }

    fn undo_session_review(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(review) = self.session_reviews.get(&id) else {
            return;
        };
        if !self.undo_available(&id, review) {
            return;
        }
        let prompt = window.prompt(
            PromptLevel::Warning,
            "Undo session changes?",
            Some("Restore the saved versions of the files changed by this session."),
            &["Cancel", "Undo changes"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(prompt.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| view.finish_session_review(id, true, cx));
            }
        })
        .detach();
    }

    fn finish_session_review(&mut self, id: String, undo: bool, cx: &mut Context<Self>) {
        let Some(review) = self.session_reviews.get(&id) else {
            return;
        };
        if review.busy || self.turns.contains_key(&id) || self.saving_sessions.contains(&id) {
            return;
        }
        if undo && !self.undo_available(&id, review) {
            self.error = Some("Session changes can no longer be undone".into());
            cx.notify();
            return;
        }
        let cwd = review.cwd.clone();
        let project = self
            .session_cache
            .get(&id)
            .map(|session| session.cwd.clone())
            .unwrap_or_else(|| self.project.clone());
        if undo {
            let paths: Vec<_> = review.files.iter().map(|file| file.path.clone()).collect();
            let dirty = self.project_files_mut(&project).is_some_and(|files| {
                paths
                    .iter()
                    .any(|path| files.has_dirty_tree(path, cx) || files.has_save_in_tree(path))
            });
            if dirty || self.source_control.busy(&project) || self.explorer.is_busy(&project) {
                self.error = Some(
                    "Finish affected editor and file operations before undoing session changes"
                        .into(),
                );
                cx.notify();
                return;
            }
        }
        let review = self.session_reviews.entry(id.clone()).or_default();
        review.busy = true;
        review.generation += 1;
        let session = id.clone();
        self.request(
            move |app| {
                Ok(tauri::async_runtime::block_on(async {
                    if undo {
                        checkpoint::session_checkpoint_undo(app.state(), session, cwd, None).await
                    } else {
                        checkpoint::session_checkpoint_keep(app.state(), session, cwd, None).await
                    }
                }))
            },
            move |this, result, cx| {
                if let Some(review) = this.session_reviews.get_mut(&id) {
                    review.busy = false;
                    match result {
                        Ok(status) => review.files = status.files,
                        Err(error) => {
                            this.error = Some(error);
                            return;
                        }
                    }
                }
                if undo {
                    if let Some(files) = this.project_files_mut(&project) {
                        files.reload_clean(cx);
                    }
                    if this.project == project {
                        this.refresh_files(cx);
                        this.load_active_file(cx);
                    }
                    this.load_changes(project, cx);
                }
            },
            cx,
        );
        cx.notify();
    }

    fn show_session_review(&mut self, id: &str, path: Option<String>, cx: &mut Context<Self>) {
        let Some(review) = self.session_reviews.get(id) else {
            return;
        };
        let cwd = review.cwd.clone();
        let files = review.files.clone();
        self.open_session_review(id.to_owned(), cwd, &files, path, cx);
    }

    pub(super) fn session_review_card(
        &self,
        session: &SessionRecord,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let review = self.session_reviews.get(&session.id)?;
        if review.files.is_empty() {
            return None;
        }
        let id = session.id.clone();
        let keep = id.clone();
        let undo = id.clone();
        let toggle = id.clone();
        let count = review.files.len();
        let additions = review.files.iter().map(|file| file.additions).sum::<i64>();
        let deletions = review.files.iter().map(|file| file.deletions).sum::<i64>();
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_2()
                .py_1()
                .text_xs()
                .rounded_md()
                .border_1()
                .border_color(rgb(0x333333))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().truncate().child(if count == 1 {
                            "Changed 1 file".into()
                        } else {
                            format!("Changed {count} files")
                        }))
                        .child(
                            div()
                                .text_color(rgb(0x9cd3a0))
                                .child(format!("+{additions}")),
                        )
                        .child(
                            div()
                                .text_color(rgb(0xe39e9a))
                                .child(format!("−{deletions}")),
                        )
                        .when(self.undo_available(&id, review), |row| {
                            row.child(control("undo-session-review").p_1().child("Undo").on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.undo_session_review(undo.clone(), window, cx)
                                }),
                            ))
                        })
                        .when(!review.busy, |row| {
                            row.child(control("keep-session-review").p_1().child("Keep").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.finish_session_review(keep.clone(), false, cx)
                                }),
                            ))
                            .child(
                                control("open-session-review")
                                    .p_1()
                                    .child("Review")
                                    .on_click({
                                        let id = id.clone();
                                        cx.listener(move |this, _, _, cx| {
                                            this.show_session_review(&id, None, cx)
                                        })
                                    }),
                            )
                        }),
                )
                .children(
                    review
                        .files
                        .iter()
                        .take(if review.expanded { count } else { 3 })
                        .map(|file| {
                            let path = file.relative.clone();
                            let id = id.clone();
                            control(format!("session-review-file-{path}"))
                                .py_1()
                                .truncate()
                                .child(path.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show_session_review(&id, Some(path.clone()), cx);
                                }))
                        }),
                )
                .when(count > 3, |card| {
                    card.child(
                        control("expand-session-review")
                            .p_1()
                            .child(if review.expanded {
                                "Show fewer files".into()
                            } else {
                                format!("Show {} more files", count - 3)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(review) = this.session_reviews.get_mut(&toggle) {
                                    review.expanded = !review.expanded;
                                    cx.notify();
                                }
                            })),
                    )
                }),
        )
    }
}

fn overlaps(left: &str, right: &str) -> bool {
    contains(left, right) || contains(right, left)
}
