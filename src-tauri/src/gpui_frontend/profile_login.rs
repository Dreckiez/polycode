use async_channel::Receiver;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use super::provider::{Child, Message, Provider, Turn};
use crate::harness;

pub(super) fn start(
    app: AppHandle,
    provider: Provider,
    account: String,
    newly_added: bool,
) -> (Turn, Receiver<Result<(), String>>) {
    let (child, turn) = Child::new(app.clone(), provider);
    let (sender, result) = async_channel::bounded(1);
    tauri::async_runtime::spawn(async move {
        let result = login(child, &app, provider, &account).await;
        if result.is_err() && newly_added {
            let _ = harness::provider_account_remove(
                app.clone(),
                app.state(),
                provider.id().into(),
                account,
            );
        }
        let _ = sender.send(result).await;
    });
    (turn, result)
}

async fn login(
    mut child: Child,
    app: &AppHandle,
    provider: Provider,
    account: &str,
) -> Result<(), String> {
    let cwd = crate::dirs_home().unwrap_or_else(|| "~".into());
    let args: &[&str] = match provider {
        Provider::Codex => &["login"],
        Provider::Claude => &["auth", "login"],
        Provider::Antigravity => &["acp", "--stdio"],
        _ => return Err("This provider uses its own CLI sign-in".into()),
    };
    child.spawn(
        args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd,
        Some(account),
    )?;
    if provider == Provider::Antigravity {
        child.write(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}))?;
    }
    while let Ok(event) = child.read().await {
        match event {
            Message::Stop => return Err("Sign-in was cancelled".into()),
            Message::Ended(code) => {
                if code == Some(0) && provider != Provider::Antigravity {
                    return Ok(());
                }
                return Err(match code {
                    Some(code) => format!("The provider's sign-in process exited with code {code}"),
                    None => "The provider's sign-in process closed unexpectedly".into(),
                });
            }
            Message::Stdout(line) if provider == Provider::Antigravity => {
                let Ok(response) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = response["id"].as_u64().filter(|id| matches!(id, 1 | 2)) else {
                    continue;
                };
                if !response["error"].is_null() {
                    return Err("Antigravity could not complete browser sign-in".into());
                }
                if id == 1 {
                    child.write(json!({"jsonrpc":"2.0","id":2,"method":"authenticate","params":{"methodId":"oauth-personal"}}))?;
                } else {
                    if account != "default"
                        && !harness::antigravity_account_signed_in(app.clone(), account.to_owned())?
                    {
                        return Err("Antigravity did not save a sign-in for this profile".into());
                    }
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    Err("The provider disconnected during sign-in".into())
}
