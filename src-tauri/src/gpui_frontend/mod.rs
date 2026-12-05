mod backend;
mod codex;
mod conversation;
mod files;
mod input;
mod terminal;
mod updates;

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, rgb, size, App, Application, Bounds, Context, Div, ElementId, Entity,
    PathPromptOptions, Stateful, TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use tauri::{AppHandle, Manager};

use crate::{
    notes::{self, Note, NoteUpsert},
    session_store::{self, SessionRecord, SessionSummary},
};
use input::Input;
use terminal::Terminal;

pub(crate) fn run() -> Result<(), String> {
    let platform = gpui_windows::WindowsPlatform::new(false).map_err(|error| error.to_string())?;
    let backend = backend::Backend::start()?;
    let host = backend.app.clone();
    Application::with_platform(Rc::new(platform)).run(move |cx: &mut App| {
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1280.), px(800.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("PolyCode".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(800.), px(520.))),
                ..Default::default()
            },
            move |_, cx| cx.new(|cx| Workspace::new(host, cx)),
        );
        if let Err(error) = result {
            eprintln!("Could not open the PolyCode window: {error}");
            cx.quit();
        }
        cx.activate(true);
    });
    drop(backend);
    Ok(())
}

struct Workspace {
    backend: AppHandle,
    project: String,
    sessions: Vec<SessionSummary>,
    session: Option<SessionRecord>,
    requested_session: Option<String>,
    composer: Entity<Input>,
    active_turn: Option<conversation::ActiveTurn>,
    saving_session: bool,
    notes: Vec<Note>,
    selected_note: Option<String>,
    note_drafts: HashMap<String, NoteDraft>,
    note_menu: Option<String>,
    show_notes: bool,
    beside: bool,
    files: files::Files,
    terminal: Option<Entity<Terminal>>,
    terminal_open: bool,
    updates: Vec<String>,
    error: Option<String>,
}

struct NoteDraft {
    title: Entity<Input>,
    body: Entity<Input>,
}

