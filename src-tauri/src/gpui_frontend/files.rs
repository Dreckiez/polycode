use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    div, img, point, prelude::*, px, rgb, size, Bounds, Context, Div, Entity, ImgResourceLoader,
    MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, RenderImage, ScrollWheelEvent,
    Size, Window,
};

use super::{control, Workspace};
use crate::fs::{self, DirEntry};

#[derive(Default)]
pub(super) struct Files {
    pub(super) visible: bool,
    directory: String,
    entries: Vec<DirEntry>,
    preview_path: Option<String>,
    content: Option<String>,
    image: Option<Entity<Image>>,
}

impl Files {
    pub(super) fn close(&mut self) {
        self.visible = false;
        if self.image.take().is_some() {
            self.preview_path = None;
        }
    }
}

impl Workspace {
    pub(super) fn toggle_files(&mut self, cx: &mut Context<Self>) {
        self.files.visible = !self.files.visible;
        if self.files.visible {
            self.show_notes = false;
            self.beside = false;
            if self.files.directory.is_empty() {
                self.list_directory(self.project.clone(), cx);
            }
        } else {
            self.files.close();
        }
        cx.notify();
    }

    fn list_directory(&mut self, path: String, cx: &mut Context<Self>) {
        self.files.directory = path.clone();
        self.files.entries.clear();
        self.files.preview_path = None;
        self.files.content = None;
        self.files.image = None;
        self.request(
            move |_| Ok((fs::list_dir(path.clone())?, path)),
            |this, (entries, path), _| {
                if this.files.directory == path {
                    this.files.entries =
                        entries.into_iter().filter(|entry| !entry.ignored).collect();
                }
            },
            cx,
        );
    }

    fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.files.preview_path = Some(path.clone());
        self.files.content = None;
        self.files.image = None;
        let extension = Path::new(&path).extension().and_then(|ext| ext.to_str());
        if extension.is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg"
            )
        }) {
            self.files.image = Some(cx.new(|cx| Image::new(PathBuf::from(path), cx)));
            cx.notify();
        } else {
            self.request(
                move |_| {
                    let content = tauri::async_runtime::block_on(fs::read_text_file(path.clone()));
                    Ok((path, content))
                },
                |this, (path, content), _| {
                    if this.files.preview_path.as_ref() == Some(&path) {
                        match content {
                            Ok(content) => this.files.content = Some(content),
                            Err(error) => this.error = Some(error),
                        }
                    }
                },
                cx,
            );
        }
    }

    pub(super) fn files_view(&self, cx: &mut Context<Self>) -> Div {
        let parent = (self.files.directory != self.project)
            .then(|| {
                Path::new(&self.files.directory)
                    .parent()
                    .map(fs::path_to_js)
            })
            .flatten();
        let rows = self.files.entries.iter().enumerate().map(|(index, entry)| {
            let path = entry.path.clone();
            let directory = entry.is_dir;
            control(("file", index))
                .w_full()
                .truncate()
                .child(if directory {
                    format!("{}/", entry.name)
                } else {
                    entry.name.clone()
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if directory {
                        this.list_directory(path.clone(), cx);
                    } else {
                        this.open_file(path.clone(), cx);
                    }
                }))
        });
        let path = self
            .files
            .preview_path
            .as_ref()
            .unwrap_or(&self.files.directory)
            .clone();
        let reveal = control("reveal-file")
            .child("Reveal in File Explorer")
            .on_click(cx.listener(move |this, _, _, cx| {
                let path = path.clone();
                this.request(
                    move |_| tauri::async_runtime::block_on(fs::reveal_path(path)),
                    |_, (), _| {},
                    cx,
                );
            }));
        div()
            .size_full()
            .flex()
            .min_h_0()
            .child(
                div()
                    .id("files")
                    .overflow_y_scroll()
                    .w(px(215.))
                    .flex_shrink_0()
                    .p_2()
                    .border_r_1()
                    .border_color(rgb(0x303030))
                    .when_some(parent, |view, parent| {
                        view.child(control("parent-folder").child("Parent folder").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.list_directory(parent.clone(), cx)
                            }),
                        ))
                    })
                    .children(rows),
            )
            .child(
                div()
                    .min_w_0()
                    .min_h_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_2()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div().min_w_0().truncate().child(
                                    self.files
                                        .preview_path
                                        .clone()
                                        .unwrap_or_else(|| self.files.directory.clone()),
                                ),
                            )
                            .child(reveal),
                    )
                    .when_some(self.files.image.as_ref(), |view, image| {
                        view.child(div().flex_1().min_h_0().child(image.clone()))
                    })
                    .when_some(self.files.content.as_ref(), |view, content| {
                        view.child(
                            div()
                                .id("text-preview")
                                .overflow_scroll()
                                .flex_1()
                                .min_h_0()
                                .p_3()
                                .font_family("Cascadia Mono")
                                .text_sm()
                                .whitespace_nowrap()
                                .child(content.clone()),
                        )
                    }),
            )
    }
}

