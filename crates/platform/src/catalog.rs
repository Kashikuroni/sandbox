//! Versioned application metadata. Migration never moves existing Docker bind paths.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use sandbox_core::{StorageConfig, models::*};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

const VERSION: i64 = 5;
#[derive(Clone)]
pub struct Catalog {
    pub database: PathBuf,
    pub root: PathBuf,
    pub owner: String,
    connection: Arc<Mutex<Connection>>,
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )?)
}
fn identifier<T: TryFrom<String, Error = String>>() -> Result<T> {
    T::try_from(crate::docker::nonce()?).map_err(anyhow::Error::msg)
}
impl Catalog {
    pub fn open(database: PathBuf) -> Result<Self> {
        let root = database
            .parent()
            .context("Missing application directory")?
            .to_path_buf();
        fs::create_dir_all(&root)?;
        let mut db = Connection::open(&database)?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(
            version <= VERSION,
            "Application database was created by a newer version"
        );
        if version < VERSION {
            let populated: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%')", [], |r|r.get(0))?;
            if populated {
                let backups = root.join("migrations");
                fs::create_dir_all(&backups)?;
                let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
                let destination = backups.join(format!("before-v{}-{stamp}.sqlite3", version + 1));
                db.execute(
                    "VACUUM INTO ?1",
                    [destination.to_str().context("Invalid backup path")?],
                )?;
                private(&destination, false)?;
            }
        }
        if version == 0 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch("CREATE TABLE installation(id INTEGER PRIMARY KEY CHECK(id=1),owner TEXT NOT NULL);
                CREATE TABLE projects(id TEXT PRIMARY KEY,json TEXT NOT NULL);
                CREATE TABLE sandboxes(id TEXT PRIMARY KEY,project_id TEXT NOT NULL REFERENCES projects(id),json TEXT NOT NULL);
                CREATE TABLE sandbox_generations(sandbox_id TEXT PRIMARY KEY REFERENCES sandboxes(id) ON DELETE CASCADE,json TEXT NOT NULL);
                CREATE TABLE project_backups(project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,manifest TEXT NOT NULL);
                CREATE TABLE project_environment(project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,service TEXT NOT NULL,key TEXT NOT NULL,value TEXT NOT NULL,PRIMARY KEY(project_id,service,key));")?;
            let identity: Option<(String, String, String)> = if table(&tx, "sandbox_identity")? {
                tx.query_row(
                    "SELECT owner,password,root_password FROM sandbox_identity WHERE id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
            } else {
                None
            };
            let owner = identity
                .as_ref()
                .map(|i| i.0.clone())
                .unwrap_or(crate::docker::nonce()?);
            tx.execute("INSERT INTO installation VALUES(1,?1)", [&owner])?;
            let storage = if table(&tx, "storage")? {
                tx.query_row(
                    "SELECT endpoint,bucket,region,access_key,secret_key FROM storage WHERE id=1",
                    [],
                    |r| {
                        Ok(StorageConfig {
                            endpoint: r.get(0)?,
                            bucket: r.get(1)?,
                            region: r.get(2)?,
                            access_key: r.get(3)?,
                            secret_key: r.get(4)?,
                        })
                    },
                )
                .optional()?
                .unwrap_or_default()
            } else {
                StorageConfig::default()
            };
            let project = Project {
                id: identifier()?,
                name: "Imported project".into(),
                repository: None,
                storage,
                databases: database_presets(),
                backup_root: root.join("backups"),
            };
            tx.execute(
                "INSERT INTO projects VALUES(?1,?2)",
                params![project.id.as_str(), serde_json::to_string(&project)?],
            )?;
            if table(&tx, "backup_pair")?
                && let Some(manifest) = tx
                    .query_row("SELECT manifest FROM backup_pair WHERE id=1", [], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
            {
                // Validate before importing; an unreadable manifest must never trigger cleanup.
                let _: serde_json::Value =
                    serde_json::from_str(&manifest).context("Invalid legacy backup manifest")?;
                tx.execute(
                    "INSERT INTO project_backups VALUES(?1,?2)",
                    params![project.id.as_str(), manifest],
                )?;
            }
            if let Some((_, password, root_password)) = identity {
                let sandbox = Sandbox {
                    id: identifier()?,
                    project_id: project.id,
                    name: "Imported sandbox".into(),
                    root: root.join("sandboxes"),
                    password,
                    root_password,
                    source: None,
                    compose: None,
                };
                tx.execute(
                    "INSERT INTO sandboxes VALUES(?1,?2,?3)",
                    params![
                        sandbox.id.as_str(),
                        sandbox.project_id.as_str(),
                        serde_json::to_string(&sandbox)?
                    ],
                )?;
                let saved = if table(&tx, "sandbox_state")? {
                    tx.query_row("SELECT json FROM sandbox_state WHERE id=1", [], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                } else {
                    None
                };
                if let Some(saved) = saved {
                    let _: serde_json::Value =
                        serde_json::from_str(&saved).context("Invalid legacy sandbox state")?;
                    tx.execute(
                        "INSERT INTO sandbox_generations VALUES(?1,?2)",
                        params![sandbox.id.as_str(), saved],
                    )?;
                }
            }
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < 2 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch("CREATE TABLE generation_plans(sandbox_id TEXT NOT NULL REFERENCES sandboxes(id) ON DELETE CASCADE,generation TEXT NOT NULL,json TEXT NOT NULL,PRIMARY KEY(sandbox_id,generation));")?;
            tx.pragma_update(None, "user_version", 2)?;
            tx.commit()?;
        }
        if version < 3 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch("CREATE TABLE project_open_history(project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,opened_sequence INTEGER NOT NULL);")?;
            tx.pragma_update(None, "user_version", 3)?;
            tx.commit()?;
        }
        if version < 4 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch("CREATE TABLE project_launch_profiles(project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,json TEXT NOT NULL);")?;
            tx.pragma_update(None, "user_version", 4)?;
            tx.commit()?;
        }
        if version < 5 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch("CREATE TABLE IF NOT EXISTS legacy_launch_archive(kind TEXT NOT NULL,identity TEXT NOT NULL,json TEXT NOT NULL,PRIMARY KEY(kind,identity));
                INSERT OR IGNORE INTO legacy_launch_archive SELECT 'sandbox',id,json FROM sandboxes;
                INSERT OR IGNORE INTO legacy_launch_archive SELECT 'profile',project_id,json FROM project_launch_profiles;
                INSERT OR IGNORE INTO legacy_launch_archive SELECT 'plan',sandbox_id || ':' || generation,json FROM generation_plans;
                CREATE TABLE IF NOT EXISTS manual_settings(key TEXT PRIMARY KEY,json TEXT NOT NULL);
                UPDATE sandboxes SET json=json_set(json,'$.compose',NULL);")?;
            tx.pragma_update(None, "user_version", 5)?;
            tx.commit()?;
        }
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        let owner = db.query_row("SELECT owner FROM installation WHERE id=1", [], |r| {
            r.get(0)
        })?;
        private(&root, true)?;
        private(&database, false)?;
        Ok(Self {
            database,
            root,
            owner,
            connection: Arc::new(Mutex::new(db)),
        })
    }
    pub fn setting<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        let value: Option<String> = self
            .db()?
            .query_row(
                "SELECT json FROM manual_settings WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn save_setting(&self, key: &str, value: &impl Serialize) -> Result<()> {
        self.db()?.execute("INSERT INTO manual_settings VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET json=excluded.json", params![key,serde_json::to_string(value)?])?;
        Ok(())
    }
    fn db(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("Application catalog lock was poisoned"))
    }
    fn all<T: DeserializeOwned>(&self, sql: &str) -> Result<Vec<T>> {
        let db = self.db()?;
        let mut statement = db.prepare(sql)?;
        let rows = statement.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
    /// Record an explicit successful open; catalog discovery and startup do not populate history.
    pub fn record_project_open(&self, project: &ProjectId) -> Result<()> {
        self.db()?.execute("INSERT INTO project_open_history(project_id,opened_sequence) VALUES (?1,(SELECT COALESCE(MAX(opened_sequence),0)+1 FROM project_open_history)) ON CONFLICT(project_id) DO UPDATE SET opened_sequence=excluded.opened_sequence", [project.as_str()])?;
        Ok(())
    }
    pub fn recent_project_ids(&self) -> Result<Vec<ProjectId>> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT project_id FROM project_open_history ORDER BY opened_sequence DESC,project_id",
        )?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| ProjectId::try_from(row?).map_err(anyhow::Error::msg))
            .collect()
    }
    pub fn projects(&self) -> Result<Vec<Project>> {
        self.all("SELECT json FROM projects ORDER BY rowid")
    }
    pub fn sandboxes(&self) -> Result<Vec<Sandbox>> {
        self.all("SELECT json FROM sandboxes ORDER BY rowid")
    }
    pub fn project(&self, id: &ProjectId) -> Result<Project> {
        self.projects()?
            .into_iter()
            .find(|p| p.id == *id)
            .context("Project not found")
    }
    pub fn sandbox(&self, id: &SandboxId) -> Result<Sandbox> {
        self.sandboxes()?
            .into_iter()
            .find(|s| s.id == *id)
            .context("Sandbox not found")
    }
    pub fn save_project(&self, project: &Project) -> Result<()> {
        ensure!(!project.name.trim().is_empty(), "Enter a project name");
        self.db()?.execute(
            "INSERT INTO projects VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET json=excluded.json",
            params![project.id.as_str(), serde_json::to_string(project)?],
        )?;
        Ok(())
    }
    pub fn create_project(
        &self,
        name: String,
        repository: Option<Repository>,
        storage: StorageConfig,
    ) -> Result<Project> {
        let id: ProjectId = identifier()?;
        let project = Project {
            id: id.clone(),
            name,
            repository,
            storage,
            databases: database_presets(),
            backup_root: self.root.join("projects").join(id.as_str()).join("backups"),
        };
        self.save_project(&project)?;
        Ok(project)
    }
    pub fn save_sandbox(&self, sandbox: &Sandbox) -> Result<()> {
        ensure!(!sandbox.name.trim().is_empty(), "Enter a sandbox name");
        let db = self.db()?;
        if let Some(source) = &sandbox.source {
            let mut statement = db.prepare("SELECT json FROM sandboxes")?;
            let records: Vec<Sandbox> = statement
                .query_map([], |r| r.get::<_, String>(0))?
                .map(|row| Ok(serde_json::from_str(&row?)?))
                .collect::<Result<_>>()?;
            let unchanged = records
                .iter()
                .find(|s| s.id == sandbox.id)
                .and_then(|s| s.source.as_ref())
                .is_some_and(|s| s.directory == source.directory);
            // Existing conflicting legacy bindings remain editable, but new duplicates are refused.
            if !unchanged {
                let canonical = source.directory.canonicalize().ok();
                ensure!(
                    !records.iter().filter(|s| s.id != sandbox.id).any(|s| s
                        .source
                        .as_ref()
                        .is_some_and(|s| s.directory == source.directory
                            || canonical.as_ref().is_some_and(|path| s
                                .directory
                                .canonicalize()
                                .ok()
                                .as_ref()
                                == Some(path)))),
                    "This working directory already belongs to a sandbox"
                );
            }
        }
        db.execute("INSERT INTO sandboxes VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET json=excluded.json",params![sandbox.id.as_str(),sandbox.project_id.as_str(),serde_json::to_string(sandbox)?])?;
        Ok(())
    }
    pub fn create_sandbox(&self, project_id: ProjectId, name: String) -> Result<Sandbox> {
        self.project(&project_id)?;
        let id: SandboxId = identifier()?;
        let sandbox = Sandbox {
            id: id.clone(),
            project_id,
            name,
            root: self.root.join("sandboxes").join(id.as_str()),
            password: crate::docker::nonce()?,
            root_password: crate::docker::nonce()?,
            source: None,
            compose: None,
        };
        self.save_sandbox(&sandbox)?;
        Ok(sandbox)
    }
    pub fn remove_sandbox(&self, id: &SandboxId) -> Result<()> {
        self.db()?
            .execute("DELETE FROM sandboxes WHERE id=?1", [id.as_str()])?;
        Ok(())
    }
    pub fn sandbox_state<T: DeserializeOwned + Default>(&self, id: &SandboxId) -> Result<T> {
        self.read_json(
            "SELECT json FROM sandbox_generations WHERE sandbox_id=?1",
            id.as_str(),
        )
        .map(|v| v.unwrap_or_default())
    }
    pub fn save_sandbox_state(&self, id: &SandboxId, value: &impl Serialize) -> Result<()> {
        self.db()?.execute("INSERT INTO sandbox_generations VALUES(?1,?2) ON CONFLICT(sandbox_id) DO UPDATE SET json=excluded.json",params![id.as_str(),serde_json::to_string(value)?])?;
        Ok(())
    }
    fn read_json<T: DeserializeOwned>(&self, sql: &str, id: &str) -> Result<Option<T>> {
        let json: Option<String> = self.db()?.query_row(sql, [id], |r| r.get(0)).optional()?;
        json.map(|json| Ok(serde_json::from_str(&json)?))
            .transpose()
    }
    pub fn launch_profile(&self, project: &ProjectId) -> Result<Option<ComposeLaunchSpec>> {
        self.read_json(
            "SELECT json FROM project_launch_profiles WHERE project_id=?1",
            project.as_str(),
        )
    }
    /// Publish the edited sandbox settings and the portable project defaults together.
    pub fn save_launch_profile(
        &self,
        sandbox: &Sandbox,
        profile: &ComposeLaunchSpec,
    ) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(
            tx.execute(
                "UPDATE sandboxes SET json=?1 WHERE id=?2 AND project_id=?3",
                params![
                    serde_json::to_string(sandbox)?,
                    sandbox.id.as_str(),
                    sandbox.project_id.as_str()
                ]
            )? == 1,
            "Sandbox was removed while saving its profile"
        );
        tx.execute("INSERT INTO project_launch_profiles VALUES(?1,?2) ON CONFLICT(project_id) DO UPDATE SET json=excluded.json",params![sandbox.project_id.as_str(),serde_json::to_string(profile)?])?;
        tx.commit()?;
        Ok(())
    }
    pub fn backup_manifest(&self, id: &ProjectId) -> Result<Option<String>> {
        Ok(self
            .db()?
            .query_row(
                "SELECT manifest FROM project_backups WHERE project_id=?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn save_backup_manifest(&self, id: &ProjectId, manifest: &str) -> Result<()> {
        self.db()?.execute("INSERT INTO project_backups VALUES(?1,?2) ON CONFLICT(project_id) DO UPDATE SET manifest=excluded.manifest",params![id.as_str(),manifest])?;
        Ok(())
    }
    pub fn generation_plan<T: DeserializeOwned>(
        &self,
        id: &SandboxId,
        generation: &str,
    ) -> Result<Option<T>> {
        let json: Option<String> = self
            .db()?
            .query_row(
                "SELECT json FROM generation_plans WHERE sandbox_id=?1 AND generation=?2",
                params![id.as_str(), generation],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|value| Ok(serde_json::from_str(&value)?))
            .transpose()
    }
    pub fn save_generation_plan(
        &self,
        id: &SandboxId,
        generation: &str,
        value: &impl Serialize,
    ) -> Result<()> {
        self.db()?.execute("INSERT INTO generation_plans VALUES(?1,?2,?3) ON CONFLICT(sandbox_id,generation) DO UPDATE SET json=excluded.json",params![id.as_str(),generation,serde_json::to_string(value)?])?;
        Ok(())
    }
    pub fn remove_generation_plan(&self, id: &SandboxId, generation: &str) -> Result<()> {
        self.db()?.execute(
            "DELETE FROM generation_plans WHERE sandbox_id=?1 AND generation=?2",
            params![id.as_str(), generation],
        )?;
        Ok(())
    }
    pub fn environment(
        &self,
        id: &ProjectId,
        service: &str,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let db = self.db()?;
        let mut statement = db.prepare(
            "SELECT key,value FROM project_environment WHERE project_id=?1 AND service=?2",
        )?;
        Ok(statement
            .query_map(params![id.as_str(), service], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?)
    }
    pub fn save_environment(
        &self,
        id: &ProjectId,
        service: &str,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM project_environment WHERE project_id=?1 AND service=?2",
            params![id.as_str(), service],
        )?;
        for (key, value) in values {
            tx.execute(
                "INSERT INTO project_environment VALUES(?1,?2,?3,?4)",
                params![id.as_str(), service, key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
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
    fn launch_profile_upgrade_preserves_data_and_profile_save_is_atomic() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-launch-profile-{}",
            crate::docker::nonce()?
        ));
        let path = root.join("application.sqlite3");
        let catalog = Catalog::open(path.clone())?;
        let project = catalog.projects()?.remove(0);
        let mut sandbox = catalog.create_sandbox(project.id.clone(), "Legacy".into())?;
        let password = sandbox.password.clone();
        let owner = catalog.owner.clone();
        drop(catalog);
        let db = Connection::open(&path)?;
        db.execute_batch("DROP TABLE project_launch_profiles; PRAGMA user_version=3;")?;
        drop(db);
        let catalog = Catalog::open(path)?;
        assert_eq!(catalog.owner, owner);
        assert_eq!(catalog.sandbox(&sandbox.id)?.password, password);
        assert!(catalog.launch_profile(&project.id)?.is_none());
        let profile = ComposeLaunchSpec {
            files: vec!["compose.yml".into()],
            automatic_connections: Some(DatabaseNames {
                mysql: "app".into(),
                clickhouse: "analytics".into(),
            }),
            ..Default::default()
        };
        sandbox.compose = Some(profile.clone());
        catalog.save_launch_profile(&sandbox, &profile)?;
        assert_eq!(
            catalog.launch_profile(&project.id)?.unwrap().files,
            profile.files
        );
        sandbox.id = SandboxId::try_from("removed".to_owned()).unwrap();
        let mut failed = profile.clone();
        failed.files = vec!["other.yml".into()];
        assert!(catalog.save_launch_profile(&sandbox, &failed).is_err());
        assert_eq!(
            catalog.launch_profile(&project.id)?.unwrap().files,
            profile.files
        );
        drop(catalog);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn directory_binding_refuses_new_duplicates_and_preserves_legacy_records() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-directory-binding-{}",
            crate::docker::nonce()?
        ));
        let path = root.join("application.sqlite3");
        let directory = root.join("repo");
        fs::create_dir_all(&directory)?;
        let catalog = Catalog::open(path.clone())?;
        let project = catalog.projects()?.remove(0);
        let mut first = catalog.create_sandbox(project.id.clone(), "First".into())?;
        first.source = Some(SourceSelection {
            mode: SourceMode::CurrentCheckout,
            directory: directory.canonicalize()?,
            owned: false,
            revision: "fixture".into(),
        });
        catalog.save_sandbox(&first)?;
        let mut second = catalog.create_sandbox(project.id.clone(), "Legacy".into())?;
        let password = second.password.clone();
        second.source = first.source.clone();
        assert!(catalog.save_sandbox(&second).is_err());
        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&directory, &alias)?;
            second.source.as_mut().unwrap().directory = alias;
            assert!(catalog.save_sandbox(&second).is_err());
        }
        second.source = first.source.clone();
        // Simulate a pre-upgrade catalog containing two environments for one directory.
        catalog.db()?.execute(
            "UPDATE sandboxes SET json=?1 WHERE id=?2",
            params![serde_json::to_string(&second)?, second.id.as_str()],
        )?;
        drop(catalog);
        let catalog = Catalog::open(path)?;
        assert_eq!(catalog.sandboxes()?.len(), 2);
        assert_eq!(catalog.sandbox(&second.id)?.password, password);
        first.name = "Updated settings".into();
        catalog.save_sandbox(&first)?;
        let mut third = catalog.create_sandbox(project.id, "Third".into())?;
        third.source = first.source.clone();
        assert!(catalog.save_sandbox(&third).is_err());
        drop(catalog);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn project_history_is_explicit_unique_ordered_and_durable() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-history-{}", crate::docker::nonce()?));
        let path = root.join("application.sqlite3");
        let catalog = Catalog::open(path.clone())?;
        let a = catalog.projects()?.remove(0);
        let b = catalog.create_project("Second".into(), None, StorageConfig::default())?;
        assert!(catalog.recent_project_ids()?.is_empty());
        for id in [&a.id, &b.id, &a.id] {
            catalog.record_project_open(id)?;
        }
        let expected = vec![a.id.clone(), b.id.clone()];
        assert_eq!(catalog.recent_project_ids()?, expected);
        assert!(
            catalog
                .record_project_open(&ProjectId::try_from("missing".to_owned()).unwrap())
                .is_err()
        );
        assert_eq!(catalog.recent_project_ids()?, expected);
        drop(catalog);
        let reopened = Catalog::open(path)?;
        assert_eq!(reopened.recent_project_ids()?, expected);
        drop(reopened);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn v2_upgrade_preserves_catalog_without_inventing_history() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-history-upgrade-{}",
            crate::docker::nonce()?
        ));
        let path = root.join("application.sqlite3");
        let catalog = Catalog::open(path.clone())?;
        let project = catalog.projects()?.remove(0);
        let owner = catalog.owner.clone();
        drop(catalog);
        let db = Connection::open(&path)?;
        db.execute_batch("DROP TABLE project_open_history; DROP TABLE project_launch_profiles; PRAGMA user_version=2;")?;
        drop(db);
        let catalog = Catalog::open(path)?;
        assert_eq!(catalog.owner, owner);
        assert_eq!(
            catalog.project(&project.id)?.backup_root,
            project.backup_root
        );
        assert!(catalog.recent_project_ids()?.is_empty());
        assert_eq!(
            catalog
                .db()?
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            VERSION
        );
        assert!(root.join("migrations").read_dir()?.next().is_some());
        drop(catalog);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn concurrent_metadata_writers_share_one_connection() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-catalog-concurrent-{}",
            crate::docker::nonce()?
        ));
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let project = catalog.projects()?.remove(0);
        std::thread::scope(|scope| -> Result<()> {
            let jobs: Vec<_> = (0..4)
                .map(|worker| {
                    let catalog = catalog.clone();
                    let project = project.id.clone();
                    scope.spawn(move || -> Result<()> {
                        for index in 0..10 {
                            let sandbox = catalog
                                .create_sandbox(project.clone(), format!("{worker}-{index}"))?;
                            catalog.save_sandbox_state(
                                &sandbox.id,
                                &serde_json::json!({"worker":worker}),
                            )?;
                            let state: serde_json::Value = catalog.sandbox_state(&sandbox.id)?;
                            assert_eq!(state["worker"], worker);
                        }
                        Ok(())
                    })
                })
                .collect();
            for job in jobs {
                job.join().unwrap()?;
            }
            Ok(())
        })?;
        assert_eq!(catalog.sandboxes()?.len(), 40);
        drop(catalog);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn legacy_migration_preserves_paths_identity_credentials_and_generations() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("sandbox-migration-{}", crate::docker::nonce()?));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        let db = Connection::open(&path)?;
        db.execute_batch("CREATE TABLE sandbox_identity(id INTEGER PRIMARY KEY,owner TEXT,password TEXT,root_password TEXT); CREATE TABLE sandbox_state(id INTEGER PRIMARY KEY,json TEXT); CREATE TABLE backup_pair(id INTEGER PRIMARY KEY,manifest TEXT);")?;
        let owner = crate::docker::nonce()?;
        db.execute(
            "INSERT INTO sandbox_identity VALUES(1,?1,'password','root-password')",
            [&owner],
        )?;
        db.execute(
            "INSERT INTO sandbox_state VALUES(1,?1)",
            [r#"{"active":{"id":"existing"},"pending":null,"retired":[]}"#],
        )?;
        db.execute(
            "INSERT INTO backup_pair VALUES(1,?1)",
            [r#"{"generation":"pair-existing"}"#],
        )?;
        fs::create_dir_all(root.join("backups/pair-existing"))?;
        fs::write(root.join("backups/pair-existing/archive"), b"preserved")?;
        drop(db);
        let catalog = Catalog::open(path.clone())?;
        assert_eq!(catalog.owner, owner);
        let project = catalog.projects()?.remove(0);
        let sandbox = catalog.sandboxes()?.remove(0);
        assert_eq!(sandbox.root, root.join("sandboxes"));
        assert_eq!(sandbox.password, "password");
        assert_eq!(project.backup_root, root.join("backups"));
        assert_eq!(
            fs::read(root.join("backups/pair-existing/archive"))?,
            b"preserved"
        );
        let state: serde_json::Value = catalog.sandbox_state(&sandbox.id)?;
        assert_eq!(state["active"]["id"], "existing");
        assert!(root.join("migrations").read_dir()?.next().is_some());
        let reopened = Catalog::open(path)?;
        assert_eq!(reopened.projects()?.len(), 1);
        assert_eq!(reopened.sandboxes()?.len(), 1);
        let other = reopened.create_sandbox(project.id, "Other".into())?;
        assert_ne!(other.password, sandbox.password);
        assert_ne!(other.root, sandbox.root);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn failed_migration_rolls_back_and_newer_schema_is_rejected() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-migration-failure-{}",
            crate::docker::nonce()?
        ));
        fs::create_dir_all(&root)?;
        let path = root.join("application.sqlite3");
        let db = Connection::open(&path)?;
        db.execute_batch("CREATE TABLE backup_pair(id INTEGER PRIMARY KEY,manifest TEXT); INSERT INTO backup_pair VALUES(1,'invalid JSON');")?;
        drop(db);
        assert!(Catalog::open(path.clone()).is_err());
        let db = Connection::open(&path)?;
        assert!(!table(&db, "installation")?);
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            0
        );
        db.pragma_update(None, "user_version", VERSION + 1)?;
        drop(db);
        assert!(Catalog::open(path).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

#[cfg(test)]
mod manual_migration_tests {
    use super::*;
    #[test]
    fn v4_archives_launch_json_preserves_secrets_generations_and_is_repeatable() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("manual-migration-{}", crate::docker::nonce()?));
        let path = root.join("application.sqlite3");
        let catalog = Catalog::open(path.clone())?;
        let project = catalog.projects()?.remove(0);
        let mut sandbox = catalog.create_sandbox(project.id.clone(), "Existing".into())?;
        sandbox.compose = Some(ComposeLaunchSpec {
            files: vec!["private-compose.yml".into()],
            ..Default::default()
        });
        catalog.save_sandbox(&sandbox)?;
        let generation = serde_json::json!({"active":{"id":"fixture","ports":[13306,18123,19000]},"pending":{"id":"unfinished"},"retired":[{"id":"previous"}]});
        catalog.save_sandbox_state(&sandbox.id, &generation)?;
        let identity = catalog.owner.clone();
        let raw = serde_json::to_string(&sandbox)?;
        {
            let db = catalog.db()?;
            db.execute_batch("DROP TABLE legacy_launch_archive; DROP TABLE manual_settings; PRAGMA user_version=4;")?;
        }
        drop(catalog);
        let upgraded = Catalog::open(path.clone())?;
        assert_eq!(upgraded.owner, identity);
        let current = upgraded.sandbox(&sandbox.id)?;
        assert!(current.compose.is_none());
        assert_eq!(current.password, sandbox.password);
        assert_eq!(current.root, sandbox.root);
        assert_eq!(
            upgraded.sandbox_state::<serde_json::Value>(&sandbox.id)?,
            generation
        );
        let archived: String = upgraded.db()?.query_row(
            "SELECT json FROM legacy_launch_archive WHERE kind='sandbox' AND identity=?1",
            [sandbox.id.as_str()],
            |r| r.get(0),
        )?;
        assert_eq!(archived, raw);
        drop(upgraded);
        let reopened = Catalog::open(path)?;
        assert_eq!(
            reopened.sandbox_state::<serde_json::Value>(&sandbox.id)?,
            generation
        );
        assert!(root.join("migrations").read_dir()?.next().is_some());
        drop(reopened);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
