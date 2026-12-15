use super::*;
use sandbox_core::tasks::{AttemptId, RunId, RunState, TaskOutcome};

fn attempt(id: &str) -> Attempt {
    Attempt {
        run: RunId::try_from("run".to_owned()).unwrap(),
        id: AttemptId::try_from(id.to_owned()).unwrap(),
    }
}

fn event(attempt: &Attempt, sequence: u64) -> Event {
    Event {
        attempt: attempt.clone(),
        sequence: EventSequence(sequence),
        update: Update::Stale,
    }
}

fn final_event(attempt: &Attempt, sequence: u64) -> Event {
    Event {
        update: Update::State {
            state: RunState::Finished {
                result: TaskOutcome::Succeeded,
            },
            finished_at_ms: Some(100),
        },
        ..event(attempt, sequence)
    }
}

fn hub() -> EventHub {
    EventHub::new(4, 4).unwrap()
}

#[test]
fn rejects_unknown_attempt_and_invalid_capacities() {
    let hub = hub();
    assert!(matches!(
        hub.subscribe(&attempt("missing"), EventSequence(0)),
        Err(TaskError::NotFound)
    ));
    assert!(EventHub::new(0, 1).is_err());
    assert!(EventHub::new(2, 1).is_err());
}

#[test]
fn two_subscribers_receive_replay_live_and_final_state_in_order() {
    let hub = hub();
    let attempt = attempt("first");
    hub.publish(&[event(&attempt, 1)]);
    let mut first = hub.subscribe(&attempt, EventSequence(0)).unwrap();
    let mut second = hub.subscribe(&attempt, EventSequence(1)).unwrap();
    hub.publish(&[event(&attempt, 2), final_event(&attempt, 3)]);
    assert_eq!(first.try_recv().unwrap().sequence, EventSequence(1));
    for subscriber in [&mut first, &mut second] {
        assert_eq!(subscriber.try_recv().unwrap().sequence, EventSequence(2));
        let last = subscriber.try_recv().unwrap();
        assert_eq!(last.sequence, EventSequence(3));
        assert!(matches!(last.update, Update::State { .. }));
        assert!(subscriber.try_recv().is_err());
    }
}

#[test]
fn reconnect_between_snapshot_and_subscription_replays_the_gap_once() {
    let hub = hub();
    let attempt = attempt("reconnect");
    hub.publish(&[event(&attempt, 1)]);
    let snapshot_sequence = EventSequence(1);
    hub.publish(&[event(&attempt, 2), event(&attempt, 3)]);
    let mut subscription = hub.subscribe(&attempt, snapshot_sequence).unwrap();
    assert_eq!(subscription.try_recv().unwrap().sequence, EventSequence(2));
    assert_eq!(subscription.try_recv().unwrap().sequence, EventSequence(3));
    hub.publish(&[event(&attempt, 4)]);
    assert_eq!(subscription.try_recv().unwrap().sequence, EventSequence(4));
    assert!(subscription.try_recv().is_err());
}

#[test]
fn stale_or_future_cursor_requires_a_fresh_snapshot() {
    let hub = hub();
    let attempt = attempt("stale");
    hub.publish(&[
        event(&attempt, 1),
        event(&attempt, 2),
        event(&attempt, 3),
        event(&attempt, 4),
        event(&attempt, 5),
    ]);
    for after in [EventSequence(0), EventSequence(6)] {
        let mut subscription = hub.subscribe(&attempt, after).unwrap();
        let notice = subscription.try_recv().unwrap();
        assert_eq!(notice.sequence, EventSequence(5));
        assert_eq!(notice.update, Update::ResyncRequired);
        assert!(subscription.try_recv().is_err());
    }
    hub.publish(&[event(&attempt, 6)]);
    assert_eq!(hub.subscriber_count(&attempt), 0);
}

#[test]
fn slow_subscriber_disconnects_without_blocking_or_affecting_others() {
    let hub = EventHub::new(2, 2).unwrap();
    let attempt = attempt("overflow");
    hub.publish(&[event(&attempt, 1)]);
    let mut slow = hub.subscribe(&attempt, EventSequence(1)).unwrap();
    let mut live = hub.subscribe(&attempt, EventSequence(1)).unwrap();
    hub.publish(&[event(&attempt, 2), event(&attempt, 3)]);
    live.try_recv().unwrap();
    live.try_recv().unwrap();
    hub.publish(&[event(&attempt, 4)]);
    assert_eq!(hub.subscriber_count(&attempt), 1);
    assert_eq!(live.try_recv().unwrap().sequence, EventSequence(4));
    assert_eq!(slow.try_recv().unwrap().sequence, EventSequence(2));
    assert_eq!(slow.try_recv().unwrap().sequence, EventSequence(3));
    assert!(slow.try_recv().is_err());

    let mut reconnected = hub.subscribe(&attempt, EventSequence(3)).unwrap();
    assert_eq!(reconnected.try_recv().unwrap().sequence, EventSequence(4));
}

#[test]
fn dropping_a_client_cleans_only_its_subscription_and_attempts_stay_isolated() {
    let hub = hub();
    let first = attempt("one");
    let second = attempt("two");
    hub.publish(&[event(&first, 1), event(&second, 1)]);
    let dropped = hub.subscribe(&first, EventSequence(1)).unwrap();
    drop(dropped);
    hub.publish(&[event(&first, 2)]);
    assert_eq!(hub.subscriber_count(&first), 0);
    assert_eq!(hub.subscriber_count(&second), 0);
    let mut second_subscription = hub.subscribe(&second, EventSequence(0)).unwrap();
    assert_eq!(
        second_subscription.try_recv().unwrap().sequence,
        EventSequence(1)
    );
    assert!(second_subscription.try_recv().is_err());
}
