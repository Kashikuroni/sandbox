//! Installation-scoped services. Windows only hold handles to this owner.
use anyhow::{Context, Result, ensure};
use sandbox_backups::service::Service as Backups;
use sandbox_core::{
    models::{ProjectId, SandboxId, Scope},
    operations::{Operations, RestoreLimit},
};
use sandbox_platform::{
    catalog::Catalog,
    database::database_path,
    docker::{self},
};
use sandbox_sandboxes::sandbox::Manager;
use sandbox_settings::settings::Settings;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

#[derive(Clone, Default)]
pub struct Shutdown {
    pub running: bool,
    pub finished: bool,
    pub error: Option<String>,
}
pub struct Runtime {
    pub catalog: Catalog,
    pub operations: Arc<Operations>,
    pub limit: Arc<RestoreLimit>,
    controllers: Mutex<BTreeMap<SandboxId, Arc<Manager>>>,
    backups: Mutex<BTreeMap<ProjectId, Arc<Backups>>>,
    session: String,
    process_memory: Arc<sandbox_telemetry::process_log::Memory>,
    log_policy: Mutex<(usize, sandbox_core::LogSettings)>,
    stopping: AtomicBool,
    shutdown: Mutex<Shutdown>,
    exit_worker: Mutex<Option<thread::JoinHandle<()>>>,
    _lock: File,
    shutdown_gate: Mutex<()>,
}
pub mod launch;
impl Runtime {
    pub fn open(handle: tokio::runtime::Handle, settings: &Settings) -> Result<Arc<Self>> {
        // Native previews use disposable data and no helper sharing the app bundle identity.
        let preview = cfg!(debug_assertions)
            && std::env::var_os("SANDBOX_PREPARE_TEST_DATA_DIR").is_some()
            && std::env::var_os("SANDBOX_PREPARE_UI_PREVIEW").is_some();
        Self::at(database_path()?, handle, settings, !preview)
    }
    pub fn at(
        database: PathBuf,
        handle: tokio::runtime::Handle,
        settings: &Settings,
        refresh: bool,
    ) -> Result<Arc<Self>> {
        let root = database.parent().context("Invalid application directory")?;
        fs::create_dir_all(root.join("sandboxes"))?;
        // Same installation lock as the previous single-sandbox release.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("sandboxes/.lock"))?;
        lock.try_lock()
            .context("Another Sandbox Prepare instance is managing these resources")?;
        let catalog = Catalog::open(database)?;
        let session = docker::nonce()?;
        let runtime = Arc::new(Self {
            catalog,
            operations: Operations::new(handle),
            limit: RestoreLimit::new(settings.max_parallel_restores),
            controllers: Mutex::new(BTreeMap::new()),
            backups: Mutex::new(BTreeMap::new()),
            session,
            process_memory: Arc::new(Default::default()),
            log_policy: Mutex::new((settings.current_log_limit, settings.logging)),
            stopping: AtomicBool::new(false),
            shutdown: Mutex::new(Shutdown::default()),
            exit_worker: Mutex::new(None),
            _lock: lock,
            shutdown_gate: Mutex::new(()),
        });
        // Opening a backup service only registers secrets; it does not reread archives.
        for project in runtime.catalog.projects()? {
            runtime.backups(&project.id)?;
        }
        for sandbox in runtime.catalog.sandboxes()? {
            runtime.manager(&sandbox.id)?;
        }
        runtime.configure(settings);
        if refresh {
            runtime.refresh_sandboxes()?;
        }
        Ok(runtime)
    }
    fn refresh_sandboxes(self: &Arc<Self>) -> Result<()> {
        let weak = Arc::downgrade(self);
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        self.operations.spawn_blocking(
            Scope::default(),
            "Refresh database state",
            cancel,
            move |_| {
                while !signal.load(Ordering::Acquire) {
                    if let Some(runtime) = weak.upgrade() {
                        for manager in runtime.controllers.lock().unwrap().values() {
                            manager.launch(sandbox_sandboxes::sandbox::Action::Refresh);
                        }
                    }
                    for _ in 0..50 {
                        if signal.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
                Ok(())
            },
        )?;
        Ok(())
    }
    pub fn backups(&self, id: &ProjectId) -> Result<Arc<Backups>> {
        let mut services = self.backups.lock().unwrap();
        if let Some(service) = services.get(id) {
            return Ok(service.clone());
        }
        ensure!(!self.is_stopping(), "Application is shutting down");
        let service = Backups::new(self.catalog.clone(), id.clone(), self.operations.clone())?;
        services.insert(id.clone(), service.clone());
        Ok(service)
    }
    pub fn sandbox_status(&self, id: &SandboxId) -> Option<sandbox_sandboxes::sandbox::State> {
        self.controllers
            .lock()
            .unwrap()
            .get(id)
            .map(|manager| manager.snapshot())
    }
    pub fn manager(&self, id: &SandboxId) -> Result<Arc<Manager>> {
        let mut controllers = self.controllers.lock().unwrap();
        if let Some(manager) = controllers.get(id) {
            return Ok(manager.clone());
        }
        ensure!(!self.is_stopping(), "Application is shutting down");
        let manager = Manager::scoped(
            self.catalog.clone(),
            self.catalog.sandbox(id)?,
            self.operations.clone(),
            self.limit.clone(),
            self.session.clone(),
            self.process_memory.clone(),
        )?;
        let (limit, policy) = *self.log_policy.lock().unwrap();
        manager.logs.configure(limit, policy);
        controllers.insert(id.clone(), manager.clone());
        Ok(manager)
    }
    pub fn configure(&self, settings: &Settings) {
        self.limit.configure(settings.max_parallel_restores);
        *self.log_policy.lock().unwrap() = (settings.current_log_limit, settings.logging);
        for manager in self.controllers.lock().unwrap().values() {
            manager
                .logs
                .configure(settings.current_log_limit, settings.logging);
        }
    }
    pub fn database_operation_running(&self) -> bool {
        self.controllers.lock().unwrap().values().any(|m| {
            let s = m.snapshot();
            s.busy && s.lifecycle
        })
    }
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
    pub fn shutdown_status(&self) -> Shutdown {
        self.shutdown.lock().unwrap().clone()
    }
    pub fn exit_ready(&self) -> bool {
        self.shutdown.lock().unwrap().finished
    }
    pub fn begin_shutdown(self: &Arc<Self>) {
        let mut state = self.shutdown.lock().unwrap();
        if state.running || state.finished {
            return;
        }
        if let Some(previous) = self.exit_worker.lock().unwrap().take() {
            let _ = previous.join();
        }
        self.stopping.store(true, Ordering::Release);
        self.operations.stop();
        *state = Shutdown {
            running: true,
            ..Default::default()
        };
        let runtime = self.clone();
        let worker = thread::spawn(move || {
            let result = runtime.shutdown_blocking();
            *runtime.shutdown.lock().unwrap() = match result {
                Ok(()) => Shutdown {
                    finished: true,
                    ..Default::default()
                },
                Err(error) => Shutdown {
                    error: Some(format!(
                        "Could not finish background operations: {error:#}. Close again to retry."
                    )),
                    ..Default::default()
                },
            };
        });
        *self.exit_worker.lock().unwrap() = Some(worker);
    }
    pub fn shutdown_blocking(&self) -> Result<()> {
        let _gate = self.shutdown_gate.lock().unwrap();
        self.stopping.store(true, Ordering::Release);
        self.operations.stop();
        self.operations.handle().block_on(self.operations.join());
        let controllers: Vec<_> = self.controllers.lock().unwrap().values().cloned().collect();
        let results = thread::scope(|scope| {
            let workers: Vec<_> = controllers
                .iter()
                .map(|manager| scope.spawn(move || manager.shutdown_blocking()))
                .collect();
            workers
                .into_iter()
                .map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Shutdown worker panicked")))
                })
                .collect::<Vec<_>>()
        });
        let errors: Vec<_> = results
            .into_iter()
            .filter_map(Result::err)
            .map(|e| format!("{e:#}"))
            .collect();
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        sandbox_telemetry::logging::flush_if_initialized()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runtime_rejects_a_second_owner_and_shuts_down_without_docker_resources() -> Result<()> {
        let root = std::env::temp_dir().join(format!("sandbox-runtime-{}", docker::nonce()?));
        fs::create_dir_all(&root)?;
        let executor = tokio::runtime::Runtime::new()?;
        let app = Runtime::at(
            root.join("application.sqlite3"),
            executor.handle().clone(),
            &Settings::default(),
            false,
        )?;
        assert!(
            Runtime::at(
                root.join("application.sqlite3"),
                executor.handle().clone(),
                &Settings::default(),
                false
            )
            .is_err()
        );
        app.shutdown_blocking()?;
        assert!(
            app.operations
                .spawn(Default::default(), "late", |_| async { Ok(()) })
                .is_err()
        );
        drop(app);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

#[cfg(test)]
mod docker_tests {
    use super::*;
    use sandbox_platform::docker::Docker;
    use sandbox_sandboxes::{
        sandbox::MYSQL_IMAGE,
        sandbox_store::{Instance, Saved},
    };
    use std::time::{Duration, Instant};
    struct Cleanup {
        docker: Docker,
        names: Vec<String>,
        root: PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for name in &self.names {
                let _ = self.docker.output(
                    &docker::strings(&["rm", "-f", "-v", name]),
                    Duration::from_secs(30),
                );
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    #[test]
    #[ignore = "Requires Docker; starts only disposable sleeping containers, no database data"]
    fn global_shutdown_keeps_all_database_and_legacy_application_containers() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-runtime-docker-{}", docker::nonce()?));
        let executor = tokio::runtime::Runtime::new()?;
        let app = Runtime::at(
            root.join("application.sqlite3"),
            executor.handle().clone(),
            &Settings::default(),
            false,
        )?;
        let project = app.catalog.projects()?.remove(0);
        let docker = Docker::discover();
        let mut cleanup = Cleanup {
            docker: docker.clone(),
            names: vec![],
            root: root.clone(),
        };
        for index in 0..2 {
            let record = app
                .catalog
                .create_sandbox(project.id.clone(), format!("Fixture {index}"))?;
            let manager = app.manager(&record.id)?;
            let deadline = Instant::now() + Duration::from_secs(30);
            while manager.snapshot().busy {
                ensure!(Instant::now() < deadline, "Preflight timed out");
                thread::sleep(Duration::from_millis(50));
            }
            let id = docker::nonce()?;
            let instance = Instance {
                id: id.clone(),
                project: format!("sp-{}-{}", &app.catalog.owner[..12], &id[..12]),
                ports: [0; 3],
                dynamic_ports: false,
                backups: Default::default(),
                backup_set: None,
                created: String::new(),
                tables: [0; 2],
            };
            manager.store.save(&Saved {
                active: Some(instance.clone()),
                ..Default::default()
            })?;
            for service in ["mysql", "clickhouse", "app-api"] {
                let name = manager.store.container(&instance, service);
                cleanup.names.push(name.clone());
                docker.output(
                    &docker::strings(&[
                        "run",
                        "-d",
                        "--name",
                        &name,
                        "--network",
                        "none",
                        "--label",
                        &format!(
                            "ru.mentormarketplace.sandbox-prepare.owner={}",
                            app.catalog.owner
                        ),
                        "--label",
                        &format!("ru.mentormarketplace.sandbox-prepare.instance={id}"),
                        "--entrypoint",
                        "sleep",
                        MYSQL_IMAGE,
                        "120",
                    ]),
                    Duration::from_secs(30),
                )?;
            }
        }
        let foreign = format!("sp-foreign-{}", &docker::nonce()?[..12]);
        cleanup.names.push(foreign.clone());
        docker.output(
            &docker::strings(&[
                "run",
                "-d",
                "--name",
                &foreign,
                "--network",
                "none",
                "--label",
                &format!(
                    "ru.mentormarketplace.sandbox-prepare.owner={}",
                    app.catalog.owner
                ),
                "--label",
                "ru.mentormarketplace.sandbox-prepare.instance=unowned",
                "--entrypoint",
                "sleep",
                MYSQL_IMAGE,
                "120",
            ]),
            Duration::from_secs(30),
        )?;
        app.shutdown_blocking()?;
        for name in &cleanup.names {
            let running = docker.output(
                &docker::strings(&["inspect", "--format", "{{.State.Running}}", name]),
                Duration::from_secs(10),
            )?;
            assert_eq!(running.trim(), "true");
        }
        drop(app);
        drop(cleanup);
        Ok(())
    }
}
