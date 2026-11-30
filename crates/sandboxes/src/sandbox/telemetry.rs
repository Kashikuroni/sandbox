//! Live resource and restore samples. Read-only towards Docker and the databases.
use super::*;

/// Per-second CPU share and resident memory of one database container.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContainerStats {
    pub cpu: f32,
    pub memory: u64,
    pub limit: u64,
}
/// Space on the engine filesystem that holds images, volumes and container layers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskUsage {
    pub used: u64,
    pub total: u64,
    pub available: u64,
}
/// How much of the running restore stage is complete. `total` of zero means the size is unknown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RestoreProgress {
    pub done: u64,
    pub total: u64,
    /// Files read and files expected, when the stage counts them.
    pub files: Option<(u64, u64)>,
}
/// One sample, replaced wholesale every collection round.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Resources {
    pub containers: [Option<ContainerStats>; 2],
    pub disk: Option<DiskUsage>,
}

pub fn fraction(done: u64, total: u64) -> Option<f32> {
    (total > 0).then(|| (done as f64 / total as f64).clamp(0., 1.) as f32)
}
impl DiskUsage {
    pub fn fraction(self) -> Option<f32> {
        fraction(self.used, self.total)
    }
}
impl RestoreProgress {
    pub fn fraction(self) -> Option<f32> {
        fraction(self.done, self.total)
    }
}

/// `"95.79%"` → `95.79`.
fn parse_percent(text: &str) -> Option<f32> {
    text.trim()
        .strip_suffix('%')?
        .trim()
        .parse()
        .ok()
}
/// Docker's human sizes as in `MemUsage`: `"1.372GiB"`, `"538.4MiB"`, `"0B"`, `"78644188"`.
fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, factor) = [("GiB", 1u64 << 30), ("MiB", 1u64 << 20), ("KiB", 1u64 << 10)]
        .into_iter()
        .find_map(|(suffix, factor)| Some((text.strip_suffix(suffix)?, factor)))
        .unwrap_or((text.strip_suffix('B').unwrap_or(text), 1));
    let value: f64 = number.trim().parse().ok()?;
    (value.is_finite() && (0. ..=u64::MAX as f64).contains(&value))
        .then(|| (value * factor as f64) as u64)
}
/// `"1.372GiB / 3GiB"` → `(used, limit)`.
fn parse_memory(text: &str) -> Option<(u64, u64)> {
    let (used, limit) = text.split_once('/')?;
    Some((parse_size(used)?, parse_size(limit)?))
}
/// A data row of `df -Pk`: `overlay 154274608 78644188 67747516 54% /` → used, total, available.
fn parse_df(text: &str) -> Option<DiskUsage> {
    let fields: Vec<&str> = text.split_whitespace().collect();
    let kib = |field: &str| field.parse::<u64>().ok().map(|blocks| blocks.saturating_mul(1024));
    Some(DiskUsage {
        total: kib(*fields.get(1)?)?,
        used: kib(*fields.get(2)?)?,
        available: kib(*fields.get(3)?)?,
    })
}
/// `{"CPUPerc":"95.79%","MemUsage":"1.372GiB / 3GiB",…}` → `(container name, stats)`.
fn parse_stats(line: &str) -> Option<(String, ContainerStats)> {
    let record: Value = serde_json::from_str(line).ok()?;
    let (memory, limit) = parse_memory(record["MemUsage"].as_str()?)?;
    Some((
        record["Name"].as_str()?.to_owned(),
        ContainerStats {
            cpu: parse_percent(record["CPUPerc"].as_str()?)?,
            memory,
            limit,
        },
    ))
}
/// `RESTORING\t2795\t62375\t578976979\t12401040514` → the ClickHouse restore sample.
fn parse_backup_progress(text: &str) -> Option<RestoreProgress> {
    let fields: Vec<&str> = text.lines().next()?.split('\t').collect();
    let value = |index: usize| fields.get(index).and_then(|field| field.trim().parse::<u64>().ok());
    Some(RestoreProgress {
        done: value(3)?,
        total: value(4)?,
        files: Some((value(1)?, value(2)?)),
    })
}

const BACKUP_PROGRESS_SQL: &str = "SELECT status, files_read, num_files, bytes_read, compressed_size FROM system.backups ORDER BY start_time DESC LIMIT 1 FORMAT TSV";

