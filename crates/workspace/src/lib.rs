pub use sandbox_backups::{backup_cache, backups};
pub use sandbox_platform::database;
use sandbox_runtime::Runtime;
pub use sandbox_sandboxes::sandbox;
pub use sandbox_settings::settings;
pub use sandbox_telemetry::logging;
pub use sandbox_telemetry::process_log;
use sandbox_ui::project_picker::{PickerEvent, ProjectEntry, ProjectPicker};
use sandbox_ui::selectable_text::SelectableText;
pub use sandbox_ui::{icons, text_input, theme};
use std::sync::Arc;
mod logs_view;
use sandbox_ui::titlebar_style as titlebar;
mod sandboxes_view;
mod settings_view;
use crate::theme::ThemePalette as _;
use gpui::{
    App, Application, Bounds, Context, Div, FocusHandle, KeyBinding, TitlebarOptions, Window,
    WindowBounds, WindowOptions, actions, div, prelude::*, px, rgb, size,
};

mod backups_view;
use icons::{Assets, Icon};
use sandbox_core::{Project, StorageConfig, normalize_prefix, valid_project_id};
use settings::{Settings, SettingsModel};
use text_input::TextInput;
use theme::{Palette, ThemeMode};

actions!(
    workspace,
    [
        ToggleSidebar,
        ToggleLogs,
        OpenSettings,
        FocusNext,
        FocusPrevious,
        QuitSandbox
    ]
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Backups,
    Processes,
    Sandboxes,
}

/// Catalog setting holding the project to reopen at the next start.
const SELECTED_PROJECT: &str = "selected_project";

impl Section {
    const ALL: [Self; 3] = [Self::Backups, Self::Processes, Self::Sandboxes];

    fn label(self) -> &'static str {
        match self {
            Self::Backups => "Backups",
            Self::Processes => "Processes",
            Self::Sandboxes => "Sandboxes",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Backups => Icon::Archive,
            Self::Processes => Icon::Terminal,
            Self::Sandboxes => Icon::Box,
        }
    }
}

struct Workspace {
    application: Arc<Runtime>,
    active_section: Section,
    sidebar_open: bool,
    focus_handle: FocusHandle,
    settings: Settings,
    settings_model: gpui::Entity<SettingsModel>,
    settings_window: Option<gpui::WindowHandle<settings_view::SettingsWindow>>,
    projects: Vec<Project>,
    selected: String,
    /// A project whose removal is running; switches are paused until it is gone.
    deleting: Option<String>,
    /// The project picker in the titlebar.
    project_picker: gpui::Entity<ProjectPicker>,
    /// What the project picker asked for. Its events arrive without the
    /// window, so `render` carries the request out.
    picker_request: Option<PickerRequest>,
    project_form: Option<ProjectForm>,
    project_confirm: bool,
    backups: gpui::Entity<backups_view::BackupsView>,
    sandbox: gpui::Entity<sandboxes_view::SandboxesView>,
    logs: gpui::Entity<logs_view::LogsView>,
    exit_confirmation: bool,
    exit_wait: bool,
    exit_focus: [FocusHandle; 3],
    exit_focus_index: usize,
    focus_exit: bool,
    logs_open: bool,
    logs_width: f32,
    resizing_logs: Option<(gpui::Pixels, f32)>,
}

struct ProjectForm {
    /// None creates a new project; Some edits the given one.
    editing: Option<Project>,
    name: gpui::Entity<TextInput>,
    prefix: gpui::Entity<TextInput>,
    /// Backups location: a chosen project folder, or None for the application folder.
    folder: Option<std::path::PathBuf>,
    /// S3 connection fields: endpoint, bucket, region, access key, secret key.
    connection: [gpui::Entity<TextInput>; 5],
    error: Option<String>,
}

/// What the project picker asked for and the window is needed for.
#[derive(Clone, Copy)]
enum PickerRequest {
    /// The form that creates a project.
    NewProject,
    /// The form that renames the selected project.
    Rename,
    /// The confirmation of deleting the selected project.
    Delete,
}

impl Workspace {
    fn new(window: &mut Window, application: Arc<Runtime>, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);
        cx.observe_window_bounds(window, |this, _, cx| {
            this.logs.update(cx, |logs, cx| logs.remeasure(cx));
            cx.notify();
        })
        .detach();
        cx.observe_window_appearance(window, |this, _, cx| {
            if this.settings.theme == ThemeMode::System {
                this.backups.update(cx, |_, cx| cx.notify());
                this.logs.update(cx, |logs, cx| logs.remeasure(cx));
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_activation(window, |_, _, cx| cx.notify())
            .detach();
        let settings_model = cx.new(|_| SettingsModel::load());
        let settings = settings_model.read(cx).value.clone();
        let project_picker = cx.new(|cx| ProjectPicker::new(settings.theme, cx));
        cx.subscribe(
            &project_picker,
            |this, _, event: &PickerEvent, cx| match event {
                PickerEvent::Selected(id) => this.select_project(id, cx),
                PickerEvent::NewProject => this.queue_picker(PickerRequest::NewProject, cx),
                PickerEvent::Rename => this.queue_picker(PickerRequest::Rename, cx),
                PickerEvent::Delete => this.queue_picker(PickerRequest::Delete, cx),
            },
        )
        .detach();
        cx.observe(&settings_model, |this, model, cx| {
            this.settings = model.read(cx).value.clone();
            this.application.configure(&this.settings);
            let theme = this.settings.theme;
            this.logs.update(cx, |logs, cx| logs.set_theme(theme, cx));
            this.sandbox.update(cx, |sandbox, cx| {
                sandbox.configure_logs(&this.settings);
                sandbox.set_theme(theme, cx);
            });
            this.backups.update(cx, |backups, cx| {
                backups.set_theme(theme, cx);
            });
            this.project_picker
                .update(cx, |picker, cx| picker.set_theme(theme, cx));
            cx.notify();
        })
        .detach();
        let logs = cx.new(|cx| logs_view::LogsView::new(settings.theme, cx));
        let service = application.backups();
        let manager = application.manager();
        let projects = application.catalog.projects().unwrap_or_default();
        let backups = cx.new(|cx| backups_view::BackupsView::new(service, settings.theme, cx));
        let sandbox = cx.new(|cx| {
            sandboxes_view::SandboxesView::new(application.clone(), manager, &settings, cx)
        });
        cx.subscribe(
            &sandbox,
            |this, _, _: &sandboxes_view::ViewProcesses, cx| {
                this.active_section = Section::Processes;
                cx.notify();
            },
        )
        .detach();
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |workspace, cx| {
                if workspace.application.exit_ready() {
                    true
                } else {
                    workspace.request_exit(cx);
                    false
                }
            })
            .unwrap_or(true)
        });
        cx.on_app_quit(|workspace, _cx| {
            if let Err(error)=workspace.application.shutdown_blocking() {tracing::error!(target:"app::sandbox",%error,"Shutdown failed; retry closing to try again");}
            async {}
        })
        .detach();

