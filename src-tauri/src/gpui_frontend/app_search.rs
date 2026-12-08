use std::{collections::HashSet, time::Duration};

use gpui::{div, point, prelude::*, px, Context, Div, Entity, ScrollHandle, Window};
use serde_json::Value;
use tauri::Manager;

use super::{
    control,
    input::Input,
    navigation::{provider_name, PickSearchResult, SearchNext, SearchPrevious},
    theme::rgb,
    Workspace,
};
use crate::{
    fs::{self, ProjectFile},
    session_store::{self, SessionSearchHit, SessionSearchOptions},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    All,
    Conversations,
    Files,
    Projects,
}

impl Scope {
    const ALL: [Self; 4] = [Self::All, Self::Conversations, Self::Files, Self::Projects];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Conversations => "Conversations",
            Self::Files => "Files",
            Self::Projects => "Projects",
        }
    }

    fn shows(self, group: Group) -> bool {
        matches!(self, Self::All)
            || match group {
                Group::Conversation | Group::Message => self == Self::Conversations,
                Group::File => self == Self::Files,
                Group::Project => self == Self::Projects,
            }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Conversation,
    Message,
    File,
    Project,
}

impl Group {
    fn label(self) -> &'static str {
        match self {
            Self::Conversation => "Conversations",
            Self::Message => "Messages",
            Self::File => "Files",
            Self::Project => "Projects",
        }
    }

    fn limit(self, scope: Scope, quick: bool) -> usize {
        match (self, scope, quick) {
            (Self::File, _, true) => 150,
            (Self::File, Scope::All, _) => 10,
            (Self::Project, Scope::All, _) => 6,
            (_, Scope::All, _) => 8,
            (Self::File, _, _) => 40,
            _ => 24,
        }
    }
}

#[derive(Clone)]
enum Open {
    Session { id: String, cwd: String },
    File(String),
    Project(String),
}

struct ResultRow {
    group: Group,
    title: String,
    subtitle: String,
    open: Open,
}

pub(super) struct SearchView {
    input: Entity<Input>,
    scope: Scope,
    quick: bool,
    query: String,
    revision: u64,
    searching: bool,
    indexing: bool,
    files: Option<Vec<ProjectFile>>,
    hits: Vec<SessionSearchHit>,
    rows: Vec<ResultRow>,
    selected: usize,
    scroll: ScrollHandle,
    error: Option<String>,
}

