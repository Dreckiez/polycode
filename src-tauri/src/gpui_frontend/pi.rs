use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use super::attachments::Prompt;
use async_channel::Sender;
use gpui::{BackgroundExecutor, FutureExt};
use serde_json::{json, Value};

use super::{
    acp::native_model,
    provider::{report_steer, Child, Event, Message, Provider},
    questions::{OptionItem, Question},
};
use crate::session_store::SessionUpsert;

enum ExtensionRequest {
    Confirm,
    Choose,
    Input,
}

struct Rpc<'a> {
    child: Child,
    events: &'a Sender<Result<Event, String>>,
    sequence: u64,
    stopped: bool,
    stderr: Option<String>,
    extensions: HashMap<String, ExtensionRequest>,
    executor: BackgroundExecutor,
    steering: HashMap<String, String>,
    prompt_running: bool,
    provider: Provider,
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
    let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
    if prompt.planning {
        args.extend([
            "--tools".into(),
            if provider == Provider::Omp {
                "read,grep,glob,lsp"
            } else {
                "read,grep,find,ls"
            }
            .into(),
        ]);
    }
    if let Some(thread) = &session.provider_session_id {
        let flag = if provider == Provider::Omp {
            "--resume"
        } else {
            "--session"
        };
        args.extend([flag.into(), thread.clone()]);
    }
    if model
        .split_once('/')
        .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
    {
        args.extend(["--model".into(), model.into()]);
    }
    child.spawn(
        args,
        session.worktree_cwd.clone().unwrap_or(session.cwd),
        None,
    )?;
    let mut rpc = Rpc {
        child,
        events,
        sequence: 0,
        stopped: false,
        stderr: None,
        extensions: HashMap::new(),
        executor,
        steering: HashMap::new(),
        prompt_running: false,
        provider,
    };
    let result = rpc
        .converse(
            provider,
            session.provider_session_id.as_deref(),
            &session.model_settings,
            &session.blocks,
            prompt,
        )
        .await;
    if rpc.stopped {
        Ok(())
    } else {
        result
    }
}

