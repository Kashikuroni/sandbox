use crate::{
    archive_check,
    backups::{self, Backup, DownloadError, StorageClient, StorageConfig},
};
use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use sandbox_core::Project;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

pub const SOURCES: [(&str, &str); 2] = [("ClickHouse", "ch/"), ("MySQL", "mysql/")];
pub const FILES: [&str; 2] = ["clickhouse.tar.zst", "mysql.xbstream.zst"];
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Where a pair came from. S3 pairs keep their storage identity for freshness
/// checks; imported pairs never compare against an S3 listing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Origin {
    S3 { endpoint: String, bucket: String },
    Imported,
}
impl Origin {
    pub fn new(config: &StorageConfig) -> Self {
        Self::S3 {
            endpoint: config.endpoint.trim_end_matches('/').into(),
            bucket: config.bucket.clone(),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub key: String,
    pub size: u64,
    pub modified: String,
    pub etag: Option<String>,
    pub sha256: String,
    #[serde(default)]
    pub local_modified: Option<FileTime>,
    #[serde(default)]
    pub verification_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileTime {
    seconds: u64,
    nanos: u32,
}
fn file_time(path: &Path, expected_size: u64) -> Result<FileTime> {
    let metadata = fs::symlink_metadata(path).context("Local file is missing")?;
    ensure!(
        metadata.file_type().is_file(),
        "Local copy is not a regular file"
    );
    ensure!(metadata.len() == expected_size, "Local file size changed");
    let modified = metadata.modified()?.duration_since(UNIX_EPOCH)?;
    Ok(FileTime {
        seconds: modified.as_secs(),
        nanos: modified.subsec_nanos(),
    })
}
impl Record {
    pub fn matches(&self, remote: &Backup) -> bool {
        self.key == remote.key
            && self.size == remote.size
            && self.modified == remote.modified.to_string()
            && self.etag == remote.etag
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pair {
    pub generation: String,
    pub origin: Origin,
    pub records: [Record; 2],
}
#[derive(Clone, Default)]
pub struct Snapshot {
    pub pair: Option<Pair>,
    pub valid: [bool; 2],
    pub warnings: Vec<String>,
}
impl Snapshot {
    pub fn missing(&self) -> bool {
        self.pair.is_none() || self.valid.contains(&false)
    }
    pub fn imported(&self) -> bool {
        self.pair
            .as_ref()
            .is_some_and(|pair| pair.origin == Origin::Imported)
    }
    pub fn current(&self, config: &StorageConfig, remote: &[Backup; 2]) -> bool {
        !self.missing()
            && self.pair.as_ref().is_some_and(|pair| {
                pair.origin == Origin::new(config)
                    && pair
                        .records
                        .iter()
                        .zip(remote)
                        .all(|(local, remote)| local.matches(remote))
            })
    }
}
#[derive(Clone)]
pub struct Cache {
    root: PathBuf,
    database: PathBuf,
}
impl Cache {
    pub fn directory(&self, generation: &str) -> Result<PathBuf> {
        ensure!(owned_name(generation, "pair-"), "Invalid backup generation");
        Ok(self.root.join(generation))
    }
    /// Name of the Docker volume that holds a generation's unpacked ClickHouse backup.
    /// Keyed by the generation, so a new backup set never reuses an older unpacked one.
    pub fn source_volume(&self, generation: &str) -> Result<String> {
        Self::backup_volume(generation)
    }
    /// The same name for a generation that is known to be valid, without a cache.
    pub fn backup_volume(generation: &str) -> Result<String> {
        ensure!(owned_name(generation, "pair-"), "Invalid backup generation");
        Ok(format!("sp-backup-{generation}"))
    }
    pub fn for_database(database: PathBuf) -> Result<Self> {
        let root = database
            .parent()
            .context("Application directory is missing")?
            .join("backups");
        Ok(Self { root, database })
    }
    /// A cache storing archives in a project-chosen folder instead of the
    /// application's backup directory.
    pub fn for_root(database: PathBuf, root: PathBuf) -> Self {
        Self { root, database }
    }
    /// The cache of a project: a project with a folder keeps its archives in
    /// that folder's `backups` subfolder, next to the user's own backups.
    pub fn for_project(database: PathBuf, project: &Project) -> Result<Self> {
        Self::for_folder(database, project.backups_dir.as_deref())
    }
    /// The cache of a project folder; `None` selects the application's backup
    /// directory.
    pub fn for_folder(database: PathBuf, folder: Option<&Path>) -> Result<Self> {
        match folder {
            Some(folder) => Ok(Self::for_root(database, folder.join("backups"))),
            None => Self::for_database(database),
        }
    }
    /// The manifest row's root key: the application's own directory keeps the
    /// historical empty string; project folders record their path.
    fn root_key(&self) -> String {
        let application = self.database.parent().map(|parent| parent.join("backups"));
        if application.as_ref() == Some(&self.root) {
            String::new()
        } else {
            self.root.display().to_string()
        }
    }
    fn connection(&self) -> Result<Connection> {
        let db = Connection::open(&self.database)?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        db.execute_batch("PRAGMA synchronous=FULL; CREATE TABLE IF NOT EXISTS backup_pair (project_id TEXT PRIMARY KEY, root TEXT NOT NULL DEFAULT '', manifest TEXT NOT NULL);")?;
        Ok(db)
    }
    fn lock(&self) -> Result<File> {
        self.named_lock(".lock", false)
    }
    fn named_lock(&self, name: &str, shared: bool) -> Result<File> {
        // Created when missing, never made private: the root may be a folder its
        // owner keeps their own archives in. The sets in it are closed instead.
        fs::create_dir_all(&self.root)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(name))?;
        if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        }
        .context("Backups are in use by another operation or application instance")?;
        Ok(file)
    }
    fn read_pair(&self, project: &str) -> Result<Option<Pair>> {
        let json: Option<String> = self
            .connection()?
            .query_row(
                "SELECT manifest FROM backup_pair WHERE project_id=?1",
                [project],
                |row| row.get(0),
            )
            .optional()?;
        let pair: Option<Pair> = json
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .context("Invalid local backup manifest")?;
        if let Some(pair) = &pair {
            ensure!(
                owned_name(&pair.generation, "pair-"),
                "Invalid backup generation"
            );
        }
        Ok(pair)
    }
    /// The manifest row with the root key it was stored under. A manifest that
    /// cannot be read counts as no pair, so nothing is moved on uncertain state.
    fn recorded(&self, project: &str) -> Result<(String, Option<Pair>)> {
        let row: Option<(String, String)> = self
            .connection()?
            .query_row(
                "SELECT root,manifest FROM backup_pair WHERE project_id=?1",
                [project],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.map_or((String::new(), None), |(root, manifest)| {
            (
                root,
                serde_json::from_str::<Pair>(&manifest)
                    .ok()
                    .filter(|pair| owned_name(&pair.generation, "pair-")),
            )
        }))
    }
    fn store_pair(&self, project: &str, pair: &Pair) -> Result<()> {
        self.connection()?.execute("INSERT INTO backup_pair(project_id,root,manifest) VALUES(?1,?2,?3) ON CONFLICT(project_id) DO UPDATE SET root=excluded.root,manifest=excluded.manifest", params![project, self.root_key(), serde_json::to_string(pair)?])?;
        Ok(())
    }
    /// Published generations stored in this cache's root. None when any such manifest
    /// is unreadable, so cleanup never deletes directories on uncertain state.
    fn current_generations(&self) -> Option<std::collections::HashSet<String>> {
        let manifests = self
            .connection()
            .ok()?
            .prepare("SELECT manifest FROM backup_pair WHERE root=?1")
            .ok()?
            .query_map(params![self.root_key()], |row| row.get::<_, String>(0))
            .ok()?
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()?;
        let mut keep = std::collections::HashSet::new();
        for manifest in manifests {
            let pair: Pair = serde_json::from_str(&manifest).ok()?;
            if !owned_name(&pair.generation, "pair-") {
                return None;
            }
            keep.insert(pair.generation);
        }
        Some(keep)
    }
    pub fn load(&self, project: &str) -> Result<Snapshot> {
        let _lock = self.named_lock(".lock", true)?;
        let mut pair = self.read_pair(project)?;
        let mut valid = [false; 2];
        let mut migrated = false;
        if let Some(pair) = &mut pair {
            let directory = self.root.join(&pair.generation);
            if fs::symlink_metadata(&directory).is_ok_and(|m| m.file_type().is_dir()) {
                for (index, record) in pair.records.iter_mut().enumerate() {
                    if let Ok(modified) = file_time(&directory.join(FILES[index]), record.size) {
                        // Older manifests already hold a digest from the original full check.
                        // Record a stat baseline once, without rereading gigabytes on upgrade.
                        if record.local_modified.is_none() && record.verification_error.is_none() {
                            record.local_modified = Some(modified.clone());
                            migrated = true;
                        }
                        valid[index] = record.local_modified.as_ref() == Some(&modified)
                            && record.verification_error.is_none();
                    }
                }
            }
            if migrated {
                self.store_pair(project, pair)?;
            }
        }
        let warnings = {
            drop(_lock);
            if let (Ok(_writer), Ok(_archive)) = (
                self.named_lock(".update.lock", false),
                self.named_lock(".lock", false),
            ) {
                self.cleanup()
            } else {
                Vec::new()
            }
        };
        Ok(Snapshot {
            pair,
            valid,
            warnings,
        })
    }
    pub fn lease(&self, project: &str) -> Result<BackupLease> {
        let lock = self.named_lock(".lock", true)?;
        let pair = self
            .read_pair(project)?
            .context("Download both backups first")?;
        let directory = self.root.join(&pair.generation);
        ensure!(
            fs::symlink_metadata(&directory)?.file_type().is_dir(),
            "Invalid local backup directory"
        );
        for (index, record) in pair.records.iter().enumerate() {
            let modified = file_time(&directory.join(FILES[index]), record.size)?;
            ensure!(
                record.verification_error.is_none(),
                "Local backup failed verification; download it again"
            );
            ensure!(
                record
                    .local_modified
                    .as_ref()
                    .is_none_or(|old| old == &modified),
                "Local backup changed; verify integrity or download again"
            );
        }
        Ok(BackupLease {
            _lock: lock,
            pair,
            directory,
        })
    }
    /// Removes the project's published pair: the manifest row and its directory. The
    /// files are removed from the recorded root and from this cache's root, covering
    /// projects whose folder was repointed after the pair was published. Exclusive
    /// locks guarantee no reader holds a lease on the files.
    pub fn remove_pair(&self, project: &str) -> Result<()> {
        let _update = self.named_lock(".update.lock", false)?;
        let _lock = self.named_lock(".lock", false)?;
        let row: Option<(String, String)> = self
            .connection()?
            .query_row(
                "SELECT root,manifest FROM backup_pair WHERE project_id=?1",
                [project],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        self.connection()?
            .execute("DELETE FROM backup_pair WHERE project_id=?1", [project])?;
        if let Some((recorded, manifest)) = row
            && let Ok(pair) = serde_json::from_str::<Pair>(&manifest)
            && owned_name(&pair.generation, "pair-")
        {
            let mut roots = vec![self.root.display().to_string()];
            if !recorded.is_empty() && !roots.contains(&recorded) {
                roots.push(recorded);
            }
            for root in roots {
                if let Err(error) = fs::remove_dir_all(Path::new(&root).join(&pair.generation)) {
                    tracing::warn!(target:"app::storage",%error,"Could not remove a deleted project's backup files");
                }
            }
        }
        Ok(())
    }
    fn cleanup(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let Some(keep) = self.current_generations() else {
            tracing::warn!(target:"app::storage","Skipped backup cleanup: a manifest is unreadable");
            return warnings;
        };
        let result = (|| -> Result<()> {
            for entry in fs::read_dir(&self.root)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !keep.contains(name.as_str())
                    && (owned_name(&name, "pair-") || owned_name(&name, ".pending-"))
                    && entry.file_type()?.is_dir()
                    && let Err(error) = fs::remove_dir_all(entry.path())
                {
                    warnings.push(format!("Could not remove old backup set {name}: {error}"));
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            warnings.push(format!("Backup cleanup failed: {error:#}"));
        }
        warnings
    }
    fn begin(&self, project: &str) -> Result<Pending> {
        let lock = self.named_lock(".update.lock", false)?;
        self.read_pair(project)?; // A corrupt pointer must never trigger destructive cleanup.
        let id = format!(
            "{}-{}-{}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let directory = self.root.join(format!(".pending-{id}"));
        private_set_directory(&directory)?;
        Ok(Pending {
            cache: self.clone(),
            project: project.to_string(),
            directory,
            generation: format!("pair-{id}"),
            _lock: lock,
            published: false,
        })
    }
}
pub struct BackupLease {
    _lock: File,
    pub pair: Pair,
    pub directory: PathBuf,
}

/// Brings a project folder to the current layout. Earlier versions used the
/// folder itself as the cache root, so the published pair, the lock files and
/// interrupted downloads lay next to the user's own files, and the folder was
/// made private. This moves the published pair into the folder's `backups`
/// subfolder, repoints its manifest and removes the app's leftover files. The
/// user's own files are never touched, a folder without such traces is left
/// alone, and repeating the move is harmless. Whichever way the set reached
/// the backups folder it is closed to its owner's user, as every set is, while
/// the folders around it keep the modes their owner gave them.
pub fn migrate_project_folder(database: &Path, project: &Project) -> Result<()> {
    let Some(folder) = &project.backups_dir else {
        return Ok(());
    };
    // A folder that cannot be read has nothing to move.
    let Some(left) = leftover_files(folder) else {
        return Ok(());
    };
    let cache = Cache::for_project(database.to_path_buf(), project)?;
    let earlier = Cache::for_root(database.to_path_buf(), folder.clone());
    let (recorded, pair) = cache.recorded(&project.id)?;
    // Only a valid manifest can establish that this project used the folder
    // as its backup root. Other tools can create files with the same names.
    let used_as_root = pair.is_some() && recorded == earlier.root_key();
    // A set the app keeps in the folder is its own: earlier versions left it
    // open and closed the folder instead.
    let close_set = || -> Result<()> {
        match &pair {
            Some(pair) => close_directory(&cache.root.join(&pair.generation))
                .with_context(|| format!("Could not close the backup set {}", pair.generation)),
            None => Ok(()),
        }
    };
    if !used_as_root {
        return close_set();
    }
    let mode = directory_mode(folder);
    {
        // The locks of the earlier root stop every other holder of these files.
        let _update = earlier.named_lock(".update.lock", false)?;
        let _lock = earlier.named_lock(".lock", false)?;
        if let Some(pair) = &pair {
            let current = cache.root.join(&pair.generation);
            let exists = |path: &Path| {
                fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
            };
            let previous = folder.join(&pair.generation);
            let relocated = if exists(&previous) && !exists(&current) {
                fs::create_dir_all(&cache.root).with_context(|| {
                    format!(
                        "Could not create the backups folder {}",
                        cache.root.display()
                    )
                })?;
                fs::rename(&previous, &current).with_context(|| {
                    format!(
                        "Could not move the backup set {} into the backups folder",
                        pair.generation
                    )
                })?;
                sync_directory(&cache.root)?;
                true
            } else {
                // Moved by an interrupted run; the manifest still has to follow.
                !exists(&previous) && exists(&current)
            };
            if relocated {
                cache.store_pair(&project.id, pair)?;
            }
        }
        for path in &left.pending {
            if let Err(error) = fs::remove_dir_all(path) {
                tracing::warn!(target:"app::storage",%error,path=%path.display(),"Could not remove an interrupted backup download from the project folder");
            }
        }
    }
    for path in &left.locks {
        if let Err(error) = fs::remove_file(path) {
            tracing::warn!(target:"app::storage",%error,path=%path.display(),"Could not remove a lock file from the project folder");
        }
    }
    close_set()?;
    restore_mode(folder, mode);
    Ok(())
}

/// Candidates for cleanup in a confirmed legacy root.
/// `None` when the folder cannot be read.
struct Leftovers {
    locks: Vec<PathBuf>,
    pending: Vec<PathBuf>,
}
fn leftover_files(folder: &Path) -> Option<Leftovers> {
    let mut left = Leftovers {
        locks: Vec::new(),
        pending: Vec::new(),
    };
    for entry in fs::read_dir(folder).ok()?.flatten() {
        // An entry that cannot be described is skipped; the pair itself is
        // looked for by name, whatever this scan finds.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let path = entry.path();
        if kind.is_dir() && owned_name(&name.to_string_lossy(), ".pending-") {
            left.pending.push(path);
        } else if kind.is_file() && matches!(name.to_str(), Some(".lock" | ".update.lock")) {
            left.locks.push(path);
        }
    }
    Some(left)
}

/// Creates the directory a set is collected in, readable by its owner alone
/// from its first byte: the archives are database dumps. The folder holding it
/// is left as its owner keeps it.
fn private_set_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(Into::into)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}
/// Closes a directory of archives that exists already: a set an earlier
/// version left open inside a folder it made private, or one just moved out
/// of such a folder. A link is not followed, as it may lead to files the app
/// does not own; whatever is not a directory is left to the readers of a set.
fn close_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::symlink_metadata(path)
            && metadata.file_type().is_dir()
            && metadata.permissions().mode() & 0o777 != 0o700
        {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
/// A directory's permission bits, where the platform has them.
fn directory_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}
/// Gives a project folder back the mode of a folder the app creates for a
/// project when an earlier version kept it private, which is also why its pair
/// lay in the root. Any other mode is its owner's and stays.
fn restore_mode(path: &Path, mode: Option<u32>) {
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let mode = if mode == 0o700 { 0o755 } else { mode };
        if directory_mode(path) != Some(mode)
            && let Err(error) =
                fs::set_permissions(path, fs::Permissions::from_mode(mode))
        {
            tracing::warn!(target:"app::storage",%error,path=%path.display(),"Could not restore the project folder's permissions");
        }
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn owned_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        let parts: Vec<_> = suffix.split('-').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    })
}
struct Pending {
    cache: Cache,
    project: String,
    directory: PathBuf,
    generation: String,
    _lock: File,
    published: bool,
}
impl Pending {
    #[cfg(test)]
    fn commit(mut self, pair: Pair) -> Result<Snapshot> {
        let _publication = Some(self.cache.named_lock(".lock", false)?);
        self.publish(pair)
    }
    fn publish(&mut self, pair: Pair) -> Result<Snapshot> {
        // Durable files first, then a single SQLite commit publishes both paths together.
        for name in FILES {
            File::open(self.directory.join(name))?.sync_all()?;
        }
        sync_directory(&self.directory)?;
        let ready = self.cache.root.join(&self.generation);
        fs::rename(&self.directory, &ready)?;
        self.directory = ready;
        sync_directory(&self.cache.root)?;
        self.cache.store_pair(&self.project, &pair)?;
        self.published = true;
        let warnings = self.cache.cleanup();
        Ok(Snapshot {
            pair: Some(pair),
            valid: [true; 2],
            warnings,
        })
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if self
            .directory
            .file_name()
            .is_some_and(|name| name == self.generation.as_str())
        {
            match self.cache.read_pair(&self.project) {
                Ok(Some(pair)) if pair.generation == self.generation => return,
                Err(error) => {
                    tracing::warn!(target:"app::storage",%error,"Retaining backup files because publication state is uncertain");
                    return;
                }
                _ => {}
            }
        }
        if !self.published
            && let Err(error) = fs::remove_dir_all(&self.directory)
        {
            tracing::warn!(target:"app::storage",%error,"Could not remove incomplete backup set");
        }
    }
}
fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Clone)]
pub struct UpdateControl {
    phase: std::sync::Arc<std::sync::atomic::AtomicU8>,
    sender: watch::Sender<bool>,
}
impl Default for UpdateControl {
    fn default() -> Self {
        Self::new()
    }
}
impl UpdateControl {
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self {
            phase: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            sender,
        }
    }
    pub fn cancel(&self) -> bool {
        if self
            .phase
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.sender.send_replace(true);
            true
        } else {
            false
        }
    }
    fn cancelled(&self) -> bool {
        self.phase.load(Ordering::SeqCst) == 1
    }
    fn begin_publish(&self) -> Result<()> {
        self.phase
            .compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| anyhow::anyhow!("Backup update cancelled"))?;
        Ok(())
    }
}

