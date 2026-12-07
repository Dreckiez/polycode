use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::atomic::Ordering,
    time::Duration,
};

use super::theme::rgb;
use gpui::{
    actions, div, prelude::*, px, App, Context, Div, Entity, KeyBinding, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, Window,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::Manager;

use super::{
    control,
    dock::{self, Dock},
    files::{EditorState, FileGroup, Files},
    input::Input,
    panes::{Direction, Pane, Surface},
    preferences, Workspace,
};
use crate::fs::{self, ProjectFile};
use crate::session_store::{
    self, SessionRecord, SessionSearchHit, SessionSearchOptions, SessionSummary,
};

#[path = "session_actions.rs"]
mod session_actions;
#[path = "session_folders.rs"]
pub(super) mod session_folders;

actions!(
    polycode,
    [
        NewTab,
        CloseTab,
        NextTab,
        PreviousTab,
        ToggleSidebar,
        ToggleTerminal,
        Search,
        FindFile,
        RecentModels,
        RecentModelPrevious,
        RecentModelNext,
        PickRecentModel,
        FindInEditor,
        ReplaceInEditor,
        FindNext,
        FindPrevious,
        SaveFile,
        SplitRight,
        SplitDown,
        FocusLeft,
        FocusRight,
        FocusUp,
        FocusDown,
        Back
    ]
);

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-t", NewTab, Some("PolyCode")),
        KeyBinding::new("ctrl-w", CloseTab, Some("PolyCode")),
        KeyBinding::new("ctrl-tab", NextTab, Some("PolyCode")),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some("PolyCode")),
        KeyBinding::new("ctrl-b", ToggleSidebar, Some("PolyCode")),
        KeyBinding::new("ctrl-j", ToggleTerminal, Some("PolyCode")),
        KeyBinding::new("ctrl-k", Search, Some("PolyCode")),
        KeyBinding::new("ctrl-p", FindFile, Some("PolyCode")),
        KeyBinding::new("ctrl-.", RecentModels, Some("PolyCode")),
        KeyBinding::new("up", RecentModelPrevious, Some("RecentModels")),
        KeyBinding::new("down", RecentModelNext, Some("RecentModels")),
        KeyBinding::new("enter", PickRecentModel, Some("RecentModels")),
        KeyBinding::new("ctrl-f", FindInEditor, Some("PolyCode")),
        KeyBinding::new("ctrl-alt-f", ReplaceInEditor, Some("PolyCode")),
        KeyBinding::new("f3", FindNext, Some("PolyCode")),
        KeyBinding::new("shift-f3", FindPrevious, Some("PolyCode")),
        KeyBinding::new("ctrl-s", SaveFile, Some("PolyCode")),
        KeyBinding::new("ctrl-d", SplitRight, Some("PolyCode")),
        KeyBinding::new("ctrl-shift-d", SplitDown, Some("PolyCode")),
        KeyBinding::new("ctrl-alt-left", FocusLeft, Some("PolyCode")),
        KeyBinding::new("ctrl-alt-right", FocusRight, Some("PolyCode")),
        KeyBinding::new("ctrl-alt-up", FocusUp, Some("PolyCode")),
        KeyBinding::new("ctrl-alt-down", FocusDown, Some("PolyCode")),
        KeyBinding::new("escape", Back, Some("PolyCode")),
    ]);
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Sidebar {
    #[default]
    Sessions,
    Files,
    Changes,
}

impl Sidebar {
    pub(super) const DEFAULT_ORDER: [Self; 3] = [Self::Sessions, Self::Files, Self::Changes];

    pub(super) fn normalized_order(order: &[Self]) -> Vec<Self> {
        let mut tabs = Vec::with_capacity(Self::DEFAULT_ORDER.len());
        for tab in order.iter().copied().chain(Self::DEFAULT_ORDER) {
            if !tabs.contains(&tab) {
                tabs.push(tab);
            }
        }
        tabs
    }

    fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Files => "Files",
            Self::Changes => "Changes",
        }
    }
}

#[derive(Clone)]
struct SidebarTabDrag(Sidebar);

impl gpui::Render for SidebarTabDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_2()
            .rounded_md()
            .bg(rgb(0x303030))
            .child(self.0.label())
    }
}

const SIDEBAR_WIDTH: f32 = 260.;

#[derive(Clone, Deserialize, Serialize)]
struct OpenTab {
    project: String,
    id: String,
    focused: String,
    layout: Pane,
    #[serde(default)]
    editor_focus: Option<String>,
}

#[derive(Clone)]
struct TabDrag {
    id: String,
    title: String,
}

