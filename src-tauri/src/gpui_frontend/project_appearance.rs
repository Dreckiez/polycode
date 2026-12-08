use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

use gpui::{
    div, img, prelude::*, px, Context, Div, Entity, ImageSource, Img, ObjectFit, PathPromptOptions,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    control,
    input::{Input, Submit},
    navigation::project_name,
    preferences::project_key,
    theme::{self, rgb},
    Workspace,
};
use crate::{chat_background, fs, project_logo};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Appearance {
    logo: Option<String>,
    background: Option<Background>,
    label: Option<String>,
    color: Option<u32>,
}

const COLOR_PALETTE: [(u32, &str); 9] = [
    (0x8b949c, "Gray"),
    (0x459bf7, "Blue"),
    (0xea603e, "Red"),
    (0xf4c025, "Yellow"),
    (0x39c66d, "Green"),
    (0xe25a9e, "Pink"),
    (0xb069d3, "Purple"),
    (0x37beb2, "Teal"),
    (0xef8539, "Orange"),
];

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Background {
    path: String,
    opacity: u8,
    all_sessions: bool,
}

#[derive(Default)]
pub(super) struct Editor {
    project: Option<String>,
    busy: HashSet<String>,
    label: Option<Entity<Input>>,
    color: Option<Entity<Input>>,
}

impl Editor {
    pub(super) fn is_updating(&self, key: &str) -> bool {
        self.busy.contains(key)
    }

    pub(super) fn close(&mut self) -> bool {
        self.label = None;
        self.color = None;
        self.project.take().is_some()
    }
}

pub(super) fn import_labels_and_colors(
    projects: &mut BTreeMap<String, Appearance>,
    labels: Option<&Value>,
    palette: Option<&Value>,
    custom: Option<&Value>,
) {
    for (key, label) in labels.and_then(Value::as_object).into_iter().flatten() {
        if let Some(label) = label.as_str().filter(|value| !value.trim().is_empty()) {
            projects.entry(project_key(key)).or_default().label = Some(label.trim().to_owned());
        }
    }
    for (key, choice) in palette.and_then(Value::as_object).into_iter().flatten() {
        if let Some((color, _)) = choice
            .as_str()
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| COLOR_PALETTE.get(index))
        {
            projects.entry(project_key(key)).or_default().color = Some(*color);
        }
    }
    for (key, choice) in custom.and_then(Value::as_object).into_iter().flatten() {
        if let Some(color) = choice.as_str().and_then(parse_hex) {
            projects.entry(project_key(key)).or_default().color = Some(color);
        }
    }
}

impl Appearance {
    pub(super) fn import_identity(&mut self, source: Self) {
        if self.label.is_none() {
            self.label = source.label;
        }
        if self.color.is_none() {
            self.color = source.color;
        }
    }
}

fn parse_hex(text: &str) -> Option<u32> {
    let text = text.trim().strip_prefix('#')?;
    if text.len() != 6 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(text, 16).ok()
}

#[derive(Clone, Copy)]
enum Image {
    Logo,
    Background,
}

impl Image {
    fn label(self) -> &'static str {
        match self {
            Self::Logo => "project logo",
            Self::Background => "project background",
        }
    }
}

pub(super) fn import_legacy(
    logos: Option<&Value>,
    backgrounds: Option<&Value>,
    global: &theme::Appearance,
) -> BTreeMap<String, Appearance> {
    let mut projects = BTreeMap::<_, Appearance>::new();
    for (key, value) in logos.and_then(Value::as_object).into_iter().flatten() {
        if let Some(path) = value.as_str().filter(|path| !path.trim().is_empty()) {
            projects.entry(project_key(key)).or_default().logo = Some(path.to_owned());
        }
    }
    for (key, value) in backgrounds.and_then(Value::as_object).into_iter().flatten() {
        let Some(path) = value["path"]
            .as_str()
            .filter(|path| !path.trim().is_empty())
        else {
            continue;
        };
        let opacity = value["opacity"]
            .as_f64()
            .filter(|value| value.is_finite())
            .map_or(global.background_opacity, |value| {
                (100. * value).round().clamp(5., 100.) as u8
            });
        let all_sessions = match value["scope"].as_str() {
            Some("all") => true,
            Some("empty") => false,
            _ => global.whole_window,
        };
        projects.entry(project_key(key)).or_default().background = Some(Background {
            path: path.to_owned(),
            opacity,
            all_sessions,
        });
    }
    projects
}

impl Workspace {
    pub(super) fn project_display_name(&self, path: &str) -> String {
        self.settings
            .project_appearance(&project_key(path))
            .and_then(|look| look.label.clone())
            .unwrap_or_else(|| project_name(path))
    }

    pub(super) fn project_accent(&self, path: &str) -> u32 {
        self.settings
            .project_appearance(&project_key(path))
            .and_then(|look| look.color)
            .unwrap_or_else(|| {
                let name = project_name(path);
                let hash = name.encode_utf16().fold(0_u32, |hash, unit| {
                    hash.wrapping_mul(31).wrapping_add(u32::from(unit))
                });
                COLOR_PALETTE[hash as usize % (COLOR_PALETTE.len() - 1) + 1].0
            })
    }

