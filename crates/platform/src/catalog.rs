//! Application metadata: identity, storage, projects and their sandbox state.
//!
//! Fresh files get the whole schema from one init migration. Single-profile v1
//! databases fold into the implicit default project. Databases from older
//! multi-project releases are never migrated: the file is archived next to the new
//! database so a fresh profile starts from scratch while the data stays inspectable.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use sandbox_core::{DEFAULT_PROJECT_ID, Project, StorageConfig};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

const VERSION: i64 = 5;
const CHECKS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS check_attempt(
        run_id TEXT NOT NULL,
        attempt_id TEXT NOT NULL,
        plan TEXT NOT NULL,
        snapshot TEXT NOT NULL,
        context TEXT NOT NULL,
        report TEXT,
        state TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL,
        finished_at_ms INTEGER,
        PRIMARY KEY(run_id, attempt_id)
    );
    CREATE INDEX IF NOT EXISTS check_attempt_finished
        ON check_attempt(state, finished_at_ms);";

#[derive(Clone)]
pub struct Catalog {
    pub database: PathBuf,
    pub root: PathBuf,
    pub owner: String,
    pub password: String,
    pub root_password: String,
    connection: Arc<Mutex<Connection>>,
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )?)
}
fn valid_identity(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
/// Tables that only pre-single-profile releases created. Their presence means the
/// file cannot be adopted by the fresh schema.
fn is_legacy(db: &Connection) -> Result<bool> {
    let mut statement = db.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let names: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(names.iter().any(|name| name != "storage"))
}
impl Catalog {
    pub fn open(database: PathBuf) -> Result<Self> {
        let root = database
            .parent()
            .context("Missing application directory")?
            .to_path_buf();
        fs::create_dir_all(&root)?;
        if database.exists() {
            let probe = Connection::open(&database)?;
            let version: i64 = probe.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            // Old multi-project releases used versions up to 5 and always kept a
            // `projects` table; no supported schema has ever created one.
            let legacy = if version == 0 {
                is_legacy(&probe)?
            } else {
                table(&probe, "projects")?
            };
            ensure!(
                version <= VERSION || legacy,
                "Application database was created by a newer version"
            );
            if legacy {
                let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
                let archive =
                    database.with_file_name(format!("application.legacy-{stamp}.sqlite3"));
                fs::rename(&database, &archive)?;
                let sidecars = [
                    database.with_extension("sqlite3-wal"),
                    database.with_extension("sqlite3-shm"),
                ];
                for sidecar in sidecars {
                    if sidecar.exists() {
                        let _ = fs::rename(
                            &sidecar,
                            archive.with_file_name(format!(
                                "{}-{}",
                                archive.file_name().unwrap().to_string_lossy(),
                                sidecar.extension().unwrap().to_string_lossy()
                            )),
                        );
                    }
                }
            }
        }
        let mut db = Connection::open(&database)?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS installation(id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, password TEXT NOT NULL, root_password TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS storage(id INTEGER PRIMARY KEY CHECK(id=1), endpoint TEXT NOT NULL, bucket TEXT NOT NULL, region TEXT NOT NULL, access_key TEXT NOT NULL, secret_key TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, json TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS project(id TEXT PRIMARY KEY, name TEXT NOT NULL, s3_prefix TEXT NOT NULL DEFAULT '', backups_dir TEXT NOT NULL DEFAULT '', storage TEXT NOT NULL DEFAULT '');
                CREATE TABLE IF NOT EXISTS backup_pair(project_id TEXT PRIMARY KEY, root TEXT NOT NULL DEFAULT '', manifest TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS project_state(project_id TEXT PRIMARY KEY, state TEXT NOT NULL);",
            )?;
            tx.execute_batch(CHECKS_SCHEMA)?;
            let identity = (
                crate::docker::nonce()?,
                crate::docker::nonce()?,
                crate::docker::nonce()?,
            );
            tx.execute(
                "INSERT OR IGNORE INTO installation VALUES(1,?1,?2,?3)",
                params![identity.0, identity.1, identity.2],
            )?;
            tx.pragma_update(None, "user_version", VERSION)?;
            tx.commit()?;
        } else {
            if version == 1 {
                // The single-profile v1 file folds into the implicit default project.
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                tx.execute_batch(
                    "CREATE TABLE project(id TEXT PRIMARY KEY, name TEXT NOT NULL, s3_prefix TEXT NOT NULL DEFAULT '');
                    CREATE TABLE project_state(project_id TEXT PRIMARY KEY, state TEXT NOT NULL);",
                )?;
                if table(&tx, "backup_pair")? {
                    tx.execute_batch(
                        "CREATE TABLE migrated_pair(project_id TEXT PRIMARY KEY, manifest TEXT NOT NULL);
                        INSERT INTO migrated_pair(project_id,manifest) SELECT 'default',manifest FROM backup_pair;
                        DROP TABLE backup_pair;
                        ALTER TABLE migrated_pair RENAME TO backup_pair;",
                    )?;
                } else {
                    tx.execute_batch(
                        "CREATE TABLE backup_pair(project_id TEXT PRIMARY KEY, manifest TEXT NOT NULL);",
                    )?;
                }
                tx.execute(
                    "INSERT INTO project VALUES(?1,'Default','')",
                    params![DEFAULT_PROJECT_ID],
                )?;
                tx.execute(
                    "INSERT INTO project_state(project_id,state) SELECT ?1,json FROM settings WHERE key='sandbox_state'",
                    params![DEFAULT_PROJECT_ID],
                )?;
                tx.execute("DELETE FROM settings WHERE key='sandbox_state'", [])?;
                tx.pragma_update(None, "user_version", 2)?;
                tx.commit()?;
            }
            let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version == 2 {
                // v3 adds per-project backup directories; existing pairs live in the
                // application's backup root (empty string).
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                tx.execute_batch(
                    "ALTER TABLE project ADD COLUMN backups_dir TEXT NOT NULL DEFAULT '';
                    ALTER TABLE backup_pair ADD COLUMN root TEXT NOT NULL DEFAULT '';",
                )?;
                tx.pragma_update(None, "user_version", 3)?;
                tx.commit()?;
            }
            let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version == 3 {
                // v4 moves the S3 connection into each project; existing projects
                // inherit the previous global configuration. The global storage row
                // stays on disk but is no longer read by the application.
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                tx.execute_batch(
                    "ALTER TABLE project ADD COLUMN storage TEXT NOT NULL DEFAULT '';",
                )?;
                let global: Option<StorageConfig> = tx
                    .query_row(
                        "SELECT endpoint,bucket,region,access_key,secret_key FROM storage WHERE id=1",
                        [],
                        |row| {
                            Ok(StorageConfig {
                                endpoint: row.get(0)?,
                                bucket: row.get(1)?,
                                region: row.get(2)?,
                                access_key: row.get(3)?,
                                secret_key: row.get(4)?,
                            })
                        },
                    )
                    .optional()?;
                if let Some(config) = global {
                    tx.execute(
                        "UPDATE project SET storage=?1",
                        params![serde_json::to_string(&config)?],
                    )?;
                }
                tx.pragma_update(None, "user_version", 4)?;
                tx.commit()?;
            }
            let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version == 4 {
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                tx.execute_batch(CHECKS_SCHEMA)?;
                tx.pragma_update(None, "user_version", VERSION)?;
                tx.commit()?;
            }
        }
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        let (owner, password, root_password) = db
            .query_row(
                "SELECT owner,password,root_password FROM installation WHERE id=1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?
            .context("Application identity row is missing")?;
        ensure!(
            valid_identity(&owner) && valid_identity(&password) && valid_identity(&root_password),
            "Invalid application identity or credentials"
        );
        private(&root, true)?;
        private(&database, false)?;
        Ok(Self {
            database,
            root,
            owner,
            password,
            root_password,
            connection: Arc::new(Mutex::new(db)),
        })
    }
    pub fn setting<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        let value: Option<String> = self
            .db()?
            .query_row("SELECT json FROM settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(value
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn save_setting(&self, key: &str, value: &impl Serialize) -> Result<()> {
        self.db()?.execute(
            "INSERT INTO settings VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET json=excluded.json",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }
    pub fn projects(&self) -> Result<Vec<Project>> {
        let db = self.db()?;
        let mut statement =
            db.prepare("SELECT id,name,s3_prefix,backups_dir,storage FROM project ORDER BY id")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let projects = rows
            .into_iter()
            .map(
                |(id, name, s3_prefix, backups_dir, storage)| -> Result<Project> {
                    Ok(Project {
                        id,
                        name,
                        s3_prefix,
                        backups_dir: (!backups_dir.is_empty()).then(|| PathBuf::from(backups_dir)),
                        storage: if storage.is_empty() {
                            None
                        } else {
                            Some(
                                serde_json::from_str(&storage)
                                    .context("Invalid project S3 connection")?,
                            )
                        },
                    })
                },
            )
            .collect::<Result<Vec<_>>>()?;
        Ok(projects)
    }
    pub fn save_project(&self, project: &Project) -> Result<()> {
        ensure!(
            sandbox_core::valid_project_id(&project.id),
            "Project id must be 1-32 lowercase latin letters, digits or dashes"
        );
        ensure!(
            !project.name.trim().is_empty(),
            "Project name must not be empty"
        );
        ensure!(
            project
                .backups_dir
                .as_ref()
                .is_none_or(|dir| dir.is_absolute()),
            "The backups directory must be an absolute path"
        );
        if let Some(storage) = &project.storage {
            storage.validate()?;
        }
        let backups_dir = project
            .backups_dir
            .as_ref()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        let storage = match &project.storage {
            Some(storage) => serde_json::to_string(storage)?,
            None => String::new(),
        };
        self.db()?.execute(
            "INSERT INTO project(id,name,s3_prefix,backups_dir,storage) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET name=excluded.name,s3_prefix=excluded.s3_prefix,backups_dir=excluded.backups_dir,storage=excluded.storage",
            params![project.id, project.name.trim(), project.s3_prefix, backups_dir, storage],
        )?;
        Ok(())
    }
    /// Removes the project's catalog rows; cached archives and Docker resources are
    /// cleaned by their owners.
    pub fn delete_project(&self, id: &str) -> Result<()> {
        let db = self.db()?;
        db.execute("DELETE FROM backup_pair WHERE project_id=?1", params![id])?;
        db.execute("DELETE FROM project_state WHERE project_id=?1", params![id])?;
        let removed = db.execute("DELETE FROM project WHERE id=?1", params![id])?;
        ensure!(removed == 1, "Unknown project");
        Ok(())
    }
    pub fn project_state<T: DeserializeOwned + Default>(&self, project: &str) -> Result<T> {
        let value: Option<String> = self
            .db()?
            .query_row(
                "SELECT state FROM project_state WHERE project_id=?1",
                [project],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn save_project_state(&self, project: &str, value: &impl Serialize) -> Result<()> {
        self.db()?.execute(
            "INSERT INTO project_state(project_id,state) VALUES(?1,?2) ON CONFLICT(project_id) DO UPDATE SET state=excluded.state",
            params![project, serde_json::to_string(value)?],
        )?;
        Ok(())
    }
    pub fn backup_manifest(&self, project: &str) -> Result<Option<String>> {
        Ok(self
            .db()?
            .query_row(
                "SELECT manifest FROM backup_pair WHERE project_id=?1",
                [project],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn save_backup_manifest(&self, project: &str, manifest: &str) -> Result<()> {
        self.db()?.execute("INSERT INTO backup_pair(project_id,manifest) VALUES(?1,?2) ON CONFLICT(project_id) DO UPDATE SET manifest=excluded.manifest", params![project, manifest])?;
        Ok(())
    }
    fn db(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("Application catalog lock was poisoned"))
    }
}
fn private(path: &Path, directory: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
        )?;
    }
    #[cfg(not(unix))]
    let _ = (path, directory);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn init_creates_the_schema_and_stable_identity() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-catalog-init-{}", crate::docker::nonce()?));
        let path = root.join("application.sqlite3");
        let catalog = Catalog::open(path.clone())?;
        assert!(!catalog.owner.is_empty());
        let state: serde_json::Value = catalog.project_state(DEFAULT_PROJECT_ID)?;
        assert_eq!(state, serde_json::Value::Null);
        // Fresh installations start with no projects; the user creates the first one.
        assert!(catalog.projects()?.is_empty());
        assert_eq!(
            fs::read_dir(&root)?
                .filter_map(|e| e.ok())
                .filter(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with("application.legacy"))
                .count(),
            0
        );
        drop(catalog);
        let reopened = Catalog::open(path.clone())?;
        assert_eq!(reopened.owner, {
            let db = Connection::open(&path)?;
            db.query_row("SELECT owner FROM installation WHERE id=1", [], |r| {
                r.get::<_, String>(0)
            })?
        });
        catalog_roundtrip(reopened)?;
        fs::remove_dir_all(root)?;
        Ok(())
    }
    fn catalog_roundtrip(catalog: Catalog) -> Result<()> {
        catalog.save_setting("docker_connection", &serde_json::json!({"engine":"e"}))?;
        let value: serde_json::Value = catalog.setting("docker_connection")?;
        assert_eq!(value["engine"], "e");
        catalog.save_project(&Project {
            id: "demo".into(),
            name: "Demo".into(),
            s3_prefix: "demo/".into(),
            backups_dir: Some(PathBuf::from("/tmp/demo-backups")),
            storage: None,
        })?;
        let projects = catalog.projects()?;
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].s3_prefix, "demo/");
        assert_eq!(
            projects[0].backups_dir,
            Some(PathBuf::from("/tmp/demo-backups"))
        );
        catalog.save_project_state("demo", &serde_json::json!({"active":{"id":"x"}}))?;
        let state: serde_json::Value = catalog.project_state("demo")?;
        assert_eq!(state["active"]["id"], "x");
        catalog.save_backup_manifest("demo", r#"{"generation":"pair-1"}"#)?;
        assert_eq!(
            catalog.backup_manifest("demo")?.as_deref(),
            Some(r#"{"generation":"pair-1"}"#)
        );
        catalog.save_project(&Project {
            id: "demo".into(),
            name: "Renamed".into(),
            s3_prefix: "demo/".into(),
            backups_dir: Some(PathBuf::from("/tmp/demo-backups")),
            storage: None,
        })?;
        assert_eq!(catalog.projects()?[0].name, "Renamed");
        assert!(catalog.delete_project("demo").is_ok());
        assert!(catalog.backup_manifest("demo")?.is_none());
        assert!(catalog.project_state::<serde_json::Value>("demo").is_ok());
        // No project is special: everything can be deleted down to none.
        assert!(catalog.projects()?.is_empty());
        Ok(())
    }
    #[test]
    fn legacy_databases_are_archived_and_replaced_by_a_fresh_profile() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-catalog-legacy-{}",
            crate::docker::nonce()?
        ));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        {
            let db = Connection::open(&path)?;
            db.execute_batch(
                "CREATE TABLE projects(id TEXT PRIMARY KEY,json TEXT NOT NULL);
                INSERT INTO projects VALUES('old','{}');
                PRAGMA user_version=5;",
            )?;
        }
        let catalog = Catalog::open(path.clone())?;
        let archived: Vec<_> = fs::read_dir(&root)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("application.legacy-"))
            .collect();
        assert_eq!(archived.len(), 1, "the v5 database must be archived once");
        let legacy = Connection::open(root.join(&archived[0]))?;
        assert!(table(&legacy, "projects")?);
        catalog_roundtrip(catalog)?;
        // A pre-catalog single-sandbox file is archived as well.
        drop(legacy);
        fs::remove_file(&path)?;
        {
            let db = Connection::open(&path)?;
            db.execute_batch(
                "CREATE TABLE sandbox_identity(id INTEGER PRIMARY KEY,owner TEXT,password TEXT,root_password TEXT);",
            )?;
        }
        let catalog = Catalog::open(path.clone())?;
        catalog_roundtrip(catalog)?;
        // An old multi-project release that already used version 1 is archived too.
        fs::remove_file(&path)?;
        {
            let db = Connection::open(&path)?;
            db.execute_batch(
                "CREATE TABLE projects(id TEXT PRIMARY KEY,json TEXT NOT NULL);
                PRAGMA user_version=1;",
            )?;
        }
        let catalog = Catalog::open(path)?;
        catalog_roundtrip(catalog)?;
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn v2_database_gains_backup_directories_and_roots() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-catalog-v2-{}", crate::docker::nonce()?));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        {
            let db = Connection::open(&path)?;
            let owner = crate::docker::nonce()?;
            let password = crate::docker::nonce()?;
            let root_password = crate::docker::nonce()?;
            db.execute_batch(&format!(
                "CREATE TABLE installation(id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, password TEXT NOT NULL, root_password TEXT NOT NULL);
                CREATE TABLE storage(id INTEGER PRIMARY KEY CHECK(id=1), endpoint TEXT NOT NULL, bucket TEXT NOT NULL, region TEXT NOT NULL, access_key TEXT NOT NULL, secret_key TEXT NOT NULL);
                CREATE TABLE settings(key TEXT PRIMARY KEY, json TEXT NOT NULL);
                CREATE TABLE project(id TEXT PRIMARY KEY, name TEXT NOT NULL, s3_prefix TEXT NOT NULL DEFAULT '');
                CREATE TABLE backup_pair(project_id TEXT PRIMARY KEY, manifest TEXT NOT NULL);
                CREATE TABLE project_state(project_id TEXT PRIMARY KEY, state TEXT NOT NULL);
                INSERT INTO installation VALUES(1,'{owner}','{password}','{root_password}');
                INSERT INTO project VALUES('demo','Demo','demo/');
                INSERT INTO backup_pair VALUES('demo','{{\"generation\":\"pair-1-1-1\"}}');
                INSERT INTO project_state VALUES('demo','{{}}');
                PRAGMA user_version=2;",
            ))?;
        }
        let catalog = Catalog::open(path.clone())?;
        let projects = catalog.projects()?;
        assert_eq!(
            projects,
            vec![Project {
                id: "demo".into(),
                name: "Demo".into(),
                s3_prefix: "demo/".into(),
                backups_dir: None,
                storage: None,
            }]
        );
        assert_eq!(
            catalog.backup_manifest("demo")?.as_deref(),
            Some(r#"{"generation":"pair-1-1-1"}"#)
        );
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row(
                "SELECT root FROM backup_pair WHERE project_id='demo'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "",
            "pre-v3 pairs keep the application backup root"
        );
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            VERSION
        );
        drop(db);
        drop(catalog);
        Catalog::open(path)?;
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn v3_database_copies_the_global_connection_into_projects() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-catalog-v3-{}", crate::docker::nonce()?));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        {
            let db = Connection::open(&path)?;
            let owner = crate::docker::nonce()?;
            let password = crate::docker::nonce()?;
            let root_password = crate::docker::nonce()?;
            db.execute_batch(&format!(
                "CREATE TABLE installation(id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, password TEXT NOT NULL, root_password TEXT NOT NULL);
                CREATE TABLE storage(id INTEGER PRIMARY KEY CHECK(id=1), endpoint TEXT NOT NULL, bucket TEXT NOT NULL, region TEXT NOT NULL, access_key TEXT NOT NULL, secret_key TEXT NOT NULL);
                CREATE TABLE settings(key TEXT PRIMARY KEY, json TEXT NOT NULL);
                CREATE TABLE project(id TEXT PRIMARY KEY, name TEXT NOT NULL, s3_prefix TEXT NOT NULL DEFAULT '', backups_dir TEXT NOT NULL DEFAULT '');
                CREATE TABLE backup_pair(project_id TEXT PRIMARY KEY, root TEXT NOT NULL DEFAULT '', manifest TEXT NOT NULL);
                CREATE TABLE project_state(project_id TEXT PRIMARY KEY, state TEXT NOT NULL);
                INSERT INTO installation VALUES(1,'{owner}','{password}','{root_password}');
                INSERT INTO storage VALUES(1,'https://s3.example','bucket','region','key','secret');
                INSERT INTO project VALUES('alpha','Alpha','alpha/','');
                INSERT INTO project VALUES('beta','Beta','','');
                PRAGMA user_version=3;",
            ))?;
        }
        let catalog = Catalog::open(path.clone())?;
        let expected = StorageConfig {
            endpoint: "https://s3.example".into(),
            bucket: "bucket".into(),
            region: "region".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
        };
        let projects = catalog.projects()?;
        assert_eq!(projects.len(), 2);
        assert!(
            projects
                .iter()
                .all(|project| project.storage == Some(expected.clone()))
        );
        // New import-only projects round-trip a missing connection.
        catalog.save_project(&Project {
            id: "gamma".into(),
            name: "Gamma".into(),
            s3_prefix: String::new(),
            backups_dir: None,
            storage: None,
        })?;
        assert_eq!(catalog.projects()?[2].storage, None);
        // An invalid connection is rejected on save.
        assert!(
            catalog
                .save_project(&Project {
                    id: "delta".into(),
                    name: "Delta".into(),
                    s3_prefix: String::new(),
                    backups_dir: None,
                    storage: Some(StorageConfig {
                        endpoint: "ftp://nope".into(),
                        ..expected.clone()
                    }),
                })
                .is_err()
        );
        assert_eq!(
            Connection::open(&path)?
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            VERSION
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn v1_database_migrates_into_the_default_project() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-catalog-v1-{}", crate::docker::nonce()?));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        {
            let db = Connection::open(&path)?;
            let owner = crate::docker::nonce()?;
            let password = crate::docker::nonce()?;
            let root_password = crate::docker::nonce()?;
            db.execute_batch(&format!(
                "CREATE TABLE installation(id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, password TEXT NOT NULL, root_password TEXT NOT NULL);
                CREATE TABLE storage(id INTEGER PRIMARY KEY CHECK(id=1), endpoint TEXT NOT NULL, bucket TEXT NOT NULL, region TEXT NOT NULL, access_key TEXT NOT NULL, secret_key TEXT NOT NULL);
                CREATE TABLE settings(key TEXT PRIMARY KEY, json TEXT NOT NULL);
                CREATE TABLE backup_pair(id INTEGER PRIMARY KEY CHECK(id=1), manifest TEXT NOT NULL);
                INSERT INTO installation VALUES(1,'{owner}','{password}','{root_password}');
                INSERT INTO storage VALUES(1,'https://s3.example','bucket','region','key','secret');
                INSERT INTO settings VALUES('sandbox_state','{{\"active\":{{\"id\":\"x\"}}}}');
                INSERT INTO backup_pair VALUES(1,'{{\"generation\":\"pair-1\"}}');
                PRAGMA user_version=1;",
            ))?;
        }
        let catalog = Catalog::open(path.clone())?;
        // The full v1 → v4 chain folds the data into the default project and, since
        // v4, inherits its S3 connection from the global row.
        assert_eq!(
            catalog.projects()?,
            vec![Project {
                storage: Some(StorageConfig {
                    endpoint: "https://s3.example".into(),
                    bucket: "bucket".into(),
                    region: "region".into(),
                    access_key: "key".into(),
                    secret_key: "secret".into(),
                }),
                ..Project::default_project()
            }]
        );
        let state: serde_json::Value = catalog.project_state(DEFAULT_PROJECT_ID)?;
        assert_eq!(state["active"]["id"], "x");
        assert_eq!(
            catalog.backup_manifest(DEFAULT_PROJECT_ID)?.as_deref(),
            Some(r#"{"generation":"pair-1"}"#)
        );
        // Storage survives the migration untouched and sandbox_state left the KV table.
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row("SELECT bucket FROM storage WHERE id=1", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "bucket"
        );
        let kv: Option<String> = db
            .query_row(
                "SELECT json FROM settings WHERE key='sandbox_state'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        assert!(kv.is_none());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            VERSION
        );
        // The migrated file keeps opening without rerunning the migration.
        drop(db);
        drop(catalog);
        Catalog::open(path)?;
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn a_storage_only_file_is_adopted_without_archiving() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-catalog-storage-{}",
            crate::docker::nonce()?
        ));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        {
            let db = Connection::open(&path)?;
            db.execute_batch(
                "CREATE TABLE storage (id INTEGER PRIMARY KEY CHECK(id=1), endpoint TEXT NOT NULL, bucket TEXT NOT NULL, region TEXT NOT NULL, access_key TEXT NOT NULL, secret_key TEXT NOT NULL);",
            )?;
        }
        let catalog = Catalog::open(path)?;
        assert_eq!(
            fs::read_dir(&root)?
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("application.legacy")
                })
                .count(),
            0
        );
        let _ = catalog;
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn newer_schema_versions_are_rejected_without_touching_the_file() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-catalog-newer-{}", crate::docker::nonce()?));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        {
            let db = Connection::open(&path)?;
            db.pragma_update(None, "user_version", VERSION + 1)?;
        }
        assert!(Catalog::open(path.clone()).is_err());
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            VERSION + 1
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