pub enum Progress {
    Started(usize),
    Bytes(usize, u64),
    WaitingForVerification(usize),
    Verifying(usize),
    VerificationBytes(usize, u64, u64),
    VerificationFailed(usize),
    Verified(usize),
    WaitingForReaders,
    Publishing,
}
pub async fn update(
    cache: Cache,
    project: &str,
    config: StorageConfig,
    remote: [Backup; 2],
    control: UpdateControl,
    mut progress: impl FnMut(Progress) + Send,
) -> std::result::Result<Snapshot, DownloadError> {
    let cancel = control.sender.subscribe();
    let project = project.to_string();
    let result = async {
        let pending = tokio::task::spawn_blocking(move || cache.begin(&project)).await??;
        let client = config.client().await?;
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let verifier = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let mut tasks = tokio::task::JoinSet::new();
        for (index, backup) in remote.into_iter().enumerate() {
            let path = pending.directory.join(FILES[index]);
            let client = client.clone();
            let bucket = config.bucket.clone();
            let events = events.clone();
            let check_cancel = cancel.clone();
            let verifier = verifier.clone();
            tasks.spawn(async move {
                let _ = events.send(Progress::Started(index));
                backups::download(
                    &client,
                    &bucket,
                    &backup,
                    &path,
                    check_cancel.clone(),
                    |bytes| {
                        let _ = events.send(Progress::Bytes(index, bytes));
                    },
                )
                .await
                .map_err(|error| match error {
                    DownloadError::Cancelled => anyhow::anyhow!("Cancelled"),
                    DownloadError::Failed(error) => anyhow::anyhow!(error),
                })?;
                let _ = events.send(Progress::WaitingForVerification(index));
                // Downloads overlap, but only one archive consumes verification CPU/I/O.
                let permit = verifier.acquire_owned().await?;
                let size = backup.size;
                let record = tokio::task::spawn_blocking(move || -> Result<Record> {
                    let _permit = permit;
                    ensure!(!*check_cancel.borrow(), "Cancelled");
                    let _ = events.send(Progress::Verifying(index));
                    let before = file_time(&path, size)?;
                    let digest = archive_check::verify_with_progress(
                        &path,
                        index,
                        &check_cancel,
                        |bytes| {
                            let _ = events.send(Progress::VerificationBytes(index, bytes, size));
                        },
                    )?;
                    let after = file_time(&path, size)?;
                    ensure!(before == after, "File changed during verification");
                    let _ = events.send(Progress::Verified(index));
                    Ok(Record {
                        key: backup.key,
                        size,
                        modified: backup.modified.to_string(),
                        etag: backup.etag,
                        sha256: digest,
                        local_modified: Some(after),
                        verification_error: None,
                    })
                })
                .await??;
                Ok::<_, anyhow::Error>((index, record))
            });
        }
        drop(events);
        let records = collect_records(tasks, receiver, &control, &mut progress).await?;
        anyhow::ensure!(!*cancel.borrow(), "Cancelled");
        let pair = Pair {
            generation: pending.generation.clone(),
            origin: Origin::new(&config),
            records,
        };
        publish_pair(pending, pair, &control, &mut progress).await
    }
    .await;
    result.map_err(|error: anyhow::Error| {
        if control.cancelled() {
            DownloadError::Cancelled
        } else {
            DownloadError::Failed(format!("{error:#}"))
        }
    })
}