    pub(super) fn toggle_project_appearance(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.project_appearance.project.as_deref() == Some(path) {
            self.project_appearance.close();
            cx.notify();
            return;
        }
        let key = project_key(path);
        let field = self.project_display_name(path);
        let hue = format!("#{:06x}", self.project_accent(path));
        let name = cx.new(|cx| Input::new(field, cx));
        let color = cx.new(|cx| Input::new(hue, cx));
        name.update(cx, |input, _| input.enable_submit());
        color.update(cx, |input, _| input.enable_submit());
        let save_key = key.clone();
        cx.subscribe(&name, move |this, input, _: &Submit, cx| {
            this.set_project_label(&save_key, &input, cx)
        })
        .detach();
        cx.subscribe(&color, move |this, input, _: &Submit, cx| {
            this.set_project_color_from_input(&key, &input, cx)
        })
        .detach();
        self.project_appearance.project = Some(path.to_owned());
        self.project_appearance.label = Some(name);
        self.project_appearance.color = Some(color);
        cx.notify();
    }

    fn set_project_label(&mut self, key: &str, input: &Entity<Input>, cx: &mut Context<Self>) {
        let label: String = input
            .read(cx)
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(64)
            .collect();
        self.update_project_appearance(
            key,
            |look| look.label = (!label.is_empty()).then_some(label),
            cx,
        );
    }

    fn set_project_color_from_input(
        &mut self,
        key: &str,
        input: &Entity<Input>,
        cx: &mut Context<Self>,
    ) {
        let Some(color) = parse_hex(input.read(cx).text()) else {
            self.error = Some("Enter a six-digit color such as #459bf7.".into());
            cx.notify();
            return;
        };
        self.set_project_color(key, Some(color), cx);
    }

    fn set_project_color(&mut self, key: &str, color: Option<u32>, cx: &mut Context<Self>) {
        self.update_project_appearance(key, |look| look.color = color, cx);
        if let (Some(path), Some(input)) = (
            &self.project_appearance.project,
            &self.project_appearance.color,
        ) {
            let color = format!("#{:06x}", self.project_accent(path));
            input.update(cx, |field, cx| {
                field.replace(0..field.text().len(), &color, cx)
            });
        }
    }

    pub(super) fn project_logo(&self, path: &str, size: f32) -> Option<Img> {
        let logo = self
            .settings
            .project_appearance(&project_key(path))?
            .logo
            .as_ref()?;
        Some(
            img(PathBuf::from(logo))
                .size(px(size))
                .flex_shrink_0()
                .object_fit(ObjectFit::Contain)
                .rounded_sm(),
        )
    }

    pub(super) fn project_background_layer(&self, path: &str, empty: bool) -> Option<Img> {
        if let Some(background) = self
            .settings
            .project_appearance(&project_key(path))
            .and_then(|look| look.background.as_ref())
        {
            return (empty || background.all_sessions)
                .then(|| theme::background_image(&background.path, background.opacity));
        }
        self.settings.appearance().background_layer(empty)
    }

