//! SQLite run history with append-only log files.
use crate::contracts::{ProcessOutput, RunStore};
use crate::{contracts::LogStore, tasks::RegistryStore};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sandbox_core::tasks::{
    Attempt, AttemptId, ExecutionPlan, OutputStream, RunId, TaskError, TaskId, TaskState,
};
use sandbox_platform::catalog::Catalog;
use sandbox_protocol::{
    CheckContext, CheckReport, HistoryFilter, LogPage, LogRequest, RunContext, RunMetadata,
    Snapshot,
};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

pub struct Store {
    logs: PathBuf,
    connection: Mutex<Connection>,
}

fn encode<T: serde::Serialize>(value: &T) -> Result<String, TaskError> {
    serde_json::to_string(value).map_err(|_| TaskError::Internal)
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, TaskError> {
    serde_json::from_str(value).map_err(|_| TaskError::Internal)
}

fn timestamp(value: u64) -> Result<i64, TaskError> {
    i64::try_from(value).map_err(|_| TaskError::Invalid("Timestamp exceeds SQLite range".into()))
}

fn optional_timestamp(value: Option<u64>) -> Result<Option<i64>, TaskError> {
    value.map(timestamp).transpose()
}

fn state_name(snapshot: &Snapshot) -> &'static str {
    match snapshot.state {
        TaskState::Finished { .. } => "finished",
        TaskState::Cancelling => "cancelling",
        TaskState::Running => "running",
        TaskState::Queued => "queued",
    }
}

fn ids(attempt: &Attempt) -> (String, String) {
    (attempt.run.to_string(), attempt.id.to_string())
}

fn create_row(
    tx: &Transaction<'_>,
    plan: &ExecutionPlan,
    snapshot: &Snapshot,
    context: &CheckContext,
) -> Result<(), TaskError> {
    if plan.attempt != snapshot.attempt
        || snapshot.metadata.context != RunContext::Checks(context.clone())
    {
        return Err(TaskError::Invalid("Inconsistent attempt metadata".into()));
    }
    let (run, attempt) = ids(&plan.attempt);
    tx.execute(
        "INSERT INTO check_attempt(
            run_id,attempt_id,plan,snapshot,context,report,state,created_at_ms,finished_at_ms
        ) VALUES(?1,?2,?3,?4,?5,NULL,?6,?7,?8)",
        params![
            run,
            attempt,
            encode(plan)?,
            encode(snapshot)?,
            encode(context)?,
            state_name(snapshot),
            timestamp(snapshot.metadata.created_at_ms)?,
            optional_timestamp(snapshot.metadata.finished_at_ms)?,
        ],
    )
    .map_err(|error| match error {
        rusqlite::Error::SqliteFailure(error, _)
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            TaskError::Conflict("Attempt already exists".into())
        }
        _ => TaskError::Internal,
    })?;
    Ok(())
}

