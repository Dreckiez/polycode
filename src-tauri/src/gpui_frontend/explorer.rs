use std::{collections::HashSet, path::Path};

use super::theme::rgb;
use gpui::{div, prelude::*, px, ClipboardItem, Context, Div, Entity, PromptLevel, Window};

use super::{
    control,
    input::{Input, Submit},
    navigation::project_name,
    Workspace,
};
use crate::fs;

#[derive(Clone)]
pub(super) struct Target {
    pub(super) path: String,
    pub(super) directory: bool,
    pub(super) root: bool,
}

impl Target {
    fn parent(&self) -> String {
        if self.directory {
            self.path.clone()
        } else {
            parent_path(&self.path)
        }
    }
}

#[derive(Clone)]
struct Clipboard {
    target: Target,
    cut: bool,
    project: String,
}

#[derive(Clone)]
enum NameAction {
    Create { parent: String, directory: bool },
    Rename(Target),
}

struct NameEditor {
    action: NameAction,
    name: Entity<Input>,
}

#[derive(Default)]
pub(super) struct Explorer {
    target: Option<Target>,
    editor: Option<NameEditor>,
    clipboard: Option<Clipboard>,
    busy: HashSet<String>,
}

impl Explorer {
    pub(super) fn has_overlay(&self) -> bool {
        self.target.is_some() || self.editor.is_some()
    }

    pub(super) fn show(&mut self, target: Target) {
        self.editor = None;
        self.target = Some(target);
    }

    pub(super) fn close_overlay(&mut self) {
        self.target = None;
        self.editor = None;
    }

    pub(super) fn is_busy(&self, project: &str) -> bool {
        self.busy.contains(project)
    }
}

pub(super) fn contains(root: &str, path: &str) -> bool {
    let root = normalize(root);
    let path = normalize(path);
    suffix(&root, &path).is_some()
}

