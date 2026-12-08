use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, Entity, FocusHandle, MouseButton, Window};
use serde_json::{json, Value};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use tauri::Manager;

use super::{
    attachments::Prompt,
    control,
    input::Input,
    models::{Choice, Recent, RECENT_LIMIT},
    navigation::provider_name,
    provider::{self, Provider},
    questions::QuestionForm,
    queue::QueuedMessage,
    Workspace,
};
use crate::session_store::{self, SessionRecord, SessionUpsert};

pub(super) struct ActiveTurn {
    pub(super) session: SessionUpsert,
    pub(super) process: provider::Turn,
    output: Vec<LiveItem>,
    approvals: Vec<(Value, String)>,
    pub(super) questions: Vec<QuestionForm>,
    pub(super) anchor_pending: bool,
    interrupted: bool,
    pub(super) steering: Vec<QueuedMessage>,
    planning: bool,
    compacting: bool,
    prompt_accepted: bool,
    provider_turn_id: Option<String>,
    approved_plan: Option<String>,
    journal: super::recovery::Recovery,
    checkpoint_at: Instant,
    started: Instant,
    rewrite: Option<Rewrite>,
    handoff_prompt: Option<Prompt>,
    delivering_handoff: bool,
}

struct Rewrite {
    prompt: Prompt,
    target: super::edit_turn::Target,
    message: Value,
    rewound: bool,
}

struct LiveItem {
    id: String,
    item: String,
    role: &'static str,
    text: String,
    tool: Option<Value>,
    tasks: Option<Value>,
    user_message: Option<Value>,
}

pub(super) enum ComposerOptions {
    Providers(String),
    Access(String),
    Model(String, Entity<Input>),
    ModelSettings(String),
    RecentModels {
        owner: String,
        focus: FocusHandle,
        selected: usize,
    },
}

impl ActiveTurn {
    pub(super) fn interrupt(&mut self) {
        self.interrupted = true;
        self.process.stop();
    }

    pub(super) fn needs_input(&self) -> bool {
        !self.approvals.is_empty() || !self.questions.is_empty()
    }

    pub(super) fn visible_history_length(&self, length: usize) -> usize {
        self.rewrite
            .as_ref()
            .filter(|rewrite| rewrite.rewound)
            .map_or(length, |rewrite| length.min(rewrite.target.start))
    }

    pub(super) fn recovery_snapshot(&self) -> Option<super::recovery::Recovery> {
        if self
            .rewrite
            .as_ref()
            .is_some_and(|rewrite| !rewrite.rewound)
        {
            return None;
        }
        Some(self.journal.capture(
            &self.session,
            self.output.iter().map(|item| item.block(true)),
            false,
        ))
    }

    pub(super) fn pending_edit(&self) -> Option<super::edit_turn::SavedEdit> {
        let rewrite = self.rewrite.as_ref().filter(|rewrite| !rewrite.rewound)?;
        Some(super::edit_turn::SavedEdit {
            text: rewrite.prompt.text.clone(),
            target: rewrite.target.clone(),
            attachments: rewrite.prompt.attachments.clone(),
        })
    }

    fn item(&mut self, item: String, role: &'static str) -> &mut LiveItem {
        let found = self
            .output
            .iter()
            .position(|entry| entry.item == item && entry.role == role)
            .or_else(|| {
                self.output
                    .last()
                    .filter(|entry| entry.item == role && entry.role == role)
                    .map(|_| self.output.len() - 1)
            });
        if let Some(index) = found {
            let entry = &mut self.output[index];
            entry.item = item;
            return entry;
        }
        self.output.push(LiveItem {
            id: uuid::Uuid::new_v4().to_string(),
            item,
            role,
            text: String::new(),
            tool: None,
            tasks: None,
            user_message: None,
        });
        self.output
            .last_mut()
            .expect("the transcript item was just inserted")
    }

    fn receive(&mut self, event: provider::Event, cx: &mut Context<Workspace>) {
        let was_accepted = self.prompt_accepted;
        if self.delivering_handoff
            && matches!(
                &event,
                provider::Event::Text {
                    role: "assistant" | "reasoning" | "plan",
                    ..
                } | provider::Event::Tool { .. }
                    | provider::Event::Approval { .. }
                    | provider::Event::Questions { .. }
            )
        {
            self.prompt_accepted = true;
        }
        match event {
            provider::Event::Thread(id) => self.session.provider_session_id = Some(id),
            provider::Event::Rewound => {
                if let Some(rewrite) = self.rewrite.as_mut().filter(|rewrite| !rewrite.rewound) {
                    if let Some(blocks) = self.session.blocks.as_array_mut() {
                        blocks.truncate(rewrite.target.start);
                        blocks.push(rewrite.message.clone());
                    }
                    self.session.context_used = None;
                    self.journal.rewind_from(rewrite.target.start);
                    rewrite.rewound = true;
                }
            }
            provider::Event::PromptAccepted => self.prompt_accepted = true,
            provider::Event::TurnStarted(id) => {
                self.prompt_accepted = true;
                if !self.compacting {
                    if let Some(prompt) = self
                        .session
                        .blocks
                        .as_array_mut()
                        .and_then(|blocks| blocks.last_mut())
                    {
                        prompt["providerTurnId"] = json!(id);
                    }
                    self.provider_turn_id = Some(id);
                }
            }
            provider::Event::Text {
                item,
                role,
                text,
                append,
            } => {
                if text.is_empty() {
                    return;
                }
                let block = self.item(item, role);
                if append {
                    block.text.push_str(&text);
                } else {
                    block.text = text;
                }
            }
            provider::Event::Tool { item, mut fields } => {
                let block = self.item(item, "tool");
                if let Some(detail) = fields["detail"].as_str() {
                    block.text = detail.to_owned();
                }
                if let Some(fields) = fields.as_object_mut() {
                    fields.remove("detail");
                }
                if let Some(new_fields) = fields.as_object() {
                    let tool = block.tool.get_or_insert_with(
                        || json!({"title":"Tool","kind":"other","status":"in_progress"}),
                    );
                    if let Some(tool) = tool.as_object_mut() {
                        tool.extend(new_fields.clone());
                    }
                }
            }
            provider::Event::ToolOutput { item, text } => {
                let block = self.item(item, "tool");
                let remaining = 8192usize.saturating_sub(block.text.len());
                block
                    .text
                    .push_str(&text[..text.floor_char_boundary(remaining)]);
            }
            provider::Event::Tasks(tasks) => {
                let key = tasks["key"].as_str().unwrap_or("tasks").to_owned();
                self.item(key, "tasks").tasks = Some(tasks);
            }
            provider::Event::Context { used, window } => {
                if used.is_some() {
                    self.session.context_used = used;
                }
                if window.is_some() {
                    self.session.context_window = window;
                }
            }
            provider::Event::Approval {
                id,
                description,
                permissions,
            } => {
                if self.planning {
                    self.process.decide(id, false);
                    return;
                }
                let description = if let Some(permissions) = permissions {
                    format!("{description}\n{permissions}")
                } else {
                    description
                };
                self.approvals.push((id, description));
            }
            provider::Event::ApprovalClosed(id) => {
                self.approvals.retain(|(request, _)| *request != id)
            }
            provider::Event::Questions { id, questions } => {
                self.questions.retain(|form| form.id != id);
                self.questions.push(QuestionForm::new(id, questions, cx));
            }
            provider::Event::QuestionsClosed(id) => self.questions.retain(|form| form.id != id),
            provider::Event::Steered { .. } => {}
        }
        if self.delivering_handoff && self.prompt_accepted && !was_accepted {
            super::handoff::mark_delivered(&mut self.session.blocks);
        }
    }
}

