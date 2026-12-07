use super::attachments::Prompt;
use async_channel::Sender;
use serde_json::{json, Value};

use super::provider::{report_steer, Child, Event, Message};
use crate::session_store::SessionUpsert;

pub(super) async fn run(
    mut child: Child,
    session: SessionUpsert,
    prompt: Prompt,
    events: &Sender<Result<Event, String>>,
) -> Result<(), String> {
    let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
    let mut args = [
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    if prompt.planning {
        args.extend(["--mode".into(), "plan".into()]);
    } else {
        args.push("--dangerously-skip-permissions".into());
    }
    if !cwd.trim().is_empty() && cwd != "~" {
        args.extend(["--add-dir".into(), cwd.clone()]);
    }
    if let Some(resume) = &session.provider_session_id {
        args.extend(["--conversation".into(), resume.clone()]);
    }
    let effort = session.model_settings["effort"].as_str();
    let model = session
        .model
        .strip_prefix("antigravity:")
        .unwrap_or(&session.model);
    let model = if effort.is_some() {
        model
            .rsplit_once('-')
            .filter(|(_, suffix)| matches!(*suffix, "low" | "medium" | "high"))
            .map_or(model, |(base, _)| base)
    } else {
        model
    };
    if !model.is_empty() {
        args.extend(["--model".into(), model.into()]);
    }
    if let Some(effort) = effort {
        args.extend(["--effort".into(), effort.into()]);
    }
    args.push("-p=".into());
    child.spawn(args, cwd.clone(), session.provider_account_id.as_deref())?;
    child.write(
        json!({"event":"user","message":{"content":[{"type":"text","text":prompt.paths()}]}}),
    )?;
    let mut response_seen = false;
    let mut auth_required = false;
    let mut tool_parameters = std::collections::HashMap::<u64, (String, Value)>::new();
    while let Ok(message) = child.read().await {
        let event: Value =
            match message {
                Message::Stdout(line) => match serde_json::from_str(&line) {
                    Ok(event) => event,
                    Err(_) => continue,
                },
                Message::Stderr(line) => {
                    let lower = line.to_ascii_lowercase();
                    auth_required |= [
                        "authentication required",
                        "not authenticated",
                        "not signed in",
                        "sign-in expired",
                    ]
                    .iter()
                    .any(|phrase| lower.contains(phrase));
                    continue;
                }
                Message::Stop => return Ok(()),
                Message::Steer { id, prompt } => {
                    report_steer(events, id, child.write(json!({
                    "event":"user","message":{"content":[{"type":"text","text":prompt.paths()}]}
                })));
                    continue;
                }
                Message::Ended(_) => {
                    return Err(if auth_required {
                        "Antigravity sign-in expired"
                    } else {
                        "Antigravity closed before finishing the turn"
                    }
                    .into())
                }
                Message::Decide { .. }
                | Message::Answer { .. }
                | Message::Stream(_)
                | Message::StreamEnded(_) => continue,
            };
        match event["event"].as_str() {
            Some("init") => {
                if let Some(thread) = event["conversation_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                {
                    let _ = events.try_send(Ok(Event::Thread(thread.to_owned())));
                }
            }
            Some("step_update") => {
                let step = &event["step_update"];
                let index = step["step_index"].as_u64().unwrap_or_default();
                let delta = step["text_delta"].as_str().filter(|text| !text.is_empty());
                match step["step_type"].as_str() {
                    Some(kind @ ("agent_response" | "thinking" | "reasoning")) => {
                        if let Some(text) = delta {
                            let role = if kind == "agent_response" {
                                response_seen = true;
                                "assistant"
                            } else {
                                "reasoning"
                            };
                            let _ = events.try_send(Ok(Event::Text {
                                item: format!("agy-{index}-{role}"),
                                role,
                                text: text.to_owned(),
                                append: true,
                            }));
                        }
                    }
                    Some("tool") => {
                        let info = &step["tool_info"];
                        let old = tool_parameters.get(&index);
                        let name = step["tool_name"]
                            .as_str()
                            .or_else(|| info["name"].as_str())
                            .or_else(|| old.map(|(name, _)| name.as_str()))
                            .unwrap_or("Tool");
                        let empty = Value::Null;
                        let parameters = info
                            .get("parameters")
                            .or_else(|| old.map(|(_, fields)| fields))
                            .unwrap_or(&empty);
                        let done = step["state"] == "DONE";
                        if let Some(tasks) = super::tasks::from_tool(name, parameters) {
                            let _ = events.try_send(Ok(tasks));
                        }
                        let fields = tool_fields(name, parameters, info["output"].as_str(), done);
                        let _ = events.try_send(Ok(Event::Tool {
                            item: format!("agy-tool-{index}"),
                            fields,
                        }));
                        if done {
                            tool_parameters.remove(&index);
                        } else {
                            tool_parameters.insert(index, (name.to_owned(), parameters.clone()));
                        }
                    }
                    _ => {}
                }
                context(step, events);
            }
            Some("result") => {
                let result = &event["result"];
                if result["status"] == "ERROR" {
                    let message = result["error"]
                        .as_str()
                        .or_else(|| result["error"]["message"].as_str())
                        .unwrap_or("Antigravity could not complete the turn");
                    return Err(message.to_owned());
                }
                if !response_seen {
                    if let Some(text) = result["response"].as_str().filter(|text| !text.is_empty())
                    {
                        let _ = events.try_send(Ok(Event::Text {
                            item: "agy-result".into(),
                            role: "assistant",
                            text: text.to_owned(),
                            append: false,
                        }));
                    }
                }
                context(result, events);
                return Ok(());
            }
            _ => {}
        }
    }
    Err("Antigravity disconnected".into())
}

fn context(value: &Value, events: &Sender<Result<Event, String>>) {
    if let Some(used) = value["usage"]["input_tokens"]
        .as_i64()
        .filter(|used| *used > 0)
    {
        let _ = events.try_send(Ok(Event::Context {
            used: Some(used),
            window: Some(1_000_000),
        }));
    }
}

fn tool_fields(name: &str, parameters: &Value, output: Option<&str>, done: bool) -> Value {
    let title = parameters["toolSummary"]
        .as_str()
        .or_else(|| parameters["toolAction"].as_str())
        .or_else(|| parameters["CommandLine"].as_str())
        .or_else(|| parameters["command"].as_str())
        .unwrap_or(name);
    let path = parameters["AbsolutePath"]
        .as_str()
        .or_else(|| parameters["TargetFile"].as_str())
        .or_else(|| parameters["path"].as_str());
    let name = name.to_ascii_lowercase();
    let edit = ["write", "edit", "replace", "patch"]
        .into_iter()
        .any(|kind| name.contains(kind));
    let mut fields = json!({"title":title,"kind":if edit { "edit" } else { "other" },"status":if done { "completed" } else { "in_progress" }});
    if let Some(path) = path {
        fields["preview"] = json!({"path":path,"kind":if edit { "write" } else { "read" }});
    }
    if let Some(output) = output {
        fields["detail"] = json!(&output[..output.floor_char_boundary(500)]);
    }
    fields
}
