use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use super::theme::rgb;
use gpui::{div, prelude::*, px, BackgroundExecutor, Context, Div, Entity, FutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::AppHandle;

use super::{
    control,
    input::Input,
    provider::{Child, Message, Provider},
    Workspace,
};
use crate::session_store::SessionRecord;

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub(super) struct Choice {
    pub(super) id: String,
    pub(super) settings: BTreeMap<String, String>,
}

impl Choice {
    pub(super) fn session(record: &SessionRecord) -> Self {
        Self {
            id: record.model.clone(),
            settings: record
                .model_settings
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect(),
        }
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Recent {
    pub(super) harness: String,
    pub(super) choice: Choice,
}

pub(super) const RECENT_LIMIT: usize = 6;

#[derive(Clone)]
pub(super) struct Model {
    id: String,
    name: String,
    settings: Vec<Setting>,
    default: bool,
}

#[derive(Clone)]
struct Setting {
    id: &'static str,
    label: &'static str,
    values: Vec<String>,
    default: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub(super) provider: Provider,
    account: Option<String>,
}

impl Key {
    pub(super) fn new(provider: Provider, account: Option<String>) -> Self {
        Self {
            provider,
            account: account.filter(|id| id != "default"),
        }
    }

    pub(super) fn session(session: &SessionRecord) -> Option<Self> {
        Some(Self::new(
            Provider::parse(&session.harness)?,
            session.provider_account_id.clone(),
        ))
    }
}

pub(super) enum Catalog {
    Loading,
    Ready(Vec<Model>),
    Failed(String),
}

impl Workspace {
    pub(super) fn discover_models(&mut self, key: Key, refresh: bool, cx: &mut Context<Self>) {
        match self.model_catalogs.get(&key) {
            Some(Catalog::Loading) => return,
            Some(_) if !refresh => return,
            _ => {}
        }
        self.model_catalogs.insert(key.clone(), Catalog::Loading);
        let app = self.backend.clone();
        let probe_key = key.clone();
        let executor = cx.background_executor().clone();
        let job = tauri::async_runtime::spawn(async move {
            let timeout = if matches!(probe_key.provider, Provider::Pi | Provider::Omp) {
                45
            } else {
                20
            };
            probe(app, &probe_key)
                .with_timeout(Duration::from_secs(timeout), &executor)
                .await
                .map_err(|_| "Model discovery timed out".to_owned())?
        });
        cx.spawn(async move |view, cx| {
            let result = match job.await {
                Ok(Ok(models)) => Catalog::Ready(models),
                Ok(Err(error)) => Catalog::Failed(error),
                Err(_) => Catalog::Failed("Model discovery stopped".into()),
            };
            let _ = view.update(cx, |view, cx| {
                view.model_catalogs.insert(key, result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn model_picker(
        &self,
        key: &Key,
        query: &Entity<Input>,
        current: &str,
        select: impl Fn(&mut Self, Choice, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let needle = query.read(cx).text().trim();
        let custom = needle.to_owned();
        let select_custom = select.clone();
        let select_default = select.clone();
        let refresh = key.clone();
        let status = match self.model_catalogs.get(key) {
            Some(Catalog::Ready(models)) if models.is_empty() => {
                Some("The CLI returned no models".to_owned())
            }
            Some(Catalog::Ready(_)) => None,
            Some(Catalog::Failed(error)) => Some(error.clone()),
            _ => Some("Loading models…".to_owned()),
        };
        let provider = key.provider.id();
        let favorites = self.settings.favorite_models();
        let mut models: Vec<_> = match self.model_catalogs.get(key) {
            Some(Catalog::Ready(models)) => models
                .iter()
                .filter(|model| contains_model(model, needle))
                .collect(),
            _ => Vec::new(),
        };
        models.sort_by_key(|model| {
            let full_id = format!("{provider}:{}", model.id);
            (!favorites.contains(&full_id), !model.default)
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_h(px(28.))
                            .overflow_hidden()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x454545))
                            .px_2()
                            .child(query.clone()),
                    )
                    .child(
                        control("model-refresh")
                            .p_1()
                            .text_xs()
                            .child("Refresh")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.discover_models(refresh.clone(), true, cx);
                            })),
                    )
                    .when(
                        !custom.is_empty() && !custom.chars().any(char::is_whitespace),
                        |row| {
                            row.child(
                                control("use-model-id")
                                    .p_1()
                                    .text_xs()
                                    .child("Use custom ID")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        select_custom(
                                            this,
                                            Choice {
                                                id: custom.clone(),
                                                settings: BTreeMap::new(),
                                            },
                                            cx,
                                        );
                                    })),
                            )
                        },
                    ),
            )
            .when_some(status, |panel, status| {
                panel.child(div().px_2().text_xs().child(status))
            })
            .child(
                div()
                    .id("native-model-list")
                    .overflow_y_scroll()
                    .max_h(px(220.))
                    .child(
                        control("use-cli-default")
                            .p_1()
                            .w_full()
                            .text_xs()
                            .child("Use CLI default")
                            .when(current.is_empty(), |row| row.bg(rgb(0x324159)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                select_default(this, Choice::default(), cx)
                            })),
                    )
                    .children(models.into_iter().map(|model| {
                        let select = select.clone();
                        let id = model.id.clone();
                        let full_id = format!("{provider}:{id}");
                        let favorite = favorites.contains(&full_id);
                        let name = model.name.clone();
                        let choice = Choice {
                            id: full_id.clone(),
                            settings: model
                                .settings
                                .iter()
                                .map(|setting| (setting.id.to_owned(), setting.default.clone()))
                                .collect(),
                        };
                        let selected = current == choice.id || current == id;
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                control(format!("select-model-{id}"))
                                    .p_1()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .child(name)
                                    .when(selected, |row| row.bg(rgb(0x324159)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        select(this, choice.clone(), cx)
                                    })),
                            )
                            .child(
                                control(format!("favorite-model-{id}"))
                                    .p_1()
                                    .text_xs()
                                    .aria_label(if favorite {
                                        "Remove favorite"
                                    } else {
                                        "Add favorite"
                                    })
                                    .child(if favorite { "★" } else { "☆" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_favorite_model(&full_id, cx)
                                    })),
                            )
                    })),
            )
    }

    pub(super) fn model_settings(
        &self,
        key: &Key,
        choice: &Choice,
        select: impl Fn(&mut Self, &'static str, String, &mut Context<Self>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let Catalog::Ready(models) = self.model_catalogs.get(key)? else {
            return None;
        };
        let model = models
            .iter()
            .find(|model| super::acp::native_model(&choice.id) == model.id)?;
        if model.settings.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .p_2()
                .gap_1()
                .children(model.settings.iter().map(|setting| {
                    let current = choice
                        .settings
                        .get(setting.id)
                        .map(String::as_str)
                        .unwrap_or(&setting.default);
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(div().w(px(82.)).text_xs().child(setting.label))
                        .children(setting.values.iter().map(|value| {
                            let selected = current == value;
                            let select = select.clone();
                            let id = setting.id;
                            let value = value.clone();
                            control(format!("model-option-{id}-{value}"))
                                .p_1()
                                .text_xs()
                                .when(selected, |button| button.bg(rgb(0x324159)))
                                .child(value.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    select(this, id, value.clone(), cx)
                                }))
                        }))
                })),
        )
    }
}