    pub(super) fn project_appearance_view(&self, cx: &Context<Self>) -> Option<Div> {
        let path = self.project_appearance.project.as_ref()?;
        let key = project_key(path);
        let look = self.settings.project_appearance(&key);
        let logo = look.and_then(|look| look.logo.as_ref());
        let background = look.and_then(|look| look.background.as_ref());
        let busy = self.project_appearance.busy.contains(&key);
        let mut panel = div()
            .mx_2()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .rounded_md()
            .bg(rgb(0x272727))
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .children(self.project_logo(path, 18.))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(self.project_display_name(path)),
                    )
                    .child(
                        control("close-project-appearance")
                            .p_1()
                            .aria_label("Close project appearance")
                            .child("×")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.project_appearance.close();
                                cx.notify();
                            })),
                    ),
            );
        if busy {
            return Some(panel.child("Updating project image…"));
        }
        let name_key = key.clone();
        let color_key = key.clone();
        let defaults = key.clone();
        let selected_color = look.and_then(|look| look.color);
        panel = panel
            .when_some(self.project_appearance.label.clone(), |panel, input| {
                panel.child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .bg(rgb(0x1d1d1d))
                                .rounded_md()
                                .px_1()
                                .child(input.clone()),
                        )
                        .child(
                            control("save-project-label")
                                .p_1()
                                .child("Save name")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_project_label(&name_key, &input, cx)
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .children(COLOR_PALETTE.into_iter().enumerate().map(
                        |(index, (color, name))| {
                            let key = key.clone();
                            control(("project-swatch", index))
                                .size(px(15.))
                                .p_0()
                                .rounded_full()
                                .bg(rgb(color))
                                .aria_label(name)
                                .when(selected_color == Some(color), |button| {
                                    button.border_1().border_color(rgb(0xeeeeee))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_project_color(&key, Some(color), cx)
                                }))
                        },
                    ))
                    .child(control("reset-project-color").p_1().child("Auto").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.set_project_color(&defaults, None, cx)
                        }),
                    )),
            )
            .when_some(self.project_appearance.color.clone(), |panel, input| {
                panel.child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .bg(rgb(0x1d1d1d))
                                .rounded_md()
                                .px_1()
                                .child(input.clone()),
                        )
                        .child(
                            control("save-project-color")
                                .p_1()
                                .child("Set color")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_project_color_from_input(&color_key, &input, cx)
                                })),
                        ),
                )
            });
        for (kind, has_image) in [
            (Image::Logo, logo.is_some()),
            (Image::Background, background.is_some()),
        ] {
            let choose_key = key.clone();
            let clear_key = key.clone();
            let verb = if has_image { "Change" } else { "Choose" };
            panel = panel.child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        control(format!("pick-{}", kind.label()))
                            .p_1()
                            .flex_1()
                            .child(format!("{verb} {}…", kind.label()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick_project_image(choose_key.clone(), kind, cx)
                            })),
                    )
                    .when(has_image, |row| {
                        row.child(
                            control(format!("clear-{}", kind.label()))
                                .p_1()
                                .child("Clear")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.change_project_image(clear_key.clone(), kind, None, cx)
                                })),
                        )
                    }),
            );
        }
        if let Some(background) = background {
            let scope_key = key.clone();
            let opacity = background.opacity;
            panel = panel
                .child(
                    img(PathBuf::from(&background.path))
                        .w_full()
                        .h(px(84.))
                        .object_fit(ObjectFit::Cover)
                        .rounded_md(),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(div().flex_1().child(format!("Opacity {opacity}%")))
                        .children([(-5_i16, "−"), (5, "+")].map(|(delta, label)| {
                            let key = key.clone();
                            control(format!("project-opacity-{label}"))
                                .p_1()
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update_project_appearance(
                                        &key,
                                        |look| {
                                            if let Some(background) = look.background.as_mut() {
                                                background.opacity = (i16::from(background.opacity)
                                                    + delta)
                                                    .clamp(5, 100)
                                                    as u8;
                                            }
                                        },
                                        cx,
                                    );
                                }))
                        })),
                )
                .child(
                    control("project-background-scope")
                        .p_1()
                        .child(if background.all_sessions {
                            "Show in all sessions"
                        } else {
                            "Show in empty sessions"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_project_appearance(
                                &scope_key,
                                |look| {
                                    if let Some(background) = look.background.as_mut() {
                                        background.all_sessions = !background.all_sessions;
                                    }
                                },
                                cx,
                            );
                        })),
                );
        }
        Some(panel)
    }

    fn pick_project_image(&mut self, key: String, kind: Image, cx: &mut Context<Self>) {
        if self.project_appearance.busy.contains(&key) {
            return;
        }
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(format!("Choose {}", kind.label()).into()),
        });
        cx.spawn(async move |view, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.first() else { return };
            let source = fs::path_to_js(path);
            let _ = view.update(cx, |this, cx| {
                this.change_project_image(key, kind, Some(source), cx)
            });
        })
        .detach();
    }

    fn change_project_image(
        &mut self,
        key: String,
        kind: Image,
        source: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.project_is_removing(&key) || !self.project_appearance.busy.insert(key.clone()) {
            return;
        }
        let app = self.backend.clone();
        let project = key.clone();
        let task = tauri::async_runtime::spawn(async move {
            match (kind, source) {
                (Image::Logo, Some(path)) => project_logo::save_project_logo(app, project, path)
                    .await
                    .map(Some),
                (Image::Background, Some(path)) => {
                    chat_background::save_project_chat_background(app, project, path)
                        .await
                        .map(Some)
                }
                (Image::Logo, None) => project_logo::remove_project_logo(app, project)
                    .await
                    .map(|()| None),
                (Image::Background, None) => {
                    chat_background::remove_project_chat_background(app, project)
                        .await
                        .map(|()| None)
                }
            }
        });
        cx.spawn(async move |view, cx| {
            let result = task.await.unwrap_or_else(|error| Err(error.to_string()));
            let _ = view.update(cx, |this, cx| {
                this.project_appearance.busy.remove(&key);
                match result {
                    Ok(path) => {
                        if let Some(path) = &path {
                            ImageSource::from(PathBuf::from(path)).remove_asset(cx);
                        }
                        let global = this.settings.appearance();
                        let default_opacity = global.background_opacity.clamp(5, 100);
                        let default_scope = global.whole_window;
                        this.update_project_appearance(
                            &key,
                            |look| match kind {
                                Image::Logo => look.logo = path,
                                Image::Background => {
                                    let prior = look.background.take();
                                    look.background = path.map(|path| Background {
                                        path,
                                        opacity: prior
                                            .as_ref()
                                            .map_or(default_opacity, |item| item.opacity),
                                        all_sessions: prior
                                            .as_ref()
                                            .map_or(default_scope, |item| item.all_sessions),
                                    });
                                }
                            },
                            cx,
                        );
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
