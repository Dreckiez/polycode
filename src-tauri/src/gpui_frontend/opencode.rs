use std::{
    collections::{HashMap, HashSet},
    future::{poll_fn, Future},
    task::Poll,
    time::Duration,
};

use super::attachments::Prompt;
use async_channel::Sender;
use gpui::{BackgroundExecutor, FutureExt};
use serde_json::{json, Value};
use url::Url;

use super::{
    acp::native_model,
    provider::{report_steer, Child, Event, Message},
    questions::Question,
};
use crate::{harness, session_store::SessionUpsert};

struct Client {
    port: u16,
    cwd: String,
}

struct Conversation<'a> {
    client: Client,
    child: Child,
    session: String,
    events: &'a Sender<Result<Event, String>>,
    permissions: HashSet<String>,
    questions: HashMap<String, Vec<Question>>,
    messages: HashMap<String, bool>,
    parts: HashMap<String, Part>,
    parents: HashMap<String, Option<String>>,
    prompt_options: Value,
    planning: bool,
    user_message_seen: bool,
}

#[derive(Default)]
struct Part {
    message: String,
    role: Option<&'static str>,
    text: String,
    delta: String,
}

pub(super) async fn run(
    mut child: Child,
    session: SessionUpsert,
    prompt: Prompt,
    events: &Sender<Result<Event, String>>,
    executor: BackgroundExecutor,
) -> Result<(), String> {
    let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
    let model = native_model(&session.model);
    let port = harness::harness_free_port()?;
    child.spawn(
        vec![
            "serve".into(),
            "--hostname=127.0.0.1".into(),
            format!("--port={port}"),
        ],
        cwd.clone(),
        None,
    )?;
    if !wait_for_server(&child, port)
        .with_timeout(Duration::from_secs(25), &executor)
        .await
        .map_err(|_| "Timed out waiting for the OpenCode server")??
    {
        return Ok(());
    }
    let client = Client {
        port,
        cwd: cwd.clone(),
    };
    let permission = if prompt.planning {
        json!([
            {"permission":"*","pattern":"*","action":"deny"},
            {"permission":"read","pattern":"*","action":"allow"},
            {"permission":"grep","pattern":"*","action":"allow"},
            {"permission":"glob","pattern":"*","action":"allow"},
            {"permission":"list","pattern":"*","action":"allow"},
            {"permission":"question","pattern":"*","action":"allow"}
        ])
    } else {
        permission_rules(&session.runtime_mode)
    };
    let thread = if let Some(thread) = &session.provider_session_id {
        let path = route("session", thread, None);
        let stored = client.request("GET", &path, None).await?;
        if stored["id"] != *thread {
            return Err("OpenCode did not return the selected conversation".into());
        }
        if stored["directory"]
            .as_str()
            .is_some_and(|directory| !same_directory(directory, cwd))
        {
            return Err(
                "The OpenCode conversation belongs to a different project directory".into(),
            );
        }
        client
            .request("PATCH", &path, Some(json!({"permission":permission})))
            .await?;
        thread.clone()
    } else {
        let created = client
            .request("POST", "/session", Some(json!({"permission":permission})))
            .await?;
        created["id"]
            .as_str()
            .ok_or("OpenCode did not return a session ID")?
            .to_owned()
    };
    let _ = events.try_send(Ok(Event::Thread(thread.clone())));
    if prompt.compacts_context() {
        let (provider, model) = model
            .split_once('/')
            .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
            .ok_or("Choose an OpenCode model before compacting context")?;
        let summarize = route("session", &thread, Some("summarize"));
        let mut request = std::pin::pin!(client.request_with_timeout(
            "POST",
            &summarize,
            Some(json!({"providerID":provider,"modelID":model})),
            30 * 60_000,
        ));
        let mut stopped = std::pin::pin!(async {
            while let Ok(event) = child.read().await {
                if matches!(event, Message::Stop) {
                    return Ok(());
                }
                if matches!(event, Message::Ended(_)) {
                    return Err("OpenCode stopped while compacting context".to_owned());
                }
            }
            Err("The OpenCode connection closed".to_owned())
        });
        return poll_fn(move |cx| {
            if let Poll::Ready(result) = request.as_mut().poll(cx) {
                return Poll::Ready(result.map(|_| ()));
            }
            stopped.as_mut().poll(cx)
        })
        .await;
    }
    let agent = if prompt.planning {
        "plan"
    } else if prompt.approved_plan.is_some() {
        "build"
    } else {
        session.model_settings["agent"]
            .as_str()
            .filter(|agent| *agent != "plan" && !agent.is_empty())
            .unwrap_or("build")
    };
    let mut body = json!({ "agent":agent });
    if !model.is_empty() && model != "default" {
        let (provider, model) = model
            .split_once('/')
            .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
            .ok_or("Select an OpenCode model using its provider/model ID")?;
        body["model"] = json!({"providerID":provider,"modelID":model});
    }
    if let Some(variant) = session.model_settings["variant"]
        .as_str()
        .filter(|variant| *variant != "default")
    {
        body["variant"] = json!(variant);
    }
    let prompt_options = body.clone();
    body["parts"] = json!(prompt.opencode());
    if let Some(target) = &prompt.rewrite {
        let messages = client
            .request("GET", &route("session", &thread, Some("message")), None)
            .await?;
        let (id, text) = latest_user_message(&messages)
            .ok_or("OpenCode did not expose a user message to edit")?;
        if !target.matches_message(&session.blocks, id, text) {
            return Err(
                "The latest OpenCode turn no longer matches the message being edited".into(),
            );
        }
        client
            .request(
                "POST",
                &route("session", &thread, Some("revert")),
                Some(json!({"messageID":id})),
            )
            .await?;
        let _ = events.try_send(Ok(Event::Rewound));
    }
    child.open_stream(client.url("/event")?, client.headers(false))?;
    if !wait_for_events(&child)
        .with_timeout(Duration::from_secs(10), &executor)
        .await
        .map_err(|_| "Timed out connecting to OpenCode events")??
    {
        return Ok(());
    }
    client
        .request(
            "POST",
            &route("session", &thread, Some("prompt_async")),
            Some(body),
        )
        .await?;
    let _ = events.try_send(Ok(Event::PromptAccepted));
    Conversation {
        client,
        child,
        session: thread,
        events,
        permissions: HashSet::new(),
        questions: HashMap::new(),
        messages: HashMap::new(),
        parts: HashMap::new(),
        parents: HashMap::new(),
        prompt_options,
        planning: prompt.planning,
        user_message_seen: false,
    }
    .listen()
    .await
}

