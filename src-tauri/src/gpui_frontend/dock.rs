use super::theme::rgb;
use gpui::{
    div, prelude::*, px, Context, CursorStyle, Div, Entity, MouseButton, MouseMoveEvent, Pixels,
    Window,
};
use serde::{Deserialize, Serialize};

use super::{control, navigation::project_name, terminal::Terminal, Workspace};

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Side {
    Top,
    #[default]
    Bottom,
    Left,
    Right,
}

impl Side {
    fn horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    fn before(self) -> bool {
        matches!(self, Self::Top | Self::Left)
    }

    fn default_size(self) -> f32 {
        if self.horizontal() {
            360.
        } else {
            220.
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Top => "Top",
            Self::Bottom => "Bottom",
            Self::Left => "Left",
            Self::Right => "Right",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct TabState {
    pub(super) id: String,
    pub(super) cwd: String,
    pub(super) label: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct State {
    pub(super) open: bool,
    pub(super) side: Side,
    pub(super) size: Option<f32>,
    pub(super) tabs: Vec<TabState>,
    pub(super) active: Option<String>,
}

#[derive(Default)]
pub(super) struct Dock {
    state: State,
    views: std::collections::HashMap<String, Entity<Terminal>>,
    drag: Option<(Pixels, f32)>,
    change_side: bool,
}

impl Dock {
    pub(super) fn finish_resize(&mut self) -> bool {
        self.drag.take().is_some()
    }

    pub(super) fn state(&self) -> State {
        self.state.clone()
    }

    pub(super) fn restore(mut state: State) -> Self {
        let mut ids = std::collections::HashSet::new();
        state
            .tabs
            .retain(|tab| !tab.id.is_empty() && !tab.cwd.is_empty() && ids.insert(tab.id.clone()));
        if state.active.as_ref().is_none_or(|id| !ids.contains(id)) {
            state.active = state.tabs.first().map(|tab| tab.id.clone());
        }
        state.size = state.size.filter(|size| size.is_finite() && *size > 0.);
        Self {
            state,
            ..Self::default()
        }
    }

    fn visible(&self) -> Option<&Entity<Terminal>> {
        if self.state.open {
            return self.state.active.as_ref().and_then(|id| self.views.get(id));
        }
        None
    }
}

impl Workspace {
    pub(super) fn open_terminal_in(
        &mut self,
        cwd: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.push_terminal(cwd, cx);
        if let Some(terminal) = self.terminal.visible() {
            terminal.read(cx).focus().focus(window, cx);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal.state.open = !self.terminal.state.open;
        self.terminal.change_side = false;
        if self.terminal.state.open {
            self.ensure_terminal(cx);
            if let Some(terminal) = self.terminal.visible() {
                terminal.read(cx).focus().focus(window, cx);
            }
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn ensure_terminal(&mut self, cx: &mut Context<Self>) {
        if !self.terminal.state.open {
            return;
        }
        if self.terminal.state.tabs.is_empty() {
            self.push_terminal(self.project.clone(), cx);
        }
        let Some(id) = self.terminal.state.active.clone() else {
            return;
        };
        let Some(cwd) = self
            .terminal
            .state
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| tab.cwd.clone())
        else {
            return;
        };
        let backend = self.backend.clone();
        self.terminal
            .views
            .entry(id)
            .or_insert_with(|| cx.new(|cx| Terminal::new(backend, cwd, cx)));
    }

    fn push_terminal(&mut self, cwd: String, cx: &mut Context<Self>) {
        let label = project_name(&cwd);
        let ordinal = self
            .terminal
            .state
            .tabs
            .iter()
            .filter(|tab| tab.cwd.eq_ignore_ascii_case(&cwd))
            .count();
        let label = if ordinal == 0 {
            label
        } else {
            let mut number = ordinal + 1;
            while self
                .terminal
                .state
                .tabs
                .iter()
                .any(|tab| tab.label == format!("{label} {number}"))
            {
                number += 1;
            }
            format!("{label} {number}")
        };
        let id = uuid::Uuid::new_v4().to_string();
        let child = cx.new(|cx| Terminal::new(self.backend.clone(), cwd.clone(), cx));
        self.terminal.views.insert(id.clone(), child);
        self.terminal.state.tabs.push(TabState {
            id: id.clone(),
            cwd,
            label,
        });
        self.terminal.state.active = Some(id);
        self.terminal.state.open = true;
    }

    fn select_terminal(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal.state.active = Some(id.to_owned());
        self.ensure_terminal(cx);
        if let Some(terminal) = self.terminal.visible() {
            terminal.read(cx).focus().focus(window, cx);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn close_terminal(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.terminal.state.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        self.terminal.state.tabs.remove(index);
        self.terminal.views.remove(id);
        if self.terminal.state.active.as_deref() == Some(id) {
            self.terminal.state.active = None;
            if let Some(next) = self
                .terminal
                .state
                .tabs
                .get(index)
                .or_else(|| self.terminal.state.tabs.last())
            {
                self.select_terminal(&next.id.clone(), window, cx);
            } else {
                self.terminal.state.open = false;
                self.focus.focus(window, cx);
            }
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn close_focused_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focused = self
            .terminal
            .visible()
            .is_some_and(|terminal| terminal.read(cx).focus().is_focused(window));
        if focused {
            if let Some(id) = self.terminal.state.active.clone() {
                self.close_terminal(&id, window, cx);
                return true;
            }
        }
        false
    }

    pub(super) fn move_dock_sash(
        &mut self,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((start, size)) = self.terminal.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.terminal.finish_resize();
            self.queue_layout_save(cx);
            return;
        }
        let side = self.terminal.state.side;
        let viewport = window.viewport_size();
        let (position, span, minimum) = if side.horizontal() {
            (event.position.x, viewport.width, 180.)
        } else {
            (event.position.y, viewport.height, 88.)
        };
        let delta = f32::from(position - start) * if side.before() { 1. } else { -1. };
        self.terminal.state.size =
            Some((size + delta).clamp(minimum, (f32::from(span) * 0.7).max(minimum)));
        cx.notify();
    }

    pub(super) fn layout_with_dock(&self, center: Div, cx: &mut Context<Self>) -> Div {
        if !self.terminal.state.open {
            return center;
        }
        let side = self.terminal.state.side;
        let size = self
            .terminal
            .state
            .size
            .unwrap_or_else(|| side.default_size());
        let dock = self.terminal_dock(cx);
        let sash = div()
            .id("terminal-dock-sash")
            .flex_shrink_0()
            .bg(rgb(0x303030))
            .hover(|style| style.bg(rgb(0x657e9b)))
            .when(side.horizontal(), |sash| {
                sash.w(px(4.)).h_full().cursor(CursorStyle::ResizeLeftRight)
            })
            .when(!side.horizontal(), |sash| {
                sash.h(px(4.)).w_full().cursor(CursorStyle::ResizeUpDown)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event, _, _| {
                    let start = if side.horizontal() {
                        event.position.x
                    } else {
                        event.position.y
                    };
                    this.terminal.drag = Some((start, size));
                }),
            );
        let dock = dock
            .when(side.horizontal(), |dock| {
                dock.w(px(size)).h_full().max_w(gpui::relative(0.7))
            })
            .when(!side.horizontal(), |dock| {
                dock.h(px(size)).w_full().max_h(gpui::relative(0.7))
            });
        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when(!side.horizontal(), |body| body.flex_col());
        if side.before() {
            body.child(dock).child(sash).child(center)
        } else {
            body.child(center).child(sash).child(dock)
        }
    }

    fn terminal_dock(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_h_0()
            .min_w_0()
            .bg(rgb(0x181818))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(29.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .child(
                        div()
                            .id("terminal-tabs")
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_x_scroll()
                            .children(self.terminal.state.tabs.iter().map(|tab| {
                                let active = self.terminal.state.active.as_ref() == Some(&tab.id);
                                let select = tab.id.clone();
                                let close = tab.id.clone();
                                let label = self
                                    .terminal
                                    .views
                                    .get(&tab.id)
                                    .and_then(|view| view.read(cx).title())
                                    .unwrap_or(&tab.label)
                                    .to_owned();
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(active, |tab| tab.bg(rgb(0x282828)))
                                    .child(
                                        control(format!("terminal-tab-{}", tab.id))
                                            .py_1()
                                            .px_2()
                                            .text_xs()
                                            .max_w(px(160.))
                                            .truncate()
                                            .child(label)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.select_terminal(&select, window, cx)
                                            })),
                                    )
                                    .child(
                                        control(format!("terminal-close-{}", tab.id))
                                            .py_1()
                                            .px_1()
                                            .text_xs()
                                            .child("×")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.close_terminal(&close, window, cx)
                                            })),
                                    )
                            })),
                    )
                    .child(
                        control("terminal-add")
                            .p_1()
                            .child("+")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.push_terminal(this.project.clone(), cx);
                                if let Some(terminal) = this.terminal.visible() {
                                    terminal.read(cx).focus().focus(window, cx);
                                }
                                this.queue_layout_save(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        control("terminal-position")
                            .p_1()
                            .child("Move")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.terminal.change_side = !this.terminal.change_side;
                                cx.notify();
                            })),
                    )
                    .child(
                        control("terminal-hide")
                            .p_1()
                            .child("Hide")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_terminal(window, cx);
                            })),
                    ),
            )
            .when(self.terminal.change_side, |view| {
                view.child(
                    div().flex().px_2().gap_1().children(
                        [Side::Top, Side::Bottom, Side::Left, Side::Right]
                            .into_iter()
                            .map(|side| {
                                control(side.label())
                                    .p_1()
                                    .text_xs()
                                    .child(side.label())
                                    .when(side == self.terminal.state.side, |row| {
                                        row.bg(rgb(0x324159))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.terminal.state.side != side {
                                            this.terminal.state.side = side;
                                            this.terminal.state.size = None;
                                            this.queue_layout_save(cx);
                                        }
                                        this.terminal.change_side = false;
                                        cx.notify();
                                    }))
                            }),
                    ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .children(self.terminal.visible().cloned()),
            )
    }
}
