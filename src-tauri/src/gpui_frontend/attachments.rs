use std::{collections::HashSet, path::Path};

use super::theme::rgb;
use base64::{engine::general_purpose::STANDARD, Engine};
use gpui::{div, prelude::*, px, ClipboardEntry, Context, Div, Image, PathPromptOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

use super::{control, Workspace};
use crate::fs;

const MAX_FILES: usize = 20;
const DIRECTORY_MIME: &str = "inode/directory";

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Attachment {
    id: String,
    pub(super) name: String,
    kind: String,
    mime_type: String,
    size: u64,
    pub(super) path: String,
}

#[derive(Clone)]
pub(super) struct Paste {
    pub(super) paths: Vec<String>,
    pub(super) images: Vec<Image>,
}

impl Paste {
    pub(super) fn from_clipboard(item: &gpui::ClipboardItem) -> Option<Self> {
        let mut paths = Vec::new();
        let mut images = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::ExternalPaths(files) => {
                    paths.extend(files.paths().iter().map(|path| fs::path_to_js(path)));
                }
                ClipboardEntry::Image(image) => images.push(image.clone()),
                ClipboardEntry::String(_) => {}
            }
        }
        if !paths.is_empty() {
            images.clear();
        }
        paths.truncate(MAX_FILES);
        images.truncate(MAX_FILES);
        (!paths.is_empty() || !images.is_empty()).then_some(Self { paths, images })
    }

    fn paths(paths: Vec<String>) -> Self {
        Self {
            paths,
            images: Vec::new(),
        }
    }
}

impl Attachment {
    fn from_path(info: fs::PathInfo) -> Option<Self> {
        if matches!(
            info.name.to_ascii_lowercase().as_str(),
            ".ds_store" | "thumbs.db" | "desktop.ini"
        ) {
            return None;
        }
        let mime_type = if info.is_dir {
            DIRECTORY_MIME
        } else {
            file_mime(&info.name)
        };
        let kind = if mime_type.starts_with("image/") {
            "image"
        } else if mime_type.starts_with("audio/") {
            "audio"
        } else {
            "file"
        };
        Some(Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: info.name,
            kind: kind.into(),
            mime_type: mime_type.into(),
            size: info.size,
            path: info.path,
        })
    }

    fn is_vision_image(&self) -> bool {
        matches!(
            self.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        )
    }

    fn uri(&self) -> Option<String> {
        Url::from_file_path(Path::new(&self.path))
            .ok()
            .map(String::from)
    }

    fn path_text(&self) -> String {
        let prefix = if self.mime_type == DIRECTORY_MIME {
            "Attached folder (list or read the files inside from this path)"
        } else {
            "Attached file (read from disk)"
        };
        format!("{prefix}: {}", json!(self.path))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Prompt {
    pub(super) text: String,
    pub(super) attachments: Vec<Attachment>,
    #[serde(default)]
    pub(super) note: Option<super::notebook::Card>,
    #[serde(default)]
    pub(super) planning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) approved_plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) build_target: Option<super::models::Recent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) second_opinion: Option<Value>,
    #[serde(skip)]
    pub(super) rewrite: Option<super::edit_turn::Target>,
    #[serde(skip)]
    pub(super) handoff: Option<super::handoff::Brief>,
    #[serde(skip)]
    pub(super) mention_index: Option<std::sync::Arc<super::mentions::Index>>,
    #[serde(skip)]
    pub(super) referenced_notes: Vec<super::notebook::Card>,
}

impl Prompt {
    pub(super) fn compacts_context(&self) -> bool {
        !self.planning
            && self.rewrite.is_none()
            && self.approved_plan.is_none()
            && self.note.is_none()
            && self.attachments.is_empty()
            && self.text.trim().eq_ignore_ascii_case("/compact")
    }

    pub(super) async fn load_note_mentions(&mut self, app: tauri::AppHandle) {
        use tauri::Manager;
        let mut slugs = Vec::new();
        for word in self.text.split_whitespace() {
            let Some(mention) = word.strip_prefix("@note/") else {
                continue;
            };
            let end = mention
                .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
                .unwrap_or(mention.len());
            let slug = &mention[..end];
            if !slug.is_empty() && !slugs.iter().any(|candidate| candidate == slug) {
                slugs.push(slug.to_owned());
            }
            if slugs.len() == 8 {
                break;
            }
        }
        if slugs.is_empty() {
            return;
        }
        let explicit = self.note.as_ref().map(|note| note.id.clone());
        let result =
            tauri::async_runtime::spawn_blocking(move || crate::notes::notes_list(app.state()))
                .await;
        let Ok(Ok(notes)) = result else { return };
        self.referenced_notes = slugs
            .iter()
            .filter_map(|slug| {
                let note = notes
                    .iter()
                    .find(|note| &note.slug == slug && explicit.as_ref() != Some(&note.id))?;
                Some(super::notebook::Card {
                    id: note.id.clone(),
                    slug: note.slug.clone(),
                    title: note.title.clone(),
                    source_cwd: note.source_cwd.clone(),
                    body: note.body.clone(),
                })
            })
            .collect();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attachments.is_empty() && self.note.is_none()
    }

