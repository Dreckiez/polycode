use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tauri::{AppHandle, Manager};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Preferences {
    pub(super) labels: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) accounts: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) preferred_provider: Option<String>,
    pub(super) general: General,
    pub(super) appearance: super::theme::Appearance,
    pub(super) disabled_skills: Vec<String>,
    pub(super) default_models: BTreeMap<String, super::models::Choice>,
    pub(super) favorite_models: Vec<String>,
    pub(super) recent_models: Vec<super::models::Recent>,
    pub(super) project_appearance: Option<BTreeMap<String, super::project_appearance::Appearance>>,
    pub(super) project_identity_imported: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct General {
    pub(super) chat_bubbles: bool,
    pub(super) anchor_prompt: bool,
    pub(super) notes_enabled: bool,
    pub(super) live_agents: bool,
    pub(super) queue_follow_ups: bool,
    pub(super) sounds: bool,
    pub(super) notifications: bool,
    pub(super) unified_diff: bool,
    pub(super) changes_as_tree: bool,
    pub(super) sidebar_order: Vec<super::navigation::Sidebar>,
    pub(super) session_filters: super::session_filters::Filters,
}

impl Default for General {
    fn default() -> Self {
        Self {
            chat_bubbles: false,
            anchor_prompt: true,
            notes_enabled: true,
            live_agents: true,
            queue_follow_ups: false,
            sounds: true,
            notifications: false,
            unified_diff: false,
            changes_as_tree: false,
            sidebar_order: super::navigation::Sidebar::DEFAULT_ORDER.to_vec(),
            session_filters: super::session_filters::Filters::default(),
        }
    }
}

impl Preferences {
    pub(super) fn account(&self, project: &str, provider: &str) -> Option<String> {
        self.accounts
            .get(&project_key(project))?
            .get(provider)
            .cloned()
    }

    pub(super) fn select(&mut self, project: &str, provider: &str, id: &str) {
        self.accounts
            .entry(project_key(project))
            .or_default()
            .insert(provider.into(), id.into());
    }

    pub(super) fn remove(&mut self, provider: &str, id: &str) {
        if let Some(labels) = self.labels.get_mut(provider) {
            labels.remove(id);
        }
        self.accounts.retain(|_, selected| {
            if selected
                .get(provider)
                .is_some_and(|selected| selected == id)
            {
                selected.remove(provider);
            }
            !selected.is_empty()
        });
    }

    pub(super) fn label(&self, provider: &str, id: &str) -> String {
        self.labels
            .get(provider)
            .and_then(|labels| labels.get(id))
            .cloned()
            .unwrap_or_else(|| {
                if id == "default" {
                    "Default account".into()
                } else {
                    format!(
                        "Profile {}",
                        id.trim_start_matches("account-")
                            .chars()
                            .take(8)
                            .collect::<String>()
                    )
                }
            })
    }

    pub(super) fn rename(&mut self, provider: &str, id: &str, label: String) {
        self.labels
            .entry(provider.into())
            .or_default()
            .insert(id.into(), label);
    }
}

pub(super) fn project_key(project: &str) -> String {
    let project = project.trim();
    if project.is_empty() {
        return "~".into();
    }
    project
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn path(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|path| path.join(name))
        .map_err(|error| error.to_string())
}

pub(super) fn load(app: &AppHandle) -> Result<(Preferences, bool), String> {
    if let Some(mut settings) = load_file::<Preferences>(app, "gpui-preferences.json")? {
        let mut imported = false;
        if settings.project_appearance.is_none() || !settings.project_identity_imported {
            if let Ok(legacy) = super::legacy_preferences::load(app) {
                let legacy = legacy
                    .and_then(|legacy| legacy.project_appearance)
                    .unwrap_or_default();
                if let Some(projects) = &mut settings.project_appearance {
                    for (key, appearance) in legacy {
                        projects.entry(key).or_default().import_identity(appearance);
                    }
                } else {
                    settings.project_appearance = Some(legacy);
                }
                settings.project_identity_imported = true;
                imported = true;
            }
        }
        return Ok((settings, imported));
    }
    let legacy = super::legacy_preferences::load(app)?;
    let imported = legacy.is_some();
    Ok((legacy.unwrap_or_default(), imported))
}

pub(super) fn load_file<T: DeserializeOwned>(
    app: &AppHandle,
    name: &str,
) -> Result<Option<T>, String> {
    match std::fs::read(path(app, name)?) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn save(
    app: &AppHandle,
    settings: Preferences,
    requested: Arc<AtomicU64>,
    revision: u64,
) -> Result<(), String> {
    save_file(app, "gpui-preferences.json", &settings, requested, revision)
}

pub(super) fn save_file<T: Serialize>(
    app: &AppHandle,
    name: &str,
    settings: &T,
    requested: Arc<AtomicU64>,
    revision: u64,
) -> Result<(), String> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _write = WRITE
        .lock()
        .map_err(|_| "Settings storage is unavailable")?;
    if requested.load(Ordering::Acquire) != revision {
        return Ok(());
    }
    let path = path(app, name)?;
    let directory = path.parent().ok_or("Settings directory is missing")?;
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let content = serde_json::to_string_pretty(&settings).map_err(|error| error.to_string())?;
    tauri::async_runtime::block_on(crate::fs::write_text_file(
        crate::fs::path_to_js(&path),
        content,
    ))
}