fn contains_model(model: &Model, query: &str) -> bool {
    query.is_empty() || {
        let query = query.to_ascii_lowercase();
        model.id.to_ascii_lowercase().contains(&query)
            || model.name.to_ascii_lowercase().contains(&query)
    }
}

async fn probe(app: AppHandle, key: &Key) -> Result<Vec<Model>, String> {
    let (mut child, _control) = Child::new(app, key.provider);
    let cwd = crate::dirs_home().unwrap_or_else(|| "~".into());
    let args: &[&str] = match key.provider {
        Provider::Codex => &["app-server"],
        Provider::Claude => &[
            "--print",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--mcp-config",
            "{\"mcpServers\":{}}",
            "--settings",
            "{\"disableAllHooks\":true}",
        ],
        Provider::Pi | Provider::Omp => &["--mode", "rpc", "--no-session", "--no-extensions"],
        Provider::Cursor => &["--list-models"],
        Provider::Fx => &["models", "--json"],
        Provider::OpenCode => &["models", "--verbose"],
        Provider::Antigravity | Provider::Grok => &["models"],
    };
    child.spawn(
        args.iter().map(|arg| (*arg).into()).collect(),
        cwd,
        key.account.as_deref(),
    )?;
    let models = match key.provider {
        Provider::Codex => codex_catalog(&child).await?,
        Provider::Claude => claude_catalog(&child).await?,
        Provider::Pi | Provider::Omp => pi_catalog(&child, key.provider).await?,
        Provider::Antigravity | Provider::Grok => {
            let listed = read_stdout(&child)
                .await
                .ok()
                .map(|raw| text_catalog(key.provider, &raw))
                .unwrap_or_default();
            if listed.is_empty() {
                fallback_models(key.provider)
            } else {
                listed
            }
        }
        provider => text_catalog(provider, &read_stdout(&child).await?),
    };
    let mut seen = HashSet::new();
    Ok(models
        .into_iter()
        .filter(|model| !model.id.trim().is_empty() && seen.insert(model.id.clone()))
        .take(1000)
        .collect())
}

