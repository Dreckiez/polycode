use std::collections::{HashMap, HashSet};

use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, Entity, PromptLevel, Window};

use super::{control, input::Input, Workspace};
use crate::fs::{self, GitBranches, GitChangedFile, GitHistory};

#[derive(Default)]
pub(super) struct SourceControl {
    projects: HashMap<String, Repo>,
    branch_menu: Option<BranchMenu>,
}

#[derive(Default)]
struct Repo {
    branch: Option<GitBranches>,
    commit_message: Option<Entity<Input>>,
    graph: Option<GitHistory>,
    selected_commit: Option<(String, String, Option<Vec<GitChangedFile>>)>,
    show_history: bool,
    collapsed_changes: HashSet<(bool, String)>,
    busy: bool,
}

struct BranchMenu {
    cwd: String,
    filter: Entity<Input>,
}

enum Operation {
    Commit(String),
    StageAll,
    UnstageAll,
    StageFile(String, bool),
    StageHunk {
        path: String,
        current: String,
        cursor: usize,
        selection: std::ops::Range<usize>,
    },
    Discard(String),
    Checkout(String, Option<String>),
    CreateBranch(String),
    Stash,
    Sync,
}

impl Operation {
    fn changes_files(&self) -> bool {
        matches!(
            self,
            Self::Discard(_)
                | Self::Checkout(..)
                | Self::CreateBranch(_)
                | Self::Stash
                | Self::Sync
        )
    }

    async fn run(self, cwd: String) -> Result<(), String> {
        match self {
            Self::Commit(message) => fs::git_commit(cwd, message).await,
            Self::StageAll => fs::git_stage_all(cwd).await,
            Self::UnstageAll => fs::git_unstage_all(cwd).await,
            Self::StageFile(path, true) => fs::git_unstage_file(cwd, path).await,
            Self::StageFile(path, false) => fs::git_stage_file(cwd, path).await,
            Self::StageHunk {
                path,
                current,
                cursor,
                selection,
            } => {
                let diff = fs::git_file_diff(cwd.clone(), path.clone(), false).await?;
                if diff.binary || diff.too_large {
                    return Err("Only text changes can be staged one hunk at a time".into());
                }
                let contents =
                    super::syntax::change_hunk(&diff.original, &current, cursor, selection, true)?
                        .ok_or("No unstaged change at the editor selection")?;
                let latest = fs::git_file_diff(cwd.clone(), path.clone(), false).await?;
                if latest.original != diff.original || latest.binary || latest.too_large {
                    return Err("The Git index changed while preparing the hunk. Try again.".into());
                }
                let contents = if diff.original.contains("\r\n")
                    && !diff.original.replace("\r\n", "").contains('\n')
                {
                    contents.replace('\n', "\r\n")
                } else {
                    contents
                };
                fs::git_stage_contents(cwd, path, contents).await
            }
            Self::Discard(path) => fs::git_discard_file(cwd, path).await,
            Self::Checkout(name, remote) => fs::git_checkout(cwd, name, remote).await.map(|_| ()),
            Self::CreateBranch(name) => fs::git_create_branch(cwd, name).await.map(|_| ()),
            Self::Stash => fs::git_stash(cwd, None).await,
            Self::Sync => fs::git_sync(cwd).await,
        }
    }
}

impl SourceControl {
    pub(super) fn busy(&self, project: &str) -> bool {
        self.projects.get(project).is_some_and(|state| state.busy)
    }

    pub(super) fn close_branch_menu(&mut self) -> bool {
        self.branch_menu.take().is_some()
    }
}

impl Workspace {
    pub(super) fn stage_editor_hunk(
        &mut self,
        path: String,
        current: String,
        cursor: usize,
        selection: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) {
        self.git_operation(
            Operation::StageHunk {
                path,
                current,
                cursor,
                selection,
            },
            cx,
        );
    }

    pub(super) fn stage_path(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        self.git_operation(Operation::StageFile(path, staged), cx);
    }