/// Copies a pair of local archive files into the cache with the same verification
/// and publication guarantees as an S3 update. The selected source files stay
/// untouched; the pair remains available across restarts like any downloaded pair.
pub async fn import(
    cache: Cache,
    project: &str,
    files: [PathBuf; 2],
    control: UpdateControl,
    mut progress: impl FnMut(Progress) + Send,
) -> std::result::Result<Snapshot, DownloadError> {
    let cancel = control.sender.subscribe();
    let project = project.to_string();
    let result = async {
        let pending = tokio::task::spawn_blocking(move || cache.begin(&project)).await??;
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let verifier = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let mut tasks = tokio::task::JoinSet::new();
        for (index, source) in files.into_iter().enumerate() {
            let path = pending.directory.join(FILES[index]);
            let events = events.clone();
            let check_cancel = cancel.clone();
            let verifier = verifier.clone();
            tasks.spawn(async move {
                let _ = events.send(Progress::Started(index));
                let copy_events = events.clone();
                let copy_cancel = check_cancel.clone();
                let copy_path = path.clone();
                let (size, modified, key) =
                    tokio::task::spawn_blocking(move || -> Result<(u64, String, String)> {
                        ensure!(!*copy_cancel.borrow(), "Cancelled");
                        let metadata = fs::symlink_metadata(&source)
                            .with_context(|| format!("Could not read {}", source.display()))?;
                        ensure!(
                            metadata.file_type().is_file(),
                            "Selected path is not a regular file"
                        );
                        ensure!(metadata.len() > 0, "Selected file is empty");
                        let modified = metadata.modified()?.duration_since(UNIX_EPOCH)?;
                        let key = source
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .filter(|name| !name.is_empty())
                            .unwrap_or_else(|| FILES[index].to_string());
                        let mut reader = File::open(&source)
                            .with_context(|| format!("Could not open {}", source.display()))?;
                        let mut writer = File::create(&copy_path)?;
                        let mut copied = 0u64;
                        let mut buffer = [0u8; 512 * 1024];
                        loop {
                            ensure!(!*copy_cancel.borrow(), "Cancelled");
                            let read = std::io::Read::read(&mut reader, &mut buffer)?;
                            if read == 0 {
                                break;
                            }
                            std::io::Write::write_all(&mut writer, &buffer[..read])?;
                            copied += read as u64;
                            let _ = copy_events.send(Progress::Bytes(index, copied));
                        }
                        writer.sync_all()?;
                        ensure!(
                            copied == metadata.len(),
                            "Selected file changed while copying"
                        );
                        Ok((
                            metadata.len(),
                            aws_sdk_s3::primitives::DateTime::from_secs(modified.as_secs() as i64)
                                .to_string(),
                            key,
                        ))
                    })
                    .await??;
                let _ = events.send(Progress::WaitingForVerification(index));
                // Copies overlap, but only one archive consumes verification CPU/I/O.
                let permit = verifier.acquire_owned().await?;
                let record = tokio::task::spawn_blocking(move || -> Result<Record> {
                    let _permit = permit;
                    ensure!(!*check_cancel.borrow(), "Cancelled");
                    let _ = events.send(Progress::Verifying(index));
                    let before = file_time(&path, size)?;
                    let digest = archive_check::verify_with_progress(
                        &path,
                        index,
                        &check_cancel,
                        |bytes| {
                            let _ = events.send(Progress::VerificationBytes(index, bytes, size));
                        },
                    )?;
                    let after = file_time(&path, size)?;
                    ensure!(before == after, "File changed during verification");
                    let _ = events.send(Progress::Verified(index));
                    Ok(Record {
                        key,
                        size,
                        modified,
                        etag: None,
                        sha256: digest,
                        local_modified: Some(after),
                        verification_error: None,
                    })
                })
                .await??;
                Ok::<_, anyhow::Error>((index, record))
            });
        }
        drop(events);
        let records = collect_records(tasks, receiver, &control, &mut progress).await?;
        anyhow::ensure!(!*cancel.borrow(), "Cancelled");
        let pair = Pair {
            generation: pending.generation.clone(),
            origin: Origin::Imported,
            records,
        };
        publish_pair(pending, pair, &control, &mut progress).await
    }
    .await;
    result.map_err(|error: anyhow::Error| {
        if control.cancelled() {
            DownloadError::Cancelled
        } else {
            DownloadError::Failed(format!("{error:#}"))
        }
    })
}