pub(super) async fn json_line(
    child: &Child,
    accept: impl Fn(&Value) -> bool,
) -> Result<Value, String> {
    let mut error = None;
    while let Ok(message) = child.read().await {
        match message {
            Message::Stdout(line) => {
                if let Ok(frame) = serde_json::from_str::<Value>(&line) {
                    if accept(&frame) {
                        return Ok(frame);
                    }
                }
            }
            Message::Stderr(line) => error = Some(limit(&line)),
            Message::Ended(_) | Message::Stop => break,
            _ => {}
        }
    }
    Err(error.unwrap_or_else(|| "The CLI closed before returning its model list".into()))
}

pub(super) async fn read_stdout(child: &Child) -> Result<String, String> {
    let mut lines = String::new();
    let mut error = None;
    while let Ok(message) = child.read().await {
        match message {
            Message::Stdout(line) if lines.len() + line.len() < 8 * 1024 * 1024 => {
                lines.push_str(&line);
                lines.push('\n');
            }
            Message::Stderr(line) => error = Some(limit(&line)),
            Message::Ended(Some(0)) => return Ok(lines),
            Message::Ended(_) | Message::Stop => break,
            _ => {}
        }
    }
    Err(error.unwrap_or_else(|| "The CLI could not list models".into()))
}

async fn codex_catalog(child: &Child) -> Result<Vec<Model>, String> {
    child.write(json!({"id":1,"method":"initialize","params":{
        "clientInfo":{"name":"polycode","title":"PolyCode","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}
    }}))?;
    let response = json_line(child, |frame| frame["id"] == 1).await?;
    if let Some(error) = response["error"]["message"].as_str() {
        return Err(limit(error));
    }
    child.write(json!({"method":"initialized"}))?;
    let mut cursor: Option<String> = None;
    let mut models = Vec::new();
    for id in 2..=20 {
        let params = cursor
            .as_ref()
            .map_or_else(|| json!({}), |cursor| json!({"cursor":cursor}));
        child.write(json!({"id":id,"method":"model/list","params":params}))?;
        let response = json_line(child, |frame| frame["id"] == id).await?;
        if let Some(error) = response["error"]["message"].as_str() {
            return Err(limit(error));
        }
        let result = &response["result"];
        models.extend(
            result["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| {
                    if row["hidden"] == true {
                        return None;
                    }
                    let native = field(row, &["model", "slug", "id"])?;
                    let mut model = model(
                        native,
                        field(row, &["displayName", "name"]).unwrap_or(native),
                    );
                    model.default = row["isDefault"] == true;
                    model.add(
                        "reasoningEffort",
                        "Reasoning",
                        values(
                            &row["supportedReasoningEfforts"],
                            &["reasoningEffort", "id"],
                        ),
                        row["defaultReasoningEffort"].as_str(),
                    );
                    let tiers = row
                        .get("serviceTiers")
                        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
                        .unwrap_or(&row["additionalSpeedTiers"]);
                    let mut tiers = values(tiers, &["id"]);
                    if !tiers.is_empty() {
                        tiers.insert(0, "default".into());
                        model.add(
                            "serviceTier",
                            "Service tier",
                            tiers,
                            row["defaultServiceTier"].as_str().or(Some("default")),
                        );
                    }
                    Some(model)
                }),
        );
        let next = result["nextCursor"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(models)
}

async fn claude_catalog(child: &Child) -> Result<Vec<Model>, String> {
    child.write(
        json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}),
    )?;
    json_line(child, |frame| {
        frame["response"]["request_id"] == "init"
            || (frame["type"] == "system"
                && matches!(frame["subtype"].as_str(), Some("init" | "initialized")))
    })
    .await?;
    child.write(
        json!({"type":"control_request","request_id":"models","request":{"subtype":"list_models"}}),
    )?;
    let frame = json_line(child, |frame| frame["response"]["request_id"] == "models").await?;
    let response = &frame["response"];
    if response["subtype"] == "error" {
        return Err(response["error"]
            .as_str()
            .map(limit)
            .unwrap_or_else(|| "Claude Code could not list models".into()));
    }
    Ok(response["response"]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let native = field(row, &["value", "resolvedModel"])?;
            if row["disabled"] == true
                || native == "default"
                || native.starts_with("cc-update-required")
            {
                return None;
            }
            let mut model = model(
                native,
                field(row, &["displayName", "name"]).unwrap_or(native),
            );
            let mut efforts = values(&row["supportedEffortLevels"], &[]);
            if efforts.is_empty() && row["supportsEffort"] == true {
                efforts = labels(&["low", "medium", "high", "max"]);
            }
            if !efforts.is_empty() {
                model.add("effort", "Effort", efforts, Some("high"));
            } else if row["supportsAdaptiveThinking"] == true {
                model.add(
                    "thinking",
                    "Thinking",
                    labels(&["false", "true"]),
                    Some("true"),
                );
            }
            if row["supportsFastMode"] == true {
                model.add(
                    "fast",
                    "Fast mode",
                    labels(&["false", "true"]),
                    Some("false"),
                );
            }
            Some(model)
        })
        .collect())
}

