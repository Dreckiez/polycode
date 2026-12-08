use std::{
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, Entity, PromptLevel, Task, Window};
use tauri::Manager;

use super::{
    control,
    input::Input,
    models::{Choice, Key as ModelKey},
    navigation::provider_name,
    preferences::{self, Preferences},
    profile_login,
    provider::{Provider, Turn},
    Workspace,
};
use crate::{
    harness,
    session_store::{self, SessionSummary},
    skills::DiscoveredSkill,
};

#[path = "settings_pages.rs"]
mod pages;

#[derive(Default)]
pub(super) struct Settings {
    section: Section,
    profiles: Option<Vec<ProviderEntry>>,
    installed: Vec<Provider>,
    archived: Vec<SessionSummary>,
    preferences: Preferences,
    revision: Arc<AtomicU64>,
    account_editor: Option<AccountEditor>,
    login: Option<PendingLogin>,
    login_timer: Option<Task<()>>,
    account_menu: Option<Provider>,
    skill_filter: Option<Entity<Input>>,
    skills: Option<Vec<DiscoveredSkill>>,
    skills_project: Option<String>,
    skills_busy: bool,
    default_model_picker: Option<(ModelKey, Entity<Input>)>,
    shortcut_filter: Option<Entity<Input>>,
}

struct AccountEditor {
    provider: Provider,
    id: Option<String>,
    name: Entity<Input>,
}

struct PendingLogin {
    id: String,
    turn: Turn,
    timed_out: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    General,
    Appearance,
    Keybindings,
    Accounts,
    Skills,
    Archived,
}

struct ProviderEntry {
    provider: Provider,
    profiles: Vec<String>,
}

impl Settings {
    pub(super) fn appearance(&self) -> &super::theme::Appearance {
        &self.preferences.appearance
    }

    pub(super) fn project_appearance(
        &self,
        key: &str,
    ) -> Option<&super::project_appearance::Appearance> {
        self.preferences.project_appearance.as_ref()?.get(key)
    }

    pub(super) fn general(&self) -> &preferences::General {
        &self.preferences.general
    }

    pub(super) fn default_model(&self, provider: &str) -> Choice {
        self.preferences
            .default_models
            .get(provider)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn favorite_models(&self) -> &[String] {
        &self.preferences.favorite_models
    }
    pub(super) fn disabled_skills(&self) -> &[String] {
        &self.preferences.disabled_skills
    }
    pub(super) fn recent_models(&self) -> &[super::models::Recent] {
        &self.preferences.recent_models
    }
    pub(super) fn preferred_provider(&self) -> Provider {
        self.preferences
            .preferred_provider
            .as_deref()
            .and_then(Provider::parse)
            .or_else(|| {
                self.available()
                    .find(|provider| *provider == Provider::Codex)
            })
            .or_else(|| self.available().next())
            .unwrap_or(Provider::Codex)
    }

    pub(super) fn available(&self) -> impl Iterator<Item = Provider> + '_ {
        self.installed.iter().copied()
    }

    pub(super) fn account(&self, project: &str, provider: &'static str) -> Option<String> {
        let id = self.preferences.account(project, provider)?;
        if let Some(profiles) = &self.profiles {
            if !profiles
                .iter()
                .any(|entry| entry.provider.id() == provider && entry.profiles.contains(&id))
            {
                return None;
            }
        }
        Some(id)
    }
}

impl Workspace {
    pub(super) fn toggle_favorite_model(&mut self, model: &str, cx: &mut Context<Self>) {
        let favorites = &mut self.settings.preferences.favorite_models;
        if let Some(index) = favorites.iter().position(|saved| saved == model) {
            favorites.remove(index);
        } else {
            favorites.push(model.to_owned());
        }
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.nav.close_overlays();
        self.settings.account_menu = None;
        self.settings_open = true;
        match self.settings.section {
            Section::Skills => self.load_skills(cx),
            Section::Accounts => self.load_accounts(cx),
            Section::Archived => self.load_archived(cx),
            Section::Keybindings => self.ensure_shortcut_filter(cx),
            _ => {}
        }
        cx.notify();
    }

