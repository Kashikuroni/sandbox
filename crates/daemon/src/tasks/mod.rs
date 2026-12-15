//! Durable task lifecycle, independent of clients and scheduling.
use crate::contracts::{Cancellation, EventPublisher, TaskManager};
use sandbox_core::tasks::{
    Attempt, ExecutionPlan, RunState, TaskError, TaskId, TaskOutcome, TaskProgress, TaskSnapshot,
    TaskState,
};
use sandbox_protocol::{Event, EventSequence, RunMetadata, Snapshot, Update};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

type Key = (String, String);
fn key(a: &Attempt) -> Key {
    (a.run.to_string(), a.id.to_string())
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn finished(s: &TaskState) -> bool {
    matches!(s, TaskState::Finished { .. })
}

struct Entry {
    plan: ExecutionPlan,
    snapshot: Snapshot,
    cancel: watch::Sender<bool>,
}

/// Persistence adapter. Creation must atomically save both plan and snapshot.
pub trait RegistryStore: Send + Sync {
    fn create(&self, plan: &ExecutionPlan, snapshot: &Snapshot) -> Result<(), TaskError>;
    fn checkpoint(&self, snapshot: &Snapshot) -> Result<(), TaskError>;
    fn unfinished(&self) -> Result<Vec<(ExecutionPlan, Snapshot)>, TaskError>;
    fn load(&self, attempt: &Attempt) -> Result<(ExecutionPlan, Snapshot), TaskError>;
}

/// Nonblocking delivery of committed events, in order, while the registry lock is held.
/// Implementations must not call back into the registry.
pub trait CommittedEvents: Send + Sync {
    fn publish(&self, events: &[Event]);
}

/// The manager owns the lifecycle; callers may share it across clients.
pub struct Registry {
    entries: Mutex<BTreeMap<Key, Entry>>,
    store: Arc<dyn RegistryStore>,
    events: Arc<dyn CommittedEvents>,
}

impl Registry {
    /// Restore persisted unfinished attempts before accepting new work.
    pub fn recover(
        store: Arc<dyn RegistryStore>,
        events: Arc<dyn CommittedEvents>,
    ) -> Result<Self, TaskError> {
        let registry = Self {
            entries: Mutex::new(BTreeMap::new()),
            store,
            events,
        };
        for (plan, snapshot) in registry.store.unfinished()? {
            if snapshot.attempt != plan.attempt {
                return Err(TaskError::Internal);
            }
            let entry = Entry {
                plan,
                snapshot,
                cancel: watch::channel(false).0,
            };
            let attempt = entry.snapshot.attempt.clone();
            if registry
                .entries
                .lock()
                .map_err(|_| TaskError::Internal)?
                .insert(key(&attempt), entry)
                .is_some()
            {
                return Err(TaskError::Internal);
            }
            registry.interrupt(&attempt)?;
        }
        Ok(registry)
    }

    /// Release a terminal attempt from memory; its persisted checkpoint remains readable.
    pub fn evict(&self, attempt: &Attempt) -> Result<(), TaskError> {
        let mut entries = self.entries.lock().map_err(|_| TaskError::Internal)?;
        if let Some(entry) = entries.get(&key(attempt)) {
            if !finished(&entry.snapshot.state) {
                return Err(TaskError::Conflict("Attempt is still active".into()));
            }
            entries.remove(&key(attempt));
        }
        Ok(())
    }

    fn change<T>(
        &self,
        attempt: &Attempt,
        f: impl FnOnce(&mut Snapshot, &watch::Sender<bool>) -> Result<(T, Vec<Update>, bool), TaskError>,
    ) -> Result<T, TaskError> {
        let mut entries = self.entries.lock().map_err(|_| TaskError::Internal)?;
        if !entries.contains_key(&key(attempt)) {
            let (plan, snapshot) = self.store.load(attempt)?;
            if plan.attempt != *attempt || snapshot.attempt != *attempt {
                return Err(TaskError::Internal);
            }
            entries.insert(
                key(attempt),
                Entry {
                    plan,
                    snapshot,
                    cancel: watch::channel(false).0,
                },
            );
        }
        let entry = entries.get_mut(&key(attempt)).ok_or(TaskError::NotFound)?;
        let mut next = entry.snapshot.clone();
        let (result, updates, signal) = f(&mut next, &entry.cancel)?;
        let mut events = Vec::new();
        for update in updates {
            next.sequence.0 = next.sequence.0.checked_add(1).ok_or(TaskError::Internal)?;
            events.push(Event {
                attempt: attempt.clone(),
                sequence: next.sequence,
                update,
            });
        }
        if next != entry.snapshot {
            self.store.checkpoint(&next)?;
        }
        entry.snapshot = next;
        if signal {
            entry.cancel.send_replace(true);
        }
        self.events.publish(&events);
        Ok(result)
    }
}

fn aggregate(s: &mut Snapshot, cancellation: bool, interrupted: bool) {
    if s.tasks.iter().all(|t| finished(&t.state)) {
        let outcomes: Vec<_> = s
            .tasks
            .iter()
            .filter_map(|t| match &t.state {
                TaskState::Finished { result } => Some(result),
                _ => None,
            })
            .collect();
        let result = if interrupted
            || outcomes
                .iter()
                .any(|o| matches!(o, TaskOutcome::Interrupted))
        {
            TaskOutcome::Interrupted
        } else if cancellation || outcomes.iter().any(|o| matches!(o, TaskOutcome::Cancelled)) {
            TaskOutcome::Cancelled
        } else if let Some(TaskOutcome::Failed(reason)) = outcomes
            .iter()
            .find(|o| matches!(o, TaskOutcome::Failed(_)))
            .copied()
        {
            TaskOutcome::Failed(reason.clone())
        } else if let Some(TaskOutcome::Blocked(reason)) = outcomes
            .iter()
            .find(|o| matches!(o, TaskOutcome::Blocked(_)))
            .copied()
        {
            TaskOutcome::Blocked(reason.clone())
        } else if outcomes.iter().any(|o| matches!(o, TaskOutcome::Succeeded)) {
            TaskOutcome::Succeeded
        } else {
            TaskOutcome::Skipped("No tasks ran".into())
        };
        s.state = TaskState::Finished { result };
        s.metadata.finished_at_ms = Some(now());
    } else if cancellation {
        s.state = TaskState::Cancelling;
    } else if s.tasks.iter().any(|t| {
        matches!(
            t.state,
            TaskState::Running | TaskState::Cancelling | TaskState::Finished { .. }
        )
    }) {
        s.state = TaskState::Running;
    }
}
fn updates(s: &Snapshot, changed: Vec<usize>, previous: &RunState) -> Vec<Update> {
    let mut u: Vec<_> = changed
        .into_iter()
        .map(|i| Update::Task(s.tasks[i].clone()))
        .collect();
    if &s.state != previous {
        u.push(Update::State {
            state: s.state.clone(),
            finished_at_ms: s.metadata.finished_at_ms,
        });
    }
    u
}
fn index(s: &Snapshot, id: &TaskId) -> Result<usize, TaskError> {
    s.tasks
        .iter()
        .position(|t| &t.id == id)
        .ok_or(TaskError::NotFound)
}

impl TaskManager for Registry {
    fn submit(&self, plan: ExecutionPlan, metadata: RunMetadata) -> Result<(), TaskError> {
        let mut ids = BTreeSet::new();
        for t in &plan.tasks {
            if !ids.insert(t.id.clone()) {
                return Err(TaskError::Invalid("Duplicate task".into()));
            }
        }
        for t in &plan.tasks {
            if t.dependencies.iter().any(|d| !ids.contains(d)) {
                return Err(TaskError::Invalid("Unknown dependency".into()));
            }
        }
        let mut entries = self.entries.lock().map_err(|_| TaskError::Internal)?;
        if !entries.contains_key(&key(&plan.attempt)) {
            match self.store.load(&plan.attempt) {
                Ok((saved_plan, snapshot)) => {
                    entries.insert(
                        key(&plan.attempt),
                        Entry {
                            plan: saved_plan,
                            snapshot,
                            cancel: watch::channel(false).0,
                        },
                    );
                }
                Err(TaskError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(existing) = entries.get(&key(&plan.attempt)) {
            return if existing.plan == plan
                && existing.snapshot.metadata.context == metadata.context
                && existing.snapshot.metadata.created_at_ms == metadata.created_at_ms
            {
                Ok(())
            } else {
                Err(TaskError::Conflict("Attempt already exists".into()))
            };
        }
        let mut snapshot = Snapshot {
            attempt: plan.attempt.clone(),
            metadata,
            state: TaskState::Queued,
            sequence: EventSequence(0),
            stale: false,
            tasks: plan
                .tasks
                .iter()
                .map(|t| TaskSnapshot {
                    id: t.id.clone(),
                    name: t.name.clone(),
                    state: TaskState::Queued,
                    started_at_ms: None,
                    finished_at_ms: None,
                    progress: None,
                })
                .collect(),
        };
        if snapshot.tasks.is_empty() {
            aggregate(&mut snapshot, false, false);
        }
        self.store.create(&plan, &snapshot)?;
        entries.insert(
            key(&plan.attempt),
            Entry {
                plan,
                snapshot,
                cancel: watch::channel(false).0,
            },
        );
        Ok(())
    }
    fn start(&self, a: &Attempt, id: &TaskId) -> Result<Cancellation, TaskError> {
        self.change(a, |s, cancel| {
            let i = index(s, id)?;
            if s.tasks[i].state != TaskState::Queued
                || matches!(s.state, TaskState::Cancelling | TaskState::Finished { .. })
            {
                return Err(TaskError::Conflict("Task is not queued".into()));
            }
            let old = s.state.clone();
            s.tasks[i].state = TaskState::Running;
            s.tasks[i].started_at_ms = Some(now());
            aggregate(s, false, false);
            Ok((cancel.subscribe(), updates(s, vec![i], &old), false))
        })
    }
    fn progress(&self, a: &Attempt, id: &TaskId, p: TaskProgress) -> Result<(), TaskError> {
        self.change(a, |s, _cancel| {
            let i = index(s, id)?;
            if s.tasks[i].state != TaskState::Running {
                return Err(TaskError::Conflict("Task is not running".into()));
            }
            s.tasks[i].progress = Some(p);
            Ok(((), vec![Update::Task(s.tasks[i].clone())], false))
        })
    }
    fn finish(
        &self,
        a: &Attempt,
        id: &TaskId,
        outcome: TaskOutcome,
    ) -> Result<RunState, TaskError> {
        self.change(a, |s, _cancel| {
            let i = index(s, id)?;
            let old = s.state.clone();
            let result = match &s.tasks[i].state {
                TaskState::Running
                    if matches!(outcome, TaskOutcome::Succeeded | TaskOutcome::Failed(_)) =>
                {
                    outcome
                }
                TaskState::Cancelling => TaskOutcome::Cancelled,
                TaskState::Queued
                    if matches!(
                        outcome,
                        TaskOutcome::Blocked(_) | TaskOutcome::Skipped(_) | TaskOutcome::Cancelled
                    ) =>
                {
                    outcome
                }
                _ => return Err(TaskError::Conflict("Invalid or repeated completion".into())),
            };
            s.tasks[i].state = TaskState::Finished { result };
            s.tasks[i].finished_at_ms = Some(now());
            aggregate(s, old == TaskState::Cancelling, false);
            Ok((s.state.clone(), updates(s, vec![i], &old), false))
        })
    }
    fn interrupt(&self, a: &Attempt) -> Result<(), TaskError> {
        self.change(a, |s, _cancel| {
            if finished(&s.state) {
                return Ok(((), vec![], false));
            }
            let old = s.state.clone();
            let mut changed = vec![];
            for (i, t) in s.tasks.iter_mut().enumerate() {
                if !finished(&t.state) {
                    t.state = TaskState::Finished {
                        result: TaskOutcome::Interrupted,
                    };
                    t.finished_at_ms = Some(now());
                    changed.push(i);
                }
            }
            aggregate(s, false, true);
            Ok(((), updates(s, changed, &old), true))
        })
    }
    fn cancel(&self, a: &Attempt) -> Result<(), TaskError> {
        self.change(a, |s, _cancel| {
            if finished(&s.state) || s.state == TaskState::Cancelling {
                return Ok(((), vec![], false));
            }
            let old = s.state.clone();
            let mut changed = vec![];
            for (i, t) in s.tasks.iter_mut().enumerate() {
                match t.state {
                    TaskState::Queued => {
                        t.state = TaskState::Finished {
                            result: TaskOutcome::Cancelled,
                        };
                        t.finished_at_ms = Some(now());
                        changed.push(i);
                    }
                    TaskState::Running => {
                        t.state = TaskState::Cancelling;
                        changed.push(i);
                    }
                    _ => {}
                }
            }
            aggregate(s, true, false);
            Ok(((), updates(s, changed, &old), true))
        })
    }
    fn snapshot(&self, a: &Attempt) -> Result<Snapshot, TaskError> {
        let entries = self.entries.lock().map_err(|_| TaskError::Internal)?;
        if let Some(e) = entries.get(&key(a)) {
            Ok(e.snapshot.clone())
        } else {
            self.store.load(a).map(|(_, snapshot)| snapshot)
        }
    }
}
impl EventPublisher for Registry {
    fn publish(&self, a: &Attempt, update: Update) -> Result<EventSequence, TaskError> {
        self.change(a, |s, _cancel| {
            match &update {
                Update::Stale => s.stale = true,
                Update::Log { task, .. } => {
                    index(s, task)?;
                }
                _ => {
                    return Err(TaskError::Invalid(
                        "Use TaskManager for state changes".into(),
                    ));
                }
            }
            let sequence = EventSequence(s.sequence.0.checked_add(1).ok_or(TaskError::Internal)?);
            Ok((sequence, vec![update], false))
        })
    }
}

#[cfg(test)]
mod tests;
