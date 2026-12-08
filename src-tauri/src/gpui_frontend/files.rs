use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::theme::rgb;
use gpui::{
    anchored, deferred, div, img, point, prelude::*, px, size, Bounds, ClipboardItem, Context, Div,
    Entity, ImgResourceLoader, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point,
    PromptLevel, Render, RenderImage, ScrollWheelEvent, Size, Window,
};
use serde::{Deserialize, Serialize};

use super::{
    control,
    explorer::{contains, Target},
    input::Input,
    navigation::project_name,
    panes::{Direction, Pane, Surface},
    Workspace,
};
use crate::fs::{self, DirEntry};
use tauri_plugin_opener::OpenerExt;

#[derive(Default)]
pub(super) struct Files {
    pub(super) visible: bool,
    root: Option<String>,
    folders: HashMap<String, Vec<DirEntry>>,
    expanded: HashSet<String>,
    tabs: Vec<FileTab>,
    active: Option<String>,
    standalone: FileGroup,
    groups: BTreeMap<String, FileGroup>,
    next_read: u64,
    folder_reads: HashMap<String, u64>,
    locations: HashMap<String, (usize, usize)>,
}

struct FileTab {
    path: String,
    content: FileContent,
}

enum FileContent {
    Unloaded,
    Loading(u64),
    Error(String),
    Image(Option<Entity<Image>>),
    Text {
        input: Entity<Input>,
        saved: String,
        crlf: bool,
        saving: bool,
    },
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct EditorState {
    pub(super) paths: Vec<String>,
    pub(super) active: Option<String>,
    pub(super) visible: bool,
    pub(super) expanded: Vec<String>,
    pub(super) standalone: Option<FileGroup>,
    pub(super) groups: BTreeMap<String, FileGroup>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct FileGroup {
    pub(super) paths: Vec<String>,
    pub(super) active: Option<String>,
}

#[derive(Clone)]
struct DragFile {
    project: String,
    group: Option<String>,
    path: String,
}

#[derive(Clone)]
pub(super) struct TabMenu {
    project: String,
    group: Option<String>,
    path: String,
    position: Point<Pixels>,
}

impl Render for DragFile {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .p_2()
            .bg(rgb(0x303030))
            .child(project_name(&self.path))
    }
}

impl FileGroup {
    fn open(&mut self, path: String) {
        if !self.paths.contains(&path) {
            self.paths.push(path.clone());
        }
        self.active = Some(path);
    }

    fn close(&mut self, path: &str) -> bool {
        let Some(index) = self.paths.iter().position(|entry| entry == path) else {
            return false;
        };
        self.paths.remove(index);
        if self.active.as_deref() == Some(path) {
            self.active = self.paths.get(index).or_else(|| self.paths.last()).cloned();
        }
        true
    }

    fn normalize(&mut self) {
        let mut seen = HashSet::new();
        self.paths
            .retain(|path| !path.trim().is_empty() && seen.insert(path.clone()));
        if self.active.as_ref().is_none_or(|path| !seen.contains(path)) {
            self.active = self.paths.first().cloned();
        }
    }
}

impl FileTab {
    fn dirty(&self, cx: &gpui::App) -> bool {
        matches!(&self.content, FileContent::Text { input, saved, .. } if input.read(cx).text() != saved)
    }
}

impl Files {
    pub(super) fn reload_clean(&mut self, cx: &gpui::App) {
        for tab in &mut self.tabs {
            if !tab.dirty(cx) {
                tab.content = FileContent::Unloaded;
            }
        }
    }
    pub(super) fn state(&self) -> EditorState {
        let mut expanded: Vec<_> = self.expanded.iter().cloned().collect();
        expanded.sort();
        EditorState {
            paths: self.tabs.iter().map(|tab| tab.path.clone()).collect(),
            active: self.active.clone(),
            visible: self.visible,
            expanded,
            standalone: Some(self.standalone.clone()),
            groups: self.groups.clone(),
        }
    }

    pub(super) fn restore(state: EditorState) -> Self {
        let mut seen = HashSet::new();
        let mut standalone = state.standalone.unwrap_or_else(|| FileGroup {
            paths: state.paths.clone(),
            active: state.active.clone(),
        });
        standalone.normalize();
        let mut groups = state.groups;
        for group in groups.values_mut() {
            group.normalize();
        }
        let tabs: Vec<_> = state
            .paths
            .into_iter()
            .chain(standalone.paths.iter().cloned())
            .chain(
                groups
                    .values()
                    .flat_map(|group| group.paths.iter().cloned()),
            )
            .filter(|path| !path.trim().is_empty() && seen.insert(path.clone()))
            .map(|path| FileTab {
                path,
                content: FileContent::Unloaded,
            })
            .collect();
        let active = state
            .active
            .filter(|path| seen.contains(path))
            .or_else(|| tabs.first().map(|tab| tab.path.clone()));
        let visible = active.is_some() && state.visible;
        Self {
            tabs,
            active,
            visible,
            standalone,
            groups,
            expanded: state.expanded.into_iter().collect(),
            ..Self::default()
        }
    }
    fn group(&self, id: Option<&str>) -> Option<&FileGroup> {
        match id {
            Some(id) => self.groups.get(id),
            None => Some(&self.standalone),
        }
    }

    fn group_mut(&mut self, id: Option<&str>) -> Option<&mut FileGroup> {
        match id {
            Some(id) => self.groups.get_mut(id),
            None => Some(&mut self.standalone),
        }
    }

    pub(super) fn retire_group(&mut self, id: &str) {
        if let Some(group) = self.groups.remove(id) {
            for path in group.paths {
                if !self
                    .groups
                    .values()
                    .any(|other| other.paths.contains(&path))
                {
                    self.standalone.open(path);
                }
            }
        }
    }

