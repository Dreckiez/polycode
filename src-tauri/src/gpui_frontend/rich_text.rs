use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    ops::Range,
    path::PathBuf,
    rc::Rc,
};

use super::theme::rgb;
use gpui::{
    div, img, prelude::*, px, ClipboardItem, Div, FontStyle, FontWeight, HighlightStyle,
    InteractiveText, StrikethroughStyle, StyledText, WeakEntity,
};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde_json::Value;
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

use super::{control, Workspace};

#[path = "transcript_selection.rs"]
mod selection;

#[derive(Clone, Default)]
pub(super) struct Cache(Rc<RefCell<Memo>>, selection::Store);

#[derive(Default)]
struct Memo {
    items: HashMap<String, (String, Rc<Vec<Block>>)>,
    order: VecDeque<String>,
    expanded_activity: VecDeque<String>,
}

impl Cache {
    pub(super) fn clear(&self) {
        *self.0.borrow_mut() = Memo::default();
        self.clear_selection();
    }

    pub(super) fn clear_selection(&self) -> bool {
        self.1.clear()
    }

    fn activity_is_open(&self, id: &str) -> bool {
        self.0
            .borrow()
            .expanded_activity
            .iter()
            .any(|key| key == id)
    }

    fn toggle_activity(&self, id: &str) {
        let mut cache = self.0.borrow_mut();
        if let Some(index) = cache.expanded_activity.iter().position(|key| key == id) {
            cache.expanded_activity.remove(index);
        } else {
            cache.expanded_activity.push_back(id.to_owned());
            if cache.expanded_activity.len() > 64 {
                cache.expanded_activity.pop_front();
            }
        }
    }

    fn markdown(&self, key: &str, text: &str, artifact: bool) -> Rc<Vec<Block>> {
        let mut cache = self.0.borrow_mut();
        if let Some((previous, rendered)) = cache.items.get(key) {
            if previous == text {
                return rendered.clone();
            }
        }
        let blocks = Rc::new(parse(text, artifact));
        if text.len() <= 96 * 1024 {
            if !cache.items.contains_key(key) {
                cache.order.push_back(key.to_owned());
            }
            cache
                .items
                .insert(key.to_owned(), (text.to_owned(), blocks.clone()));
            while cache.order.len() > 96 {
                if let Some(old) = cache.order.pop_front() {
                    cache.items.remove(&old);
                }
            }
        }
        blocks
    }
}

enum Block {
    Text {
        text: Line,
        heading: u8,
        quote: bool,
        indent: usize,
    },
    Code {
        language: String,
        text: String,
    },
    Table(Vec<Vec<Line>>),
    Image {
        alt: String,
        source: String,
    },
    Rule,
}

#[derive(Default)]
struct Line {
    text: String,
    runs: Vec<(Range<usize>, HighlightStyle)>,
    monospace: Vec<Range<usize>>,
    links: Vec<(Range<usize>, String)>,
}

#[derive(Default)]
struct Document {
    blocks: Vec<Block>,
    line: Line,
    heading: u8,
    bold: bool,
    italic: bool,
    strike: bool,
    quote: usize,
    lists: Vec<Option<u64>>,
    code: Option<String>,
    link: Option<String>,
    table: Option<Vec<Vec<Line>>>,
    cells: Vec<Line>,
    image: Option<String>,
}

impl Document {
    fn flush(&mut self) {
        let text = std::mem::take(&mut self.line);
        if let Some(language) = self.code.take() {
            self.blocks.push(Block::Code {
                language,
                text: text.text,
            });
        } else if !text.text.is_empty() {
            self.blocks.push(Block::Text {
                text,
                heading: self.heading,
                quote: self.quote > 0,
                indent: self.lists.len(),
            });
        }
    }

