use std::collections::HashMap;

use super::attachments::Prompt;
use async_channel::{Receiver, Sender};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{AppHandle, EventId, Listener, Manager};

use super::questions::{Answer, Question};
use crate::{harness, session_store::SessionUpsert};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Provider {
    Antigravity,
    Claude,
    Codex,
    Cursor,
    Fx,
    Grok,
    OpenCode,
    Omp,
    Pi,
}

impl Provider {
    pub(super) const ALL: [Self; 9] = [
        Self::Antigravity,
        Self::Claude,
        Self::Codex,
        Self::Cursor,
        Self::Fx,
        Self::Grok,
        Self::OpenCode,
        Self::Omp,
        Self::Pi,
    ];

    pub(super) fn has_profiles(self) -> bool {
        matches!(self, Self::Antigravity | Self::Claude | Self::Codex)
    }

    pub(super) fn supports_steer(self) -> bool {
        !matches!(self, Self::Fx | Self::Grok)
    }

    pub(super) fn supports_compaction(self) -> bool {
        matches!(
            self,
            Self::Codex | Self::Claude | Self::Pi | Self::Omp | Self::Grok | Self::OpenCode
        )
    }

    pub(super) fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Fx => "fx",
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
            Self::Omp => "omp",
            Self::Pi => "pi",
        }
    }

    pub(super) fn resolve(self) -> Result<String, String> {
        match self {
            Self::Antigravity => harness::harness_resolve_antigravity(),
            Self::Claude => harness::harness_resolve_claude(),
            Self::Codex => harness::harness_resolve_codex(),
            Self::Cursor => harness::harness_resolve_cursor(),
            Self::Fx => harness::harness_resolve_fx(),
            Self::Grok => harness::harness_resolve_grok(),
            Self::OpenCode => harness::harness_resolve_opencode(),
            Self::Omp => harness::harness_resolve_omp(),
            Self::Pi => harness::harness_resolve_pi(),
        }
        .map(|binary| binary.path)
    }
}

pub(super) enum Event {
    Thread(String),
    PromptAccepted,
    TurnStarted(String),
    Rewound,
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
    Tasks(Value),
    Context {
        used: Option<i64>,
        window: Option<i64>,
    },
    Approval {
        id: Value,
        description: String,
        permissions: Option<Value>,
    },
    ApprovalClosed(Value),
    Questions {
        id: Value,
        questions: Vec<Question>,
    },
    QuestionsClosed(Value),
    Steered {
        id: String,
        error: Option<String>,
    },
}

