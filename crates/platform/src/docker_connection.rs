//! A connection is pinned to an endpoint and daemon identity, never a mutable context name.
use crate::docker::{Docker, strings};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{sync::atomic::AtomicBool, time::Duration};
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Connection {
    pub context: String,
    pub endpoint: String,
    pub engine: String,
}
impl Connection {
    pub fn discover() -> Result<Self> {
        let docker = Docker::discover();
        let context = docker
            .output(&strings(&["context", "show"]), Duration::from_secs(5))?
            .trim()
            .to_string();
        let raw = docker.capture(
            &strings(&[
                "context",
                "inspect",
                &context,
                "--format",
                "{{json .Endpoints.docker.Host}}",
            ]),
            &Default::default(),
            &AtomicBool::new(false),
            Duration::from_secs(5),
        )?;
        let endpoint: String = if std::env::var_os("DOCKER_CONTEXT").is_none() {
            std::env::var("DOCKER_HOST").ok()
        } else {
            None
        }
        .unwrap_or(serde_json::from_str(&raw)?);
        ensure!(
            endpoint.starts_with("unix://") || endpoint.starts_with("npipe://"),
            "Select a local Docker Engine; remote endpoints are not supported"
        );
        let mut connection = Self {
            context,
            endpoint,
            engine: String::new(),
        };
        connection.engine = connection.current_engine()?;
        Ok(connection)
    }
    pub fn docker(&self) -> Docker {
        let mut d = Docker::discover();
        d.endpoint = Some(self.endpoint.clone());
        d
    }
    fn current_engine(&self) -> Result<String> {
        let id = self.docker().capture(
            &strings(&["info", "--format", "{{.ID}}"]),
            &Default::default(),
            &AtomicBool::new(false),
            Duration::from_secs(8),
        )?;
        let id = id.trim().to_string();
        ensure!(!id.is_empty(), "Docker Engine identity unavailable");
        Ok(id)
    }
    pub fn verify(&self) -> Result<()> {
        ensure!(
            self.current_engine()? == self.engine,
            "A different Docker Engine is selected. Reconnect explicitly; database operations are suspended."
        );
        Ok(())
    }
}
