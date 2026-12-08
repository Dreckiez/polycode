use std::{cell::Cell, collections::BTreeMap, path::PathBuf, sync::OnceLock};

use gpui::{img, prelude::*, Hsla, Img, ObjectFit, Pixels, Rgba, WindowAppearance};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Scheme {
    #[default]
    Preset,
    Dark,
    Light,
    System,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Appearance {
    pub(super) preset: String,
    pub(super) scheme: Scheme,
    pub(super) scale: u16,
    pub(super) sidebar_opacity: u8,
    pub(super) background: Option<String>,
    pub(super) background_opacity: u8,
    pub(super) whole_window: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            preset: "default".into(),
            scheme: Scheme::Preset,
            scale: 100,
            sidebar_opacity: 100,
            background: None,
            background_opacity: 18,
            whole_window: false,
        }
    }
}

impl Appearance {
    pub(super) fn background_layer(&self, empty: bool) -> Option<Img> {
        let path = self.background.as_ref()?;
        (self.whole_window || empty).then(|| background_image(path, self.background_opacity))
    }
}

pub(super) fn background_image(path: &str, opacity: u8) -> Img {
    img(PathBuf::from(path))
        .absolute()
        .inset_0()
        .size_full()
        .object_fit(ObjectFit::Cover)
        .opacity(f32::from(opacity.min(100)) / 100.)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Preset {
    pub(super) id: String,
    pub(super) name: String,
    scheme: Scheme,
    hue: f32,
    saturation: f32,
    background_lightness: f32,
    content_lightness: f32,
    accent_color: String,
    link_color: String,
    markdown_heading_color: String,
    editor_palette: BTreeMap<String, String>,
    terminal_palette: BTreeMap<String, String>,
}

pub(super) fn presets() -> &'static [Preset] {
    static PRESETS: OnceLock<Vec<Preset>> = OnceLock::new();
    PRESETS.get_or_init(|| {
        serde_json::from_str(include_str!("assets/theme-presets.json"))
            .expect("PolyCode theme presets must be valid")
    })
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) struct Style {
    preset: Option<usize>,
    scale: u16,
}

thread_local! {
    static STYLE: Cell<Style> = Cell::new(Style::default());
}

pub(super) fn style() -> Style {
    STYLE.get()
}

pub(super) fn apply(appearance: &Appearance, system: WindowAppearance) -> bool {
    let presets = presets();
    let chosen = presets
        .iter()
        .position(|preset| preset.id == appearance.preset);
    let scheme = match appearance.scheme {
        Scheme::Preset => None,
        Scheme::Dark | Scheme::Light => Some(appearance.scheme),
        Scheme::System => Some(match system {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Scheme::Dark,
            _ => Scheme::Light,
        }),
    };
    let preset = match (chosen, scheme) {
        (Some(index), None) => Some(index),
        (Some(index), Some(scheme)) if presets[index].scheme == scheme => Some(index),
        (_, Some(Scheme::Light)) => presets
            .iter()
            .position(|preset| preset.id == "github-light"),
        _ => None,
    };
    let applied = Style {
        preset,
        scale: appearance.scale.clamp(75, 150),
    };
    applied != STYLE.replace(applied)
}

fn preset() -> Option<&'static Preset> {
    presets().get(style().preset?)
}

pub(super) fn font_px(value: f32) -> Pixels {
    let scale = style().scale;
    gpui::px(value * f32::from(if scale == 0 { 100 } else { scale }) / 100.)
}

fn color(value: &str) -> Option<Rgba> {
    if let Some(hex) = value.strip_prefix('#') {
        return u32::from_str_radix(hex, 16).ok().map(gpui::rgb);
    }
    let mut components = value
        .strip_prefix("hsl(")?
        .strip_suffix(')')?
        .split_whitespace();
    let h = components.next()?.parse::<f32>().ok()? / 360.;
    let s = components.next()?.strip_suffix('%')?.parse::<f32>().ok()? / 100.;
    let l = components.next()?.strip_suffix('%')?.parse::<f32>().ok()? / 100.;
    Some(Hsla { h, s, l, a: 1. }.into())
}

pub(super) fn rgb(value: u32) -> Rgba {
    let original = gpui::rgb(value);
    let Some(theme) = preset() else {
        return original;
    };
    match value {
        0x7dd3fc | 0x80b6f5 => return color(&theme.link_color).unwrap_or(original),
        0x53769e | 0x657e9b => return color(&theme.accent_color).unwrap_or(original),
        0x324159 | 0x34466c | 0x394b64 => {
            if let Some(accent) = color(&theme.accent_color) {
                let base: Hsla = rgb(0x292929).into();
                let accent: Hsla = accent.into();
                return Hsla {
                    h: accent.h,
                    s: accent.s * 0.6,
                    l: base.l + (accent.l - base.l) * 0.22,
                    a: 1.,
                }
                .into();
            }
        }
        _ => {}
    }
    if theme.id == "default" {
        return original;
    }
    let light = theme.scheme == Scheme::Light;
    let mut result: Hsla = original.into();
    if original.r == original.g && original.g == original.b {
        // Preserve shade differences between panels and the hierarchy of text colors.
        let shade = result.l;
        let background = theme.background_lightness / 100.;
        let foreground = theme.content_lightness / 100.;
        result.h = theme.hue / 360.;
        result.s = theme.saturation / 100.;
        let direction = if light { -1. } else { 1. };
        result.l = if shade < 0.28 {
            background + direction * (shade - 0.09) * 0.65
        } else {
            let blend = ((shade - 0.16) / 0.76).clamp(0., 1.);
            background + (foreground - background) * blend
        }
        .clamp(0., 1.);
    } else if light {
        result.l = 1. - result.l;
    }
    result.into()
}

pub(super) fn syntax(token: &str, fallback: u32) -> Rgba {
    let Some(theme) = preset() else {
        return gpui::rgb(fallback);
    };
    let value = if token == "heading" {
        Some(theme.markdown_heading_color.as_str())
    } else {
        theme.editor_palette.get(token).map(String::as_str)
    };
    value.and_then(color).unwrap_or_else(|| gpui::rgb(fallback))
}

pub(super) fn ansi(index: usize) -> Option<Rgba> {
    const KEYS: [&str; 16] = [
        "black",
        "red",
        "green",
        "yellow",
        "blue",
        "magenta",
        "cyan",
        "white",
        "brightBlack",
        "brightRed",
        "brightGreen",
        "brightYellow",
        "brightBlue",
        "brightMagenta",
        "brightCyan",
        "brightWhite",
    ];
    let theme = preset().unwrap_or(&presets()[0]);
    theme
        .terminal_palette
        .get(*KEYS.get(index)?)
        .and_then(|value| color(value))
}