pub(super) struct Image {
    path: PathBuf,
    bitmap: Option<Arc<RenderImage>>,
    view: Bounds<Pixels>,
    scale: f32,
    offset: Point<Pixels>,
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
}

impl Image {
    fn new(path: PathBuf, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Some(bitmap) = this.bitmap.take() {
                cx.drop_image(bitmap, None);
            }
            cx.remove_asset::<ImgResourceLoader>(&this.path.clone().into());
        })
        .detach();
        Self {
            path,
            bitmap: None,
            view: Bounds::default(),
            scale: 1.,
            offset: Point::default(),
            drag: None,
        }
    }

    fn image_size(&self) -> Size<Pixels> {
        let Some(bitmap) = &self.bitmap else {
            return Size::default();
        };
        let natural = bitmap.size(0);
        let w = (natural.width.0 as f32).max(1.);
        let h = (natural.height.0 as f32).max(1.);
        let ratio = (f32::from(self.view.size.width) / w)
            .min(f32::from(self.view.size.height) / h)
            .min(1.);
        size(px(w * ratio * self.scale), px(h * ratio * self.scale))
    }

    fn clamp_offset(&mut self) {
        let image = self.image_size();
        let x = ((image.width - self.view.size.width) / 2.).max(px(0.));
        let y = ((image.height - self.view.size.height) / 2.).max(px(0.));
        self.offset = point(self.offset.x.clamp(-x, x), self.offset.y.clamp(-y, y));
    }
}

impl Render for Image {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let resource = self.path.clone().into();
        let mut failed = false;
        if self.bitmap.is_none() {
            match window.use_asset::<ImgResourceLoader>(&resource, cx) {
                Some(Ok(bitmap)) => self.bitmap = Some(bitmap),
                Some(Err(_)) => failed = true,
                None => {}
            }
        }
        let image = self.image_size();
        let center = self.view.center() - self.view.origin;
        let origin = center + self.offset - point(image.width / 2., image.height / 2.);
        let entity = cx.entity();
        div()
            .id("image-preview")
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x111111))
            .child(
                gpui::canvas(
                    move |bounds, _, cx| {
                        entity.update(cx, |this, cx| {
                            if this.view != bounds {
                                this.view = bounds;
                                this.clamp_offset();
                                cx.notify();
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                if this.bitmap.is_none() {
                    return;
                }
                let delta = f32::from(event.delta.pixel_delta(px(16.)).y);
                let next = (this.scale * (delta * 0.012).exp()).clamp(1., 8.);
                let cursor = event.position - this.view.center();
                let ratio = next / this.scale;
                this.offset = cursor
                    - point(
                        (cursor.x - this.offset.x) * ratio,
                        (cursor.y - this.offset.y) * ratio,
                    );
                this.scale = next;
                this.clamp_offset();
                cx.stop_propagation();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    if this.scale > 1. {
                        this.drag = Some((event.position, this.offset));
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some((start, offset)) = this.drag {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.offset = offset + (event.position - start);
                        this.clamp_offset();
                        cx.notify();
                    } else {
                        this.drag = None;
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
            .when_some(self.bitmap.clone(), |view, bitmap| {
                view.child(
                    img(bitmap)
                        .absolute()
                        .left(origin.x)
                        .top(origin.y)
                        .w(image.width)
                        .h(image.height),
                )
            })
            .when(failed, |view| {
                view.child(div().p_4().child("Could not open this image"))
            })
    }
}
