use gpui::{div, prelude::*, Context, Div, Entity, Render, Window};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, collections::HashMap};

use super::{control, preferences::project_key, Input, Navigation, SessionSummary, Workspace};
use crate::gpui_frontend::{input::Submit, theme::rgb};

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Folder {
    id: String,
    name: String,
    session_ids: Vec<String>,
    #[serde(default)]
    collapsed: bool,
    #[serde(default)]
    color_index: usize,
}

pub(super) struct Editor {
    project: String,
    folder: Option<String>,
    session: Option<String>,
    name: Entity<Input>,
}

#[derive(Clone)]
pub(in crate::gpui_frontend) struct SessionDrag {
    pub(in crate::gpui_frontend) project: String,
    pub(in crate::gpui_frontend) session: String,
    title: String,
}

#[derive(Clone)]
struct FolderDrag {
    id: String,
    name: String,
}

const COLORS: [(u32, &str); 6] = [
    (0xb6b6b6, "Default"),
    (0x93c5fd, "Blue"),
    (0xfca5a5, "Red"),
    (0x86efac, "Green"),
    (0xfde68a, "Yellow"),
    (0xd8b4fe, "Purple"),
];

const SESSION_PAGE_SIZE: usize = 40;

impl SessionDrag {
    pub(super) fn new(session: &SessionSummary) -> Self {
        Self {
            project: project_key(&session.cwd),
            session: session.id.clone(),
            title: session.title.clone(),
        }
    }
}

impl Render for SessionDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_2()
            .rounded_md()
            .bg(rgb(0x303030))
            .text_color(rgb(0xebebeb))
            .child(self.title.clone())
    }
}

impl Render for FolderDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_2()
            .rounded_md()
            .bg(rgb(0x303030))
            .text_color(rgb(0xebebeb))
            .child(self.name.clone())
    }
}

impl Navigation {
    pub(super) fn close_folder_controls(&mut self) -> bool {
        let editor = self.folder_editor.take().is_some();
        let menu = self.folder_menu.take().is_some();
        editor || menu
    }

    pub(super) fn prune_session_folder(&mut self, id: &str) {
        for folder in self.session_folders.values_mut().flatten() {
            folder.session_ids.retain(|session| session != id);
        }
    }
}

