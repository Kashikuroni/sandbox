use super::*;
use sandbox_core::tasks::{AttemptId, RunId, TaskOutcome, TaskProgress, TaskSnapshot, TaskSpec};
use sandbox_protocol::{CheckRequest, EventSequence, Selection};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "sandbox-storage-{}-{}",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn database(&self) -> PathBuf {
        self.0.join("application.sqlite3")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn attempt(id: &str) -> Attempt {
    Attempt {
        run: RunId::try_from("run-1".to_owned()).unwrap(),
        id: AttemptId::try_from(id.to_owned()).unwrap(),
    }
}

fn task(id: &str) -> TaskId {
    TaskId::try_from(id.to_owned()).unwrap()
}

fn plan(attempt: Attempt) -> ExecutionPlan {
    ExecutionPlan {
        attempt,
        tasks: vec![TaskSpec {
            id: task("test"),
            name: "Test".into(),
            dependencies: vec![],
            resources: vec![],
        }],
    }
}

fn context(project: &str, worktree: &str) -> CheckContext {
    CheckContext {
        request: CheckRequest {
            project: project.into(),
            worktree: worktree.into(),
            selection: Selection::Full,
            only: vec![],
        },
        branch: Some("main".into()),
        revision: Some("abc".into()),
        worktree_digest: "digest".into(),
    }
}

fn snapshot(attempt: Attempt, project: &str, worktree: &str) -> Snapshot {
    Snapshot {
        attempt,
        metadata: RunMetadata {
            context: RunContext::Checks(context(project, worktree)),
            created_at_ms: 10,
            finished_at_ms: None,
        },
        state: TaskState::Queued,
        sequence: EventSequence(0),
        stale: false,
        tasks: vec![TaskSnapshot {
            id: task("test"),
            name: "Test".into(),
            state: TaskState::Queued,
            started_at_ms: None,
            finished_at_ms: None,
            progress: None,
        }],
    }
}

fn report(snapshot: &Snapshot) -> CheckReport {
    CheckReport {
        context: context("demo", "/work/demo"),
        attempt: snapshot.attempt.clone(),
        stale: snapshot.stale,
        results: vec![],
        omitted: 0,
    }
}

#[test]
fn persists_plans_checkpoints_history_and_reports_across_reopening() {
    let scratch = Scratch::new();
    let attempt = attempt("first");
    let plan = plan(attempt.clone());
    let mut snapshot = snapshot(attempt.clone(), "demo", "/work/demo");
    {
        let store = Store::open(scratch.database()).unwrap();
        RegistryStore::create(&store, &plan, &snapshot).unwrap();
        assert_eq!(
            store.unfinished().unwrap(),
            vec![(plan.clone(), snapshot.clone())]
        );
        snapshot.state = TaskState::Running;
        snapshot.tasks[0].state = TaskState::Running;
        snapshot.tasks[0].started_at_ms = Some(20);
        snapshot.tasks[0].progress = Some(TaskProgress {
            completed: 2,
            total: Some(5),
            unit: "tests".into(),
        });
        snapshot.sequence = EventSequence(2);
        store.checkpoint(&snapshot).unwrap();
    }
    let store = Store::open(scratch.database()).unwrap();
    assert_eq!(store.load(&attempt).unwrap(), (plan, snapshot.clone()));
    assert_eq!(
        RunStore::context(&store, &attempt).unwrap(),
        context("demo", "/work/demo")
    );
    assert_eq!(
        RunStore::history(
            &store,
            &HistoryFilter {
                project: Some("demo".into()),
                worktree: Some(PathBuf::from("/work/demo")),
            }
        )
        .unwrap(),
        vec![snapshot.clone()]
    );
    assert!(
        RunStore::history(
            &store,
            &HistoryFilter {
                project: Some("other".into()),
                worktree: None,
            }
        )
        .unwrap()
        .is_empty()
    );
    snapshot.state = TaskState::Finished {
        result: TaskOutcome::Failed("test failed".into()),
    };
    snapshot.tasks[0].state = snapshot.state.clone();
    snapshot.metadata.finished_at_ms = Some(30);
    snapshot.tasks[0].finished_at_ms = Some(30);
    store.checkpoint(&snapshot).unwrap();
    let report = report(&snapshot);
    RunStore::finish(&store, &attempt, &report).unwrap();
    assert_eq!(RunStore::report(&store, &attempt).unwrap(), report);
    assert!(store.unfinished().unwrap().is_empty());
}

#[test]
fn failed_creation_is_atomic_and_missing_or_mismatched_rows_are_rejected() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.database()).unwrap();
    let attempt = attempt("atomic");
    let plan = plan(attempt.clone());
    let snapshot = snapshot(attempt.clone(), "demo", "/work/demo");
    let mut invalid = snapshot.clone();
    invalid.attempt = Attempt {
        id: AttemptId::try_from("different".to_owned()).unwrap(),
        ..attempt.clone()
    };
    assert_eq!(
        RegistryStore::create(&store, &plan, &invalid),
        Err(TaskError::Invalid("Inconsistent attempt metadata".into()))
    );
    assert_eq!(store.load(&attempt), Err(TaskError::NotFound));
    assert_eq!(store.checkpoint(&snapshot), Err(TaskError::NotFound));
    assert_eq!(RunStore::report(&store, &attempt), Err(TaskError::NotFound));
    RegistryStore::create(&store, &plan, &snapshot).unwrap();
    let other = report(&snapshot);
    let wrong = Attempt {
        id: AttemptId::try_from("other".to_owned()).unwrap(),
        ..attempt.clone()
    };
    assert!(matches!(
        RunStore::finish(&store, &wrong, &other),
        Err(TaskError::Invalid(_))
    ));
    assert_eq!(store.load(&attempt).unwrap().1, snapshot);
}

