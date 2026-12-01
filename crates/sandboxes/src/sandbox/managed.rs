//! Positive resource identification. Broad owner/project selectors never authorize mutations.
use super::*;
use crate::sandbox_store::ManagedResources;
use sandbox_platform::docker_connection::Connection;
impl Manager {
    pub(super) fn docker(&self) -> Result<Docker> {
        let catalog = &self.store.catalog;
        // Shared catalog connection serializes persistence; identity is always checked on reconnect.
        let mut connection: Option<Connection> = catalog.setting("docker_connection")?;
        if connection.is_none() {
            connection = Some(Connection::discover()?);
            catalog.save_setting("docker_connection", &connection)?;
        }
        let connection = connection.unwrap();
        connection.verify()?;
        Ok(connection.docker())
    }
    pub(super) fn inspect(&self, kind: &str, name: &str) -> Result<Value> {
        let format = if kind == "container" {
            "{{json (dict)}}" // replaced below: only necessary fields; never capture Config.Env
        } else {
            "{{json .}}"
        };
        let format = if kind == "container" {
            r#"{"Id":{{json .Id}},"Name":{{json .Name}},"Labels":{{json .Config.Labels}},"Image":{{json .Config.Image}},"Mounts":{{json .Mounts}},"Networks":{{json .NetworkSettings.Networks}},"Ports":{{json .NetworkSettings.Ports}},"Bindings":{{json .HostConfig.PortBindings}}}"#
        } else {
            format
        };
        let raw = self.docker()?.capture(
            &strings(&[kind, "inspect", "--format", format, name]),
            &Default::default(),
            &self.cancel,
            SHORT,
        )?;
        Ok(serde_json::from_str(&raw)?)
    }
    /// Makes sure `name` is a volume of this installation before anything mounts it: a helper
    /// mounting a missing volume by name makes Docker create it without labels, and such a
    /// volume is never treated as ours. `docker volume create` leaves an existing volume as it
    /// is, so a volume of that name without the labels is reported instead of used.
    pub(super) fn ensure_volume(&self, name: &str, labels: &Value) -> Result<()> {
        self.docker()?
            .output(&volume_create_args(name, labels)?, SHORT)?;
        let value = self.inspect("volume", name)?;
        ensure!(
            carries_labels(&value, labels),
            "Volume {name} exists without this installation's labels; it was kept. Remove it and try again."
        );
        Ok(())
    }
    pub(super) fn inventory(&self, kind: &str) -> Result<Vec<String>> {
        let args = if kind == "container" {
            strings(&["ps", "-a", "--format", "{{.Names}}"])
        } else {
            strings(&[kind, "ls", "--format", "{{.Name}}"])
        };
        Ok(self
            .docker()?
            .capture(&args, &Default::default(), &self.cancel, SHORT)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
    pub(super) fn verify_database_compose(&self, instance: &Instance) -> Result<()> {
        let document: Value = serde_json::from_slice(&fs::read(self.store.compose(instance)?)?)?;
        let services = document["services"]
            .as_object()
            .context("Invalid database Compose")?;
        ensure!(
            services.len() == 2
                && services.contains_key("mysql")
                && services.contains_key("clickhouse"),
            "Legacy mixed Compose is inactive. Database resources require migration; it will not be executed."
        );
        for service in ["mysql", "clickhouse"] {
            ensure!(
                services[service]["container_name"] == self.store.container(instance, service),
                "Unexpected database container identity"
            );
        }
        Ok(())
    }
    pub(super) fn classify_resources(&self) -> Result<()> {
        self.classify_extra(None)
    }
    fn classify_extra(&self, extra: Option<&Instance>) -> Result<()> {
        let docker = self.docker()?;
        let engine = docker
            .output(&strings(&["info", "--format", "{{.ID}}"]), SHORT)?
            .trim()
            .to_owned();
        let names = self.inventory("container")?;
        let volumes = self.inventory("volume")?;
        let mut saved = self.store.load()?;
        let mut instances: Vec<_> = saved
            .active
            .iter()
            .chain(saved.pending.iter())
            .chain(saved.retired.iter())
            .cloned()
            .collect();
        if let Some(extra) = extra
            && !instances.iter().any(|i| i.id == extra.id)
        {
            instances.push(extra.clone());
        }
        for instance in instances {
            let mut resources = ManagedResources {
                engine: engine.clone(),
                checked: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            };
            for (i, role) in ["mysql", "clickhouse"].iter().enumerate() {
                let name = self.store.container(&instance, role);
                let volume = self.store.volume(&instance, i);
                if volumes.contains(&volume) {
                    let value = self.inspect("volume", &volume)?;
                    ensure!(
                        value["Labels"][OWNER_LABEL] == self.store.owner
                            && value["Labels"][INSTANCE_LABEL] == instance.id,
                        "Database volume ownership is ambiguous; migration needs review"
                    );
                    resources.volumes.push(volume.clone());
                }
                if !names.contains(&name) {
                    continue;
                }
                let value = self.inspect("container", &name)?;
                ensure!(
                    database_container(&value, &self.store.owner, &instance.id, role, &volume),
                    "Resource {name} is ambiguous; no resources have been changed"
                );
                resources.containers.insert(
                    role.to_string(),
                    value["Id"].as_str().context("Missing container ID")?.into(),
                );
                if let Some(nets) = value["Networks"].as_object() {
                    for net in nets.keys() {
                        let inspected = self.inspect("network", net)?;
                        if inspected["Labels"][OWNER_LABEL] == self.store.owner
                            && inspected["Labels"][INSTANCE_LABEL] == instance.id
                            && !resources.networks.contains(net)
                        {
                            resources.networks.push(net.clone());
                        }
                    }
                }
            }
            for suffix in ["extract", "prepare", "space", "unpack"] {
                let name = self.store.container(&instance, suffix);
                if !names.contains(&name) {
                    continue;
                }
                // Only a sandbox with a recorded backup set ever had an unpacker.
                    let (volume, destination) = if suffix == "unpack" {
                        (backup_source(&instance)?, "/out")
                } else {
                    (self.store.volume(&instance, 0), "/var/lib/mysql")
                };
                let value = self.inspect("container", &name)?;
                ensure!(
                    restore_helper(
                        &value,
                        &self.store.owner,
                        &instance.id,
                        &volume,
                        destination,
                    ),
                    "Restore helper ownership is ambiguous"
                );
                resources.containers.insert(
                    format!("helper:{suffix}"),
                    value["Id"].as_str().context("Helper ID missing")?.into(),
                );
            }
            saved.managed.insert(instance.id.clone(), resources);
        }
        self.store.save(&saved)
    }
    pub(super) fn remove_database_resources(&self, instance: &Instance) -> Result<()> {
        self.classify_extra(Some(instance))?;
        let saved = self.store.load()?;
        let resources = saved
            .managed
            .get(&instance.id)
            .context("Database resources have not been verified")?;
        // Reject external volume consumers before removing any DB container.
        for volume in &resources.volumes {
            let users = self.docker()?.output(
                &strings(&["ps", "-aq", "--filter", &format!("volume={volume}")]),
                SHORT,
            )?;
            ensure!(
                users.lines().filter(|s| !s.is_empty()).all(|user| resources
                    .containers
                    .values()
                    .any(|known| known.starts_with(user))),
                "Volume {volume} is used by an external container; database resources were kept"
            );
        }
        // Recheck exact IDs immediately before mutating. Docker refuses volumes still in use.
        for (role, id) in &resources.containers {
            let value = self.inspect("container", id)?;
            let volume = self
                .store
                .volume(instance, if role == "mysql" { 0 } else { 1 });
            ensure!(
                if role.starts_with("helper:") {
                    let (volume, destination) = if role == "helper:unpack" {
                        (backup_source(instance)?, "/out")
                    } else {
                        (self.store.volume(instance, 0), "/var/lib/mysql")
                    };
                    restore_helper(
                        &value,
                        &self.store.owner,
                        &instance.id,
                        &volume,
                        destination,
                    )
                } else {
                    database_container(&value, &self.store.owner, &instance.id, role, &volume)
                },
                "Database ownership changed"
            );
            self.docker()?.output(&strings(&["rm", "-f", id]), SHORT)?;
        }
        for volume in &resources.volumes {
            let value = self.inspect("volume", volume)?;
            ensure!(
                value["Labels"][OWNER_LABEL] == self.store.owner
                    && value["Labels"][INSTANCE_LABEL] == instance.id,
                "Volume ownership changed; it was kept"
            );
            let users = self.docker()?.output(
                &strings(&["ps", "-aq", "--filter", &format!("volume={volume}")]),
                SHORT,
            )?;
            ensure!(
                users.trim().is_empty(),
                "Volume {volume} is used by another container; it was kept"
            );
            self.docker()?
                .output(&strings(&["volume", "rm", volume]), SHORT)?;
        }
        // Shared networks and all legacy application-data are deliberately retained.
        for network in &resources.networks {
            let value = self.inspect("network", network)?;
            if value["Containers"]
                .as_object()
                .is_some_and(|v| v.is_empty())
                && value["Labels"][INSTANCE_LABEL] == instance.id
                && value["Labels"][OWNER_LABEL] == self.store.owner
            {
                self.docker()?
                    .output(&strings(&["network", "rm", network]), SHORT)?;
            }
        }
        Ok(())
    }
    pub(super) fn remember_endpoint(&self, instance: &Instance) -> Result<()> {
        let mut saved = self.store.load()?;
        if saved.endpoint.is_some() {
            return Ok(());
        }
        let mut endpoint = crate::sandbox_store::DatabaseEndpoint::default();
        for (index, role, port) in [
            (0, "mysql", "3306/tcp"),
            (1, "clickhouse", "8123/tcp"),
            (2, "clickhouse", "9000/tcp"),
        ] {
            let value = self.inspect("container", &self.store.container(instance, role))?;
            let bindings = value["Ports"][port]
                .as_array()
                .or_else(|| value["Bindings"][port].as_array())
                .context("Database port is not published")?;
            let binding = bindings
                .iter()
                .find(|b| b["HostIp"] == "127.0.0.1")
                .or(bindings.first())
                .context("No published address")?;
            endpoint.ports[index] = binding["HostPort"]
                .as_str()
                .context("Port missing")?
                .parse()?;
            if endpoint.ports[index] == 0 {
                endpoint.ports[index] = instance.ports[index];
            }
            ensure!(
                endpoint.ports[index] > 0,
                "Database port has not been allocated"
            );
            endpoint.hosts[index] = binding["HostIp"]
                .as_str()
                .context("Host address missing")?
                .to_string();
            if index == 0 {
                endpoint.network = value["Networks"]
                    .as_object()
                    .and_then(|n| n.keys().next())
                    .context("Database network missing")?
                    .clone();
            }
            if index < 2 {
                let network = &value["Networks"][&endpoint.network];
                // Prefer the legacy service alias, which external projects may already use.
                endpoint.aliases[index] = network["Aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .find(|a| !a.starts_with("sp-"))
                    .unwrap_or(role)
                    .to_string();
            }
        }
        saved.endpoint = Some(endpoint);
        self.store.save(&saved)
    }
    pub(super) fn adopt_endpoint(&self, instance: &mut Instance, old: &Instance) -> Result<()> {
        self.remember_endpoint(old)?;
        let saved = self.store.load()?;
        let target = saved.endpoint.as_ref().context("No stable endpoint")?;
        self.classify_resources()?;
        let resources = self.store.load()?;
        let previous = resources
            .managed
            .get(&old.id)
            .context("Previous databases not verified")?;
        for id in previous.containers.values() {
            self.docker()?.output(
                &strings(&["stop", "--time", "20", id]),
                Duration::from_secs(45),
            )?;
        }
        // Candidate has already passed validation on temporary ports. Recreate only its containers.
        let candidate = resources
            .managed
            .get(&instance.id)
            .context("Candidate databases not verified")?;
        for id in candidate.containers.values() {
            self.docker()?.output(&strings(&["rm", "-f", id]), SHORT)?;
        }
        for network in &candidate.networks {
            let value = self.inspect("network", network)?;
            if value["Labels"][OWNER_LABEL] == self.store.owner
                && value["Labels"][INSTANCE_LABEL] == instance.id
                && value["Containers"]
                    .as_object()
                    .is_some_and(|c| c.is_empty())
            {
                self.docker()?
                    .output(&strings(&["network", "rm", network]), SHORT)?;
            }
        }
        instance.ports = target.ports;
        instance.dynamic_ports = false;
        self.write_config(instance, None)?;
        let mut document: Value =
            serde_json::from_slice(&fs::read(self.store.compose(instance)?)?)?;
        document["networks"]["default"] = json!({"external":true,"name":target.network});
        for (index, role) in ["mysql", "clickhouse"].iter().enumerate() {
            document["services"][*role]["networks"] =
                json!({"default":{"aliases":[target.aliases[index]]}});
        }
        document["services"]["mysql"]["ports"] =
            json!([format!("{}:{}:3306", target.hosts[0], target.ports[0])]);
        document["services"]["clickhouse"]["ports"] = json!([
            format!("{}:{}:8123", target.hosts[1], target.ports[1]),
            format!("{}:{}:9000", target.hosts[2], target.ports[2])
        ]);
        service_file(
            &self.store.directory(instance)?,
            "compose.json",
            &serde_json::to_string_pretty(&document)?,
        )?;
        self.compose(
            instance,
            &[
                "up",
                "-d",
                "--no-build",
                "--pull",
                "never",
                "mysql",
                "clickhouse",
            ],
        )?;
        self.wait_ready(instance)?;
        Ok(())
    }
}
fn database_container(
    value: &Value,
    owner: &str,
    instance: &str,
    role: &str,
    volume: &str,
) -> bool {
    let image = value["Image"].as_str().unwrap_or("");
    value["Labels"][OWNER_LABEL] == owner
        && value["Labels"][INSTANCE_LABEL] == instance
        && value["Labels"]["ru.mentormarketplace.sandbox.role"] != "application"
        && image.starts_with(if role == "mysql" {
            "percona/percona-server:"
        } else {
            "clickhouse/clickhouse-server:"
        })
        && value["Mounts"].as_array().is_some_and(|mounts| {
            mounts.iter().any(|m| {
                m["Type"] == "volume"
                    && m["Name"] == volume
                    && m["Destination"]
                        == if role == "mysql" {
                            "/var/lib/mysql"
                        } else {
                            "/var/lib/clickhouse"
                        }
            })
        })
}
/// The backup volume a sandbox was restored from: its recorded backup set, named by the
/// backups crate. Only naming is asked of it, so no module of this one is needed here.
fn backup_source(instance: &Instance) -> Result<String> {
    crate::backup_cache::Cache::backup_volume(
        instance
            .backup_set
            .as_deref()
            .context("Sandbox has no backup set")?,
    )
}
/// `docker volume create` for `name`, with every label of `labels` (an object) passed as
/// its own argument.
fn volume_create_args(name: &str, labels: &Value) -> Result<Vec<String>> {
    let mut args = strings(&["volume", "create", name]);
    for (key, value) in labels.as_object().context("Volume labels are missing")? {
        args.extend(strings(&[
            "--label",
            &format!("{key}={}", value.as_str().context("Invalid volume label")?),
        ]));
    }
    Ok(args)
}
/// Whether an inspected resource carries every label of `labels`. A resource without labels
/// carries none of them.
fn carries_labels(inspected: &Value, labels: &Value) -> bool {
    labels.as_object().is_some_and(|required| {
        required
            .iter()
            .all(|(key, value)| inspected["Labels"][key] == *value)
    })
}
/// A restore helper is one of ours by labels and image, and mounts the one volume its job
/// needs at the place it needs it. The volume is always named: a helper mounting anything
/// else under our labels is not ours to remove.
fn restore_helper(
    value: &Value,
    owner: &str,
    instance: &str,
    volume: &str,
    destination: &str,
) -> bool {
    value["Labels"][OWNER_LABEL] == owner
        && value["Labels"][INSTANCE_LABEL] == instance
        && value["Labels"]["ru.mentormarketplace.sandbox.role"] == "restore_helper"
        && value["Image"]
            .as_str()
            .is_some_and(|i| i.starts_with("percona/percona-xtrabackup:"))
        && value["Mounts"].as_array().is_some_and(|m| {
            m.iter().any(|m| {
                m["Type"] == "volume" && m["Name"] == volume && m["Destination"] == destination
            })
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restore_helper_is_known_by_its_exact_volume_and_destination() {
        let helper = |volume: &str, destination: &str| {
            json!({
                "Labels":{OWNER_LABEL:"o",INSTANCE_LABEL:"g","ru.mentormarketplace.sandbox.role":"restore_helper"},
                "Image":"percona/percona-xtrabackup:8.4",
                "Mounts":[{"Type":"volume","Name":volume,"Destination":destination}]
            })
        };
        let mysql = helper("sp-o-g-mysql-data", "/var/lib/mysql");
        assert!(restore_helper(&mysql, "o", "g", "sp-o-g-mysql-data", "/var/lib/mysql"));
        let unpack = helper("sp-backup-pair-1-2-3", "/out");
        assert!(restore_helper(&unpack, "o", "g", "sp-backup-pair-1-2-3", "/out"));
        // The same labels and image do not make a helper mounting another volume ours.
        assert!(!restore_helper(&unpack, "o", "g", "sp-backup-pair-9-9-9", "/out"));
        assert!(!restore_helper(&mysql, "o", "g", "sp-backup-pair-1-2-3", "/var/lib/mysql"));
        // Nor one mounting the right volume somewhere else, or a bind instead of a volume.
        assert!(!restore_helper(&unpack, "o", "g", "sp-backup-pair-1-2-3", "/var/lib/mysql"));
        let mut bound = unpack.clone();
        bound["Mounts"][0]["Type"] = json!("bind");
        assert!(!restore_helper(&bound, "o", "g", "sp-backup-pair-1-2-3", "/out"));
    }
    #[test]
    fn owner_label_alone_never_authorizes_application_deletion() {
        let mut v = json!({"Labels":{OWNER_LABEL:"o",INSTANCE_LABEL:"g"},"Image":"percona/percona-server:8.4","Mounts":[{"Type":"volume","Name":"v","Destination":"/var/lib/mysql"}]});
        assert!(database_container(&v, "o", "g", "mysql", "v"));
        v["Labels"]["ru.mentormarketplace.sandbox.role"] = json!("application");
        assert!(!database_container(&v, "o", "g", "mysql", "v"));
        v["Labels"]["ru.mentormarketplace.sandbox.role"] = json!("managed_database");
        v["Mounts"][0]["Name"] = json!("other");
        assert!(!database_container(&v, "o", "g", "mysql", "v"));
    }
    #[test]
    fn a_volume_is_ours_only_with_every_label() {
        let labels = json!({OWNER_LABEL:"o",INSTANCE_LABEL:"g","ru.mentormarketplace.sandbox.role":"managed_database"});
        let inspected = |labels: Value| json!({"Name":"sp-o-g-mysql-data","Labels":labels});
        assert!(carries_labels(&inspected(labels.clone()), &labels));
        // Docker creates a volume for a helper mount without any labels.
        assert!(!carries_labels(&inspected(Value::Null), &labels));
        assert!(!carries_labels(&inspected(json!({})), &labels));
        // One label of another installation or sandbox is enough to keep it.
        let mut foreign = labels.clone();
        foreign[INSTANCE_LABEL] = json!("other");
        assert!(!carries_labels(&inspected(foreign), &labels));
        let mut partial = labels.clone();
        partial.as_object_mut().unwrap().remove(OWNER_LABEL);
        assert!(!carries_labels(&inspected(partial), &labels));
    }
    #[test]
    fn volume_create_passes_each_label_as_its_own_argument() -> Result<()> {
        let labels = json!({OWNER_LABEL:"o",INSTANCE_LABEL:"g"});
        let mut args = volume_create_args("sp-o-g-mysql-data", &labels)?;
        assert_eq!(
            args.drain(..3).collect::<Vec<_>>(),
            strings(&["volume", "create", "sp-o-g-mysql-data"])
        );
        let mut expected = strings(&[
            "--label",
            &format!("{OWNER_LABEL}=o"),
            "--label",
            &format!("{INSTANCE_LABEL}=g"),
        ]);
        args.sort();
        expected.sort();
        assert_eq!(args, expected);
        // Labels are values, not text: a label that is not a string is refused.
        assert!(volume_create_args("sp-o-g-mysql-data", &json!(["o"])).is_err());
        assert!(volume_create_args("sp-o-g-mysql-data", &json!({OWNER_LABEL:1})).is_err());
        Ok(())
    }
}