impl Workspace {
    fn folders(&self) -> &[Folder] {
        self.nav
            .session_folders
            .get(&project_key(&self.project))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn folders_for_edit(&mut self) -> &mut Vec<Folder> {
        self.nav
            .session_folders
            .entry(project_key(&self.project))
            .or_default()
    }

    fn edit_folder(
        &mut self,
        id: Option<String>,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial = id
            .as_ref()
            .and_then(|id| self.folders().iter().find(|folder| folder.id == *id))
            .map(|folder| folder.name.clone())
            .unwrap_or_default();
        let len = initial.len();
        let name = cx.new(|cx| Input::new(initial, cx));
        name.update(cx, |input, cx| {
            input.enable_submit();
            input.select(0..len, cx);
        });
        cx.subscribe(&name, |this, _, _: &Submit, cx| this.save_folder(cx))
            .detach();
        name.read(cx).focus_handle().focus(window, cx);
        self.nav.folder_editor = Some(Editor {
            project: project_key(&self.project),
            folder: id,
            session,
            name,
        });
        self.nav.session_menu = None;
        cx.notify();
    }

    fn save_folder(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.nav.folder_editor.as_ref() else {
            return;
        };
        let name = editor
            .name
            .read(cx)
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(64)
            .collect::<String>();
        if name.is_empty() || editor.project != project_key(&self.project) {
            return;
        }
        let Some(editor) = self.nav.folder_editor.take() else {
            return;
        };
        let id = editor
            .folder
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let folders = self.folders_for_edit();
        if let Some(folder) = folders.iter_mut().find(|folder| folder.id == id) {
            folder.name = name;
        } else {
            folders.push(Folder {
                id: id.clone(),
                name,
                session_ids: Vec::new(),
                collapsed: false,
                color_index: 0,
            });
        }
        self.nav.folder_menu = None;
        if let Some(session) = editor.session {
            self.move_session_folder(&session, Some(&id), cx);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn move_session_folder(&mut self, session: &str, target: Option<&str>, cx: &mut Context<Self>) {
        if !self.sessions.iter().any(|row| row.id == session) {
            return;
        }
        let folders = self.folders_for_edit();
        if target.is_some_and(|id| folders.iter().all(|folder| folder.id != id)) {
            return;
        }
        for folder in folders {
            folder.session_ids.retain(|id| id != session);
            if target == Some(folder.id.as_str()) {
                folder.session_ids.push(session.to_owned());
                folder.collapsed = false;
            }
        }
        self.nav.session_menu = None;
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn folder_toolbar(&self, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .pb_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .justify_between()
                    .child(
                        control("new-session-folder")
                            .p_1()
                            .text_xs()
                            .child("New folder")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_folder(None, None, window, cx)
                            })),
                    )
                    .child(
                        control("toggle-session-query")
                            .p_1()
                            .text_xs()
                            .child(if self.nav.session_filter.is_some() {
                                "Close search"
                            } else {
                                "Search"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.nav.session_filter.take().is_none() {
                                    let filter = cx.new(|cx| Input::new(String::new(), cx));
                                    cx.observe(&filter, |this, _, cx| {
                                        this.reset_session_page();
                                        cx.notify();
                                    })
                                    .detach();
                                    filter.read(cx).focus_handle().focus(window, cx);
                                    this.nav.session_filter = Some(filter);
                                }
                                this.reset_session_page();
                                cx.notify();
                            })),
                    )
                    .child(
                        control("toggle-session-filters")
                            .p_1()
                            .text_xs()
                            .child("Filters")
                            .when(self.settings.general().session_filters.active(), |button| {
                                button.bg(rgb(0x324159))
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.nav.session_filters_open = !this.nav.session_filters_open;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.nav.session_filters_open, |toolbar| {
                toolbar.child(self.session_filters_view(cx))
            })
            .when_some(self.nav.session_filter.clone(), |toolbar, filter| {
                toolbar.child(div().bg(rgb(0x212121)).px_2().rounded_md().child(filter))
            })
            .when_some(self.nav.folder_editor.as_ref(), |toolbar, editor| {
                toolbar.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .bg(rgb(0x212121))
                                .child(editor.name.clone()),
                        )
                        .child(
                            control("save-folder-name")
                                .p_1()
                                .child("Save")
                                .on_click(cx.listener(|this, _, _, cx| this.save_folder(cx))),
                        )
                        .child(
                            control("cancel-folder-name")
                                .p_1()
                                .child("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.nav.close_folder_controls();
                                    cx.notify();
                                })),
                        ),
                )
            })
    }

    pub(super) fn session_folders_view(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let filter = self
            .nav
            .session_filter
            .as_ref()
            .map(|input| input.read(cx).text().trim().to_lowercase())
            .unwrap_or_default();
        let filters = &self.settings.general().session_filters;
        let since = filters.from_timestamp();
        let active_rows: Vec<_> = self
            .turns
            .values()
            .map(|turn| &turn.session)
            .filter(|session| {
                session.cwd == self.project && !self.sessions.iter().any(|row| row.id == session.id)
            })
            .map(|session| SessionSummary {
                id: session.id.clone(),
                cwd: session.cwd.clone(),
                title: session.title.clone(),
                model: session.model.clone(),
                harness: session.harness.clone(),
                runtime_mode: session.runtime_mode.clone(),
                provider_session_id: session.provider_session_id.clone(),
                branch: session.branch.clone(),
                repo: None,
                additions: 0,
                deletions: 0,
                created_at: 0,
                updated_at: crate::session_store::now_millis(),
                archived: false,
                pinned: false,
                linked_work_item: session.linked_work_item.clone(),
            })
            .collect();
        let mut sessions: Vec<_> = self
            .sessions
            .iter()
            .chain(&active_rows)
            .filter(|row| filters.includes(self, row, since))
            .filter(|row| {
                filter.is_empty()
                    || [
                        Some(row.title.as_str()),
                        Some(row.harness.as_str()),
                        Some(row.model.as_str()),
                        row.repo.as_deref(),
                        row.branch.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|field| {
                        crate::gpui_frontend::app_search::text_rank(field, &filter).is_some()
                    })
            })
            .collect();
        sessions.sort_by_key(|&row| (!row.pinned, Reverse(row.updated_at), row.id.as_str()));
        let active_index = sessions
            .iter()
            .position(|row| self.requested_session.as_deref() == Some(row.id.as_str()));
        let limit = (self.nav.session_page * SESSION_PAGE_SIZE)
            .max(active_index.map_or(0, |index| index + 1));
        let more = sessions.len() > limit;
        sessions.truncate(limit);
        let folders = self.folders();
        let owners: HashMap<_, _> = folders
            .iter()
            .flat_map(|folder| {
                folder
                    .session_ids
                    .iter()
                    .map(|id| (id.as_str(), folder.id.as_str()))
            })
            .collect();
        let mut grouped: HashMap<&str, Vec<_>> = HashMap::new();
        let mut ungrouped = Vec::new();
        for row in sessions {
            if let Some(folder) = owners.get(row.id.as_str()) {
                grouped.entry(folder).or_default().push(row);
            } else {
                ungrouped.push(row);
            }
        }
        let mut sections = Vec::new();
        let narrowing = !filter.is_empty() || filters.active();
        for folder in folders {
            let children = grouped.remove(folder.id.as_str()).unwrap_or_default();
            if !children.is_empty() || !narrowing {
                sections.push(self.session_folder_view(folder, &children, narrowing, cx));
            }
        }
        sections.extend(
            ungrouped
                .into_iter()
                .map(|row| self.sidebar_session(row, cx)),
        );
        if more {
            sections.push(
                div().child(
                    control("show-more-sessions")
                        .w_full()
                        .p_1()
                        .text_xs()
                        .child("Show more sessions")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.nav.session_page = limit.div_ceil(SESSION_PAGE_SIZE) + 1;
                            cx.notify();
                        })),
                ),
            );
        }
        if sections.is_empty() && narrowing {
            sections.push(
                div()
                    .px_2()
                    .py_1()
                    .text_sm()
                    .text_color(rgb(0xa1a1a1))
                    .child("No matching sessions"),
            );
        }
        sections
    }

    fn session_folder_view(
        &self,
        folder: &Folder,
        members: &[&SessionSummary],
        filtering: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = folder.id.clone();
        let toggle = id.clone();
        let menu = id.clone();
        let drop_target = id.clone();
        let reorder_target = id.clone();
        let color = COLORS.get(folder.color_index).unwrap_or(&COLORS[0]).0;
        let collapsed = folder.collapsed && !filtering;
        let header = div()
            .id(format!("session-folder-{id}"))
            .flex()
            .items_center()
            .gap_1()
            .drag_over::<SessionDrag>(|style, _, _, _| style.bg(rgb(0x324159)))
            .drag_over::<FolderDrag>(|style, _, _, _| style.bg(rgb(0x324159)))
            .on_drop(cx.listener(move |this, drag: &SessionDrag, _, cx| {
                if project_key(&this.project) == drag.project {
                    this.move_session_folder(&drag.session, Some(&drop_target), cx);
                }
            }))
            .on_drop(cx.listener(move |this, drag: &FolderDrag, _, cx| {
                this.reorder_folder(&drag.id, &reorder_target, cx);
            }))
            .child(
                control(format!("toggle-folder-{id}"))
                    .p_1()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(color))
                    .child(format!(
                        "{} {} ({})",
                        if collapsed { "▸" } else { "▾" },
                        folder.name,
                        members.len()
                    ))
                    .on_drag(
                        FolderDrag {
                            id: id.clone(),
                            name: folder.name.clone(),
                        },
                        |drag, _, _, cx| cx.new(|_| drag.clone()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(folder) = this
                            .folders_for_edit()
                            .iter_mut()
                            .find(|folder| folder.id == toggle)
                        {
                            folder.collapsed = !folder.collapsed;
                            this.queue_layout_save(cx);
                            cx.notify();
                        }
                    })),
            )
            .child(
                control(format!("folder-menu-{id}"))
                    .p_1()
                    .aria_label("Folder options")
                    .child("⋯")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.nav.folder_menu = (this.nav.folder_menu.as_deref()
                            != Some(menu.as_str()))
                        .then(|| menu.clone());
                        cx.notify();
                    })),
            );
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(header)
            .when(
                self.nav.folder_menu.as_deref() == Some(id.as_str()),
                |group| group.child(self.folder_menu_view(&id, cx)),
            )
            .when(!collapsed, |group| {
                group.child(
                    div()
                        .pl_2()
                        .children(members.iter().map(|row| self.sidebar_session(row, cx))),
                )
            })
    }

    fn reorder_folder(&mut self, from: &str, to: &str, cx: &mut Context<Self>) {
        if from == to {
            return;
        }
        let folders = self.folders_for_edit();
        let Some(source) = folders.iter().position(|folder| folder.id == from) else {
            return;
        };
        let Some(target) = folders.iter().position(|folder| folder.id == to) else {
            return;
        };
        let moved = folders.remove(source);
        folders.insert(target, moved);
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn folder_menu_view(&self, id: &str, cx: &Context<Self>) -> Div {
        let rename = id.to_owned();
        let remove = id.to_owned();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_1()
            .bg(rgb(0x232323))
            .rounded_md()
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        control("rename-folder")
                            .p_1()
                            .child("Rename")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_folder(Some(rename.clone()), None, window, cx)
                            })),
                    )
                    .child(control("ungroup-sessions").p_1().child("Ungroup").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.folders_for_edit().retain(|folder| folder.id != remove);
                            this.nav.folder_menu = None;
                            this.queue_layout_save(cx);
                            cx.notify();
                        }),
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .children(
                        COLORS
                            .into_iter()
                            .enumerate()
                            .map(|(index, (color, label))| {
                                let id = id.to_owned();
                                control(format!("session-folder-color-{index}"))
                                    .p_1()
                                    .text_color(rgb(color))
                                    .child("●")
                                    .aria_label(format!("{label} folder color"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(folder) = this
                                            .folders_for_edit()
                                            .iter_mut()
                                            .find(|folder| folder.id == id)
                                        {
                                            folder.color_index = index;
                                            this.queue_layout_save(cx);
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
            )
    }

    pub(super) fn session_folder_choices(&self, id: &str, cx: &Context<Self>) -> Div {
        let new = id.to_owned();
        let remove = new.clone();
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                control(format!("new-folder-for-{id}"))
                    .p_1()
                    .child("New folder…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_folder(None, Some(new.clone()), window, cx)
                    })),
            )
            .children(
                self.folders()
                    .iter()
                    .filter(|folder| !folder.session_ids.iter().any(|member| member == id))
                    .map(|folder| {
                        let id = id.to_owned();
                        let target = folder.id.clone();
                        control(format!("move-{id}-{target}"))
                            .p_1()
                            .child(format!("Move to {}", folder.name))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_session_folder(&id, Some(&target), cx)
                            }))
                    }),
            )
            .when(
                self.folders()
                    .iter()
                    .any(|folder| folder.session_ids.iter().any(|id| id == &remove)),
                |menu| {
                    menu.child(
                        control(format!("ungroup-{remove}"))
                            .p_1()
                            .child("Remove from folder")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_session_folder(&remove, None, cx)
                            })),
                    )
                },
            )
    }
}
