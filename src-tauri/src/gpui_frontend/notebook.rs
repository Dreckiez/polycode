use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use super::theme::rgb;
use gpui::{
    div, prelude::*, px, ClipboardItem, Context, Div, Entity, ExternalPaths, PathPromptOptions,
    PromptLevel, Task, Window,
};
use serde::{Deserialize, Serialize};
use tauri::Manager;

use super::{control, input::Input, rich_text, Workspace};
use crate::{
    fs,
    notes::{self, Note, NoteUpsert},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Card {
    pub(super) id: String,
    pub(super) slug: String,
    pub(super) title: String,
    pub(super) source_cwd: Option<String>,
    pub(super) body: String,
}

#[derive(Default)]
pub(super) struct Notebook {
    loading: bool,
    revision: u64,
    creating: bool,
    records: Vec<Note>,
    pub(super) selected: Option<String>,
    drafts: HashMap<String, Draft>,
    deleting: HashSet<String>,
    importing: HashSet<String>,
    filter: Option<Entity<Input>>,
    menu: Option<String>,
    preview: bool,
}

struct Draft {
    title: Entity<Input>,
    body: Entity<Input>,
    tags: Entity<Input>,
    observed: [u64; 3],
    saved: [u64; 3],
    timer: Option<Task<()>>,
    saving: bool,
}

impl Notebook {
    pub(super) fn has_unsaved_work(&self, cx: &gpui::App) -> bool {
        self.drafts
            .values()
            .any(|draft| draft.saving || draft.version(cx) != draft.saved)
    }
}

impl Draft {
    fn version(&self, cx: &gpui::App) -> [u64; 3] {
        [
            self.title.read(cx).revision(),
            self.body.read(cx).revision(),
            self.tags.read(cx).revision(),
        ]
    }
}

impl Workspace {
    pub(super) fn open_notes(&mut self, cx: &mut Context<Self>) {
        if !self.settings.general().notes_enabled {
            return;
        }
        self.nav.close_overlays();
        self.settings_open = false;
        self.editor_search = None;
        self.current_diff = None;
        self.show_notes = true;
        self.beside = false;
        self.explorer.close_overlay();
        self.ensure_note_filter(cx);
        self.load_notes(cx);
        cx.notify();
    }

    fn ensure_note_filter(&mut self, cx: &mut Context<Self>) {
        if self.notes.filter.is_none() {
            let filter = cx.new(|cx| Input::new(String::new(), cx));
            cx.observe(&filter, |_, _, cx| cx.notify()).detach();
            self.notes.filter = Some(filter);
        }
    }

    fn load_notes(&mut self, cx: &mut Context<Self>) {
        if self.notes.loading {
            return;
        }
        self.notes.loading = true;
        let revision = self.notes.revision;
        self.request(
            |app| Ok(notes::notes_list(app.state())),
            move |this, result, cx| {
                this.notes.loading = false;
                if this.notes.revision != revision {
                    this.load_notes(cx);
                    return;
                }
                match result {
                    Ok(mut records) => {
                        for note in &mut records {
                            if let Some(current) = this.notes.records.iter().find(|current| {
                                current.id == note.id && current.updated_at > note.updated_at
                            }) {
                                *note = current.clone();
                            }
                        }
                        this.notes.records = records;
                        this.invalidate_mention_notes();
                        let selected = this
                            .notes
                            .selected
                            .as_ref()
                            .filter(|id| this.notes.records.iter().any(|note| &note.id == *id))
                            .cloned()
                            .or_else(|| this.notes.records.first().map(|note| note.id.clone()));
                        if let Some(id) = selected {
                            this.select_note(id, cx);
                        }
                    }
                    Err(error) => this.error = Some(error),
                }
            },
            cx,
        );
    }

    fn merge_note(&mut self, note: Note) {
        self.notes.revision = self.notes.revision.wrapping_add(1);
        self.notes.records.retain(|record| record.id != note.id);
        self.notes.records.push(note);
        self.invalidate_mention_notes();
        self.notes.records.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    fn select_note(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.notes.drafts.contains_key(&id) {
            let Some(note) = self.notes.records.iter().find(|note| note.id == id) else {
                return;
            };
            let title = cx.new(|cx| Input::new(note.title.clone(), cx));
            let body = cx.new(|cx| Input::new(note.body.clone(), cx));
            let tags = cx.new(|cx| Input::new(note.tags.join(", "), cx));
            for input in [&title, &body, &tags] {
                let observed = id.clone();
                cx.observe(input, move |this, _, cx| this.note_edited(&observed, cx))
                    .detach();
            }
            self.notes.drafts.insert(
                id.clone(),
                Draft {
                    title,
                    body,
                    tags,
                    observed: [0; 3],
                    saved: [0; 3],
                    timer: None,
                    saving: false,
                },
            );
        }
        self.notes.selected = Some(id);
        self.notes.menu = None;
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn jump_to_note(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.settings.general().notes_enabled {
            return;
        }
        self.open_notes(cx);
        if self.notes.records.iter().any(|note| note.id == id) {
            self.select_note(id, cx);
            return;
        }
        let lookup = id.clone();
        self.request(
            move |app| notes::notes_get(app.state(), lookup),
            move |view, found, cx| {
                if let Some(note) = found {
                    view.merge_note(note);
                    view.select_note(id, cx);
                } else {
                    view.error = Some("This saved note is unavailable".into());
                }
            },
            cx,
        );
    }

    fn new_note(&mut self, cx: &mut Context<Self>) {
        self.create_note(
            "Untitled".into(),
            String::new(),
            None,
            Some(self.project.clone()),
            cx,
        );
    }

    pub(super) fn save_message_as_note(
        &mut self,
        session: &str,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.general().notes_enabled {
            return;
        }
        let Some(record) = self.session_cache.get(session) else {
            return;
        };
        let source = record.cwd.clone();
        let title = record.title.clone();
        self.create_note(title, text, Some(session.into()), Some(source), cx);
    }

    fn create_note(
        &mut self,
        title: String,
        body: String,
        source_session_id: Option<String>,
        source_cwd: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.notes.creating {
            return;
        }
        self.notes.creating = true;
        let update = NoteUpsert {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            body,
            tags: Vec::new(),
            source_session_id,
            source_cwd,
        };
        self.request(
            move |app| Ok(notes::notes_upsert(app.state(), update)),
            |view, result, cx| {
                view.notes.creating = false;
                match result {
                    Ok(note) => {
                        let id = note.id.clone();
                        view.merge_note(note);
                        view.open_notes(cx);
                        if let Some(filter) = view.notes.filter.as_ref() {
                            filter.update(cx, |input, cx| input.clear(cx));
                        }
                        view.select_note(id, cx);
                    }
                    Err(error) => view.error = Some(error),
                }
            },
            cx,
        );
        cx.notify();
    }

    fn note_edited(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(draft) = self.notes.drafts.get_mut(id) else {
            return;
        };
        let version = draft.version(cx);
        if version == draft.observed {
            return;
        }
        draft.observed = version;
        self.queue_note_save(id, cx);
        cx.notify();
    }

    fn queue_note_save(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.notes.deleting.contains(id) {
            return;
        }
        let Some(draft) = self.notes.drafts.get_mut(id) else {
            return;
        };
        let id = id.to_owned();
        let timer = cx.background_executor().timer(Duration::from_millis(450));
        draft.timer = Some(cx.spawn(async move |view, cx| {
            timer.await;
            let _ = view.update(cx, |view, cx| view.save_note_id(&id, cx));
        }));
    }

    pub(super) fn save_note(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.notes.selected.clone() {
            self.save_note_id(&id, cx);
        }
    }

    fn save_note_id(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.notes.deleting.contains(id) {
            return;
        }
        let Some(note) = self.notes.records.iter().find(|note| note.id == id) else {
            return;
        };
        let Some(draft) = self.notes.drafts.get_mut(id) else {
            return;
        };
        let version = draft.version(cx);
        if draft.saving || version == draft.saved {
            return;
        }
        draft.saving = true;
        let update = NoteUpsert {
            id: id.to_owned(),
            title: draft.title.read(cx).text().to_owned(),
            body: draft.body.read(cx).text().to_owned(),
            tags: parse_tags(draft.tags.read(cx).text()),
            source_session_id: note.source_session_id.clone(),
            source_cwd: note.source_cwd.clone(),
        };
        let saved_id = id.to_owned();
        self.request(
            move |app| Ok(notes::notes_upsert(app.state(), update)),
            move |view, result, cx| {
                let mut next = false;
                if let Some(draft) = view.notes.drafts.get_mut(&saved_id) {
                    draft.saving = false;
                    if result.is_ok() {
                        draft.saved = version;
                        next = draft.version(cx) != version;
                    }
                }
                match result {
                    Ok(note) => view.merge_note(note),
                    Err(error) => view.error = Some(error),
                }
                if next {
                    view.queue_note_save(&saved_id, cx);
                }
            },
            cx,
        );
    }

    fn confirm_delete_note(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(note) = self.notes.records.iter().find(|note| note.id == id) else {
            return;
        };
        let question = window.prompt(
            PromptLevel::Warning,
            "Delete this note?",
            Some(&note.title),
            &["Cancel", "Delete note"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(question.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| view.delete_note(id, cx));
            }
        })
        .detach();
    }

    fn delete_note(&mut self, id: String, cx: &mut Context<Self>) {
        if self.notes.importing.contains(&id)
            || self.notes.drafts.get(&id).is_some_and(|draft| draft.saving)
        {
            self.error = Some("Wait for the note to finish saving before deleting it".into());
            cx.notify();
            return;
        }
        if !self.notes.deleting.insert(id.clone()) {
            return;
        }
        if let Some(draft) = self.notes.drafts.get_mut(&id) {
            draft.timer = None;
        }
        let remove = id.clone();
        self.request(
            move |app| Ok(notes::notes_delete(app.clone(), app.state(), remove)),
            move |view, result, cx| {
                view.notes.deleting.remove(&id);
                match result {
                    Ok(()) => {
                        view.notes.revision = view.notes.revision.wrapping_add(1);
                        view.notes.records.retain(|note| note.id != id);
                        view.invalidate_mention_notes();
                        view.notes.drafts.remove(&id);
                        view.notes.menu = None;
                        if view.notes.selected.as_ref() == Some(&id) {
                            view.notes.selected = None;
                            if let Some(next) =
                                view.notes.records.first().map(|note| note.id.clone())
                            {
                                view.select_note(next, cx);
                            }
                        }
                        view.queue_layout_save(cx);
                    }
                    Err(error) => {
                        view.error = Some(error);
                        view.queue_note_save(&id, cx);
                    }
                }
            },
            cx,
        );
        cx.notify();
    }

    fn pick_note_image(&mut self, id: String, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add images to note".into()),
        });
        cx.spawn(async move |view, cx| {
            let Ok(Ok(Some(paths))) = selection.await else {
                return;
            };
            let paths = paths.iter().map(|path| fs::path_to_js(path)).collect();
            let _ = view.update(cx, |view, cx| view.import_note_images(id, paths, cx));
        })
        .detach();
    }

    fn import_note_images(&mut self, id: String, paths: Vec<String>, cx: &mut Context<Self>) {
        if self.notes.deleting.contains(&id)
            || !self.notes.drafts.contains_key(&id)
            || !self.notes.importing.insert(id.clone())
        {
            return;
        }
        let note = id.clone();
        self.request(
            move |app| {
                let results = tauri::async_runtime::block_on(async {
                    let mut results = Vec::new();
                    for path in paths.into_iter().take(20) {
                        results
                            .push(notes::notes_save_image(app.clone(), note.clone(), path).await);
                    }
                    results
                });
                Ok(results)
            },
            move |view, results, cx| {
                view.notes.importing.remove(&id);
                let mut images = Vec::new();
                for result in results {
                    match result {
                        Ok(asset) => {
                            let name = asset.name.replace('[', "").replace(']', "");
                            let path = asset.markdown_path.replace(' ', "%20");
                            images.push(format!("![{name}]({path})"));
                        }
                        Err(error) => view.error = Some(error),
                    }
                }
                if !images.is_empty() {
                    if let Some(body) = view.notes.drafts.get(&id).map(|draft| draft.body.clone()) {
                        let text = format!("\n\n{}\n", images.join("\n\n"));
                        body.update(cx, |body, cx| {
                            body.replace(body.selection(), &text, cx);
                            cx.notify();
                        });
                    }
                }
            },
            cx,
        );
        cx.notify();
    }

    fn add_note_to_session(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.requested_session.clone() else {
            return;
        };
        let Some(note) = self.notes.records.iter().find(|note| note.id == id) else {
            return;
        };
        let Some(draft) = self.notes.drafts.get(id) else {
            return;
        };
        let note = Card {
            id: note.id.clone(),
            slug: note.slug.clone(),
            source_cwd: note.source_cwd.clone(),
            title: draft.title.read(cx).text().to_owned(),
            body: draft.body.read(cx).text().to_owned(),
        };
        self.draft_notes.insert(session, note);
        self.show_notes = false;
        self.beside = false;
        self.notes.menu = None;
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn notes_view(&self, cx: &mut Context<Self>) -> Div {
        let note = self
            .notes
            .selected
            .as_ref()
            .and_then(|id| self.notes.records.iter().find(|note| &note.id == id));
        let heading = if self.beside {
            note.map_or("Note", |note| note.title.as_str())
        } else {
            "Notes"
        };
        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_lg()
                            .child(heading.to_owned()),
                    )
                    .when(self.beside, |header| {
                        header
                            .child(
                                control("expand-note-pane")
                                    .p_1()
                                    .child("Open full Notes")
                                    .on_click(cx.listener(|this, _, _, cx| this.open_notes(cx))),
                            )
                            .child(control("close-note-pane").p_1().child("Close").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.beside = false;
                                    this.queue_layout_save(cx);
                                    cx.notify();
                                }),
                            ))
                    })
                    .when(!self.beside && !self.notes.creating, |header| {
                        header.child(
                            control("new-note")
                                .p_1()
                                .child("New note")
                                .on_click(cx.listener(|this, _, _, cx| this.new_note(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .gap_2()
                    .when(!self.beside, |view| view.child(self.note_rail(cx)))
                    .child(div().min_w_0().min_h_0().flex_1().child(note.map_or_else(
                        || {
                            div().p_2().text_sm().child(if self.notes.loading {
                                "Loading notes…"
                            } else {
                                "Select or create a note"
                            })
                        },
                        |note| self.note_editor(note, cx),
                    ))),
            )
    }

    fn note_rail(&self, cx: &mut Context<Self>) -> Div {
        let needle = self
            .notes
            .filter
            .as_ref()
            .map(|filter| filter.read(cx).text().trim().to_ascii_lowercase())
            .unwrap_or_default();
        div()
            .w(px(250.))
            .max_w(gpui::relative(0.42))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().child("Filter notes"))
            .child(
                div()
                    .border_1()
                    .border_color(rgb(0x373737))
                    .rounded_md()
                    .max_h(px(26.))
                    .overflow_hidden()
                    .px_2()
                    .children(self.notes.filter.iter().cloned()),
            )
            .child(
                div()
                    .id("notes-rail")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(
                        self.notes
                            .records
                            .iter()
                            .filter(|note| matches_note(note, &needle))
                            .map(|note| {
                                let id = note.id.clone();
                                let select = id.clone();
                                let menu_id = id.clone();
                                let beside = id.clone();
                                let selected = self.notes.selected.as_ref() == Some(&id);
                                let snippet = note
                                    .body
                                    .split_whitespace()
                                    .take(18)
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .rounded_md()
                                    .when(selected, |row| row.bg(rgb(0x292929)))
                                    .child(
                                        div()
                                            .flex()
                                            .min_w_0()
                                            .items_end()
                                            .child(
                                                control(format!("note-{id}"))
                                                    .flex_1()
                                                    .min_w_0()
                                                    .p_2()
                                                    .when_some(
                                                        note.source_cwd.as_deref(),
                                                        |row, path| {
                                                            row.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(rgb(0xa1a1a1))
                                                                    .truncate()
                                                                    .text_color(rgb(
                                                                        self.project_accent(path)
                                                                    ))
                                                                    .child(
                                                                        self.project_display_name(
                                                                            path,
                                                                        ),
                                                                    ),
                                                            )
                                                        },
                                                    )
                                                    .child(
                                                        div().truncate().child(note.title.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_xs()
                                                            .text_color(rgb(0xa1a1a1))
                                                            .child(snippet),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.select_note(select.clone(), cx)
                                                        },
                                                    )),
                                            )
                                            .when(self.requested_session.is_some(), |row| {
                                                row.child(
                                                    control(format!("note-menu-{id}"))
                                                        .p_1()
                                                        .aria_label("Note actions")
                                                        .child("⋯")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.notes.menu =
                                                                    if this.notes.menu.as_ref()
                                                                        == Some(&menu_id)
                                                                    {
                                                                        None
                                                                    } else {
                                                                        Some(menu_id.clone())
                                                                    };
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                            }),
                                    )
                                    .when(
                                        self.requested_session.is_some()
                                            && self.notes.menu.as_ref() == Some(&id),
                                        |row| {
                                            row.child(
                                                control("open-note-beside")
                                                    .p_1()
                                                    .text_xs()
                                                    .child("Open beside session")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.select_note(beside.clone(), cx);
                                                            this.artifacts.close();
                                                            this.show_notes = false;
                                                            this.beside = true;
                                                            this.queue_layout_save(cx);
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                        },
                                    )
                            }),
                    ),
            )
    }

    fn note_editor(&self, note: &Note, cx: &mut Context<Self>) -> Div {
        let Some(draft) = self.notes.drafts.get(&note.id) else {
            return div();
        };
        let version = draft.version(cx);
        let import = note.id.clone();
        let drop_id = note.id.clone();
        let remove = note.id.clone();
        let add = note.id.clone();
        let copy = draft.body.clone();
        let deleting = self.notes.deleting.contains(&note.id);
        let importing = self.notes.importing.contains(&note.id);
        let source = note
            .source_session_id
            .as_ref()
            .zip(note.source_cwd.as_ref())
            .map(|(id, cwd)| (id.clone(), cwd.clone()));
        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .rounded_md()
                    .bg(rgb(0x212121))
                    .max_h(px(32.))
                    .overflow_hidden()
                    .px_2()
                    .child(draft.title.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child("Tags")
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .rounded_md()
                            .bg(rgb(0x212121))
                            .max_h(px(26.))
                            .overflow_hidden()
                            .px_2()
                            .child(draft.tags.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .child(
                        control("note-preview")
                            .p_1()
                            .child(if self.notes.preview {
                                "Edit"
                            } else {
                                "Preview"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notes.preview = !this.notes.preview;
                                cx.notify();
                            })),
                    )
                    .when(!self.notes.preview && !importing && !deleting, |toolbar| {
                        toolbar.child(
                            control("note-add-image")
                                .p_1()
                                .child("Add images")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick_note_image(import.clone(), cx)
                                })),
                        )
                    })
                    .when(self.requested_session.is_some(), |toolbar| {
                        toolbar.child(
                            control("note-add-to-chat")
                                .p_1()
                                .child("Add to chat")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.add_note_to_session(&add, cx)
                                })),
                        )
                    })
                    .child(control("copy-note").p_1().child("Copy Markdown").on_click(
                        move |_, _, cx| {
                            let text = copy.read(cx).text().to_owned();
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        },
                    ))
                    .when_some(source, |toolbar, (id, cwd)| {
                        toolbar.child(
                            control("note-source")
                                .p_1()
                                .child("Open source session")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show_notes = false;
                                    this.beside = false;
                                    this.open_project(cwd.clone(), Some(id.clone()), cx);
                                })),
                        )
                    })
                    .when(!deleting, |toolbar| {
                        toolbar.child(control("delete-note").p_1().child("Delete").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.confirm_delete_note(remove.clone(), window, cx)
                            }),
                        ))
                    })
                    .child(div().flex_1())
                    .child(if deleting {
                        "Deleting…"
                    } else if importing {
                        "Adding images…"
                    } else if draft.saving {
                        "Saving…"
                    } else if version != draft.saved {
                        "Unsaved changes"
                    } else {
                        "Saved"
                    }),
            )
            .child(
                div()
                    .id("note-editor-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(0x212121))
                    .when(self.notes.preview, |view| {
                        view.child(rich_text::markdown(
                            &self.rich_text,
                            &format!("note-{}", note.id),
                            draft.body.read(cx).text(),
                            &self.backend,
                        ))
                    })
                    .when(!self.notes.preview, |view| {
                        view.track_scroll(draft.body.read(cx).scroll())
                            .child(draft.body.clone())
                            .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                                let paths = paths
                                    .paths()
                                    .iter()
                                    .map(|path| fs::path_to_js(path))
                                    .collect();
                                this.import_note_images(drop_id.clone(), paths, cx);
                            }))
                    }),
            )
    }

    pub(super) fn note_chip(&self, session: &str, cx: &mut Context<Self>) -> Option<Div> {
        let note = self.draft_notes.get(session)?;
        let id = note.id.clone();
        let session = session.to_owned();
        Some(
            div()
                .flex()
                .items_center()
                .gap_1()
                .rounded_md()
                .border_1()
                .border_color(rgb(0x373737))
                .px_1()
                .child(
                    control("open-note-card")
                        .p_1()
                        .text_xs()
                        .child(note.title.clone())
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.jump_to_note(id.clone(), cx)),
                        ),
                )
                .child(
                    control("remove-note-card")
                        .p_1()
                        .text_xs()
                        .aria_label("Remove note from message")
                        .child("×")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.draft_notes.remove(&session);
                            this.queue_layout_save(cx);
                            cx.notify();
                        })),
                ),
        )
    }
}

fn parse_tags(value: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    value
        .split([',', '\n'])
        .map(|tag| tag.trim().trim_start_matches('#').to_ascii_lowercase())
        .filter(|tag| !tag.is_empty() && seen.insert(tag.clone()))
        .take(20)
        .collect()
}

fn matches_note(note: &Note, needle: &str) -> bool {
    needle.is_empty()
        || [
            note.title.as_str(),
            note.slug.as_str(),
            note.body.as_str(),
            note.source_cwd.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .any(|field| field.to_ascii_lowercase().contains(needle))
        || note
            .tags
            .iter()
            .any(|tag| tag.contains(needle.trim_start_matches('#')))
}
