//! Wire data only. Transport and framing belong to the IPC implementation.
use sandbox_core::tasks::TaskError;
pub use sandbox_core::tasks::{
    Attempt, AttemptId, Category, CommandSpec, Comparison, Diagnostic, Location, OutputStream,
    RequestId, RunId, RunState, Severity, TaskId, TaskOutcome, TaskProgress, TaskSnapshot,
    TaskState,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const VERSION: ProtocolVersion = ProtocolVersion(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EventSequence(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Selection {
    Full,
    Affected { base: Option<String> },
    Failed { source: Attempt },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRequest {
    pub project: String,
    pub worktree: PathBuf,
    pub selection: Selection,
    pub only: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", content = "params", rename_all = "snake_case")]
pub enum Command {
    Daemon(DaemonCommand),
    Tasks(TaskCommand),
    Checks(ChecksCommand),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonCommand {
    Status,
    Stop,
    Restart,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonStatus {
    Starting,
    Ready,
    Stopping,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonEndpoint {
    pub socket: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub status: DaemonStatus,
    pub version: ProtocolVersion,
    pub endpoint: DaemonEndpoint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckContext {
    pub request: CheckRequest,
    pub branch: Option<String>,
    pub revision: Option<String>,
    pub worktree_digest: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryFilter {
    pub project: Option<String>,
    pub worktree: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "params", rename_all = "snake_case")]
pub enum ChecksCommand {
    Start(CheckRequest),
    Report(Attempt),
    History(HistoryFilter),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRequest {
    pub attempt: Attempt,
    pub task: TaskId,
    pub stream: OutputStream,
    pub offset: u64,
    pub limit: std::num::NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPage {
    pub bytes: Vec<u8>,
    pub next_offset: u64,
    pub eof: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "params", rename_all = "snake_case")]
pub enum TaskCommand {
    Status(Attempt),
    Cancel(Attempt),
    ReadLog(LogRequest),
    Subscribe {
        attempt: Attempt,
        after: EventSequence,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub version: ProtocolVersion,
    pub id: RequestId,
    pub command: Command,
}

impl Request {
    /// Reject mismatched versions before the handler can produce side effects.
    pub fn respond(self, handle: impl FnOnce(Command) -> Result<Reply, TaskError>) -> Response {
        let result = if self.version == VERSION {
            handle(self.command).map_err(ErrorResponse::from)
        } else {
            Err(ErrorResponse {
                code: ErrorCode::UnsupportedVersion,
                message: "Unsupported protocol version".into(),
            })
        };
        Response {
            version: VERSION,
            id: self.id,
            result,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "context", rename_all = "snake_case")]
pub enum RunContext {
    Checks(CheckContext),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMetadata {
    pub context: RunContext,
    pub created_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub metadata: RunMetadata,
    pub state: RunState,
    pub attempt: Attempt,
    pub sequence: EventSequence,
    pub tasks: Vec<TaskSnapshot>,
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub attempt: Attempt,
    pub sequence: EventSequence,
    pub update: Update,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Update {
    Task(TaskSnapshot),
    Log {
        task: TaskId,
        stream: OutputStream,
        text: String,
    },
    State {
        state: RunState,
        finished_at_ms: Option<u64>,
    },
    Stale,
    ResyncRequired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub task: TaskId,
    pub name: String,
    pub outcome: TaskOutcome,
    pub diagnostics: Vec<Diagnostic>,
    pub log_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub context: CheckContext,
    pub attempt: Attempt,
    pub stale: bool,
    pub results: Vec<CheckResult>,
    pub omitted: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Reply {
    Daemon(DaemonInfo),
    Log(LogPage),
    Accepted(Attempt),
    Snapshot(Snapshot),
    Report(CheckReport),
    History(Vec<Snapshot>),
    Subscribed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnsupportedVersion,
    InvalidRequest,
    NotFound,
    Conflict,
    Unavailable,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub version: ProtocolVersion,
    pub id: RequestId,
    pub result: Result<Reply, ErrorResponse>,
}

impl From<TaskError> for ErrorResponse {
    fn from(error: TaskError) -> Self {
        let (code, message) = match error {
            TaskError::Invalid(reason) => (ErrorCode::InvalidRequest, reason),
            TaskError::NotFound => (ErrorCode::NotFound, "Unknown task or attempt".into()),
            TaskError::Conflict(reason) => (ErrorCode::Conflict, reason),
            TaskError::Unavailable => (ErrorCode::Unavailable, "Service unavailable".into()),
            TaskError::Internal => (ErrorCode::Internal, "Internal task error".into()),
        };
        Self { code, message }
    }
}