    fn push(&mut self, text: &str, code: bool) {
        if text.is_empty() {
            return;
        }
        let start = self.line.text.len();
        self.line.text.push_str(text);
        let range = start..self.line.text.len();
        if self.code.is_some() {
            return;
        }
        if code {
            self.line.monospace.push(range.clone());
        }
        if let Some(link) = &self.link {
            self.line.links.push((range.clone(), link.clone()));
        }
        if self.bold || self.italic || self.strike || code || self.link.is_some() {
            self.line.runs.push((
                range,
                HighlightStyle {
                    font_weight: self.bold.then_some(FontWeight::BOLD),
                    font_style: self.italic.then_some(FontStyle::Italic),
                    strikethrough: self.strike.then(|| StrikethroughStyle {
                        thickness: px(1.),
                        color: None,
                    }),
                    color: self.link.as_ref().map(|_| rgb(0x7dd3fc).into()),
                    background_color: code.then(|| rgb(0x2c2c2c).into()),
                    ..Default::default()
                },
            ));
        }
    }
}

fn parse(markdown: &str, artifact: bool) -> Vec<Block> {
    let mut doc = Document::default();
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(markdown, options) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                doc.flush();
                doc.heading = level as u8;
            }
            Event::Start(Tag::BlockQuote(_)) => {
                doc.flush();
                doc.quote += 1;
            }
            Event::Start(Tag::List(start)) => {
                doc.flush();
                doc.lists.push(start);
            }
            Event::Start(Tag::Item) => {
                doc.flush();
                let prefix = match doc.lists.last_mut() {
                    Some(Some(next)) => {
                        let prefix = format!("{next}.  ");
                        *next += 1;
                        prefix
                    }
                    _ => "•  ".into(),
                };
                doc.push(&prefix, false);
            }
            Event::Start(Tag::CodeBlock(which)) => {
                doc.flush();
                doc.code = Some(match which {
                    CodeBlockKind::Indented => String::new(),
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                });
            }
            Event::Start(Tag::Table(_)) => {
                doc.flush();
                doc.table = Some(Vec::new());
            }
            Event::Start(Tag::Strong) => doc.bold = true,
            Event::Start(Tag::Emphasis) => doc.italic = true,
            Event::Start(Tag::Strikethrough) => doc.strike = true,
            Event::Start(Tag::Link { dest_url, .. }) => {
                if web_link(&dest_url) || (artifact && file_link(&dest_url).is_some()) {
                    doc.link = Some(dest_url.into_string());
                }
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                doc.flush();
                doc.image = Some(dest_url.into_string());
            }
            Event::End(TagEnd::Image) => {
                if let Some(source) = doc.image.take() {
                    let alt = std::mem::take(&mut doc.line).text;
                    doc.blocks.push(Block::Image { alt, source });
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                doc.flush();
                doc.heading = 0;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                doc.flush();
                doc.quote = doc.quote.saturating_sub(1);
            }
            Event::End(TagEnd::List(_)) => {
                doc.flush();
                doc.lists.pop();
            }
            Event::End(TagEnd::Paragraph | TagEnd::Item | TagEnd::CodeBlock) => doc.flush(),
            Event::End(TagEnd::TableCell) => doc.cells.push(std::mem::take(&mut doc.line)),
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                if let Some(rows) = &mut doc.table {
                    rows.push(std::mem::take(&mut doc.cells));
                }
            }
            Event::End(TagEnd::Table) => {
                if let Some(rows) = doc.table.take() {
                    doc.blocks.push(Block::Table(rows));
                }
            }
            Event::End(TagEnd::Strong) => doc.bold = false,
            Event::End(TagEnd::Emphasis) => doc.italic = false,
            Event::End(TagEnd::Strikethrough) => doc.strike = false,
            Event::End(TagEnd::Link) => doc.link = None,
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                doc.push(&text, false)
            }
            Event::Code(text) => {
                let link = artifact && doc.link.is_none() && file_link(&text).is_some();
                if link {
                    doc.link = Some(text.to_string());
                }
                doc.push(&text, true);
                if link {
                    doc.link = None;
                }
            }
            Event::SoftBreak => doc.push(if artifact { "\n" } else { " " }, false),
            Event::HardBreak => doc.push("\n", false),
            Event::Rule => {
                doc.flush();
                doc.blocks.push(Block::Rule);
            }
            Event::TaskListMarker(checked) => doc.push(if checked { "☑ " } else { "☐ " }, false),
            _ => {}
        }
    }
    doc.flush();
    doc.blocks
}

