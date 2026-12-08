use std::rc::Rc;

use gpui::{div, prelude::*, Context, Div, Entity, Stateful, WeakEntity, Window};
use serde_json::{json, Value};

use super::{
    attachments::Prompt,
    control,
    handoff::{compact, edited_paths, Brief},
    input::Input,
    models::{Choice, Key},
    navigation::provider_name,
    panes::Direction,
    provider::Provider,
    theme::rgb,
    Workspace,
};
use crate::session_store::SessionRecord;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Handoff,
    Review,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Handoff => "Hand off to new pane",
            Self::Review => "Second opinion",
        }
    }
}

pub(super) struct Picker {
    source: String,
    block: String,
    action: Action,
    model: Option<(Key, Entity<Input>)>,
}

pub(super) fn last_answer(blocks: &Value, index: usize) -> bool {
    blocks.as_array().is_some_and(|blocks| {
        !blocks[index + 1..]
            .iter()
            .take_while(|block| block["role"] != "user" && block["role"] != "handoff")
            .any(|block| {
                block["role"] == "assistant"
                    && !block["text"].as_str().unwrap_or_default().trim().is_empty()
            })
    })
}

pub(super) fn completion_caption(blocks: &Value, reply: usize) -> Option<String> {
    let block = blocks
        .as_array()?
        .get(..reply)?
        .iter()
        .rev()
        .find(|block| block["role"] == "user" || block["role"] == "handoff")?;
    if block["role"] != "user" || block["internal"] == true {
        return None;
    }
    let model = &block["turnModel"];
    let mut parts = Vec::new();
    if let Some(harness) = model["harness"].as_str() {
        parts.push(provider_name(harness).to_owned());
    }
    if let Some(name) = model["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
    {
        parts.push(name.to_owned());
    }
    if let Some(elapsed) = block["durationMs"].as_i64().filter(|elapsed| *elapsed >= 0) {
        parts.push(format!("Worked for {}", elapsed_label(elapsed)));
        if let Some(clock) = block["startedAt"]
            .as_i64()
            .and_then(|start| local_clock(start.saturating_add(elapsed)))
        {
            parts.push(clock);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(super) fn elapsed_label(milliseconds: i64) -> String {
    let seconds = milliseconds.saturating_add(500).div_euclid(1000).max(1);
    let minutes = seconds / 60;
    match (minutes, seconds % 60) {
        (0, seconds) => format!("{seconds}s"),
        (minutes, 0) => format!("{minutes}m"),
        (minutes, seconds) => format!("{minutes}m {seconds}s"),
    }
}

fn local_clock(timestamp: i64) -> Option<String> {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    let ticks = u64::try_from(timestamp)
        .ok()?
        .checked_add(11_644_473_600_000)?
        .checked_mul(10_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // These APIs fill the initialized structures, using the system time zone for a null zone pointer.
    if unsafe { FileTimeToSystemTime(&file, &mut utc) } == 0
        || unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0
    {
        return None;
    }
    Some(format!("{:02}:{:02}", local.wHour, local.wMinute))
}

pub(super) fn buttons(
    key: &str,
    source: &str,
    block: &str,
    workspace: &WeakEntity<Workspace>,
) -> impl Iterator<Item = Stateful<Div>> {
    let retry_source = source.to_owned();
    let retry_block = block.to_owned();
    let retry_view = workspace.clone();
    let retry = control(format!("regenerate-{key}"))
        .p_1()
        .text_xs()
        .aria_label("Regenerate response")
        .child("Regenerate")
        .on_click(move |_, _, cx| {
            let _ = retry_view.update(cx, |this, cx| {
                this.regenerate_turn(&retry_source, &retry_block, cx);
            });
        });
    [Action::Handoff, Action::Review]
        .into_iter()
        .map(|action| {
            let source = source.to_owned();
            let block = block.to_owned();
            let view = workspace.clone();
            control(format!("{}-{key}", action.label()))
                .p_1()
                .text_xs()
                .child(action.label())
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.turns.contains_key(&source)
                            || this.saving_sessions.contains(&source)
                        {
                            return;
                        }
                        this.turn_action = Some(Picker {
                            source: source.clone(),
                            block: block.clone(),
                            action,
                            model: None,
                        });
                        cx.notify();
                    });
                })
        })
        .chain(std::iter::once(retry))
        .collect::<Vec<_>>()
        .into_iter()
}

struct Turn<'a> {
    history: &'a [Value],
    exchange: &'a [Value],
    from: &'a str,
}

