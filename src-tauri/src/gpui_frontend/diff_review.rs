use std::{
    collections::BTreeSet,
    ops::Range,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use gpui::{
    div, list, prelude::*, px, App, Context, Div, Entity, ListAlignment, ListState, WeakEntity,
    Window,
};
use similar::{ChangeTag, TextDiff};
use tauri::Manager;

use super::{
    changes::Diff,
    control,
    input::Input,
    navigation::AddDiffComment,
    syntax,
    theme::{font_px, rgb},
    Workspace,
};
use crate::{
    checkpoint::{self, CheckpointFile},
    fs::{self, GitChangedFile, GitFileDiff},
};

pub(super) struct Review {
    source: Source,
    files: Rc<Vec<File>>,
    rows: Rc<Vec<Row>>,
    selection: Option<(String, bool)>,
    list: ListState,
    cancelled: Arc<AtomicBool>,
    comment: Option<Comment>,
}

#[derive(Clone)]
enum Source {
    WorkingTree,
    Commit(String),
    Session { id: String, cwd: String },
}

#[derive(Clone)]
struct File {
    info: GitChangedFile,
    staged: bool,
    expanded: bool,
    loading: bool,
    contents: Option<Result<Rc<Contents>, String>>,
    expanded_folds: BTreeSet<usize>,
}

struct Contents {
    diff: GitFileDiff,
    original_syntax: Vec<syntax::Span>,
    current_syntax: Vec<syntax::Span>,
    lines: Vec<Line>,
    folds: Vec<Range<usize>>,
}

struct Line {
    before: Option<usize>,
    after: Option<usize>,
    bytes: Range<usize>,
    terminated: bool,
}

struct Comment {
    location: String,
    quoted_line: String,
    deleted: bool,
    input: Entity<Input>,
}

#[derive(Clone, PartialEq, Eq)]
enum Row {
    Header(usize),
    Status(usize),
    Line(usize, usize),
    Fold(usize, usize),
}

impl Drop for Review {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Review {
    pub(super) fn is_working_tree(&self) -> bool {
        matches!(self.source, Source::WorkingTree)
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        for (file_number, file) in self.files.iter().enumerate() {
            rows.push(Row::Header(file_number));
            if !file.expanded {
                continue;
            }
            let Some(Ok(contents)) = &file.contents else {
                rows.push(Row::Status(file_number));
                continue;
            };
            if contents.lines.is_empty() {
                rows.push(Row::Status(file_number));
                continue;
            }
            let mut from = 0;
            for (fold, range) in contents.folds.iter().enumerate() {
                rows.extend((from..range.start).map(|line| Row::Line(file_number, line)));
                rows.push(Row::Fold(file_number, fold));
                if file.expanded_folds.contains(&fold) {
                    rows.extend(range.clone().map(|line| Row::Line(file_number, line)));
                }
                from = range.end;
            }
            rows.extend((from..contents.lines.len()).map(|line| Row::Line(file_number, line)));
        }

        let first_change = self
            .rows
            .iter()
            .zip(&rows)
            .take_while(|(a, b)| a == b)
            .count();
        let tail = self.rows[first_change..]
            .iter()
            .rev()
            .zip(rows[first_change..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        self.list.splice(
            first_change..self.rows.len() - tail,
            rows.len() - tail - first_change,
        );
        self.rows = Rc::new(rows);
    }

    pub(super) fn view(&self, cx: &mut Context<Workspace>) -> Div {
        let workspace = cx.entity().downgrade();
        let files = self.files.clone();
        let rows = self.rows.clone();
        let review = self.cancelled.clone();
        let working = self.is_working_tree();
        let title = match &self.source {
            Source::WorkingTree => "Working tree changes".into(),
            Source::Commit(sha) => format!("Commit {}", sha.chars().take(8).collect::<String>()),
            Source::Session { .. } => "Session changes".into(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(34.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .child(div().flex_1().truncate().child(title))
                    .when(working, |bar| {
                        bar.child(
                            control("refresh-unified-review")
                                .p_1()
                                .child("Refresh")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.load_changes(this.project.clone(), cx)
                                })),
                        )
                    })
                    .child(
                        control("close-unified-review")
                            .p_1()
                            .child("Close")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.current_diff = None;
                                cx.notify();
                            })),
                    ),
            )
            .when(files.is_empty(), |pane| {
                pane.child(div().p_3().child("No changes"))
            })
            .child(
                list(self.list.clone(), move |index, _, _| {
                    let row = match &rows[index] {
                        Row::Header(file) => file_header(&files[*file], *file, working, &workspace),
                        Row::Status(file) => {
                            div().p_2().px_4().text_xs().child(files[*file].status())
                        }
                        Row::Line(file, line) => {
                            files[*file].contents().map_or_else(div, |contents| {
                                contents.line_view(*file, *line, &review, &workspace)
                            })
                        }
                        Row::Fold(file, fold) => {
                            fold_button(&files[*file], *file, *fold, &workspace)
                        }
                    };
                    row.into_any_element()
                })
                .flex_1()
                .min_h_0(),
            )
            .when_some(self.comment.as_ref(), |pane, comment| {
                pane.child(comment.view(cx))
            })
    }
}