impl Rpc<'_> {
    async fn converse(
        &mut self,
        provider: Provider,
        resumed: Option<&str>,
        settings: &Value,
        blocks: &Value,
        prompt: Prompt,
    ) -> Result<(), String> {
        let state = self.command(json!({"type":"get_state"})).await?;
        if let Some(id) = session_id(&state) {
            if resumed.is_some_and(|resumed| resumed != id) {
                return Err("The provider did not resume the selected conversation".into());
            }
            self.emit(Event::Thread(id.into()));
        } else if resumed.is_some() {
            return Err("The provider did not confirm the selected conversation".into());
        }
        self.emit(Event::Context {
            used: None,
            window: state["model"]["contextWindow"].as_i64(),
        });
        if let Some(level) = settings["thinking"].as_str() {
            self.command(json!({"type":"set_thinking_level","level":level}))
                .await?;
        }
        if provider == Provider::Omp {
            let enabled = settings["fast"]
                .as_bool()
                .or_else(|| match settings["fast"].as_str() {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                });
            if let Some(enabled) = enabled {
                self.command(json!({"type":"set_fast_mode","enabled":enabled}))
                    .await?;
            }
        }

        if prompt.compacts_context() {
            let executor = self.executor.clone();
            let result = self
                .command_inner(json!({"type":"compact"}))
                .with_timeout(Duration::from_secs(180), &executor)
                .await
                .map_err(|_| "Timed out compacting context")??;
            self.emit(Event::Context {
                used: result["estimatedTokensAfter"]
                    .as_i64()
                    .filter(|used| *used > 0),
                window: state["model"]["contextWindow"].as_i64(),
            });
            return Ok(());
        }
        let command = prompt.pi().await;
        let submitted_text = command["message"].as_str().unwrap_or_default().to_owned();
        if let Some(target) = &prompt.rewrite {
            let messages = self.command(json!({"type":"get_fork_messages"})).await?;
            let (entry, text) = latest_user_message(&messages)
                .ok_or("The provider did not expose a user message to edit")?;
            if !target.matches_message(blocks, entry, text) {
                return Err(
                    "The latest provider turn no longer matches the message being edited".into(),
                );
            }
            let fork = self.command(json!({"type":"fork","entryId":entry})).await?;
            if fork["cancelled"] == true {
                return Err("The provider cancelled the edit".into());
            }
            let state = self.command(json!({"type":"get_state"})).await?;
            let id = session_id(&state).ok_or("The provider did not confirm the forked session")?;
            self.emit(Event::Thread(id.to_owned()));
            self.emit(Event::Rewound);
        }
        let request = self.write_command(command)?;
        self.prompt_running = true;
        let mut error = None;
        let mut retrying = false;
        let mut compacting = false;
        let mut assistant_streams = HashSet::new();
        loop {
            let frame = self.frame().await?;
            let kind = frame["type"].as_str().unwrap_or_default();
            let message = &frame["message"];
            if (kind == "response" && frame["id"] == request)
                || (kind == "prompt_result" && frame["id"] == request)
            {
                if frame["success"] == false {
                    return Err(frame["error"]
                        .as_str()
                        .unwrap_or("The prompt was declined")
                        .into());
                }
                if frame["agentInvoked"] == false || frame["data"]["agentInvoked"] == false {
                    self.emit(Event::PromptAccepted);
                    return Ok(());
                }
            }
            match kind {
                "message_start" if message["role"] == "user" => {
                    self.emit(Event::PromptAccepted);
                }
                "message_update" => {
                    let update = &frame["assistantMessageEvent"];
                    let role = match update["type"].as_str() {
                        Some("text_delta") => Some("assistant"),
                        Some("thinking_delta") => Some("reasoning"),
                        _ => None,
                    };
                    if let Some(role) = role {
                        if let Some(text) = update["delta"].as_str() {
                            assistant_streams.insert(role);
                            self.emit(Event::Text {
                                item: role.into(),
                                role,
                                text: text.into(),
                                append: true,
                            });
                        }
                    }
                }
                "message_end" if message["role"] == "assistant" => {
                    if message["stopReason"] == "error" {
                        error = Some(
                            message["errorMessage"]
                                .as_str()
                                .unwrap_or("The agent turn failed")
                                .to_owned(),
                        );
                    }
                    for (role, field) in [("assistant", "text"), ("reasoning", "thinking")] {
                        if !assistant_streams.remove(role) {
                            let text = content(&message["content"], field);
                            if !text.is_empty() {
                                self.emit(Event::Text {
                                    item: role.into(),
                                    role,
                                    text,
                                    append: true,
                                });
                            }
                        }
                    }
                }
                "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                    self.tool(&frame, kind);
                }
                "compaction_start" => compacting = true,
                "compaction_end" => compacting = false,
                "auto_retry_start" => retrying = true,
                "auto_retry_end" => retrying = false,
                _ => {}
            }
            let usage = frame
                .get("usage")
                .filter(|usage| usage.is_object())
                .or_else(|| {
                    (message["role"] == "assistant")
                        .then(|| message.get("usage"))
                        .flatten()
                })
                .or_else(|| frame.pointer("/assistantMessageEvent/partial/usage"));
            if let Some(usage) = usage {
                let used = usage["totalTokens"].as_i64().or_else(|| {
                    Some(
                        usage["input"].as_i64()?
                            + usage["output"].as_i64()?
                            + usage["cacheRead"].as_i64().unwrap_or_default()
                            + usage["cacheWrite"].as_i64().unwrap_or_default(),
                    )
                });
                if used.is_some() {
                    self.emit(Event::Context { used, window: None });
                }
            }
            if kind == "agent_end" && frame["willRetry"] == true {
                error = None;
            }
            if kind == "agent_settled"
                || (kind == "agent_end"
                    && frame["willRetry"] != true
                    && frame["isTerminal"] != false
                    && !retrying
                    && !compacting)
            {
                self.prompt_running = false;
                self.emit(Event::PromptAccepted);
                if let Ok(messages) = self.command(json!({"type":"get_fork_messages"})).await {
                    if let Some((entry, text)) = latest_user_message(&messages) {
                        if text == submitted_text {
                            self.emit(Event::TurnStarted(entry.to_owned()));
                        }
                    }
                }
                if let Some(error) = error {
                    return Err(error);
                }
                let stats = self.command(json!({"type":"get_session_stats"})).await;
                if let Ok(stats) = stats {
                    let context = &stats["contextUsage"];
                    self.emit(Event::Context {
                        used: context["tokens"].as_i64(),
                        window: context["contextWindow"].as_i64(),
                    });
                }
                return Ok(());
            }
        }
    }

    fn tool(&self, frame: &Value, kind: &str) {
        if let Some(tasks) = frame["toolName"]
            .as_str()
            .and_then(|name| super::tasks::from_tool(name, &frame["args"]))
        {
            self.emit(tasks);
            return;
        }
        let Some(item) = frame["toolCallId"].as_str() else {
            return;
        };
        let mut fields = json!({"status":"in_progress"});
        if let Some(name) = frame["toolName"].as_str() {
            let tool_kind = match name.to_ascii_lowercase().as_str() {
                "bash" | "shell" => "execute",
                "read" | "ls" => "read",
                "grep" | "find" | "glob" | "lsp" => "search",
                "edit" | "write" | "patch" => "edit",
                "task" | "agent" | "subagent" => "agent",
                _ => "other",
            };
            fields["kind"] = json!(tool_kind);
            if tool_kind == "edit" {
                fields["paths"] = json!(super::session_review::input_paths(&frame["args"]));
            }
            let argument = ["path", "file_path", "command", "pattern"]
                .into_iter()
                .find_map(|key| frame["args"][key].as_str());
            fields["title"] =
                json!(argument.map_or_else(|| name.into(), |arg| format!("{name} {arg}")));
        }
        let result = if kind == "tool_execution_end" {
            fields["status"] = json!(if frame["isError"] == true {
                "failed"
            } else {
                "completed"
            });
            &frame["result"]
        } else {
            &frame["partialResult"]
        };
        let detail = content(&result["content"], "text");
        if !detail.is_empty() {
            fields["detail"] = json!(detail.chars().take(8192).collect::<String>());
        }
        self.emit(Event::Tool {
            item: item.into(),
            fields,
        });
    }

    fn write_command(&mut self, mut command: Value) -> Result<String, String> {
        self.sequence += 1;
        let id = format!("polycode-{}", self.sequence);
        command["id"] = json!(id);
        self.child.write(command)?;
        Ok(id)
    }

    async fn command(&mut self, command: Value) -> Result<Value, String> {
        let executor = self.executor.clone();
        let kind = command["type"].as_str().unwrap_or("command").to_owned();
        self.command_inner(command)
            .with_timeout(Duration::from_secs(15), &executor)
            .await
            .map_err(|_| format!("Timed out waiting for {kind}"))?
    }

    async fn command_inner(&mut self, command: Value) -> Result<Value, String> {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let id = self.write_command(command)?;
        loop {
            let reply = self.frame().await?;
            if reply["type"] == "response"
                && (reply["id"] == id || (reply["id"].is_null() && reply["command"] == kind))
            {
                if reply["success"] != true {
                    return Err(reply["error"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("The provider rejected {kind}")));
                }
                return Ok(reply["data"].clone());
            }
        }
    }

    async fn frame(&mut self) -> Result<Value, String> {
        while let Ok(message) = self.child.read().await {
            match message {
                Message::Stdout(line) => {
                    let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if frame["type"] == "response" {
                        if let Some(id) =
                            frame["id"].as_str().and_then(|id| self.steering.remove(id))
                        {
                            let result = if frame["success"] == true {
                                Ok(())
                            } else {
                                Err(frame["error"]
                                    .as_str()
                                    .unwrap_or("The provider rejected the follow-up")
                                    .into())
                            };
                            report_steer(self.events, id, result);
                            continue;
                        }
                    }
                    if frame["type"] == "extension_ui_request" {
                        self.extension(frame);
                    } else {
                        return Ok(frame);
                    }
                }
                Message::Decide { id, allow } => {
                    if matches!(
                        id.as_str().and_then(|id| self.extensions.remove(id)),
                        Some(ExtensionRequest::Confirm)
                    ) {
                        self.child.write(
                            json!({"type":"extension_ui_response","id":id,"confirmed":allow}),
                        )?;
                        self.emit(Event::ApprovalClosed(id));
                    }
                }
                Message::Answer { id, answers } => {
                    if matches!(
                        id.as_str().and_then(|id| self.extensions.remove(id)),
                        Some(ExtensionRequest::Choose | ExtensionRequest::Input)
                    ) {
                        let value = answers.first().and_then(|answer| answer.labels.first());
                        let mut response = json!({"type":"extension_ui_response","id":id});
                        if let Some(value) = value {
                            response["value"] = json!(value);
                        } else {
                            response["cancelled"] = json!(true);
                        }
                        self.child.write(response)?;
                    }
                }
                Message::Stderr(text) if !text.trim().is_empty() => {
                    self.stderr = Some(text.trim().chars().take(400).collect());
                }
                Message::Stop => {
                    self.stopped = true;
                    let _ = self.write_command(json!({"type":"abort"}));
                    return Err("Turn cancelled".into());
                }
                Message::Steer { id, prompt } => {
                    if !self.prompt_running {
                        report_steer(
                            self.events,
                            id,
                            Err("The provider has no active turn to steer".into()),
                        );
                        continue;
                    }
                    let streaming_command =
                        self.provider == Provider::Omp && prompt.text.starts_with('/');
                    let mut command = prompt.pi().await;
                    if streaming_command {
                        command["streamingBehavior"] = json!("steer");
                    } else {
                        command["type"] = json!("steer");
                    }
                    match self.write_command(command) {
                        Ok(request) => {
                            self.steering.insert(request, id);
                        }
                        Err(error) => report_steer(self.events, id, Err(error)),
                    }
                }
                Message::Ended(code) => {
                    return Err(self
                        .stderr
                        .take()
                        .unwrap_or_else(|| format!("The provider exited ({code:?})")))
                }
                Message::Stderr(_) | Message::Stream(_) | Message::StreamEnded(_) => {}
            }
        }
        Err("The provider connection closed".into())
    }

    fn extension(&mut self, frame: Value) {
        let Some(id) = frame["id"].as_str() else {
            return;
        };
        let method = frame["method"].as_str().unwrap_or_default();
        let title = frame["title"].as_str().unwrap_or("Extension");
        let prompt = frame["message"]
            .as_str()
            .filter(|message| !message.is_empty())
            .map_or_else(|| title.to_owned(), |message| format!("{title}\n{message}"));
        let event = match method {
            "confirm" => {
                self.extensions.insert(id.into(), ExtensionRequest::Confirm);
                Event::Approval {
                    id: json!(id),
                    description: prompt,
                    permissions: None,
                }
            }
            "select" | "input" | "editor" => {
                self.extensions.insert(
                    id.into(),
                    if method == "select" {
                        ExtensionRequest::Choose
                    } else {
                        ExtensionRequest::Input
                    },
                );
                let options = frame["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .enumerate()
                    .map(|(index, label)| OptionItem {
                        id: index.to_string(),
                        label: label.into(),
                        description: None,
                    })
                    .collect();
                Event::Questions {
                    id: json!(id),
                    questions: vec![Question {
                        id: id.into(),
                        prompt,
                        multiple: false,
                        custom: method != "select",
                        options,
                    }],
                }
            }
            _ => return,
        };
        self.emit(event);
    }

    fn emit(&self, event: Event) {
        let _ = self.events.try_send(Ok(event));
    }
}

fn session_id(state: &Value) -> Option<&str> {
    state["sessionId"].as_str().filter(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

fn latest_user_message(messages: &Value) -> Option<(&str, &str)> {
    messages["messages"]
        .as_array()?
        .iter()
        .rev()
        .find_map(|row| {
            let id = row["entryId"].as_str().filter(|id| !id.is_empty())?;
            Some((id, row["text"].as_str().unwrap_or_default()))
        })
}

fn content(value: &Value, field: &str) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part[field].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
