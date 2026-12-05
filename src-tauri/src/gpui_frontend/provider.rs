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
    Omp,
    Pi,
}

impl Provider {
    pub(super) const ALL: [Self; 8] = [
        Self::Antigravity,
        Self::Claude,
        Self::Codex,
        Self::Cursor,
        Self::Fx,
        Self::Grok,
        Self::Omp,
        Self::Pi,
    ];

    pub(super) fn has_profiles(self) -> bool {
        matches!(self, Self::Antigravity | Self::Claude | Self::Codex)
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
            Self::Omp => harness::harness_resolve_omp(),
            Self::Pi => harness::harness_resolve_pi(),
        }
        .map(|binary| binary.path)
    }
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
    ApprovalClosed(Value),
    Questions {
        id: Value,
        questions: Vec<Question>,
    },
    QuestionsClosed(Value),
}

pub(super) enum Message {
    Stdout(String),
    Stderr(String),
    Ended(Option<i32>),
    Decide { id: Value, allow: bool },
    Answer { id: Value, answers: Vec<Answer> },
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
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct Child {
    app: AppHandle,
    id: String,
    listeners: [EventId; 3],
    inbox: Receiver<Message>,
    provider: Provider,
    running: bool,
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
                listeners: [stdout, stderr, exit],
                inbox,
                provider,
                running: false,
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
            cwd,
            account,
        )?;
        self.running = true;
        Ok(())
    }

    pub(super) fn write(&self, value: Value) -> Result<(), String> {
        harness::harness_write(self.app.state(), self.id.clone(), value.to_string())
    }

    pub(super) async fn read(&self) -> Result<Message, async_channel::RecvError> {
        self.inbox.recv().await
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        for listener in self.listeners {
            self.app.unlisten(listener);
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
    prompt: String,
    executor: gpui::BackgroundExecutor,
) -> (Turn, Receiver<Result<Event, String>>) {
    let (child, turn) = Child::new(app, provider);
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
        };
        if let Err(error) = result {
            let _ = events.try_send(Err(error));
        }
    });
    (turn, delivered)
}
