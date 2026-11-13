//! Owns only this installation's labelled Docker resources. Restores publish a pair.
use crate::{
    backup_cache::FILES,
    docker::{Docker, strings},
    process_log::ProcessLog,
    sandbox_store::{Instance, Store, service_file},
};
use anyhow::{Context, Result, ensure};
use sandbox_core::{
    models::{RemovalApproval, Sandbox, Scope, WorktreeRemoval},
    operations::{Operations, RestoreLimit},
};
use sandbox_platform::catalog::Catalog;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub const MYSQL_IMAGE: &str = "percona/percona-server:8.4.11-11@sha256:95d276d7f2b2718b725ad834a4d8a6f9e855b9566e51be8a9ff98d54b675f644";
pub const CH_IMAGE: &str = "clickhouse/clickhouse-server:26.8.19.9@sha256:3ddc359dd4c29921f1b926559344c14c7d98f024e1db9d9d02926e182426fba2";
pub const XB_IMAGE: &str = "percona/percona-xtrabackup:8.4@sha256:3b8032f97ba8e5c184803d0b644a893e80a613a9ca7806eb386aa5fb313778ff";
mod managed;
const OWNER_LABEL: &str = "ru.mentormarketplace.sandbox-prepare.owner";
const SESSION_LABEL: &str = "ru.mentormarketplace.sandbox-prepare.session";
const INSTANCE_LABEL: &str = "ru.mentormarketplace.sandbox-prepare.instance";
const SHORT: Duration = Duration::from_secs(30);
const LONG: Duration = Duration::from_secs(4 * 60 * 60);

