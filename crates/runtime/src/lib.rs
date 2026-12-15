//! Installation-scoped services. Windows only hold handles to this owner.
use anyhow::{Context, Result, ensure};
use sandbox_backups::service::Service as Backups;
use sandbox_core::{Project, operations::Operations};
use sandbox_platform::{
    catalog::Catalog,
    database::database_path,
    docker::{self},
};
use sandbox_sandboxes::sandbox::{Action, Manager};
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
    backups: Arc<Backups>,
    /// One manager per project; each owns isolated instances, endpoints and state.
    controllers: Mutex<BTreeMap<String, Arc<Manager>>>,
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
            && std::env::var_os("SANDBOX_TEST_DATA_DIR").is_some()
            && std::env::var_os("SANDBOX_UI_PREVIEW").is_some();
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
        // Only one controller may manage this installation's databases.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("sandboxes/.lock"))?;
        lock.try_lock()
            .context("Another Sandbox instance is managing these resources")?;
        let catalog = Catalog::open(database)?;
        let session = docker::nonce()?;
        let operations = Operations::new(handle);
        // Opening a backup service only registers secrets; it does not reread archives.
        let backups = Backups::new(catalog.clone(), operations.clone())?;
        let mut controllers = BTreeMap::new();
        for project in catalog.projects()? {
            if let Some(storage) = &project.storage {
                sandbox_telemetry::logging::register_credentials(
                    &storage.access_key,
                    &storage.secret_key,
                );
            }
            // Earlier versions kept a project's archives in its folder itself.
            // Nothing may look for them until they are where the app expects.
            sandbox_backups::backup_cache::migrate_project_folder(&catalog.database, &project)
                .with_context(|| {
                    format!(
                        "Could not move the backups of project {} into its backups folder",
                        project.name
                    )
                })?;
            let manager = Manager::open(
                catalog.clone(),
                &project,
                operations.clone(),
                session.clone(),
                Arc::new(Default::default()),
            )?;
            controllers.insert(project.id, manager);
        }
        let runtime = Arc::new(Self {
            catalog,
            operations,
            backups,
            controllers: Mutex::new(controllers),
            session,
            process_memory: Arc::new(Default::default()),
            log_policy: Mutex::new((settings.current_log_limit, settings.logging)),
            stopping: AtomicBool::new(false),
            shutdown: Mutex::new(Shutdown::default()),
            exit_worker: Mutex::new(None),
            _lock: lock,
            shutdown_gate: Mutex::new(()),
        });
        let (limit, policy) = *runtime.log_policy.lock().unwrap();
        for manager in runtime.managers() {
            manager.logs.configure(limit, policy);
        }
        runtime.configure(settings);
        if refresh {
            runtime.refresh_sandboxes()?;
        }
        Ok(runtime)
    }
    pub fn backups(&self) -> Arc<Backups> {
        self.backups.clone()
    }
    /// The first project's manager, when any project exists.
    pub fn manager(&self) -> Option<Arc<Manager>> {
        self.controllers.lock().unwrap().values().next().cloned()
    }
    pub fn manager_for(&self, project: &str) -> Option<Arc<Manager>> {
        self.controllers.lock().unwrap().get(project).cloned()
    }
    pub fn managers(&self) -> Vec<Arc<Manager>> {
        self.controllers.lock().unwrap().values().cloned().collect()
    }
    pub fn session(&self) -> &str {
        &self.session
    }
    pub fn process_memory(&self) -> Arc<sandbox_telemetry::process_log::Memory> {
        self.process_memory.clone()
    }
    pub fn create_project(self: &Arc<Self>, project: &Project) -> Result<Arc<Manager>> {
        self.catalog.save_project(project)?;
        if let Some(storage) = &project.storage {
            sandbox_telemetry::logging::register_credentials(
                &storage.access_key,
                &storage.secret_key,
            );
        }
        ensure!(
            self.manager_for(&project.id).is_none(),
            "Project is already open"
        );
        let manager = Manager::open(
            self.catalog.clone(),
            project,
            self.operations.clone(),
            self.session.clone(),
            Arc::new(Default::default()),
        )?;
        self.controllers
            .lock()
            .unwrap()
            .insert(project.id.clone(), manager.clone());
        tracing::info!(target:"app::sandbox", project=%project.id, "Project created");
        Ok(manager)
    }
    /// Removes the project's Docker resources, cached pair and catalog rows.
    pub fn delete_project(self: &Arc<Self>, project: &Project) -> Result<()> {
        let manager = self.manager_for(&project.id).context("Unknown project")?;
        ensure!(
            !manager.snapshot().busy,
            "Wait for the project's current operation"
        );
        let runtime = self.clone();
        let id = project.id.clone();
        let cache = sandbox_backups::backup_cache::Cache::for_project(
            self.catalog.database.clone(),
            project,
        )?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.operations
            .spawn_blocking("Delete project", cancel, move |job| {
                job.running();
                manager.launch(Action::Delete);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
                while manager.snapshot().busy && std::time::Instant::now() < deadline {
                    thread::sleep(std::time::Duration::from_millis(100));
                }
                ensure!(!manager.snapshot().busy, "Project deletion timed out");
                if let Some(error) = manager.snapshot().error {
                    anyhow::bail!("Could not remove project databases: {error}");
                }
                cache.remove_pair(&id)?;
                runtime.catalog.delete_project(&id)?;
                runtime.controllers.lock().unwrap().remove(&id);
                tracing::info!(target:"app::sandbox", project=%id, "Project deleted");
                Ok(())
            })?;
        Ok(())
    }
    fn refresh_sandboxes(self: &Arc<Self>) -> Result<()> {
        let weak = Arc::downgrade(self);
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        self.operations
            .spawn_blocking("Refresh database state", cancel, move |_| {
                while !signal.load(Ordering::Acquire) {
                    if let Some(runtime) = weak.upgrade() {
                        for manager in runtime.managers() {
                            manager.launch(Action::Refresh);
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
            })?;
        Ok(())
    }
    pub fn configure(&self, settings: &Settings) {
        *self.log_policy.lock().unwrap() = (settings.current_log_limit, settings.logging);
        for manager in self.managers() {
            manager
                .logs
                .configure(settings.current_log_limit, settings.logging);
        }
    }
    pub fn database_operation_running(&self) -> bool {
        self.managers().iter().any(|manager| {
            let state = manager.snapshot();
            state.busy && state.lifecycle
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
        for manager in self.managers() {
            manager.shutdown_blocking()?;
        }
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
                false,
            )
            .is_err()
        );
        app.shutdown_blocking()?;
        assert!(app.operations.spawn("late", |_| async { Ok(()) }).is_err());
        drop(app);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// A project folder laid out as earlier versions left it: the published pair
    /// and a lock file in its root, with the manifest pointing there.
    fn earlier_project(catalog: &Catalog, root: &std::path::Path) -> Result<Project> {
        let folder = root.join("project");
        let generation = folder.join("pair-7-7-7");
        fs::create_dir_all(&generation)?;
        for name in sandbox_backups::backup_cache::FILES {
            fs::write(generation.join(name), "archive")?;
        }
        let record = r#"{"key":"ch/old","size":7,"modified":"2026-01-01T00:00:00Z","etag":null,"sha256":"digest"}"#;
        let manifest = format!(
            r#"{{"generation":"pair-7-7-7","origin":null,"records":[{record},{record}]}}"#
        );
        rusqlite::Connection::open(&catalog.database)?.execute(
            "INSERT INTO backup_pair (project_id, root, manifest) VALUES ('legacy', ?1, ?2)",
            rusqlite::params![folder.to_str().context("Expected a text path")?, manifest],
        )?;
        let project = Project {
            id: "legacy".into(),
            name: "Legacy".into(),
            backups_dir: Some(folder.clone()),
            ..Project::default_project()
        };
        catalog.save_project(&project)?;
        fs::write(folder.join(".update.lock"), "")?;
        Ok(project)
    }
    #[test]
    fn startup_moves_a_project_folders_backups_before_anything_reads_them() -> Result<()> {
        let root = std::env::temp_dir().join(format!("sandbox-runtime-{}", docker::nonce()?));
        let executor = tokio::runtime::Runtime::new()?;
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let project = earlier_project(&catalog, &root)?;
        let app = Runtime::at(
            root.join("application.sqlite3"),
            executor.handle().clone(),
            &Settings::default(),
            false,
        )?;
        let cache = app
            .manager_for(&project.id)
            .context("The project opened")?
            .store
            .cache()?;
        let folder = project.backups_dir.context("The project has a folder")?;
        assert_eq!(
            cache.directory("pair-7-7-7")?,
            folder.join("backups").join("pair-7-7-7")
        );
        assert_eq!(
            cache.load(&project.id)?.valid,
            [true; 2],
            "The pair is found where the app looks for it now"
        );
        assert!(!folder.join(".update.lock").exists());
        app.shutdown_blocking()?;
        drop(app);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn startup_reports_a_project_whose_backups_cannot_be_moved() -> Result<()> {
        let root = std::env::temp_dir().join(format!("sandbox-runtime-{}", docker::nonce()?));
        let executor = tokio::runtime::Runtime::new()?;
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let project = earlier_project(&catalog, &root)?;
        let folder = project.backups_dir.context("The project has a folder")?;
        fs::write(folder.join("backups"), "not a folder")?;
        let error = Runtime::at(
            root.join("application.sqlite3"),
            executor.handle().clone(),
            &Settings::default(),
            false,
        )
        .err()
        .context("A published pair is never left behind")?;
        let message = format!("{error:#}");
        assert!(
            message.contains("Could not move the backups of project Legacy"),
            "{message}"
        );
        assert!(
            message.contains("Could not create the backups folder"),
            "{message}"
        );
        assert!(
            folder.join("pair-7-7-7").join("clickhouse.tar.zst").is_file(),
            "The pair stays where it is"
        );
        drop(executor);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

#[cfg(test)]
mod docker_tests {
    use super::*;
    use anyhow::ensure;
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
        // Fresh installations start without projects; create the one under test.
        let manager = app
            .create_project(&sandbox_core::Project::default_project())
            .context("Project manager")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while manager.snapshot().busy {
            ensure!(Instant::now() < deadline, "Preflight timed out");
            thread::sleep(Duration::from_millis(50));
        }
        let docker = Docker::discover();
        let mut cleanup = Cleanup {
            docker: docker.clone(),
            names: vec![],
            root: root.clone(),
        };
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
                    &format!("ru.mentormarketplace.sandbox.owner={}", app.catalog.owner),
                    "--label",
                    &format!("ru.mentormarketplace.sandbox.instance={id}"),
                    "--entrypoint",
                    "sleep",
                    MYSQL_IMAGE,
                    "120",
                ]),
                Duration::from_secs(30),
            )?;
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
                &format!("ru.mentormarketplace.sandbox.owner={}", app.catalog.owner),
                "--label",
                "ru.mentormarketplace.sandbox.instance=unowned",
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