impl<'a> Turn<'a> {
    fn get(session: &'a SessionRecord, block: &str) -> Option<Self> {
        let blocks = session.blocks.as_array()?;
        let reply = blocks
            .iter()
            .position(|entry| entry["role"] == "assistant" && entry["id"] == block)?;
        let start = blocks[..reply]
            .iter()
            .rposition(|entry| entry["role"] == "user" || entry["role"] == "handoff")?;
        if blocks[start]["role"] != "user" || blocks[start]["internal"] == true {
            return None;
        }
        let end = blocks[reply + 1..]
            .iter()
            .position(|entry| entry["role"] == "user" || entry["role"] == "handoff")
            .map_or(blocks.len(), |offset| reply + 1 + offset);
        let from = blocks[start]["turnModel"]["harness"]
            .as_str()
            .or_else(|| {
                blocks[..start]
                    .iter()
                    .rev()
                    .find_map(|entry| entry["handoff"]["to"].as_str())
            })
            .or_else(|| {
                blocks
                    .iter()
                    .find_map(|entry| entry["handoff"]["from"].as_str())
            })
            .unwrap_or(&session.harness);
        Some(Self {
            history: &blocks[..end],
            exchange: &blocks[start..end],
            from,
        })
    }

    fn review(&self, provider: Provider) -> Prompt {
        let request = self.exchange[0]["text"].as_str().unwrap_or_default().trim();
        let report = self
            .exchange
            .iter()
            .filter(|block| matches!(block["role"].as_str(), Some("assistant" | "tasks" | "plan")))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let files = edited_paths(self.exchange);
        let source = provider_name(self.from);
        let request_excerpt: String = request.chars().take(400).collect();
        let report_excerpt: String = report.chars().take(900).collect();
        let summary = if report_excerpt.trim().is_empty() {
            "(no written summary. Inspect the files.)"
        } else {
            &report_excerpt
        };
        let edits = if files.is_empty() {
            "(none recorded on this turn)".to_owned()
        } else {
            format!("- {}", files.join("\n- "))
        };
        let text = format!("Give a second opinion on work {source} finished in this working copy. Review the changes and identify anything wrong or missing. Inspect the listed files before changing them. Fix issues you confirm. Leave correct work in place.\n\n## User request\n{request_excerpt}\n\n## What {source} reported\n{summary}\n\n## Files edited\n{edits}");
        Prompt {
            text: text.chars().take(1800).collect(),
            attachments: Vec::new(),
            note: None,
            planning: false,
            approved_plan: None,
            build_target: None,
            second_opinion: Some(
                json!({"from":self.from,"to":provider.id(),"request":compact(request,240),"files":files.len()}),
            ),
            rewrite: None,
            handoff: None,
            mention_index: None,
            referenced_notes: Vec::new(),
        }
    }
}

impl Workspace {
    fn regenerate_turn(&mut self, session: &str, block: &str, cx: &mut Context<Self>) {
        if self.turns.contains_key(session) || self.saving_sessions.contains(session) {
            return;
        }
        let Some(turn) = self
            .session_cache
            .get(session)
            .and_then(|record| Turn::get(record, block))
        else {
            return;
        };
        let request = &turn.exchange[0];
        let attachments = if request["attachments"].is_null() {
            Vec::new()
        } else if let Ok(attachments) = serde_json::from_value(request["attachments"].clone()) {
            attachments
        } else {
            self.error = Some("The original attachments could not be restored".into());
            cx.notify();
            return;
        };
        let prompt = Prompt {
            text: request["text"].as_str().unwrap_or_default().to_owned(),
            attachments,
            note: None,
            planning: false,
            approved_plan: None,
            build_target: None,
            second_opinion: None,
            rewrite: None,
            handoff: None,
            mention_index: self.mention_index(session),
            referenced_notes: Vec::new(),
        };
        if prompt.is_empty() {
            return;
        }
        if self
            .queues
            .get(session)
            .is_some_and(|queue| !queue.messages.is_empty())
        {
            self.queue_message(session, prompt, cx);
            self.dispatch_queue(session, cx);
        } else {
            self.begin_message(session, &prompt, cx);
        }
    }