#[derive(Clone, Default)]
pub struct State {
    pub active: Option<Instance>,
    pub busy: bool,
    pub lifecycle: bool,
    pub stage: String,
    pub error: Option<String>,
    pub running: [bool; 2],
    pub docker_ready: bool,
    pub shutting_down: bool,
    pub progress: Option<f32>,
    pub database_names: [Vec<String>; 2],
    pub database_checked: String,
    pub database_error: Option<String>,
}
#[derive(Clone, Copy)]
pub enum Action {
    Refresh,
    Run,
    Create,
    Start,
    Stop,
    Delete,
    Remove(RemovalApproval),
}
pub struct Watchdog {
    input: Option<ChildStdin>,
    child: Child,
}
impl Watchdog {
    pub fn arm(owner: &str, docker: &Docker, session: &str) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                std::ffi::OsStr::new("--sandbox-watchdog"),
                std::ffi::OsStr::new(owner),
                docker.binary.as_os_str(),
                std::ffi::OsStr::new(session),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Could not start sandbox lifecycle watchdog")?;
        Ok(Self {
            input: child.stdin.take(),
            child,
        })
    }
    pub fn disarm(mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = input.write_all(b"clean");
        }
        let _ = self.child.wait();
    }
}
pub struct Manager {
    pub store: Store,
    pub logs: Arc<ProcessLog>,
    pub revision: AtomicU64,
    pub extracted_bytes: Arc<AtomicU64>,
    docker: Docker,
    state: Mutex<State>,
    cancel: Arc<AtomicBool>,
    session: String,
    reconciled: AtomicBool,
    shutdown: AtomicBool,
    followers: Mutex<Vec<(Arc<AtomicBool>, thread::JoinHandle<()>)>>,
    followed: Mutex<Option<String>>,
    watchdog: Mutex<Option<Watchdog>>,
    _lock: File,
    operations: Option<Arc<Operations>>,
    limit: Arc<RestoreLimit>,
    scope: Scope,
}
impl Manager {
    pub fn scoped(
        catalog: Catalog,
        sandbox: Sandbox,
        operations: Arc<Operations>,
        limit: Arc<RestoreLimit>,
        session: String,
        memory: Arc<sandbox_telemetry::process_log::Memory>,
    ) -> Result<Arc<Self>> {
        let scope = Scope {
            project: Some(sandbox.project_id.clone()),
            sandbox: Some(sandbox.id.clone()),
            operation: None,
        };
        let locks = catalog.root.join("sandboxes/.locks");
        fs::create_dir_all(&locks)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(locks.join(format!("{}.lock", sandbox.id)))?;
        lock.try_lock()
            .context("Sandbox is already managed by another controller")?;
        let store = Store::scoped(catalog, sandbox)?;
        let active = store.load()?.active;
        let logs = Arc::new(ProcessLog::scoped(
            store.root.join("process-logs"),
            vec![store.password.clone(), store.root_password.clone()],
            scope.clone(),
            memory,
        ));
        let manager = Arc::new(Self {
            store,
            logs,
            revision: AtomicU64::new(1),
            extracted_bytes: Arc::new(AtomicU64::new(0)),
            docker: Docker::discover(),
            state: Mutex::new(State {
                active,
                ..Default::default()
            }),
            cancel: Arc::new(AtomicBool::new(false)),
            session,
            reconciled: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            followers: Mutex::new(vec![]),
            followed: Mutex::new(None),
            watchdog: Mutex::new(None),
            _lock: lock,
            operations: Some(operations),
            limit,
            scope,
        });
        manager.launch(Action::Refresh);
        Ok(manager)
    }
    pub fn open() -> Result<Arc<Self>> {
        Self::at(crate::database::database_path()?, true)
    }
    pub fn at(database: std::path::PathBuf, watchdog: bool) -> Result<Arc<Self>> {
        let store = Store::open(database)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.root.join(".lock"))?;
        lock.try_lock()
            .context("Another Sandbox Prepare instance owns these databases. Close it first.")?;
        let active = store.load()?.active;
        let logs = Arc::new(ProcessLog::new(
            store.root.join("process-logs"),
            vec![store.password.clone(), store.root_password.clone()],
        ));
        let manager = Arc::new(Self {
            store,
            logs,
            revision: AtomicU64::new(1),
            extracted_bytes: Arc::new(AtomicU64::new(0)),
            docker: Docker::discover(),
            state: Mutex::new(State {
                active,
                ..Default::default()
            }),
            cancel: Arc::new(AtomicBool::new(false)),
            session: crate::docker::nonce()?,
            reconciled: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            followers: Mutex::new(vec![]),
            followed: Mutex::new(None),
            watchdog: Mutex::new(None),
            _lock: lock,
            operations: None,
            limit: RestoreLimit::new(2),
            scope: Scope::default(),
        });
        if watchdog {
            manager.arm_watchdog()?;
        }
        manager.launch(Action::Refresh);
        Ok(manager)
    }
    pub fn snapshot(&self) -> State {
        self.state.lock().unwrap().clone()
    }
    pub fn connection_environment(&self, instance: &Instance) -> Result<String> {
        let saved = self.store.load()?;
        let endpoint = saved
            .endpoint
            .context("Database endpoints have not been verified; refresh Docker first")?;
        let names = self.snapshot().database_names;
        let mut text = format!(
            "# Example variable names; map these to your project's config.\n# MySQL databases: {}\n# ClickHouse databases: {}\nDB_HOST={}\nDB_PORT={}\nDB_USER=sandbox\nDB_PASSWORD={}\nCLICKHOUSE_HOST={}\nCLICKHOUSE_PORT={}\nCLICKHOUSE_NATIVE_PORT={}\nCLICKHOUSE_LOGIN=sandbox\nCLICKHOUSE_PASSWORD={}\nDOCKER_NETWORK={}\nDOCKER_MYSQL_HOST={}\nDOCKER_CLICKHOUSE_HOST={}\n",
            names[0].join(", "),
            names[1].join(", "),
            endpoint.hosts[0],
            endpoint.ports[0],
            self.store.password,
            endpoint.hosts[1],
            endpoint.ports[1],
            endpoint.ports[2],
            self.store.password,
            endpoint.network,
            endpoint.aliases[0],
            endpoint.aliases[1]
        );
        if names[0].len() == 1 {
            text.push_str(&format!("DB_NAME={}\n", names[0][0]));
        }
        if names[1].len() == 1 {
            text.push_str(&format!("CLICKHOUSE_DATABASE={}\n", names[1][0]));
        }
        let _ = instance;
        Ok(text)
    }
    fn change(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        self.revision.fetch_add(1, Ordering::Release);
    }
    fn stage(&self, text: &str) {
        self.report(text.into(), None);
    }
    pub fn report(&self, text: String, progress: Option<f32>) {
        self.change(|s| {
            s.stage = text.clone();
            s.progress = progress;
        });
        tracing::debug!(target:"app::sandbox",stage=text,"Sandbox progress");
    }
    pub fn cancellation(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
    /// Missing containers can be recreated, but surviving database data must never be replaced implicitly.
    pub fn has_database_data(&self) -> Result<bool> {
        let Some(active) = self.store.load()?.active else {
            return Ok(false);
        };
        let names = self.docker()?.capture(
            &strings(&["volume", "ls", "--format", "{{.Name}}"]),
            &Default::default(),
            &self.cancel,
            SHORT,
        )?;
        let mut found = 0;
        for index in 0..2 {
            let name = self.store.volume(&active, index);
            if !names.lines().any(|value| value == name) {
                continue;
            }
            let output = self.docker()?.output(
                &strings(&["volume", "inspect", "--format", "{{json .Labels}}", &name]),
                SHORT,
            )?;
            let labels: Value = serde_json::from_str(&output)?;
            ensure!(
                labels[OWNER_LABEL] == self.store.owner && labels[INSTANCE_LABEL] == active.id,
                "Refusing a foreign database volume"
            );
            found += 1;
        }
        ensure!(
            found != 1,
            "One database volume is missing. Use Update databases with confirmation to replace the remaining test data."
        );
        Ok(found == 2)
    }
    pub fn reconcile(&self) -> Result<()> {
        self.refresh()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        self.stage("Cancelling…");
    }
    /// Keep the short metadata commit atomic with respect to reserving a lifecycle operation.
    pub fn save_configuration<T>(&self, save: impl FnOnce() -> Result<T>) -> Result<T> {
        let state = self.state.lock().unwrap();
        ensure!(
            !state.busy && !self.shutdown.load(Ordering::Acquire),
            "Wait for the current sandbox operation"
        );
        save()
    }
    pub fn launch(self: &Arc<Self>, action: Action) {
        let _ = self.launch_prepared(action, |_| Ok(()));
    }
    pub fn launch_prepared(
        self: &Arc<Self>,
        action: Action,
        prepare: impl FnOnce(&Manager) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            ensure!(
                !state.busy && !self.shutdown.load(Ordering::Acquire),
                "Wait for the current sandbox operation"
            );
            state.busy = true;
            state.lifecycle = !matches!(action, Action::Refresh);
            state.error = None;
            state.stage = "Preparing sandbox…".into();
            state.progress = None;
        }
        self.cancel.store(false, Ordering::Release);
        self.revision.fetch_add(1, Ordering::Release);
        let manager = self.clone();
        let work = move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                prepare(&manager)?;
                match action {
                    Action::Run => {
                        if manager.has_database_data()? {
                            manager.start()
                        } else {
                            manager.restore()
                        }
                    }
                    Action::Refresh => manager.refresh(),
                    Action::Create => manager.restore(),
                    Action::Start => manager.start(),
                    Action::Stop => manager.stop(),
                    Action::Delete => manager.delete(),
                    Action::Remove(approval) => manager.remove(approval),
                }
            }))
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Sandbox worker failed unexpectedly. Refresh to reconcile its resources."
                ))
            });
            if matches!(action, Action::Refresh)
                && let Err(error) = &result
            {
                manager.change(|s| {
                    s.database_error = Some(crate::logging::redact(&format!("{error:#}")));
                    s.docker_ready = false;
                });
            }
            if let Err(error) = &result {
                manager.logs.append("Lifecycle", format!("{error:#}"));
                tracing::error!(target:"app::sandbox",%error,"Sandbox operation failed");
            }
            let outcome = result
                .as_ref()
                .map(|_| ())
                .map_err(|error| anyhow::anyhow!("{error:#}"));
            manager.change(|s| {
                s.busy = false;
                s.error = result
                    .err()
                    .map(|e| crate::logging::redact(&format!("{e:#}")));
                s.progress = None;
                if s.error.is_none() {
                    s.stage = match action {
                        Action::Stop => "Stopped",
                        Action::Delete | Action::Remove(_) => "Removed",
                        _ => "Ready",
                    }
                    .into();
                }
            });
            outcome
        };
        if let Some(operations) = &self.operations {
            let logs = self.logs.clone();
            if let Err(error) = operations.spawn_blocking(
                self.scope.clone(),
                "Sandbox operation",
                self.cancel.clone(),
                move |job| {
                    job.running();
                    logs.set_operation(Some(job.id.clone()));
                    let result = work();
                    logs.set_operation(None);
                    result
                },
            ) {
                self.change(|state| {
                    state.busy = false;
                    state.error = Some(error.to_string());
                });
                return Err(error);
            }
        } else {
            thread::spawn(work);
        }
        Ok(())
    }
    fn run(
        &self,
        args: &[String],
        input: Option<Box<dyn Read + Send>>,
        process: &str,
        timeout: Duration,
    ) -> Result<String> {
        self.docker()?
            .run(args, input, &self.cancel, timeout, |line| {
                self.logs.append(process, line)
            })
            .map_err(|error| {
                let message = format!("{error:#}")
                    .replace(&self.store.password, "[redacted]")
                    .replace(&self.store.root_password, "[redacted]");
                anyhow::anyhow!(message)
            })
    }
    fn compose(&self, instance: &Instance, args: &[&str]) -> Result<String> {
        self.compose_command(
            instance,
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    }
    fn compose_command(&self, instance: &Instance, args: &[String]) -> Result<String> {
        self.store.validate(instance)?;
        self.verify_database_compose(instance)?;
        let mut command = strings(&[
            "compose",
            "--env-file",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
            "--project-name",
            &instance.project,
            "--file",
        ]);
        command.push(self.store.compose(instance)?.display().to_string());
        command.extend_from_slice(args);
        let environment = Default::default();
        self.docker()?
            .run_with_env(&command, None, &self.cancel, LONG, &environment, |line| {
                self.logs.append("Compose", line)
            })
            .map_err(|error| anyhow::anyhow!("{}", crate::logging::redact(&format!("{error:#}"))))
    }
    fn owned_containers(&self) -> Result<Vec<String>> {
        self.classify_resources()?;
        let saved = self.store.load()?;
        let mut ids = vec![];
        for instance in saved
            .active
            .iter()
            .chain(saved.pending.iter())
            .chain(saved.retired.iter())
        {
            if let Some(resources) = saved.managed.get(&instance.id) {
                ids.extend(resources.containers.values().cloned());
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }
    fn stop_all(&self) -> Result<()> {
        self.stop_followers();
        let ids = self.owned_containers()?;
        if !ids.is_empty() {
            let mut args = strings(&["stop", "--timeout", "15"]);
            args.extend(ids);
            self.docker()?.output(&args, Duration::from_secs(45))?;
        }
        self.change(|s| {
            s.running = [false; 2];
        });
        Ok(())
    }
    fn refresh(&self) -> Result<()> {
        self.stage("Checking Docker…");
        self.docker()?.check()?;
        // Opening the monitor never stops running databases or cleans legacy resources.
        self.classify_resources()?;
        let saved = self.store.load()?;
        self.reconciled.store(true, Ordering::Release);
        self.change(|s| {
            s.docker_ready = true;
            s.active = saved.active.clone();
        });
        self.inspect_active()?;
        Ok(())
    }
    fn inspect_active(&self) -> Result<()> {
        if let Some(instance) = self.snapshot().active {
            let existing = self.docker()?.output(
                &strings(&[
                    "ps",
                    "-a",
                    "--filter",
                    &format!("label={OWNER_LABEL}={}", self.store.owner),
                    "--filter",
                    &format!("label={INSTANCE_LABEL}={}", instance.id),
                    "--format",
                    "{{.Names}}",
                ]),
                SHORT,
            )?;
            let mut running = [false; 2];
            for (index, service) in ["mysql", "clickhouse"].into_iter().enumerate() {
                if !existing
                    .lines()
                    .any(|name| name == self.store.container(&instance, service))
                {
                    continue;
                }
                let output = self.docker()?.output(
                    &strings(&[
                        "inspect",
                        "--format",
                        "{{.State.Running}}",
                        &self.store.container(&instance, service),
                    ]),
                    SHORT,
                )?;
                running[index] = output.trim() == "true";
            }
            self.change(|s| s.running = running);
            if running.iter().any(|running| *running) {
                self.follow(&instance);
            } else {
                self.stop_followers();
            }
        }
        if let Some(instance) = self.snapshot().active {
            let result = (|| -> Result<[Vec<String>; 2]> {
                self.remember_endpoint(&instance)?;
                Ok([self.sql(&instance,true,"SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('mysql','sys','performance_schema','information_schema')")?.lines().map(str::to_string).collect(),
                self.sql(&instance,false,"SELECT name FROM system.databases WHERE name NOT IN ('system','INFORMATION_SCHEMA','information_schema')")?.lines().map(str::to_string).collect()])
            })();
            self.change(|state| match result {
                Ok(names) => {
                    state.database_names = names;
                    state.database_error = None;
                    state.database_checked = chrono::Utc::now().to_rfc3339();
                }
                Err(error) => state.database_error = Some(format!("{error:#}")),
            });
        }
        Ok(())
    }
    fn pull(&self) -> Result<()> {
        for (label, image) in [
            ("Percona 8.4.11-11", MYSQL_IMAGE),
            ("ClickHouse 26.8.19.9", CH_IMAGE),
            ("XtraBackup 8.4", XB_IMAGE),
        ] {
            self.stage(&format!("Preparing image: {label}…"));
            if self
                .docker
                .output(&strings(&["image", "inspect", image]), SHORT)
                .is_err()
            {
                self.run(&strings(&["pull", image]), None, "Images", LONG)?;
            }
        }
        Ok(())
    }
    fn restore(&self) -> Result<()> {
        self.stage("Checking local backups…");
        let lease = self.store.cache()?.lease()?;
        self.stage("Waiting for a restore slot…");
        let _permit = self.limit.acquire(&self.cancel)?;
        self.docker()?.check()?;
        self.pull()?;
        let mut saved = self.store.load()?;
        if let Some(pending) = saved.pending.clone() {
            self.remove_instance(&pending)?;
            saved.pending = None;
            self.store.save(&saved)?;
        }
        ensure!(
            saved.pending.is_none(),
            "An interrupted restore needs reconciliation. Refresh first."
        );
        let id = crate::docker::nonce()?;
        let project = format!("sp-{}-{}", &self.store.owner[..12], &id[..12]);
        let mut instance = Instance {
            id,
            project,
            ports: [0; 3],
            dynamic_ports: true,
            backups: std::array::from_fn(|i| lease.pair.records[i].key.clone()),
            backup_set: Some(lease.pair.generation.clone()),
            created: chrono::Utc::now().to_rfc3339(),
            tables: [0; 2],
        };
        saved.pending = Some(instance.clone());
        self.store.save(&saved)?;
        let restored = (|| -> Result<()> {
            self.write_config(&instance, Some(&lease.directory.join(FILES[0])))?;
            self.stage("Creating isolated database volumes…");
            self.compose(
                &instance,
                &["create", "--pull", "never", "mysql", "clickhouse"],
            )?;
            self.ensure_space(&instance, lease.pair.records.iter().map(|r| r.size).sum())?;
            let uid = self.run(&self.probe_args(&instance, "-u"), None, "Preflight", SHORT)?;
            let gid = self.run(&self.probe_args(&instance, "-g"), None, "Preflight", SHORT)?;
            let uid = uid
                .trim()
                .parse::<u32>()
                .context("Could not determine MySQL UID")?;
            let gid = gid
                .trim()
                .parse::<u32>()
                .context("Could not determine MySQL GID")?;
            self.stage("Extracting MySQL backup…");
            let input = File::open(lease.directory.join(FILES[1]))?;
            let reader = zstd::stream::read::Decoder::new(input)?;
            let cancel = &self.cancel;
            self.extracted_bytes.store(0, Ordering::Release);
            let stage = self.extracted_bytes.clone();
            let read = CountedReader {
                inner: reader,
                cancel: self.cancel.clone(),
                bytes: stage.clone(),
                reported: Instant::now(),
                log: self.logs.clone(),
            };
            let args = self.helper_args(
                &instance,
                "extract",
                "test -z \"$(ls -A /var/lib/mysql)\"; exec xbstream -x -C /var/lib/mysql",
            );
            self.run(&args, Some(Box::new(read)), "MySQL restore", LONG)?;
            ensure!(!cancel.load(Ordering::Acquire), "Restore cancelled");
            self.stage("Preparing MySQL backup (apply redo)…");
            let script = format!(
                "test -s /var/lib/mysql/ibdata1; test -s /var/lib/mysql/xtrabackup_info; test -s /var/lib/mysql/xtrabackup_checkpoints; grep -Eq '^server_version[[:space:]]*=[[:space:]]*8\\.4\\.11(-11)?([[:space:]]|$)' /var/lib/mysql/xtrabackup_info; grep -Eq '^partial[[:space:]]*=[[:space:]]*N' /var/lib/mysql/xtrabackup_info; grep -Eq '^incremental[[:space:]]*=[[:space:]]*N' /var/lib/mysql/xtrabackup_info; xtrabackup --prepare --use-memory=1G --target-dir=/var/lib/mysql; grep -Eq '^backup_type[[:space:]]*=[[:space:]]*full-prepared' /var/lib/mysql/xtrabackup_checkpoints; chown -R {uid}:{gid} /var/lib/mysql"
            );
            self.run(
                &self.helper_args(&instance, "prepare", &script),
                None,
                "MySQL prepare",
                LONG,
            )?;
            self.stage("Starting restored databases…");
            self.compose(
                &instance,
                &[
                    "up",
                    "-d",
                    "--no-build",
                    "--pull",
                    "never",
                    "mysql",
                    "clickhouse",
                ],
            )?;
            self.follow(&instance);
            self.wait_ready(&instance)?;
            self.stage("Restoring ClickHouse databases…");
            self.sql(&instance,false,"RESTORE ALL EXCEPT DATABASE system, INFORMATION_SCHEMA, information_schema FROM Disk('backups', 'clickhouse.tar.zst')")?;
            self.stage("Checking restored databases and table reads…");
            instance.tables = self.validate_tables(&instance)?;
            self.stage("Detaching the backup archive…");
            self.write_config(&instance, None)?;
            self.compose(
                &instance,
                &[
                    "up",
                    "-d",
                    "--no-build",
                    "--pull",
                    "never",
                    "--force-recreate",
                    "clickhouse",
                ],
            )?;
            self.follow(&instance);
            self.wait_ready(&instance)?;
            self.capture_ports(&mut instance)?;
            if let Some(old) = &saved.active {
                self.adopt_endpoint(&mut instance, old)?;
            } else {
                self.remember_endpoint(&instance)?;
            }
            saved.endpoint = self.store.load()?.endpoint;
            saved.managed = self.store.load()?.managed;
            saved.pending = Some(instance.clone());
            self.store.save(&saved)?;
            ensure!(
                !self.cancel.load(Ordering::Acquire),
                "Restore cancelled before activation"
            );
            Ok(())
        })();
        if let Err(error) = restored {
            if let Some(old) = &saved.active {
                let cancelled = self.cancel.swap(false, Ordering::AcqRel);
                // Only confirmed DB IDs; never restart a legacy application.
                if let Ok(ids) = self.store.load().map(|s| {
                    s.managed
                        .get(&old.id)
                        .map(|r| r.containers.values().cloned().collect::<Vec<_>>())
                        .unwrap_or_default()
                }) {
                    let _ = self.remove_instance(&instance);
                    for id in ids {
                        if let Ok(docker) = self.docker() {
                            let _ = docker.output(&strings(&["start", &id]), SHORT);
                        }
                    }
                }
                self.cancel.store(cancelled, Ordering::Release);
            }
            // A cancelled CLI is not proof a restore container has stopped. Clean only verified helpers/DBs.
            let cancelled = self.cancel.swap(false, Ordering::AcqRel);
            if self.remove_instance(&instance).is_ok() {
                saved.pending = None;
                self.store.save(&saved)?;
            }
            self.cancel.store(cancelled, Ordering::Release);
            return Err(error);
        }
        // SQLite publishes both database identities together. Retain old resources if
        // the write fails or its result is ambiguous.
        if let Some(old) = saved.active.replace(instance.clone()) {
            saved.retired.push(old);
        }
        saved.pending = None;
        self.store.save(&saved)?;
        self.change(|s| {
            s.active = Some(instance.clone());
            s.running = [true; 2];
        });
        self.stage("Removing the previous sandbox generation…");
        saved
            .retired
            .retain(|old| self.remove_instance(old).is_err());
        self.store.save(&saved)?;
        Ok(())
    }
    fn capture_ports(&self, instance: &mut Instance) -> Result<()> {
        if !instance.dynamic_ports {
            return Ok(());
        }
        for (index, service, port) in [
            (0, "mysql", "3306/tcp"),
            (1, "clickhouse", "8123/tcp"),
            (2, "clickhouse", "9000/tcp"),
        ] {
            let output = self.docker()?.output(
                &strings(&[
                    "inspect",
                    "--format",
                    "{{json .NetworkSettings.Ports}}",
                    &self.store.container(instance, service),
                ]),
                SHORT,
            )?;
            let ports: Value = serde_json::from_str(&output)?;
            let assigned = ports[port]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|binding| binding["HostPort"].as_str()?.parse::<u16>().ok())
                .find(|port| *port > 0)
                .context("Docker did not publish a database port")?;
            instance.ports[index] = assigned;
        }
        instance.dynamic_ports = false;
        Ok(())
    }
    fn probe_args(&self, instance: &Instance, flag: &str) -> Vec<String> {
        strings(&[
            "run",
            "--rm",
            "--network",
            "none",
            "--label",
            &format!("{OWNER_LABEL}={}", self.store.owner),
            "--label",
            &format!("{INSTANCE_LABEL}={}", instance.id),
            "--label",
            &format!("{SESSION_LABEL}={}", self.session),
            "--entrypoint",
            "id",
            MYSQL_IMAGE,
            flag,
            "mysql",
        ])
    }
    fn helper_args(&self, instance: &Instance, suffix: &str, script: &str) -> Vec<String> {
        strings(&[
            "run",
            "--rm",
            "-i",
            "--name",
            &self.store.container(instance, suffix),
            "--label",
            &format!("{OWNER_LABEL}={}", self.store.owner),
            "--label",
            &format!("{INSTANCE_LABEL}={}", instance.id),
            "--label",
            &format!("{SESSION_LABEL}={}", self.session),
            "--label",
            "ru.mentormarketplace.sandbox-prepare.role=restore_helper",
            "--network",
            "none",
            "--user",
            "0:0",
            "--memory",
            "2g",
            "--mount",
            &format!(
                "type=volume,source={},target=/var/lib/mysql",
                self.store.volume(instance, 0)
            ),
            "--entrypoint",
            "/bin/bash",
            XB_IMAGE,
            "-euo",
            "pipefail",
            "-c",
            script,
        ])
    }
    fn ensure_space(&self, instance: &Instance, compressed: u64) -> Result<()> {
        self.stage("Checking free space in Docker storage…");
        let output = self.run(
            &self.helper_args(instance, "space", "df -Pk /var/lib/mysql | tail -1"),
            None,
            "Preflight",
            SHORT,
        )?;
        let available = output
            .split_whitespace()
            .nth(3)
            .context("Could not read Docker free space")?
            .parse::<u64>()?
            * 1024;
        self.logs.append(
            "Preflight",
            format!(
                "Docker free space: {}. Expanded backup size is not known before extraction.",
                crate::backups::format_size(available)
            ),
        );
        ensure!(
            available > compressed.saturating_add(2 * 1024 * 1024 * 1024),
            "Insufficient Docker disk space even for compressed backups and reserve. Expanded data needs additional space."
        );
        Ok(())
    }
    fn sql(&self, instance: &Instance, mysql: bool, sql: &str) -> Result<String> {
        let service = if mysql { "mysql" } else { "clickhouse" };
        let mut args = strings(&["exec", "-i", &self.store.container(instance, service)]);
        if mysql {
            args.extend(strings(&[
                "mysql",
                "--defaults-extra-file=/tmp/sandbox-client.cnf",
                "--batch",
                "--skip-column-names",
            ]));
        } else {
            args.extend(strings(&[
                "clickhouse-client",
                "--config-file=/tmp/sandbox-client.xml",
                "--multiquery",
            ]));
        }
        self.run(
            &args,
            Some(Box::new(std::io::Cursor::new(sql.as_bytes().to_vec()))),
            if mysql {
                "MySQL checks"
            } else {
                "ClickHouse restore"
            },
            if sql.starts_with("RESTORE ") {
                LONG
            } else {
                SHORT
            },
        )
    }
    fn wait_ready(&self, instance: &Instance) -> Result<()> {
        let started = Instant::now();
        loop {
            ensure!(!self.cancel.load(Ordering::Acquire), "Operation cancelled");
            for service in ["mysql", "clickhouse"] {
                let status = self.docker()?.output(
                    &strings(&[
                        "inspect",
                        "--format",
                        "{{.State.Status}}",
                        &self.store.container(instance, service),
                    ]),
                    SHORT,
                )?;
                if matches!(status.trim(), "exited" | "dead") {
                    let _ = self.run(
                        &strings(&[
                            "logs",
                            "--tail",
                            "40",
                            &self.store.container(instance, service),
                        ]),
                        None,
                        service,
                        SHORT,
                    );
                    anyhow::bail!(
                        "{service} exited during startup. See Processes for the container log."
                    );
                }
            }
            let mysql = self.sql(instance, true, "SELECT 1;");
            let ch = self.sql(instance, false, "SELECT 1;");
            if mysql.is_ok() && ch.is_ok() {
                return Ok(());
            }
            ensure!(
                started.elapsed() < Duration::from_secs(180),
                "Databases did not become ready. See Processes for startup errors."
            );
            thread::sleep(Duration::from_secs(2));
        }
    }
    fn validate_tables(&self, instance: &Instance) -> Result<[u64; 2]> {
        let mysql=self.sql(instance,true,"SELECT COUNT(*) FROM information_schema.tables WHERE table_schema NOT IN ('mysql','sys','performance_schema','information_schema');")?.trim().parse()?;
        let ch=self.sql(instance,false,"SELECT count() FROM system.tables WHERE database NOT IN ('system','INFORMATION_SCHEMA','information_schema')")?.trim().parse()?;
        let mysql_reads=self.sql(instance,true,"SELECT CONCAT('SELECT 1 FROM `', REPLACE(table_schema,'`','``'), '`.`',REPLACE(table_name,'`','``'),'` LIMIT 1;') FROM information_schema.tables WHERE table_type='BASE TABLE' AND table_schema NOT IN ('mysql','sys','performance_schema','information_schema') ORDER BY table_schema,table_name LIMIT 20;")?;
        if !mysql_reads.trim().is_empty() {
            self.sql(instance, true, &mysql_reads)?;
        }
        // Sample stored ClickHouse tables without triggering external dictionaries/views.
        let ch_reads=self.sql(instance,false,"SELECT concat('SELECT 1 FROM `',replaceAll(database,'`','``'),'`.`',replaceAll(name,'`','``'),'` LIMIT 1;') FROM system.tables WHERE database NOT IN ('system','INFORMATION_SCHEMA','information_schema') AND (engine LIKE '%MergeTree' OR engine IN ('Log','TinyLog','StripeLog','Memory')) ORDER BY database,name LIMIT 20 FORMAT TSVRaw")?;
        if !ch_reads.trim().is_empty() {
            self.sql(instance, false, &ch_reads)?;
        }
        Ok([mysql, ch])
    }
    fn start(&self) -> Result<()> {
        let mut instance = self.snapshot().active.context("Create a sandbox first")?;
        self.stage("Starting databases…");
        self.classify_resources()?;
        let resources = self
            .store
            .load()?
            .managed
            .get(&instance.id)
            .cloned()
            .context("Database migration needs verification")?;
        if resources.containers.len() == 2 {
            self.remember_endpoint(&instance)?;
            for id in resources.containers.values() {
                self.docker()?.output(&strings(&["start", id]), SHORT)?;
            }
        } else {
            instance.dynamic_ports = false;
            ensure!(
                instance.ports.iter().all(|p| *p > 0),
                "Published database ports must be verified before recreation"
            );
            self.write_config(&instance, None)?;
            self.compose(
                &instance,
                &[
                    "up",
                    "-d",
                    "--no-build",
                    "--pull",
                    "never",
                    "mysql",
                    "clickhouse",
                ],
            )?;
        }
        self.follow(&instance);
        if let Err(error) = self.wait_ready(&instance) {
            let _ = self.stop_all();
            return Err(error);
        }
        self.capture_ports(&mut instance)?;
        let mut saved = self.store.load()?;
        ensure!(
            saved
                .active
                .as_ref()
                .is_some_and(|active| active.id == instance.id),
            "Active sandbox generation changed"
        );
        saved.active = Some(instance.clone());
        self.store.save(&saved)?;
        self.change(|s| s.active = Some(instance.clone()));
        self.change(|s| s.running = [true; 2]);
        Ok(())
    }
    fn stop(&self) -> Result<()> {
        self.stage("Stopping databases…");
        self.stop_all()
    }
    fn delete(&self) -> Result<()> {
        self.stage("Removing sandbox databases…");
        self.stop_followers();
        let mut saved = self.store.load()?;
        for instance in saved
            .active
            .iter()
            .chain(saved.pending.iter())
            .chain(saved.retired.iter())
        {
            self.remove_instance(instance)?;
        }
        // A stable network can belong to an already retired generation. Use its registry proof,
        // and remove it only after all DB containers are gone and no external consumer remains.
        let mut networks = self.inventory("network")?;
        for (generation, resources) in &saved.managed {
            for network in &resources.networks {
                if !networks.contains(network) {
                    continue;
                }
                let value = self.inspect("network", network)?;
                if value["Labels"][OWNER_LABEL] == self.store.owner
                    && value["Labels"][INSTANCE_LABEL] == *generation
                    && value["Containers"]
                        .as_object()
                        .is_some_and(|c| c.is_empty())
                {
                    self.docker()?
                        .output(&strings(&["network", "rm", network]), SHORT)?;
                    networks.retain(|n| n != network);
                }
            }
        }
        saved = Default::default();
        self.store.save(&saved)?;
        self.change(|s| {
            s.active = None;
            s.running = [false; 2];
        });
        Ok(())
    }
    pub fn review_removal(
        &self,
        cancel: &AtomicBool,
    ) -> Result<sandbox_projects::removal::RemovalReview> {
        let (catalog, id, project) = self
            .store
            .scope
            .as_ref()
            .context("Only a project sandbox can be removed")?;
        let mut review = sandbox_projects::git::Git::default().review_removal(
            catalog,
            &catalog.project(project)?,
            &catalog.sandbox(id)?,
            cancel,
        )?;
        if review.can_delete
            && let Some(directory) = &review.directory
            && let Err(error) = self.worktree_unused(directory)
        {
            review.can_delete = false;
            review.warning = Some(format!("{error:#}"));
        }
        use sha2::{Digest, Sha256};
        let mut identity = Sha256::new();
        identity.update(review.identity);
        let mut saved = self.store.load()?;
        saved.managed.clear();
        identity.update(serde_json::to_vec(&saved)?);
        review.identity = identity.finalize().into();
        Ok(review)
    }
    fn remove(&self, approval: RemovalApproval) -> Result<()> {
        // All known ownership/lock/dirty-state failures must happen before destroying any DB data.
        let review = self.review_removal(&self.cancel)?;
        ensure!(
            review.identity == approval.identity,
            "Sandbox changed after confirmation. Review removal again; database data has not been deleted."
        );
        if approval.worktree == WorktreeRemoval::Delete {
            ensure!(
                review.can_delete,
                "{}",
                review
                    .warning
                    .as_deref()
                    .unwrap_or("Worktree cannot be deleted")
            );
            ensure!(
                review.worktree == approval.fingerprint,
                "Worktree changed after confirmation. Review removal again; database data has not been deleted."
            );
        }
        self.stop_all()?;
        if approval.worktree == WorktreeRemoval::Delete {
            let (catalog, id, project) =
                self.store.scope.as_ref().context("Sandbox is not scoped")?;
            self.worktree_unused(&review.directory.clone().context("Worktree missing")?)?;
            self.stage("Removing confirmed worktree…");
            sandbox_projects::git::Git::default().remove_reviewed_worktree(
                catalog,
                &catalog.project(project)?,
                &catalog.sandbox(id)?,
                approval.fingerprint,
                &self.cancel,
            )?;
        }
        self.stage("Removing confirmed sandbox data…");
        self.delete().with_context(|| if approval.worktree==WorktreeRemoval::Delete { "Worktree was removed, but sandbox data cleanup failed. Retry removal with Keep worktree." } else { "Sandbox cleanup failed; the working directory was kept." })?;
        if let Some((catalog, id, _)) = &self.store.scope {
            catalog.remove_sandbox(id)?;
        }
        Ok(())
    }
    fn remove_instance(&self, instance: &Instance) -> Result<()> {
        self.remove_database_resources(instance)
    }
    fn stop_followers(&self) {
        *self.followed.lock().unwrap() = None;
        let followers: Vec<_> = self.followers.lock().unwrap().drain(..).collect();
        for (cancel, _) in &followers {
            cancel.store(true, Ordering::Release);
        }
        for (_, task) in followers {
            let _ = task.join();
        }
    }
    fn follow(&self, instance: &Instance) {
        if self.followed.lock().unwrap().as_ref() == Some(&instance.id)
            && self
                .followers
                .lock()
                .unwrap()
                .iter()
                .any(|(_, worker)| !worker.is_finished())
        {
            return;
        }
        self.stop_followers();
        *self.followed.lock().unwrap() = Some(instance.id.clone());
        let services = vec![
            ("mysql".to_owned(), self.store.container(instance, "mysql")),
            (
                "clickhouse".to_owned(),
                self.store.container(instance, "clickhouse"),
            ),
        ];
        for (service, name) in services {
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            let Ok(docker) = self.docker() else {
                return;
            };
            let logs = self.logs.clone();
            let task = thread::spawn(move || {
                let _ = docker.run(
                    &strings(&["logs", "--follow", "--timestamps", "--tail", "200", &name]),
                    None,
                    &cancel,
                    LONG,
                    |line| logs.append(&service, line),
                );
            });
            self.followers.lock().unwrap().push((signal, task));
        }
    }
    pub fn begin_shutdown(self: &Arc<Self>) {
        if self.snapshot().shutting_down {
            return;
        }
        self.shutdown.store(true, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        self.change(|s| {
            s.shutting_down = true;
            s.stage = "Finishing operations before exit…".into();
        });
        let manager = self.clone();
        thread::spawn(move || {
            let result = manager.shutdown_blocking();
            manager.change(|s| {
                s.shutting_down = false;
                s.error = result
                    .err()
                    .map(|e| format!("Could not stop sandbox: {e:#}. Retry closing to try again."));
            });
        });
    }
    pub fn exit_ready(&self) -> bool {
        let state = self.snapshot();
        self.shutdown.load(Ordering::Acquire)
            && !state.shutting_down
            && !state.busy
            && state.error.is_none()
    }
    pub fn shutdown_blocking(&self) -> Result<()> {
        self.shutdown.store(true, Ordering::Release);
        self.cancel.store(true, Ordering::Release);
        let started = Instant::now();
        while self.snapshot().busy && started.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(100));
        }
        ensure!(
            !self.snapshot().busy,
            "Background restore is still stopping"
        );
        self.stop_followers(); // DBs remain running; only subscriptions belong to the GUI.
        self.logs.flush();
        self.disarm_watchdog();
        Ok(())
    }
    fn arm_watchdog(&self) -> Result<()> {
        *self.watchdog.lock().unwrap() = Some(Watchdog::arm(
            &self.store.owner,
            &self.docker()?,
            &self.session,
        )?);
        Ok(())
    }
    fn disarm_watchdog(&self) {
        if let Some(watchdog) = self.watchdog.lock().unwrap().take() {
            watchdog.disarm();
        }
    }
    fn write_config(&self, instance: &Instance, archive: Option<&std::path::Path>) -> Result<()> {
        let directory = self.store.directory(instance)?;
        fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        service_file(
            &directory,
            "bootstrap.sql",
            &format!(
                "CREATE USER IF NOT EXISTS 'sandbox'@'%' IDENTIFIED BY '{}';\nALTER USER 'sandbox'@'%' IDENTIFIED BY '{}';\nGRANT ALL PRIVILEGES ON *.* TO 'sandbox'@'%';\nALTER USER IF EXISTS 'root'@'localhost' IDENTIFIED BY '{}';\n",
                self.store.password, self.store.password, self.store.root_password
            ),
        )?;
        service_file(
            &directory,
            "mysql-client.cnf",
            &format!(
                "[client]\nuser=sandbox\npassword={}\nprotocol=TCP\nhost=127.0.0.1\n",
                self.store.password
            ),
        )?;
        service_file(
            &directory,
            "mysql-entry.sh",
            "set -eu\ninstall -m 600 -o mysql -g mysql /run/sandbox/bootstrap.sql /tmp/sandbox-bootstrap.sql\ninstall -m 600 -o mysql -g mysql /run/sandbox/mysql-client.cnf /tmp/sandbox-client.cnf\nexec /docker-entrypoint.sh --user=mysql --init-file=/tmp/sandbox-bootstrap.sql --event-scheduler=OFF --skip-replica-start --bind-address=0.0.0.0\n",
        )?;
        use sha2::{Digest, Sha256};
        let hash = format!("{:x}", Sha256::digest(self.store.password.as_bytes()));
        service_file(
            &directory,
            "ch-users.xml",
            &format!(
                "<clickhouse><users><default><networks replace=\"replace\"><ip>127.0.0.1</ip><ip>::1</ip></networks></default><sandbox><password_sha256_hex>{hash}</password_sha256_hex><networks><ip>::/0</ip></networks><profile>default</profile><quota>default</quota><access_management>1</access_management></sandbox></users></clickhouse>"
            ),
        )?;
        service_file(
            &directory,
            "ch-client.xml",
            &format!(
                "<config><user>sandbox</user><password>{}</password><host>127.0.0.1</host></config>",
                self.store.password
            ),
        )?;
        service_file(
            &directory,
            "ch-config.xml",
            "<clickhouse><listen_host>0.0.0.0</listen_host><logger><level>information</level><console>true</console><log remove=\"remove\"/><errorlog remove=\"remove\"/></logger><storage_configuration><disks><backups><type>local</type><path>/backups/</path></backups></disks></storage_configuration><backups><allowed_disk>backups</allowed_disk><allowed_path>/backups/</allowed_path></backups></clickhouse>",
        )?;
        service_file(
            &directory,
            "ch-entry.sh",
            "set -eu\nmkdir -p /backups\nchown clickhouse:clickhouse /backups\ninstall -m 644 /run/sandbox/ch-config.xml /etc/clickhouse-server/config.d/sandbox.xml\ninstall -m 644 /run/sandbox/ch-users.xml /etc/clickhouse-server/users.d/sandbox.xml\ninstall -m 600 -o clickhouse -g clickhouse /run/sandbox/ch-client.xml /tmp/sandbox-client.xml\nexec /entrypoint.sh\n",
        )?;
        let base = compose_definition(&self.store, instance, archive, &self.session)?;
        let compose = base;

        service_file(
            &directory,
            "compose.json",
            &serde_json::to_string_pretty(&compose)?,
        )?;
        Ok(())
    }
}
#[cfg(test)]
fn free_port(preferred: u16) -> Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", preferred))
        .or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0)))?
        .local_addr()?
        .port())
}
fn compose_definition(
    store: &Store,
    instance: &Instance,
    archive: Option<&std::path::Path>,
    session: &str,
) -> Result<Value> {
    let directory = store
        .directory(instance)?
        .display()
        .to_string()
        .replace('$', "$$");
    let mut labels = json!({OWNER_LABEL:store.owner,INSTANCE_LABEL:instance.id,SESSION_LABEL:session,"ru.mentormarketplace.sandbox-prepare.role":"managed_database"});
    if let Some((_, sandbox, project)) = &store.scope {
        labels["ru.mentormarketplace.sandbox-prepare.sandbox"] = json!(sandbox.as_str());
        labels["ru.mentormarketplace.sandbox-prepare.project"] = json!(project.as_str());
    }
    let bind = json!({"type":"bind","source":directory,"target":"/run/sandbox","read_only":true});
    let mut ch_mounts = vec![
        bind.clone(),
        json!({"type":"volume","source":"clickhouse-data","target":"/var/lib/clickhouse"}),
    ];
    if let Some(path) = archive {
        ch_mounts.push(json!({"type":"bind","source":path.display().to_string().replace('$',"$$"),"target":"/backups/clickhouse.tar.zst","read_only":true}));
    }
    let ports = if instance.dynamic_ports {
        [0; 3]
    } else {
        instance.ports
    };
    let mut document = json!({"name":instance.project,"services":{
        "mysql":{"image":MYSQL_IMAGE,"container_name":store.container(instance,"mysql"),"user":"0:0","entrypoint":["/bin/bash","/run/sandbox/mysql-entry.sh"],"restart":"no","labels":labels,"mem_limit":"2g","stop_grace_period":"20s","ports":[format!("127.0.0.1:{}:3306",ports[0])],"volumes":[bind,{"type":"volume","source":"mysql-data","target":"/var/lib/mysql"}],"logging":{"driver":"json-file","options":{"max-size":"10m","max-file":"3"}}},
        "clickhouse":{"image":CH_IMAGE,"container_name":store.container(instance,"clickhouse"),"user":"0:0","entrypoint":["/bin/bash","/run/sandbox/ch-entry.sh"],"restart":"no","labels":labels,"mem_limit":"3g","stop_grace_period":"20s","ports":[format!("127.0.0.1:{}:8123",ports[1]),format!("127.0.0.1:{}:9000",ports[2])],"volumes":ch_mounts,"logging":{"driver":"json-file","options":{"max-size":"10m","max-file":"3"}}}
    },"volumes":{"mysql-data":{"name":store.volume(instance,0),"labels":labels},"clickhouse-data":{"name":store.volume(instance,1),"labels":labels}},"networks":{"default":{"labels":labels}}});
    if !instance.dynamic_ports
        && let Some(endpoint) = store.load()?.endpoint
    {
        document["networks"]["default"] = json!({"external":true,"name":endpoint.network});
        document["services"]["mysql"]["ports"] = json!([{"target":3306,"published":endpoint.ports[0].to_string(),"host_ip":endpoint.hosts[0],"protocol":"tcp"}]);
        document["services"]["clickhouse"]["ports"] = json!([{"target":8123,"published":endpoint.ports[1].to_string(),"host_ip":endpoint.hosts[1],"protocol":"tcp"},{"target":9000,"published":endpoint.ports[2].to_string(),"host_ip":endpoint.hosts[2],"protocol":"tcp"}]);
        for (i, role) in ["mysql", "clickhouse"].iter().enumerate() {
            document["services"][*role]["networks"] =
                json!({"default":{"aliases":[endpoint.aliases[i]]}});
        }
    }
    Ok(document)
}
struct CountedReader<R> {
    inner: R,
    cancel: Arc<AtomicBool>,
    bytes: Arc<AtomicU64>,
    reported: Instant,
    log: Arc<ProcessLog>,
}
impl<R: Read> Read for CountedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(std::io::Error::other("Cancelled"));
        }
        let n = self.inner.read(buf)?;
        let bytes = self.bytes.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
        if self.reported.elapsed() > Duration::from_secs(1) {
            self.log.append(
                "MySQL restore",
                format!("Extracted {}", crate::backups::format_size(bytes)),
            );
            self.reported = Instant::now();
        }
        Ok(n)
    }
}

/// Runs before GPUI/logging initialization in a minimal child process. EOF is the
/// ownership signal, so PID reuse cannot accidentally keep a crashed session alive.
pub fn watchdog_mode() -> bool {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_none_or(|arg| arg != "--sandbox-watchdog") {
        return false;
    }
    if args.len() != 5 {
        return true;
    }
    let owner = args[2].to_string_lossy();
    if !crate::sandbox_store::valid_id(&owner) {
        return true;
    }
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    if input == "clean" {
        return true;
    }
    let session = args[4].to_string_lossy();
    if !crate::sandbox_store::valid_id(&session) {
        return true;
    }
    // New watchdogs never stop active databases or external applications.
    true
}

#[cfg(test)]
mod tests;
