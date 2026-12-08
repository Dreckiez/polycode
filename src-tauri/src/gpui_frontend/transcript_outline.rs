use std::{
    cell::Cell,
    rc::{Rc, Weak},
};

use gpui::{div, prelude::*, px, Context, Div, FollowMode, ListAlignment, ListOffset, ListState};
use serde_json::Value;

use super::{control, handoff::compact, theme::rgb, Workspace};
use crate::session_store::SessionRecord;

const RAIL_LIMIT: usize = 24;

pub(super) struct Viewport {
    pub(super) list: ListState,
    visible: Rc<Cell<(usize, usize)>>,
    session: Weak<SessionRecord>,
    committed: usize,
    prompts: Vec<usize>,
}

impl Viewport {
    pub(super) fn new(count: usize) -> Self {
        let list = ListState::new(count, ListAlignment::Top, px(800.));
        list.set_follow_mode(FollowMode::Tail);
        let visible = Rc::new(Cell::new((0, 0)));
        list.set_scroll_handler({
            let visible = visible.clone();
            move |event, _, _| visible.set((event.visible_range.start, event.visible_range.end))
        });
        Self {
            list,
            visible,
            session: Weak::new(),
            committed: 0,
            prompts: Vec::new(),
        }
    }

    pub(super) fn navigation(
        &mut self,
        session: &Rc<SessionRecord>,
        committed: usize,
        live: &[Value],
        cx: &Context<Workspace>,
    ) -> Vec<Div> {
        let saved = session.blocks.as_array().map_or(&[][..], Vec::as_slice);
        if self.committed != committed || !self.session.ptr_eq(&Rc::downgrade(session)) {
            self.session = Rc::downgrade(session);
            self.committed = committed;
            self.prompts = saved
                .iter()
                .take(committed)
                .enumerate()
                .filter_map(|(index, block)| is_prompt(block).then_some(index))
                .collect();
        }
        let live_prompts: Vec<_> = live
            .iter()
            .enumerate()
            .filter_map(|(index, block)| is_prompt(block).then_some(committed + index))
            .collect();
        let count = self.prompts.len() + live_prompts.len();
        let anchor = |index: usize| {
            self.prompts
                .get(index)
                .copied()
                .unwrap_or_else(|| live_prompts[index - self.prompts.len()])
        };
        let following = self.list.is_following_tail();
        let mut controls = Vec::new();
        if !following && self.list.item_count() > 0 {
            let tail = self.list.clone();
            controls.push(
                div().absolute().bottom(px(6.)).right(px(36.)).child(
                    control("jump-to-latest")
                        .p_1()
                        .text_xs()
                        .child("↓ Latest")
                        .aria_label("Jump to latest message")
                        .bg(rgb(0x242424))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            tail.set_follow_mode(FollowMode::Tail);
                            cx.notify();
                        })),
                ),
            );
        }
        if count < 2 {
            return controls;
        }
        let top = self.list.logical_scroll_top().item_ix;
        let (visible_top, visible_end) = self.visible.get();
        let nearest = self.prompts.partition_point(|index| *index < top)
            + live_prompts.partition_point(|index| *index < top);
        let active = if following {
            count - 1
        } else if nearest < count
            && (anchor(nearest) == top || (visible_top == top && anchor(nearest) < visible_end))
        {
            nearest
        } else {
            nearest.saturating_sub(1)
        };
        let first = active.min(count.saturating_sub(RAIL_LIMIT));
        let last = (first + RAIL_LIMIT).min(count);
        controls.push(
            div()
                .absolute()
                .right(px(3.))
                .top(px(10.))
                .bottom(px(28.))
                .w(px(28.))
                .flex()
                .items_center()
                .child(
                    div()
                        .id("prompt-outline")
                        .max_h(gpui::relative(1.))
                        .overflow_y_scroll()
                        .w_full()
                        .children((first..last).map(|position| {
                            let index = anchor(position);
                            let block = if index < committed {
                                &saved[index]
                            } else {
                                &live[index - committed]
                            };
                            let title = prompt_label(block);
                            let list = self.list.clone();
                            control(("prompt-anchor", index))
                                .h(px(12.))
                                .w_full()
                                .p_0()
                                .flex()
                                .items_center()
                                .justify_end()
                                .pr(px(3.))
                                .aria_label(title.clone())
                                .child(
                                    div()
                                        .h(px(2.))
                                        .w(px(if position == active { 17. } else { 10. }))
                                        .rounded_full()
                                        .bg(rgb(if position == active {
                                            0xa1bde1
                                        } else {
                                            0x646464
                                        })),
                                )
                                .tooltip(move |_, cx| cx.new(|_| Preview(title.clone())).into())
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    list.scroll_to(ListOffset {
                                        item_ix: index,
                                        offset_in_item: px(0.),
                                    });
                                    cx.notify();
                                }))
                        })),
                ),
        );
        controls
    }
}

struct Preview(String);

impl gpui::Render for Preview {
    fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(0x303030))
            .text_xs()
            .max_w(px(280.))
            .child(self.0.clone())
    }
}

fn is_prompt(block: &Value) -> bool {
    block["role"] == "user" && block["internal"] != true
}

fn prompt_label(block: &Value) -> String {
    let first_line = |text: &str| {
        text.lines()
            .find(|line| !line.trim().is_empty())
            .map_or(String::new(), |line| compact(line, 120))
    };
    let review = &block["secondOpinion"];
    if review["kind"] != "handoff" && review["from"].is_string() {
        return review["request"]
            .as_str()
            .filter(|request| !request.trim().is_empty())
            .map_or_else(
                || "Second opinion".into(),
                |request| format!("Second opinion · {}", first_line(request)),
            );
    }
    let text = first_line(block["text"].as_str().unwrap_or_default());
    if !text.is_empty() {
        return text;
    }
    if let Some(title) = block["noteCard"]["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
    {
        return first_line(title);
    }
    if let Some(files) = block["attachments"].as_array() {
        if let Some(name) = files.first().and_then(|file| file["name"].as_str()) {
            return if files.len() > 1 {
                format!("{name} +{}", files.len() - 1)
            } else {
                name.to_owned()
            };
        }
    }
    "Empty message".into()
}