    pub(super) fn prepare_groups(&mut self, ids: &[String]) {
        let mut seen = HashSet::new();
        for id in ids {
            let group = self
                .groups
                .entry(id.clone())
                .or_insert_with(|| std::mem::take(&mut self.standalone));
            group.paths.retain(|path| seen.insert(path.clone()));
            group.normalize();
        }
    }

    pub(super) fn carry_standalone_into(&mut self, id: String) {
        self.groups.insert(id, std::mem::take(&mut self.standalone));
    }

    fn tab(&self, path: &str) -> Option<&FileTab> {
        self.tabs.iter().find(|tab| tab.path == path)
    }

    fn reference_count(&self, path: &str) -> usize {
        std::iter::once(&self.standalone)
            .chain(self.groups.values())
            .filter(|group| group.paths.iter().any(|file| file == path))
            .count()
    }

    fn active(&self) -> Option<&FileTab> {
        self.tab(self.active.as_deref()?)
    }

    pub(super) fn has_dirty_tree(&self, path: &str, cx: &gpui::App) -> bool {
        self.tabs
            .iter()
            .any(|tab| contains(path, &tab.path) && tab.dirty(cx))
    }

    pub(super) fn has_unsaved_work(&self, cx: &gpui::App) -> bool {
        self.tabs.iter().any(|tab| {
            tab.dirty(cx) || matches!(tab.content, FileContent::Text { saving: true, .. })
        })
    }

    pub(super) fn has_save_in_tree(&self, path: &str) -> bool {
        self.tabs.iter().any(|tab| {
            contains(path, &tab.path)
                && matches!(tab.content, FileContent::Text { saving: true, .. })
        })
    }

    pub(super) fn remove_tree(&mut self, path: &str, cx: &gpui::App) {
        self.tabs
            .retain(|tab| !contains(path, &tab.path) || tab.dirty(cx));
        self.expanded.retain(|folder| !contains(path, folder));
        self.folders.retain(|folder, _| !contains(path, folder));
        self.folder_reads
            .retain(|folder, _| !contains(path, folder));
        for group in std::iter::once(&mut self.standalone).chain(self.groups.values_mut()) {
            group
                .paths
                .retain(|path| self.tabs.iter().any(|tab| &tab.path == path));
            group.normalize();
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| !self.tabs.iter().any(|tab| &tab.path == active))
        {
            self.active = self.tabs.last().map(|tab| tab.path.clone());
            self.visible &= self.active.is_some();
        }
    }

    pub(super) fn relocate_tree(&mut self, old: &str, new: &str, cx: &mut Context<Workspace>) {
        let changed = |path: &str| super::explorer::relocated_path(path, old, new);
        let moved: HashSet<_> = self
            .tabs
            .iter()
            .filter_map(|tab| changed(&tab.path))
            .collect();
        self.tabs
            .retain(|tab| !moved.contains(&tab.path) || contains(old, &tab.path) || tab.dirty(cx));
        for tab in &mut self.tabs {
            if let Some(path) = changed(&tab.path) {
                tab.path = path.clone();
                match &mut tab.content {
                    FileContent::Text { input, .. } => {
                        input.update(cx, |input, cx| input.change_path(path, cx))
                    }
                    _ => tab.content = FileContent::Unloaded,
                }
            }
        }
        if let Some(path) = self.active.as_ref().and_then(|path| changed(path)) {
            self.active = Some(path);
        }
        for group in std::iter::once(&mut self.standalone).chain(self.groups.values_mut()) {
            for path in &mut group.paths {
                if let Some(new) = changed(path) {
                    *path = new;
                }
            }
            if let Some(path) = group.active.as_ref().and_then(|path| changed(path)) {
                group.active = Some(path);
            }
            group.normalize();
        }
        for old_folder in self.expanded.iter().cloned().collect::<Vec<_>>() {
            if let Some(folder) = changed(&old_folder) {
                self.expanded.remove(&old_folder);
                self.expanded.insert(folder);
            }
        }
        self.folders.retain(|folder, _| !contains(old, folder));
        self.folder_reads.retain(|folder, _| !contains(old, folder));
    }
}

#[cfg(test)]
mod editor_group_tests {
    use super::*;

    #[test]
    fn old_workspace_state_keeps_its_tabs_when_an_editor_pane_is_restored() {
        let saved: EditorState = serde_json::from_value(serde_json::json!({
            "paths": ["C:/repo/one.rs", "C:/repo/two.rs"],
            "active": "C:/repo/two.rs",
            "visible": true
        }))
        .unwrap();
        let mut files = Files::restore(saved);
        files.prepare_groups(&["editor".to_owned()]);
        assert_eq!(files.group(Some("editor")).unwrap().paths.len(), 2);
        assert_eq!(
            files.group(Some("editor")).unwrap().active.as_deref(),
            Some("C:/repo/two.rs")
        );
        assert!(files.standalone.paths.is_empty());
    }

    #[test]
    fn retiring_a_group_retains_its_buffers_and_other_groups() {
        let mut files = Files::restore(EditorState {
            groups: BTreeMap::from([
                (
                    "left".to_owned(),
                    FileGroup {
                        paths: vec!["one.rs".into(), "two.rs".into()],
                        active: Some("one.rs".into()),
                    },
                ),
                (
                    "right".to_owned(),
                    FileGroup {
                        paths: vec!["two.rs".into(), "three.rs".into()],
                        active: Some("three.rs".into()),
                    },
                ),
            ]),
            ..EditorState::default()
        });
        files.retire_group("left");
        let restored = Files::restore(files.state());
        assert_eq!(restored.standalone.paths, ["one.rs"]);
        assert_eq!(
            restored.group(Some("right")).unwrap().active.as_deref(),
            Some("three.rs")
        );
        assert_eq!(restored.tabs.len(), 3);
    }
}

impl Workspace {
    pub(super) fn ensure_directory(&mut self, cx: &mut Context<Self>) {
        if self.files.root.as_ref() != Some(&self.project) {
            self.files.root = Some(self.project.clone());
            self.load_folder(self.project.clone(), cx);
            for path in self.files.expanded.iter().cloned().collect::<Vec<_>>() {
                self.load_folder(path, cx);
            }
        }
    }

