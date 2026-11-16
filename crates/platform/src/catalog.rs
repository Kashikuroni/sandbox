//! Single-profile application metadata: identity, storage, settings and sandbox state.
//!
//! The schema is created by one init migration. Databases from older multi-project
//! releases are never migrated: the file is archived next to the new database so a
//! fresh profile starts from scratch while the previous data stays inspectable.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

const VERSION: i64 = 1;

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
            // Old multi-project releases used versions up to 5; the fresh schema restarts at 1.
            // Distinguish them by table signature: a `projects` table means an old release.
            let legacy = if version == 0 {
                is_legacy(&probe)?
            } else if version > VERSION {
                table(&probe, "projects")?
            } else {
                false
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
                CREATE TABLE IF NOT EXISTS backup_pair(id INTEGER PRIMARY KEY CHECK(id=1), manifest TEXT NOT NULL);",
            )?;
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
    pub fn sandbox_state<T: DeserializeOwned + Default>(&self) -> Result<T> {
        self.setting("sandbox_state")
    }
    pub fn save_sandbox_state(&self, value: &impl Serialize) -> Result<()> {
        self.save_setting("sandbox_state", value)
    }
    pub fn backup_manifest(&self) -> Result<Option<String>> {
        Ok(self
            .db()?
            .query_row("SELECT manifest FROM backup_pair WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?)
    }
    pub fn save_backup_manifest(&self, manifest: &str) -> Result<()> {
        self.db()?.execute("INSERT INTO backup_pair(id,manifest) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET manifest=excluded.manifest", params![manifest])?;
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
        let state: serde_json::Value = catalog.sandbox_state()?;
        assert_eq!(state, serde_json::Value::Null);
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
        catalog.save_sandbox_state(&serde_json::json!({"active":{"id":"x"}}))?;
        let state: serde_json::Value = catalog.sandbox_state()?;
        assert_eq!(state["active"]["id"], "x");
        catalog.save_backup_manifest(r#"{"generation":"pair-1"}"#)?;
        assert_eq!(
            catalog.backup_manifest()?.as_deref(),
            Some(r#"{"generation":"pair-1"}"#)
        );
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
        let catalog = Catalog::open(path)?;
        catalog_roundtrip(catalog)?;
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