impl Store {
    pub fn open(database: PathBuf) -> Result<Self, TaskError> {
        let catalog = Catalog::open(database.clone()).map_err(|_| TaskError::Internal)?;
        let root = catalog.root.clone();
        drop(catalog);
        let connection = Connection::open(&database).map_err(|_| TaskError::Internal)?;
        connection
            .busy_timeout(Duration::from_secs(3))
            .map_err(|_| TaskError::Internal)?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
            )
            .map_err(|_| TaskError::Internal)?;
        Ok(Self {
            logs: root.join("checks/logs"),
            connection: Mutex::new(connection),
        })
    }

    fn db(&self) -> Result<MutexGuard<'_, Connection>, TaskError> {
        self.connection.lock().map_err(|_| TaskError::Internal)
    }

    fn log_path(&self, attempt: &Attempt, task: &TaskId, stream: OutputStream) -> PathBuf {
        let extension = match stream {
            OutputStream::Stdout => "stdout",
            OutputStream::Stderr => "stderr",
        };
        self.logs
            .join(attempt.run.to_string())
            .join(attempt.id.to_string())
            .join(format!("{task}.{extension}.log"))
    }

    fn remove_orphan_logs(&self) -> Result<(), TaskError> {
        let runs = match fs::read_dir(&self.logs) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(TaskError::Unavailable),
        };
        for run in runs {
            let run = run.map_err(|_| TaskError::Unavailable)?;
            if !run
                .file_type()
                .map_err(|_| TaskError::Unavailable)?
                .is_dir()
            {
                continue;
            }
            let Some(run_name) = run.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if RunId::try_from(run_name.clone()).is_err() {
                continue;
            }
            for attempt in fs::read_dir(run.path()).map_err(|_| TaskError::Unavailable)? {
                let attempt = attempt.map_err(|_| TaskError::Unavailable)?;
                if !attempt
                    .file_type()
                    .map_err(|_| TaskError::Unavailable)?
                    .is_dir()
                {
                    continue;
                }
                let Some(attempt_name) = attempt.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if AttemptId::try_from(attempt_name.clone()).is_err() {
                    continue;
                }
                let exists = self
                    .db()?
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM check_attempt WHERE run_id=?1 AND attempt_id=?2)",
                        params![run_name, attempt_name],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|_| TaskError::Internal)?;
                if !exists {
                    match fs::remove_dir_all(attempt.path()) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => return Err(TaskError::Unavailable),
                    }
                }
            }
        }
        Ok(())
    }

    pub fn cleanup(&self, finished_before_ms: u64) -> Result<usize, TaskError> {
        let attempts = {
            let mut db = self.db()?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| TaskError::Internal)?;
            let attempts = {
                let mut statement = tx
                    .prepare(
                        "SELECT run_id,attempt_id FROM check_attempt
                        WHERE state='finished' AND finished_at_ms IS NOT NULL AND finished_at_ms<?1",
                    )
                    .map_err(|_| TaskError::Internal)?;
                statement
                    .query_map([timestamp(finished_before_ms)?], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|_| TaskError::Internal)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| TaskError::Internal)?
            };
            for (run, attempt) in &attempts {
                tx.execute(
                    "DELETE FROM check_attempt WHERE run_id=?1 AND attempt_id=?2",
                    params![run, attempt],
                )
                .map_err(|_| TaskError::Internal)?;
            }
            tx.commit().map_err(|_| TaskError::Internal)?;
            attempts
        };
        let mut failed = false;
        for (run, attempt) in &attempts {
            match fs::remove_dir_all(self.logs.join(run).join(attempt)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => failed = true,
            }
        }
        if self.remove_orphan_logs().is_err() {
            failed = true;
        }
        if failed {
            Err(TaskError::Unavailable)
        } else {
            Ok(attempts.len())
        }
    }
}

impl RegistryStore for Store {
    fn create(&self, plan: &ExecutionPlan, snapshot: &Snapshot) -> Result<(), TaskError> {
        let RunContext::Checks(context) = &snapshot.metadata.context;
        let mut db = self.db()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| TaskError::Internal)?;
        create_row(&tx, plan, snapshot, context)?;
        tx.commit().map_err(|_| TaskError::Internal)
    }

    fn checkpoint(&self, snapshot: &Snapshot) -> Result<(), TaskError> {
        let (run, attempt) = ids(&snapshot.attempt);
        let changed = self
            .db()?
            .execute(
                "UPDATE check_attempt SET snapshot=?1,state=?2,finished_at_ms=?3
                WHERE run_id=?4 AND attempt_id=?5",
                params![
                    encode(snapshot)?,
                    state_name(snapshot),
                    optional_timestamp(snapshot.metadata.finished_at_ms)?,
                    run,
                    attempt
                ],
            )
            .map_err(|_| TaskError::Internal)?;
        if changed == 1 {
            Ok(())
        } else {
            Err(TaskError::NotFound)
        }
    }

    fn unfinished(&self) -> Result<Vec<(ExecutionPlan, Snapshot)>, TaskError> {
        let db = self.db()?;
        let mut statement = db
            .prepare("SELECT plan,snapshot FROM check_attempt WHERE state!='finished' ORDER BY created_at_ms")
            .map_err(|_| TaskError::Internal)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| TaskError::Internal)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| TaskError::Internal)?;
        rows.into_iter()
            .map(|(plan, snapshot)| Ok((decode(&plan)?, decode(&snapshot)?)))
            .collect()
    }

    fn load(&self, attempt: &Attempt) -> Result<(ExecutionPlan, Snapshot), TaskError> {
        let (run, attempt_id) = ids(attempt);
        let row = self
            .db()?
            .query_row(
                "SELECT plan,snapshot FROM check_attempt WHERE run_id=?1 AND attempt_id=?2",
                params![run, attempt_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|_| TaskError::Internal)?
            .ok_or(TaskError::NotFound)?;
        Ok((decode(&row.0)?, decode(&row.1)?))
    }
}

impl RunStore for Store {
    type Context = CheckContext;
    type Filter = HistoryFilter;
    type Report = CheckReport;