fn line(
    text: &Line,
    id: String,
    app: &AppHandle,
    files: Option<(&str, &WeakEntity<Workspace>)>,
    selectable: Option<(&selection::Source, selection::Part)>,
) -> gpui::AnyElement {
    let highlights = selectable.map_or_else(
        || text.runs.clone(),
        |(source, part)| source.highlights(part, &text.text, &text.runs),
    );
    let styled = StyledText::new(text.text.clone())
        .with_highlights(highlights)
        .with_font_family_overrides(
            text.monospace
                .iter()
                .cloned()
                .map(|range| (range, "Consolas".into())),
        );
    let layout = styled.layout().clone();
    let element = if text.links.is_empty() {
        styled.into_any_element()
    } else {
        let (ranges, urls): (Vec<_>, Vec<_>) = text.links.iter().cloned().unzip();
        let app = app.clone();
        let files = files.map(|(cwd, workspace)| (cwd.to_owned(), workspace.clone()));
        let selection = selectable.map(|(source, _)| source.clone());
        InteractiveText::new(id, styled)
            .on_click(ranges, move |index, _, cx| {
                if selection.as_ref().is_some_and(selection::Source::has_range) {
                    return;
                }
                if let Some(url) = urls.get(index) {
                    if web_link(url) {
                        let _ = app.opener().open_url(url, None::<&str>);
                    } else if let Some((cwd, workspace)) = &files {
                        if let Some((path, location)) = file_link(url) {
                            if (cwd.is_empty() || cwd == "~")
                                && !std::path::Path::new(&path).is_absolute()
                            {
                                return;
                            }
                            if let Some(path) = resolve_path(&path, cwd) {
                                let _ = workspace
                                    .update(cx, |view, cx| view.open_file_at(path, location, cx));
                            }
                        }
                    }
                }
            })
            .into_any_element()
    };
    if let Some((source, part)) = selectable {
        return source
            .text_element(part, layout, element)
            .into_any_element();
    }
    element
}

pub(super) fn markdown(cache: &Cache, key: &str, text: &str, app: &AppHandle) -> Div {
    markdown_view(cache.markdown(key, text, false), key, app, None, None)
}

pub(super) fn artifact_markdown(
    cache: &Cache,
    key: &str,
    text: &str,
    cwd: Option<&str>,
    app: &AppHandle,
    workspace: &WeakEntity<Workspace>,
) -> Div {
    markdown_view(
        cache.markdown(key, text, true),
        key,
        app,
        Some((cwd.unwrap_or_default(), workspace)),
        None,
    )
}