async fn pi_catalog(child: &Child, provider: Provider) -> Result<Vec<Model>, String> {
    child.write(json!({"id":"models","type":"get_available_models"}))?;
    let frame = json_line(child, |frame| {
        frame["type"] == "response"
            && (frame["id"] == "models" || frame["command"] == "get_available_models")
    })
    .await?;
    if frame["success"] != true {
        return Err(frame["error"]
            .as_str()
            .map(limit)
            .unwrap_or_else(|| "The CLI could not list models".into()));
    }
    let data = &frame["data"];
    let rows = data.as_array().or_else(|| data["models"].as_array());
    Ok(rows
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let provider_id = row["provider"].as_str()?;
            let native = row["id"].as_str()?;
            let id = format!("{provider_id}/{native}");
            let mut model = model(&id, row["name"].as_str().unwrap_or(&id));
            if row["reasoning"] == true {
                model.add(
                    "thinking",
                    "Thinking",
                    labels(&["off", "minimal", "low", "medium", "high", "xhigh"]),
                    Some("medium"),
                );
            }
            if provider == Provider::Omp {
                model.add(
                    "fast",
                    "Fast mode",
                    labels(&["false", "true"]),
                    Some("false"),
                );
            }
            Some(model)
        })
        .collect())
}

fn text_catalog(provider: Provider, raw: &str) -> Vec<Model> {
    if provider == Provider::Fx {
        let start = raw.find(['[', '{']).unwrap_or(0);
        if let Ok(data) = serde_json::from_str::<Value>(&raw[start..]) {
            let rows = data
                .as_array()
                .or_else(|| data["models"].as_array())
                .or_else(|| data["ids"].as_array())
                .or_else(|| data["data"].as_array());
            return rows
                .into_iter()
                .flatten()
                .filter_map(|row| {
                    let id = row.as_str().or_else(|| {
                        field(
                            row,
                            &["id", "modelId", "model_id", "model", "value", "slug"],
                        )
                    })?;
                    Some(model(
                        id,
                        field(row, &["name", "displayName"]).unwrap_or(id),
                    ))
                })
                .collect();
        }
    }
    let mut models = Vec::new();
    let mut opencode_json = String::new();
    for raw_line in raw.lines() {
        let line = strip_color(raw_line).trim().to_owned();
        match provider {
            Provider::Antigravity => {
                if let Some((id, label)) = line.split_once('\t') {
                    if !id.chars().any(char::is_whitespace) {
                        models.push(model(id, label.trim()));
                    }
                }
            }
            Provider::Grok => {
                if let Some(id) = line
                    .strip_prefix(['*', '+', '-'])
                    .and_then(|row| row.split_whitespace().next())
                {
                    models.push(model(id, id));
                }
            }
            Provider::Cursor => {
                let mut columns = line.splitn(2, char::is_whitespace);
                if let (Some(id), Some(name)) = (columns.next(), columns.next()) {
                    if let Some(name) = name.trim_start().strip_prefix("- ") {
                        let default = name.trim_end().ends_with("(default)");
                        let mut model = model(id, name.trim_end_matches("(default)").trim());
                        model.default = default;
                        models.push(model);
                    }
                }
            }
            Provider::OpenCode => {
                if let Some((vendor, id)) = line.split_once('/') {
                    if !vendor.is_empty()
                        && !id.is_empty()
                        && !line.chars().any(char::is_whitespace)
                        && !line.contains(['"', ':', '{'])
                    {
                        finish_opencode_model(models.last_mut(), &mut opencode_json);
                        models.push(model(&line, &line));
                        continue;
                    }
                }
                opencode_json.push_str(&line);
                opencode_json.push('\n');
            }
            _ => {}
        }
    }
    finish_opencode_model(
        models.last_mut().filter(|_| provider == Provider::OpenCode),
        &mut opencode_json,
    );
    models
}

