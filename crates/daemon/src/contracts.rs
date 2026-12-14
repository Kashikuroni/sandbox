use sandbox_core::tasks::{Attempt, CommandSpec, ExecutionPlan, TaskId, TaskSnapshot};
use sandbox_protocol::{ErrorResponse, Event, EventSequence, Snapshot};
use std::{collections::BTreeMap, io, time::Duration};
use tokio::sync::watch;

/// Resolved environment is private to the executor. Never serialize or log it.
pub struct ProcessSpec {
    pub command: CommandSpec,
    pub env: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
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
    fn submit(&self, plan: ExecutionPlan) -> Result<(), ErrorResponse>;
    fn cancel(&self, attempt: &Attempt) -> Result<(), ErrorResponse>;
    fn snapshot(&self, attempt: &Attempt) -> Result<Snapshot, ErrorResponse>;
}

/// One scheduling decision reserves all requested resources until completion.
pub trait Scheduler {
    fn enqueue(&mut self, plan: ExecutionPlan) -> Result<(), ErrorResponse>;
    fn next_ready(&mut self) -> Option<(Attempt, TaskId)>;
    fn finish(&mut self, attempt: &Attempt, task: &TaskSnapshot) -> Result<(), ErrorResponse>;
    fn cancel_pending(&mut self, attempt: &Attempt) -> Result<(), ErrorResponse>;
}

pub trait EventSource: Send + Sync {
    fn subscribe(
        &self,
        attempt: &Attempt,
        after: EventSequence,
    ) -> Result<tokio::sync::mpsc::Receiver<Event>, ErrorResponse>;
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
    fn save_task(&self, attempt: &Attempt, task: &TaskSnapshot) -> Result<(), ErrorResponse>;
    fn unfinished(&self) -> Result<Vec<ExecutionPlan>, ErrorResponse>;
}

pub trait RunStore: Send + Sync {
    type Context;
    type Filter: ?Sized;
    type Report;

    fn create(&self, plan: &ExecutionPlan, context: &Self::Context) -> Result<(), ErrorResponse>;
    fn context(&self, attempt: &Attempt) -> Result<Self::Context, ErrorResponse>;
    fn history(&self, filter: &Self::Filter) -> Result<Vec<Snapshot>, ErrorResponse>;
    fn snapshot(&self, attempt: &Attempt) -> Result<Snapshot, ErrorResponse>;
    fn finish(&self, attempt: &Attempt, report: &Self::Report) -> Result<(), ErrorResponse>;
    fn report(&self, attempt: &Attempt) -> Result<Self::Report, ErrorResponse>;
}

pub trait LogStore: Send + Sync {
    fn append(&self, attempt: &Attempt, task: &TaskId, chunk: &ProcessOutput) -> io::Result<()>;
    fn read(
        &self,
        attempt: &Attempt,
        task: &TaskId,
        offset: u64,
        limit: usize,
    ) -> io::Result<Vec<u8>>;
}