fn markdown_view(
    document: Rc<Vec<Block>>,
    key: &str,
    app: &AppHandle,
    files: Option<(&str, &WeakEntity<Workspace>)>,
    selectable: Option<&selection::Source>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .min_w_0()
        .children(document.iter().enumerate().map(|(index, block)| {
            let id = format!("{key}-{index}");
            match block {
                Block::Text {
                    text,
                    heading,
                    quote,
                    indent,
                } => div()
                    .pl(px((*indent).min(6) as f32 * 12.))
                    .when(*quote, |view| {
                        view.border_l_2()
                            .border_color(rgb(0x5c6470))
                            .pl_3()
                            .text_color(rgb(0xb8b8b8))
                    })
                    .when(*heading != 0, |view| {
                        view.text_size(super::theme::font_px(if *heading <= 2 { 19. } else { 15. }))
                            .font_weight(FontWeight::BOLD)
                            .text_color(super::theme::syntax("heading", 0xf9a8c9))
                    })
                    .child(line(
                        text,
                        id,
                        app,
                        files,
                        selectable.map(|source| (source, selection::Part::block(index))),
                    )),
                Block::Rule => div().h(px(1.)).bg(rgb(0x343434)).my_1(),
                Block::Image { alt, source } => {
                    if source.starts_with("/note-assets/") {
                        if let Ok(path) =
                            crate::notes::notes_image_path(app.clone(), source.clone())
                        {
                            return div().max_h(px(370.)).w_full().child(
                                img(PathBuf::from(path))
                                    .w_full()
                                    .max_h(px(350.))
                                    .object_fit(gpui::ObjectFit::Contain),
                            );
                        }
                    }
                    let label = if alt.is_empty() {
                        "Image".into()
                    } else {
                        alt.clone()
                    };
                    div().text_sm().text_color(rgb(0xa1a1a1)).child(label)
                }
                Block::Code { language, text } => {
                    let contents = text.clone();
                    let body = text.trim_end_matches('\n');
                    let styled = StyledText::new(body.to_owned());
                    let code = if let Some(source) = selectable {
                        let part = selection::Part::block(index);
                        let layout = styled.layout().clone();
                        source
                            .text_element(
                                part,
                                layout,
                                styled
                                    .with_highlights(source.highlights(part, body, &[]))
                                    .into_any_element(),
                            )
                            .into_any_element()
                    } else {
                        styled.into_any_element()
                    };
                    div()
                        .min_w_0()
                        .rounded_md()
                        .bg(rgb(0x202020))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .text_sm()
                                .text_color(rgb(0xaaaaaa))
                                .child(if language.is_empty() {
                                    "Code".to_owned()
                                } else {
                                    language.clone()
                                })
                                .child(
                                    control(format!("copy-{id}")).py_1().child("Copy").on_click(
                                        move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                contents.clone(),
                                            ));
                                        },
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .id(format!("code-{id}"))
                                .overflow_x_scroll()
                                .px_3()
                                .pb_2()
                                .whitespace_nowrap()
                                .font_family("Consolas")
                                .text_size(super::theme::font_px(13.))
                                .child(code),
                        )
                }
                Block::Table(rows) => div()
                    .border_1()
                    .border_color(rgb(0x363636))
                    .rounded_md()
                    .children(rows.iter().enumerate().map(|(row, cells)| {
                        div()
                            .flex()
                            .border_b_1()
                            .border_color(rgb(0x363636))
                            .when(row == 0, |row| {
                                row.bg(rgb(0x252525)).font_weight(FontWeight::BOLD)
                            })
                            .children(cells.iter().enumerate().map(|(column, cell)| {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .border_r_1()
                                    .border_color(rgb(0x363636))
                                    .child(line(
                                        cell,
                                        format!("{id}-{row}-{column}"),
                                        app,
                                        files,
                                        selectable.map(|source| {
                                            (
                                                source,
                                                selection::Part {
                                                    block: index,
                                                    row,
                                                    column,
                                                },
                                            )
                                        }),
                                    ))
                            }))
                    })),
            }
        }))
}