impl Client {
    fn url(&self, path: &str) -> Result<String, String> {
        let mut url = Url::parse(&format!("http://127.0.0.1:{}{path}", self.port))
            .map_err(|error| error.to_string())?;
        url.query_pairs_mut().append_pair("directory", &self.cwd);
        Ok(url.into())
    }

    fn headers(&self, json_body: bool) -> HashMap<String, String> {
        let mut headers = HashMap::from([("x-opencode-directory".into(), encode(&self.cwd))]);
        if json_body {
            headers.insert("Content-Type".into(), "application/json".into());
        }
        headers
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        data: Option<Value>,
    ) -> Result<Value, String> {
        self.request_with_timeout(method, path, data, 10_000).await
    }

    async fn request_with_timeout(
        &self,
        method: &str,
        path: &str,
        data: Option<Value>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let response = harness::harness_http(
            self.url(path)?,
            method.into(),
            Some(self.headers(data.is_some())),
            data.map(|body| body.to_string()),
            Some(timeout_ms),
        )
        .await?;
        let parsed = serde_json::from_str::<Value>(&response.body).ok();
        if response.status >= 400 {
            let details = parsed
                .as_ref()
                .and_then(|value| {
                    value["message"]
                        .as_str()
                        .or_else(|| value.pointer("/data/message").and_then(Value::as_str))
                        .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                })
                .unwrap_or(response.body.trim());
            return Err(if details.is_empty() {
                format!("OpenCode HTTP {}", response.status)
            } else {
                details.chars().take(1000).collect()
            });
        }
        let value = parsed.unwrap_or(Value::Null);
        Ok(value.get("data").cloned().unwrap_or(value))
    }
}

