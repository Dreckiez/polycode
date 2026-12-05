use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use super::{
    control,
    syntax::{self, Span},
    Workspace,
};
use crate::fs::{self, GitDiffIndex, GitFileDiff};

pub(super) struct Diff {
    pub(super) path: String,
    pub(super) staged: bool,
    revision: Option<String>,
    contents: Option<GitFileDiff>,
    cancelled: Arc<AtomicBool>,
    original_syntax: Vec<Span>,
    current_syntax: Vec<Span>,
}

impl Drop for Diff {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Workspace {
    pub(super) fn load_changes(&mut self, project: String, cx: &mut Context<Self>) {
        self.prepare_source_control(&project, cx);
        self.request(
            move |_| {
                let changes = tauri::async_runtime::block_on(fs::git_diff_index(project.clone()))?;
                Ok((project, changes))
            },
            |this, (project, changes), _| {
                this.changes.insert(project, changes);
            },
            cx,
        );
    }

    fn open_change(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        self.open_source_diff(path, staged, None, cx);
    }

    pub(super) fn open_commit_diff(&mut self, sha: String, path: String, cx: &mut Context<Self>) {
        self.open_source_diff(path, false, Some(sha), cx);
    }

    fn open_source_diff(
        &mut self,
        path: String,
        staged: bool,
        revision: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.show_notes = false;
        self.settings_open = false;
        self.files.close();
        self.nav.close_overlays();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.current_diff = Some(Diff {
            path: path.clone(),
            staged,
            revision: revision.clone(),
            contents: None,
            cancelled: cancelled.clone(),
            original_syntax: Vec::new(),
            current_syntax: Vec::new(),
        });
        let project = self.project.clone();
        let load = cancelled.clone();
        self.request(
            move |_| {
                let diff = tauri::async_runtime::block_on(async {
                    if let Some(sha) = revision {
                        fs::git_commit_file_diff(project.clone(), sha, path).await
                    } else {
                        fs::git_file_diff(project.clone(), path, staged).await
                    }
                })?;
                Ok((project, load, diff))
            },
            |this, (project, load, diff), cx| {
                if project == this.project {
                    if let Some(selection) = this.current_diff.as_mut() {
                        if Arc::ptr_eq(&selection.cancelled, &load) {
                            let work = (!diff.binary && !diff.too_large).then(|| {
                                (
                                    diff.path.clone(),
                                    diff.original.clone(),
                                    diff.current.clone(),
                                )
                            });
                            selection.contents = Some(diff);
                            if let Some((path, original, current)) = work {
                                this.highlight_diff(path, original, current, load, cx);
                            }
                        }
                    }
                }
            },
            cx,
        );
        cx.notify();
    }