pub(super) enum Message {
    Stdout(String),
    Stderr(String),
    Ended(Option<i32>),
    Decide { id: Value, allow: bool },
    Answer { id: Value, answers: Vec<Answer> },
    Steer { id: String, prompt: Prompt },
    Stream(String),
    StreamEnded(Option<String>),
    Stop,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    session_id: String,
    line: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Exit {
    session_id: String,
    code: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamOutput {
    session_id: String,
    data: Option<String>,
    error: Option<String>,
}

pub(super) struct Turn(Sender<Message>);

impl Turn {
    pub(super) fn decide(&self, id: Value, allow: bool) {
        let _ = self.0.try_send(Message::Decide { id, allow });
    }

    pub(super) fn stop(&self) {
        let _ = self.0.try_send(Message::Stop);
    }

    pub(super) fn answer(&self, id: Value, answers: Vec<Answer>) {
        let _ = self.0.try_send(Message::Answer { id, answers });
    }

    pub(super) fn steer(&self, id: String, prompt: Prompt) -> bool {
        self.0.try_send(Message::Steer { id, prompt }).is_ok()
    }
}

pub(super) fn report_steer(
    events: &Sender<Result<Event, String>>,
    id: String,
    result: Result<(), String>,
) {
    let _ = events.try_send(Ok(Event::Steered {
        id,
        error: result.err(),
    }));
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct Child {
    app: AppHandle,
    id: String,
    listeners: Vec<EventId>,
    inbox: Receiver<Message>,
    commands: Sender<Message>,
    provider: Provider,
    cwd: Option<String>,
    disabled_skills: Vec<String>,
    running: bool,
    streaming: bool,
}

impl Child {
    pub(super) fn new(app: AppHandle, provider: Provider) -> (Self, Turn) {
        let id = uuid::Uuid::new_v4().to_string();
        let (commands, inbox) = async_channel::unbounded();
        let listen_line = |name: &'static str, message: fn(String) -> Message| {
            app.listen(name, {
                let id = id.clone();
                let commands = commands.clone();
                move |event| {
                    if let Ok(output) = serde_json::from_str::<Output>(event.payload()) {
                        if output.session_id == id {
                            let _ = commands.try_send(message(output.line));
                        }
                    }
                }
            })
        };
        let stdout = listen_line("harness-stdout", Message::Stdout);
        let stderr = listen_line("harness-stderr", Message::Stderr);
        let exit = app.listen("harness-exit", {
            let id = id.clone();
            let commands = commands.clone();
            move |event| {
                if let Ok(exit) = serde_json::from_str::<Exit>(event.payload()) {
                    if exit.session_id == id {
                        let _ = commands.try_send(Message::Ended(exit.code));
                    }
                }
            }
        });
        (
            Self {
                app,
                id,
                listeners: vec![stdout, stderr, exit],
                inbox,
                commands: commands.clone(),
                provider,
                cwd: None,
                disabled_skills: Vec::new(),
                running: false,
                streaming: false,
            },
            Turn(commands),
        )
    }

    pub(super) fn spawn(
        &mut self,
        args: Vec<String>,
        cwd: String,
        account: Option<&str>,
    ) -> Result<(), String> {
        let account = account
            .filter(|id| *id != "default")
            .map(|id| {
                serde_json::from_value(json!({"provider":self.provider.id(),"id":id}))
                    .map_err(|error| error.to_string())
            })
            .transpose()?;
        harness::harness_spawn(
            self.app.clone(),
            self.app.state(),
            self.id.clone(),
            self.provider.resolve()?,
            args,
            cwd.clone(),
            account,
        )?;
        self.running = true;
        self.cwd = Some(cwd);
        Ok(())
    }

    pub(super) fn write(&self, value: Value) -> Result<(), String> {
        harness::harness_write(self.app.state(), self.id.clone(), value.to_string())
    }

    pub(super) async fn read(&self) -> Result<Message, async_channel::RecvError> {
        let mut message = self.inbox.recv().await?;
        if let Message::Steer { prompt, .. } = &mut message {
            prompt.load_note_mentions(self.app.clone()).await;
            if let Some(cwd) = &self.cwd {
                super::mentions::expand_files(cwd, &mut prompt.text, prompt.mention_index.take())
                    .await;
                super::skill_commands::expand(
                    cwd,
                    self.provider,
                    &self.disabled_skills,
                    &mut prompt.text,
                )
                .await;
            }
        }
        Ok(message)
    }

    pub(super) fn open_stream(
        &mut self,
        url: String,
        headers: HashMap<String, String>,
    ) -> Result<(), String> {
        for (name, terminal) in [("harness-sse", false), ("harness-sse-end", true)] {
            let id = self.id.clone();
            let commands = self.commands.clone();
            self.listeners.push(self.app.listen(name, move |event| {
                if let Ok(output) = serde_json::from_str::<StreamOutput>(event.payload()) {
                    if output.session_id == id {
                        let message = if terminal {
                            Message::StreamEnded(output.error)
                        } else {
                            Message::Stream(output.data.unwrap_or_default())
                        };
                        let _ = commands.try_send(message);
                    }
                }
            }));
        }
        harness::harness_sse_open(
            self.app.clone(),
            self.app.state(),
            self.id.clone(),
            url,
            Some(headers),
        )?;
        self.streaming = true;
        Ok(())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        for listener in self.listeners.drain(..) {
            self.app.unlisten(listener);
        }
        if self.streaming {
            let _ = harness::harness_sse_close(self.app.state(), self.id.clone());
        }
        if self.running {
            let _ = harness::harness_kill(self.app.state(), self.id.clone());
        }
    }
}

pub(super) fn start(
    app: AppHandle,
    provider: Provider,
    session: SessionUpsert,
    mut prompt: Prompt,
    disabled_skills: Vec<String>,
    executor: gpui::BackgroundExecutor,
) -> (Turn, Receiver<Result<Event, String>>) {
    let (mut child, turn) = Child::new(app, provider);
    child.disabled_skills = disabled_skills;
    let (events, delivered) = async_channel::unbounded();
    tauri::async_runtime::spawn(async move {
        match harness::provider_account_dir(
            &child.app,
            provider.id(),
            session.provider_account_id.as_deref(),
        ) {
            Ok(Some(path)) if !path.is_dir() => {
                let _ = events.try_send(Err(
                    "This conversation uses a provider account that is no longer available".into(),
                ));
                return;
            }
            Err(error) => {
                let _ = events.try_send(Err(error));
                return;
            }
            _ => {}
        }
        let cwd = session.worktree_cwd.as_ref().unwrap_or(&session.cwd);
        prompt.load_note_mentions(child.app.clone()).await;
        super::mentions::expand_files(cwd, &mut prompt.text, prompt.mention_index.take()).await;
        super::skill_commands::expand(cwd, provider, &child.disabled_skills, &mut prompt.text)
            .await;
        if !prompt.compacts_context() && !cwd.is_empty() && cwd != "~" {
            let _ = crate::checkpoint::session_checkpoint_ensure(
                child.app.state(),
                session.id.clone(),
                cwd.clone(),
            )
            .await;
        }
        let result = match provider {
            Provider::Codex => super::codex::run(child, session, prompt, &events).await,
            Provider::Antigravity => super::antigravity::run(child, session, prompt, &events).await,
            Provider::Claude => super::claude::run(child, session, prompt, &events).await,
            Provider::Cursor | Provider::Fx | Provider::Grok => {
                super::acp::run(child, provider, session, prompt, &events, executor).await
            }
            Provider::Omp | Provider::Pi => {
                super::pi::run(child, provider, session, prompt, &events, executor).await
            }
            Provider::OpenCode => {
                super::opencode::run(child, session, prompt, &events, executor).await
            }
        };
        if let Err(error) = result {
            let _ = events.try_send(Err(error));
        }
    });
    (turn, delivered)
}