impl Conversation<'_> {
    async fn listen(mut self) -> Result<(), String> {
        while let Ok(message) = self.child.read().await {
            match message {
                Message::Stream(data) => {
                    if let Ok(event) = serde_json::from_str::<Value>(&data) {
                        if self.handle_event(event).await? {
                            return Ok(());
                        }
                    }
                }
                Message::StreamEnded(error) => {
                    return Err(error.unwrap_or_else(|| "OpenCode closed its event stream".into()))
                }
                Message::Ended(code) => {
                    return Err(format!("The OpenCode server exited ({code:?})"))
                }
                Message::Decide { id, allow } => {
                    if let Some(request) = id.as_str().filter(|id| self.permissions.remove(*id)) {
                        let reply = if allow { "once" } else { "reject" };
                        self.client
                            .request(
                                "POST",
                                &route("permission", request, Some("reply")),
                                Some(json!({"reply":reply})),
                            )
                            .await?;
                    }
                }
                Message::Answer { id, answers } => {
                    if let Some(request) = id.as_str() {
                        if let Some(questions) = self.questions.remove(request) {
                            if answers.is_empty() {
                                self.client
                                    .request(
                                        "POST",
                                        &route("question", request, Some("reject")),
                                        Some(json!({})),
                                    )
                                    .await?;
                            } else {
                                let replies: Vec<_> = questions
                                    .iter()
                                    .map(|question| {
                                        answers
                                            .iter()
                                            .find(|answer| answer.id == question.id)
                                            .map_or(&[][..], |answer| answer.labels.as_slice())
                                    })
                                    .collect();
                                self.client
                                    .request(
                                        "POST",
                                        &route("question", request, Some("reply")),
                                        Some(json!({"answers":replies})),
                                    )
                                    .await?;
                            }
                        }
                    }
                }
                Message::Stop => {
                    let _ = self
                        .client
                        .request(
                            "POST",
                            &route("session", &self.session, Some("abort")),
                            Some(json!({})),
                        )
                        .await;
                    return Ok(());
                }
                Message::Steer { id, prompt } => {
                    let mut body = self.prompt_options.clone();
                    body["parts"] = json!(prompt.opencode());
                    let result = self
                        .client
                        .request(
                            "POST",
                            &route("session", &self.session, Some("prompt_async")),
                            Some(body),
                        )
                        .await
                        .map(|_| ());
                    report_steer(self.events, id, result);
                }
                Message::Stdout(_) | Message::Stderr(_) => {}
            }
        }
        Err("The OpenCode connection closed".into())
    }

    async fn handle_event(&mut self, event: Value) -> Result<bool, String> {
        let kind = event["type"].as_str().unwrap_or_default();
        let properties = &event["properties"];
        let info = &properties["info"];
        if matches!(kind, "session.created" | "session.updated") {
            if let Some(id) = info["id"].as_str() {
                self.parents
                    .insert(id.into(), info["parentID"].as_str().map(str::to_owned));
            }
            return Ok(false);
        }
        let id = properties["sessionID"]
            .as_str()
            .or_else(|| info["sessionID"].as_str())
            .or_else(|| {
                properties
                    .pointer("/part/sessionID")
                    .and_then(Value::as_str)
            });
        let Some(id) = id else { return Ok(false) };
        if id != self.session {
            if !matches!(kind, "permission.asked" | "question.asked")
                || !self.descends_from_session(id).await
            {
                return Ok(false);
            }
        }
        match kind {
            "session.idle" => return Ok(true),
            "session.status" if properties["status"]["type"] == "idle" => return Ok(true),
            "session.error" => {
                let error = &properties["error"];
                return Err(error["message"]
                    .as_str()
                    .or_else(|| error.pointer("/data/message").and_then(Value::as_str))
                    .unwrap_or("OpenCode reported an error")
                    .into());
            }
            "message.updated" => {
                if let Some(id) = info["id"].as_str() {
                    if !self.user_message_seen && info["role"] == "user" {
                        self.user_message_seen = true;
                        self.emit(Event::TurnStarted(id.to_owned()));
                    }
                    let assistant = info["role"] == "assistant" && info["agent"] != "compaction";
                    self.messages.insert(id.to_owned(), assistant);
                    if assistant {
                        let tokens = &info["tokens"];
                        if let Some(input) = tokens["input"].as_i64() {
                            let used = input
                                + tokens["output"].as_i64().unwrap_or_default()
                                + tokens["reasoning"].as_i64().unwrap_or_default()
                                + tokens["cache"]["read"].as_i64().unwrap_or_default()
                                + tokens["cache"]["write"].as_i64().unwrap_or_default();
                            self.emit(Event::Context {
                                used: Some(used),
                                window: None,
                            });
                        }
                        for (part_id, part) in &self.parts {
                            if part.message == id {
                                if let Some(event) = part.event(part_id) {
                                    let _ = self.events.try_send(Ok(event));
                                }
                            }
                        }
                    }
                }
            }
            "message.part.updated" => self.update_part(&properties["part"]),
            "message.part.delta" => {
                if let (Some(id), Some(delta)) =
                    (properties["partID"].as_str(), properties["delta"].as_str())
                {
                    let part = self.parts.entry(id.to_owned()).or_default();
                    if let Some(role) = part.role {
                        part.text.push_str(delta);
                        if self.messages.get(&part.message) == Some(&true) {
                            let _ = self.events.try_send(Ok(Event::Text {
                                item: id.into(),
                                role,
                                text: delta.to_owned(),
                                append: true,
                            }));
                        }
                    } else {
                        part.delta.push_str(delta);
                    }
                }
            }
            "permission.asked" => {
                if let Some(request) = request_id(properties) {
                    if self.planning {
                        let reply = match properties["permission"].as_str() {
                            Some("read" | "grep" | "glob" | "list") => "once",
                            _ => "reject",
                        };
                        self.client
                            .request(
                                "POST",
                                &route("permission", request, Some("reply")),
                                Some(json!({"reply":reply})),
                            )
                            .await?;
                        return Ok(false);
                    }
                    if self.permissions.insert(request.into()) {
                        let title = properties["permission"]
                            .as_str()
                            .unwrap_or("Tool permission");
                        let patterns: Vec<_> = properties["patterns"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect();
                        self.emit(Event::Approval {
                            id: json!(request),
                            description: if patterns.is_empty() {
                                title.into()
                            } else {
                                format!("{title}\n{}", patterns.join(", "))
                            },
                            permissions: None,
                        });
                    }
                }
            }
            "permission.replied" => {
                if let Some(request) = request_id(properties) {
                    self.permissions.remove(request);
                    self.emit(Event::ApprovalClosed(json!(request)));
                }
            }
            "question.asked" => {
                if let Some(request) = request_id(properties) {
                    if !self.questions.contains_key(request) {
                        let questions = Question::parse(properties);
                        if questions.is_empty() {
                            self.client
                                .request(
                                    "POST",
                                    &route("question", request, Some("reject")),
                                    Some(json!({})),
                                )
                                .await?;
                        } else {
                            self.questions.insert(request.to_owned(), questions.clone());
                            self.emit(Event::Questions {
                                id: json!(request),
                                questions,
                            });
                        }
                    }
                }
            }
            "question.replied" | "question.rejected" => {
                if let Some(request) = request_id(properties) {
                    self.questions.remove(request);
                    self.emit(Event::QuestionsClosed(json!(request)));
                }
            }
            _ => {}
        }
        Ok(false)
    }

    async fn descends_from_session(&mut self, id: &str) -> bool {
        let mut id = id.to_owned();
        for _ in 0..16 {
            if let Some(parent) = self.parents.get(&id) {
                if let Some(parent) = parent {
                    if parent == &self.session {
                        return true;
                    }
                    id = parent.clone();
                    continue;
                }
                return false;
            }
            let Ok(record) = self
                .client
                .request("GET", &route("session", &id, None), None)
                .await
            else {
                return false;
            };
            self.parents
                .insert(id.clone(), record["parentID"].as_str().map(str::to_owned));
        }
        false
    }

    fn update_part(&mut self, update: &Value) {
        let Some(id) = update["id"].as_str() else {
            return;
        };
        if update["type"] == "tool" {
            let item = update["callID"].as_str().unwrap_or(id);
            let tool = update["tool"].as_str().unwrap_or("Tool");
            let state = &update["state"];
            if let Some(tasks) = super::tasks::from_tool(tool, &state["input"]) {
                self.emit(tasks);
                return;
            }
            let status = match state["status"].as_str() {
                Some("error") => "failed",
                Some("completed") => "completed",
                _ => "in_progress",
            };
            let title = state["title"].as_str().unwrap_or(tool);
            let detail = state["output"].as_str().or_else(|| state["error"].as_str());
            let kind = match tool {
                "bash" => "execute",
                "read" | "list" => "read",
                "grep" | "glob" | "websearch" => "search",
                "edit" | "write" | "patch" | "apply_patch" => "edit",
                "task" => "agent",
                _ => "other",
            };
            let mut fields = json!({"status":status,"title":title,"kind":kind});
            if kind == "edit" {
                fields["paths"] = json!(super::session_review::input_paths(&state["input"]));
            }
            if let Some(detail) = detail {
                fields["detail"] = json!(detail.chars().take(8192).collect::<String>());
            }
            self.emit(Event::Tool {
                item: item.into(),
                fields,
            });
            return;
        }
        let role = match update["type"].as_str() {
            Some("text") => "assistant",
            Some("reasoning") => "reasoning",
            _ => return,
        };
        let part = self.parts.entry(id.to_owned()).or_default();
        part.role = Some(role);
        part.message = update["messageID"].as_str().unwrap_or_default().to_owned();
        let text = update["text"].as_str().unwrap_or_default();
        if !part.text.starts_with(text) {
            part.text = text.into();
        }
        let early = std::mem::take(&mut part.delta);
        if !part.text.ends_with(&early) {
            part.text.push_str(&early);
        }
        if self.messages.get(&part.message) == Some(&true) {
            if let Some(event) = part.event(id) {
                let _ = self.events.try_send(Ok(event));
            }
        }
    }

    fn emit(&self, event: Event) {
        let _ = self.events.try_send(Ok(event));
    }
}

