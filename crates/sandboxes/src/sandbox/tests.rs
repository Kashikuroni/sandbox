use super::*;
use crate::backup_cache::Cache;
use crate::{archive_check, backup_cache::Record, sandbox_store::valid_id};
use sandbox_core::{DEFAULT_PROJECT_ID, operations::Operations};
use sandbox_platform::catalog::Catalog;
use std::process::Stdio;

fn fixture() -> Result<(Arc<Manager>, std::path::PathBuf)> {
    let root = std::env::temp_dir().join(format!("sandbox-db-test-{}", crate::docker::nonce()?));
    fs::create_dir_all(&root)?;
    // The executor outlives the manager; dropping it would strand registered operations.
    let executor = Box::leak(Box::new(tokio::runtime::Runtime::new()?));
    let catalog = Catalog::open(root.join("application.sqlite3"))?;
    let manager = Manager::open(
        catalog,
        &sandbox_core::Project::default_project(),
        Operations::new(executor.handle().clone()),
        crate::docker::nonce()?,
        Arc::new(Default::default()),
    )?;
    let started = Instant::now();
    while manager.snapshot().busy {
        ensure!(
            started.elapsed() < Duration::from_secs(60),
            "Preflight timed out"
        );
        thread::sleep(Duration::from_millis(100));
    }
    Ok((manager, root))
}
fn instance(manager: &Manager) -> Result<Instance> {
    let id = crate::docker::nonce()?;
    Ok(Instance {
        project: format!("sp-{}-{}", &manager.store.owner[..12], &id[..12]),
        id,
        ports: [free_port(0)?, free_port(0)?, free_port(0)?],
        dynamic_ports: false,
        backups: ["ch/test".into(), "mysql/test".into()],
        backup_set: None,
        created: chrono::Utc::now().to_rfc3339(),
        tables: [0; 2],
    })
}

