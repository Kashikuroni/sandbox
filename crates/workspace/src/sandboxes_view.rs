use crate::theme::ThemePalette as _;
use crate::{
    icons::Icon,
    process_log::Line,
    sandbox::{
        Action, Manager,
        telemetry::Resources,
    },
    theme::{Palette, ThemeMode},
};
use gpui::{
    ClipboardItem, Context, Div, FocusHandle, ListAlignment, ListState, Render, Window, div, list,
    prelude::*, px, rgb,
};
use sandbox_core::Project;
use sandbox_ui::selectable_text::SelectableText;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
#[derive(Clone, Copy)]
enum Confirmation {
    Recreate,
    Delete,
}
/// Log lines the Sandboxes page keeps for its overview, independent of the Processes filter.
const TAIL_LINES: usize = 15;
pub struct ViewProcesses;
impl gpui::EventEmitter<ViewProcesses> for SandboxesView {}
pub struct SandboxesView {
    application: Arc<sandbox_runtime::Runtime>,
    manager: Option<Arc<Manager>>,
    project: Project,
    error: Option<String>,
    theme: ThemeMode,
    processes: bool,
    revision: u64,
    log_revision: u64,
    lines: Vec<Line>,
    tail: Vec<Line>,
    list: ListState,
    filter: String,
    process_picker: gpui::Entity<sandbox_ui::select::Select>,
    process_options: Vec<String>,
    confirmation: Option<Confirmation>,
    focus: FocusHandle,
    modal_focus: [FocusHandle; 2],
    modal_index: usize,
    exit_requested: bool,
    paused: bool,
    copied: bool,
}
impl SandboxesView {
    pub fn new(
        application: Arc<sandbox_runtime::Runtime>,
        manager: Option<Arc<Manager>>,
        settings: &crate::settings::Settings,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = settings.theme;
        if let Some(manager) = &manager {
            manager
                .logs
                .configure(settings.current_log_limit, settings.logging);
        }
        let process_picker =
            cx.new(|cx| sandbox_ui::select::Select::new("All processes", theme, cx));
        cx.subscribe(
            &process_picker,
            |view, _, event: &sandbox_ui::select::Selected, cx| {
                view.filter = event.0.clone();
                view.refresh_lines();
                cx.notify();
            },
        )
        .detach();
        let error = None;
        cx.spawn(async move |view, cx| {
            loop {
                gpui::Timer::after(Duration::from_millis(200)).await;
                if view
                    .update(cx, |view, cx| {
                        let Some(manager) = view.manager.clone() else {
                            return;
                        };
                        let revision = manager.revision.load(Ordering::Acquire);
                        let logs = manager.logs.revision.load(Ordering::Acquire);
                        if revision != view.revision || (!view.paused && logs != view.log_revision)
                        {
                            view.revision = revision;
                            if !view.paused {
                                view.refresh_lines();
                                view.process_choices(cx);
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
        Self {
            application,
            manager,
            project: Project::default_project(),
            error,
            theme,
            processes: false,
            revision: 0,
            log_revision: 0,
            lines: vec![],
            tail: vec![],
            list: ListState::new(0, ListAlignment::Bottom, px(400.)),
            filter: "*".into(),
            process_picker,
            process_options: vec![],
            confirmation: None,
            focus: cx.focus_handle(),
            modal_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            modal_index: 0,
            exit_requested: false,
            paused: false,
            copied: false,
        }
    }
    pub fn configure_logs(&self, settings: &crate::settings::Settings) {
        if let Some(manager) = &self.manager {
            manager
                .logs
                .configure(settings.current_log_limit, settings.logging);
        }
    }
    pub fn set_theme(&mut self, theme: ThemeMode, cx: &mut Context<Self>) {
        self.theme = theme;
        self.process_picker
            .update(cx, |picker, cx| picker.set_theme(theme, cx));
        cx.notify();
    }
    /// Switches the view to another project's manager; operations of the previous
    /// project keep running on their own manager.
    pub fn set_project(
        &mut self,
        project: &Project,
        manager: Option<Arc<Manager>>,
        cx: &mut Context<Self>,
    ) {
        self.project = project.clone();
        self.manager = manager;
        self.error = None;
        self.confirmation = None;
        self.copied = false;
        self.exit_requested = false;
        self.refresh_lines();
        self.process_choices(cx);
        cx.notify();
    }    pub fn show_processes(&mut self, show: bool, cx: &mut Context<Self>) {
        self.processes = show;
        cx.notify();
    }
    pub fn set_stopping(&mut self, stopping: bool, cx: &mut Context<Self>) {
        self.exit_requested = stopping;
        cx.notify();
    }
    fn process_choices(&mut self, cx: &mut Context<Self>) {
        let mut names: Vec<_> = self
            .manager
            .as_ref()
            .map(|manager| {
                manager
                    .logs
                    .snapshot()
                    .into_iter()
                    .map(|line| line.process)
                    .collect()
            })
            .unwrap_or_default();
        names.extend(["mysql".into(), "clickhouse".into()]);
        names.sort();
        names.dedup();
        if names != self.process_options {
            let mut options = vec![sandbox_ui::select::OptionItem::new("*", "All processes")];
            options.extend(
                names
                    .iter()
                    .map(|name| sandbox_ui::select::OptionItem::new(name.clone(), name.clone())),
            );
            self.process_options = names;
            self.process_picker.update(cx, |picker, cx| {
                picker.set(options, self.filter.clone(), cx)
            });
        }
    }
    fn refresh_lines(&mut self) {
        let Some(manager) = &self.manager else {
            return;
        };
        self.log_revision = manager.logs.revision.load(Ordering::Acquire);
        let lines = manager.logs.snapshot();
        // The restore overview shows the newest output whatever the Processes filter is.
        self.tail = lines
            .iter()
            .rev()
            .take(TAIL_LINES)
            .rev()
            .cloned()
            .collect();
        let lines: Vec<_> = lines
            .into_iter()
            .filter(|line| self.filter == "*" || line.process == self.filter)
            .collect();
        if let Some(first) = lines.first() {
            let removed = self
                .lines
                .iter()
                .take_while(|line| line.seq < first.seq)
                .count();
            let retained = self.lines.len() - removed;
            if retained <= lines.len() && self.lines.get(removed).map(|l| l.seq) == Some(first.seq)
            {
                self.list.splice(0..removed, 0);
                self.list.splice(retained..retained, lines.len() - retained);
            } else {
                self.list.reset(lines.len());
            }
        } else {
            self.list.reset(0);
        }
        self.lines = lines;
    }
    fn run_sandbox(&mut self, replace: bool, cx: &mut Context<Self>) {
        let result = self.application.run_sandbox(&self.project.clone(), replace);
        self.error = result
            .err()
            .map(|e| crate::logging::redact(&format!("{e:#}")));
        cx.notify();
    }
    fn act(&mut self, action: Action, cx: &mut Context<Self>) {
        if let Some(manager) = &self.manager {
            manager.launch(action);
        }
        self.copied = false;
        cx.notify();
    }
    fn confirm(&mut self, confirmation: Confirmation, window: &mut Window, cx: &mut Context<Self>) {
        self.confirmation = Some(confirmation);
        self.modal_index = 0;
        self.modal_focus[0].focus(window);
        cx.notify();
    }
    fn log_row(&self, index: usize, palette: Palette) -> Div {
        let Some(line) = self.lines.get(index) else {
            return div();
        };
        div()
            .w_full()
            .min_w_0()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(rgb(palette.border))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette.text_muted))
                    .child(format!("{} · {}", line.time, line.process)),
            )
            .child(
                div()
                    .text_sm()
                    .whitespace_normal()
                    .child(SelectableText::new(
                        gpui::SharedString::from(format!("process-line-{index}")),
                        line.text.clone(),
                        palette,
                    )),
            )
    }
    /// What the running operation is doing: its fill bars, the newest output and the load.
    /// Shown only while something can be observed, so a ready sandbox keeps its page.
    fn restore_panel(&self, state: &crate::sandbox::State, palette: Palette) -> Div {
        let bytes = |done: u64, total: u64| {
            (
                crate::backups::format_size(done),
                crate::backups::format_size(total),
            )
        };
        let mut panel = div().flex().flex_col().min_w_0().gap_2();
        // Download progress arrives as a fraction alone; restore progress carries its sizes.
        if let Some(fraction) = state.progress {
            panel = panel.child(sandbox_ui::meter::progress_bar(fraction, palette));
        }
        if let Some(detail) = &state.progress_detail
            && let Some(fraction) = detail.fraction()
        {
            let (done, total) = bytes(detail.done, detail.total);
            panel = panel
                .child(sandbox_ui::meter::progress_bar(fraction, palette))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .text_sm()
                        .text_color(rgb(palette.text_muted))
                        .child(sandbox_ui::meter::progress_value(
                            44.,
                            format!("{:.0}%", fraction * 100.),
                        ))
                        .child(sandbox_ui::meter::progress_value(80., done))
                        .child("/")
                        .child(sandbox_ui::meter::progress_value(80., total))
                        .children(detail.files.map(|(read, expected)| {
                            format!("files {read} of {expected}")
                        })),
                );
        }
        let tail: &[Line] = &self.tail;
        if !tail.is_empty() && (state.busy || state.running.iter().any(|running| *running)) {
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .border_b_1()
                    .border_color(rgb(palette.border)),
                // Newest at the bottom, like the Processes page.
            );
            for (index, line) in tail.iter().enumerate() {
                panel = panel.child(self.tail_row(index, line, palette));
            }
        }
        if let Some(resources) = &state.resources {
            panel = panel.child(self.resources_rows(resources, palette));
        }
        panel
    }
    /// One log line of the tail, without the per-row padding the full Processes list uses.
    fn tail_row(&self, index: usize, line: &Line, palette: Palette) -> Div {
        div()
            .flex()
            .items_start()
            .gap_2()
            .min_w_0()
            .py_1()
            .text_xs()
            .text_color(rgb(palette.text_muted))
            .child(format!("{} · {}", line.time, line.process))
            .child(
                div()
                    .min_w_0()
                    .text_sm()
                    .text_color(rgb(palette.text))
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(SelectableText::new(
                        gpui::SharedString::from(format!("sandbox-tail-{index}")),
                        line.text.clone(),
                        palette,
                    )),
            )
    }
    /// CPU and memory per database, then the engine disk that holds their volumes.
    fn resources_rows(&self, resources: &Resources, palette: Palette) -> Div {
        let size = crate::backups::format_size;
        let mut rows = div()
            .flex()
            .flex_col()
            .min_w_0()
            .py_2()
            .border_b_1()
            .border_color(rgb(palette.border));
        for (index, title) in ["MySQL", "ClickHouse"].into_iter().enumerate() {
            let Some(stats) = resources.containers[index] else {
                continue;
            };
            let (memory, limit) = (size(stats.memory), size(stats.limit));
            rows = rows.child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .text_sm()
                    .child(div().w(px(80.)).flex_shrink_0().child(title))
                    .child(sandbox_ui::meter::progress_value(64., format!("{:.1}%", stats.cpu)))
                    .child("CPU")
                    .child(sandbox_ui::meter::progress_value(80., memory))
                    .child("/")
                    .child(sandbox_ui::meter::progress_value(64., limit))
                    .child("memory"),
            );
        }
        if let Some(disk) = resources.disk {
            let used = size(disk.used);
            let total = size(disk.total);
            rows = rows
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .text_sm()
                        .child(div().w(px(80.)).flex_shrink_0().child("Docker disk"))
                        .child(sandbox_ui::meter::progress_value(80., used))
                        .child("of")
                        .child(sandbox_ui::meter::progress_value(80., total))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_color(rgb(palette.text_muted))
                                .child(format!("{} free", size(disk.available))),
                        ),
                )
                .children(disk.fraction().map(|fraction| {
                    div().flex().items_center().gap_2().child(
                        div().flex_1().child(sandbox_ui::meter::progress_bar(fraction, palette)),
                    )
                }));
        }
        rows
    }
    fn sandbox_page(&self, palette: Palette, cx: &Context<Self>) -> Div {
        let state = self
            .manager
            .as_ref()
            .map(|m| m.snapshot())
            .unwrap_or_default();
        let busy = state.busy || state.shutting_down || self.exit_requested;
        let active = state.active.as_ref();
        let mut page =
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .p_4()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            button("sandbox-refresh", "", palette, !busy, cx, |view, _, cx| {
                                view.act(Action::Refresh, cx)
                            })
                            .w(px(28.))
                            .p_0()
                            .child(Icon::Refresh.render(palette.icon)),
                        )
                        .child(div().flex_1())
                        .child(button(
                            "sandbox-run",
                            if active.is_some() {
                                "Start databases"
                            } else {
                                "Prepare databases"
                            },
                            palette,
                            !busy && self.manager.is_some(),
                            cx,
                            |view, _, cx| view.run_sandbox(false, cx),
                        ))
                        .child(button(
                            "sandbox-create",
                            "Restore from backup…",
                            palette,
                            !busy && active.is_some(),
                            cx,
                            |view, window, cx| view.confirm(Confirmation::Recreate, window, cx),
                        ))
                        .child(button(
                            "sandbox-stop",
                            "Stop databases",
                            palette,
                            !busy && state.running.contains(&true),
                            cx,
                            |view, _, cx| view.act(Action::Stop, cx),
                        ))
                        .child(button(
                            "sandbox-delete",
                            "Delete…",
                            palette,
                            !busy && active.is_some(),
                            cx,
                            |view, window, cx| view.confirm(Confirmation::Delete, window, cx),
                        )),
                )
                .child(div().text_sm().text_color(rgb(palette.text_muted)).child(
                    SelectableText::new(
                        "sandbox-stage",
                        if !state.busy
                            && state.error.is_none()
                            && state.active.is_none()
                            && state.docker_ready
                        {
                            "Not started".into()
                        } else if state.stage.is_empty() {
                            "Checking Docker…".into()
                        } else {
                            state.stage.clone()
                        },
                        palette,
                    ),
                ))
                .when(state.busy && !self.exit_requested, |page| {
                    page.child(button(
                        "sandbox-cancel",
                        "Cancel operation",
                        palette,
                        true,
                        cx,
                        |view, _, cx| {
                            if let Some(manager) = &view.manager {
                                manager.cancel();
                            }
                            cx.notify();
                        },
                    ))
                })
                .children(state.error.iter().chain(self.error.iter()).enumerate().map(
                    |(index, error)| {
                        div()
                            .text_sm()
                            .text_color(rgb(palette.error))
                            .child(SelectableText::new(
                                gpui::SharedString::from(format!("sandbox-error-{index}")),
                                error.clone(),
                                palette,
                            ))
                    },
                ));
        page = page.child(self.restore_panel(&state, palette));
        if let Some(instance) = active {
            for (index, title, version, endpoint) in [
                (
                    0,
                    "MySQL",
                    "Percona 8.4.11-11",
                    format!("127.0.0.1:{}", instance.ports[0]),
                ),
                (
                    1,
                    "ClickHouse",
                    "26.8.19.9",
                    format!(
                        "HTTP 127.0.0.1:{} · Native 127.0.0.1:{}",
                        instance.ports[1], instance.ports[2]
                    ),
                ),
            ] {
                page = page.child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap_1()
                        .py_3()
                        .border_b_1()
                        .border_color(rgb(palette.border))
                        .child(div().flex().items_center().gap_3().child(title).child(
                            div().text_sm().text_color(rgb(palette.text_muted)).child(
                                if state.database_error.is_some() {
                                    "Unknown / stale"
                                } else if state.running[index] {
                                    "Running"
                                } else {
                                    "Stopped"
                                },
                            ),
                        ))
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette.text_muted))
                                .child(version),
                        )
                        .child(div().text_sm().child(SelectableText::new(
                            gpui::SharedString::from(format!("endpoint-{endpoint}")),
                            endpoint,
                            palette,
                        )))
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette.text_muted))
                                .child(format!(
                                    "{} restored tables · user: sandbox",
                                    instance.tables[index]
                                )),
                        )
                        .child(
                            div()
                                .text_sm()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(instance.backups[if index == 0 { 1 } else { 0 }].clone()),
                        ),
                );
            }
            page = page.child(div().flex().child(button(
                "copy-sandbox",
                if self.copied {
                    "Copied"
                } else {
                    "Copy connection details"
                },
                palette,
                true,
                cx,
                |view, _, cx| {
                    if let Some(manager) = &view.manager
                        && let Some(instance) = manager.snapshot().active
                    {
                        match manager.connection_environment(&instance) {
                            Ok(text) => {
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                                view.copied = true;
                            }
                            Err(error) => view.error = Some(format!("{error:#}")),
                        };
                        cx.notify();
                    }
                },
            )));
        } else {
            page=page.child(div().py_4().text_sm().child("Prepare databases downloads current backups and restores missing databases. Existing database changes are kept."));
        }
        page.child(div().text_sm().text_color(rgb(palette.text_muted)).child("Databases keep running when Sandbox closes. Stop preserves data; Delete removes only managed database data. Your project is never stopped or deleted."))
    }
    fn processes_page(&self, palette: Palette, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .p_2()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(div().w(px(240.)).child(self.process_picker.clone()))
                    .child(div().flex_1())
                    .child(button(
                        "pause-process-logs",
                        if self.paused { "Resume" } else { "Pause" },
                        palette,
                        true,
                        cx,
                        |view, _, cx| {
                            view.paused = !view.paused;
                            if !view.paused {
                                view.refresh_lines();
                            }
                            cx.notify();
                        },
                    )),
            )
            .child(
                div()
                    .px_4()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(palette.text_muted))
                    .child(format!(
                        "{} records · container and restore output · newest at bottom",
                        self.lines.len()
                    )),
            )
            .when(self.lines.is_empty(), |page| {
                page.child(
                    div().p_4().text_sm().child(
                        "Container output will appear here when you create or start a sandbox.",
                    ),
                )
            })
            .child(
                list(
                    self.list.clone(),
                    cx.processor(move |view, index, _, _| {
                        view.log_row(index, palette).into_any_element()
                    }),
                )
                .w_full()
                .flex_1()
                .min_h_0(),
            )
    }
    fn modal(&self, palette: Palette, cx: &Context<Self>) -> Div {
        let recreate = matches!(self.confirmation, Some(Confirmation::Recreate));
        div().absolute().inset_0().flex().items_center().justify_center().bg(gpui::black().opacity(0.3)).occlude()
            .on_key_down(cx.listener(|view,event:&gpui::KeyDownEvent,window,cx|{
                match event.keystroke.key.as_str(){"escape"=>{view.confirmation=None;cx.notify();},"tab"=>{view.modal_index=1-view.modal_index;view.modal_focus[view.modal_index].focus(window);},_=>return}cx.stop_propagation();
            }))
            .child(div().w(px(440.)).max_w_full().p_5().gap_4().flex().flex_col().rounded_md().border_1().border_color(rgb(palette.border)).bg(rgb(palette.editor_background)).shadow_lg()
                .child(div().text_lg().child(if recreate{"Recreate databases?"}else{"Delete sandbox data?"}))
                .child(div().text_sm().child(if recreate{"Both databases will be restored into new volumes. Connections may be interrupted during switching. After validation succeeds, previous database changes will be deleted. Your project will not be restarted."}else{"Managed database volumes will be permanently deleted. Your project, its volumes, downloaded backups and Git sources are preserved."}))
                .child(div().flex().justify_end().gap_2()
                    .child(button("cancel-sandbox-confirmation","Cancel",palette,true,cx,|view,_,cx|{view.confirmation=None;cx.notify();}).track_focus(&self.modal_focus[0]))
                    .child(button("confirm-sandbox-action",if recreate{"Restore databases"}else{"Delete"},palette,true,cx,move|view,_,cx|{view.confirmation=None;if recreate{view.run_sandbox(true,cx);}else{view.act(Action::Delete,cx);}}).track_focus(&self.modal_focus[1]).text_color(rgb(palette.error)))))
    }
}
impl Render for SandboxesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.theme.palette(window.appearance());
        div()
            .relative()
            .track_focus(&self.focus)
            .on_action(cx.listener(|view, _: &crate::FocusNext, window, cx| {
                if view.confirmation.is_some() {
                    view.modal_index = 1 - view.modal_index;
                    view.modal_focus[view.modal_index].focus(window);
                } else {
                    window.focus_next();
                }
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|view, _: &crate::FocusPrevious, window, cx| {
                if view.confirmation.is_some() {
                    view.modal_index = 1 - view.modal_index;
                    view.modal_focus[view.modal_index].focus(window);
                } else {
                    window.focus_prev();
                }
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|view, event: &gpui::KeyDownEvent, window, cx| {
                if view.confirmation.is_some() && event.keystroke.key == "escape" {
                    view.confirmation = None;
                    view.focus.focus(window);
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .text_color(rgb(palette.text))
            .bg(rgb(palette.editor_background))
            .child(if self.processes {
                self.processes_page(palette, cx).into_any_element()
            } else {
                self.sandbox_page(palette, cx)
                    .id("sandbox-scroll")
                    .overflow_y_scroll()
                    .into_any_element()
            })
            .when(self.confirmation.is_some(), |page| {
                page.child(self.modal(palette, cx))
            })
    }
}
fn button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    palette: Palette,
    enabled: bool,
    cx: &Context<SandboxesView>,
    action: impl Fn(&mut SandboxesView, &mut Window, &mut Context<SandboxesView>) + 'static,
) -> gpui::Stateful<Div> {
    let action = std::rc::Rc::new(action);
    let key = action.clone();
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(rgb(palette.border))
        .bg(rgb(palette.element_background))
        .text_sm()
        .text_color(rgb(if enabled {
            palette.text
        } else {
            palette.text_muted
        }))
        .when(enabled, |button| {
            button
                .tab_index(0)
                .cursor_pointer()
                .hover(|button| button.bg(rgb(palette.element_hover)))
                .focus(|button| button.border_color(rgb(palette.border_focused)))
        })
        .on_click(cx.listener(move |view, _, window, cx| {
            if enabled {
                action(view, window, cx);
            }
        }))
        .on_key_down(
            cx.listener(move |view, event: &gpui::KeyDownEvent, window, cx| {
                if enabled && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    key(view, window, cx);
                    cx.stop_propagation();
                }
            }),
        )
        .child(label.to_owned())
}