#[test]
fn logs_preserve_streams_large_pages_and_missing_files() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.database()).unwrap();
    let attempt = attempt("logs");
    let stdout = vec![b'a'; 200_000];
    store
        .append(
            &attempt,
            &task("test"),
            &ProcessOutput::Stdout(stdout.clone()),
        )
        .unwrap();
    store
        .append(
            &attempt,
            &task("test"),
            &ProcessOutput::Stderr(vec![0, 255, 1]),
        )
        .unwrap();
    store
        .append(
            &attempt,
            &task("test"),
            &ProcessOutput::Stdout(b"tail".to_vec()),
        )
        .unwrap();
    let page = store
        .read(&LogRequest {
            attempt: attempt.clone(),
            task: task("test"),
            stream: OutputStream::Stdout,
            offset: 199_999,
            limit: 3.try_into().unwrap(),
        })
        .unwrap();
    assert_eq!(page.bytes, [b'a', b't', b'a']);
    assert_eq!(page.next_offset, 200_002);
    assert!(!page.eof);
    let last = store
        .read(&LogRequest {
            attempt: attempt.clone(),
            task: task("test"),
            stream: OutputStream::Stdout,
            offset: page.next_offset,
            limit: 10.try_into().unwrap(),
        })
        .unwrap();
    assert_eq!(last.bytes, b"il");
    assert!(last.eof);
    let missing = store
        .read(&LogRequest {
            attempt,
            task: task("test"),
            stream: OutputStream::Stderr,
            offset: 10,
            limit: 1.try_into().unwrap(),
        })
        .unwrap();
    assert!(missing.bytes.is_empty());
    assert_eq!(missing.next_offset, 10);
    assert!(missing.eof);
}

#[test]
fn cleanup_removes_only_old_terminal_attempts_and_their_logs() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.database()).unwrap();
    let old = attempt("old");
    let active = attempt("active");
    let recent = attempt("recent");
    for attempt in [&old, &active, &recent] {
        let plan = plan(attempt.clone());
        let snapshot = snapshot(attempt.clone(), "demo", "/work/demo");
        RegistryStore::create(&store, &plan, &snapshot).unwrap();
        store
            .append(
                attempt,
                &task("test"),
                &ProcessOutput::Stdout(b"log".to_vec()),
            )
            .unwrap();
    }
    for (attempt, finished_at) in [(&old, 100), (&recent, 500)] {
        let mut snapshot = store.load(attempt).unwrap().1;
        snapshot.state = TaskState::Finished {
            result: TaskOutcome::Succeeded,
        };
        snapshot.metadata.finished_at_ms = Some(finished_at);
        store.checkpoint(&snapshot).unwrap();
    }
    assert_eq!(store.cleanup(300).unwrap(), 1);
    assert_eq!(store.load(&old), Err(TaskError::NotFound));
    assert!(store.load(&active).is_ok());
    assert!(store.load(&recent).is_ok());
    assert!(!scratch.0.join("checks/logs/run-1/old").exists());
    assert!(scratch.0.join("checks/logs/run-1/active").exists());
    assert!(scratch.0.join("checks/logs/run-1/recent").exists());
}