#[test]
fn compose_is_pinned_separated_labelled_and_contains_no_credentials() -> Result<()> {
    let root = std::env::temp_dir().join(format!("sandbox-compose-{}", crate::docker::nonce()?));
    let store = Store::open(
        Catalog::open(root.join("application.sqlite3"))?,
        &sandbox_core::Project::default_project(),
    )?;
    let id = crate::docker::nonce()?;
    let instance = Instance {
        id: id.clone(),
        project: format!("sp-{}-{}", &store.owner[..12], &id[..12]),
        ports: [13306, 18123, 19000],
        dynamic_ports: false,
        backups: ["ch/x".into(), "mysql/x".into()],
        backup_set: None,
        created: String::new(),
        tables: [0; 2],
    };
    let compose = compose_definition(&store, &instance, None, &crate::docker::nonce()?)?;
    let encoded = serde_json::to_string(&compose)?;
    assert!(!encoded.contains(&store.password));
    assert!(!encoded.contains(&store.root_password));
    assert_eq!(compose["volumes"].as_object().unwrap().len(), 2);
    for service in ["mysql", "clickhouse"] {
        assert_eq!(compose["services"][service]["restart"], "no");
        assert_eq!(
            compose["services"][service]["labels"][OWNER_LABEL],
            store.owner
        );
        assert!(
            compose["services"][service]["image"]
                .as_str()
                .unwrap()
                .contains("@sha256:")
        );
        assert!(compose["services"][service].get("environment").is_none());
    }
    let mut malicious = instance.clone();
    malicious.project = "foreign-project".into();
    assert!(store.directory(&malicious).is_err());
    assert!(!valid_id("../../unsafe"));
    assert!(valid_id(&id));
    let endpoint = crate::sandbox_store::DatabaseEndpoint {
        ports: [13306, 18123, 19000],
        hosts: ["0.0.0.0".into(), "192.0.2.10".into(), "::1".into()],
        network: "stable-network".into(),
        aliases: ["db".into(), "analytics".into()],
    };
    let mut saved = store.load()?;
    saved.endpoint = Some(endpoint.clone());
    store.save(&saved)?;
    let document = compose_definition(&store, &instance, None, &crate::docker::nonce()?)?;
    assert_eq!(
        document["services"]["mysql"]["ports"][0]["host_ip"],
        "0.0.0.0"
    );
    assert_eq!(
        document["services"]["clickhouse"]["ports"][1]["host_ip"],
        "::1"
    );
    assert_eq!(
        document["services"]["clickhouse"]["ports"][0]["published"],
        "18123"
    );
    assert_eq!(document["networks"]["default"]["name"], "stable-network");
    let reopened = Store::open(
        Catalog::open(root.join("application.sqlite3"))?,
        &sandbox_core::Project::default_project(),
    )?;
    assert_eq!(reopened.password, store.password);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn compose_mounts_the_backup_volume_read_only_under_the_backups_disk() -> Result<()> {
    let root = std::env::temp_dir().join(format!("sandbox-compose-{}", crate::docker::nonce()?));
    let store = Store::open(
        Catalog::open(root.join("application.sqlite3"))?,
        &sandbox_core::Project::default_project(),
    )?;
    let id = crate::docker::nonce()?;
    let instance = Instance {
        id: id.clone(),
        project: format!("sp-{}-{}", &store.owner[..12], &id[..12]),
        ports: [0; 3],
        dynamic_ports: true,
        backups: ["ch/x".into(), "mysql/x".into()],
        backup_set: Some("pair-123456-1-0".into()),
        created: String::new(),
        tables: [0; 2],
    };
    let volume = crate::backup_cache::Cache::backup_volume("pair-123456-1-0")?;
    assert_eq!(volume, "sp-backup-pair-123456-1-0");
    let with = compose_definition(&store, &instance, Some(&volume), &crate::docker::nonce()?)?;
    let mounts = with["services"]["clickhouse"]["volumes"]
        .as_array()
        .context("ClickHouse mounts")?;
    // The volume is the app's, not the project's: Compose mounts it as it is. Left
    // undeclared, the mount makes Compose reject the whole project.
    assert_eq!(
        with["volumes"][unpack::COMPOSE_BACKUP],
        json!({"external":true,"name":volume})
    );
    let source = mounts
        .iter()
        .find(|m| m["target"] == "/backups/clickhouse")
        .context("backup volume is not mounted")?;
    assert_eq!(source["type"], "volume");
    assert_eq!(
        source["source"],
        unpack::COMPOSE_BACKUP,
        "the mount refers to the declared volume"
    );
    assert_eq!(source["read_only"], true);
    // The image entrypoint owns the disk root, so the volume must sit one level below it.
    assert!(!mounts.iter().any(|m| m["target"] == "/backups"));
    // Nothing else about ClickHouse changed, and MySQL never sees the backup.
    assert_eq!(mounts.len(), 3);
    let without = compose_definition(&store, &instance, None, &crate::docker::nonce()?)?;
    assert!(
        without["volumes"].get(unpack::COMPOSE_BACKUP).is_none(),
        "a restore that reads no backup declares none"
    );
    assert_eq!(
        without["services"]["clickhouse"]["volumes"]
            .as_array()
            .context("ClickHouse mounts")?
            .len(),
        2
    );
    for document in [&with, &without] {
        assert!(!document["services"]["mysql"]["volumes"]
            .to_string()
            .contains(&volume));
    }
    // A generation that is not a generation never becomes a volume name.
    assert!(crate::backup_cache::Cache::backup_volume("../../etc").is_err());
    assert!(crate::backup_cache::Cache::backup_volume("pair-1-2-3/..").is_err());
    fs::remove_dir_all(root)?;
    Ok(())
}
fn prepare_backups(
    manager: &Manager,
    source: &Instance,
    root: &std::path::Path,
    generation: &str,
) -> Result<()> {
    manager.pull()?;
    manager.write_config(source, None)?;
    manager.compose(source, &["create", "--pull", "never"])?;
    let mut initialize = manager.probe_args(source, "-u");
    let image_position = initialize.iter().position(|s| s == MYSQL_IMAGE).unwrap();
    initialize.truncate(image_position - 2); // remove --entrypoint id; retain owned labels
    initialize.extend(strings(&["--user","0:0","--mount",&format!("type=volume,source={},target=/var/lib/mysql",manager.store.volume(source,0)),"--entrypoint","/bin/bash",MYSQL_IMAGE,"-ec","chown mysql:mysql /var/lib/mysql; mysqld --initialize-insecure --user=mysql --datadir=/var/lib/mysql"]));
    manager.run(
        &initialize,
        None,
        "Fixture initialize",
        Duration::from_secs(180),
    )?;
    manager.compose(source, &["up", "-d", "--no-build", "--pull", "never"])?;
    manager.wait_ready(source)?;
    manager.sql(source,true,"CREATE DATABASE fixture; CREATE TABLE fixture.numbers (id INT PRIMARY KEY); INSERT INTO fixture.numbers VALUES (1),(2),(3);")?;
    manager.sql(source,false,"CREATE DATABASE fixture; CREATE TABLE fixture.numbers (id UInt64) ENGINE=MergeTree ORDER BY id; INSERT INTO fixture.numbers VALUES (1),(2),(3); BACKUP DATABASE fixture TO Disk('backups','clickhouse.tar.zst');")?;
    let backups = root.join("backups");
    let directory = backups.join(generation);
    fs::create_dir_all(&directory)?;
    manager.docker.output(
        &strings(&[
            "cp",
            &format!(
                "{}:/backups/clickhouse.tar.zst",
                manager.store.container(source, "clickhouse")
            ),
            &directory.join(FILES[0]).display().to_string(),
        ]),
        SHORT,
    )?;
    let config_dir = manager.store.directory(source)?;
    service_file(
        &config_dir,
        "root-client.cnf",
        &format!(
            "[client]\nuser=sandbox\npassword={}\nhost=127.0.0.1\n",
            manager.store.password
        ),
    )?;
    let mut args = strings(&[
        "run",
        "--rm",
        "--name",
        &manager.store.container(source, "fixture-backup"),
        "--label",
        &format!("{OWNER_LABEL}={}", manager.store.owner),
        "--label",
        &format!("{INSTANCE_LABEL}={}", source.id),
        "--network",
        &format!("container:{}", manager.store.container(source, "mysql")),
        "--user",
        "0:0",
        "--mount",
        &format!(
            "type=volume,source={},target=/var/lib/mysql,readonly",
            manager.store.volume(source, 0)
        ),
        "--mount",
        &format!(
            "type=bind,source={},target=/run/sandbox,readonly",
            config_dir.display()
        ),
        "--entrypoint",
        "xtrabackup",
        XB_IMAGE,
    ]);
    args.extend(strings(&[
        "--defaults-extra-file=/run/sandbox/root-client.cnf",
        "--backup",
        "--stream=xbstream",
        "--datadir=/var/lib/mysql",
        "--target-dir=/tmp/fixture-backup",
    ]));
    let stderr = File::create(root.join("fixture-xtrabackup.log"))?;
    let mut child = manager
        .docker
        .command(&args)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()?;
    let mut encoder =
        zstd::stream::write::Encoder::new(File::create(directory.join(FILES[1]))?, 1)?;
    std::io::copy(&mut child.stdout.take().unwrap(), &mut encoder)?;
    encoder.finish()?;
    ensure!(
        child.wait()?.success(),
        "Fixture XtraBackup failed: {}",
        fs::read_to_string(root.join("fixture-xtrabackup.log"))?
    );
    let (_, cancel) = tokio::sync::watch::channel(false);
    let records: Vec<Record> = (0..2)
        .map(|index| -> Result<Record> {
            let path = directory.join(FILES[index]);
            Ok(Record {
                key: format!("{}fixture", crate::backup_cache::SOURCES[index].1),
                size: fs::metadata(&path)?.len(),
                modified: "2026-11-11T00:00:00Z".into(),
                etag: None,
                sha256: archive_check::verify(&path, index, &cancel)?,
                local_modified: None,
                verification_error: None,
            })
        })
        .collect::<Result<_>>()?;
    let pair = crate::backup_cache::Pair {
        generation: generation.into(),
        origin: crate::backup_cache::Origin::new(&crate::backups::StorageConfig::default()),
        records: records.try_into().unwrap(),
    };
    manager
        .store
        .catalog
        .save_backup_manifest(&manager.store.project, &serde_json::to_string(&pair)?)?;
    manager.stop_followers();
    manager.remove_instance(source)?;
    Ok(())
}

// All resources in this test have a fresh random owner and are removed on failure too.
struct Cleanup {
    manager: Arc<Manager>,
    instances: Vec<Instance>,
    root: std::path::PathBuf,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.manager.cancel.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.manager.snapshot().busy && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        self.manager.stop_followers();
        self.manager.cancel.store(false, Ordering::Release);
        let _ = self.manager.delete();
        if let Ok(saved) = self.manager.store.load() {
            for instance in saved
                .active
                .iter()
                .chain(saved.pending.iter())
                .chain(saved.retired.iter())
            {
                let _ = self.manager.remove_instance(instance);
            }
        }
        for instance in &self.instances {
            let _ = self.manager.remove_instance(instance);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
#[test]
#[ignore = "Creates isolated Docker fixtures, restores real physical backups, and removes its own resources"]
fn docker_restores_both_databases_preserves_old_on_failure_and_restarts() -> Result<()> {
    let (manager, root) = fixture()?;
    ensure!(
        manager.snapshot().docker_ready,
        "Docker preflight failed: {:?}",
        manager.snapshot().error
    );
    let source = instance(&manager)?;
    let _cleanup = Cleanup {
        manager: manager.clone(),
        instances: vec![source.clone()],
        root: root.clone(),
    };
    prepare_backups(&manager, &source, &root, "pair-123456-1-0")?;
    let generation = "pair-123456-1-0";
    let directory = root.join("backups").join(generation);
    eprintln!("Fixtures prepared; restoring both databases");
    manager.restore().with_context(|| {
        format!(
            "Process log tail: {}",
            manager
                .logs
                .snapshot()
                .iter()
                .rev()
                .take(25)
                .map(|line| line.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        )
    })?;
    let mut restored = manager.snapshot().active.unwrap();
    assert_eq!(
        manager
            .sql(&restored, true, "SELECT SUM(id) FROM fixture.numbers;")?
            .trim(),
        "6"
    );
    assert_eq!(
        manager
            .sql(&restored, false, "SELECT sum(id) FROM fixture.numbers")?
            .trim(),
        "6"
    );
    // Helpers mount these volumes by name before Compose sees them, so they are this
    // installation's from their first byte: Docker would create a missing one unlabelled,
    // and an unlabelled volume is neither cleaned up nor accepted by the next refresh.
    let labels = |volume: &str| -> Result<Value> {
        let output = manager.docker()?.output(
            &strings(&["volume", "inspect", "--format", "{{json .Labels}}", volume]),
            SHORT,
        )?;
        Ok(serde_json::from_str(&output)?)
    };
    let data = labels(&manager.store.volume(&restored, 0))?;
    assert_eq!(data[OWNER_LABEL], manager.store.owner);
    assert_eq!(data[INSTANCE_LABEL], restored.id);
    let backup = Cache::backup_volume(generation)?;
    let unpacked = labels(&backup)?;
    assert_eq!(unpacked[OWNER_LABEL], manager.store.owner);
    assert_eq!(unpacked["ru.mentormarketplace.sandbox.role"], "backup_source");
    manager.stop()?;
    manager.start()?;
    assert_eq!(
        manager
            .sql(&restored, true, "SELECT COUNT(*) FROM fixture.numbers;")?
            .trim(),
        "3"
    );
    assert_eq!(
        manager
            .sql(&restored, false, "SELECT count() FROM fixture.numbers")?
            .trim(),
        "3"
    );
    let ports = restored.ports;
    manager.restore()?;
    restored = manager.snapshot().active.unwrap();
    assert_eq!(
        restored.ports, ports,
        "Restoring new data must preserve client endpoints"
    );
    let first = Cache::for_database(manager.store.database.clone())?.lease(DEFAULT_PROJECT_ID)?;
    assert_eq!(first.pair.generation, generation);
    let second = Cache::for_database(manager.store.database.clone())?.lease(DEFAULT_PROJECT_ID)?;
    assert_eq!(
        second.pair.generation, generation,
        "Readers share the verified archive pair"
    );
    drop(first);
    drop(second);
    // A corrupt ClickHouse archive must not replace or delete the active databases.
    let ch_path = directory.join(FILES[0]);
    let mut corrupt = fs::read(&ch_path)?;
    corrupt[0] ^= 1;
    fs::write(&ch_path, corrupt)?;
    assert!(manager.restore().is_err());
    assert_eq!(manager.store.load()?.active.unwrap().id, restored.id);
    assert_eq!(
        manager
            .sql(&restored, true, "SELECT SUM(id) FROM fixture.numbers;")?
            .trim(),
        "6"
    );
    assert_eq!(
        manager
            .sql(&restored, false, "SELECT sum(id) FROM fixture.numbers")?
            .trim(),
        "6"
    );
    manager.shutdown_blocking()?;
    for role in ["mysql", "clickhouse"] {
        assert_eq!(
            manager
                .docker()?
                .output(
                    &strings(&[
                        "inspect",
                        "--format",
                        "{{.State.Running}}",
                        &manager.store.container(&restored, role)
                    ]),
                    SHORT,
                )?
                .trim(),
            "true"
        );
    }
    let network = manager.store.load()?.endpoint.unwrap().network;
    manager.cancel.store(false, Ordering::Release);
    manager.delete()?;
    assert!(manager.store.load()?.active.is_none());
    // The unpacked backup outlives the sandbox, not the project.
    assert!(
        !manager
            .docker()?
            .output(&strings(&["volume", "ls", "--format", "{{.Name}}"]), SHORT)?
            .lines()
            .any(|n| n == backup),
        "the labelled backup volume is pruned with the databases"
    );
    assert!(
        !manager
            .docker()?
            .output(&strings(&["network", "ls", "--format", "{{.Name}}"]), SHORT)?
            .lines()
            .any(|n| n == network),
        "Unused stable network must be cleaned too"
    );

    Ok(())
}

struct ProjectCleanup {
    managers: Vec<Arc<Manager>>,
    root: std::path::PathBuf,
}
impl Drop for ProjectCleanup {
    fn drop(&mut self) {
        for manager in &self.managers {
            manager.cancel.store(true, Ordering::Release);
        }
        for manager in &self.managers {
            let deadline = Instant::now() + Duration::from_secs(120);
            while manager.snapshot().busy && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(100));
            }
            manager.stop_followers();
            manager.cancel.store(false, Ordering::Release);
            let _ = manager.delete();
            if let Ok(saved) = manager.store.load() {
                for instance in saved
                    .active
                    .iter()
                    .chain(saved.pending.iter())
                    .chain(saved.retired.iter())
                {
                    let _ = manager.remove_instance(instance);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
#[test]
#[ignore = "Creates isolated Docker fixtures, restores real physical backups twice, and removes its own resources"]
fn two_projects_restore_into_parallel_isolated_sandboxes() -> Result<()> {
    let root =
        std::env::temp_dir().join(format!("sandbox-two-projects-{}", crate::docker::nonce()?));
    fs::create_dir_all(&root)?;
    let executor = Box::leak(Box::new(tokio::runtime::Runtime::new()?));
    let catalog = Catalog::open(root.join("application.sqlite3"))?;
    let operations = Operations::new(executor.handle().clone());
    let memory: Arc<sandbox_telemetry::process_log::Memory> = Arc::new(Default::default());
    let wait = |manager: &Arc<Manager>| -> Result<()> {
        let started = Instant::now();
        while manager.snapshot().busy {
            ensure!(
                started.elapsed() < Duration::from_secs(60),
                "Preflight timed out"
            );
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    };
    let first = Manager::open(
        catalog.clone(),
        &sandbox_core::Project::default_project(),
        operations.clone(),
        crate::docker::nonce()?,
        memory.clone(),
    )?;
    wait(&first)?;
    let demo = sandbox_core::Project {
        id: "demo".into(),
        name: "Demo".into(),
        s3_prefix: "demo/".into(),
        backups_dir: None,
        storage: None,
    };
    let second = Manager::open(catalog, &demo, operations, crate::docker::nonce()?, memory)?;
    wait(&second)?;
    let _cleanup = ProjectCleanup {
        managers: vec![first.clone(), second.clone()],
        root: root.clone(),
    };
    ensure!(
        first.snapshot().docker_ready && second.snapshot().docker_ready,
        "Docker preflight failed"
    );
    let source_a = instance(&first)?;
    let source_b = instance(&second)?;
    prepare_backups(&first, &source_a, &root, "pair-123456-1-0")?;
    prepare_backups(&second, &source_b, &root, "pair-123456-2-0")?;
    eprintln!("Fixtures prepared; restoring both projects");
    first.restore()?;
    second.restore()?;
    let restored_a = first.snapshot().active.clone().unwrap();
    let restored_b = second.snapshot().active.clone().unwrap();
    assert_ne!(
        restored_a.ports, restored_b.ports,
        "parallel projects must not share endpoints"
    );
    let endpoint_a = first.store.load()?.endpoint.unwrap();
    let endpoint_b = second.store.load()?.endpoint.unwrap();
    assert_ne!(endpoint_a.network, endpoint_b.network);
    for manager in [&first, &second] {
        let instance = manager.snapshot().active.clone().unwrap();
        assert_eq!(
            manager
                .sql(&instance, true, "SELECT SUM(id) FROM fixture.numbers;")?
                .trim(),
            "6"
        );
        assert_eq!(
            manager
                .sql(&instance, false, "SELECT sum(id) FROM fixture.numbers")?
                .trim(),
            "6"
        );
    }
    // Each project's restore leases only its own pair.
    let lease_a = Cache::for_database(first.store.database.clone())?.lease(DEFAULT_PROJECT_ID)?;
    let lease_b = Cache::for_database(second.store.database.clone())?.lease("demo")?;
    assert_ne!(lease_a.pair.generation, lease_b.pair.generation);
    drop((lease_a, lease_b));
    Ok(())
}
