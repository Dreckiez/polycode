use std::time::{Duration, Instant, UNIX_EPOCH};

use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, FutureExt, PromptLevel, Window};
use serde_json::{json, Value};
use tauri::AppHandle;

use super::{
    control,
    models::{json_line, read_stdout, strip_color},
    provider::{Child, Provider},
    Workspace,
};
use crate::{rate_limits, session_store::SessionRecord};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub(super) provider: Provider,
    account: Option<String>,
    claude_gpt: bool,
}

impl Key {
    pub(super) fn session(session: &SessionRecord) -> Option<Self> {
        let provider = Provider::parse(&session.harness)?;
        if !provider.has_profiles() && provider != Provider::OpenCode {
            return None;
        }
        let model = session.model.to_ascii_lowercase();
        Some(Self {
            provider,
            account: session
                .provider_account_id
                .clone()
                .filter(|id| id != "default"),
            claude_gpt: provider == Provider::Antigravity
                && (model.contains("claude") || model.contains("gpt")),
        })
    }
}

#[derive(Default)]
pub(super) struct State {
    loading: bool,
    reset_pending: bool,
    fetched: Option<Instant>,
    snapshot: Snapshot,
    error: Option<String>,
}

#[derive(Default)]
struct Snapshot {
    windows: Vec<Quota>,
    reset_count: u64,
    reset_credit: Option<String>,
}

struct Quota {
    minutes: u32,
    used: f64,
    reset: Option<Value>,
}

impl Workspace {
    pub(super) fn refresh_active_usage(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.session.as_deref().and_then(Key::session) {
            self.refresh_usage(key, false, cx);
        }
    }

