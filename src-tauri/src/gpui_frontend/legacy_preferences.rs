use std::{collections::BTreeMap, fs, io, path::Path, time::SystemTime};

use rusty_leveldb::{in_memory, DB};
use serde_json::Value;
use tauri::{AppHandle, Manager};

use super::{
    models::Choice,
    preferences::Preferences,
    provider::Provider,
    theme::{self, Scheme},
};

const KEYS: &[&str] = &[
    "polycode.providerAccounts.v1",
    "polycode.providerAccountSelections.v1",
    "polycode.favoriteModels",
    "polycode.defaultModels",
    "polycode.recentModels",
    "polycode.lastModel",
    "polycode.lastModelSettings",
    "polycode.disabledSkillPaths",
    "polycode.transcriptLayout",
    "polycode.transcriptAnchor",
    "polycode.notesEnabled",
    "polycode.liveAgentsEnabled",
    "polycode.followUpBehavior",
    "polycode.sounds",
    "polycode.notifications",
    "polycode.diffViewer",
    "polycode.changesView",
    "polycode.sidebarTabOrder",
    "polycode.sessionSidebarFilters",
    "polycode.sessionsShowArchived",
    "polycode.themePreset",
    "polycode.colorScheme",
    "polycode.uiScale",
    "polycode.sidebarOpacity",
    "polycode.chatBackgroundPath",
    "polycode.chatBackgroundOpacity",
    "polycode.chatBackgroundScope",
    "polycode:tab-group:logos",
    "polycode:tab-group:labels",
    "polycode:tab-group:colors",
    "polycode:tab-group:custom-colors",
    "polycode:project-chat-backgrounds",
];

type Items = BTreeMap<&'static str, String>;
type Files = BTreeMap<String, (u64, SystemTime)>;

pub(super) fn load(app: &AppHandle) -> Result<Option<Preferences>, String> {
    let root = app
        .path()
        .app_local_data_dir()
        .map_err(|error| error.to_string())?;
    let configured_origin = app
        .config()
        .build
        .dev_url
        .as_ref()
        .map(|url| url.origin().ascii_serialization());
    let origins = if tauri::is_dev() {
        [
            configured_origin.as_deref(),
            Some("http://tauri.localhost"),
            Some("https://tauri.localhost"),
        ]
    } else {
        [
            Some("http://tauri.localhost"),
            Some("https://tauri.localhost"),
            configured_origin.as_deref(),
        ]
    };
    for profile in [root.join("EBWebView").join("Default"), root.join("Default")] {
        let directory = profile.join("Local Storage").join("leveldb");
        if !directory
            .join("CURRENT")
            .try_exists()
            .map_err(|error| error.to_string())?
        {
            continue;
        }
        let items = read_leveldb(&directory, origins.into_iter().flatten())
            .map_err(|error| format!("Could not import WebView preferences. {error}"))?;
        if !items.is_empty() {
            return Ok(Some(convert(&items)));
        }
    }
    Ok(None)
}

fn read_leveldb<'a>(
    directory: &Path,
    origins: impl Iterator<Item = &'a str>,
) -> Result<Items, String> {
    // Opening a LevelDB can replay its log and compact files. Use a private memory
    // snapshot so the old app's profile stays readable even after a failed import.
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    let files = storage_files(directory).map_err(|error| error.to_string())?;
    let mut remaining = MAX_BYTES;
    let snapshot_dir = Path::new("polycode-local-storage");
    let mut options = in_memory();
    options.create_if_missing = false;
    options.paranoid_checks = true;
    for (name, (length, _)) in &files {
        let legacy_table = name.strip_suffix(".sst").map(|stem| format!("{stem}.ldb"));
        if legacy_table
            .as_ref()
            .is_some_and(|table| files.contains_key(table))
        {
            continue;
        }
        remaining = remaining
            .checked_sub(*length)
            .ok_or("The WebView preferences database is larger than 64 MiB")?;
        let source = fs::File::open(directory.join(name)).map_err(|error| error.to_string())?;
        let mut source = io::Read::take(source, *length);
        let mut destination = options
            .env
            .open_writable_file(&snapshot_dir.join(legacy_table.as_deref().unwrap_or(name)))
            .map_err(|error| error.to_string())?;
        let copied = io::copy(&mut source, &mut destination).map_err(|error| error.to_string())?;
        if copied != *length {
            return Err("WebView preferences changed while being read".into());
        }
    }
    if files != storage_files(directory).map_err(|error| error.to_string())? {
        return Err("WebView preferences changed while being read".into());
    }
    let mut db = DB::open(snapshot_dir, options).map_err(|error| error.to_string())?;
    let snapshot = db.get_snapshot();
    for origin in origins {
        let mut items = Items::new();
        for &name in KEYS {
            let mut key = format!("_{origin}\0").into_bytes();
            key.push(1);
            key.extend_from_slice(name.as_bytes());
            let mut value = db
                .get_at(&snapshot, &key)
                .map_err(|error| error.to_string())?;
            if value.is_none() {
                key.truncate(origin.len() + 2);
                key.push(0);
                key.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
                value = db
                    .get_at(&snapshot, &key)
                    .map_err(|error| error.to_string())?;
            }
            if let Some(text) = value.as_deref().and_then(decode_string) {
                items.insert(name, text);
            }
        }
        if !items.is_empty() {
            return Ok(items);
        }
    }
    Ok(Items::new())
}