impl File {
    fn new(info: GitChangedFile, staged: bool) -> Self {
        Self {
            info,
            staged,
            expanded: false,
            loading: false,
            contents: None,
            expanded_folds: BTreeSet::new(),
        }
    }

    fn contents(&self) -> Option<&Contents> {
        self.contents.as_ref()?.as_ref().ok().map(Rc::as_ref)
    }

    fn status(&self) -> String {
        match &self.contents {
            None => "Loading changes…".into(),
            Some(Err(error)) => error.clone(),
            Some(Ok(contents)) if contents.diff.binary => "Binary file".into(),
            Some(Ok(contents)) if contents.diff.too_large => "File is too large to display".into(),
            Some(Ok(_)) => "No text changes".into(),
        }
    }
}

impl Workspace {
    pub(super) fn open_working_review(
        &mut self,
        selected: Option<(String, bool)>,
        cx: &mut Context<Self>,
    ) {
        let Some(changes) = self.changes.get(&self.project) else {
            self.open_review(Source::WorkingTree, Vec::new(), selected, cx);
            self.load_changes(self.project.clone(), cx);
            return;
        };
        let files = [true, false]
            .into_iter()
            .flat_map(|staged| {
                changes
                    .files
                    .iter()
                    .filter(move |file| if staged { file.staged } else { file.unstaged })
                    .map(move |file| File::new(file.clone(), staged))
            })
            .collect();
        self.open_review(Source::WorkingTree, files, selected, cx);
    }

    pub(super) fn refresh_working_review(&mut self, cx: &mut Context<Self>) {
        let selected = match &self.current_diff {
            Some(Diff::Review(review)) => review.selection.clone(),
            _ => return,
        };
        self.open_working_review(selected, cx);
    }

    pub(super) fn open_commit_review(
        &mut self,
        sha: String,
        files: Vec<GitChangedFile>,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.open_review(
            Source::Commit(sha),
            files
                .into_iter()
                .map(|file| File::new(file, false))
                .collect(),
            path.map(|path| (path, false)),
            cx,
        );
    }

    pub(super) fn open_session_review(
        &mut self,
        id: String,
        cwd: String,
        files: &[CheckpointFile],
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.open_review(
            Source::Session { id, cwd },
            files
                .iter()
                .map(|file| {
                    File::new(
                        GitChangedFile {
                            path: file.path.clone(),
                            relative: file.relative.clone(),
                            status: file.status.clone(),
                            additions: file.additions,
                            deletions: file.deletions,
                            staged: false,
                            unstaged: false,
                        },
                        false,
                    )
                })
                .collect(),
            path.map(|path| (path, false)),
            cx,
        );
    }

    fn open_review(
        &mut self,
        source: Source,
        files: Vec<File>,
        selected: Option<(String, bool)>,
        cx: &mut Context<Self>,
    ) {
        self.show_notes = false;
        self.settings_open = false;
        self.nav.close_overlays();
        let first = selected
            .as_ref()
            .and_then(|(path, staged)| {
                files
                    .iter()
                    .position(|file| &file.info.relative == path && file.staged == *staged)
            })
            .or_else(|| (!files.is_empty()).then_some(0));
        let mut review = Review {
            source,
            files: Rc::new(files),
            rows: Rc::new(Vec::new()),
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            selection: selected,
            cancelled: Arc::new(AtomicBool::new(false)),
            comment: None,
        };
        review.rebuild_rows();
        self.current_diff = Some(Diff::Review(review));
        if let Some(index) = first {
            self.toggle_review_file(index, cx);
            if let Some(Diff::Review(review)) = self.current_diff.as_ref() {
                review.list.scroll_to(gpui::ListOffset {
                    item_ix: index,
                    offset_in_item: px(0.),
                });
            }
        }
        cx.notify();
    }

