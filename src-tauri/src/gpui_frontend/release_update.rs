use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use gpui::{div, prelude::*, px, Context, Div, PromptLevel, Window};
use tauri::AppHandle;
use tauri_plugin_updater::{Error, Update, UpdaterExt};

use super::{control, preferences, rich_text, sound::Cue, theme::rgb, Workspace};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");
const NOTICE_FILE: &str = "gpui-installed-update.json";

#[derive(Default)]
pub(super) struct State {
    status: Status,
    candidate: Option<Update>,
    announced: Option<String>,
    installed: bool,
    notes_open: bool,
}

impl State {
    pub(super) fn close_notes(&mut self) -> bool {
        std::mem::take(&mut self.notes_open)
    }
}

#[derive(Default)]
enum Status {
    #[default]
    Idle,
    Checking,
    Current,
    Available,
    Unconfigured,
    Downloading(Option<u8>),
    Installing,
    Failed(String),
}

impl Status {
    fn busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading(_) | Self::Installing
        )
    }
}

impl Workspace {
    pub(super) fn load_installed_update(&mut self, cx: &mut Context<Self>) {
        self.request(
            |app| {
                let marker = preferences::load_file::<Option<String>>(&app, NOTICE_FILE)?.flatten();
                if marker.as_deref() == Some(VERSION) {
                    installed_marker(&app, None)?;
                    return Ok(true);
                }
                Ok(false)
            },
            |this, installed, _| this.release_update.installed = installed,
            cx,
        );
    }

