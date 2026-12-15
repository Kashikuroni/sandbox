//! Shared task vocabulary. A retry is a new attempt within the same run.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::identifiers::identifier;
use std::collections::BTreeMap;

identifier!(RequestId);
identifier!(TaskId);
identifier!(RunId);
identifier!(AttemptId);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub run: RunId,
    pub id: AttemptId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "snake_case")]
pub enum TaskOutcome {
    Succeeded,
    Failed(String),
    Blocked(String),
    Skipped(String),
    Cancelled,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Running,
    Cancelling,
    Finished { result: TaskOutcome },
}

/// The aggregate uses the same lifecycle and terminal reasons as an individual task.
pub type RunState = TaskState;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProgress {
    pub completed: u64,
    pub total: Option<u64>,
    pub unit: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub id: TaskId,
    pub name: String,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    pub state: TaskState,
    pub progress: Option<TaskProgress>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceClaim {
    pub key: String,
    pub units: std::num::NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub id: TaskId,
    pub name: String,
    pub dependencies: Vec<TaskId>,
    pub resources: Vec<ResourceClaim>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlan {
    pub attempt: Attempt,
    pub tasks: Vec<TaskSpec>,
}

/// Keep operations outside the scheduling graph. IDs are local to this attempt.
pub struct BoundPlan<T> {
    plan: ExecutionPlan,
    operations: BTreeMap<TaskId, T>,
}

impl<T> BoundPlan<T> {
    pub fn new(
        attempt: Attempt,
        entries: impl IntoIterator<Item = (TaskSpec, T)>,
    ) -> Result<Self, TaskError> {
        let mut tasks = Vec::new();
        let mut operations = BTreeMap::new();
        for (task, operation) in entries {
            if operations.insert(task.id.clone(), operation).is_some() {
                return Err(TaskError::Invalid(format!("Duplicate task {}", task.id)));
            }
            tasks.push(task);
        }
        for task in &tasks {
            for dependency in &task.dependencies {
                if !operations.contains_key(dependency) {
                    return Err(TaskError::Invalid(format!(
                        "Unknown dependency {dependency}"
                    )));
                }
            }
        }
        Ok(Self {
            plan: ExecutionPlan { attempt, tasks },
            operations,
        })
    }

    pub fn graph(&self) -> &ExecutionPlan {
        &self.plan
    }

    pub fn resolve(&self, attempt: &Attempt, id: &TaskId) -> Result<&T, TaskError> {
        if attempt != &self.plan.attempt {
            return Err(TaskError::NotFound);
        }
        self.operations.get(id).ok_or(TaskError::NotFound)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskError {
    Invalid(String),
    NotFound,
    Conflict(String),
    Unavailable,
    Internal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Public reproduction command. Never include resolved secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub path: PathBuf,
    /// One-based when the tool reports a line or column.
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Code,
    Environment,
    Infrastructure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub expected: String,
    pub actual: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub category: Category,
    pub source: String,
    pub test_id: Option<String>,
    pub comparison: Option<Comparison>,
    pub related_locations: Vec<Location>,
    pub fingerprint: Option<String>,
    pub message: String,
    pub code: Option<String>,
    pub location: Option<Location>,
    pub hint: Option<String>,
    pub reproduce: Option<CommandSpec>,
}
