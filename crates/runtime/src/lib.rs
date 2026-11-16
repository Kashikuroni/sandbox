//! Installation-scoped services. Windows only hold handles to this owner.
use anyhow::{Context, Result};
use sandbox_backups::service::Service as Backups;
use sandbox_core::operations::Operations;
use sandbox_platform::{
    catalog::Catalog,
    database::database_path,
    docker::{self},
};
use sandbox_sandboxes::sandbox::Manager;
use sandbox_settings::settings::Settings;
use std::{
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
    controller: Arc<Manager>,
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
        // Only one controller may manage this installation's databases.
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
        let operations = Operations::new(handle);
        // Opening a backup service only registers secrets; it does not reread archives.
        let backups = Backups::new(catalog.clone(), operations.clone())?;
        let controller = Manager::open(
            catalog.clone(),
            operations.clone(),
            session.clone(),
            Arc::new(Default::default()),
        )?;
        let runtime = Arc::new(Self {
            catalog,
            operations,
            backups,
            controller,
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
        runtime.controller.logs.configure(limit, policy);
        runtime.configure(settings);
        if refresh {
            runtime.refresh_sandboxes()?;
        }
        Ok(runtime)
    }
    pub fn backups(&self) -> Arc<Backups> {
        self.backups.clone()
    }
    pub fn manager(&self) -> Arc<Manager> {
        self.controller.clone()
    }
    pub fn session(&self) -> &str {
        &self.session
    }
    pub fn process_memory(&self) -> Arc<sandbox_telemetry::process_log::Memory> {
        self.process_memory.clone()
    }
    fn refresh_sandboxes(self: &Arc<Self>) -> Result<()> {
        let weak = Arc::downgrade(self);
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        self.operations
            .spawn_blocking("Refresh database state", cancel, move |_| {
                while !signal.load(Ordering::Acquire) {
                    if let Some(runtime) = weak.upgrade() {
                        runtime
                            .controller
                            .launch(sandbox_sandboxes::sandbox::Action::Refresh);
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
        self.controller
            .logs
            .configure(settings.current_log_limit, settings.logging);
    }
    pub fn database_operation_running(&self) -> bool {
        let state = self.controller.snapshot();
        state.busy && state.lifecycle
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
        self.controller.shutdown_blocking()?;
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
        let manager = app.manager();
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