    pub(super) fn check_release_update(&mut self, cx: &mut Context<Self>) {
        if self.release_update.status.busy() {
            return;
        }
        self.release_update.status = Status::Checking;
        self.release_update.candidate = None;
        self.request(
            move |app| {
                Ok(tauri::async_runtime::block_on(async move {
                    app.updater()?.check().await
                }))
            },
            |this, result, _| {
                this.release_update.status = match result {
                    Ok(Some(update)) => {
                        if this.release_update.announced.as_deref() != Some(update.version.as_str())
                        {
                            this.play_cue(Cue::Update);
                            this.release_update.announced = Some(update.version.clone());
                        }
                        this.release_update.candidate = Some(update);
                        Status::Available
                    }
                    Ok(None) => Status::Current,
                    Err(Error::EmptyEndpoints) => Status::Unconfigured,
                    Err(error) => Status::Failed(error.to_string()),
                };
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn release_update_controls(&self, cx: &Context<Self>) -> Div {
        let version = self
            .release_update
            .candidate
            .as_ref()
            .map(|update| update.version.as_str());
        let message = match &self.release_update.status {
            Status::Idle => "Check for a new version of PolyCode.".into(),
            Status::Checking => "Checking for updates…".into(),
            Status::Current => "You’re on the latest version.".into(),
            Status::Available => format!("PolyCode {} is available.", version.unwrap_or_default()),
            Status::Unconfigured => "Automatic updates aren’t configured for this build.".into(),
            Status::Downloading(Some(percent)) => format!("Downloading update… {percent}%"),
            Status::Downloading(None) => "Downloading update…".into(),
            Status::Installing => "Launching the update installer…".into(),
            Status::Failed(error) => error.clone(),
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().child("Updates"))
                    .child(div().text_xs().text_color(rgb(0xa1a1a1)).child(message)),
            )
            .when(!self.release_update.status.busy(), |row| {
                row.child(
                    control("check-app-update")
                        .p_1()
                        .child("Check for updates")
                        .on_click(cx.listener(|this, _, _, cx| this.check_release_update(cx))),
                )
                .when(version.is_some(), |row| {
                    row.child(
                        control("install-app-update")
                            .p_1()
                            .child("Install update")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_release_update(window, cx)
                            })),
                    )
                })
            })
            .child(
                control("current-release-notes")
                    .p_1()
                    .child("What’s new")
                    .on_click(cx.listener(|this, _, _, cx| this.show_release_notes(cx))),
            )
    }

    pub(super) fn release_update_notice(&self, cx: &Context<Self>) -> Option<Div> {
        if self.release_update.installed {
            return Some(
                div()
                    .px_3()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(rgb(0x252525))
                    .text_xs()
                    .child(
                        div()
                            .flex_1()
                            .child(format!("Updated to PolyCode {VERSION}")),
                    )
                    .child(
                        control("installed-release-notes")
                            .p_1()
                            .child("What’s new")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.release_update.installed = false;
                                this.show_release_notes(cx);
                            })),
                    )
                    .child(
                        control("dismiss-installed-update")
                            .p_1()
                            .child("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.release_update.installed = false;
                                cx.notify();
                            })),
                    ),
            );
        }
        let version = &self.release_update.candidate.as_ref()?.version;
        if self.settings_open {
            return None;
        }
        let (message, installable) = match &self.release_update.status {
            Status::Available => (format!("PolyCode {version} is available"), true),
            Status::Downloading(Some(progress)) => (
                format!("Downloading PolyCode {version}… {progress}%"),
                false,
            ),
            Status::Downloading(None) => (format!("Downloading PolyCode {version}…"), false),
            Status::Installing => ("Launching the update installer…".into(), false),
            _ => return None,
        };
        Some(
            div()
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .bg(rgb(0x252525))
                .text_xs()
                .child(div().flex_1().child(message))
                .when(installable, |bar| {
                    bar.child(
                        control("release-update-install")
                            .p_1()
                            .child("Install update")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_release_update(window, cx)
                            })),
                    )
                }),
        )
    }

    fn show_release_notes(&mut self, cx: &mut Context<Self>) {
        self.release_update.notes_open = true;
        cx.notify();
    }

    pub(super) fn release_notes_dialog(&self, cx: &Context<Self>) -> Option<Div> {
        if !self.release_update.notes_open {
            return None;
        }
        let title = format!("What’s new in PolyCode {VERSION}");
        let body = release_notes(CHANGELOG, VERSION)
            .unwrap_or("No release notes are available for this version.");
        Some(
            div()
                .id("release-notes-overlay")
                .absolute()
                .inset_0()
                .size_full()
                .occlude()
                .bg(gpui::rgba(0x0b0b0bd0))
                .flex()
                .items_center()
                .justify_center()
                .p_5()
                .child(
                    div()
                        .w(px(760.))
                        .max_w(gpui::relative(1.))
                        .h(gpui::relative(0.87))
                        .flex()
                        .flex_col()
                        .bg(rgb(0x202020))
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(0x444444))
                        .child(
                            div()
                                .px_4()
                                .py_2()
                                .flex()
                                .items_center()
                                .gap_2()
                                .border_b_1()
                                .border_color(rgb(0x303030))
                                .child(div().flex_1().text_lg().child(title))
                                .child(
                                    control("close-release-notes")
                                        .p_1()
                                        .child("Close")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.release_update.close_notes();
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .id("release-notes-body")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .p_4()
                                .child(rich_text::markdown(
                                    &self.rich_text,
                                    "release-notes",
                                    body,
                                    &self.backend,
                                )),
                        ),
                ),
        )
    }

    fn confirm_release_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.release_update.status.busy() {
            return;
        }
        let Some(update) = &self.release_update.candidate else {
            return;
        };
        let version = update.version.clone();
        let title = format!("Install PolyCode {version}?");
        let default = "PolyCode will close while the update installs.";
        let details = update
            .body
            .as_deref()
            .map(str::trim)
            .filter(|notes| !notes.is_empty());
        let prompt = window.prompt(
            PromptLevel::Info,
            &title,
            details.or(Some(default)),
            &["Cancel", "Install"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if matches!(prompt.await, Ok(1)) {
                let _ = view.update(cx, |view, cx| view.download_release_update(&version, cx));
            }
        })
        .detach();
    }

    fn download_release_update(&mut self, version: &str, cx: &mut Context<Self>) {
        if self.release_update.status.busy() {
            return;
        }
        let Some(update) = self
            .release_update
            .candidate
            .as_ref()
            .filter(|update| update.version == version)
            .cloned()
        else {
            return;
        };
        if let Err(error) = self.can_install_release(cx) {
            self.release_update.status = Status::Failed(error.clone());
            self.error = Some(error);
            cx.notify();
            return;
        }
        self.release_update.status = Status::Downloading(None);
        let app = self.backend.clone();
        let (report, progress) = async_channel::bounded(1);
        let task = tauri::async_runtime::spawn(async move {
            let mut received = 0usize;
            let mut last = None;
            let bytes = update
                .download(
                    |count, total| {
                        received = received.saturating_add(count);
                        let percent = total
                            .and_then(|total| {
                                (received as u64).saturating_mul(100).checked_div(total)
                            })
                            .map(|percent| percent.min(100) as u8);
                        if percent != last && report.try_send(percent).is_ok() {
                            last = percent;
                        }
                    },
                    || {},
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>((update, bytes))
        });
        cx.spawn(async move |view, cx| {
            while let Ok(percent) = progress.recv().await {
                if view
                    .update(cx, |view, cx| {
                        view.release_update.status = Status::Downloading(percent);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let downloaded = task
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            let (update, bytes) = match downloaded {
                Ok(downloaded) => downloaded,
                Err(error) => {
                    let _ = view.update(cx, |view, cx| view.release_install_error(error, cx));
                    return;
                }
            };
            let prepared = view.update(cx, |view, cx| {
                view.can_install_release(cx)?;
                let save = view
                    .flush_workspace(cx)
                    .ok_or("The workspace is still loading")?;
                let revision = view.layout_revision.load(Ordering::Acquire);
                Ok::<_, String>((save, revision))
            });
            let (save, revision) = match prepared {
                Ok(Ok(value)) => value,
                Ok(Err(error)) => {
                    let _ = view.update(cx, |view, cx| view.release_install_error(error, cx));
                    return;
                }
                Err(_) => return,
            };
            if let Err(error) = save.await {
                let _ = view.update(cx, |view, cx| view.release_install_error(error, cx));
                return;
            }
            let ready = view.update(cx, |view, cx| {
                if let Err(error) = view.can_install_release(cx) {
                    view.release_install_error(error, cx);
                    return false;
                }
                if view.layout_revision.load(Ordering::Acquire) != revision {
                    view.release_install_error(
                        "The workspace changed before installation. Try again when ready.".into(),
                        cx,
                    );
                    return false;
                }
                view.release_update.status = Status::Installing;
                cx.notify();
                true
            });
            if !matches!(ready, Ok(true)) {
                return;
            }
            let result = tauri::async_runtime::spawn_blocking(move || {
                installed_marker(&app, Some(update.version.clone()))?;
                if let Err(error) = update.install(bytes) {
                    let _ = installed_marker(&app, None);
                    return Err(error.to_string());
                }
                Ok(())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            let _ = view.update(cx, |view, cx| match result {
                Ok(()) => {
                    view.release_update.candidate = None;
                    view.release_update.status = Status::Current;
                    cx.notify();
                }
                Err(error) => view.release_install_error(error, cx),
            });
        })
        .detach();
        cx.notify();
    }

    fn can_install_release(&self, cx: &gpui::App) -> Result<(), String> {
        if !self.turns.is_empty() || !self.saving_sessions.is_empty() {
            return Err("Finish active turns before installing the update.".into());
        }
        if self.notes.has_unsaved_work(cx)
            || self.files.has_unsaved_work(cx)
            || self
                .nav
                .projects_state
                .values()
                .any(|project| project.files.has_unsaved_work(cx))
        {
            return Err("Save open files and notes before installing the update.".into());
        }
        Ok(())
    }

    fn release_install_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error.clone());
        self.release_update.status = Status::Failed(error);
        cx.notify();
    }
}

fn installed_marker(app: &AppHandle, version: Option<String>) -> Result<(), String> {
    preferences::save_file(app, NOTICE_FILE, &version, Arc::new(AtomicU64::new(0)), 0)
}

fn release_notes<'a>(changelog: &'a str, version: &str) -> Option<&'a str> {
    let heading = format!("## [{version}]");
    let mut offset = 0;
    let mut start = None;
    for line in changelog.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        if text.starts_with("## ") {
            if let Some(start) = start {
                return Some(changelog[start..offset].trim());
            }
            if text
                .strip_prefix(&heading)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(" - "))
            {
                start = Some(offset + line.len());
            }
        }
        offset += line.len();
    }
    start.map(|start| changelog[start..].trim())
}

#[cfg(test)]
mod tests {
    use super::release_notes;

    #[test]
    fn selects_the_release_section_and_keeps_its_subheadings() {
        let changelog = "## [Unreleased]\r\n\r\n## [0.1.44] - 2026-09-12\r\n\r\n### Added\r\n\r\n- Feature\r\n\r\n## [0.1.43]\r\n- Earlier";
        assert_eq!(
            release_notes(changelog, "0.1.44"),
            Some("### Added\r\n\r\n- Feature")
        );
        assert_eq!(release_notes(changelog, "0.1.43"), Some("- Earlier"));
        assert_eq!(release_notes(changelog, "0.1.4"), None);
    }
}