    fn load_folder(&mut self, path: String, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let request_id = self.next_folder_request;
        self.next_folder_request = self.next_folder_request.wrapping_add(1);
        self.files.folder_reads.insert(path.clone(), request_id);
        self.request(
            move |_| Ok((fs::list_dir(path.clone())?, path)),
            move |this, (entries, path), _| {
                if let Some(files) = this.project_files_mut(&project) {
                    if files.folder_reads.get(&path) != Some(&request_id) {
                        return;
                    }
                    files.folder_reads.remove(&path);
                    files.folders.insert(
                        path,
                        entries.into_iter().filter(|entry| !entry.ignored).collect(),
                    );
                }
            },
            cx,
        );
    }

    pub(super) fn refresh_files(&mut self, cx: &mut Context<Self>) {
        self.files.folders.clear();
        let paths: Vec<_> = self.files.expanded.iter().cloned().collect();
        self.load_folder(self.project.clone(), cx);
        for path in paths {
            self.load_folder(path, cx);
        }
    }

    pub(super) fn expand_to_file(&mut self, path: &str, directory: bool, cx: &mut Context<Self>) {
        let root = fs::expand_home(&self.project);
        let path = fs::expand_home(path);
        let folder = if directory {
            Some(path.as_path())
        } else {
            path.parent()
        };
        for directory in folder
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|directory| {
                let path = fs::path_to_js(directory);
                contains(&self.project, &path) && !root.eq(directory)
            })
        {
            self.files.expanded.insert(fs::path_to_js(directory));
        }
        self.refresh_files(cx);
    }