impl LiveItem {
    fn block(&self, finished: bool) -> Value {
        if let Some(message) = &self.user_message {
            return message.clone();
        }
        let mut value = json!({"id":self.id,"role":self.role,"text":self.text});
        if self.item == "turn-error" {
            value["notice"] = json!("error");
        }
        if self.role == "tool" {
            let mut tool = self.tool.clone().unwrap_or_else(
                || json!({"title":"Shell","kind":"execute","status":"in_progress"}),
            );
            if finished && tool["status"] == "in_progress" {
                tool["status"] = json!("cancelled");
            }
            tool["callId"] = json!(self.item);
            if !self.text.is_empty() {
                tool["detail"] = json!(self.text);
            }
            value["tool"] = tool;
        }
        if let Some(mut tasks) = self.tasks.clone() {
            if finished {
                if let Some(items) = tasks["items"].as_array_mut() {
                    for item in items
                        .iter_mut()
                        .filter(|item| item["status"] == "in_progress")
                    {
                        item["status"] = json!("cancelled");
                    }
                }
            }
            value["text"] = json!(super::tasks::text(&tasks));
            value["taskList"] = tasks;
        }
        value
    }
}

impl Workspace {
    pub(super) fn new_session(&mut self, cx: &mut Context<Self>) {
        let id = self.create_session();
        self.open_session(id, cx);
    }

