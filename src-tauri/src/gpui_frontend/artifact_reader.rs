use std::{collections::HashSet, rc::Rc};

use gpui::{
    div, prelude::*, px, ClipboardItem, Context, CursorStyle, Div, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, PromptLevel, WeakEntity, Window,
};
use serde_json::Value;
use tauri::{AppHandle, EventId, Listener, Manager};

use super::{control, rich_text, theme::rgb, Workspace};
use crate::{artifacts, session_store};

const DEFAULT_WIDTH: f32 = 560.;
const DELETED: &str = "monocode:artifact-deleted";

pub(super) struct Reader {
    panel: Option<Panel>,
    width: Pixels,
    resize: Option<(Pixels, Pixels)>,
    request: u64,
    subscription: Option<(AppHandle, EventId)>,
}

struct Panel {
    id: String,
    document: Option<Result<Option<artifacts::Artifact>, String>>,
    deleting: bool,
    copied: bool,
    error: Option<String>,
}

impl Default for Reader {
    fn default() -> Self {
        Self {
            panel: None,
            width: px(DEFAULT_WIDTH),
            resize: None,
            request: 0,
            subscription: None,
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some((app, listener)) = self.subscription.take() {
            app.unlisten(listener);
        }
    }
}

impl Reader {
    pub(super) fn close(&mut self) -> bool {
        self.resize = None;
        self.panel.take().is_some()
    }

