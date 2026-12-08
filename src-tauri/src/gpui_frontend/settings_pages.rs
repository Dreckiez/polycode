use super::super::theme::rgb;
use gpui::{div, prelude::*, px, Context, Div, PathPromptOptions};

use super::{control, provider_name, Input, Workspace};
use crate::gpui_frontend::theme::{self, Appearance, Scheme};
use crate::{fs, skills};

impl Workspace {
    pub(super) fn appearance_view(&self, cx: &mut Context<Self>) -> Div {
        let settings = self.settings.appearance();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_lg().child("Appearance"))
            .child(
                setting("Color mode", "").child(
                    div().flex().gap_1().children(
                        [
                            ("Theme", Scheme::Preset),
                            ("Dark", Scheme::Dark),
                            ("Light", Scheme::Light),
                            ("System", Scheme::System),
                        ]
                        .into_iter()
                        .map(|(label, scheme)| {
                            control(format!("scheme-{label}"))
                                .p_1()
                                .when(settings.scheme == scheme, |button| button.bg(rgb(0x324159)))
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.change_appearance(cx, |settings| settings.scheme = scheme);
                                }))
                        }),
                    ),
                ),
            )
            .child(div().px_3().child("Theme preset"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .px_3()
                    .children(theme::presets().iter().map(|preset| {
                        control(format!("theme-{}", preset.id))
                            .p_2()
                            .when(settings.preset == preset.id, |button| {
                                button.bg(rgb(0x324159))
                            })
                            .child(preset.name.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.change_appearance(cx, |settings| {
                                    settings.preset = preset.id.clone();
                                    settings.scheme = Scheme::Preset;
                                });
                            }))
                    })),
            )
            .child(appearance_percent(
                "Interface scale",
                settings.scale,
                75..=150,
                |settings, value| settings.scale = value,
                cx,
            ))
            .child(appearance_percent(
                "Sidebar opacity",
                settings.sidebar_opacity.into(),
                0..=100,
                |settings, value| settings.sidebar_opacity = value as u8,
                cx,
            ))
            .child(
                setting("Chat background", "")
                    .child(
                        control("pick-chat-background")
                            .p_1()
                            .child("Choose image…")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_background(cx))),
                    )
                    .when(settings.background.is_some(), |row| {
                        row.child(
                            control("clear-chat-background")
                                .p_1()
                                .child("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.change_appearance(cx, |settings| {
                                        settings.background = None
                                    });
                                })),
                        )
                    }),
            )
            .when(settings.background.is_some(), |page| {
                page.child(appearance_percent(
                    "Background opacity",
                    settings.background_opacity.into(),
                    0..=100,
                    |settings, value| settings.background_opacity = value as u8,
                    cx,
                ))
                .child(setting("Show background in all sessions", "").child(
                    toggle("background-scope", settings.whole_window).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.change_appearance(cx, |settings| {
                                settings.whole_window = !settings.whole_window;
                            });
                        },
                    )),
                ))
            })
            .child(
                setting("Restore appearance defaults", "").child(
                    control("reset-appearance")
                        .p_1()
                        .child("Reset")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.change_appearance(cx, |settings| {
                                *settings = Appearance::default()
                            });
                        })),
                ),
            )
    }

    fn change_appearance(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Appearance)) {
        change(&mut self.settings.preferences.appearance);
        self.save_preferences(cx);
        cx.notify();
    }

    fn pick_background(&mut self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose chat background".into()),
        });
        cx.spawn(async move |view, cx| {
            let Ok(Ok(Some(paths))) = selection.await else {
                return;
            };
            let Some(path) = paths.first() else { return };
            let supported = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "png" | "jpg" | "jpeg" | "gif" | "webp"
                    )
                });
            let _ = view.update(cx, |this, cx| {
                if supported {
                    this.change_appearance(cx, |settings| {
                        settings.background = Some(fs::path_to_js(path))
                    });
                } else {
                    this.error = Some("Choose a PNG, JPEG, GIF, or WebP image.".into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn general_settings(&self, cx: &mut Context<Self>) -> Div {
        let settings = self.settings.general();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_lg().child("General"))
            .child(
                setting(
                    "Transcript layout",
                    "Choose how prompts appear in the transcript.",
                )
                .child(
                    div().flex().gap_1().children(
                        [("Full width", false), ("Chat", true)].into_iter().map(
                            |(label, bubbles)| {
                                control(label)
                                    .p_1()
                                    .when(settings.chat_bubbles == bubbles, |button| {
                                        button.bg(rgb(0x324159))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings.preferences.general.chat_bubbles = bubbles;
                                        this.save_preferences(cx);
                                        cx.notify();
                                    }))
                            },
                        ),
                    ),
                ),
            )
            .child(
                setting(
                    "Anchor prompts to top",
                    "Scroll to the new prompt when you send a message.",
                )
                .child(toggle("anchor-prompts", settings.anchor_prompt).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.settings.preferences.general.anchor_prompt =
                            !this.settings.general().anchor_prompt;
                        this.play_cue(super::super::sound::Cue::Toggle);
                        this.save_preferences(cx);
                        cx.notify();
                    }),
                )),
            )
            .child(
                setting(
                    "Notes",
                    "Show the markdown notebook and its workspace controls.",
                )
                .child(toggle("notes-enabled", settings.notes_enabled).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.settings.preferences.general.notes_enabled =
                            !this.settings.general().notes_enabled;
                        if !this.settings.general().notes_enabled {
                            this.show_notes = false;
                            this.beside = false;
                        }
                        this.play_cue(super::super::sound::Cue::Toggle);
                        this.save_preferences(cx);
                        cx.notify();
                    }),
                )),
            )
            .child(
                setting("Diff view", "Choose the layout for working-tree changes.").child(
                    div().flex().gap_1().children(
                        [("Editor", false), ("Unified", true)].into_iter().map(
                            |(label, unified)| {
                                control(format!("diff-view-{label}"))
                                    .p_1()
                                    .when(settings.unified_diff == unified, |button| {
                                        button.bg(rgb(0x324159))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings.preferences.general.unified_diff = unified;
                                        this.save_preferences(cx);
                                        cx.notify();
                                    }))
                            },
                        ),
                    ),
                ),
            )
            .child(
                setting(
                    "Follow-up behavior",
                    "Choose what happens when you send while an agent is working.",
                )
                .child(
                    div().flex().gap_1().children(
                        [("Steer", false), ("Queue", true)]
                            .into_iter()
                            .map(|(label, queue)| {
                                control(label)
                                    .p_1()
                                    .when(settings.queue_follow_ups == queue, |button| {
                                        button.bg(rgb(0x324159))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings.preferences.general.queue_follow_ups = queue;
                                        this.save_preferences(cx);
                                        cx.notify();
                                    }))
                            }),
                    ),
                ),
            )
            .child(
                setting(
                    "Working agents",
                    "Show active conversations and completed turns from other tabs.",
                )
                .child(toggle("working-agents", settings.live_agents).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.settings.preferences.general.live_agents =
                            !this.settings.general().live_agents;
                        this.play_cue(super::super::sound::Cue::Toggle);
                        this.save_preferences(cx);
                        cx.notify();
                    }),
                )),
            )
            .child(
                setting(
                    "Sounds",
                    "Play short cues for completed turns and interface actions.",
                )
                .child(toggle("sounds-enabled", settings.sounds).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.settings.preferences.general.sounds = !this.settings.general().sounds;
                        if this.settings.general().sounds {
                            this.play_cue(super::super::sound::Cue::Toggle);
                        } else {
                            super::super::sound::stop();
                        }
                        this.save_preferences(cx);
                        cx.notify();
                    }),
                )),
            )
            .child(
                setting(
                    "Notifications",
                    "Desktop notifications are unavailable on Windows.",
                )
                .child(
                    toggle("notifications-enabled", settings.notifications).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.settings.preferences.general.notifications =
                                !this.settings.general().notifications;
                            this.play_cue(super::super::sound::Cue::Toggle);
                            this.save_preferences(cx);
                            cx.notify();
                        },
                    )),
                ),
            )
            .child(div().text_lg().child("About"))
            .child(
                setting("PolyCode", "GPUI desktop frontend")
                    .child(div().text_sm().child(env!("CARGO_PKG_VERSION"))),
            )
            .child(self.release_update_controls(cx))
    }

    pub(super) fn ensure_shortcut_filter(&mut self, cx: &mut Context<Self>) {
        if self.settings.shortcut_filter.is_none() {
            let input = cx.new(|cx| Input::new(String::new(), cx));
            cx.observe(&input, |_, _, cx| cx.notify()).detach();
            self.settings.shortcut_filter = Some(input);
        }
    }

    pub(super) fn keybindings_view(&self, cx: &mut Context<Self>) -> Div {
        const BINDINGS: [(&str, &str); 24] = [
            ("New session", "Ctrl+T"),
            ("Close focused tab", "Ctrl+W"),
            ("Next / previous workspace tab", "Ctrl+Tab / Ctrl+Shift+Tab"),
            ("Toggle sidebar", "Ctrl+B"),
            ("Toggle terminal", "Ctrl+J"),
            ("Search conversations", "Ctrl+K"),
            ("Open project file", "Ctrl+P"),
            ("Recent models", "Ctrl+."),
            ("Save file or note", "Ctrl+S"),
            ("Split chat right", "Ctrl+D"),
            ("Split chat down", "Ctrl+Shift+D"),
            ("Focus adjacent pane", "Ctrl+Alt+Arrow"),
            ("Find in file", "Ctrl+F"),
            ("Replace in file", "Ctrl+Alt+F"),
            ("Next match", "F3"),
            ("Previous match", "Shift+F3"),
            ("Show editor completions", "Ctrl+Space"),
            ("Format document", "Shift+Alt+F"),
            ("Fold / unfold current region", "Ctrl+Shift+[ / ]"),
            ("Unfold all", "Ctrl+Alt+]"),
            ("Undo", "Ctrl+Z"),
            ("Redo", "Ctrl+Y"),
            ("Move by word", "Ctrl+Left / Right"),
            ("Close search or settings", "Esc"),
            ("Copy selected text", "Ctrl+C"),
        ];
        let query = self
            .settings
            .shortcut_filter
            .as_ref()
            .map(|filter| filter.read(cx).text().trim().to_lowercase())
            .unwrap_or_default();
        let mut matches = BINDINGS
            .into_iter()
            .filter(|(label, keys)| {
                query.is_empty()
                    || label.to_lowercase().contains(&query)
                    || keys.to_lowercase().contains(&query)
            })
            .peekable();
        let no_matches = matches.peek().is_none();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_lg().child("Keybindings"))
            .when_some(self.settings.shortcut_filter.clone(), |page, filter| {
                page.child(
                    div()
                        .flex()
                        .gap_3()
                        .items_center()
                        .px_3()
                        .py_1()
                        .child(div().text_sm().child("Filter shortcuts"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .p_1()
                                .rounded_md()
                                .bg(rgb(0x232323))
                                .child(filter.clone()),
                        )
                        .when(!query.is_empty(), |row| {
                            row.child(
                                control("clear-shortcut-filter")
                                    .p_1()
                                    .child("Clear")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        filter.update(cx, |filter, cx| filter.clear(cx))
                                    })),
                            )
                        }),
                )
            })
            .when(no_matches, |page| {
                page.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_color(rgb(0xa1a1a1))
                        .child("No matching bindings"),
                )
            })
            .children(matches.map(|(label, key)| {
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .child(div().flex_1().child(label))
                    .child(
                        div()
                            .font_family("Consolas")
                            .text_xs()
                            .p_1()
                            .rounded_md()
                            .bg(rgb(0x292929))
                            .child(key),
                    )
            }))
    }

    pub(super) fn load_skills(&mut self, cx: &mut Context<Self>) {
        self.invalidate_skill_commands();
        if self.settings.skill_filter.is_none() {
            let filter = cx.new(|cx| Input::new(String::new(), cx));
            cx.observe(&filter, |_, _, cx| cx.notify()).detach();
            self.settings.skill_filter = Some(filter);
        }
        let project = self.project.clone();
        self.settings.skills_project = Some(project.clone());
        self.settings.skills = None;
        self.request(
            move |_| {
                let mut rows: Vec<_> = skills::list_skills(project.clone(), None)?
                    .into_iter()
                    .filter(|skill| skill.scope != "project")
                    .collect();
                rows.sort_by(|left, right| {
                    left.source
                        .cmp(&right.source)
                        .then_with(|| left.name.cmp(&right.name))
                });
                Ok((project, rows))
            },
            |this, (project, rows), _| {
                if this.settings.skills_project.as_ref() == Some(&project) {
                    this.settings.skills = Some(rows);
                }
            },
            cx,
        );
    }

    fn import_skill(&mut self, directory: bool, cx: &mut Context<Self>) {
        if self.settings.skills_busy {
            return;
        }
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !directory,
            directories: directory,
            multiple: false,
            prompt: Some(if directory {
                "Select skill folder".into()
            } else {
                "Select SKILL.md".into()
            }),
        });
        cx.spawn(async move |view, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.first() else { return };
            let path = fs::path_to_js(path);
            let _ = view.update(cx, |view, cx| {
                if view.settings.skills_busy {
                    return;
                }
                view.settings.skills_busy = true;
                view.request(
                    move |_| Ok(skills::import_skill(path)),
                    |view, result, cx| {
                        view.settings.skills_busy = false;
                        match result {
                            Ok(_) => view.load_skills(cx),
                            Err(error) => view.error = Some(error),
                        }
                    },
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_skill(&mut self, path: &str, cx: &mut Context<Self>) {
        let disabled = &mut self.settings.preferences.disabled_skills;
        if let Some(index) = disabled.iter().position(|entry| entry == path) {
            disabled.remove(index);
        } else {
            disabled.push(path.to_owned());
        }
        self.invalidate_skill_commands();
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn skills_view(&self, cx: &mut Context<Self>) -> Div {
        let filter = self
            .settings
            .skill_filter
            .as_ref()
            .map(|input| input.read(cx).text().trim().to_ascii_lowercase())
            .unwrap_or_default();
        let busy = self.settings.skills_busy;
        let mut page = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_lg().child("Skills"))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(div().text_xs().child("Filter skills"))
                            .child(
                                div()
                                    .border_1()
                                    .border_color(rgb(0x303030))
                                    .rounded_md()
                                    .px_2()
                                    .children(self.settings.skill_filter.iter().cloned()),
                            ),
                    )
                    .when(!busy, |row| {
                        row.child(
                            control("refresh-skills")
                                .p_1()
                                .child("Refresh")
                                .on_click(cx.listener(|this, _, _, cx| this.load_skills(cx))),
                        )
                        .child(
                            control("import-skill-file")
                                .p_1()
                                .child("Add file")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.import_skill(false, cx)),
                                ),
                        )
                        .child(
                            control("import-skill-folder")
                                .p_1()
                                .child("Add folder")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.import_skill(true, cx)),
                                ),
                        )
                    })
                    .when(busy, |row| row.child("Importing…")),
            );
        let Some(skills) = &self.settings.skills else {
            return page.child("Scanning skill folders…");
        };
        let mut previous = None;
        for skill in skills.iter().filter(|skill| {
            filter.is_empty()
                || [&skill.name, &skill.description, &skill.source]
                    .into_iter()
                    .any(|value| value.to_ascii_lowercase().contains(&filter))
        }) {
            if previous != Some(skill.source.as_str()) {
                previous = Some(skill.source.as_str());
                page = page.child(
                    div()
                        .pt_3()
                        .text_sm()
                        .child(provider_name(&skill.source).to_owned()),
                );
            }
            let enabled = !self
                .settings
                .preferences
                .disabled_skills
                .contains(&skill.path);
            let reveal = skill.path.clone();
            let path = skill.path.clone();
            page = page.child(
                setting(&skill.name, &skill.description)
                    .child(
                        control(format!("reveal-skill-{reveal}"))
                            .p_1()
                            .child("Reveal")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let path = reveal.clone();
                                this.request(
                                    move |_| tauri::async_runtime::block_on(fs::reveal_path(path)),
                                    |_, (), _| {},
                                    cx,
                                );
                            })),
                    )
                    .child(
                        toggle(format!("skill-enabled-{path}"), enabled).on_click(
                            cx.listener(move |this, _, _, cx| this.toggle_skill(&path, cx)),
                        ),
                    ),
            );
        }
        page.when(previous.is_none(), |page| page.child("No matching skills"))
    }
}

