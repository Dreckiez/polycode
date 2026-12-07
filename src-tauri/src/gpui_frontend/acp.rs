use std::{collections::HashMap, time::Duration};

use super::attachments::Prompt;
use async_channel::Sender;
use gpui::{BackgroundExecutor, FutureExt};
use serde_json::{json, Value};

use super::provider::{report_steer, Child, Event, Message, Provider};
use super::questions::{Answer, Question};
use crate::session_store::SessionUpsert;

struct Permission {
    allow: Option<String>,
    deny: Option<String>,
}

struct Acp<'a> {
    child: Child,
    events: &'a Sender<Result<Event, String>>,
    provider: Provider,
    mode: &'a str,
    planning: bool,
    thread: Option<String>,
    permission_requests: HashMap<Value, Permission>,
    questions: HashMap<Value, Vec<Question>>,
    next_id: u64,
    stderr: Option<String>,
    executor: BackgroundExecutor,
}

pub(super) async fn run(
    mut child: Child,
    provider: Provider,
    session: SessionUpsert,
    prompt: Prompt,
    events: &Sender<Result<Event, String>>,
    executor: BackgroundExecutor,
) -> Result<(), String> {
    let model = native_model(&session.model);
    let effort = string(&session.model_settings, &["effort", "reasoning"]);
    let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
    let mode = session.runtime_mode.as_str();
    let mut args: Vec<String> = match provider {
        Provider::Grok => ["--no-auto-update", "agent", "--no-leader"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        _ => vec!["acp".into()],
    };
    if provider != Provider::Cursor && !model.is_empty() {
        args.extend(["--model".into(), model.into()]);
    }
    if provider == Provider::Grok {
        if let Some(effort) = effort {
            args.extend(["--reasoning-effort".into(), effort.into()]);
        }
        if prompt.planning {
            args.extend(["--permission-mode".into(), "plan".into()]);
        } else if mode == "full-access" {
            args.push("--always-approve".into());
        }
        args.push("stdio".into());
    }
    child.spawn(args, cwd.clone(), None)?;

    let mut acp = Acp {
        child,
        events,
        provider,
        mode,
        planning: prompt.planning,
        thread: None,
        permission_requests: HashMap::new(),
        questions: HashMap::new(),
        next_id: 0,
        stderr: None,
        executor,
    };
    let result = acp.converse(cwd, &session, model, effort, prompt).await;
    match result {
        Ok(_) | Err(Failure::Stopped) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

enum Failure {
    Stopped,
    Remote(String),
    Transport(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => f.write_str("Turn cancelled"),
            Self::Remote(message) | Self::Transport(message) => f.write_str(message),
        }
    }
}

impl Acp<'_> {
    async fn converse(
        &mut self,
        cwd: &str,
        session: &SessionUpsert,
        model: &str,
        effort: Option<&str>,
        prompt: Prompt,
    ) -> Result<(), Failure> {
        let init = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false
                    },
                    "clientInfo": {"name": "polycode", "version": env!("CARGO_PKG_VERSION")}
                }),
                false,
            )
            .await?;
        let method = match self.provider {
            Provider::Cursor => Some("cursor_login"),
            Provider::Grok => grok_auth(&init),
            _ => None,
        };
        if let Some(method) = method {
            let _ = self
                .optional(
                    "authenticate",
                    json!({"methodId": method, "_meta": {"headless": self.provider == Provider::Grok}}),
                )
                .await?;
        }
        let mut params = json!({"cwd":cwd,"mcpServers":[]});
        let setup = if let Some(thread) = &session.provider_session_id {
            let resumed = if self.provider == Provider::Cursor {
                None
            } else {
                self.optional("session/resume", json!({"sessionId": thread}))
                    .await?
            };
            if let Some(resumed) = resumed {
                resumed
            } else {
                params["sessionId"] = json!(thread);
                self.request("session/load", params, false)
                    .await
                    .map_err(|error| match error {
                        Failure::Remote(message) => {
                            Failure::Remote(format!("Could not resume this session. {message}"))
                        }
                        other => other,
                    })?
            }
        } else {
            if self.provider == Provider::Grok {
                params["_meta"] = match self.mode {
                    "full-access" => json!({"yoloMode": true}),
                    "auto" => json!({"autoMode": true}),
                    _ => json!({}),
                };
            }
            self.request("session/new", params, false).await?
        };
        let thread = string(&setup, &["sessionId", "session_id"])
            .map(str::to_owned)
            .or_else(|| session.provider_session_id.clone())
            .ok_or_else(|| Failure::Remote("The provider did not return a session ID".into()))?;
        self.thread = Some(thread.clone());
        self.emit(Event::Thread(thread.clone()));

        let mut config = setup["configOptions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !model.is_empty() {
            let model_config = config
                .iter()
                .find(|option| option["category"] == "model" || option["id"] == "model");
            let config_id = model_config
                .and_then(|option| string(option, &["id"]))
                .filter(|id| *id != "provider")
                .unwrap_or("model");
            if self.provider == Provider::Grok
                || self
                    .change_config(&thread, config_id, json!(model))
                    .await?
                    .is_none()
            {
                self.optional(
                    "session/set_model",
                    json!({"sessionId":thread,"modelId":model}),
                )
                .await?;
            }
        }
        match self.provider {
            Provider::Fx if self.planning => {
                self.request(
                    "session/set_mode",
                    json!({"sessionId":thread,"modeId":"ask"}),
                    false,
                )
                .await?;
            }
            Provider::Fx => {
                self.optional(
                    "session/set_mode",
                    json!({"sessionId": thread, "modeId": "code"}),
                )
                .await?;
            }
            Provider::Grok if effort.is_some() => {
                self.optional(
                    "session/set_mode",
                    json!({"sessionId": thread, "modeId": effort}),
                )
                .await?;
            }
            _ => {}
        }
        if let Some(settings) = session.model_settings.as_object() {
            for (id, value) in settings {
                let option = config.iter().find(|option| {
                    option["id"]
                        .as_str()
                        .is_some_and(|key| key.eq_ignore_ascii_case(id))
                        || (matches!(id.as_str(), "effort" | "reasoning")
                            && option["category"] == "thought_level"
                            && option["id"] != "thinking")
                });
                if let Some(id) = option.and_then(|option| string(option, &["id"])) {
                    if id != "provider" {
                        if let Some(updated) =
                            self.change_config(&thread, id, value.clone()).await?
                        {
                            if let Some(options) = updated["configOptions"].as_array() {
                                config = options.clone();
                            }
                        }
                    }
                }
            }
        }
        if prompt.compacts_context() {
            self.request(
                "_x.ai/compact_conversation",
                json!({"sessionId":thread}),
                true,
            )
            .await?;
            return Ok(());
        }
        let content = prompt.acp().await;
        self.request(
            "session/prompt",
            json!({"sessionId":thread,"prompt":content}),
            true,
        )
        .await?;
        Ok(())
    }

    async fn change_config(
        &mut self,
        thread: &str,
        id: &str,
        value: Value,
    ) -> Result<Option<Value>, Failure> {
        let value = if self.provider == Provider::Fx && !value.is_string() {
            json!(value.to_string())
        } else {
            value
        };
        self.optional(
            "session/set_config_option",
            json!({"sessionId":thread,"configId":id,"value":value}),
        )
        .await
    }

    async fn optional(&mut self, method: &str, data: Value) -> Result<Option<Value>, Failure> {
        match self.request(method, data, false).await {
            Ok(value) => Ok(Some(value)),
            Err(Failure::Remote(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn request(&mut self, method: &str, params: Value, live: bool) -> Result<Value, Failure> {
        if live {
            return self.request_inner(method, params, true).await;
        }
        let executor = self.executor.clone();
        self.request_inner(method, params, false)
            .with_timeout(Duration::from_secs(30), &executor)
            .await
            .map_err(|_| Failure::Transport(format!("Timed out waiting for {method}")))?
    }

    async fn request_inner(
        &mut self,
        method: &str,
        params: Value,
        live: bool,
    ) -> Result<Value, Failure> {
        self.next_id += 1;
        let request = self.next_id;
        self.write(json!({"jsonrpc":"2.0","id":request,"method":method,"params":params}))?;
        loop {
            match self.child.read().await {
                Ok(Message::Stdout(line)) => {
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if let Some(method) = message["method"].as_str() {
                        if let Some(id) = message.get("id") {
                            self.incoming_request(id.clone(), method, &message["params"], live)?;
                        } else if live && method == "session/update" {
                            self.update(&message["params"]);
                        }
                    } else if message["id"] == request {
                        if let Some(error) = message.get("error") {
                            return Err(Failure::Remote(
                                string(error, &["message"])
                                    .map_or_else(|| error.to_string(), str::to_owned),
                            ));
                        }
                        return Ok(message["result"].clone());
                    }
                }
                Ok(Message::Stderr(line)) if !line.trim().is_empty() => {
                    self.stderr = Some(line.trim().chars().take(400).collect());
                }
                Ok(Message::Decide { id, allow }) => {
                    if let Some(choices) = self.permission_requests.remove(&id) {
                        let option = if allow { choices.allow } else { choices.deny };
                        self.respond_to_permission(&id, option.as_deref())?;
                        self.emit(Event::ApprovalClosed(id));
                    }
                }
                Ok(Message::Answer { id, answers }) => {
                    if let Some(questions) = self.questions.remove(&id) {
                        self.respond_to_questions(&id, &questions, &answers)?;
                    }
                }
                Ok(Message::Stop) => {
                    if let Some(thread) = &self.thread {
                        let _ = self.write(json!({
                            "jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":thread}
                        }));
                    }
                    return Err(Failure::Stopped);
                }
                Ok(Message::Steer { id, prompt }) => {
                    let result = if let Some(thread) = self
                        .thread
                        .as_ref()
                        .filter(|_| live && self.provider == Provider::Cursor)
                    {
                        let content = prompt.acp().await;
                        self.child.write(json!({"jsonrpc":"2.0","method":"session/steer","params":{"sessionId":thread,"prompt":content}}))
                    } else {
                        Err("The provider has no active turn to steer".into())
                    };
                    report_steer(self.events, id, result);
                }
                Ok(Message::Ended(code)) => {
                    return Err(Failure::Transport(self.stderr.take().unwrap_or_else(
                        || format!("The provider exited while waiting for {method} ({code:?})"),
                    )));
                }
                Err(_) => return Err(Failure::Transport("The provider connection closed".into())),
                Ok(Message::Stderr(_) | Message::Stream(_) | Message::StreamEnded(_)) => {}
            }
        }
    }

    fn incoming_request(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        live: bool,
    ) -> Result<(), Failure> {
        if method == "cursor/create_plan" && live {
            if let Some(plan) = string(params, &["plan"]) {
                self.emit(Event::Text {
                    item: format!("plan-{id}"),
                    role: "plan",
                    text: plan.to_owned(),
                    append: false,
                });
            }
            return self.write(
                json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"accepted"}}}),
            );
        }
        if matches!(method, "_x.ai/exit_plan_mode" | "x.ai/exit_plan_mode") {
            if let Some(text) = string(params, &["plan", "text"]) {
                self.emit(Event::Text {
                    item: format!("plan-{id}"),
                    role: "plan",
                    text: text.to_owned(),
                    append: false,
                });
            }
            return self.write(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":"abandoned"}}));
        }
        if matches!(
            method,
            "cursor/ask_question" | "x.ai/ask_user_question" | "_x.ai/ask_user_question"
        ) {
            let questions = Question::parse(params);
            if !live || questions.is_empty() {
                return self.respond_to_questions(&id, &[], &[]);
            }
            self.questions.insert(id.clone(), questions.clone());
            self.emit(Event::Questions { id, questions });
            return Ok(());
        }
        if method != "session/request_permission" {
            return self.write(json!({
                "jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("Method unavailable: {method}")}
            }));
        }
        let options = params["options"].as_array().map_or(&[][..], Vec::as_slice);
        let choices = Permission {
            allow: permission_option(options, &["allow_once", "allow_always", "allow"]),
            deny: permission_option(options, &["reject_once", "reject_always", "reject", "deny"]),
        };
        if !live {
            return self.respond_to_permission(&id, None);
        }
        let tool = params
            .get("toolCall")
            .or_else(|| params.get("tool_call"))
            .or_else(|| params.pointer("/subject/toolCall"))
            .or_else(|| params.get("subject"))
            .unwrap_or(params);
        let kind = string(tool, &["kind"]).unwrap_or("other");
        if self.planning {
            let option = if matches!(kind, "read" | "search") {
                choices.allow.as_deref()
            } else {
                choices.deny.as_deref()
            };
            return self.respond_to_permission(&id, option);
        }
        let approve = self.provider == Provider::Fx
            || matches!(self.mode, "full-access" | "auto")
            || (self.mode == "auto-accept-edits"
                && matches!(kind, "read" | "search" | "edit" | "delete" | "move"));
        if approve && choices.allow.is_some() {
            return self.respond_to_permission(&id, choices.allow.as_deref());
        }
        let description = string(tool, &["title", "name"]).unwrap_or("Tool permission");
        let detail = tool
            .get("rawInput")
            .or_else(|| tool.get("input"))
            .map(|input| input.to_string().chars().take(2000).collect::<String>());
        self.permission_requests.insert(id.clone(), choices);
        self.emit(Event::Approval {
            id,
            description: detail.map_or_else(
                || description.to_owned(),
                |text| format!("{description}\n{text}"),
            ),
            permissions: None,
        });
        Ok(())
    }

    fn respond_to_permission(&self, id: &Value, option: Option<&str>) -> Result<(), Failure> {
        let outcome = option.map_or_else(
            || json!({"outcome":"cancelled"}),
            |id| json!({"outcome":"selected","optionId":id}),
        );
        self.write(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
    }

    fn respond_to_questions(
        &self,
        id: &Value,
        questions: &[Question],
        answers: &[Answer],
    ) -> Result<(), Failure> {
        let result = if self.provider == Provider::Cursor {
            let choices: Vec<_> = questions
                .iter()
                .map(|question| {
                    let selected = answers
                        .iter()
                        .find(|answer| answer.id == question.id)
                        .map_or(&[][..], |answer| answer.selected.as_slice());
                    json!({"questionId":question.id,"selectedOptionIds":selected})
                })
                .collect();
            let outcome = if answers.iter().any(|answer| !answer.selected.is_empty()) {
                json!({"outcome":"answered","answers":choices})
            } else {
                json!({"outcome":"skipped","reason":"User skipped"})
            };
            json!({"outcome":outcome})
        } else if answers.is_empty() {
            json!({"outcome":"skip_interview"})
        } else {
            let answers: serde_json::Map<String, Value> = questions
                .iter()
                .filter_map(|question| {
                    let answer = answers.iter().find(|answer| answer.id == question.id)?;
                    let value = if question.multiple {
                        json!(answer.labels)
                    } else {
                        json!(answer.labels.first()?)
                    };
                    Some((question.prompt.clone(), value))
                })
                .collect();
            json!({"outcome":"accepted","answers":answers})
        };
        self.write(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    fn update(&self, params: &Value) {
        let update = params.get("update").unwrap_or(params);
        let kind = string(update, &["sessionUpdate", "session_update", "type"]).unwrap_or("");
        let role = match kind {
            "agent_message" | "agent_message_chunk" => "assistant",
            "agent_thought" | "agent_thought_chunk" => "reasoning",
            _ => "",
        };
        if !role.is_empty() {
            let text = content_text(update.get("content").unwrap_or(&update["text"]));
            if !text.is_empty() {
                self.emit(Event::Text {
                    item: role.into(),
                    role,
                    text,
                    append: true,
                });
            }
        } else if matches!(
            kind,
            "tool_call" | "tool_call_update" | "tool_call_content_chunk"
        ) {
            let tool = update
                .get("toolCall")
                .or_else(|| update.get("tool_call"))
                .unwrap_or(update);
            if let Some(item) = string(tool, &["toolCallId", "tool_call_id"])
                .or_else(|| string(update, &["toolCallId", "tool_call_id"]))
            {
                let mut fields = serde_json::Map::new();
                for field in ["title", "kind", "status"] {
                    if let Some(value) = tool.get(field).or_else(|| update.get(field)) {
                        fields.insert(field.into(), value.clone());
                    }
                }
                let paths: Vec<_> = ["locations", "content"]
                    .into_iter()
                    .flat_map(|key| {
                        tool.get(key)
                            .or_else(|| update.get(key))
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                    })
                    .filter_map(|location| location["path"].as_str())
                    .collect();
                if !paths.is_empty() {
                    fields.insert("paths".into(), json!(paths));
                }
                self.emit(Event::Tool {
                    item: item.into(),
                    fields: Value::Object(fields),
                });
                let output = content_text(update.get("content").unwrap_or(&tool["content"]));
                if !output.is_empty() {
                    self.emit(Event::ToolOutput {
                        item: item.into(),
                        text: output,
                    });
                }
            }
        } else if matches!(kind, "plan" | "current_plan") {
            let rows = update.get("entries").unwrap_or(&update["plan"]);
            if let Some(tasks) =
                super::tasks::snapshot("agent-plan", rows, update["description"].as_str())
            {
                self.emit(tasks);
            } else if let Some(plan) = update["text"].as_str() {
                self.emit(Event::Text {
                    item: "acp-plan".into(),
                    role: "plan",
                    text: plan.to_owned(),
                    append: false,
                });
            }
        } else if kind == "usage_update" {
            self.emit(Event::Context {
                used: update["used"].as_i64(),
                window: update["size"].as_i64(),
            });
        }
    }

    fn write(&self, json: Value) -> Result<(), Failure> {
        self.child.write(json).map_err(Failure::Transport)
    }

    fn emit(&self, event: Event) {
        let _ = self.events.try_send(Ok(event));
    }
}

fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(content_text)
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) => value
            .get("text")
            .or_else(|| value.get("content"))
            .map(content_text)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn permission_option(options: &[Value], candidates: &[&str]) -> Option<String> {
    candidates.iter().find_map(|candidate| {
        options.iter().find_map(|option| {
            let id = string(option, &["optionId", "option_id"])?;
            let kind = string(option, &["kind"]).unwrap_or(id);
            (kind.replace('-', "_") == *candidate).then(|| id.to_owned())
        })
    })
}

fn string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value[*key].as_str().filter(|value| !value.is_empty()))
}

fn grok_auth(init: &Value) -> Option<&str> {
    let methods = init["authMethods"]
        .as_array()?
        .iter()
        .filter_map(|method| string(method, &["id"]).filter(|id| *id != "grok.com"));
    let default = string(&init["_meta"], &["defaultAuthMethodId"]);
    methods.min_by_key(|method| match *method {
        "xai.api_key" => 0,
        method if Some(method) == default => 1,
        "cached_token" => 2,
        _ => 3,
    })
}

pub(super) fn native_model(model: &str) -> &str {
    let model = model.trim();
    let model = model.split_once(':').map_or(model, |(_, value)| value);
    model.split_once('[').map_or(model, |(value, _)| value)
}
