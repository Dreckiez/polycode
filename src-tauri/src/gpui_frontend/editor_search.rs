use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, Entity, Task, Window};

use super::{
    control,
    input::Input,
    syntax::{self, SearchOptions, SearchResult},
    Workspace,
};

pub(super) struct FindBar {
    editor: Entity<Input>,
    query: Entity<Input>,
    replacement: Entity<Input>,
    replace_open: bool,
    options: SearchOptions,
    key: Option<SearchKey>,
    job: Option<SearchJob>,
    result: Option<SearchResult>,
    active: Option<usize>,
    error: Option<String>,
}

#[derive(PartialEq, Eq)]
struct SearchKey {
    revision: u64,
    query: String,
    replacement: String,
    options: SearchOptions,
}

struct SearchJob {
    cancelled: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Workspace {
    pub(super) fn open_editor_find(
        &mut self,
        replace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.active_editor() else {
            return;
        };
        if self
            .editor_search
            .as_ref()
            .is_none_or(|bar| bar.editor != editor)
        {
            let input = editor.read(cx);
            let selected = &input.text()[input.selection()];
            let text = if selected.contains('\n') {
                String::new()
            } else {
                selected.to_owned()
            };
            let query = cx.new(|cx| Input::new(text, cx));
            let replacement = cx.new(|cx| Input::new(String::new(), cx));
            cx.observe(&query, |this, _, cx| this.refresh_editor_matches(cx))
                .detach();
            cx.observe(&replacement, |this, _, cx| this.refresh_editor_matches(cx))
                .detach();
            self.editor_search = Some(FindBar {
                editor,
                query,
                replacement,
                replace_open: replace,
                options: SearchOptions::default(),
                key: None,
                job: None,
                result: None,
                active: None,
                error: None,
            });
        }
        if let Some(bar) = &mut self.editor_search {
            bar.replace_open |= replace;
            bar.query.read(cx).focus_handle().focus(window, cx);
        }
        self.refresh_editor_matches(cx);
        cx.notify();
    }

    pub(super) fn close_editor_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = self.editor_search.take() {
            bar.editor.read(cx).focus_handle().focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn editor_document_changed(
        &mut self,
        input: &Entity<Input>,
        cx: &mut Context<Self>,
    ) {
        if self
            .editor_search
            .as_ref()
            .is_some_and(|bar| &bar.editor == input)
        {
            self.refresh_editor_matches(cx);
        }
    }

    fn refresh_editor_matches(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.editor_search else {
            return;
        };
        let key = SearchKey {
            revision: bar.editor.read(cx).revision(),
            query: bar.query.read(cx).text().to_owned(),
            replacement: bar.replacement.read(cx).text().to_owned(),
            options: bar.options.clone(),
        };
        if bar.key.as_ref() == Some(&key) {
            return;
        }
        bar.job = None;
        bar.result = None;
        bar.active = None;
        bar.error = None;
        if key.query.is_empty() {
            bar.key = Some(key);
            cx.notify();
            return;
        }
        let source = bar.editor.read(cx).text().to_owned();
        let editor = bar.editor.clone();
        let index_key = SearchKey {
            revision: key.revision,
            query: key.query.clone(),
            replacement: key.replacement.clone(),
            options: key.options.clone(),
        };
        bar.key = Some(key);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let executor = cx.background_executor().clone();
        let task = cx.spawn(async move |view, cx| {
            executor.timer(Duration::from_millis(125)).await;
            let active = flag.clone();
            let result = executor
                .spawn(async move {
                    syntax::search(
                        &source,
                        &index_key.query,
                        &index_key.replacement,
                        index_key.options,
                        active,
                    )
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                let Some(bar) = view
                    .editor_search
                    .as_mut()
                    .filter(|bar| bar.editor == editor)
                else {
                    return;
                };
                match result {
                    Ok(result) => bar.result = Some(result),
                    Err(_) => bar.error = Some("Search could not complete".into()),
                }
                view.next_editor_match_from_caret(false, true, cx);
                cx.notify();
            });
        });
        bar.job = Some(SearchJob {
            cancelled,
            _task: task,
        });
        cx.notify();
    }

    pub(super) fn next_editor_match(&mut self, previous: bool, cx: &mut Context<Self>) {
        self.next_editor_match_from_caret(previous, false, cx);
    }

    fn next_editor_match_from_caret(
        &mut self,
        previous: bool,
        initial: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(bar) = &mut self.editor_search else {
            return;
        };
        let Some(result) = bar
            .result
            .as_ref()
            .filter(|result| !result.matches.is_empty())
        else {
            return;
        };
        let cursor = bar.editor.read(cx).selection();
        let current = match bar.active {
            Some(index) if previous => (index + result.matches.len() - 1) % result.matches.len(),
            Some(index) => (index + 1) % result.matches.len(),
            None if previous => result
                .matches
                .iter()
                .rposition(|item| item.range().end <= cursor.start)
                .unwrap_or(result.matches.len() - 1),
            None => {
                let at = if initial { cursor.start } else { cursor.end };
                result
                    .matches
                    .iter()
                    .position(|item| item.range().start >= at)
                    .unwrap_or(0)
            }
        };
        let range = result.matches[current].range();
        bar.active = Some(current);
        bar.editor.update(cx, |editor, cx| editor.select(range, cx));
        cx.notify();
    }

    fn replace_editor_matches(&mut self, all: bool, cx: &mut Context<Self>) {
        let Some(bar) = &self.editor_search else {
            return;
        };
        let Some(result) = bar
            .result
            .as_ref()
            .filter(|result| !result.matches.is_empty())
        else {
            return;
        };
        let editor = bar.editor.clone();
        let input = editor.read(cx);
        if !bar
            .key
            .as_ref()
            .is_some_and(|key| key.revision == input.revision())
        {
            return;
        }
        let matches = if all {
            result.matches.as_slice()
        } else {
            let index = bar.active.unwrap_or(0);
            &result.matches[index..=index]
        };
        let start = matches[0].range().start;
        let end = matches.last().map_or(start, |item| item.range().end);
        let mut at = start;
        let mut replacement = String::new();
        for item in matches {
            let range = item.range();
            if range.start < at || range.end > input.text().len() {
                return;
            }
            replacement.push_str(&input.text()[at..range.start]);
            replacement.push_str(&item.insert);
            at = range.end;
        }
        editor.update(cx, |editor, cx| {
            editor.replace(start..end, &replacement, cx);
            cx.notify();
        });
        self.refresh_editor_matches(cx);
    }

    pub(super) fn editor_find_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let bar = self.editor_search.as_ref()?;
        let count = bar.result.as_ref().map_or(0, |result| result.matches.len());
        let status = if let Some(error) = &bar.error {
            error.clone()
        } else if bar.result.as_ref().is_some_and(|result| result.invalid) {
            "Invalid regular expression".into()
        } else if count > 0 {
            format!("{} / {count}", bar.active.map_or(0, |active| active + 1))
        } else if bar.result.is_some() {
            "No matches".into()
        } else if !bar.query.read(cx).text().is_empty() {
            "Finding…".into()
        } else {
            String::new()
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .border_b_1()
                .border_color(rgb(0x303030))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(search_field("Find", bar.query.clone()))
                        .children(
                            [
                                ("Match case", bar.options.case),
                                ("Whole word", bar.options.word),
                                ("Regex", bar.options.regex),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(index, (label, active))| {
                                control(("editor-find-option", index))
                                    .p_1()
                                    .text_xs()
                                    .when(active, |item| item.bg(rgb(0x324159)))
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(bar) = &mut this.editor_search {
                                            let option = match index {
                                                0 => &mut bar.options.case,
                                                1 => &mut bar.options.word,
                                                _ => &mut bar.options.regex,
                                            };
                                            *option = !*option;
                                        }
                                        this.refresh_editor_matches(cx);
                                    }))
                            }),
                        )
                        .child(div().text_xs().text_color(rgb(0xa7a7a7)).child(status))
                        .child(control("editor-find-prev").p_1().child("↑").on_click(
                            cx.listener(|this, _, _, cx| this.next_editor_match(true, cx)),
                        ))
                        .child(control("editor-find-next").p_1().child("↓").on_click(
                            cx.listener(|this, _, _, cx| this.next_editor_match(false, cx)),
                        ))
                        .child(
                            control("editor-find-replace")
                                .p_1()
                                .text_xs()
                                .child("Replace")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(bar) = &mut this.editor_search {
                                        bar.replace_open = !bar.replace_open;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(control("editor-find-close").p_1().child("×").on_click(
                            cx.listener(|this, _, window, cx| this.close_editor_find(window, cx)),
                        )),
                )
                .when(bar.replace_open, |view| {
                    view.child(
                        div()
                            .flex()
                            .gap_1()
                            .items_center()
                            .child(search_field("Replace with", bar.replacement.clone()))
                            .child(
                                control("editor-replace-one")
                                    .p_1()
                                    .text_xs()
                                    .child("Replace match")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.replace_editor_matches(false, cx)
                                    })),
                            )
                            .child(
                                control("editor-replace-all")
                                    .p_1()
                                    .text_xs()
                                    .child("Replace all")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.replace_editor_matches(true, cx)
                                    })),
                            ),
                    )
                }),
        )
    }
}

fn search_field(label: &'static str, input: Entity<Input>) -> Div {
    div()
        .min_w_0()
        .flex_1()
        .flex()
        .gap_1()
        .items_center()
        .child(div().text_xs().text_color(rgb(0xa7a7a7)).child(label))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .rounded_md()
                .border_1()
                .border_color(rgb(0x4a4a4a))
                .px_1()
                .max_h(px(25.))
                .overflow_hidden()
                .child(input),
        )
}
