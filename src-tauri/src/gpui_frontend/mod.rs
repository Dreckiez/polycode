mod acp;
mod antigravity;
mod app_search;
mod artifact_reader;
mod attachments;
mod backend;
mod changes;
mod claude;
mod codex;
mod conversation;
mod diff_review;
mod dock;
mod edit_turn;
mod editor_search;
mod explorer;
mod files;
mod handoff;
mod input;
mod legacy_preferences;
mod mentions;
mod models;
mod navigation;
mod notebook;
mod opencode;
mod panes;
mod pi;
mod planning;
mod preferences;
mod profile_login;
mod project_appearance;
mod provider;
mod questions;
mod queue;
mod recovery;
mod release_update;
mod reminder_view;
mod rich_text;
mod session_filters;
mod session_review;
mod settings;
mod skill_commands;
mod sound;
mod source_control;
mod syntax;
mod tasks;
mod terminal;
mod theme;
mod transcript_outline;
mod turn_actions;
mod updates;
mod usage;
mod window_close;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{atomic::AtomicU64, Arc};

use gpui::{
    div, list, prelude::*, px, size, App, Application, Bounds, Context, Div, ElementId, Entity,
    FocusHandle, MouseButton, PathPromptOptions, Role, Stateful, Task, TitlebarOptions, Window,
    WindowBounds, WindowOptions,
};
use tauri::{AppHandle, Manager};
use theme::rgb;

use crate::session_store::{self, SessionRecord, SessionSummary};
use input::Input;
use navigation::{Navigation, SavedLayout, Sidebar};

pub(crate) fn run() -> Result<(), String> {
    let platform = gpui_windows::WindowsPlatform::new(false).map_err(|error| error.to_string())?;
    let backend = backend::Backend::start()?;
    let host = backend.app.clone();
    Application::with_platform(Rc::new(platform)).run(move |cx: &mut App| {
        navigation::bind_keys(cx);
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1280.), px(800.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("PolyCode".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(800.), px(520.))),
                ..Default::default()
            },
            move |window, cx| {
                let workspace = cx.new(|cx| {
                    cx.observe_window_appearance(window, |_, _, cx| cx.notify())
                        .detach();
                    cx.observe_window_activation(window, |workspace, window, cx| {
                        if window.is_window_active() {
                            workspace.refresh_artifact(cx);
                        }
                    })
                    .detach();
                    Workspace::new(host, cx)
                });
                let focus = workspace.read(cx).focus.clone();
                focus.focus(window, cx);
                let close = workspace.downgrade();
                window.on_window_should_close(cx, move |window, cx| {
                    close
                        .update(cx, |workspace, cx| {
                            workspace.request_close_window(window, cx)
                        })
                        .is_err()
                });
                workspace
            },
        );
        if let Err(error) = result {
            eprintln!("Could not open the PolyCode window: {error}");
            cx.quit();
        }
        cx.activate(true);
    });
    drop(backend);
    Ok(())
}