#[test]
fn concurrent_readers_observe_valid_checkpoints_during_writes() {
    let scratch = Scratch::new();
    let store = Arc::new(Store::open(scratch.database()).unwrap());
    let attempt = attempt("concurrent");
    let plan = plan(attempt.clone());
    let snapshot = snapshot(attempt.clone(), "demo", "/work/demo");
    RegistryStore::create(store.as_ref(), &plan, &snapshot).unwrap();
    let writer = {
        let store = store.clone();
        let attempt = attempt.clone();
        thread::spawn(move || {
            for sequence in 1..=100 {
                let mut snapshot = store.load(&attempt).unwrap().1;
                snapshot.sequence = EventSequence(sequence);
                store.checkpoint(&snapshot).unwrap();
            }
        })
    };
    for _ in 0..100 {
        let snapshot = store.load(&attempt).unwrap().1;
        assert!(snapshot.sequence.0 <= 100);
    }
    writer.join().unwrap();
    assert_eq!(store.load(&attempt).unwrap().1.sequence, EventSequence(100));
}

#[test]
fn migration_from_v4_preserves_sandbox_data() {
    let scratch = Scratch::new();
    let database = scratch.database();
    {
        let db = Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TABLE installation(id INTEGER PRIMARY KEY CHECK(id=1), owner TEXT NOT NULL, password TEXT NOT NULL, root_password TEXT NOT NULL);
            CREATE TABLE storage(id INTEGER PRIMARY KEY CHECK(id=1), endpoint TEXT NOT NULL, bucket TEXT NOT NULL, region TEXT NOT NULL, access_key TEXT NOT NULL, secret_key TEXT NOT NULL);
            CREATE TABLE settings(key TEXT PRIMARY KEY, json TEXT NOT NULL);
            CREATE TABLE project(id TEXT PRIMARY KEY, name TEXT NOT NULL, s3_prefix TEXT NOT NULL DEFAULT '', backups_dir TEXT NOT NULL DEFAULT '', storage TEXT NOT NULL DEFAULT '');
            CREATE TABLE backup_pair(project_id TEXT PRIMARY KEY, root TEXT NOT NULL DEFAULT '', manifest TEXT NOT NULL);
            CREATE TABLE project_state(project_id TEXT PRIMARY KEY, state TEXT NOT NULL);
            INSERT INTO installation VALUES(1,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','cccccccccccccccccccccccccccccccc');
            INSERT INTO settings VALUES('selected_project','\"demo\"');
            INSERT INTO project VALUES('demo','Demo','demo/','','');
            INSERT INTO backup_pair VALUES('demo','','{\"generation\":\"pair-1\"}');
            INSERT INTO project_state VALUES('demo','{\"active\":true}');
            PRAGMA user_version=4;",
        )
        .unwrap();
    }
    let store = Store::open(database.clone()).unwrap();
    drop(store);
    let db = Connection::open(database).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        5
    );
    assert_eq!(
        db.query_row("SELECT name FROM project WHERE id='demo'", [], |row| row
            .get::<_, String>(
            0
        ))
        .unwrap(),
        "Demo"
    );
    assert_eq!(
        db.query_row(
            "SELECT manifest FROM backup_pair WHERE project_id='demo'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "{\"generation\":\"pair-1\"}"
    );
    assert_eq!(
        db.query_row(
            "SELECT state FROM project_state WHERE project_id='demo'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "{\"active\":true}"
    );
    drop(db);
    Store::open(scratch.database()).unwrap();
}

#[test]
fn cleanup_retries_orphaned_logs_after_metadata_was_already_deleted() {
    let scratch = Scratch::new();
    let store = Store::open(scratch.database()).unwrap();
    let orphaned = attempt("orphaned");
    let active = attempt("still-active");
    for attempt in [&orphaned, &active] {
        let plan = plan(attempt.clone());
        let snapshot = snapshot(attempt.clone(), "demo", "/work/demo");
        RegistryStore::create(&store, &plan, &snapshot).unwrap();
        store
            .append(
                attempt,
                &task("test"),
                &ProcessOutput::Stdout(b"log".to_vec()),
            )
            .unwrap();
    }
    let (run, attempt_id) = ids(&orphaned);
    store
        .db()
        .unwrap()
        .execute(
            "DELETE FROM check_attempt WHERE run_id=?1 AND attempt_id=?2",
            params![run, attempt_id],
        )
        .unwrap();
    assert!(scratch.0.join("checks/logs/run-1/orphaned").exists());
    assert_eq!(store.cleanup(0).unwrap(), 0);
    assert!(!scratch.0.join("checks/logs/run-1/orphaned").exists());
    assert!(scratch.0.join("checks/logs/run-1/still-active").exists());

    let unrelated = scratch.0.join("checks/logs/not a run/not an attempt");
    fs::create_dir_all(&unrelated).unwrap();
    store.cleanup(0).unwrap();
    assert!(unrelated.exists());
}