impl gpui::Render for TabDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_2()
            .rounded_md()
            .bg(rgb(0x303030))
            .text_color(rgb(0xebebeb))
            .child(self.title.clone())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    #[serde(default)]
    tabs: Vec<SnapshotTab>,
    #[serde(default)]
    sessions: Vec<SnapshotSession>,
    #[serde(default)]
    active_tab_id: String,
    #[serde(default)]
    project_terminals: Vec<SnapshotDock>,
    #[serde(default)]
    project_return_targets: Vec<SnapshotProjectTarget>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotTab {
    id: String,
    focused_id: String,
    layout: Option<Pane>,
    #[serde(default)]
    editor_panes: Vec<SnapshotEditor>,
    #[serde(default)]
    terminal_panes: Vec<SnapshotEditor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotProjectTarget {
    project_path: String,
    tab_id: Option<String>,
    pane_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SnapshotEditor {
    id: String,
    files: Vec<SnapshotFile>,
    active_file_id: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SnapshotFile {
    id: String,
    path: String,
    cwd: String,
    terminal: bool,
    review: bool,
    changes: bool,
    plan: Option<Value>,
    commit: Option<Value>,
    #[serde(rename = "sessionChanges")]
    session_changes: Option<Value>,
    #[serde(rename = "releaseNotes")]
    release_notes: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SnapshotDock {
    project_path: String,
    pane: SnapshotEditor,
    side: dock::Side,
    size: Option<f32>,
    open: bool,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct SavedLayout {
    project: String,
    active: Option<String>,
    tabs: Vec<OpenTab>,
    projects: Vec<String>,
    project_sessions: BTreeMap<String, String>,
    surfaces: BTreeMap<String, SavedSurfaces>,
    blank_sessions: Vec<SessionRecord>,
    drafts: BTreeMap<String, String>,
    draft_attachments: BTreeMap<String, Vec<super::attachments::Attachment>>,
    draft_notes: BTreeMap<String, super::notebook::Card>,
    draft_plans: Vec<String>,
    selected_note: Option<String>,
    queues: BTreeMap<String, super::queue::Queue>,
    recoveries: BTreeMap<String, super::recovery::Recovery>,
    session_folders: BTreeMap<String, Vec<session_folders::Folder>>,
    turn_edits: BTreeMap<String, super::edit_turn::SavedEdit>,
    provider_switches: BTreeMap<String, super::handoff::Pending>,
    sidebar_open: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct SavedSurfaces {
    editor: EditorState,
    terminal: dock::State,
    sidebar: Sidebar,
}

impl SavedLayout {
    pub(super) const FILENAME: &'static str = "gpui-workspace.json";

    pub(super) fn prune_saved_recoveries(&mut self, app: &tauri::AppHandle) {
        self.recoveries.retain(|id, recovery| {
            !session_store::session_get(app.state(), id.clone())
                .ok()
                .flatten()
                .is_some_and(|record| recovery.already_saved(&record))
        });
    }
}

impl SnapshotFile {
    fn plain(&self) -> bool {
        !self.path.is_empty()
            && !self.terminal
            && !self.review
            && !self.changes
            && self.plan.is_none()
            && self.commit.is_none()
            && self.session_changes.is_none()
            && self.release_notes.is_none()
    }
}

#[derive(Deserialize)]
struct SnapshotSession {
    id: String,
    cwd: String,
    title: String,
}

#[derive(Default)]
pub(super) struct ProjectSurfaces {
    pub(super) files: Files,
    terminal: Dock,
    sidebar: Sidebar,
}

pub(super) struct Navigation {
    tabs: Vec<OpenTab>,
    titles: HashMap<String, String>,
    pub(super) projects: Vec<String>,
    project_sessions: HashMap<String, String>,
    pub(super) sidebar: Sidebar,
    pub(super) sidebar_open: bool,
    sidebar_width: Pixels,
    pub(super) sidebar_resize: Option<(Pixels, Pixels)>,
    project_menu: bool,
    session_menu: Option<String>,
    rename: Option<session_actions::Rename>,
    session_folders: BTreeMap<String, Vec<session_folders::Folder>>,
    folder_editor: Option<session_folders::Editor>,
    folder_menu: Option<String>,
    session_filter: Option<Entity<Input>>,
    pub(super) projects_state: HashMap<String, ProjectSurfaces>,
    pub(super) search: Option<SearchView>,
    saved_surfaces: BTreeMap<String, SavedSurfaces>,
}

pub(super) struct SearchView {
    pub(super) input: Entity<Input>,
    hits: Vec<SessionSearchHit>,
    files: Option<Vec<ProjectFile>>,
    request: u64,
    submitted: bool,
}

impl Navigation {
    pub(super) fn new() -> Self {
        Self {
            tabs: Vec::new(),
            titles: HashMap::new(),
            projects: Vec::new(),
            project_sessions: HashMap::new(),
            sidebar: Sidebar::Sessions,
            sidebar_open: true,
            sidebar_width: px(SIDEBAR_WIDTH),
            sidebar_resize: None,
            project_menu: false,
            session_menu: None,
            rename: None,
            session_folders: BTreeMap::new(),
            folder_editor: None,
            folder_menu: None,
            session_filter: None,
            projects_state: HashMap::new(),
            search: None,
            saved_surfaces: BTreeMap::new(),
        }
    }

    pub(super) fn restore(&mut self, snapshot: &Value) -> Option<String> {
        let snapshot: Snapshot = serde_json::from_value(snapshot.clone()).ok()?;
        let sessions: HashMap<_, _> = snapshot
            .sessions
            .iter()
            .map(|session| (session.id.as_str(), session))
            .collect();
        let mut active = None;
        for tab in snapshot.tabs {
            let mut layout = tab
                .layout
                .unwrap_or_else(|| Pane::leaf(tab.focused_id.clone()));
            let mut leaves = Vec::new();
            layout.leaves(&mut leaves);
            let session = sessions.get(tab.focused_id.as_str()).copied().or_else(|| {
                leaves
                    .iter()
                    .find_map(|id| sessions.get(id.as_str()).copied())
            });
            let project = session.map(|session| &session.cwd).or_else(|| {
                tab.editor_panes
                    .iter()
                    .flat_map(|pane| &pane.files)
                    .find(|file| !file.cwd.trim().is_empty())
                    .map(|file| &file.cwd)
            });
            let Some(project) = project.cloned() else {
                continue;
            };
            self.remember_project(&project);
            let mut surfaces = HashSet::new();
            if !tab.editor_panes.is_empty() {
                let editor = &mut self
                    .saved_surfaces
                    .entry(project.clone())
                    .or_default()
                    .editor;
                for pane in tab.editor_panes {
                    let paths: Vec<_> = pane
                        .files
                        .iter()
                        .filter(|file| file.plain())
                        .map(|file| file.path.clone())
                        .collect();
                    let selected = pane
                        .files
                        .iter()
                        .find(|file| file.id == pane.active_file_id && file.plain())
                        .map(|file| file.path.clone())
                        .or_else(|| paths.first().cloned());
                    for path in &paths {
                        if !editor.paths.contains(path) {
                            editor.paths.push(path.clone());
                        }
                    }
                    if !paths.is_empty()
                        && session.is_some()
                        && layout.set_surface(&pane.id, Surface::Editor)
                    {
                        surfaces.insert(pane.id.clone());
                        editor.groups.insert(
                            pane.id.clone(),
                            FileGroup {
                                paths,
                                active: selected.clone(),
                            },
                        );
                        editor.standalone.get_or_insert_with(FileGroup::default);
                    } else if !paths.is_empty() {
                        let standalone = editor.standalone.get_or_insert_with(FileGroup::default);
                        standalone.paths.extend(paths);
                        if tab.id == snapshot.active_tab_id || standalone.active.is_none() {
                            standalone.active.clone_from(&selected);
                        }
                    }
                    if tab.id == snapshot.active_tab_id
                        && (pane.id == tab.focused_id || session.is_none())
                    {
                        if let Some(path) = selected {
                            editor.active = Some(path);
                            editor.visible = true;
                        }
                    }
                }
            }
            for pane in tab.terminal_panes {
                let file = pane
                    .files
                    .iter()
                    .filter(|file| file.terminal && !file.cwd.trim().is_empty())
                    .find(|file| file.id == pane.active_file_id)
                    .or_else(|| {
                        pane.files
                            .iter()
                            .find(|file| file.terminal && !file.cwd.trim().is_empty())
                    });
                if let Some(file) = file {
                    if layout.set_surface(
                        &pane.id,
                        Surface::Terminal {
                            cwd: file.cwd.clone(),
                        },
                    ) {
                        surfaces.insert(pane.id);
                    }
                }
            }
            let mut seen = std::collections::HashSet::new();
            let Some(layout) = layout.retain(&mut |id| {
                (surfaces.contains(id)
                    || sessions
                        .get(id)
                        .is_some_and(|session| session.cwd == project))
                    && seen.insert(id.to_owned())
                    && self.layout(id).is_none()
            }) else {
                continue;
            };
            let Some(first_chat) = layout.first_chat() else {
                continue;
            };
            let editor_focus = layout
                .is_editor(&tab.focused_id)
                .then(|| tab.focused_id.clone());
            let focused = if layout.contains(&tab.focused_id) && !surfaces.contains(&tab.focused_id)
            {
                tab.focused_id
            } else {
                first_chat.to_owned()
            };
            for id in leaves {
                if let Some(session) = sessions.get(id.as_str()) {
                    self.titles.insert(id, session.title.clone());
                }
            }
            if tab.id == snapshot.active_tab_id {
                active = Some(focused.clone());
            }
            self.tabs.push(OpenTab {
                project: project.clone(),
                id: tab.id,
                focused,
                layout,
                editor_focus,
            });
        }
        for dock in snapshot
            .project_terminals
            .into_iter()
            .filter(|dock| !dock.project_path.trim().is_empty())
        {
            self.remember_project(&dock.project_path);
            let tabs = dock
                .pane
                .files
                .into_iter()
                .filter(|file| file.terminal && !file.cwd.trim().is_empty())
                .map(|file| dock::TabState {
                    id: file.id,
                    cwd: file.cwd,
                    label: file.path,
                })
                .collect();
            self.saved_surfaces
                .entry(dock.project_path)
                .or_default()
                .terminal = dock::State {
                tabs,
                open: dock.open,
                side: dock.side,
                size: dock.size,
                active: Some(dock.pane.active_file_id),
            };
        }
        for target in snapshot.project_return_targets {
            if let Some(id) = target.pane_id.or(target.tab_id) {
                if let Some(tab) = self.tabs.iter().find(|tab| {
                    tab.project.eq_ignore_ascii_case(&target.project_path)
                        && (tab.id == id || tab.layout.contains(&id))
                }) {
                    self.project_sessions
                        .insert(tab.project.clone(), tab.focused.clone());
                }
            }
        }
        active
    }

    pub(super) fn remember_project(&mut self, project: &str) {
        if !self
            .projects
            .iter()
            .any(|path| path.eq_ignore_ascii_case(project))
        {
            self.projects.push(project.to_owned());
        }
    }

    pub(super) fn ensure_tab(&mut self, project: &str, id: &str, title: Option<&str>) {
        if let Some(title) = title {
            self.set_title(id, title);
        }
        if self.layout(id).is_some() {
            return;
        }
        self.tabs.push(OpenTab {
            project: project.to_owned(),
            id: uuid::Uuid::new_v4().to_string(),
            focused: id.to_owned(),
            layout: Pane::leaf(id.to_owned()),
            editor_focus: None,
        });
    }

    pub(super) fn refresh_titles(&mut self, sessions: &[SessionSummary]) {
        for session in sessions {
            self.set_title(&session.id, &session.title);
        }
    }

    pub(super) fn set_title(&mut self, id: &str, title: &str) {
        self.titles.insert(id.to_owned(), title.to_owned());
    }

    pub(super) fn layout(&self, session: &str) -> Option<&Pane> {
        self.tabs
            .iter()
            .find(|tab| tab.layout.contains(session))
            .map(|tab| &tab.layout)
    }

    pub(super) fn layout_mut(&mut self, session: &str) -> Option<&mut Pane> {
        self.tabs
            .iter_mut()
            .find(|tab| tab.layout.contains(session))
            .map(|tab| &mut tab.layout)
    }

    pub(super) fn focused_editor(&self, session: &str) -> Option<&str> {
        let tab = self.tabs.iter().find(|tab| tab.layout.contains(session))?;
        tab.editor_focus
            .as_deref()
            .filter(|id| tab.layout.is_editor(id))
            .or_else(|| tab.layout.editor())
    }

    pub(super) fn select_editor(&mut self, session: &str, id: &str) -> bool {
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.layout.contains(session) && tab.layout.is_editor(id))
        {
            tab.editor_focus = Some(id.to_owned());
            return true;
        }
        false
    }

    pub(super) fn focus(&mut self, session: &str) {
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.layout.contains(session))
        {
            tab.focused = session.to_owned();
        }
    }

    fn remove_pane(&mut self, session: &str) -> Option<String> {
        let index = self
            .tabs
            .iter()
            .position(|tab| tab.layout.contains(session))?;
        let tab = &mut self.tabs[index];
        if let Some(layout) = tab.layout.clone().retain(&mut |id| id != session) {
            if let Some(first) = layout.first_chat() {
                if !layout.contains(&tab.focused) {
                    tab.focused = first.to_owned();
                }
                tab.layout = layout;
                return Some(tab.focused.clone());
            }
        }
        let removed = self.tabs.remove(index);
        self.neighbor(index, &removed.project)
    }

    fn neighbor(&self, index: usize, project: &str) -> Option<String> {
        self.tabs[index..]
            .iter()
            .chain(self.tabs[..index].iter().rev())
            .find(|tab| tab.project == project)
            .map(|tab| tab.focused.clone())
    }

    pub(super) fn first_session(&self, project: &str) -> Option<String> {
        self.tabs
            .iter()
            .find(|tab| tab.project == project)
            .map(|tab| tab.focused.clone())
    }

    pub(super) fn remember_active(&mut self, project: &str, active: Option<&str>) {
        if let Some(active) = active {
            self.project_sessions
                .insert(project.to_owned(), active.to_owned());
        } else {
            self.project_sessions.remove(project);
        }
    }

    pub(super) fn last_session(&self, project: &str) -> Option<String> {
        self.project_sessions.get(project).cloned()
    }

    pub(super) fn close_overlays(&mut self) {
        self.search = None;
        self.rename = None;
        self.session_menu = None;
        self.project_menu = false;
        self.session_menu = None;
    }

    pub(super) fn clear_project_session_controls(&mut self) {
        self.close_folder_controls();
        self.session_filter = None;
    }
}

impl Workspace {
    pub(super) fn apply_layout(&mut self, mut layout: SavedLayout, cx: &mut Context<Self>) {
        let mut seen = HashSet::new();
        layout.tabs.retain_mut(|tab| {
            let Some(layout) = tab
                .layout
                .clone()
                .retain(&mut |id| !id.is_empty() && seen.insert(id.to_owned()))
            else {
                return false;
            };
            let Some(first) = layout.first_chat() else {
                return false;
            };
            let mut chats = Vec::new();
            layout.chat_ids(&mut chats);
            if !chats.contains(&tab.focused) {
                tab.focused = first.to_owned();
            }
            tab.layout = layout;
            !tab.project.trim().is_empty()
        });
        self.nav.tabs = layout.tabs;
        self.nav.projects = layout.projects;
        self.nav.project_sessions = layout.project_sessions.into_iter().collect();
        self.nav.sidebar_open = layout.sidebar_open;
        self.nav.saved_surfaces = layout.surfaces;
        self.nav.session_folders = layout.session_folders;
        for record in layout
            .blank_sessions
            .into_iter()
            .filter(|record| seen.contains(&record.id))
        {
            self.nav.set_title(&record.id, &record.title);
            self.session_cache
                .insert(record.id.clone(), std::rc::Rc::new(record));
        }
        for (id, text) in layout.drafts {
            self.install_draft(id, text, cx);
        }
        self.draft_attachments = layout.draft_attachments.into_iter().collect();
        self.draft_notes = layout.draft_notes.into_iter().collect();
        self.draft_plans = layout.draft_plans.into_iter().collect();
        self.provider_switches = layout.provider_switches;
        for (id, edit) in layout.turn_edits {
            self.restore_turn_edit(&id, edit.target, edit.text, edit.attachments, cx);
        }
        self.recoveries = layout.recoveries;
        self.notes.selected = layout.selected_note;
        self.queues = layout
            .queues
            .into_iter()
            .filter_map(|(id, mut queue)| {
                if queue.messages.is_empty() {
                    return None;
                }
                queue.paused = true;
                Some((id, queue))
            })
            .collect();
        self.open_project(layout.project, layout.active, cx);
    }

    pub(super) fn queue_layout_save(&mut self, cx: &mut Context<Self>) {
        if !self.layout_ready {
            return;
        }
        let revision = self.layout_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let token = self.layout_revision.clone();
        let timer = cx.background_executor().timer(Duration::from_millis(240));
        self.layout_save = Some(cx.spawn(async move |view, cx| {
            timer.await;
            let Ok((backend, layout)) =
                view.update(cx, |view, cx| (view.backend.clone(), view.saved_layout(cx)))
            else {
                return;
            };
            let work = cx.background_executor().spawn(async move {
                preferences::save_file(&backend, SavedLayout::FILENAME, &layout, token, revision)
            });
            if let Err(error) = work.await {
                let _ = view.update(cx, |view, cx| {
                    if view.layout_revision.load(Ordering::Acquire) == revision {
                        view.error = Some(format!("Could not save the workspace layout. {error}"));
                        cx.notify();
                    }
                });
            }
        }));
    }

    pub(super) fn flush_workspace(
        &mut self,
        cx: &Context<Self>,
    ) -> Option<gpui::Task<Result<(), String>>> {
        if !self.layout_ready {
            return None;
        }
        self.layout_save = None;
        let revision = self.layout_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let token = self.layout_revision.clone();
        let backend = self.backend.clone();
        let layout = self.saved_layout(cx);
        Some(cx.background_executor().spawn(async move {
            preferences::save_file(&backend, SavedLayout::FILENAME, &layout, token, revision)
        }))
    }

    fn saved_layout(&self, cx: &Context<Self>) -> SavedLayout {
        let mut surfaces = self.nav.saved_surfaces.clone();
        for (project, state) in &self.nav.projects_state {
            surfaces.insert(
                project.clone(),
                SavedSurfaces {
                    editor: state.files.state(),
                    terminal: state.terminal.state(),
                    sidebar: state.sidebar,
                },
            );
        }
        surfaces.insert(
            self.project.clone(),
            SavedSurfaces {
                editor: self.files.state(),
                terminal: self.terminal.state(),
                sidebar: self.nav.sidebar,
            },
        );
        let blank_sessions = self
            .session_cache
            .values()
            .filter(|record| record.created_at == 0 && self.nav.layout(&record.id).is_some())
            .map(|record| (**record).clone())
            .collect();
        let drafts = self
            .drafts
            .iter()
            .filter_map(|(id, draft)| {
                let text = draft.read(cx).text();
                (!text.is_empty()).then(|| (id.clone(), text.to_owned()))
            })
            .collect();
        let mut queues: BTreeMap<_, _> = self
            .queues
            .iter()
            .filter(|(_, queue)| !queue.messages.is_empty())
            .map(|(id, queue)| (id.clone(), queue.clone()))
            .collect();
        for (id, turn) in &self.turns {
            if !turn.steering.is_empty() {
                let queue = queues.entry(id.clone()).or_default();
                for message in turn.steering.iter().rev() {
                    queue.messages.push_front(message.clone());
                }
            }
        }
        let mut recoveries = self.recoveries.clone();
        recoveries.extend(
            self.turns
                .iter()
                .filter_map(|(id, turn)| Some((id.clone(), turn.recovery_snapshot()?))),
        );
        let mut turn_edits: BTreeMap<_, _> = self
            .turn_edits
            .iter()
            .map(|(id, edit)| (id.clone(), edit.saved(cx)))
            .collect();
        turn_edits.extend(
            self.turns
                .iter()
                .filter_map(|(id, turn)| Some((id.clone(), turn.pending_edit()?))),
        );
        SavedLayout {
            project: self.project.clone(),
            active: self.requested_session.clone(),
            tabs: self.nav.tabs.clone(),
            projects: self.nav.projects.clone(),
            project_sessions: self
                .nav
                .project_sessions
                .iter()
                .map(|(a, b)| (a.clone(), b.clone()))
                .collect(),
            surfaces,
            blank_sessions,
            drafts,
            draft_attachments: self
                .draft_attachments
                .iter()
                .filter(|(_, files)| !files.is_empty())
                .map(|(id, files)| (id.clone(), files.clone()))
                .collect(),
            draft_notes: self
                .draft_notes
                .iter()
                .map(|(id, card)| (id.clone(), card.clone()))
                .collect(),
            draft_plans: self.draft_plans.iter().cloned().collect(),
            selected_note: self.notes.selected.clone(),
            queues,
            recoveries,
            session_folders: self.nav.session_folders.clone(),
            turn_edits,
            provider_switches: self.provider_switches.clone(),
            sidebar_open: self.nav.sidebar_open,
        }
    }

    fn restore_surfaces(&mut self, project: &str) -> Option<ProjectSurfaces> {
        let key = self
            .nav
            .saved_surfaces
            .keys()
            .find(|key| key.eq_ignore_ascii_case(project))
            .cloned()?;
        self.nav
            .saved_surfaces
            .remove(&key)
            .map(|state| ProjectSurfaces {
                files: Files::restore(state.editor),
                terminal: Dock::restore(state.terminal),
                sidebar: state.sidebar,
            })
    }

    pub(super) fn project_files_mut(&mut self, project: &str) -> Option<&mut Files> {
        if self.project == project {
            Some(&mut self.files)
        } else {
            self.nav
                .projects_state
                .get_mut(project)
                .map(|state| &mut state.files)
        }
    }

    pub(super) fn switch_project_surfaces(&mut self, project: &str) {
        let previous = ProjectSurfaces {
            files: std::mem::take(&mut self.files),
            terminal: std::mem::take(&mut self.terminal),
            sidebar: self.nav.sidebar,
        };
        let next = self
            .nav
            .projects_state
            .remove(project)
            .or_else(|| self.restore_surfaces(project))
            .unwrap_or_default();
        self.nav
            .projects_state
            .insert(self.project.clone(), previous);
        self.files = next.files;
        self.terminal = next.terminal;
        self.nav.sidebar = next.sidebar;
        self.current_diff = None;
        self.explorer.close_overlay();
    }

    pub(super) fn restore_current_surfaces(&mut self, project: &str) {
        if let Some(state) = self.restore_surfaces(project) {
            self.files = state.files;
            self.terminal = state.terminal;
            self.nav.sidebar = state.sidebar;
        }
    }

    fn close_workspace_tab(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(index) = self.nav.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let tab = self.nav.tabs.remove(index);
        let mut editors = Vec::new();
        tab.layout.editor_ids(&mut editors);
        if let Some(files) = self.project_files_mut(&tab.project) {
            for id in editors {
                files.retire_group(&id);
            }
        }
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        for leaf in leaves {
            self.release_idle_pane(&leaf);
        }
        if self
            .requested_session
            .as_deref()
            .is_some_and(|session| tab.layout.contains(session))
        {
            self.focus_after_close(self.nav.neighbor(index, &tab.project), cx);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn close_pane(&mut self, id: &str, cx: &mut Context<Self>) {
        let only_chat_tab = self
            .nav
            .tabs
            .iter()
            .find(|tab| {
                if !tab.layout.contains(id) {
                    return false;
                }
                let mut chats = Vec::new();
                tab.layout.chat_ids(&mut chats);
                chats.len() == 1 && chats[0] == id
            })
            .map(|tab| tab.id.clone());
        if let Some(tab) = only_chat_tab {
            self.close_workspace_tab(&tab, cx);
            return;
        }
        let editor = self
            .nav
            .layout(id)
            .is_some_and(|layout| layout.is_editor(id));
        if editor && self.active_editor_pane() == Some(id) {
            self.file_focus = false;
            self.editor_search = None;
        }
        if editor {
            if let Some(project) = self
                .nav
                .tabs
                .iter()
                .find(|tab| tab.layout.is_editor(id))
                .map(|tab| tab.project.clone())
            {
                if let Some(files) = self.project_files_mut(&project) {
                    files.retire_group(id);
                }
            }
        }
        let next = self.nav.remove_pane(id);
        if editor {
            self.load_active_file(cx);
        }
        self.release_idle_pane(id);
        if self.requested_session.as_deref() == Some(id) {
            self.focus_after_close(next, cx);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn release_idle_pane(&mut self, id: &str) {
        self.terminal_panes.remove(id);
        if !self.turns.contains_key(id) && !self.saving_sessions.contains(id) {
            self.session_cache.remove(id);
            self.transcript_lists.remove(id);
        }
    }

    fn focus_after_close(&mut self, next: Option<String>, cx: &mut Context<Self>) {
        if let Some(next) = next {
            self.open_session(next, cx);
        } else {
            self.session = None;
            self.requested_session = None;
            self.beside = false;
            self.load_active_file(cx);
        }
    }

    pub(super) fn split_session(
        &mut self,
        session: Option<String>,
        direction: Direction,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self
            .requested_session
            .clone()
            .filter(|id| self.nav.layout(id).is_some())
        else {
            if let Some(id) = session {
                self.open_session(id, cx);
            } else {
                self.new_session(cx);
            }
            return;
        };
        let id = session.unwrap_or_else(|| self.create_session());
        self.place_session_pane(&id, &current, direction, false, cx);
    }

    pub(super) fn place_session_pane(
        &mut self,
        id: &str,
        target: &str,
        direction: Direction,
        before: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(destination) = self.nav.tabs.iter().find(|tab| tab.layout.contains(target)) else {
            return;
        };
        if destination.project != self.project {
            return;
        }
        if self
            .nav
            .tabs
            .iter()
            .any(|tab| tab.layout.contains(id) && tab.project != self.project)
        {
            return;
        }
        if destination.layout.contains(id) {
            self.open_session(id.to_owned(), cx);
            return;
        }
        let destination_id = destination.id.clone();
        let mut layout = destination.layout.clone();
        let moved = self
            .nav
            .layout(id)
            .and_then(|source| {
                let mut chats = Vec::new();
                source.chat_ids(&mut chats);
                if chats.len() != 1 {
                    return None;
                }
                // A tab with one chat may also have running terminals and editor groups.
                // Carry its other panes into the destination before removing its tab.
                Some(source.clone())
            })
            .unwrap_or_else(|| Pane::leaf(id.to_owned()));
        if !layout.insert_at(target, moved, direction, before) {
            return;
        }
        self.nav.remove_pane(id);
        if let Some(tab) = self
            .nav
            .tabs
            .iter_mut()
            .find(|tab| tab.id == destination_id)
        {
            tab.layout = layout;
            self.open_session(id.to_owned(), cx);
        }
    }

    fn reorder_workspace_tab(&mut self, source: &str, target: &str, cx: &mut Context<Self>) {
        if source == target {
            return;
        }
        let Some(source) = self
            .nav
            .tabs
            .iter()
            .position(|tab| tab.id == source && tab.project == self.project)
        else {
            return;
        };
        let Some(target) = self
            .nav
            .tabs
            .iter()
            .position(|tab| tab.id == target && tab.project == self.project)
        else {
            return;
        };
        let moved = self.nav.tabs.remove(source);
        self.nav.tabs.insert(target, moved);
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn cycle_workspace_tab(
        &mut self,
        previous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs: Vec<_> = self
            .nav
            .tabs
            .iter()
            .filter(|tab| tab.project == self.project)
            .collect();
        if tabs.is_empty() {
            return;
        }
        let current = self
            .requested_session
            .as_deref()
            .and_then(|id| tabs.iter().position(|tab| tab.layout.contains(id)));
        let target = match current {
            Some(index) if previous => (index + tabs.len() - 1) % tabs.len(),
            Some(index) => (index + 1) % tabs.len(),
            None if previous => tabs.len() - 1,
            None => 0,
        };
        self.open_session(tabs[target].focused.clone(), cx);
        self.composer.read(cx).focus_handle().focus(window, cx);
    }

    pub(super) fn switch_sidebar(&mut self, sidebar: Sidebar, cx: &mut Context<Self>) {
        self.nav.sidebar = sidebar;
        if sidebar == Sidebar::Files {
            self.ensure_directory(cx);
        }
        if sidebar == Sidebar::Changes {
            self.load_changes(self.project.clone(), cx);
        }
        self.queue_layout_save(cx);
        cx.notify();
    }

    pub(super) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .nav
            .search
            .as_ref()
            .is_some_and(|search| search.files.is_none())
        {
            self.nav.search = Some(SearchView {
                input: cx.new(|cx| Input::new(String::new(), cx)),
                hits: Vec::new(),
                files: None,
                request: 0,
                submitted: false,
            });
        }
        if let Some(search) = &self.nav.search {
            search.input.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn open_file_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.nav.close_overlays();
        let input = cx.new(|cx| Input::new(String::new(), cx));
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        input.read(cx).focus_handle().focus(window, cx);
        self.nav.search = Some(SearchView {
            input: input.clone(),
            hits: Vec::new(),
            files: Some(Vec::new()),
            request: 0,
            submitted: false,
        });
        let project = self.project.clone();
        self.request(
            move |_| fs::list_project_files_sync(&project),
            move |this, files, _| {
                if let Some(search) = this
                    .nav
                    .search
                    .as_mut()
                    .filter(|search| search.input == input)
                {
                    search.files = Some(files);
                    search.submitted = true;
                }
            },
            cx,
        );
        cx.notify();
    }

    fn search_sessions(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.nav.search.as_mut() else {
            return;
        };
        let query = search.input.read(cx).text().trim().to_owned();
        if query.is_empty() {
            return;
        }
        search.request += 1;
        let request = search.request;
        let input = search.input.clone();
        self.request(
            move |app| {
                session_store::session_search(
                    app.state(),
                    SessionSearchOptions {
                        query,
                        cwd: None,
                        include_archived: false,
                    },
                )
            },
            move |this, result, _| {
                if let Some(search) = this.nav.search.as_mut() {
                    if search.request == request && search.input == input {
                        search.hits = result.hits;
                        search.submitted = true;
                    }
                }
            },
            cx,
        );
    }

    pub(super) fn search_view(&self, cx: &mut Context<Self>) -> Div {
        let Some(search) = &self.nav.search else {
            return div();
        };
        let query = search.input.read(cx).text().trim().to_ascii_lowercase();
        let file_picker = search.files.is_some();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_lg().flex_1().child(if file_picker {
                        "Open file"
                    } else {
                        "Search sessions"
                    }))
                    .child(control("close-search").child("Close").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.nav.close_overlays();
                            cx.notify();
                        },
                    ))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .p_2()
                            .rounded_md()
                            .bg(rgb(0x242424))
                            .child(search.input.clone()),
                    )
                    .when(!file_picker, |row| {
                        row.child(
                            control("run-search")
                                .child("Search")
                                .on_click(cx.listener(|this, _, _, cx| this.search_sessions(cx))),
                        )
                    }),
            )
            .child(
                div()
                    .id("search-results")
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .when(
                        !file_picker && search.submitted && search.hits.is_empty(),
                        |view| {
                            view.child(
                                div()
                                    .p_3()
                                    .text_color(rgb(0x999999))
                                    .child("No matching sessions"),
                            )
                        },
                    )
                    .when_some(search.files.as_ref(), |view, files| {
                        let mut matches = files
                            .iter()
                            .filter(|file| file.relative.to_ascii_lowercase().contains(&query))
                            .peekable();
                        view.when(matches.peek().is_none(), |view| {
                            view.child(div().p_3().child(if search.submitted {
                                "No matching files"
                            } else {
                                "Indexing files…"
                            }))
                        })
                        .children(matches.take(150).enumerate().map(|(index, file)| {
                            let path = file.path.clone();
                            control(("quick-file", index))
                                .w_full()
                                .truncate()
                                .child(file.relative.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_file(path.clone(), cx)
                                }))
                        }))
                    })
                    .children(search.hits.iter().enumerate().map(|(index, hit)| {
                        let id = hit.session_id.clone();
                        let project = hit.cwd.clone();
                        control(("search-hit", index))
                            .w_full()
                            .child(div().truncate().child(hit.title.clone()))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0x999999))
                                    .truncate()
                                    .child(hit.preview.clone()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.project == project {
                                    this.open_session(id.clone(), cx);
                                } else {
                                    this.open_project(project.clone(), Some(id.clone()), cx);
                                }
                            }))
                    })),
            )
    }

    pub(super) fn title_tabs(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .items_center()
            .h(px(40.))
            .w_full()
            .border_b_1()
            .border_color(rgb(0x2b2b2b))
            .when(!self.nav.sidebar_open, |row| {
                row.child(
                    control("show-sidebar")
                        .child("Sidebar")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.nav.sidebar_open = true;
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .id("title-tabs")
                    .flex()
                    .min_w_0()
                    .flex_1()
                    .h_full()
                    .overflow_x_scroll()
                    .items_center()
                    .children(
                        self.nav
                            .tabs
                            .iter()
                            .filter(|tab| tab.project == self.project)
                            .map(|tab| {
                                let target = tab.id.clone();
                                let select = tab.focused.clone();
                                let close = tab.id.clone();
                                let active = self
                                    .requested_session
                                    .as_deref()
                                    .is_some_and(|id| tab.layout.contains(id));
                                let running = self.turns.keys().any(|id| tab.layout.contains(id));
                                let title = self
                                    .nav
                                    .titles
                                    .get(&tab.focused)
                                    .map(String::as_str)
                                    .unwrap_or("Session");
                                div()
                                    .id(format!("workspace-tab-{}", tab.id))
                                    .flex()
                                    .items_center()
                                    .h(px(32.))
                                    .w(px(166.))
                                    .flex_shrink_0()
                                    .mx_0p5()
                                    .rounded_md()
                                    .when(active, |item| item.bg(rgb(0x282828)))
                                    .drag_over::<TabDrag>(|style, _, _, _| style.bg(rgb(0x324159)))
                                    .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
                                        this.reorder_workspace_tab(&drag.id, &target, cx);
                                    }))
                                    .child(
                                        control(format!("title-tab-{}", tab.id))
                                            .flex_1()
                                            .min_w_0()
                                            .p_1p5()
                                            .on_drag(
                                                TabDrag {
                                                    id: tab.id.clone(),
                                                    title: title.to_owned(),
                                                },
                                                |drag, _, _, cx| cx.new(|_| drag.clone()),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(super::theme::font_px(12.))
                                                    .child(if running {
                                                        format!("• {title}")
                                                    } else {
                                                        title.to_owned()
                                                    }),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_session(select.clone(), cx)
                                            })),
                                    )
                                    .child(
                                        control(format!("title-close-{}", tab.id))
                                            .p_1p5()
                                            .child("×")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.close_workspace_tab(&close, cx)
                                            })),
                                    )
                            }),
                    )
                    .child(
                        control("new-tab")
                            .flex_shrink_0()
                            .px_2()
                            .child("+")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_session(cx);
                                this.composer.read(cx).focus_handle().focus(window, cx);
                            })),
                    ),
            )
            .when(self.settings.general().notes_enabled, |row| {
                row.child(
                    control("title-notes")
                        .child("Notes")
                        .on_click(cx.listener(|this, _, _, cx| this.open_notes(cx))),
                )
            })
            .child(
                control("title-prefs")
                    .child("Settings")
                    .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
            )
    }

    pub(super) fn move_sidebar_sash(
        &mut self,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((start, width)) = self.nav.sidebar_resize else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.nav.sidebar_resize = None;
            cx.notify();
            return;
        }
        let maximum = (window.viewport_size().width / 2.)
            .min(px(560.))
            .max(px(130.));
        let width = (width + event.position.x - start).clamp(px(130.), maximum);
        if self.nav.sidebar_width != width {
            self.nav.sidebar_width = width;
            cx.notify();
        }
    }

    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> Div {
        let tabs = Sidebar::normalized_order(&self.settings.general().sidebar_order);
        div()
            .relative()
            .w(self.nav.sidebar_width)
            .max_w(gpui::relative(0.5))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .min_h_0()
            .bg(rgb(0x151515)
                .opacity(f32::from(self.settings.appearance().sidebar_opacity.min(100)) / 100.))
            .border_r_1()
            .border_color(rgb(0x2b2b2b))
            .child(
                div().h(px(40.)).flex().items_center().px_2().child(
                    control("hide-sidebar")
                        .px_2()
                        .child("Sidebar")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.nav.sidebar_open = false;
                            this.queue_layout_save(cx);
                            cx.notify();
                        })),
                ),
            )
            .child(
                control("sidebar-search")
                    .mx_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child("Search")
                    .child(
                        div()
                            .text_size(super::theme::font_px(11.))
                            .text_color(rgb(0x757575))
                            .child("Ctrl+K"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.open_search(window, cx))),
            )
            .when(self.settings.general().notes_enabled, |view| {
                view.child(
                    control("sidebar-notes")
                        .mx_2()
                        .child("Notes")
                        .when(self.show_notes || self.beside, |item| {
                            item.bg(rgb(0x282828))
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.open_notes(cx))),
                )
            })
            .child(
                div().py_2().px_2().child(
                    control("project-select")
                        .flex()
                        .items_center()
                        .gap_2()
                        .bg(rgb(0x202020))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(project_name(&self.project)),
                        )
                        .child("⌄")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.nav.project_menu = !this.nav.project_menu;
                            cx.notify();
                        })),
                ),
            )
            .when(self.nav.project_menu, |view| {
                view.child(self.project_menu(cx))
            })
            .child(
                div()
                    .h(px(36.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .border_b_1()
                    .border_color(rgb(0x2b2b2b))
                    .children(tabs.into_iter().map(|tab| {
                        control(tab.label())
                            .flex_1()
                            .justify_center()
                            .flex()
                            .py_1()
                            .px_1()
                            .text_size(super::theme::font_px(12.))
                            .when(self.nav.sidebar == tab, |item| item.bg(rgb(0x282828)))
                            .child(tab.label())
                            .on_drag(SidebarTabDrag(tab), |drag, _, _, cx| {
                                cx.new(|_| drag.clone())
                            })
                            .drag_over::<SidebarTabDrag>(|style, _, _, _| style.bg(rgb(0x324159)))
                            .on_drop(cx.listener(move |this, drag: &SidebarTabDrag, _, cx| {
                                this.reorder_sidebar(drag.0, tab, cx);
                            }))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.switch_sidebar(tab, cx)),
                            )
                    })),
            )
            .child(match self.nav.sidebar {
                Sidebar::Sessions => self.sidebar_sessions(cx),
                Sidebar::Files => self.file_tree(cx),
                Sidebar::Changes => self.changes_tree(cx),
            })
            .when(
                self.settings.general().live_agents
                    && (self.turns.len() > 1 || !self.finished_turns.is_empty()),
                |view| view.child(self.working_agents(cx)),
            )
            .child(
                div()
                    .id("resize-sidebar")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .w(px(4.))
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .hover(|sash| sash.bg(rgb(0x444444)))
                    .when(self.nav.sidebar_resize.is_some(), |sash| {
                        sash.bg(rgb(0x444444))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            if event.click_count == 2 {
                                this.nav.sidebar_width = px(SIDEBAR_WIDTH);
                                this.nav.sidebar_resize = None;
                            } else {
                                this.nav.sidebar_resize =
                                    Some((event.position.x, this.nav.sidebar_width));
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
    }

    fn working_agents(&self, cx: &mut Context<Self>) -> Div {
        let mut active: Vec<_> = self
            .turns
            .values()
            .map(|turn| {
                (
                    &turn.session.id,
                    &turn.session.cwd,
                    &turn.session.title,
                    "Working",
                    i64::MAX,
                )
            })
            .collect();
        active.extend(
            self.finished_turns
                .iter()
                .map(|(id, (cwd, title, time))| (id, cwd, title, "Finished", *time)),
        );
        active.sort_by(|left, right| right.4.cmp(&left.4).then_with(|| left.2.cmp(right.2)));
        div()
            .flex()
            .flex_col()
            .mx_2()
            .my_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(0x303030))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(rgb(0xa1a1a1))
                    .child("Working agents"),
            )
            .child(
                div()
                    .id("working-agent-rows")
                    .max_h(px(166.))
                    .overflow_y_scroll()
                    .children(active.into_iter().map(|(id, cwd, title, status, _)| {
                        let (id, cwd) = (id.clone(), cwd.clone());
                        control(format!("working-agent-{id}"))
                            .w_full()
                            .flex()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .child(div().flex_1().truncate().child(title.clone()))
                            .child(div().text_color(rgb(0xa1a1a1)).child(status))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.project == cwd {
                                    this.open_session(id.clone(), cx);
                                } else {
                                    this.open_project(cwd.clone(), Some(id.clone()), cx);
                                }
                            }))
                    })),
            )
    }

    fn project_menu(&self, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        div()
            .id("projects")
            .mx_2()
            .max_h(px(160.))
            .overflow_y_scroll()
            .pb_1()
            .children(
                self.nav
                    .projects
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(index, path)| {
                        control(("project", index))
                            .w_full()
                            .truncate()
                            .child(project_name(&path))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_project(path.clone(), None, cx)
                            }))
                    }),
            )
            .child(
                control("open-project")
                    .w_full()
                    .child("Open project…")
                    .on_click(cx.listener(|this, _, _, cx| this.choose_project(cx))),
            )
    }

    fn sidebar_sessions(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div().px_2().py_1().child(
                    control("new-session")
                        .w_full()
                        .child("+ New session")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.new_session(cx);
                            this.composer.read(cx).focus_handle().focus(window, cx);
                        })),
                ),
            )
            .child(self.folder_toolbar(cx))
            .child(
                div()
                    .id("sessions")
                    .px_2()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(self.session_folders_view(cx)),
            )
    }

    fn sidebar_session(&self, session: &SessionSummary, cx: &mut Context<Self>) -> Div {
        if let Some(rename) = self.rename_session_row(&session.id, cx) {
            return rename;
        }
        let id = session.id.clone();
        let rename_id = id.clone();
        let context_id = id.clone();
        let provider = provider_name(&session.harness);
        let menu_id = id.clone();
        let show_menu = self.nav.session_menu.as_ref() == Some(&id);
        let pinned = session.pinned;
        let busy = self.turns.contains_key(&id) || self.saving_sessions.contains(&id);
        let row = control(format!("sidebar-session-{id}"))
            .w_full()
            .py_1p5()
            .flex()
            .items_center()
            .gap_2()
            .when(self.requested_session.as_ref() == Some(&id), |item| {
                item.bg(rgb(0x262626))
            })
            .child(
                div()
                    .text_size(super::theme::font_px(11.))
                    .text_color(rgb(0x888888))
                    .child(if busy {
                        "•".into()
                    } else {
                        provider.chars().next().unwrap_or('·').to_string()
                    }),
            )
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "f2" {
                        this.open_session_rename(&rename_id, window, cx);
                        cx.stop_propagation();
                    } else if event.keystroke.key == "delete" {
                        this.confirm_session_delete(&rename_id, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .tab_stop(true)
            .on_drag(
                session_folders::SessionDrag::new(session),
                |drag, _, _, cx| cx.new(|_| drag.clone()),
            )
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    this.nav.session_menu = Some(context_id.clone());
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(super::theme::font_px(13.))
                    .child(session.title.clone()),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.open_session(id.clone(), cx)));
        div()
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(row.flex_1().min_w_0())
                    .child(
                        control(format!("session-menu-{menu_id}"))
                            .p_1()
                            .child("⋯")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.nav.session_menu = (this.nav.session_menu.as_ref()
                                    != Some(&menu_id))
                                .then(|| menu_id.clone());
                                cx.notify();
                            })),
                    ),
            )
            .when(show_menu, |item| {
                let pin = session.id.clone();
                let archive = session.id.clone();
                let rename = session.id.clone();
                let delete = session.id.clone();
                let split = session.id.clone();
                item.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .px_2()
                        .pb_1()
                        .text_size(super::theme::font_px(11.))
                        .child(self.reminder_controls(&session.id, cx))
                        .child(self.session_folder_choices(&session.id, cx))
                        .child(
                            control(format!("split-existing-{split}"))
                                .p_1()
                                .child("Open to the right")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.split_session(Some(split.clone()), Direction::Right, cx);
                                    this.composer.read(cx).focus_handle().focus(window, cx);
                                })),
                        )
                        .child(
                            control(format!("pin-{pin}"))
                                .p_1()
                                .child(if pinned { "Unpin" } else { "Pin" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pin_session(pin.clone(), !pinned, cx)
                                })),
                        )
                        .when(!busy, |menu| {
                            menu.child(
                                control(format!("rename-session-{rename}"))
                                    .p_1()
                                    .child("Rename")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_session_rename(&rename, window, cx);
                                    })),
                            )
                            .child(
                                control(format!("archive-{archive}"))
                                    .p_1()
                                    .child("Archive")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.archive_session(archive.clone(), cx)
                                    })),
                            )
                            .child(
                                control(format!("delete-session-{delete}"))
                                    .p_1()
                                    .text_color(rgb(0xff9090))
                                    .child("Delete")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_session_delete(&delete, window, cx);
                                    })),
                            )
                        }),
                )
            })
    }

    fn pin_session(&mut self, id: String, pinned: bool, cx: &mut Context<Self>) {
        self.nav.session_menu = None;
        self.request(
            move |app| {
                session_store::session_set_pinned(app.state(), id.clone(), pinned)?;
                Ok(id)
            },
            move |this, id, _| {
                if let Some(session) = this.sessions.iter_mut().find(|session| session.id == id) {
                    session.pinned = pinned;
                }
            },
            cx,
        );
        cx.notify();
    }

    fn archive_session(&mut self, id: String, cx: &mut Context<Self>) {
        self.nav.session_menu = None;
        if self.turns.contains_key(&id) || self.saving_sessions.contains(&id) {
            return;
        }
        self.request(
            move |app| {
                session_store::session_set_archived(app.state(), id.clone(), true)?;
                Ok(id)
            },
            |this, id, cx| {
                this.sessions.retain(|session| session.id != id);
                this.close_pane(&id, cx);
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn footer(&self, cx: &mut Context<Self>) -> Div {
        div()
            .h(px(28.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .items_center()
            .flex()
            .text_size(super::theme::font_px(11.))
            .text_color(rgb(0xa1a1a1))
            .border_t_1()
            .border_color(rgb(0x2b2b2b))
            .when_some(self.session.as_ref(), |footer, session| {
                let provider =
                    super::provider::Provider::parse(&session.harness).filter(|provider| {
                        provider.has_profiles() || *provider == super::provider::Provider::OpenCode
                    });
                let account =
                    self.account_label(&session.harness, session.provider_account_id.as_deref());
                let quota = self.usage_caption(session);
                footer
                    .child(
                        control("usage-chip")
                            .p_1()
                            .child(
                                if provider.is_some_and(|provider| provider.has_profiles()) {
                                    format!("{} · {account}", provider_name(&session.harness))
                                } else {
                                    provider_name(&session.harness).to_owned()
                                },
                            )
                            .when(!quota.is_empty(), |chip| chip.child(format!(" · {quota}")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(provider) = provider {
                                    this.toggle_account_menu(provider, cx);
                                } else {
                                    this.open_account_settings(cx);
                                }
                            })),
                    )
                    .when_some(
                        self.turns
                            .get(&session.id)
                            .map_or(session.context_used.zip(session.context_window), |turn| {
                                turn.session.context_used.zip(turn.session.context_window)
                            })
                            .filter(|(_, total)| *total > 0),
                        |footer, (used, total)| {
                            footer.child(div().child(format!(
                                "Context {:.0}%",
                                (used as f64 / total as f64) * 100.
                            )))
                        },
                    )
            })
            .child(div().flex_1())
            .child(
                self.branch_button(
                    self.session
                        .as_ref()
                        .and_then(|session| session.branch.as_deref()),
                    cx,
                ),
            )
            .child(
                control("toggle-terminal")
                    .p_1()
                    .child("Terminal")
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_terminal(window, cx))),
            )
    }

    pub(super) fn handle_close_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_focused_terminal(window, cx) || self.close_focused_terminal_pane(window, cx) {
            return;
        }
        if self.files.visible && self.file_focus {
            self.close_active_file(window, cx);
        } else if let Some(tab_id) = self.requested_session.as_deref().and_then(|id| {
            self.nav
                .tabs
                .iter()
                .find(|tab| tab.layout.contains(id))
                .map(|tab| tab.id.clone())
        }) {
            self.close_workspace_tab(&tab_id, cx);
        }
    }
}

pub(super) fn provider_name(provider: &str) -> &str {
    match provider {
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        "claude" => "Claude Code",
        "opencode" => "OpenCode",
        "cursor" => "Cursor",
        "pi" => "Pi",
        "omp" => "OMP",
        "grok" => "Grok",
        "fx" => "Hermes",
        other => other,
    }
}

pub(super) fn project_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name != "~")
        .unwrap_or_else(|| {
            if path == "~" {
                "No project".into()
            } else {
                path.into()
            }
        })
}
