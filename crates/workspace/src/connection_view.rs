use gpui::{div, prelude::*, px, rgb, *};
use sandbox_core::models::SandboxId;
use sandbox_runtime::{
    Runtime,
    monitoring::{HttpCheck, Observer},
};
use sandbox_ui::{
    select::{OptionItem, Select, Selected},
    selectable_text::SelectableText,
    text_input::TextInput,
    theme::{Palette, ThemeMode, ThemePalette},
};
use std::sync::{Arc, mpsc};
pub struct ConnectionView {
    app: Arc<Runtime>,
    id: Option<SandboxId>,
    observer: Option<Arc<Observer>>,
    theme: ThemeMode,
    picker: Entity<Select>,
    selected: String,
    choices: Vec<String>,
    url: Entity<TextInput>,
    services: Entity<TextInput>,
    error: Option<String>,
    busy: bool,
    tx: mpsc::Sender<(Option<SandboxId>, Result<(), String>)>,
    show_password: bool,
    paused: bool,
    logs: Vec<String>,
    log_list: ListState,
}
impl ConnectionView {
    pub fn new(
        app: Arc<Runtime>,
        id: Option<SandboxId>,
        theme: ThemeMode,
        cx: &mut Context<Self>,
    ) -> Self {
        let picker = cx.new(|cx| Select::new("Choose Compose project", theme, cx));
        cx.subscribe(&picker, |view, _, event: &Selected, cx| {
            view.selected = event.0.clone();
            cx.notify();
        })
        .detach();
        let url = cx.new(|cx| {
            let mut input = TextInput::new(String::new(), false, theme, cx);
            input.set_placeholder("https://localhost/health");
            input
        });
        let services = cx.new(|cx| {
            let mut input = TextInput::new(String::new(), false, theme, cx);
            input.set_placeholder("All services (or comma-separated names)");
            input
        });
        let (tx, rx) = mpsc::channel::<(Option<SandboxId>, Result<(), String>)>();
        cx.spawn(async move |view, cx| {
            loop {
                Timer::after(std::time::Duration::from_millis(500)).await;
                if view
                    .update(cx, |view, cx| {
                        while let Ok((id, result)) = rx.try_recv() {
                            if id != view.id {
                                continue;
                            }
                            view.busy = false;
                            view.error = result.err();
                        }
                        if let Some(observer) = &view.observer {
                            let state = observer.snapshot();
                            if state.projects != view.choices {
                                view.choices = state.projects.clone();
                                view.picker.update(cx, |picker, cx| {
                                    picker.set(
                                        state
                                            .projects
                                            .iter()
                                            .map(|p| OptionItem::new(p.clone(), p.clone()))
                                            .collect(),
                                        view.selected.clone(),
                                        cx,
                                    )
                                });
                            }
                            if !view.paused {
                                let logs: Vec<_> = state.logs.iter().cloned().collect();
                                if view.logs != logs {
                                    view.logs = logs;
                                    view.log_list.reset(view.logs.len());
                                }
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let observer = id.as_ref().and_then(|id| app.observer(id).ok());
        Self {
            app,
            id,
            observer,
            theme,
            picker,
            selected: String::new(),
            choices: vec![],
            url,
            services,
            error: None,
            busy: false,
            tx,
            show_password: false,
            paused: false,
            logs: vec![],
            log_list: ListState::new(0, ListAlignment::Bottom, px(240.)),
        }
    }
    pub fn context(&mut self, id: Option<SandboxId>, cx: &mut Context<Self>) {
        if self.id != id {
            self.id = id.clone();
            self.observer = id.as_ref().and_then(|id| self.app.observer(id).ok());
            self.error = None;
            self.logs.clear();
            self.log_list.reset(0);
            self.busy = false;
            self.choices.clear();
            self.picker
                .update(cx, |v, cx| v.set(vec![], String::new(), cx));
            self.show_password = false;
            self.selected.clear();
            self.url
                .update(cx, |input, cx| input.set_value(String::new(), cx));
        }
        cx.notify();
    }
    pub fn set_theme(&mut self, theme: ThemeMode, cx: &mut Context<Self>) {
        self.theme = theme;
        self.picker.update(cx, |v, cx| v.set_theme(theme, cx));
        self.url.update(cx, |v, cx| v.set_theme(theme, cx));
        self.services.update(cx, |v, cx| v.set_theme(theme, cx));
        cx.notify();
    }
    fn work(
        &mut self,
        action: impl FnOnce(Arc<Observer>) -> anyhow::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        if let Some(observer) = self.observer.clone() {
            self.busy = true;
            self.error = None;
            let tx = self.tx.clone();
            let id = self.id.clone();
            std::thread::spawn(move || {
                let _ = tx.send((
                    id,
                    action(observer)
                        .map_err(|e| sandbox_telemetry::logging::redact(&format!("{e:#}"))),
                ));
            });
        }
        cx.notify();
    }
    fn text(id: impl Into<SharedString>, text: String, p: Palette) -> impl IntoElement {
        div()
            .text_sm()
            .min_w_0()
            .child(SelectableText::new(id.into(), text, p))
    }
    fn action(
        &self,
        id: impl Into<SharedString>,
        label: &str,
        p: Palette,
        cx: &Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let f = std::rc::Rc::new(f);
        let key = f.clone();
        div()
            .id(ElementId::Name(id.into()))
            .h(px(28.))
            .px_2()
            .flex()
            .items_center()
            .rounded_sm()
            .border_1()
            .border_color(rgb(p.border))
            .text_sm()
            .tab_index(0)
            .cursor_pointer()
            .hover(|d| d.bg(rgb(p.element_hover)))
            .focus(|d| d.border_color(rgb(p.border_focused)))
            .on_click(cx.listener(move |v, _, _, cx| f(v, cx)))
            .on_key_down(cx.listener(move |v, e: &KeyDownEvent, _, cx| {
                if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                    key(v, cx);
                    cx.stop_propagation();
                }
            }))
            .child(label.to_string())
    }
}
impl Render for ConnectionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.theme.palette(window.appearance());
        let state = self
            .observer
            .as_ref()
            .map(|o| o.snapshot())
            .unwrap_or_default();
        let config = self
            .observer
            .as_ref()
            .and_then(|o| o.configuration().ok())
            .unwrap_or_default();
        let mut page = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap_3()
            .text_color(rgb(p.text));
        if self.id.is_none() {
            return page.child("Choose a working copy to connect monitoring.");
        }
        page = page.child(div().text_lg().child("Test database connections"));
        if let Some(manager) = self.id.as_ref().and_then(|id| self.app.manager(id).ok()) {
            let db = manager.snapshot();
            if let Some(active) = &db.active {
                let endpoint = manager.store.load().ok().and_then(|s| s.endpoint);
                page = page.child(Self::text(
                    "connection-freshness",
                    format!(
                        "Database check: {} · {}",
                        db.database_checked,
                        if db.database_error.is_some() {
                            "Unavailable / stale"
                        } else {
                            "Actual"
                        }
                    ),
                    p,
                ));
                if let Some(error) = &db.database_error {
                    page = page.child(Self::text("connection-db-error", error.clone(), p));
                }
                for (index, name) in ["MySQL", "ClickHouse"].iter().enumerate() {
                    let ports = if index == 0 {
                        format!("TCP {}", active.ports[0])
                    } else {
                        format!("HTTP {} · Native {}", active.ports[1], active.ports[2])
                    };
                    let host = endpoint
                        .as_ref()
                        .map(|e| e.hosts[if index == 0 { 0 } else { 1 }].clone())
                        .unwrap_or_else(|| "Address not verified".into());
                    page = page.child(
                        div()
                            .py_2()
                            .border_b_1()
                            .border_color(rgb(p.border))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().child(format!(
                                "{name} · {}",
                                if db.database_error.is_some() {
                                    "Unknown / stale"
                                } else if db.running[index] {
                                    "Running"
                                } else {
                                    "Stopped"
                                }
                            )))
                            .child(Self::text(
                                format!("db-address-{index}"),
                                format!("Host: {host} · {ports} · user: sandbox"),
                                p,
                            ))
                            .child(Self::text(
                                format!("db-names-{index}"),
                                format!(
                                    "Restored databases: {}",
                                    if db.database_names[index].is_empty() {
                                        "Not checked".into()
                                    } else {
                                        db.database_names[index].join(", ")
                                    }
                                ),
                                p,
                            ))
                            .child(Self::text(
                                format!("db-password-{index}"),
                                format!(
                                    "Password: {}",
                                    if self.show_password {
                                        manager.store.password.clone()
                                    } else {
                                        "••••••••".into()
                                    }
                                ),
                                p,
                            )),
                    );
                    let mut copies = div().flex().flex_wrap().gap_2();
                    let mut fields = vec![
                        ("host", host.clone()),
                        ("user", "sandbox".into()),
                        ("password", manager.store.password.clone()),
                        (
                            "port",
                            active.ports[if index == 0 { 0 } else { 1 }].to_string(),
                        ),
                    ];
                    if index == 1 {
                        fields.push(("native port", active.ports[2].to_string()));
                    }
                    for (field, value) in fields {
                        copies = copies.child(self.action(
                            format!("copy-db-{index}-{field}"),
                            &format!("Copy {field}"),
                            p,
                            cx,
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(value.clone()))
                            },
                        ));
                    }
                    for (n, name) in db.database_names[index].iter().enumerate() {
                        let value = name.clone();
                        copies = copies.child(self.action(
                            format!("copy-db-{index}-name-{n}"),
                            &format!("Copy {name}"),
                            p,
                            cx,
                            move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(value.clone()))
                            },
                        ));
                    }
                    page = page.child(copies);
                }
                if let Some(endpoint) = endpoint {
                    page=page.child(Self::text("db-network",format!("Shared Docker network: {}\nMySQL: {}:3306 · ClickHouse: {}:8123 (HTTP), {}:9000 (native)\nConnect your Compose project to this external network manually.",endpoint.network,endpoint.aliases[0],endpoint.aliases[1],endpoint.aliases[1]),p));
                }
                page=page.child(Self::text("db-access-help","For Docker Desktop, host.docker.internal with the published port may be used after checking reachability from the client. On Linux, use the shared network or configure host access manually. A container's localhost is not the Docker host.".into(),p));
                page = page.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(self.action(
                            "show-db-password",
                            if self.show_password {
                                "Hide password"
                            } else {
                                "Show password"
                            },
                            p,
                            cx,
                            |v, cx| {
                                v.show_password = !v.show_password;
                                cx.notify();
                            },
                        ))
                        .child(self.action(
                            "copy-db-env",
                            "Copy connection parameters",
                            p,
                            cx,
                            |v, cx| {
                                if let Some(id) = &v.id {
                                    match v.app.manager(id).and_then(|m| {
                                        m.snapshot()
                                            .active
                                            .context("Prepare databases first")
                                            .and_then(|i| m.connection_environment(&i))
                                    }) {
                                        Ok(text) => {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text))
                                        }
                                        Err(e) => v.error = Some(e.to_string()),
                                    }
                                }
                                cx.notify();
                            },
                        )),
                );
            } else {
                page=page.child("Prepare databases to see their connection parameters. Monitoring is available independently.");
            }
        }
        page=page.child(div().mt_4().text_lg().child("Observed Compose projects"))
            .child(Self::text("monitor-help","Launch your project yourself, then attach one or more discovered groups. Monitoring never starts, stops or modifies their containers.".into(),p))
            .child(div().flex().flex_wrap().gap_2().child(div().w(px(260.)).max_w_full().child(self.picker.clone())).child(self.action("attach-monitor","Attach monitoring",p,cx,|v,cx|{let project=v.selected.clone();v.work(move|o|o.bind(project),cx);})))
            .child(self.services.clone())
            .child(self.action("reconnect-monitor-engine","Use current Docker Engine for monitoring",p,cx,|v,cx|v.work(|o|o.reconnect(),cx)));
        for binding in &config.bindings {
            let name = binding.project.clone();
            let detach = name.clone();
            let filter = name.clone();
            page = page.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().child(name))
                    .child(self.action(
                        format!("filter-{filter}"),
                        "Apply service filter",
                        p,
                        cx,
                        move |v, cx| {
                            let project = filter.clone();
                            let services = v
                                .services
                                .read(cx)
                                .value()
                                .split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect::<Vec<_>>();
                            v.work(
                                move |o| {
                                    let mut c = o.configuration()?;
                                    if let Some(b) =
                                        c.bindings.iter_mut().find(|b| b.project == project)
                                    {
                                        b.services = services;
                                    }
                                    o.save(&c)
                                },
                                cx,
                            );
                        },
                    ))
                    .child(self.action(
                        format!("detach-{detach}"),
                        "Detach",
                        p,
                        cx,
                        move |v, cx| {
                            let name = detach.clone();
                            v.work(move |o| o.detach(&name), cx);
                        },
                    )),
            );
        }
        if let Some(error) = &state.error {
            page = page.child(Self::text(
                "docker-observation-error",
                format!(
                    "Observation unavailable: {error}\nLast successful update: {}",
                    state.checked
                ),
                p,
            ));
        }
        if !config.bindings.is_empty() && state.containers.is_empty() && state.error.is_none() {
            page = page.child("Containers not found; waiting for manual startup.");
        }
        page=page.child(Self::text("metric-semantics",format!("Last update: {}{} · CPU/RAM every 5 s. RAM follows Docker CLI (cache excluded on Linux).",state.checked,if state.stale{" · Stale"}else{""}),p));
        for container in &state.containers {
            let id = container.id.clone();
            page = page.child(
                div()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(p.border))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(div().flex_1().child(format!(
                                "{} / {} · {}",
                                container.project, container.service, container.status
                            )))
                            .child(self.action(
                                format!("logs-{id}"),
                                "Logs",
                                p,
                                cx,
                                move |v, cx| {
                                    let id = id.clone();
                                    v.work(move |o| o.logs(&id), cx);
                                },
                            )),
                    )
                    .child(Self::text(
                        format!("metrics-{}", container.id),
                        format!(
                            "Health: {} · CPU {} · RAM {} · exit {}{}",
                            container.health,
                            container.cpu.as_deref().unwrap_or("—"),
                            container.ram.as_deref().unwrap_or("—"),
                            container.exit,
                            if state.stale { " · Stale" } else { "" }
                        ),
                        p,
                    ))
                    .child(Self::text(
                        format!("ports-{}", container.id),
                        format!("{}\nPorts: {}", container.name, container.ports),
                        p,
                    )),
            );
        }
        page = page
            .child(div().mt_4().text_lg().child("HTTP checks"))
            .child(div().child(self.url.clone()))
            .child(self.action("add-http-check", "Add URL", p, cx, |v, cx| {
                let url = v.url.read(cx).value().to_string();
                v.work(
                    move |o| {
                        let mut c = o.configuration()?;
                        sandbox_runtime::monitoring::validate_url(&url)?;
                        if !c.http.iter().any(|h| h.url == url) {
                            c.http.push(HttpCheck {
                                url,
                                interval: 10,
                                timeout: 3,
                                expected_status: None,
                            });
                        }
                        o.save(&c)
                    },
                    cx,
                );
            }));
        for check in &config.http {
            let url = check.url.clone();
            let result = state.http.iter().find(|h| h.url == url);
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Self::text(
                        format!("http-{url}"),
                        format!(
                            "{}\n{}",
                            url,
                            result
                                .map(|r| format!(
                                    "{} · {} · {} · {}",
                                    if r.success { "Success" } else { "Failed" },
                                    r.status,
                                    r.elapsed,
                                    r.checked
                                ))
                                .unwrap_or_else(|| "Waiting for check".into())
                        ),
                        p,
                    ))
                    .child(self.action(
                        format!("remove-http-{url}"),
                        "Remove check",
                        p,
                        cx,
                        move |v, cx| {
                            let url = url.clone();
                            v.work(
                                move |o| {
                                    let mut c = o.configuration()?;
                                    c.http.retain(|h| h.url != url);
                                    o.save(&c)
                                },
                                cx,
                            );
                        },
                    )),
            );
        }
        page = page
            .child(div().mt_4().text_lg().child("Container logs"))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(self.action(
                        "pause-external-logs",
                        if self.paused {
                            "Resume view"
                        } else {
                            "Pause view"
                        },
                        p,
                        cx,
                        |v, cx| {
                            v.paused = !v.paused;
                            cx.notify();
                        },
                    ))
                    .child(self.action(
                        "copy-external-logs",
                        "Copy displayed logs",
                        p,
                        cx,
                        |v, cx| cx.write_to_clipboard(ClipboardItem::new_string(v.logs.join("\n"))),
                    )),
            );
        if let Some(error) = &state.log_error {
            page = page.child(Self::text("external-log-error", error.clone(), p));
        }
        page = page.child(
            div().id("external-logs").h(px(240.)).child(
                list(
                    self.log_list.clone(),
                    cx.processor(move |v, index, _, _| {
                        Self::text(
                            format!("external-line-{index}"),
                            v.logs.get(index).cloned().unwrap_or_default(),
                            p,
                        )
                        .into_any_element()
                    }),
                )
                .w_full()
                .h_full(),
            ),
        );
        page = page
            .child(div().mt_4().text_lg().child("Container events"))
            .child(
                div()
                    .id("external-events")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .children(
                        state
                            .events
                            .iter()
                            .rev()
                            .map(|line| div().text_sm().child(line.clone())),
                    ),
            );
        if self.busy {
            page = page.child("Applying monitoring settings…");
        }
        if let Some(error) = &self.error {
            page = page.child(Self::text("monitor-action-error", error.clone(), p));
        }
        page
    }
}
use anyhow::Context as _;
