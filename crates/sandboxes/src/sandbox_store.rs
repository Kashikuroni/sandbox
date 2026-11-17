//! Persistent sandbox identity and generations; credentials stay out of Compose and env.
use anyhow::{Result, ensure};
use sandbox_platform::catalog::Catalog;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub project: String,
    pub ports: [u16; 3],
    #[serde(default)]
    pub dynamic_ports: bool,
    pub backups: [String; 2],
    #[serde(default)]
    pub backup_set: Option<String>,
    pub created: String,
    pub tables: [u64; 2],
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ManagedResources {
    pub engine: String,
    pub containers: std::collections::BTreeMap<String, String>,
    pub volumes: Vec<String>,
    pub networks: Vec<String>,
    pub checked: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DatabaseEndpoint {
    pub ports: [u16; 3],
    pub hosts: [String; 3],
    pub network: String,
    pub aliases: [String; 2],
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub managed: std::collections::BTreeMap<String, ManagedResources>,
    #[serde(default)]
    pub endpoint: Option<DatabaseEndpoint>,
    pub active: Option<Instance>,
    pub pending: Option<Instance>,
    pub retired: Vec<Instance>,
}
#[derive(Clone)]
pub struct Store {
    pub catalog: Catalog,
    pub root: PathBuf,
    pub database: PathBuf,
    pub owner: String,
    pub password: String,
    pub root_password: String,
    /// The project whose state this store owns; instances and endpoints are isolated per project.
    pub project: String,
    /// The project's own backup folder, when the user chose one.
    pub backups_dir: Option<PathBuf>,
}
impl Store {
    pub fn open(catalog: Catalog, project: &sandbox_core::Project) -> Result<Self> {
        let root = catalog.root.join("sandboxes");
        fs::create_dir_all(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        ensure!(
            valid_id(&catalog.owner)
                && valid_id(&catalog.password)
                && valid_id(&catalog.root_password),
            "Invalid sandbox identity or credentials"
        );
        crate::logging::register_credentials(&catalog.password, &catalog.root_password);
        Ok(Self {
            root,
            database: catalog.database.clone(),
            owner: catalog.owner.clone(),
            password: catalog.password.clone(),
            root_password: catalog.root_password.clone(),
            project: project.id.clone(),
            backups_dir: project.backups_dir.clone(),
            catalog,
        })
    }
    pub fn cache(&self) -> Result<crate::backup_cache::Cache> {
        match &self.backups_dir {
            Some(directory) => Ok(crate::backup_cache::Cache::for_root(
                self.database.clone(),
                directory.clone(),
            )),
            None => crate::backup_cache::Cache::for_database(self.database.clone()),
        }
    }
    pub fn load(&self) -> Result<Saved> {
        let saved: Saved = self.catalog.project_state(&self.project)?;
        self.validate_saved(&saved)?;
        Ok(saved)
    }
    pub fn save(&self, saved: &Saved) -> Result<()> {
        self.catalog.save_project_state(&self.project, saved)
    }
    fn validate_saved(&self, saved: &Saved) -> Result<()> {
        for instance in saved
            .active
            .iter()
            .chain(saved.pending.iter())
            .chain(saved.retired.iter())
        {
            self.validate(instance)?;
        }
        Ok(())
    }
    pub fn validate(&self, instance: &Instance) -> Result<()> {
        ensure!(
            valid_id(&instance.id)
                && instance.project == format!("sp-{}-{}", &self.owner[..12], &instance.id[..12]),
            "Invalid sandbox identity"
        );
        Ok(())
    }
    pub fn directory(&self, instance: &Instance) -> Result<PathBuf> {
        self.validate(instance)?;
        Ok(self.root.join(&instance.id))
    }
    pub fn compose(&self, instance: &Instance) -> Result<PathBuf> {
        Ok(self.directory(instance)?.join("compose.json"))
    }
    pub fn container(&self, instance: &Instance, service: &str) -> String {
        format!("{}-{service}", instance.project)
    }
    pub fn volume(&self, instance: &Instance, index: usize) -> String {
        self.container(
            instance,
            if index == 0 {
                "mysql-data"
            } else {
                "clickhouse-data"
            },
        )
    }
}
pub fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
pub fn service_file(directory: &Path, name: &str, body: &str) -> Result<()> {
    crate::docker::private_file(&directory.join(name), body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandbox_core::Project;
    #[test]
    fn state_roundtrips_through_the_catalog() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-store-{}",
            sandbox_platform::docker::nonce()?
        ));
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let store = Store::open(catalog.clone(), &Project::default_project())?;
        assert_eq!(store.owner, catalog.owner);
        assert_eq!(store.root, catalog.root.join("sandboxes"));
        assert!(store.load()?.active.is_none());
        let id = crate::docker::nonce()?;
        let instance = Instance {
            project: format!("sp-{}-{}", &store.owner[..12], &id[..12]),
            id,
            ports: [3306, 8123, 9000],
            dynamic_ports: false,
            backups: Default::default(),
            backup_set: None,
            created: String::new(),
            tables: [0; 2],
        };
        let id = instance.id.clone();
        let saved = Saved {
            active: Some(instance),
            ..Default::default()
        };
        store.save(&saved)?;
        assert_eq!(store.load()?.active.unwrap().id, id);
        // The persisted JSON is opaque to the table; invalid identities are rejected on load.
        let raw = rusqlite::Connection::open(store.database.clone())?;
        let manifest: Option<String> = raw
            .query_row(
                "SELECT state FROM project_state WHERE project_id='default'",
                [],
                |r| r.get(0),
            )
            .map(Some)
            .unwrap_or(None);
        assert!(manifest.is_some());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