    fn toggle_review_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(Diff::Review(review)) = self.current_diff.as_mut() else {
            return;
        };
        let Some(file) = Rc::make_mut(&mut review.files).get_mut(index) else {
            return;
        };
        file.expanded = !file.expanded;
        if !file.expanded {
            file.contents = None;
            file.expanded_folds.clear();
        }
        let should_load = file.expanded && !file.loading && !matches!(file.contents, Some(Ok(_)));
        let request = should_load.then(|| {
            file.loading = true;
            file.contents = None;
            (file.info.relative.clone(), file.staged)
        });
        if file.expanded {
            review.selection = Some((file.info.relative.clone(), file.staged));
        }
        let source = review.source.clone();
        let cancelled = review.cancelled.clone();
        review.rebuild_rows();
        cx.notify();
        let Some((path, staged)) = request else {
            return;
        };
        let cwd = self.project.clone();
        let load = cancelled.clone();
        self.request(
            move |app| {
                let loaded = tauri::async_runtime::block_on(async {
                    match source {
                        Source::WorkingTree => fs::git_file_diff(cwd, path, staged).await,
                        Source::Commit(sha) => fs::git_commit_file_diff(cwd, sha, path).await,
                        Source::Session { id, cwd } => {
                            checkpoint::session_checkpoint_file_diff(app.state(), id, cwd, path)
                                .await
                                .map(|diff| GitFileDiff {
                                    path: diff.path,
                                    relative: diff.relative,
                                    status: diff.status,
                                    original: diff.original,
                                    current: diff.current,
                                    binary: diff.binary,
                                    too_large: diff.too_large,
                                })
                        }
                    }
                });
                Ok(loaded.map(|diff| Contents::new(diff, load)))
            },
            move |this, result, _| {
                if let Some(Diff::Review(review)) = this.current_diff.as_mut() {
                    if Arc::ptr_eq(&review.cancelled, &cancelled) {
                        if let Some(file) = Rc::make_mut(&mut review.files).get_mut(index) {
                            file.loading = false;
                            if file.expanded {
                                file.contents = Some(result.map(Rc::new));
                            }
                            review.rebuild_rows();
                        }
                    }
                }
            },
            cx,
        );
    }

    fn toggle_review_fold(&mut self, file: usize, fold: usize, cx: &mut Context<Self>) {
        if let Some(Diff::Review(review)) = self.current_diff.as_mut() {
            if let Some(file) = Rc::make_mut(&mut review.files).get_mut(file) {
                if !file.expanded_folds.remove(&fold) {
                    file.expanded_folds.insert(fold);
                }
                review.rebuild_rows();
                cx.notify();
            }
        }
    }

    fn open_diff_comment(
        &mut self,
        review_id: &Arc<AtomicBool>,
        file: usize,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Diff::Review(review)) = self.current_diff.as_mut().filter(|diff| {
            matches!(diff, Diff::Review(review) if Arc::ptr_eq(review_id, &review.cancelled))
        }) else { return };
        let Some(contents) = review.files.get(file).and_then(File::contents) else {
            return;
        };
        let Some(line) = contents.lines.get(index) else {
            return;
        };
        let location = line.after.or(line.before).map_or_else(
            || contents.diff.relative.clone(),
            |line| format!("{}:{}", contents.diff.relative, line + 1),
        );
        let deleted = line.after.is_none();
        let (marker, text) = match (line.before, line.after) {
            (_, None) => ('-', &contents.diff.original),
            (None, _) => ('+', &contents.diff.current),
            _ => (' ', &contents.diff.current),
        };
        let quoted_line = format!("> {marker}{}", &text[line.bytes.clone()]);
        let input = cx.new(|cx| Input::new(String::new(), cx));
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        input.read(cx).focus_handle().focus(window, cx);
        review.comment = Some(Comment {
            location,
            quoted_line,
            deleted,
            input,
        });
        cx.notify();
    }

    pub(super) fn dismiss_diff_comment(&mut self) -> bool {
        match self.current_diff.as_mut() {
            Some(Diff::Review(review)) => review.comment.take().is_some(),
            _ => false,
        }
    }

    fn add_diff_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Diff::Review(review)) = self.current_diff.as_mut() else {
            return;
        };
        let Some(comment) = review.comment.as_ref() else {
            return;
        };
        let text = comment.input.read(cx).text().trim();
        if text.is_empty() {
            return;
        }
        let location = comment.location.replace('`', "\\`");
        let suffix = if comment.deleted {
            " (deleted line)"
        } else {
            ""
        };
        let draft = format!(
            "Diff comment on `{location}`{suffix}:\n\n{}\n\n{text}",
            comment.quoted_line
        );
        let target = if let Source::Session { id, .. } = &review.source {
            Some(id.clone())
        } else {
            self.requested_session.clone()
        };
        let id = target.unwrap_or_else(|| self.create_session());
        self.open_session(id.clone(), cx);
        let input = self.pane_input(&id, cx);
        input.update(cx, |input, cx| {
            let end = input.text().len();
            if end == 0 {
                input.replace(0..0, &draft, cx);
            } else {
                input.replace(end..end, &format!("\n\n{draft}"), cx);
            }
        });
        input.read(cx).focus_handle().focus(window, cx);
        self.queue_layout_save(cx);
        cx.notify();
    }
}