fn setting(label: &str, description: &str) -> Div {
    div()
        .flex()
        .gap_3()
        .items_center()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(rgb(0x303030))
        .child(div().flex_1().min_w_0().child(label.to_owned()).when(
            !description.is_empty(),
            |label| {
                label.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xa1a1a1))
                        .child(description.to_owned()),
                )
            },
        ))
}

fn toggle(id: impl Into<gpui::ElementId>, enabled: bool) -> gpui::Stateful<Div> {
    control(id)
        .p_1()
        .when(enabled, |button| button.bg(rgb(0x324159)))
        .child(if enabled { "On" } else { "Off" })
}

fn appearance_percent(
    label: &'static str,
    value: u16,
    range: std::ops::RangeInclusive<u16>,
    setter: fn(&mut Appearance, u16),
    cx: &mut Context<Workspace>,
) -> Div {
    let previous = value.saturating_sub(5).max(*range.start());
    let next = value.saturating_add(5).min(*range.end());
    setting(label, "")
        .child(
            control(format!("{label}-less"))
                .p_1()
                .aria_label(format!("Decrease {label}"))
                .child("−")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change_appearance(cx, |settings| setter(settings, previous));
                })),
        )
        .child(div().text_sm().child(format!("{value}%")))
        .child(
            control(format!("{label}-more"))
                .p_1()
                .aria_label(format!("Increase {label}"))
                .child("+")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change_appearance(cx, |settings| setter(settings, next));
                })),
        )
}