struct Workspace {
    backend: AppHandle,
    focus: FocusHandle,
    project: String,
    nav: Navigation,
    sessions: Vec<SessionSummary>,
    session: Option<Rc<SessionRecord>>,
    requested_session: Option<String>,
    composer: Entity<Input>,
    composer_options: Option<conversation::ComposerOptions>,
    session_cache: HashMap<String, Rc<SessionRecord>>,
    transcript_lists: HashMap<String, transcript_outline::Viewport>,
    loading_sessions: HashSet<String>,
    missing_sessions: HashSet<String>,
    sash_drag: Option<panes::SashDrag>,
    pane_bounds: Rc<RefCell<HashMap<String, gpui::Bounds<gpui::Pixels>>>>,
    layout_ready: bool,
    closing_window: bool,
    layout_save: Option<Task<()>>,
    layout_revision: Arc<AtomicU64>,
    rich_text: rich_text::Cache,
    drafts: HashMap<String, Entity<Input>>,
    draft_attachments: HashMap<String, Vec<attachments::Attachment>>,
    draft_notes: HashMap<String, notebook::Card>,
    draft_plans: HashSet<String>,
    turn_edits: HashMap<String, edit_turn::Edit>,
    provider_switches: BTreeMap<String, handoff::Pending>,
    turn_action: Option<turn_actions::Picker>,
    project_appearance: project_appearance::Editor,
    mentions: mentions::State,
    plan_review: Option<planning::Review>,
    attachment_tasks: HashMap<String, usize>,
    attachment_preview: Option<Entity<files::Image>>,
    artifacts: artifact_reader::Reader,
    turns: HashMap<String, conversation::ActiveTurn>,
    finished_turns: HashMap<String, (String, String, i64)>,
    saving_sessions: HashSet<String>,
    queues: HashMap<String, queue::Queue>,
    recoveries: BTreeMap<String, recovery::Recovery>,
    notes: notebook::Notebook,
    show_notes: bool,
    beside: bool,
    files: files::Files,
    file_tab_menu: Option<files::TabMenu>,
    editor_search: Option<editor_search::FindBar>,
    file_focus: bool,
    explorer: explorer::Explorer,
    next_folder_request: u64,
    changes: HashMap<String, crate::fs::GitDiffIndex>,
    source_control: source_control::SourceControl,
    current_diff: Option<changes::Diff>,
    editor_comment: Option<diff_review::EditorComment>,
    session_reviews: HashMap<String, session_review::ReviewState>,
    settings_open: bool,
    settings: settings::Settings,
    model_catalogs: HashMap<models::Key, models::Catalog>,
    usage: HashMap<usage::Key, usage::State>,
    reminders: reminder_view::Reminders,
    terminal: dock::Dock,
    terminal_panes: HashMap<String, Entity<terminal::Terminal>>,
    updates: Vec<String>,
    release_update: release_update::State,
    error: Option<String>,
}

