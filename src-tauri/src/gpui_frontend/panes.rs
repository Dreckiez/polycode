use std::{cell::Cell, rc::Rc};

use super::theme::rgb;
use gpui::{
    canvas, div, prelude::*, px, Context, CursorStyle, Div, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels,
};
use serde::{Deserialize, Serialize};

use super::Workspace;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Direction {
    Right,
    Down,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Pane {
    Leaf {
        id: String,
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
        Self::Leaf { id }
    }

    pub(super) fn contains(&self, target: &str) -> bool {
        match self {
            Self::Leaf { id } => id == target,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(target)),
        }
    }

    pub(super) fn leaves(&self, out: &mut Vec<String>) {
        match self {
            Self::Leaf { id } => out.push(id.clone()),
            Self::Split { children, .. } => {
                for child in children {
                    child.leaves(out);
                }
            }
        }
    }

    pub(super) fn first_leaf(&self) -> &str {
        match self {
            Self::Leaf { id } => id,
            Self::Split { children, .. } => children[0].first_leaf(),
        }
    }

    /// Keep the surviving panes in the original order and preserve their
    /// relative sizes. The stored snapshot itself is owned by the workspace.
    pub(super) fn retain(self, keep: &mut impl FnMut(&str) -> bool) -> Option<Self> {
        match self {
            Self::Leaf { ref id } => keep(id).then_some(self),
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

    pub(super) fn split_at(&mut self, target: &str, new_id: String, direction: Direction) -> bool {
        match self {
            Self::Leaf { id } if id == target => {
                *self = Self::Split {
                    id: uuid::Uuid::new_v4().to_string(),
                    dir: direction,
                    children: vec![Self::leaf(id.clone()), Self::leaf(new_id)],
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
                    sizes.insert(index + 1, half);
                    children.insert(index + 1, Self::leaf(new_id));
                    true
                } else {
                    children[index].split_at(target, new_id, direction)
                }
            }
        }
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

impl Workspace {
    pub(super) fn workspace_panes(&mut self, cx: &mut Context<Self>) -> Div {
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
            return div().size_full().child(
                div()
                    .id(format!("pane-{id}"))
                    .size_full()
                    .child(self.transcript(id, closable, cx)),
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
        assert!(layout.split_at("a", "b".into(), Direction::Right));
        assert!(layout.split_at("b", "c".into(), Direction::Down));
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
