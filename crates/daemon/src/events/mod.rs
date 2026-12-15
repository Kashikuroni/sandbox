//! Nonblocking event replay and live subscriptions for committed task updates.
use crate::{contracts::EventSource, tasks::CommittedEvents};
use sandbox_core::tasks::{Attempt, TaskError};
use sandbox_protocol::{Event, EventSequence, Update};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use tokio::sync::mpsc;

type Key = (String, String);

fn key(attempt: &Attempt) -> Key {
    (attempt.run.to_string(), attempt.id.to_string())
}

struct AttemptEvents {
    latest: EventSequence,
    history: VecDeque<Event>,
    subscribers: Vec<mpsc::Sender<Event>>,
}

struct Inner {
    attempts: BTreeMap<Key, AttemptEvents>,
}

pub struct EventHub {
    history_limit: usize,
    subscriber_capacity: usize,
    inner: Mutex<Inner>,
}

impl EventHub {
    pub fn new(history_limit: usize, subscriber_capacity: usize) -> Result<Self, TaskError> {
        if history_limit == 0 || subscriber_capacity < history_limit {
            return Err(TaskError::Invalid(
                "Subscriber capacity must fit the event history".into(),
            ));
        }
        Ok(Self {
            history_limit,
            subscriber_capacity,
            inner: Mutex::new(Inner {
                attempts: BTreeMap::new(),
            }),
        })
    }

    #[cfg(test)]
    fn subscriber_count(&self, attempt: &Attempt) -> usize {
        self.inner
            .lock()
            .unwrap()
            .attempts
            .get(&key(attempt))
            .map_or(0, |events| events.subscribers.len())
    }
}

impl CommittedEvents for EventHub {
    fn publish(&self, events: &[Event]) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        for event in events {
            let entry = inner
                .attempts
                .entry(key(&event.attempt))
                .or_insert_with(|| AttemptEvents {
                    latest: EventSequence(0),
                    history: VecDeque::new(),
                    subscribers: Vec::new(),
                });
            entry.latest = event.sequence;
            if entry.history.len() == self.history_limit {
                entry.history.pop_front();
            }
            entry.history.push_back(event.clone());
            entry.subscribers.retain(|subscriber| {
                !matches!(
                    subscriber.try_send(event.clone()),
                    Err(mpsc::error::TrySendError::Full(_))
                        | Err(mpsc::error::TrySendError::Closed(_))
                )
            });
        }
    }
}

impl EventSource for EventHub {
    fn subscribe(
        &self,
        attempt: &Attempt,
        after: EventSequence,
    ) -> Result<mpsc::Receiver<Event>, TaskError> {
        let mut inner = self.inner.lock().map_err(|_| TaskError::Internal)?;
        let events = inner
            .attempts
            .get_mut(&key(attempt))
            .ok_or(TaskError::NotFound)?;
        let (sender, receiver) = mpsc::channel(self.subscriber_capacity);
        if after > events.latest || events.latest.0 - after.0 > events.history.len() as u64 {
            sender
                .try_send(Event {
                    attempt: attempt.clone(),
                    sequence: events.latest,
                    update: Update::ResyncRequired,
                })
                .map_err(|_| TaskError::Internal)?;
            return Ok(receiver);
        }
        for event in events.history.iter().filter(|event| event.sequence > after) {
            sender
                .try_send(event.clone())
                .map_err(|_| TaskError::Internal)?;
        }
        events.subscribers.push(sender);
        Ok(receiver)
    }
}

#[cfg(test)]
mod tests;
