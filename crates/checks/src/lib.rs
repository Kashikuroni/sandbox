//! Tool adapters prepare commands and interpret output. The daemon owns execution.
use sandbox_core::tasks::{CommandSpec, Diagnostic, TaskSpec};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub task: TaskSpec,
    pub command: CommandSpec,
    pub timeout: Option<Duration>,
    pub required_env: Vec<String>,
}

pub trait CheckAdapter {
    fn plan(&self, worktree: &std::path::Path) -> Result<Vec<CheckSpec>, String>;
    fn diagnostics(&self, check: &CheckSpec, stdout: &[u8], stderr: &[u8]) -> Vec<Diagnostic>;
}