        cx.spawn(async move |workspace, cx| {
            loop {
                gpui::Timer::after(std::time::Duration::from_millis(200)).await;
                if workspace
                    .update(cx, |workspace, cx| {
                        if workspace.exit_wait
                            && !workspace.application.database_operation_running()
                        {
                            workspace.exit_wait = false;
                            workspace.application.begin_shutdown();
                        }
                        if workspace.application.exit_ready() {
                            cx.quit();
                            return;
                        }
                        if workspace.application.is_stopping() {
                            workspace
                                .sandbox
                                .update(cx, |view, cx| view.set_stopping(true, cx));
                            cx.notify();
                        }
                        // Project removal finishes on a background worker; the manager
                        // map entry disappearing marks completion.
                        if let Some(id) = workspace.deleting.clone()
                            && workspace.application.manager_for(&id).is_none()
                        {
                            workspace.deleting = None;
                            workspace.load_projects();
                            workspace.sync_project_views(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let selected = application
            .catalog
            .setting::<String>(SELECTED_PROJECT)
            .ok()
            .filter(|id| projects.iter().any(|project| &project.id == id))
            .or_else(|| projects.first().map(|project| project.id.clone()))
            .unwrap_or_default();
        let mut workspace = Self {
            application,
            active_section: Section::Backups,
            sidebar_open: true,
            focus_handle,
            settings,
            settings_model,
            settings_window: None,
            projects,
            selected,
            deleting: None,
            project_picker,
            picker_request: None,
            project_form: None,
            project_confirm: false,
            backups,
            sandbox,
            logs,
            exit_confirmation: false,
            exit_wait: false,
            exit_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            exit_focus_index: 0,
            focus_exit: false,
            logs_open: false,
            logs_width: 420.,
            resizing_logs: None,
        };
        #[cfg(debug_assertions)]
        if std::env::var_os("SANDBOX_TEST_DATA_DIR").is_some()
            && std::env::var_os("SANDBOX_UI_PREVIEW").is_some()
            && let Ok("sandbox") = std::env::var("SANDBOX_UI_PREVIEW_SCREEN").as_deref()
        {
            workspace.active_section = Section::Sandboxes;
        }
        if !workspace.projects.is_empty() {
            workspace.sync_project_views(cx);
        }
        workspace
    }

    fn request_exit(&mut self, cx: &mut Context<Self>) {
        if self.application.database_operation_running() {
            self.exit_wait = false;
            self.exit_confirmation = true;
            self.focus_exit = true;
            self.exit_focus_index = 0;
            cx.notify();
        } else {
            self.application.begin_shutdown();
        }
    }
    fn exit_modal(&self, p: Palette, cx: &Context<Self>) -> Div {
        div().absolute().inset_0().bg(gpui::black().opacity(0.3)).occlude().flex().items_center().justify_center()
            .on_key_down(cx.listener(|v,e:&gpui::KeyDownEvent,window,cx|{match e.keystroke.key.as_str(){"escape"=>{v.exit_confirmation=false;v.focus_handle.focus(window);cx.notify();},"tab"=>{v.exit_focus_index=(v.exit_focus_index+if e.keystroke.modifiers.shift{2}else{1})%3;v.exit_focus[v.exit_focus_index].focus(window);},_=>return}cx.stop_propagation();}))
            .child(div().max_w(px(500.)).max_w_full().p_4().flex().flex_col().gap_3().rounded_md().shadow_lg().bg(rgb(p.editor_background)).text_color(rgb(p.text))
                .child("A database operation is still running")
                .child(div().text_sm().child("Wait for completion or cancel the operation before closing. Active databases and your project will keep running."))
                .child(div().flex().flex_wrap().gap_2().children(["Keep open","Wait and close","Cancel operation and close"].into_iter().enumerate().map(|(index,label)|{
                    div().id(("exit-choice",index)).track_focus(&self.exit_focus[index]).tab_index(0).px_2().h(px(28.)).flex().items_center().rounded_sm().border_1().border_color(rgb(p.border)).cursor_pointer().hover(|d|d.bg(rgb(p.element_hover))).focus(|d|d.border_color(rgb(p.border_focused)))
                    .on_click(cx.listener(move|v,_,_,cx|{v.exit_confirmation=false;if index==1{v.exit_wait=true;}else if index==2{v.application.begin_shutdown();}cx.notify();}))
                    .on_key_down(cx.listener(move|v,e:&gpui::KeyDownEvent,_,cx|{if matches!(e.keystroke.key.as_str(),"enter"|"space"){v.exit_confirmation=false;if index==1{v.exit_wait=true;}else if index==2{v.application.begin_shutdown();}cx.notify();cx.stop_propagation();}})).child(label)
                }))))
    }
    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        tracing::debug!(target:"app::ui",open=self.sidebar_open,"Navigation toggled");
        cx.notify();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.settings_window
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        let model = self.settings_model.clone();
        let bounds = Bounds::centered(None, size(px(1000.), px(740.)), cx);
        match cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(760.), px(500.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Settings — Sandbox".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| settings_view::SettingsWindow::new(model, window, cx)),
        ) {
            Ok(handle) => {
                self.settings_window = Some(handle);
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
            Err(error) => {
                tracing::error!(target: "app::ui", %error, "Could not open settings window");
            }
        }
    }

    fn toggle_logs(&mut self, cx: &mut Context<Self>) {
        self.logs_open = !self.logs_open;
        tracing::debug!(target:"app::ui",open=self.logs_open,"Log panel toggled");
        cx.notify();
    }

    fn welcome(&self, palette: Palette, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_1()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .p_8()
            .child(div().text_xl().child("Welcome to Sandbox"))
            .child(div().max_w(px(480.)).text_sm().text_center().text_color(rgb(palette.text_muted)).child(
                "Create a project to download database backups from S3 or import local archives. Backups can live in the application folder or in a project folder of your choice.",
            ))
            .child(text_button(
                "welcome-new-project",
                "Create project",
                palette,
                cx,
                |v, window, cx| v.open_project_form(None, window, cx),
            ))
    }

    fn load_projects(&mut self) {
        match self.application.catalog.projects() {
            Ok(projects) => self.projects = projects,
            Err(error) => {
                tracing::error!(target: "app::ui", %error, "Could not load projects");
                return;
            }
        }
        if !self
            .projects
            .iter()
            .any(|project| project.id == self.selected)
        {
            self.selected = self
                .projects
                .first()
                .map(|project| project.id.clone())
                .unwrap_or_default();
            self.remember_selection();
        }
    }
    fn remember_selection(&self) {
        if let Err(error) = self
            .application
            .catalog
            .save_setting(SELECTED_PROJECT, &self.selected)
        {
            tracing::warn!(target: "app::ui", %error, "Could not remember the selected project");
        }
    }

    fn selected_project(&self) -> Option<Project> {
        self.projects
            .iter()
            .find(|project| project.id == self.selected)
            .cloned()
    }

    fn sync_project_views(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.selected_project() else {
            return;
        };
        let manager = self.application.manager_for(&project.id);
        self.backups
            .update(cx, |view, cx| view.set_project(&project, cx));
        self.sandbox
            .update(cx, |view, cx| view.set_project(&project, manager, cx));
    }

    fn select_project(&mut self, id: &str, cx: &mut Context<Self>) {
        // Checks may still be running for the previous project: their results
        // are retired. Only an operation in progress pins the selection.
        if self.deleting.is_some()
            || self.selected == id
            || self.backups.read(cx).updating()
            || !self.projects.iter().any(|project| project.id == id)
        {
            return;
        }
        self.selected = id.to_string();
        self.remember_selection();
        self.sync_project_views(cx);
        tracing::debug!(target: "app::ui", project = id, "Project selected");
        cx.notify();
    }

    /// The projects as the titlebar picker lists them.
    fn project_entries(&self) -> Vec<ProjectEntry> {
        self.projects
            .iter()
            .map(|project| ProjectEntry {
                id: project.id.clone(),
                name: project.name.clone(),
            })
            .collect()
    }

    /// Why another project cannot be chosen now, when it cannot.
    fn switch_blocker(&self, cx: &App) -> Option<String> {
        if let Some(id) = &self.deleting {
            let name = self
                .projects
                .iter()
                .find(|project| &project.id == id)
                .map(|project| project.name.as_str())
                .unwrap_or("the project");
            return Some(format!(
                "Wait for {name} to be deleted before switching projects."
            ));
        }
        if self.backups.read(cx).updating() {
            return Some(
                "Wait for the backup operation to finish before switching projects.".into(),
            );
        }
        None
    }

    /// The picker asked for something that needs the window, which its
    /// events do not carry: `render` does it.
    fn queue_picker(&mut self, request: PickerRequest, cx: &mut Context<Self>) {
        self.picker_request = Some(request);
        cx.notify();
    }

    fn open_project_form(
        &mut self,
        editing: Option<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let theme = self.settings.theme;
        let name = cx.new(|cx| {
            let mut input = TextInput::new(
                editing
                    .as_ref()
                    .map(|project| project.name.clone())
                    .unwrap_or_default(),
                false,
                theme,
                cx,
            );
            input.set_placeholder("Project name");
            input
        });
        let prefix = cx.new(|cx| {
            let mut input = TextInput::new(
                editing
                    .as_ref()
                    .map(|project| project.s3_prefix.clone())
                    .unwrap_or_default(),
                false,
                theme,
                cx,
            );
            input.set_placeholder("demo/");
            input
        });
        let folder = editing
            .as_ref()
            .and_then(|project| project.backups_dir.clone());
        let saved = editing
            .as_ref()
            .and_then(|project| project.storage.clone())
            .unwrap_or_default();
        let saved = [
            saved.endpoint,
            saved.bucket,
            saved.region,
            saved.access_key,
            saved.secret_key,
        ];
        let placeholders = [
            "https://s3.example.com",
            "bucket",
            "region",
            "Access key",
            "Secret key",
        ];
        let connection = std::array::from_fn(|index| {
            cx.new(|cx| {
                let mut input = TextInput::new(saved[index].clone(), index >= 3, theme, cx);
                input.set_placeholder(placeholders[index]);
                input
            })
        });
        self.project_form = Some(ProjectForm {
            editing,
            name,
            prefix,
            folder,
            connection,
            error: None,
        });
        self.project_form
            .as_ref()
            .unwrap()
            .name
            .read(cx)
            .focus(window);
        cx.notify();
    }

    fn choose_project_folder(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose the folder where backups will be stored".into()),
        });
        cx.spawn(async move |view, cx| {
            let mut path = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                _ => return, // The dialog was cancelled.
            };
            if path.len() != 1 {
                return;
            }
            let path = path.pop().unwrap();
            let _ = view.update(cx, |view, cx| {
                if let Some(form) = view.project_form.as_mut() {
                    form.folder = Some(path);
                    form.error = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_project_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.project_form = None;
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn submit_project_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editing, name, prefix_input, folder, connection)) =
            self.project_form.as_ref().map(|form| {
                let connection: [String; 5] =
                    std::array::from_fn(|index| form.connection[index].read(cx).value());
                (
                    form.editing.clone(),
                    form.name.read(cx).value(),
                    form.prefix.read(cx).value(),
                    form.folder.clone(),
                    connection,
                )
            })
        else {
            return;
        };
        let mut fail = |message: String, cx: &mut Context<Self>| {
            if let Some(form) = self.project_form.as_mut() {
                form.error = Some(message);
            }
            cx.notify();
        };
        let name = name.trim().to_string();
        if name.is_empty() {
            fail("Enter a project name.".into(), cx);
            return;
        }
        let prefix = match normalize_prefix(&prefix_input) {
            Ok(prefix) => prefix,
            Err(error) => {
                fail(format!("{error:#}"), cx);
                return;
            }
        };
        let storage = if connection.iter().all(|value| value.trim().is_empty()) {
            None
        } else {
            let config = StorageConfig {
                endpoint: connection[0].trim().into(),
                bucket: connection[1].trim().into(),
                region: connection[2].trim().into(),
                access_key: connection[3].clone(),
                secret_key: connection[4].clone(),
            };
            match config.validate() {
                Ok(()) => Some(config),
                Err(error) => {
                    fail(format!("{error:#}"), cx);
                    return;
                }
            }
        };
        if storage.is_some() && self.application.backups().busy() {
            fail(
                "Wait for the current backup operations before changing the connection.".into(),
                cx,
            );
            return;
        }
        if let Some(config) = &storage {
            crate::logging::register_credentials(&config.access_key, &config.secret_key);
        }
        match editing {
            None => {
                let id = slug_from_name(&name);
                if !valid_project_id(&id) {
                    fail("The name must contain latin letters or digits.".into(), cx);
                } else if self.projects.iter().any(|project| project.id == id) {
                    fail("A project with this name already exists.".into(), cx);
                } else {
                    let project = Project {
                        id: id.clone(),
                        name,
                        s3_prefix: prefix,
                        backups_dir: folder,
                        storage,
                    };
                    match self.application.create_project(&project) {
                        Ok(_) => {
                            self.project_form = None;
                            self.load_projects();
                            self.selected = id;
                            self.remember_selection();
                            self.sync_project_views(cx);
                            self.focus_handle.focus(window);
                        }
                        Err(error) => fail(format!("{error:#}"), cx),
                    }
                }
            }
            Some(mut project) => {
                project.name = name;
                project.s3_prefix = prefix;
                project.storage = storage;
                match self.application.catalog.save_project(&project) {
                    Ok(()) => {
                        self.project_form = None;
                        self.load_projects();
                        self.sync_project_views(cx);
                        self.focus_handle.focus(window);
                    }
                    Err(error) => fail(format!("{error:#}"), cx),
                }
            }
        }
        cx.notify();
    }

    fn request_delete_project(&mut self, cx: &mut Context<Self>) {
        if self.selected_project().is_some() {
            self.project_confirm = true;
            cx.notify();
        }
    }

    fn delete_selected_project(&mut self, cx: &mut Context<Self>) {
        self.project_confirm = false;
        let Some(project) = self.selected_project() else {
            return;
        };
        if let Err(error) = self.application.delete_project(&project) {
            tracing::error!(target: "app::ui", %error, "Could not start project deletion");
            return;
        }
        self.deleting = Some(project.id.clone());
        cx.notify();
    }

    fn project_form_modal(&self, p: Palette, cx: &Context<Self>) -> Div {
        let form = self.project_form.as_ref().expect("project form");
        let folder_nonempty = form.folder.as_ref().is_some_and(|dir| {
            std::fs::read_dir(dir)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false)
        });
        div().absolute().inset_0().bg(gpui::black().opacity(0.3)).occlude().flex().items_center().justify_center()
            .on_key_down(cx.listener(|v, e: &gpui::KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" {
                    v.close_project_form(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().w(px(480.)).max_w_full().p_5().flex().flex_col().gap_3().rounded_md().border_1().border_color(rgb(p.border)).bg(rgb(p.editor_background)).shadow_lg()
                .child(div().text_lg().child(if form.editing.is_some() { "Rename project" } else { "New project" }))
                .child(div().text_sm().text_color(rgb(p.text_muted)).child("Name"))
                .child(form.name.clone())
                .child(div().text_sm().text_color(rgb(p.text_muted)).child("S3 prefix (optional)"))
                .child(form.prefix.clone())
                .child(div().text_sm().text_color(rgb(p.text_muted)).child(
                    "Backups are looked up at <prefix>ch/ and <prefix>mysql/ in the bucket; an empty prefix uses the root ch/ and mysql/.",
                ))
                .when(form.editing.is_none(), |el| {
                    el.child(div().flex().flex_col().gap_2()
                        .child(div().text_sm().text_color(rgb(p.text_muted)).child("Backups location"))
                        .child(div().flex().flex_wrap().gap_2()
                            .child(text_button("location-application", "Application folder", p, cx, |v, _, cx| {
                                if let Some(form) = v.project_form.as_mut() {
                                    form.folder = None;
                                }
                                cx.notify();
                            }).when(form.folder.is_none(), |el| el.bg(rgb(p.element_selected))))
                            .child(text_button("location-project-folder", "Project folder", p, cx, |v, _, cx| {
                                v.choose_project_folder(cx);
                            }).when(form.folder.is_some(), |el| el.bg(rgb(p.element_selected)))))
                        .when(form.folder.is_some(), |el| el
                            .child(div().text_sm().text_color(rgb(p.text_muted)).child(
                                form.folder.clone().map(|dir| dir.display().to_string()).unwrap_or_default(),
                            ))
                            .child(text_button("choose-project-folder", "Choose another folder…", p, cx, |v, _, cx| {
                                v.choose_project_folder(cx);
                            })))
                        .when(folder_nonempty, |el| el.child(
                            div().text_sm().text_color(rgb(p.text_muted)).child(
                                "The selected folder is not empty. We recommend a dedicated folder for backups.",
                            ),
                        )))
                })
                .child(div().text_sm().text_color(rgb(p.text_muted)).child("S3 connection (optional)"))
                .children(form.connection.iter().cloned())
                .child(div().text_sm().text_color(rgb(p.text_muted)).child(
                    "Leave empty for an import-only project; filled values let the project download from S3.",
                ))
                .children(form.error.as_ref().map(|error| div().text_sm().text_color(rgb(p.error)).child(error.clone())))
                .child(div().flex().justify_end().gap_2()
                    .child(text_button("cancel-project-form", "Cancel", p, cx, |v, window, cx| v.close_project_form(window, cx)))
                    .child(text_button("save-project-form", if form.editing.is_some() { "Save" } else { "Create" }, p, cx, |v, window, cx| v.submit_project_form(window, cx)))))
    }

    fn project_delete_modal(&self, p: Palette, cx: &Context<Self>) -> Div {
        let name = self
            .selected_project()
            .map(|project| project.name)
            .unwrap_or_default();
        div().absolute().inset_0().bg(gpui::black().opacity(0.3)).occlude().flex().items_center().justify_center()
            .on_key_down(cx.listener(|v, e: &gpui::KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    v.project_confirm = false;
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .child(div().w(px(460.)).max_w_full().p_5().flex().flex_col().gap_3().rounded_md().border_1().border_color(rgb(p.border)).bg(rgb(p.editor_background)).shadow_lg()
                .child(div().text_lg().child(format!("Delete project {name}?")))
                .child(div().text_sm().text_color(rgb(p.text_muted)).child("Containers, volumes, the network and the cached backup pair of this project are removed. Other projects are not affected. This cannot be undone."))
                .child(div().flex().justify_end().gap_2()
                    .child(text_button("cancel-project-delete", "Cancel", p, cx, |v, _, cx| {
                        v.project_confirm = false;
                        cx.notify();
                    }))
                    .child(text_button("confirm-project-delete", "Delete project", p, cx, |v, _, cx| {
                        v.delete_selected_project(cx);
                    }))))
    }

    fn render_sidebar(&self, palette: Palette, cx: &mut Context<Self>) -> Div {
        let active_section = self.active_section;

        div()
            .flex()
            .flex_col()
            .w(px(220.0))
            .h_full()
            .flex_shrink_0()
            .p_2()
            .gap_1()
            .bg(rgb(palette.panel_background))
            .border_r_1()
            .border_color(rgb(palette.border))
            .children(
                Section::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(index, section)| {
                        let selected = section == active_section;
                        div()
                            .id(section.label())
                            .tab_index(index as isize + 1)
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(px(34.0))
                            .px_3()
                            .rounded_sm()
                            .cursor_pointer()
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .focus(|item| item.border_color(rgb(palette.border_focused)))
                            .text_color(rgb(if selected {
                                palette.text
                            } else {
                                palette.text_muted
                            }))
                            .when(selected, |item| item.bg(rgb(palette.element_selected)))
                            .when(!selected, |item| {
                                item.hover(|item| item.bg(rgb(palette.element_hover)))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active_section = section;
                                this.sandbox.update(cx, |sandbox, cx| sandbox.show_processes(section == Section::Processes, cx));
                                tracing::debug!(target:"app::ui",section=section.label(),"Section opened");
                                cx.notify();
                            }))
                            .on_key_down(cx.listener(
                                move |this, event: &gpui::KeyDownEvent, _, cx| {
                                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                        this.active_section = section;
                                        this.sandbox.update(cx, |sandbox, cx| sandbox.show_processes(section == Section::Processes, cx));
                                        tracing::debug!(target:"app::ui",section=section.label(),"Section opened");
                                        cx.notify();
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(section.icon().render(if selected {
                                palette.icon
                            } else {
                                palette.icon_muted
                            }))
                            .child(section.label())
                    }),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_exit {
            self.focus_exit = false;
            self.exit_focus[0].focus(window);
        }
        if let Some(request) = self.picker_request.take() {
            match request {
                PickerRequest::NewProject => self.open_project_form(None, window, cx),
                PickerRequest::Rename => {
                    self.open_project_form(self.selected_project(), window, cx)
                }
                PickerRequest::Delete => {
                    self.request_delete_project(cx);
                    // The confirmation takes the keyboard: the titlebar gives it up.
                    self.focus_handle.focus(window);
                }
            }
        }
        // A dialog covers the window: the titlebar menu gets out of its way.
        if self.exit_confirmation || self.project_form.is_some() || self.project_confirm {
            self.project_picker
                .update(cx, |picker, cx| picker.close(cx));
        }
        // The picker lists the projects as this window holds them.
        let selected = self.selected_project().map(|project| project.id);
        let blocked = self.switch_blocker(cx);
        let removing = self.deleting.is_some();
        self.project_picker.update(cx, |picker, cx| {
            picker.set(self.project_entries(), selected, blocked, removing, cx)
        });
        let palette = self.settings.theme.palette(window.appearance());
        let navigation_visible = self.sidebar_open
            && (!self.logs_open || f32::from(window.viewport_size().width) >= 1000.);
        let max_logs = (f32::from(window.viewport_size().width)
            - if navigation_visible { 220. } else { 0. }
            - 280.)
            .max(260.);
        let width = self.logs_width.clamp(260., max_logs);
        div()
            .relative()
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if let Some((start, width)) = this.resizing_logs {
                        if event.dragging() {
                            this.logs_width = (width + f32::from(start - event.position.x)).clamp(
                                260.,
                                (f32::from(window.viewport_size().width) - 280.).max(260.),
                            );
                            this.logs.update(cx, |logs, cx| logs.remeasure(cx));
                            cx.notify();
                        } else {
                            this.resizing_logs = None;
                        }
                    }
                }),
            )
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resizing_logs.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.toggle_sidebar(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleLogs, _, cx| this.toggle_logs(cx)))
            .on_action(cx.listener(|this, _: &QuitSandbox, _, cx| {
                this.request_exit(cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .on_action(cx.listener(|v, _: &FocusNext, window, _| {
                if v.exit_confirmation {
                    v.exit_focus_index = (v.exit_focus_index + 1) % 3;
                    v.exit_focus[v.exit_focus_index].focus(window);
                } else {
                    window.focus_next();
                }
            }))
            .on_action(cx.listener(|v, _: &FocusPrevious, window, _| {
                if v.exit_confirmation {
                    v.exit_focus_index = (v.exit_focus_index + 2) % 3;
                    v.exit_focus[v.exit_focus_index].focus(window);
                } else {
                    window.focus_prev();
                }
            }))
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(if window.is_window_active() {
                palette.title_bar_background
            } else {
                palette.title_bar_inactive_background
            }))
            .text_color(rgb(palette.text))
            .text_base()
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(titlebar::TITLEBAR_HEIGHT))
                    .flex_shrink_0()
                    .pl(px(
                        if window.is_fullscreen() || !cfg!(target_os = "macos") {
                            8.
                        } else {
                            titlebar::TRAFFIC_LIGHT_PADDING
                        },
                    ))
                    .pr(px(8.))
                    .child(
                        div()
                            .max_w(px(260.))
                            .min_w_0()
                            .child(self.project_picker.clone()),
                    )
                    .child(
                        div()
                            .id("titlebar-drag")
                            .debug_selector(|| "titlebar-drag".into())
                            .h_full()
                            .flex_1()
                            .window_control_area(gpui::WindowControlArea::Drag)
                            .on_mouse_down(gpui::MouseButton::Left, |event, window, _| {
                                if event.click_count == 2 {
                                    window.titlebar_double_click();
                                } else {
                                    window.start_window_move();
                                }
                            }),
                    )
                    .child(
                        div()
                            .id("open-settings")
                            .debug_selector(|| "open-settings".into())
                            .tab_index(31)
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(titlebar::BUTTON_HEIGHT))
                            .rounded_sm()
                            .cursor_pointer()
                            .hover(|el| el.bg(rgb(palette.element_hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx)))
                            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    this.open_settings(cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .child(Icon::Settings.render(palette.icon).size(px(14.))),
                    ),
            )
            .children(self.application.shutdown_status().error.map(|error| {
                div()
                    .px_4()
                    .py_2()
                    .text_sm()
                    .text_color(rgb(palette.error))
                    .child(SelectableText::new("shutdown-error", error, palette))
            }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .bg(rgb(palette.editor_background))
                    .when(navigation_visible, |row| {
                        row.child(self.render_sidebar(palette, cx))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .when(!self.projects.is_empty(), |content| {
                                content.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .h(px(44.0))
                                        .flex_shrink_0()
                                        .px_4()
                                        .border_b_1()
                                        .border_color(rgb(palette.border))
                                        .child(self.active_section.label()),
                                )
                            })
                            .when(self.projects.is_empty(), |content| {
                                content.child(self.welcome(palette, cx))
                            })
                            .when(
                                !self.projects.is_empty()
                                    && self.active_section == Section::Backups,
                                |content| content.child(self.backups.clone()),
                            )
                            .when(
                                !self.projects.is_empty()
                                    && matches!(
                                        self.active_section,
                                        Section::Sandboxes | Section::Processes
                                    ),
                                |content| content.child(self.sandbox.clone()),
                            ),
                    )
                    .when(self.logs_open, |row| {
                        row.child(
                            div()
                                .relative()
                                .w(px(width))
                                .h_full()
                                .min_h_0()
                                .flex_shrink_0()
                                .border_l_1()
                                .border_color(rgb(palette.border))
                                .child(self.logs.clone())
                                .child(
                                    div()
                                        .id("resize-logs")
                                        .absolute()
                                        .left(px(-3.))
                                        .top_0()
                                        .bottom_0()
                                        .w(px(6.))
                                        .cursor(gpui::CursorStyle::ResizeLeftRight)
                                        .on_mouse_down(
                                            gpui::MouseButton::Left,
                                            cx.listener(
                                                move |this, event: &gpui::MouseDownEvent, _, cx| {
                                                    this.resizing_logs =
                                                        Some((event.position.x, width));
                                                    cx.stop_propagation();
                                                },
                                            ),
                                        ),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(32.0))
                    .flex_shrink_0()
                    .px_2()
                    .bg(rgb(palette.status_bar_background))
                    .border_t_1()
                    .border_color(rgb(palette.border))
                    .child(
                        div()
                            .id("toggle-sidebar")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(24.0))
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(rgb(palette.text_muted))
                            .hover(|button| {
                                button
                                    .bg(rgb(palette.element_hover))
                                    .text_color(rgb(palette.text))
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_sidebar(cx);
                            }))
                            .child(
                                if self.sidebar_open {
                                    Icon::SidebarOpen
                                } else {
                                    Icon::SidebarClosed
                                }
                                .render(palette.icon)
                                .size(px(14.0)),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("toggle-logs")
                            .tab_index(30)
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(24.))
                            .rounded_sm()
                            .cursor_pointer()
                            .when(self.logs_open, |el| el.bg(rgb(palette.element_selected)))
                            .hover(|el| el.bg(rgb(palette.element_hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_logs(cx)))
                            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    this.toggle_logs(cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .child(Icon::Debug.render(palette.icon).size(px(14.))),
                    ),
            )
            .when(self.exit_confirmation, |d| {
                d.child(self.exit_modal(palette, cx))
            })
            .when(self.project_form.is_some(), |d| {
                d.child(self.project_form_modal(palette, cx))
            })
            .when(self.project_confirm, |d| {
                d.child(self.project_delete_modal(palette, cx))
            })
    }
}

fn text_button(
    id: &'static str,
    label: &str,
    p: Palette,
    cx: &Context<Workspace>,
    action: impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) -> gpui::Stateful<Div> {
    let action = std::rc::Rc::new(action);
    let keyboard = action.clone();
    div()
        .id(id)
        .tab_index(0)
        .px_3()
        .h(px(28.))
        .flex()
        .items_center()
        .rounded_sm()
        .border_1()
        .border_color(rgb(p.border))
        .cursor_pointer()
        .text_sm()
        .hover(|button| button.bg(rgb(p.element_hover)))
        .focus(|button| button.border_color(rgb(p.border_focused)))
        .on_click(cx.listener(move |view, _, window, cx| action(view, window, cx)))
        .on_key_down(
            cx.listener(move |view, event: &gpui::KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    keyboard(view, window, cx);
                    cx.stop_propagation();
                }
            }),
        )
        .child(label.to_owned())
}

/// Builds a stable project id from the display name: lowercase latin, digits and dashes.
fn slug_from_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

pub fn run() {
    let preferences = Settings::load();
    let logging_directory = database::database_path()
        .ok()
        .and_then(|p| p.parent().map(|p| p.join("logs")));
    let initial = preferences.as_ref().cloned().unwrap_or_default();
    logging::init(
        logging_directory,
        initial.current_log_limit,
        initial.logging,
    );
    if let Err(error) = preferences {
        tracing::error!(target:"app::settings", %error, "Could not load settings; defaults applied");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Не удалось запустить фоновые задачи");
    let application = match Runtime::open(runtime.handle().clone(), &initial) {
        Ok(application) => application,
        Err(error) => {
            tracing::error!(target:"app::startup",%error,"Could not open application runtime");
            eprintln!("Could not start Sandbox: {error:#}");
            return;
        }
    };
    Application::new()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            titlebar::register_font(cx).expect("Register bundled Zed UI font");
            text_input::bind_keys(cx);
            cx.set_menus(vec![gpui::Menu {
                name: "Sandbox".into(),
                items: vec![
                    gpui::MenuItem::action("Settings…", OpenSettings),
                    gpui::MenuItem::separator(),
                    gpui::MenuItem::action("Quit Sandbox", QuitSandbox),
                ],
            }]);
            cx.bind_keys([
                KeyBinding::new("cmd-q", QuitSandbox, None),
                KeyBinding::new("ctrl-q", QuitSandbox, None),
                KeyBinding::new("cmd-,", OpenSettings, Some("Workspace")),
                KeyBinding::new("ctrl-,", OpenSettings, Some("Workspace")),
                KeyBinding::new("cmd-shift-l", ToggleLogs, Some("Workspace")),
                KeyBinding::new("ctrl-shift-l", ToggleLogs, Some("Workspace")),
                KeyBinding::new("cmd-b", ToggleSidebar, Some("Workspace")),
                KeyBinding::new("ctrl-b", ToggleSidebar, Some("Workspace")),
                KeyBinding::new("tab", FocusNext, Some("Workspace")),
                KeyBinding::new("shift-tab", FocusPrevious, Some("Workspace")),
                KeyBinding::new("tab", FocusNext, Some("Settings")),
                KeyBinding::new("shift-tab", FocusPrevious, Some("Settings")),
            ]);

            let mut initial_size = size(px(1100.0), px(720.0));
            if cfg!(debug_assertions)
                && std::env::var_os("SANDBOX_TEST_DATA_DIR").is_some()
                && std::env::var_os("SANDBOX_UI_PREVIEW").is_some()
                && std::env::var("SANDBOX_UI_PREVIEW_SIZE").as_deref() == Ok("minimum")
            {
                initial_size = size(px(640.), px(400.));
            }
            let bounds = Bounds::centered(None, initial_size, cx);

            let workspace_window = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        window_min_size: Some(size(px(640.0), px(400.0))),
                        titlebar: Some(TitlebarOptions {
                            title: Some("Sandbox".into()),
                            appears_transparent: true,
                            traffic_light_position: Some(gpui::point(px(9.), px(9.))),
                        }),
                        ..Default::default()
                    },
                    |window, cx| cx.new(|cx| Workspace::new(window, application.clone(), cx)),
                )
                .expect("Не удалось открыть окно");
            cx.on_action(move |_: &OpenSettings, cx| {
                let _ = workspace_window.update(cx, |workspace, _, cx| workspace.open_settings(cx));
            });
            cx.on_action(move |_: &QuitSandbox, cx| {
                let _ = workspace_window.update(cx, |workspace, _, cx| {
                    workspace.request_exit(cx);
                });
            });

            tracing::info!(target:"app::startup","Application window opened");
            cx.activate(true);
        });
    tracing::info!(target:"app::startup","Application stopping");
    let _ = logging::store().flush();
}

#[cfg(test)]
mod tests {
    // No glob of `gpui`: it would also import the attribute macro `test`,
    // which `#[gpui::test]` relies on resolving to the built-in one.
    use super::{SELECTED_PROJECT, Workspace};
    use gpui::{Bounds, Modifiers, Pixels, TestAppContext, VisualTestContext, px};
    use sandbox_core::Project;
    use sandbox_runtime::Runtime;
    use sandbox_settings::settings::Settings;
    use sandbox_ui::titlebar_style as titlebar;
    use std::{path::PathBuf, sync::Arc};

    struct Started {
        root: PathBuf,
        application: Arc<Runtime>,
        executor: tokio::runtime::Runtime,
    }

    /// An application over a disposable directory that lists two projects.
    /// They are saved after opening, so that no database manager starts.
    fn application(label: &str) -> anyhow::Result<Started> {
        let root = std::env::temp_dir().join(format!("sandbox-workspace-{label}"));
        let _ = std::fs::remove_dir_all(&root);
        let executor = tokio::runtime::Runtime::new()?;
        let application = Runtime::at(
            root.join("application.sqlite3"),
            executor.handle().clone(),
            &Settings::default(),
            false,
        )?;
        for name in ["Alpha", "Beta"] {
            application.catalog.save_project(&Project {
                id: name.to_lowercase(),
                name: name.into(),
                ..Project::default_project()
            })?;
        }
        Ok(Started {
            root,
            application,
            executor,
        })
    }

    /// The log view reads the application's log store, which the application
    /// sets up once per process. The tests keep their own panic reporting.
    fn logs() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let report = std::panic::take_hook();
            let settings = Settings::default();
            crate::logging::init(None, settings.current_log_limit, settings.logging);
            std::panic::set_hook(report);
        });
    }

    impl Started {
        fn finish(self) {
            let _ = self.application.shutdown_blocking();
            drop(self.executor);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Paints the window, as the platform does after every change.
    fn paint(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear());
    }

    /// The box of a named element once the window shows the current state.
    fn shown(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
        paint(cx);
        cx.debug_bounds(selector)
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let at = shown(cx, selector)
            .unwrap_or_else(|| panic!("{selector} is not on screen"))
            .center();
        cx.simulate_click(at, Modifiers::none());
    }

    /// A workspace window over the application, drawn once.
    fn workspace<'a>(
        cx: &'a mut TestAppContext,
        started: &Started,
    ) -> (gpui::Entity<Workspace>, &'a mut VisualTestContext) {
        let (workspace, cx) = cx
            .add_window_view(|window, cx| Workspace::new(window, started.application.clone(), cx));
        paint(cx);
        (workspace, cx)
    }

    /// The project the workspace shows.
    fn selected(workspace: &gpui::Entity<Workspace>, cx: &mut VisualTestContext) -> String {
        cx.read(|cx| workspace.read(cx).selected.clone())
    }

    #[gpui::test]
    async fn the_picker_sits_after_the_traffic_lights_and_switches_the_project(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        logs();
        let started = application("picker").unwrap();
        let (workspace, cx) = workspace(cx, &started);

        // The titlebar: [traffic lights] [project ⌄] [drag area] [settings].
        let trigger = shown(cx, "project-trigger").expect("the picker");
        let drag = shown(cx, "titlebar-drag").expect("the drag area");
        let settings = shown(cx, "open-settings").expect("the settings button");
        let left = px(if cfg!(target_os = "macos") {
            titlebar::TRAFFIC_LIGHT_PADDING
        } else {
            8.
        });
        assert_eq!(
            trigger.left(),
            left,
            "The project follows the traffic lights"
        );
        assert!(
            trigger.top() >= px(0.) && trigger.bottom() <= px(titlebar::TITLEBAR_HEIGHT),
            "and stays inside the titlebar: {trigger:?}"
        );
        assert!(
            drag.left() >= trigger.right(),
            "The drag area follows the project"
        );
        assert!(
            drag.right() <= settings.left(),
            "and ends before the settings button"
        );

        assert_eq!(selected(&workspace, cx), "alpha", "The first project opens");

        click(cx, "project-trigger");
        let menu = shown(cx, "project-menu").expect("the open menu");
        assert_eq!(
            menu.left(),
            trigger.left(),
            "The menu opens under the project"
        );
        assert!(
            menu.top() >= trigger.bottom(),
            "and never covers it: {menu:?}"
        );
        let width = cx.update(|window, _| window.viewport_size().width);
        assert!(
            menu.right() <= width,
            "The menu stays inside the window: {menu:?}"
        );
        click(cx, "project-option-1");
        assert_eq!(
            selected(&workspace, cx),
            "beta",
            "Choosing a project switches to it"
        );
        assert_eq!(
            started
                .application
                .catalog
                .setting::<String>(SELECTED_PROJECT)
                .ok()
                .as_deref(),
            Some("beta"),
            "and remembers it for the next start"
        );
        cx.update(|_, _| drop(workspace));
        started.finish();
    }

    #[gpui::test]
    async fn the_menus_actions_reach_the_workspace(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        logs();
        let started = application("actions").unwrap();
        let (workspace, cx) = workspace(cx, &started);
        // The form that is open, with the project it renames, and whether the
        // deletion is asked to confirm.
        let state = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                let workspace = workspace.read(cx);
                let form = workspace
                    .project_form
                    .as_ref()
                    .map(|form| form.editing.as_ref().map(|project| project.id.clone()));
                (form, workspace.project_confirm)
            })
        };
        assert_eq!(state(cx), (None, false));

        click(cx, "project-trigger");
        click(cx, "project-action-0");
        assert_eq!(
            state(cx),
            (Some(None), false),
            "New project… opens the form for a new project"
        );
        cx.simulate_keystrokes("escape");
        assert_eq!(state(cx), (None, false), "Escape closes the form");

        click(cx, "project-trigger");
        click(cx, "project-action-1");
        assert_eq!(
            state(cx),
            (Some(Some("alpha".into())), false),
            "Rename… opens the form on the selected project"
        );
        cx.simulate_keystrokes("escape");

        click(cx, "project-trigger");
        click(cx, "project-action-2");
        assert_eq!(state(cx), (None, true), "Delete… asks to confirm");
        assert!(
            !cx.update(|window, cx| {
                workspace
                    .read(cx)
                    .project_picker
                    .read(cx)
                    .holds_focus(window, cx)
            }),
            "The titlebar gives the keyboard up to the confirmation"
        );
        cx.update(|_, _| drop(workspace));
        started.finish();
    }

    #[gpui::test]
    async fn tab_leaves_the_open_menu(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        logs();
        let started = application("tab").unwrap();
        let (workspace, cx) = workspace(cx, &started);
        click(cx, "project-trigger");
        assert!(
            cx.read(|cx| workspace.read(cx).project_picker.read(cx).is_open()),
            "A click opens the menu"
        );
        // The window binds Tab to moving the focus; the menu follows suit.
        cx.simulate_keystrokes("tab");
        assert!(
            !cx.read(|cx| workspace.read(cx).project_picker.read(cx).is_open()),
            "Tab closes the menu instead of leaving it open without the focus"
        );
        assert_eq!(selected(&workspace, cx), "alpha", "and chooses nothing");
        cx.update(|_, _| drop(workspace));
        started.finish();
    }
}
