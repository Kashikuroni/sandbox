//! The unpacked ClickHouse backup a restore reads from. ClickHouse restores from a plain
//! directory many times faster than from a compressed archive, so the archive is unpacked
//! once per backup generation into a Docker volume that later restores reuse.
use super::*;
use crate::backup_cache::BackupLease;

/// Written only after the whole archive has been unpacked. A volume without it was
/// interrupted and is unpacked again rather than restored from.
const COMPLETE: &str = ".unpacked";
/// Marks the volumes this app creates for unpacked backups. They carry no instance label:
/// a backup outlives the sandbox restored from it, so they are found by owner and role.
const ROLE: &str = "ru.mentormarketplace.sandbox.role";
const SOURCE_ROLE: &str = "backup_source";
/// How the database Compose refers to the unpacked backup it mounts.
pub(super) const COMPOSE_BACKUP: &str = "backup";
fn source_labels(owner: &str) -> Value {
    json!({OWNER_LABEL:owner,ROLE:SOURCE_ROLE})
}

impl Manager {
    /// Name of the volume holding `lease`'s unpacked ClickHouse backup, filling it first.
    /// The lease already guarantees the archive passed `walk_tar` unchanged, so the
    /// helper only writes the files of the decoded stream; the entry rules held at verification.
    pub(super) fn unpack_clickhouse(
        &self,
        instance: &Instance,
        lease: &BackupLease,
    ) -> Result<String> {
        let volume = self.store.cache()?.source_volume(&lease.pair.generation)?;
        // Both helpers mount the volume by name, so it is this installation's before the
        // first of them runs: one that Docker created for a helper carries no labels and
        // is never pruned.
        self.ensure_volume(&volume, &source_labels(&self.store.owner))?;
        let complete = self
            .docker()?
            .output(&self.unpack_args(instance, &volume, true), SHORT);
        if complete.is_ok() {
            self.logs.append(
                "ClickHouse unpack",
                format!("Reusing the unpacked backup in {volume}"),
            );
            return Ok(volume);
        }
        self.stage("Unpacking ClickHouse backup…");
        let compressed = lease.pair.records[0].size;
        self.change(|s| {
            s.progress_detail = Some(telemetry::RestoreProgress {
                done: 0,
                total: compressed,
                files: None,
            })
        });
        let input = CountedFile {
            inner: File::open(lease.directory.join(FILES[0]))?,
            read: 0,
        };
        let stream = zstd::stream::read::Decoder::new(input)?;
        let args = self.unpack_args(instance, &volume, false);
        self.run(&args, Some(Box::new(stream)), "ClickHouse unpack", LONG)?;
        ensure!(!self.cancel.load(Ordering::Acquire), "Restore cancelled");
        self.docker()?
            .output(&self.unpack_args(instance, &volume, true), SHORT)?;
        self.change(|s| s.progress_detail = None);
        Ok(volume)
    }
    /// A one-off helper bound to the backup volume. With `check` it only tests that the
    /// volume holds a complete unpacking; otherwise it writes the decoded tar from stdin.
    /// It mounts the backup volume, not the MySQL one the restore helpers work on. The volume
    /// is this installation's already (`ensure_volume`): mounted by name, a missing one would
    /// be created by Docker without labels.
    /// The marker is written last and must be non-empty: an interrupted unpack leaves no
    /// marker, so the volume is unpacked again instead of restored from.
    fn unpack_args(&self, instance: &Instance, volume: &str, check: bool) -> Vec<String> {
        let script = if check {
            format!("grep -qx complete /out/{COMPLETE}")
        } else {
            format!("cd /out && tar -xf - && printf 'complete\\n' > {COMPLETE}")
        };
        strings(&[
            "run",
            "--rm",
            "-i",
            "--name",
            &self.store.container(instance, "unpack"),
            "--label",
            &format!("{OWNER_LABEL}={}", self.store.owner),
            "--label",
            &format!("{INSTANCE_LABEL}={}", instance.id),
            "--label",
            &format!("{SESSION_LABEL}={}", self.session),
            "--label",
            "ru.mentormarketplace.sandbox.role=restore_helper",
            "--network",
            "none",
            "--user",
            "0:0",
            "--memory",
            "2g",
            "--mount",
            &format!("type=volume,source={volume},target=/out"),
            "--entrypoint",
            "/bin/bash",
            XB_IMAGE,
            "-euo",
            "pipefail",
            "-c",
            &script,
        ])
    }
    /// Removes this owner's unpacked backups of every generation but `keep`.
    /// A volume is removed only when both labels are ours and nothing uses it;
    /// anything else is kept and reported rather than guessed about.
    pub(super) fn prune_backup_sources(&self, keep: Option<&str>) -> Result<()> {
        let keep = keep
            .map(|generation| self.store.cache()?.source_volume(generation))
            .transpose()?;
        for volume in self.inventory("volume")? {
            if keep.as_ref() == Some(&volume) || !volume.starts_with("sp-backup-") {
                continue;
            }
            let value = self.inspect("volume", &volume)?;
            if value["Labels"][OWNER_LABEL] != self.store.owner
                || value["Labels"][ROLE] != SOURCE_ROLE
            {
                continue;
            }
            let users = self.docker()?.output(
                &strings(&["ps", "-aq", "--filter", &format!("volume={volume}")]),
                SHORT,
            )?;
            if !users.trim().is_empty() {
                self.logs.append(
                    "ClickHouse unpack",
                    format!("Kept {volume}: a container still uses it"),
                );
                continue;
            }
            self.docker()?
                .output(&strings(&["volume", "rm", &volume]), SHORT)?;
            self.logs.append("ClickHouse unpack", format!("Removed old backup volume {volume}"));
        }
        Ok(())
    }
}