fn storage_files(directory: &Path) -> io::Result<Files> {
    let mut files = Files::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let numbered =
            |name: &str| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit());
        let database_file = name == "CURRENT"
            || name.strip_prefix("MANIFEST-").is_some_and(numbered)
            || name.rsplit_once('.').is_some_and(|(number, suffix)| {
                numbered(number) && matches!(suffix, "log" | "ldb" | "sst")
            });
        if database_file && entry.file_type()?.is_file() {
            let metadata = entry.metadata()?;
            files.insert(name, (metadata.len(), metadata.modified()?));
        }
    }
    Ok(files)
}

fn decode_string(bytes: &[u8]) -> Option<String> {
    let (encoding, payload) = bytes.split_first()?;
    match encoding {
        0 if payload.len() % 2 == 0 => {
            let units: Vec<_> = payload
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16(&units).ok()
        }
        1 => Some(payload.iter().copied().map(char::from).collect()),
        _ => None,
    }
}

fn convert(items: &Items) -> Preferences {
    let mut result = Preferences::default();
    let text = |key| items.get(key).map(String::as_str);
    let json = |key| text(key).and_then(|value| serde_json::from_str::<Value>(value).ok());
    let percent = |key| {
        text(key)
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| value.is_finite())
            .map(|value| (100. * value).round())
    };

    result.general.chat_bubbles =
        matches!(text("polycode.transcriptLayout"), Some("chat" | "bubbles"));
    result.general.anchor_prompt = text("polycode.transcriptAnchor") != Some("0");
    result.general.notes_enabled = text("polycode.notesEnabled") != Some("0");
    result.general.live_agents = text("polycode.liveAgentsEnabled") != Some("0");
    result.general.queue_follow_ups = text("polycode.followUpBehavior") == Some("queue");
    if let Some(sounds) = text("polycode.sounds") {
        result.general.sounds = matches!(sounds, "1" | "true");
    }
    result.general.notifications = matches!(text("polycode.notifications"), Some("1" | "true"));
    result.general.unified_diff = text("polycode.diffViewer") == Some("unified");
    result.general.changes_as_tree = text("polycode.changesView") == Some("tree");
    result.general.session_filters = json("polycode.sessionSidebarFilters")
        .and_then(|filters| serde_json::from_value(filters).ok())
        .unwrap_or_else(|| {
            super::session_filters::Filters::legacy(
                text("polycode.sessionsShowArchived") == Some("1"),
            )
        });
    if let Some(order) =
        json("polycode.sidebarTabOrder").and_then(|value| value.as_array().cloned())
    {
        let order: Vec<_> = order
            .into_iter()
            .filter_map(|entry| serde_json::from_value(entry).ok())
            .collect();
        result.general.sidebar_order = super::navigation::Sidebar::normalized_order(&order);
    }
    let appearance = &mut result.appearance;
    if let Some(id) = text("polycode.themePreset")
        .filter(|id| theme::presets().iter().any(|preset| preset.id == *id))
    {
        appearance.preset = id.to_owned();
    }
    appearance.scheme = match text("polycode.colorScheme") {
        Some("dark") => Scheme::Dark,
        Some("light") => Scheme::Light,
        Some("system") => Scheme::System,
        _ => Scheme::Preset,
    };
    if let Some(scale) = percent("polycode.uiScale") {
        appearance.scale = scale.clamp(75., 150.) as u16;
    }
    if let Some(opacity) = percent("polycode.sidebarOpacity") {
        appearance.sidebar_opacity = opacity.clamp(15., 100.) as u8;
    }
    if let Some(path) = text("polycode.chatBackgroundPath").filter(|path| !path.trim().is_empty()) {
        appearance.background = Some(path.trim().to_owned());
        appearance.whole_window = text("polycode.chatBackgroundScope") != Some("empty");
    }
    if let Some(opacity) = percent("polycode.chatBackgroundOpacity") {
        appearance.background_opacity = opacity.clamp(5., 100.) as u8;
    }
    let mut projects = super::project_appearance::import_legacy(
        json("polycode:tab-group:logos").as_ref(),
        json("polycode:project-chat-backgrounds").as_ref(),
        appearance,
    );
    super::project_appearance::import_labels_and_colors(
        &mut projects,
        json("polycode:tab-group:labels").as_ref(),
        json("polycode:tab-group:colors").as_ref(),
        json("polycode:tab-group:custom-colors").as_ref(),
    );
    result.project_appearance = Some(projects);
    result.project_identity_imported = true;
    if let Some(profiles) = json("polycode.providerAccounts.v1") {
        for (provider, accounts) in profiles.as_object().into_iter().flatten() {
            if !Provider::parse(provider).is_some_and(Provider::has_profiles) {
                continue;
            }
            for account in accounts.as_array().into_iter().flatten() {
                let (Some(id), Some(label)) = (account["id"].as_str(), account["label"].as_str())
                else {
                    continue;
                };
                let label: String = label
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(48)
                    .collect();
                if valid_account(id) && !label.is_empty() {
                    result.rename(provider, id, label);
                }
            }
        }
    }
    if let Some(projects) = json("polycode.providerAccountSelections.v1") {
        for (project, providers) in projects.as_object().into_iter().flatten() {
            for (provider, account) in providers.as_object().into_iter().flatten() {
                if !Provider::parse(provider).is_some_and(Provider::has_profiles) {
                    continue;
                }
                if let Some(id) = account.as_str().filter(|id| valid_account(id)) {
                    result.select(project, provider, id);
                }
            }
        }
    }
    let mut models = json("polycode.defaultModels")
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let Some(last) = json("polycode.lastModel") {
        if let Some(id) = last["harness"]
            .as_str()
            .filter(|id| Provider::parse(id).is_some())
        {
            result.preferred_provider = Some(id.to_owned());
            models
                .entry(id.to_owned())
                .or_insert_with(|| last["model"].clone());
        }
    }
    let settings = json("polycode.lastModelSettings")
        .as_ref()
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect::<BTreeMap<_, _>>();
    for (provider, id) in models {
        if let Some(id) = id
            .as_str()
            .filter(|id| !id.is_empty() && Provider::parse(&provider).is_some())
        {
            result.default_models.insert(
                provider,
                Choice {
                    id: id.to_owned(),
                    settings: settings.clone(),
                },
            );
        }
    }
    if let Some(models) = json("polycode.recentModels").and_then(|value| value.as_array().cloned())
    {
        for model in models {
            let (Some(harness), Some(id)) = (model["harness"].as_str(), model["model"].as_str())
            else {
                continue;
            };
            if id.is_empty()
                || Provider::parse(harness).is_none()
                || result
                    .recent_models
                    .iter()
                    .any(|recent| recent.harness == harness && recent.choice.id == id)
            {
                continue;
            }
            result.recent_models.push(super::models::Recent {
                harness: harness.to_owned(),
                choice: Choice {
                    id: id.to_owned(),
                    settings: settings.clone(),
                },
            });
            if result.recent_models.len() == super::models::RECENT_LIMIT {
                break;
            }
        }
    }
    for (key, field) in [
        ("polycode.favoriteModels", &mut result.favorite_models),
        ("polycode.disabledSkillPaths", &mut result.disabled_skills),
    ] {
        if let Some(values) = json(key).and_then(|value| value.as_array().cloned()) {
            field.extend(values.iter().filter_map(Value::as_str).map(str::to_owned));
        }
    }
    result
}

fn valid_account(id: &str) -> bool {
    (1..=80).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_legacy_preferences_and_preserves_non_ascii_labels() {
        let items = Items::from([
            (
                "polycode.providerAccounts.v1",
                r#"{"codex":[{"id":"account-work","label":"Büro 🧑"}]}"#.into(),
            ),
            (
                "polycode.providerAccountSelections.v1",
                r#"{"D:\\Repo\\Code":{"codex":"account-work"}}"#.into(),
            ),
            ("polycode.uiScale", "1.15".into()),
            ("polycode.followUpBehavior", "queue".into()),
        ]);
        let preferences = convert(&items);
        assert_eq!(preferences.label("codex", "account-work"), "Büro 🧑");
        assert_eq!(
            preferences.account("d:/repo/code", "codex").as_deref(),
            Some("account-work")
        );
        assert_eq!(preferences.appearance.scale, 115);
        assert!(preferences.general.queue_follow_ups);
        let utf16: Vec<_> = std::iter::once(0)
            .chain("Büro 🧑".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_string(&utf16).as_deref(), Some("Büro 🧑"));
        assert_eq!(decode_string(b"\x01B\xfcro").as_deref(), Some("Büro"));
    }
}
