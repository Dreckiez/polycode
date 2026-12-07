use std::collections::HashMap;

use super::attachments::Prompt;
use async_channel::Sender;
use serde_json::{json, Value};

use super::provider::{report_steer, Child, Event, Message};
use super::questions::Question;
use crate::session_store::SessionUpsert;

pub(super) async fn run(
    mut child: Child,
    session: SessionUpsert,
    mut prompt: Prompt,
    events: &Sender<Result<Event, String>>,
) -> Result<(), String> {
    let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
    let mut args = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--permission-prompt-tool",
        "stdio",
        "--include-partial-messages",
        "--setting-sources=user,project,local",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    let model = session
        .model
        .strip_prefix("claude:")
        .unwrap_or(&session.model);
    if !model.is_empty() {
        args.extend(["--model".into(), model.into()]);
    }
    let effort = session.model_settings["effort"].as_str();
    let compacting = prompt.compacts_context();
    let mut compacted = false;
    if let Some(effort) = effort.filter(|effort| *effort != "ultrathink") {
        let effort = if effort == "ultracode" {
            "xhigh"
        } else {
            effort
        };
        args.extend(["--effort".into(), effort.into()]);
    }
    match if prompt.planning {
        "plan"
    } else {
        session.runtime_mode.as_str()
    } {
        "plan" => args.extend(["--permission-mode".into(), "plan".into()]),
        "supervised" => {}
        "auto-accept-edits" => args.extend(["--permission-mode".into(), "acceptEdits".into()]),
        "auto" => args.extend(["--permission-mode".into(), "auto".into()]),
        "full-access" => args.extend([
            "--permission-mode".into(),
            "bypassPermissions".into(),
            "--allow-dangerously-skip-permissions".into(),
        ]),
        _ => return Err("Unsupported Claude Code access mode".into()),
    }
    let mut settings = json!({});
    if session.model_settings["thinking"] == "true" {
        settings["alwaysThinkingEnabled"] = json!(true);
    }
    if session.model_settings["fast"] == "true" {
        settings["fastMode"] = json!(true);
    }
    if effort == Some("ultracode") {
        settings["ultracode"] = json!(true);
    }
    args.extend(["--settings".into(), settings.to_string()]);
    let provider_session_id = session
        .provider_session_id
        .clone()
        .filter(|id| !id.is_empty());
    let thread = provider_session_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    args.extend([
        if provider_session_id.is_some() {
            "--resume"
        } else {
            "--session-id"
        }
        .into(),
        thread.clone(),
    ]);
    child.spawn(args, cwd.clone(), session.provider_account_id.as_deref())?;
    child.write(json!({"type":"control_request","request_id":"initialize","request":{"subtype":"initialize"}}))?;
    if effort == Some("ultrathink") && !compacting {
        prompt.text = format!("ultrathink: {}", prompt.text);
    }
    let mut sent = false;
    let mut assistant_seen = false;
    let mut assistant_message = String::new();
    let mut approvals = HashMap::<String, Value>::new();
    let mut questions = HashMap::<String, (Value, Vec<Question>)>::new();
    let mut tools = HashMap::<String, Value>::new();

    while let Ok(message) = child.read().await {
        let event: Value = match message {
            Message::Stdout(line) => match serde_json::from_str(&line) {
                Ok(event) => event,
                Err(_) => continue,
            },
            Message::Stderr(_) | Message::Stream(_) | Message::StreamEnded(_) => continue,
            Message::Stop => return Ok(()),
            Message::Steer { id, mut prompt } => {
                let result = if sent {
                    if effort == Some("ultrathink") {
                        prompt.text = format!("ultrathink: {}", prompt.text);
                    }
                    let content = prompt.claude().await;
                    child.write(
                        json!({"type":"user","session_id":"","parent_tool_use_id":null,
                        "message":{"role":"user","content":content}}),
                    )
                } else {
                    Err("Claude Code is still opening the conversation".into())
                };
                report_steer(events, id, result);
                continue;
            }
            Message::Ended(_) => return Err("Claude Code closed before finishing the turn".into()),
            Message::Decide { id, allow } => {
                if let Some(id) = id.as_str() {
                    if let Some(input) = approvals.remove(id) {
                        child.write(approval_response(id, allow, input))?;
                    }
                }
                continue;
            }
            Message::Answer { id, answers } => {
                if let Some(id) = id.as_str() {
                    if let Some((input, request)) = questions.remove(id) {
                        let responses: serde_json::Map<String, Value> = request
                            .into_iter()
                            .filter_map(|question| {
                                let answer =
                                    answers.iter().find(|answer| answer.id == question.id)?;
                                Some((question.prompt, json!(answer.labels.join(", "))))
                            })
                            .collect();
                        let allow = !responses.is_empty();
                        child.write(approval_response(
                            id,
                            allow,
                            json!({"questions":input["questions"],"answers":responses}),
                        ))?;
                    }
                }
                continue;
            }
        };
        let kind = event["type"].as_str().unwrap_or_default();
        let subtype = event["subtype"].as_str().unwrap_or_default();
        compacted |= sent && kind == "system" && subtype == "compact_boundary";
        if !sent
            && ((kind == "system" && matches!(subtype, "init" | "initialized"))
                || (kind == "control_response" && event["response"]["request_id"] == "initialize"))
        {
            if event["response"]["subtype"] == "error" {
                return Err(event["response"]["error"]
                    .as_str()
                    .unwrap_or("Claude Code initialization failed")
                    .into());
            }
            let bound = event["session_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or(&thread);
            let _ = events.try_send(Ok(Event::Thread(bound.to_owned())));
            let content = prompt.claude().await;
            child.write(json!({"type":"user","session_id":"","parent_tool_use_id":null,"message":{"role":"user","content":content}}))?;
            sent = true;
        }
        match kind {
            "control_request" | "sdk_control_request" => {
                let request = &event["request"];
                let Some(id) = event["request_id"]
                    .as_str()
                    .or_else(|| request["request_id"].as_str())
                else {
                    continue;
                };
                let name = request["tool_name"].as_str().unwrap_or("Tool");
                if !matches!(
                    request["subtype"].as_str(),
                    Some("can_use_tool" | "permission")
                ) {
                    child.write(json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":{}}}))?;
                    continue;
                }
                let input = request
                    .get("input")
                    .or_else(|| request.get("tool_input"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if name == "AskUserQuestion" {
                    let parsed = Question::parse(&input);
                    if parsed.is_empty() {
                        child.write(approval_response(id, false, input))?;
                    } else {
                        questions.insert(id.to_owned(), (input, parsed.clone()));
                        let _ = events.try_send(Ok(Event::Questions {
                            id: json!(id),
                            questions: parsed,
                        }));
                    }
                } else if name == "ExitPlanMode" {
                    if let Some(text) = input["plan"].as_str() {
                        let _ = events.try_send(Ok(Event::Text {
                            item: format!("plan-{id}"),
                            role: "plan",
                            text: text.to_owned(),
                            append: false,
                        }));
                    }
                    child.write(json!({"type":"control_response","response":{
                        "subtype":"success","request_id":id,
                        "response":{"behavior":"deny","message":"Wait for the user to review this plan in PolyCode."}
                    }}))?;
                } else if prompt.planning {
                    let read_only = matches!(name, "Read" | "Grep" | "Glob" | "LS");
                    child.write(approval_response(id, read_only, input))?;
                } else if session.runtime_mode == "full-access" {
                    child.write(approval_response(id, true, input))?;
                } else {
                    let fields = tool_fields(name, &input, "in_progress");
                    let description = fields["title"].as_str().unwrap_or(name).to_owned();
                    if let Some(item) = request["tool_use_id"].as_str() {
                        tools.insert(item.to_owned(), fields.clone());
                        let _ = events.try_send(Ok(Event::Tool {
                            item: item.to_owned(),
                            fields,
                        }));
                    }
                    approvals.insert(id.to_owned(), input);
                    let _ = events.try_send(Ok(Event::Approval {
                        id: json!(id),
                        description,
                        permissions: None,
                    }));
                }
            }
            "control_cancel_request" => {
                if let Some(id) = event["request_id"].as_str() {
                    if approvals.remove(id).is_some() {
                        let _ = events.try_send(Ok(Event::ApprovalClosed(json!(id))));
                    }
                    if questions.remove(id).is_some() {
                        let _ = events.try_send(Ok(Event::QuestionsClosed(json!(id))));
                    }
                }
            }
            "stream_event" if event["parent_tool_use_id"].is_null() => {
                let stream = &event["event"];
                let index = stream["index"].as_u64().unwrap_or_default();
                match stream["type"].as_str() {
                    Some("message_start") => {
                        assistant_message = stream["message"]["id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                    }
                    Some("content_block_delta") => {
                        let delta = &stream["delta"];
                        let (role, text) = match delta["type"].as_str() {
                            Some("text_delta") => ("assistant", delta["text"].as_str()),
                            Some("thinking_delta") => ("reasoning", delta["thinking"].as_str()),
                            _ => continue,
                        };
                        if let Some(text) = text.filter(|text| !text.is_empty()) {
                            assistant_seen |= role == "assistant";
                            let _ = events.try_send(Ok(Event::Text {
                                item: format!("{assistant_message}-{index}"),
                                role,
                                text: text.to_owned(),
                                append: true,
                            }));
                        }
                    }
                    Some("content_block_start") => {
                        emit_tool(&stream["content_block"], &mut tools, events);
                    }
                    _ => {}
                }
            }
            "assistant" if event["parent_tool_use_id"].is_null() => {
                let message = &event["message"];
                let id = message["id"].as_str().unwrap_or(&assistant_message);
                if let Some(content) = message["content"].as_array() {
                    for (index, block) in content.iter().enumerate() {
                        match block["type"].as_str() {
                            Some(kind @ ("text" | "thinking")) => {
                                if let Some(text) =
                                    block[kind].as_str().filter(|text| !text.is_empty())
                                {
                                    let role = if kind == "text" {
                                        assistant_seen = true;
                                        "assistant"
                                    } else {
                                        "reasoning"
                                    };
                                    let _ = events.try_send(Ok(Event::Text {
                                        item: format!("{id}-{index}"),
                                        role,
                                        text: text.to_owned(),
                                        append: false,
                                    }));
                                }
                            }
                            _ => emit_tool(block, &mut tools, events),
                        }
                    }
                }
            }
            "user" => {
                if let Some(content) = event["message"]["content"].as_array() {
                    for block in content
                        .iter()
                        .filter(|block| block["type"] == "tool_result")
                    {
                        let Some(id) = block["tool_use_id"].as_str() else {
                            continue;
                        };
                        let mut fields =
                            tools.remove(id).unwrap_or_else(|| json!({"title":"Tool"}));
                        fields["status"] = json!(if block["is_error"].as_bool() == Some(true) {
                            "failed"
                        } else {
                            "completed"
                        });
                        let output = block["content"].as_str().map(str::to_owned).or_else(|| {
                            block["content"].as_array().map(|blocks| {
                                blocks
                                    .iter()
                                    .filter_map(|block| block["text"].as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                        });
                        if let Some(output) = output {
                            fields["detail"] = json!(&output[..output.floor_char_boundary(8192)]);
                        }
                        let _ = events.try_send(Ok(Event::Tool {
                            item: id.to_owned(),
                            fields,
                        }));
                    }
                }
            }
            "result" => {
                if subtype != "success" || event["is_error"].as_bool() == Some(true) {
                    let error = event["errors"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find_map(Value::as_str)
                        .or_else(|| event["result"].as_str())
                        .unwrap_or("Claude Code could not complete the turn");
                    return Err(error.to_owned());
                }
                if compacting {
                    return if compacted {
                        Ok(())
                    } else {
                        Err("Claude Code did not confirm context compaction".into())
                    };
                }
                if !assistant_seen {
                    if let Some(text) = event["result"].as_str().filter(|text| !text.is_empty()) {
                        let _ = events.try_send(Ok(Event::Text {
                            item: "claude-result".into(),
                            role: "assistant",
                            text: text.to_owned(),
                            append: false,
                        }));
                    }
                }
                let usage = &event["usage"];
                let used = [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                ]
                .iter()
                .filter_map(|key| usage[*key].as_i64())
                .sum::<i64>();
                let window = event["modelUsage"]
                    .as_object()
                    .into_iter()
                    .flat_map(|usage| usage.values())
                    .filter_map(|model| model["contextWindow"].as_i64())
                    .max();
                let _ = events.try_send(Ok(Event::Context {
                    used: (used > 0).then_some(used),
                    window,
                }));
                return Ok(());
            }
            _ => {}
        }
    }
    Err("Claude Code disconnected".into())
}

fn approval_response(id: &str, allow: bool, input: Value) -> Value {
    let response = if allow {
        json!({"behavior":"allow","updatedInput":input})
    } else {
        json!({"behavior":"deny","message":"Tool execution was declined."})
    };
    json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":response}})
}

fn emit_tool(
    block: &Value,
    tools: &mut HashMap<String, Value>,
    events: &Sender<Result<Event, String>>,
) {
    if !matches!(
        block["type"].as_str(),
        Some("tool_use" | "server_tool_use" | "mcp_tool_use")
    ) {
        return;
    }
    let Some(id) = block["id"].as_str() else {
        return;
    };
    let name = block["name"].as_str().unwrap_or("Tool");
    if let Some(tasks) = super::tasks::from_tool(name, &block["input"]) {
        let _ = events.try_send(Ok(tasks));
        return;
    }
    let fields = tool_fields(name, &block["input"], "in_progress");
    tools.insert(id.to_owned(), fields.clone());
    let _ = events.try_send(Ok(Event::Tool {
        item: id.to_owned(),
        fields,
    }));
}

fn tool_fields(name: &str, input: &Value, status: &str) -> Value {
    let path = input["file_path"]
        .as_str()
        .or_else(|| input["path"].as_str());
    let edit = matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit");
    let mut result = json!({"title": input["command"].as_str().or(path).unwrap_or(name),
        "status":status,"kind":if edit { "edit" } else { "other" }});
    if edit {
        result["paths"] = json!(super::session_review::input_paths(input));
    }
    if let Some(path) = path {
        result["preview"] = json!({"kind":if edit { "write" } else { "read" },"path":path});
    }
    result
}
