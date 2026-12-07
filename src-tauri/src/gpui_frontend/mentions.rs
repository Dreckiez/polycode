use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use gpui::{div, prelude::*, px, Context, Div, Entity, ScrollHandle, Window};
use tauri::Manager;

use super::{
    app_search::text_rank,
    control,
    input::Input,
    navigation::{MentionNext, MentionPrevious, PickMention},
    theme::rgb,
    Workspace,
};
use crate::fs::{self, ProjectFile};

const MAX_QUERY: usize = 120;

#[derive(Clone, PartialEq, Eq)]
struct Token {
    range: Range<usize>,
    query: String,
}

#[derive(Clone)]
struct Entry {
    label: String,
    name: String,
    detail: String,
    note: bool,
}

#[derive(Default)]
pub(super) struct Index {
    entries: Vec<Entry>,
    aliases: HashMap<String, String>,
}

impl Index {
    fn from_files(files: Vec<ProjectFile>) -> Self {
        let mut counts = HashMap::new();
        let mut dirs = BTreeSet::new();
        for file in &files {
            if safe_path(&file.relative) {
                *counts.entry(file.name.as_str()).or_insert(0) += 1;
                for (offset, _) in file.relative.match_indices('/') {
                    dirs.insert(&file.relative[..offset]);
                }
            }
        }
        let mut index = Self::default();
        let mut missing = Vec::new();
        for (name, path, folder) in files
            .iter()
            .map(|file| (file.name.as_str(), file.relative.as_str(), false))
            .chain(
                dirs.into_iter()
                    .map(|path| (path.rsplit('/').next().unwrap_or(path), path, true)),
            )
            .filter(|(_, path, _)| safe_path(path))
        {
            let short = !folder
                && counts.get(name) == Some(&1)
                && safe_label(name)
                && index.claim(name, path);
            let full = safe_label(path) && index.claim(path, path);
            if short || full {
                index.add_entry(if short { name } else { path }, name, path, folder);
            } else {
                missing.push((name, path, folder));
            }
        }
        for (name, path, folder) in missing {
            let base = path.split_whitespace().collect::<Vec<_>>().join("-");
            if !safe_label(&base) {
                continue;
            }
            let label = (2..1000)
                .map(|suffix| format!("{base}~{suffix}"))
                .find(|label| !index.aliases.contains_key(label));
            let label = if index.aliases.contains_key(&base) {
                label.unwrap_or_default()
            } else {
                base
            };
            if safe_label(&label) && index.claim(&label, path) {
                index.add_entry(&label, name, path, folder);
            }
        }
        index
    }

    fn claim(&mut self, label: &str, path: &str) -> bool {
        if self.aliases.contains_key(label) || label.starts_with("note/") {
            return false;
        }
        self.aliases.insert(label.to_owned(), path.to_owned());
        true
    }

    fn add_entry(&mut self, label: &str, name: &str, path: &str, folder: bool) {
        self.entries.push(Entry {
            label: label.to_owned(),
            name: if folder {
                format!("{name}/")
            } else {
                name.to_owned()
            },
            detail: path.to_owned(),
            note: false,
        });
    }

    fn path<'a>(&'a self, mut label: &'a str) -> Option<(&'a str, &'a str)> {
        loop {
            if let Some(path) = self.aliases.get(label) {
                return Some((label, path));
            }
            let last = label.chars().last()?;
            if !matches!(
                last,
                ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"' | '\'' | '/'
            ) {
                return None;
            }
            label = &label[..label.len() - last.len_utf8()];
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    active: Option<Picker>,
    dismissed: Option<(String, Token)>,
    project: String,
    files: Option<Arc<Index>>,
    indexing: bool,
    notes: Vec<Entry>,
    loading_notes: bool,
    notes_loaded: bool,
}

struct Picker {
    session: String,
    token: Token,
    rows: Vec<Entry>,
    selected: usize,
    scroll: ScrollHandle,
}

impl State {
    pub(super) fn close(&mut self) -> bool {
        let Some(picker) = self.active.take() else {
            return false;
        };
        self.dismissed = Some((picker.session, picker.token));
        true
    }

    fn rank(&mut self, show_notes: bool) {
        let Some(picker) = self.active.as_mut() else {
            return;
        };
        let query = picker.token.query.trim_end_matches('/').to_lowercase();
        let files = self
            .files
            .as_ref()
            .into_iter()
            .flat_map(|index| &index.entries);
        let notes = self.notes.iter().filter(|_| show_notes);
        let mut ranked: Vec<_> = files
            .chain(notes)
            .filter_map(|entry| {
                let score = if query.is_empty() {
                    (60 - entry.detail.matches('/').count().min(60) as i32)
                        + if entry.name.ends_with('/') { 1 } else { 0 }
                } else {
                    text_rank(&entry.name, &query)
                        .map(|score| score + 80)
                        .or_else(|| text_rank(&entry.label, &query))
                        .or_else(|| text_rank(&entry.detail, &query))?
                };
                Some((score, entry))
            })
            .collect();
        ranked
            .sort_by(|(left, a), (right, b)| right.cmp(left).then_with(|| a.detail.cmp(&b.detail)));
        picker.rows = ranked
            .into_iter()
            .take(30)
            .map(|(_, entry)| entry.clone())
            .collect();
        picker.selected = picker.selected.min(picker.rows.len().saturating_sub(1));
    }
}

impl Workspace {
    pub(super) fn mention_index(&self, session: &str) -> Option<Arc<Index>> {
        let record = self.session_cache.get(session)?;
        let cwd = record.worktree_cwd.as_ref().unwrap_or(&record.cwd);
        (cwd == &self.mentions.project)
            .then(|| self.mentions.files.clone())
            .flatten()
    }