impl Comment {
    fn view(&self, cx: &Context<Workspace>) -> Div {
        let ready = !self.input.read(cx).text().trim().is_empty();
        div()
            .key_context("DiffComment")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(rgb(0x303030))
            .on_action(
                cx.listener(|this, _: &AddDiffComment, window, cx| {
                    this.add_diff_comment(window, cx)
                }),
            )
            .child(div().text_xs().child(self.location.clone()))
            .child(
                div()
                    .id("diff-comment-input")
                    .min_h(px(50.))
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .track_scroll(self.input.read(cx).scroll())
                    .p_2()
                    .bg(rgb(0x282828))
                    .child(self.input.clone()),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        control("cancel-diff-comment")
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dismiss_diff_comment();
                                cx.notify();
                            })),
                    )
                    .when(ready, |row| {
                        row.child(control("add-diff-comment").child("Add to chat").on_click(
                            cx.listener(|this, _, window, cx| {
                                this.add_diff_comment(window, cx);
                            }),
                        ))
                    }),
            )
    }
}

fn file_header(file: &File, index: usize, working: bool, workspace: &WeakEntity<Workspace>) -> Div {
    let toggle = workspace.clone();
    let stage = workspace.clone();
    let path = file.info.relative.clone();
    let staged = file.staged;
    div()
        .flex()
        .items_center()
        .bg(rgb(0x282828))
        .border_b_1()
        .border_color(rgb(0x303030))
        .px_2()
        .child(
            control(format!("unified-file-{index}"))
                .flex()
                .items_center()
                .flex_1()
                .min_w_0()
                .gap_2()
                .p_1()
                .child(if file.expanded { "▾" } else { "▸" })
                .child(div().truncate().flex_1().child(path.clone()))
                .when(working, |button| {
                    button.child(div().text_xs().text_color(rgb(0xa1a1a1)).child(if staged {
                        "Staged"
                    } else {
                        "Unstaged"
                    }))
                })
                .on_click(move |_, _, cx: &mut App| {
                    let _ = toggle.update(cx, |view, cx| view.toggle_review_file(index, cx));
                }),
        )
        .when(working, |row| {
            row.child(
                control(format!("unified-stage-{index}"))
                    .p_1()
                    .text_xs()
                    .child(if staged { "Unstage" } else { "Stage" })
                    .on_click(move |_, _, cx: &mut App| {
                        let _ =
                            stage.update(cx, |view, cx| view.stage_path(path.clone(), staged, cx));
                    }),
            )
        })
}

fn fold_button(file: &File, index: usize, fold: usize, workspace: &WeakEntity<Workspace>) -> Div {
    let count = file
        .contents()
        .map_or(0, |contents| contents.folds[fold].len());
    let action = if file.expanded_folds.contains(&fold) {
        "Hide"
    } else {
        "Show"
    };
    let workspace = workspace.clone();
    div().child(
        control(format!("unified-context-{index}-{fold}"))
            .w_full()
            .text_xs()
            .py_1()
            .px_4()
            .text_color(rgb(0xa1a1a1))
            .child(format!("{action} {count} unchanged lines"))
            .on_click(move |_, _, cx: &mut App| {
                let _ = workspace.update(cx, |view, cx| view.toggle_review_fold(index, fold, cx));
            }),
    )
}

impl Contents {
    fn new(diff: GitFileDiff, cancelled: Arc<AtomicBool>) -> Self {
        let mut result = Self {
            diff,
            original_syntax: Vec::new(),
            current_syntax: Vec::new(),
            lines: Vec::new(),
            folds: Vec::new(),
        };
        if result.diff.binary || result.diff.too_large || cancelled.load(Ordering::Relaxed) {
            return result;
        }
        let diff = &result.diff;
        result.lines = diff_lines(&diff.original, &diff.current);
        result.folds = fold_context(&result.lines);
        result.original_syntax =
            syntax::analyze(&diff.path, &diff.original, cancelled.clone()).unwrap_or_default();
        result.current_syntax =
            syntax::analyze(&diff.path, &diff.current, cancelled).unwrap_or_default();
        result
    }

