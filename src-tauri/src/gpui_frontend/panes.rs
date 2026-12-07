use std::{cell::Cell, rc::Rc};

use super::theme::rgb;
use gpui::{
    canvas, div, prelude::*, px, Bounds, Context, CursorStyle, Div, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, Render, Window,
};
use serde::{Deserialize, Serialize};

use super::{
    control,
    navigation::{project_name, session_folders::SessionDrag},
    preferences::project_key,
    terminal::Terminal,
    Workspace,
};

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Direction {
    Right,
    Down,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum Surface {
    #[default]
    Chat,
    Editor,
    Terminal {
        cwd: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Pane {
    Leaf {
        id: String,
        #[serde(default)]
        surface: Surface,
    },
    Split {
        id: String,
        dir: Direction,
        children: Vec<Pane>,
        #[serde(default)]
        sizes: Vec<f32>,
    },
}

impl Pane {
    pub(super) fn leaf(id: String) -> Self {
        Self::Leaf {
            id,
            surface: Surface::Chat,
        }
    }

    pub(super) fn surface(surface: Surface) -> Self {
        Self::Leaf {
            id: uuid::Uuid::new_v4().to_string(),
            surface,
        }
    }

    pub(super) fn contains(&self, target: &str) -> bool {
        match self {
            Self::Leaf { id, .. } => id == target,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(target)),
        }
    }

    pub(super) fn leaves(&self, out: &mut Vec<String>) {
        match self {
            Self::Leaf { id, .. } => out.push(id.clone()),
            Self::Split { children, .. } => {
                for child in children {
                    child.leaves(out);
                }
            }
        }
    }

    pub(super) fn first_leaf(&self) -> &str {
        match self {
            Self::Leaf { id, .. } => id,
            Self::Split { children, .. } => children[0].first_leaf(),
        }
    }

    pub(super) fn chat_ids(&self, out: &mut Vec<String>) {
        match self {
            Self::Leaf {
                id,
                surface: Surface::Chat,
            } => out.push(id.clone()),
            Self::Leaf { .. } => {}
            Self::Split { children, .. } => {
                for child in children {
                    child.chat_ids(out);
                }
            }
        }
    }

    pub(super) fn first_chat(&self) -> Option<&str> {
        match self {
            Self::Leaf {
                id,
                surface: Surface::Chat,
            } => Some(id),
            Self::Leaf { .. } => None,
            Self::Split { children, .. } => children.iter().find_map(Self::first_chat),
        }
    }

    pub(super) fn editor(&self) -> Option<&str> {
        match self {
            Self::Leaf {
                id,
                surface: Surface::Editor,
            } => Some(id),
            Self::Leaf { .. } => None,
            Self::Split { children, .. } => children.iter().find_map(Self::editor),
        }
    }

    pub(super) fn editor_ids(&self, ids: &mut Vec<String>) {
        match self {
            Self::Leaf {
                id,
                surface: Surface::Editor,
            } => ids.push(id.clone()),
            Self::Split { children, .. } => {
                for child in children {
                    child.editor_ids(ids);
                }
            }
            _ => {}
        }
    }

    pub(super) fn is_editor(&self, id: &str) -> bool {
        matches!(
            self.leaf_node(id),
            Some(Self::Leaf {
                surface: Surface::Editor,
                ..
            })
        )
    }

    fn leaf_node(&self, target: &str) -> Option<&Self> {
        match self {
            Self::Leaf { id, .. } => (id == target).then_some(self),
            Self::Split { children, .. } => {
                children.iter().find_map(|child| child.leaf_node(target))
            }
        }
    }

    fn terminals(&self, result: &mut Vec<(String, String)>) {
        match self {
            Self::Leaf {
                id,
                surface: Surface::Terminal { cwd },
            } => result.push((id.clone(), cwd.clone())),
            Self::Leaf { .. } => {}
            Self::Split { children, .. } => {
                for child in children {
                    child.terminals(result);
                }
            }
        }
    }

    pub(super) fn set_surface(&mut self, target: &str, mode: Surface) -> bool {
        match self {
            Self::Leaf { id, surface } if id == target => {
                *surface = mode;
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { children, .. } => children
                .iter_mut()
                .any(|child| child.set_surface(target, mode.clone())),
        }
    }

    /// Keep the surviving panes in the original order and preserve their
    /// relative sizes. The stored snapshot itself is owned by the workspace.
    pub(super) fn retain(self, keep: &mut impl FnMut(&str) -> bool) -> Option<Self> {
        match self {
            Self::Leaf { ref id, .. } => keep(id).then_some(self),
            Self::Split {
                id,
                dir,
                children,
                sizes,
            } => {
                let sizes = normalized_sizes(sizes, children.len());
                let (mut children, sizes): (Vec<_>, Vec<_>) = children
                    .into_iter()
                    .zip(sizes)
                    .filter_map(|(child, size)| child.retain(keep).map(|child| (child, size)))
                    .unzip();
                match children.len() {
                    0 => None,
                    1 => children.pop(),
                    count => Some(Self::Split {
                        id,
                        dir,
                        children,
                        sizes: normalized_sizes(sizes, count),
                    }),
                }
            }
        }
    }

    pub(super) fn insert_at(
        &mut self,
        target: &str,
        new_pane: Self,
        direction: Direction,
        before: bool,
    ) -> bool {
        match self {
            Self::Leaf { id, .. } if id == target => {
                let original = self.clone();
                *self = Self::Split {
                    id: uuid::Uuid::new_v4().to_string(),
                    dir: direction,
                    children: if before {
                        vec![new_pane, original]
                    } else {
                        vec![original, new_pane]
                    },
                    sizes: vec![0.5, 0.5],
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split {
                dir,
                children,
                sizes,
                ..
            } => {
                let Some(index) = children.iter().position(|child| child.contains(target)) else {
                    return false;
                };
                if *dir == direction && matches!(&children[index], Self::Leaf { .. }) {
                    let half = sizes[index] / 2.;
                    sizes[index] = half;
                    let insertion = if before { index } else { index + 1 };
                    sizes.insert(insertion, half);
                    children.insert(insertion, new_pane);
                    true
                } else {
                    children[index].insert_at(target, new_pane, direction, before)
                }
            }
        }
    }

    fn reorder_siblings(
        &mut self,
        source: &str,
        target: &str,
        direction: Direction,
        before: bool,
    ) -> bool {
        let Self::Split {
            dir,
            children,
            sizes,
            ..
        } = self
        else {
            return false;
        };
        if *dir == direction {
            let source = children
                .iter()
                .position(|pane| matches!(pane, Self::Leaf { id, .. } if id == source));
            let target = children
                .iter()
                .position(|pane| matches!(pane, Self::Leaf { id, .. } if id == target));
            if let (Some(source), Some(target)) = (source, target) {
                let child = children.remove(source);
                let size = sizes.remove(source);
                let target = target - usize::from(source < target);
                let insert = target + usize::from(!before);
                children.insert(insert, child);
                sizes.insert(insert, size);
                return true;
            }
        }
        children
            .iter_mut()
            .any(|child| child.reorder_siblings(source, target, direction, before))
    }

    pub(super) fn resize(
        &mut self,
        group: &str,
        index: usize,
        start: f32,
        end: f32,
        delta: f32,
    ) -> bool {
        let Self::Split {
            id,
            children,
            sizes,
            ..
        } = self
        else {
            return false;
        };
        if id != group {
            return children
                .iter_mut()
                .any(|child| child.resize(group, index, start, end, delta));
        }
        if index + 1 >= sizes.len() {
            return false;
        }
        let minimum = 0.08_f32.min(start).min(end);
        let first = (start + delta).clamp(minimum, start + end - minimum);
        if (sizes[index] - first).abs() < f32::EPSILON {
            return false;
        }
        sizes[index] = first;
        sizes[index + 1] = start + end - first;
        true
    }
}

fn normalized_sizes(mut sizes: Vec<f32>, count: usize) -> Vec<f32> {
    if count == 0 {
        return Vec::new();
    }
    if sizes.len() != count || sizes.iter().any(|size| !size.is_finite() || *size <= 0.) {
        return vec![1. / count as f32; count];
    }
    let sum: f32 = sizes.iter().sum();
    if !sum.is_finite() {
        return vec![1. / count as f32; count];
    }
    for size in &mut sizes {
        *size /= sum;
    }
    sizes
}

pub(super) struct SashDrag {
    group: String,
    direction: Direction,
    index: usize,
    position: Pixels,
    extent: f32,
    first: f32,
    second: f32,
}

#[derive(Clone)]
struct PaneDrag {
    id: String,
    label: String,
}

impl Render for PaneDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .p_2()
            .text_sm()
            .bg(rgb(0x323232))
            .text_color(rgb(0xebebeb))
            .child(self.label.clone())
    }
}

impl Workspace {
    pub(super) fn ensure_editor_pane(&mut self) -> Option<String> {
        let Some(chat) = self.requested_session.as_deref() else {
            return None;
        };
        let layout = self.nav.layout_mut(chat)?;
        if layout.editor().is_some() {
            return None;
        }
        let pane = Pane::surface(Surface::Editor);
        let id = pane.first_leaf().to_owned();
        layout
            .insert_at(chat, pane, Direction::Right, false)
            .then_some(id)
    }

    pub(super) fn active_editor_pane(&self) -> Option<&str> {
        self.nav.focused_editor(self.requested_session.as_deref()?)
    }

    pub(super) fn editor_panes(&self) -> Vec<String> {
        let mut ids = Vec::new();
        if let Some(layout) = self
            .requested_session
            .as_deref()
            .and_then(|chat| self.nav.layout(chat))
        {
            layout.editor_ids(&mut ids);
        }
        ids
    }

    pub(super) fn ensure_terminal_panes(&mut self, cx: &mut Context<Self>) {
        let Some(layout) = self
            .requested_session
            .as_deref()
            .and_then(|chat| self.nav.layout(chat))
        else {
            return;
        };
        let mut terminals = Vec::new();
        layout.terminals(&mut terminals);
        for (id, cwd) in terminals {
            self.terminal_panes
                .entry(id)
                .or_insert_with(|| cx.new(|cx| Terminal::new(self.backend.clone(), cwd, cx)));
        }
    }

    pub(super) fn add_terminal_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.requested_session.as_deref() else {
            return;
        };
        let Some(layout) = self.nav.layout_mut(chat) else {
            return;
        };
        let cwd = self
            .session_cache
            .get(chat)
            .and_then(|session| session.worktree_cwd.clone())
            .unwrap_or_else(|| self.project.clone());
        let pane = Pane::surface(Surface::Terminal { cwd });
        let id = pane.first_leaf().to_owned();
        if layout.insert_at(chat, pane, Direction::Down, false) {
            self.ensure_terminal_panes(cx);
            self.file_focus = false;
            if let Some(terminal) = self.terminal_panes.get(&id) {
                terminal.read(cx).focus().focus(window, cx);
            }
            self.queue_layout_save(cx);
            cx.notify();
        }
    }

    pub(super) fn close_focused_terminal_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focused = self
            .terminal_panes
            .iter()
            .find(|(_, terminal)| terminal.read(cx).focus().is_focused(window))
            .map(|(id, _)| id.clone());
        if let Some(id) = focused {
            self.close_pane(&id, cx);
            self.composer.read(cx).focus_handle().focus(window, cx);
            return true;
        }
        false
    }

    pub(super) fn pane_handle(&self, id: &str, label: String) -> gpui::Stateful<Div> {
        div()
            .id(format!("drag-pane-{id}"))
            .flex_1()
            .min_w_0()
            .truncate()
            .cursor_move()
            .child(label.clone())
            .on_drag(
                PaneDrag {
                    id: id.to_owned(),
                    label,
                },
                |drag, _, _, cx| cx.new(|_| drag.clone()),
            )
    }

    pub(super) fn workspace_panes(&mut self, cx: &mut Context<Self>) -> Div {
        self.pane_bounds.borrow_mut().clear();
        let layout = self
            .requested_session
            .as_deref()
            .and_then(|session| self.nav.layout(session))
            .cloned();
        let Some(layout) = layout else {
            return self.empty_transcript(cx);
        };
        self.render_pane(&layout, !matches!(&layout, Pane::Leaf { .. }), cx)
    }

    fn render_pane(&mut self, pane: &Pane, closable: bool, cx: &mut Context<Self>) -> Div {
        let Pane::Split {
            id,
            dir,
            children,
            sizes,
        } = pane
        else {
            let id = pane.first_leaf();
            let content = match pane {
                Pane::Leaf {
                    surface: Surface::Editor,
                    ..
                } => div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(self.surface_header(id, "Editor".into(), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(self.files_view(Some(id), cx)),
                    ),
                Pane::Leaf {
                    surface: Surface::Terminal { cwd },
                    ..
                } => {
                    let terminal = self.terminal_panes.get(id).cloned();
                    let label = terminal
                        .as_ref()
                        .and_then(|term| term.read(cx).title())
                        .map(str::to_owned)
                        .unwrap_or_else(|| project_name(cwd));
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(self.surface_header(id, label, cx))
                        .child(div().flex_1().min_h_0().children(terminal))
                }
                _ => self.transcript(id, closable, cx),
            };
            let bounds = Rc::new(Cell::new(Bounds::default()));
            let measured = bounds.clone();
            let target = id.to_owned();
            let sidebar_target = target.clone();
            let sidebar_bounds = bounds.clone();
            let key = target.clone();
            let positions = self.pane_bounds.clone();
            return div().size_full().child(
                div()
                    .id(format!("pane-{id}"))
                    .relative()
                    .size_full()
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                measured.set(bounds);
                                positions.borrow_mut().insert(key, bounds);
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0()
                        .size_full(),
                    )
                    .child(content)
                    .border_1()
                    .border_color(rgb(0x282828))
                    .drag_over::<PaneDrag>(|style, _, _, _| style.border_color(rgb(0x657e9b)))
                    .drag_over::<SessionDrag>(|style, _, _, _| style.border_color(rgb(0x657e9b)))
                    .on_drop(cx.listener(move |this, dragged: &PaneDrag, window, cx| {
                        this.move_split_pane(&dragged.id, &target, bounds.get(), window, cx);
                    }))
                    .on_drop(cx.listener(move |this, drag: &SessionDrag, window, cx| {
                        if project_key(&this.project) != drag.project {
                            return;
                        }
                        let bounds = sidebar_bounds.get();
                        let Some((direction, before)) = drop_edge(bounds, window) else {
                            return;
                        };
                        if this
                            .nav
                            .layout(&sidebar_target)
                            .is_some_and(|layout| layout.contains(&drag.session))
                        {
                            this.move_split_pane(
                                &drag.session,
                                &sidebar_target,
                                bounds,
                                window,
                                cx,
                            );
                        } else {
                            this.place_session_pane(
                                &drag.session,
                                &sidebar_target,
                                direction,
                                before,
                                cx,
                            );
                        }
                    })),
            );
        };
        let direction = *dir;
        let extent = Rc::new(Cell::new(0.));
        let measured = extent.clone();
        let mut container = div()
            .relative()
            .size_full()
            .flex()
            .min_h_0()
            .min_w_0()
            .when(direction == Direction::Down, |node| node.flex_col())
            .child(
                canvas(
                    move |bounds, _, _| {
                        let axis = if direction == Direction::Right {
                            bounds.size.width
                        } else {
                            bounds.size.height
                        };
                        measured.set(f32::from(axis));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );
        for (index, child) in children.iter().enumerate() {
            if let Some(&before) = index.checked_sub(1).and_then(|i| sizes.get(i)) {
                let group = id.clone();
                let extent = extent.clone();
                let after = sizes[index];
                container = container.child(
                    div()
                        .flex_shrink_0()
                        .bg(rgb(0x303030))
                        .when(direction == Direction::Right, |sash| {
                            sash.w(px(4.)).h_full().cursor(CursorStyle::ResizeLeftRight)
                        })
                        .when(direction == Direction::Down, |sash| {
                            sash.h(px(4.)).w_full().cursor(CursorStyle::ResizeUpDown)
                        })
                        .hover(|sash| sash.bg(rgb(0x53769e)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                let extent = extent.get();
                                if extent > 0. {
                                    this.sash_drag = Some(SashDrag {
                                        group: group.clone(),
                                        direction,
                                        index: index - 1,
                                        position: if direction == Direction::Right {
                                            event.position.x
                                        } else {
                                            event.position.y
                                        },
                                        extent,
                                        first: before,
                                        second: after,
                                    });
                                    cx.stop_propagation();
                                }
                            }),
                        ),
                );
            }
            container = container.child(
                div()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .flex_basis(px(0.))
                    .flex_grow(sizes[index])
                    .child(self.render_pane(child, closable, cx)),
            );
        }
        container
    }

    fn surface_header(&self, id: &str, label: String, cx: &mut Context<Self>) -> Div {
        let close = id.to_owned();
        let editor = self
            .nav
            .layout(id)
            .is_some_and(|layout| layout.is_editor(id));
        div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(33.))
            .flex_shrink_0()
            .px_3()
            .bg(rgb(0x252525))
            .child(self.pane_handle(id, label))
            .when(editor, |header| {
                header.children(
                    [
                        ("Split right", Direction::Right),
                        ("Split down", Direction::Down),
                    ]
                    .into_iter()
                    .map(|(label, direction)| {
                        let id = id.to_owned();
                        control(label)
                            .p_1()
                            .text_xs()
                            .child(label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.split_editor_group(&id, direction, window, cx)
                            }))
                    }),
                )
            })
            .child(
                control(format!("close-split-{id}"))
                    .p_1()
                    .aria_label("Close pane")
                    .child("×")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.close_pane(&close, cx);
                        this.composer.read(cx).focus_handle().focus(window, cx);
                    })),
            )
    }

    fn move_split_pane(
        &mut self,
        source: &str,
        target: &str,
        bounds: Bounds<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if source == target {
            return;
        }
        let Some((direction, before)) = drop_edge(bounds, window) else {
            return;
        };
        let Some(layout) = self.nav.layout_mut(target) else {
            return;
        };
        if layout.reorder_siblings(source, target, direction, before) {
            self.queue_layout_save(cx);
            cx.notify();
            return;
        }
        let Some(pane) = layout.leaf_node(source).cloned() else {
            return;
        };
        let Some(mut updated) = layout.clone().retain(&mut |id| id != source) else {
            return;
        };
        if updated.insert_at(target, pane, direction, before) {
            *layout = updated;
            self.queue_layout_save(cx);
            cx.notify();
        }
    }

    pub(super) fn focus_adjacent_pane(
        &mut self,
        direction: Direction,
        before: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_open
            || self.show_notes
            || self.nav.search.is_some()
            || self.current_diff.is_some()
        {
            return;
        }
        let Some(chat) = self.requested_session.as_deref() else {
            return;
        };
        let editor = self.active_editor_pane();
        let terminal = self
            .terminal_panes
            .iter()
            .find(|(_, view)| view.read(cx).focus().is_focused(window))
            .map(|(id, _)| id.as_str());
        let current = terminal
            .or(if self.file_focus && self.files.visible {
                editor
            } else {
                None
            })
            .unwrap_or(chat);
        let target = {
            let positions = self.pane_bounds.borrow();
            let Some(origin) = positions.get(current) else {
                return;
            };
            positions
                .iter()
                .filter(|(id, _)| id.as_str() != current)
                .filter_map(|(id, bounds)| {
                    let delta = bounds.center() - origin.center();
                    let (along, across) = if direction == Direction::Right {
                        (delta.x, delta.y)
                    } else {
                        (delta.y, delta.x)
                    };
                    let along = f32::from(along) * if before { -1. } else { 1. };
                    (along > 0.).then_some((id, along + 2. * f32::from(across).abs()))
                })
                .min_by(|left, right| left.1.total_cmp(&right.1).then_with(|| left.0.cmp(right.0)))
                .map(|(id, _)| id.clone())
        };
        let Some(target) = target else { return };
        if self
            .nav
            .layout(chat)
            .is_some_and(|layout| layout.is_editor(&target))
        {
            self.focus_editor_group(Some(&target), cx);
            if let Some(input) = self.active_editor() {
                input.read(cx).focus_handle().focus(window, cx);
            } else {
                self.focus.focus(window, cx);
            }
        } else if let Some(terminal) = self.terminal_panes.get(&target) {
            self.file_focus = false;
            terminal.read(cx).focus().focus(window, cx);
        } else {
            self.focus_pane(&target, cx);
            self.composer.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn move_sash(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.sash_drag.as_ref() else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.sash_drag = None;
            self.queue_layout_save(cx);
            return;
        }
        let Some(layout) = self
            .requested_session
            .as_deref()
            .and_then(|id| self.nav.layout_mut(id))
        else {
            return;
        };
        let position = if drag.direction == Direction::Right {
            event.position.x
        } else {
            event.position.y
        };
        let delta = f32::from(position - drag.position) / drag.extent;
        if layout.resize(&drag.group, drag.index, drag.first, drag.second, delta) {
            cx.notify();
        }
    }
}