impl Part {
    fn event(&self, id: &str) -> Option<Event> {
        Some(Event::Text {
            item: id.into(),
            role: self.role?,
            text: self.text.clone(),
            append: false,
        })
    }
}

async fn wait_for_server(child: &Child, port: u16) -> Result<bool, String> {
    let expected = format!("http://127.0.0.1:{port}");
    let mut stderr = None;
    while let Ok(message) = child.read().await {
        match message {
            Message::Stdout(line) | Message::Stderr(line)
                if line
                    .to_ascii_lowercase()
                    .contains("opencode server listening")
                    && line.contains(&expected) =>
            {
                return Ok(true)
            }
            Message::Stderr(line) if !line.trim().is_empty() => {
                stderr = Some(line.trim().chars().take(500).collect())
            }
            Message::Stop => return Ok(false),
            Message::Ended(code) => {
                return Err(
                    stderr.unwrap_or_else(|| format!("The OpenCode server exited ({code:?})"))
                )
            }
            _ => {}
        }
    }
    Err("OpenCode closed before its server started".into())
}

async fn wait_for_events(child: &Child) -> Result<bool, String> {
    while let Ok(message) = child.read().await {
        match message {
            Message::Stream(_) => return Ok(true),
            Message::StreamEnded(error) => {
                return Err(error.unwrap_or_else(|| "OpenCode closed its event stream".into()))
            }
            Message::Stop => return Ok(false),
            Message::Ended(code) => return Err(format!("The OpenCode server exited ({code:?})")),
            _ => {}
        }
    }
    Err("OpenCode closed before connecting to its event stream".into())
}

