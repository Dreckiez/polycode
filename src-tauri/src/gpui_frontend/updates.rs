use gpui::Context;
use semver::Version;

use super::Workspace;
use crate::harness::{self, CursorBinary};
use crate::harness_updates::{harness_latest_version, harness_update_check_claim};

type Resolver = fn() -> Result<CursorBinary, String>;

const PROVIDERS: [(&str, &str, Resolver); 5] = [
    (
        "antigravity",
        "Antigravity",
        harness::harness_resolve_antigravity,
    ),
    ("claude", "Claude Code", harness::harness_resolve_claude),
    ("codex", "Codex", harness::harness_resolve_codex),
    ("opencode", "OpenCode", harness::harness_resolve_opencode),
    ("pi", "Pi", harness::harness_resolve_pi),
];

pub(super) fn check(cx: &mut Context<Workspace>) {
    if !harness_update_check_claim() {
        return;
    }
    for (provider, name, resolve) in PROVIDERS {
        let task = tauri::async_runtime::spawn(async move {
            let path = tauri::async_runtime::spawn_blocking(resolve)
                .await
                .ok()?
                .ok()?
                .path;
            let output = harness::harness_exec(path, vec!["--version".into()], None)
                .await
                .ok()?;
            let installed = version(&output)?;
            let latest = version(&harness_latest_version(provider.into()).await.ok()?)?;
            (installed.cmp_precedence(&latest).is_lt())
                .then(|| format!("{name} update available ({installed} → {latest})"))
        });
        cx.spawn(async move |workspace, cx| {
            if let Ok(Some(update)) = task.await {
                let _ = workspace.update(cx, |workspace, cx| {
                    workspace.updates.push(update);
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

fn version(text: &str) -> Option<Version> {
    text.split_whitespace().find_map(|word| {
        let word = word.trim_matches(['(', ')', ',', ':']);
        Version::parse(word.trim_start_matches('v')).ok()
    })
}