pub(super) fn relative_path(root: &str, path: &str) -> Option<String> {
    suffix(&normalize(root), &normalize(path))
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

pub(super) fn relocated_path(path: &str, old: &str, new: &str) -> Option<String> {
    let old = normalize(old);
    let path = normalize(path);
    let relative = suffix(&old, &path)?;
    let new = normalize(new);
    if relative.is_empty() {
        Some(new)
    } else {
        Some(format!("{new}/{relative}"))
    }
}

fn suffix<'a>(prefix: &str, path: &'a str) -> Option<&'a str> {
    let (head, rest) = path.split_at_checked(prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

fn normalize(path: &str) -> String {
    let path = fs::path_to_js(&fs::expand_home(path)).replace('\\', "/");
    path.trim_end_matches('/').to_owned()
}

fn parent_path(path: &str) -> String {
    fs::expand_home(path)
        .parent()
        .map(fs::path_to_js)
        .unwrap_or_else(|| path.to_owned())
}

impl Workspace {
    fn start_name(&mut self, action: NameAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.explorer.is_busy(&self.project) {
            return;
        }
        let text = match &action {
            NameAction::Create { .. } => String::new(),
            NameAction::Rename(target) => project_name(&target.path),
        };
        let len = text.len();
        let name = cx.new(|cx| Input::new(text, cx));
        name.update(cx, |input, cx| {
            input.enable_submit();
            input.select(0..len, cx);
        });
        cx.subscribe(&name, |view, input, _: &Submit, cx| {
            if view
                .explorer
                .editor
                .as_ref()
                .is_some_and(|editor| editor.name == input)
            {
                view.submit_name(cx);
            }
        })
        .detach();
        name.read(cx).focus_handle().focus(window, cx);
        self.explorer.editor = Some(NameEditor { action, name });
        cx.notify();
    }

    fn submit_name(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.explorer.editor.as_ref() else {
            return;
        };
        let name = editor.name.read(cx).text().trim().to_owned();
        if name.is_empty() || self.explorer.is_busy(&self.project) {
            return;
        }
        let project = self.project.clone();
        let action = editor.action.clone();
        if let NameAction::Rename(target) = &action {
            if self.files.has_save_in_tree(&target.path) {
                self.error = Some("Wait for the editor to finish saving before renaming".into());
                cx.notify();
                return;
            }
            let destination = fs::expand_home(&parent_path(&target.path)).join(&name);
            let destination = fs::path_to_js(&destination);
            if !contains(&target.path, &destination) && self.files.has_dirty_tree(&destination, cx)
            {
                self.error = Some("The destination has unsaved edits in the editor".into());
                cx.notify();
                return;
            }
        }
        self.explorer.busy.insert(project.clone());
        self.request(
            move |_| {
                Ok(match action {
                    NameAction::Create { parent, directory } => {
                        fs::create_path(parent, name, directory)
                            .map(|path| (None, normalize(&path), directory))
                    }
                    NameAction::Rename(target) => {
                        let old = target.path;
                        tauri::async_runtime::block_on(fs::rename_path(old.clone(), name))
                            .map(|path| (Some(old), normalize(&path), target.directory))
                    }
                })
            },
            move |this, result, cx| {
                this.explorer.busy.remove(&project);
                match result {
                    Ok((old, path, directory)) => {
                        if let Some(old) = old {
                            this.apply_explorer_move(&project, &old, &path, cx);
                        }
                        if this.project == project {
                            this.explorer.close_overlay();
                            this.expand_to_file(&path, directory, cx);
                            if !directory {
                                this.open_file(path, cx);
                            }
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

    fn apply_explorer_move(&mut self, project: &str, old: &str, new: &str, cx: &mut Context<Self>) {
        if normalize(old) == normalize(new) {
            return;
        }
        if let Some(files) = self.project_files_mut(project) {
            files.relocate_tree(old, new, cx);
        }
        if let Some(clipboard) = self.explorer.clipboard.as_mut() {
            if let Some(path) = relocated_path(&clipboard.target.path, old, new) {
                clipboard.target.path = path;
            }
        }
        if self.project == project {
            self.load_active_file(cx);
        }
    }

    fn confirm_recycle(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if target.root || self.explorer.is_busy(&self.project) {
            return;
        }
        let project = self.project.clone();
        let question = window.prompt(
            PromptLevel::Warning,
            &format!("Move {} to the Recycle Bin?", project_name(&target.path)),
            target
                .directory
                .then_some("The folder and its contents will be moved."),
            &["Cancel", "Move to Recycle Bin"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(question.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| {
                    if view.project == project {
                        view.recycle(target, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn recycle(&mut self, target: Target, cx: &mut Context<Self>) {
        let project = self.project.clone();
        if self.explorer.is_busy(&project) {
            return;
        }
        if self.files.has_dirty_tree(&target.path, cx) || self.files.has_save_in_tree(&target.path)
        {
            self.error = Some(
                "Save or close the affected editor tabs before moving this item to the Recycle Bin"
                    .into(),
            );
            cx.notify();
            return;
        }
        self.explorer.busy.insert(project.clone());
        self.explorer.close_overlay();
        let path = target.path;
        let remove = path.clone();
        self.request(
            move |_| Ok(tauri::async_runtime::block_on(fs::trash_path(remove))),
            move |this, result, cx| {
                this.explorer.busy.remove(&project);
                match result {
                    Ok(()) => {
                        if let Some(files) = this.project_files_mut(&project) {
                            files.remove_tree(&path, cx);
                        }
                        if this
                            .explorer
                            .clipboard
                            .as_ref()
                            .is_some_and(|clipboard| contains(&path, &clipboard.target.path))
                        {
                            this.explorer.clipboard = None;
                        }
                        if this.project == project {
                            this.refresh_files(cx);
                            this.load_active_file(cx);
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

    fn copy_or_move(&mut self, item: Clipboard, target: String, cx: &mut Context<Self>) {
        let project = self.project.clone();
        if self.explorer.is_busy(&project) || self.explorer.is_busy(&item.project) {
            return;
        }
        if item.target.directory && contains(&item.target.path, &target) {
            self.error = Some("A folder cannot be pasted into itself".into());
            cx.notify();
            return;
        }
        let source = item.target.path.clone();
        if item.cut
            && self
                .project_files_mut(&item.project)
                .is_some_and(|files| files.has_save_in_tree(&source))
        {
            self.error =
                Some("Wait for the editor to finish saving before moving this item".into());
            cx.notify();
            return;
        }
        self.explorer.close_overlay();
        self.explorer.busy.insert(project.clone());
        if item.cut {
            self.explorer.busy.insert(item.project.clone());
        }
        let from = source.clone();
        let cut = item.cut;
        self.request(
            move |_| {
                let result = if cut {
                    tauri::async_runtime::block_on(fs::move_path(from, target))
                } else {
                    tauri::async_runtime::block_on(fs::copy_path(from, target))
                };
                Ok(result.map(|path| normalize(&path)))
            },
            move |this, result, cx| {
                this.explorer.busy.remove(&project);
                if item.cut {
                    this.explorer.busy.remove(&item.project);
                }
                match result {
                    Ok(path) => {
                        if item.cut {
                            this.apply_explorer_move(&item.project, &source, &path, cx);
                            if this.explorer.clipboard.as_ref().is_some_and(|clipboard| {
                                clipboard.cut
                                    && (clipboard.target.path == source
                                        || clipboard.target.path == path)
                            }) {
                                this.explorer.clipboard = None;
                            }
                        }
                        if this.project == project {
                            this.expand_to_file(&path, item.target.directory, cx);
                            if !item.target.directory {
                                this.open_file(path, cx);
                            }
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

    pub(super) fn explorer_overlay(&self, cx: &mut Context<Self>) -> Div {
        let view = div().px_3().py_2().border_b_1().border_color(rgb(0x303030));
        if self.explorer.is_busy(&self.project) {
            return view.text_xs().child("Updating files…");
        }
        if let Some(editor) = &self.explorer.editor {
            let title = match &editor.action {
                NameAction::Create {
                    directory: true, ..
                } => "New folder",
                NameAction::Create {
                    directory: false, ..
                } => "New file",
                NameAction::Rename(_) => "Rename",
            };
            return view
                .flex()
                .items_center()
                .gap_2()
                .child(title)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .rounded_md()
                        .px_2()
                        .border_1()
                        .border_color(rgb(0x444444))
                        .max_h(px(27.))
                        .overflow_hidden()
                        .child(editor.name.clone()),
                )
                .child(
                    control("finish-file-name")
                        .p_1()
                        .child("Save")
                        .on_click(cx.listener(|this, _, _, cx| this.submit_name(cx))),
                )
                .child(
                    control("cancel-file-name")
                        .p_1()
                        .child("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.explorer.close_overlay();
                            cx.notify();
                        })),
                );
        }
        let Some(target) = self.explorer.target.clone() else {
            return div();
        };
        let parent_file = target.parent();
        let parent_folder = parent_file.clone();
        let parent_terminal = parent_file.clone();
        let reveal = target.path.clone();
        let copy_path = reveal.clone();
        let relative = relative_path(&self.project, &target.path);
        let rename = target.clone();
        let recycle = target.clone();
        let duplicate = target.clone();
        let cut = target.clone();
        let copy = target.clone();
        let paste = self.explorer.clipboard.clone();
        view.flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .child(target.path.clone()),
                    )
                    .child(
                        control("close-explorer-menu")
                            .p_1()
                            .aria_label("Close file actions")
                            .child("×")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.explorer.close_overlay();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .text_xs()
                    .child(
                        control("new-file")
                            .p_1()
                            .child("New file")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_name(
                                    NameAction::Create {
                                        parent: parent_file.clone(),
                                        directory: false,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        control("new-folder")
                            .p_1()
                            .child("New folder")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_name(
                                    NameAction::Create {
                                        parent: parent_folder.clone(),
                                        directory: true,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .when(!target.root, |row| {
                        row.child(control("rename-file").p_1().child("Rename").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.start_name(NameAction::Rename(rename.clone()), window, cx);
                            }),
                        ))
                        .child(control("cut-file").p_1().child("Cut").on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.explorer.clipboard = Some(Clipboard {
                                    target: cut.clone(),
                                    cut: true,
                                    project: this.project.clone(),
                                });
                                this.explorer.close_overlay();
                                cx.notify();
                            },
                        )))
                        .child(
                            control("copy-file")
                                .p_1()
                                .child("Copy")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.explorer.clipboard = Some(Clipboard {
                                        target: copy.clone(),
                                        cut: false,
                                        project: this.project.clone(),
                                    });
                                    this.explorer.close_overlay();
                                    cx.notify();
                                })),
                        )
                        .child(control("duplicate-file").p_1().child("Duplicate").on_click(
                            cx.listener(move |this, _, _, cx| {
                                let parent = parent_path(&duplicate.path);
                                this.copy_or_move(
                                    Clipboard {
                                        target: duplicate.clone(),
                                        cut: false,
                                        project: this.project.clone(),
                                    },
                                    parent,
                                    cx,
                                );
                            }),
                        ))
                        .child(
                            control("recycle-file")
                                .p_1()
                                .child("Move to Recycle Bin")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_recycle(recycle.clone(), window, cx);
                                })),
                        )
                    })
                    .when_some(paste, |row, item| {
                        row.child(
                            control("paste-file")
                                .p_1()
                                .child("Paste")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_or_move(item.clone(), target.parent(), cx)
                                })),
                        )
                    })
                    .child(control("copy-file-path").p_1().child("Copy path").on_click(
                        cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_path.clone()));
                            this.explorer.close_overlay();
                            cx.notify();
                        }),
                    ))
                    .when_some(relative, |row, relative| {
                        row.child(
                            control("copy-relative-file-path")
                                .p_1()
                                .child("Copy relative path")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        relative.clone(),
                                    ));
                                    this.explorer.close_overlay();
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        control("reveal-file")
                            .p_1()
                            .child("Reveal in File Explorer")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.reveal_file(reveal.clone(), cx);
                            })),
                    )
                    .child(
                        control("terminal-in-folder")
                            .p_1()
                            .child("Open terminal here")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.explorer.close_overlay();
                                this.open_terminal_in(parent_terminal.clone(), window, cx);
                            })),
                    ),
            )
    }
}