    pub(super) fn change_node_open(&self, staged: bool, path: &str) -> bool {
        self.source_control
            .projects
            .get(&self.project)
            .is_none_or(|repo| !repo.collapsed_changes.contains(&(staged, path.to_owned())))
    }

    pub(super) fn toggle_change_node(&mut self, staged: bool, path: &str, cx: &mut Context<Self>) {
        let nodes = &mut self
            .source_control
            .projects
            .entry(self.project.clone())
            .or_default()
            .collapsed_changes;
        let key = (staged, path.to_owned());
        if !nodes.remove(&key) {
            nodes.insert(key);
        }
        cx.notify();
    }

    pub(super) fn prepare_source_control(&mut self, project: &str, cx: &mut Context<Self>) {
        let repo = self
            .source_control
            .projects
            .entry(project.to_owned())
            .or_default();
        if repo.commit_message.is_none() {
            let message = cx.new(|cx| Input::new(String::new(), cx));
            cx.observe(&message, |_, _, cx| cx.notify()).detach();
            repo.commit_message = Some(message);
        }
    }

    pub(super) fn branch_button(&self, fallback: Option<&str>, cx: &mut Context<Self>) -> Div {
        let entry = self
            .source_control
            .projects
            .get(&self.project)
            .and_then(|repo| repo.branch.as_ref());
        let current = entry
            .and_then(|branch| branch.current.as_deref())
            .or_else(|| {
                entry
                    .is_some_and(|branch| branch.detached)
                    .then_some("Detached HEAD")
            })
            .or_else(|| {
                self.changes
                    .get(&self.project)
                    .and_then(|index| index.branch.as_deref())
            })
            .or(fallback);
        div().child(
            control("git-branch-menu")
                .p_1()
                .max_w(px(170.))
                .truncate()
                .child(current.unwrap_or("Branch").to_owned())
                .on_click(cx.listener(|this, _, window, cx| this.toggle_branches(window, cx))),
        )
    }