pub(super) fn stored_message(
    cache: &Cache,
    key: &str,
    block: &Value,
    cwd: &str,
    app: &AppHandle,
    workspace: &WeakEntity<Workspace>,
    session: &str,
    notes_enabled: bool,
) -> Div {
    if block["internal"].as_bool() == Some(true) {
        return div().h_0();
    }
    let text = block["text"].as_str().unwrap_or_default();
    let role = block["role"].as_str().unwrap_or_default();
    let review = &block["secondOpinion"];
    if role == "user" && review["kind"] != "handoff" {
        if let (Some(from), Some(to)) = (review["from"].as_str(), review["to"].as_str()) {
            use super::navigation::provider_name;
            return row("Second opinion").child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x202020))
                    .child(format!("{} → {}", provider_name(from), provider_name(to)))
                    .when_some(
                        review["request"]
                            .as_str()
                            .filter(|request| !request.is_empty()),
                        |view, request| view.child(div().text_sm().child(request.to_owned())),
                    )
                    .when_some(
                        review["files"].as_u64().filter(|files| *files > 0),
                        |view, files| {
                            view.child(div().text_xs().child(format!(
                                "{files} edited {}",
                                if files == 1 { "file" } else { "files" }
                            )))
                        },
                    ),
            );
        }
    }
    if role == "handoff" {
        let name = |side: &str| {
            block["handoff"][side]
                .as_str()
                .map(super::navigation::provider_name)
                .unwrap_or("Assistant")
        };
        let restarting = block["handoff"]["from"].is_string()
            && block["handoff"]["from"] == block["handoff"]["to"];
        return row(if restarting {
            "Continued with context"
        } else {
            "Handoff"
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .bg(rgb(0x202020))
                .rounded_md()
                .child(if restarting {
                    name("to").to_owned()
                } else {
                    format!("{} → {}", name("from"), name("to"))
                })
                .when(!text.is_empty(), |view| {
                    view.child(div().text_sm().child(text.to_owned()))
                }),
        );
    }
    if role == "tasks" {
        if let Some(list) = super::tasks::render(&block["taskList"]) {
            return div()
                .w_full()
                .max_w(px(800.))
                .mx_auto()
                .px_4()
                .py_2()
                .child(list);
        }
    }
    let attachments = block["attachments"].as_array();
    let note = &block["noteCard"];
    let note_id = note["id"].as_str();
    let activity_id = format!("{session}-{}", block["id"].as_str().unwrap_or(key));
    if role == "tool" {
        return tool_activity(cache, &activity_id, block, cwd, workspace);
    }
    if text.is_empty() && attachments.is_none_or(Vec::is_empty) && note_id.is_none() {
        return div().h_0();
    }
    let label = match role {
        "user" => "You",
        "assistant" => "Assistant",
        "reasoning" => "Reasoning",
        "plan" => "Plan",
        "approval" => "Approval",
        "status" => "Assistant",
        _ => "Session",
    };
    if role == "reasoning" && !cache.activity_is_open(&activity_id) {
        return row("Reasoning").child(activity_control(
            cache,
            &activity_id,
            "Show reasoning",
            workspace,
        ));
    }
    let row = if text.is_empty() {
        row(label)
    } else if matches!(role, "user" | "assistant" | "reasoning" | "plan") {
        let document = if role == "user" {
            Rc::new(vec![Block::Text {
                text: Line {
                    text: text.to_owned(),
                    ..Line::default()
                },
                heading: 0,
                quote: false,
                indent: 0,
            }])
        } else {
            cache.markdown(key, text, false)
        };
        let owner = block["id"].as_str().unwrap_or(key);
        let source = selection::Source::new(
            cache.1.clone(),
            document.clone(),
            owner,
            session,
            notes_enabled,
            workspace.clone(),
        );
        row(label)
            .when(role == "reasoning", |row| {
                row.child(activity_control(
                    cache,
                    &activity_id,
                    "Hide reasoning",
                    workspace,
                ))
            })
            .child(source.wrap(markdown_view(
                document,
                key,
                app,
                Some((cwd, workspace)),
                Some(&source),
            )))
    } else {
        message(cache, key, label, text, app)
    };
    row.when_some(note_id, |row, id| {
        let id = id.to_owned();
        let workspace = workspace.clone();
        let title = note["title"].as_str().unwrap_or("Note").to_owned();
        row.child(
            control(format!("open-stored-note-{key}"))
                .p_1()
                .text_xs()
                .child(title)
                .on_click(move |_, _, cx| {
                    let _ = workspace.update(cx, |view, cx| view.jump_to_note(id.clone(), cx));
                }),
        )
    })
    .when_some(attachments, |row, attachments| {
        row.child(
            div().flex().flex_wrap().gap_1().pt_2().children(
                attachments
                    .iter()
                    .enumerate()
                    .filter_map(|(index, attachment)| {
                        let name = attachment["name"].as_str()?.to_owned();
                        let workspace = workspace.clone();
                        let path = attachment["path"]
                            .as_str()
                            .and_then(|path| resolve_path(path, cwd));
                        let folder = attachment["mimeType"] == "inode/directory";
                        let chip = div()
                            .rounded_md()
                            .bg(rgb(0x2b2b2b))
                            .px_2()
                            .py_1()
                            .text_size(super::theme::font_px(12.));
                        Some(match path {
                            Some(path) => chip.child(
                                control(format!("attachment-{key}-{index}"))
                                    .py_1()
                                    .px_1()
                                    .child(name)
                                    .on_click(move |_, _, cx| {
                                        let _ = workspace.update(cx, |view, cx| {
                                            if folder {
                                                view.reveal_file(path.clone(), cx);
                                            } else {
                                                view.preview_attachment(path.clone(), cx);
                                            }
                                        });
                                    }),
                            ),
                            None => chip.child(name),
                        })
                    }),
            ),
        )
    })
}

fn activity_control(
    cache: &Cache,
    id: &str,
    label: &'static str,
    view: &WeakEntity<Workspace>,
) -> gpui::Stateful<Div> {
    let cache = cache.clone();
    let key = id.to_owned();
    let view = view.clone();
    control(format!("activity-{id}"))
        .p_1()
        .text_xs()
        .child(label)
        .on_click(move |_, _, cx| {
            cache.toggle_activity(&key);
            let _ = view.update(cx, |_, cx| cx.notify());
        })
}

