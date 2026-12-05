use gpui::{div, prelude::*, px, rgb, Context, Div};

use super::{control, Workspace};
use crate::fs::{self, GitDiffIndex, GitFileDiff};

pub(super) struct Diff {
    pub(super) path: String,
    pub(super) staged: bool,
    contents: Option<GitFileDiff>,
}

impl Workspace {
    pub(super) fn load_changes(&mut self, project: String, cx: &mut Context<Self>) {
        self.request(
            move |_| {
                let changes = tauri::async_runtime::block_on(fs::git_diff_files(project.clone()))?;
                Ok((project, changes))
            },
            |this, (project, changes), _| {
                this.changes.insert(project, changes);
            },
            cx,
        );
    }

    fn open_change(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        self.show_notes = false;
        self.settings_open = false;
        self.files.close();
        self.nav.close_overlays();
        self.current_diff = Some(Diff {
            path: path.clone(),
            staged,
            contents: None,
        });
        let project = self.project.clone();
        self.request(
            move |_| {
                let diff = tauri::async_runtime::block_on(fs::git_file_diff(
                    project.clone(),
                    path.clone(),
                    staged,
                ))?;
                Ok((project, path, staged, diff))
            },
            |this, (project, path, staged, diff), _| {
                if project == this.project {
                    if let Some(selection) = this.current_diff.as_mut() {
                        if selection.path == path && selection.staged == staged {
                            selection.contents = Some(diff);
                        }
                    }
                }
            },
            cx,
        );
        cx.notify();
    }

    fn stage_change(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        let project = self.project.clone();
        self.request(
            move |_| {
                tauri::async_runtime::block_on(async {
                    if staged {
                        fs::git_unstage_file(project.clone(), path).await
                    } else {
                        fs::git_stage_file(project.clone(), path).await
                    }
                })?;
                Ok(project)
            },
            |this, project, cx| this.load_changes(project, cx),
            cx,
        );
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
                    .child(div().text_size(px(12.)).child("Source Control"))
                    .child(control("refresh-changes").p_1().child("Refresh").on_click(
                        cx.listener(|this, _, _, cx| this.load_changes(this.project.clone(), cx)),
                    )),
            )
            .when_some(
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
                                        .text_size(px(12.))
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
                                            .text_size(px(11.))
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
                                                    .text_size(px(12.))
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
                                                            this.stage_change(
                                                                path.clone(),
                                                                staged,
                                                                cx,
                                                            )
                                                        },
                                                    )),
                                            )
                                    }))
                            })),
                    )
                },
            )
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
                    .child(div().text_size(px(11.)).text_color(rgb(0x999999)).child(
                        if diff.staged {
                            "Staged"
                        } else {
                            "Working tree"
                        },
                    ))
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
                            ("original", "Before", &contents.original, 0xe39e9a),
                            ("current", "After", &contents.current, 0x9cd3a0),
                        ]
                        .into_iter()
                        .map(|(id, label, text, tone)| {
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
                                        .text_size(px(13.))
                                        .child(text.clone()),
                                )
                        }),
                    ),
                )
            })
    }
}
