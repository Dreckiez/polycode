use std::collections::HashMap;

use super::attachments::Prompt;
use async_channel::Sender;
use serde_json::{json, Value};

use super::{
    provider::{report_steer, Child, Event, Message},
    questions::Question,
};
use crate::session_store::SessionUpsert;

pub(super) async fn run(
    mut child: Child,
    session: SessionUpsert,
    prompt: Prompt,
    events: &Sender<Result<Event, String>>,
) -> Result<(), String> {
    let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
    child.spawn(
        vec!["app-server".into()],
        cwd.clone(),
        session.provider_account_id.as_deref(),
    )?;
    let write = |value| child.write(value);
    let (approval, sandbox, reviewer, sandbox_type) = match session.runtime_mode.as_str() {
        "supervised" => ("untrusted", "read-only", "user", "readOnly"),
        "auto-accept-edits" => ("on-request", "workspace-write", "user", "workspaceWrite"),
        "auto" => (
            "on-request",
            "workspace-write",
            "auto_review",
            "workspaceWrite",
        ),
        "full-access" => (
            "on-request",
            "danger-full-access",
            "user",
            "dangerFullAccess",
        ),
        _ => return Err("Unsupported Codex access mode".into()),
    };
    let (approval, sandbox, sandbox_type) = if prompt.planning {
        ("never", "read-only", "readOnly")
    } else {
        (approval, sandbox, sandbox_type)
    };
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
    let mut questions = Vec::new();
    let mut started = false;
    let compacting = prompt.compacts_context();
    let mut thread_id: Option<String> = None;
    let mut turn_id: Option<String> = None;
    let mut replacement: Option<Value> = None;
    let mut steer_requests = HashMap::new();
    let mut request_id = 10_u64;
    while let Ok(message) = child.read().await {
        let message = match message {
            Message::Stop => return Ok(()),
            Message::Steer { id, prompt } => {
                if let Some((thread, turn)) = thread_id.as_ref().zip(turn_id.as_ref()) {
                    request_id += 1;
                    match write(json!({"id":request_id,"method":"turn/steer","params":{
                        "threadId":thread,"expectedTurnId":turn,"input":prompt.codex()
                    }})) {
                        Ok(()) => {
                            steer_requests.insert(request_id, id);
                        }
                        Err(error) => report_steer(events, id, Err(error)),
                    }
                } else {
                    report_steer(events, id, Err("Codex has not started the turn".into()));
                }
                continue;
            }
            Message::Ended(_) => {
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
            Message::Answer { id, answers } => {
                if let Some(index) = questions.iter().position(|request| *request == id) {
                    questions.remove(index);
                    let answers: serde_json::Map<String, Value> = answers
                        .into_iter()
                        .map(|answer| (answer.id, json!({"answers": answer.labels})))
                        .collect();
                    write(json!({"id":id,"result":{"answers":answers}}))?;
                }
                continue;
            }
            Message::Stdout(line) => match serde_json::from_str::<Value>(&line) {
                Ok(message) => message,
                Err(_) => continue,
            },
            Message::Stderr(_) | Message::Stream(_) | Message::StreamEnded(_) => continue,
        };
        if let Some(method) = message["method"].as_str() {
            let params = &message["params"];
            if !message["id"].is_null() {
                let id = &message["id"];
                match method {
                    "item/tool/requestUserInput" => {
                        let parsed = Question::parse(params);
                        let supported = params["questions"].as_array().is_some_and(|raw| {
                            !parsed.is_empty()
                                && parsed.len() == raw.len()
                                && raw.iter().all(|question| {
                                    question["id"]
                                        .as_str()
                                        .is_some_and(|id| !id.trim().is_empty())
                                        && question["question"].is_string()
                                        && question["isSecret"] != true
                                })
                        });
                        if !supported {
                            write(
                                json!({"id":id,"error":{"code":-32602,"message":"Unsupported or secret user input"}}),
                            )?;
                            continue;
                        }
                        questions.push(id.clone());
                        let _ = events.try_send(Ok(Event::Questions {
                            id: id.clone(),
                            questions: parsed,
                        }));
                    }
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
                        if prompt.planning {
                            let result = if permissions.is_some() {
                                json!({"permissions":{}})
                            } else {
                                json!({"decision":"decline"})
                            };
                            write(json!({"id":id,"result":result}))?;
                            continue;
                        }
                        let mode = session.runtime_mode.as_str();
                        let automatically_allowed = mode == "full-access"
                            || (mode == "auto-accept-edits"
                                && method == "item/fileChange/requestApproval")
                            || (permissions.is_some() && mode != "supervised");
                        if automatically_allowed {
                            let result = if let Some(permissions) = permissions {
                                json!({"scope":if mode == "full-access" {"session"} else {"turn"},"permissions":permissions})
                            } else {
                                json!({"decision":"accept"})
                            };
                            write(json!({"id":id,"result":result}))?;
                            continue;
                        }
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
            if params["threadId"]
                .as_str()
                .is_some_and(|id| thread_id.as_deref() != Some(id))
            {
                continue;
            }
            match method {
                "serverRequest/resolved" => {
                    let id = &params["requestId"];
                    questions.retain(|request| request != id);
                    approvals.retain(|(request, _)| request != id);
                    let _ = events.try_send(Ok(Event::QuestionsClosed(id.clone())));
                    let _ = events.try_send(Ok(Event::ApprovalClosed(id.clone())));
                }
                "turn/completed" | "turn/aborted" => {
                    if params["turn"]["status"].as_str() == Some("failed") {
                        return Err(params["turn"]["error"]["message"]
                            .as_str()
                            .unwrap_or("Codex turn failed")
                            .into());
                    }
                    return Ok(());
                }
                "turn/started" => {
                    turn_id = params["turn"]["id"].as_str().map(str::to_owned);
                    if let Some(id) = &turn_id {
                        let _ = events.try_send(Ok(Event::TurnStarted(id.clone())));
                    }
                }
                _ => {
                    if let Some(event) = transcript_event(method, params) {
                        let _ = events.try_send(Ok(event));
                    }
                }
            }
            continue;
        }
        if let Some(id) = message["id"]
            .as_u64()
            .and_then(|id| steer_requests.remove(&id))
        {
            let result = message["error"]["message"]
                .as_str()
                .map_or(Ok(()), |error| Err(error.to_owned()));
            report_steer(events, id, result);
            continue;
        }
        if let Some(error) = message["error"]["message"].as_str() {
            return Err(error.into());
        }
        match message["id"].as_u64() {
            Some(1) => {
                write(json!({"method":"initialized"}))?;
                let mut params = json!({"cwd":cwd,"approvalPolicy":approval,"sandbox":sandbox,"approvalsReviewer":reviewer});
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
                thread_id = Some(thread.to_owned());
                let _ = events.try_send(Ok(Event::Thread(thread.to_owned())));
                if compacting {
                    write(
                        json!({"id":3,"method":"thread/compact/start","params":{"threadId":thread}}),
                    )?;
                    started = true;
                    continue;
                }
                let mut params = json!({
                    "threadId":thread,"input":prompt.codex(),
                    "approvalPolicy":approval,"approvalsReviewer":reviewer,"sandboxPolicy":{"type":sandbox_type}
                });
                params["collaborationMode"] = json!({
                    "mode": if prompt.planning { "plan" } else { "default" },
                    "settings": {
                        "model": model,
                        "reasoning_effort": effort,
                        "developer_instructions": null
                    }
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
                if prompt.rewrite.is_some() {
                    replacement = Some(params);
                    write(json!({"id":4,"method":"thread/turns/list","params":{
                        "threadId":thread,"limit":100,"sortDirection":"desc","itemsView":"summary"
                    }}))?;
                } else {
                    write(json!({"id":3,"method":"turn/start","params":params}))?;
                    started = true;
                }
            }
            Some(3) => {
                if turn_id.is_none() {
                    turn_id = message["result"]["turn"]["id"].as_str().map(str::to_owned);
                    if let Some(id) = &turn_id {
                        let _ = events.try_send(Ok(Event::TurnStarted(id.clone())));
                    }
                }
            }
            Some(4) if replacement.is_some() => {
                let target = prompt
                    .rewrite
                    .as_ref()
                    .and_then(|target| target.provider_turn.as_deref())
                    .ok_or("The edited turn target is missing")?;
                let latest = message["result"]["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|turn| {
                        turn["items"].as_array().is_some_and(|items| {
                            items.iter().any(|item| item["type"] == "userMessage")
                        })
                    });
                if latest.and_then(|turn| turn["id"].as_str()) != Some(target) {
                    return Err(
                        "The latest Codex turn no longer matches the message being edited".into(),
                    );
                }
                write(json!({"id":5,"method":"thread/revert","params":{
                    "threadId":thread_id,"beforeTurnId":target
                }}))?;
            }
            Some(5) if replacement.is_some() => {
                if message.get("result").is_none() {
                    return Err("Codex did not confirm that it rewound the last turn".into());
                }
                let params = replacement.take().ok_or("The edited prompt is missing")?;
                let _ = events.try_send(Ok(Event::Rewound));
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
        "turn/plan/updated" => super::tasks::snapshot(
            params["turnId"].as_str().unwrap_or("codex-tasks"),
            &params["plan"],
            params["explanation"].as_str(),
        ),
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
                    let paths: Vec<_> = item["changes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|change| change["path"].as_str())
                        .collect();
                    json!({"title":path.map_or_else(|| "Edit file".to_owned(), |path| format!("Edit {path}")),
                        "status":status,"kind":"edit","paths":paths,"preview":{"kind":"write","path":path,"lines":lines}})
                }
                "mcpToolCall" => {
                    json!({"title":format!("{}:{}",item["server"].as_str().unwrap_or("MCP"),item["tool"].as_str().unwrap_or("Tool")),
                    "status":status,"kind":"other"})
                }
                "webSearch" => {
                    json!({"title":item["query"].as_str().unwrap_or("Search"),"status":status,"kind":"search"})
                }
                "collabAgentToolCall" => {
                    let label = match item["tool"].as_str() {
                        Some("spawnAgent") => "Spawn subagent",
                        Some("sendInput") => "Message subagent",
                        Some("wait") => "Wait for subagents",
                        Some("resumeAgent") => "Resume subagent",
                        Some("closeAgent") => "Close subagent",
                        _ => "Subagent",
                    };
                    let detail = item
                        .get("agentsStates")
                        .or_else(|| item.get("agents_states"))
                        .and_then(Value::as_object)
                        .into_iter()
                        .flatten()
                        .filter_map(|(_, agent)| agent["message"].as_str())
                        .take(8)
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut fields = json!({"title": label, "kind": "agent", "status": status});
                    if !detail.is_empty() {
                        fields["detail"] = json!(&detail[..detail.floor_char_boundary(4096)]);
                    }
                    fields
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