    fn message_text(&self) -> String {
        let mut text = self.text.clone();
        let notes = self.note.iter().chain(&self.referenced_notes);
        if self.note.is_some() || !self.referenced_notes.is_empty() {
            if text.is_empty() {
                text = "Use this note.".into();
            }
            text.push_str("\n\n---\n");
            for note in notes {
                let title = note.title.trim();
                let title = if title.is_empty() { "Untitled" } else { title };
                text.push_str(&format!(
                    "Referenced note {}:\n\n{}\n",
                    json!(title),
                    note.body.trim()
                ));
            }
        }
        if let Some(handoff) = &self.handoff {
            text = handoff.wrap(&text);
        }
        if self.planning {
            super::planning::instruction(&text)
        } else {
            text
        }
    }

    pub(super) fn codex(&self) -> Vec<Value> {
        let mut parts = text_parts(&self.message_text());
        parts.extend(self.attachments.iter().map(|file| {
            if file.is_vision_image() {
                json!({"type":"localImage","path":file.path})
            } else {
                json!({"type":"text","text":file.path_text()})
            }
        }));
        parts
    }

    pub(super) async fn claude(&self) -> Vec<Value> {
        let mut parts = text_parts(&self.message_text());
        let mut budget = fs::MAX_ATTACHMENT_EMBED_BYTES;
        for file in &self.attachments {
            let part = if let Some(data) = read_image(file, &mut budget).await {
                json!({"type":"image","source":{"type":"base64","media_type":file.mime_type,"data":data}})
            } else {
                json!({"type":"text","text":file.path_text()})
            };
            parts.push(part);
        }
        parts
    }

    pub(super) async fn acp(&self) -> Vec<Value> {
        let mut parts = text_parts(&self.message_text());
        let mut budget = fs::MAX_ATTACHMENT_EMBED_BYTES;
        for file in &self.attachments {
            let uri = file.uri();
            let part = if let Some(data) = read_image(file, &mut budget).await {
                let mut image = json!({"type":"image","mimeType":file.mime_type,"data":data});
                if let Some(uri) = uri {
                    image["uri"] = json!(uri);
                }
                image
            } else if let Some(uri) = uri.filter(|_| file.mime_type != DIRECTORY_MIME) {
                json!({"type":"resource_link","uri":uri,"name":file.name,"mimeType":file.mime_type,"size":file.size})
            } else {
                json!({"type":"text","text":file.path_text()})
            };
            parts.push(part);
        }
        parts
    }

    pub(super) fn paths(&self) -> String {
        let mut text = self.message_text();
        for file in &self.attachments {
            append_path(&mut text, file);
        }
        text
    }

    pub(super) async fn pi(&self) -> Value {
        let mut text = self.message_text();
        let mut images = Vec::new();
        let mut budget = fs::MAX_ATTACHMENT_EMBED_BYTES;
        for file in &self.attachments {
            if let Some(data) = read_image(file, &mut budget).await {
                images.push(json!({"type":"image","data":data,"mimeType":file.mime_type}));
            } else {
                append_path(&mut text, file);
            }
        }
        let mut prompt = json!({"type":"prompt","message":text});
        if !images.is_empty() {
            prompt["images"] = json!(images);
        }
        prompt
    }

    pub(super) fn opencode(&self) -> Vec<Value> {
        let mut parts = text_parts(&self.message_text());
        parts.extend(self.attachments.iter().map(|file| {
            if let Some(url) = file.uri() {
                json!({"type":"file","url":url,"filename":file.name,"mime":file.mime_type})
            } else {
                json!({"type":"text","text":file.path_text()})
            }
        }));
        parts
    }
}

fn text_parts(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({"type":"text","text":text})]
    }
}

fn append_path(text: &mut String, file: &Attachment) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&file.path_text());
}

async fn read_image(file: &Attachment, budget: &mut u64) -> Option<String> {
    if !file.is_vision_image() || file.size == 0 || file.size > *budget {
        return None;
    }
    let encoded = fs::read_file_base64(file.path.clone()).await.ok()?;
    let bytes = (encoded.len() / 4 * 3).saturating_sub(
        encoded
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'=')
            .count(),
    ) as u64;
    *budget = budget.checked_sub(bytes)?;
    Some(encoded)
}