fn finish_opencode_model(model: Option<&mut Model>, text: &mut String) {
    if let Some(model) = model {
        if let Ok(record) = serde_json::from_str::<Value>(text) {
            if let Some(name) = record["name"].as_str() {
                model.name = format!(
                    "{} · {name}",
                    model.id.split('/').next().unwrap_or_default()
                );
            }
            if let Some(variants) = record["variants"]
                .as_object()
                .filter(|variants| !variants.is_empty())
            {
                let mut choices = vec!["default".to_owned()];
                choices.extend(variants.keys().cloned());
                model.add("variant", "Variant", choices, Some("default"));
            }
        }
    }
    text.clear();
}

fn fallback_models(provider: Provider) -> Vec<Model> {
    match provider {
        Provider::Antigravity => [
            (
                "gemini-3.8-flash",
                "Gemini 3.8 Flash",
                &["low", "medium", "high"][..],
            ),
            (
                "gemini-3.7-flash",
                "Gemini 3.7 Flash",
                &["low", "medium", "high"][..],
            ),
            (
                "gemini-3.6-flash",
                "Gemini 3.6 Flash",
                &["low", "medium", "high"][..],
            ),
            ("gemini-3.1-pro", "Gemini 3.1 Pro", &["low", "high"][..]),
            ("claude-sonnet-4-6", "Claude Sonnet 4.6 (Thinking)", &[][..]),
            (
                "claude-opus-4-6-thinking",
                "Claude Opus 4.6 (Thinking)",
                &[][..],
            ),
            ("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)", &[][..]),
        ]
        .into_iter()
        .map(|(id, name, levels)| {
            let mut model = model(id, name);
            model.add("effort", "Effort", labels(levels), Some("high"));
            model
        })
        .collect(),
        Provider::Grok => [
            (
                "grok-4.6",
                "Grok 4.6",
                &["xhigh", "high", "medium", "low"][..],
            ),
            ("grok-4.5", "Grok 4.5", &["high", "medium", "low"][..]),
        ]
        .into_iter()
        .map(|(id, name, levels)| {
            let mut model = model(id, name);
            model.add("effort", "Effort", labels(levels), Some("high"));
            model
        })
        .collect(),
        _ => Vec::new(),
    }
}

pub(super) fn strip_color(text: &str) -> String {
    let mut output = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            for control in chars.by_ref() {
                if ('@'..='~').contains(&control) {
                    break;
                }
            }
        } else {
            output.push(ch);
        }
    }
    output
}

fn labels(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn values(array: &Value, keys: &[&str]) -> Vec<String> {
    array
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().or_else(|| field(item, keys)))
        .map(str::to_owned)
        .collect()
}

fn field<'a>(item: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        item[*key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn limit(error: &str) -> String {
    error.trim().chars().take(260).collect()
}

fn model(id: &str, name: &str) -> Model {
    Model {
        id: id.into(),
        name: if name.is_empty() {
            id.into()
        } else {
            name.into()
        },
        settings: Vec::new(),
        default: false,
    }
}

impl Model {
    fn add(
        &mut self,
        id: &'static str,
        label: &'static str,
        mut values: Vec<String>,
        default: Option<&str>,
    ) {
        let mut seen = HashSet::new();
        values.retain(|value| !value.is_empty() && seen.insert(value.clone()));
        let Some(first) = values.first() else { return };
        let default = default
            .filter(|value| seen.contains(*value))
            .unwrap_or(first)
            .to_owned();
        self.settings.push(Setting {
            id,
            label,
            values,
            default,
        });
    }
}