impl Manager {
    /// One sample of the active generation. A container that is not running has no sample,
    /// and a probe that fails keeps the previous one rather than flashing empty gauges.
    fn sample_resources(&self, docker: &Docker, instance: &Instance) -> Result<Resources> {
        let names = [
            self.store.container(instance, "mysql"),
            self.store.container(instance, "clickhouse"),
        ];
        let running = self.snapshot().running;
        let live: Vec<String> = names
            .iter()
            .zip(running)
            .filter(|(_, running)| *running)
            .map(|(name, _)| name.clone())
            .collect();
        let mut resources = Resources::default();
        if !live.is_empty() {
            let stats = docker.stats(&live, &self.cancel)?;
            resources.containers = names.map(|name| {
                stats
                    .iter()
                    .filter_map(|line| parse_stats(line))
                    .find(|(stats_name, _)| stats_name == &name)
                    .map(|(_, stats)| stats)
            });
        }
        resources.disk = docker
            .disk_usage(XB_IMAGE, "/", &self.cancel)?
            .iter()
            .find_map(|line| parse_df(line));
        Ok(resources)
    }
    /// Progress of the stage that is running now, or `None` when the stage cannot be measured.
    /// Read without the process log: a poll every two seconds is a measurement, not an event.
    fn restore_progress(&self, docker: &Docker, instance: &Instance, stage: &str) -> Option<RestoreProgress> {
        if !stage.starts_with("Restoring ClickHouse") {
            return None;
        }
        let output = docker
            .capture(
                &strings(&[
                    "exec",
                    &self.store.container(instance, "clickhouse"),
                    "clickhouse-client",
                    "--config-file=/tmp/sandbox-client.xml",
                    "--query",
                    BACKUP_PROGRESS_SQL,
                ]),
                &Default::default(),
                &self.cancel,
                SHORT,
            )
            .ok()?;
        parse_backup_progress(&output)
    }
    /// Publishes one sample. Errors are kept out of the process log: a probe that fails
    /// while a container restarts is expected, and the previous sample stays on screen.
    fn publish_resources(&self, docker: &Docker, instance: &Instance) {
        let resources = self.sample_resources(docker, instance);
        let progress = self.restore_progress(docker, instance, &self.snapshot().stage);
        self.change(|state| {
            if let Ok(resources) = resources {
                state.resources = Some(resources);
            }
            // A stage that cannot be measured leaves the previous detail in place: it was
            // cleared when its stage text changed, and only a measured stage sets it again.
            if progress.is_some() {
                state.progress_detail = progress;
            }
        });
    }
    /// Samples resources every two seconds until `signal` is set.
    fn poll_resources(
        self: Arc<Self>,
        instance: Instance,
        signal: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            while !signal.load(Ordering::Acquire) {
                // The connection is verified once per round, not once per command.
                if let Ok(docker) = self.docker() {
                    self.publish_resources(&docker, &instance);
                }
                for _ in 0..20 {
                    if signal.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
    }
    /// Keeps one sampler alive while the active generation has a running container,
    /// like the log followers. Calling it again for the same generation is a no-op.
    pub(super) fn watch_resources(self: &Arc<Self>) {
        let Some(instance) = self.snapshot().active else {
            self.stop_sampler();
            return;
        };
        if self
            .sampler
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(sampled, _, worker)| {
                sampled == &instance.id && !worker.is_finished()
            })
        {
            return;
        }
        self.stop_sampler();
        let cancel = Arc::new(AtomicBool::new(false));
        let task = self
            .clone()
            .poll_resources(instance.clone(), cancel.clone());
        *self.sampler.lock().unwrap() = Some((instance.id.clone(), cancel, task));
    }
    pub(super) fn stop_sampler(&self) {
        if let Some((_, cancel, task)) = self.sampler.lock().unwrap().take() {
            cancel.store(true, Ordering::Release);
            let _ = task.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_sizes_round_trip_in_engine_units() {
        assert_eq!(parse_size("1.372GiB"), Some(1_473_173_782));
        assert_eq!(parse_size("538.4MiB"), Some(564_553_318));
        assert_eq!(parse_size("3GiB"), Some(3_221_225_472));
        assert_eq!(parse_size("78644188"), Some(78_644_188));
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("n/a"), None);
    }

    #[test]
    fn memory_usage_splits_into_used_and_limit() {
        assert_eq!(
            parse_memory("1.372GiB / 3GiB"),
            Some((1_473_173_782, 3_221_225_472))
        );
        assert_eq!(
            parse_memory("538.4MiB / 2GiB"),
            Some((564_553_318, 2 << 30))
        );
        assert_eq!(parse_memory("538.4MiB"), None);
    }

    #[test]
    fn disk_usage_comes_from_the_df_data_row() {
        let parsed = parse_df("overlay         154274608 78644188  67747516      53% /");
        assert_eq!(
            parsed,
            Some(DiskUsage {
                total: 154_274_608 * 1024,
                used: 78_644_188 * 1024,
                available: 67_747_516 * 1024,
            })
        );
        assert_eq!(parse_df("Filesystem 1024-blocks Used Available Capacity Mounted on"), None);
    }

    #[test]
    fn stats_record_identifies_its_container() {
        let (name, stats) = parse_stats(
            r#"{"BlockIO":"730MB / 922MB","CPUPerc":"95.79%","Container":"445c05a0148d","ID":"445c05a0148d","MemPerc":"45.75%","MemUsage":"1.372GiB / 3GiB","Name":"sp-a-clickhouse","NetIO":"1.69kB / 126B","PIDs":"217"}"#,
        )
        .unwrap();
        assert_eq!(name, "sp-a-clickhouse");
        assert_eq!(stats.cpu, 95.79);
        assert_eq!(stats.memory, 1_473_173_782);
        assert_eq!(stats.limit, 3_221_225_472);
    }

    #[test]
    fn backup_progress_reads_files_and_bytes() {
        assert_eq!(
            parse_backup_progress("RESTORING\t2795\t62375\t578976979\t12401040514\n"),
            Some(RestoreProgress {
                done: 578_976_979,
                total: 12_401_040_514,
                files: Some((2795, 62_375)),
            })
        );
        assert_eq!(parse_backup_progress(""), None);
    }
}