    pub(super) fn finish_resize(&mut self) -> bool {
        self.resize.take().is_some()
    }
}

impl Workspace {
    pub(super) fn watch_artifact_deletions(&mut self, cx: &mut Context<Self>) {
        let app = self.backend.clone();
        let (deleted, events) = async_channel::unbounded();
        let listener = app.listen(DELETED, move |event| {
            if let Ok(id) = serde_json::from_str::<String>(event.payload()) {
                let _ = deleted.try_send(id);
            }
        });
        self.artifacts.subscription = Some((app, listener));
        cx.spawn(async move |view, cx| {
            while let Ok(id) = events.recv().await {
                if view
                    .update(cx, |view, cx| view.artifact_deleted(&id, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    fn open_artifact(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .artifacts
            .panel
            .as_ref()
            .is_some_and(|panel| panel.id == id)
        {
            return;
        }
        self.beside = false;
        self.artifacts.resize = None;
        self.artifacts.panel = Some(Panel {
            id: id.to_owned(),
            document: None,
            deleting: false,
            copied: false,
            error: None,
        });
        self.queue_layout_save(cx);
        self.refresh_artifact(cx);
        cx.notify();
    }

    pub(super) fn refresh_artifact(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &self.artifacts.panel else {
            return;
        };
        if panel.deleting {
            return;
        }
        let id = panel.id.clone();
        let fetch = id.clone();
        self.artifacts.request += 1;
        let request = self.artifacts.request;
        self.request(
            move |app| Ok(artifacts::artifacts_get(app.state(), fetch)),
            move |this, document, _| {
                if this.artifacts.request == request {
                    if let Some(panel) =
                        this.artifacts.panel.as_mut().filter(|panel| panel.id == id)
                    {
                        panel.document = Some(document);
                    }
                }
            },
            cx,
        );
    }

    fn confirm_delete_artifact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self
            .artifacts
            .panel
            .as_ref()
            .filter(|panel| !panel.deleting)
        else {
            return;
        };
        let Some(Ok(Some(document))) = panel.document.as_ref() else {
            return;
        };
        let id = document.id.clone();
        let message = format!("Delete “{}”?", document.title);
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            None,
            &["Cancel", "Delete"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(answer.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| view.delete_artifact(id, cx));
            }
        })
        .detach();
    }

    fn delete_artifact(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(panel) = self
            .artifacts
            .panel
            .as_mut()
            .filter(|panel| panel.id == id && !panel.deleting)
        else {
            return;
        };
        panel.deleting = true;
        panel.error = None;
        let delete = id.clone();
        self.request(
            move |app| {
                Ok(artifacts::artifacts_delete(
                    app.clone(),
                    app.state(),
                    delete,
                ))
            },
            move |this, result, cx| match result {
                Ok(()) => this.artifact_deleted(&id, cx),
                Err(error) => {
                    if let Some(panel) =
                        this.artifacts.panel.as_mut().filter(|panel| panel.id == id)
                    {
                        panel.deleting = false;
                        panel.error = Some(error);
                    }
                }
            },
            cx,
        );
        cx.notify();
    }

    fn artifact_deleted(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .artifacts
            .panel
            .as_ref()
            .is_some_and(|panel| panel.id == id)
        {
            self.artifacts.close();
        }
        for record in self.session_cache.values_mut() {
            if references(&record.blocks, id) {
                remove_cards(&mut Rc::make_mut(record).blocks, id);
            }
        }
        for turn in self.turns.values_mut() {
            remove_cards(&mut turn.session.blocks, id);
        }
        for recovery in self.recoveries.values_mut() {
            remove_cards(&mut recovery.update.blocks, id);
        }
        self.session = self
            .requested_session
            .as_ref()
            .and_then(|id| self.session_cache.get(id))
            .cloned();
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn copy_artifact(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.artifacts.panel {
            if let Some(Ok(Some(document))) = &panel.document {
                cx.write_to_clipboard(ClipboardItem::new_string(document.body.clone()));
                panel.copied = true;
                cx.notify();
            }
        }
    }

    pub(super) fn move_artifact_sash(
        &mut self,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((start, width)) = self.artifacts.resize else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.artifacts.finish_resize();
            cx.notify();
            return;
        }
        let maximum = (window.viewport_size().width * 0.58)
            .min(px(840.))
            .max(px(360.));
        let width = (width + start - event.position.x).clamp(px(360.), maximum);
        if self.artifacts.width != width {
            self.artifacts.width = width;
            cx.notify();
        }
    }

    pub(super) fn artifact_reader_view(&self, cx: &Context<Self>) -> Option<Div> {
        let panel = self.artifacts.panel.as_ref()?;
        if self.show_notes || self.settings_open || self.nav.search.is_some() {
            return None;
        }
        let article = div()
            .id(format!("artifact-document-{}", panel.id))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_5()
            .py_4();
        let article = match &panel.document {
            None => article.child("Loading document…"),
            Some(Err(error)) => article.child(div().text_color(rgb(0xe39e9a)).child(error.clone())),
            Some(Ok(None)) => article.child("This document is no longer available."),
            Some(Ok(Some(document))) => article
                .child(
                    div()
                        .mb_1()
                        .text_size(super::theme::font_px(22.))
                        .child(document.title.clone()),
                )
                .child(
                    div()
                        .mb_4()
                        .text_xs()
                        .text_color(rgb(0xa1a1a1))
                        .child(updated(document.updated_at)),
                )
                .child(rich_text::artifact_markdown(
                    &self.rich_text,
                    &format!("artifact-body-{}", document.id),
                    &document.body,
                    document.source_cwd.as_deref(),
                    &self.backend,
                    &cx.entity().downgrade(),
                )),
        };
        let loaded = matches!(&panel.document, Some(Ok(Some(_))));
        Some(
            div()
                .relative()
                .w(self.artifacts.width)
                .max_w(gpui::relative(0.58))
                .flex_shrink_0()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(rgb(0x171717))
                .border_l_1()
                .border_color(rgb(0x303030))
                .child(
                    div()
                        .h(px(38.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_3()
                        .border_b_1()
                        .border_color(rgb(0x303030))
                        .child(div().flex_1().child("Document"))
                        .when(loaded, |bar| {
                            bar.child(
                                control("copy-artifact")
                                    .p_1()
                                    .text_xs()
                                    .child(if panel.copied { "Copied" } else { "Copy" })
                                    .on_click(cx.listener(|this, _, _, cx| this.copy_artifact(cx))),
                            )
                            .when(!panel.deleting, |bar| {
                                bar.child(
                                    control("delete-artifact")
                                        .p_1()
                                        .text_xs()
                                        .child("Delete")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_delete_artifact(window, cx)
                                        })),
                                )
                            })
                        })
                        .child(
                            control("close-artifact")
                                .p_1()
                                .text_xs()
                                .child("Close")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.artifacts.close();
                                    cx.notify();
                                })),
                        ),
                )
                .when_some(panel.error.as_ref(), |view, error| {
                    view.child(
                        div()
                            .px_3()
                            .py_1()
                            .text_xs()
                            .text_color(rgb(0xe39e9a))
                            .child(error.clone()),
                    )
                })
                .child(article)
                .child(
                    div()
                        .id("resize-artifact")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(4.))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .hover(|sash| sash.bg(rgb(0x444444)))
                        .when(self.artifacts.resize.is_some(), |sash| {
                            sash.bg(rgb(0x444444))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                if event.click_count == 2 {
                                    this.artifacts.width = px(DEFAULT_WIDTH);
                                    this.artifacts.resize = None;
                                } else {
                                    this.artifacts.resize =
                                        Some((event.position.x, this.artifacts.width));
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                ),
        )
    }
}

pub(super) fn cards(key: &str, block: &Value, workspace: &WeakEntity<Workspace>) -> Option<Div> {
    let cards = block["artifactCards"].as_array()?;
    let mut seen = HashSet::new();
    let cards: Vec<_> = cards
        .iter()
        .filter_map(|card| {
            let id = card["id"].as_str()?;
            let title = card["title"].as_str()?;
            if card["kind"] != "document"
                || session_store::validate_id(id, "artifact").is_err()
                || !seen.insert(id)
            {
                return None;
            }
            let id = id.to_owned();
            let workspace = workspace.clone();
            Some(
                control(format!("{key}-artifact-{id}"))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_1()
                    .p_2()
                    .border_1()
                    .border_color(rgb(0x363636))
                    .child(div().text_xs().text_color(rgb(0xa1a1a1)).child("Document"))
                    .child(
                        div()
                            .max_w(gpui::relative(1.))
                            .truncate()
                            .child(title.to_owned()),
                    )
                    .when_some(card["summary"].as_str(), |button, summary| {
                        button.child(
                            div()
                                .max_w(gpui::relative(1.))
                                .truncate()
                                .text_xs()
                                .child(summary.to_owned()),
                        )
                    })
                    .on_click(move |_, _, cx| {
                        let _ = workspace.update(cx, |view, cx| view.open_artifact(&id, cx));
                    }),
            )
        })
        .collect();
    (!cards.is_empty()).then(|| {
        div()
            .w_full()
            .max_w(px(800.))
            .mx_auto()
            .px_4()
            .py_1()
            .flex()
            .flex_col()
            .gap_1()
            .children(cards)
    })
}

fn references(blocks: &Value, id: &str) -> bool {
    blocks.as_array().into_iter().flatten().any(|block| {
        block["artifactCards"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|card| card["id"] == id)
    })
}

fn remove_cards(blocks: &mut Value, id: &str) {
    for block in blocks.as_array_mut().into_iter().flatten() {
        if let Some(cards) = block.get_mut("artifactCards").and_then(Value::as_array_mut) {
            cards.retain(|card| card["id"] != id);
        }
    }
}

fn updated(updated_at: i64) -> String {
    let minutes = session_store::now_millis()
        .saturating_sub(updated_at)
        .max(0)
        / 60_000;
    let (amount, unit) = match minutes {
        0 => return "Updated just now".into(),
        1..=59 => (minutes, "minute"),
        60..=1439 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    let plural = if amount == 1 { "" } else { "s" };
    format!("Updated {amount} {unit}{plural} ago")
}