fn file_mime(name: &str) -> &'static str {
    match name
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpeg" | "jpg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "pnm" => "image/x-portable-anymap",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "yml" | "yaml" => "text/yaml",
        "toml" => "application/toml",
        "rtf" => "application/rtf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "txt" | "ts" | "tsx" | "jsx" | "rs" | "py" | "go" | "java" | "kt" | "swift" | "c"
        | "cc" | "cpp" | "h" | "hpp" | "cs" | "rb" | "php" | "sh" | "zsh" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn collect(paste: Paste) -> (Vec<Attachment>, Option<String>) {
    let had_paths = !paste.paths.is_empty();
    let mut files: Vec<_> = fs::inspect_paths(paste.paths)
        .into_iter()
        .filter_map(Attachment::from_path)
        .collect();
    let mut error =
        (had_paths && files.is_empty()).then(|| "The selected files could not be attached".into());
    for image in paste.images {
        if image.bytes.is_empty() || image.bytes.len() as u64 > fs::MAX_ATTACHMENT_EMBED_BYTES {
            error = Some("Pasted images must be between 1 byte and 20 MB".into());
            continue;
        }
        let name = format!("image.{}", image.format.extension());
        let encoded = STANDARD.encode(&image.bytes);
        match tauri::async_runtime::block_on(fs::write_attachment(name.clone(), encoded)) {
            Ok(path) => {
                if let Some(mut file) = fs::inspect_paths(vec![path])
                    .into_iter()
                    .next()
                    .and_then(Attachment::from_path)
                {
                    file.name = name;
                    files.push(file);
                }
            }
            Err(message) => error = Some(message),
        }
    }
    (files, error)
}

fn path_key(path: &str) -> String {
    path.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

impl Workspace {
    pub(super) fn pick_attachments(
        &mut self,
        session: String,
        directory: bool,
        cx: &mut Context<Self>,
    ) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: !directory,
            directories: directory,
            multiple: true,
            prompt: Some(if directory {
                "Attach folders".into()
            } else {
                "Attach files".into()
            }),
        });
        cx.spawn(async move |view, cx| {
            let Ok(Ok(Some(paths))) = selection.await else {
                return;
            };
            let paths = paths
                .iter()
                .map(|path| fs::path_to_js(path))
                .take(MAX_FILES)
                .collect();
            let _ = view.update(cx, |view, cx| {
                view.add_attachments(session, Paste::paths(paths), cx)
            });
        })
        .detach();
    }

    pub(super) fn drop_attachments(
        &mut self,
        session: String,
        paths: &gpui::ExternalPaths,
        cx: &mut Context<Self>,
    ) {
        let paths = paths
            .paths()
            .iter()
            .map(|path| fs::path_to_js(path))
            .take(MAX_FILES)
            .collect();
        self.add_attachments(session, Paste::paths(paths), cx);
    }

    pub(super) fn add_attachments(
        &mut self,
        session: String,
        paste: Paste,
        cx: &mut Context<Self>,
    ) {
        if !self
            .session_cache
            .get(&session)
            .is_some_and(|record| record.harness != "fx")
        {
            return;
        }
        *self.attachment_tasks.entry(session.clone()).or_default() += 1;
        let job = cx
            .background_executor()
            .spawn(async move { collect(paste) });
        cx.spawn(async move |view, cx| {
            let (added, error) = job.await;
            let _ = view.update(cx, |view, cx| {
                if let Some(pending) = view.attachment_tasks.get_mut(&session) {
                    *pending -= 1;
                    if *pending == 0 {
                        view.attachment_tasks.remove(&session);
                    }
                }
                let files = view.draft_attachments.entry(session).or_default();
                let mut seen: HashSet<_> = files.iter().map(|file| path_key(&file.path)).collect();
                for file in added {
                    if files.len() >= MAX_FILES {
                        view.error = Some("A message can have up to 20 attachments".into());
                        break;
                    }
                    if seen.insert(path_key(&file.path)) {
                        files.push(file);
                    }
                }
                if let Some(error) = error {
                    view.error = Some(error);
                }
                view.queue_layout_save(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn attachment_chips(&self, session: &str, cx: &mut Context<Self>) -> Div {
        let files = self.draft_attachments.get(session).into_iter().flatten();
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(files.map(|file| {
                let session = session.to_owned();
                let id = file.id.clone();
                let open = file.path.clone();
                let folder = file.mime_type == DIRECTORY_MIME;
                div()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x373737))
                    .child(
                        control(format!("preview-attachment-{id}"))
                            .p_1()
                            .max_w(px(190.))
                            .truncate()
                            .text_xs()
                            .child(file.name.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if folder {
                                    this.reveal_file(open.clone(), cx);
                                } else {
                                    this.preview_attachment(open.clone(), cx);
                                }
                            })),
                    )
                    .child(
                        control(format!("remove-attachment-{id}"))
                            .p_1()
                            .text_xs()
                            .aria_label("Remove attachment")
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(files) = this.draft_attachments.get_mut(&session) {
                                    files.retain(|file| file.id != id);
                                }
                                this.queue_layout_save(cx);
                                cx.notify();
                            })),
                    )
            }))
            .when(self.attachment_tasks.contains_key(session), |row| {
                row.child("Attaching…")
            })
    }
}