impl Workspace {
    fn new(backend: AppHandle, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            backend,
            focus: cx.focus_handle(),
            project: crate::default_cwd(),
            nav: Navigation::new(),
            sessions: Vec::new(),
            session: None,
            requested_session: None,
            composer: cx.new(|cx| Input::new(String::new(), cx)),
            composer_options: None,
            session_cache: HashMap::new(),
            transcript_lists: HashMap::new(),
            loading_sessions: HashSet::new(),
            missing_sessions: HashSet::new(),
            sash_drag: None,
            pane_bounds: Rc::default(),
            layout_ready: false,
            closing_window: false,
            layout_save: None,
            layout_revision: Arc::new(AtomicU64::new(0)),
            rich_text: rich_text::Cache::default(),
            drafts: HashMap::new(),
            draft_attachments: HashMap::new(),
            draft_notes: HashMap::new(),
            draft_plans: HashSet::new(),
            turn_edits: HashMap::new(),
            provider_switches: BTreeMap::new(),
            turn_action: None,
            project_appearance: project_appearance::Editor::default(),
            mentions: mentions::State::default(),
            plan_review: None,
            attachment_tasks: HashMap::new(),
            attachment_preview: None,
            artifacts: artifact_reader::Reader::default(),
            turns: HashMap::new(),
            finished_turns: HashMap::new(),
            saving_sessions: HashSet::new(),
            queues: HashMap::new(),
            recoveries: BTreeMap::new(),
            notes: notebook::Notebook::default(),
            show_notes: false,
            beside: false,
            files: files::Files::default(),
            file_tab_menu: None,
            editor_search: None,
            file_focus: false,
            explorer: explorer::Explorer::default(),
            next_folder_request: 0,
            changes: HashMap::new(),
            source_control: source_control::SourceControl::default(),
            current_diff: None,
            editor_comment: None,
            session_reviews: HashMap::new(),
            settings_open: false,
            settings: settings::Settings::default(),
            model_catalogs: HashMap::new(),
            usage: HashMap::new(),
            reminders: reminder_view::Reminders::default(),
            terminal: dock::Dock::default(),
            terminal_panes: HashMap::new(),
            updates: Vec::new(),
            release_update: release_update::State::default(),
            error: None,
        };
        let fallback = this.project.clone();
        this.request(
            move |app| {
                let native = preferences::load_file::<SavedLayout>(&app, SavedLayout::FILENAME)
                    .map(|layout| {
                        layout.map(|mut layout| {
                            layout.prune_saved_recoveries(&app);
                            layout
                        })
                    });
                let snapshot = if matches!(&native, Ok(Some(_))) {
                    None
                } else {
                    session_store::workspace_get_snapshot(app.state())?
                };
                let project = snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot["projectCwd"].as_str())
                    .filter(|project| *project != "~" && !project.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or(fallback);
                Ok((project, snapshot, native))
            },
            |this, (project, snapshot, native), cx| {
                if this.nav.projects.is_empty() {
                    match native {
                        Ok(Some(layout)) => this.apply_layout(layout, cx),
                        Ok(None) => {
                            let selected =
                                snapshot.and_then(|snapshot| this.nav.restore(&snapshot));
                            this.open_project(project, selected, cx);
                        }
                        Err(error) => {
                            let selected =
                                snapshot.and_then(|snapshot| this.nav.restore(&snapshot));
                            this.open_project(project, selected, cx);
                            this.error = Some(format!(
                                "Could not read the native workspace layout. {error}"
                            ));
                            return;
                        }
                    }
                }
                this.layout_ready = true;
            },
            cx,
        );
        this.load_preferences(cx);
        this.load_accounts(cx);
        this.watch_reminders(cx);
        this.watch_artifact_deletions(cx);
        this.load_installed_update(cx);
        cx.on_app_quit(|this, cx| {
            let save = this.flush_workspace(cx);
            async move {
                if let Some(save) = save {
                    if let Err(error) = save.await {
                        eprintln!("Could not save the workspace on quit: {error}");
                    }
                }
            }
        })
        .detach();
        updates::check(cx);
        this
    }

    fn request<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(AppHandle) -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let app = self.backend.clone();
        let result = cx.background_executor().spawn(async move { work(app) });
        cx.spawn(async move |this, cx| {
            let result = result.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(value) => apply(this, value, cx),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_project(&mut self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = selection.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            this.open_project(crate::fs::path_to_js(path), None, cx);
                        }
                    }
                    Ok(Err(error)) => this.error = Some(error.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_project(&mut self, project: String, selected: Option<String>, cx: &mut Context<Self>) {
        if self.project_is_removing(&project) {
            return;
        }
        self.source_control.close_branch_menu();
        self.rich_text.clear_selection();
        self.editor_comment = None;
        self.project_appearance.close();
        self.mentions.close();
        self.editor_search = None;
        self.file_tab_menu = None;
        let known = self
            .nav
            .projects
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&project));
        if self.project != project {
            self.nav.clear_project_session_controls();
            self.nav
                .remember_active(&self.project, self.requested_session.as_deref());
            self.switch_project_surfaces(&project);
        } else {
            self.restore_current_surfaces(&project);
        }
        self.nav.remember_project(&project);
        self.nav.close_overlays();
        self.settings_open = false;
        self.show_notes = false;
        self.beside = false;
        self.file_focus = self.files.visible;
        let selected = selected.or_else(|| self.nav.last_session(&project));
        let auto_open = !known && !self.files.visible;
        self.project = project.clone();
        self.session = None;
        self.requested_session = None;
        self.sessions.clear();
        self.ensure_terminal(cx);
        match self.nav.sidebar {
            Sidebar::Files => self.ensure_directory(cx),
            Sidebar::Changes => self.load_changes(project.clone(), cx),
            Sidebar::Sessions => {}
        }
        if selected.is_none() {
            self.load_active_file(cx);
        }
        self.request(
            move |app| {
                let sessions =
                    session_store::session_list_by_project(app.state(), project.clone())?;
                Ok((project, sessions))
            },
            move |this, (project, sessions), cx| {
                if this.project != project {
                    return;
                }
                this.sessions = sessions;
                this.nav.refresh_titles(&this.sessions);
                let selected = selected
                    .filter(|id| {
                        this.session_cache.contains_key(id)
                            || this.sessions.iter().any(|session| &session.id == id)
                    })
                    .or_else(|| this.nav.first_session(&project))
                    .or_else(|| {
                        auto_open
                            .then(|| {
                                this.sessions
                                    .iter()
                                    .find(|session| !session.archived)
                                    .map(|session| session.id.clone())
                            })
                            .flatten()
                    });
                if let Some(selected) = selected.filter(|_| this.requested_session.is_none()) {
                    this.open_session_in_project(selected, true, cx);
                }
                this.queue_layout_save(cx);
            },
            cx,
        );
        cx.notify();
    }

    fn open_session(&mut self, id: String, cx: &mut Context<Self>) {
        self.open_session_in_project(id, false, cx);
    }

    fn open_session_in_project(&mut self, id: String, keep_editor: bool, cx: &mut Context<Self>) {
        self.rich_text.clear_selection();
        let title = self
            .sessions
            .iter()
            .find(|session| session.id == id)
            .map(|session| session.title.as_str());
        self.nav.ensure_tab(&self.project, &id, title);
        self.nav.close_overlays();
        self.settings_open = false;
        self.current_diff = None;
        self.show_notes = false;
        let carry_editor = keep_editor && self.files.visible && self.requested_session.is_none();
        self.editor_search = None;
        self.focus_pane(&id, cx);
        if carry_editor {
            if let Some(editor) = self.ensure_editor_pane() {
                self.files.carry_standalone_into(editor);
            }
        }
        self.load_active_file(cx);
        self.file_focus = keep_editor && self.files.visible;
        self.ensure_terminal_panes(cx);
        let mut ids = Vec::new();
        if let Some(layout) = self.nav.layout(&id) {
            layout.chat_ids(&mut ids);
        }
        for id in &ids {
            self.pane_input(id, cx);
        }
        self.load_panes(ids, cx);
    }

    fn pane_input(&mut self, id: &str, cx: &mut Context<Self>) -> Entity<Input> {
        if let Some(input) = self.drafts.get(id) {
            return input.clone();
        }
        self.install_draft(id.to_owned(), String::new(), cx)
    }

    fn install_draft(&mut self, id: String, text: String, cx: &mut Context<Self>) -> Entity<Input> {
        let mut previous = text.clone();
        let input = cx.new(|cx| Input::new(text, cx));
        input.update(cx, |input, _| input.accept_attachments());
        let session = id.clone();
        cx.subscribe(&input, move |view, _, paste: &attachments::Paste, cx| {
            view.add_attachments(session.clone(), paste.clone(), cx);
        })
        .detach();
        let session = id.clone();
        cx.subscribe(&input, move |view, _, _: &input::Submit, cx| {
            view.send_message(&session, cx)
        })
        .detach();
        let mention_session = id.clone();
        cx.observe(&input, move |view, input, cx| {
            let text = input.read(cx).text();
            if text != previous {
                previous = text.to_owned();
                view.queue_layout_save(cx);
            }
            view.refresh_mentions(&mention_session, input, cx);
        })
        .detach();
        self.drafts.insert(id, input.clone());
        input
    }

    fn focus_pane(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.requested_session.as_deref() != Some(id) {
            self.mentions.close();
        }
        self.finished_turns.remove(id);
        self.file_focus = false;
        if self.requested_session.as_deref() != Some(id) {
            self.sash_drag = None;
        }
        self.nav.focus(id);
        self.requested_session = Some(id.to_owned());
        self.session = self.session_cache.get(id).cloned();
        self.composer = self.pane_input(id, cx);
        self.refresh_active_usage(cx);
        self.queue_layout_save(cx);
        cx.notify();
    }

    fn load_panes(&mut self, mut ids: Vec<String>, cx: &mut Context<Self>) {
        ids.retain(|id| {
            !self.session_cache.contains_key(id) && self.loading_sessions.insert(id.clone())
        });
        if ids.is_empty() {
            return;
        }
        for id in &ids {
            self.missing_sessions.remove(id);
        }
        self.request(
            move |app| {
                Ok(ids
                    .into_iter()
                    .map(|id| {
                        let session = session_store::session_get(app.state(), id.clone());
                        (id, session)
                    })
                    .collect::<Vec<_>>())
            },
            |this, records, cx| {
                for (id, record) in records {
                    this.loading_sessions.remove(&id);
                    if this.nav.layout(&id).is_none() || this.session_cache.contains_key(&id) {
                        continue;
                    }
                    match record {
                        Ok(Some(session)) => {
                            this.nav.set_title(&id, &session.title);
                            this.load_session_review(
                                id.clone(),
                                session
                                    .worktree_cwd
                                    .as_ref()
                                    .unwrap_or(&session.cwd)
                                    .clone(),
                                cx,
                            );
                            let session = Rc::new(session);
                            if this.requested_session.as_ref() == Some(&id) {
                                this.session = Some(session.clone());
                            }
                            this.session_cache.insert(id, session);
                        }
                        Ok(None) => {
                            this.missing_sessions.insert(id);
                        }
                        Err(error) => {
                            this.missing_sessions.insert(id);
                            this.error = Some(error);
                        }
                    }
                }
                this.refresh_active_usage(cx);
            },
            cx,
        );
    }

    fn empty_transcript(&self, cx: &mut Context<Self>) -> Div {
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .children(self.project_background_layer(&self.project, true))
            .child(div().text_lg().child("PolyCode"))
            .child(
                control("empty-new-session")
                    .child("New session")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.new_session(cx);
                        this.composer.read(cx).focus_handle().focus(window, cx);
                    })),
            )
            .child(
                control("empty-open-project")
                    .child("Open project…")
                    .on_click(cx.listener(|this, _, _, cx| this.choose_project(cx))),
            )
    }

    fn transcript(&mut self, id: &str, closable: bool, cx: &mut Context<Self>) -> Div {
        let layout_id = id.to_owned();
        let focus_id = layout_id.clone();
        let close_id = layout_id.clone();
        let session = self.session_cache.get(id).cloned();
        let heading = session
            .as_ref()
            .map(|session| session.title.clone())
            .unwrap_or_else(|| {
                if self.missing_sessions.contains(id) {
                    "Conversation unavailable".into()
                } else {
                    "Loading conversation…".into()
                }
            });
        let viewed = self.requested_session.as_deref() == Some(id);
        let empty = !self.turns.contains_key(id)
            && session
                .as_ref()
                .and_then(|session| session.blocks.as_array())
                .is_some_and(Vec::is_empty);
        let background = session
            .as_ref()
            .and_then(|session| self.project_background_layer(&session.cwd, empty));
        let mut view = div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .min_h_0()
            .min_w_0()
            .children(background)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.file_focus || this.requested_session.as_deref() != Some(&focus_id) {
                        this.focus_pane(&focus_id, cx);
                    }
                }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px_3()
                    .h(px(33.))
                    .flex()
                    .gap_1()
                    .items_center()
                    .text_size(theme::font_px(12.))
                    .text_color(rgb(0xa1a1a1))
                    .when(closable, |header| {
                        header.bg(rgb(if viewed { 0x272727 } else { 0x1d1d1d }))
                    })
                    .child(if closable {
                        self.pane_handle(id, heading).into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(heading)
                            .into_any_element()
                    })
                    .when(viewed, |header| {
                        header
                            .child(
                                control(format!("split-right-{layout_id}"))
                                    .p_1()
                                    .child("Split right")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.split_session(None, panes::Direction::Right, cx);
                                        this.composer.read(cx).focus_handle().focus(window, cx);
                                    })),
                            )
                            .child(
                                control("split-terminal")
                                    .p_1()
                                    .child("Terminal pane")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_terminal_pane(window, cx);
                                    })),
                            )
                            .child(
                                control(format!("split-down-{layout_id}"))
                                    .p_1()
                                    .child("Split down")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.split_session(None, panes::Direction::Down, cx);
                                        this.composer.read(cx).focus_handle().focus(window, cx);
                                    })),
                            )
                    })
                    .when(closable, |header| {
                        header.child(
                            control(format!("close-pane-{layout_id}"))
                                .px_2()
                                .py_1()
                                .aria_label("Close pane")
                                .child("×")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.close_pane(&close_id, cx)
                                })),
                        )
                    }),
            );
        let Some(session) = session else { return view };
        let live = self.live_turn(id);
        let committed = session.blocks.as_array().map_or(0, Vec::len);
        let committed = self
            .turns
            .get(id)
            .map_or(committed, |turn| turn.visible_history_length(committed));
        let count = committed + live.len();
        let composer = self.composer_view(&session, cx);
        let viewport = self
            .transcript_lists
            .entry(layout_id.clone())
            .or_insert_with(|| transcript_outline::Viewport::new(count));
        let state = viewport.list.clone();
        let previous = state.item_count();
        if count > previous {
            state.splice(previous..previous, count - previous);
        } else if count < previous {
            state.splice(count..previous, 0);
        }
        if let Some(turn) = self.turns.get_mut(id) {
            if std::mem::take(&mut turn.anchor_pending) {
                state.scroll_to(gpui::ListOffset {
                    item_ix: committed,
                    offset_in_item: px(0.),
                });
            }
        }

        let transcript_navigation = viewport.navigation(&session, committed, &live, cx);
        let cache = self.rich_text.clone();
        let bubbles = self.settings.general().chat_bubbles;
        let notes_enabled = self.settings.general().notes_enabled;
        let app = self.backend.clone();
        let workspace = cx.entity().downgrade();
        let cwd = session
            .worktree_cwd
            .as_ref()
            .unwrap_or(&session.cwd)
            .clone();
        let transcript = list(state, move |index, _, _| {
            let key = format!("{layout_id}-{index}");
            let block = if index < committed {
                session.blocks.get(index)
            } else {
                live.get(index - committed)
            };
            if let Some(block) = block {
                return div()
                    .w_full()
                    .px_4()
                    .pr(px(30.))
                    .py_1()
                    .when(bubbles && block["role"] == "user", |row| {
                        row.flex().justify_end().pl(px(48.))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .when(bubbles && block["role"] == "user", |row| {
                                row.max_w(gpui::relative(0.86))
                            })
                            .child(rich_text::stored_message(
                                &cache,
                                &key,
                                block,
                                &cwd,
                                &app,
                                &workspace,
                                &session.id,
                                notes_enabled,
                            ))
                            .children(artifact_reader::cards(&key, block, &workspace))
                            .when(index < committed && block["role"] == "assistant", |row| {
                                let content = block["text"].as_str().unwrap_or_default().trim();
                                if content.is_empty() {
                                    return row;
                                }
                                let session_id = session.id.clone();
                                let text = content.to_owned();
                                let target = workspace.clone();
                                let copy = text.clone();
                                let copy_target = workspace.clone();
                                let turn_id = block["id"]
                                    .as_str()
                                    .filter(|_| turn_actions::last_answer(&session.blocks, index));
                                let caption = turn_id.and_then(|_| {
                                    turn_actions::completion_caption(&session.blocks, index)
                                });
                                row.child(
                                    div()
                                        .w_full()
                                        .max_w(px(800.))
                                        .mx_auto()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_end()
                                        .when_some(caption, |controls, caption| {
                                            controls.child(
                                                div()
                                                    .flex_1()
                                                    .text_xs()
                                                    .text_color(rgb(0xa8a8a8))
                                                    .child(caption),
                                            )
                                        })
                                        .child(
                                            control(format!("copy-reply-{key}"))
                                                .p_1()
                                                .text_xs()
                                                .child("Copy")
                                                .on_click(move |_, _, cx| {
                                                    cx.write_to_clipboard(
                                                        gpui::ClipboardItem::new_string(
                                                            copy.clone(),
                                                        ),
                                                    );
                                                    let _ = copy_target.update(cx, |view, _| {
                                                        view.play_cue(sound::Cue::Copy);
                                                    });
                                                }),
                                        )
                                        .when(notes_enabled, |controls| {
                                            controls.child(
                                                control(format!("save-note-{key}"))
                                                    .p_1()
                                                    .text_xs()
                                                    .child("Save to Notes")
                                                    .on_click(move |_, _, cx| {
                                                        let _ = target.update(cx, |view, cx| {
                                                            view.save_message_as_note(
                                                                &session_id,
                                                                text.clone(),
                                                                cx,
                                                            )
                                                        });
                                                    }),
                                            )
                                        })
                                        .when_some(turn_id, |controls, block| {
                                            controls.children(turn_actions::buttons(
                                                &key,
                                                &session.id,
                                                block,
                                                &workspace,
                                            ))
                                        }),
                                )
                            }),
                    )
                    .into_any_element();
            }
            div().h_0().into_any_element()
        });
        view = view
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(transcript.flex_1().min_h_0())
                    .children(transcript_navigation),
            )
            .child(div().w_full().px_3().pb_3().child(composer));
        view
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use navigation::{
            Back, CloseTab, FindFile, NewTab, SaveFile, Search, SplitDown, SplitRight,
            ToggleSidebar, ToggleTerminal,
        };
        if theme::apply(self.settings.appearance(), window.appearance()) {
            self.rich_text.clear();
            // Repaint cached child views, including inactive terminal tabs when reopened.
            window.refresh();
        }
        window.set_rem_size(theme::font_px(16.));
        div()
            .key_context("PolyCode")
            .track_focus(&self.focus)
            .size_full()
            .font_family("Segoe UI")
            .text_size(theme::font_px(13.))
            .bg(rgb(0x171717))
            .text_color(rgb(0xebebeb))
            .flex()
            .relative()
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    this.move_sash(event, cx);
                    this.move_dock_sash(event, window, cx);
                    this.move_sidebar_sash(event, window, cx);
                    this.move_artifact_sash(event, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let sash = this.sash_drag.take().is_some();
                    let dock = this.terminal.finish_resize();
                    if this.nav.sidebar_resize.take().is_some() {
                        cx.notify();
                    }
                    if this.artifacts.finish_resize() {
                        cx.notify();
                    }
                    if sash || dock {
                        this.queue_layout_save(cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_session(None, panes::Direction::Right, cx);
                this.composer.read(cx).focus_handle().focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_session(None, panes::Direction::Down, cx);
                this.composer.read(cx).focus_handle().focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &navigation::FocusLeft, window, cx| {
                this.focus_adjacent_pane(panes::Direction::Right, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &navigation::FocusRight, window, cx| {
                this.focus_adjacent_pane(panes::Direction::Right, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &navigation::FocusUp, window, cx| {
                this.focus_adjacent_pane(panes::Direction::Down, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &navigation::FocusDown, window, cx| {
                this.focus_adjacent_pane(panes::Direction::Down, false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| {
                this.new_session(cx);
                this.composer.read(cx).focus_handle().focus(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.handle_close_tab(window, cx)),
            )
            .on_action(cx.listener(|this, _: &navigation::NextTab, window, cx| {
                this.cycle_workspace_tab(false, window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &navigation::PreviousTab, window, cx| {
                    this.cycle_workspace_tab(true, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.nav.sidebar_open = !this.nav.sidebar_open;
                this.queue_layout_save(cx);
                cx.notify();
            }))
            .on_action(
                cx.listener(|this, _: &ToggleTerminal, window, cx| {
                    this.toggle_terminal(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &Search, window, cx| this.open_search(window, cx)))
            .on_action(
                cx.listener(|this, _: &FindFile, window, cx| this.open_file_picker(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &navigation::RecentModels, window, cx| {
                    if let Some(id) = this.requested_session.clone() {
                        this.toggle_recent_models(&id, window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &navigation::FindInEditor, window, cx| {
                    this.open_editor_find(false, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &navigation::ReplaceInEditor, window, cx| {
                    this.open_editor_find(true, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &navigation::FindNext, _, cx| {
                this.next_editor_match(false, cx)
            }))
            .on_action(cx.listener(|this, _: &navigation::FindPrevious, _, cx| {
                this.next_editor_match(true, cx)
            }))
            .on_action(cx.listener(|this, _: &SaveFile, _, cx| {
                if this.files.visible && this.file_focus {
                    this.save_file(cx);
                } else if this.show_notes || this.beside {
                    this.save_note(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Back, window, cx| {
                if this.rich_text.clear_selection() {
                    this.composer.read(cx).focus_handle().focus(window, cx);
                    cx.notify();
                    return;
                }
                if this.project_appearance.close() || this.nav.close_project_menu() {
                    cx.notify();
                    return;
                }
                if this.dismiss_diff_comment() {
                    cx.notify();
                    return;
                }
                if !this.settings_open && this.nav.search.is_none() && this.mentions.close() {
                    cx.notify();
                    return;
                }
                if this.release_update.close_notes() {
                    cx.notify();
                    return;
                }
                if this.file_tab_menu.take().is_some() {
                    cx.notify();
                    return;
                }
                if this.nav.cancel_session_rename()
                    || this.nav.close_folder_controls()
                    || this.close_session_filters()
                {
                    cx.notify();
                    return;
                }
                if this.source_control.close_branch_menu() {
                    cx.notify();
                    return;
                }
                if this.attachment_preview.take().is_some() {
                    cx.notify();
                    return;
                }
                if this.composer_options.take().is_some() {
                    this.composer.read(cx).focus_handle().focus(window, cx);
                    cx.notify();
                    return;
                }
                if this.turn_action.take().is_some() || this.plan_review.take().is_some() {
                    this.composer.read(cx).focus_handle().focus(window, cx);
                    cx.notify();
                    return;
                }
                if this.editor_search.is_some() {
                    this.close_editor_find(window, cx);
                    return;
                }
                if !this.settings_open
                    && !this.show_notes
                    && this.nav.search.is_none()
                    && this.artifacts.close()
                {
                    cx.notify();
                    return;
                }
                if this.nav.search.is_some()
                    || this.settings_open
                    || this.show_notes
                    || this.explorer.has_overlay()
                {
                    this.nav.close_overlays();
                    this.settings_open = false;
                    this.show_notes = false;
                    this.explorer.close_overlay();
                    cx.notify();
                }
            }))
            .when(self.nav.sidebar_open, |body| body.child(self.sidebar(cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(self.title_tabs(cx))
                    .when_some(self.error.clone(), |body, error| {
                        body.child(
                            div()
                                .px_3()
                                .py_1()
                                .flex()
                                .items_center()
                                .gap_2()
                                .bg(rgb(0x4c292a))
                                .child(div().flex_1().min_w_0().child(error))
                                .child(control("dismiss-error").p_1().child("×").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.error = None;
                                        cx.notify();
                                    }),
                                )),
                        )
                    })
                    .when(!self.updates.is_empty(), |body| {
                        body.child(
                            div()
                                .px_3()
                                .py_1()
                                .bg(rgb(0x252f3b))
                                .flex()
                                .items_center()
                                .child(div().flex_1().children(self.updates.iter().cloned()))
                                .child(
                                    control("dismiss-cli-updates")
                                        .p_1()
                                        .child("Dismiss")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.updates.clear();
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when(self.explorer.has_overlay(), |body| {
                        body.child(self.explorer_overlay(cx))
                    })
                    .children(self.reminder_notices(cx))
                    .children(self.recovery_notices(cx))
                    .children(self.release_update_notice(cx))
                    .child({
                        let center = div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .child(div().flex_1().min_w_0().min_h_0().child(
                                if self.nav.search.is_some() {
                                    self.search_view(cx)
                                } else if self.settings_open {
                                    self.settings_view(cx)
                                } else if self.show_notes {
                                    self.notes_view(cx)
                                } else if self.current_diff.is_some() {
                                    self.diff_view(cx)
                                } else if self.files.visible && self.requested_session.is_none() {
                                    self.files_view(None, cx)
                                } else {
                                    self.workspace_panes(cx)
                                },
                            ))
                            .when(
                                self.beside
                                    && !self.show_notes
                                    && !self.settings_open
                                    && self.nav.search.is_none(),
                                |body| {
                                    body.child(
                                        div()
                                            .w(px(360.))
                                            .max_w(gpui::relative(0.45))
                                            .flex_shrink_0()
                                            .border_l_1()
                                            .border_color(rgb(0x303030))
                                            .child(self.notes_view(cx)),
                                    )
                                },
                            )
                            .children(self.artifact_reader_view(cx));
                        self.layout_with_dock(center, cx)
                    })
                    .children(self.account_menu(cx))
                    .children(self.branch_menu(cx))
                    .child(self.footer(cx)),
            )
            .children(self.file_tab_menu(cx))
            .when_some(self.attachment_preview.clone(), |view, image| {
                view.child(
                    div()
                        .id("attachment-lightbox")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .flex()
                        .flex_col()
                        .p_5()
                        .gap_2()
                        .occlude()
                        .bg(gpui::rgba(0x0b0b0be8))
                        .child(
                            div().flex().justify_end().child(
                                control("close-attachment-preview")
                                    .aria_label("Close image preview")
                                    .child("Close")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.attachment_preview = None;
                                        cx.notify();
                                    })),
                            ),
                        )
                        .child(div().flex_1().min_h_0().child(image)),
                )
            })
            .children(self.release_notes_dialog(cx))
    }
}

fn control(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .px_3()
        .py_2()
        .rounded_md()
        .cursor_pointer()
        .hover(|row| row.bg(rgb(0x292929)))
}