    fn refresh_usage(&mut self, key: Key, force: bool, cx: &mut Context<Self>) {
        let entry = self.usage.entry(key.clone()).or_default();
        if entry.loading
            || (!force
                && entry
                    .fetched
                    .is_some_and(|fetch| fetch.elapsed() < Duration::from_secs(90)))
        {
            return;
        }
        entry.loading = true;
        let app = self.backend.clone();
        let request = key.clone();
        let executor = cx.background_executor().clone();
        let job = tauri::async_runtime::spawn(async move {
            fetch(app, request)
                .with_timeout(Duration::from_secs(16), &executor)
                .await
                .map_err(|_| "Usage check timed out".to_owned())?
        });
        cx.spawn(async move |view, cx| {
            let result = job
                .await
                .unwrap_or_else(|_| Err("Usage check stopped".into()));
            let _ = view.update(cx, |view, cx| {
                let entry = view.usage.entry(key).or_default();
                entry.loading = false;
                entry.fetched = Some(Instant::now());
                match result {
                    Ok(snapshot) => {
                        entry.snapshot = snapshot;
                        entry.error = None;
                    }
                    Err(error) => entry.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn usage_caption(&self, session: &SessionRecord) -> String {
        let Some(usage) = Key::session(session).and_then(|key| self.usage.get(&key)) else {
            return String::new();
        };
        usage
            .snapshot
            .windows
            .iter()
            .map(|quota| format!("{} {:.0}%", window_label(quota.minutes), 100. - quota.used))
            .collect::<Vec<_>>()
            .join(" · ")
    }

    pub(super) fn usage_panel(
        &self,
        session: &SessionRecord,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let key = Key::session(session)?;
        let usage = self.usage.get(&key);
        let refresh = key.clone();
        let name = self.account_label(key.provider.id(), key.account.as_deref());
        let loading = usage.is_some_and(|entry| entry.loading);
        let snapshot = usage.map(|entry| &entry.snapshot);
        let error = usage.and_then(|entry| entry.error.clone());
        let reset_count = snapshot.map_or(0, |snapshot| snapshot.reset_count);
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_2()
                .pb_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .child(div().flex_1().child(if key.provider == Provider::OpenCode {
                            "OpenCode Go usage".into()
                        } else {
                            format!("{name} usage")
                        }))
                        .child(
                            control("refresh-provider-usage")
                                .p_1()
                                .text_xs()
                                .child(if loading { "Refreshing…" } else { "Refresh" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.refresh_usage(refresh.clone(), true, cx)
                                })),
                        ),
                )
                .children(
                    snapshot
                        .into_iter()
                        .flat_map(|snapshot| &snapshot.windows)
                        .map(|quota| {
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .text_xs()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(div().flex_1().child(format!(
                                            "{} usage",
                                            window_label(quota.minutes)
                                        )))
                                        .child(format!("{:.0}% remaining", 100. - quota.used))
                                        .when_some(
                                            quota.reset.as_ref().and_then(reset_label),
                                            |row, reset| {
                                                row.child(
                                                    div().text_color(rgb(0xa1a1a1)).child(reset),
                                                )
                                            },
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(4.))
                                        .rounded_md()
                                        .bg(rgb(0x303030))
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui::relative(quota.used as f32 / 100.))
                                                .rounded_md()
                                                .bg(rgb(if quota.used >= 90. {
                                                    0xca8862
                                                } else {
                                                    0x6c8cae
                                                })),
                                        ),
                                )
                        }),
                )
                .when(reset_count > 0, |panel| {
                    panel.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .child(div().flex_1().child(format!(
                                "{reset_count} Codex reset credit{}",
                                if reset_count == 1 { "" } else { "s" }
                            )))
                            .when(!usage.is_some_and(|entry| entry.reset_pending), |row| {
                                row.child(
                                    control("use-codex-reset-credit")
                                        .p_1()
                                        .text_xs()
                                        .child("Use reset credit")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_usage_reset(key.clone(), window, cx)
                                        })),
                                )
                            }),
                    )
                })
                .when_some(error, |panel, error| {
                    panel.child(div().text_xs().text_color(rgb(0xa1a1a1)).child(error))
                }),
        )
    }

    fn confirm_usage_reset(&mut self, key: Key, window: &mut Window, cx: &mut Context<Self>) {
        let Some(usage) = self.usage.get(&key) else {
            return;
        };
        if key.provider != Provider::Codex || usage.snapshot.reset_count == 0 || usage.reset_pending
        {
            return;
        }
        let account = self.account_label(key.provider.id(), key.account.as_deref());
        let question = window.prompt(
            PromptLevel::Warning,
            "Use one Codex reset credit?",
            Some(&format!("The credit will be used for {account}.")),
            &["Cancel", "Use credit"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(question.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| view.reset_usage(key, cx));
            }
        })
        .detach();
    }

    fn reset_usage(&mut self, key: Key, cx: &mut Context<Self>) {
        let Some(usage) = self.usage.get_mut(&key) else {
            return;
        };
        if usage.reset_pending || usage.snapshot.reset_count == 0 {
            return;
        }
        usage.reset_pending = true;
        let mut params = json!({"idempotencyKey":uuid::Uuid::new_v4().to_string()});
        if let Some(credit) = &usage.snapshot.reset_credit {
            params["creditId"] = json!(credit);
        }
        let app = self.backend.clone();
        let request = key.clone();
        let executor = cx.background_executor().clone();
        let job = tauri::async_runtime::spawn(async move {
            codex(
                app,
                &request,
                "account/rateLimitResetCredit/consume",
                params,
            )
            .with_timeout(Duration::from_secs(16), &executor)
            .await
            .map_err(|_| {
                "The reset request timed out. Refresh usage to check the result.".to_owned()
            })?
        });
        cx.spawn(async move |view, cx| {
            let response = job
                .await
                .unwrap_or_else(|_| Err("The reset request stopped".into()));
            let _ = view.update(cx, |view, cx| {
                if let Some(usage) = view.usage.get_mut(&key) {
                    usage.reset_pending = false;
                }
                view.error = match response {
                    Ok(result) => match result["outcome"].as_str() {
                        Some("reset") => None,
                        Some("nothingToReset") => Some("Codex has no usage to reset".into()),
                        Some("noCredit" | "alreadyRedeemed") => {
                            Some("The Codex reset credit is no longer available".into())
                        }
                        _ => Some("Codex returned an unknown reset result".into()),
                    },
                    Err(error) => Some(error),
                };
                view.refresh_usage(key, true, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

async fn fetch(app: AppHandle, key: Key) -> Result<Snapshot, String> {
    let mut snapshot = match key.provider {
        Provider::Codex => {
            parse_codex(&codex(app, &key, "account/rateLimits/read", json!({})).await?)
        }
        Provider::Claude => {
            let result = rate_limits::fetch_claude_usage(app, key.account.clone()).await?;
            let body = usage_body(result.body, result.error, "Claude usage unavailable")?;
            let windows = [("five_hour", 300), ("seven_day", 10_080)]
                .into_iter()
                .filter_map(|(name, minutes)| {
                    parse_window(
                        &body[name],
                        minutes,
                        &["utilization", "usedPercent", "used_percentage"],
                    )
                })
                .collect();
            Snapshot {
                windows,
                ..Snapshot::default()
            }
        }
        Provider::OpenCode => {
            let result = rate_limits::fetch_opencode_go_usage().await?;
            let body = usage_body(result.body, result.error, "OpenCode Go usage unavailable")?;
            let usage = body.get("usage").unwrap_or(&body);
            let windows = [("rolling", 300), ("weekly", 10_080), ("monthly", 43_200)]
                .into_iter()
                .filter_map(|(name, minutes)| {
                    let value = &usage[name];
                    if !matches!(value["status"].as_str(), Some("ok" | "rate-limited")) {
                        return None;
                    }
                    parse_window(value, minutes, &["percent", "usedPercent"])
                })
                .collect();
            Snapshot {
                windows,
                ..Snapshot::default()
            }
        }
        Provider::Antigravity => {
            let (mut child, _control) = Child::new(app, key.provider);
            let cwd = crate::dirs_home().unwrap_or_else(|| "~".into());
            child.spawn(
                vec!["-p".into(), "/usage".into()],
                cwd,
                key.account.as_deref(),
            )?;
            parse_antigravity(&read_stdout(&child).await?, key.claude_gpt)
        }
        _ => return Err("Usage is unavailable for this provider".into()),
    };
    snapshot.windows.sort_by_key(|window| window.minutes);
    if snapshot.windows.is_empty() && snapshot.reset_count == 0 {
        return Err("The provider did not report usage windows".into());
    }
    Ok(snapshot)
}

async fn codex(app: AppHandle, key: &Key, method: &str, params: Value) -> Result<Value, String> {
    let (mut child, _control) = Child::new(app, Provider::Codex);
    let cwd = crate::dirs_home().unwrap_or_else(|| "~".into());
    child.spawn(vec!["app-server".into()], cwd, key.account.as_deref())?;
    child.write(json!({"id":1,"method":"initialize","params":{
        "clientInfo":{"name":"polycode","title":"PolyCode","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}
    }}))?;
    let init = json_line(&child, |frame| frame["id"] == 1).await?;
    if let Some(error) = init["error"]["message"].as_str() {
        return Err(error.to_owned());
    }
    child.write(json!({"method":"initialized"}))?;
    child.write(json!({"id":2,"method":method,"params":params}))?;
    let response = json_line(&child, |frame| frame["id"] == 2).await?;
    if let Some(error) = response["error"]["message"].as_str() {
        return Err(error.to_owned());
    }
    Ok(response["result"].clone())
}

fn usage_body(
    body: Option<String>,
    error: Option<String>,
    fallback: &str,
) -> Result<Value, String> {
    let body = body.ok_or_else(|| error.unwrap_or_else(|| fallback.to_owned()))?;
    serde_json::from_str(&body)
        .map_err(|_| format!("{fallback}. The provider response was invalid."))
}

fn more_than_one_space(line: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut remaining = line;
    while let Some(index) = remaining.find("  ") {
        let (field, tail) = remaining.split_at(index);
        if !field.trim().is_empty() {
            fields.push(field.trim());
        }
        remaining = tail.trim_start();
    }
    if !remaining.is_empty() {
        fields.push(remaining.trim());
    }
    fields
}

fn parse_antigravity(raw: &str, claude_gpt: bool) -> Snapshot {
    let clean = strip_color(raw);
    let mut groups = Vec::new();
    for line in clean.lines() {
        let fields: Vec<_> = if line.contains('\t') {
            line.split('\t')
                .map(str::trim)
                .filter(|field| !field.is_empty())
                .collect()
        } else {
            more_than_one_space(line.trim())
        };
        let [group, label, percent, rest @ ..] = fields.as_slice() else {
            continue;
        };
        let label = label.to_ascii_lowercase();
        let minutes = if ["five hour", "5h", "session"]
            .iter()
            .any(|word| label.contains(*word))
        {
            300
        } else if ["weekly", "7d", "seven day", "week"]
            .iter()
            .any(|word| label.contains(*word))
        {
            10_080
        } else if label.contains("monthly") || label == "30d" {
            43_200
        } else {
            continue;
        };
        let Ok(remaining) = percent.trim_end_matches('%').trim().parse::<f64>() else {
            continue;
        };
        if remaining.is_finite() {
            groups.push((
                *group,
                Quota {
                    minutes,
                    used: (100. - remaining).clamp(0., 100.),
                    reset: rest.first().map(|field| json!(field)),
                },
            ));
        }
    }
    let matches_family = |group: &str| {
        let group = group.to_ascii_lowercase();
        if claude_gpt {
            group.contains("claude") || group.contains("gpt")
        } else {
            group.contains("gemini")
        }
    };
    let group = groups
        .iter()
        .find(|(group, _)| matches_family(group))
        .or_else(|| groups.first())
        .map(|(group, _)| *group);
    let mut windows = Vec::<Quota>::new();
    for (name, window) in groups {
        if Some(name) == group && !windows.iter().any(|other| other.minutes == window.minutes) {
            windows.push(window);
        }
    }
    Snapshot {
        windows,
        ..Snapshot::default()
    }
}

fn parse_codex(raw: &Value) -> Snapshot {
    let limits = raw.get("rateLimits").unwrap_or(raw);
    let mut windows = Vec::<Quota>::new();
    for (key, fallback) in [("primary", 300), ("secondary", 10_080), ("monthly", 43_200)] {
        let value = &limits[key];
        let minutes = number(value, &["windowDurationMins", "window_duration_mins"])
            .filter(|value| *value >= 1. && *value < u32::MAX as f64)
            .map(|value| value.round() as u32)
            .map_or(fallback, |minutes| match minutes {
                299..=301 => 300,
                10079..=10081 => 10_080,
                _ => minutes,
            });
        if let Some(quota) = parse_window(
            value,
            minutes,
            &["usedPercent", "used_percent", "used_percentage"],
        ) {
            if !windows.iter().any(|other| other.minutes == quota.minutes) {
                windows.push(quota);
            }
        }
    }
    let credits = raw
        .get("rateLimitResetCredits")
        .or_else(|| raw.get("rate_limit_reset_credits"))
        .unwrap_or(&Value::Null);
    let reset_count = number(credits, &["availableCount", "available_count"])
        .unwrap_or(0.)
        .max(0.) as u64;
    let reset_credit = credits["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|credit| credit["status"] == "available" && credit["resetType"] == "codexRateLimits")
        .and_then(|credit| credit["id"].as_str().map(str::to_owned));
    Snapshot {
        windows,
        reset_count,
        reset_credit,
    }
}

fn parse_window(raw: &Value, minutes: u32, keys: &[&str]) -> Option<Quota> {
    Some(Quota {
        minutes,
        used: number(raw, keys)?.clamp(0., 100.),
        reset: raw
            .get("resetsAt")
            .or_else(|| raw.get("resets_at"))
            .filter(|value| !value.is_null())
            .cloned(),
    })
}

fn number(raw: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| {
            raw[*key]
                .as_f64()
                .or_else(|| raw[*key].as_str()?.parse().ok())
        })
        .filter(|number| number.is_finite())
}

fn window_label(minutes: u32) -> String {
    match minutes {
        43_200 => "Monthly".into(),
        10_080 => "Weekly".into(),
        minutes if minutes % 1440 == 0 => format!("{}d", minutes / 1440),
        minutes if minutes % 60 == 0 => format!("{}h", minutes / 60),
        minutes => format!("{minutes}m"),
    }
}

fn reset_label(value: &Value) -> Option<String> {
    if let Some(epoch) = value.as_u64().or_else(|| value.as_str()?.parse().ok()) {
        if epoch == 0 {
            return None;
        }
        let seconds = if epoch >= 10_000_000_000 {
            epoch / 1000
        } else {
            epoch
        };
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
        let remaining = seconds.saturating_sub(now) / 60;
        return Some(if remaining == 0 {
            "Resets now".into()
        } else if remaining < 60 {
            format!("Resets in {remaining}m")
        } else if remaining < 1440 {
            format!("Resets in {}h {}m", remaining / 60, remaining % 60)
        } else {
            format!("Resets in {}d {}h", remaining / 1440, (remaining / 60) % 24)
        });
    }
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && *text != "-")
        .map(|text| format!("Resets {}", text.chars().take(44).collect::<String>()))
}