    fn toggle_branches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.source_control.close_branch_menu() {
            let cwd = self.project.clone();
            let filter = cx.new(|cx| Input::new(String::new(), cx));
            cx.observe(&filter, |_, _, cx| cx.notify()).detach();
            filter.read(cx).focus_handle().focus(window, cx);
            self.source_control.branch_menu = Some(BranchMenu {
                cwd: cwd.clone(),
                filter,
            });
            self.load_branches(cwd, cx);
        }
        cx.notify();
    }

    fn load_branches(&mut self, project: String, cx: &mut Context<Self>) {
        let cwd = project.clone();
        self.request(
            move |_| tauri::async_runtime::block_on(fs::git_branches(cwd)),
            move |this, branches, _| {
                this.source_control
                    .projects
                    .entry(project)
                    .or_default()
                    .branch = Some(branches);
            },
            cx,
        );
    }

    pub(super) fn branch_menu(&self, cx: &mut Context<Self>) -> Option<Div> {
        let menu = self
            .source_control
            .branch_menu
            .as_ref()
            .filter(|menu| menu.cwd == self.project)?;
        let text = menu.filter.read(cx).text().trim();
        let query = text.to_ascii_lowercase();
        let create = text.to_owned();
        let branches = self
            .source_control
            .projects
            .get(&menu.cwd)
            .and_then(|repo| repo.branch.as_ref());
        let busy = self.source_control.busy(&menu.cwd);
        let available = branches.is_some_and(|branches| {
            branches.current.is_some() || branches.detached || !branches.branches.is_empty()
        });
        Some(
            div()
                .px_3()
                .py_2()
                .flex()
                .flex_col()
                .gap_1()
                .border_t_1()
                .border_color(rgb(0x303030))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .flex_1()
                                .px_2()
                                .max_h(px(26.))
                                .overflow_hidden()
                                .border_1()
                                .border_color(rgb(0x444444))
                                .rounded_md()
                                .child(menu.filter.clone()),
                        )
                        .when(!busy && available, |row| {
                            row.when(!create.is_empty(), |row| {
                                row.child(
                                    control("create-git-branch")
                                        .p_1()
                                        .child("Create branch")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.git_operation(
                                                Operation::CreateBranch(create.clone()),
                                                cx,
                                            )
                                        })),
                                )
                            })
                            .child(
                                control("stash-worktree")
                                    .p_1()
                                    .child("Stash changes")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_git(Operation::Stash, window, cx)
                                    })),
                            )
                        })
                        .child(
                            control("close-branches")
                                .p_1()
                                .aria_label("Close branches")
                                .child("×")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.source_control.close_branch_menu();
                                    cx.notify();
                                })),
                        ),
                )
                .when(branches.is_none(), |menu| menu.child("Loading branches…"))
                .when(branches.is_some() && !available, |menu| {
                    menu.child("No Git branches in this project")
                })
                .when(busy, |menu| menu.child("Git operation in progress…"))
                .when_some(branches, |view, branches| {
                    view.child(
                        div()
                            .id("git-branch-list")
                            .max_h(px(190.))
                            .overflow_y_scroll()
                            .children(
                                branches
                                    .branches
                                    .iter()
                                    .filter(|branch| {
                                        query.is_empty()
                                            || branch.name.to_ascii_lowercase().contains(&query)
                                    })
                                    .map(|branch| {
                                        let name = branch.name.clone();
                                        let remote = branch.remote.clone();
                                        let caption = remote.as_ref().map_or_else(
                                            || name.clone(),
                                            |remote| format!("{remote}/{name}"),
                                        );
                                        control(format!("git-checkout-{caption}"))
                                            .p_1()
                                            .w_full()
                                            .text_xs()
                                            .child(caption)
                                            .when(branch.current, |row| {
                                                row.bg(rgb(0x324159)).child(" · Current")
                                            })
                                            .when(!branch.current && !busy, |row| {
                                                row.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.git_operation(
                                                        Operation::Checkout(
                                                            name.clone(),
                                                            remote.clone(),
                                                        ),
                                                        cx,
                                                    );
                                                }))
                                            })
                                    }),
                            ),
                    )
                }),
        )
    }

    fn git_operation(&mut self, operation: Operation, cx: &mut Context<Self>) {
        let project = self.project.clone();
        if self.source_control.busy(&project) || self.explorer.is_busy(&project) {
            return;
        }
        let changes_files = operation.changes_files();
        if changes_files {
            let affected = match &operation {
                Operation::Discard(path) => fs::path_to_js(&fs::expand_home(&project).join(path)),
                _ => project.clone(),
            };
            if self.files.has_dirty_tree(&affected, cx) || self.files.has_save_in_tree(&affected) {
                self.error =
                    Some("Save affected editor tabs before changing the working tree".into());
                cx.notify();
                return;
            }
        }
        let branch = matches!(
            operation,
            Operation::Checkout(..) | Operation::CreateBranch(_)
        );
        let commit = if let Operation::Commit(message) = &operation {
            Some(message.clone())
        } else {
            None
        };
        let cwd = project.clone();
        self.source_control
            .projects
            .entry(project.clone())
            .or_default()
            .busy = true;
        self.request(
            move |_| Ok(tauri::async_runtime::block_on(operation.run(cwd))),
            move |this, result, cx| {
                let repo = this
                    .source_control
                    .projects
                    .entry(project.clone())
                    .or_default();
                repo.busy = false;
                if let Err(error) = result {
                    this.error = Some(error);
                    return;
                }
                if let Some((commit, input)) = commit.as_ref().zip(repo.commit_message.clone()) {
                    if input.read(cx).text().trim() == commit {
                        input.update(cx, |input, cx| input.clear(cx));
                    }
                }
                if changes_files {
                    if let Some(files) = this.project_files_mut(&project) {
                        files.reload_clean(cx);
                    }
                }
                if this.project == project {
                    if branch {
                        this.source_control.close_branch_menu();
                    }
                    if changes_files {
                        this.current_diff = None;
                        this.editor_search = None;
                        this.refresh_files(cx);
                        this.load_active_file(cx);
                    }
                }
                this.load_changes(project.clone(), cx);
                if branch || changes_files {
                    this.load_branches(project.clone(), cx);
                }
                if this
                    .source_control
                    .projects
                    .get(&project)
                    .is_some_and(|repo| repo.show_history)
                {
                    this.load_history(project, cx);
                }
            },
            cx,
        );
        cx.notify();
    }

    fn confirm_git(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        let (title, detail, action) = match &operation {
            Operation::Discard(path) => (
                "Discard working tree changes?",
                path.clone(),
                "Discard changes",
            ),
            Operation::Stash => (
                "Stash tracked and untracked changes?",
                self.project.clone(),
                "Stash changes",
            ),
            _ => return,
        };
        let project = self.project.clone();
        let question = window.prompt(
            PromptLevel::Warning,
            title,
            Some(&detail),
            &["Cancel", action],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(question.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| {
                    if view.project == project {
                        view.git_operation(operation, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn commit_controls(&self, cx: &mut Context<Self>) -> Div {
        let Some(index) = self.changes.get(&self.project) else {
            return div();
        };
        if index.branch.is_none() && index.files.is_empty() {
            return div();
        }
        let state = self.source_control.projects.get(&self.project);
        let input = state.and_then(|state| state.commit_message.clone());
        let enabled = input
            .as_ref()
            .is_some_and(|input| !input.read(cx).text().trim().is_empty())
            && index.files.iter().any(|file| file.staged);
        let busy = self.source_control.busy(&self.project);
        div()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .when_some(input, |view, input| {
                let submit = input.clone();
                view.child(
                    div()
                        .min_h(px(34.))
                        .max_h(px(56.))
                        .overflow_hidden()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(0x444444))
                        .px_2()
                        .child(input),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .when(enabled && !busy, |row| {
                            row.child(control("git-commit").p_1().child("Commit staged").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    let message = submit.read(cx).text().trim().to_owned();
                                    if !message.is_empty() {
                                        this.git_operation(Operation::Commit(message), cx);
                                    }
                                }),
                            ))
                        })
                        .when(
                            !busy && index.files.iter().any(|file| file.unstaged),
                            |row| {
                                row.child(
                                    control("stage-all-files")
                                        .p_1()
                                        .child("Stage all")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.git_operation(Operation::StageAll, cx)
                                        })),
                                )
                            },
                        )
                        .when(!busy && index.files.iter().any(|file| file.staged), |row| {
                            row.child(
                                control("unstage-all-files")
                                    .p_1()
                                    .child("Unstage all")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.git_operation(Operation::UnstageAll, cx)
                                    })),
                            )
                        }),
                )
            })
            .when(
                !busy && index.upstream.is_some() && (index.ahead > 0 || index.behind > 0),
                |view| {
                    view.child(
                        control("git-sync")
                            .p_1()
                            .child(format!("Sync ↓{} ↑{}", index.behind, index.ahead))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.git_operation(Operation::Sync, cx)
                            })),
                    )
                },
            )
            .when(busy, |view| view.child("Git operation in progress…"))
    }

    pub(super) fn discard_button(&self, path: &str, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let path = path.to_owned();
        control(format!("discard-{path}"))
            .p_1()
            .text_xs()
            .aria_label("Discard changes")
            .child("↶")
            .on_click(cx.listener(move |this, _, window, cx| {
                this.confirm_git(Operation::Discard(path.clone()), window, cx);
            }))
    }

    pub(super) fn show_history(&self) -> bool {
        self.source_control
            .projects
            .get(&self.project)
            .is_some_and(|repo| repo.show_history)
    }

    pub(super) fn commit_review_files(&self, sha: &str) -> Option<Vec<fs::GitChangedFile>> {
        let (selected, _, files) = self
            .source_control
            .projects
            .get(&self.project)?
            .selected_commit
            .as_ref()?;
        if selected != sha {
            return None;
        }
        files.clone()
    }

    pub(super) fn toggle_history(&mut self, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let repo = self
            .source_control
            .projects
            .entry(project.clone())
            .or_default();
        repo.show_history = !repo.show_history;
        if repo.show_history {
            self.load_history(project, cx);
        }
        cx.notify();
    }

    fn load_history(&mut self, project: String, cx: &mut Context<Self>) {
        let cwd = project.clone();
        self.request(
            move |_| tauri::async_runtime::block_on(fs::git_history(cwd, Some(100))),
            move |this, graph, _| {
                this.source_control
                    .projects
                    .entry(project)
                    .or_default()
                    .graph = Some(graph);
            },
            cx,
        );
    }

    fn select_commit(&mut self, sha: String, subject: String, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let repo = self
            .source_control
            .projects
            .entry(project.clone())
            .or_default();
        if repo
            .selected_commit
            .as_ref()
            .is_some_and(|(selected, _, _)| selected == &sha)
        {
            repo.selected_commit = None;
            cx.notify();
            return;
        }
        repo.selected_commit = Some((sha.clone(), subject, None));
        let cwd = project.clone();
        let request_sha = sha.clone();
        self.request(
            move |_| tauri::async_runtime::block_on(fs::git_commit_files(cwd, request_sha)),
            move |this, results, _| {
                if let Some((_, _, files)) = this
                    .source_control
                    .projects
                    .get_mut(&project)
                    .and_then(|repo| repo.selected_commit.as_mut())
                    .filter(|(selected, _, _)| selected == &sha)
                {
                    *files = Some(results);
                }
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn history_panel(&self, cx: &mut Context<Self>) -> Div {
        let Some(repo) = self.source_control.projects.get(&self.project) else {
            return div();
        };
        let Some(graph) = &repo.graph else {
            return div().p_2().text_xs().child("Loading commit history…");
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .text_xs()
            .when_some(
                repo.selected_commit.as_ref(),
                |row, (sha, subject, files)| {
                    row.child(
                        div()
                            .border_b_1()
                            .border_color(rgb(0x303030))
                            .p_2()
                            .child(div().truncate().child(subject.clone()))
                            .child(
                                div()
                                    .id("historical-files")
                                    .max_h(px(145.))
                                    .overflow_y_scroll()
                                    .when(files.is_none(), |row| {
                                        row.child("Loading changed files…")
                                    })
                                    .children(files.iter().flatten().map(|file| {
                                        let (sha, path) = (sha.clone(), file.relative.clone());
                                        control(format!("historical-file-{path}"))
                                            .w_full()
                                            .p_1()
                                            .truncate()
                                            .child(path.clone())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_commit_diff(sha.clone(), path.clone(), cx)
                                            }))
                                    })),
                            ),
                    )
                },
            )
            .child(
                div()
                    .id("commit-history")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(graph.commits.is_empty(), |row| {
                        row.child(div().p_2().child("No commits"))
                    })
                    .children(graph.commits.iter().map(|commit| {
                        let (sha, subject) = (commit.sha.clone(), commit.subject.clone());
                        let refs = commit
                            .refs
                            .iter()
                            .map(|reference| reference.name.as_str())
                            .collect::<Vec<_>>()
                            .join(" · ");
                        control(format!("history-{sha}"))
                            .w_full()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_color(rgb(0x99afc8)).child(
                                        if commit.parents.len() > 1 {
                                            "◈"
                                        } else {
                                            "●"
                                        },
                                    ))
                                    .child(div().truncate().flex_1().child(subject.clone()))
                                    .child(
                                        div()
                                            .text_color(rgb(0xa1a1a1))
                                            .child(commit.short_sha.clone()),
                                    ),
                            )
                            .when(!refs.is_empty(), |row| {
                                row.child(div().text_color(rgb(0x99afc8)).truncate().child(refs))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_commit(sha.clone(), subject.clone(), cx)
                            }))
                    })),
            )
    }
}