fn tool_activity(
    cache: &Cache,
    id: &str,
    block: &Value,
    cwd: &str,
    view: &WeakEntity<Workspace>,
) -> Div {
    let tool = &block["tool"];
    let preview = &tool["preview"];
    let title = tool["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .or_else(|| {
            block["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
        })
        .unwrap_or("Tool call");
    let status = match tool["status"].as_str() {
        Some("running" | "in_progress") => "Running",
        Some("completed" | "success" | "accepted") => "Completed",
        Some("error" | "failed" | "rejected") => "Failed",
        Some("cancelled" | "canceled") => "Cancelled",
        Some("pending" | "requested") => "Pending",
        _ => "",
    };
    let open = cache.activity_is_open(id);
    let path = preview["path"]
        .as_str()
        .or_else(|| tool["paths"].as_array()?.first()?.as_str());
    let detail = tool["detail"]
        .as_str()
        .or_else(|| block["text"].as_str())
        .filter(|detail| *detail != title && !detail.trim().is_empty());
    let output = preview["output"]
        .as_str()
        .filter(|output| Some(*output) != detail && !output.trim().is_empty());
    let lines = preview["lines"]
        .as_array()
        .filter(|lines| !lines.is_empty());
    let has_details = detail.is_some() || output.is_some() || lines.is_some();
    row("Tool").child(
        div()
            .p_2()
            .bg(rgb(0x202020))
            .rounded_md()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(div().flex_1().min_w_0().truncate().child(title.to_owned()))
                    .when(!status.is_empty(), |bar| {
                        bar.child(div().text_xs().text_color(rgb(0xa5a5a5)).child(status))
                    })
                    .when_some(
                        path.and_then(|path| resolve_path(path, cwd)),
                        |bar, path| {
                            let view = view.clone();
                            bar.child(
                                control(format!("tool-open-{id}"))
                                    .p_1()
                                    .text_xs()
                                    .child("Open file")
                                    .on_click(move |_, _, cx| {
                                        let _ = view.update(cx, |view, cx| {
                                            view.open_file(path.clone(), cx)
                                        });
                                    }),
                            )
                        },
                    )
                    .when(has_details, |bar| {
                        bar.child(activity_control(
                            cache,
                            id,
                            if open { "Hide details" } else { "Show details" },
                            view,
                        ))
                    }),
            )
            .when(open && has_details, |card| {
                card.child(
                    div()
                        .id(format!("tool-details-{id}"))
                        .max_h(px(220.))
                        .overflow_scroll()
                        .p_2()
                        .font_family("Consolas")
                        .text_size(super::theme::font_px(12.))
                        .text_color(rgb(0xb6b6b6))
                        .children(
                            detail
                                .into_iter()
                                .chain(output)
                                .map(|text| div().whitespace_nowrap().child(text.to_owned())),
                        )
                        .when_some(lines, |contents, lines| {
                            contents.children(lines.iter().filter_map(|line| {
                                let text = line["text"].as_str()?;
                                let (marker, color) = match line["kind"].as_str() {
                                    Some("add") => ("+", 0x9cd3a0),
                                    Some("del") => ("-", 0xe39e9a),
                                    _ => (" ", 0xb6b6b6),
                                };
                                Some(
                                    div()
                                        .whitespace_nowrap()
                                        .text_color(rgb(color))
                                        .child(format!("{marker} {text}")),
                                )
                            }))
                        }),
                )
            }),
    )
}

fn resolve_path(path: &str, cwd: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let expanded = crate::fs::expand_home(path);
    if expanded.is_absolute() {
        return Some(crate::fs::path_to_js(&expanded));
    }
    Some(crate::fs::path_to_js(
        &crate::fs::expand_home(cwd).join(expanded),
    ))
}