fn drop_edge(bounds: Bounds<Pixels>, window: &Window) -> Option<(Direction, bool)> {
    if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
        return None;
    }
    let position = window.mouse_position() - bounds.origin;
    let x = f32::from(position.x) / f32::from(bounds.size.width);
    let y = f32::from(position.y) / f32::from(bounds.size.height);
    [
        (x, Direction::Right, true),
        (1. - x, Direction::Right, false),
        (y, Direction::Down, true),
        (1. - y, Direction::Down, false),
    ]
    .into_iter()
    .min_by(|left, right| left.0.total_cmp(&right.0))
    .map(|(_, direction, before)| (direction, before))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_nested_workspaces_and_retains_surviving_proportions() {
        let saved = serde_json::json!({"type":"split","id":"group","dir":"right","sizes":[0.2,0.3,0.5],"children":[
            {"type":"leaf","id":"session-a"}, {"type":"leaf","id":"editor"}, {"type":"leaf","id":"session-b"}
        ]});
        let layout = serde_json::from_value::<Pane>(saved)
            .unwrap()
            .retain(&mut |id| id != "editor")
            .unwrap();
        let Pane::Split {
            children, sizes, ..
        } = layout
        else {
            panic!("expected two surviving panes")
        };
        assert_eq!(children[0].first_leaf(), "session-a");
        assert_eq!(children[1].first_leaf(), "session-b");
        assert!((sizes[0] - 2. / 7.).abs() < 0.0001);
        assert!((sizes[1] - 5. / 7.).abs() < 0.0001);
    }

    #[test]
    fn splitting_resizing_and_closing_preserve_the_other_panes() {
        let mut layout = Pane::leaf("a".into());
        assert!(layout.insert_at("a", Pane::leaf("b".into()), Direction::Right, false));
        assert!(layout.insert_at("b", Pane::leaf("c".into()), Direction::Down, false));
        let Pane::Split { id, .. } = &layout else {
            panic!("expected split")
        };
        assert!(layout.resize(&id.clone(), 0, 0.5, 0.5, 2.));
        let layout = layout.retain(&mut |id| id != "b").unwrap();
        let Pane::Split {
            children, sizes, ..
        } = layout
        else {
            panic!("expected split")
        };
        assert_eq!(children[1].first_leaf(), "c");
        assert!((sizes[0] - 0.92).abs() < 0.0001);
    }
}
