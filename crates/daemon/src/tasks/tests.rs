use super::*;
use sandbox_core::tasks::{AttemptId, RunId, TaskSpec};
use sandbox_protocol::{CheckContext, CheckRequest, RunContext, Selection};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct Store {
    rows: Mutex<BTreeMap<Key, (ExecutionPlan, Snapshot)>>,
    fail: AtomicBool,
}
impl RegistryStore for Store {
    fn create(&self, p: &ExecutionPlan, s: &Snapshot) -> Result<(), TaskError> {
        let mut rows = self.rows.lock().unwrap();
        if rows.contains_key(&key(&p.attempt)) {
            return Err(TaskError::Conflict("exists".into()));
        }
        rows.insert(key(&p.attempt), (p.clone(), s.clone()));
        Ok(())
    }
    fn checkpoint(&self, s: &Snapshot) -> Result<(), TaskError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(TaskError::Unavailable);
        }
        self.rows
            .lock()
            .unwrap()
            .get_mut(&key(&s.attempt))
            .ok_or(TaskError::NotFound)?
            .1 = s.clone();
        Ok(())
    }
    fn unfinished(&self) -> Result<Vec<(ExecutionPlan, Snapshot)>, TaskError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|(_, s)| !finished(&s.state))
            .cloned()
            .collect())
    }
    fn load(&self, a: &Attempt) -> Result<(ExecutionPlan, Snapshot), TaskError> {
        self.rows
            .lock()
            .unwrap()
            .get(&key(a))
            .cloned()
            .ok_or(TaskError::NotFound)
    }
}
#[derive(Default)]
struct Events(Mutex<Vec<Event>>);
impl CommittedEvents for Events {
    fn publish(&self, events: &[Event]) {
        self.0.lock().unwrap().extend_from_slice(events);
    }
}
fn attempt(id: &str) -> Attempt {
    Attempt {
        run: RunId::try_from("run".to_owned()).unwrap(),
        id: AttemptId::try_from(id.to_owned()).unwrap(),
    }
}
fn task(id: &str) -> TaskId {
    TaskId::try_from(id.to_owned()).unwrap()
}
fn plan(id: &str) -> ExecutionPlan {
    ExecutionPlan {
        attempt: attempt(id),
        tasks: ["a", "b"]
            .into_iter()
            .map(|name| TaskSpec {
                id: task(name),
                name: name.into(),
                dependencies: vec![],
                resources: vec![],
            })
            .collect(),
    }
}
fn metadata(selection: Selection) -> RunMetadata {
    RunMetadata {
        context: RunContext::Checks(CheckContext {
            request: CheckRequest {
                project: "p".into(),
                worktree: "/tmp".into(),
                selection,
                only: vec![],
            },
            branch: None,
            revision: None,
            worktree_digest: "hash".into(),
        }),
        created_at_ms: 1,
        finished_at_ms: None,
    }
}
fn setup() -> (Arc<Store>, Arc<Events>, Arc<Registry>) {
    let store = Arc::new(Store::default());
    let events = Arc::new(Events::default());
    let r = Arc::new(Registry::recover(store.clone(), events.clone()).unwrap());
    (store, events, r)
}
#[test]
fn retry_recovery_and_clients() {
    let (store, events, r) = setup();
    let p = plan("first");
    let m = metadata(Selection::Full);
    r.submit(p.clone(), m.clone()).unwrap();
    r.submit(p.clone(), m).unwrap();
    r.start(&p.attempt, &task("a")).unwrap();
    r.finish(&p.attempt, &task("a"), TaskOutcome::Succeeded)
        .unwrap();
    let other = r.clone();
    assert_eq!(
        other.snapshot(&p.attempt).unwrap().tasks[0].state,
        TaskState::Finished {
            result: TaskOutcome::Succeeded
        }
    );
    drop(other);
    drop(r);
    let r = Registry::recover(store, events).unwrap();
    let snap = r.snapshot(&p.attempt).unwrap();
    assert_eq!(
        snap.state,
        TaskState::Finished {
            result: TaskOutcome::Interrupted
        }
    );
    assert_eq!(
        snap.tasks[0].state,
        TaskState::Finished {
            result: TaskOutcome::Succeeded
        }
    );
    assert_eq!(
        snap.tasks[1].state,
        TaskState::Finished {
            result: TaskOutcome::Interrupted
        }
    );
    r.submit(p.clone(), metadata(Selection::Full)).unwrap();
    r.cancel(&p.attempt).unwrap();
    let retry = plan("second");
    r.submit(
        retry.clone(),
        metadata(Selection::Failed {
            source: p.attempt.clone(),
        }),
    )
    .unwrap();
    let RunContext::Checks(ctx) = r.snapshot(&retry.attempt).unwrap().metadata.context;
    assert_eq!(
        ctx.request.selection,
        Selection::Failed { source: p.attempt }
    );
}
#[test]
fn cancellation_checkpoint_and_race() {
    let (store, _, r) = setup();
    let p = plan("race");
    r.submit(p.clone(), metadata(Selection::Full)).unwrap();
    let mut signal = r.start(&p.attempt, &task("a")).unwrap();
    store.fail.store(true, Ordering::SeqCst);
    assert_eq!(r.cancel(&p.attempt), Err(TaskError::Unavailable));
    assert!(!*signal.borrow());
    assert_eq!(r.snapshot(&p.attempt).unwrap().state, TaskState::Running);
    store.fail.store(false, Ordering::SeqCst);
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let r1 = r.clone();
    let a1 = p.attempt.clone();
    let b1 = barrier.clone();
    let fin = std::thread::spawn(move || {
        b1.wait();
        r1.finish(&a1, &task("a"), TaskOutcome::Succeeded)
    });
    let r2 = r.clone();
    let a2 = p.attempt.clone();
    let b2 = barrier.clone();
    let cancel = std::thread::spawn(move || {
        b2.wait();
        r2.cancel(&a2)
    });
    barrier.wait();
    fin.join().unwrap().unwrap();
    cancel.join().unwrap().unwrap();
    r.cancel(&p.attempt).unwrap();
    let s = r.snapshot(&p.attempt).unwrap();
    assert!(matches!(
        s.state,
        TaskState::Finished {
            result: TaskOutcome::Cancelled
        }
    ));
    assert!(matches!(
        s.tasks[0].state,
        TaskState::Finished {
            result: TaskOutcome::Succeeded | TaskOutcome::Cancelled
        }
    ));
    assert!(*signal.borrow_and_update());
    assert!(
        r.finish(&p.attempt, &task("a"), TaskOutcome::Succeeded)
            .is_err()
    );
}

