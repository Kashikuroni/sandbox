use crate::{
    text_input::TextInput,
    theme::{Palette, ThemeMode, ThemePalette},
};
use gpui::{prelude::*, *};
use sandbox_core::{models::*, operations::Operation};
use sandbox_runtime::Runtime;
use sandbox_ui::selectable_text::SelectableText;
use std::sync::{Arc, atomic::AtomicBool, mpsc};
pub struct Changed {
    pub project: ProjectId,
    pub sandbox: Option<SandboxId>,
}
enum Event {
    Created(ProjectId, Option<SandboxId>),
    Removed(ProjectId, Option<std::path::PathBuf>),
    RemovalReviewed(sandbox_projects::removal::RemovalReview),
}
pub struct ProjectsView {
    app: Arc<Runtime>,
    project: ProjectId,
    sandbox: Option<SandboxId>,
    theme: ThemeMode,
    connections: Entity<crate::connection_view::ConnectionView>,
    project_name: Entity<TextInput>,
    location: Entity<TextInput>,
    mysql_prefix: Entity<TextInput>,
    ch_prefix: Entity<TextInput>,
    clone_remote: bool,
    operation: Option<Arc<Operation>>,
    events: mpsc::Sender<(u64, anyhow::Result<Event>)>,
    request: u64,
    error: Option<String>,
    notice: Option<String>,
    tab: usize,
    removal: Option<sandbox_projects::removal::RemovalReview>,
    removal_focus: [FocusHandle; 4],
    focus_removal: bool,
    form_focus: Option<()>,
}
impl EventEmitter<Changed> for ProjectsView {}
impl ProjectsView {
    pub fn new(
        app: Arc<Runtime>,
        project: ProjectId,
        sandbox: Option<SandboxId>,
        theme: ThemeMode,
        cx: &mut Context<Self>,
    ) -> Self {
        let (events, rx) = mpsc::channel::<(u64, anyhow::Result<Event>)>();
        cx.spawn(async move |view, cx| {
            loop {
                Timer::after(std::time::Duration::from_millis(100)).await;
                if view
                    .update(cx, |view, cx| {
                        while let Ok((request, result)) = rx.try_recv() {
                            if request != view.request {
                                continue;
                            }
                            view.operation = None;
                            match result {
                                Ok(event) => view.receive(event, cx),
                                Err(error) => {
                                    view.error = Some(sandbox_telemetry::logging::redact(&format!(
                                        "{error:#}"
                                    )))
                                }
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let input = |value: &str, cx: &mut Context<Self>| {
            cx.new(|cx| TextInput::new(value.into(), false, theme, cx))
        };
        let connections = cx.new(|cx| {
            crate::connection_view::ConnectionView::new(app.clone(), sandbox.clone(), theme, cx)
        });
        let mut view = Self {
            app,
            project,
            sandbox,
            theme,
            connections,
            project_name: input("", cx),
            location: input("", cx),
            mysql_prefix: input("mysql/", cx),
            ch_prefix: input("ch/", cx),
            clone_remote: false,
            operation: None,
            events,
            request: 0,
            error: None,
            notice: None,
            tab: 0,
            removal: None,
            removal_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            focus_removal: false,
            form_focus: None,
        };
        view.load(cx);
        view
    }
    pub fn prepare_project_form(&mut self, clone_remote: bool, cx: &mut Context<Self>) {
        self.tab = 0;
        self.clone_remote = clone_remote;
        self.form_focus = Some(());
        cx.notify();
    }
    pub fn show_connections(&mut self, cx: &mut Context<Self>) {
        self.tab = 2;
        cx.notify();
    }
    pub fn context(
        &mut self,
        project: ProjectId,
        sandbox: Option<SandboxId>,
        cx: &mut Context<Self>,
    ) {
        if self.project == project && self.sandbox == sandbox {
            return;
        }
        self.project = project;
        self.sandbox = sandbox.clone();
        self.operation = None;
        self.request += 1;
        self.removal = None;
        self.connections.update(cx, |v, cx| v.context(sandbox, cx));
        self.load(cx);
        cx.notify();
    }
    fn load(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.notice = None;
        if let Ok(project) = self.app.catalog.project(&self.project) {
            for (id, field) in [
                ("mysql", &self.mysql_prefix),
                ("clickhouse", &self.ch_prefix),
            ] {
                if let Some(db) = project
                    .databases
                    .iter()
                    .find(|(k, _)| k.as_str() == id)
                    .map(|(_, v)| v)
                {
                    field.update(cx, |v, cx| v.set_value(db.prefix.clone(), cx));
                }
            }
        }
    }
    pub fn set_theme(&mut self, theme: ThemeMode, cx: &mut Context<Self>) {
        self.theme = theme;
        self.connections.update(cx, |v, cx| v.set_theme(theme, cx));
        for field in [
            &self.project_name,
            &self.location,
            &self.mysql_prefix,
            &self.ch_prefix,
        ] {
            field.update(cx, |v, cx| v.set_theme(theme, cx));
        }
        cx.notify();
    }
    fn receive(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Created(project, sandbox) => {
                cx.emit(Changed { project, sandbox });
                self.notice =
                    Some("Project opened. Choose a working copy from the titlebar.".into());
            }
            Event::Removed(project, kept) => {
                self.tab = 0;
                cx.emit(Changed {
                    project,
                    sandbox: None,
                });
                self.notice = Some(
                    kept.map(|p| format!("Sandbox removed. Worktree kept at {}", p.display()))
                        .unwrap_or_else(|| "Sandbox and confirmed worktree removed".into()),
                );
            }
            Event::RemovalReviewed(review) => {
                self.removal = Some(review);
                self.focus_removal = true;
            }
        }
    }
    fn run(
        &mut self,
        name: &str,
        work: impl FnOnce(Arc<Runtime>, Arc<AtomicBool>) -> anyhow::Result<Event> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.operation.is_some() {
            return;
        }
        self.error = None;
        self.notice = None;
        self.request += 1;
        let request = self.request;
        let app = self.app.clone();
        let events = self.events.clone();
        let flag = Arc::new(AtomicBool::new(false));
        let signal = flag.clone();
        let result = self.app.operations.spawn_blocking(
            sandbox_core::models::Scope {
                project: Some(self.project.clone()),
                sandbox: self.sandbox.clone(),
                operation: None,
            },
            name,
            flag,
            move |_| {
                let result = work(app, signal);
                let outcome = result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|e| anyhow::anyhow!("{e:#}"));
                let _ = events.send((request, result));
                outcome
            },
        );
        match result {
            Ok(job) => self.operation = Some(job),
            Err(e) => self.error = Some(e.to_string()),
        }
        cx.notify();
    }
    fn create_project(&mut self, cx: &mut Context<Self>) {
        let name = self.project_name.read(cx).value();
        let location = self.location.read(cx).value();
        let clone = self.clone_remote;
        let storage = self
            .app
            .catalog
            .project(&self.project)
            .map(|p| p.storage)
            .unwrap_or_default();
        self.run(
            "Add project",
            move |app, cancel| {
                let project = app.add_project(name, location, clone, storage, &cancel)?;
                Ok(Event::Created(project.id, None))
            },
            cx,
        );
    }

    fn review_removal(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.sandbox.clone() else {
            return;
        };
        self.run(
            "Review sandbox removal",
            move |app, cancel| {
                Ok(Event::RemovalReviewed(
                    app.review_sandbox_removal(&id, &cancel)?,
                ))
            },
            cx,
        );
    }
    fn confirm_removal(&mut self, choice: WorktreeRemoval, cx: &mut Context<Self>) {
        let (Some(id), Some(review)) = (self.sandbox.clone(), self.removal.take()) else {
            return;
        };
        let project = self.project.clone();
        let kept = if choice == WorktreeRemoval::Keep {
            review.directory.clone()
        } else {
            None
        };
        let approval = RemovalApproval {
            worktree: choice,
            identity: review.identity,
            fingerprint: review.worktree,
        };
        self.run(
            "Remove sandbox",
            move |app, cancel| {
                app.remove_sandbox(&id, approval, &cancel)?;
                Ok(Event::Removed(project, kept))
            },
            cx,
        );
    }
    fn close_removal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.removal = None;
        self.removal_focus[3].focus(window);
        cx.notify();
    }
    fn removal_dialog(
        &self,
        review: sandbox_projects::removal::RemovalReview,
        p: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let mut body=div().id("removal-dialog-body").flex().flex_col().gap_3().w_full().flex_1().min_h_0().overflow_y_scroll()
            .child(div().text_lg().child("Remove sandbox?"))
            .child(div().text_sm().child("Only verified database data will be deleted. Your project containers, application volumes, backups and Git branches are kept. Choose what happens to the working directory."));
        if let Some(path) = &review.directory {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(rgb(p.text))
                    .child(SelectableText::new(
                        "removal-directory",
                        path.display().to_string(),
                        p,
                    )),
            );
        }
        if let Some(warning) = &review.warning {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(rgb(p.text))
                    .child(SelectableText::new("removal-warning", warning.clone(), p)),
            );
        }
        let change_count = review.changes.len();
        body = body.child(div().text_sm().child(if change_count == 0 {
            if review.can_delete {
                "No local changes were found.".to_owned()
            } else {
                "The working directory can be kept; automatic deletion is unavailable.".to_owned()
            }
        } else {
            format!("{change_count} local change entries, including ignored/generated paths:")
        }));
        if !review.changes.is_empty() {
            body = body.child(
                div()
                    .id("removal-changes")
                    .max_h(px(220.))
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(review.changes.iter().enumerate().map(|(index, change)| {
                        div().text_sm().child(SelectableText::new(
                            ("removal-change", index),
                            format!("{} · {}", change.status, change.path),
                            p,
                        ))
                    })),
            );
        }
        if review.owned {
            body=body.child(div().text_sm().text_color(rgb(p.text)).child("Remove sandbox + worktree permanently deletes every file in this app-owned directory, including .env files, generated output and uncommitted changes."));
        }
        let mut actions = div()
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .gap_2()
            .justify_end()
            .child(
                button(
                    "cancel-remove",
                    "Cancel",
                    true,
                    p,
                    cx,
                    |this, window, cx| this.close_removal(window, cx),
                )
                .track_focus(&self.removal_focus[0]),
            )
            .child(
                button(
                    "keep-worktree",
                    if review.directory.is_some() {
                        "Remove sandbox, keep worktree"
                    } else {
                        "Remove sandbox"
                    },
                    true,
                    p,
                    cx,
                    |this, _, cx| this.confirm_removal(WorktreeRemoval::Keep, cx),
                )
                .track_focus(&self.removal_focus[1]),
            );
        if review.owned {
            actions = actions.child(
                button(
                    "delete-worktree",
                    "Remove sandbox + worktree",
                    review.can_delete,
                    p,
                    cx,
                    |this, _, cx| this.confirm_removal(WorktreeRemoval::Delete, cx),
                )
                .track_focus(&self.removal_focus[2])
                .text_color(rgb(if review.can_delete {
                    p.error
                } else {
                    p.text_muted
                })),
            );
        }
        let count = if review.owned && review.can_delete {
            3
        } else {
            2
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(gpui::black().opacity(0.3))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_action(cx.listener(move |this, _: &crate::FocusNext, window, cx| {
                let current = (0..count)
                    .find(|index| this.removal_focus[*index].is_focused(window))
                    .unwrap_or(0);
                this.removal_focus[(current + 1) % count].focus(window);
                cx.stop_propagation();
            }))
            .on_action(
                cx.listener(move |this, _: &crate::FocusPrevious, window, cx| {
                    let current = (0..count)
                        .find(|index| this.removal_focus[*index].is_focused(window))
                        .unwrap_or(0);
                    this.removal_focus[(current + count - 1) % count].focus(window);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => {
                        this.close_removal(window, cx);
                        cx.stop_propagation();
                    }
                    "tab" => {
                        let current = (0..count)
                            .find(|index| this.removal_focus[*index].is_focused(window))
                            .unwrap_or(0);
                        let next = if event.keystroke.modifiers.shift {
                            (current + count - 1) % count
                        } else {
                            (current + 1) % count
                        };
                        this.removal_focus[next].focus(window);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .id("removal-dialog")
                    .w_full()
                    .max_w(px(650.))
                    .max_h_full()
                    .min_h_0()
                    .overflow_hidden()
                    .rounded_md()
                    .shadow_lg()
                    .p_4()
                    .bg(rgb(p.editor_background))
                    .text_color(rgb(p.text))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(body)
                    .child(actions),
            )
    }
}
fn row(label: impl Into<SharedString>, control: impl IntoElement, p: Palette) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .text_sm()
                .text_color(rgb(p.text_muted))
                .child(label.into()),
        )
        .child(control)
}
fn heading(label: &'static str, p: Palette) -> Div {
    div()
        .mt_6()
        .pb_2()
        .border_b_1()
        .border_color(rgb(p.border))
        .text_lg()
        .child(label)
}
fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    p: Palette,
    cx: &Context<ProjectsView>,
    action: impl Fn(&mut ProjectsView, &mut Window, &mut Context<ProjectsView>) + 'static,
) -> Stateful<Div> {
    let action = std::rc::Rc::new(action);
    let keyboard = action.clone();
    div()
        .id(id)
        .h(px(28.))
        .px_2()
        .flex()
        .items_center()
        .rounded_sm()
        .border_1()
        .border_color(rgb(p.border))
        .text_sm()
        .when(!enabled, |d| d.opacity(0.45))
        .when(enabled, |d| {
            d.tab_index(0)
                .cursor_pointer()
                .hover(|d| d.bg(rgb(p.element_hover)))
                .focus(|d| d.border_color(rgb(p.border_focused)))
                .on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        keyboard(this, window, cx);
                        cx.stop_propagation();
                    }
                }))
        })
        .child(label.into())
}
impl Render for ProjectsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.form_focus.take().is_some() {
            self.project_name.read(cx).focus(window);
        }

        let p = self.theme.palette(window.appearance());
        let ready = self.operation.is_none() && !self.app.is_stopping();
        let sandbox = self
            .sandbox
            .as_ref()
            .and_then(|id| self.app.catalog.sandbox(id).ok());
        let project = self.app.catalog.project(&self.project).ok();
        let mut page = div()
            .id("projects-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .gap_3()
            .text_color(rgb(p.text))
            .child(div().text_xl().child("Project settings"))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(p.text_muted))
                    .child(project.as_ref().map(|p| p.name.clone()).unwrap_or_default()),
            );
        page = page.child(
            div().flex().gap_1().children(
                [(0, "Project"), (2, "Connection & monitoring")]
                    .into_iter()
                    .map(|(index, label)| {
                        button(
                            ("setup-tab", index),
                            label,
                            ready,
                            p,
                            cx,
                            move |this, _, cx| {
                                this.tab = index;
                                cx.notify();
                            },
                        )
                        .when(self.tab == index, |d| d.bg(rgb(p.element_selected)))
                    }),
            ),
        );
        if let Some(error) = &self.error {
            page = page.child(
                div()
                    .text_sm()
                    .text_color(rgb(p.error))
                    .child(SelectableText::new("project-error", error.clone(), p)),
            );
        }
        if let Some(notice) = &self.notice {
            page = page.child(div().text_sm().child(SelectableText::new(
                "project-notice",
                notice.clone(),
                p,
            )));
        }
        if let Some(job) = &self.operation {
            page = page.child(
                div()
                    .flex()
                    .gap_3()
                    .items_center()
                    .child(job.name.clone())
                    .child(button(
                        "cancel-setup",
                        "Cancel",
                        true,
                        p,
                        cx,
                        |this, _, cx| {
                            if let Some(job) = &this.operation {
                                job.cancel();
                            }
                            cx.notify();
                        },
                    )),
            );
        }
        if self.tab == 0 {
            page = page
                .child(heading("Add project", p))
                .child(row("Name", self.project_name.clone(), p))
                .child(row(
                    if self.clone_remote {
                        "Git repository URL"
                    } else {
                        "Local Git directory (optional)"
                    },
                    self.location.clone(),
                    p,
                ))
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .flex_wrap()
                        .child(button(
                            "repo-mode",
                            if self.clone_remote {
                                "Clone remote repository"
                            } else {
                                "Use local repository"
                            },
                            ready,
                            p,
                            cx,
                            |this, _, cx| {
                                this.clone_remote = !this.clone_remote;
                                cx.notify();
                            },
                        ))
                        .child(button(
                            "add-project",
                            "Add project",
                            ready,
                            p,
                            cx,
                            |this, _, cx| this.create_project(cx),
                        )),
                )
                .child(heading("Backup locations", p))
                .child(div().text_sm().text_color(rgb(p.text_muted)).child(
                    "S3 connection and credentials: Settings → Storage for the selected project.",
                ))
                .child(row("MySQL prefix", self.mysql_prefix.clone(), p))
                .child(row("ClickHouse prefix", self.ch_prefix.clone(), p))
                .child(div().flex().child(button(
                    "save-prefixes",
                    "Save backup prefixes",
                    ready,
                    p,
                    cx,
                    |this, _, cx| {
                        let result = (|| {
                            let mut project = this.app.catalog.project(&this.project)?;
                            for (id, field) in [
                                ("mysql", &this.mysql_prefix),
                                ("clickhouse", &this.ch_prefix),
                            ] {
                                let prefix = field.read(cx).value();
                                anyhow::ensure!(
                                    !prefix.trim().is_empty(),
                                    "Enter both backup prefixes"
                                );
                                project
                                    .databases
                                    .iter_mut()
                                    .find(|(key, _)| key.as_str() == id)
                                    .unwrap()
                                    .1
                                    .prefix = prefix;
                            }
                            this.app
                                .backups(&project.id)?
                                .configure_prefixes(project.databases)?;
                            Ok::<_, anyhow::Error>(())
                        })();
                        match result {
                        Ok(()) => this.notice = Some(
                            "Backup prefixes saved. Refresh Backups to check the new locations."
                                .into(),
                        ),
                        Err(e) => this.error = Some(e.to_string()),
                    }
                        cx.notify();
                    },
                )));
        }
        if self.tab == 2 {
            page = page.child(self.connections.clone());
            if sandbox.is_some() {
                page = page.child(
                    div().mt_4().child(
                        button(
                            "remove-sandbox",
                            "Remove sandbox…",
                            ready,
                            p,
                            cx,
                            |this, _, cx| this.review_removal(cx),
                        )
                        .track_focus(&self.removal_focus[3]),
                    ),
                );
            }
        }
        if self.focus_removal {
            self.focus_removal = false;
            self.removal_focus[0].focus(window);
        }
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(page)
            .when_some(self.removal.clone(), |container, review| {
                container.child(self.removal_dialog(review, p, cx))
            })
    }
}