    pub(super) fn create_session(&mut self) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let provider = self.settings.preferred_provider().id();
        let model = self.settings.default_model(provider);
        let session = SessionRecord {
            id: id.clone(),
            cwd: self.project.clone(),
            title: format!("New {} session", provider_name(provider)),
            harness: provider.into(),
            model: model.id,
            model_settings: json!(model.settings),
            runtime_mode: "supervised".into(),
            provider_session_id: None,
            provider_account_id: self
                .settings
                .account(&self.project, provider)
                .filter(|account| account != "default"),
            blocks: json!([]),
            context_used: None,
            context_window: None,
            branch: None,
            worktree_cwd: None,
            linked_work_item: None,
            created_at: 0,
            updated_at: 0,
        };
        self.nav.set_title(&id, &session.title);
        self.session_cache.insert(id.clone(), Rc::new(session));
        id
    }

    pub(super) fn send_message(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.attachment_tasks.contains_key(id) {
            return;
        }
        let Some(provider) = self
            .turns
            .get(id)
            .and_then(|turn| Provider::parse(&turn.session.harness))
            .or_else(|| {
                self.session_cache
                    .get(id)
                    .and_then(|session| Provider::parse(self.composer_harness(session)))
            })
        else {
            return;
        };
        let Some(composer) = self.drafts.get(id).cloned() else {
            return;
        };
        let restarting = self
            .session_cache
            .get(id)
            .and_then(|session| self.pending_switch(session))
            .is_some_and(|pending| pending.restart);
        let text = composer.read(cx).text().trim().to_owned();
        let (text, command) = super::planning::split_command(&text);
        let planning = command || self.draft_plans.contains(id);
        let attachments = self.draft_attachments.get(id).cloned().unwrap_or_default();
        if provider == Provider::Fx && !attachments.is_empty() {
            self.error = Some("Remove attachments before sending this message with Hermes".into());
            cx.notify();
            return;
        }
        let prompt = Prompt {
            text: text.to_owned(),
            attachments,
            note: self.draft_notes.get(id).cloned(),
            planning,
            approved_plan: None,
            build_target: None,
            second_opinion: None,
            rewrite: None,
            handoff: None,
            mention_index: self.mention_index(id),
            referenced_notes: Vec::new(),
        };
        if prompt.is_empty() {
            if command {
                self.draft_plans.insert(id.to_owned());
                composer.update(cx, |input, cx| input.clear(cx));
                self.queue_layout_save(cx);
                cx.notify();
            }
            return;
        }
        if !prompt.compacts_context() && self.can_steer_followup(id, provider, planning) {
            let message = QueuedMessage::new(prompt);
            if let Some(turn) = self.turns.get_mut(id) {
                if turn
                    .process
                    .steer(message.id.clone(), message.prompt.clone())
                {
                    turn.steering.push(message);
                } else {
                    self.queue_message(id, message.prompt, cx);
                }
            }
        } else if self.turns.contains_key(id)
            || self.saving_sessions.contains(id)
            || self
                .queues
                .get(id)
                .is_some_and(|queue| !restarting && !queue.messages.is_empty())
        {
            self.queue_message(id, prompt, cx);
            self.dispatch_queue(id, cx);
        } else if !self.begin_message(id, &prompt, cx) {
            return;
        }
        self.draft_attachments.remove(id);
        self.draft_notes.remove(id);
        self.draft_plans.remove(id);
        self.composer_options = None;
        composer.update(cx, |input, cx| input.clear(cx));
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn can_steer_followup(&self, id: &str, provider: Provider, planning: bool) -> bool {
        provider.supports_steer()
            && !self.settings.general().queue_follow_ups
            && !self
                .queues
                .get(id)
                .is_some_and(|queue| !queue.messages.is_empty())
            && self.turns.get(id).is_some_and(|turn| {
                !turn.interrupted
                    && !turn.compacting
                    && (!turn.delivering_handoff || turn.prompt_accepted)
                    && turn.planning == planning
                    && turn.approvals.is_empty()
                    && turn.questions.is_empty()
            })
    }

    pub(super) fn begin_message(
        &mut self,
        id: &str,
        prompt: &Prompt,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.closing_window {
            return false;
        }
        if self.recoveries.contains_key(id) {
            self.error = Some(
                "Restore or discard the interrupted conversation before sending another prompt."
                    .into(),
            );
            cx.notify();
            return false;
        }
        let Some(session) = self.session_cache.get(id) else {
            return false;
        };
        if self.project_is_removing(&session.cwd) {
            self.error = Some("PolyCode is removing this project.".into());
            cx.notify();
            return false;
        }
        let worktree = session
            .worktree_cwd
            .as_ref()
            .unwrap_or(&session.cwd)
            .clone();
        let project = session.cwd.clone();
        if self.review_is_busy(&worktree) {
            self.error = Some("Wait for the session changes to finish updating".into());
            cx.notify();
            return false;
        }
        let pending = if let Some(target) = &prompt.build_target {
            if !self
                .settings
                .available()
                .any(|provider| provider.id() == target.harness)
            {
                self.error = Some(format!(
                    "{} is no longer available.",
                    provider_name(&target.harness)
                ));
                cx.notify();
                return false;
            }
            let restart = target.harness == session.harness
                && self
                    .pending_switch(session)
                    .is_some_and(|pending| pending.restart);
            (target.harness != session.harness || restart).then(|| super::handoff::Pending {
                origin: super::handoff::Origin::session(session),
                harness: target.harness.clone(),
                choice: target.choice.clone(),
                restart,
            })
        } else {
            self.pending_switch(session).cloned()
        };
        let harness = pending
            .as_ref()
            .map_or(session.harness.as_str(), |pending| pending.harness.as_str());
        let Some(provider) = Provider::parse(harness) else {
            return false;
        };
        let compacting = prompt.compacts_context();
        if pending.is_some() && (compacting || prompt.rewrite.is_some()) {
            self.error = Some(
                "Cancel the provider switch to edit or compact the current conversation.".into(),
            );
            cx.notify();
            return false;
        }
        if compacting && (!provider.supports_compaction() || session.provider_session_id.is_none())
        {
            self.error = Some(
                if provider.supports_compaction() {
                    "Start a conversation before compacting its context"
                } else {
                    "This provider does not offer context compaction"
                }
                .into(),
            );
            cx.notify();
            return false;
        }
        if provider == Provider::Fx && !prompt.attachments.is_empty() {
            self.error = Some("Remove attachments before sending this message with Hermes".into());
            return false;
        }
        let mut update = session_update(session);
        let mut outbound = prompt.clone();
        if let Some(pending) = &pending {
            if !self
                .settings
                .available()
                .any(|installed| installed == provider)
            {
                self.error = Some(format!(
                    "{} is no longer available.",
                    provider_name(provider.id())
                ));
                cx.notify();
                return false;
            }
            let account = if pending.restart {
                session.provider_account_id.clone()
            } else {
                self.settings
                    .account(&session.cwd, provider.id())
                    .filter(|account| account != "default")
            };
            pending.apply(&mut update, account);
            outbound.handoff = Some(if pending.restart {
                super::handoff::Brief::restarting(session)
            } else {
                super::handoff::Brief::new(session, provider.id())
            });
        } else {
            if let Some(target) = &prompt.build_target {
                update.model.clone_from(&target.choice.id);
                update.model_settings = json!(target.choice.settings);
            }
            if !compacting && prompt.rewrite.is_none() {
                outbound.handoff = super::handoff::Brief::unfinished(session);
            }
        }
        let mut journal = super::recovery::Recovery::new(&update);
        if let Some(pending) = &pending {
            journal.switching_provider(pending.origin.clone());
            if let Some(brief) = &outbound.handoff {
                if let Some(blocks) = update.blocks.as_array_mut() {
                    blocks.push(brief.divider());
                }
            }
        }
        if compacting {
            update.context_used = None;
        }
        if let Some(plan_id) = &prompt.approved_plan {
            let plan = update.blocks.as_array_mut().and_then(|blocks| {
                blocks.iter_mut().find(|block| {
                    block["id"] == *plan_id
                        && block["role"] == "plan"
                        && block["plan"]["status"] == "ready"
                })
            });
            let Some(plan) = plan else {
                self.error = Some("This plan is no longer available to build".into());
                cx.notify();
                return false;
            };
            if let Some((_, edited)) = prompt.text.split_once("\n\n") {
                let edited_plan = plan["plan"]["originalText"].as_str() != Some(edited);
                plan["text"] = json!(edited);
                plan["plan"]["edited"] = json!(edited_plan);
            }
            plan["plan"]["status"] = json!("building");
        }
        if session.blocks.as_array().is_some_and(Vec::is_empty) && prompt.second_opinion.is_none() {
            let title = if prompt.text.is_empty() {
                prompt
                    .note
                    .as_ref()
                    .map(|note| note.title.as_str())
                    .or_else(|| prompt.attachments.first().map(|file| file.name.as_str()))
                    .unwrap_or("Attachment")
            } else {
                &prompt.text
            };
            update.title = title
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(64)
                .collect();
        }
        let rewrite = if let Some(target) = &prompt.rewrite {
            if !super::edit_turn::validate(session, target) {
                self.error = Some("The last message changed. Open it again before editing.".into());
                cx.notify();
                return false;
            }
            Some(Rewrite {
                prompt: prompt.clone(),
                target: target.clone(),
                message: user_message(&update, prompt),
                rewound: false,
            })
        } else {
            append_user_message(&mut update, prompt);
            None
        };
        let recent = prompt
            .build_target
            .as_ref()
            .map(|target| target.choice.clone())
            .or_else(|| pending.as_ref().map(|pending| pending.choice.clone()))
            .unwrap_or_else(|| Choice::session(session));
        if !compacting {
            self.remember_model(provider.id(), recent, cx);
        }
        self.error = None;
        let delivering_handoff = outbound.handoff.is_some();
        let (process, events) = provider::start(
            self.backend.clone(),
            provider,
            update.clone(),
            outbound,
            self.settings.disabled_skills().to_vec(),
            cx.background_executor().clone(),
        );
        let id = id.to_owned();
        self.turns.insert(
            id.clone(),
            ActiveTurn {
                session: update,
                process,
                output: Vec::new(),
                approvals: Vec::new(),
                questions: Vec::new(),
                anchor_pending: self.settings.general().anchor_prompt,
                interrupted: false,
                steering: Vec::new(),
                planning: prompt.planning,
                compacting,
                prompt_accepted: false,
                provider_turn_id: None,
                approved_plan: prompt.approved_plan.clone(),
                journal,
                checkpoint_at: Instant::now(),
                started: Instant::now(),
                rewrite,
                handoff_prompt: pending.map(|_| prompt.clone()),
                delivering_handoff,
            },
        );
        self.queue_layout_save(cx);
        let app = self.backend.clone();
        cx.spawn(async move |view, cx| {
            let mut tracked = super::session_review::TrackEdits::default();
            while let Ok(event) = events.recv().await {
                let batch: Vec<_> = std::iter::once(event)
                    .chain((0..15).map_while(|_| events.try_recv().ok()))
                    .collect();
                for event in batch.iter().filter_map(|event| event.as_ref().ok()) {
                    if !compacting {
                        tracked.observe(&app, &id, &worktree, event).await;
                    }
                }
                if view
                    .update(cx, |view, cx| {
                        let mut rewound = false;
                        for event in batch {
                            match event {
                                Ok(provider::Event::Steered { id: message, error }) => {
                                    view.settle_steer(&id, &message, error, cx);
                                }
                                Ok(event) => {
                                    rewound |= matches!(event, provider::Event::Rewound);
                                    if let Some(turn) = view.turns.get_mut(&id) {
                                        turn.receive(event, cx);
                                    }
                                }
                                Err(error) => {
                                    if let Some(turn) = view.turns.get_mut(&id) {
                                        turn.interrupted = true;
                                        turn.receive(
                                            provider::Event::Text {
                                                item: "turn-error".into(),
                                                role: "status",
                                                text: error.clone(),
                                                append: false,
                                            },
                                            cx,
                                        );
                                    }
                                    view.error = Some(error);
                                }
                            }
                        }
                        if let Some(turn) = view.turns.get_mut(&id) {
                            let provider_known = turn.session.provider_session_id.is_some()
                                && turn.journal.update.provider_session_id.is_none();
                            if rewound
                                || provider_known
                                || turn.checkpoint_at.elapsed() >= Duration::from_secs(8)
                            {
                                turn.journal
                                    .update
                                    .provider_session_id
                                    .clone_from(&turn.session.provider_session_id);
                                turn.checkpoint_at = Instant::now();
                                view.queue_layout_save(cx);
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = view.update(cx, |view, cx| {
                if tracked.captured {
                    if let Some(files) = view.project_files_mut(&project) {
                        files.reload_clean(cx);
                    }
                    if view.project == project {
                        view.refresh_files(cx);
                        view.load_active_file(cx);
                        if view.nav.sidebar == super::navigation::Sidebar::Changes {
                            view.load_changes(project, cx);
                        }
                    }
                }
                view.save_turn(&id, cx);
                if !compacting {
                    view.load_session_review(id, worktree, cx);
                }
            });
        })
        .detach();
        cx.notify();
        true
    }

    fn save_turn(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mut turn) = self.turns.remove(id) else {
            return;
        };
        if let Some(prompt) = turn.handoff_prompt.take() {
            if turn.interrupted && !turn.prompt_accepted {
                let queue = self.queues.entry(id.to_owned()).or_default();
                queue.paused = true;
                queue.messages.push_front(QueuedMessage::new(prompt));
                self.queue_layout_save(cx);
                cx.notify();
                return;
            }
            self.provider_switches.remove(id);
        }
        if turn.delivering_handoff && (turn.prompt_accepted || !turn.interrupted) {
            super::handoff::mark_delivered(&mut turn.session.blocks);
        }
        let finished = !turn.interrupted && !turn.compacting;
        if let Some(rewrite) = turn.rewrite.take() {
            if !rewrite.rewound {
                self.restore_turn_edit(
                    id,
                    rewrite.target,
                    rewrite.prompt.text,
                    rewrite.prompt.attachments,
                    cx,
                );
            } else if !turn.prompt_accepted && turn.interrupted {
                if let Some(blocks) = turn.session.blocks.as_array_mut() {
                    blocks.truncate(rewrite.target.start);
                }
                let mut prompt = rewrite.prompt;
                prompt.rewrite = None;
                let queue = self.queues.entry(id.to_owned()).or_default();
                queue.paused = true;
                queue.messages.push_front(QueuedMessage::new(prompt));
            }
        }
        if !turn.steering.is_empty() {
            let queue = self.queues.entry(id.to_owned()).or_default();
            queue.paused = true;
            for pending in turn.steering.drain(..).rev() {
                queue.messages.push_front(pending);
            }
        }
        if turn.interrupted {
            if let Some(queue) = self.queues.get_mut(id) {
                queue.paused = true;
            }
        }
        if let Some(blocks) = turn.session.blocks.as_array_mut() {
            blocks.extend(turn.output.iter().map(|item| item.block(true)));
            let elapsed = turn.started.elapsed().as_millis().min(i64::MAX as u128) as i64;
            let now = session_store::now_millis();
            for prompt in blocks
                .iter_mut()
                .skip(turn.journal.appended_from())
                .filter(|block| block["role"] == "user" && block["internal"] != true)
            {
                if let Some(start) = prompt["startedAt"].as_i64() {
                    prompt["durationMs"] = json!(now.saturating_sub(start).clamp(0, elapsed));
                }
            }
            if turn.compacting && !turn.interrupted {
                blocks.push(json!({"id":uuid::Uuid::new_v4().to_string(),"role":"status","text":"Context compacted"}));
            }
            if turn.planning && super::planning::finish(blocks, turn.interrupted) {
                if let Some(queue) = self.queues.get_mut(id) {
                    queue.paused = true;
                }
            }
            if let Some(plan_id) = turn.approved_plan.as_deref() {
                if let Some(plan) = blocks.iter_mut().find(|block| block["id"] == plan_id) {
                    plan["plan"]["status"] =
                        json!(if turn.interrupted { "ready" } else { "built" });
                }
            }
        }
        self.recoveries.insert(
            id.to_owned(),
            turn.journal
                .capture(&turn.session, std::iter::empty(), true),
        );
        self.queue_layout_save(cx);
        self.nav.set_title(id, &turn.session.title);
        if let Some(cached) = self.session_cache.get_mut(id) {
            let record = Rc::make_mut(cached);
            record.title.clone_from(&turn.session.title);
            record.harness.clone_from(&turn.session.harness);
            record.model.clone_from(&turn.session.model);
            record
                .model_settings
                .clone_from(&turn.session.model_settings);
            record
                .provider_account_id
                .clone_from(&turn.session.provider_account_id);
            record.blocks.clone_from(&turn.session.blocks);
            record
                .provider_session_id
                .clone_from(&turn.session.provider_session_id);
            record.context_used = turn.session.context_used;
            record.context_window = turn.session.context_window;
            if self.requested_session.as_deref() == Some(id) {
                self.session = Some(cached.clone());
            }
        }
        let id = id.to_owned();
        self.saving_sessions.insert(id.clone());
        let app = self.backend.clone();
        let work = cx.background_executor().spawn(async move {
            let summary = session_store::session_upsert(app.state(), turn.session)?;
            let record = session_store::session_get(app.state(), summary.id.clone())?;
            Ok::<_, String>((summary, record))
        });
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |view, cx| {
                view.saving_sessions.remove(&id);
                match result {
                    Ok((summary, record)) => {
                        view.recoveries.remove(&id);
                        if finished {
                            view.play_cue(super::sound::Cue::Finished);
                        }
                        if view.requested_session.as_deref() != Some(&id) {
                            view.finished_turns.insert(
                                id.clone(),
                                (
                                    summary.cwd.clone(),
                                    summary.title.clone(),
                                    summary.updated_at,
                                ),
                            );
                        }
                        let record = record.map(Rc::new);
                        view.nav.refresh_titles(std::slice::from_ref(&summary));
                        if view.project == summary.cwd {
                            view.sessions.retain(|session| session.id != summary.id);
                            view.sessions.insert(0, summary);
                        }
                        if let Some(record) = &record {
                            view.session_cache.insert(id.clone(), record.clone());
                        }
                        if view.requested_session.as_deref() == Some(&id) {
                            view.session = view.session_cache.get(&id).cloned();
                        }
                        view.dispatch_queue(&id, cx);
                        view.queue_layout_save(cx);
                    }
                    Err(error) => {
                        if let Some(queue) = view.queues.get_mut(&id) {
                            queue.paused = true;
                        }
                        view.queue_layout_save(cx);
                        view.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn settle_steer(
        &mut self,
        session: &str,
        id: &str,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(turn) = self.turns.get_mut(session) else {
            return;
        };
        let Some(index) = turn.steering.iter().position(|message| message.id == id) else {
            return;
        };
        let pending = turn.steering.remove(index);
        if let Some(error) = error {
            let queue = self.queues.entry(session.to_owned()).or_default();
            queue.paused |= turn.interrupted;
            queue.messages.push_back(pending);
            self.error = Some(format!("Follow-up queued. {error}"));
        } else {
            let provider_turn_id = (turn.session.harness == "codex")
                .then(|| turn.provider_turn_id.clone())
                .flatten();
            let mut message = user_message(&turn.session, &pending.prompt);
            if let Some(turn) = provider_turn_id {
                message["providerTurnId"] = json!(turn);
            }
            turn.item(id.to_owned(), "user").user_message = Some(message);
        }
        self.queue_layout_save(cx);
    }

    pub(super) fn live_turn(&self, session: &str) -> Vec<Value> {
        let Some(turn) = self.turns.get(session) else {
            return Vec::new();
        };
        let appended = if turn.handoff_prompt.is_some() { 2 } else { 1 };
        let mut blocks: Vec<_> = turn
            .rewrite
            .as_ref()
            .filter(|rewrite| !rewrite.rewound)
            .map(|rewrite| vec![rewrite.message.clone()])
            .unwrap_or_else(|| {
                turn.session
                    .blocks
                    .as_array()
                    .map(|blocks| blocks[blocks.len().saturating_sub(appended)..].to_vec())
                    .unwrap_or_default()
            });
        if turn.output.is_empty() {
            blocks.push(json!({"role":"status","text":if turn.compacting { "Compacting context…" } else { "Working…" }}));
        } else {
            blocks.extend(turn.output.iter().map(|item| item.block(false)));
        }
        blocks
    }

    pub(super) fn composer_view(&self, session: &SessionRecord, cx: &mut Context<Self>) -> Div {
        let turn = self.turns.get(&session.id);
        let saving = self.saving_sessions.contains(&session.id);
        let busy = turn.is_some() || saving;
        let mut composer = div().flex().flex_col().gap_1();
        if let Some(turn) = turn {
            composer = composer.child(self.turn_controls(session, turn, cx));
            if !turn.steering.is_empty() {
                composer = composer.child(div().text_xs().child("Sending follow-up…"));
            }
        } else if saving {
            composer = composer.child(div().text_sm().child("Saving conversation…"));
        }
        composer = composer.when_some(self.queued_messages(&session.id, cx), |row, queue| {
            row.child(queue)
        });
        if !busy {
            composer =
                composer.when_some(self.handoff_card(session, cx), |row, card| row.child(card));
            composer = composer
                .when_some(self.resume_with_context_card(session, cx), |row, card| {
                    row.child(card)
                });
            composer = composer.when_some(self.turn_action_view(session, cx), |row, picker| {
                row.child(picker)
            });
            composer = composer.when_some(self.session_review_card(session, cx), |row, review| {
                row.child(review)
            });
            composer =
                composer.when_some(self.plan_controls(session, cx), |row, plan| row.child(plan));
            composer = composer.when_some(self.edit_turn_controls(session, cx), |row, edit| {
                row.child(edit)
            });
        }
        composer.when(busy || !self.is_editing_turn(session), |row| {
            row.child(self.composer_input(session, busy, cx))
        })
    }

    fn turn_controls(
        &self,
        session: &SessionRecord,
        turn: &ActiveTurn,
        cx: &mut Context<Self>,
    ) -> Div {
        let session_id = session.id.clone();
        let elapsed = turn.started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        let caption = if turn.needs_input() {
            "Waiting for input".into()
        } else {
            format!(
                "Working for {}",
                super::turn_actions::elapsed_label(elapsed)
            )
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(
                turn.approvals
                    .iter()
                    .enumerate()
                    .map(|(index, (id, description))| {
                        let allow_id = id.clone();
                        let deny_id = id.clone();
                        let allow_session = session.id.clone();
                        let deny_session = session.id.clone();
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .bg(rgb(0x403622))
                            .child(div().flex_1().child(description.clone()))
                            .child(
                                control(("approval-allow", index))
                                    .child("Allow once")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.decide(&allow_session, allow_id.clone(), true, cx);
                                    })),
                            )
                            .child(control(("approval-deny", index)).child("Deny").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.decide(&deny_session, deny_id.clone(), false, cx);
                                }),
                            ))
                    }),
            )
            .when_some(turn.questions.first(), |view, form| {
                view.child(form.render(&session.id, cx))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(rgb(0xa8a8a8))
                            .child(caption),
                    )
                    .child(control("stop-turn").child("Stop").on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(turn) = this.turns.get_mut(&session_id) {
                                turn.interrupt();
                                cx.notify();
                            }
                        },
                    ))),
            )
    }

    fn composer_input(&self, session: &SessionRecord, busy: bool, cx: &mut Context<Self>) -> Div {
        let session_id = session.id.clone();
        let drop_session = session_id.clone();
        let planning = self.draft_plans.contains(&session.id)
            || self.drafts.get(&session.id).is_some_and(|input| {
                super::planning::split_command(input.read(cx).text().trim()).1
            });
        let compacting = !planning
            && self.drafts.get(&session.id).is_some_and(|input| {
                input
                    .read(cx)
                    .text()
                    .trim()
                    .eq_ignore_ascii_case("/compact")
            });
        let steering = !compacting
            && Provider::parse(&session.harness)
                .is_some_and(|provider| self.can_steer_followup(&session.id, provider, planning));
        if Provider::parse(&session.harness).is_none() {
            return div()
                .text_sm()
                .text_color(rgb(0xaaaaaa))
                .child(format!("{} history", provider_name(&session.harness)));
        }
        div()
            .flex()
            .flex_col()
            .bg(rgb(0x212121))
            .rounded_md()
            .p_2()
            .when_some(self.note_chip(&session.id, cx), |composer, note| {
                composer.child(note)
            })
            .when(
                session.harness != "fx"
                    || self
                        .draft_attachments
                        .get(&session.id)
                        .is_some_and(|files| !files.is_empty()),
                |composer| composer.child(self.attachment_chips(&session.id, cx)),
            )
            .child(
                self.with_mentions(
                    div()
                        .id("message-input")
                        .flex_1()
                        .min_w_0()
                        .max_h(px(128.))
                        .overflow_y_scroll()
                        .when(session.harness != "fx", |field| {
                            field.on_drop(cx.listener(
                                move |this, paths: &gpui::ExternalPaths, _, cx| {
                                    this.drop_attachments(drop_session.clone(), paths, cx);
                                },
                            ))
                        })
                        .p_2()
                        .children(self.drafts.get(&session.id).cloned()),
                    &session.id,
                    cx,
                ),
            )
            .child(self.composer_toolbar(session, busy, cx).when(
                !self.attachment_tasks.contains_key(&session.id),
                |row| {
                    let queued = self
                        .queues
                        .get(&session.id)
                        .is_some_and(|queue| !queue.messages.is_empty())
                        && !self
                            .pending_switch(session)
                            .is_some_and(|pending| pending.restart);
                    row.child(
                        control("send-message")
                            .child(if steering {
                                "Steer"
                            } else if busy || queued {
                                "Queue"
                            } else {
                                "Send"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send_message(&session_id, cx)
                            })),
                    )
                },
            ))
            .when(!busy, |row| {
                row.child(self.composer_options_view(session, cx))
            })
    }

    fn composer_toolbar(&self, session: &SessionRecord, busy: bool, cx: &mut Context<Self>) -> Div {
        let provider_id = session.id.clone();
        let access_id = session.id.clone();
        let plan_id = session.id.clone();
        let model_id = session.id.clone();
        let recent_id = session.id.clone();
        let setting_id = session.id.clone();
        let model = self.composer_model(session);
        let harness = self.composer_harness(session);
        let model_key = self.composer_model_key(session);
        let setting_key = model_key.clone();
        let file_session = session.id.clone();
        let folder_session = file_session.clone();
        let label = provider_name(harness).to_owned();
        let writable_provider = !busy && self.settings.available().next().is_some();
        div()
            .flex()
            .items_center()
            .gap_1()
            .text_size(super::theme::font_px(12.))
            .when(writable_provider, |row| {
                row.child(
                    control("composer-provider")
                        .p_1()
                        .child(label.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.composer_options =
                                Some(ComposerOptions::Providers(provider_id.clone()));
                            cx.notify();
                        })),
                )
            })
            .when(!writable_provider, |row| {
                row.child(div().text_color(rgb(0xa8a8a8)).child(label))
            })
            .when(!busy, |row| {
                row.child(
                    control("composer-model")
                        .p_1()
                        .truncate()
                        .max_w(px(140.))
                        .child(if model.is_empty() {
                            "Default model".into()
                        } else {
                            model.to_owned()
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let Some(key) = model_key.clone() else { return };
                            let input = cx.new(|cx| Input::new(String::new(), cx));
                            cx.observe(&input, |_, _, cx| cx.notify()).detach();
                            input.read(cx).focus_handle().focus(window, cx);
                            this.composer_options =
                                Some(ComposerOptions::Model(model_id.clone(), input));
                            this.discover_models(key, false, cx);
                            cx.notify();
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, _, window, cx| {
                                this.toggle_recent_models(&recent_id, window, cx);
                                cx.stop_propagation();
                            }),
                        ),
                )
            })
            .when(!busy && !model.is_empty(), |row| {
                row.child(
                    control("model-settings")
                        .p_1()
                        .child("Model settings")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(key) = setting_key.clone() {
                                this.composer_options =
                                    Some(ComposerOptions::ModelSettings(setting_id.clone()));
                                this.discover_models(key, false, cx);
                                cx.notify();
                            }
                        })),
                )
            })
            .when(
                !busy && harness != "antigravity" && !self.draft_plans.contains(&session.id),
                |row| {
                    row.child(
                        control("composer-access")
                            .p_1()
                            .truncate()
                            .child(access_label(&session.runtime_mode))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.composer_options =
                                    Some(ComposerOptions::Access(access_id.clone()));
                                cx.notify();
                            })),
                    )
                },
            )
            .child(
                control("composer-planning")
                    .p_1()
                    .when(self.draft_plans.contains(&session.id), |button| {
                        button.bg(rgb(0x324159))
                    })
                    .aria_label("Toggle Plan mode")
                    .child(if self.draft_plans.contains(&session.id) {
                        "Plan mode on"
                    } else {
                        "Plan mode"
                    })
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_plan_draft(&plan_id, cx)),
                    ),
            )
            .child(div().flex_1())
            .when(harness != "fx", |row| {
                row.child(
                    control("attach-files")
                        .p_1()
                        .child("Attach files")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_attachments(file_session.clone(), false, cx)
                        })),
                )
                .child(
                    control("attach-folder")
                        .p_1()
                        .child("Attach folder")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_attachments(folder_session.clone(), true, cx)
                        })),
                )
            })
    }

    fn composer_options_view(&self, session: &SessionRecord, cx: &mut Context<Self>) -> Div {
        let id = session.id.clone();
        let body = match &self.composer_options {
            Some(ComposerOptions::Providers(owner)) if owner == &id => div()
                .flex()
                .flex_wrap()
                .children(self.settings.available().map(|provider| {
                    let session = id.clone();
                    control(format!("select-provider-{}", provider.id()))
                        .child(provider_name(provider.id()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_composer_provider(&session, provider, cx)
                        }))
                })),
            Some(ComposerOptions::Access(owner)) if owner == &id => div()
                .flex()
                .flex_wrap()
                .children(ACCESS.iter().map(|(mode, label)| {
                    let mode = *mode;
                    let session = id.clone();
                    control(format!("select-mode-{mode}"))
                        .child(*label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_session_options(&session, cx, |record| {
                                record.runtime_mode = mode.into()
                            });
                        }))
                })),
            Some(ComposerOptions::Model(owner, input)) if owner == &id => {
                let Some(key) = self.composer_model_key(session) else {
                    return div();
                };
                let provider = key.provider;
                self.model_picker(
                    &key,
                    input,
                    self.composer_model(session),
                    move |this, choice: Choice, cx| {
                        this.choose_composer_model(&id, provider, choice, cx);
                    },
                    cx,
                )
            }
            Some(ComposerOptions::ModelSettings(owner)) if owner == &id => {
                let Some(key) = self.composer_model_key(session) else {
                    return div();
                };
                let choice = self.pending_switch(session).map_or_else(
                    || Choice::session(session),
                    |pending| pending.choice.clone(),
                );
                self.model_settings(
                    &key,
                    &choice,
                    move |this, setting, value, cx| {
                        if this.turns.contains_key(&id) || this.saving_sessions.contains(&id) {
                            return;
                        }
                        let switching = this
                            .session_cache
                            .get(&id)
                            .is_some_and(|session| this.pending_switch(session).is_some());
                        if let Some(pending) =
                            this.provider_switches.get_mut(&id).filter(|_| switching)
                        {
                            pending.choice.settings.insert(setting.into(), value);
                            this.queue_layout_save(cx);
                            cx.notify();
                            return;
                        }
                        this.update_session_options(&id, cx, |record| {
                            record.model_settings[setting] = json!(value)
                        });
                        this.composer_options = Some(ComposerOptions::ModelSettings(id.clone()));
                    },
                    cx,
                )
                .unwrap_or_else(|| {
                    let loading = self
                        .model_catalogs
                        .get(&key)
                        .is_none_or(|state| matches!(state, super::models::Catalog::Loading));
                    div().p_2().text_xs().child(if loading {
                        "Loading model settings…"
                    } else {
                        "No settings were reported for this model."
                    })
                })
            }
            Some(ComposerOptions::RecentModels {
                owner,
                focus,
                selected,
            }) if owner == &id => self.recent_models_menu(session, focus, *selected, cx),
            _ => return div(),
        };
        div()
            .border_t_1()
            .border_color(rgb(0x383838))
            .flex()
            .items_center()
            .child(div().flex_1().min_w_0().child(body))
            .child(
                control("close-composer-menu")
                    .p_1()
                    .child("×")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.composer_options = None;
                        cx.notify();
                    })),
            )
    }

    pub(super) fn toggle_recent_models(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_open
            || self.show_notes
            || self.nav.search.is_some()
            || self.current_diff.is_some()
            || self.turns.contains_key(id)
            || self.saving_sessions.contains(id)
        {
            return;
        }
        if matches!(&self.composer_options, Some(ComposerOptions::RecentModels { owner, .. }) if owner == id)
        {
            self.composer_options = None;
            self.pane_input(id, cx)
                .read(cx)
                .focus_handle()
                .focus(window, cx);
            cx.notify();
            return;
        }
        let Some(session) = self.session_cache.get(id) else {
            return;
        };
        let choices = self.recent_choices(session);
        let harness = self.composer_harness(session);
        let current_model = self.composer_model(session);
        let selected = choices
            .iter()
            .position(|model| model.harness == harness && model.choice.id == current_model)
            .unwrap_or_default();
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.composer_options = Some(ComposerOptions::RecentModels {
            owner: id.to_owned(),
            focus,
            selected,
        });
        cx.notify();
    }

    fn recent_choices(&self, session: &SessionRecord) -> Vec<Recent> {
        let harness = self.composer_harness(session);
        let current_model = self.composer_model(session);
        let mut choices: Vec<_> = self
            .settings
            .recent_models()
            .iter()
            .filter(|model| {
                model.harness == session.harness
                    || self
                        .settings
                        .available()
                        .any(|provider| provider.id() == model.harness)
            })
            .take(RECENT_LIMIT)
            .cloned()
            .collect();
        if !choices
            .iter()
            .any(|model| model.harness == harness && model.choice.id == current_model)
        {
            choices.truncate(RECENT_LIMIT - 1);
            choices.push(Recent {
                harness: harness.to_owned(),
                choice: self.pending_switch(session).map_or_else(
                    || Choice::session(session),
                    |pending| pending.choice.clone(),
                ),
            });
        }
        choices
    }

    fn recent_models_menu(
        &self,
        session: &SessionRecord,
        focus: &FocusHandle,
        selected: usize,
        cx: &Context<Self>,
    ) -> Div {
        let choices = self.recent_choices(session);
        let count = choices.len();
        let pick = choices.get(selected).cloned();
        let keyboard_id = session.id.clone();
        div().child(
            div()
                .id("recent-models")
                .key_context("RecentModels")
                .track_focus(focus)
                .flex()
                .flex_col()
                .p_1()
                .text_xs()
                .gap_1()
                .on_action(cx.listener(
                    move |this, _: &super::navigation::RecentModelPrevious, _, cx| {
                        this.move_recent_model(count, true, cx);
                    },
                ))
                .on_action(cx.listener(
                    move |this, _: &super::navigation::RecentModelNext, _, cx| {
                        this.move_recent_model(count, false, cx);
                    },
                ))
                .on_action(cx.listener(
                    move |this, _: &super::navigation::PickRecentModel, window, cx| {
                        if let Some(pick) = pick.clone() {
                            this.pick_recent_model(&keyboard_id, pick, window, cx);
                        }
                    },
                ))
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_color(rgb(0xa1a1a1))
                        .child("Recent models"),
                )
                .children(choices.into_iter().enumerate().map(|(index, model)| {
                    let owner = session.id.clone();
                    let display = if model.choice.id.is_empty() {
                        "Default model"
                    } else {
                        super::acp::native_model(&model.choice.id)
                    };
                    let label = format!("{} · {display}", provider_name(&model.harness));
                    let current = model.harness == self.composer_harness(session)
                        && model.choice.id == self.composer_model(session);
                    control(format!("recent-model-{index}"))
                        .p_1()
                        .w_full()
                        .when(index == selected, |option| option.bg(rgb(0x324159)))
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(div().flex_1().truncate().child(label))
                                .when(current, |row| row.child("Current")),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick_recent_model(&owner, model.clone(), window, cx);
                        }))
                })),
        )
    }

    fn move_recent_model(&mut self, count: usize, backwards: bool, cx: &mut Context<Self>) {
        if count == 0 {
            return;
        }
        if let Some(ComposerOptions::RecentModels { selected, .. }) = self.composer_options.as_mut()
        {
            let offset = if backwards { count - 1 } else { 1 };
            *selected = (*selected + offset) % count;
            cx.notify();
        }
    }

    fn pick_recent_model(
        &mut self,
        id: &str,
        model: Recent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(provider) = Provider::parse(&model.harness) {
            self.choose_composer_model(id, provider, model.choice, cx);
            self.pane_input(id, cx)
                .read(cx)
                .focus_handle()
                .focus(window, cx);
        }
    }

    pub(super) fn choose_composer_model(
        &mut self,
        id: &str,
        provider: Provider,
        mut choice: Choice,
        cx: &mut Context<Self>,
    ) {
        if self.turns.contains_key(id)
            || self.saving_sessions.contains(id)
            || self.recoveries.contains_key(id)
        {
            return;
        }
        let Some(record) = self.session_cache.get(id) else {
            return;
        };
        let restart = record.harness == provider.id()
            && self
                .pending_switch(record)
                .is_some_and(|pending| pending.restart);
        if record.harness != provider.id() || restart {
            if !self
                .settings
                .available()
                .any(|available| available == provider)
            {
                return;
            }
            if record.provider_session_id.is_some()
                || record
                    .blocks
                    .as_array()
                    .is_none_or(|blocks| !blocks.is_empty())
            {
                if let Some(pending) = self.pending_switch(record) {
                    if pending.harness == provider.id() && pending.choice.id == choice.id {
                        choice = pending.choice.clone();
                    }
                }
                self.provider_switches.insert(
                    id.to_owned(),
                    super::handoff::Pending {
                        origin: super::handoff::Origin::session(record),
                        harness: provider.id().into(),
                        choice: choice.clone(),
                        restart,
                    },
                );
                self.composer_options = None;
                self.remember_model(provider.id(), choice, cx);
                self.queue_layout_save(cx);
                cx.notify();
                return;
            }
            self.change_provider(id, provider, cx);
        } else if record.model == choice.id {
            choice = Choice::session(record);
        }
        if self.provider_switches.remove(id).is_some() {
            self.queue_layout_save(cx);
        }
        self.update_session_options(id, cx, |record| {
            record.model.clone_from(&choice.id);
            record.model_settings = json!(choice.settings);
        });
        self.remember_model(provider.id(), choice, cx);
    }

    fn select_composer_provider(&mut self, id: &str, provider: Provider, cx: &mut Context<Self>) {
        let Some(record) = self.session_cache.get(id) else {
            return;
        };
        let choice = if record.harness == provider.id() {
            Choice::session(record)
        } else if let Some(pending) = self
            .pending_switch(record)
            .filter(|pending| pending.harness == provider.id())
        {
            pending.choice.clone()
        } else {
            self.settings.default_model(provider.id())
        };
        self.choose_composer_model(id, provider, choice, cx);
    }

    fn change_provider(&mut self, id: &str, provider: Provider, cx: &mut Context<Self>) {
        let Some(record) = self.session_cache.get(id) else {
            return;
        };
        let account = self
            .settings
            .account(&record.cwd, provider.id())
            .filter(|account| account != "default");
        self.prefer_provider(provider, cx);
        let default_model = self.settings.default_model(provider.id());
        let title = format!("New {} session", provider_name(provider.id()));
        self.update_session_options(id, cx, |record| {
            if record.provider_session_id.is_none()
                && record.blocks.as_array().is_some_and(Vec::is_empty)
            {
                record.harness = provider.id().into();
                record.title = title;
                record.model = default_model.id;
                record.model_settings = json!(default_model.settings);
                record.provider_account_id = account;
            }
        });
    }

    fn update_session_options(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut SessionRecord),
    ) {
        if self.turns.contains_key(id) || self.saving_sessions.contains(id) {
            return;
        }
        if let Some(record) = self.session_cache.get_mut(id) {
            apply(Rc::make_mut(record));
            self.nav.set_title(id, &record.title);
            if self.requested_session.as_deref() == Some(id) {
                self.session = Some(record.clone());
            }
            self.composer_options = None;
            cx.notify();
        }
    }

    fn decide(&mut self, session: &str, id: Value, allow: bool, cx: &mut Context<Self>) {
        if let Some(turn) = self.turns.get_mut(session) {
            turn.process.decide(id.clone(), allow);
            turn.approvals.retain(|(request, _)| *request != id);
            cx.notify();
        }
    }
}