/// Joins both workers, forwarding their progress. Cooperatively stops and joins
/// every worker before Pending can remove its directory; aborting a task would
/// leave its blocking verifier running.
async fn collect_records(
    mut tasks: tokio::task::JoinSet<anyhow::Result<(usize, Record)>>,
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<Progress>,
    control: &UpdateControl,
    progress: &mut impl FnMut(Progress),
) -> Result<[Record; 2]> {
    let mut records = [None, None];
    let mut failure = None;
    while !tasks.is_empty() {
        tokio::select! {
            Some(event) = receiver.recv() => progress(event),
            Some(result) = tasks.join_next() => {
                match result.map_err(anyhow::Error::from).and_then(|result| result) {
                    Ok((index, record)) => records[index] = Some(record),
                    Err(error) => {
                        if failure.is_none() {
                            failure = Some(error);
                            // Stop siblings without marking an internal error as user cancellation.
                            control.sender.send_replace(true);
                        }
                    }
                }
            }
        }
    }
    while let Some(event) = receiver.recv().await {
        progress(event);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(records.map(|record| record.expect("Both backup workers succeeded")))
}

/// Waits for every reader lease, then atomically publishes files and manifest.
async fn publish_pair(
    pending: Pending,
    pair: Pair,
    control: &UpdateControl,
    progress: &mut impl FnMut(Progress),
) -> Result<Snapshot> {
    progress(Progress::WaitingForReaders);
    let publication = loop {
        ensure!(!control.cancelled(), "Cancelled");
        match pending.cache.named_lock(".lock", false) {
            Ok(lock) => break Some(lock),
            Err(error) => {
                if !error.chain().any(|error| {
                    matches!(
                        error.downcast_ref::<std::fs::TryLockError>(),
                        Some(std::fs::TryLockError::WouldBlock)
                    )
                }) {
                    return Err(error);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    };
    control.begin_publish()?;
    progress(Progress::Publishing);
    tokio::task::spawn_blocking(move || {
        let _publication = publication;
        let mut pending = pending;
        pending.publish(pair)
    })
    .await?
}

// Read-only archive checks; only verification metadata is updated after completion.
pub fn verify_local(
    cache: Cache,
    project: &str,
    control: UpdateControl,
    mut progress: impl FnMut(Progress),
) -> std::result::Result<Snapshot, DownloadError> {
    let cancel = control.sender.subscribe();
    let result = (|| -> Result<Snapshot> {
        let _lock = cache.lock()?;
        let mut pair = cache
            .read_pair(project)?
            .context("No local backups to verify")?;
        let directory = cache.root.join(&pair.generation);
        ensure!(
            fs::symlink_metadata(&directory)?.file_type().is_dir(),
            "Local backup directory is missing or invalid"
        );
        let mut valid = [false; 2];
        for (index, record) in pair.records.iter_mut().enumerate() {
            ensure!(!*cancel.borrow(), "Verification cancelled");
            progress(Progress::Verifying(index));
            let path = directory.join(FILES[index]);
            let check = (|| -> Result<FileTime> {
                let before = file_time(&path, record.size)?;
                let digest = archive_check::verify_with_progress(&path, index, &cancel, |bytes| {
                    progress(Progress::VerificationBytes(index, bytes, record.size));
                })?;
                ensure!(
                    digest == record.sha256,
                    "SHA-256 differs from the downloaded backup"
                );
                let after = file_time(&path, record.size)?;
                ensure!(before == after, "File changed during verification");
                Ok(after)
            })();
            ensure!(!*cancel.borrow(), "Verification cancelled");
            match check {
                Ok(modified) => {
                    valid[index] = true;
                    record.local_modified = Some(modified);
                    record.verification_error = None;
                    progress(Progress::Verified(index));
                }
                Err(error) => {
                    record.verification_error = Some(format!("{error:#}"));
                    progress(Progress::VerificationFailed(index));
                }
            }
        }
        control.begin_publish()?;
        progress(Progress::Publishing);
        cache.store_pair(project, &pair)?;
        Ok(Snapshot {
            pair: Some(pair),
            valid,
            warnings: Vec::new(),
        })
    })();
    result.map_err(|error| {
        if control.cancelled() {
            DownloadError::Cancelled
        } else {
            DownloadError::Failed(format!("{error:#}"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_check::fixtures;
    const DEFAULT: &str = "default";
    fn cache(label: &str) -> Cache {
        let directory = std::env::temp_dir().join(format!(
            "sandbox-cache-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        Cache {
            root: directory.join("backups"),
            database: directory.join("application.sqlite3"),
        }
    }
    fn install(cache: &Cache, project: &str, config: &StorageConfig) -> Result<Snapshot> {
        let pending = cache.begin(project)?;
        let mut records = Vec::new();
        let (_, cancel) = watch::channel(false);
        for (index, name) in FILES.iter().enumerate() {
            let bytes = fixtures::compress(&if index == 0 {
                fixtures::tar_bytes()
            } else {
                fixtures::xb_bytes()
            });
            let path = pending.directory.join(name);
            fs::write(&path, &bytes)?;
            records.push(Record {
                key: format!("{}/old", SOURCES[index].1),
                size: bytes.len() as u64,
                modified: "2026-01-01T00:00:00Z".into(),
                etag: Some("old".into()),
                sha256: archive_check::verify(&path, index, &cancel)?,
                local_modified: Some(file_time(&path, bytes.len() as u64)?),
                verification_error: None,
            });
        }
        let pair = Pair {
            generation: pending.generation.clone(),
            origin: Origin::new(config),
            records: records.try_into().unwrap(),
        };
        pending.commit(pair)
    }
    #[test]
    fn abandoned_updates_recover_and_corrupt_local_files_require_download() -> Result<()> {
        let cache = cache("recovery");
        let config = StorageConfig::default();
        let old = install(&cache, DEFAULT, &config)?.pair.unwrap();
        {
            let pending = cache.begin(DEFAULT)?;
            fs::write(pending.directory.join(FILES[0]), b"partial")?;
        }
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            old.generation
        );
        let stale = cache.root.join(".pending-123-4-5");
        fs::create_dir(&stale)?;
        assert!(!cache.load(DEFAULT)?.missing());
        assert!(!stale.exists());
        let path = cache.root.join(&old.generation).join(FILES[1]);
        let mut data = fs::read(&path)?;
        data[5] ^= 1;
        fs::write(&path, data)?;
        let snapshot = cache.load(DEFAULT)?;
        assert!(snapshot.valid[0]);
        assert!(!snapshot.valid[1]);
        assert!(snapshot.missing());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn quick_check_uses_metadata_and_explicit_verification_persists_corruption() -> Result<()> {
        let cache = cache("quick-check");
        let pair = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        let path = cache.root.join(&pair.generation).join(FILES[0]);
        let modified = fs::metadata(&path)?.modified()?;
        let mut bytes = fs::read(&path)?;
        bytes[0] ^= 1;
        fs::write(&path, bytes)?;
        // Same size and mtime intentionally evade stat checks: load must not hash.
        File::open(&path)?.set_times(fs::FileTimes::new().set_modified(modified))?;
        assert!(!cache.load(DEFAULT)?.missing());
        let mut checked = Vec::new();
        let snapshot = verify_local(cache.clone(), DEFAULT, UpdateControl::new(), |event| {
            if let Progress::Verifying(index) = event {
                checked.push(index);
            }
        })
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(checked, vec![0, 1]);
        assert_eq!(snapshot.valid, [false, true]);
        assert!(
            snapshot.pair.unwrap().records[0]
                .verification_error
                .is_some()
        );
        assert_eq!(cache.load(DEFAULT)?.valid, [false, true]);
        assert!(path.exists()); // Verification never removes local files.
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn changed_mtime_requires_verification_and_success_refreshes_the_baseline() -> Result<()> {
        let cache = cache("mtime");
        let pair = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        let path = cache.root.join(&pair.generation).join(FILES[1]);
        let modified = fs::metadata(&path)?.modified()? + std::time::Duration::from_secs(2);
        File::open(&path)?.set_times(fs::FileTimes::new().set_modified(modified))?;
        assert_eq!(cache.load(DEFAULT)?.valid, [true, false]);
        let mut progress = [0; 2];
        let snapshot = verify_local(cache.clone(), DEFAULT, UpdateControl::new(), |event| {
            if let Progress::VerificationBytes(index, bytes, total) = event {
                assert!(bytes <= total);
                assert!(bytes >= progress[index]);
                progress[index] = bytes;
            }
        })
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(!snapshot.missing());
        assert_eq!(progress, pair.records.map(|record| record.size));
        assert!(!cache.load(DEFAULT)?.missing());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn legacy_manifest_gains_a_metadata_baseline_without_losing_source_identity() -> Result<()> {
        let cache = cache("legacy-metadata");
        let pair = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        let mut legacy = serde_json::to_value(&pair)?;
        for record in legacy["records"].as_array_mut().unwrap() {
            record.as_object_mut().unwrap().remove("local_modified");
            record.as_object_mut().unwrap().remove("verification_error");
        }
        cache.connection()?.execute(
            "UPDATE backup_pair SET manifest=?1 WHERE project_id='default'",
            params![legacy.to_string()],
        )?;
        let snapshot = cache.load(DEFAULT)?;
        assert!(!snapshot.missing());
        let migrated = cache.read_pair(DEFAULT)?.unwrap();
        assert_eq!(migrated.generation, pair.generation);
        for (index, record) in migrated.records.iter().enumerate() {
            assert!(record.local_modified.is_some());
            assert_eq!(record.sha256, pair.records[index].sha256);
            assert_eq!(record.key, pair.records[index].key);
        }
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn cancelled_manual_verification_preserves_manifest_and_files() -> Result<()> {
        let cache = cache("verify-cancel");
        let pair = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        let before = serde_json::to_value(&cache.read_pair(DEFAULT)?)?;
        let control = UpdateControl::new();
        let action = control.clone();
        let result = verify_local(cache.clone(), DEFAULT, control, |event| {
            if matches!(event, Progress::Verified(0)) {
                assert!(action.cancel());
            }
        });
        assert!(matches!(result, Err(DownloadError::Cancelled)));
        assert_eq!(serde_json::to_value(cache.read_pair(DEFAULT)?)?, before);
        assert!(!cache.load(DEFAULT)?.missing());
        assert!(cache.root.join(pair.generation).join(FILES[0]).exists());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn restore_lease_pins_the_pair_and_rejects_changed_files() -> Result<()> {
        let cache = cache("restore-lease");
        let pair = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        let lease = cache.lease(DEFAULT)?;
        assert_eq!(lease.pair.generation, pair.generation);
        let pending = cache.begin(DEFAULT)?;
        assert!(
            cache.lock().is_err(),
            "publication must wait for the pinned reader"
        );
        assert!(
            !cache.load(DEFAULT)?.missing(),
            "readers keep working during an update"
        );
        drop(pending);
        drop(lease);
        let path = cache.root.join(pair.generation).join(FILES[0]);
        fs::write(&path, b"changed")?;
        assert!(cache.lease(DEFAULT).is_err());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn projects_keep_their_own_pairs() -> Result<()> {
        let cache = cache("multi-project");
        let config = StorageConfig::default();
        let first = install(&cache, DEFAULT, &config)?.pair.unwrap();
        let second = install(&cache, "demo", &config)?.pair.unwrap();
        assert_ne!(first.generation, second.generation);
        assert!(cache.root.join(&first.generation).exists());
        assert!(cache.root.join(&second.generation).exists());
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            first.generation
        );
        assert_eq!(
            cache.load("demo")?.pair.unwrap().generation,
            second.generation
        );
        // Publishing a new generation for one project must not touch the other's files.
        let third = install(&cache, "demo", &config)?.pair.unwrap();
        assert!(!cache.root.join(&second.generation).exists());
        assert!(cache.root.join(&first.generation).exists());
        assert_eq!(
            cache.load("demo")?.pair.unwrap().generation,
            third.generation
        );
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            first.generation
        );
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn remove_pair_deletes_only_that_project() -> Result<()> {
        let cache = cache("remove-pair");
        let config = StorageConfig::default();
        let kept = install(&cache, DEFAULT, &config)?.pair.unwrap();
        let removed = install(&cache, "demo", &config)?.pair.unwrap();
        cache.remove_pair("demo")?;
        assert!(cache.read_pair("demo")?.is_none());
        assert!(!cache.root.join(&removed.generation).exists());
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            kept.generation
        );
        assert!(cache.root.join(&kept.generation).exists());
        // A lease pins the pair: removal waits instead of deleting live files.
        let lease = cache.lease(DEFAULT)?;
        assert!(cache.remove_pair(DEFAULT).is_err());
        drop(lease);
        cache.remove_pair(DEFAULT)?;
        assert!(cache.read_pair(DEFAULT)?.is_none());
        assert!(!cache.root.join(&kept.generation).exists());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    fn import_sources(cache: &Cache) -> Result<[PathBuf; 2]> {
        let directory = cache
            .database
            .parent()
            .unwrap()
            .join("import-sources")
            .join(format!("{}", SEQUENCE.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&directory)?;
        let files = [
            directory.join("in-clickhouse.tar.zst"),
            directory.join("in-mysql.xbstream.zst"),
        ];
        fs::write(&files[0], fixtures::compress(&fixtures::tar_bytes()))?;
        fs::write(&files[1], fixtures::compress(&fixtures::xb_bytes()))?;
        Ok(files)
    }
    #[tokio::test]
    async fn imported_local_files_publish_an_imported_pair() -> Result<()> {
        let cache = cache("import");
        let sources = import_sources(&cache)?;
        let snapshot = import(
            cache.clone(),
            DEFAULT,
            sources,
            UpdateControl::new(),
            |_| {},
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert!(!snapshot.missing());
        assert!(snapshot.imported());
        let loaded = cache.load(DEFAULT)?;
        assert!(!loaded.missing());
        assert!(loaded.imported());
        let lease = cache.lease(DEFAULT)?;
        assert_eq!(lease.pair.origin, Origin::Imported);
        // The selected source files stay untouched.
        assert!(lease.pair.records[0].key.contains("clickhouse"));
        assert!(lease.pair.records[1].key.contains("mysql"));
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn project_folders_are_isolated_from_the_application_root() -> Result<()> {
        let cache = cache("roots");
        let config = StorageConfig::default();
        let folder = cache
            .database
            .parent()
            .unwrap()
            .join("project-folder")
            .join(format!("{}", SEQUENCE.fetch_add(1, Ordering::Relaxed)));
        let external = Cache::for_root(cache.database.clone(), folder.clone());
        let app = install(&cache, DEFAULT, &config)?.pair.unwrap();
        let owned = install(&external, "demo", &config)?.pair.unwrap();
        // Each cache resolves only its own pair.
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            app.generation
        );
        assert_eq!(
            external.load("demo")?.pair.unwrap().generation,
            owned.generation
        );
        // Application-root cleanup never touches the project folder and vice versa.
        assert!(folder.join(&owned.generation).exists());
        assert!(cache.root.join(&app.generation).exists());
        // A stale pending set in the external root is swept by the external cache only.
        let stale = folder.join(".pending-9-9-9");
        fs::create_dir(&stale)?;
        assert!(cache.load(DEFAULT).is_ok());
        assert!(stale.exists());
        assert!(external.load("demo").is_ok());
        assert!(!stale.exists());
        // Removing the external project deletes its row and its own files only.
        external.remove_pair("demo")?;
        assert!(external.read_pair("demo")?.is_none());
        assert!(!folder.join(&owned.generation).exists());
        assert!(cache.root.join(&app.generation).exists());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[tokio::test]
    async fn failed_import_preserves_the_previous_pair() -> Result<()> {
        let cache = cache("import-failure");
        let config = StorageConfig::default();
        let old = install(&cache, DEFAULT, &config)?.pair.unwrap();
        let sources = import_sources(&cache)?;
        fs::write(&sources[0], fixtures::compress(b"not a tar archive"))?;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            import(
                cache.clone(),
                DEFAULT,
                sources,
                UpdateControl::new(),
                |_| {},
            ),
        )
        .await?;
        assert!(matches!(result, Err(DownloadError::Failed(_))));
        assert_no_pending(&cache)?;
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            old.generation
        );
        assert!(cache.root.join(&old.generation).exists());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn readers_share_archives_and_block_only_publication_and_cleanup() -> Result<()> {
        let legacy = cache("shared-readers");
        let cache = legacy;
        let pair = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        let first = cache.lease(DEFAULT)?;
        let second = cache.lease(DEFAULT)?;
        assert!(!cache.load(DEFAULT)?.missing());
        let pending = cache.begin(DEFAULT)?;
        assert!(cache.lock().is_err());
        assert!(cache.begin(DEFAULT).is_err());
        assert!(!cache.load(DEFAULT)?.missing());
        drop(first);
        assert!(cache.lock().is_err());
        drop(second);
        assert!(cache.lock().is_ok());
        drop(pending);
        assert!(cache.root.join(pair.generation).exists());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn lock_and_invalid_manifest_never_delete_current_files() -> Result<()> {
        let cache = cache("lock");
        let old = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap();
        {
            let _pending = cache.begin(DEFAULT)?;
            assert!(!cache.load(DEFAULT)?.missing());
        }
        cache.connection()?.execute(
            "UPDATE backup_pair SET manifest='invalid' WHERE project_id='default'",
            [],
        )?;
        assert!(cache.load(DEFAULT).is_err());
        assert!(cache.root.join(old.generation).exists());
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn sqlite_failure_preserves_the_previous_generation() -> Result<()> {
        let cache = cache("sqlite-failure");
        let config = StorageConfig::default();
        let old = install(&cache, DEFAULT, &config)?.pair.unwrap();
        cache.connection()?.execute_batch("CREATE TRIGGER fail_publish BEFORE UPDATE ON backup_pair BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;")?;
        assert!(install(&cache, DEFAULT, &config).is_err());
        let snapshot = cache.load(DEFAULT)?;
        assert!(!snapshot.missing());
        assert_eq!(snapshot.pair.unwrap().generation, old.generation);
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn cancellation_and_publication_have_one_atomic_winner() {
        for _ in 0..32 {
            let control = UpdateControl::new();
            let other = control.clone();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let ready = barrier.clone();
            let thread = std::thread::spawn(move || {
                ready.wait();
                other.cancel()
            });
            barrier.wait();
            let published = control.begin_publish().is_ok();
            let cancelled = thread.join().unwrap();
            assert_ne!(published, cancelled);
            assert_eq!(control.cancelled(), cancelled);
        }
        let control = UpdateControl::new();
        assert!(control.cancel());
        assert!(control.begin_publish().is_err());
        let control = UpdateControl::new();
        assert!(control.begin_publish().is_ok());
        assert!(!control.cancel());
    }
    #[test]
    fn freshness_compares_both_records_and_storage_origin() -> Result<()> {
        let cache = cache("freshness");
        let config = StorageConfig::default();
        let mut snapshot = install(&cache, DEFAULT, &config)?;
        let pair = snapshot.pair.as_mut().unwrap();
        let remote = std::array::from_fn(|index| {
            let modified = aws_sdk_s3::primitives::DateTime::from_secs(1);
            pair.records[index].modified = modified.to_string();
            Backup {
                key: pair.records[index].key.clone(),
                size: pair.records[index].size,
                modified,
                etag: pair.records[index].etag.clone(),
            }
        });
        assert!(snapshot.current(&config, &remote));
        let mut changed = remote.clone();
        changed[1].etag = Some("new".into());
        assert!(!snapshot.current(&config, &changed));
        let mut other_source = config.clone();
        other_source.bucket = "other".into();
        assert!(!snapshot.current(&other_source, &remote));
        snapshot.valid[0] = false;
        assert!(!snapshot.current(&config, &remote));
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    fn scripted_server(
        respond: impl FnOnce([std::net::TcpStream; 2]) -> Result<()> + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Result<()>>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let task = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut streams = [None, None];
            // Neither request gets a response until BOTH arrive. Sequential
            // downloads cannot pass this barrier, even with tiny fixtures.
            for _ in 0..2 {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            ensure!(
                                std::time::Instant::now() < deadline,
                                "Both downloads must start in parallel"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(error) => return Err(error.into()),
                    }
                };
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
                stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
                let mut bytes = Vec::new();
                let mut byte = [0];
                while !bytes.ends_with(b"\r\n\r\n") {
                    ensure!(stream.read(&mut byte)? != 0, "Incomplete request");
                    bytes.push(byte[0]);
                }
                let index = if bytes.starts_with(b"GET /test/ch/") {
                    0
                } else {
                    ensure!(bytes.starts_with(b"GET /test/mysql/"), "Unexpected request");
                    1
                };
                ensure!(
                    streams[index].replace(stream).is_none(),
                    "Duplicate request"
                );
            }
            respond(streams.map(Option::unwrap))
        });
        (format!("http://{addr}"), task)
    }
    fn response(stream: &mut std::net::TcpStream, body: &[u8]) -> Result<()> {
        use std::io::Write;
        let result = (|| -> std::io::Result<()> {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(body)
        })();
        match result {
            // Fail-fast cancellation may close the sibling before its response.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                Ok(())
            }
            result => Ok(result?),
        }
    }
    fn server(bodies: [Vec<u8>; 2]) -> (String, std::thread::JoinHandle<Result<()>>) {
        scripted_server(move |streams| {
            for (mut stream, body) in streams.into_iter().zip(bodies) {
                response(&mut stream, &body)?;
            }
            Ok(())
        })
    }
    fn stall(stream: &mut std::net::TcpStream, body: &[u8]) -> Result<()> {
        use std::io::Write;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        stream.write_all(&body[..1])?;
        Ok(())
    }
    fn expect_disconnect(stream: &mut std::net::TcpStream) -> Result<()> {
        use std::io::Read;
        match stream.read(&mut [0]) {
            Ok(0) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => Ok(()),
            result => anyhow::bail!("Sibling connection was not cancelled: {result:?}"),
        }
    }
    fn mock_config(endpoint: String) -> StorageConfig {
        StorageConfig {
            endpoint,
            bucket: "test".into(),
            region: "test".into(),
            access_key: "test".into(),
            secret_key: "test".into(),
        }
    }
    fn mock_remote(bodies: &[Vec<u8>; 2]) -> [Backup; 2] {
        std::array::from_fn(|index| Backup {
            key: format!("{}new", SOURCES[index].1),
            size: bodies[index].len() as u64,
            modified: aws_sdk_s3::primitives::DateTime::from_secs(10),
            etag: None,
        })
    }
    fn assert_no_pending(cache: &Cache) -> Result<()> {
        for entry in fs::read_dir(&cache.root)? {
            assert!(
                !entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".pending-")
            );
        }
        Ok(())
    }
    #[tokio::test]
    async fn parallel_downloads_verify_as_they_finish_and_keep_source_order() -> Result<()> {
        let cache = cache("parallel");
        let bodies = [
            fixtures::compress(&fixtures::tar_bytes()),
            fixtures::compress(&fixtures::xb_bytes()),
        ];
        let remote = mock_remote(&bodies);
        let (release, wait) = std::sync::mpsc::channel();
        let (endpoint, server) = scripted_server(move |[mut clickhouse, mut mysql]| {
            response(&mut mysql, &bodies[1])?;
            // ClickHouse remains in flight until MySQL is fully verified.
            wait.recv_timeout(std::time::Duration::from_secs(5))?;
            response(&mut clickhouse, &bodies[0])
        });
        let config = mock_config(endpoint);
        let mut checking = None;
        let mut verified = Vec::new();
        let mut started = [false; 2];
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            update(
                cache.clone(),
                DEFAULT,
                config.clone(),
                remote.clone(),
                UpdateControl::new(),
                |event| match event {
                    Progress::Started(index) => started[index] = true,
                    Progress::Verifying(index) => {
                        assert!(started.iter().all(|started| *started));
                        assert!(
                            checking.replace(index).is_none(),
                            "Only one verifier may run"
                        );
                    }
                    Progress::Verified(index) => {
                        assert_eq!(checking.take(), Some(index));
                        verified.push(index);
                        if index == 1 {
                            release.send(()).unwrap();
                        }
                    }
                    Progress::Publishing => assert_eq!(verified, [1, 0]),
                    _ => {}
                },
            ),
        )
        .await?;
        server.join().unwrap()?;
        let snapshot = result.map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(verified, [1, 0]);
        assert!(snapshot.current(&config, &remote));
        assert_no_pending(&cache)?;
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[tokio::test]
    async fn download_or_verification_failure_stops_stalled_sibling_and_preserves_old_pair()
    -> Result<()> {
        use std::io::Write;
        for download_failure in [false, true] {
            let cache = cache("fail-fast");
            let bodies = [
                fixtures::compress(b"invalid clickhouse"),
                fixtures::compress(&fixtures::xb_bytes()),
            ];
            let remote = mock_remote(&bodies);
            let (endpoint, server) = scripted_server(move |[mut clickhouse, mut mysql]| {
                stall(&mut mysql, &bodies[1])?;
                if download_failure {
                    clickhouse.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )?;
                } else {
                    response(&mut clickhouse, &bodies[0])?;
                }
                // The body never completes: the updater must close this connection.
                expect_disconnect(&mut mysql)
            });
            let config = mock_config(endpoint);
            let old = install(&cache, DEFAULT, &config)?.pair.unwrap();
            let control = UpdateControl::new();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                update(
                    cache.clone(),
                    DEFAULT,
                    config,
                    remote,
                    control.clone(),
                    |event| {
                        assert!(!matches!(event, Progress::Publishing));
                    },
                ),
            )
            .await?;
            server.join().unwrap()?;
            let Err(DownloadError::Failed(error)) = result else {
                anyhow::bail!("Expected the original failure");
            };
            assert!(!error.contains("Cancelled"), "{error}");
            assert!(!control.cancelled());
            assert_no_pending(&cache)?;
            assert_eq!(
                cache.load(DEFAULT)?.pair.unwrap().generation,
                old.generation
            );
            fs::remove_dir_all(cache.database.parent().unwrap())?;
        }
        Ok(())
    }
    #[tokio::test]
    async fn accepted_cancel_after_first_verified_file_preserves_old_pair() -> Result<()> {
        let cache = cache("cancel");
        let bodies = [
            fixtures::compress(&fixtures::tar_bytes()),
            fixtures::compress(&fixtures::xb_bytes()),
        ];
        let remote = mock_remote(&bodies);
        let (endpoint, server) = scripted_server(move |[mut clickhouse, mut mysql]| {
            stall(&mut mysql, &bodies[1])?;
            response(&mut clickhouse, &bodies[0])?;
            expect_disconnect(&mut mysql)
        });
        let config = mock_config(endpoint);
        let old = install(&cache, DEFAULT, &config)?.pair.unwrap();
        let control = UpdateControl::new();
        let action = control.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            update(
                cache.clone(),
                DEFAULT,
                config,
                remote,
                control,
                |progress| {
                    if matches!(progress, Progress::Verified(0)) {
                        assert!(action.cancel());
                    }
                },
            ),
        )
        .await?;
        server.join().unwrap()?;
        assert!(matches!(result, Err(DownloadError::Cancelled)));
        assert_no_pending(&cache)?;
        assert_eq!(
            cache.load(DEFAULT)?.pair.unwrap().generation,
            old.generation
        );
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[tokio::test]
    async fn failed_pair_preserves_old_and_success_replaces_both_then_cleans_old() -> Result<()> {
        let cache = cache("update");
        for valid in [false, true] {
            let bodies = [
                fixtures::compress(&fixtures::tar_bytes()),
                if valid {
                    fixtures::compress(&fixtures::xb_bytes())
                } else {
                    fixtures::compress(b"invalid mysql")
                },
            ];
            let (endpoint, server) = server(bodies.clone());
            let config = mock_config(endpoint);
            let before = if cache.load(DEFAULT)?.pair.is_none() {
                install(&cache, DEFAULT, &config)?
            } else {
                cache.load(DEFAULT)?
            };
            let old = before.pair.unwrap();
            let remote = mock_remote(&bodies);
            let control = UpdateControl::new();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                update(
                    cache.clone(),
                    DEFAULT,
                    config.clone(),
                    remote.clone(),
                    control,
                    |_| {},
                ),
            )
            .await
            .context("Mock S3 test timed out")?;
            server.join().unwrap()?;
            if valid {
                let snapshot = result.map_err(|e| anyhow::anyhow!("{e:?}"))?;
                assert!(snapshot.current(&config, &remote));
                assert!(!cache.root.join(&old.generation).exists());
                assert_eq!(
                    cache.load(DEFAULT)?.pair.unwrap().generation,
                    snapshot.pair.unwrap().generation
                );
            } else {
                assert!(result.is_err());
                assert_eq!(
                    cache.load(DEFAULT)?.pair.unwrap().generation,
                    old.generation
                );
            }
        }
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> Result<u32> {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::metadata(path)?.permissions().mode() & 0o777)
    }
    fn set_mode(path: &Path, mode: u32) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = (path, mode);
        Ok(())
    }
    /// A project folder laid out as earlier versions left it: the published
    /// pair, its lock files and an interrupted download in the root, a private
    /// mode, and the user's own files beside and inside `backups`. Returns the
    /// application directory and the folder.
    fn earlier_layout(label: &str) -> Result<(PathBuf, PathBuf)> {
        let base = std::env::temp_dir().join(format!(
            "sandbox-earlier-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let folder = base.join("project");
        install(
            &Cache::for_root(base.join("application.sqlite3"), folder.clone()),
            DEFAULT,
            &StorageConfig::default(),
        )?;
        let nested = folder.join(".pending-1-2-3/nested");
        fs::create_dir_all(&nested)?;
        fs::write(nested.join(FILES[0]), "incomplete")?;
        fs::write(folder.join("README.md"), "the user's own file")?;
        fs::create_dir_all(folder.join("backups/unpacked"))?;
        fs::write(
            folder.join("backups/mysql_2026-11-11.xbstream.zst"),
            "the user's own backup",
        )?;
        set_mode(&folder, 0o700)?;
        set_mode(&folder.join("backups"), 0o755)?;
        Ok((base, folder))
    }
    /// The root key and generation a manifest names.
    fn located(cache: &Cache) -> Result<(String, String)> {
        let (root, pair) = cache.recorded(DEFAULT)?;
        Ok((
            root,
            pair.context("The manifest names a pair")?.generation,
        ))
    }
    fn folder_project(folder: &Path) -> Project {
        Project {
            name: "Demo".into(),
            backups_dir: Some(folder.to_path_buf()),
            ..Project::default_project()
        }
    }
    #[test]
    fn a_project_with_a_folder_keeps_backups_in_the_folders_backups_subfolder() -> Result<()> {
        let cache = cache("project-folder");
        let folder = cache.database.parent().unwrap().join("project");
        assert_eq!(
            Cache::for_project(cache.database.clone(), &folder_project(&folder))?.root,
            folder.join("backups")
        );
        assert_eq!(
            Cache::for_folder(cache.database.clone(), Some(&folder))?.root,
            folder.join("backups")
        );
        assert_eq!(
            Cache::for_folder(cache.database.clone(), None)?.root,
            cache.root
        );
        assert_eq!(
            Cache::for_project(cache.database.clone(), &Project::default_project())?.root,
            cache.root
        );
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn a_folder_earlier_used_as_the_cache_root_moves_its_backups_into_the_subfolder() -> Result<()> {
        let (base, folder) = earlier_layout("move")?;
        let database = base.join("application.sqlite3");
        let project = folder_project(&folder);
        let generation = Cache::for_root(database.clone(), folder.clone())
            .read_pair(DEFAULT)?
            .unwrap()
            .generation;
        migrate_project_folder(&database, &project)?;
        let cache = Cache::for_project(database.clone(), &project)?;
        assert_eq!(
            located(&cache)?,
            (cache.root_key(), generation.clone()),
            "The manifest names the subfolder"
        );
        assert_eq!(
            mode(&cache.root)?,
            0o755,
            "The subfolder keeps the mode its owner gave it"
        );
        assert_eq!(
            mode(&cache.root.join(&generation))?,
            0o700,
            "The set is closed as soon as the app moves it in"
        );
        assert_eq!(cache.load(DEFAULT)?.valid, [true; 2]);
        assert!(
            !folder.join(&generation).exists(),
            "The pair left the folder's root"
        );
        assert!(
            folder
                .join("backups")
                .join(&generation)
                .join(FILES[1])
                .is_file()
        );
        assert!(
            !folder.join(".pending-1-2-3").exists(),
            "The interrupted download is removed"
        );
        assert!(
            !folder.join(".lock").exists() && !folder.join(".update.lock").exists(),
            "The lock files are removed"
        );
        // The user's own files stay, in both places.
        assert!(folder.join("README.md").is_file());
        assert!(folder.join("backups/unpacked").is_dir());
        assert!(
            folder
                .join("backups/mysql_2026-11-11.xbstream.zst")
                .is_file()
        );
        assert_eq!(mode(&folder)?, 0o755);
        // Repeating the move changes nothing.
        migrate_project_folder(&database, &project)?;
        assert_eq!(located(&cache)?, (cache.root_key(), generation.clone()));
        assert_eq!(mode(&folder)?, 0o755);
        assert_eq!(mode(&cache.root)?, 0o755);
        assert_eq!(mode(&cache.root.join(&generation))?, 0o700);
        assert_eq!(cache.load(DEFAULT)?.valid, [true; 2]);
        fs::remove_dir_all(base)?;
        Ok(())
    }
    #[test]
    fn a_move_interrupted_before_the_manifest_followed_is_completed_next_time() -> Result<()> {
        let (base, folder) = earlier_layout("interrupted")?;
        let database = base.join("application.sqlite3");
        let project = folder_project(&folder);
        let cache = Cache::for_project(database.clone(), &project)?;
        let generation = Cache::for_root(database.clone(), folder.clone())
            .read_pair(DEFAULT)?
            .unwrap()
            .generation;
        // The files were renamed; the app stopped before the manifest followed.
        fs::rename(folder.join(&generation), cache.root.join(&generation))?;
        migrate_project_folder(&database, &project)?;
        assert_eq!(located(&cache)?.0, cache.root_key());
        assert_eq!(cache.load(DEFAULT)?.valid, [true; 2]);
        assert!(!folder.join(".pending-1-2-3").exists());
        assert!(!folder.join(".update.lock").exists());
        fs::remove_dir_all(base)?;
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn a_folder_without_traces_of_the_earlier_layout_is_left_alone() -> Result<()> {
        let cache = cache("untouched");
        let base = cache.database.parent().unwrap();
        // Another tool's lock file alone is no reason to touch a folder.
        let foreign = base.join("foreign");
        fs::create_dir_all(&foreign)?;
        set_mode(&foreign, 0o700)?;
        fs::write(foreign.join(".lock"), "")?;
        migrate_project_folder(&cache.database, &folder_project(&foreign))?;
        assert!(foreign.join(".lock").is_file());
        assert!(!foreign.join(".update.lock").exists());
        assert!(!foreign.join("backups").exists());
        assert_eq!(mode(&foreign)?, 0o700);
        let pending = foreign.join(".pending-1-2-3");
        fs::create_dir(&pending)?;
        fs::write(pending.join("data"), "user data")?;
        fs::write(foreign.join(".update.lock"), "other tool")?;
        migrate_project_folder(&cache.database, &folder_project(&foreign))?;
        assert_eq!(fs::read_to_string(pending.join("data"))?, "user data");
        assert_eq!(
            fs::read_to_string(foreign.join(".update.lock"))?,
            "other tool"
        );
        assert!(foreign.join(".lock").is_file());
        assert_eq!(mode(&foreign)?, 0o700);
        // A project created with the current layout keeps its folder as it is.
        let current = base.join("current");
        let project = folder_project(&current);
        let cache = Cache::for_project(cache.database.clone(), &project)?;
        install(&cache, DEFAULT, &StorageConfig::default())?;
        set_mode(&current, 0o700)?;
        migrate_project_folder(&cache.database, &project)?;
        assert!(
            !current.join(".lock").exists() && !current.join(".update.lock").exists()
        );
        assert_eq!(
            mode(&current)?,
            0o700,
            "A folder the app did not make private stays as it is"
        );
        assert_eq!(cache.load(DEFAULT)?.valid, [true; 2]);
        // A project without a folder has nothing to move.
        migrate_project_folder(&cache.database, &Project::default_project())?;
        fs::remove_dir_all(base)?;
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn a_folder_keeps_the_mode_the_user_chose_for_it() -> Result<()> {
        let (base, folder) = earlier_layout("mode")?;
        set_mode(&folder, 0o775)?;
        migrate_project_folder(
            &base.join("application.sqlite3"),
            &folder_project(&folder),
        )?;
        assert_eq!(mode(&folder)?, 0o775);
        fs::remove_dir_all(base)?;
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn a_backups_folder_keeps_its_mode_while_the_sets_in_it_are_closed() -> Result<()> {
        let base = cache("folder-modes");
        let folder = base.database.parent().unwrap().join("project");
        let project = folder_project(&folder);
        let cache = Cache::for_project(base.database.clone(), &project)?;
        let config = StorageConfig::default();
        let earlier = install(&cache, DEFAULT, &config)?.pair.unwrap().generation;
        let set = cache.root.join(&earlier);
        // An earlier version left its set open and closed the folder instead.
        set_mode(&set, 0o755)?;
        set_mode(&folder, 0o750)?;
        for kept in [0o700, 0o755, 0o775] {
            set_mode(&cache.root, kept)?;
            migrate_project_folder(&base.database, &project)?;
            assert_eq!(
                mode(&cache.root)?,
                kept,
                "The backups folder is its owner's, whatever mode that is"
            );
            assert_eq!(mode(&set)?, 0o700, "The set in it is the app's");
        }
        assert_eq!(mode(&folder)?, 0o750, "So is the project folder");
        // Reading a set and bringing in a new one leave the folders alone too.
        set_mode(&cache.root, 0o775)?;
        let next = install(&cache, DEFAULT, &config)?.pair.unwrap().generation;
        cache.load(DEFAULT)?;
        cache.lease(DEFAULT)?;
        assert_eq!(mode(&cache.root)?, 0o775);
        assert_eq!(mode(&cache.root.join(&next))?, 0o700);
        fs::remove_dir_all(base.database.parent().unwrap())?;
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn a_set_is_closed_from_its_first_byte_and_stays_closed_once_published() -> Result<()> {
        let cache = cache("closed-set");
        {
            let pending = cache.begin(DEFAULT)?;
            assert_eq!(
                mode(&pending.directory)?,
                0o700,
                "An archive is a database dump from its first byte"
            );
        }
        let published = install(&cache, DEFAULT, &StorageConfig::default())?
            .pair
            .unwrap()
            .generation;
        assert_eq!(mode(&cache.root.join(&published))?, 0o700);
        fs::remove_dir_all(cache.database.parent().unwrap())?;
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn a_link_that_only_looks_like_a_set_is_not_followed() -> Result<()> {
        let base = cache("set-link");
        let folder = base.database.parent().unwrap().join("project");
        let project = folder_project(&folder);
        let cache = Cache::for_project(base.database.clone(), &project)?;
        install(&cache, DEFAULT, &StorageConfig::default())?;
        // A manifest may name a link. Where it leads is not the app's to close.
        let elsewhere = base.database.parent().unwrap().join("elsewhere");
        fs::create_dir_all(&elsewhere)?;
        set_mode(&elsewhere, 0o755)?;
        std::os::unix::fs::symlink(&elsewhere, cache.root.join("pair-1-2-3"))?;
        let pair = cache.read_pair(DEFAULT)?.unwrap();
        cache.store_pair(
            DEFAULT,
            &Pair {
                generation: "pair-1-2-3".into(),
                ..pair
            },
        )?;
        migrate_project_folder(&base.database, &project)?;
        assert_eq!(
            mode(&elsewhere)?,
            0o755,
            "The folder the link leads to is not the app's"
        );
        fs::remove_dir_all(base.database.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn a_pair_that_cannot_be_moved_stays_where_the_manifest_points() -> Result<()> {
        let (base, folder) = earlier_layout("blocked")?;
        let database = base.join("application.sqlite3");
        fs::remove_dir_all(folder.join("backups"))?;
        fs::write(folder.join("backups"), "not a folder")?;
        let earlier = Cache::for_root(database.clone(), folder.clone());
        let before = located(&earlier)?;
        let error = migrate_project_folder(&database, &folder_project(&folder))
            .expect_err("The backups folder cannot be created");
        assert!(
            format!("{error:#}").contains("Could not create the backups folder"),
            "{error:#}"
        );
        assert_eq!(
            located(&earlier)?,
            before,
            "The manifest still names the pair where it lies"
        );
        assert_eq!(
            earlier.load(DEFAULT)?.valid,
            [true; 2],
            "The published pair is intact"
        );
        fs::remove_dir_all(base)?;
        Ok(())
    }
}