impl Workspace {
    pub(super) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.nav.search.as_ref().filter(|search| !search.quick) {
            search.input.read(cx).focus_handle().focus(window, cx);
            return;
        }
        self.start_search(false, window, cx);
    }

    pub(super) fn open_file_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_search(true, window, cx);
    }

    fn start_search(&mut self, quick: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.nav.close_overlays();
        let input = cx.new(|cx| Input::new(String::new(), cx));
        cx.observe(&input, |this, input, cx| {
            let query = input.read(cx).text().trim();
            let Some(search) = this
                .nav
                .search
                .as_mut()
                .filter(|search| search.input == input)
            else {
                return;
            };
            if search.query != query {
                search.query = query.to_owned();
                this.refresh_search(cx);
            }
        })
        .detach();
        input.read(cx).focus_handle().focus(window, cx);
        self.nav.search = Some(SearchView {
            input,
            scope: if quick { Scope::Files } else { Scope::All },
            quick,
            query: String::new(),
            revision: 0,
            searching: false,
            indexing: false,
            files: None,
            hits: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            scroll: ScrollHandle::new(),
            error: None,
        });
        self.refresh_search(cx);
    }

    fn refresh_search(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.nav.search.as_mut() else {
            return;
        };
        search.revision = search.revision.wrapping_add(1);
        search.hits.clear();
        search.selected = 0;
        search.scroll.set_offset(point(px(0.), px(0.)));
        search.error = None;
        search.searching = search.scope.shows(Group::Conversation) && !search.query.is_empty();
        if search.searching {
            let input = search.input.clone();
            let revision = search.revision;
            let query = search.query.clone();
            let app = self.backend.clone();
            let executor = cx.background_executor().clone();
            cx.spawn(async move |view, cx| {
                executor.timer(Duration::from_millis(200)).await;
                let is_current =
                    |search: &SearchView| search.input == input && search.revision == revision;
                if !view
                    .update(cx, |this, _| {
                        this.nav.search.as_ref().is_some_and(&is_current)
                    })
                    .unwrap_or(false)
                {
                    return;
                }
                let result = executor
                    .spawn(async move {
                        session_store::session_search(
                            app.state(),
                            SessionSearchOptions {
                                query,
                                cwd: None,
                                include_archived: false,
                            },
                        )
                    })
                    .await;
                let _ = view.update(cx, |this, cx| {
                    let Some(search) = this.nav.search.as_mut().filter(|search| is_current(search))
                    else {
                        return;
                    };
                    search.searching = false;
                    match result {
                        Ok(result) => search.hits = result.hits,
                        Err(error) => search.error = Some(error),
                    }
                    this.collect_search_rows();
                    cx.notify();
                });
            })
            .detach();
        }
        self.load_search_files(cx);
        self.collect_search_rows();
        cx.notify();
    }

    fn load_search_files(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.nav.search.as_mut() else {
            return;
        };
        if !search.scope.shows(Group::File)
            || (!search.quick && search.query.is_empty())
            || search.indexing
            || search.files.is_some()
            || self.project == "~"
        {
            return;
        }
        search.indexing = true;
        let input = search.input.clone();
        let project = self.project.clone();
        let work = cx
            .background_executor()
            .spawn(async move { fs::list_project_files_sync(&project) });
        cx.spawn(async move |view, cx| {
            let files = work.await;
            let _ = view.update(cx, |this, cx| {
                let Some(search) = this
                    .nav
                    .search
                    .as_mut()
                    .filter(|search| search.input == input)
                else {
                    return;
                };
                search.indexing = false;
                search.files = Some(
                    files
                        .map_err(|error| {
                            search.error = Some(error);
                        })
                        .unwrap_or_default(),
                );
                this.collect_search_rows();
                cx.notify();
            });
        })
        .detach();
    }

    fn collect_search_rows(&mut self) {
        let Some(search) = self.nav.search.as_ref() else {
            return;
        };
        if search.query.is_empty() && !search.quick {
            if let Some(search) = self.nav.search.as_mut() {
                search.rows.clear();
            }
            return;
        }
        let scope = search.scope;
        let query = search.query.to_lowercase();
        let mut rows = Vec::new();
        if scope.shows(Group::Conversation) {
            let mut seen = HashSet::new();
            let titles = ranked(&self.sessions, |session| {
                if session.archived {
                    None
                } else {
                    text_rank(&session.title, &query)
                }
            });
            let saved = search
                .hits
                .iter()
                .filter(|hit| hit.kind == "conversation")
                .map(|hit| (&hit.session_id, &hit.cwd, &hit.title, &hit.harness));
            let local = titles
                .into_iter()
                .map(|session| (&session.id, &session.cwd, &session.title, &session.harness));
            rows.extend(
                local
                    .chain(saved)
                    .filter(|(id, ..)| seen.insert(*id))
                    .take(Group::Conversation.limit(scope, search.quick))
                    .map(|(id, cwd, title, harness)| ResultRow {
                        group: Group::Conversation,
                        title: title.clone(),
                        subtitle: format!(
                            "{} · {}",
                            provider_name(harness),
                            self.project_display_name(cwd)
                        ),
                        open: Open::Session {
                            id: id.clone(),
                            cwd: cwd.clone(),
                        },
                    }),
            );
            let running_messages = self
                .turns
                .keys()
                .filter_map(|id| {
                    let session = self.session_cache.get(id)?;
                    let blocks = Value::Array(self.live_turn(id));
                    Some(session_store::block_hits(&blocks, &query).into_iter().map(
                        move |(_, _, preview)| ResultRow {
                            group: Group::Message,
                            title: session.title.clone(),
                            subtitle: preview,
                            open: Open::Session {
                                id: session.id.clone(),
                                cwd: session.cwd.clone(),
                            },
                        },
                    ))
                })
                .flatten();
            let saved_messages =
                search
                    .hits
                    .iter()
                    .filter(|hit| hit.kind == "message")
                    .map(|hit| ResultRow {
                        group: Group::Message,
                        title: hit.title.clone(),
                        subtitle: hit.preview.clone(),
                        open: Open::Session {
                            id: hit.session_id.clone(),
                            cwd: hit.cwd.clone(),
                        },
                    });
            rows.extend(
                running_messages
                    .chain(saved_messages)
                    .take(Group::Message.limit(scope, search.quick)),
            );
        }
        if scope.shows(Group::File) {
            if let Some(files) = &search.files {
                let files = ranked(files, |file| {
                    text_rank(&file.name, &query)
                        .map(|score| score + 80)
                        .or_else(|| text_rank(&file.relative, &query))
                });
                rows.extend(
                    files
                        .into_iter()
                        .take(Group::File.limit(scope, search.quick))
                        .map(|file| ResultRow {
                            group: Group::File,
                            title: file.name.clone(),
                            subtitle: file.relative.clone(),
                            open: Open::File(file.path.clone()),
                        }),
                );
            }
        }
        if scope.shows(Group::Project) {
            let projects = ranked(&self.nav.projects, |path| {
                text_rank(&self.project_display_name(path), &query)
                    .map(|score| score + 80)
                    .or_else(|| text_rank(path, &query))
            });
            rows.extend(
                projects
                    .into_iter()
                    .take(Group::Project.limit(scope, search.quick))
                    .map(|path| ResultRow {
                        group: Group::Project,
                        title: self.project_display_name(path),
                        subtitle: path.clone(),
                        open: Open::Project(path.clone()),
                    }),
            );
        }
        if let Some(search) = self.nav.search.as_mut() {
            search.rows = rows;
            search.selected = search.selected.min(search.rows.len().saturating_sub(1));
        }
    }

    fn move_search_result(&mut self, previous: bool, cx: &mut Context<Self>) {
        let Some(search) = self
            .nav
            .search
            .as_mut()
            .filter(|search| !search.rows.is_empty())
        else {
            return;
        };
        let count = search.rows.len();
        search.selected = (search.selected + if previous { count - 1 } else { 1 }) % count;
        search.scroll.scroll_to_item(search.selected);
        cx.notify();
    }

    fn open_search_result(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(target) = self
            .nav
            .search
            .as_ref()
            .and_then(|search| search.rows.get(index))
            .map(|row| row.open.clone())
        else {
            return;
        };
        self.nav.close_overlays();
        match target {
            Open::Session { id, cwd } if cwd == self.project => self.open_session(id, cx),
            Open::Session { id, cwd } => self.open_project(cwd, Some(id), cx),
            Open::File(path) => self.open_file(path, cx),
            Open::Project(path) => self.open_project(path, None, cx),
        }
        cx.notify();
    }

    pub(super) fn search_view(&self, cx: &mut Context<Self>) -> Div {
        let Some(search) = &self.nav.search else {
            return div();
        };
        let selected = search.selected;
        let loading = search.searching || (search.indexing && search.scope.shows(Group::File));
        let empty = if search.query.is_empty() && !search.quick {
            "Search conversations, messages, files, and projects"
        } else if loading {
            "Searching…"
        } else {
            search.error.as_deref().unwrap_or("No results")
        };
        div()
            .key_context("AppSearch")
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .on_action(
                cx.listener(|this, _: &SearchPrevious, _, cx| this.move_search_result(true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SearchNext, _, cx| this.move_search_result(false, cx)),
            )
            .on_action(cx.listener(move |this, _: &PickSearchResult, _, cx| {
                this.open_search_result(selected, cx)
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .p_2()
                            .rounded_md()
                            .bg(rgb(0x242424))
                            .child(search.input.clone()),
                    )
                    .child(control("close-search").child("Close").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.nav.close_overlays();
                            cx.notify();
                        },
                    ))),
            )
            .when(!search.quick, |view| {
                view.child(div().flex().gap_1().children(Scope::ALL.map(|scope| {
                    control(format!("search-scope-{}", scope.label()))
                        .child(scope.label())
                        .when(search.scope == scope, |button| button.bg(rgb(0x324159)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(search) = this.nav.search.as_mut() {
                                search.scope = scope;
                                search.input.read(cx).focus_handle().focus(window, cx);
                                this.refresh_search(cx);
                            }
                        }))
                })))
            })
            .when(search.rows.is_empty(), |view| {
                view.child(
                    div()
                        .p_2()
                        .text_sm()
                        .text_color(rgb(0xa0a0a0))
                        .child(empty.to_owned()),
                )
            })
            .child(
                div()
                    .id("search-results")
                    .overflow_y_scroll()
                    .track_scroll(&search.scroll)
                    .flex_1()
                    .min_h_0()
                    .children(search.rows.iter().enumerate().map(|(index, row)| {
                        let new_group = !search.quick
                            && (index == 0 || search.rows[index - 1].group != row.group);
                        div()
                            .when(new_group, |item| {
                                item.child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .text_xs()
                                        .text_color(rgb(0xa0a0a0))
                                        .child(row.group.label()),
                                )
                            })
                            .child(
                                control(("search-result", index))
                                    .w_full()
                                    .when(index == selected, |item| item.bg(rgb(0x324159)))
                                    .child(div().truncate().child(row.title.clone()))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_sm()
                                            .text_color(rgb(0xa0a0a0))
                                            .child(row.subtitle.clone()),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_search_result(index, cx)
                                    })),
                            )
                    })),
            )
    }
}

fn ranked<T>(items: &[T], rank: impl Fn(&T) -> Option<i32>) -> Vec<&T> {
    let mut matches: Vec<_> = items
        .iter()
        .filter_map(|item| Some((rank(item)?, item)))
        .collect();
    matches.sort_by(|left, right| right.0.cmp(&left.0));
    matches.into_iter().map(|(_, item)| item).collect()
}

pub(super) fn text_rank(text: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let text = text.to_lowercase();
    if let Some(offset) = text.find(query) {
        return Some(180 - offset.min(60) as i32);
    }
    let mut remaining = text.chars();
    let mut gaps = 0;
    for letter in query.chars() {
        gaps += remaining.position(|candidate| candidate == letter)?;
    }
    Some(60 - gaps.min(60) as i32)
}