    pub(super) fn turn_action_view(
        &self,
        session: &SessionRecord,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let picker = self
            .turn_action
            .as_ref()
            .filter(|picker| picker.source == session.id)?;
        let turn = Turn::get(session, &picker.block)?;
        let body = if let Some((key, input)) = &picker.model {
            let provider = key.provider;
            let default = self.settings.default_model(provider.id());
            self.model_picker(
                key,
                input,
                &default.id,
                move |this, choice, cx| {
                    this.start_turn_action(provider, choice, cx);
                },
                cx,
            )
        } else {
            let options: Vec<_> = self
                .settings
                .available()
                .filter(|provider| provider.id() != turn.from)
                .collect();
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .when(options.is_empty(), |row| {
                    row.child("No other providers available")
                })
                .children(options.into_iter().map(|provider| {
                    control(format!("turn-action-{}", provider.id()))
                        .p_1()
                        .child(provider_name(provider.id()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_turn_provider(provider, window, cx)
                        }))
                }))
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .bg(rgb(0x252525))
                .rounded_md()
                .text_xs()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().child(picker.action.label()))
                        .child(
                            control("cancel-turn-action")
                                .p_1()
                                .child("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.turn_action = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(body),
        )
    }

    fn choose_turn_provider(
        &mut self,
        provider: Provider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.turn_action.as_mut() else {
            return;
        };
        let Some(session) = self.session_cache.get(&picker.source) else {
            return;
        };
        let key = Key::new(provider, self.settings.account(&session.cwd, provider.id()));
        let input = cx.new(|cx| Input::new(String::new(), cx));
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        input.read(cx).focus_handle().focus(window, cx);
        picker.model = Some((key.clone(), input));
        self.discover_models(key, false, cx);
        cx.notify();
    }

    fn start_turn_action(&mut self, provider: Provider, choice: Choice, cx: &mut Context<Self>) {
        let Some(picker) = self.turn_action.take() else {
            return;
        };
        let Some(source) = self.session_cache.get(&picker.source).cloned() else {
            return;
        };
        if source.cwd != self.project
            || self.nav.layout(&source.id).is_none()
            || self.turns.contains_key(&source.id)
            || self.saving_sessions.contains(&source.id)
            || !self
                .settings
                .available()
                .any(|available| available == provider)
        {
            return;
        }
        let Some(turn) = Turn::get(&source, &picker.block) else {
            return;
        };
        let account = self
            .settings
            .account(&source.cwd, provider.id())
            .filter(|id| id != "default");
        let id = self.create_session();
        let record = Rc::make_mut(
            self.session_cache
                .get_mut(&id)
                .expect("session was just created"),
        );
        record.harness = provider.id().into();
        record.model = choice.id;
        record.model_settings = json!(choice.settings);
        record.provider_account_id = account;
        record.runtime_mode.clone_from(&source.runtime_mode);
        record.branch.clone_from(&source.branch);
        record.worktree_cwd.clone_from(&source.worktree_cwd);
        let prompt = match picker.action {
            Action::Handoff => {
                record.title.clone_from(&source.title);
                record.blocks =
                    json!([Brief::through_turn(turn.history, turn.from, provider.id()).divider()]);
                None
            }
            Action::Review => {
                record.title = "Second opinion".into();
                Some(turn.review(provider))
            }
        };
        self.nav.set_title(&id, &record.title);
        self.place_session_pane(&id, &source.id, Direction::Right, false, cx);
        if let Some(prompt) = prompt {
            if !self.begin_message(&id, &prompt, cx) {
                self.queue_message(&id, prompt, cx);
            }
        }
        self.queue_layout_save(cx);
        cx.notify();
    }
}