impl Workspace {
    fn new(backend: AppHandle, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            backend,
            project: crate::default_cwd(),
            sessions: Vec::new(),
            session: None,
            requested_session: None,
            composer: cx.new(|cx| Input::new(String::new(), cx)),
            active_turn: None,
            saving_session: false,
            notes: Vec::new(),
            selected_note: None,
            note_drafts: HashMap::new(),
            note_menu: None,
            show_notes: false,
            beside: false,
            files: files::Files::default(),
            terminal: None,
            terminal_open: false,
            updates: Vec::new(),
            error: None,
        };
        let fallback = this.project.clone();
        this.request(
            move |app| {
                let snapshot = session_store::workspace_get_snapshot(app.state())?;
                let project = snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot["projectCwd"].as_str())
                    .filter(|project| *project != "~" && !project.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or(fallback);
                let selected = snapshot.as_ref().and_then(|snapshot| {
                    let active_tab = snapshot["activeTabId"].as_str()?;
                    snapshot["tabs"]
                        .as_array()?
                        .iter()
                        .find(|tab| tab["id"].as_str() == Some(active_tab))?["focusedId"]
                        .as_str()
                        .map(str::to_owned)
                });
                Ok((project, selected))
            },
            |this, (project, selected), cx| this.open_project(project, selected, cx),
            cx,
        );
        updates::check(cx);
        this
    }

    fn request<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(AppHandle) -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let app = self.backend.clone();
        let result = cx.background_executor().spawn(async move { work(app) });
        cx.spawn(async move |this, cx| {
            let result = result.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(value) => apply(this, value, cx),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_project(&mut self, cx: &mut Context<Self>) {
        if self.active_turn.is_some() || self.saving_session {
            return;
        }
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = selection.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            this.open_project(crate::fs::path_to_js(path), None, cx);
                        }
                    }
                    Ok(Err(error)) => this.error = Some(error.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_project(&mut self, project: String, selected: Option<String>, cx: &mut Context<Self>) {
        if self.active_turn.is_some() || self.saving_session {
            return;
        }
        if self.project != project {
            self.terminal = None;
            self.terminal_open = false;
            self.files = files::Files::default();
        }
        self.project = project.clone();
        self.session = None;
        self.requested_session = None;
        self.sessions.clear();
        self.request(
            move |app| {
                let sessions =
                    session_store::session_list_by_project(app.state(), project.clone())?;
                Ok((project, sessions))
            },
            |this, (project, sessions), cx| {
                if this.project != project {
                    return;
                }
                this.sessions = sessions
                    .into_iter()
                    .filter(|session| !session.archived)
                    .collect();
                let selected = selected
                    .filter(|id| this.sessions.iter().any(|session| &session.id == id))
                    .or_else(|| this.sessions.first().map(|session| session.id.clone()));
                if let Some(selected) = selected {
                    this.open_session(selected, cx);
                }
            },
            cx,
        );
        cx.notify();
    }

    fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_open = !self.terminal_open;
        if self.terminal_open {
            let terminal = self.terminal.get_or_insert_with(|| {
                cx.new(|cx| Terminal::new(self.backend.clone(), self.project.clone(), cx))
            });
            terminal.read(cx).focus().focus(window, cx);
        }
        cx.notify();
    }

    fn open_session(&mut self, id: String, cx: &mut Context<Self>) {
        if self.active_turn.is_some() || self.saving_session {
            return;
        }
        self.requested_session = Some(id.clone());
        self.session = None;
        self.show_notes = false;
        self.files.close();
        self.composer.update(cx, |input, cx| input.clear(cx));
        self.request(
            move |app| {
                let session = session_store::session_get(app.state(), id.clone())?;
                Ok((id, session))
            },
            |this, (id, session), _| {
                if this.requested_session.as_ref() == Some(&id) {
                    this.session = session;
                }
            },
            cx,
        );
    }

    fn open_notes(&mut self, cx: &mut Context<Self>) {
        self.files.close();
        self.show_notes = true;
        self.beside = false;
        self.request(
            |app| notes::notes_list(app.state()),
            |this, notes, _| this.notes = notes,
            cx,
        );
        cx.notify();
    }

    fn select_note(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(note) = self.notes.iter().find(|note| note.id == id) else {
            return;
        };
        self.note_drafts
            .entry(id.clone())
            .or_insert_with(|| NoteDraft {
                title: cx.new(|cx| Input::new(note.title.clone(), cx)),
                body: cx.new(|cx| Input::new(note.body.clone(), cx)),
            });
        self.selected_note = Some(id);
        self.note_menu = None;
        cx.notify();
    }

    fn new_note(&mut self, cx: &mut Context<Self>) {
        let update = NoteUpsert {
            id: uuid::Uuid::new_v4().to_string(),
            title: "Untitled".into(),
            body: String::new(),
            tags: Vec::new(),
            source_session_id: None,
            source_cwd: Some(self.project.clone()),
        };
        self.request(
            move |app| notes::notes_upsert(app.state(), update),
            |this, note, cx| {
                let id = note.id.clone();
                this.notes.insert(0, note);
                this.select_note(id, cx);
            },
            cx,
        );
    }

    fn save_note(&mut self, cx: &mut Context<Self>) {
        let Some(id) = &self.selected_note else {
            return;
        };
        let Some(note) = self.notes.iter().find(|note| &note.id == id) else {
            return;
        };
        let Some(draft) = self.note_drafts.get(id) else {
            return;
        };
        let update = NoteUpsert {
            id: id.clone(),
            title: draft.title.read(cx).text().to_owned(),
            body: draft.body.read(cx).text().to_owned(),
            tags: note.tags.clone(),
            source_session_id: note.source_session_id.clone(),
            source_cwd: note.source_cwd.clone(),
        };
        self.request(
            move |app| notes::notes_upsert(app.state(), update),
            |this, note, _| {
                if let Some(row) = this.notes.iter_mut().find(|row| row.id == note.id) {
                    *row = note;
                }
            },
            cx,
        );
    }

    fn notes_view(&self, cx: &mut Context<Self>) -> Div {
        let active = self
            .selected_note
            .as_ref()
            .and_then(|id| self.notes.iter().find(|note| note.id == *id));
        let draft = active.and_then(|note| self.note_drafts.get(&note.id));
        let rows = self.notes.iter().map(|note| {
            let id = note.id.clone();
            let select = id.clone();
            let menu = id.clone();
            let beside = id.clone();
            let title = note.title.clone();
            let preview = note
                .body
                .split_whitespace()
                .take(14)
                .collect::<Vec<_>>()
                .join(" ");
            let selected = active.is_some_and(|active| active.id == id);
            div()
                .rounded_md()
                .when(selected, |row| row.bg(rgb(0x292929)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(
                            control(format!("note-{id}"))
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().child(title))
                                .child(
                                    div()
                                        .truncate()
                                        .text_sm()
                                        .text_color(rgb(0x9b9b9b))
                                        .child(preview),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_note(select.clone(), cx)
                                })),
                        )
                        .when(self.session.is_some(), |row| {
                            row.child(control(format!("note-menu-{id}")).child("⋯").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.note_menu = if this.note_menu.as_ref() == Some(&menu) {
                                        None
                                    } else {
                                        Some(menu.clone())
                                    };
                                    cx.notify();
                                }),
                            ))
                        }),
                )
                .when(
                    self.session.is_some() && self.note_menu.as_ref() == Some(&id),
                    |row| {
                        row.child(
                            control(format!("open-beside-{id}"))
                                .child("Open beside session")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_note(beside.clone(), cx);
                                    this.show_notes = false;
                                    this.beside = true;
                                    cx.notify();
                                })),
                        )
                    },
                )
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .p_4()
            .gap_3()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_lg().child("Notes"))
                    .when(self.show_notes, |header| {
                        header.child(
                            control("new-note")
                                .child("New note")
                                .on_click(cx.listener(|this, _, _, cx| this.new_note(cx))),
                        )
                    })
                    .when(self.beside, |header| {
                        header.child(control("close-note-pane").child("Close").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.beside = false;
                                cx.notify();
                            }),
                        ))
                    }),
            )
            .child(
                div()
                    .id("note-list")
                    .overflow_y_scroll()
                    .max_h(px(210.))
                    .children(rows),
            )
            .when_some(draft, |pane, draft| {
                pane.child(
                    div()
                        .w_full()
                        .p_2()
                        .bg(rgb(0x212121))
                        .child(draft.title.clone()),
                )
                .child(
                    div()
                        .id("note-body")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_2()
                        .bg(rgb(0x212121))
                        .child(draft.body.clone()),
                )
                .child(
                    control("save-note")
                        .child("Save note")
                        .on_click(cx.listener(|this, _, _, cx| this.save_note(cx))),
                )
            })
    }

    fn transcript(&self, cx: &mut Context<Self>) -> Div {
        let Some(session) = &self.session else {
            return div()
                .p_5()
                .text_color(rgb(0xa0a0a0))
                .child("Select a session");
        };
        let rows = session
            .blocks
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| {
                let text = block["text"].as_str().filter(|text| !text.is_empty())?;
                let role = match block["role"].as_str() {
                    Some("user") => "You",
                    Some("assistant") => "Assistant",
                    Some("tool") => "Tool",
                    _ => "Session",
                };
                Some(message_row(role, text.to_owned()))
            });
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .p_4()
            .gap_3()
            .child(div().text_lg().truncate().child(session.title.clone()))
            .child(
                div()
                    .id("transcript")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(rows)
                    .children(self.live_turn()),
            )
            .child(self.composer_view(cx))
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let path = PathBuf::from(&self.project);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.project.clone());
        let sessions = self.sessions.iter().map(|session| {
            let id = session.id.clone();
            control(format!("session-{id}"))
                .w_full()
                .when(self.requested_session.as_ref() == Some(&id), |row| {
                    row.bg(rgb(0x333333))
                })
                .child(div().truncate().child(session.title.clone()))
                .on_click(cx.listener(move |this, _, _, cx| this.open_session(id.clone(), cx)))
        });
        div()
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "j" && event.keystroke.modifiers.control {
                    this.toggle_terminal(window, cx);
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .bg(rgb(0x171717))
            .text_color(rgb(0xe4e4e4))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .child(
                        control("open-project")
                            .child("Open project")
                            .on_click(cx.listener(|this, _, _, cx| this.choose_project(cx))),
                    )
                    .child(div().flex_1().truncate().child(name))
                    .child(
                        control("files-toggle")
                            .child("Files")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_files(cx))),
                    )
                    .child(control("terminal-toggle").child("Terminal").on_click(
                        cx.listener(|this, _, window, cx| this.toggle_terminal(window, cx)),
                    ))
                    .child(
                        control("notes")
                            .child("Notes")
                            .on_click(cx.listener(|this, _, _, cx| this.open_notes(cx))),
                    ),
            )
            .when_some(self.error.clone(), |window, error| {
                window.child(div().px_4().py_2().bg(rgb(0x4c292a)).child(error))
            })
            .when(!self.updates.is_empty(), |window| {
                window.child(
                    div()
                        .px_4()
                        .py_1()
                        .bg(rgb(0x252f3b))
                        .flex()
                        .items_center()
                        .child(div().flex_1().children(self.updates.iter().cloned()))
                        .child(control("dismiss-cli-updates").child("Dismiss").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.updates.clear();
                                cx.notify();
                            }),
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("sessions")
                            .w(px(235.))
                            .flex_shrink_0()
                            .overflow_y_scroll()
                            .border_r_1()
                            .border_color(rgb(0x303030))
                            .p_2()
                            .child(
                                control("new-session")
                                    .child("New Codex session")
                                    .on_click(cx.listener(|this, _, _, cx| this.new_session(cx))),
                            )
                            .children(sessions),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .child(if self.files.visible {
                                self.files_view(cx)
                            } else if self.show_notes {
                                self.notes_view(cx)
                            } else {
                                self.transcript(cx)
                            }),
                    )
                    .when(self.beside && !self.show_notes, |body| {
                        body.child(
                            div()
                                .w(px(340.))
                                .flex_shrink_0()
                                .border_l_1()
                                .border_color(rgb(0x303030))
                                .child(self.notes_view(cx)),
                        )
                    }),
            )
            .when_some(
                self.terminal.as_ref().filter(|_| self.terminal_open),
                |body, terminal| {
                    body.child(
                        div()
                            .h(px(230.))
                            .w_full()
                            .border_t_1()
                            .border_color(rgb(0x303030))
                            .child(terminal.clone()),
                    )
                },
            )
    }
}

fn message_row(role: &str, text: String) -> Div {
    div()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(rgb(0x313131))
        .child(
            div()
                .text_sm()
                .text_color(rgb(0xb0b0b0))
                .child(role.to_owned()),
        )
        .child(div().pt_1().child(text))
}

fn control(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_2()
        .rounded_md()
        .cursor_pointer()
        .hover(|row| row.bg(rgb(0x292929)))
}