#[test]
fn aggregation_and_terminal_eviction() {
    let (_, _, r) = setup();
    let mut empty = plan("empty");
    empty.tasks.clear();
    r.submit(empty.clone(), metadata(Selection::Full)).unwrap();
    assert!(matches!(
        r.snapshot(&empty.attempt).unwrap().state,
        TaskState::Finished {
            result: TaskOutcome::Skipped(_)
        }
    ));
    let skipped = plan("skipped");
    r.submit(skipped.clone(), metadata(Selection::Full))
        .unwrap();
    for id in ["a", "b"] {
        r.finish(
            &skipped.attempt,
            &task(id),
            TaskOutcome::Skipped("skip".into()),
        )
        .unwrap();
    }
    assert!(matches!(
        r.snapshot(&skipped.attempt).unwrap().state,
        TaskState::Finished {
            result: TaskOutcome::Skipped(_)
        }
    ));
    let failed = plan("failed");
    r.submit(failed.clone(), metadata(Selection::Full)).unwrap();
    r.finish(
        &failed.attempt,
        &task("a"),
        TaskOutcome::Blocked("dependency".into()),
    )
    .unwrap();
    r.start(&failed.attempt, &task("b")).unwrap();
    r.finish(
        &failed.attempt,
        &task("b"),
        TaskOutcome::Failed("error".into()),
    )
    .unwrap();
    assert_eq!(
        r.snapshot(&failed.attempt).unwrap().state,
        TaskState::Finished {
            result: TaskOutcome::Failed("error".into())
        }
    );
    let success = plan("success");
    r.submit(success.clone(), metadata(Selection::Full))
        .unwrap();
    assert!(r.evict(&success.attempt).is_err());
    for id in ["a", "b"] {
        r.start(&success.attempt, &task(id)).unwrap();
        r.finish(&success.attempt, &task(id), TaskOutcome::Succeeded)
            .unwrap();
    }
    r.cancel(&success.attempt).unwrap();
    r.evict(&success.attempt).unwrap();
    r.cancel(&success.attempt).unwrap();
    assert_eq!(
        r.snapshot(&success.attempt).unwrap().state,
        TaskState::Finished {
            result: TaskOutcome::Succeeded
        }
    );
    let mut different = success.clone();
    different.tasks[0].name = "changed".into();
    assert!(matches!(
        r.submit(different, metadata(Selection::Full)),
        Err(TaskError::Conflict(_))
    ));
}
#[test]
fn events_follow_durable_checkpoints() {
    let (store, events, r) = setup();
    let p = plan("events");
    r.submit(p.clone(), metadata(Selection::Full)).unwrap();
    r.start(&p.attempt, &task("a")).unwrap();
    let before = r.snapshot(&p.attempt).unwrap();
    let count = events.0.lock().unwrap().len();
    store.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        r.progress(
            &p.attempt,
            &task("a"),
            TaskProgress {
                completed: 1,
                total: Some(2),
                unit: "steps".into()
            }
        ),
        Err(TaskError::Unavailable)
    );
    assert_eq!(events.0.lock().unwrap().len(), count);
    assert_eq!(r.snapshot(&p.attempt).unwrap(), before);
    store.fail.store(false, Ordering::SeqCst);
    r.progress(
        &p.attempt,
        &task("a"),
        TaskProgress {
            completed: 1,
            total: Some(2),
            unit: "steps".into(),
        },
    )
    .unwrap();
    let published = events.0.lock().unwrap();
    assert!(
        published
            .iter()
            .enumerate()
            .all(|(i, e)| e.sequence.0 == i as u64 + 1)
    );
    assert_eq!(
        r.snapshot(&p.attempt).unwrap().sequence,
        published.last().unwrap().sequence
    );
}
