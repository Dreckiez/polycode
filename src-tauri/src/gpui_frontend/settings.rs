use std::{collections::HashMap, path::Path};

use gpui::{div, prelude::*, px, rgb, Context, Div};
use tauri::Manager;

use super::{control, navigation::provider_name, provider::Provider, Workspace};
use crate::session_store::{self, SessionSummary};

#[derive(Default)]
pub(super) struct Settings {
    section: Section,
    profiles: Option<Vec<ProviderEntry>>,
    accounts: HashMap<(String, &'static str), String>,
    archived: Vec<SessionSummary>,
    preferred_provider: Option<Provider>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Accounts,
    Archived,
}

struct ProviderEntry {
    provider: Provider,
    profiles: Vec<String>,
}

impl Settings {
    pub(super) fn preferred_provider(&self) -> Provider {
        self.preferred_provider
            .or_else(|| {
                self.available()
                    .find(|provider| *provider == Provider::Codex)
            })
            .or_else(|| self.available().next())
            .unwrap_or(Provider::Codex)
    }

    pub(super) fn set_preferred_provider(&mut self, provider: Provider) {
        self.preferred_provider = Some(provider);
    }
    pub(super) fn available(&self) -> impl Iterator<Item = Provider> + '_ {
        self.profiles.iter().flatten().map(|entry| entry.provider)
    }

    pub(super) fn account(&self, project: &str, provider: &'static str) -> Option<String> {
        self.accounts.get(&(project.to_owned(), provider)).cloned()
    }
}

impl Workspace {
    pub(super) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.nav.close_overlays();
        self.settings_open = true;
        self.settings.section = Section::Accounts;
        self.load_accounts(cx);
        cx.notify();
    }

    pub(super) fn load_accounts(&mut self, cx: &mut Context<Self>) {
        self.request(
            |app| {
                let root = app
                    .path()
                    .app_data_dir()
                    .map_err(|error| error.to_string())?
                    .join("provider-accounts");
                Ok(Provider::ALL
                    .into_iter()
                    .filter(|provider| provider.resolve().is_ok())
                    .map(|provider| {
                        let mut profiles = account_ids(&root.join(provider.id()));
                        profiles.insert(0, "default".to_owned());
                        ProviderEntry { provider, profiles }
                    })
                    .collect())
            },
            |this, providers, _| this.settings.profiles = Some(providers),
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
            (Section::Accounts, "Models & accounts"),
            (Section::Archived, "Archived sessions"),
        ];
        let body = match self.settings.section {
            Section::Accounts => self.accounts_view(cx),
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
                    .child(div().p_2().text_size(px(14.)).child("Settings"))
                    .children(sections.into_iter().map(|(section, label)| {
                        control(label)
                            .w_full()
                            .text_size(px(12.))
                            .when(self.settings.section == section, |row| {
                                row.bg(rgb(0x292929))
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.section = section;
                                if section == Section::Archived {
                                    this.load_archived(cx);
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
        let mut view = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_lg().child("Accounts"));
        let Some(providers) = &self.settings.profiles else {
            return view.child("Detecting installed CLIs…");
        };
        if providers.is_empty() {
            view = view.child("No CLI with account profiles was detected.");
        }
        view.children(providers.iter().map(|provider| {
            let id = provider.provider.id();
            let selected = self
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
                        .border_b_1()
                        .border_color(rgb(0x303030))
                        .child(provider_name(id)),
                )
                .children(provider.profiles.iter().map(|account| {
                    let account_id = account.clone();
                    let label = if account == "default" {
                        "Default CLI profile".to_owned()
                    } else {
                        account.clone()
                    };
                    let active = selected == *account;
                    div()
                        .flex()
                        .items_center()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .when(active, |row| {
                            row.child(div().py_2().text_color(rgb(0x99afc8)).child("Selected"))
                        })
                        .when(!active, |row| {
                            row.child(
                                control(format!("account-{id}-{account}"))
                                    .child("Use for new sessions")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings
                                            .accounts
                                            .insert((this.project.clone(), id), account_id.clone());
                                        cx.notify();
                                    })),
                            )
                        })
                }))
        }))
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
