use sandbox_core::tasks::{
    Attempt, CommandSpec, ExecutionPlan, RunState, TaskError, TaskId, TaskOutcome, TaskProgress,
    TaskSnapshot,
};
use sandbox_protocol::{
    CheckContext, CheckReport, Event, EventSequence, HistoryFilter, LogPage, LogRequest,
    RunMetadata, Snapshot, Update,
};
use std::{collections::BTreeMap, io, time::Duration};
use tokio::sync::watch;

/// Resolved environment is private to the executor. Never serialize or log it.
pub struct ProcessSpec {
    pub command: CommandSpec,
    pub env: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

impl ProcessSpec {
    /// Only explicitly requested variables cross the process boundary.
    pub fn from_check(
        check: &sandbox_checks::CheckSpec,
        available: &BTreeMap<String, String>,
    ) -> Result<Self, TaskError> {
        let mut env = BTreeMap::new();
        for key in &check.required_env {
            let value = available
                .get(key)
                .ok_or_else(|| TaskError::Invalid(format!("Missing environment variable {key}")))?;
            env.insert(key.clone(), value.clone());
        }
        Ok(Self {
            command: check.command.clone(),
            timeout: check.timeout,
            env,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessOutput {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessResult {
    Exited(i32),
    Signalled(i32),
    TimedOut,
    Cancelled,
}

pub type Cancellation = watch::Receiver<bool>;

pub trait TaskManager: Send + Sync {
    fn submit(&self, plan: ExecutionPlan, metadata: RunMetadata) -> Result<(), TaskError>;
    /// Atomically enter Running and acquire the cancellation signal.
    fn start(&self, attempt: &Attempt, task: &TaskId) -> Result<Cancellation, TaskError>;
    fn progress(
        &self,
        attempt: &Attempt,
        task: &TaskId,
        progress: TaskProgress,
    ) -> Result<(), TaskError>;
    /// Once cancellation is accepted, a late worker result cannot replace it.
    fn finish(
        &self,
        attempt: &Attempt,
        task: &TaskId,
        outcome: TaskOutcome,
    ) -> Result<RunState, TaskError>;
    fn interrupt(&self, attempt: &Attempt) -> Result<(), TaskError>;
    fn cancel(&self, attempt: &Attempt) -> Result<(), TaskError>;
    fn snapshot(&self, attempt: &Attempt) -> Result<Snapshot, TaskError>;
}

/// One scheduling decision reserves all requested resources until completion.
pub trait Scheduler {
    fn enqueue(&mut self, plan: ExecutionPlan) -> Result<(), TaskError>;
    fn next_ready(&mut self) -> Option<(Attempt, TaskId)>;
    fn finish(&mut self, attempt: &Attempt, task: &TaskSnapshot) -> Result<(), TaskError>;
    fn cancel_pending(&mut self, attempt: &Attempt) -> Result<(), TaskError>;
}

/// Called under the same per-attempt serialization boundary as snapshot updates.
/// Assigns the next sequence. Subscribers must never block the publisher.
pub trait EventPublisher: Send + Sync {
    fn publish(&self, attempt: &Attempt, update: Update) -> Result<EventSequence, TaskError>;
}

pub trait EventSource: Send + Sync {
    fn subscribe(
        &self,
        attempt: &Attempt,
        after: EventSequence,
    ) -> Result<tokio::sync::mpsc::Receiver<Event>, TaskError>;
}

/// Blocking boundary for worker threads. A launch failure is an I/O error.
pub trait Executor: Send + Sync {
    fn execute(
        &self,
        spec: &ProcessSpec,
        cancel: Cancellation,
        output: &mut dyn FnMut(ProcessOutput),
    ) -> io::Result<ProcessResult>;
}

pub trait TaskStore: Send + Sync {
    /// Persist task states, aggregate and event cursor as one checkpoint.
    fn save_snapshot(&self, snapshot: &Snapshot) -> Result<(), TaskError>;
    fn unfinished(&self) -> Result<Vec<ExecutionPlan>, TaskError>;
}

pub trait RunStore: Send + Sync {
    type Context;
    type Filter: ?Sized;
    type Report;

    fn create(&self, plan: &ExecutionPlan, context: &Self::Context) -> Result<(), TaskError>;
    fn context(&self, attempt: &Attempt) -> Result<Self::Context, TaskError>;
    fn history(&self, filter: &Self::Filter) -> Result<Vec<Snapshot>, TaskError>;
    fn snapshot(&self, attempt: &Attempt) -> Result<Snapshot, TaskError>;
    fn finish(&self, attempt: &Attempt, report: &Self::Report) -> Result<(), TaskError>;
    fn report(&self, attempt: &Attempt) -> Result<Self::Report, TaskError>;
}

pub type CheckRunStore =
    dyn RunStore<Context = CheckContext, Filter = HistoryFilter, Report = CheckReport>;

pub trait LogStore: Send + Sync {
    fn append(&self, attempt: &Attempt, task: &TaskId, chunk: &ProcessOutput) -> io::Result<()>;
    fn read(&self, request: &LogRequest) -> io::Result<LogPage>;
}