fn latest_user_message(messages: &Value) -> Option<(&str, &str)> {
    messages.as_array()?.iter().rev().find_map(|message| {
        let info = &message["info"];
        if info["role"] != "user" {
            return None;
        }
        let id = info["id"].as_str().or_else(|| message["id"].as_str())?;
        let text = message["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|part| part["type"] == "text" && part["synthetic"] != true)
            .and_then(|part| part["text"].as_str())
            .unwrap_or_default();
        Some((id, text))
    })
}

fn permission_rules(mode: &str) -> Value {
    if mode == "full-access" {
        return json!([{"permission":"*","pattern":"*","action":"allow"}]);
    }
    let mut rules = vec![
        json!({"permission":"*","pattern":"*","action":"ask"}),
        json!({"permission":"question","pattern":"*","action":"allow"}),
    ];
    if matches!(mode, "auto" | "auto-accept-edits") {
        rules.push(json!({"permission":"edit","pattern":"*","action":"allow"}));
    }
    if mode == "auto" {
        rules.push(json!({"permission":"read","pattern":"*","action":"allow"}));
    }
    json!(rules)
}

fn request_id(properties: &Value) -> Option<&str> {
    properties["requestID"]
        .as_str()
        .or_else(|| properties["id"].as_str())
}

fn route(group: &str, id: &str, suffix: Option<&str>) -> String {
    let id = encode(id);
    suffix.map_or_else(
        || format!("/{group}/{id}"),
        |suffix| format!("/{group}/{id}/{suffix}"),
    )
}

fn encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

fn same_directory(left: &str, right: &str) -> bool {
    left.replace('\\', "/")
        .trim_end_matches('/')
        .eq_ignore_ascii_case(right.replace('\\', "/").trim_end_matches('/'))
}
