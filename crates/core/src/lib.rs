use anyhow::Result;
use serde::{Deserialize, Serialize};

mod identifiers;
pub mod operations;
pub mod tasks;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Light, Self::Dark, Self::System];

    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "Light",
            Self::Dark => "Dark",
            Self::System => "System",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct LogSettings {
    pub max_file_mib: u32,
    pub retention_days: u32,
    pub check_interval_hours: u32,
}
impl Default for LogSettings {
    fn default() -> Self {
        Self {
            max_file_mib: 10,
            retention_days: 7,
            check_interval_hours: 24,
        }
    }
}
impl LogSettings {
    pub fn validate(self) -> Result<()> {
        anyhow::ensure!(
            (1..=10240).contains(&self.max_file_mib),
            "File size must be between 1 and 10240 MiB"
        );
        anyhow::ensure!(
            (1..=36500).contains(&self.retention_days),
            "Retention must be between 1 and 36500 days"
        );
        anyhow::ensure!(
            (1..=87600).contains(&self.check_interval_hours),
            "Check interval must be between 1 and 87600 hours"
        );
        Ok(())
    }
    pub fn max_bytes(self) -> u64 {
        u64::from(self.max_file_mib) * 1024 * 1024
    }
    pub fn retention(self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.retention_days) * 86400)
    }
    pub fn interval_seconds(self) -> u64 {
        u64::from(self.check_interval_hours) * 3600
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StorageConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}
impl StorageConfig {
    /// Full-connection rules shared by the project form and the catalog.
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.access_key.is_empty()
                && !self.secret_key.is_empty()
                && !self.bucket.trim().is_empty()
                && !self.region.trim().is_empty(),
            "Enter the bucket, region and both keys"
        );
        anyhow::ensure!(
            self.endpoint.starts_with("https://") || self.endpoint.starts_with("http://"),
            "Storage endpoint must use HTTP(S)"
        );
        Ok(())
    }
}

pub const DEFAULT_PROJECT_ID: &str = "default";

/// A named backup set with its own S3 connection and sandbox. The id is stable while
/// the display name can change. `backups_dir` points the pair's archives at a project
/// folder instead of the application's backup directory; `storage` is the project's
/// own S3 connection — `None` marks an import-only project.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub s3_prefix: String,
    #[serde(default)]
    pub backups_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    pub storage: Option<StorageConfig>,
}

impl Project {
    pub fn default_project() -> Self {
        Self {
            id: DEFAULT_PROJECT_ID.into(),
            name: "Default".into(),
            s3_prefix: String::new(),
            backups_dir: None,
            storage: None,
        }
    }
    /// Full S3 key prefix for a source: `demo/` + `ch/` -> `demo/ch/`.
    pub fn prefix_for(&self, source: &str) -> String {
        format!("{}{}", self.s3_prefix, source)
    }
}

pub fn valid_project_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Normalizes a per-project S3 prefix: empty, or `demo/` with a trailing slash.
pub fn normalize_prefix(prefix: &str) -> Result<String> {
    let prefix = prefix.trim();
    anyhow::ensure!(
        prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/')),
        "Prefix may contain only latin letters, digits, '-', '_' and '/'"
    );
    anyhow::ensure!(!prefix.starts_with('/'), "Prefix must not start with '/'");
    anyhow::ensure!(!prefix.contains("//"), "Prefix must not contain '//'");
    if prefix.is_empty() {
        return Ok(String::new());
    }
    anyhow::ensure!(
        prefix.ends_with('/'),
        "Prefix must end with '/', for example 'demo/'"
    );
    Ok(prefix.to_string())
}
impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            endpoint: "https://services.mentormarketplace.ru:9443".into(),
            bucket: "ms-bucket".into(),
            region: "us-east-1".into(),
            access_key: String::new(),
            secret_key: String::new(),
        }
    }
}