    fn highlight_diff(
        &mut self,
        path: String,
        original: String,
        current: String,
        flag: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let worker = flag.clone();
        let task = cx.background_executor().spawn(async move {
            let original = syntax::analyze(&path, &original, worker.clone()).unwrap_or_default();
            let current = syntax::analyze(&path, &current, worker).unwrap_or_default();
            (original, current)
        });
        cx.spawn(async move |view, cx| {
            let (original, current) = task.await;
            let _ = view.update(cx, |view, cx| {
                if let Some(diff) = view
                    .current_diff
                    .as_mut()
                    .filter(|diff| Arc::ptr_eq(&diff.cancelled, &flag))
                {
                    diff.original_syntax = original;
                    diff.current_syntax = current;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn changes_tree(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(super::theme::font_px(12.))
                            .child("Source Control"),
                    )
                    .child(
                        control("git-history-toggle")
                            .p_1()
                            .text_xs()
                            .child(if self.show_history() {
                                "Changes"
                            } else {
                                "History"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_history(cx))),
                    )
                    .child(control("refresh-changes").p_1().child("Refresh").on_click(
                        cx.listener(|this, _, _, cx| this.load_changes(this.project.clone(), cx)),
                    )),
            )
            .when(self.show_history(), |view| {
                view.child(self.history_panel(cx))
            })
            .when(!self.show_history(), |view| {
                view.child(self.commit_controls(cx)).when_some(
                    self.changes.get(&self.project),
                    |view, changes: &GitDiffIndex| {
                        view.child(
                            div()
                                .id("changed-files")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .px_2()
                                .py_1()
                                .when(changes.files.is_empty(), |list| {
                                    list.child(
                                        div()
                                            .p_2()
                                            .text_size(super::theme::font_px(12.))
                                            .text_color(rgb(0x999999))
                                            .child("No changes"),
                                    )
                                })
                                .children([true, false].into_iter().map(|staged| {
                                    let files = changes.files.iter().filter(|entry| {
                                        if staged {
                                            entry.staged
                                        } else {
                                            entry.unstaged
                                        }
                                    });
                                    div()
                                        .child(
                                            div()
                                                .p_2()
                                                .text_size(super::theme::font_px(11.))
                                                .text_color(rgb(0x999999))
                                                .child(if staged {
                                                    "Staged changes"
                                                } else {
                                                    "Changes"
                                                }),
                                        )
                                        .children(files.map(|entry| {
                                            let review = entry.relative.clone();
                                            let path = review.clone();
                                            div()
                                                .flex()
                                                .items_center()
                                                .rounded_md()
                                                .child(
                                                    control(format!("change-{staged}-{review}"))
                                                        .flex_1()
                                                        .min_w_0()
                                                        .flex()
                                                        .gap_1()
                                                        .py_1()
                                                        .px_2()
                                                        .text_size(super::theme::font_px(12.))
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .flex_1()
                                                                .child(entry.relative.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_color(rgb(0xc29955))
                                                                .child(entry.status.clone()),
                                                        )
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.open_change(
                                                                    review.clone(),
                                                                    staged,
                                                                    cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    control(format!("stage-{staged}-{path}"))
                                                        .p_1()
                                                        .child(if staged { "−" } else { "+" })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.stage_path(
                                                                    path.clone(),
                                                                    staged,
                                                                    cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                                .when(
                                                    !staged
                                                        && !self.source_control.busy(&self.project),
                                                    |row| {
                                                        row.child(
                                                            self.discard_button(
                                                                &entry.relative,
                                                                cx,
                                                            ),
                                                        )
                                                    },
                                                )
                                        }))
                                })),
                        )
                    },
                )
            })
    }

    pub(super) fn diff_view(&self, cx: &mut Context<Self>) -> Div {
        let Some(diff) = &self.current_diff else {
            return div();
        };
        let path = diff.path.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .px_3()
                    .h(px(34.))
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().truncate().child(path))
                    .child(
                        div()
                            .text_size(super::theme::font_px(11.))
                            .text_color(rgb(0x999999))
                            .child(
                                diff.revision
                                    .as_ref()
                                    .map(|sha| sha.chars().take(8).collect::<String>())
                                    .unwrap_or_else(|| {
                                        if diff.staged {
                                            "Staged".into()
                                        } else {
                                            "Working tree".into()
                                        }
                                    }),
                            ),
                    )
                    .child(
                        control("close-change")
                            .p_1()
                            .child("×")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.current_diff = None;
                                cx.notify();
                            })),
                    ),
            )
            .when_some(diff.contents.as_ref(), |view, contents| {
                if contents.binary || contents.too_large {
                    return view.child(
                        div()
                            .p_4()
                            .child("This file cannot be displayed as a text diff."),
                    );
                }
                view.child(
                    div().flex().flex_1().min_h_0().children(
                        [
                            (
                                "original",
                                "Before",
                                &contents.original,
                                0xe39e9a,
                                &diff.original_syntax,
                            ),
                            (
                                "current",
                                "After",
                                &contents.current,
                                0x9cd3a0,
                                &diff.current_syntax,
                            ),
                        ]
                        .into_iter()
                        .map(|(id, label, text, tone, spans)| {
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .border_r_1()
                                .border_color(rgb(0x303030))
                                .child(div().px_3().py_1().text_color(rgb(tone)).child(label))
                                .child(
                                    div()
                                        .id(id)
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_scroll()
                                        .p_3()
                                        .font_family("Consolas")
                                        .whitespace_nowrap()
                                        .text_size(super::theme::font_px(13.))
                                        .child(syntax::highlighted(text.clone(), spans)),
                                )
                        }),
                    ),
                )
            })
    }
}
