//! Read-only Docker observation. This module has no container mutation command boundary.
use anyhow::{Context, Result, ensure};
use sandbox_core::models::SandboxId;
use sandbox_platform::{
    catalog::Catalog,
    docker::{Docker, strings},
    docker_connection::Connection,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
static LOG_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Binding {
    pub project: String,
    pub services: Vec<String>,
    pub engine: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpCheck {
    pub url: String,
    pub interval: u64,
    pub timeout: u64,
    pub expected_status: Option<u16>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Configuration {
    pub bindings: Vec<Binding>,
    pub http: Vec<HttpCheck>,
    #[serde(default)]
    pub connection: Option<Connection>,
}
#[derive(Clone, Debug, Default)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub project: String,
    pub service: String,
    pub status: String,
    pub health: String,
    pub exit: i64,
    pub ports: String,
    pub cpu: Option<String>,
    pub ram: Option<String>,
}
#[derive(Clone, Debug, Default)]
pub struct HttpResult {
    pub url: String,
    pub status: String,
    pub elapsed: String,
    pub checked: String,
    pub success: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub projects: Vec<String>,
    pub containers: Vec<Container>,
    pub error: Option<String>,
    pub checked: String,
    pub stale: bool,
    pub events: VecDeque<String>,
    pub http: Vec<HttpResult>,
    pub logs: VecDeque<String>,
    pub log_error: Option<String>,
    pub log_source: Option<(String, String)>,
    pub log_container: Option<String>,
}
pub struct Observer {
    catalog: Catalog,
    id: SandboxId,
    state: Mutex<Snapshot>,
    cancel: AtomicBool,
    log_cancel: Mutex<Option<Arc<AtomicBool>>>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
}
impl Observer {
    pub fn new(catalog: Catalog, id: SandboxId) -> Arc<Self> {
        let value = Arc::new(Self {
            catalog,
            id,
            state: Mutex::new(Snapshot::default()),
            cancel: AtomicBool::new(false),
            log_cancel: Mutex::new(None),
            workers: Mutex::new(vec![]),
        });
        let weak = Arc::downgrade(&value);
        let worker = thread::spawn(move || {
            let mut failures = 0u32;
            loop {
                let Some(observer) = weak.upgrade() else {
                    break;
                };
                if observer.cancel.load(Ordering::Acquire) {
                    break;
                }
                match observer.poll() {
                    Ok(()) => failures = 0,
                    Err(error) => {
                        failures = (failures + 1).min(6);
                        let mut state = observer.state.lock().unwrap();
                        state.stale = true;
                        state.error = Some(format!("{error:#}"));
                    }
                }
                let wait = if failures == 0 {
                    50
                } else {
                    (1u64 << failures.saturating_sub(1)).min(30) * 10
                        + std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .subsec_millis() as u64
                            % 5
                };
                drop(observer);
                for _ in 0..wait {
                    thread::sleep(Duration::from_millis(100));
                    if weak
                        .upgrade()
                        .is_none_or(|v| v.cancel.load(Ordering::Acquire))
                    {
                        return;
                    }
                }
            }
        });
        value.workers.lock().unwrap().push(worker);
        value.start_events();
        value.start_http();
        value
    }
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
        self.stop_logs();
    }
    pub fn join(&self) {
        self.stop();
        let workers: Vec<_> = self.workers.lock().unwrap().drain(..).collect();
        for worker in workers {
            let _ = worker.join();
        }
    }
    fn start_events(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let worker = thread::spawn(move || {
            loop {
                let Some(observer) = weak.upgrade() else {
                    break;
                };
                if observer.cancel.load(Ordering::Acquire) {
                    break;
                }
                let connection = observer.connection();
                drop(observer);
                if let Ok(connection) = connection {
                    let docker = connection.docker();
                    let cancel = Arc::new(AtomicBool::new(false));
                    let signal = cancel.clone();
                    let weak_cancel = weak.clone();
                    let timer = thread::spawn(move || {
                        for _ in 0..300 {
                            if weak_cancel
                                .upgrade()
                                .is_none_or(|v| v.cancel.load(Ordering::Acquire))
                            {
                                break;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                        signal.store(true, Ordering::Release);
                    });
                    let events = weak.clone();
                    let _ = docker.stream_bounded(
                        &strings(&[
                            "events",
                            "--filter",
                            "type=container",
                            "--format",
                            "{{json .}}",
                        ]),
                        &cancel,
                        move |line| {
                            let Some(observer) = events.upgrade() else {
                                return;
                            };
                            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                                return;
                            };
                            let attributes = &value["Actor"]["Attributes"];
                            let Some(project) = attributes["com.docker.compose.project"].as_str()
                            else {
                                return;
                            };
                            let service = attributes["com.docker.compose.service"]
                                .as_str()
                                .unwrap_or("");
                            if observer.configuration().is_ok_and(|c| {
                                c.bindings.iter().any(|b| {
                                    b.project == project
                                        && (b.services.is_empty()
                                            || b.services.iter().any(|s| s == service))
                                })
                            }) {
                                let action = value["Action"].as_str().unwrap_or("unknown");
                                if matches!(
                                    action,
                                    "start"
                                        | "stop"
                                        | "die"
                                        | "oom"
                                        | "destroy"
                                        | "restart"
                                        | "pause"
                                        | "unpause"
                                ) || action.starts_with("health_status")
                                {
                                    let text = format!(
                                        "{} {project}/{service}: {action} · exit {}",
                                        chrono::Utc::now().to_rfc3339(),
                                        attributes["exitCode"]
                                    );
                                    push_event(&mut observer.state.lock().unwrap().events, text);
                                }
                            }
                        },
                    );
                    let _ = timer.join();
                }
                for _ in 0..10 {
                    if weak
                        .upgrade()
                        .is_none_or(|v| v.cancel.load(Ordering::Acquire))
                    {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        });
        self.workers.lock().unwrap().push(worker);
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().clone()
    }
    pub fn configuration(&self) -> Result<Configuration> {
        self.catalog.setting(&format!("monitor:{}", self.id))
    }
    pub fn save(&self, config: &Configuration) -> Result<()> {
        ensure!(
            config.http.len() <= 64,
            "At most 64 HTTP checks can run per sandbox"
        );
        for check in &config.http {
            validate_url(&check.url)?;
            ensure!(
                check.interval >= 1 && check.timeout >= 1 && check.timeout <= 30,
                "Invalid HTTP interval or timeout"
            );
        }
        let connection = config
            .connection
            .clone()
            .or(self.catalog.setting("docker_connection")?);
        ensure!(
            config
                .bindings
                .iter()
                .all(|b| connection.as_ref().is_some_and(|c| b.engine == c.engine)),
            "Monitoring binding belongs to another Docker Engine"
        );
        self.catalog
            .save_setting(&format!("monitor:{}", self.id), config)?;
        let source = self.state.lock().unwrap().log_source.clone();
        if let Some((project, service)) = source
            && !config.bindings.iter().any(|b| {
                b.project == project && (b.services.is_empty() || b.services.contains(&service))
            })
        {
            self.stop_logs();
            let mut state = self.state.lock().unwrap();
            state.log_source = None;
            state.log_container = None;
            state.log_error = None;
            clear_logs(&mut state);
        }
        Ok(())
    }

    fn connection(&self) -> Result<Connection> {
        let connection = self
            .configuration()?
            .connection
            .or(self.catalog.setting("docker_connection")?);
        let connection = if let Some(c) = connection {
            c
        } else {
            let c = Connection::discover()?;
            self.catalog.save_setting("docker_connection", &Some(&c))?;
            c
        };
        connection.verify()?;
        Ok(connection)
    }
    /// Explicitly reconnect observation only. The managed-database registry stays on its original Engine.
    pub fn reconnect(&self) -> Result<()> {
        let connection = Connection::discover()?;
        let mut config = self.configuration()?;
        for binding in &mut config.bindings {
            binding.engine = connection.engine.clone();
        }
        config.connection = Some(connection);
        self.stop_logs();
        self.save(&config)
    }
    pub fn bind(&self, project: String) -> Result<()> {
        let mut config = self.configuration()?;
        let c = self.connection()?;
        ensure!(
            self.snapshot().projects.contains(&project),
            "Select a discovered Compose project"
        );
        if !config.bindings.iter().any(|b| b.project == project) {
            config.bindings.push(Binding {
                project,
                services: vec![],
                engine: c.engine,
            });
        }
        self.save(&config)
    }
    pub fn detach(&self, project: &str) -> Result<()> {
        self.stop_logs();
        self.state.lock().unwrap().log_source = None;
        let mut config = self.configuration()?;
        config.bindings.retain(|b| b.project != project);
        self.catalog
            .save_setting(&format!("monitor:{}", self.id), &config)
    }
    fn read(docker: &Docker, args: &[String], cancel: &AtomicBool) -> Result<String> {
        docker.capture(args, &Default::default(), cancel, Duration::from_secs(10))
    }
    fn poll(self: &Arc<Self>) -> Result<()> {
        let c = self.connection()?;
        let docker = c.docker();
        let config = self.configuration()?;
        ensure!(
            config.bindings.iter().all(|b| b.engine == c.engine),
            "A different Docker Engine is selected; reconnect explicitly"
        );
        let mut managed = std::collections::BTreeSet::new();
        for sandbox in self.catalog.sandboxes()? {
            if let Ok(saved) = self
                .catalog
                .sandbox_state::<sandbox_sandboxes::sandbox_store::Saved>(&sandbox.id)
            {
                for resource in saved.managed.values().filter(|r| r.engine == c.engine) {
                    managed.extend(resource.containers.values().cloned());
                }
            }
        }
        let raw = Self::read(
            &docker,
            &strings(&["ps", "-a", "--format", "{{json .}}"]),
            &self.cancel,
        )?;
        let mut projects = vec![];
        let mut containers = vec![];
        for line in raw.lines().filter(|l| !l.is_empty()) {
            let row: Value = serde_json::from_str(line)?;
            let id = row["ID"].as_str().context("Missing container ID")?;
            let raw = match Self::read(
                &docker,
                &strings(&[
                    "container",
                    "inspect",
                    "--format",
                    r#"{"Id":{{json .Id}},"Name":{{json .Name}},"Labels":{{json .Config.Labels}},"State":{{json .State}},"Ports":{{json .NetworkSettings.Ports}}}"#,
                    id,
                ]),
                &self.cancel,
            ) {
                Ok(raw) => raw,
                Err(error) if format!("{error:#}").contains("No such container") => continue,
                Err(error) => return Err(error),
            };
            let v: Value = serde_json::from_str(&raw)?;
            let labels = &v["Labels"];
            // Exclude positively managed DB containers; legacy app containers remain observable.
            let name = v["Name"].as_str().unwrap_or("").trim_start_matches('/');
            if v["Id"].as_str().is_some_and(|id| managed.contains(id)) {
                continue;
            }
            let Some(project) = labels["com.docker.compose.project"].as_str() else {
                continue;
            };
            let service = labels["com.docker.compose.service"].as_str().unwrap_or("");
            projects.push(project.to_owned());
            if !config.bindings.iter().any(|b| {
                b.project == project
                    && (b.services.is_empty() || b.services.iter().any(|s| s == service))
            }) {
                continue;
            }
            containers.push(Container {
                id: v["Id"].as_str().unwrap_or(id).into(),
                name: name.into(),
                project: project.into(),
                service: service.into(),
                status: v["State"]["Status"].as_str().unwrap_or("unknown").into(),
                health: v["State"]["Health"]["Status"]
                    .as_str()
                    .unwrap_or("Not configured")
                    .into(),
                exit: v["State"]["ExitCode"].as_i64().unwrap_or(0),
                ports: v["Ports"].to_string(),
                ..Default::default()
            });
        }
        projects.sort();
        projects.dedup();
        let running: Vec<_> = containers
            .iter()
            .filter(|c| c.status == "running")
            .map(|c| c.id.clone())
            .collect();
        if !running.is_empty() {
            let mut args = strings(&["stats", "--no-stream", "--format", "{{json .}}"]);
            args.extend(running);
            if let Ok(raw) = Self::read(&docker, &args, &self.cancel) {
                for line in raw.lines() {
                    if let Ok(v) = serde_json::from_str::<Value>(line)
                        && let Some(container) = containers
                            .iter_mut()
                            .find(|c| c.id.starts_with(v["ID"].as_str().unwrap_or("!")))
                    {
                        container.cpu = v["CPUPerc"].as_str().map(str::to_owned);
                        container.ram = v["MemUsage"].as_str().map(str::to_owned);
                    }
                }
            }
        }
        let checked = chrono::Utc::now().to_rfc3339();
        let restart = {
            let mut state = self.state.lock().unwrap();
            if state.stale {
                push_event(
                    &mut state.events,
                    format!(
                        "{checked} Observation resumed; events during disconnection may be missing"
                    ),
                );
            }
            for new in &containers {
                if let Some(old) = state
                    .containers
                    .iter()
                    .find(|old| old.project == new.project && old.service == new.service)
                    && (old.id != new.id || old.status != new.status || old.health != new.health)
                {
                    push_event(
                        &mut state.events,
                        format!(
                            "{checked} {}/{} {} · health {} · exit {}",
                            new.project, new.service, new.status, new.health, new.exit
                        ),
                    );
                }
            }
            state.containers = containers;
            state.projects = projects;
            state.checked = checked;
            state.stale = false;
            state.error = None;
            state
                .log_source
                .clone()
                .and_then(|(project, service)| {
                    state
                        .containers
                        .iter()
                        .find(|c| c.project == project && c.service == service)
                        .map(|c| c.id.clone())
                })
                .filter(|id| {
                    self.log_cancel.lock().unwrap().is_none()
                        || state.log_container.as_ref() != Some(id)
                })
        };
        if let Some(id) = restart {
            self.logs(&id)?;
        }
        Ok(())
    }
    fn check_http(&self, check: &HttpCheck) -> HttpResult {
        let curl = Docker {
            binary: "/usr/bin/curl".into(),
            endpoint: None,
        };
        let args = strings(&[
            "-q",
            "--silent",
            "--show-error",
            "--output",
            "/dev/null",
            "--max-time",
            &check.timeout.to_string(),
            "--proto",
            "=http,https",
            "--write-out",
            "%{http_code} %{time_total}",
            "--url",
            &check.url,
        ]);
        let raw = curl.capture(
            &args,
            &Default::default(),
            &self.cancel,
            Duration::from_secs(check.timeout + 1),
        );
        let (status, elapsed, success) = match raw {
            Ok(raw) => {
                let mut fields = raw.split_whitespace();
                let code = fields.next().unwrap_or("000");
                let time = fields.next().unwrap_or("—");
                (
                    code.into(),
                    format!("{time} s"),
                    code.parse::<u16>().ok().is_some_and(|n| {
                        check
                            .expected_status
                            .map(|v| n == v)
                            .unwrap_or((200..300).contains(&n))
                    }),
                )
            }
            Err(e) => (format!("{e:#}"), "—".into(), false),
        };
        HttpResult {
            url: check.url.clone(),
            status,
            elapsed,
            success,
            checked: chrono::Utc::now().to_rfc3339(),
        }
    }
    #[cfg(test)]
    fn poll_http(&self) {
        if let Ok(config) = self.configuration() {
            self.state.lock().unwrap().http =
                config.http.iter().map(|h| self.check_http(h)).collect();
        }
    }
    fn start_http(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let worker = thread::spawn(move || {
            let in_flight = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));
            let mut started = std::collections::BTreeMap::<String, Instant>::new();
            loop {
                let Some(observer) = weak.upgrade() else {
                    break;
                };
                if observer.cancel.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(config) = observer.configuration() {
                    started.retain(|url, _| config.http.iter().any(|c| &c.url == url));
                    for check in config.http {
                        if started.get(&check.url).is_some_and(|time| {
                            time.elapsed() < Duration::from_secs(check.interval)
                        }) || in_flight.lock().unwrap().contains(&check.url)
                        {
                            continue;
                        }
                        let mut workers = observer.workers.lock().unwrap();
                        if observer.cancel.load(Ordering::Acquire) {
                            break;
                        }
                        workers.retain(|w| !w.is_finished());
                        started.insert(check.url.clone(), Instant::now());
                        in_flight.lock().unwrap().insert(check.url.clone());
                        let weak = weak.clone();
                        let in_flight = in_flight.clone();
                        workers.push(thread::spawn(move || {
                            if let Some(observer) = weak.upgrade() {
                                let result = observer.check_http(&check);
                                if observer
                                    .configuration()
                                    .is_ok_and(|c| c.http.iter().any(|h| h.url == check.url))
                                {
                                    let mut state = observer.state.lock().unwrap();
                                    state.http.retain(|h| h.url != check.url);
                                    state.http.push(result);
                                }
                            }
                            in_flight.lock().unwrap().remove(&check.url);
                        }));
                    }
                }
                drop(observer);
                for _ in 0..10 {
                    if weak
                        .upgrade()
                        .is_none_or(|v| v.cancel.load(Ordering::Acquire))
                    {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        });
        self.workers.lock().unwrap().push(worker);
    }
    pub fn stop_logs(&self) {
        if let Some(cancel) = self.log_cancel.lock().unwrap().take() {
            cancel.store(true, Ordering::Release);
        }
    }
    pub fn logs(self: &Arc<Self>, id: &str) -> Result<()> {
        let container = self
            .snapshot()
            .containers
            .into_iter()
            .find(|c| c.id == id)
            .context("Container no longer exists")?;
        let docker = self.connection()?.docker();
        let mut workers = self.workers.lock().unwrap();
        ensure!(
            !self.cancel.load(Ordering::Acquire),
            "Observation is stopping"
        );
        self.stop_logs();
        let cancel = Arc::new(AtomicBool::new(false));
        *self.log_cancel.lock().unwrap() = Some(cancel.clone());
        {
            let mut state = self.state.lock().unwrap();
            clear_logs(&mut state);
            let line = format!(
                "Instance {} · {}/{}",
                container.id, container.project, container.service
            );
            LOG_BYTES.fetch_add(line.len(), Ordering::AcqRel);
            state.logs.push_back(line);
            state.log_source = Some((container.project, container.service));
            state.log_container = Some(container.id);
            state.log_error = None;
        }
        let weak = Arc::downgrade(self);
        let result_weak = weak.clone();
        let id = id.to_owned();
        let current_id = id.clone();
        let worker = thread::spawn(move || {
            let result = docker.stream_bounded(
                &strings(&["logs", "--timestamps", "--tail", "300", "--follow", &id]),
                &cancel,
                move |line| {
                    if let Some(observer) = weak.upgrade() {
                        let mut state = observer.state.lock().unwrap();
                        if state.log_container.as_ref() != Some(&current_id) {
                            return;
                        }
                        let line = sandbox_telemetry::logging::redact(&line);
                        LOG_BYTES.fetch_add(line.len(), Ordering::AcqRel);
                        state.logs.push_back(line);
                        while state.logs.len() > 5000
                            || state.logs.iter().map(String::len).sum::<usize>() > 10 * 1024 * 1024
                            || LOG_BYTES.load(Ordering::Acquire) > 50 * 1024 * 1024
                        {
                            if let Some(line) = state.logs.pop_front() {
                                LOG_BYTES.fetch_sub(line.len(), Ordering::AcqRel);
                            } else {
                                break;
                            }
                        }
                    }
                },
            );
            // Read errors are distinct from container/metrics state.
            if !cancel.load(Ordering::Acquire)
                && let Some(observer) = result_weak.upgrade()
            {
                observer.state.lock().unwrap().log_error = result.err().map(|e| format!("{e:#}"));
                let mut active = observer.log_cancel.lock().unwrap();
                if active.as_ref().is_some_and(|c| Arc::ptr_eq(c, &cancel)) {
                    *active = None;
                }
            }
        });
        workers.retain(|w| !w.is_finished());
        workers.push(worker);
        Ok(())
    }
}
fn push_event(events: &mut VecDeque<String>, text: String) {
    events.push_back(text);
    while events.len() > 2000 {
        events.pop_front();
    }
}
pub fn validate_url(url: &str) -> Result<()> {
    ensure!(
        (url.starts_with("http://") || url.starts_with("https://"))
            && url
                .split("://")
                .nth(1)
                .is_some_and(|v| !v.is_empty() && !v.starts_with('/'))
            && !url.contains(['\r', '\n', ' ']),
        "Enter an absolute HTTP/HTTPS URL"
    );
    Ok(())
}
fn clear_logs(state: &mut Snapshot) {
    let bytes = state.logs.iter().map(String::len).sum::<usize>();
    state.logs.clear();
    LOG_BYTES.fetch_sub(bytes, Ordering::AcqRel);
}
impl Drop for Observer {
    fn drop(&mut self) {
        self.stop();
        clear_logs(self.state.get_mut().unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn url_validation_and_event_retention_are_bounded() {
        assert!(validate_url("https://localhost:8443/health?q=1").is_ok());
        for bad in [
            "/health",
            "ftp://host",
            "https://",
            "https:///health",
            "http://host\r\nX: bad",
        ] {
            assert!(validate_url(bad).is_err());
        }
        let mut events = VecDeque::new();
        for i in 0..3000 {
            push_event(&mut events, i.to_string());
        }
        assert_eq!(events.len(), 2000);
        assert_eq!(events.front().unwrap(), "1000");
    }
    #[test]
    #[ignore = "Creates two disposable Compose groups; checks read-only monitoring and recreate"]
    fn docker_observation_survives_recreate_and_never_mutates_projects() -> Result<()> {
        let docker = Docker::discover();
        let nonce = sandbox_platform::docker::nonce()?;
        let root = std::env::temp_dir().join(format!("monitor-integration-{nonce}"));
        std::fs::create_dir_all(&root)?;
        let projects = [
            format!("monitor-a-{}", &nonce[..12]),
            format!("monitor-b-{}", &nonce[..12]),
        ];
        let file = root.join("compose.json");
        std::fs::write(
            &file,
            serde_json::to_vec(
                &serde_json::json!({"services":{"api":{"image":sandbox_sandboxes::sandbox::MYSQL_IMAGE,"entrypoint":["/bin/sh","-c"],"command":["echo monitoring-fixture; exec sleep 600"],"healthcheck":{"test":["CMD","true"],"interval":"1s"}}}}),
            )?,
        )?;
        struct Cleanup(Docker, Vec<String>, std::path::PathBuf, std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for project in &self.1 {
                    let _ = self.0.output(
                        &strings(&[
                            "compose",
                            "-p",
                            project,
                            "-f",
                            &self.2.display().to_string(),
                            "down",
                        ]),
                        Duration::from_secs(30),
                    );
                }
                let _ = std::fs::remove_dir_all(&self.3);
            }
        }
        let _cleanup = Cleanup(
            docker.clone(),
            projects.to_vec(),
            file.clone(),
            root.clone(),
        );
        let command = |project: &str, args: &[&str]| {
            let mut command =
                strings(&["compose", "-p", project, "-f", &file.display().to_string()]);
            command.extend(strings(args));
            docker.output(&command, Duration::from_secs(30))
        };
        for p in &projects {
            command(p, &["up", "-d", "--no-build", "--pull", "never"])?;
        }
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let project = catalog.projects()?.remove(0);
        let sandbox = catalog.create_sandbox(project.id, "Monitor".into())?;
        let observer = Observer::new(catalog, sandbox.id);
        observer.poll()?;
        for p in &projects {
            observer.bind(p.clone())?;
        }
        observer.poll()?;
        let snapshot = observer.snapshot();
        assert_eq!(snapshot.containers.len(), 2);
        assert!(snapshot.containers.iter().all(|c| c.status == "running"));
        assert!(
            snapshot
                .containers
                .iter()
                .all(|c| c.cpu.is_some() && c.ram.is_some())
        );
        let old = snapshot
            .containers
            .iter()
            .find(|c| c.project == projects[0])
            .unwrap()
            .id
            .clone();
        observer.logs(&old)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !observer
            .snapshot()
            .logs
            .iter()
            .any(|l| l.contains("monitoring-fixture"))
        {
            ensure!(Instant::now() < deadline, "Log stream unavailable");
            thread::sleep(Duration::from_millis(100));
        }
        command(
            &projects[0],
            &[
                "up",
                "-d",
                "--force-recreate",
                "--no-build",
                "--pull",
                "never",
            ],
        )?;
        observer.poll()?;
        let new = observer
            .snapshot()
            .containers
            .iter()
            .find(|c| c.project == projects[0])
            .unwrap()
            .id
            .clone();
        assert_ne!(new, old);
        assert_eq!(observer.snapshot().log_container, Some(new.clone()));
        let ids: Vec<_> = observer
            .snapshot()
            .containers
            .iter()
            .map(|c| c.id.clone())
            .collect();
        observer.detach(&projects[0])?;
        observer.join();
        for id in ids {
            assert_eq!(
                docker
                    .output(
                        &strings(&["inspect", "--format", "{{.State.Running}}", &id]),
                        Duration::from_secs(5)
                    )?
                    .trim(),
                "true"
            );
        }
        Ok(())
    }
    #[test]
    fn http_checks_keep_redirects_and_failures_distinct() -> Result<()> {
        use std::io::{Read, Write};
        for status in [200, 302, 500] {
            let server = std::net::TcpListener::bind("127.0.0.1:0")?;
            let address = server.local_addr()?;
            let worker = thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                write!(stream,"HTTP/1.1 {status} Result\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            });
            let root = std::env::temp_dir().join(format!(
                "monitor-http-{}",
                sandbox_platform::docker::nonce()?
            ));
            let catalog = Catalog::open(root.join("application.sqlite3"))?;
            let project = catalog.projects()?.remove(0);
            let sandbox = catalog.create_sandbox(project.id, "HTTP".into())?;
            let observer = Observer {
                catalog,
                id: sandbox.id,
                state: Mutex::new(Snapshot::default()),
                cancel: AtomicBool::new(false),
                log_cancel: Mutex::new(None),
                workers: Mutex::new(vec![]),
            };
            observer.save(&Configuration {
                http: vec![HttpCheck {
                    url: format!("http://{address}/health"),
                    interval: 10,
                    timeout: 3,
                    expected_status: None,
                }],
                ..Default::default()
            })?;
            observer.poll_http();
            let result = observer.snapshot().http.remove(0);
            assert_eq!(result.status, status.to_string());
            assert_eq!(result.success, status == 200);
            worker.join().unwrap();
            drop(observer);
            std::fs::remove_dir_all(root)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod review_regressions {
    use super::*;
    fn fixture() -> Result<(Catalog, SandboxId, std::path::PathBuf)> {
        let root = std::env::temp_dir().join(format!(
            "monitor-review-{}",
            sandbox_platform::docker::nonce()?
        ));
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let project = catalog.projects()?.remove(0);
        let sandbox = catalog.create_sandbox(project.id, "Review".into())?;
        catalog.save_setting(
            "docker_connection",
            &Some(Connection {
                context: "unavailable".into(),
                endpoint: "unix:///tmp/sandbox-monitor-deliberately-unavailable.sock".into(),
                engine: "fixture-engine".into(),
            }),
        )?;
        Ok((catalog, sandbox.id, root))
    }
    #[test]
    fn excluding_service_cancels_and_clears_its_log_subscription() -> Result<()> {
        let (catalog, id, root) = fixture()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let observer = Observer {
            catalog,
            id,
            state: Mutex::new(Snapshot {
                log_source: Some(("project".into(), "api".into())),
                log_container: Some("old-api".into()),
                ..Default::default()
            }),
            cancel: AtomicBool::new(false),
            log_cancel: Mutex::new(Some(cancel.clone())),
            workers: Mutex::new(vec![]),
        };
        observer.save(&Configuration {
            bindings: vec![Binding {
                project: "project".into(),
                services: vec!["worker".into()],
                engine: "fixture-engine".into(),
            }],
            ..Default::default()
        })?;
        assert!(cancel.load(Ordering::Acquire));
        assert!(observer.snapshot().log_source.is_none());
        assert!(observer.snapshot().log_container.is_none());
        drop(observer);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn http_interval_is_independent_of_unavailable_docker() -> Result<()> {
        use std::io::{Read, Write};
        use std::sync::atomic::AtomicUsize;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let done = Arc::new(AtomicBool::new(false));
        let signal = done.clone();
        let server = thread::spawn(move || {
            while !signal.load(Ordering::Acquire) {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut bytes = [0; 4096];
                    let _ = stream.read(&mut bytes);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    seen.fetch_add(1, Ordering::AcqRel);
                } else {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });
        let (catalog, id, root) = fixture()?;
        catalog.save_setting(
            &format!("monitor:{id}"),
            &Configuration {
                http: vec![HttpCheck {
                    url: format!("http://{address}/health"),
                    interval: 1,
                    timeout: 1,
                    expected_status: None,
                }],
                ..Default::default()
            },
        )?;
        let observer = Observer::new(catalog, id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while count.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        observer.join();
        done.store(true, Ordering::Release);
        server.join().unwrap();
        assert!(
            count.load(Ordering::Acquire) >= 2,
            "HTTP scheduler must keep polling while Docker fails"
        );
        drop(observer);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
