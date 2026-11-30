//! Backup operations per project. UI subscriptions do not own the work.
use crate::{
    backup_cache::{self, Cache, Progress, Snapshot, UpdateControl},
    backups::{self, Backup, DownloadError, StorageClient},
};
use anyhow::{Context, Result, ensure};
use sandbox_core::{
    Project, StorageConfig,
    operations::{Operation, Operations},
};
use sandbox_platform::catalog::Catalog;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

pub struct Service {
    database: PathBuf,
    operations: Arc<Operations>,
    activity: Arc<AtomicUsize>,
    pub revision: AtomicU64,
    update: Mutex<std::collections::HashMap<String, UpdateControl>>,
    preparation: Mutex<()>,
}
struct Activity(Arc<AtomicUsize>);
impl Drop for Activity {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
struct Updating(Arc<Service>, String);
impl Drop for Updating {
    fn drop(&mut self) {
        self.0.update.lock().unwrap().remove(&self.1);
    }
}
/// What both archives of a download have done so far. They download in
/// parallel and each reports its own bytes, so the stage of the pair is read
/// from these totals: the last event alone would alternate between an archive
/// that is already verified and one that is still downloading.
#[derive(Default)]
struct Advance {
    received: [AtomicU64; 2],
    verified: [AtomicU64; 2],
    /// A set bit per archive whose download has finished.
    downloaded: AtomicUsize,
}
impl Advance {
    /// Folds one event in and names the stage of the pair with its share of
    /// the whole work, downloading and verifying both archives. The share never
    /// moves back, and the work is not done before the pair is published.
    fn step(&self, event: Progress, sizes: &[u64; 2]) -> (&'static str, Option<f32>) {
        match event {
            Progress::Bytes(index, count) => self.received[index].store(count, Ordering::Relaxed),
            Progress::WaitingForVerification(index) => {
                self.downloaded.fetch_or(1 << index, Ordering::Relaxed);
                self.received[index].store(sizes[index], Ordering::Relaxed);
            }
            Progress::VerificationBytes(index, count, _) => {
                self.verified[index].store(count, Ordering::Relaxed);
            }
            Progress::Verified(index) => {
                self.verified[index].store(sizes[index], Ordering::Relaxed)
            }
            Progress::Publishing => return ("Publishing verified backups…", None),
            _ => {}
        }
        let done = |bytes: &[AtomicU64; 2]| {
            bytes
                .iter()
                .map(|count| count.load(Ordering::Relaxed))
                .sum::<u64>()
        };
        let total = sizes.iter().sum::<u64>();
        let fraction = (total > 0).then(|| {
            ((done(&self.received) + done(&self.verified)) as f64 / (2 * total) as f64).min(0.99)
                as f32
        });
        let downloading = self.downloaded.load(Ordering::Relaxed) != 0b11;
        (
            if downloading {
                "Downloading backups…"
            } else {
                "Verifying backups…"
            },
            fraction,
        )
    }
}

impl Service {
    pub fn new(catalog: Catalog, operations: Arc<Operations>) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            database: catalog.database,
            operations,
            activity: Arc::new(AtomicUsize::new(0)),
            revision: AtomicU64::new(0),
            update: Mutex::new(std::collections::HashMap::new()),
            preparation: Mutex::new(()),
        }))
    }
    pub fn cache_for(&self, project: &Project) -> Result<Cache> {
        Cache::for_project(self.database.clone(), project)
    }
    fn activity(&self) -> Activity {
        self.activity.fetch_add(1, Ordering::AcqRel);
        Activity(self.activity.clone())
    }
    fn reserve(&self, storage: &StorageConfig) -> (StorageConfig, Activity) {
        (storage.clone(), self.activity())
    }
    pub fn busy(&self) -> bool {
        self.activity.load(Ordering::Acquire) > 0
    }
    /// Announces a new published pair before its caller is notified, so views
    /// refresh however the pair was prepared.
    fn published(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }
    /// Prepares the project with the pair it already has, imported or
    /// downloaded, and downloads one only when there is none: a newer pair is
    /// brought by an explicit Update. Shared cache: serialize preparation,
    /// reuse manual updates, cancel only our own download.
    pub fn ensure_latest(
        self: &Arc<Self>,
        project: &Project,
        cancel: &std::sync::atomic::AtomicBool,
        progress: impl Fn(String, Option<f32>) + Send + Sync + 'static,
    ) -> Result<()> {
        use std::sync::{TryLockError, mpsc};
        let check = || -> Result<()> {
            ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
            Ok(())
        };
        progress("Checking current backups…".into(), None);
        let _gate = loop {
            check()?;
            match self.preparation.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(100)),
                Err(TryLockError::Poisoned(_)) => {
                    anyhow::bail!("Backup preparation lock was poisoned")
                }
            }
        };
        let cache = self.cache_for(project)?;
        // The pair the project already has is used as it is. One that a manual
        // update is about to publish is worth waiting for.
        while self.update.lock().unwrap().get(&project.id).is_some() {
            check()?;
            std::thread::sleep(Duration::from_millis(100));
        }
        if !cache.load(&project.id)?.missing() {
            return Ok(());
        }
        let Some(project_storage) = project.storage.clone() else {
            anyhow::bail!("Configure the project's S3 connection or import backups locally")
        };
        let (storage, _activity) = self.reserve(&project_storage);
        let prefixes = [
            project.prefix_for(backup_cache::SOURCES[0].1),
            project.prefix_for(backup_cache::SOURCES[1].1),
        ];
        let remote=self.operations.handle().block_on(async {
            let request=async {
                let client=storage.client().await?;
                let (ch,mysql)=tokio::try_join!(backups::latest_backup(&client,&storage.bucket,&prefixes[0]),backups::latest_backup(&client,&storage.bucket,&prefixes[1]))?;
                Ok::<_,anyhow::Error>([ch.context("No ClickHouse backup found")?,mysql.context("No MySQL backup found")?])
            };
            tokio::select!{result=request=>result,_=async{while !cancel.load(Ordering::Acquire){tokio::time::sleep(Duration::from_millis(100)).await;}}=>Err(anyhow::anyhow!("Cancelled"))}
        })?;
        let totals = [remote[0].size, remote[1].size];
        let progress = Arc::new(progress);
        loop {
            check()?;
            // A manual update may have published a pair meanwhile.
            if !cache.load(&project.id)?.missing() {
                return Ok(());
            }
            if self.update.lock().unwrap().get(&project.id).is_some() {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let (send, receive) = mpsc::channel();
            let notify = progress.clone();
            let advance = Arc::new(Advance::default());
            let download = self.download(
                project,
                remote.clone(),
                move |event| {
                    let (stage, fraction) = advance.step(event, &totals);
                    notify(stage.into(), fraction);
                },
                move |result| {
                    let _ = send.send(result);
                },
            );
            let control = match download {
                Ok(control) => control,
                Err(error) => {
                    if self.update.lock().unwrap().get(&project.id).is_some() {
                        continue;
                    }
                    return Err(error);
                }
            };
            loop {
                if cancel.load(Ordering::Acquire) {
                    control.cancel();
                }
                match receive.recv_timeout(Duration::from_millis(100)) {
                    Ok(result) => {
                        result.map_err(|error| anyhow::anyhow!("{error:?}"))?;
                        check()?;
                        return Ok(());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    pub fn check_local(
        self: &Arc<Self>,
        project: &Project,
        finished: impl FnOnce(std::result::Result<Snapshot, String>) + Send + 'static,
    ) -> Result<()> {
        let activity = self.activity();
        let cache = self.cache_for(project)?;
        let project = project.id.clone();
        self.operations.spawn_blocking(
            "Check local backups",
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            move |job| {
                let _activity = activity;
                job.running();
                let result = cache.load(&project).map_err(|e| format!("{e:#}"));
                let outcome = result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|e| anyhow::anyhow!("{e}"));
                finished(result);
                outcome
            },
        )?;
        Ok(())
    }
    pub fn check_remote(
        self: &Arc<Self>,
        project: &Project,
        index: usize,
        finished: impl FnOnce(std::result::Result<Option<Backup>, String>) + Send + 'static,
    ) -> Result<()> {
        ensure!(index < 2, "Unknown backup source");
        let storage = project
            .storage
            .clone()
            .context("S3 connection is not configured")?;
        let (storage, activity) = self.reserve(&storage);
        let prefix = project.prefix_for(backup_cache::SOURCES[index].1);
        self.operations.spawn("Check S3 backups",move |job|async move {
            let _activity=activity;let mut cancel=job.cancellation();
            let request=async {let client=storage.client().await?;backups::latest_backup(&client,&storage.bucket,&prefix).await};
            let result=if job.flag.load(Ordering::Acquire){Err(anyhow::anyhow!("Cancelled"))}else{tokio::select!{result=request=>result,_=cancel.changed()=>Err(anyhow::anyhow!("Cancelled"))}}.map_err(|e|format!("{e:#}"));
            let outcome=result.as_ref().map(|_|()).map_err(|e|anyhow::anyhow!("{e}"));finished(result);outcome
        })?;
        Ok(())
    }
    pub fn download(
        self: &Arc<Self>,
        project: &Project,
        remote: [Backup; 2],
        progress: impl FnMut(Progress) + Send + 'static,
        finished: impl FnOnce(std::result::Result<Snapshot, DownloadError>) + Send + 'static,
    ) -> Result<UpdateControl> {
        let mut update = self.update.lock().unwrap();
        ensure!(
            update.get(&project.id).is_none(),
            "A backup update is already running"
        );
        let control = UpdateControl::new();
        update.insert(project.id.clone(), control.clone());
        drop(update);
        let release = Updating(self.clone(), project.id.clone());
        let project_storage = project
            .storage
            .clone()
            .context("S3 connection is not configured")?;
        let (storage, activity) = self.reserve(&project_storage);
        let cache = self.cache_for(project)?;
        let id = project.id.clone();
        let action = control.clone();
        let service = self.clone();
        let registration=self.operations.spawn("Download backups",move |job|async move {
            let _release=release;let _activity=activity;
            let mut cancel=job.cancellation();if job.flag.load(Ordering::Acquire){action.cancel();}
            let work=backup_cache::update(cache,&id,storage,remote,action.clone(),progress);tokio::pin!(work);
            let result=tokio::select!{biased;_=cancel.changed()=>{action.cancel();work.await},result=&mut work=>result};
            complete(&job,&result);service.published();let outcome=outcome(&result);finished(result);outcome
        });
        registration?;
        Ok(control)
    }
    pub fn verify(
        self: &Arc<Self>,
        project: &Project,
        progress: impl FnMut(Progress) + Send + 'static,
        finished: impl FnOnce(std::result::Result<Snapshot, DownloadError>) + Send + 'static,
    ) -> Result<UpdateControl> {
        let mut update = self.update.lock().unwrap();
        ensure!(
            update.get(&project.id).is_none(),
            "A backup operation is already running"
        );
        let control = UpdateControl::new();
        update.insert(project.id.clone(), control.clone());
        drop(update);
        let release = Updating(self.clone(), project.id.clone());
        let activity = self.activity();
        let cache = self.cache_for(project)?;
        let id = project.id.clone();
        let action = control.clone();
        let service = self.clone();
        self.operations.spawn("Verify backups",move |job|async move {
            let _release=release;let _activity=activity;let mut cancel=job.cancellation();
            if job.flag.load(Ordering::Acquire){action.cancel();}
            let check=action.clone();let mut worker=tokio::task::spawn_blocking(move ||backup_cache::verify_local(cache,&id,check,progress));
            let joined=tokio::select!{biased;_=cancel.changed()=>{action.cancel();worker.await},result=&mut worker=>result};
            let result=joined.unwrap_or_else(|error|Err(DownloadError::Failed(error.to_string())));
            complete(&job,&result);service.published();let outcome=outcome(&result);finished(result);outcome
        })?;
        Ok(control)
    }
    /// Copies a pair of local archives into the project's cache slot.
    pub fn import(
        self: &Arc<Self>,
        project: &Project,
        files: [PathBuf; 2],
        progress: impl FnMut(Progress) + Send + 'static,
        finished: impl FnOnce(std::result::Result<Snapshot, DownloadError>) + Send + 'static,
    ) -> Result<UpdateControl> {
        let mut update = self.update.lock().unwrap();
        ensure!(
            update.get(&project.id).is_none(),
            "A backup operation is already running"
        );
        let control = UpdateControl::new();
        update.insert(project.id.clone(), control.clone());
        drop(update);
        let release = Updating(self.clone(), project.id.clone());
        let activity = self.activity();
        let cache = self.cache_for(project)?;
        let id = project.id.clone();
        let action = control.clone();
        let service = self.clone();
        self.operations.spawn("Import backups",move |job|async move {
            let _release=release;let _activity=activity;let mut cancel=job.cancellation();
            if job.flag.load(Ordering::Acquire){action.cancel();}
            let work=backup_cache::import(cache,&id,files,action.clone(),progress);tokio::pin!(work);
            let result=tokio::select!{biased;_=cancel.changed()=>{action.cancel();work.await},result=&mut work=>result};
            complete(&job,&result);service.published();let outcome=outcome(&result);finished(result);outcome
        })?;
        Ok(control)
    }
}
fn complete(job: &Operation, result: &std::result::Result<Snapshot, DownloadError>) {
    if matches!(result, Err(DownloadError::Cancelled)) {
        job.cancel();
    }
}
fn outcome(result: &std::result::Result<Snapshot, DownloadError>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(DownloadError::Cancelled) => Err(anyhow::anyhow!("Cancelled")),
        Err(DownloadError::Failed(error)) => Err(anyhow::anyhow!("{error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_check::fixtures;
    #[test]
    fn cancelling_a_waiting_preparation_does_not_cancel_another_cache_operation() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-waiting-backups-{}",
            sandbox_platform::docker::nonce()?
        ));
        let executor = tokio::runtime::Runtime::new()?;
        let operations = Operations::new(executor.handle().clone());
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let service = Service::new(catalog, operations.clone())?;
        let guard = service.preparation.lock().unwrap();
        let foreign = UpdateControl::new();
        service
            .update
            .lock()
            .unwrap()
            .insert("default".into(), foreign.clone());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut project = Project::default_project();
        project.storage = Some(StorageConfig::default());
        let (send, receive) = std::sync::mpsc::channel();
        let result = std::thread::scope(|scope| {
            let worker = service.clone();
            let signal = cancel.clone();
            let job = scope.spawn(move || {
                worker.ensure_latest(&project, &signal, move |_, _| {
                    let _ = send.send(());
                })
            });
            receive.recv().unwrap();
            cancel.store(true, Ordering::Release);
            job.join().unwrap()
        });
        assert!(result.is_err());
        assert!(
            foreign.cancel(),
            "Waiting subscriber must not cancel the owner of a shared cache update"
        );
        drop(guard);
        executor.block_on(operations.join());
        drop(service);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn ensure_latest_requires_a_project_storage() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-no-storage-{}",
            sandbox_platform::docker::nonce()?
        ));
        let executor = tokio::runtime::Runtime::new()?;
        let operations = Operations::new(executor.handle().clone());
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let service = Service::new(catalog, operations.clone())?;
        let error = service
            .ensure_latest(
                &Project::default_project(),
                &std::sync::atomic::AtomicBool::new(false),
                |_, _| {},
            )
            .expect_err("An import-only project cannot download from S3");
        assert!(error.to_string().contains("S3 connection"), "{error:#}");
        executor.block_on(operations.join());
        drop(service);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn an_import_announces_its_pair_before_notifying_and_a_check_stays_silent() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-revision-{}",
            sandbox_platform::docker::nonce()?
        ));
        let executor = tokio::runtime::Runtime::new()?;
        let operations = Operations::new(executor.handle().clone());
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let service = Service::new(catalog, operations.clone())?;
        let project = Project::default_project();
        let files = [
            root.join("in-clickhouse.tar.zst"),
            root.join("in-mysql.xbstream.zst"),
        ];
        std::fs::write(&files[0], fixtures::compress(&fixtures::tar_bytes()))?;
        std::fs::write(&files[1], fixtures::compress(&fixtures::xb_bytes()))?;
        let before = service.revision.load(Ordering::Acquire);
        let (send, receive) = std::sync::mpsc::channel();
        let observed = service.clone();
        service.import(
            &project,
            files,
            |_| {},
            move |_| {
                let _ = send.send(observed.revision.load(Ordering::Acquire));
            },
        )?;
        let announced = receive.recv_timeout(Duration::from_secs(30))?;
        assert_eq!(
            announced,
            before + 1,
            "The pair is announced before its caller learns that it is published"
        );
        // A check only reads the cache; announcing again would recheck forever.
        let (send, receive) = std::sync::mpsc::channel();
        service.check_local(&project, move |result| {
            let _ = send.send(
                result
                    .map(|snapshot| snapshot.imported())
                    .map_err(anyhow::Error::msg),
            );
        })?;
        let imported = receive.recv_timeout(Duration::from_secs(30))??;
        assert!(imported, "The check reads the announced pair");
        assert_eq!(
            service.revision.load(Ordering::Acquire),
            before + 1,
            "A check does not announce a change"
        );
        executor.block_on(operations.join());
        drop(service);
        drop(executor);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// A service whose default project holds a verified imported pair, made
    /// from the fixture archives.
    fn with_imported_pair(name: &str) -> Result<(Arc<Service>, tokio::runtime::Runtime, PathBuf)> {
        let root = std::env::temp_dir().join(format!(
            "sandbox-{name}-{}",
            sandbox_platform::docker::nonce()?
        ));
        let executor = tokio::runtime::Runtime::new()?;
        let operations = Operations::new(executor.handle().clone());
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let service = Service::new(catalog, operations.clone())?;
        let files = [
            root.join("in-clickhouse.tar.zst"),
            root.join("in-mysql.xbstream.zst"),
        ];
        std::fs::write(&files[0], fixtures::compress(&fixtures::tar_bytes()))?;
        std::fs::write(&files[1], fixtures::compress(&fixtures::xb_bytes()))?;
        let (send, receive) = std::sync::mpsc::channel();
        service.import(
            &Project::default_project(),
            files,
            |_| {},
            move |result| {
                let _ = send.send(result.map(|_| ()).map_err(|error| format!("{error:?}")));
            },
        )?;
        receive
            .recv_timeout(Duration::from_secs(30))?
            .map_err(anyhow::Error::msg)?;
        Ok((service, executor, root))
    }
    fn finished(
        service: Arc<Service>,
        executor: tokio::runtime::Runtime,
        root: PathBuf,
    ) -> Result<()> {
        executor.block_on(service.operations.join());
        drop(service);
        drop(executor);
        Ok(std::fs::remove_dir_all(root)?)
    }
    /// Everything the preparation of `project` reports, in order.
    fn prepared(service: &Arc<Service>, project: &Project) -> Result<Vec<(String, Option<f32>)>> {
        let (send, receive) = std::sync::mpsc::channel();
        let result = service.ensure_latest(
            project,
            &std::sync::atomic::AtomicBool::new(false),
            move |stage, fraction| {
                let _ = send.send((stage, fraction));
            },
        );
        // The callback is gone with the preparation, so nothing more is coming.
        let reported = receive.try_iter().collect();
        result?;
        Ok(reported)
    }
    fn checking() -> (String, Option<f32>) {
        ("Checking current backups…".into(), None)
    }
    /// A complete S3 connection nothing listens on: one request to it fails.
    fn unreachable_storage() -> StorageConfig {
        StorageConfig {
            endpoint: "http://127.0.0.1:1".into(),
            bucket: "bucket".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
        }
    }

    #[test]
    fn preparing_uses_a_verified_local_pair_without_asking_s3() -> Result<()> {
        let (service, executor, root) = with_imported_pair("local-pair")?;
        let mut project = Project::default_project();
        project.storage = Some(unreachable_storage());
        assert_eq!(
            prepared(&service, &project)?,
            [checking()],
            "An imported pair is prepared as it is, whatever S3 holds"
        );
        // The same pair serves a project that has no S3 connection at all.
        project.storage = None;
        assert_eq!(prepared(&service, &project)?, [checking()]);
        // Without a pair S3 is asked, and a connection that fails is reported.
        project.storage = Some(unreachable_storage());
        project.id = "bare".into();
        let error = prepared(&service, &project)
            .err()
            .context("A project without a pair still downloads it")?;
        assert!(
            format!("{error:#}").contains("Could not list bucket"),
            "S3 was asked for its latest pair: {error:#}"
        );
        finished(service, executor, root)
    }

    #[test]
    fn preparing_keeps_an_older_downloaded_pair_until_an_update() -> Result<()> {
        let (service, executor, root) = with_imported_pair("older-pair")?;
        let storage = unreachable_storage();
        let mut project = Project::default_project();
        project.storage = Some(storage.clone());
        // The same files as a pair downloaded earlier, from a listing that has
        // moved on since.
        let pair = service
            .cache_for(&project)?
            .load(&project.id)?
            .pair
            .context("The imported pair")?;
        let records = std::array::from_fn(|index| backup_cache::Record {
            key: format!("earlier/{}", backup_cache::FILES[index]),
            size: pair.records[index].size,
            modified: "2026-01-01T00:00:00Z".into(),
            etag: Some("earlier".into()),
            sha256: pair.records[index].sha256.clone(),
            local_modified: None,
            verification_error: None,
        });
        let older = backup_cache::Pair {
            generation: pair.generation,
            origin: backup_cache::Origin::new(&storage),
            records,
        };
        Catalog::open(service.database.clone())?
            .save_backup_manifest(&project.id, &serde_json::to_string(&older)?)?;
        assert_eq!(
            prepared(&service, &project)?,
            [checking()],
            "A downloaded pair is not replaced from S3 either: Update does that"
        );
        finished(service, executor, root)
    }

    #[test]
    fn the_preparation_stage_follows_both_archives_and_never_moves_back() {
        let sizes = [6_000, 4_000];
        let advance = Advance::default();
        let mut reported = Vec::new();
        // MySQL (1) finishes first and is verified while ClickHouse (0) downloads.
        for event in [
            Progress::Started(0),
            Progress::Started(1),
            Progress::Bytes(0, 2_000),
            Progress::Bytes(1, 4_000),
            Progress::WaitingForVerification(1),
            Progress::Verifying(1),
            Progress::VerificationBytes(1, 1_000, 4_000),
            Progress::Bytes(0, 4_000),
            Progress::VerificationBytes(1, 2_000, 4_000),
            Progress::Bytes(0, 5_000),
        ] {
            reported.push(advance.step(event, &sizes));
        }
        assert!(
            reported
                .iter()
                .all(|(stage, _)| *stage == "Downloading backups…"),
            "One archive still downloads: {reported:?}"
        );
        assert_eq!(reported[3], ("Downloading backups…", Some(0.3)));
        for event in [
            Progress::WaitingForVerification(0),
            Progress::Verifying(0),
            Progress::VerificationBytes(1, 4_000, 4_000),
            Progress::Verified(1),
            Progress::VerificationBytes(0, 2_000, 6_000),
            Progress::Verified(0),
            Progress::WaitingForReaders,
        ] {
            reported.push(advance.step(event, &sizes));
        }
        assert!(
            reported[10..]
                .iter()
                .all(|(stage, _)| *stage == "Verifying backups…"),
            "Both archives are downloaded: {reported:?}"
        );
        let shares = reported
            .iter()
            .filter_map(|(_, share)| *share)
            .collect::<Vec<_>>();
        assert!(
            shares.windows(2).all(|pair| pair[0] <= pair[1]),
            "The bar never moves back: {shares:?}"
        );
        assert_eq!(
            shares.last(),
            Some(&0.99),
            "The work is not done before the pair is published"
        );
        assert_eq!(
            advance.step(Progress::Publishing, &sizes),
            ("Publishing verified backups…", None)
        );
        let stages = reported.iter().map(|(stage, _)| *stage).collect::<Vec<_>>();
        assert_eq!(
            stages.windows(2).filter(|pair| pair[0] != pair[1]).count(),
            1,
            "The stage of the pair changes once: {stages:?}"
        );
    }
}
