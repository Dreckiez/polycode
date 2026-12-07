use std::{collections::HashSet, fs::File, io::Read, time::Duration};

use gpui::{BackgroundExecutor, FutureExt};
use serde_json::json;
use tauri::AppHandle;

use super::{
    mentions::quoted,
    models::json_line,
    provider::{Child, Provider},
};

const MAX_SKILL_BYTES: u64 = 256 * 1024;

pub(super) async fn commands(
    app: AppHandle,
    cwd: String,
    provider: Provider,
    disabled: Vec<String>,
    executor: BackgroundExecutor,
) -> Vec<(String, String)> {
    let mut commands = vec![("plan".into(), "Draft an implementation plan".into())];
    if provider.supports_compaction() {
        commands.push((
            "compact".into(),
            "Compact this conversation's context".into(),
        ));
    }
    if matches!(provider, Provider::Pi | Provider::Omp) {
        if let Ok(Ok(native)) = native_commands(app, cwd.clone(), provider, &disabled)
            .with_timeout(Duration::from_secs(30), &executor)
            .await
        {
            commands.extend(native);
            return commands;
        }
    }
    let skills = tauri::async_runtime::spawn_blocking(move || {
        crate::skills::list_skills(cwd, Some(disabled))
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default();
    commands.extend(
        skills
            .into_iter()
            .filter(|skill| !builtin(&skill.name))
            .map(|skill| {
                let name = match provider {
                    Provider::Pi | Provider::Omp => format!("skill:{}", skill.name),
                    _ => skill.name,
                };
                (name, skill.description)
            }),
    );
    commands
}

async fn native_commands(
    app: AppHandle,
    cwd: String,
    provider: Provider,
    disabled: &[String],
) -> Result<Vec<(String, String)>, String> {
    let command = if provider == Provider::Omp {
        "get_available_commands"
    } else {
        "get_commands"
    };
    let (mut child, _control) = Child::new(app, provider);
    child.spawn(
        ["--mode", "rpc", "--no-session"]
            .map(str::to_owned)
            .to_vec(),
        cwd,
        None,
    )?;
    child.write(json!({"id":"skills","type":command}))?;
    let reply = json_line(&child, |frame| {
        frame["type"] == "response" && (frame["id"] == "skills" || frame["command"] == command)
    })
    .await?;
    let rows = reply["data"]["commands"]
        .as_array()
        .filter(|_| reply["success"] == true)
        .ok_or_else(|| "The CLI could not list commands".to_owned())?;
    let mut seen = HashSet::new();
    Ok(rows
        .iter()
        .filter_map(|row| {
            let name = row["name"].as_str()?;
            if name.is_empty()
                || builtin(name)
                || name
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '\\'))
                || provider == Provider::Pi
                    && (row["source"] != "skill" || !name.starts_with("skill:"))
                || row["path"]
                    .as_str()
                    .or_else(|| row["sourcePath"].as_str())
                    .is_some_and(|path| disabled.iter().any(|item| item == path))
                || !seen.insert(name)
            {
                return None;
            }
            Some((
                name.into(),
                row["description"].as_str().unwrap_or_default().into(),
            ))
        })
        .collect())
}

pub(super) async fn expand(cwd: &str, provider: Provider, disabled: &[String], text: &mut String) {
    if matches!(provider, Provider::Pi | Provider::Omp) {
        return;
    }
    let mut seen = HashSet::new();
    let names: Vec<_> = text
        .match_indices('/')
        .filter_map(|(at, _)| {
            if text[..at]
                .chars()
                .next_back()
                .is_some_and(|ch| !ch.is_whitespace())
                || quoted(text, at)
            {
                return None;
            }
            let suffix = &text[at + 1..];
            let end = suffix.find(char::is_whitespace).unwrap_or(suffix.len());
            let name = &suffix[..end];
            (!builtin(name) && valid_name(name) && seen.insert(name)).then(|| name.to_owned())
        })
        .take(8)
        .collect();
    if names.is_empty() {
        return;
    }
    let cwd = cwd.to_owned();
    let disabled = disabled.to_vec();
    let job = tauri::async_runtime::spawn_blocking(move || {
        let catalog = crate::skills::list_skills(cwd, Some(disabled)).unwrap_or_default();
        names
            .into_iter()
            .filter_map(|name| {
                let skill = catalog.iter().find(|skill| skill.name == name)?;
                let mut file = File::open(&skill.path).ok()?.take(MAX_SKILL_BYTES + 1);
                let mut body = String::new();
                file.read_to_string(&mut body).ok()?;
                (body.len() as u64 <= MAX_SKILL_BYTES && !body.trim().is_empty())
                    .then(|| format!("## /{name}\n\n{}", body.trim()))
            })
            .collect::<Vec<_>>()
    });
    if let Ok(bodies) = job.await {
        if !bodies.is_empty() {
            *text = format!("The user invoked these skills. Apply them to the request below.\n\n{}\n\n---\n\n{text}", bodies.join("\n\n"));
        }
    }
}

fn builtin(name: &str) -> bool {
    matches!(name, "plan" | "compact")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}
