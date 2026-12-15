//! A single-task fixture. No worker threads, persistence or scheduler.
use crate::contracts::{Cancellation, EventPublisher, EventSource, TaskManager};
use sandbox_core::tasks::{ExecutionPlan, TaskError};
use sandbox_protocol::*;
use std::{collections::VecDeque, sync::Mutex};
const HISTORY_LIMIT: usize = 32;
use tokio::sync::{mpsc, watch};

#[derive(Default)]
pub struct TestTaskManager(Mutex<Option<Fixture>>);

struct Fixture {
    snapshot: Snapshot,
    events: VecDeque<Event>,
    subscribers: Vec<mpsc::Sender<Event>>,
    cancel: watch::Sender<bool>,
}

impl Fixture {
    fn publish(&mut self, update: Update) -> EventSequence {
        self.snapshot.sequence.0 += 1;
        let event = Event {
            attempt: self.snapshot.attempt.clone(),
            sequence: self.snapshot.sequence,
            update,
        };
        if self.events.len() == HISTORY_LIMIT {
            self.events.pop_front();
        }
        self.events.push_back(event.clone());
        self.subscribers
            .retain(|tx| tx.try_send(event.clone()).is_ok());
        event.sequence
    }

    fn set_state(&mut self, state: TaskState) {
        let task = &mut self.snapshot.tasks[0];
        task.state = state.clone();
        if state == TaskState::Running {
            task.started_at_ms = Some(self.snapshot.metadata.created_at_ms);
        }
        if matches!(state, TaskState::Finished { .. }) {
            task.finished_at_ms = Some(self.snapshot.metadata.created_at_ms.saturating_add(1));
            self.snapshot.metadata.finished_at_ms = task.finished_at_ms;
        }
        self.snapshot.state = state.clone();
        self.publish(Update::Task(self.snapshot.tasks[0].clone()));
        self.publish(Update::State {
            state,
            finished_at_ms: self.snapshot.metadata.finished_at_ms,
        });
    }

    fn check_task(&self, id: &TaskId) -> Result<(), TaskError> {
        if self.snapshot.tasks[0].id != *id {
            return Err(TaskError::NotFound);
        }
        Ok(())
    }
}

impl TestTaskManager {
    fn with<T>(
        &self,
        attempt: &Attempt,
        op: impl FnOnce(&mut Fixture) -> Result<T, TaskError>,
    ) -> Result<T, TaskError> {
        let mut guard = self.0.lock().unwrap();
        let fixture = guard
            .as_mut()
            .filter(|f| f.snapshot.attempt == *attempt)
            .ok_or(TaskError::NotFound)?;
        op(fixture)
    }
}

impl TaskManager for TestTaskManager {
    fn submit(&self, plan: ExecutionPlan, metadata: RunMetadata) -> Result<(), TaskError> {
        let [task] = plan.tasks.as_slice() else {
            return Err(TaskError::Invalid("Fixture expects one task".into()));
        };
        let mut guard = self.0.lock().unwrap();
        if guard.is_some() {
            return Err(TaskError::Conflict("Fixture already submitted".into()));
        }
        *guard = Some(Fixture {
            snapshot: Snapshot {
                metadata,
                state: RunState::Queued,
                attempt: plan.attempt,
                sequence: EventSequence(0),
                tasks: vec![TaskSnapshot {
                    id: task.id.clone(),
                    name: task.name.clone(),
                    state: TaskState::Queued,
                    progress: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                }],
                stale: false,
            },
            events: VecDeque::new(),
            subscribers: vec![],
            cancel: watch::channel(false).0,
        });
        Ok(())
    }

    fn start(&self, attempt: &Attempt, id: &TaskId) -> Result<Cancellation, TaskError> {
        self.with(attempt, |f| {
            f.check_task(id)?;
            if f.snapshot.state != TaskState::Queued {
                return Err(TaskError::Conflict("Task is not queued".into()));
            }
            f.set_state(TaskState::Running);
            Ok(f.cancel.subscribe())
        })
    }

    fn progress(
        &self,
        attempt: &Attempt,
        id: &TaskId,
        progress: TaskProgress,
    ) -> Result<(), TaskError> {
        self.with(attempt, |f| {
            f.check_task(id)?;
            if f.snapshot.state != TaskState::Running {
                return Err(TaskError::Conflict("Task is not running".into()));
            }
            f.snapshot.tasks[0].progress = Some(progress);
            f.publish(Update::Task(f.snapshot.tasks[0].clone()));
            Ok(())
        })
    }

    fn finish(
        &self,
        attempt: &Attempt,
        id: &TaskId,
        result: TaskOutcome,
    ) -> Result<RunState, TaskError> {
        self.with(attempt, |f| {
            f.check_task(id)?;
            if matches!(f.snapshot.state, TaskState::Finished { .. }) {
                return Err(TaskError::Conflict("Already finished".into()));
            }
            let result = if f.snapshot.state == TaskState::Cancelling {
                TaskOutcome::Cancelled
            } else {
                result
            };
            f.set_state(TaskState::Finished { result });
            Ok(f.snapshot.state.clone())
        })
    }

    fn interrupt(&self, attempt: &Attempt) -> Result<(), TaskError> {
        self.with(attempt, |f| {
            if !matches!(f.snapshot.state, TaskState::Finished { .. }) {
                f.cancel.send_replace(true);
                f.set_state(TaskState::Finished {
                    result: TaskOutcome::Interrupted,
                });
            }
            Ok(())
        })
    }

    fn cancel(&self, attempt: &Attempt) -> Result<(), TaskError> {
        self.with(attempt, |f| {
            match f.snapshot.state {
                TaskState::Queued => f.set_state(TaskState::Finished {
                    result: TaskOutcome::Cancelled,
                }),
                TaskState::Running => {
                    f.cancel.send_replace(true);
                    f.set_state(TaskState::Cancelling);
                }
                _ => {}
            }
            Ok(())
        })
    }

    fn snapshot(&self, attempt: &Attempt) -> Result<Snapshot, TaskError> {
        self.with(attempt, |f| Ok(f.snapshot.clone()))
    }
}

impl EventPublisher for TestTaskManager {
    fn publish(&self, attempt: &Attempt, update: Update) -> Result<EventSequence, TaskError> {
        self.with(attempt, |f| {
            match update {
                Update::Stale => f.snapshot.stale = true,
                Update::Log { ref task, .. } => f.check_task(task)?,
                _ => {
                    return Err(TaskError::Invalid(
                        "Use TaskManager for state changes".into(),
                    ));
                }
            }
            Ok(f.publish(update))
        })
    }
}

impl EventSource for TestTaskManager {
    fn subscribe(
        &self,
        attempt: &Attempt,
        after: EventSequence,
    ) -> Result<mpsc::Receiver<Event>, TaskError> {
        self.with(attempt, |f| {
            let (tx, rx) = mpsc::channel(HISTORY_LIMIT);
            if after > f.snapshot.sequence
                || f.snapshot.sequence.0 - after.0 > f.events.len() as u64
            {
                tx.try_send(Event {
                    attempt: attempt.clone(),
                    sequence: f.snapshot.sequence,
                    update: Update::ResyncRequired,
                })
                .unwrap();
            } else {
                for event in f.events.iter().filter(|event| event.sequence > after) {
                    tx.try_send(event.clone()).unwrap();
                }
                f.subscribers.push(tx);
            }
            Ok(rx)
        })
    }
}
