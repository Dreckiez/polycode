use gpui::{div, prelude::*, px, Context, Div, Entity, Window};
use serde_json::{json, Value};

use super::{attachments::Prompt, control, input::Input, rich_text, theme::rgb, Workspace};
use crate::session_store::SessionRecord;

pub(super) struct Review {
    session: String,
    plan: String,
    input: Entity<Input>,
}

pub(super) fn split_command(text: &str) -> (&str, bool) {
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    if text[..end].eq_ignore_ascii_case("/plan") {
        (text[end..].trim_start(), true)
    } else {
        (text, false)
    }
}

pub(super) fn instruction(text: &str) -> String {
    format!(
        "Investigate the request and produce one self-contained Markdown implementation plan with a heading and concrete steps. Do not change files, run destructive commands, or start implementation. The user can review and build the plan in PolyCode.\n\n## Request\n\n{text}"
    )
}

pub(super) fn finish(blocks: &mut [Value], interrupted: bool) -> bool {
    let last_prompt = blocks.iter().rposition(|block| block["role"] == "user");
    let after = last_prompt.map_or(0, |index| index + 1);
    let native = blocks[after..].iter().rposition(|block| {
        block["role"] == "plan"
            && block["text"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
    });
    let selected = native.or_else(|| {
        if interrupted {
            return None;
        }
        let final_reply = blocks[after..]
            .iter()
            .rposition(|block| block["role"] == "assistant")?;
        blocks[after + final_reply]["text"]
            .as_str()
            .is_some_and(reviewable)
            .then_some(final_reply)
    });
    let Some(index) = selected else { return false };
    let block = &mut blocks[after + index];
    let text = block["text"].as_str().unwrap_or_default().to_owned();
    block["role"] = json!("plan");
    if interrupted {
        return false;
    }
    block["plan"] = json!({
        "originalText": text,
        "edited": false,
        "status": "ready",
    });
    true
}

fn reviewable(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.starts_with("upgrade your plan")
        || lower.starts_with("authentication required")
        || lower.starts_with("please sign in")
        || lower.contains("usage limit reached")
    {
        return false;
    }
    let mut steps = 0;
    for line in text.lines().map(str::trim_start) {
        let heading = line.trim_start_matches('#');
        let ordered = line.trim_start_matches(|ch: char| ch.is_ascii_digit());
        if heading.len() < line.len() && heading.starts_with(' ') {
            return true;
        }
        if line.starts_with("- ")
            || line.starts_with("* ")
            || (ordered.len() < line.len()
                && (ordered.starts_with(". ") || ordered.starts_with(") ")))
        {
            steps += 1;
        }
    }
    steps >= 2
}

fn ready(session: &SessionRecord) -> Option<(&str, &str)> {
    let mut retry = None;
    for block in session.blocks.as_array()?.iter().rev() {
        if block["role"] == "user" {
            if retry.is_none() {
                retry = block["approvedPlanId"].as_str();
                if retry.is_some() {
                    continue;
                }
            }
            break;
        }
        if block["role"] == "plan" && block["plan"]["status"] == "ready" {
            let id = block["id"].as_str()?;
            if retry.is_some_and(|plan| plan != id) {
                continue;
            }
            let text = block["text"].as_str();
            if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                return Some((id, text));
            }
        }
    }
    None
}

impl Workspace {
    pub(super) fn toggle_plan_draft(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.draft_plans.remove(id) {
            self.draft_plans.insert(id.to_owned());
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn review_plan(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((plan, text)) = self
            .session_cache
            .get(id)
            .and_then(|session| ready(session))
        else {
            return;
        };
        let input = cx.new(|cx| Input::new(text.to_owned(), cx));
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        input.read(cx).focus_handle().focus(window, cx);
        self.plan_review = Some(Review {
            session: id.into(),
            plan: plan.into(),
            input,
        });
        cx.notify();
    }

    fn build_plan(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(review) = self
            .plan_review
            .as_ref()
            .filter(|review| review.session == id)
        else {
            return;
        };
        if self.turns.contains_key(id) || self.saving_sessions.contains(id) {
            return;
        }
        let text = review.input.read(cx).text().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let prompt = Prompt {
            text: format!("Implement the plan I reviewed. Use this edited version.\n\n{text}"),
            attachments: Vec::new(),
            note: None,
            planning: false,
            approved_plan: Some(review.plan.clone()),
            rewrite: None,
            handoff: None,
            referenced_notes: Vec::new(),
        };
        if self.begin_message(id, &prompt, cx) {
            self.plan_review = None;
            self.draft_plans.remove(id);
            self.queue_layout_save(cx);
            cx.notify();
        }
    }

    pub(super) fn plan_controls(
        &self,
        session: &SessionRecord,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let (plan, text) = ready(session)?;
        let id = session.id.clone();
        let row = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .bg(rgb(0x252525))
            .rounded_md();
        let Some(review) = self
            .plan_review
            .as_ref()
            .filter(|review| review.session == session.id && review.plan == plan)
        else {
            return Some(
                row.child(control("review-plan").child("Review plan").on_click(
                    cx.listener(move |this, _, window, cx| this.review_plan(&id, window, cx)),
                )),
            );
        };
        let edit = review.input.clone();
        let edited = edit.read(cx).text();
        let mut panel = row
            .child(div().text_sm().child("Review implementation plan"))
            .child(
                div()
                    .id("plan-review-text")
                    .max_h(px(250.))
                    .overflow_y_scroll()
                    .track_scroll(edit.read(cx).scroll())
                    .p_2()
                    .bg(rgb(0x171717))
                    .child(edit.clone()),
            );
        if edited != text {
            panel = panel.child(
                div()
                    .id("plan-review-preview")
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .child(rich_text::markdown(
                        &self.rich_text,
                        plan,
                        edited,
                        &self.backend,
                    )),
            );
        }
        Some(
            panel.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        control("close-plan-review")
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.plan_review = None;
                                cx.notify();
                            })),
                    )
                    .when(!edited.trim().is_empty(), |row| {
                        row.child(
                            control("approve-plan-build").child("Build").on_click(
                                cx.listener(move |this, _, _, cx| this.build_plan(&id, cx)),
                            ),
                        )
                    }),
            ),
        )
    }
}
