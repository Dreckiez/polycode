use async_channel::{Receiver, Sender};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Listener, Manager};

use crate::{harness, session_store::SessionUpsert};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    session_id: String,
    line: String,
}

pub(super) enum Event {
    Thread(String),
    Text {
        item: String,
        role: &'static str,
        text: String,
        append: bool,
    },
    Tool {
        item: String,
        fields: Value,
    },
    ToolOutput {
        item: String,
        text: String,
    },
    Context {
        used: Option<i64>,
        window: Option<i64>,
    },
    Approval {
        id: Value,
        description: String,
        permissions: Option<Value>,
    },
}

enum Message {
    Data(Value),
    Ended,
    Decide { id: Value, allow: bool },
    Stop,
}

pub(super) struct Turn {
    commands: Sender<Message>,
}

impl Turn {
    pub(super) fn decide(&self, id: Value, allow: bool) {
        let _ = self.commands.try_send(Message::Decide { id, allow });
    }

    pub(super) fn stop(&self) {
        let _ = self.commands.try_send(Message::Stop);
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn start(
    app: AppHandle,
    session: SessionUpsert,
    prompt: String,
) -> (Turn, Receiver<Result<Event, String>>) {
    let (commands, inbox) = async_channel::unbounded();
    let (events, delivered) = async_channel::unbounded();
    let child = uuid::Uuid::new_v4().to_string();
    let stdout = app.listen("harness-stdout", {
        let child = child.clone();
        let commands = commands.clone();
        move |event| {
            let Ok(output) = serde_json::from_str::<Output>(event.payload()) else {
                return;
            };
            if output.session_id == child {
                if let Ok(message) = serde_json::from_str(&output.line) {
                    let _ = commands.try_send(Message::Data(message));
                }
            }
        }
    });
    let exit = app.listen("harness-exit", {
        let child = child.clone();
        let commands = commands.clone();
        move |event| {
            if serde_json::from_str::<Value>(event.payload())
                .is_ok_and(|payload| payload["sessionId"].as_str() == Some(&child))
            {
                let _ = commands.try_send(Message::Ended);
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        let result = run(&app, &child, session, prompt, inbox, &events).await;
        app.unlisten(stdout);
        app.unlisten(exit);
        let _ = harness::harness_kill(app.state(), child);
        if let Err(error) = result {
            let _ = events.try_send(Err(error));
        }
    });
    (Turn { commands }, delivered)
}

async fn run(
    app: &AppHandle,
    child: &str,
    session: SessionUpsert,
    prompt: String,
    inbox: Receiver<Message>,
    events: &Sender<Result<Event, String>>,
) -> Result<(), String> {
    let path = harness::harness_resolve_codex()?.path;
    let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
    let account = serde_json::from_value(json!({
        "provider": "codex",
        "id": session.provider_account_id.as_deref().unwrap_or("default")
    }))
    .map_err(|error| error.to_string())?;
    harness::harness_spawn(
        app.clone(),
        app.state(),
        child.to_owned(),
        path,
        vec!["app-server".into()],
        cwd.clone(),
        Some(account),
    )?;
    let write =
        |value: Value| harness::harness_write(app.state(), child.to_owned(), value.to_string());
    write(json!({"id":1,"method":"initialize","params":{
        "clientInfo":{"name":"polycode","title":"PolyCode","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}
    }}))?;
    let model = session.model.trim();
    let model = model.split_once(':').map_or(model, |(_, id)| id);
    let model = model.split('[').next().unwrap_or_default();
    let model = (!model.is_empty() && model != "default").then_some(model);
    let effort = session.model_settings["reasoningEffort"].as_str();
    let tier = session.model_settings["serviceTier"]
        .as_str()
        .filter(|tier| *tier != "default");
    let mut approvals = Vec::<(Value, Option<Value>)>::new();
    let mut started = false;
    while let Ok(message) = inbox.recv().await {
        let message = match message {
            Message::Stop => return Ok(()),
            Message::Ended => {
                return Err("Codex closed the session before finishing the turn".into())
            }
            Message::Decide { id, allow } => {
                if let Some(index) = approvals.iter().position(|(request, _)| *request == id) {
                    let (_, permissions) = approvals.remove(index);
                    let result = match permissions {
                        Some(permissions) if allow => {
                            json!({"scope":"turn","permissions":permissions})
                        }
                        Some(_) => json!({"permissions":{}}),
                        None => json!({"decision":if allow { "accept" } else { "decline" }}),
                    };
                    write(json!({"id":id,"result":result}))?;
                }
                continue;
            }
            Message::Data(message) => message,
        };
        if let Some(method) = message["method"].as_str() {
            let params = &message["params"];
            if !message["id"].is_null() {
                let id = &message["id"];
                match method {
                    "currentTime/read" => {
                        let now = std::time::UNIX_EPOCH
                            .elapsed()
                            .unwrap_or_default()
                            .as_secs();
                        write(json!({"id":id,"result":{"currentTimeAt":now}}))?;
                    }
                    "item/commandExecution/requestApproval"
                    | "item/fileChange/requestApproval"
                    | "item/permissions/requestApproval" => {
                        let permissions =
                            (method == "item/permissions/requestApproval").then(|| {
                                params
                                    .get("permissions")
                                    .cloned()
                                    .unwrap_or_else(|| json!({}))
                            });
                        let description = match method {
                            "item/commandExecution/requestApproval" => {
                                params["command"].as_str().unwrap_or("Run a shell command")
                            }
                            "item/fileChange/requestApproval" => "Apply file changes",
                            _ => "Grant additional permissions for this turn",
                        };
                        let description = if let Some(reason) = params["reason"].as_str() {
                            format!("{description}\n{reason}")
                        } else {
                            description.to_owned()
                        };
                        approvals.push((id.clone(), permissions.clone()));
                        let _ = events.try_send(Ok(Event::Approval {
                            id: id.clone(),
                            description,
                            permissions,
                        }));
                    }
                    _ => write(
                        json!({"id":id,"error":{"code":-32601,"message":format!("Unsupported request: {method}")}}),
                    )?,
                }
                continue;
            }
            if !started {
                continue;
            }
            match method {
                "turn/completed" | "turn/aborted" => {
                    if params["turn"]["status"].as_str() == Some("failed") {
                        return Err(params["turn"]["error"]["message"]
                            .as_str()
                            .unwrap_or("Codex turn failed")
                            .into());
                    }
                    return Ok(());
                }
                _ => {
                    if let Some(event) = transcript_event(method, params) {
                        let _ = events.try_send(Ok(event));
                    }
                }
            }
            continue;
        }
        if let Some(error) = message["error"]["message"].as_str() {
            return Err(error.into());
        }
        match message["id"].as_u64() {
            Some(1) => {
                write(json!({"method":"initialized"}))?;
                let mut params = json!({"cwd":cwd,"approvalPolicy":"untrusted","sandbox":"read-only","approvalsReviewer":"user"});
                if let Some(model) = model {
                    params["model"] = json!(model);
                }
                if let Some(tier) = tier {
                    params["serviceTier"] = json!(tier);
                }
                let method = if let Some(thread) = &session.provider_session_id {
                    params["threadId"] = json!(thread);
                    "thread/resume"
                } else {
                    "thread/start"
                };
                write(json!({"id":2,"method":method,"params":params}))?;
            }
            Some(2) => {
                let thread = message["result"]["thread"]["id"]
                    .as_str()
                    .ok_or("Codex did not return a thread ID")?;
                let _ = events.try_send(Ok(Event::Thread(thread.to_owned())));
                let mut params = json!({
                    "threadId":thread,"input":[{"type":"text","text":prompt}],
                    "approvalPolicy":"untrusted","approvalsReviewer":"user","sandboxPolicy":{"type":"readOnly"}
                });
                if let Some(model) = model {
                    params["model"] = json!(model);
                }
                if let Some(effort) = effort {
                    params["effort"] = json!(effort);
                }
                if let Some(tier) = tier {
                    params["serviceTier"] = json!(tier);
                }
                write(json!({"id":3,"method":"turn/start","params":params}))?;
                started = true;
            }
            _ => {}
        }
    }
    Ok(())
}

fn transcript_event(method: &str, params: &Value) -> Option<Event> {
    let role = match method {
        "item/agentMessage/delta" => Some("assistant"),
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => Some("reasoning"),
        "item/plan/delta" => Some("plan"),
        _ => None,
    };
    if let Some(role) = role {
        return Some(Event::Text {
            item: params["itemId"].as_str().unwrap_or(role).to_owned(),
            role,
            text: params["delta"].as_str()?.to_owned(),
            append: true,
        });
    }
    match method {
        "thread/tokenUsage/updated" => {
            let usage = &params["tokenUsage"];
            Some(Event::Context {
                used: usage["last"]["totalTokens"]
                    .as_i64()
                    .filter(|value| *value > 0),
                window: usage["modelContextWindow"]
                    .as_i64()
                    .filter(|value| *value > 0),
            })
        }
        "item/commandExecution/outputDelta" => Some(Event::ToolOutput {
            item: params["itemId"].as_str()?.to_owned(),
            text: params["delta"].as_str()?.to_owned(),
        }),
        "item/started" | "item/completed" => {
            let item = &params["item"];
            let id = item["id"].as_str()?;
            let completed = method == "item/completed";
            let item_type = item["type"].as_str()?;
            let status = match item["status"].as_str() {
                Some("failed" | "declined") => "failed",
                Some("completed") => "completed",
                _ if completed => "completed",
                _ => "in_progress",
            };
            let fields = match item_type {
                "agentMessage" | "plan" if completed => {
                    return Some(Event::Text {
                        item: id.to_owned(),
                        role: if item_type == "plan" {
                            "plan"
                        } else {
                            "assistant"
                        },
                        text: item["text"].as_str()?.to_owned(),
                        append: false,
                    })
                }
                "reasoning" if completed => {
                    let text = item["summary"]
                        .as_array()?
                        .iter()
                        .filter_map(|part| part.as_str().or_else(|| part["text"].as_str()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Some(Event::Text {
                        item: id.to_owned(),
                        role: "reasoning",
                        text,
                        append: false,
                    });
                }
                "commandExecution" => {
                    let command = item["command"].as_str().unwrap_or("Shell");
                    let output = item["aggregatedOutput"]
                        .as_str()
                        .or_else(|| item["output"].as_str());
                    let mut fields = json!({"title":command,"kind":"execute","status":status});
                    if let Some(output) = output.filter(|output| !output.is_empty()) {
                        fields["detail"] = json!(output
                            .get(..output.floor_char_boundary(8192))
                            .unwrap_or(output));
                    }
                    fields
                }
                "fileChange" => {
                    let first = &item["changes"][0];
                    let path = first["path"].as_str();
                    let diff = first["diff"].as_str().unwrap_or_default();
                    let lines: Vec<_> = diff.lines().filter(|line| !line.starts_with("@@") && !line.starts_with("+++") && !line.starts_with("---"))
                        .take(80).map(|line| json!({"text":line,"kind":if line.starts_with('+') { "add" } else if line.starts_with('-') { "del" } else { "context" }})).collect();
                    json!({"title":path.map_or_else(|| "Edit file".to_owned(), |path| format!("Edit {path}")),
                        "status":status,"kind":"edit","preview":{"kind":"write","path":path,"lines":lines}})
                }
                "mcpToolCall" => {
                    json!({"title":format!("{}:{}",item["server"].as_str().unwrap_or("MCP"),item["tool"].as_str().unwrap_or("Tool")),
                    "status":status,"kind":"other"})
                }
                "webSearch" => {
                    json!({"title":item["query"].as_str().unwrap_or("Search"),"status":status,"kind":"search"})
                }
                _ => return None,
            };
            Some(Event::Tool {
                item: id.to_owned(),
                fields,
            })
        }
        _ => None,
    }
}
