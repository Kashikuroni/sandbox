//! Wire data only. Transport and framing belong to the IPC implementation.
pub use sandbox_core::tasks::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const VERSION: ProtocolVersion = ProtocolVersion(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion(pub u16);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(pub String);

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
    Start(CheckRequest),
    Status(Attempt),
    Cancel(Attempt),
    Report(Attempt),
    History {
        worktree: PathBuf,
    },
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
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
    Log { task: TaskId, text: String },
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
    pub attempt: Attempt,
    pub stale: bool,
    pub results: Vec<CheckResult>,
    pub omitted: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Reply {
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