const ACCESS: [(&str, &str); 4] = [
    ("supervised", "Supervised"),
    ("auto-accept-edits", "Auto-accept edits"),
    ("auto", "Auto"),
    ("full-access", "Full access"),
];

fn access_label(mode: &str) -> &'static str {
    ACCESS
        .iter()
        .find_map(|(id, label)| (*id == mode).then_some(*label))
        .unwrap_or("Access mode")
}

fn append_user_message(session: &mut SessionUpsert, prompt: &Prompt) {
    let message = user_message(session, prompt);
    if let Some(blocks) = session.blocks.as_array_mut() {
        blocks.push(message);
    }
}

fn user_message(session: &SessionUpsert, prompt: &Prompt) -> Value {
    let mut block = json!({"id":uuid::Uuid::new_v4().to_string(),"role":"user","text":prompt.text});
    block["startedAt"] = json!(session_store::now_millis());
    let name = super::acp::native_model(&session.model);
    block["turnModel"] = json!({
        "harness":session.harness,
        "id":session.model,
        "name":if name.is_empty() { "Default model" } else { name },
    });
    if !prompt.attachments.is_empty() {
        block["attachments"] = json!(prompt.attachments);
    }
    if prompt.planning || prompt.approved_plan.is_some() {
        block["intent"] = json!(if prompt.planning { "plan" } else { "build" });
    }
    if let Some(plan_id) = &prompt.approved_plan {
        block["approvedPlanId"] = json!(plan_id);
    }
    if let Some(review) = &prompt.second_opinion {
        block["secondOpinion"] = review.clone();
    }
    if prompt.compacts_context() {
        block["internal"] = json!(true);
    }
    if let Some(note) = &prompt.note {
        block["noteCard"] =
            json!({"id":note.id,"slug":note.slug,"title":note.title,"sourceCwd":note.source_cwd});
    }
    block
}

pub(super) fn session_update(session: &SessionRecord) -> SessionUpsert {
    SessionUpsert {
        id: session.id.clone(),
        cwd: session.cwd.clone(),
        harness: session.harness.clone(),
        model: session.model.clone(),
        model_settings: session.model_settings.clone(),
        runtime_mode: session.runtime_mode.clone(),
        title: session.title.clone(),
        provider_session_id: session.provider_session_id.clone(),
        provider_account_id: session.provider_account_id.clone(),
        blocks: session.blocks.clone(),
        context_used: session.context_used,
        context_window: session.context_window,
        branch: session.branch.clone(),
        worktree_cwd: session.worktree_cwd.clone(),
        linked_work_item: session.linked_work_item.clone(),
    }
}
