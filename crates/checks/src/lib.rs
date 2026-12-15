//! Tool adapters prepare commands and interpret output. The daemon owns execution.
use sandbox_core::tasks::{BoundPlan, CommandSpec, Diagnostic, OutputStream, TaskSpec};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub command: CommandSpec,
    pub timeout: Option<Duration>,
    pub required_env: Vec<String>,
}

pub type CheckPlan = BoundPlan<CheckSpec>;

pub trait CheckAdapter: Send + Sync {
    fn plan(
        &self,
        worktree: &Path,
    ) -> Result<Vec<(TaskSpec, CheckSpec)>, sandbox_core::tasks::TaskError>;
    fn parser(&self, check: &CheckSpec) -> Box<dyn DiagnosticParser>;
}

/// One parser per task. Chunks may split lines and UTF-8 characters.
pub trait DiagnosticParser: Send {
    fn push(&mut self, stream: OutputStream, bytes: &[u8], emit: &mut dyn FnMut(Diagnostic));
    /// Read optional structured reports (e.g. JUnit) and flush partial lines.
    fn finish(
        self: Box<Self>,
        report: Option<&mut dyn io::Read>,
        emit: &mut dyn FnMut(Diagnostic),
    ) -> io::Result<()>;
}