    pub(super) fn refresh_mentions(
        &mut self,
        id: &str,
        input: Entity<Input>,
        cx: &mut Context<Self>,
    ) {
        if self.requested_session.as_deref() != Some(id) {
            return;
        }
        let field = input.read(cx);
        let Some(token) = field
            .selection()
            .is_empty()
            .then(|| token_at(field.text(), field.cursor()))
            .flatten()
        else {
            if self.mentions.active.take().is_some() {
                cx.notify();
            }
            self.mentions.dismissed = None;
            return;
        };
        if self
            .mentions
            .dismissed
            .as_ref()
            .is_some_and(|(session, old)| session == id && *old == token)
        {
            return;
        }
        if self
            .mentions
            .active
            .as_ref()
            .is_some_and(|picker| picker.session == id && picker.token == token)
        {
            return;
        }
        let cwd = self
            .session_cache
            .get(id)
            .and_then(|session| session.worktree_cwd.as_ref())
            .unwrap_or(&self.project)
            .clone();
        if self.mentions.project != cwd {
            self.mentions.project.clone_from(&cwd);
            self.mentions.files = None;
            self.mentions.indexing = false;
        }
        self.mentions.active = Some(Picker {
            session: id.into(),
            token,
            rows: Vec::new(),
            selected: 0,
            scroll: ScrollHandle::new(),
        });
        let show_notes = self.settings.general().notes_enabled;
        if !cwd.is_empty() && cwd != "~" && self.mentions.files.is_none() && !self.mentions.indexing
        {
            self.mentions.indexing = true;
            let project = cwd.clone();
            let job = cx
                .background_executor()
                .spawn(async move { build_index(&project) });
            cx.spawn(async move |view, cx| {
                let files = job.await;
                let _ = view.update(cx, |this, cx| {
                    if this.mentions.project == cwd {
                        this.mentions.indexing = false;
                        this.mentions.files = Some(Arc::new(files));
                        this.mentions.rank(this.settings.general().notes_enabled);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        if show_notes && !self.mentions.notes_loaded && !self.mentions.loading_notes {
            self.mentions.loading_notes = true;
            let app = self.backend.clone();
            let job = cx.background_executor().spawn(async move {
                crate::notes::notes_list(app.state()).map(|notes| {
                    notes
                        .into_iter()
                        .map(|note| Entry {
                            label: format!("note/{}", note.slug),
                            name: note.title,
                            detail: note.slug,
                            note: true,
                        })
                        .collect::<Vec<_>>()
                })
            });
            cx.spawn(async move |view, cx| {
                let notes = job.await;
                let _ = view.update(cx, |this, cx| {
                    this.mentions.loading_notes = false;
                    if let Ok(notes) = notes {
                        this.mentions.notes = notes;
                        this.mentions.notes_loaded = true;
                        this.mentions.rank(this.settings.general().notes_enabled);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        self.mentions.rank(show_notes);
        cx.notify();
    }

    pub(super) fn invalidate_mention_notes(&mut self) {
        self.mentions.notes_loaded = false;
    }

    pub(super) fn with_mentions(
        &self,
        field: impl IntoElement,
        session: &str,
        cx: &Context<Self>,
    ) -> Div {
        let Some(picker) = self
            .mentions
            .active
            .as_ref()
            .filter(|picker| picker.session == session)
        else {
            return div().child(field);
        };
        if self.composer_options.is_some() || self.settings_open || self.nav.search.is_some() {
            return div().child(field);
        }
        let selected = picker.selected;
        div()
            .key_context(if picker.rows.is_empty() {
                "Composer"
            } else {
                "ComposerMention"
            })
            .on_action(cx.listener(|this, _: &MentionPrevious, _, cx| this.move_mention(true, cx)))
            .on_action(cx.listener(|this, _: &MentionNext, _, cx| this.move_mention(false, cx)))
            .on_action(cx.listener(move |this, _: &PickMention, window, cx| {
                this.pick_mention(selected, window, cx)
            }))
            .child(field)
            .child(
                div()
                    .id("mention-results")
                    .max_h(px(190.))
                    .overflow_y_scroll()
                    .track_scroll(&picker.scroll)
                    .p_1()
                    .bg(rgb(0x272727))
                    .rounded_md()
                    .when(picker.rows.is_empty(), |view| {
                        view.child(div().px_2().py_1().text_xs().child(
                            if self.mentions.indexing || self.mentions.loading_notes {
                                "Indexing files and notes…"
                            } else {
                                "No matching files or notes"
                            },
                        ))
                    })
                    .children(picker.rows.iter().enumerate().map(|(index, row)| {
                        control(("mention", index))
                            .w_full()
                            .flex()
                            .gap_2()
                            .p_1()
                            .text_xs()
                            .when(index == selected, |button| button.bg(rgb(0x324159)))
                            .child(div().flex_1().truncate().child(row.name.clone()))
                            .child(
                                div()
                                    .truncate()
                                    .text_color(rgb(0xa8a8a8))
                                    .child(if row.note {
                                        "Note".to_owned()
                                    } else {
                                        row.detail.clone()
                                    }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_mention(index, window, cx)
                            }))
                    })),
            )
    }

    fn move_mention(&mut self, previous: bool, cx: &mut Context<Self>) {
        let Some(picker) = self
            .mentions
            .active
            .as_mut()
            .filter(|picker| !picker.rows.is_empty())
        else {
            return;
        };
        let count = picker.rows.len();
        picker.selected = (picker.selected + if previous { count - 1 } else { 1 }) % count;
        picker.scroll.scroll_to_item(picker.selected);
        cx.notify();
    }

    fn pick_mention(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.mentions.active.take() else {
            return;
        };
        let Some(entry) = picker.rows.get(index) else {
            return;
        };
        let Some(input) = self.drafts.get(&picker.session).cloned() else {
            return;
        };
        let mut token = picker.token;
        let field = input.read(cx);
        if token_at(field.text(), field.cursor()).as_ref() != Some(&token) {
            return;
        }
        if field.text()[token.range.end..].starts_with(' ') {
            token.range.end += 1;
        }
        input.update(cx, |field, cx| {
            field.replace(token.range, &format!("@{} ", entry.label), cx)
        });
        input.read(cx).focus_handle().focus(window, cx);
        cx.notify();
    }
}

fn build_index(cwd: &str) -> Index {
    Index::from_files(fs::list_project_files_sync(cwd).unwrap_or_default())
}

pub(super) async fn expand_files(cwd: &str, text: &mut String, cached: Option<Arc<Index>>) {
    let labels: Vec<_> = text
        .match_indices('@')
        .filter_map(|(start, _)| {
            if text[..start]
                .chars()
                .next_back()
                .is_some_and(|character| !character.is_whitespace())
                || quoted(text, start)
            {
                return None;
            }
            let label = text[start + 1..].split_whitespace().next()?;
            if text[start + 1..].starts_with(char::is_whitespace)
                || label.starts_with("note/")
                || !safe_label(label)
            {
                return None;
            }
            Some(label.to_owned())
        })
        .take(40)
        .collect();
    if labels.is_empty() || cwd.is_empty() || cwd == "~" {
        return;
    }
    let index = if let Some(cached) =
        cached.filter(|index| labels.iter().all(|label| index.path(label).is_some()))
    {
        cached
    } else {
        let cwd = cwd.to_owned();
        let Ok(index) = tauri::async_runtime::spawn_blocking(move || build_index(&cwd)).await
        else {
            return;
        };
        Arc::new(index)
    };
    let mut seen = HashSet::new();
    let mappings: Vec<_> = labels
        .iter()
        .filter_map(|label| index.path(label))
        .filter(|(label, path)| label != path && seen.insert(*path))
        .map(|(label, path)| format!("- @{label} → {path}"))
        .collect();
    if !mappings.is_empty() {
        text.push_str("\n\n---\nReferenced with @ above:\n");
        text.push_str(&mappings.join("\n"));
    }
}

fn token_at(text: &str, cursor: usize) -> Option<Token> {
    let before = text.get(..cursor)?;
    let start = before
        .rmatch_indices(char::is_whitespace)
        .next()
        .map_or(0, |(at, whitespace)| at + whitespace.len());
    let query = before[start..].strip_prefix('@')?;
    if query.contains('@') || query.chars().count() > MAX_QUERY || quoted(text, start) {
        return None;
    }
    let end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |offset| cursor + offset);
    Some(Token {
        range: start..end,
        query: query.to_owned(),
    })
}

fn quoted(text: &str, position: usize) -> bool {
    let line = text[..position].rsplit('\n').next().unwrap_or_default();
    let content = line.trim_start_matches(' ');
    line.len() - content.len() <= 3 && content.starts_with('>')
}

fn safe_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= MAX_QUERY
        && !label
            .chars()
            .any(|character| character.is_whitespace() || matches!(character, '@' | '\\'))
        && safe_path(label)
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_QUERY * 4
        && !path
            .chars()
            .any(|character| character.is_control() || matches!(character, '\\' | ':'))
        && path
            .split('/')
            .all(|component| !matches!(component, "" | "." | ".."))
}