fn web_link(target: &str) -> bool {
    url::Url::parse(target)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

fn numeric_suffix(path: &str) -> Option<(&str, usize)> {
    let (path, number) = path.rsplit_once(':')?;
    let number = number.parse::<usize>().ok().filter(|number| *number > 0)?;
    Some((path, number))
}

fn file_link(target: &str) -> Option<(String, Option<(usize, usize)>)> {
    let target = target.trim();
    let (path, fragment) = target.split_once('#').unwrap_or((target, ""));
    let mut location = fragment
        .strip_prefix('L')
        .and_then(|fragment| fragment.split('-').next())
        .and_then(|line| line.parse::<usize>().ok())
        .filter(|line| *line > 0)
        .map(|line| (line, 1));
    let path = if location.is_none() {
        if let Some((stem, number)) = numeric_suffix(path) {
            if let Some((stem, line)) = numeric_suffix(stem) {
                location = Some((line, number));
                stem
            } else {
                location = Some((number, 1));
                stem
            }
        } else {
            path
        }
    } else {
        path
    };
    let path = if path.starts_with("file://") {
        let url = url::Url::parse(path).ok()?;
        if url.host_str().is_some_and(|host| host != "localhost") {
            return None;
        }
        crate::fs::path_to_js(&url.to_file_path().ok()?)
    } else {
        percent_encoding::percent_decode_str(path)
            .decode_utf8()
            .ok()?
            .replace('\\', "/")
    };
    let path = if path.as_bytes().get(2) == Some(&b':') && path.starts_with('/') {
        &path[1..]
    } else {
        &path
    };
    let drive =
        path.as_bytes().get(1..3) == Some(b":/") && path.as_bytes()[0].is_ascii_alphabetic();
    if path.is_empty()
        || path == "."
        || path.starts_with("//")
        || path.starts_with('?')
        || path.contains('\0')
        || (path.contains(':') && !drive)
    {
        return None;
    }
    let looks_like_file = path.contains('/')
        || ["dockerfile", "makefile", "gemfile", "license"]
            .iter()
            .any(|name| path.eq_ignore_ascii_case(name))
        || path.rsplit_once('.').is_some_and(|(_, extension)| {
            (1..=12).contains(&extension.len())
                && extension.as_bytes()[0].is_ascii_alphabetic()
                && extension
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+')
        });
    looks_like_file.then(|| (path.to_owned(), location))
}

fn message(cache: &Cache, key: &str, role: &str, text: &str, app: &AppHandle) -> Div {
    row(role).when(!text.is_empty(), |row| {
        if matches!(role, "Assistant" | "Plan" | "Session") {
            row.child(markdown(cache, key, text, app))
        } else {
            row.child(div().child(text.to_owned()))
        }
    })
}

fn row(role: &str) -> Div {
    div()
        .w_full()
        .max_w(px(800.))
        .mx_auto()
        .px_4()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .rounded_md()
        .when(role == "You", |row| row.bg(rgb(0x222222)))
        .text_size(super::theme::font_px(14.))
        .line_height(px(20.))
        .child(
            div()
                .text_size(super::theme::font_px(11.))
                .text_color(rgb(0xa1a1a1))
                .child(role.to_owned()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_visible_markdown_without_turning_other_schemes_into_links() {
        let blocks = parse("## Title\n\n**Bold** [docs](https://example.org) [local](file:///tmp/example)\n\n```rust\nfn main() {}\n```\n\n| A | B |\n| - | - |\n| 1 | 2 |", false);
        assert!(matches!(&blocks[0], Block::Text { heading: 2, .. }));
        let Block::Text { text, .. } = &blocks[1] else {
            panic!("expected paragraph")
        };
        assert_eq!(text.links.len(), 1);
        assert!(text
            .runs
            .iter()
            .any(|(_, style)| style.font_weight == Some(FontWeight::BOLD)));
        assert!(
            matches!(&blocks[2], Block::Code { language, text } if language == "rust" && text == "fn main() {}\n")
        );
        assert!(
            matches!(&blocks[3], Block::Table(rows) if rows.len() == 2 && rows[1][0].text == "1")
        );
    }

    #[test]
    fn artifact_links_keep_line_numbers_and_reject_unc_and_script_urls() {
        assert_eq!(
            file_link("src/main%20file.rs#L8-L12"),
            Some(("src/main file.rs".into(), Some((8, 1))))
        );
        assert_eq!(
            file_link("C:/repo/src/lib.rs:9:4"),
            Some(("C:/repo/src/lib.rs".into(), Some((9, 4))))
        );
        assert_eq!(file_link("%5c%5cserver%5cshare%5cfile.txt"), None);
        assert_eq!(file_link("javascript:alert(1)"), None);
    }
}