    fn toggle_folder(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.files.expanded.remove(&path) {
            self.files.expanded.insert(path.clone());
            if !self.files.folders.contains_key(&path) {
                self.load_folder(path, cx);
            }
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn file_tree(&self, cx: &mut Context<Self>) -> Div {
        let mut rows = Vec::new();
        if let Some(root) = self.files.root.as_deref() {
            self.file_rows(root, 0, &mut rows, cx);
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .h(px(30.))
                    .items_center()
                    .px_2()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(super::theme::font_px(11.))
                            .text_color(rgb(0x9b9b9b))
                            .child(project_name(&self.project)),
                    )
                    .child(
                        control("refresh-files")
                            .p_1()
                            .child("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_files(cx))),
                    )
                    .child(
                        control("file-root-menu")
                            .p_1()
                            .aria_label("Project file actions")
                            .child("⋯")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.explorer.show(Target {
                                    path: this.project.clone(),
                                    directory: true,
                                    root: true,
                                });
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("project-files")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb_2()
                    .children(rows),
            )
    }

    fn file_rows(
        &self,
        folder: &str,
        depth: usize,
        rows: &mut Vec<gpui::Stateful<Div>>,
        cx: &mut Context<Self>,
    ) {
        let Some(entries) = self.files.folders.get(folder) else {
            return;
        };
        for entry in entries {
            let is_open = self.files.expanded.contains(&entry.path);
            let path = entry.path.clone();
            let reveal = path.clone();
            let is_dir = entry.is_dir;
            let icon = if is_dir {
                if is_open {
                    "⌄"
                } else {
                    "›"
                }
            } else {
                "·"
            };
            rows.push(
                control(format!("tree-{}", entry.path))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded_none()
                    .pl(px((depth * 13 + 11) as f32))
                    .pr_2()
                    .py_1()
                    .text_size(super::theme::font_px(12.))
                    .when(
                        self.files.visible && self.files.active.as_ref() == Some(&path),
                        |row| row.bg(rgb(0x282828)),
                    )
                    .child(div().w(px(12.)).text_color(rgb(0x929292)).child(icon))
                    .child(div().truncate().flex_1().child(entry.name.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            this.toggle_folder(path.clone(), cx);
                        } else {
                            this.open_file(path.clone(), cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, _, cx| {
                            this.explorer.show(Target {
                                path: reveal.clone(),
                                directory: is_dir,
                                root: false,
                            });
                            cx.notify();
                        }),
                    ),
            );
            if is_dir && is_open {
                self.file_rows(&entry.path, depth + 1, rows, cx);
            }
        }
    }

    pub(super) fn reveal_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.explorer.close_overlay();
        self.request(
            move |_| tauri::async_runtime::block_on(fs::reveal_path(path)),
            |_, (), _| {},
            cx,
        );
    }

    pub(super) fn preview_attachment(&mut self, path: String, cx: &mut Context<Self>) {
        if has_image_preview(&path) {
            self.attachment_preview = Some(cx.new(|cx| Image::new(PathBuf::from(path), cx)));
            cx.notify();
        } else {
            self.open_file(path, cx);
        }
    }

    pub(super) fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.show_notes = false;
        self.beside = false;
        self.nav.close_overlays();
        self.settings_open = false;
        self.current_diff = None;
        if let Some(group) = self.ensure_editor_pane() {
            self.files.groups.insert(group, FileGroup::default());
        }
        let ids = self.editor_panes();
        self.files.prepare_groups(&ids);
        let group = ids
            .into_iter()
            .find(|id| {
                self.files
                    .group(Some(id))
                    .is_some_and(|group| group.paths.contains(&path))
            })
            .or_else(|| self.active_editor_pane().map(str::to_owned));
        if group.is_some() {
            self.files.standalone.close(&path);
        }
        self.select_file(group.as_deref(), path, cx);
    }

    pub(super) fn open_file_at(
        &mut self,
        path: String,
        location: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        if let Some(location) = location {
            self.files.locations.insert(path.clone(), location);
        }
        self.open_file(path, cx);
    }

    fn select_file(&mut self, group: Option<&str>, path: String, cx: &mut Context<Self>) {
        let Some(tabs) = self.files.group_mut(group) else {
            return;
        };
        if tabs.active.as_ref() != Some(&path) {
            self.editor_search = None;
        }
        tabs.open(path);
        self.focus_editor_group(group, cx);
        self.queue_layout_save(cx);
    }

    pub(super) fn split_editor_group(
        &mut self,
        from: &str,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(layout) = self
            .requested_session
            .as_deref()
            .and_then(|chat| self.nav.layout_mut(chat))
        else {
            return;
        };
        if !layout.is_editor(from) {
            return;
        }
        let pane = Pane::surface(Surface::Editor);
        let id = pane.first_leaf().to_owned();
        if layout.insert_at(from, pane, direction, false) {
            self.files.groups.insert(id.clone(), FileGroup::default());
            self.focus_editor_group(Some(&id), cx);
            self.focus.focus(window, cx);
            self.queue_layout_save(cx);
        }
    }

    fn move_file_tab(
        &mut self,
        dragged: &DragFile,
        group: Option<&str>,
        before: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if dragged.project != self.project || self.files.group(group).is_none() {
            return;
        }
        let visible = self.editor_panes();
        if [dragged.group.as_deref(), group]
            .into_iter()
            .flatten()
            .any(|id| !visible.iter().any(|pane| pane == id))
        {
            return;
        }
        if before == Some(dragged.path.as_str()) {
            return;
        }
        let same_group = dragged.group.as_deref() == group;
        if same_group && before.is_none() {
            return;
        }
        if self
            .files
            .group_mut(dragged.group.as_deref())
            .is_some_and(|tabs| tabs.close(&dragged.path))
        {
            if let Some(tabs) = self.files.group_mut(group) {
                let mut position = tabs
                    .paths
                    .iter()
                    .position(|path| Some(path.as_str()) == before)
                    .unwrap_or(tabs.paths.len());
                if let Some(existing) = tabs.paths.iter().position(|path| path == &dragged.path) {
                    tabs.paths.remove(existing);
                    if existing < position {
                        position -= 1;
                    }
                }
                tabs.paths.insert(position, dragged.path.clone());
            }
            self.editor_search = None;
            self.select_file(group, dragged.path.clone(), cx);
        }
    }

    pub(super) fn focus_editor_group(&mut self, group: Option<&str>, cx: &mut Context<Self>) {
        let changed = self.active_editor_pane() != group;
        if let Some(group) = group {
            if !self
                .requested_session
                .as_deref()
                .is_some_and(|chat| self.nav.select_editor(chat, group))
            {
                return;
            }
        } else if self.requested_session.is_some() {
            return;
        }
        if changed {
            self.editor_search = None;
            self.queue_layout_save(cx);
        }
        self.files.visible = true;
        self.file_focus = true;
        self.load_active_file(cx);
        cx.notify();
    }

    pub(super) fn load_active_file(&mut self, cx: &mut Context<Self>) {
        let ids = self.editor_panes();
        self.files.prepare_groups(&ids);
        let focus = self.active_editor_pane().map(str::to_owned);
        let standalone = self.requested_session.is_none() && self.files.visible;
        self.files.visible =
            !ids.is_empty() || (standalone && self.files.standalone.active.is_some());
        self.files.active = if self.files.visible {
            self.files
                .group(focus.as_deref())
                .and_then(|group| group.active.clone())
        } else {
            None
        };
        let paths: Vec<_> = if standalone {
            self.files.active.iter().cloned().collect()
        } else {
            ids.iter()
                .filter_map(|id| self.files.group(Some(id))?.active.clone())
                .collect()
        };
        for tab in &mut self.files.tabs {
            if !paths.contains(&tab.path) {
                if let FileContent::Image(image) = &mut tab.content {
                    *image = None;
                }
            }
        }
        for path in paths {
            self.load_open_file(path, cx);
        }
    }

    fn load_open_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.files.next_read += 1;
        let read = self.files.next_read;
        let current = self.files.tabs.iter_mut().find(|tab| tab.path == path);
        if let Some(current) = current {
            if let FileContent::Text { input, .. } = &current.content {
                if let Some((line, column)) = self.files.locations.remove(&path) {
                    input.update(cx, |input, cx| input.select_location(line, column, cx));
                }
            } else if matches!(
                current.content,
                FileContent::Error(_) | FileContent::Image(_)
            ) {
                self.files.locations.remove(&path);
            }
            if let FileContent::Image(image) = &mut current.content {
                if image.is_none() {
                    *image = Some(cx.new(|cx| Image::new(PathBuf::from(&path), cx)));
                }
            }
            if !matches!(current.content, FileContent::Unloaded) {
                cx.notify();
                return;
            }
            current.content = FileContent::Loading(read);
        } else {
            self.files.tabs.push(FileTab {
                path: path.clone(),
                content: FileContent::Loading(read),
            });
        }
        if has_image_preview(&path) {
            self.files.locations.remove(&path);
            let image = cx.new(|cx| Image::new(PathBuf::from(&path), cx));
            if let Some(tab) = self.files.tabs.iter_mut().find(|tab| tab.path == path) {
                tab.content = FileContent::Image(Some(image));
            }
            cx.notify();
            return;
        }
        let project = self.project.clone();
        self.request(
            move |_| {
                let content = tauri::async_runtime::block_on(fs::read_text_file(path.clone()));
                Ok((path, content))
            },
            move |this, (path, content), cx| {
                if let Some(files) = this.project_files_mut(&project) {
                    if let Some(tab) = files.tabs.iter_mut().find(|tab| {
                        tab.path == path
                            && matches!(tab.content, FileContent::Loading(active) if active == read)
                    }) {
                        let location = files.locations.remove(&path);
                        tab.content = match content {
                            Ok(content) => {
                                let crlf = content.contains("\r\n")
                                    && !content.replace("\r\n", "").contains('\n');
                                let saved = if crlf {
                                    content.replace("\r\n", "\n")
                                } else {
                                    content
                                };
                                let input =
                                    cx.new(|cx| Input::new_file(path.clone(), saved.clone(), cx));
                                if let Some((line, column)) = location {
                                    input.update(cx, |input, cx| {
                                        input.select_location(line, column, cx)
                                    });
                                }
                                cx.observe(&input, |view, input, cx| {
                                    view.editor_document_changed(&input, cx);
                                    cx.notify();
                                })
                                .detach();
                                FileContent::Text {
                                    input,
                                    saved,
                                    crlf,
                                    saving: false,
                                }
                            }
                            Err(error) => FileContent::Error(error),
                        };
                    }
                }
            },
            cx,
        );
        cx.notify();
    }

    fn request_close_file(
        &mut self,
        group: Option<&str>,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close_files(group, vec![path.to_owned()], window, cx);
    }

    fn request_close_files(
        &mut self,
        group: Option<&str>,
        paths: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        if paths.iter().any(|path| self.files.has_save_in_tree(path)) {
            self.error = Some("Wait for the file save to finish".into());
            cx.notify();
            return;
        }
        let edited = self.discarded_file_edits(group, &paths, cx);
        if edited.is_empty() {
            self.close_files(group, &paths, cx);
            return;
        }
        let project = self.project.clone();
        let group = group.map(str::to_owned);
        let description = if edited.len() == 1 {
            project_name(&edited[0].0)
        } else {
            format!("{} files have unsaved changes.", edited.len())
        };
        let prompt = window.prompt(
            PromptLevel::Warning,
            "Discard unsaved changes?",
            Some(&description),
            &["Cancel", "Discard"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if matches!(prompt.await, Ok(1)) {
                let _ = this.update(cx, |this, cx| {
                    if this.project == project
                        && !paths.iter().any(|path| this.files.has_save_in_tree(path))
                        && this
                            .discarded_file_edits(group.as_deref(), &paths, cx)
                            .iter()
                            .all(|entry| edited.contains(entry))
                    {
                        this.close_files(group.as_deref(), &paths, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn discarded_file_edits(
        &self,
        group: Option<&str>,
        paths: &[String],
        cx: &gpui::App,
    ) -> Vec<(String, Entity<Input>, u64)> {
        let Some(tabs) = self.files.group(group) else {
            return Vec::new();
        };
        paths
            .iter()
            .filter_map(|path| {
                if !tabs.paths.contains(path) || self.files.reference_count(path) != 1 {
                    return None;
                }
                let tab = self.files.tab(path)?;
                if tab.dirty(cx) {
                    if let FileContent::Text { input, .. } = &tab.content {
                        return Some((path.clone(), input.clone(), input.read(cx).revision()));
                    }
                }
                None
            })
            .collect()
    }

    fn close_files(&mut self, group: Option<&str>, paths: &[String], cx: &mut Context<Self>) {
        let Some(tabs) = self.files.group_mut(group) else {
            return;
        };
        for path in paths {
            tabs.close(path);
        }
        let unused: HashSet<_> = paths
            .iter()
            .filter(|path| self.files.reference_count(path) == 0)
            .map(String::as_str)
            .collect();
        self.files
            .tabs
            .retain(|tab| !unused.contains(tab.path.as_str()));
        self.files
            .locations
            .retain(|path, _| !unused.contains(path.as_str()));
        if self
            .files
            .active
            .as_ref()
            .is_some_and(|path| paths.contains(path))
        {
            self.editor_search = None;
        }
        self.load_active_file(cx);
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn close_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let group = self.active_editor_pane().map(str::to_owned);
        if let Some(path) = self.files.active.clone() {
            self.request_close_file(group.as_deref(), &path, window, cx);
        } else if let Some(group) = group {
            self.close_pane(&group, cx);
            self.composer.read(cx).focus_handle().focus(window, cx);
        }
    }

    pub(super) fn file_tab_menu(&self, cx: &Context<Self>) -> Option<gpui::Deferred> {
        let menu = self
            .file_tab_menu
            .as_ref()
            .filter(|menu| menu.project == self.project)?;
        if self.settings_open
            || self.show_notes
            || self.current_diff.is_some()
            || self.nav.search.is_some()
        {
            return None;
        }
        let tabs = self.files.group(menu.group.as_deref())?;
        if !tabs.paths.contains(&menu.path) {
            return None;
        }
        let open = menu.path.clone();
        let reveal = menu.path.clone();
        let close = menu.clone();
        let others = menu.clone();
        let relative = super::explorer::relative_path(&self.project, &menu.path)
            .unwrap_or_else(|| menu.path.clone());
        let copy = [
            ("Copy Path", menu.path.clone()),
            ("Copy Relative Path", relative),
            ("Copy File Name", project_name(&menu.path)),
        ];
        Some(deferred(
            anchored().position(menu.position).child(
                div()
                    .id("file-tab-menu")
                    .w(px(195.))
                    .flex()
                    .flex_col()
                    .p_1()
                    .text_xs()
                    .bg(rgb(0x232323))
                    .border_1()
                    .border_color(rgb(0x444444))
                    .rounded_md()
                    .shadow_md()
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.file_tab_menu = None;
                        cx.notify();
                    }))
                    .child(
                        control("tab-open-externally")
                            .py_1()
                            .child("Open in Default App")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.file_tab_menu = None;
                                if let Err(error) =
                                    this.backend.opener().open_path(&open, None::<&str>)
                                {
                                    this.error = Some(error.to_string());
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        control("tab-reveal-file")
                            .py_1()
                            .child("Reveal in File Explorer")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.file_tab_menu = None;
                                this.reveal_file(reveal.clone(), cx);
                            })),
                    )
                    .child(div().my_1().border_t_1().border_color(rgb(0x444444)))
                    .children(copy.into_iter().map(|(label, value)| {
                        control(format!("tab-{label}"))
                            .py_1()
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                                this.file_tab_menu = None;
                                cx.notify();
                            }))
                    }))
                    .child(div().my_1().border_t_1().border_color(rgb(0x444444)))
                    .child(
                        control("tab-close-file")
                            .py_1()
                            .child("Close")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.file_tab_menu = None;
                                this.request_close_file(
                                    close.group.as_deref(),
                                    &close.path,
                                    window,
                                    cx,
                                );
                                cx.notify();
                            })),
                    )
                    .child(if tabs.paths.len() > 1 {
                        control("tab-close-other-files")
                            .py_1()
                            .child("Close Others")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.file_tab_menu = None;
                                if let Some(tabs) = this.files.group(others.group.as_deref()) {
                                    let paths = tabs
                                        .paths
                                        .iter()
                                        .filter(|path| *path != &others.path)
                                        .cloned()
                                        .collect();
                                    this.request_close_files(
                                        others.group.as_deref(),
                                        paths,
                                        window,
                                        cx,
                                    );
                                }
                                cx.notify();
                            }))
                            .into_any_element()
                    } else {
                        div()
                            .px_3()
                            .py_1()
                            .text_color(rgb(0x777777))
                            .child("Close Others")
                            .into_any_element()
                    }),
            ),
        ))
    }

    pub(super) fn save_file(&mut self, cx: &mut Context<Self>) {
        if self.explorer.is_busy(&self.project) || self.source_control.busy(&self.project) {
            self.error = Some("Wait for the file operation to finish before saving".into());
            cx.notify();
            return;
        }
        let Some(path) = self.files.active.clone() else {
            return;
        };
        let Some(tab) = self.files.tabs.iter_mut().find(|tab| tab.path == path) else {
            return;
        };
        let FileContent::Text {
            input,
            saved,
            crlf,
            saving,
        } = &mut tab.content
        else {
            return;
        };
        let edited = input.read(cx).text().to_owned();
        if *saving || *saved == edited {
            return;
        }
        *saving = true;
        let project = self.project.clone();
        let old = if *crlf {
            saved.replace('\n', "\r\n")
        } else {
            saved.clone()
        };
        let new = if *crlf {
            edited.replace('\n', "\r\n")
        } else {
            edited.clone()
        };
        self.request(
            move |_| {
                let result = tauri::async_runtime::block_on(async {
                    if fs::read_text_file(path.clone()).await? != old {
                        return Err(
                            "This file changed on disk. The editor still has your unsaved changes."
                                .into(),
                        );
                    }
                    fs::write_text_file(path.clone(), new).await
                });
                Ok((path, result))
            },
            move |this, (path, result), _| {
                if let Some(files) = this.project_files_mut(&project) {
                    if let Some(tab) = files.tabs.iter_mut().find(|tab| tab.path == path) {
                        if let FileContent::Text { saved, saving, .. } = &mut tab.content {
                            *saving = false;
                            if result.is_ok() {
                                *saved = edited;
                            }
                        }
                    }
                }
                if let Err(error) = result {
                    this.error = Some(error);
                }
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn files_view(&self, group: Option<&str>, cx: &mut Context<Self>) -> Div {
        let tabs = self.files.group(group);
        let Some(tab) = tabs.and_then(|tabs| self.files.tab(tabs.active.as_deref()?)) else {
            let open = group.map(str::to_owned);
            let drop = open.clone();
            return div().size_full().child(
                div()
                    .id("empty-editor-group")
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .drag_over::<DragFile>(|style, _, _, _| style.bg(rgb(0x324159)))
                    .on_drop(cx.listener(move |this, file: &DragFile, _, cx| {
                        this.move_file_tab(file, drop.as_deref(), None, cx);
                    }))
                    .child(
                        control("open-file-in-empty-editor")
                            .child("Open file…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.focus_editor_group(open.as_deref(), cx);
                                this.open_file_picker(window, cx);
                            })),
                    ),
            );
        };
        let path = tab.path.clone();
        let ext_path = path.clone();
        let pane = group.map(str::to_owned);
        let tab_drop = pane.clone();
        let editor = match &tab.content {
            FileContent::Text { input, .. } => Some(input.clone()),
            _ => None,
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .capture_any_mouse_down(cx.listener(move |this, _, _, cx| {
                if !this.file_focus || this.active_editor_pane() != pane.as_deref() {
                    this.focus_editor_group(pane.as_deref(), cx);
                }
            }))
            .child(
                div()
                    .id("editor-tabs")
                    .h(px(33.))
                    .flex()
                    .items_center()
                    .overflow_x_scroll()
                    .border_b_1()
                    .border_color(rgb(0x303030))
                    .drag_over::<DragFile>(|style, _, _, _| style.bg(rgb(0x324159)))
                    .on_drop(cx.listener(move |this, file: &DragFile, _, cx| {
                        this.move_file_tab(file, tab_drop.as_deref(), None, cx);
                    }))
                    .children(
                        tabs.into_iter()
                            .flat_map(|tabs| &tabs.paths)
                            .filter_map(|path| self.files.tab(path))
                            .map(|entry| {
                                let select = entry.path.clone();
                                let close = entry.path.clone();
                                let select_group = group.map(str::to_owned);
                                let close_group = select_group.clone();
                                let drop_group = select_group.clone();
                                let menu_group = select_group.clone();
                                let target = entry.path.clone();
                                let menu_path = target.clone();
                                let active = entry.path == path;
                                let name = if entry.dirty(cx) {
                                    format!("{} •", project_name(&entry.path))
                                } else {
                                    project_name(&entry.path)
                                };
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .h_full()
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                            this.file_tab_menu = Some(TabMenu {
                                                project: this.project.clone(),
                                                group: menu_group.clone(),
                                                path: menu_path.clone(),
                                                position: event.position,
                                            });
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .drag_over::<DragFile>(|style, _, _, _| {
                                        style.border_l_1().border_color(rgb(0x53769e))
                                    })
                                    .on_drop(cx.listener(move |this, file: &DragFile, _, cx| {
                                        this.move_file_tab(
                                            file,
                                            drop_group.as_deref(),
                                            Some(&target),
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }))
                                    .when(active, |row| row.bg(rgb(0x252525)))
                                    .child(
                                        control(format!("editor-{select}"))
                                            .py_1()
                                            .truncate()
                                            .max_w(px(190.))
                                            .text_size(super::theme::font_px(12.))
                                            .on_drag(
                                                DragFile {
                                                    project: self.project.clone(),
                                                    group: select_group.clone(),
                                                    path: select.clone(),
                                                },
                                                |file, _, _, cx| cx.new(|_| file.clone()),
                                            )
                                            .child(name)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_file(
                                                    select_group.as_deref(),
                                                    select.clone(),
                                                    cx,
                                                )
                                            })),
                                    )
                                    .child(
                                        control(format!("close-editor-{close}"))
                                            .py_1()
                                            .px_2()
                                            .child("×")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.request_close_file(
                                                    close_group.as_deref(),
                                                    &close,
                                                    window,
                                                    cx,
                                                )
                                            })),
                                    )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_3()
                    .gap_2()
                    .h(px(32.))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(super::theme::font_px(11.))
                            .text_color(rgb(0x999999))
                            .child(path.clone()),
                    )
                    .child(control("editor-reveal").p_1().child("Reveal").on_click(
                        cx.listener(move |this, _, _, cx| this.reveal_file(path.clone(), cx)),
                    ))
                    .when_some(editor.clone(), |row, editor| {
                        row.children(editor.read(cx).editor_message().map(|message| {
                            div().text_xs().text_color(rgb(0xa1a1a1)).child(message)
                        }))
                        .child(
                            control("editor-format")
                                .p_1()
                                .child("Format")
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    editor.read(cx).focus_handle().focus(window, cx);
                                    editor.update(cx, |editor, cx| editor.format_document(cx));
                                })),
                        )
                    })
                    .when(tab.dirty(cx), |row| {
                        let group = group.map(str::to_owned);
                        row.child(
                            control("editor-save")
                                .p_1()
                                .child("Save")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.focus_editor_group(group.as_deref(), cx);
                                    this.save_file(cx);
                                })),
                        )
                    }),
            )
            .when(group == self.active_editor_pane(), |pane| {
                pane.children(self.editor_find_bar(cx))
            })
            .when(matches!(&tab.content, FileContent::Text { .. }), |pane| {
                let stage = group.map(str::to_owned);
                let revert = stage.clone();
                let add = stage.clone();
                pane.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .child(
                            control("stage-editor-hunk")
                                .p_1()
                                .child("Stage hunk")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.focus_editor_group(stage.as_deref(), cx);
                                    this.editor_hunk(true, cx);
                                })),
                        )
                        .child(
                            control("revert-editor-hunk")
                                .p_1()
                                .child("Revert hunk")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.focus_editor_group(revert.as_deref(), cx);
                                    this.editor_hunk(false, cx);
                                })),
                        )
                        .when_some(editor.clone(), |row, editor| {
                            let path = tab.path.clone();
                            let group = group.map(str::to_owned);
                            row.child(
                                control("comment-editor-hunk")
                                    .p_1()
                                    .child("Comment on change")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.focus_editor_group(group.as_deref(), cx);
                                        this.comment_on_editor_change(
                                            &path,
                                            group.clone(),
                                            editor.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(
                            editor
                                .as_ref()
                                .is_some_and(|editor| !editor.read(cx).selection().is_empty()),
                            |row| {
                                row.child(
                                    control("add-editor-selection-to-chat")
                                        .p_1()
                                        .child("Add selection to chat")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.focus_editor_group(add.as_deref(), cx);
                                            this.add_editor_selection(window, cx)
                                        })),
                                )
                            },
                        ),
                )
            })
            .when_some(editor, |pane, editor| {
                let pane = pane.children(self.editor_comment_view(&editor, group, cx));
                let problems = editor.read(cx).diagnostics();
                let count = problems.len();
                let cursor = editor.read(cx).cursor();
                let warning = problems
                    .iter()
                    .find(|problem| {
                        problem.range().contains(&cursor) || problem.range().end == cursor
                    })
                    .or_else(|| problems.first())
                    .map(|problem| problem.message.clone());
                pane.when_some(warning, |pane, warning| {
                    pane.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .border_b_1()
                            .border_color(rgb(0x303030))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0xff9090))
                                    .flex_1()
                                    .truncate()
                                    .child(warning),
                            )
                            .child(
                                control("editor-next-problem")
                                    .p_1()
                                    .child(format!("Next problem ({count})"))
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        editor.read(cx).focus_handle().focus(window, cx);
                                        editor.update(cx, |editor, cx| editor.next_diagnostic(cx));
                                    })),
                            ),
                    )
                })
            })
            .child(match &tab.content {
                FileContent::Image(image) => {
                    div().flex_1().min_h_0().children(image.iter().cloned())
                }
                FileContent::Text { input, .. } => div().flex_1().min_h_0().child(
                    div()
                        .id("file-editor")
                        .size_full()
                        .overflow_scroll()
                        .track_scroll(input.read(cx).scroll())
                        .px_3()
                        .py_2()
                        .font_family("Consolas")
                        .child(input.clone()),
                ),
                FileContent::Unloaded | FileContent::Loading(_) => {
                    div().p_4().text_color(rgb(0x999999)).child("Loading file…")
                }
                FileContent::Error(error) => div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .p_4()
                    .gap_2()
                    .child(error.clone())
                    .child(
                        control("open-file-externally")
                            .child("Open externally")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(error) =
                                    this.backend.opener().open_path(&ext_path, None::<&str>)
                                {
                                    this.error = Some(error.to_string());
                                    cx.notify();
                                }
                            })),
                    ),
            })
    }

    pub(super) fn active_editor(&self) -> Option<Entity<Input>> {
        if !self.files.visible {
            return None;
        }
        match &self.files.active()?.content {
            FileContent::Text { input, .. } => Some(input.clone()),
            _ => None,
        }
    }

    fn editor_hunk(&mut self, stage: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.files.active() else {
            return;
        };
        let Some(editor) = self.active_editor() else {
            return;
        };
        let project = self.project.clone();
        let root = fs::expand_home(&project);
        let path = fs::expand_home(&tab.path);
        let Ok(relative) = path.strip_prefix(root) else {
            self.error = Some("The file is outside the active Git project".into());
            cx.notify();
            return;
        };
        let relative = fs::path_to_js(relative);
        let input = editor.read(cx);
        let revision = input.revision();
        let current = input.text().to_owned();
        let at = input.cursor();
        let selection = input.selection();
        if stage {
            self.stage_editor_hunk(relative, current, at, selection, cx);
            return;
        }
        self.request(
            move |_| {
                let diff =
                    tauri::async_runtime::block_on(fs::git_file_diff(project, relative, false))?;
                if diff.binary || diff.too_large {
                    return Err("Only text changes can be reverted one hunk at a time".into());
                }
                super::syntax::change_hunk(&diff.original, &current, at, selection, false)?
                    .ok_or_else(|| "No unstaged change at the editor selection".to_owned())
            },
            move |this, reverted, cx| {
                if this
                    .active_editor()
                    .is_none_or(|active| active.entity_id() != editor.entity_id())
                    || editor.read(cx).revision() != revision
                {
                    this.error = Some("The editor changed while preparing the revert".into());
                    return;
                }
                editor.update(cx, |input, cx| {
                    input.replace_document(&reverted, cx);
                    cx.notify();
                });
            },
            cx,
        );
    }

    fn add_editor_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.files.active().map(|tab| tab.path.clone()) else {
            return;
        };
        let Some(editor) = self.active_editor() else {
            return;
        };
        let input = editor.read(cx);
        let range = input.selection();
        if range.is_empty() {
            return;
        }
        let text = input.text();
        let line_at = |at| {
            text.as_bytes()[..at]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count()
                + 1
        };
        let first = line_at(range.start);
        let last = line_at(if text.as_bytes().get(range.end - 1) == Some(&b'\n') {
            range.end - 1
        } else {
            range.end
        });
        let cwd = self
            .session
            .as_ref()
            .and_then(|session| session.worktree_cwd.as_deref())
            .unwrap_or(&self.project);
        let absolute = fs::expand_home(&path);
        let cwd = fs::expand_home(cwd);
        let relative = absolute.strip_prefix(&cwd).ok().map(fs::path_to_js);
        let file = match relative.as_deref() {
            Some(path)
                if !path.is_empty()
                    && path.len() <= 120
                    && !path.contains(|ch: char| {
                        ch.is_whitespace() || ch.is_control() || ch == '@'
                    })
                    && path.split('/').all(|part| !matches!(part, "" | "." | "..")) =>
            {
                format!("@{path}")
            }
            _ => format!(
                "`{}`",
                relative
                    .as_deref()
                    .unwrap_or(&path)
                    .replace(['`', '\r', '\n'], "'")
            ),
        };
        let reference = if first == last {
            format!("{file} (line {first})")
        } else {
            format!("{file} (lines {first}-{last})")
        };
        if self.requested_session.is_none() {
            let new = self.create_session();
            self.open_session_in_project(new, true, cx);
        }
        let Some(id) = self.requested_session.clone() else {
            return;
        };
        self.focus_pane(&id, cx);
        self.composer.update(cx, |compose, cx| {
            let end = compose.text().len();
            let separator = if end == 0 || compose.text().ends_with(char::is_whitespace) {
                ""
            } else {
                " "
            };
            compose.replace(end..end, &format!("{separator}{reference} "), cx);
            cx.notify();
        });
        self.composer.read(cx).focus_handle().focus(window, cx);
    }
}

fn has_image_preview(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "tif" | "tiff"
            )
        })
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