    pub(super) fn open_account_settings(&mut self, cx: &mut Context<Self>) {
        self.settings.section = Section::Accounts;
        self.open_settings(cx);
    }

    pub(super) fn load_preferences(&mut self, cx: &mut Context<Self>) {
        self.request(
            |app| preferences::load(&app),
            |this, (preferences, imported), cx| {
                if this.settings.revision.load(Ordering::Acquire) == 0 {
                    this.settings.preferences = preferences;
                    if imported {
                        this.save_preferences(cx);
                    }
                }
                this.check_release_update(cx);
            },
            cx,
        );
    }

    fn save_preferences(&mut self, cx: &mut Context<Self>) {
        let requested = self.settings.revision.clone();
        let revision = requested.fetch_add(1, Ordering::AcqRel) + 1;
        let data = self.settings.preferences.clone();
        self.request(
            move |app| preferences::save(&app, data, requested, revision),
            |_, (), _| {},
            cx,
        );
    }

    pub(super) fn update_session_filters(
        &mut self,
        update: impl FnOnce(&mut super::session_filters::Filters),
        cx: &mut Context<Self>,
    ) {
        update(&mut self.settings.preferences.general.session_filters);
        self.reset_session_page();
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn update_project_appearance(
        &mut self,
        key: &str,
        change: impl FnOnce(&mut super::project_appearance::Appearance),
        cx: &mut Context<Self>,
    ) {
        let item = self
            .settings
            .preferences
            .project_appearance
            .get_or_insert_with(Default::default)
            .entry(key.to_owned())
            .or_default();
        change(item);
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn forget_project_appearance(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(projects) = self.settings.preferences.project_appearance.as_mut() {
            if projects.remove(key).is_some() {
                self.save_preferences(cx);
            }
        }
    }

    pub(super) fn remember_model(&mut self, harness: &str, choice: Choice, cx: &mut Context<Self>) {
        if choice.id.is_empty() {
            return;
        }
        let recent = super::models::Recent {
            harness: harness.to_owned(),
            choice,
        };
        let models = &mut self.settings.preferences.recent_models;
        if models.first() == Some(&recent) {
            return;
        }
        models.retain(|model| model.harness != harness || model.choice.id != recent.choice.id);
        models.insert(0, recent);
        models.truncate(super::models::RECENT_LIMIT);
        self.save_preferences(cx);
    }

    pub(super) fn toggle_changes_view(&mut self, cx: &mut Context<Self>) {
        self.settings.preferences.general.changes_as_tree =
            !self.settings.general().changes_as_tree;
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn reorder_sidebar(
        &mut self,
        source: super::navigation::Sidebar,
        target: super::navigation::Sidebar,
        cx: &mut Context<Self>,
    ) {
        if source == target {
            return;
        }
        let mut order =
            super::navigation::Sidebar::normalized_order(&self.settings.general().sidebar_order);
        let Some(from) = order.iter().position(|tab| *tab == source) else {
            return;
        };
        let Some(to) = order.iter().position(|tab| *tab == target) else {
            return;
        };
        order.remove(from);
        order.insert(to, source);
        self.switch_sidebar(order[0], cx);
        self.settings.preferences.general.sidebar_order = order;
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn prefer_provider(&mut self, provider: Provider, cx: &mut Context<Self>) {
        self.settings.preferences.preferred_provider = Some(provider.id().into());
        self.save_preferences(cx);
    }

    fn select_account(&mut self, provider: Provider, id: &str, cx: &mut Context<Self>) {
        self.settings
            .preferences
            .select(&self.project, provider.id(), id);
        self.settings.account_menu = None;
        self.save_preferences(cx);
        cx.notify();
    }

    fn edit_account(
        &mut self,
        provider: Provider,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.login.is_some() {
            return;
        }
        let label = id
            .as_deref()
            .map(|id| self.settings.preferences.label(provider.id(), id))
            .unwrap_or_default();
        let input = cx.new(|cx| Input::new(label, cx));
        input.read(cx).focus_handle().focus(window, cx);
        self.settings.account_editor = Some(AccountEditor {
            provider,
            id,
            name: input,
        });
        cx.notify();
    }

    fn submit_account(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.settings.account_editor.as_ref() else {
            return;
        };
        let label = editor
            .name
            .read(cx)
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(48)
            .collect::<String>();
        if label.is_empty() {
            return;
        }
        let provider = editor.provider;
        if let Some(id) = editor.id.clone() {
            self.settings.preferences.rename(provider.id(), &id, label);
            self.settings.account_editor = None;
            self.save_preferences(cx);
            cx.notify();
        } else {
            self.sign_in(
                provider,
                format!("account-{}", uuid::Uuid::new_v4()),
                Some(label),
                cx,
            );
        }
    }

    fn sign_in(
        &mut self,
        provider: Provider,
        account: String,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.settings.login.is_some() {
            return;
        }
        let operation = uuid::Uuid::new_v4().to_string();
        let (turn, completion) = profile_login::start(
            self.backend.clone(),
            provider,
            account.clone(),
            label.is_some(),
        );
        self.settings.login = Some(PendingLogin {
            id: operation.clone(),
            turn,
            timed_out: false,
        });
        self.error = None;
        let timeout = cx.background_executor().timer(Duration::from_secs(600));
        let timer_id = operation.clone();
        self.settings.login_timer = Some(cx.spawn(async move |workspace, cx| {
            timeout.await;
            let _ = workspace.update(cx, |workspace, cx| {
                if let Some(login) = workspace
                    .settings
                    .login
                    .as_mut()
                    .filter(|login| login.id == timer_id)
                {
                    login.timed_out = true;
                    login.turn.stop();
                    cx.notify();
                }
            });
        }));
        cx.spawn(async move |workspace, cx| {
            let result = completion
                .recv()
                .await
                .unwrap_or_else(|_| Err("Sign-in ended unexpectedly".into()));
            let _ = workspace.update(cx, |workspace, cx| {
                if !workspace
                    .settings
                    .login
                    .as_ref()
                    .is_some_and(|login| login.id == operation)
                {
                    return;
                }
                let timed_out = workspace
                    .settings
                    .login
                    .take()
                    .is_some_and(|login| login.timed_out);
                workspace.settings.login_timer = None;
                match result {
                    Ok(()) => {
                        if let Some(label) = label {
                            workspace
                                .settings
                                .preferences
                                .rename(provider.id(), &account, label);
                            workspace.settings.account_editor = None;
                            workspace.save_preferences(cx);
                        }
                        workspace.load_accounts(cx);
                    }
                    Err(error) => {
                        workspace.error = Some(if timed_out {
                            "Browser sign-in timed out".into()
                        } else {
                            error
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm_remove_account(
        &mut self,
        provider: Provider,
        account: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if account == "default" || self.settings.login.is_some() {
            return;
        }
        let label = self.settings.preferences.label(provider.id(), &account);
        let prompt = window.prompt(PromptLevel::Warning, &format!("Remove {label}?"),
            Some("This removes the local sign-in and stops turns using this account. Conversation history stays available."),
            &["Cancel", "Remove account"], cx);
        cx.spawn(async move |workspace, cx| {
            if matches!(prompt.await, Ok(1)) {
                let _ = workspace.update(cx, |workspace, cx| {
                    workspace.remove_account(provider, account, cx)
                });
            }
        })
        .detach();
    }

    fn remove_account(&mut self, provider: Provider, account: String, cx: &mut Context<Self>) {
        let id = provider.id();
        self.request(
            move |app| {
                harness::provider_account_remove(
                    app.clone(),
                    app.state(),
                    id.into(),
                    account.clone(),
                )?;
                Ok(account)
            },
            move |this, account, cx| {
                this.settings.preferences.remove(id, &account);
                if this.settings.account_editor.as_ref().is_some_and(|editor| {
                    editor.provider == provider && editor.id.as_ref() == Some(&account)
                }) {
                    this.settings.account_editor = None;
                }
                this.save_preferences(cx);
                this.load_accounts(cx);
            },
            cx,
        );
    }

    pub(super) fn load_accounts(&mut self, cx: &mut Context<Self>) {
        self.request(
            |app| {
                let root = app
                    .path()
                    .app_data_dir()
                    .map_err(|error| error.to_string())?
                    .join("provider-accounts");
                let installed: Vec<_> = Provider::ALL
                    .into_iter()
                    .filter(|provider| provider.resolve().is_ok())
                    .collect();
                let profiles = installed
                    .iter()
                    .copied()
                    .filter(|provider| provider.has_profiles())
                    .map(|provider| {
                        let mut profiles = account_ids(&root.join(provider.id()));
                        profiles.insert(0, "default".to_owned());
                        ProviderEntry { provider, profiles }
                    })
                    .collect();
                Ok((installed, profiles))
            },
            |this, (installed, profiles), _| {
                this.settings.installed = installed;
                this.settings.profiles = Some(profiles);
            },
            cx,
        );
    }

    fn load_archived(&mut self, cx: &mut Context<Self>) {
        let project = self.project.clone();
        self.request(
            move |app| {
                let rows = session_store::session_list_by_project(app.state(), project.clone())?;
                Ok((
                    project,
                    rows.into_iter()
                        .filter(|session| session.archived)
                        .collect(),
                ))
            },
            |this, (project, archived), _| {
                if this.project == project {
                    this.settings.archived = archived;
                }
            },
            cx,
        );
    }

    fn restore_session(&mut self, id: String, cx: &mut Context<Self>) {
        self.request(
            move |app| {
                session_store::session_set_archived(app.state(), id.clone(), false)?;
                session_store::session_get(app.state(), id)
            },
            |this, record, cx| {
                if let Some(record) = record {
                    if this.project == record.cwd {
                        this.open_project(record.cwd, Some(record.id), cx);
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn settings_view(&self, cx: &mut Context<Self>) -> Div {
        let sections = [
            (Section::General, "General"),
            (Section::Appearance, "Appearance"),
            (Section::Keybindings, "Keybindings"),
            (Section::Accounts, "Models & accounts"),
            (Section::Skills, "Skills"),
            (Section::Archived, "Archived sessions"),
        ];
        let body = match self.settings.section {
            Section::General => self.general_settings(cx),
            Section::Appearance => self.appearance_view(cx),
            Section::Keybindings => self.keybindings_view(cx),
            Section::Accounts => self.accounts_view(cx),
            Section::Skills => self.skills_view(cx),
            Section::Archived => self.archived_view(cx),
        };
        div()
            .size_full()
            .flex()
            .min_h_0()
            .child(
                div()
                    .w(px(176.))
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(rgb(0x303030))
                    .p_2()
                    .child(
                        div()
                            .p_2()
                            .text_size(super::theme::font_px(14.))
                            .child("Settings"),
                    )
                    .children(sections.into_iter().map(|(section, label)| {
                        control(label)
                            .w_full()
                            .text_size(super::theme::font_px(12.))
                            .when(self.settings.section == section, |row| {
                                row.bg(rgb(0x292929))
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.section = section;
                                this.settings.default_model_picker = None;
                                match section {
                                    Section::Archived => this.load_archived(cx),
                                    Section::Skills => this.load_skills(cx),
                                    Section::Accounts => this.load_accounts(cx),
                                    Section::Keybindings => this.ensure_shortcut_filter(cx),
                                    _ => {}
                                }
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .id("settings")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_5()
                    .child(
                        div().flex().justify_end().child(
                            control("close-settings")
                                .child("Close")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.settings_open = false;
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(body),
            )
    }

    fn accounts_view(&self, cx: &mut Context<Self>) -> Div {
        let view = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.default_models_view(cx))
            .child(div().text_lg().child("Accounts"));
        let Some(providers) = &self.settings.profiles else {
            return view.child("Detecting installed CLIs…");
        };
        let signing_in = self.settings.login.is_some();
        view.when(providers.is_empty(), |view| {
            view.child("No CLI with account profiles was detected.")
        })
        .when(signing_in, |view| {
            view.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child("Complete sign-in in your browser"))
                    .child(control("cancel-sign-in").child("Cancel sign-in").on_click(
                        cx.listener(|this, _, _, _| {
                            if let Some(login) = &this.settings.login {
                                login.turn.stop();
                            }
                        }),
                    )),
            )
        })
        .children(providers.iter().map(|entry| {
            let provider = entry.provider;
            let id = provider.id();
            let active = self
                .settings
                .account(&self.project, id)
                .unwrap_or_else(|| "default".into());
            div()
                .border_1()
                .border_color(rgb(0x303030))
                .rounded_md()
                .child(
                    div()
                        .p_3()
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(rgb(0x303030))
                        .child(div().flex_1().child(provider_name(id)))
                        .when(!signing_in, |row| {
                            row.child(
                                control(format!("add-account-{id}"))
                                    .child("Add account")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.edit_account(provider, None, window, cx)
                                    })),
                            )
                        }),
                )
                .children(entry.profiles.iter().map(|account| {
                    let select = account.clone();
                    let rename = account.clone();
                    let connect = account.clone();
                    let remove = account.clone();
                    let label = self.settings.preferences.label(id, account);
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .border_b_1()
                        .border_color(rgb(0x303030))
                        .child(div().min_w(px(110.)).flex_1().truncate().child(label))
                        .when(&active == account, |row| {
                            row.child(
                                div()
                                    .px_1()
                                    .text_sm()
                                    .text_color(rgb(0x99afc8))
                                    .child("Selected"),
                            )
                        })
                        .when(!signing_in, |row| {
                            row.when(&active != account, |row| {
                                row.child(
                                    control(format!("select-profile-{id}-{account}"))
                                        .p_1()
                                        .child("Use for new sessions")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_account(provider, &select, cx)
                                        })),
                                )
                            })
                            .child(
                                control(format!("rename-profile-{id}-{account}"))
                                    .p_1()
                                    .child("Rename")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.edit_account(
                                            provider,
                                            Some(rename.clone()),
                                            window,
                                            cx,
                                        )
                                    })),
                            )
                            .child(
                                control(format!("reconnect-profile-{id}-{account}"))
                                    .p_1()
                                    .child("Sign in")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.sign_in(provider, connect.clone(), None, cx)
                                    })),
                            )
                            .when(account != "default", |row| {
                                row.child(
                                    control(format!("remove-profile-{id}-{account}"))
                                        .p_1()
                                        .child("Remove")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_remove_account(
                                                provider,
                                                remove.clone(),
                                                window,
                                                cx,
                                            )
                                        })),
                                )
                            })
                        })
                }))
                .when_some(
                    self.settings
                        .account_editor
                        .as_ref()
                        .filter(|editor| editor.provider == provider && !signing_in),
                    |panel, editor| {
                        panel.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .p_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .bg(rgb(0x242424))
                                        .rounded_md()
                                        .p_2()
                                        .child(editor.name.clone()),
                                )
                                .child(
                                    control(format!("save-profile-{id}"))
                                        .child(if editor.id.is_some() {
                                            "Save"
                                        } else {
                                            "Sign in"
                                        })
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.submit_account(cx)),
                                        ),
                                )
                                .child(
                                    control(format!("cancel-profile-{id}"))
                                        .child("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.settings.account_editor = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    },
                )
        }))
    }

    fn default_models_view(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_lg().child("Default models"))
            .children(self.settings.available().map(|provider| {
                let choice = self.settings.default_model(provider.id());
                let picker = self
                    .settings
                    .default_model_picker
                    .as_ref()
                    .filter(|(key, _)| key.provider == provider);
                div()
                    .flex()
                    .flex_col()
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .py_1()
                            .child(div().flex_1().child(provider_name(provider.id())))
                            .child(
                                control(format!("choose-default-{}", provider.id()))
                                    .p_1()
                                    .truncate()
                                    .text_xs()
                                    .max_w(px(230.))
                                    .child(if choice.id.is_empty() {
                                        "CLI default".into()
                                    } else {
                                        choice.id.clone()
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this
                                            .settings
                                            .default_model_picker
                                            .as_ref()
                                            .is_some_and(|(key, _)| key.provider == provider)
                                        {
                                            this.settings.default_model_picker = None;
                                        } else {
                                            let key = ModelKey::new(
                                                provider,
                                                this.settings.account(&this.project, provider.id()),
                                            );
                                            let query = cx.new(|cx| Input::new(String::new(), cx));
                                            cx.observe(&query, |_, _, cx| cx.notify()).detach();
                                            query.read(cx).focus_handle().focus(window, cx);
                                            this.settings.default_model_picker =
                                                Some((key.clone(), query));
                                            this.discover_models(key, false, cx);
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(picker, |row, (key, input)| {
                        row.child(self.model_picker(
                            key,
                            input,
                            &choice.id,
                            move |this, model, cx| {
                                if model.id.is_empty() {
                                    this.settings
                                        .preferences
                                        .default_models
                                        .remove(provider.id());
                                } else {
                                    this.settings
                                        .preferences
                                        .default_models
                                        .insert(provider.id().into(), model);
                                }
                                this.settings.default_model_picker = None;
                                this.save_preferences(cx);
                                cx.notify();
                            },
                            cx,
                        ))
                    })
            }))
    }

    pub(super) fn toggle_account_menu(&mut self, provider: Provider, cx: &mut Context<Self>) {
        self.settings.account_menu =
            (self.settings.account_menu != Some(provider)).then_some(provider);
        if provider.has_profiles() && self.settings.profiles.is_none() {
            self.load_accounts(cx);
        }
        if self.settings.account_menu.is_some() {
            self.refresh_active_usage(cx);
        }
        cx.notify();
    }

    pub(super) fn account_menu(&self, cx: &mut Context<Self>) -> Option<Div> {
        let provider = self.settings.account_menu?;
        let id = provider.id();
        let active = self
            .settings
            .account(&self.project, id)
            .unwrap_or_else(|| "default".into());
        let profiles = self
            .settings
            .profiles
            .iter()
            .flatten()
            .find(|entry| entry.provider == provider);
        let usage = self
            .session
            .as_ref()
            .filter(|session| session.harness == id)
            .and_then(|session| self.usage_panel(session, cx));
        Some(
            div()
                .border_t_1()
                .border_color(rgb(0x333333))
                .bg(rgb(0x212121))
                .p_2()
                .flex()
                .flex_col()
                .gap_1()
                .when_some(usage, |row, usage| row.child(usage))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(div().flex_1().px_2().child(if provider.has_profiles() {
                            format!("Switch {} account for new sessions", provider_name(id))
                        } else {
                            provider_name(id).to_owned()
                        }))
                        .when(provider.has_profiles(), |row| {
                            row.child(
                                control("manage-provider-accounts")
                                    .p_1()
                                    .child("Manage accounts…")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.open_account_settings(cx)
                                        }),
                                    ),
                            )
                        })
                        .child(control("close-account-menu").p_1().child("×").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.settings.account_menu = None;
                                cx.notify();
                            }),
                        )),
                )
                .when_some(profiles, |row, entry| {
                    row.child(
                        div()
                            .id("account-menu-profiles")
                            .max_h(px(170.))
                            .overflow_y_scroll()
                            .children(entry.profiles.iter().map(|account| {
                                let select = account.clone();
                                let label = self.settings.preferences.label(id, account);
                                control(format!("menu-{id}-{account}"))
                                    .w_full()
                                    .p_1()
                                    .when(&active == account, |button| button.bg(rgb(0x323232)))
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_account(provider, &select, cx)
                                    }))
                            })),
                    )
                }),
        )
    }

    pub(super) fn account_label(&self, provider: &str, id: Option<&str>) -> String {
        self.settings
            .preferences
            .label(provider, id.unwrap_or("default"))
    }

    fn archived_view(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_lg().child("Archived sessions"))
            .when(self.settings.archived.is_empty(), |view| {
                view.child("No archived sessions for this project.")
            })
            .children(self.settings.archived.iter().map(|session| {
                let id = session.id.clone();
                div()
                    .flex()
                    .items_center()
                    .px_3()
                    .py_1()
                    .border_1()
                    .border_color(rgb(0x303030))
                    .rounded_md()
                    .child(div().flex_1().truncate().child(session.title.clone()))
                    .child(
                        control(format!("restore-session-{id}"))
                            .child("Restore")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.restore_session(id.clone(), cx)
                            })),
                    )
            }))
    }
}

fn account_ids(root: &Path) -> Vec<String> {
    let mut ids: Vec<_> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            (entry.file_type().ok()?.is_dir()
                && name.starts_with("account-")
                && name.len() <= 80
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
            .then_some(name)
        })
        .collect();
    ids.sort_unstable();
    ids
}