    fn line_view(
        &self,
        file: usize,
        index: usize,
        review: &Arc<AtomicBool>,
        workspace: &WeakEntity<Workspace>,
    ) -> Div {
        let line = &self.lines[index];
        let review = review.clone();
        let workspace = workspace.clone();
        let (marker, background, source, spans) = match (line.before, line.after) {
            (Some(_), None) => ("−", 0x392426, &self.diff.original, &self.original_syntax),
            (None, Some(_)) => ("+", 0x24382a, &self.diff.current, &self.current_syntax),
            _ => (" ", 0x171717, &self.diff.current, &self.current_syntax),
        };
        let number = |value: Option<usize>| {
            div()
                .w(px(45.))
                .flex_none()
                .text_right()
                .pr_2()
                .text_color(rgb(0x999999))
                .child(value.map_or_else(String::new, |number| (number + 1).to_string()))
        };
        let row = div()
            .w_full()
            .flex()
            .bg(rgb(background))
            .font_family("Consolas")
            .text_size(font_px(12.))
            .child(
                control(format!("comment-on-diff-{file}-{index}"))
                    .w(px(20.))
                    .flex_none()
                    .p_0()
                    .child("+")
                    .aria_label("Comment on this line")
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |view, cx| {
                            view.open_diff_comment(&review, file, index, window, cx)
                        });
                    }),
            )
            .child(number(line.before))
            .child(number(line.after))
            .child(div().w(px(17.)).flex_none().child(marker))
            .child(div().flex_1().min_w_0().child(syntax::highlighted_line(
                source,
                line.bytes.clone(),
                spans,
            )));
        div()
            .child(row)
            .when(!line.terminated && marker != " ", |row| {
                row.child(
                    div()
                        .pl(px(127.))
                        .font_family("Consolas")
                        .text_size(font_px(11.))
                        .text_color(rgb(0xa1a1a1))
                        .child("No newline at end of file"),
                )
            })
    }
}

fn diff_lines(original: &str, current: &str) -> Vec<Line> {
    if original == current {
        return Vec::new();
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(150))
        .diff_lines(original, current);
    let ranges = |lines: &[&str]| {
        let mut offset = 0;
        lines
            .iter()
            .map(|line| {
                let start = offset;
                offset += line.len();
                start..start + line.trim_end_matches(['\r', '\n']).len()
            })
            .collect::<Vec<_>>()
    };
    let before = ranges(diff.old_slices());
    let after = ranges(diff.new_slices());
    diff.iter_all_changes()
        .map(|change| {
            let bytes = match change.tag() {
                ChangeTag::Delete => before[change.old_index().unwrap()].clone(),
                ChangeTag::Equal | ChangeTag::Insert => after[change.new_index().unwrap()].clone(),
            };
            Line {
                before: change.old_index(),
                after: change.new_index(),
                bytes,
                terminated: change.value().ends_with(['\r', '\n']),
            }
        })
        .collect()
}

fn fold_context(lines: &[Line]) -> Vec<Range<usize>> {
    const CONTEXT: usize = 3;
    let mut folds = Vec::new();
    let unchanged = |line: &Line| line.before.is_some() && line.after.is_some();
    let mut start = 0;
    while start < lines.len() {
        if !unchanged(&lines[start]) {
            start += 1;
            continue;
        }
        let end = start
            + lines[start..]
                .iter()
                .take_while(|line| unchanged(line))
                .count();
        let hide_from = start + if start == 0 { 0 } else { CONTEXT };
        let hide_to = end.saturating_sub(if end == lines.len() { 0 } else { CONTEXT });
        if hide_from < hide_to {
            folds.push(hide_from..hide_to);
        }
        start = end;
    }
    folds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_line_numbers_and_newline_changes() {
        let lines = diff_lines("same\r\nold\r\n", "same\r\nnew");
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0].before, lines[0].after), (Some(0), Some(0)));
        assert_eq!((lines[1].before, lines[1].after), (Some(1), None));
        assert_eq!((lines[2].before, lines[2].after), (None, Some(1)));
        assert_eq!(lines[1].bytes, 6..9);
        assert_eq!(lines[2].bytes, 6..9);
        assert!(lines[1].terminated);
        assert!(!lines[2].terminated);
    }

    #[test]
    fn folds_context_beyond_three_lines_from_a_change() {
        let before = "1\n2\n3\n4\n5\nold\n7\n8\n9\n10\n11\n";
        let after = "1\n2\n3\n4\n5\nnew\n7\n8\n9\n10\n11\n";
        assert_eq!(fold_context(&diff_lines(before, after)), vec![0..2, 10..12]);
    }
}