    fn create(&self, plan: &ExecutionPlan, context: &CheckContext) -> Result<(), TaskError> {
        let snapshot = Snapshot {
            attempt: plan.attempt.clone(),
            metadata: RunMetadata {
                context: RunContext::Checks(context.clone()),
                created_at_ms: 0,
                finished_at_ms: None,
            },
            state: TaskState::Queued,
            sequence: sandbox_protocol::EventSequence(0),
            stale: false,
            tasks: plan
                .tasks
                .iter()
                .map(|task| sandbox_protocol::TaskSnapshot {
                    id: task.id.clone(),
                    name: task.name.clone(),
                    state: TaskState::Queued,
                    started_at_ms: None,
                    finished_at_ms: None,
                    progress: None,
                })
                .collect(),
        };
        RegistryStore::create(self, plan, &snapshot)
    }

    fn context(&self, attempt: &Attempt) -> Result<CheckContext, TaskError> {
        let (run, attempt_id) = ids(attempt);
        let context = self
            .db()?
            .query_row(
                "SELECT context FROM check_attempt WHERE run_id=?1 AND attempt_id=?2",
                params![run, attempt_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| TaskError::Internal)?
            .ok_or(TaskError::NotFound)?;
        decode(&context)
    }

    fn history(&self, filter: &HistoryFilter) -> Result<Vec<Snapshot>, TaskError> {
        let db = self.db()?;
        let mut statement = db
            .prepare("SELECT context,snapshot FROM check_attempt ORDER BY created_at_ms,run_id,attempt_id")
            .map_err(|_| TaskError::Internal)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| TaskError::Internal)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| TaskError::Internal)?;
        let mut snapshots = Vec::new();
        for (context, snapshot) in rows {
            let context: CheckContext = decode(&context)?;
            if filter
                .project
                .as_ref()
                .is_some_and(|project| project != &context.request.project)
                || filter
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| worktree != &context.request.worktree)
            {
                continue;
            }
            snapshots.push(decode(&snapshot)?);
        }
        Ok(snapshots)
    }

    fn snapshot(&self, attempt: &Attempt) -> Result<Snapshot, TaskError> {
        self.load(attempt).map(|(_, snapshot)| snapshot)
    }

    fn finish(&self, attempt: &Attempt, report: &CheckReport) -> Result<(), TaskError> {
        if report.attempt != *attempt {
            return Err(TaskError::Invalid(
                "Report belongs to another attempt".into(),
            ));
        }
        let (run, attempt_id) = ids(attempt);
        let changed = self
            .db()?
            .execute(
                "UPDATE check_attempt SET report=?1 WHERE run_id=?2 AND attempt_id=?3",
                params![encode(report)?, run, attempt_id],
            )
            .map_err(|_| TaskError::Internal)?;
        if changed == 1 {
            Ok(())
        } else {
            Err(TaskError::NotFound)
        }
    }

    fn report(&self, attempt: &Attempt) -> Result<CheckReport, TaskError> {
        let (run, attempt_id) = ids(attempt);
        let report = self
            .db()?
            .query_row(
                "SELECT report FROM check_attempt WHERE run_id=?1 AND attempt_id=?2",
                params![run, attempt_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|_| TaskError::Internal)?
            .flatten()
            .ok_or(TaskError::NotFound)?;
        decode(&report)
    }
}

impl LogStore for Store {
    fn append(&self, attempt: &Attempt, task: &TaskId, chunk: &ProcessOutput) -> io::Result<()> {
        let (bytes, stream) = match chunk {
            ProcessOutput::Stdout(bytes) => (bytes, OutputStream::Stdout),
            ProcessOutput::Stderr(bytes) => (bytes, OutputStream::Stderr),
        };
        let path = self.log_path(attempt, task, stream);
        fs::create_dir_all(path.parent().expect("log parent"))?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(bytes)
    }

    fn read(&self, request: &LogRequest) -> io::Result<LogPage> {
        let path = self.log_path(&request.attempt, &request.task, request.stream);
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(LogPage {
                    bytes: vec![],
                    next_offset: request.offset,
                    eof: true,
                });
            }
            Err(error) => return Err(error),
        };
        file.seek(SeekFrom::Start(request.offset))?;
        let mut bytes = Vec::new();
        file.take(request.limit.get() as u64 + 1)
            .read_to_end(&mut bytes)?;
        let eof = bytes.len() <= request.limit.get() as usize;
        bytes.truncate(request.limit.get() as usize);
        let next_offset = request.offset + bytes.len() as u64;
        Ok(LogPage {
            bytes,
            next_offset,
            eof,
        })
    }
}

#[cfg(test)]
mod tests;
